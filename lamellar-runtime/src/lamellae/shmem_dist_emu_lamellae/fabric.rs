use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicIsize, AtomicU64, AtomicUsize, Ordering},
    },
};

use parking_lot::RwLock;
use tracing::{debug, trace};

use crate::{
    lamellae::{
        AllocError, AllocResult, CommAlloc, CommAllocAddr, CommAllocInner,
        calc_alloc_padding_size_align, decode_padding, decode_ref_count, decrement_ref_count,
        encode_ref_count_and_padding, increment_ref_count,
    },
    lamellar_alloc::{BTreeAlloc, LamellarAlloc},
};

use crate::lamellae::shmem_utils::{
    NO_TOKEN, ShmemSegment, attach_memfd_segment, attach_shmem_segment, attach_xpmem_peer,
    create_xpmem_segment, set_pes_on_node, use_xpmem,
};

/// Bytes at the start of an xpmem allocation's small shared segment: four `AtomicIsize` counters (three
/// counter barriers used while the allocation is set up, and the teardown `released` counter), padded to a cache line.
/// The allocation's collective barrier/index registers follow (`coll_meta_offset`).
const XP_META_OFF: usize = 64;
const XP_CTR_RELEASED: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Layout {
    /// the original layout: one shared segment holds the data of every PE of the allocation
    Shared,
    /// every PE owns a shared-memory (posix / memfd) segment of its own, the others attach it by its deterministic name
    PerPeShm,
    /// every PE owns anonymous memory exported with xpmem
    Xpmem,
}

/// `LAMELLAR_SHMEM_DIST_EMU_LAYOUT=shared|perpe` (default perpe) and `LAMELLAR_ON_NODE_SHM_BACKING` (`xpmem` selects the xpmem
/// per-PE backing when usable; anything else, incl. unset, per-PE memfd segments -- never posix, see
/// `attach_memfd_segment`).
fn layout() -> Layout {
    static L: std::sync::OnceLock<Layout> = std::sync::OnceLock::new();
    *L.get_or_init(|| {
        let l = std::env::var("LAMELLAR_SHMEM_DIST_EMU_LAYOUT")
            .map(|v| v.to_ascii_lowercase())
            .ok();
        if l.as_deref() == Some("shared") {
            return Layout::Shared;
        }
        let b = std::env::var("LAMELLAR_ON_NODE_SHM_BACKING")
            .map(|v| v.to_ascii_lowercase())
            .ok();
        if b.as_deref() == Some("xpmem") && use_xpmem() {
            Layout::Xpmem
        } else {
            Layout::PerPeShm
        }
    })
}

/// The per-PE (xpmem or posix/memfd) backing of one allocation: every PE owns (and exports) its own region; the others attach it.
struct XpmemSet {
    /// true for xpmem (owner must outlive every attachment: deferred free); false for per-PE posix/memfd segments
    /// (plain mappings: everything is simply unmapped when the handle drops)
    deferred: bool,
    /// base of the region of each PE of the allocation (indexed by the PE's position in the allocation), in THIS
    /// process' address space: the owned region for this PE, the xpmem attachment for the others
    pe_bases: Vec<usize>,
    owner: Option<ShmemSegment>,
    peers: Vec<Option<ShmemSegment>>,
    /// number of PEs of the allocation
    n: usize,
}

pub(crate) struct ShmemDistEmuHandle {
    /// The segment shared by every PE of the allocation: the data of all PEs for a plain shared-segment allocation; for an
    /// xpmem allocation only a small one holding the counters and the collective registers (which must be genuinely
    /// shared and coherent between the processes -- xpmem attachments are too, but a separate owner-independent segment
    /// keeps them valid whatever order the owners go away in).
    base_addr: *mut u8,
    shmem: Option<ShmemSegment>,
    xp: Option<XpmemSet>,
}

impl ShmemDistEmuHandle {
    pub(crate) fn base_ptr(&self) -> *mut u8 {
        self.base_addr
    }
}

impl Drop for ShmemDistEmuHandle {
    fn drop(&mut self) {
        let Some(mut xp) = self.xp.take() else { return };
        if !xp.deferred {
            // per-PE shm segments: peers just unmap; the owner's drop unlinks/closes its own name
            xp.peers.clear();
            drop(xp.owner.take());
            return;
        }
        // Teardown, phase one: stop accessing the other PEs' regions (detach + release; the owners' xpmem_remove then has
        // no attachment to clear) and say so in the shared counter.
        for p in xp.peers.iter().flatten() {
            p.release_peer();
        }
        xp.peers.clear();
        let shared = self.shmem.take();
        // SAFETY: counter `XP_CTR_RELEASED` lies before `XP_META_OFF` in the small segment `base_addr` maps.
        let slot = unsafe {
            self.base_addr
                .add(XP_CTR_RELEASED * std::mem::size_of::<AtomicIsize>())
        };
        #[expect(
            clippy::cast_ptr_alignment,
            reason = "XP_CTR_RELEASED * 8 into a segment whose base is aligned to usize (header padding in attach_shmem_segment)"
        )]
        // SAFETY: the counter lies inside the mapped segment, is `isize`-aligned and is only accessed atomically.
        let released = unsafe { AtomicIsize::from_ptr(slot.cast::<isize>()) };
        released.fetch_add(1, Ordering::SeqCst);
        // Phase two: this PE's region may only go away (xpmem_remove + munmap) once every PE has detached from it, but the
        // other PEs free their handle at their own pace, so do not block here: a helper thread waits and then frees.  If
        // the others never release (e.g. they exit first) the helper gives up and leaks the region to process exit.
        let owner = xp.owner.take();
        let n = xp.n as isize;
        let counter = std::ptr::from_ref::<AtomicIsize>(released) as usize;
        let job = move || {
            let _keep_shared_counter_mapped = shared;
            let start = std::time::Instant::now();
            // SAFETY: `shared` (kept alive by this closure) keeps the counter's segment mapped; it is aligned and only accessed atomically.
            let counter = unsafe { AtomicIsize::from_ptr(counter as *mut isize) };
            while counter.load(Ordering::SeqCst) < n {
                if start.elapsed().as_secs() > 300 {
                    std::mem::forget(owner);
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            drop(owner);
        };
        let _ = std::thread::Builder::new()
            .name("shmem-xpmem-free".into())
            .spawn(job);
    }
}

#[derive(Clone)]
enum AllocTable {
    Fabric(Arc<RwLock<Vec<ShmemDistEmuAlloc>>>),
    Runtime(BTreeAlloc, usize, Arc<RwLock<Vec<ShmemDistEmuAlloc>>>),
}

pub(crate) struct ShmemDistEmuAlloc {
    pub(crate) data: *mut u8,
    pub(crate) data_num_bytes: usize,
    pub(crate) base_ptr: *mut u8,
    pub(crate) base_data_len: usize,
    pub(crate) base_len: usize,
    pub(crate) global_base_ptr: *mut u8,
    pub(crate) global_base_len: usize,
    pub(crate) my_alloc_pe: usize, //pe id relative to the pes associated with the alloc
    fabric_ref_cnt_offset: usize,
    rt_ref_cnt_offset: usize,
    coll_meta_offset: usize, // offset (relative to shmem.base_ptr()) of this allocation's collective barrier/index registers
    pe_map: Arc<HashMap<usize, usize>>,
    remote_addrs: Arc<Vec<usize>>,
    alloc_table: AllocTable,
    shmem: Arc<ShmemDistEmuHandle>,
}
impl std::fmt::Debug for ShmemDistEmuAlloc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let fabric_ref_count = self.fabric_ref_count().load(Ordering::SeqCst);

        let mut temp = f.debug_struct("ShmemDistEmuAlloc");
        temp.field(
            "addr",
            &format_args!(
                "{:?} - {:?}",
                self.data,
                self.data.wrapping_add(self.data_num_bytes)
            ),
        )
        .field(
            "base_ptr",
            &format_args!(
                "{:?} - ({:?}) {:?}",
                self.base_ptr,
                self.base_ptr.wrapping_add(self.base_data_len),
                self.base_ptr.wrapping_add(self.base_len)
            ),
        )
        .field(
            "global_base_ptr",
            &format_args!(
                "{:?} - {:?}",
                self.global_base_ptr,
                self.global_base_ptr.wrapping_add(self.global_base_len)
            ),
        )
        .field("data_num_bytes", &self.data_num_bytes)
        .field("my_pe", &self.my_alloc_pe)
        .field("num_pes", &self.num_pes())
        .field(
            "fabric_ref_cnt_offset",
            &format_args!(
                "{} ({:?}): {}",
                self.fabric_ref_cnt_offset,
                self.base_ptr.wrapping_add(self.fabric_ref_cnt_offset),
                fabric_ref_count
            ),
        );
        if let AllocTable::Runtime(_, _, _) = &self.alloc_table {
            let rt_ref_count = self.rt_ref_count().load(Ordering::SeqCst);
            let padding = decode_padding(rt_ref_count);
            let rt_ref_count = decode_ref_count(rt_ref_count);
            temp.field(
                "rt_ref_cnt_offset",
                &format_args!(
                    "{} ({:?}): {}, {}",
                    self.rt_ref_cnt_offset,
                    self.base_ptr.wrapping_add(self.rt_ref_cnt_offset),
                    rt_ref_count,
                    padding,
                ),
            );
        }
        temp.finish()
    }
}

impl Clone for ShmemDistEmuAlloc {
    fn clone(&self) -> Self {
        self.increment_fabric_ref_count();
        if let AllocTable::Runtime(_, _, _) = &self.alloc_table {
            self.increment_rt_ref_count();
        }
        let alloc = Self {
            data: self.data,
            data_num_bytes: self.data_num_bytes,
            base_ptr: self.base_ptr,
            base_data_len: self.base_data_len,
            base_len: self.base_len,
            global_base_ptr: self.global_base_ptr,
            global_base_len: self.global_base_len,
            my_alloc_pe: self.my_alloc_pe,
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: self.rt_ref_cnt_offset,
            coll_meta_offset: self.coll_meta_offset,
            pe_map: self.pe_map.clone(),
            remote_addrs: self.remote_addrs.clone(),
            alloc_table: self.alloc_table.clone(),
            shmem: self.shmem.clone(),
        };
        debug!(target: "shmem", "Cloned ShmemDistEmu allocation: {:?}", alloc);
        alloc
    }
}

// SAFETY: the raw pointers address shared memory that every PE (process) maps and that stays mapped while any view
// holds a reference count. The handle's own shared state is only touched atomically (ref counts, collective counters)
// or behind `Arc`/locks; data accesses go through the RDMA/atomic paths, whose unsafe callers exclude conflicting access.
unsafe impl Sync for ShmemDistEmuAlloc {}
// SAFETY: as for `Sync`; nothing is tied to the creating thread.
unsafe impl Send for ShmemDistEmuAlloc {}

impl ShmemDistEmuAlloc {
    pub(crate) fn new(
        data: *mut u8,
        data_num_bytes: usize,
        padding: usize,
        base_ptr: *mut u8,
        base_data_len: usize,
        base_len: usize,
        global_base_ptr: *mut u8,
        global_base_len: usize,
        my_alloc_pe: usize, //pe id relative to the pes associated with the alloc
        pe_map: HashMap<usize, usize>,
        remote_addrs: Vec<usize>,
        alloc_table: Arc<RwLock<Vec<ShmemDistEmuAlloc>>>,
        shmem: Arc<ShmemDistEmuHandle>,
        coll_meta_offset: usize,
    ) -> AllocResult<Self> {
        let ref_cnt_offset = data_num_bytes + padding;
        let encoded = encode_ref_count_and_padding(1, padding);
        let alloc = Self {
            data,
            data_num_bytes,
            base_ptr,
            base_data_len,
            base_len,
            global_base_ptr,
            global_base_len,
            my_alloc_pe,
            fabric_ref_cnt_offset: ref_cnt_offset,
            rt_ref_cnt_offset: ref_cnt_offset,
            coll_meta_offset,
            pe_map: Arc::new(pe_map),
            remote_addrs: Arc::new(remote_addrs),
            alloc_table: AllocTable::Fabric(alloc_table),
            shmem,
        };
        alloc.fabric_ref_count().store(encoded, Ordering::SeqCst);
        debug!(target: "shmem", "Created ShmemDistEmu allocation: {:?}", alloc);
        Ok(alloc)
    }
    pub(crate) fn num_pes(&self) -> usize {
        self.pe_map.len()
    }

    /// # Safety
    /// The allocation must hold valid `T` values, and its start must be aligned for `T`. The slice covers the whole
    /// allocation, which other PEs on the node map as well, so while it is alive no other reference to it may exist
    /// and no PE may access it.
    #[expect(
        clippy::mut_from_ref,
        reason = "unsafe fn: the # Safety contract makes the caller guarantee the returned &mut is the only live reference to that memory"
    )]
    pub(crate) fn start(&self) -> usize {
        self.data as usize
    }

    pub(crate) fn num_bytes(&self) -> usize {
        self.data_num_bytes
    }
    pub(crate) fn sub_alloc(&self, offset: usize, len: usize) -> AllocResult<ShmemDistEmuAlloc> {
        if offset + len > self.data_num_bytes {
            return Err(AllocError::InvalidSubAlloc(offset, len));
        }
        // SAFETY: `offset + len <= data_num_bytes` was checked above, so this stays inside the allocation.
        let new_data = unsafe { self.data.add(offset) };

        let mut remote_addrs = Vec::with_capacity(self.remote_addrs.len());
        for addr in self.remote_addrs.iter() {
            remote_addrs.push(addr + offset);
        }
        self.increment_fabric_ref_count();
        if let AllocTable::Runtime(_, _, _) = &self.alloc_table {
            self.increment_rt_ref_count();
        }
        let alloc = ShmemDistEmuAlloc {
            data: new_data,
            data_num_bytes: len,
            base_ptr: self.base_ptr,
            base_data_len: self.base_data_len,
            base_len: self.base_len,
            global_base_ptr: self.global_base_ptr,
            global_base_len: self.global_base_len,
            my_alloc_pe: self.my_alloc_pe,
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: self.rt_ref_cnt_offset, //keep the same ref count offset as the parent allocation if this is actually a rt alloc, it will be updated when converted to a rt_alloc
            coll_meta_offset: self.coll_meta_offset,
            pe_map: self.pe_map.clone(),
            remote_addrs: Arc::new(remote_addrs),
            alloc_table: self.alloc_table.clone(),
            shmem: self.shmem.clone(),
        };
        debug!(target: "shmem", "Created ShmemDistEmu sub-allocation: {:?}", alloc);
        Ok(alloc)
    }

    //we call this function to create a sub-allocation that is tracked as part of a runtime allocation
    pub(crate) fn rt_alloc(
        &self,
        alloc_table: BTreeAlloc,
        offset: usize,
        padding: usize,
        len: usize,
    ) -> AllocResult<Self> {
        if offset + len > self.data_num_bytes {
            return Err(AllocError::InvalidSubAlloc(offset, len));
        }
        let new_data_bytes = len - padding - std::mem::size_of::<AtomicUsize>();
        // SAFETY: `offset + len <= data_num_bytes` was checked above, so this stays inside the allocation.
        let new_data = unsafe { self.data.add(offset) };

        let mut remote_addrs = Vec::with_capacity(self.remote_addrs.len());
        for addr in self.remote_addrs.iter() {
            remote_addrs.push(addr + offset);
        }
        self.increment_fabric_ref_count();
        let ref_cnt_offset = offset + new_data_bytes + padding;
        let encoded = encode_ref_count_and_padding(1, padding);

        let allocs = match &self.alloc_table {
            AllocTable::Fabric(at) => at.clone(),
            AllocTable::Runtime(_, _, at) => at.clone(),
        };

        let alloc = ShmemDistEmuAlloc {
            data: new_data,
            data_num_bytes: new_data_bytes,
            base_ptr: self.base_ptr,
            base_data_len: self.base_data_len,
            base_len: self.base_len,
            global_base_ptr: self.global_base_ptr,
            global_base_len: self.global_base_len,
            my_alloc_pe: self.my_alloc_pe,
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: ref_cnt_offset, //keep the same ref count offset as the parent allocation if this is actually a rt alloc, it will be updated when converted to a rt_alloc
            coll_meta_offset: self.coll_meta_offset,
            pe_map: self.pe_map.clone(),
            remote_addrs: Arc::new(remote_addrs),
            alloc_table: AllocTable::Runtime(alloc_table, new_data as usize, allocs),
            shmem: self.shmem.clone(),
        };
        alloc.rt_ref_count().store(encoded, Ordering::SeqCst);
        debug!(target: "shmem", "Created ShmemDistEmu rt-allocation: {:?}", alloc);
        Ok(alloc)
    }

    // This function is used to construct an rt_alloc from a raw sub-allocation
    // typically paired with a call to leak() we decrement the ref count as this instance recaptures the leaked instance
    pub(crate) fn as_rt_alloc(self, alloc_table: BTreeAlloc) -> AllocResult<Self> {
        let allocs = match &self.alloc_table {
            AllocTable::Fabric(allocs) => allocs.clone(),
            AllocTable::Runtime(_, _, allocs) => allocs.clone(),
        };
        let ref_cnt_offset = ((self.start() - self.base_ptr as usize) + self.num_bytes())
            - std::mem::size_of::<AtomicUsize>();
        // SAFETY: `self` is a sub-allocation over a whole leaked rt block (data, padding, ref count), so its last
        // usize is that block's ref count: inside the portion, aligned (`calc_alloc_padding_size_align` rounds the
        // block to the ref count's alignment) and only accessed atomically.
        let slot = unsafe { self.base_ptr.add(ref_cnt_offset) };
        #[expect(
            clippy::cast_ptr_alignment,
            reason = "rt block start is aligned by BTreeAlloc and its length is rounded to the ref count's alignment, so its last usize is aligned"
        )]
        // SAFETY: as above.
        let encoded_ref_count =
            unsafe { AtomicUsize::from_ptr(slot.cast::<usize>()) }.load(Ordering::SeqCst);
        let padding = decode_padding(encoded_ref_count);

        let alloc = ShmemDistEmuAlloc {
            data: self.data,
            data_num_bytes: self.data_num_bytes - padding - std::mem::size_of::<AtomicUsize>(),
            base_ptr: self.base_ptr,
            base_data_len: self.base_data_len,
            base_len: self.base_len,
            global_base_ptr: self.global_base_ptr,
            global_base_len: self.global_base_len,
            my_alloc_pe: self.my_alloc_pe,
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: ref_cnt_offset, //keep the same ref count offset as the parent allocation if this is actually a rt alloc, it will be updated when converted to a rt_alloc
            coll_meta_offset: self.coll_meta_offset,
            pe_map: self.pe_map.clone(),
            remote_addrs: self.remote_addrs.clone(),
            alloc_table: AllocTable::Runtime(alloc_table, self.data as usize, allocs),
            shmem: self.shmem.clone(),
        };
        debug!(target: "shmem", "Converted ShmemDistEmu alloc to rt-alloc: {:?}", alloc);
        Ok(alloc)
    }

    pub(crate) fn leak(self) -> Option<CommAllocAddr> {
        match self.alloc_table {
            AllocTable::Fabric(_) => None, //only rt_allocs can be leaked
            AllocTable::Runtime(_, _, _) => {
                self.increment_fabric_ref_count(); //increment the ref count to account for the leaked instance
                self.increment_rt_ref_count(); //increment the ref count to account for the leaked instance
                debug!(target: "shmem", "Leaked ShmemDistEmu rt-allocation: {:?}", self);
                Some(CommAllocAddr(self.start()))
            }
        }
    }

    /// The collective allocation's reference count: the `usize` after its data and padding in this PE's portion.
    #[expect(
        clippy::cast_ptr_alignment,
        reason = "the portion start is aligned to align >= align_of::<usize>() and calc_alloc_padding_size_align puts the count at a multiple of that"
    )]
    #[inline(always)]
    fn fabric_ref_count(&self) -> &AtomicUsize {
        // SAFETY: `fabric_ref_cnt_offset = data_num_bytes + padding` from `calc_alloc_padding_size_align`, which sizes
        // the block so the count fits after the padding; it lies inside this PE's portion starting at `base_ptr`.
        let slot = unsafe { self.base_ptr.add(self.fabric_ref_cnt_offset) };
        // SAFETY: the slot is inside the mapped portion (above), aligned for usize (the portion start is aligned and
        // the padding rounds to usize alignment), lives as long as `self` holds a count, and is only accessed
        // atomically by every PE.
        unsafe { AtomicUsize::from_ptr(slot.cast::<usize>()) }
    }

    /// The runtime sub-allocation's reference count. For a fabric view this is the parent's slot.
    #[expect(
        clippy::cast_ptr_alignment,
        reason = "rt blocks are aligned by BTreeAlloc and rounded to the ref count's alignment; the fabric slot is aligned as in fabric_ref_count"
    )]
    #[inline(always)]
    fn rt_ref_count(&self) -> &AtomicUsize {
        // SAFETY: `rt_ref_cnt_offset` is either the fabric slot (inherited) or, for an rt block, the usize after that
        // block's data and padding (`rt_alloc`/`as_rt_alloc`), inside this PE's portion.
        let slot = unsafe { self.base_ptr.add(self.rt_ref_cnt_offset) };
        // SAFETY: inside the mapped portion, usize-aligned (rt blocks are rounded to the count's alignment), alive
        // while `self` holds a count, and only accessed atomically.
        unsafe { AtomicUsize::from_ptr(slot.cast::<usize>()) }
    }

    pub(crate) fn increment_fabric_ref_count(&self) -> usize {
        increment_ref_count(self.fabric_ref_count())
    }

    pub(crate) fn decrement_fabric_ref_count(&self) -> usize {
        decrement_ref_count(self.fabric_ref_count())
    }

    pub(crate) fn increment_rt_ref_count(&self) -> usize {
        increment_ref_count(self.rt_ref_count())
    }
    pub(crate) fn decrement_rt_ref_count(&self) -> usize {
        decrement_ref_count(self.rt_ref_count())
    }

    /// Address of this allocation's data on (world) PE `pe`. Panics if `pe` is not one of the allocation's PEs.
    pub(crate) fn pe_base_offset(&self, pe: usize) -> usize {
        // `data` is derived from `base_ptr` inside this PE's portion, so this does not underflow
        let offset = self.data as usize - self.base_ptr as usize;
        if let Some(xp) = &self.shmem.xp {
            // xpmem: each PE's region is a separate mapping
            return xp.pe_bases[self.pe_map[&pe]] + offset;
        }
        self.shmem.base_ptr() as usize + self.pe_map[&pe] * self.base_len + offset
    }

    // Like `pe_base_offset` (which takes a world PE, the key of `pe_map`), for the `idx`-th PE of the allocation
    // (0..num_pes), which is what the collectives use. For a world allocation the two are the same.
    pub(crate) fn pe_base_offset_rel(&self, idx: usize) -> usize {
        let world_pe = self
            .pe_map
            .iter()
            .find(|(_, i)| **i == idx)
            .map(|(pe, _)| *pe)
            .expect("the index is in the allocation");
        self.pe_base_offset(world_pe)
    }

    /// # Safety
    /// No other reference to the allocation's `data_num_bytes` bytes may be live during the call.
    pub(crate) unsafe fn zeroize_bytes(&self) {
        // SAFETY: `data` points to `data_num_bytes` bytes of mapped shared memory owned by this allocation; the caller of this unsafe fn must ensure no other reference to those bytes is live.
        let u8_slice = unsafe { std::slice::from_raw_parts_mut(self.data, self.data_num_bytes) };
        u8_slice.fill(0);
    }

    pub(crate) fn wait(&self) {
        //shmem is always ready
    }

    // Per-allocation collective barrier generation counter, used by the star
    // all-reduce algorithm to synchronize root/non-root PEs. Distinct from
    // ShmemDistEmuAllocator::barrier(), which is a single global barrier shared across
    // all concurrent allocations and would cross-talk between unrelated collectives.
    #[expect(
        clippy::cast_ptr_alignment,
        reason = "coll_meta_offset is size * n (size rounded to align >= 8) or XP_META_OFF (64), in a segment aligned to at least usize"
    )]
    fn coll_barrier_atomic(&self) -> &AtomicUsize {
        // SAFETY: `coll_meta_offset` starts the `coll_meta_size` counter block inside the segment `shmem` maps (the
        // shared segment after the PEs' regions, or the small xpmem segment at `XP_META_OFF`).
        let slot = unsafe { self.shmem.base_ptr().add(self.coll_meta_offset) };
        // SAFETY: inside the mapped block (above), usize-aligned (segment and offsets are), zeroed by the leader before
        // any PE uses it, kept mapped by `shmem`, and only accessed atomically.
        unsafe { AtomicUsize::from_ptr(slot.cast::<usize>()) }
    }

    // Per-root index register: which offset (in elements) within the root's data
    // the current collective op is targeting.
    #[expect(
        clippy::cast_ptr_alignment,
        reason = "coll_meta_offset is size * n (size rounded to align >= 8) or XP_META_OFF (64), in a segment aligned to at least usize"
    )]
    fn coll_index_atomic(&self, pe: usize) -> &AtomicUsize {
        // the block holds the barrier counter and one index register per PE of the allocation
        assert!(
            pe < self.num_pes(),
            "collective index register {pe} out of range"
        );
        // SAFETY: `pe < num_pes`, so the register lies inside the `coll_meta_size` block (see `coll_barrier_atomic`).
        let slot = unsafe {
            self.shmem.base_ptr().add(
                self.coll_meta_offset
                    + std::mem::size_of::<AtomicUsize>()
                    + pe * std::mem::size_of::<AtomicUsize>(),
            )
        };
        // SAFETY: as for `coll_barrier_atomic`.
        unsafe { AtomicUsize::from_ptr(slot.cast::<usize>()) }
    }

    pub(crate) fn coll_inc_barrier(&self) -> usize {
        self.coll_barrier_atomic().fetch_add(1, Ordering::SeqCst)
    }

    pub(crate) fn coll_get_barrier(&self) -> usize {
        self.coll_barrier_atomic().load(Ordering::SeqCst)
    }

    pub(crate) fn coll_reset_barrier(&self) {
        self.coll_barrier_atomic().store(0, Ordering::SeqCst);
    }

    pub(crate) fn coll_set_index(&self, pe: usize, index: usize) {
        self.coll_index_atomic(pe).store(index, Ordering::SeqCst);
    }

    pub(crate) fn coll_index(&self, pe: usize) -> usize {
        self.coll_index_atomic(pe).load(Ordering::SeqCst)
    }
}

impl Drop for ShmemDistEmuAlloc {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop ShmemDistEmuAlloc");
        let fabric_ref_count = self.decrement_fabric_ref_count();
        debug!(target: "shmem", "Dropping ShmemDistEmuAlloc: {:?}" , self);
        match &self.alloc_table {
            AllocTable::Fabric(allocs) => {
                if fabric_ref_count == 2 {
                    debug!(target: "shmem", "Dropping fabric ShmemDistEmuAlloc: {:?}", self);

                    let mut allocs = allocs.write();
                    let len = allocs.len();
                    allocs.retain(|a| a.base_ptr != self.base_ptr);
                    if len == allocs.len() {
                        panic!("failed to free alloc: {:?}", self);
                    }
                }
            }
            AllocTable::Runtime(rt_alloc_table, addr, allocs) => {
                let rt_ref_count = self.decrement_rt_ref_count();
                if rt_ref_count == 1 {
                    debug!(target: "shmem", "Dropping rt ShmemDistEmuAlloc: {:?}", self);
                    rt_alloc_table.free(*addr).unwrap_or_else(|e| {
                        panic!(
                            "[{:?}] Error removing from runtime alloc table {:x}: {e:?}",
                            std::thread::current().id(),
                            addr
                        )
                    });
                }
                if fabric_ref_count == 2 {
                    debug!(target: "shmem", "Dropping fabric ShmemDistEmuAlloc: {:?}", self);
                    let mut allocs = allocs.write();
                    let len = allocs.len();
                    allocs.retain(|a| a.base_ptr != self.base_ptr);
                    if len == allocs.len() {
                        panic!("failed to free alloc: {:?}", self);
                    }
                }
            }
        }
        trace!(target: "drop", "end drop ShmemDistEmuAlloc");
    }
}

impl From<ShmemDistEmuAlloc> for CommAlloc {
    fn from(alloc: ShmemDistEmuAlloc) -> Self {
        CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::ShmemDistEmuAlloc(alloc)),
            // alloc_type: CommAllocType::Fabric,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct OneSidedShmemDistEmuAlloc {
    pub(crate) data: *mut u8, // this is the actual address to the data on the remote PE (since we are in shared memory this is directly accessible)
    pub(crate) data_num_bytes: usize,
    pub(crate) remote_pe: usize,
    // keeps the backing allocation's ref count bumped for the lifetime of this
    // one-sided view, so it can't be freed while a get/put against `data` is in flight
    pub(crate) alloc: ShmemDistEmuAlloc,
}

// SAFETY: `data` is a peer's copy of the allocation in shared memory, kept mapped by the `alloc` reference count; all
// accesses through it go through unsafe RDMA paths whose callers exclude conflicting access.
unsafe impl Sync for OneSidedShmemDistEmuAlloc {}
// SAFETY: as for `Sync`.
unsafe impl Send for OneSidedShmemDistEmuAlloc {}

impl OneSidedShmemDistEmuAlloc {
    pub(crate) fn num_bytes(&self) -> usize {
        self.data_num_bytes
    }
    pub(crate) fn start(&self) -> usize {
        self.data as usize
    }
    pub(crate) fn sub_alloc(
        &self,
        offset: usize,
        len: usize,
    ) -> AllocResult<OneSidedShmemDistEmuAlloc> {
        if offset + len > self.data_num_bytes {
            return Err(AllocError::InvalidSubAlloc(offset, len));
        }
        // SAFETY: `offset + len <= data_num_bytes` was checked above, so this stays inside the allocation.
        let new_data = unsafe { self.data.add(offset) };
        let alloc = OneSidedShmemDistEmuAlloc {
            data: new_data,
            data_num_bytes: len,
            remote_pe: self.remote_pe,
            alloc: self.alloc.clone(),
        };
        Ok(alloc)
    }
    pub(crate) fn wait(&self) {
        //shmem is always ready
    }
}

impl From<OneSidedShmemDistEmuAlloc> for CommAlloc {
    fn from(alloc: OneSidedShmemDistEmuAlloc) -> Self {
        CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::OneSidedShmemDistEmuAlloc(alloc)),
            // alloc_type: CommAllocType::Remote,
        }
    }
}

/// One segment shared by all the PEs of the job (`create`: the PE that initialises it; the others wait for it).  The backing
/// (posix `/dev/shm` segment when it fits, memfd otherwise) is chosen by `shmem_utils::attach_shmem_segment`.
fn attach_to_shmem(
    _num_pes: usize,
    job_id: usize,
    size: usize,
    align: usize,
    id: &str,
    header: usize,
    create: bool,
) -> ShmemDistEmuHandle {
    let segment = attach_shmem_segment(job_id, size, align, id, header, create);
    trace!("shmem inited {:?} {:?}", id, segment.base_ptr());
    ShmemDistEmuHandle {
        base_addr: segment.base_ptr(),
        shmem: Some(segment),
        xp: None,
    }
}

pub(crate) struct ShmemDistEmuAllocator {
    _shmem: ShmemDistEmuHandle,
    /// per world PE: the xpmem segid of the region this PE exports for the allocation being set up (`NO_TOKEN`: none)
    tokens: *mut AtomicU64,
    /// per world PE: 0 = not yet known, 1 = exported and attached all peers, 2 = a step of the xpmem setup failed
    status: *mut AtomicU64,
    mutex: *mut AtomicIsize,
    id: *mut AtomicUsize,
    barrier1: *mut usize,
    barrier2: *mut usize,
    my_pe: usize,
    num_pes: usize,
    job_id: usize,
    allocs: Arc<RwLock<Vec<ShmemDistEmuAlloc>>>,
}

// SAFETY: the raw pointers address the control words of the shared `alloc` segment, which `_shmem` keeps mapped for
// the life of `self`; every PE accesses those words atomically. The allocation list is behind a lock.
unsafe impl Sync for ShmemDistEmuAllocator {}
// SAFETY: as for `Sync`; nothing is tied to the creating thread.
unsafe impl Send for ShmemDistEmuAllocator {}

impl std::fmt::Debug for ShmemDistEmuAllocator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShmemDistEmuAllocator")
            .field("my_pe", &self.my_pe)
            .field("num_pes", &self.num_pes)
            .field("job_id", &self.job_id)
            .finish()
    }
}

impl ShmemDistEmuAllocator {
    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn job_id(&self) -> usize {
        self.job_id
    }

    /// Remove the name of the shared `alloc` control segment. Call once every PE of the job has mapped it, i.e. after the
    /// first world-wide `alloc` (whose id agreement needs every PE's word in it); PEs never attach it later, sub-team
    /// allocations included, so a job killed afterwards leaves nothing behind.
    pub(crate) fn unlink_ctl_name(&self) {
        if let Some(segment) = self._shmem.shmem.as_ref() {
            segment.unlink_name();
        }
    }

    pub(crate) fn new(num_pes: usize, pe: usize, job_id: usize) -> Self {
        let size = std::mem::size_of::<AtomicUsize>()
            + std::mem::size_of::<usize>()
            + std::mem::size_of::<usize>() * num_pes * 4;
        // all the PEs share each segment: one copy per node
        set_pes_on_node(1);
        let shmem = attach_to_shmem(
            num_pes,
            job_id,
            size,
            std::mem::align_of::<usize>(),
            "alloc",
            job_id,
            pe == 0,
        );
        let base_ptr = shmem.base_ptr();

        if pe == 0 {
            // SAFETY: the segment maps `size` bytes; PE 0 creates it and zeroes it before the other PEs use it.
            unsafe { std::ptr::write_bytes(base_ptr, 0, size) };
        }

        trace!("new shmem allocated! base_pointer{:?}", base_ptr);
        ShmemDistEmuAllocator {
            _shmem: shmem,
            #[expect(
                clippy::cast_ptr_alignment,
                reason = "segment attached with align_of::<usize>(); every offset in this layout is a multiple of 8"
            )]
            mutex: base_ptr.cast::<AtomicIsize>(),
            #[expect(
                clippy::cast_ptr_alignment,
                reason = "segment attached with align_of::<usize>(); every offset in this layout is a multiple of 8"
            )]
            // SAFETY: inside the `size`-byte segment, per the layout `size` adds up (mutex, id, then four per-PE word arrays).
            id: unsafe {
                base_ptr
                    .add(std::mem::size_of::<AtomicIsize>())
                    .cast::<AtomicUsize>()
            },
            #[expect(
                clippy::cast_ptr_alignment,
                reason = "segment attached with align_of::<usize>(); every offset in this layout is a multiple of 8"
            )]
            // SAFETY: as for `id`.
            barrier1: unsafe {
                base_ptr
                    .add(std::mem::size_of::<AtomicIsize>() + std::mem::size_of::<AtomicUsize>())
                    .cast::<usize>()
            },
            #[expect(
                clippy::cast_ptr_alignment,
                reason = "segment attached with align_of::<usize>(); every offset in this layout is a multiple of 8"
            )]
            // SAFETY: as for `id`.
            barrier2: unsafe {
                base_ptr
                    .add(
                        std::mem::size_of::<AtomicIsize>()
                            + std::mem::size_of::<AtomicUsize>()
                            + std::mem::size_of::<usize>() * num_pes,
                    )
                    .cast::<usize>()
            },
            #[expect(
                clippy::cast_ptr_alignment,
                reason = "segment attached with align_of::<usize>(); every offset in this layout is a multiple of 8"
            )]
            // SAFETY: as for `id`.
            tokens: unsafe {
                base_ptr
                    .add(
                        std::mem::size_of::<AtomicIsize>()
                            + std::mem::size_of::<AtomicUsize>()
                            + std::mem::size_of::<usize>() * num_pes * 2,
                    )
                    .cast::<AtomicU64>()
            },
            #[expect(
                clippy::cast_ptr_alignment,
                reason = "segment attached with align_of::<usize>(); every offset in this layout is a multiple of 8"
            )]
            // SAFETY: as for `id`.
            status: unsafe {
                base_ptr
                    .add(
                        std::mem::size_of::<AtomicIsize>()
                            + std::mem::size_of::<AtomicUsize>()
                            + std::mem::size_of::<usize>() * num_pes * 3,
                    )
                    .cast::<AtomicU64>()
            },
            // barrier3: unsafe { base_ptr.add(std::mem::size_of::<AtomicUsize>() + std::mem::size_of::<usize>()) as *mut usize + std::mem::size_of::<usize>()*num_pes*2},
            my_pe: pe,
            num_pes,
            job_id,
            allocs: Arc::new(RwLock::new(vec![])),
        }
    }

    //TODO update this to a dissemination barrier or someother optimized shmem barrier
    /// # Safety
    /// All PEs of the job must have attached the shared `alloc` segment (via `new`), and only the barrier protocol may touch the `mutex`, `id` and `barrier` words concurrently.
    pub(crate) unsafe fn barrier(&self) {
        let _allocs = self.allocs.read();
        // SAFETY: the `barrier1`/`barrier2` pointers address `num_pes` usizes inside the shared `alloc` segment, which `_shmem` keeps mapped for the life of `self`, and they are aligned by construction in `new`; `AtomicUsize` has the layout of `usize`, and all accesses go through atomic loads and stores because other PEs write these words concurrently.
        let barrier1 = unsafe {
            std::slice::from_raw_parts(self.barrier1.cast::<AtomicUsize>(), self.num_pes)
        };
        // SAFETY: the `barrier1`/`barrier2` pointers address `num_pes` usizes inside the shared `alloc` segment, which `_shmem` keeps mapped for the life of `self`, and they are aligned by construction in `new`; `AtomicUsize` has the layout of `usize`, and all accesses go through atomic loads and stores because other PEs write these words concurrently.
        let barrier2 = unsafe {
            std::slice::from_raw_parts(self.barrier2.cast::<AtomicUsize>(), self.num_pes)
        };
        // Wait for all PEs to reach this point

        for i in 0..self.num_pes {
            while barrier2[i].load(Ordering::SeqCst) != 0 {
                std::thread::yield_now();
            }
        }
        if self.my_pe == 0 {
            // SAFETY: `self.id` points to an aligned `AtomicUsize` inside the shared `alloc` segment, which `_shmem` keeps mapped for the life of `self`, and it is only accessed atomically.
            unsafe { (*self.id).fetch_add(1, Ordering::SeqCst) };
            // SAFETY: `self.id` points to an aligned `AtomicUsize` inside the shared `alloc` segment, which `_shmem` keeps mapped for the life of `self`, and it is only accessed atomically.
            barrier1[self.my_pe].store(
                unsafe { (*self.id).load(Ordering::SeqCst) },
                Ordering::SeqCst,
            );
        }
        while barrier1[0].load(Ordering::SeqCst) == 0 {
            std::thread::yield_now();
        }
        // SAFETY: `self.id` points to an aligned `AtomicUsize` inside the shared `alloc` segment, which `_shmem` keeps mapped for the life of `self`, and it is only accessed atomically.
        let id = unsafe { (*self.id).load(Ordering::SeqCst) };
        barrier1[self.my_pe].store(id, Ordering::SeqCst);
        for i in 1..self.num_pes {
            while barrier1[i].load(Ordering::SeqCst) < id {
                std::thread::yield_now();
            }
        }
        barrier2[self.my_pe].store(1, Ordering::SeqCst);
        if self.my_pe == 0 {
            // SAFETY: `self.mutex` is non-null (base of the shared `alloc` segment, kept mapped by `_shmem`) and points to an aligned `AtomicIsize` that is only accessed atomically.
            unsafe { self.mutex.as_ref() }
                .unwrap()
                .fetch_add(self.num_pes as isize, Ordering::SeqCst);
        }
        // SAFETY: `self.mutex` is non-null (base of the shared `alloc` segment, kept mapped by `_shmem`) and points to an aligned `AtomicIsize` that is only accessed atomically.
        unsafe { self.mutex.as_ref() }
            .unwrap()
            .fetch_sub(1, Ordering::SeqCst);
        // SAFETY: `self.mutex` is non-null (base of the shared `alloc` segment, kept mapped by `_shmem`) and points to an aligned `AtomicIsize` that is only accessed atomically.
        while unsafe { self.mutex.as_ref() }
            .unwrap()
            .load(Ordering::SeqCst)
            != 0
        {}
        // Reset barrier
        barrier1[self.my_pe].store(0, Ordering::SeqCst);
        for i in 0..self.num_pes {
            while barrier1[i].load(Ordering::SeqCst) != 0 {
                std::thread::yield_now();
            }
        }
        barrier2[self.my_pe].store(0, Ordering::SeqCst);
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    /// # Safety
    /// Same as `barrier`: every PE in `pes` must call this collectively, and the shared `alloc` segment must be attached and used only through this protocol.
    pub(crate) unsafe fn alloc(
        &self,
        data_size: usize,
        align: usize,
        pes: &[usize],
    ) -> ShmemDistEmuAlloc {
        let mut allocs = self.allocs.write();
        // SAFETY: the `barrier1`/`barrier2` pointers address `num_pes` usizes inside the shared `alloc` segment, which `_shmem` keeps mapped for the life of `self`, and they are aligned by construction in `new`; `AtomicUsize` has the layout of `usize`, and all accesses go through atomic loads and stores because other PEs write these words concurrently.
        let barrier1 = unsafe {
            std::slice::from_raw_parts(self.barrier1.cast::<AtomicUsize>(), self.num_pes)
        };
        // SAFETY: the `barrier1`/`barrier2` pointers address `num_pes` usizes inside the shared `alloc` segment, which `_shmem` keeps mapped for the life of `self`, and they are aligned by construction in `new`; `AtomicUsize` has the layout of `usize`, and all accesses go through atomic loads and stores because other PEs write these words concurrently.
        let barrier2 = unsafe {
            std::slice::from_raw_parts(self.barrier2.cast::<AtomicUsize>(), self.num_pes)
        };
        // println!("trying to alloc! {:?} {:?} {:?}",self.my_pe, barrier1,barrier2);
        // let barrier3 = std::slice::from_raw_parts_mut(self.barrier1, self.num_pes) ;
        let mut sub_alloc_pe_id = None;
        let mut pe_map = HashMap::new();
        for (i, pe) in pes.iter().enumerate() {
            pe_map.insert(*pe, i);
            if *pe == self.my_pe {
                sub_alloc_pe_id = Some(i);
            }
            while barrier2[*pe].load(Ordering::SeqCst) != 0 {
                std::thread::yield_now();
            }
        }
        let sub_alloc_pe_id = sub_alloc_pe_id.expect("pe not in sub alloc list");
        // let mut pes_clone = pes.clone();
        // let first_pe = pes_clone.next().unwrap();

        // let mut pes_len = 1;

        if sub_alloc_pe_id == 0 {
            // SAFETY: `self.mutex` is non-null (base of the shared `alloc` segment, kept mapped by `_shmem`) and points to an aligned `AtomicIsize` that is only accessed atomically.
            while unsafe { self.mutex.as_ref() }
                .unwrap()
                .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                std::thread::yield_now();
            }
            // SAFETY: `self.id` points to an aligned `AtomicUsize` inside the shared `alloc` segment, which `_shmem` keeps mapped for the life of `self`, and it is only accessed atomically.
            unsafe { (*self.id).fetch_add(1, Ordering::SeqCst) };
            // SAFETY: `self.id` points to an aligned `AtomicUsize` inside the shared `alloc` segment, which `_shmem` keeps mapped for the life of `self`, and it is only accessed atomically.
            let id = unsafe { (*self.id).load(Ordering::SeqCst) };
            barrier1[self.my_pe].store(id, Ordering::SeqCst);
            for pe in pes.iter() {
                while barrier1[*pe].load(Ordering::SeqCst) != id {
                    std::thread::yield_now();
                }
            }
        } else {
            while barrier1[pes[0]].load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            // SAFETY: `self.id` points to an aligned `AtomicUsize` inside the shared `alloc` segment, which `_shmem` keeps mapped for the life of `self`, and it is only accessed atomically.
            let id = unsafe { (*self.id).load(Ordering::SeqCst) };
            barrier1[self.my_pe].store(id, Ordering::SeqCst);

            for pe in pes.iter() {
                while barrier1[*pe].load(Ordering::SeqCst) != id {
                    std::thread::yield_now();
                }
            }
        }
        let (padding, size, align) = calc_alloc_padding_size_align(data_size, align);

        let n = pes.len();
        // SAFETY: `id` points to an aligned `AtomicUsize` in the shared `alloc` segment, kept mapped by `_shmem`.
        let alloc_id = unsafe { &*self.id }.load(Ordering::SeqCst);
        // space for this allocation's own collective barrier generation counter + one index
        // register per potential root PE
        let coll_meta_size =
            std::mem::size_of::<AtomicUsize>() + n * std::mem::size_of::<AtomicUsize>();

        // xpmem backing (every PE exports its own region): all PEs of the allocation agree through the shared control
        // state whether it worked; on any failure on any PE they all use the shared segment below instead.
        let mode = layout();
        let xp = if n > 1 && mode != Layout::Shared {
            if mode == Layout::PerPeShm {
                // every PE of the allocation gets a segment of its own: the fit test is size x PEs
                set_pes_on_node(n);
            }
            // SAFETY: same collective, attached-segment contract as this fn's own; the sizes describe this allocation.
            let r = unsafe {
                self.try_xpmem_alloc(
                    mode,
                    pes,
                    sub_alloc_pe_id,
                    size,
                    align,
                    coll_meta_size,
                    alloc_id,
                )
            };
            set_pes_on_node(1);
            r
        } else {
            None
        };
        let (shmem, my_base_ptr, coll_meta_offset, global_len) = if let Some((shmem, my_base_ptr)) =
            xp
        {
            (
                shmem,
                my_base_ptr,
                XP_META_OFF,
                XP_META_OFF + coll_meta_size,
            )
        } else {
            // extra shmem-local (not shared with other allocations) space for this
            // allocation's own collective barrier generation counter + one index
            // register per potential root PE
            let coll_meta_offset = size * n;
            let shmem = attach_to_shmem(
                n,
                self.job_id,
                size * n + coll_meta_size,
                align,
                &alloc_id.to_string(),
                alloc_id,
                sub_alloc_pe_id == 0,
            );
            // SAFETY: the segment holds `size * n + coll_meta_size` bytes and `sub_alloc_pe_id < n`, so the offset stays inside it.
            let my_base_ptr = unsafe { shmem.base_ptr().add(size * sub_alloc_pe_id) };
            barrier2[self.my_pe].store(my_base_ptr as usize, Ordering::SeqCst); //save the start of my segment in my address space

            if sub_alloc_pe_id == 0 {
                // SAFETY: `coll_meta_offset..+coll_meta_size` lies inside the segment (see its size above) and no other PE
                // touches the counters before the barrier below, which this PE (the leader) reaches only after the fill.
                let start = unsafe { shmem.base_ptr().add(coll_meta_offset) };
                // SAFETY: as above.
                unsafe { std::ptr::write_bytes(start, 0, coll_meta_size) };
            }

            #[expect(
                clippy::cast_ptr_alignment,
                reason = "segment base is aligned to the allocation's align, which calc_alloc_padding_size_align raises to at least align_of::<usize>()"
            )]
            //temporarily use the first element of the shared segment as a counter barrier
            // SAFETY: the segment base is non-null, aligned to `align` (at least `align_of::<usize>()`, see
            // `calc_alloc_padding_size_align`; the mapping is page aligned but the base sits after the header word and
            // its padding) and large enough for one `AtomicIsize`, which every PE of the allocation only accesses atomically.
            let cnt = unsafe { AtomicIsize::from_ptr(shmem.base_ptr().cast::<isize>()) };
            if sub_alloc_pe_id == 0 {
                cnt.fetch_add(pes.len() as isize, Ordering::SeqCst);
            }
            cnt.fetch_sub(1, Ordering::SeqCst);
            while cnt.load(Ordering::SeqCst) != 0 {}
            // every PE of the allocation has mapped the segment (the counter above): its name is no longer needed
            if sub_alloc_pe_id == 0
                && let Some(segment) = shmem.shmem.as_ref()
            {
                segment.unlink_name();
            }
            (shmem, my_base_ptr, coll_meta_offset, size * n)
        };
        let addrs = barrier2
            .iter()
            .map(|a| a.load(Ordering::SeqCst))
            .collect::<Vec<usize>>();
        trace!(
            "attached {:?} {:?} my offset: {:?}",
            self.my_pe,
            shmem.base_ptr(),
            my_base_ptr
        );
        barrier1[self.my_pe].store(0, Ordering::SeqCst);
        for pe in pes.into_iter() {
            while barrier1[*pe].load(Ordering::SeqCst) != 0 {
                std::thread::yield_now();
            }
        }
        barrier2[self.my_pe].store(0, Ordering::SeqCst);
        if sub_alloc_pe_id == 0 {
            // SAFETY: `self.mutex` is non-null (base of the shared `alloc` segment, kept mapped by `_shmem`) and points to an aligned `AtomicIsize` that is only accessed atomically.
            unsafe { self.mutex.as_ref() }
                .unwrap()
                .store(0, Ordering::SeqCst);
        }

        let alloc = ShmemDistEmuAlloc::new(
            my_base_ptr,
            data_size,
            padding,
            my_base_ptr,
            data_size,
            size,
            shmem.base_ptr(),
            global_len,
            sub_alloc_pe_id,
            pe_map,
            addrs,
            self.allocs.clone(),
            Arc::new(shmem),
            coll_meta_offset,
        )
        .expect("failed to create shmem alloc");
        allocs.push(alloc.clone());
        trace!(target: "shmem","current allocs: {:?}", allocs);
        alloc
    }

    /// Set up one allocation with per-PE xpmem regions (called by every PE of the allocation, with the control state of
    /// `alloc` in the "all PEs are in" state).  Returns the handle (a small shared segment with the counters and the
    /// collective registers, plus the xpmem regions) and this PE's region base, or `None` -- on EVERY PE -- when any PE
    /// failed to export or any attach failed.  `barrier2[my_pe]` is set to this PE's region base (the address the other
    /// PEs use to translate addresses in messages).
    ///
    /// # Safety
    /// Same as `alloc`: every PE in `pes` must call this collectively, and the shared `alloc` segment must be attached
    /// and used only through this protocol.
    unsafe fn try_xpmem_alloc(
        &self,
        mode: Layout,
        pes: &[usize],
        my_idx: usize,
        size: usize,
        align: usize,
        coll_meta_size: usize,
        alloc_id: usize,
    ) -> Option<(ShmemDistEmuHandle, *mut u8)> {
        let n = pes.len();
        let leader = my_idx == 0;
        // SAFETY: the `barrier2`, `tokens` and `status` pointers each address `num_pes` words inside the shared `alloc`
        // segment, which `_shmem` keeps mapped for the life of `self`; they are aligned by construction in `new`, and
        // every access is an atomic load or store because other PEs write these words concurrently.
        let barrier2 = unsafe {
            std::slice::from_raw_parts(self.barrier2.cast::<AtomicUsize>(), self.num_pes)
        };
        // SAFETY: as for `barrier2`.
        let tokens = unsafe { std::slice::from_raw_parts(self.tokens, self.num_pes) };
        // SAFETY: as for `barrier2`.
        let status = unsafe { std::slice::from_raw_parts(self.status, self.num_pes) };

        let mut small = attach_to_shmem(
            n,
            self.job_id,
            XP_META_OFF + coll_meta_size,
            std::mem::align_of::<usize>(),
            &format!("{alloc_id}x"),
            alloc_id,
            leader,
        );
        let sb = small.base_ptr();
        if leader {
            // SAFETY: the small segment holds `XP_META_OFF + coll_meta_size` bytes, and no other PE uses the counters
            // before the first `sync` below, which the leader reaches only after this fill.
            let start = unsafe { sb.add(XP_META_OFF) };
            // SAFETY: as above.
            unsafe { std::ptr::write_bytes(start, 0, coll_meta_size) };
        }
        // counter barrier number `i` of the small segment (each is used exactly once per allocation)
        let sync = |i: usize| {
            // SAFETY: `i` is one of the few counter indices (0..=2) that fit before `XP_META_OFF`; the counter is aligned
            // and only accessed atomically.
            let slot = unsafe { sb.add(i * std::mem::size_of::<AtomicIsize>()) };
            #[expect(
                clippy::cast_ptr_alignment,
                reason = "slot i * 8 of a segment attached with align_of::<usize>()"
            )]
            // SAFETY: as above.
            let c = unsafe { AtomicIsize::from_ptr(slot.cast::<isize>()) };
            if leader {
                c.fetch_add(n as isize, Ordering::SeqCst);
            }
            c.fetch_sub(1, Ordering::SeqCst);
            while c.load(Ordering::SeqCst) != 0 {
                std::thread::yield_now();
            }
        };

        let pe_seg_id = |pe: usize| format!("{alloc_id}_pe{pe}");
        let quiet = |f: &mut dyn FnMut() -> ShmemSegment| -> Option<ShmemSegment> {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f())).ok()
        };
        let (owner, token) = if mode == Layout::Xpmem {
            let (o, t) = create_xpmem_segment(size);
            (Some(o), t)
        } else {
            match quiet(&mut || {
                attach_memfd_segment(
                    self.job_id,
                    size,
                    align,
                    &pe_seg_id(self.my_pe),
                    alloc_id,
                    true,
                )
            }) {
                Some(o) => (Some(o), 1),
                None => (None, NO_TOKEN),
            }
        };
        let my_base = owner
            .as_ref()
            .map_or(std::ptr::null_mut(), |o| o.base_ptr());
        let mut ok = token != NO_TOKEN;
        // test hook: LAMELLAR_SHMEM_DIST_EMU_XPMEM_FAIL_PE=<world pe> makes that PE report a failed setup (exercises the fallback)
        if std::env::var("LAMELLAR_SHMEM_DIST_EMU_XPMEM_FAIL_PE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            == Some(self.my_pe)
        {
            ok = false;
        }
        tokens[self.my_pe].store(token, Ordering::SeqCst);
        status[self.my_pe].store(0, Ordering::SeqCst);
        barrier2[self.my_pe].store(my_base as usize, Ordering::SeqCst);
        sync(0); // every PE has exported its region (or failed to)
        // every PE has mapped the small segment by now: drop its name, so a process that exits before the deferred free of an
        // xpmem region has run (and so never drops this segment) cannot leave the file in /dev/shm
        if let Some(sh) = small.shmem.as_ref() {
            sh.unlink_name();
        }

        let mut bases = vec![0usize; n];
        let mut peers: Vec<Option<ShmemSegment>> = Vec::with_capacity(n);
        for (i, pe) in pes.iter().enumerate() {
            if i == my_idx {
                bases[i] = my_base as usize;
                peers.push(None);
                continue;
            }
            let seg = if ok {
                if mode == Layout::Xpmem {
                    attach_xpmem_peer(tokens[*pe].load(Ordering::SeqCst), size, *pe)
                } else if tokens[*pe].load(Ordering::SeqCst) == NO_TOKEN {
                    None
                } else {
                    quiet(&mut || {
                        attach_memfd_segment(
                            self.job_id,
                            size,
                            align,
                            &pe_seg_id(*pe),
                            alloc_id,
                            false,
                        )
                    })
                }
            } else {
                None
            };
            match seg {
                Some(s) => {
                    bases[i] = s.base_ptr() as usize;
                    peers.push(Some(s));
                }
                None => {
                    ok = false;
                    peers.push(None);
                }
            }
        }
        status[self.my_pe].store(if ok { 1 } else { 2 }, Ordering::SeqCst);
        sync(1); // every PE has attached (or failed)
        // nobody opens this PE's segment by name any more: drop its side file now rather than when the allocation is freed
        if let Some(o) = owner.as_ref() {
            o.unlink_name();
        }
        let all_ok = pes.iter().all(|pe| status[*pe].load(Ordering::SeqCst) == 1);
        if !all_ok {
            if self.my_pe == pes[0] {
                eprintln!(
                    "lamellar: per-PE setup ({mode:?}) of a shmem allocation failed on some PE; using a shared segment for it"
                );
            }
            // detach everywhere, wait for all, and only then remove the exports
            for p in peers.iter().flatten() {
                p.release_peer();
            }
            sync(2);
            drop(peers);
            drop(owner);
            drop(small);
            return None;
        }
        let shmem = small.shmem.take();
        let handle = ShmemDistEmuHandle {
            base_addr: sb,
            shmem,
            xp: Some(XpmemSet {
                deferred: mode == Layout::Xpmem,
                pe_bases: bases,
                owner,
                peers,
                n,
            }),
        };
        Some((handle, my_base))
    }

    pub(crate) fn get_alloc_from_start_addr(
        &self,
        mem_addr: CommAllocAddr,
    ) -> AllocResult<ShmemDistEmuAlloc> {
        let allocs = self.allocs.read();
        for alloc in allocs.iter() {
            if alloc.start() == mem_addr.0 {
                return Ok(alloc.clone());
            }
        }
        Err(AllocError::LocalNotFound(mem_addr))
    }

    pub(crate) fn local_addr(&self, remote_pe: usize, remote_addr: usize) -> Option<usize> {
        let allocs = self.allocs.read();
        for alloc in allocs.iter() {
            let remote_start = alloc.remote_addrs[remote_pe];
            if remote_start <= remote_addr && remote_addr < remote_start + alloc.data_num_bytes {
                return Some(alloc.data as usize + (remote_addr - remote_start));
            }
        }
        None
    }

    pub(crate) fn one_sided_alloc_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
        num_bytes: usize,
    ) -> CommAlloc {
        let allocs = self.allocs.read();
        for alloc in allocs.iter() {
            let remote_start = alloc.remote_addrs[remote_pe];
            if remote_start <= remote_addr && remote_addr < remote_start + alloc.data_num_bytes {
                let remote_src_addr =
                    alloc.pe_base_offset(remote_pe) + (remote_addr - remote_start);
                return OneSidedShmemDistEmuAlloc {
                    data: (remote_src_addr) as *mut u8,
                    data_num_bytes: num_bytes,
                    remote_pe,
                    alloc: alloc.clone(),
                }
                .into();
            }
        }
        panic!(
            "failed to find remote addr {:x} on pe {}",
            remote_addr, remote_pe
        );
    }

    pub(crate) fn local_alloc_and_offset_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
    ) -> Option<(CommAlloc, usize)> {
        let allocs = self.allocs.read();
        for alloc in allocs.iter() {
            let remote_start = alloc.remote_addrs[remote_pe];
            if remote_start <= remote_addr && remote_addr < remote_start + alloc.data_num_bytes {
                return Some((alloc.clone().into(), remote_addr - remote_start));
            }
        }
        None
    }
    pub(crate) fn remote_addr(&self, remote_pe: usize, local_addr: usize) -> Option<usize> {
        let allocs = self.allocs.read();
        for alloc in allocs.iter() {
            if alloc.data as usize <= local_addr
                && local_addr < alloc.data as usize + alloc.data_num_bytes
            {
                return Some(alloc.remote_addrs[remote_pe] + (local_addr - alloc.data as usize));
            }
        }
        None
    }
}
