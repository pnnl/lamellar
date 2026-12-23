use std::sync::Arc;

use tracing::trace;

use crate::{
    AsLamellarBuffer, LamellarBuffer, RdmaHandle, Remote,
    active_messaging::AMCounters,
    lamellae::{
        CommAllocAddr, CommAllocInner, CommAllocRdma, RdmaGetBufferHandle, RdmaGetHandle,
        RdmaGetIntoBufferHandle,
    },
    memregion::MemregionRdmaInputInner,
    scheduler::Scheduler,
};

/// A typed window onto memory that the runtime treats as **registered with the network** and whose lifetime is
/// managed elsewhere (the slice itself neither owns nor frees it).
///
/// Invariants every producer must uphold, because consumers rely on them without checking:
/// * the memory is registered (or otherwise directly addressable by the NIC) for as long as the slice, and any
///   clone or sub-slice of it, is in use. Input and buffer wrappers report `is_registered() == true` for it, which
///   lets the libfabric backends skip their staging copy;
/// * the memory stays valid, and is not freed or moved, until the transfer using it completes;
/// * for a get destination, nothing else reads or writes it while the transfer is in flight.
///
/// A slice built over [`CommAllocInner::Raw`] carries no ownership at all, so these are entirely the creator's
/// responsibility. Do not wrap arbitrary caller memory (stack, heap, `.data`) in one; use
/// `MemregionRdmaInputInner::Unregistered` (puts) or `UnregisteredSlice` (gets), which declare the memory
/// unregistered so the backends stage it.
#[derive(Debug, Clone)]
pub(crate) struct CommSlice<T> {
    pub(crate) inner_alloc: Arc<CommAllocInner>,
    pub(crate) _phantom: std::marker::PhantomData<T>,
}

// unsafe impl<T> Send for CommSlice<T> {}
// unsafe impl<T> Sync for CommSlice<T> {}

impl<T> CommSlice<T> {
    pub(crate) fn as_slice(&self) -> &[T] {
        // SAFETY: every `CommSlice` producer guarantees the memory holds `len` valid `T`s, aligned and alive while the slice
        // (or a clone) exists (the type invariants above). Reading a get destination while a transfer
        // into it is in flight is excluded by the third invariant, not by this fn (BE-SLICE1).
        unsafe { std::slice::from_raw_parts(self.as_ptr(), self.len()) }
    }
    /// # Safety
    /// No other reference to the memory may be live while the returned slice is, and no transfer may be in flight
    /// on it.
    pub(crate) unsafe fn as_mut_slice(&mut self) -> &mut [T] {
        // SAFETY: every `CommSlice` producer guarantees the memory holds `len` valid `T`s, aligned and alive while the slice
        // (or a clone) exists (the type invariants above). The caller guarantees exclusivity.
        unsafe { std::slice::from_raw_parts_mut(self.as_mut_ptr(), self.len()) }
    }
    pub(crate) unsafe fn as_casted_slice<R>(&self) -> Option<&[R]> {
        let len = self.len() * std::mem::size_of::<T>() / std::mem::size_of::<R>();
        if len * std::mem::size_of::<R>() != self.len() * std::mem::size_of::<T>() {
            return None; // size mismatch
        }
        let ptr = self.as_mut_ptr().cast::<R>();
        // SAFETY: `ptr` is the start of this slice's allocation and `len` elements of `R` cover exactly the same bytes (checked above); validity, alignment of `R` and aliasing are the caller's obligation per this unsafe fn's contract.
        Some(unsafe { std::slice::from_raw_parts_mut(ptr, len) })
    }

    /// Reads element `index` as an atomic `usize`, for memory that another PE writes through the network.
    ///
    /// A plain read of a `CommSlice` element (through `as_slice`, `Deref` or indexing) is an ordinary Rust read:
    /// the compiler may assume nothing else changes the value and hoist it out of a loop, so a `while
    /// slice[i] != expected` wait on a remotely written word is undefined behaviour and may never exit (review
    /// finding CORE-9). This is the read to use in such a wait; it pairs with the atomic writes the remote side
    /// performs (a NIC put or atomic lands as a whole word).
    ///
    /// Only defined for `T` with the size and alignment of `usize`; the `repr(u64)` enums and the `usize`
    /// counters this crate keeps in registered memory all qualify.
    pub(crate) fn atomic_load_usize(
        &self,
        index: usize,
        order: std::sync::atomic::Ordering,
    ) -> usize {
        const {
            assert!(std::mem::size_of::<T>() == std::mem::size_of::<usize>());
            assert!(std::mem::align_of::<T>() == std::mem::align_of::<usize>());
        }
        assert!(
            index < self.len(),
            "CommSlice index {index} out of range (len {})",
            self.len()
        );
        // SAFETY: `index < self.len()` (checked above), so the offset stays inside this slice's allocation.
        let slot = unsafe { self.as_mut_ptr().add(index) }.cast::<usize>();
        // SAFETY: `slot` is a live, aligned `usize`-sized slot inside this slice's allocation (`T` has the size and
        // alignment of `usize`, checked at compile time above), and it comes from the allocation's address, not from
        // a reference.
        let word = unsafe { std::sync::atomic::AtomicUsize::from_ptr(slot) };
        word.load(order)
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn sub_slice(&self, range: impl std::ops::RangeBounds<usize>) -> Self {
        let (start, len) = crate::utils::range_to_start_len(range, self.len(), "slice");
        trace!(
            "subslice start: {} new size: {} ({} {})",
            start,
            len,
            start * std::mem::size_of::<T>(),
            len * std::mem::size_of::<T>()
        );
        CommSlice {
            inner_alloc: Arc::new(self.inner_alloc.sub_alloc(
                start * std::mem::size_of::<T>(),
                len * std::mem::size_of::<T>(),
            )),
            _phantom: std::marker::PhantomData,
        }
    }
    pub(crate) fn as_mut_ptr(&self) -> *mut T {
        self.inner_alloc.addr().as_mut_ptr()
    }
    pub(crate) fn as_ptr(&self) -> *const T {
        self.inner_alloc.addr().as_ptr()
    }
    pub(crate) fn len(&self) -> usize {
        self.inner_alloc.size() / std::mem::size_of::<T>()
    }

    pub(crate) fn usize_addr(&self) -> usize {
        self.inner_alloc.addr().into()
    }

    pub(crate) fn index_addr(&self, index: usize) -> CommAllocAddr {
        assert!(index < self.len());
        self.inner_alloc.addr() + index * std::mem::size_of::<T>()
    }

    pub(crate) unsafe fn from_raw_parts(data: *const T, len: usize) -> Self {
        CommSlice {
            inner_alloc: Arc::new(CommAllocInner::Raw(
                data as usize,
                len * std::mem::size_of::<T>(),
            )),
            _phantom: std::marker::PhantomData,
        }
    }

    pub(crate) fn contains(&self, addr: &usize) -> bool {
        self.inner_alloc.contains(addr)
    }

    /// See [`CommAllocInner::wait_rma`].
    pub(crate) fn wait_rma(&self) {
        self.inner_alloc.wait_rma()
    }

    /// See [`CommAllocInner::wait_collectives`].
    #[allow(dead_code)]
    pub(crate) fn wait_collectives(&self) {
        self.inner_alloc.wait_collectives()
    }

    // pub(crate) fn num_bytes(&self) -> usize {
    //     self.info.size() * std::mem::size_of::<T>()
    // }
}

impl<T> CommAllocRdma for CommSlice<T> {
    unsafe fn put<U: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: U,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<U> {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in put: CommSlice<{:?}> vs put<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe { self.inner_alloc.put(scheduler, counters, src, pe, offset) }
    }
    unsafe fn put_blocking<U: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        src: U,
        pe: usize,
        offset: usize,
    ) {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in put_blocking: CommSlice<{:?}> vs put_blocking<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe { self.inner_alloc.put_blocking(_scheduler, src, pe, offset) }
    }
    unsafe fn put_unmanaged<U: Remote>(&self, src: U, pe: usize, offset: usize) {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in put_unmanaged: CommSlice<{:?}> vs put_unmanaged<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        trace!("put_unmanaged called on CommSlice {:?}", self.as_ptr(),);
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe { self.inner_alloc.put_unmanaged(src, pe, offset) }
    }
    unsafe fn put_flag_unmanaged<U: Remote>(&self, src: U, pe: usize, offset: usize) {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in put_flag_unmanaged: CommSlice<{:?}> vs put_flag_unmanaged<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe { self.inner_alloc.put_flag_unmanaged(src, pe, offset) }
    }
    unsafe fn put_buffer<U: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<U>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<U> {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in put_buffer: CommSlice<{:?}> vs put_buffer<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe {
            self.inner_alloc
                .put_buffer(scheduler, counters, src, pe, offset)
        }
    }
    unsafe fn put_buffer_unmanaged<U: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<U>>,
        pe: usize,
        offset: usize,
    ) {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in put_buffer_unmanaged: CommSlice<{:?}> vs put_buffer_unmanaged<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe { self.inner_alloc.put_buffer_unmanaged(src, pe, offset) }
    }

    unsafe fn put_all<U: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: U,
        offset: usize,
    ) -> RdmaHandle<U> {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in put_all: CommSlice<{:?}> vs put_all<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe { self.inner_alloc.put_all(scheduler, counters, src, offset) }
    }
    unsafe fn put_all_unmanaged<U: Remote>(&self, src: U, offset: usize) {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in put_all_unmanaged: CommSlice<{:?}> vs put_all_unmanaged<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe { self.inner_alloc.put_all_unmanaged(src, offset) }
    }
    unsafe fn put_all_buffer<U: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<U>>,
        offset: usize,
    ) -> RdmaHandle<U> {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in put_all_buffer: CommSlice<{:?}> vs put_all_buffer<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe {
            self.inner_alloc
                .put_all_buffer(scheduler, counters, src, offset)
        }
    }
    unsafe fn put_all_buffer_unmanaged<U: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<U>>,
        offset: usize,
    ) {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in put_all_buffer_unmanaged: CommSlice<{:?}> vs put_all_buffer_unmanaged<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe { self.inner_alloc.put_all_buffer_unmanaged(src, offset) }
    }
    unsafe fn get<U: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<U> {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in get: CommSlice<{:?}> vs get<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe { self.inner_alloc.get(scheduler, counters, pe, offset) }
    }
    unsafe fn blocking_get<U: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
    ) -> U {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in get: CommSlice<{:?}> vs get<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe { self.inner_alloc.blocking_get(_scheduler, pe, offset) }
    }
    unsafe fn get_buffer<U: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<U> {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in get_buffer: CommSlice<{:?}> vs get_buffer<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe {
            self.inner_alloc
                .get_buffer(scheduler, counters, pe, offset, len)
        }
    }
    unsafe fn blocking_get_buffer<U: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> Vec<U> {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in get_buffer: CommSlice<{:?}> vs get_buffer<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe {
            self.inner_alloc
                .blocking_get_buffer(_scheduler, pe, offset, len)
        }
    }
    unsafe fn get_into_buffer<U: Remote, B: AsLamellarBuffer<U>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<U, B>,
    ) -> RdmaGetIntoBufferHandle<U, B> {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in get_into_buffer: CommSlice<{:?}> vs get_into_buffer<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe {
            self.inner_alloc
                .get_into_buffer(scheduler, counters, pe, offset, dst)
        }
    }
    unsafe fn blocking_get_into_buffer<U: Remote, B: AsLamellarBuffer<U>>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<U, B>,
    ) {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in get_into_buffer: CommSlice<{:?}> vs get_into_buffer<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe {
            self.inner_alloc
                .blocking_get_into_buffer(_scheduler, pe, offset, dst)
        }
    }
    unsafe fn get_into_buffer_unmanaged<U: Remote, B: AsLamellarBuffer<U>>(
        &self,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<U, B>,
    ) {
        if std::any::type_name::<T>() != std::any::type_name::<U>() {
            println!(
                "Type mismatch in get_into_buffer_unmanaged: CommSlice<{:?}> vs get_into_buffer_unmanaged<{:?}>",
                std::any::type_name::<T>(),
                std::any::type_name::<U>()
            );
        }
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // slice's allocation (offsets are relative to it, as for the slice).
        unsafe { self.inner_alloc.get_into_buffer_unmanaged(pe, offset, dst) }
    }
}

impl<T> std::ops::Deref for CommSlice<T> {
    type Target = [T];
    fn deref(&self) -> &Self::Target {
        // SAFETY: every `CommSlice` producer guarantees the memory holds `len` valid `T`s, aligned and alive while the slice
        // (or a clone) exists (the type invariants above). As for `as_slice` (BE-SLICE1).
        unsafe { std::slice::from_raw_parts(self.as_ptr(), self.len()) }
    }
}

impl<T> std::ops::DerefMut for CommSlice<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: every `CommSlice` producer guarantees the memory holds `len` valid `T`s, aligned and alive while the slice
        // (or a clone) exists (the type invariants above). Exclusivity rests on `&mut self`
        // only as far as no clone or sub-slice aliases it, which this safe impl does not check (BE-SLICE1).
        unsafe { std::slice::from_raw_parts_mut(self.as_mut_ptr(), self.len()) }
    }
}

impl CommSlice<usize> {
    /// Writes element `index` atomically: the store counterpart of [`atomic_load_usize`](Self::atomic_load_usize),
    /// for words in registered memory that other PEs also put to or read. Unlike a write through `DerefMut`, it forms
    /// no `&mut` over memory other handles may be using.
    pub(crate) fn atomic_store_usize(
        &self,
        index: usize,
        val: usize,
        order: std::sync::atomic::Ordering,
    ) {
        assert!(
            index < self.len(),
            "CommSlice index {index} out of range (len {})",
            self.len()
        );
        // SAFETY: `index < self.len()` (checked above), so the offset stays inside this slice's allocation.
        let slot = unsafe { self.as_mut_ptr().add(index) };
        // SAFETY: `slot` is a live, aligned `usize` inside this slice's allocation, derived from the allocation's
        // address, not from a reference.
        let word = unsafe { std::sync::atomic::AtomicUsize::from_ptr(slot) };
        word.store(val, order);
    }
}
