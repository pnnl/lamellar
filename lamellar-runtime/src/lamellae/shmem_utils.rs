use shared_memory::{Shmem, ShmemConf, ShmemError};
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;

/// How the same-node segments are backed.
///
/// * `memfd` (the fallback): every PE creates an anonymous `memfd` for each segment and publishes `<pid> <fd>` in a tiny side
///   file; the other PEs of the node open `/proc/<pid>/fd/<fd>` and map it.  The data pages are ordinary shared memory
///   charged to RAM, NOT to the size-limited `/dev/shm` tmpfs (64 PEs x 2 GiB does not fit in a 126 GB tmpfs), and they
///   disappear with the last mapping, so an aborted job leaves nothing behind but the 20-byte side files.
/// * `xpmem` (`LAMELLAR_ON_NODE_SHM_BACKING=xpmem`, the default when the `enable-xpmem` feature is on and `/dev/xpmem` works):
///   the owner allocates the segment itself as ordinary anonymous memory (2 MiB aligned, `MADV_HUGEPAGE`, so it keeps
///   THP-sized pages -- tmpfs/shmem pages are 4 KiB here), exports it with `xpmem_make` and hands the segid to the node's
///   PEs as a token in the per-allocation key exchange (no side file); peers `xpmem_get` + `xpmem_attach` it after the
///   exchange.  A peer whose get/attach fails gets `None` and reaches that PE through UCX.
/// * `posix` (`LAMELLAR_ON_NODE_SHM_BACKING=posix`): the original `shm_open` segments under `/dev/shm`.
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

pub(crate) struct ShmemSegment {
    base_addr: *mut u8,
    #[allow(dead_code)] // never read: holding the backing keeps the mapping alive
    backing: Backing,
    len: usize,
}

unsafe impl Send for ShmemSegment {}
unsafe impl Sync for ShmemSegment {}

impl ShmemSegment {
    pub(crate) fn base_ptr(&self) -> *mut u8 {
        self.base_addr
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Remove the name of a posix segment once every PE that needs it has mapped it: the mapping stays valid and the memory
    /// goes with the last unmap, so nothing is left in `/dev/shm` however the processes end.  A no-op for every other kind of
    /// segment, and when the name is already gone.
    pub(crate) fn unlink_name(&self) {
        if let Backing::Posix(shm) = &self.backing {
            if let Ok(name) = std::ffi::CString::new(shm.get_os_id()) {
                unsafe {
                    libc::shm_unlink(name.as_ptr());
                }
            }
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
                unsafe {
                    lamellar_xpmem_sys::xpmem_detach(*att);
                    lamellar_xpmem_sys::xpmem_release(*apid);
                }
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
                unsafe {
                    if *segid != -1 {
                        lamellar_xpmem_sys::xpmem_remove(*segid);
                    }
                    libc::munmap((*map).cast::<libc::c_void>(), *map_len);
                }
            }
            Backing::XpmemPeer {
                att,
                apid,
                released,
            } => {
                if !released.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    unsafe {
                        lamellar_xpmem_sys::xpmem_detach(*att);
                        lamellar_xpmem_sys::xpmem_release(*apid);
                    }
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
            unsafe {
                libc::munmap((*map).cast::<libc::c_void>(), *map_len);
                if let Some(fd) = fd.take() {
                    libc::close(fd);
                }
            }
            if let Some(side) = side.take() {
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
    *CAP.get_or_init(|| unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        let path = b"/dev/shm\0";
        if libc::statvfs(path.as_ptr().cast::<libc::c_char>(), &raw mut st) == 0 {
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
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let len = size.max(1).div_ceil(page) * page;
    let huge = size >= HUGE;
    let (len, align) = if huge {
        (len.div_ceil(HUGE) * HUGE, HUGE)
    } else {
        (len, 0)
    };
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
        unsafe {
            // trim the alignment slack on both sides
            if start > raw as usize {
                libc::munmap(raw, start - raw as usize);
            }
            let tail = raw as usize + len + align - (start + len);
            if tail > 0 {
                libc::munmap((start + len) as *mut libc::c_void, tail);
            }
            libc::madvise(start as *mut libc::c_void, len, libc::MADV_HUGEPAGE);
        }
        start as *mut u8
    } else {
        raw.cast::<u8>()
    };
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
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let mut len = size.max(1).div_ceil(page) * page;
    if size >= HUGE {
        len = len.div_ceil(HUGE) * HUGE; // the owner rounds its mapping up to 2 MiB
    }
    let err = || std::io::Error::last_os_error().to_string();
    unsafe {
        let apid = xpmem_get(
            segid,
            XPMEM_RDWR as i32,
            XPMEM_PERMIT_MODE as i32,
            std::ptr::null_mut(),
        );
        if apid == -1 {
            return Err(format!("xpmem_get: {}", err()));
        }
        let att = xpmem_attach(xpmem_addr { apid, offset: 0 }, len, std::ptr::null_mut());
        if att as isize == -1 {
            let e = err();
            xpmem_release(apid);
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
        let fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            panic!(
                "memfd_create failed for {key}: {}",
                std::io::Error::last_os_error()
            );
        }
        if unsafe { libc::ftruncate(fd, total as libc::off_t) } != 0 {
            panic!(
                "ftruncate of memfd {key} to {total} bytes failed: {}",
                std::io::Error::last_os_error()
            );
        }
        let map = map_fd(fd);
        unsafe {
            *map.cast::<usize>() = header;
        }
        // publish only after the header is in place; write then rename so that readers never see a partial file
        let tmp = PathBuf::from(format!("{}.tmp", side.display()));
        std::fs::write(&tmp, format!("{} {}\n", std::process::id(), fd))
            .unwrap_or_else(|e| panic!("unable to write side file {:?}: {e}", tmp));
        std::fs::rename(&tmp, &side)
            .unwrap_or_else(|e| panic!("unable to publish {:?}: {e}", side));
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

    while unsafe { std::ptr::read_volatile(map as *const usize) } != header {
        std::thread::yield_now();
    }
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

    let mut retry = 0;
    let shmem = loop {
        match ShmemConf::new()
            .size(shmem_size)
            .os_id(shmem_id.clone())
            .create()
        {
            Ok(m) => {
                if create {
                    unsafe {
                        *m.as_ptr().cast::<usize>() = header;
                    }
                }
                break Ok(m);
            }
            Err(ShmemError::LinkExists)
            | Err(ShmemError::MappingIdExists)
            | Err(ShmemError::MapOpenFailed(_)) => {
                match ShmemConf::new().os_id(shmem_id.clone()).open() {
                    Ok(m) => {
                        if create {
                            unsafe {
                                *m.as_ptr().cast::<usize>() = header;
                            }
                        }
                        break Ok(m);
                    }
                    Err(ShmemError::MapOpenFailed(_)) if retry < 5 => {
                        retry += 1;
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    Err(e) => break Err(e),
                }
            }
            Err(e) => break Err(e),
        }
    };

    let shmem = match shmem {
        Ok(m) => m,
        Err(e) => panic!("unable to create shared memory {:?} {:?}", shmem_id, e),
    };

    while unsafe { *shmem.as_ptr().cast_const().cast::<usize>() } != header {
        std::thread::yield_now();
    }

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
