use crate::{
    Backend,
    lamellae::{
        AllocError, AllocResult, CollectiveOpKind, CommAlloc, CommAllocAddr, CommAllocInner,
        comm::atomic::atomic_type_supported,
        comm::{AtomicOpType, CommInfo, CommProgress, CommShutdown},
    },
};

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::{Arc, Weak};

/// One entry of an allocation table: the allocation's size (so lookups and `mem_occupied` need not upgrade) and a
/// weak handle. The table does not keep an allocation alive; the last handle frees it (see `Drop for LocalAlloc`).
#[derive(Debug)]
pub(crate) struct AllocEntry {
    pub(crate) size: usize,
    pub(crate) alloc: Weak<LocalAlloc>,
}

impl AllocEntry {
    pub(crate) fn new(alloc: &Arc<LocalAlloc>) -> Self {
        AllocEntry {
            size: alloc.num_bytes(),
            alloc: Arc::downgrade(alloc),
        }
    }

    /// Whether `addr` lies inside the allocation that starts at `start` (never true for a zero-size allocation).
    pub(crate) fn contains(&self, start: usize, addr: usize) -> bool {
        start <= addr && addr < start + self.size
    }
}

/// Allocations by start address. Lookups must not drop an upgraded handle while holding the lock: if it is the last
/// one, its `Drop` takes the same lock.
pub(crate) type AllocTable = Arc<Mutex<HashMap<usize, AllocEntry>>>;

/// What a `LocalAlloc` does when its last handle goes away.
pub(crate) enum AllocOwner {
    /// Allocated by this backend with `real` (the layout rounded up to one byte, as `alloc_bytes` allocated it):
    /// drop the table entry, then deallocate with `real`.
    Owned {
        real: std::alloc::Layout,
        table: AllocTable,
    },
    /// Caller-owned memory (`register_external`): drop the table entry only.
    External { table: AllocTable },
    /// A view into `parent`, which it keeps alive.
    Sub { _parent: Arc<LocalAlloc> },
}

pub(crate) struct LocalAlloc {
    pub(crate) ptr: *mut u8,
    pub(crate) layout: std::alloc::Layout,
    pub(crate) owner: AllocOwner,
}

impl std::fmt::Debug for LocalAlloc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.owner {
            AllocOwner::Owned { .. } => "owned",
            AllocOwner::External { .. } => "external",
            AllocOwner::Sub { .. } => "sub",
        };
        f.debug_struct("LocalAlloc")
            .field("ptr", &self.ptr)
            .field("layout", &self.layout)
            .field("kind", &kind)
            .finish()
    }
}

/// Drop `start`'s table entry if it is the dead one of the allocation being dropped. A live entry at the same
/// address belongs to a newer registration of the same external range and stays.
fn remove_dead_entry(table: &AllocTable, start: usize) {
    let mut table = table.lock();
    if table
        .get(&start)
        .is_some_and(|entry| entry.alloc.strong_count() == 0)
    {
        table.remove(&start);
    }
}

impl Drop for LocalAlloc {
    fn drop(&mut self) {
        match &self.owner {
            AllocOwner::Owned { real, table } => {
                // the entry goes first: until the dealloc below, no new allocation can reuse this address
                remove_dead_entry(table, self.ptr as usize);
                // SAFETY: `ptr` was returned by `std::alloc::alloc(real)` in `alloc_bytes` and is freed only here, once
                // the last handle (every sub-allocation holds its parent) is gone.
                unsafe { std::alloc::dealloc(self.ptr, *real) };
            }
            AllocOwner::External { table } => remove_dead_entry(table, self.ptr as usize),
            AllocOwner::Sub { .. } => {}
        }
    }
}

// SAFETY: `ptr` is a heap allocation this backend owns (or a registered external range) that is freed only when the
// last handle goes away (sub-allocations keep their parent); nothing is tied to the creating thread. Element accesses
// go through the RDMA/atomic/collective paths, whose callers exclude conflicting access.
unsafe impl Send for LocalAlloc {}
// SAFETY: as for `Send`; `&LocalAlloc` only exposes the address and the bounds-checked accessors below.
unsafe impl Sync for LocalAlloc {}

impl LocalAlloc {
    pub(crate) fn start(&self) -> usize {
        self.ptr as usize
    }

    /// Number of whole `T`s the allocation holds.
    pub(crate) fn num_elems<T>(&self) -> usize {
        self.num_bytes() / std::mem::size_of::<T>()
    }

    /// Pointer to element `index`, after checking that `len` elements from it lie inside the allocation. The pointer
    /// need not be aligned for `T` (a sub-allocation can start anywhere), so the accessors below copy bytes.
    pub(crate) fn elem_ptr<T>(&self, index: usize, len: usize) -> *mut T {
        assert!(
            index
                .checked_add(len)
                .is_some_and(|end| end <= self.num_elems::<T>()),
            "element range {index}..{index}+{len} exceeds the allocation ({} bytes of {})",
            self.num_bytes(),
            std::any::type_name::<T>()
        );
        // in bounds (checked above), so this is the pointer `add` would give
        self.ptr.cast::<T>().wrapping_add(index)
    }

    /// Copy the `len` elements at `index` into a new `Vec` (bounds-checked).
    ///
    /// # Safety
    /// Those elements must hold valid `T`s and no other thread may write them during the call.
    pub(crate) unsafe fn read_vec<T: Copy>(&self, index: usize, len: usize) -> Vec<T> {
        let src = self.elem_ptr::<T>(index, len);
        let mut v = Vec::<T>::with_capacity(len);
        // SAFETY: `src` is valid for `len * size_of::<T>()` reads (checked), the fresh `Vec` for as many writes; a byte
        // copy needs no alignment, and a new `Vec` cannot overlap the allocation.
        unsafe {
            std::ptr::copy_nonoverlapping(
                src.cast_const().cast::<u8>(),
                v.as_mut_ptr().cast::<u8>(),
                len * std::mem::size_of::<T>(),
            )
        };
        // SAFETY: the copy initialized all `len` elements (valid `T`s per the caller), within capacity.
        unsafe { v.set_len(len) };
        v
    }

    /// Copy `dst.len()` elements at `index` into `dst` (bounds-checked; `dst` may overlap the allocation).
    ///
    /// # Safety
    /// Those elements must hold valid `T`s and no other thread may write them during the call.
    pub(crate) unsafe fn read_into<T: Copy>(&self, index: usize, dst: &mut [T]) {
        let src = self.elem_ptr::<T>(index, dst.len());
        // SAFETY: `src` is valid for the reads (checked) and `dst` is an exclusive borrow valid for as many writes; a
        // byte copy needs no alignment and `ptr::copy` allows overlap.
        unsafe {
            std::ptr::copy(
                src.cast_const().cast::<u8>(),
                dst.as_mut_ptr().cast::<u8>(),
                std::mem::size_of_val(dst),
            )
        };
    }

    /// Copy `len` elements from `src` to element `index` (bounds-checked; `src` may point into the allocation).
    ///
    /// # Safety
    /// `src` must be valid for reads of `len` `T`s, and no other thread may access the destination elements during
    /// the call.
    pub(crate) unsafe fn write_from<T: Copy>(&self, index: usize, src: *const T, len: usize) {
        let dst = self.elem_ptr::<T>(index, len);
        // SAFETY: `dst` is valid for the writes (checked) and the caller vouches for `src`; a byte copy needs no
        // alignment and `ptr::copy` allows overlap.
        unsafe {
            std::ptr::copy(
                src.cast::<u8>(),
                dst.cast::<u8>(),
                len * std::mem::size_of::<T>(),
            )
        };
    }

    /// Address of element `offset` for an atomic op: panics unless the element lies inside the allocation and is
    /// aligned for `T` (a misaligned atomic is UB, and a sub-allocation need not be aligned).
    pub(crate) fn atomic_addr<T>(&self, offset: usize) -> CommAllocAddr {
        let addr = self.elem_ptr::<T>(offset, 1) as usize;
        assert!(
            addr.is_multiple_of(std::mem::align_of::<T>()),
            "atomic op on address {addr:#x} not aligned for {}",
            std::any::type_name::<T>()
        );
        CommAllocAddr(addr)
    }

    pub(crate) fn num_bytes(&self) -> usize {
        self.layout.size()
    }
    pub(crate) fn sub_alloc(
        self: &Arc<Self>,
        offset: usize,
        len: usize,
    ) -> AllocResult<Arc<LocalAlloc>> {
        if offset + len > self.layout.size() {
            return Err(AllocError::InvalidSubAlloc(offset, len));
        }
        // SAFETY: `offset + len <= size` was checked above, so this stays inside the allocation.
        let new_data = unsafe { self.ptr.add(offset) };
        Ok(Arc::new(LocalAlloc {
            ptr: new_data,
            layout: std::alloc::Layout::from_size_align(len, self.layout.align()).unwrap(),
            owner: AllocOwner::Sub {
                _parent: self.clone(),
            },
        }))
    }

    pub(crate) fn leak(self: Arc<Self>) -> Option<CommAllocAddr> {
        None
    }

    pub(crate) fn wait(&self) {
        // Local memory is always ready
    }
}

impl From<Arc<LocalAlloc>> for CommAlloc {
    fn from(alloc: Arc<LocalAlloc>) -> Self {
        CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::LocalAlloc(alloc)),
            // alloc_type: CommAllocType::Fabric,
        }
    }
}

#[derive(Debug)]
pub(crate) struct LocalComm {
    pub(crate) num_pes: usize,
    pub(crate) my_pe: usize,
    pub(crate) allocs: AllocTable,
    pub(crate) heap_allocs: AllocTable,
}

impl LocalComm {
    pub(crate) fn new() -> LocalComm {
        LocalComm {
            num_pes: 1,
            my_pe: 0,
            allocs: Arc::new(Mutex::new(HashMap::new())),
            heap_allocs: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl CommShutdown for LocalComm {
    // a single PE in one process: nothing is shared, nothing outlives the process
    fn force_shutdown(&self) {}
}

impl CommProgress for LocalComm {
    fn flush_all(&self) {}
    fn wait_all(&self) {}
    fn barrier(&self) {}
}

impl CommInfo for LocalComm {
    fn my_pe(&self) -> usize {
        self.my_pe
    }
    fn num_pes(&self) -> usize {
        self.num_pes
    }
    fn backend(&self) -> Backend {
        Backend::Local
    }
    fn atomic_avail<T: 'static>(&self) -> bool {
        atomic_type_supported::<T>()
    }
    fn atomic_op_avail<T: 'static>(&self, _op: AtomicOpType) -> bool {
        atomic_type_supported::<T>()
    }

    fn collective_avail<T: 'static>(&self, _op: CollectiveOpKind) -> bool {
        true // all collectives are available since they are all noop
    }
}
