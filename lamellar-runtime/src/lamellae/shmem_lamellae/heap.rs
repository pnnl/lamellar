//! Symmetric heap at a universal virtual address (shmem M1).
//!
//! Every PE maps every other PE's backing file at the *same* virtual address, so a
//! shared byte has one address in every process:
//!
//! ```text
//!   base + pe * REGION  ..  base + (pe + 1) * REGION   <- PE `pe`'s region (sparse tmpfs file)
//! ```
//!
//! Address translation between PEs is pure arithmetic (`pe_of`, `translate`), there are
//! no per-allocation segments and no lookup tables on the hot path.
//!
//! Collective allocations are symmetric: one offset, valid in every region, is handed out
//! by an offset allocator living in a small control segment (`/lamellar_{job}_ctl`)
//! behind a cross-process lock. The team leader allocates and publishes the offset to each
//! member through a per-(leader, member) slot.
//!
//! Backing (`LAMELLAR_ON_NODE_SHM_BACKING`: `xpmem`, else tmpfs, the default): with `xpmem` each PE's
//! region is instead ordinary anonymous memory (THP-eligible, not charged to /dev/shm) exported
//! with `xpmem_make` over the whole region; every other PE `xpmem_get` + `xpmem_attach`es it at
//! exactly `base + pe * REGION`. Any failure on any PE makes the whole job fall back to tmpfs.
//! The segids travel through the control segment. See `xpmem_init` and `Drop` for the
//! kernel-module semantics relied on.
//!
//! All shm names are unlinked during init, as soon as every PE has mapped them (the control
//! segment after the first barrier, the region files after the last), so nothing is left in
//! `/dev/shm` if a PE is killed after init.

use std::ffi::CString;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crossbeam_utils::CachePadded;
use tracing::{debug, info, trace};

// MAP_FIXED_NOREPLACE (linux >= 4.17). Older kernels treat it as a hint, so the returned
// address is always verified as well.
const MAP_FIXED_NOREPLACE: libc::c_int = 0x100000;

const CTL_MAGIC: u64 = 0x4c41_4d5f_5348_4f50; // "LAM_SHOP"
const MAX_MAP_ATTEMPTS: usize = 16;
// fixed-candidate scan range for the shared VA window (x86-64 47-bit user VA; the top TiBs hold
// the stack + randomized top-down mmap base, the bottom holds the binary/brk under legacy layout)
const VA_TOP: usize = 0x7e00_0000_0000;
const VA_BOTTOM: usize = 1 << 40;
const SCAN_STEP: usize = 64 << 30;
const MAX_FREE: usize = 1024;
const MAX_PENDING: usize = 1024;
const WINDOW_ALIGN: usize = 1 << 30; // 1 GiB
const MAX_WINDOW: usize = 32 << 40; // 32 TiB of the 128 TiB x86-64 user VA (a 64 TiB window is not found at 64 PEs)
const DEFAULT_REGION: usize = 1 << 40; // 1 TiB
const INIT_TIMEOUT: Duration = Duration::from_secs(120);
// bound on the xpmem teardown wait for all peers to detach; on expiry the owner skips xpmem_remove/munmap
// and leaves the cleanup to process exit rather than risk blocking
#[cfg_attr(not(feature = "enable-xpmem"), allow(dead_code))]
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg_attr(not(feature = "enable-xpmem"), allow(dead_code))]
const SEG_NONE: u64 = 0; // segid slot not yet published
#[cfg_attr(not(feature = "enable-xpmem"), allow(dead_code))]
const SEG_FAILED: u64 = u64::MAX; // xpmem_make failed
const SPIN_BEFORE_YIELD: usize = 1 << 10;

pub(crate) const SMALL_GRANULE: usize = 4096;
pub(crate) const LARGE_GRANULE: usize = 2 * 1024 * 1024;

#[inline(always)]
pub(crate) fn round_up(v: usize, align: usize) -> usize {
    v.div_ceil(align) * align
}

/// Spin on `cond`, falling back to `yield_now` after a short budget.
#[inline]
pub(crate) fn spin_until(mut cond: impl FnMut() -> bool) {
    let mut spins = 0usize;
    while !cond() {
        if spins < SPIN_BEFORE_YIELD {
            std::hint::spin_loop();
            spins += 1;
        } else {
            std::thread::yield_now();
        }
    }
}

/// `spin_until` for a wait on other PEs inside a collective: past the spin budget every step runs one scheduler task when the
/// executor is single-threaded ([`crate::lamellae::comm::serve_or_yield`]), so a PE waiting here keeps serving the messages
/// that a slower PE may be waiting on before it can arrive. Do not use it while holding a lock a task could take.
#[inline]
pub(crate) fn spin_until_serving(mut cond: impl FnMut() -> bool) {
    let mut spins = 0usize;
    while !cond() {
        if spins < SPIN_BEFORE_YIELD {
            std::hint::spin_loop();
            spins += 1;
        } else {
            crate::lamellae::comm::serve_or_yield();
        }
    }
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Range {
    off: usize,
    len: usize,
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Pending {
    off: usize,
    len: usize,
    released: usize,
    num_pes: usize,
}

/// Symmetric offset allocator state; only touched while holding `CtlHeader::lock`.
#[repr(C)]
struct SymState {
    next: usize,
    limit: usize,
    free_len: usize,
    free: [Range; MAX_FREE],
    pending_len: usize,
    pending: [Pending; MAX_PENDING],
}

#[repr(C)]
struct CtlHeader {
    magic: AtomicU64,
    num_pes: AtomicUsize,
    region_shift: AtomicUsize,
    base: AtomicUsize,
    map_fail: [AtomicUsize; MAX_MAP_ATTEMPTS],
    // collective backing decision (see `ShmemHeap::new`)
    xp_want: AtomicUsize,
    xp_unusable: AtomicUsize,
    xp_attach_fail: AtomicUsize,
    xp_detached: CachePadded<AtomicUsize>,
    bar_count: CachePadded<AtomicUsize>,
    bar_gen: CachePadded<AtomicUsize>,
    lock: CachePadded<AtomicUsize>,
    sym: SymState,
}

/// Leader -> member handoff of a collective allocation's symmetric offset.
/// `seq` is written only by the leader, `ack` only by the member.
#[repr(C)]
struct AllocSlot {
    seq: AtomicU64,
    ack: AtomicU64,
    off: AtomicUsize,
    len: AtomicUsize,
}

fn ctl_len(num_pes: usize) -> usize {
    round_up(
        std::mem::size_of::<CtlHeader>()
            + num_pes * num_pes * std::mem::size_of::<CachePadded<AllocSlot>>()
            + num_pes * std::mem::size_of::<AtomicU64>(),
        SMALL_GRANULE,
    )
}

fn shm_name(job_id: usize, suffix: &str) -> CString {
    CString::new(format!("/lamellar_{job_id}_{suffix}")).unwrap()
}

fn errno_str() -> String {
    std::io::Error::last_os_error().to_string()
}

fn region_shift_for(num_pes: usize) -> u32 {
    let region = match crate::config().shmem_region {
        Some(v) => v.next_power_of_two(),
        None => {
            let fit = (MAX_WINDOW / num_pes.max(1)).max(WINDOW_ALIGN);
            // largest power of two <= fit
            let fit = 1usize << (usize::BITS - 1 - fit.leading_zeros());
            std::cmp::min(DEFAULT_REGION, fit)
        }
    };
    region.trailing_zeros()
}

/// `LAMELLAR_ON_NODE_SHM_BACKING`: true for `xpmem`; anything else (unset, or a value meant for the other backends) is the
/// tmpfs default of this backend.
fn xpmem_requested() -> bool {
    std::env::var("LAMELLAR_ON_NODE_SHM_BACKING")
        .is_ok_and(|v| v.trim().eq_ignore_ascii_case("xpmem"))
}

/// This process's xpmem state when the active backing is xpmem.
#[cfg(feature = "enable-xpmem")]
struct XpmemState {
    /// our own exported segment
    segid: i64,
    /// (pe, apid) of every peer region we attached (at `region_base(pe)`)
    peers: Vec<(usize, i64)>,
}
#[cfg(not(feature = "enable-xpmem"))]
struct XpmemState;

pub(crate) struct ShmemHeap {
    base: usize,
    region_shift: u32,
    window_len: usize,
    my_pe: usize,
    num_pes: usize,
    ctl: *mut CtlHeader,
    ctl_len: usize,
    shutting_down: AtomicBool,
    xp: Option<XpmemState>,
}

// SAFETY: `ctl` and the window are process-wide mappings that live until `Drop`; everything shared through them is
// atomic, or the `SymState` that is only touched under the cross-process `CtlHeader::lock`. The xpmem ids are plain
// integers valid in any thread of this process.
unsafe impl Send for ShmemHeap {}
// SAFETY: as for `Send`; `&ShmemHeap` methods only use atomics or the lock.
unsafe impl Sync for ShmemHeap {}

impl std::fmt::Debug for ShmemHeap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShmemHeap")
            .field("base", &format_args!("{:#x}", self.base))
            .field("region", &format_args!("{:#x}", self.region_len()))
            .field("my_pe", &self.my_pe)
            .field("num_pes", &self.num_pes)
            .finish()
    }
}

impl ShmemHeap {
    pub(crate) fn new(num_pes: usize, my_pe: usize, job_id: usize) -> ShmemHeap {
        let region_shift = region_shift_for(num_pes);
        let region_len = 1usize << region_shift;
        let window_len = region_len * num_pes;
        let ctl_len = ctl_len(num_pes);

        // SAFETY: called once per PE at start-up; `num_pes`, `job_id`, `ctl_len` and `region_shift` are derived the
        // same way on every PE (from the launcher's values and the shared config), and `ctl_len` covers a `CtlHeader`.
        let ctl = unsafe { Self::attach_ctl(num_pes, my_pe, job_id, ctl_len, region_shift) };

        // Backing decision, collective through the control segment, made before any region is
        // mapped: xpmem only if EVERY PE asked for it and found it usable. A PE that asked for
        // xpmem does not create its tmpfs file up front (the default path is unchanged).
        let want = xpmem_requested();
        let mut my_reason = String::new();
        if want {
            // SAFETY: `ctl` is the control segment `attach_ctl` just mapped and validated; it stays mapped for the
            // heap's life and the header holds only atomics, so a shared reference is fine across processes.
            let hdr = unsafe { &*ctl };
            hdr.xp_want.fetch_add(1, Ordering::AcqRel);
            if let Err(e) = Self::xpmem_available() {
                my_reason = e;
                hdr.xp_unusable.fetch_add(1, Ordering::AcqRel);
            }
        }
        let mut my_fd = if want {
            None
        } else {
            // SAFETY: once per PE, at start-up, before the first barrier (just below).
            Some(unsafe { Self::create_region_file(job_id, my_pe, region_len) })
        };

        let mut heap = ShmemHeap {
            base: 0,
            region_shift,
            window_len,
            my_pe,
            num_pes,
            ctl,
            ctl_len,
            shutting_down: AtomicBool::new(false),
            xp: None,
        };
        // every region file exists (tmpfs default) / every vote is in (xpmem requested) after this barrier
        heap.barrier();
        // the barrier lives in the control segment, so every PE has mapped it: its name is no longer needed (nobody
        // attaches later), and a PE killed from here on cannot leave it in /dev/shm
        if my_pe == 0 {
            // SAFETY: `shm_unlink` takes a NUL-terminated name, which the temporary `CString` provides for the call.
            unsafe { libc::shm_unlink(shm_name(job_id, "ctl").as_ptr()) };
        }

        let n_want = heap.hdr().xp_want.load(Ordering::Acquire);
        let n_unusable = heap.hdr().xp_unusable.load(Ordering::Acquire);
        let mut backing_xpmem = n_want == num_pes && n_unusable == 0;

        // SAFETY: `heap.ctl` is the mapping from `attach_ctl`, and every PE runs `new` collectively.
        heap.base = unsafe { heap.reserve_window() };
        if backing_xpmem {
            // SAFETY: `ctl` is mapped and `base` is the job-wide reservation just agreed; nothing else uses the window
            // yet (the heap is not shared until `new` returns).
            backing_xpmem = unsafe { heap.xpmem_init(&mut my_reason) };
            if !backing_xpmem && my_pe == 0 {
                eprintln!(
                    "lamellar shmem: LAMELLAR_ON_NODE_SHM_BACKING=xpmem failed ({}); falling back to tmpfs for all PEs",
                    if my_reason.is_empty() {
                        "an xpmem attach at the exact address failed on some PE"
                    } else {
                        &my_reason
                    }
                );
            }
        } else if n_want > 0 && my_pe == 0 {
            eprintln!(
                "lamellar shmem: LAMELLAR_ON_NODE_SHM_BACKING=xpmem requested on {n_want}/{num_pes} PEs, \
                 unusable on {n_unusable} ({}); falling back to tmpfs for all PEs",
                if my_reason.is_empty() {
                    "see other PEs"
                } else {
                    &my_reason
                }
            );
        }
        if !backing_xpmem {
            if n_want > 0 {
                // fallback: PEs that asked for xpmem skipped file creation; n_want and the xpmem_init
                // outcome are job-wide agreed, so every PE takes this branch together
                if my_fd.is_none() {
                    // SAFETY: this PE skipped creating its file (it asked for xpmem), so this is the only call, and it
                    // precedes the barrier below that every PE passes before mapping.
                    my_fd = Some(unsafe { Self::create_region_file(job_id, my_pe, region_len) });
                }
                heap.barrier();
            }
            // SAFETY: `base..base + window_len` is the PROT_NONE reservation (`xpmem_init` restores it on failure), and
            // `my_fd` is this PE's open region file, handed over to be closed.
            unsafe { heap.map_regions(job_id, my_fd.unwrap()) };
        }
        heap.barrier();

        // every PE has mapped every file: names are no longer needed
        if !backing_xpmem {
            // SAFETY: `shm_unlink` takes a NUL-terminated name, which the temporary `CString` provides for the call.
            unsafe { libc::shm_unlink(shm_name(job_id, &my_pe.to_string()).as_ptr()) };
        }
        if my_pe == 0 {
            info!(
                target: "shmem",
                "lamellar shmem: heap backing = {} (requested {}), {} PEs, region {:#x}, window {:#x}",
                if backing_xpmem { "xpmem" } else { "tmpfs" },
                if n_want > 0 { "xpmem" } else { "tmpfs" },
                num_pes,
                region_len,
                heap.base
            );
        }
        debug!(target: "shmem", "shmem heap ready: {:?}", heap);
        heap
    }

    fn xpmem_available() -> Result<(), String> {
        cfg_select! {
            feature = "enable-xpmem" => {
                if let Err(e) = std::fs::OpenOptions::new().read(true).write(true).open("/dev/xpmem") {
                    return Err(format!("cannot open /dev/xpmem: {e}"));
                }
                // SAFETY: `xpmem_version` takes no arguments and only queries the driver.
                if unsafe { lamellar_xpmem_sys::xpmem_version() } < 0 {
                    return Err("xpmem_version() failed".to_string());
                }
                Ok(())
            }
            _ => { Err("lamellar was built without the enable-xpmem feature".to_string()) }
        }
    }

    #[cfg(not(feature = "enable-xpmem"))]
    unsafe fn xpmem_init(&mut self, _reason: &mut String) -> bool {
        unreachable!("xpmem_available() is Err without the enable-xpmem feature")
    }

    /// Anonymous region + `xpmem_make` + segid exchange + exact-address attach of every peer.
    /// Collective; returns the same value on every PE. On `false` everything xpmem has been undone
    /// (peers detached, own segment removed) and the window is a bare reservation again.
    ///
    /// Kernel-module semantics relied on (hjelmn/xpmem; the module source is not vendored here, so
    /// these come from the xpmem design and the feasibility runs in perf/xpmem_va):
    ///  * `xpmem_attach(apid, off, size, vaddr)` with a free `vaddr` or one inside our PROT_NONE
    ///    reservation maps there (replacing the reservation); overlapping a live mapping gives EINVAL;
    ///  * `xpmem_make` does not pin memory, so a sparse 1 TiB region costs nothing; remote faults
    ///    get_user_pages on the owner's mm;
    ///  * `xpmem_detach(vaddr)`/munmap of an attachment only touches the attacher's mm.
    ///
    /// # Safety
    /// `self.ctl` must point to the mapped control block and `self.region_base(pe)` to this job's reserved window
    /// for every PE (as set up by `attach_ctl` and the reservation), and no other thread may use the window concurrently.
    #[cfg(feature = "enable-xpmem")]
    unsafe fn xpmem_init(&mut self, reason: &mut String) -> bool {
        use lamellar_xpmem_sys::*;
        // SAFETY: the caller guarantees `ctl` points to the live control block, which outlives `self`.
        let hdr = unsafe { &*self.ctl };
        let region_len = self.region_len();
        let me = self.my_pe;
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let mut my_fail = false;
        let mut segid: i64 = -1;

        // 1. own region: anonymous memory over our slot of the reservation
        let own = self.region_base(me);
        // SAFETY: `own..own+region_len` is this PE's slot of the window reserved for this job, so MAP_FIXED only
        // replaces our own reservation.
        let p = unsafe {
            libc::mmap(
                own as *mut libc::c_void,
                region_len,
                rw,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if p as usize != own {
            *reason = format!("anonymous mmap of own region failed: {}", errno_str());
            my_fail = true;
        } else {
            // SAFETY: the range was just mapped above; MADV_HUGEPAGE is only a hint.
            unsafe { libc::madvise(own as *mut libc::c_void, region_len, libc::MADV_HUGEPAGE) };
            // 2. export it; publish the segid (or the failure) for the peers
            // SAFETY: exports the range mapped above; the permit value is the mode word by xpmem's convention.
            segid = unsafe {
                xpmem_make(
                    own as *mut _,
                    region_len,
                    XPMEM_PERMIT_MODE as i32,
                    0o600usize as *mut _,
                )
            };
            if segid == -1 {
                *reason = format!("xpmem_make failed: {}", errno_str());
                my_fail = true;
            }
        }
        self.segid_slot(me).store(
            if my_fail { SEG_FAILED } else { segid as u64 },
            Ordering::Release,
        );
        if my_fail {
            hdr.xp_attach_fail.fetch_add(1, Ordering::AcqRel);
        }
        self.barrier_or_panic("xpmem segid exchange");

        // 3. attach every peer at exactly its universal address
        let mut peers: Vec<(usize, i64)> = Vec::new();
        if !my_fail {
            for pe in 0..self.num_pes {
                if pe == me {
                    continue;
                }
                let seg = self.segid_slot(pe).load(Ordering::Acquire);
                if seg == SEG_NONE || seg == SEG_FAILED {
                    *reason = format!("PE {pe} has no xpmem segment");
                    my_fail = true;
                    break;
                }
                // SAFETY: `seg` is a segid published by that PE; a failure is reported through the return value.
                let apid = unsafe {
                    xpmem_get(
                        seg as i64,
                        XPMEM_RDWR as i32,
                        XPMEM_PERMIT_MODE as i32,
                        std::ptr::null_mut(),
                    )
                };
                if apid == -1 {
                    *reason = format!("xpmem_get(PE {pe}): {}", errno_str());
                    my_fail = true;
                    break;
                }
                let want_addr = self.region_base(pe);
                // SAFETY: `want_addr` is the peer's slot of our reservation; attach either maps there or fails.
                let att = unsafe {
                    xpmem_attach(
                        xpmem_addr { apid, offset: 0 },
                        region_len,
                        want_addr as *mut _,
                    )
                };
                if att as isize == -1 {
                    *reason = format!("xpmem_attach(PE {pe}) at {want_addr:#x}: {}", errno_str());
                    // SAFETY: `apid` came from the successful `xpmem_get` above and is released once.
                    unsafe { xpmem_release(apid) };
                    my_fail = true;
                    break;
                }
                if att as usize != want_addr {
                    *reason = format!(
                        "xpmem_attach(PE {pe}) returned {:#x}, wanted {want_addr:#x}",
                        att as usize
                    );
                    // SAFETY: `att` is the attachment just made; it is detached once, here.
                    unsafe { xpmem_detach(att) };
                    // SAFETY: `apid` is the access permit `att` came from; released once, here.
                    unsafe { xpmem_release(apid) };
                    my_fail = true;
                    break;
                }
                peers.push((pe, apid));
            }
            if my_fail {
                hdr.xp_attach_fail.fetch_add(1, Ordering::AcqRel);
            }
        }
        self.barrier_or_panic("xpmem attach");

        if hdr.xp_attach_fail.load(Ordering::Acquire) == 0 {
            self.xp = Some(XpmemState { segid, peers });
            return true;
        }

        // 4. job-wide fallback: detach/release everything, wait until every PE has done so, only then
        // remove our own segment (never while a peer might still be attached).
        for &(pe, apid) in &peers {
            // SAFETY: `peers` only holds peers whose attachment at `region_base(pe)` succeeded above; detached once.
            unsafe { xpmem_detach(self.region_base(pe) as *mut _) };
            // SAFETY: and whose permit `apid` succeeded; released once.
            unsafe { xpmem_release(apid) };
        }
        self.barrier_or_panic("xpmem fallback detach");
        if segid != -1 {
            // SAFETY: `segid` is our own segment, and every PE has detached from it (the barrier above).
            unsafe { xpmem_remove(segid) };
        }
        false
    }

    #[expect(
        clippy::cast_ptr_alignment,
        reason = "ctl is a mapped CtlHeader (repr(C), atomics), and the header and the CachePadded slots are multiples of 8 bytes"
    )]
    #[cfg_attr(not(feature = "enable-xpmem"), allow(dead_code))]
    fn segid_slot(&self, pe: usize) -> &AtomicU64 {
        assert!(pe < self.num_pes);
        let off = std::mem::size_of::<CtlHeader>()
            + self.num_pes * self.num_pes * std::mem::size_of::<CachePadded<AllocSlot>>()
            + pe * std::mem::size_of::<AtomicU64>();
        // SAFETY: `ctl_len` covers the header, the `num_pes^2` slots and `num_pes` segids, and `pe < num_pes`, so the
        // slot lies inside the control segment.
        let p = unsafe { self.ctl.cast::<u8>().add(off) };
        // SAFETY: inside the mapped segment (above), `u64`-aligned (header and padded slots are multiples of 8),
        // mapped for the heap's life, and only accessed atomically.
        unsafe { AtomicU64::from_ptr(p.cast::<u64>()) }
    }

    /// Barrier bounded by `timeout`; false on expiry (the barrier state is then unusable).
    #[cfg_attr(not(feature = "enable-xpmem"), allow(dead_code))]
    fn barrier_timeout(&self, timeout: Duration) -> bool {
        let hdr = self.hdr();
        let generation = hdr.bar_gen.load(Ordering::Acquire);
        if hdr.bar_count.fetch_add(1, Ordering::AcqRel) + 1 == self.num_pes {
            hdr.bar_count.store(0, Ordering::Relaxed);
            hdr.bar_gen
                .store(generation.wrapping_add(1), Ordering::Release);
            return true;
        }
        let start = Instant::now();
        let mut spins = 0usize;
        while hdr.bar_gen.load(Ordering::Acquire) == generation {
            if spins < SPIN_BEFORE_YIELD {
                std::hint::spin_loop();
                spins += 1;
            } else {
                std::thread::yield_now();
                if start.elapsed() > timeout {
                    return false;
                }
            }
        }
        true
    }

    #[cfg_attr(not(feature = "enable-xpmem"), allow(dead_code))]
    fn barrier_or_panic(&self, what: &str) {
        assert!(
            self.barrier_timeout(INIT_TIMEOUT),
            "shmem: timed out in barrier ({what}) waiting for the other PEs"
        );
    }

    /// # Safety
    /// Must be called once per PE during start-up, with the same `num_pes`, `job_id`, `len` and `region_shift` on every PE; `len` must cover a `CtlHeader`.
    unsafe fn attach_ctl(
        num_pes: usize,
        my_pe: usize,
        job_id: usize,
        len: usize,
        region_shift: u32,
    ) -> *mut CtlHeader {
        let name = shm_name(job_id, "ctl");
        let fd = if my_pe == 0 {
            // SAFETY: `name` is a live NUL-terminated `CString`, so `name.as_ptr()` is a valid C string for the duration of the call; a missing name only yields an ignored error.
            unsafe { libc::shm_unlink(name.as_ptr()) }; // stale segment from a crashed run
            // SAFETY: `name` is a live NUL-terminated `CString`, so `name.as_ptr()` is a valid C string for the duration of the call; flags and mode are plain integers and the result is checked by the assert below.
            let fd = unsafe {
                libc::shm_open(
                    name.as_ptr(),
                    libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                    0o600,
                )
            };
            assert!(
                fd >= 0,
                "shm_open({name:?}) failed: {} (if this is 'File exists', several processes claim to be PE 0 of job {job_id}: \
                 the single-node lamellae take their rank from PMIx (when built with the pmi feature and LAMELLAR_NUM_PES is unset) or \
                 from LAMELLAR_PE_ID / LAMELLAR_NUM_PES / LAMELLAR_JOB_ID - start the program with a launcher that provides one of \
                 them: prterun with PMIx support, oshrun, or srun with those variables)",
                errno_str()
            );
            // SAFETY: `fd` was just returned by a successful `shm_open` (asserted above) and is still open; `ftruncate` takes only the descriptor and a length.
            let rc = unsafe { libc::ftruncate(fd, len as libc::off_t) };
            assert!(rc == 0, "ftruncate ctl failed: {}", errno_str());
            fd
        } else {
            let start = Instant::now();
            loop {
                // SAFETY: `name` is a live NUL-terminated `CString`, so `name.as_ptr()` is a valid C string for the duration of the call; the result is checked (`fd >= 0`) before use.
                let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDWR, 0o600) };
                if fd >= 0 {
                    // SAFETY: an all-zero bit pattern is a valid value for the plain-data C struct `libc::stat`.
                    let mut st: libc::stat = unsafe { std::mem::zeroed() };
                    // SAFETY: `fd` is the open descriptor just returned by `shm_open` and `&mut st` is a valid, exclusively borrowed `stat`.
                    if unsafe { libc::fstat(fd, &raw mut st) } == 0 && st.st_size as usize >= len {
                        break fd;
                    }
                    // SAFETY: `fd` is an open descriptor owned here and not used again after this close.
                    unsafe { libc::close(fd) };
                }
                assert!(
                    start.elapsed() < INIT_TIMEOUT,
                    "timed out waiting for PE0 to create {name:?}"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        // SAFETY: null hint without MAP_FIXED, so the kernel picks an unused range; `fd` is an open shm file of at least `len` bytes (PE0 truncated it, other PEs waited for `st_size >= len`) and the result is checked against MAP_FAILED below.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        assert!(ptr != libc::MAP_FAILED, "mmap ctl failed: {}", errno_str());
        // SAFETY: `fd` is an open descriptor owned here and not used again; the mapping stays valid after the close.
        unsafe { libc::close(fd) };
        let ctl = ptr.cast::<CtlHeader>();
        if my_pe == 0 {
            // SAFETY: `ctl` is the valid mapping created above, no reference to it exists yet, and PE0 is the only writer of `sym.limit`; the other PEs read it only after the Release store to `magic` below. This plain write is made before `hdr` is created so it does not overlap a live shared reference.
            unsafe { (*ctl).sym.limit = 1usize << region_shift };
        }
        // SAFETY: `ptr` is the successful (asserted) mapping of `len` bytes, page-aligned, which is assumed to be at least `size_of::<CtlHeader>()`; the zero-filled shared memory is a valid initial `CtlHeader` (atomics and plain integers).
        let hdr = unsafe { &*ctl };
        if my_pe == 0 {
            // ftruncate zero-filled everything
            hdr.num_pes.store(num_pes, Ordering::Relaxed);
            hdr.region_shift
                .store(region_shift as usize, Ordering::Relaxed);
            hdr.magic.store(CTL_MAGIC, Ordering::Release);
        } else {
            spin_until(|| hdr.magic.load(Ordering::Acquire) == CTL_MAGIC);
            assert_eq!(
                hdr.num_pes.load(Ordering::Relaxed),
                num_pes,
                "shmem: PE count mismatch with PE0"
            );
            assert_eq!(
                hdr.region_shift.load(Ordering::Relaxed),
                region_shift as usize,
                "shmem: LAMELLAR_SHMEM_REGION must be identical on all PEs"
            );
        }
        ctl
    }

    /// # Safety
    /// Must be called once per PE during start-up (before the first barrier); it only issues libc calls on names derived from `job_id`.
    unsafe fn create_region_file(job_id: usize, my_pe: usize, region_len: usize) -> libc::c_int {
        let name = shm_name(job_id, &my_pe.to_string());
        // SAFETY: `name` is a live NUL-terminated `CString`, so `name.as_ptr()` is a valid C string for the duration of the call; a missing name only yields an ignored error.
        unsafe { libc::shm_unlink(name.as_ptr()) }; // stale segment from a crashed run
        // SAFETY: `name` is a live NUL-terminated `CString`, so `name.as_ptr()` is a valid C string for the duration of the call; flags and mode are plain integers and the result is checked by the assert below.
        let fd = unsafe {
            libc::shm_open(
                name.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                0o600,
            )
        };
        assert!(fd >= 0, "shm_open({name:?}) failed: {}", errno_str());
        // sparse: only touched pages consume memory
        // SAFETY: `fd` was just returned by a successful `shm_open` (asserted above) and is still open; `ftruncate` takes only the descriptor and a length.
        let rc = unsafe { libc::ftruncate(fd, region_len as libc::off_t) };
        assert!(rc == 0, "ftruncate region failed: {}", errno_str());
        fd
    }

    /// Agree on a window base that is free in every process, and reserve it (PROT_NONE).
    ///
    /// # Safety
    /// `self.ctl` must be a valid mapping from `attach_ctl`, and every PE must call this collectively (it barriers).
    unsafe fn reserve_window(&self) -> usize {
        // SAFETY: `self.ctl` is the mapping created by `attach_ctl`, kept mapped for the life of the heap and valid as a `CtlHeader`.
        let hdr = unsafe { &*self.ctl };
        let mut last_pick = 0usize;
        for attempt in 0..MAX_MAP_ATTEMPTS {
            if self.my_pe == 0 {
                // SAFETY: `pick_base` only probes the address space with anonymous PROT_NONE mappings that it unmaps again; it has no requirements beyond the contract of this unsafe fn.
                let pick = unsafe { self.pick_base(attempt, &mut last_pick) };
                hdr.base.store(pick, Ordering::Release);
            }
            self.barrier();
            let base = hdr.base.load(Ordering::Acquire);
            // SAFETY: `reserve_at` makes an anonymous PROT_NONE MAP_FIXED_NOREPLACE mapping, which cannot replace an existing mapping.
            let ok = base != 0 && unsafe { Self::reserve_at(base, self.window_len) };
            if !ok {
                hdr.map_fail[attempt].fetch_add(1, Ordering::AcqRel);
            }
            self.barrier();
            if hdr.map_fail[attempt].load(Ordering::Acquire) == 0 {
                trace!(target: "shmem", "reserved VA window {:#x} (+{:#x}) attempt {}", base, self.window_len, attempt);
                return base;
            }
            if ok {
                // SAFETY: `base..base + window_len` is the PROT_NONE reservation made by `reserve_at` above (`ok`), which has not been unmapped or remapped since.
                unsafe { libc::munmap(base as *mut libc::c_void, self.window_len) };
            }
        }
        panic!(
            "shmem: could not find a {:#x}-byte VA window free in all {} PEs after {} attempts; \
             lower LAMELLAR_SHMEM_REGION",
            self.window_len, self.num_pes, MAX_MAP_ATTEMPTS
        );
    }

    /// # Safety
    /// Only PE 0 calls this during `reserve_window`; it creates and removes anonymous PROT_NONE probe mappings and has no other requirements.
    unsafe fn pick_base(&self, attempt: usize, last_pick: &mut usize) -> usize {
        let len = self.window_len + WINDOW_ALIGN;
        if attempt == 0 {
            // let the kernel choose; usually free everywhere
            // SAFETY: null hint, anonymous PROT_NONE mapping without MAP_FIXED, so it cannot affect existing mappings; the result is checked against MAP_FAILED.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                    -1,
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                return 0;
            }
            // SAFETY: `p` is the `len`-byte mapping just returned by `mmap` above.
            unsafe { libc::munmap(p, len) };
            *last_pick = round_up(p as usize, WINDOW_ALIGN);
            return *last_pick;
        }
        // After a collision, scan fixed candidates downward from the top of the user VA,
        // always starting a full window below the last collided pick (when it was in the
        // scan range). The kernel's own pick is useless here: under the legacy (bottom-up)
        // mmap layout it sits low, and the old "walk down from it" hint underflowed.
        let top = (VA_TOP - self.window_len) & !(WINDOW_ALIGN - 1);
        let mut cand = if attempt == 1 || *last_pick > top {
            top
        } else {
            last_pick.saturating_sub(self.window_len)
        };
        while cand >= VA_BOTTOM {
            // SAFETY: `reserve_at` makes an anonymous PROT_NONE MAP_FIXED_NOREPLACE mapping, which cannot replace an existing mapping.
            if unsafe { Self::reserve_at(cand, self.window_len) } {
                // SAFETY: `cand..cand + window_len` is the reservation just made by `reserve_at` above and not yet unmapped.
                unsafe { libc::munmap(cand as *mut libc::c_void, self.window_len) };
                *last_pick = cand;
                return cand;
            }
            cand -= SCAN_STEP;
        }
        0
    }

    /// # Safety
    /// On success the caller owns a PROT_NONE mapping of `len` bytes at `base` and must unmap it or use it; it never replaces an existing mapping.
    unsafe fn reserve_at(base: usize, len: usize) -> bool {
        // SAFETY: MAP_FIXED_NOREPLACE fails rather than replacing an existing mapping, so `base` can only be mapped if it was free; the result is checked below.
        let p = unsafe {
            libc::mmap(
                base as *mut libc::c_void,
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | MAP_FIXED_NOREPLACE,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return false;
        }
        if p as usize != base {
            // SAFETY: `p` is the `len`-byte mapping just returned by `mmap` above, at an address other than the requested `base`, which we own and discard.
            unsafe { libc::munmap(p, len) };
            return false;
        }
        true
    }

    /// Map every PE's region file over our own reservation.
    ///
    /// # Safety
    /// `self.base..self.base + window_len` must be this heap's PROT_NONE reservation, and `my_fd` an open region file owned by the caller, which is closed here.
    unsafe fn map_regions(&self, job_id: usize, my_fd: libc::c_int) {
        let region_len = self.region_len();
        for pe in 0..self.num_pes {
            let fd = if pe == self.my_pe {
                my_fd
            } else {
                let name = shm_name(job_id, &pe.to_string());
                // SAFETY: `name` is a live NUL-terminated `CString`, so `name.as_ptr()` is a valid C string for the duration of the call; the result is checked (`fd >= 0`) before use.
                let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDWR, 0o600) };
                assert!(fd >= 0, "shm_open({name:?}) failed: {}", errno_str());
                fd
            };
            let addr = self.region_base(pe);
            // MAP_FIXED is safe here: the range is our own PROT_NONE reservation
            // SAFETY: MAP_FIXED over `addr`, which lies inside this PE's own PROT_NONE window reservation (`region_base(pe)`, `region_len` bytes), so only our reservation is replaced; `fd` is an open shm file of `region_len` bytes and the result is checked } below.
            let p = unsafe {
                libc::mmap(
                    addr as *mut libc::c_void,
                    region_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_FIXED | libc::MAP_NORESERVE,
                    fd,
                    0,
                )
            };
            assert!(
                p as usize == addr,
                "mmap region of pe {pe} at {addr:#x} failed: {}",
                errno_str()
            );
            // SAFETY: `fd` is an open descriptor not used again (the caller's `my_fd` is not used after `map_regions`); the mapping stays valid after the close.
            unsafe { libc::close(fd) };
        }
        // effective when /sys/kernel/mm/transparent_hugepage/shmem_enabled is advise/always
        // SAFETY: the range is this heap's own mapped window (`base`, `window_len`); `madvise` with MADV_HUGEPAGE is only a hint.
        unsafe {
            libc::madvise(
                self.base as *mut libc::c_void,
                self.window_len,
                libc::MADV_HUGEPAGE,
            )
        };
    }

    #[inline(always)]
    pub(crate) fn region_shift(&self) -> u32 {
        self.region_shift
    }

    #[inline(always)]
    pub(crate) fn region_len(&self) -> usize {
        1usize << self.region_shift
    }

    #[inline(always)]
    pub(crate) fn region_base(&self, pe: usize) -> usize {
        self.base + (pe << self.region_shift)
    }

    /// PE owning a universal address, if it lies in the heap window.
    #[inline(always)]
    pub(crate) fn pe_of(&self, addr: usize) -> Option<usize> {
        if addr >= self.base && addr < self.base + self.window_len {
            Some((addr - self.base) >> self.region_shift)
        } else {
            None
        }
    }

    /// Address of the byte at the same region offset as `addr` (in `from`'s region) in `to`'s region.
    #[inline(always)]
    pub(crate) fn translate(&self, addr: usize, from: usize, to: usize) -> usize {
        addr - (from << self.region_shift) + (to << self.region_shift)
    }

    pub(crate) fn set_shutting_down(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    fn hdr(&self) -> &CtlHeader {
        // SAFETY: `ctl` is the validated control segment, mapped until `Drop`; the header's fields are atomics, except
        // `sym`, which is only reached through `lock()`.
        unsafe { &*self.ctl }
    }

    fn slot(&self, leader: usize, member: usize) -> &AllocSlot {
        assert!(leader < self.num_pes && member < self.num_pes);
        // SAFETY: the slot table follows the header inside `ctl_len` (see `ctl_len`).
        let slots = unsafe { self.ctl.cast::<u8>().add(std::mem::size_of::<CtlHeader>()) }
            .cast::<CachePadded<AllocSlot>>()
            .cast_const();
        // SAFETY: `leader * num_pes + member < num_pes^2` (asserted), so this is inside the table.
        let slot = unsafe { slots.add(leader * self.num_pes + member) };
        // SAFETY: a mapped, all-atomic `AllocSlot`, aligned: the segment is page-aligned and `CtlHeader` contains
        // `CachePadded` fields, so its size is a multiple of `CachePadded`'s alignment.
        unsafe { &*slot }
    }

    /// Central sense-reversing (generation) barrier across all PEs.
    // TODO(M5): dissemination barrier
    pub(crate) fn barrier(&self) {
        let hdr = self.hdr();
        let generation = hdr.bar_gen.load(Ordering::Acquire);
        if hdr.bar_count.fetch_add(1, Ordering::AcqRel) + 1 == self.num_pes {
            hdr.bar_count.store(0, Ordering::Relaxed);
            hdr.bar_gen
                .store(generation.wrapping_add(1), Ordering::Release);
        } else {
            spin_until_serving(|| hdr.bar_gen.load(Ordering::Acquire) != generation);
        }
    }

    fn lock(&self) -> CtlGuard<'_> {
        let lock = &self.hdr().lock;
        spin_until(|| {
            lock.load(Ordering::Relaxed) == 0
                && lock
                    .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
        });
        CtlGuard {
            heap: self,
            // SAFETY: the cross-process lock was just taken, so this is the only reference to `sym` in any PE until
            // the guard drops (Release); `sym` is plain integers, valid in any bit pattern a peer left.
            sym: unsafe { &mut (*self.ctl).sym },
        }
    }

    /// Obtain a symmetric offset for a collective allocation of `len` bytes per PE over `pes`
    /// (`pes[my_idx] == my_pe`). Collective: every PE in `pes` must call this, in the same
    /// order relative to other collective allocations sharing members.
    pub(crate) fn collective_offset(
        &self,
        pes: &[usize],
        my_idx: usize,
        len: usize,
        align: usize,
    ) -> usize {
        let leader = pes[0];
        if my_idx == 0 {
            let off = self.lock().alloc(len, align).unwrap_or_else(|| {
                panic!(
                    "shmem: symmetric heap exhausted allocating {len:#x} bytes \
                     (region {:#x}); increase LAMELLAR_SHMEM_REGION",
                    self.region_len()
                )
            });
            for &member in &pes[1..] {
                let slot = self.slot(leader, member);
                let seq = slot.seq.load(Ordering::Relaxed) + 1;
                // member must have consumed the previous handoff
                spin_until(|| slot.ack.load(Ordering::Acquire) == seq - 1);
                slot.off.store(off, Ordering::Relaxed);
                slot.len.store(len, Ordering::Relaxed);
                slot.seq.store(seq, Ordering::Release);
            }
            off
        } else {
            let slot = self.slot(leader, self.my_pe);
            let seq = slot.ack.load(Ordering::Relaxed) + 1;
            spin_until(|| slot.seq.load(Ordering::Acquire) == seq);
            let off = slot.off.load(Ordering::Relaxed);
            let leader_len = slot.len.load(Ordering::Relaxed);
            slot.ack.store(seq, Ordering::Release);
            assert_eq!(
                leader_len, len,
                "shmem: collective alloc size mismatch with leader pe {leader}"
            );
            off
        }
    }

    /// Called once per PE when its last reference to a collective allocation drops.
    /// The final releaser zeroes (hole-punches) every PE's portion and recycles the offset.
    pub(crate) fn release_offset(&self, off: usize, len: usize, pes: &[usize]) {
        if self.shutting_down.load(Ordering::Relaxed) {
            // peers may still be reading; the files die with the processes anyway
            return;
        }
        let done = self.lock().release(off, len, pes.len());
        if done {
            for &pe in pes {
                let addr = (self.region_base(pe) + off) as *mut libc::c_void;
                // The offset range was released by every member (`done`), so no allocation covers it in any region:
                // dropping or zeroing its pages races with nobody. `region_base(pe) + off .. + len` is inside the
                // mapped window for every `pe` of the allocation.
                let zero = || {
                    // SAFETY: see above: mapped, writable, and unused by any PE.
                    unsafe { std::ptr::write_bytes(addr.cast::<u8>(), 0, len) }
                };
                if self.xp.is_some() && pe == self.my_pe {
                    // anonymous private memory: DONTNEED returns fresh zero pages
                    // SAFETY: as above; `madvise` only drops this process's pages of that unused range.
                    if unsafe { libc::madvise(addr, len, libc::MADV_DONTNEED) } != 0 {
                        zero();
                    }
                } else if self.xp.is_some() {
                    // a peer's anonymous memory through xpmem: only its owner can drop pages
                    zero();
                // SAFETY: as above; `MADV_REMOVE` punches the unused range out of the shared tmpfs file.
                } else if unsafe { libc::madvise(addr, len, libc::MADV_REMOVE) } != 0 {
                    zero();
                }
            }
            self.lock().free(off, len);
        }
    }
}

impl Drop for ShmemHeap {
    fn drop(&mut self) {
        #[cfg(feature = "enable-xpmem")]
        if let Some(xp) = self.xp.take() {
            // Teardown ordering (never block forever):
            //  1. detach + release every peer attachment (touches only our own mm);
            //  2. announce it in the control segment;
            //  3. wait, bounded, until every PE has announced; only then `xpmem_remove` our own
            //     segment, so the owner never removes (or unmaps) memory a peer is still attached to
            //     or may still be touching;
            //  4. on timeout (a peer is stuck or died) skip remove/munmap and leave the cleanup to
            //     process exit, which the module handles (release of the tgid's segs/aps/attaches).
            use lamellar_xpmem_sys::*;
            for &(pe, apid) in &xp.peers {
                // SAFETY: `peers` holds exactly the attachments made at `region_base(pe)` and their permits; each is
                // detached and released once, here, and nothing in this process uses the heap any more.
                unsafe { xpmem_detach(self.region_base(pe) as *mut _) };
                // SAFETY: as above.
                unsafe { xpmem_release(apid) };
            }
            {
                let hdr = self.hdr();
                hdr.xp_detached.fetch_add(1, Ordering::AcqRel);
                let start = Instant::now();
                let mut all = false;
                while start.elapsed() < TEARDOWN_TIMEOUT {
                    if hdr.xp_detached.load(Ordering::Acquire) >= self.num_pes {
                        all = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
                if all {
                    if xp.segid != -1 {
                        // SAFETY: our own segment, and every PE has announced it detached (waited for above).
                        unsafe { xpmem_remove(xp.segid) };
                    }
                    if self.base != 0 {
                        // SAFETY: the window this heap reserved and mapped; nothing references it any more.
                        unsafe { libc::munmap(self.base as *mut libc::c_void, self.window_len) };
                    }
                } else {
                    eprintln!(
                        "lamellar shmem: PE {} timed out waiting for peers to detach xpmem regions; leaving cleanup to process exit",
                        self.my_pe
                    );
                }
            }
            // SAFETY: the control segment this heap mapped; `hdr` above is out of scope and nothing else refers to it.
            unsafe { libc::munmap(self.ctl.cast::<libc::c_void>(), self.ctl_len) };
            return;
        }
        if self.base != 0 {
            // SAFETY: the window this heap reserved and mapped; every allocation holds an `Arc` to the heap, so none
            // is alive when it drops.
            unsafe { libc::munmap(self.base as *mut libc::c_void, self.window_len) };
        }
        // SAFETY: the control segment this heap mapped; nothing refers to it any more.
        unsafe { libc::munmap(self.ctl.cast::<libc::c_void>(), self.ctl_len) };
    }
}

struct CtlGuard<'a> {
    heap: &'a ShmemHeap,
    sym: &'a mut SymState,
}

impl Drop for CtlGuard<'_> {
    fn drop(&mut self) {
        self.heap.hdr().lock.store(0, Ordering::Release);
    }
}

impl CtlGuard<'_> {
    fn alloc(&mut self, len: usize, align: usize) -> Option<usize> {
        let s = &mut *self.sym;
        // first fit from the free list
        for i in 0..s.free_len {
            let r = s.free[i];
            let start = round_up(r.off, align);
            if start + len <= r.off + r.len {
                let head = Range {
                    off: r.off,
                    len: start - r.off,
                };
                let tail = Range {
                    off: start + len,
                    len: r.off + r.len - (start + len),
                };
                s.free_len -= 1;
                s.free[i] = s.free[s.free_len];
                for rem in [head, tail] {
                    // a remainder that doesn't fit in the table is leaked VA (no memory)
                    if rem.len > 0 && s.free_len < MAX_FREE {
                        s.free[s.free_len] = rem;
                        s.free_len += 1;
                    }
                }
                return Some(start);
            }
        }
        let start = round_up(s.next, align);
        if start + len > s.limit {
            return None;
        }
        s.next = start + len;
        Some(start)
    }

    fn free(&mut self, off: usize, len: usize) {
        let s = &mut *self.sym;
        let mut r = Range { off, len };
        // coalesce with neighbours
        let mut i = 0;
        while i < s.free_len {
            let f = s.free[i];
            if f.off + f.len == r.off || r.off + r.len == f.off {
                r = Range {
                    off: f.off.min(r.off),
                    len: f.len + r.len,
                };
                s.free_len -= 1;
                s.free[i] = s.free[s.free_len];
            } else {
                i += 1;
            }
        }
        if r.off + r.len == s.next {
            s.next = r.off;
        } else if s.free_len < MAX_FREE {
            s.free[s.free_len] = r;
            s.free_len += 1;
        }
    }

    /// Returns true when this was the last of `num_pes` releases for `off`.
    fn release(&mut self, off: usize, len: usize, num_pes: usize) -> bool {
        if num_pes == 1 {
            return true;
        }
        let s = &mut *self.sym;
        for i in 0..s.pending_len {
            if s.pending[i].off == off {
                s.pending[i].released += 1;
                if s.pending[i].released == s.pending[i].num_pes {
                    s.pending_len -= 1;
                    s.pending[i] = s.pending[s.pending_len];
                    return true;
                }
                return false;
            }
        }
        if s.pending_len < MAX_PENDING {
            s.pending[s.pending_len] = Pending {
                off,
                len,
                released: 1,
                num_pes,
            };
            s.pending_len += 1;
        }
        // table full: the range is leaked (never reused)
        false
    }
}
