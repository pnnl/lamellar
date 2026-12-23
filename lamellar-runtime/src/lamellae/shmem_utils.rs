use std::os::unix::io::AsRawFd;
use std::path::PathBuf;

/// How the same-node segments are backed.
///
/// * `memfd` (the fallback): every PE creates an anonymous `memfd` for each segment and publishes `<pid> <fd>` in a tiny side
///   file; the other PEs of the node open `/proc/<pid>/fd/<fd>` and map it.  The data pages are ordinary shared memory
///   charged to RAM, NOT to the size-limited `/dev/shm` tmpfs (64 PEs x 2 GiB does not fit in a 126 GB tmpfs), and they
///   disappear with the last mapping. The side files are removed as soon as every PE has attached (`unlink_name`), so a
///   job killed after that leaves nothing behind.
/// * `xpmem` (`LAMELLAR_ON_NODE_SHM_BACKING=xpmem`, the default when the `enable-xpmem` feature is on and `/dev/xpmem` works):
///   the owner allocates the segment itself as ordinary anonymous memory (2 MiB aligned, `MADV_HUGEPAGE`, so it keeps
///   THP-sized pages -- tmpfs/shmem pages are 4 KiB here), exports it with `xpmem_make` and hands the segid to the node's
///   PEs as a token in the per-allocation key exchange (no side file); peers `xpmem_get` + `xpmem_attach` it after the
///   exchange.  A peer whose get/attach fails gets `None` and reaches that PE through UCX.
/// * `posix` (`LAMELLAR_ON_NODE_SHM_BACKING=posix`): the original `shm_open` segments under `/dev/shm`, whose names are
///   likewise removed as soon as every PE has mapped them.
///
/// Names that a job dying during set-up still leaves are removed by the start-up sweep (`shm_sweep`).
///
/// Default order: xpmem when usable; otherwise posix for every segment that fits (see `posix_fits`: the segment size times
/// the PEs of the node must stay within three quarters of the `/dev/shm` capacity), memfd for the rest.  The choice is a
/// pure function of the segment size and node-wide constants, so the owner and every attaching PE of a segment agree.
enum Backing {
    Posix(#[allow(dead_code)] PosixShm),
    /// The owner of an xpmem segment: anonymous memory that is exported, not shared memory.
    #[cfg(feature = "enable-xpmem")]
    XpmemOwner {
        map: *mut u8,
        map_len: usize,
        /// -1 when `xpmem_make` failed (peers then see no segment)
        segid: i64,
    },
    /// A peer's attachment to somebody else's xpmem segment.
    #[cfg(feature = "enable-xpmem")]
    XpmemPeer {
        att: *mut libc::c_void,
        apid: i64,
        /// set once detached+released (explicitly by `release_peer` at teardown, or on drop)
        released: std::sync::atomic::AtomicBool,
    },
    Memfd {
        map: *mut u8,
        map_len: usize,
        /// the owner keeps its descriptor open so that peers can open it through /proc
        fd: Option<i32>,
        /// the owner's side file, removed on drop
        side: Option<PathBuf>,
    },
}

/// The memfd side files this process has published and not yet removed: a PE that ends without dropping its segments
/// (after a panic) removes them in its backend's `CommShutdown::force_shutdown`.
static OWNED_SIDE_FILES: parking_lot::Mutex<Vec<PathBuf>> = parking_lot::Mutex::new(Vec::new());

/// Remove the memfd side files this process published (see `OWNED_SIDE_FILES`), best effort: for a process that is about
/// to end after a panic. Does not block (gives up if the list is busy) and ignores errors.
pub(crate) fn remove_owned_side_files() {
    if let Some(mut files) = OWNED_SIDE_FILES.try_lock_for(std::time::Duration::from_millis(100)) {
        for side in files.drain(..) {
            let _ = std::fs::remove_file(side);
        }
    }
}

pub(crate) struct ShmemSegment {
    base_addr: *mut u8,
    #[allow(dead_code)] // never read: holding the backing keeps the mapping alive
    backing: Backing,
    len: usize,
}

// SAFETY: `base_addr` addresses a mapping owned by `backing` that lives as long as the segment; nothing is tied to the
// creating thread. Accesses through the pointer are the users' (unsafe) business; the only state touched through
// `&ShmemSegment` is the `released` flag, an atomic.
unsafe impl Send for ShmemSegment {}
// SAFETY: as for `Send`.
unsafe impl Sync for ShmemSegment {}

/// The segment's header word (the first `usize` of the mapping), through which the creator tells the attachers that
/// the segment is initialised. Every process maps the segment at a page boundary, so the word is aligned.
///
/// # Safety
/// `map` must be the start of a live mapping of at least `size_of::<usize>()` bytes that stays mapped while the
/// returned reference is used; every process accesses the word only through this function.
#[expect(
    clippy::cast_ptr_alignment,
    reason = "map is the page-aligned start of a mapping (this fn's contract)"
)]
unsafe fn header_word<'a>(map: *mut u8) -> &'a std::sync::atomic::AtomicUsize {
    // SAFETY: per the caller, `map` is a live page-aligned mapping of at least a usize, only accessed atomically.
    unsafe { std::sync::atomic::AtomicUsize::from_ptr(map.cast::<usize>()) }
}

impl ShmemSegment {
    pub(crate) fn base_ptr(&self) -> *mut u8 {
        self.base_addr
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Remove the name of a segment once every PE that needs it has mapped it: the mapping stays valid and the memory
    /// goes with the last unmap, so nothing is left in `/dev/shm` however the processes end.  For a posix segment the name
    /// is the `/dev/shm` object itself (any PE may remove it); for a memfd segment it is the owner's side file (removed
    /// only by the owner: an attacher has none).  A no-op for xpmem segments, and when the name is already gone.  The
    /// owner's drop removes the name again, which then finds nothing: segment names are never reused within a job.
    pub(crate) fn unlink_name(&self) {
        match &self.backing {
            Backing::Posix(shm) => {
                // SAFETY: `name` is a live NUL-terminated string; a missing name only yields an ignored error.
                unsafe { libc::shm_unlink(shm.name.as_ptr()) };
            }
            Backing::Memfd {
                side: Some(side), ..
            } => {
                OWNED_SIDE_FILES.lock().retain(|f| f != side);
                let _ = std::fs::remove_file(side);
            }
            _ => {}
        }
    }

    /// Teardown, phase one: a peer's xpmem attachment is detached and released NOW (idempotent; a no-op for every other
    /// kind of segment).  After this the segment must not be accessed.  Run on every PE, followed by a job-wide barrier,
    /// before any owner drops its segment: the kernel's `xpmem_remove` then finds no attachments left to clear.
    pub(crate) fn release_peer(&self) {
        #[cfg(feature = "enable-xpmem")]
        if let Backing::XpmemPeer {
            att,
            apid,
            released,
        } = &self.backing
        {
            if !released.swap(true, std::sync::atomic::Ordering::SeqCst) {
                // SAFETY: `att` is this peer's attachment and the `released` swap makes this the only detach of it;
                // the segment is not accessed afterwards (the caller's contract for `release_peer`, or drop).
                unsafe { lamellar_xpmem_sys::xpmem_detach(*att) };
                // SAFETY: `apid` came from `xpmem_get` and is released exactly once, after its last attachment.
                unsafe { lamellar_xpmem_sys::xpmem_release(*apid) };
            }
        }
    }
}

impl Drop for Backing {
    fn drop(&mut self) {
        #[cfg(feature = "enable-xpmem")]
        match self {
            Backing::XpmemOwner {
                map,
                map_len,
                segid,
            } => {
                // stop exporting, then free the pages (the UCX registration of this range was already dropped: `mem`
                // is declared before the segments in UcxAlloc)
                if *segid != -1 {
                    // SAFETY: `segid` is this owner's export, removed once (the backing is dropped once).
                    unsafe { lamellar_xpmem_sys::xpmem_remove(*segid) };
                }
                // SAFETY: `map`/`map_len` are the mapping `create_xpmem_segment` made; nothing uses it after drop.
                unsafe { libc::munmap((*map).cast::<libc::c_void>(), *map_len) };
            }
            Backing::XpmemPeer {
                att,
                apid,
                released,
            } => {
                if !released.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    // SAFETY: as in `release_peer`: the swap makes this the only detach and release.
                    unsafe { lamellar_xpmem_sys::xpmem_detach(*att) };
                    // SAFETY: as above.
                    unsafe { lamellar_xpmem_sys::xpmem_release(*apid) };
                }
            }
            _ => {}
        }
        if let Backing::Memfd {
            map,
            map_len,
            fd,
            side,
        } = self
        {
            // SAFETY: `map`/`map_len` are the mapping `attach_memfd` made; nothing uses it after drop.
            unsafe { libc::munmap((*map).cast::<libc::c_void>(), *map_len) };
            if let Some(fd) = fd.take() {
                // SAFETY: the owner's descriptor, closed once (`take`).
                unsafe { libc::close(fd) };
            }
            if let Some(side) = side.take() {
                OWNED_SIDE_FILES.lock().retain(|f| f != &side);
                let _ = std::fs::remove_file(side);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Xpmem,
    Memfd,
    Posix,
    /// no explicit choice and no xpmem: posix when the segment fits in `/dev/shm`, else memfd (per segment)
    Auto,
}

static PES_ON_NODE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Record how many PEs of the job run on this node (the lamellae call this once when they work out their same-node PEs).
/// Until it is known (0) no segment is considered to fit in `/dev/shm`.
pub(crate) fn set_pes_on_node(n: usize) {
    PES_ON_NODE.store(n, std::sync::atomic::Ordering::Relaxed);
}

/// Capacity of the `/dev/shm` tmpfs in bytes (0 when it cannot be read).
fn dev_shm_capacity() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        // SAFETY: an all-zero bit pattern is a valid value for the plain-data C struct `libc::statvfs`.
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: the path is a NUL-terminated literal and `st` a valid, exclusively borrowed `statvfs`.
        if unsafe { libc::statvfs(c"/dev/shm".as_ptr(), &raw mut st) } == 0 {
            (st.f_blocks as usize).saturating_mul(st.f_frsize as usize)
        } else {
            0
        }
    })
}

/// True when a posix segment of `size` bytes can be used: all PEs of the node together stay within three quarters of the
/// `/dev/shm` capacity (the rest is left for the node's other segments).  Depends only on `size`, the PEs per node and the
/// tmpfs capacity -- the same for every PE of the node -- so the owner and the attachers pick the same backing.
fn posix_fits(size: usize) -> bool {
    let pes = PES_ON_NODE.load(std::sync::atomic::Ordering::Relaxed);
    let cap = dev_shm_capacity();
    pes > 0 && cap > 0 && size.saturating_mul(pes) <= cap / 4 * 3
}

#[cfg(feature = "enable-xpmem")]
fn xpmem_usable() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/xpmem")
        .is_ok()
        // SAFETY: `xpmem_version` takes no arguments and reports failure as a negative value.
        && unsafe { lamellar_xpmem_sys::xpmem_version() } >= 0
}

/// `LAMELLAR_ON_NODE_SHM_BACKING` = `xpmem` | `memfd` | `posix`; unset: xpmem when built with `enable-xpmem` and usable
/// on this node, else `Auto` (posix where it fits in `/dev/shm`, memfd otherwise).  An explicit but unusable `xpmem` falls
/// back to `Auto` with a warning.
fn backing_kind() -> Kind {
    static KIND: std::sync::OnceLock<Kind> = std::sync::OnceLock::new();
    *KIND.get_or_init(|| {
        let req = std::env::var("LAMELLAR_ON_NODE_SHM_BACKING").map(|v| v.to_ascii_lowercase()).ok();
        match req.as_deref() {
            Some("posix") => Kind::Posix,
            Some("memfd") => Kind::Memfd,
            other => {
                #[cfg(feature = "enable-xpmem")]
                {
                    if xpmem_usable() {
                        return Kind::Xpmem;
                    }
                    if other == Some("xpmem") {
                        eprintln!("lamellar: LAMELLAR_ON_NODE_SHM_BACKING=xpmem but /dev/xpmem is not usable on this node; using posix/memfd");
                    }
                }
                #[cfg(not(feature = "enable-xpmem"))]
                if other == Some("xpmem") {
                    eprintln!("lamellar: LAMELLAR_ON_NODE_SHM_BACKING=xpmem but lamellar was built without the enable-xpmem feature; using posix/memfd");
                }
                Kind::Auto
            }
        }
    })
}

pub(crate) fn attach_shmem_segment(
    job_id: usize,
    size: usize,
    align: usize,
    id: &str,
    header: usize,
    create: bool,
) -> ShmemSegment {
    match backing_kind() {
        Kind::Posix => attach_posix(job_id, size, align, id, header, create),
        // (`Kind::Xpmem` only gets here for callers that cannot use xpmem, e.g. the plain shmem lamellae: same as `Auto`)
        Kind::Auto | Kind::Xpmem if posix_fits(size) => {
            attach_posix(job_id, size, align, id, header, create)
        }
        // `Kind::Xpmem` never gets here: callers check `use_xpmem()` and use `create_xpmem_segment` /
        // `attach_xpmem_peer`, which need the key exchange; this is only the memfd/posix side-file path.
        _ => attach_memfd(job_id, size, align, id, header, create),
    }
}

/// True when same-node segments use xpmem (anonymous owner memory exported with `xpmem_make`, segid carried in the
/// key-exchange token) instead of the memfd/posix side-file segments.
pub(crate) fn use_xpmem() -> bool {
    backing_kind() == Kind::Xpmem
}

#[cfg(not(feature = "enable-xpmem"))]
pub(crate) fn create_xpmem_segment(_size: usize) -> (ShmemSegment, u64) {
    unreachable!("use_xpmem() is false without the enable-xpmem feature")
}

#[cfg(not(feature = "enable-xpmem"))]
pub(crate) fn attach_xpmem_peer(_token: u64, _size: usize, _pe: usize) -> Option<ShmemSegment> {
    None
}

/// Token for a segment that could not be exported (a real segid is positive).
pub(crate) const NO_TOKEN: u64 = 0;

/// Owner: anonymous 2 MiB aligned memory (THP-eligible) exported with `xpmem_make`.  Returns the segment (its
/// `base_ptr()` is the memory to register with UCX) and the token (segid) to put in the key exchange before peers attach.
#[cfg(feature = "enable-xpmem")]
pub(crate) fn create_xpmem_segment(size: usize) -> (ShmemSegment, u64) {
    use lamellar_xpmem_sys::*;
    const HUGE: usize = 2 << 20;
    // SAFETY: `sysconf` takes a plain integer name and cannot fail for `_SC_PAGESIZE`.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let len = size.max(1).div_ceil(page) * page;
    let huge = size >= HUGE;
    let (len, align) = if huge {
        (len.div_ceil(HUGE) * HUGE, HUGE)
    } else {
        (len, 0)
    };
    // SAFETY: an anonymous private mapping at a kernel-chosen address; the result is checked below.
    let raw = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len + align,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if raw == libc::MAP_FAILED {
        panic!(
            "unable to allocate {len} bytes for an xpmem segment: {}",
            std::io::Error::last_os_error()
        );
    }
    let map = if huge {
        let start = (raw as usize).div_ceil(HUGE) * HUGE;
        // trim the alignment slack on both sides
        if start > raw as usize {
            // SAFETY: `raw..start` is the head of the mapping just made, outside the kept `start..start + len`.
            unsafe { libc::munmap(raw, start - raw as usize) };
        }
        let tail = raw as usize + len + align - (start + len);
        if tail > 0 {
            // SAFETY: the tail after `start + len` is the rest of that mapping, also outside the kept range.
            unsafe { libc::munmap((start + len) as *mut libc::c_void, tail) };
        }
        // SAFETY: `start..start + len` is mapped (kept above); `madvise` is only a hint.
        unsafe { libc::madvise(start as *mut libc::c_void, len, libc::MADV_HUGEPAGE) };
        start as *mut u8
    } else {
        raw.cast::<u8>()
    };
    // SAFETY: `map..map + len` is this process's mapping, exported for the life of the backing (removed on drop).
    let segid = unsafe {
        xpmem_make(
            map.cast(),
            len,
            XPMEM_PERMIT_MODE as i32,
            0o600usize as *mut _,
        )
    };
    let token = if segid == -1 {
        eprintln!(
            "lamellar: xpmem_make failed ({}); same-node peers will use UCX for this PE",
            std::io::Error::last_os_error()
        );
        NO_TOKEN
    } else {
        segid as u64
    };
    let seg = ShmemSegment {
        base_addr: map,
        backing: Backing::XpmemOwner {
            map,
            map_len: len,
            segid,
        },
        len: size,
    };
    (seg, token)
}

/// Peer: `xpmem_get` + `xpmem_attach` the owner's whole (page rounded) range from the token it published.  The owner's
/// base is 2 MiB (>= 2 MiB segments) or page aligned, so the attached address is the owner's base.
/// `Err` (and the caller treats that PE as not on-node) when the owner could not export or get/attach fails; logs one
/// warning per owning PE `pe`.
#[cfg(feature = "enable-xpmem")]
pub(crate) fn attach_xpmem_peer(token: u64, size: usize, pe: usize) -> Option<ShmemSegment> {
    match try_attach_xpmem(token, size) {
        Ok(seg) => Some(seg),
        Err(e) => {
            static WARNED: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
            let mut w = WARNED.lock().unwrap();
            if !w.contains(&pe) {
                w.push(pe);
                eprintln!(
                    "lamellar: xpmem attach to PE {pe} failed ({e}); reaching it through UCX"
                );
            }
            None
        }
    }
}

#[cfg(feature = "enable-xpmem")]
fn try_attach_xpmem(token: u64, size: usize) -> Result<ShmemSegment, String> {
    use lamellar_xpmem_sys::*;
    const HUGE: usize = 2 << 20;
    if token == NO_TOKEN {
        return Err("owner could not xpmem_make its segment".to_string());
    }
    let segid = token as i64;
    // SAFETY: `sysconf` takes a plain integer name and cannot fail for `_SC_PAGESIZE`.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let mut len = size.max(1).div_ceil(page) * page;
    if size >= HUGE {
        len = len.div_ceil(HUGE) * HUGE; // the owner rounds its mapping up to 2 MiB
    }
    let err = || std::io::Error::last_os_error().to_string();
    // SAFETY: plain integer arguments; the result is checked.
    let apid = unsafe {
        xpmem_get(
            segid,
            XPMEM_RDWR as i32,
            XPMEM_PERMIT_MODE as i32,
            std::ptr::null_mut(),
        )
    };
    if apid == -1 {
        return Err(format!("xpmem_get: {}", err()));
    }
    // SAFETY: `apid` is a live access permit; the kernel picks the address; the result is checked.
    let att = unsafe { xpmem_attach(xpmem_addr { apid, offset: 0 }, len, std::ptr::null_mut()) };
    if att as isize == -1 {
        let e = err();
        // SAFETY: `apid` has no attachment and is not used again.
        unsafe { xpmem_release(apid) };
        return Err(format!("xpmem_attach: {e}"));
    }
    Ok(ShmemSegment {
        base_addr: att.cast::<u8>(),
        backing: Backing::XpmemPeer {
            att,
            apid,
            released: Default::default(),
        },
        len: size,
    })
}

/// A memfd segment regardless of the backing choice: its attachers close the descriptor right after mapping (a posix
/// segment keeps one open per attacher for as long as it lives, which per-PE layouts -- one segment per PE per
/// allocation -- would multiply by the PEs of the node and run into RLIMIT_NOFILE).
pub(crate) fn attach_memfd_segment(
    job_id: usize,
    size: usize,
    align: usize,
    id: &str,
    header: usize,
    create: bool,
) -> ShmemSegment {
    attach_memfd(job_id, size, align, id, header, create)
}

/// Bytes between the segment's header word and its data, so that the data starts at a multiple of `align`.
///
/// Segments are mapped at a page boundary, so the data address is `header + padding` past an address that is a multiple
/// of every power-of-two alignment up to the page size. (The padding used to be `header % align`, which gives the right
/// answer only for alignments up to 16.)
fn header_padding(align: usize) -> usize {
    let header = std::mem::size_of::<usize>();
    let align = align.max(1);
    (align - header % align) % align
}

fn attach_memfd(
    job_id: usize,
    size: usize,
    align: usize,
    id: &str,
    header: usize,
    create: bool,
) -> ShmemSegment {
    let padding = header_padding(align);
    let total = std::mem::size_of::<usize>() + padding + size;
    let key = format!("lamellar_{}_{}_{}", job_id, total, id);
    let side = PathBuf::from(format!("/dev/shm/{key}.memfd"));
    let map_fd = |fd: i32| -> *mut u8 {
        // SAFETY: a shared mapping of `total` bytes of the open memfd `fd` at a kernel-chosen address; checked below.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                total,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            panic!(
                "unable to map shared segment {key}: {}",
                std::io::Error::last_os_error()
            );
        }
        p.cast::<u8>()
    };

    let (map, fd, side_owned) = if create {
        let cname = std::ffi::CString::new(key.clone()).unwrap();
        // SAFETY: `cname` is a live NUL-terminated string; the result is checked.
        let fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            panic!(
                "memfd_create failed for {key}: {}",
                std::io::Error::last_os_error()
            );
        }
        // SAFETY: `fd` is the memfd just created.
        if unsafe { libc::ftruncate(fd, total as libc::off_t) } != 0 {
            panic!(
                "ftruncate of memfd {key} to {total} bytes failed: {}",
                std::io::Error::last_os_error()
            );
        }
        let map = map_fd(fd);
        // SAFETY: `map` is the start of the `total`-byte mapping just made, kept by the backing.
        unsafe { header_word(map) }.store(header, std::sync::atomic::Ordering::Release);
        // publish only after the header is in place; write then rename so that readers never see a partial file
        let tmp = PathBuf::from(format!("{}.tmp", side.display()));
        std::fs::write(&tmp, format!("{} {}\n", std::process::id(), fd))
            .unwrap_or_else(|e| panic!("unable to write side file {:?}: {e}", tmp));
        std::fs::rename(&tmp, &side)
            .unwrap_or_else(|e| panic!("unable to publish {:?}: {e}", side));
        OWNED_SIDE_FILES.lock().push(side.clone());
        (map, Some(fd), Some(side))
    } else {
        let start = std::time::Instant::now();
        let (pid, fd): (u32, i32) = loop {
            if let Ok(s) = std::fs::read_to_string(&side) {
                let mut it = s.split_whitespace();
                if let (Some(p), Some(f)) = (it.next(), it.next())
                    && let (Ok(p), Ok(f)) = (p.parse(), f.parse())
                {
                    break (p, f);
                }
            }
            if start.elapsed().as_secs() > 120 {
                panic!(
                    "timed out waiting for the owner of shared segment {key} to publish {:?}",
                    side
                );
            }
            std::thread::sleep(std::time::Duration::from_micros(200));
        };
        let path = format!("/proc/{pid}/fd/{fd}");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap_or_else(|e| panic!("unable to open {path} (segment {key}): {e}"));
        let map = map_fd(file.as_raw_fd());
        (map, None, None) // `file` is closed here; the mapping keeps the memory alive
    };

    // SAFETY: `map` is the start of the `total`-byte mapping, kept by the backing below.
    let word = unsafe { header_word(map) };
    while word.load(std::sync::atomic::Ordering::Acquire) != header {
        std::thread::yield_now();
    }
    // SAFETY: `size_of::<usize>() + padding <= total`, so this stays inside the mapping.
    let base_addr = unsafe { map.add(std::mem::size_of::<usize>() + padding) };
    ShmemSegment {
        base_addr,
        backing: Backing::Memfd {
            map,
            map_len: total,
            fd,
            side: side_owned,
        },
        len: size,
    }
}

/// A POSIX shared-memory object (`/dev/shm/<name>`) mapped into this process: `shm_open` + `ftruncate` (creator) or
/// `fstat` (attacher) + `mmap(MAP_SHARED)`. The descriptor stays open for the life of the mapping (the start-up sweep
/// relies on every live segment being held, see `shm_sweep`). Drop unmaps, removes the name when this process created
/// it (`owner`), and closes the descriptor.
struct PosixShm {
    name: std::ffi::CString,
    /// -1 once closed (never seen by users: only during construction failures)
    fd: libc::c_int,
    /// null until mapped
    map: *mut u8,
    map_len: usize,
    owner: bool,
}

/// Why `PosixShm::create` failed.
enum CreateError {
    /// the name exists (`O_EXCL`)
    Exists,
    Os(String),
}

/// Why `PosixShm::open` failed. Both are retried by `attach_posix` while it waits for the creator.
enum OpenError {
    /// the name is missing, or the object behind it is not ours (`check_shm_fd_is_ours`)
    Refused(String),
    /// the object is ours but not usable yet (not sized by its creator) or could not be mapped
    Map(String),
}

impl PosixShm {
    fn cname(name: &str) -> Result<std::ffi::CString, String> {
        std::ffi::CString::new(name).map_err(|e| format!("bad segment name: {e}"))
    }

    /// Map the open descriptor `self.fd` (`self.map_len` bytes, shared, read/write).
    fn map(&mut self) -> Result<(), String> {
        // SAFETY: a shared mapping of `map_len` bytes of the open descriptor `fd` at a kernel-chosen address; the
        // result is checked.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                self.map_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                self.fd,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(format!("mmap: {}", std::io::Error::last_os_error()));
        }
        self.map = p.cast::<u8>();
        Ok(())
    }

    /// Create `name` exclusively with mode 0600 and `size` bytes, and map it. On failure nothing is left behind (the
    /// partly built object is dropped, which removes the name it created).
    fn create(name: &str, size: usize) -> Result<PosixShm, CreateError> {
        let cname = Self::cname(name).map_err(CreateError::Os)?;
        // SAFETY: `cname` is a live NUL-terminated string; flags and mode are plain integers; the result is checked.
        let fd = unsafe {
            libc::shm_open(
                cname.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                0o600 as libc::mode_t,
            )
        };
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            return Err(if e.raw_os_error() == Some(libc::EEXIST) {
                CreateError::Exists
            } else {
                CreateError::Os(format!("shm_open: {e}"))
            });
        }
        let mut shm = PosixShm {
            name: cname,
            fd,
            map: std::ptr::null_mut(),
            map_len: size,
            owner: true,
        };
        // The creation mode is filtered by the umask; set it explicitly so that the attachers' 0600 check
        // (`check_shm_fd_is_ours`) holds whatever the umask is. `fchmod` is not subject to the umask.
        // SAFETY: `fd` is the descriptor just opened, owned by `shm`.
        if unsafe { libc::fchmod(fd, 0o600) } != 0 {
            return Err(CreateError::Os(format!(
                "fchmod: {}",
                std::io::Error::last_os_error()
            )));
        }
        let len = libc::off_t::try_from(size)
            .map_err(|_| CreateError::Os(format!("segment size {size} does not fit in off_t")))?;
        // SAFETY: `fd` is the descriptor just opened, owned by `shm`.
        if unsafe { libc::ftruncate(fd, len) } != 0 {
            return Err(CreateError::Os(format!(
                "ftruncate to {size} bytes: {}",
                std::io::Error::last_os_error()
            )));
        }
        shm.map().map_err(CreateError::Os)?;
        Ok(shm)
    }

    /// Open the existing object `name` read/write, check on the opened descriptor that it is ours (owner uid, mode
    /// 0600) and at least `min_len` bytes, and map all of it.
    fn open(name: &str, min_len: usize) -> Result<PosixShm, OpenError> {
        let cname = Self::cname(name).map_err(OpenError::Refused)?;
        // SAFETY: `cname` is a live NUL-terminated string; flags and mode are plain integers; the result is checked.
        let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDWR, 0) };
        if fd < 0 {
            return Err(OpenError::Refused(format!(
                "shm_open({name}) for the ownership check failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let mut shm = PosixShm {
            name: cname,
            fd,
            map: std::ptr::null_mut(),
            map_len: 0,
            owner: false,
        };
        let size = check_shm_fd_is_ours(fd, name).map_err(OpenError::Refused)?;
        if size < min_len {
            // created but not sized yet (the creator's `ftruncate` comes after its `shm_open`)
            return Err(OpenError::Map(format!(
                "segment {name} is {size} bytes, expected {min_len}"
            )));
        }
        shm.map_len = size;
        shm.map().map_err(OpenError::Map)?;
        Ok(shm)
    }

    fn as_ptr(&self) -> *mut u8 {
        self.map
    }
}

impl Drop for PosixShm {
    fn drop(&mut self) {
        if !self.map.is_null() {
            // SAFETY: `map`/`map_len` are the mapping `PosixShm::map` made; nothing uses it after drop.
            unsafe { libc::munmap(self.map.cast::<libc::c_void>(), self.map_len) };
        }
        if self.owner {
            // SAFETY: `name` is a live NUL-terminated string; a name already removed (`unlink_name`) only yields an
            // ignored error.
            unsafe { libc::shm_unlink(self.name.as_ptr()) };
        }
        if self.fd >= 0 {
            // SAFETY: the descriptor this object owns, closed once (here).
            unsafe { libc::close(self.fd) };
        }
    }
}

/// Check that the open `/dev/shm` object `fd` (named `name`, for messages) is ours: owned by this process's
/// effective uid and mode 0600, which is what `PosixShm::create` makes. Returns its size in bytes; `Err(reason)`
/// otherwise.
///
/// Why this exists (review finding NET-2): segment names are predictable (`lamellar_<job>_<size>_<id>`), so
/// another local user can pre-create one with mode 0666. The old attach path then opened it and treated it as
/// job memory, which gave that user read/write access to the heap and its inline reference counts. The check is
/// made on the descriptor that is then mapped, so the object cannot be replaced between the check and the map.
fn check_shm_fd_is_ours(fd: libc::c_int, name: &str) -> Result<usize, String> {
    // SAFETY: an all-zero bit pattern is a valid value for the plain-data C struct `libc::stat`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is an open descriptor (the caller's) and `&mut st` is a valid, exclusively borrowed `stat`.
    if unsafe { libc::fstat(fd, &raw mut st) } != 0 {
        return Err(format!(
            "fstat({name}) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    let me = unsafe { libc::geteuid() };
    if st.st_uid != me {
        return Err(format!(
            "segment {name} is owned by uid {} but this process runs as uid {me}",
            st.st_uid
        ));
    }
    let mode = st.st_mode & 0o777;
    if mode != 0o600 {
        return Err(format!(
            "segment {name} has mode {mode:o}; a Lamellar segment is created with mode 600"
        ));
    }
    Ok(usize::try_from(st.st_size).unwrap_or(0))
}

fn attach_posix(
    job_id: usize,
    size: usize,
    align: usize,
    id: &str,
    header: usize,
    create: bool,
) -> ShmemSegment {
    let padding = header_padding(align);
    let shmem_size = std::mem::size_of::<usize>() + padding + size;
    let shmem_id =
        "lamellar_".to_owned() + &job_id.to_string() + "_" + &shmem_size.to_string() + "_" + id;

    let shmem = if create {
        // The creator never opens a pre-existing object under its name: that object is either a stale segment from a
        // crashed run of this job id (remove it and create afresh, as the shmem lamellae's heap does) or something
        // another local user put there (which must not become job memory; see `check_shm_fd_is_ours`).
        if let Ok(cname) = std::ffi::CString::new(shmem_id.as_str()) {
            // SAFETY: `cname` is a live NUL-terminated string; a missing name only yields an ignored error.
            unsafe { libc::shm_unlink(cname.as_ptr()) };
        }
        match PosixShm::create(&shmem_id, shmem_size) {
            Ok(m) => {
                // SAFETY: `m` maps `shmem_size >= size_of::<usize>()` bytes at a page boundary and lives in the
                // returned segment.
                unsafe { header_word(m.as_ptr()) }
                    .store(header, std::sync::atomic::Ordering::Release);
                m
            }
            Err(CreateError::Exists) => panic!(
                "unable to create shared memory {shmem_id}: the name exists and could not be removed; either another \
                 process is creating segment {id} of job {job_id} at the same time (several processes claim the same \
                 PE?) or another user holds the name"
            ),
            Err(CreateError::Os(e)) => panic!("unable to create shared memory {shmem_id:?}: {e}"),
        }
    } else {
        // Attachers wait for the creator (the memfd path waits the same way for its side file); a name that is present
        // but not ours is an error, not something to use. The ownership check is made on the descriptor that is
        // mapped (`PosixShm::open`), so there is no window in which another user's object could be swapped in.
        let start = std::time::Instant::now();
        loop {
            match PosixShm::open(&shmem_id, shmem_size) {
                Ok(m) => break m,
                // not published yet (or not ours, or not sized yet); the final verdict is given when the wait runs out
                Err(_) if start.elapsed().as_secs() < 120 => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(OpenError::Refused(why)) => panic!(
                    "refusing to attach shared memory {shmem_id} after {:?}: {why}",
                    start.elapsed()
                ),
                Err(OpenError::Map(e)) => panic!(
                    "unable to open shared memory {shmem_id:?} after {:?}: {e} (the creating PE has not published it)",
                    start.elapsed()
                ),
            }
        }
    };

    // SAFETY: `shmem` maps at least `shmem_size` bytes at a page boundary and moves into the returned segment.
    let word = unsafe { header_word(shmem.as_ptr()) };
    while word.load(std::sync::atomic::Ordering::Acquire) != header {
        std::thread::yield_now();
    }

    // SAFETY: `size_of::<usize>() + padding <= shmem_size`, so this stays inside the mapping.
    let base_addr = unsafe { shmem.as_ptr().add(std::mem::size_of::<usize>() + padding) };

    ShmemSegment {
        base_addr,
        backing: Backing::Posix(shmem),
        len: size,
    }
}

/// After the backend's key exchange: attach the segments exported by the same-node PEs (their segids are in `tokens`,
/// indexed by PE).  A peer that cannot be attached stays `None` and is reached through the network library.
pub(crate) fn attach_xpmem_peers(
    bases: &mut [Option<usize>],
    segments: &mut [Option<std::sync::Arc<ShmemSegment>>],
    same_node_pes: &[bool],
    tokens: &[u64],
    size: usize,
    my_pe: usize,
) {
    for (pe, is_same_node) in same_node_pes.iter().enumerate() {
        if !*is_same_node || pe == my_pe {
            continue;
        }
        if let Some(segment) = attach_xpmem_peer(tokens[pe], size, pe) {
            bases[pe] = Some(segment.base_ptr() as usize);
            segments[pe] = Some(std::sync::Arc::new(segment));
        }
    }
}

#[cfg(test)]
mod posix_ownership_tests {
    //! The ownership check behind S-1 / NET-2, and the `PosixShm` wrapper's create/open/drop rules. These create real
    //! `/dev/shm` objects under test-only names (removed again at the end), so they need a writable `/dev/shm`; they
    //! do not need a launcher or more than one process.
    use super::{CreateError, OpenError, PosixShm, check_shm_fd_is_ours};

    fn shm_create(name: &str, mode: libc::mode_t) -> i32 {
        let cname = std::ffi::CString::new(name).unwrap();
        // SAFETY: `cname` is a live NUL-terminated string; the result is checked by the caller.
        let fd = unsafe {
            libc::shm_open(
                cname.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                mode,
            )
        };
        // The process umask strips bits from the creation mode (a 0666 request becomes 0644), so set the mode
        // explicitly; `fchmod` is not subject to the umask. Changing the umask around `shm_open` instead raced with
        // the other tests in this binary, which run on parallel threads and share the process-wide mask.
        // SAFETY: `fd` is checked to be an open descriptor before use; `fchmod` touches only that object.
        if fd >= 0 && unsafe { libc::fchmod(fd, mode) } != 0 {
            panic!("fchmod failed: {}", std::io::Error::last_os_error());
        }
        fd
    }

    fn shm_remove(name: &str) {
        let cname = std::ffi::CString::new(name).unwrap();
        // SAFETY: `cname` is a live NUL-terminated string; a missing name only yields an ignored error.
        unsafe { libc::shm_unlink(cname.as_ptr()) };
    }

    fn shm_exists(name: &str) -> bool {
        std::path::Path::new("/dev/shm").join(name).exists()
    }

    /// The ownership check on a descriptor opened read-only by name (what `PosixShm::open` does with its own).
    fn check(name: &str) -> Result<usize, String> {
        let cname = std::ffi::CString::new(name).unwrap();
        // SAFETY: `cname` is a live NUL-terminated string; the result is checked.
        let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDONLY, 0) };
        if fd < 0 {
            return Err(format!(
                "shm_open({name}) failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let r = check_shm_fd_is_ours(fd, name);
        // SAFETY: `fd` is the open descriptor just returned, not used again.
        unsafe { libc::close(fd) };
        r
    }

    #[test]
    fn our_own_0600_segment_is_accepted() {
        let name = format!("lamellar_test_s1_ok_{}", std::process::id());
        shm_remove(&name);
        let fd = shm_create(&name, 0o600);
        assert!(
            fd >= 0,
            "shm_open failed: {}",
            std::io::Error::last_os_error()
        );
        let result = check(&name);
        // SAFETY: `fd` is the open descriptor from `shm_create`, not used again.
        unsafe { libc::close(fd) };
        shm_remove(&name);
        assert!(result.is_ok(), "own 0600 segment rejected: {result:?}");
    }

    /// NET-2: an object with mode 0666 is what another local user would plant to get at the job's memory. Even
    /// when it happens to be ours (the only case a single-user test can build), the mode alone must reject it.
    #[test]
    fn a_world_writable_segment_is_rejected() {
        let name = format!("lamellar_test_s1_bad_{}", std::process::id());
        shm_remove(&name);
        let fd = shm_create(&name, 0o666);
        assert!(
            fd >= 0,
            "shm_open failed: {}",
            std::io::Error::last_os_error()
        );
        let result = check(&name);
        let opened = PosixShm::open(&name, 0);
        // SAFETY: `fd` is the open descriptor from `shm_create`, not used again.
        unsafe { libc::close(fd) };
        let why = result.expect_err("a mode-0666 segment must not pass the ownership check");
        assert!(why.contains("mode 666"), "unexpected reason: {why}");
        match opened {
            Err(OpenError::Refused(why)) => {
                assert!(why.contains("mode 666"), "unexpected reason: {why}")
            }
            Err(OpenError::Map(e)) => panic!("expected a refusal, got a map error: {e}"),
            Ok(_) => panic!("a mode-0666 segment must not be attached"),
        }
        // the refused attacher does not remove the name (it is not the owner)
        assert!(shm_exists(&name));
        shm_remove(&name);
    }

    #[test]
    fn a_missing_segment_is_an_error_not_a_panic() {
        let name = format!("lamellar_test_s1_missing_{}", std::process::id());
        shm_remove(&name);
        match PosixShm::open(&name, 8) {
            Err(OpenError::Refused(why)) => {
                assert!(why.contains("shm_open"), "unexpected reason: {why}")
            }
            Err(OpenError::Map(e)) => panic!("expected a refusal, got a map error: {e}"),
            Ok(_) => panic!("missing object must be Err"),
        }
    }

    /// The creator makes a 0600 object of the requested size; an attacher maps the same memory; only the creator's
    /// drop removes the name, and an attacher's mapping outlives the name.
    #[test]
    fn create_open_share_memory_and_only_the_owner_unlinks() {
        let name = format!("lamellar_test_shm1_rt_{}", std::process::id());
        shm_remove(&name);
        let owner = PosixShm::create(&name, 4096 + 8).ok().expect("create");
        assert_eq!(
            check(&name),
            Ok(4096 + 8),
            "0600 object of the requested size"
        );
        let peer = PosixShm::open(&name, 4096 + 8).ok().expect("open");
        // SAFETY: both map at least 4104 bytes of the same object; this test is the only user.
        unsafe {
            owner.as_ptr().add(4100).write(0x5a);
            assert_eq!(peer.as_ptr().add(4100).read(), 0x5a);
        }
        // a second exclusive create of the same name fails as `Exists`
        assert!(matches!(
            PosixShm::create(&name, 16),
            Err(CreateError::Exists)
        ));
        drop(peer);
        assert!(
            shm_exists(&name),
            "an attacher's drop must not remove the name"
        );
        let peer = PosixShm::open(&name, 16).ok().expect("reopen");
        drop(owner);
        assert!(!shm_exists(&name), "the creator's drop removes the name");
        // SAFETY: `peer` still maps the object; the memory lives until its last mapping goes.
        assert_eq!(unsafe { peer.as_ptr().add(4100).read() }, 0x5a);
    }

    /// An object that exists but is not sized yet (between the creator's `shm_open` and `ftruncate`) is "not ready",
    /// which the attacher retries, not a refusal.
    #[test]
    fn an_unsized_segment_is_not_ready() {
        let name = format!("lamellar_test_shm1_unsized_{}", std::process::id());
        shm_remove(&name);
        let fd = shm_create(&name, 0o600);
        assert!(fd >= 0);
        let r = PosixShm::open(&name, 8);
        // SAFETY: `fd` is the open descriptor from `shm_create`, not used again.
        unsafe { libc::close(fd) };
        shm_remove(&name);
        match r {
            Err(OpenError::Map(e)) => assert!(e.contains("0 bytes"), "unexpected reason: {e}"),
            Err(OpenError::Refused(why)) => panic!("expected not-ready, got a refusal: {why}"),
            Ok(_) => panic!("an unsized object must not be attached"),
        }
    }
}

#[cfg(test)]
mod header_padding_tests {
    use super::header_padding;

    #[test]
    fn data_starts_at_a_multiple_of_the_alignment() {
        let header = std::mem::size_of::<usize>();
        for align in [1usize, 2, 4, 8, 16, 32, 64, 128, 256, 4096] {
            let padding = header_padding(align);
            assert_eq!((header + padding) % align, 0, "align {align}");
            assert!(
                padding < align.max(1),
                "align {align}: padding {padding} wastes a whole alignment unit"
            );
        }
    }

    #[test]
    fn small_alignments_need_no_padding() {
        assert_eq!(header_padding(1), 0);
        assert_eq!(header_padding(8), 0);
        assert_eq!(header_padding(16), 8);
        assert_eq!(header_padding(64), 56);
    }
}
