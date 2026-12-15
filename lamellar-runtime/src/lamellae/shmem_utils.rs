use shared_memory::{Shmem, ShmemConf, ShmemError};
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
    Posix(#[allow(dead_code)] Shmem),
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
                if let Ok(name) = std::ffi::CString::new(shm.get_os_id()) {
                    // SAFETY: `name` is a live NUL-terminated string; a missing name only yields an ignored error.
                    unsafe { libc::shm_unlink(name.as_ptr()) };
                }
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
                if let (Some(p), Some(f)) = (it.next(), it.next()) {
                    if let (Ok(p), Ok(f)) = (p.parse(), f.parse()) {
                        break (p, f);
                    }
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

/// Identity of a `/dev/shm` object: device and inode. Two stats that agree on both saw the same object.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct ShmIdentity {
    dev: u64,
    ino: u64,
}

/// Open `/dev/shm` object `name` read-only and check that it is ours: owned by this process's effective uid and
/// mode 0600, which is what `ShmemConf::create` makes. The `shared_memory` crate does not expose the descriptor,
/// so the check is a second `shm_open` on the same name. Returns the object's identity when it matches, so a
/// caller that maps the name afterwards can confirm it mapped this same object; `Err(reason)` otherwise.
///
/// Why this exists (review finding NET-2): segment names are predictable (`lamellar_<job>_<size>_<id>`), so
/// another local user can pre-create one with mode 0666. The old attach path then opened it and treated it as
/// job memory, which gave that user read/write access to the heap and its inline reference counts.
fn check_posix_segment_is_ours(name: &str) -> Result<ShmIdentity, String> {
    let cname = std::ffi::CString::new(name).map_err(|e| format!("bad segment name: {e}"))?;
    // SAFETY: `cname` is a live NUL-terminated string; flags and mode are plain integers; the result is checked.
    let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDONLY, 0) };
    if fd < 0 {
        return Err(format!(
            "shm_open({name}) for the ownership check failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: an all-zero bit pattern is a valid value for the plain-data C struct `libc::stat`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is the open descriptor just returned by `shm_open` and `&mut st` is a valid, exclusively borrowed `stat`.
    let rc = unsafe { libc::fstat(fd, &raw mut st) };
    // SAFETY: `fd` is an open descriptor owned here and not used again after this close.
    unsafe { libc::close(fd) };
    if rc != 0 {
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
    Ok(ShmIdentity {
        dev: st.st_dev as u64,
        ino: st.st_ino as u64,
    })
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
        // another local user put there (which must not become job memory; see `check_posix_segment_is_ours`).
        if let Ok(cname) = std::ffi::CString::new(shmem_id.as_str()) {
            // SAFETY: `cname` is a live NUL-terminated string; a missing name only yields an ignored error.
            unsafe { libc::shm_unlink(cname.as_ptr()) };
        }
        match ShmemConf::new()
            .size(shmem_size)
            .os_id(shmem_id.clone())
            .create()
        {
            Ok(m) => {
                // SAFETY: `m` maps `shmem_size >= size_of::<usize>()` bytes at a page boundary and lives in the
                // returned segment.
                unsafe { header_word(m.as_ptr()) }
                    .store(header, std::sync::atomic::Ordering::Release);
                m
            }
            Err(ShmemError::LinkExists) | Err(ShmemError::MappingIdExists) => panic!(
                "unable to create shared memory {shmem_id}: the name exists and could not be removed; either another \
                 process is creating segment {id} of job {job_id} at the same time (several processes claim the same \
                 PE?) or another user holds the name"
            ),
            Err(e) => panic!("unable to create shared memory {shmem_id:?} {e:?}"),
        }
    } else {
        // Attachers wait for the creator (the memfd path waits the same way for its side file); a name that is present
        // but not ours is an error, not something to use.
        //
        // Check BEFORE mapping, then map, then check again and require the same device+inode. A check only after
        // the map is a time-of-check/time-of-use hole: another user plants a 0666 object, we map it, they unlink
        // their object (allowed: /dev/shm is sticky, each user may remove their own names), the creator's exclusive
        // create then succeeds, and a name-based check afterwards sees the creator's good object while we hold the
        // planted mapping. With the check first, the mapped object is one that was ours at check time, and the
        // inode comparison afterwards rejects any replacement in between (which, under the sticky bit, only our
        // own job could do - a duplicate PE recreating the segment - and that is also wrong).
        let start = std::time::Instant::now();
        loop {
            let before = match check_posix_segment_is_ours(&shmem_id) {
                Ok(identity) => identity,
                Err(_) if start.elapsed().as_secs() < 120 => {
                    // not published yet (or not ours yet); the final verdict is given when the wait runs out
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                }
                Err(why) => panic!(
                    "refusing to attach shared memory {shmem_id} after {:?}: {why}",
                    start.elapsed()
                ),
            };
            match ShmemConf::new().os_id(shmem_id.clone()).open() {
                Ok(m) => match check_posix_segment_is_ours(&shmem_id) {
                    Ok(after) if after == before => break m,
                    Ok(after) => panic!(
                        "refusing to attach shared memory {shmem_id}: the object was replaced between the ownership \
                         check and the mapping ({before:?} -> {after:?})"
                    ),
                    Err(why) => panic!("refusing to attach shared memory {shmem_id}: {why}"),
                },
                Err(ShmemError::MapOpenFailed(_)) if start.elapsed().as_secs() < 120 => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(e) => panic!(
                    "unable to open shared memory {shmem_id:?} after {:?}: {e:?} (the creating PE has not published it)",
                    start.elapsed()
                ),
            }
        }
    };

    // SAFETY: `shmem` maps `shmem_size` bytes at a page boundary and moves into the returned segment.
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
    //! The ownership check behind S-1 / NET-2. These create real `/dev/shm` objects under test-only names
    //! (removed again at the end), so they need a writable `/dev/shm`; they do not need a launcher or more
    //! than one process.
    use super::check_posix_segment_is_ours;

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
        let result = check_posix_segment_is_ours(&name);
        // SAFETY: `fd` is the open descriptor from `shm_create`, not used again.
        unsafe { libc::close(fd) };
        shm_remove(&name);
        assert!(result.is_ok(), "own 0600 segment rejected: {result:?}");
    }

    /// The attacher checks before mapping and again after, and requires the same object. A name that was unlinked
    /// and recreated in between (what the TOCTOU sequence in `attach_posix` relies on) yields a different inode.
    #[test]
    fn a_recreated_segment_has_a_different_identity() {
        let name = format!("lamellar_test_s1_ident_{}", std::process::id());
        shm_remove(&name);
        let fd1 = shm_create(&name, 0o600);
        assert!(fd1 >= 0);
        let first = check_posix_segment_is_ours(&name).expect("first object is ours");
        let again = check_posix_segment_is_ours(&name).expect("same object, second look");
        assert_eq!(first, again, "two stats of one object must agree");
        // SAFETY: `fd1` is the open descriptor from `shm_create`, not used again.
        unsafe { libc::close(fd1) };
        shm_remove(&name);
        let fd2 = shm_create(&name, 0o600);
        assert!(fd2 >= 0);
        let second = check_posix_segment_is_ours(&name).expect("recreated object is ours");
        // SAFETY: `fd2` is the open descriptor from `shm_create`, not used again.
        unsafe { libc::close(fd2) };
        shm_remove(&name);
        assert_ne!(
            first, second,
            "a recreated object must not have the same identity as the one it replaced"
        );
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
        let result = check_posix_segment_is_ours(&name);
        // SAFETY: `fd` is the open descriptor from `shm_create`, not used again.
        unsafe { libc::close(fd) };
        shm_remove(&name);
        let why = result.expect_err("a mode-0666 segment must not pass the ownership check");
        assert!(why.contains("mode 666"), "unexpected reason: {why}");
    }

    #[test]
    fn a_missing_segment_is_an_error_not_a_panic() {
        let name = format!("lamellar_test_s1_missing_{}", std::process::id());
        shm_remove(&name);
        let why = check_posix_segment_is_ours(&name).expect_err("missing object must be Err");
        assert!(why.contains("shm_open"), "unexpected reason: {why}");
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
