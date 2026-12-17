use std::{
    mem::MaybeUninit,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use pin_project::{pin_project, pinned_drop};
use tracing::trace;

use crate::{
    LamellarTask,
    active_messaging::AMCounters,
    lamellae::{
        CommAllocRdma,
        comm::rdma::{
            RdmaGetBufferFuture, RdmaGetBufferHandle, RdmaGetFuture, RdmaGetHandle,
            RdmaGetIntoBufferFuture, RdmaGetIntoBufferHandle, RdmaHandle, RdmaPutFuture, Remote,
            take_filled_vec,
        },
    },
    memregion::{AsLamellarBuffer, LamellarBuffer, MemregionRdmaInputInner},
    warnings::RuntimeWarning,
};

use super::{
    Scheduler,
    fabric::{LibfabricSafeBasicAlloc, LibfabricSafeBasicStaging, OneSidedLibfabricSafeBasicAlloc},
};

pub(super) enum AllocOp<T: Remote> {
    Put(usize, T),
    PutBuf(usize, MemregionRdmaInputInner<T>),
    PutAll(Vec<usize>, T),
    PutAllBuf(Vec<usize>, MemregionRdmaInputInner<T>),
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicPutFuture<T: Remote> {
    my_pe: usize,
    alloc: LibfabricSafeBasicAlloc,
    offset: usize,
    op: AllocOp<T>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    /// Registered copy of an unregistered source that is too large for the
    /// inject path (see `Ofi::staging_alloc`); must outlive the DMA, so it is
    /// held until the future completes.
    staging: Option<LibfabricSafeBasicStaging>,
    local_op: bool,
    wait_cnt: Option<usize>,
    /// Issued to the network and its completion not yet observed: a drop must wait for it (H-9).
    in_flight: bool,
}

impl<T: Remote> LibfabricSafeBasicPutFuture<T> {
    fn inner_put(&self, pe: usize, src: &[T]) {
        trace!(
            "putting src: {:x} dst: {:x} len: {} num bytes {}",
            src.as_ptr() as usize,
            self.alloc.start() + self.offset,
            src.len(),
            std::mem::size_of_val(src)
        );
        unsafe {
            LibfabricSafeBasicAlloc::inner_put(&self.alloc, pe, self.offset, src, false)
                .expect("error in put")
        };
    }

    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let (src, registered): (&[T], bool) = match &self.op {
            AllocOp::Put(_, src) | AllocOp::PutAll(_, src) => (std::slice::from_ref(src), false),
            AllocOp::PutBuf(_, src) | AllocOp::PutAllBuf(_, src) => {
                // SAFETY: this PutBuf/PutAllBuf input is not written until this put completes: the `CommAllocRdma::put_*buffer`
                // that built the future is an unsafe fn whose contract ("Sources") requires exactly that of its caller.
                (unsafe { src.as_slice() }, src.is_registered())
            }
        };
        // Below the inject size rxm copies the source into its own buffers;
        // registered sources are DMA'd from where they are.
        if !registered
            && std::mem::size_of_val(src) >= self.alloc.ofi.inject_size()
            && let Some(staging) = self
                .alloc
                .ofi
                .staging_alloc(std::mem::size_of_val(src), std::mem::align_of::<T>())
        {
            // SAFETY: `staging` was allocated with `size_of_val(src)` bytes aligned for `T` and is held only by this
            // future; it holds stale bytes, so it is viewed as `[MaybeUninit<T>]` and filled before it is read as `[T]`
            // below.
            unsafe {
                staging
                    .as_mut_slice::<MaybeUninit<T>>()
                    .write_copy_of_slice(src)
            };
            self.staging = Some(staging);
        }
        let src: &[T] = match &self.staging {
            Some(staging) => unsafe { staging.as_slice::<T>() },
            None => src,
        };
        match &self.op {
            AllocOp::Put(pe, _) | AllocOp::PutBuf(pe, _) => self.inner_put(*pe, src),
            AllocOp::PutAll(pes, _) | AllocOp::PutAllBuf(pes, _) => {
                for pe in pes {
                    self.inner_put(*pe, src);
                }
            }
        }

        self.in_flight = !self.local_op;

        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        self.exec_op();
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            if !self.local_op {
                self.alloc.ofi.wait_all().unwrap();
                self.in_flight = false;
            }
            drop(self); // its drop guard reads `in_flight`
        })
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricSafeBasicPutFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        // Dropped while the operation is in flight (select, timeout, task abort, or polled and then dropped): the
        // NIC may still be writing the destination or staging block, or reading the source or staging block, all
        // freed right after this returns. Wait for this PE's one-sided operations to complete (H-9).
        if self.in_flight
            && let Err(e) = self.alloc.ofi.wait_all()
        {
            tracing::warn!("libfabric operation of a dropped handle failed: {:?}", e);
        }
    }
}

impl<T: Remote> From<LibfabricSafeBasicPutFuture<T>> for RdmaHandle<T> {
    fn from(f: LibfabricSafeBasicPutFuture<T>) -> RdmaHandle<T> {
        RdmaHandle {
            future: RdmaPutFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote> Future for LibfabricSafeBasicPutFuture<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        if !self.local_op {
            let mut wait_cnt = self.wait_cnt;
            self.alloc.ofi.try_wait(&mut wait_cnt);
            self.wait_cnt = wait_cnt;
            if self.wait_cnt.is_some() {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.in_flight = false;
        }

        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicGetFuture<T> {
    alloc: LibfabricSafeBasicAlloc,
    pe: usize,
    offset: usize,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    /// Written by the GET (or by `copy_out` from `staging`); initialised once the GET has completed.
    result: Box<MaybeUninit<T>>,
    staging: Option<LibfabricSafeBasicStaging>,
    local_op: bool,
    wait_cnt: Option<usize>,
    /// Issued to the network and its completion not yet observed: a drop must wait for it (H-9).
    in_flight: bool,
}

impl<T: Remote> LibfabricSafeBasicGetFuture<T> {
    fn new(
        alloc: LibfabricSafeBasicAlloc,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> Self {
        let staging = alloc
            .ofi
            .staging_alloc(std::mem::size_of::<T>(), std::mem::align_of::<T>());
        let local_op = pe == alloc.ofi.my_pe;
        LibfabricSafeBasicGetFuture {
            alloc,
            pe,
            offset,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            result: Box::new_uninit(),
            staging,
            local_op,
            wait_cnt: None,
            in_flight: false,
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn exec_at(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        trace!("getting at: {:?} {:?} ", self.pe, self.offset);
        unsafe {
            // Uninitialised destination: the staging block (registered scratch holding stale bytes) or `result`.
            let dst: &mut [MaybeUninit<T>] = match &self.staging {
                Some(staging) => staging.as_mut_slice::<MaybeUninit<T>>(),
                None => std::slice::from_mut(&mut *self.result),
            };
            self.alloc
                .inner_get(self.pe, self.offset, dst, false)
                .expect("error in get");
        }
        self.in_flight = !self.local_op;
        self.spawned = true;
    }

    fn copy_out(&mut self) {
        if let Some(staging) = self.staging.take() {
            // SAFETY: called only after the GET is known complete (see `take_result`), so the GET no longer writes the
            // block; it is aligned and sized for one `T` and viewed as `MaybeUninit<T>`.
            *self.result = unsafe { staging.as_slice::<MaybeUninit<T>>()[0] };
        }
    }

    /// The fetched value.
    ///
    /// # Safety
    ///
    /// Only once the GET is known complete (`wait_all` returned, or `try_wait` cleared `wait_cnt`: the read counter
    /// covers every GET issued before it), or it was a local copy (`local_op`). A failed post panics in `inner_get` and
    /// a counter error panics in the wait, so a failed GET never gets here, also not one that failed after some of its
    /// chunks landed. `copy_out` must have run first. Then every byte of `result` has been written: by the local or
    /// same-node copy, by the network GET straight into it, or by `copy_out` from the completed staging block. `T:
    /// Copy`, so it can be read again by a later poll.
    unsafe fn take_result(&self) -> T {
        // SAFETY: `result` is fully written (this fn's contract) with the source PE's bytes, a valid `T` by the
        // `get` contract.
        unsafe { self.result.assume_init_read() }
    }

    pub(crate) fn block(mut self) -> T {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_at();
            if !self.local_op {
                self.alloc.ofi.wait_all().unwrap();
                self.in_flight = false;
            }
            self.copy_out();
            // SAFETY: see `take_result`; the wait above has returned.
            unsafe { self.take_result() }
        })
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<T> {
        self.exec_at();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for LibfabricSafeBasicGetFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        // Dropped while the operation is in flight (select, timeout, task abort, or polled and then dropped): the
        // NIC may still be writing the destination or staging block, or reading the source or staging block, all
        // freed right after this returns. Wait for this PE's one-sided operations to complete (H-9).
        if self.in_flight
            && let Err(e) = self.alloc.ofi.wait_all()
        {
            tracing::warn!("libfabric operation of a dropped handle failed: {:?}", e);
        }
    }
}

impl<T: Remote> From<LibfabricSafeBasicGetFuture<T>> for RdmaGetHandle<T> {
    fn from(f: LibfabricSafeBasicGetFuture<T>) -> RdmaGetHandle<T> {
        RdmaGetHandle {
            future: RdmaGetFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote> Future for LibfabricSafeBasicGetFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_at();
        }

        if !self.local_op {
            let mut wait_cnt = self.wait_cnt;
            self.alloc.ofi.try_wait(&mut wait_cnt);
            self.wait_cnt = wait_cnt;
            if self.wait_cnt.is_some() {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.in_flight = false;
        }
        self.copy_out();
        // SAFETY: see `take_result`; the completion check above reported done.
        Poll::Ready(unsafe { self.take_result() })
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicGetBufferFuture<T> {
    alloc: LibfabricSafeBasicAlloc,
    pe: usize,
    offset: usize,
    len: usize,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    /// Capacity `len`, length 0 until completion: its spare capacity is the GET destination, or is filled from
    /// `staging` by `copy_out`.
    result: Vec<T>,
    /// Registered scratch destination (see `Ofi::staging_alloc`). None =>
    /// GET straight into `result`.
    staging: Option<LibfabricSafeBasicStaging>,
    local_op: bool,
    wait_cnt: Option<usize>,
    /// Issued to the network and its completion not yet observed: a drop must wait for it (H-9).
    in_flight: bool,
}

impl<T: Remote> LibfabricSafeBasicGetBufferFuture<T> {
    fn new(
        alloc: LibfabricSafeBasicAlloc,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> Self {
        let staging = alloc
            .ofi
            .staging_alloc(len * std::mem::size_of::<T>(), std::mem::align_of::<T>());
        // Length 0 until completion: either its spare capacity is the GET destination, or `copy_out` fills the spare
        // capacity from `staging`. `take_filled_vec` sets the length once the GET is known complete.
        let result = Vec::with_capacity(len);
        let local_op = pe == alloc.ofi.my_pe;
        LibfabricSafeBasicGetBufferFuture {
            alloc,
            pe,
            offset,
            len,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            result,
            staging,
            local_op,
            wait_cnt: None,
            in_flight: false,
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn exec_at(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        trace!("getting at: {:?} {:?} ", self.pe, self.offset);
        unsafe {
            // Uninitialised destination: the staging block (registered scratch holding stale bytes) or the spare
            // capacity of `result`.
            let dst: &mut [MaybeUninit<T>] = match &self.staging {
                Some(staging) => staging.as_mut_slice::<MaybeUninit<T>>(),
                None => &mut self.result.spare_capacity_mut()[..self.len],
            };
            self.alloc
                .inner_get(self.pe, self.offset, dst, false)
                .expect("error in get_buffer");
            self.in_flight = !self.local_op;
            self.spawned = true;
        }
    }

    // Only valid once the GET is known complete; staging drops here and
    // returns its block to the pool.
    fn copy_out(&mut self) {
        if let Some(staging) = self.staging.take() {
            // SAFETY: called only after the GET is known complete (see `take_result`), so the GET no longer writes the
            // block; it is aligned and sized for `len` elements and viewed as `MaybeUninit<T>`.
            let staged = unsafe { staging.as_slice::<MaybeUninit<T>>() };
            self.result.spare_capacity_mut()[..self.len].copy_from_slice(staged);
        }
    }

    /// The fetched elements.
    ///
    /// # Safety
    ///
    /// Only once the GET is known complete (`wait_all` returned, or `try_wait` cleared `wait_cnt`: the read counter
    /// covers every GET issued before it), or it was a local copy (`local_op`). A failed post panics in `inner_get` and
    /// a counter error panics in the wait, so a failed GET never gets here, also not one that failed after some of its
    /// chunks landed. `copy_out` must have run first. Then the first `len` elements of `result`'s spare capacity have
    /// been written: by the local or same-node copy, by the network GET straight into it, or by `copy_out` from the
    /// completed staging block.
    unsafe fn take_result(&mut self) -> Vec<T> {
        // SAFETY: the first `len` spare elements are written with the source PE's bytes, valid `T`s by the
        // `get_buffer` contract (this fn's contract); a second call gets an empty Vec.
        unsafe { take_filled_vec(&mut self.result, self.len) }
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_at();

            if !self.local_op {
                self.alloc.ofi.wait_all().unwrap();
                self.in_flight = false;
            }
            self.copy_out();
            // SAFETY: see `take_result`; the wait above has returned.
            unsafe { self.take_result() }
        })
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_at();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for LibfabricSafeBasicGetBufferFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        // Dropped while the operation is in flight (select, timeout, task abort, or polled and then dropped): the
        // NIC may still be writing the destination or staging block, or reading the source or staging block, all
        // freed right after this returns. Wait for this PE's one-sided operations to complete (H-9).
        if self.in_flight
            && let Err(e) = self.alloc.ofi.wait_all()
        {
            tracing::warn!("libfabric operation of a dropped handle failed: {:?}", e);
        }
    }
}

impl<T: Remote> From<LibfabricSafeBasicGetBufferFuture<T>> for RdmaGetBufferHandle<T> {
    fn from(f: LibfabricSafeBasicGetBufferFuture<T>) -> RdmaGetBufferHandle<T> {
        RdmaGetBufferHandle {
            future: RdmaGetBufferFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote> Future for LibfabricSafeBasicGetBufferFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_at();
        }
        if !self.local_op {
            let mut wait_cnt = self.wait_cnt;
            self.alloc.ofi.try_wait(&mut wait_cnt);
            self.wait_cnt = wait_cnt;
            if self.wait_cnt.is_some() {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.in_flight = false;
        }
        self.copy_out();
        // SAFETY: see `take_result`; the completion check above reported done.
        Poll::Ready(unsafe { self.take_result() })
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicGetIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    my_pe: usize,
    alloc: LibfabricSafeBasicAlloc,
    pe: usize,
    offset: usize,
    dst: LamellarBuffer<T, B>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    /// Registered scratch destination, only when `dst`'s backing store is
    /// not itself registered memory (see `Ofi::staging_alloc`).
    staging: Option<LibfabricSafeBasicStaging>,
    local_op: bool,
    wait_cnt: Option<usize>,
    /// Issued to the network and its completion not yet observed: a drop must wait for it (H-9).
    in_flight: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricSafeBasicGetIntoBufferFuture<T, B> {
    fn new(
        alloc: LibfabricSafeBasicAlloc,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> Self {
        let staging = if dst.is_registered() {
            None
        } else {
            alloc.ofi.staging_alloc(
                std::mem::size_of_val(dst.as_slice()),
                std::mem::align_of::<T>(),
            )
        };
        let my_pe = alloc.ofi.my_pe;
        LibfabricSafeBasicGetIntoBufferFuture {
            my_pe,
            alloc,
            pe,
            offset,
            dst,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            staging,
            local_op: pe == my_pe,
            wait_cnt: None,
            in_flight: false,
        }
    }

    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        unsafe {
            // The staging block is registered scratch holding stale bytes: the get writes it through a
            // `MaybeUninit<T>` view, and `copy_out` reads it as `[T]` only after completion.
            match &self.staging {
                Some(staging) => LibfabricSafeBasicAlloc::inner_get(
                    &self.alloc,
                    self.pe,
                    self.offset,
                    staging.as_mut_slice::<MaybeUninit<T>>(),
                    false,
                ),
                None => LibfabricSafeBasicAlloc::inner_get(
                    &self.alloc,
                    self.pe,
                    self.offset,
                    self.dst.as_mut_slice(),
                    false,
                ),
            }
            .expect("error in get_into_buffer");
        };
        self.in_flight = !self.local_op;
        self.spawned = true;
    }

    fn copy_out(&mut self) {
        if let Some(staging) = self.staging.take() {
            self.dst
                .as_mut_slice()
                .copy_from_slice(unsafe { staging.as_slice::<T>() });
        }
    }

    pub(crate) fn block(mut self) {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            if !self.local_op {
                self.alloc.ofi.wait_all().unwrap();
                self.in_flight = false;
            }
            self.copy_out();
        })
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop for LibfabricSafeBasicGetIntoBufferFuture<T, B> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        // Dropped while the operation is in flight (select, timeout, task abort, or polled and then dropped): the
        // NIC may still be writing the destination or staging block, or reading the source or staging block, all
        // freed right after this returns. Wait for this PE's one-sided operations to complete (H-9).
        if self.in_flight
            && let Err(e) = self.alloc.ofi.wait_all()
        {
            tracing::warn!("libfabric operation of a dropped handle failed: {:?}", e);
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<LibfabricSafeBasicGetIntoBufferFuture<T, B>>
    for RdmaGetIntoBufferHandle<T, B>
{
    fn from(f: LibfabricSafeBasicGetIntoBufferFuture<T, B>) -> RdmaGetIntoBufferHandle<T, B> {
        RdmaGetIntoBufferHandle {
            future: RdmaGetIntoBufferFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for LibfabricSafeBasicGetIntoBufferFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        if !self.local_op {
            let mut wait_cnt = self.wait_cnt;
            self.alloc.ofi.try_wait(&mut wait_cnt);
            self.wait_cnt = wait_cnt;
            if self.wait_cnt.is_some() {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.in_flight = false;
        }
        self.copy_out();
        Poll::Ready(())
    }
}

/// PUT with no completion handle. Registered sources and sources below the
/// inject size keep the original fire-and-forget semantics (rxm copies the
/// latter into its own buffers). A larger heap source is staged through
/// registered memory and completed synchronously, since nothing could
/// otherwise keep the staging block alive until the DMA finishes.
///
/// # Safety
/// `src` must stay valid until the put completes: registered sources and sources below the inject size are fine as is,
/// a larger unregistered `src` is staged and completed here; `offset` must lie within `alloc` (checked by `inner_put`).
/// `src` must also not be written (locally or by RDMA) until the put completes (the caller's `wait_all`).
unsafe fn put_buffer_unmanaged_impl<T: Remote>(
    alloc: &LibfabricSafeBasicAlloc,
    pes: impl Iterator<Item = usize>,
    offset: usize,
    src: &MemregionRdmaInputInner<T>,
    what: &str,
) {
    // SAFETY: this fn's contract: `src` is not written until the put completes (its only callers, the
    // `put_*buffer_unmanaged` impls, are unsafe fns whose `CommAllocRdma` contract requires it of their callers).
    let slice = unsafe { src.as_slice() };
    if src.is_registered() || std::mem::size_of_val(slice) < alloc.ofi.inject_size() {
        for pe in pes {
            // SAFETY: `slice` is `src`'s live slice and is either registered or below the inject size (the provider copies it at post time); the `None` staging fallback keeps the original fire-and-forget behaviour and relies on this fn's contract that `src` outlives the put; `inner_put` bounds-checks `offset` against the allocation.
            unsafe {
                LibfabricSafeBasicAlloc::inner_put(alloc, pe, offset, slice, false).expect(what);
            }
        }
        return;
    }
    match alloc
        .ofi
        .staging_alloc(std::mem::size_of_val(slice), std::mem::align_of::<T>())
    {
        Some(staging) => {
            // SAFETY: `staging` was allocated with `size_of_val(slice)` bytes aligned for `T` and is exclusively held
            // here; it holds stale bytes, so it is viewed as `[MaybeUninit<T>]` and filled by `write_copy_of_slice`
            // before it is read as `[T]`.
            unsafe {
                staging
                    .as_mut_slice::<MaybeUninit<T>>()
                    .write_copy_of_slice(slice);
            }
            // SAFETY: the staging region was just fully written by `write_copy_of_slice` above, is aligned for `T`, and
            // nothing mutates it while the slice is alive.
            let staged = unsafe { staging.as_slice::<T>() };
            for pe in pes {
                // SAFETY: `staged` is the registered staging block, which stays alive until `wait_all` below completes the puts; `inner_put` bounds-checks `offset` against the allocation.
                unsafe {
                    LibfabricSafeBasicAlloc::inner_put(alloc, pe, offset, staged, false)
                        .expect(what);
                }
            }
            alloc.ofi.wait_all().expect(what);
        }
        None => {
            for pe in pes {
                // SAFETY: `slice` is `src`'s live slice and is either registered or below the inject size (the provider copies it at post time); the `None` staging fallback keeps the original fire-and-forget behaviour and relies on this fn's contract that `src` outlives the put; `inner_put` bounds-checks `offset` against the allocation.
                unsafe {
                    LibfabricSafeBasicAlloc::inner_put(alloc, pe, offset, slice, false)
                        .expect(what);
                }
            }
        }
    }
}

/// Blocking GET into `dst`, routed through registered staging memory when
/// available so the provider never registers `dst` on the fly.
///
/// # Safety
/// `dst` must stay valid and exclusively accessible until the get completes (immediately for a blocking get);
/// `offset` must lie within `alloc` (checked by the inner get).
unsafe fn blocking_get_staged<T: Remote>(
    alloc: &LibfabricSafeBasicAlloc,
    pe: usize,
    offset: usize,
    dst: &mut [T],
    small: bool,
    what: &str,
) {
    let staging = alloc
        .ofi
        .staging_alloc(std::mem::size_of_val(dst), std::mem::align_of::<T>());
    // The staging block is registered scratch holding stale bytes, so the get writes it through a `MaybeUninit<T>`
    // view and it is read as `[T]` only after the blocking get has filled it.
    let res = match &staging {
        Some(staging) => {
            // SAFETY: `staging` is exclusively owned here and sized/aligned for `[T]` (`size_of_val(dst)` bytes,
            // `align_of::<T>()`); viewing it as `[MaybeUninit<T>]` asserts nothing about its contents.
            let target = unsafe { staging.as_mut_slice::<MaybeUninit<T>>() };
            // SAFETY: `target` is the exclusively held staging block; `blocking` is true so the get completes before
            // this returns, and the inner call bounds-checks `offset` against the allocation.
            unsafe { get_blocking(alloc, pe, offset, target, small) }
        }
        // SAFETY: `dst` is exclusively borrowed and valid until this returns (fn contract); `blocking` is true so the
        // get completes before this returns, and the inner call bounds-checks `offset` against the allocation.
        None => unsafe { get_blocking(alloc, pe, offset, dst, small) },
    };
    res.expect(what);
    if let Some(staging) = staging {
        // SAFETY: the blocking get above completed without error (an error panicked in `expect`) and filled the whole
        // staging region with the source PE's `T`s; it is aligned for `T` and not mutated while the slice is alive.
        dst.copy_from_slice(unsafe { staging.as_slice::<T>() });
    }
}

/// The blocking small or large inner get, for a destination of initialised `T`s or of uninitialised storage.
///
/// # Safety
/// As [`LibfabricSafeBasicAlloc::inner_get`], with `blocking` set.
unsafe fn get_blocking<U: Copy>(
    alloc: &LibfabricSafeBasicAlloc,
    pe: usize,
    offset: usize,
    target: &mut [U],
    small: bool,
) -> Result<(), libfabric::error::Error> {
    if small {
        // SAFETY: this fn's contract is `inner_get_small`'s, with `blocking` set.
        unsafe { LibfabricSafeBasicAlloc::inner_get_small(alloc, pe, offset, target, true) }
    } else {
        // SAFETY: this fn's contract is `inner_get`'s, with `blocking` set.
        unsafe { LibfabricSafeBasicAlloc::inner_get(alloc, pe, offset, target, true) }
    }
}

/// GET into a `LamellarBuffer` with no completion handle. A registered
/// backing store (memregions, `CommSlice`) keeps the original fire-and-forget
/// semantics; a heap backing store is staged and completed synchronously,
/// since nothing could otherwise copy the result out later.
///
/// # Safety
/// `dst` must stay valid and exclusively accessible until the get completes (immediately for a blocking get);
/// `offset` must lie within `alloc` (checked by the inner get).
unsafe fn get_into_buffer_unmanaged_impl<T: Remote, B: AsLamellarBuffer<T>>(
    alloc: &LibfabricSafeBasicAlloc,
    pe: usize,
    offset: usize,
    dst: &mut LamellarBuffer<T, B>,
) {
    if dst.is_registered() {
        // SAFETY: `dst` is a registered backing store; `blocking` is false, so per this fn's contract the caller keeps `dst` alive until the get completes, and `inner_get` bounds-checks `offset` against the allocation.
        unsafe {
            LibfabricSafeBasicAlloc::inner_get(alloc, pe, offset, dst.as_mut_slice(), false)
                .expect("error in get_into_buffer_unmanaged");
        }
    } else {
        // SAFETY: `blocking_get_staged` has the same contract as this fn, which the caller upholds; it completes the get before returning.
        unsafe {
            blocking_get_staged(
                alloc,
                pe,
                offset,
                dst.as_mut_slice(),
                false,
                "error in get_into_buffer_unmanaged",
            );
        }
    }
}

impl CommAllocRdma for LibfabricSafeBasicAlloc {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        LibfabricSafeBasicPutFuture {
            my_pe: self.ofi.my_pe,
            alloc: self.clone(),
            offset: offset,
            op: AllocOp::Put(pe, src),
            staging: None,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            local_op: pe == self.ofi.my_pe,
            wait_cnt: None,
            in_flight: false,
        }
        .into()
    }
    unsafe fn put_blocking<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        src: T,
        pe: usize,
        offset: usize,
    ) {
        unsafe {
            LibfabricSafeBasicAlloc::inner_put(&self, pe, offset, std::slice::from_ref(&src), true)
                .expect("error in put_blocking")
        };
    }
    unsafe fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        trace!(
            "put unamanaged dst: {pe}  offset: {offset} size_of<T> {}",
            std::mem::size_of::<T>()
        );
        unsafe {
            LibfabricSafeBasicAlloc::inner_put(
                &self,
                pe,
                offset,
                std::slice::from_ref(&src),
                std::mem::size_of::<T>() >= self.ofi.inject_size(), // stack src: only inject copies it
            )
            .expect("error in put_unmanaged")
        };
    }
    unsafe fn put_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        LibfabricSafeBasicPutFuture {
            my_pe: self.ofi.my_pe,
            alloc: self.clone(),
            offset,
            op: AllocOp::PutBuf(pe, src.into()),
            staging: None,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            local_op: pe == self.ofi.my_pe,
            wait_cnt: None,
            in_flight: false,
        }
        .into()
    }
    unsafe fn put_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) {
        let src = src.into();
        unsafe {
            put_buffer_unmanaged_impl(
                self,
                std::iter::once(pe),
                offset,
                &src,
                "error in put_buffer_unmanaged",
            )
        };
    }
    unsafe fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        offset: usize,
    ) -> RdmaHandle<T> {
        let pes = self.all_pes();
        LibfabricSafeBasicPutFuture {
            my_pe: self.ofi.my_pe,
            alloc: self.clone(),
            offset,
            op: AllocOp::PutAll(pes, src.into()),
            staging: None,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            local_op: false,
            wait_cnt: None,
            in_flight: false,
        }
        .into()
    }
    unsafe fn put_all_unmanaged<T: Remote>(&self, src: T, offset: usize) {
        for pe in self.all_pes() {
            unsafe {
                LibfabricSafeBasicAlloc::inner_put(
                    &self,
                    pe,
                    offset,
                    std::slice::from_ref(&src),
                    std::mem::size_of::<T>() >= self.ofi.inject_size(), // stack src: only inject copies it
                )
                .expect("error in put_all_unmanaged")
            };
        }
    }
    unsafe fn put_all_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) -> RdmaHandle<T> {
        let pes = self.all_pes();
        LibfabricSafeBasicPutFuture {
            my_pe: self.ofi.my_pe,
            alloc: self.clone(),
            offset,
            op: AllocOp::PutAllBuf(pes, src.into()),
            staging: None,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            local_op: false,
            wait_cnt: None,
            in_flight: false,
        }
        .into()
    }
    unsafe fn put_all_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) {
        let src = src.into();
        unsafe {
            put_buffer_unmanaged_impl(
                self,
                self.all_pes().into_iter(),
                offset,
                &src,
                "error in put_all_buffer_unmanaged",
            )
        };
    }

    unsafe fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T> {
        LibfabricSafeBasicGetFuture::new(self.clone(), scheduler, counters, pe, offset).into()
    }

    unsafe fn blocking_get<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
    ) -> T {
        let mut val = MaybeUninit::<T>::uninit();
        unsafe {
            blocking_get_staged(
                self,
                pe,
                offset,
                std::slice::from_mut(&mut val),
                true,
                "error in blocking_get",
            )
        };
        // SAFETY: the blocking get above has returned, so every byte of `val` was written, by the local or same-node
        // copy or by the network get (straight into `val` or copied out of its staging block after completion). A
        // failed get does not return here: every error of the issue or of the wait panics in this backend, and a failed
        // transfer never counts as complete. So no unwritten byte is read; the bytes are the source PE's `T`, a valid
        // `T` by the caller's contract.
        unsafe { val.assume_init() }
    }
    unsafe fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T> {
        LibfabricSafeBasicGetBufferFuture::new(self.clone(), scheduler, counters, pe, offset, len)
            .into()
    }
    unsafe fn blocking_get_buffer<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> Vec<T> {
        let mut dst = Vec::<T>::with_capacity(len);
        // SAFETY: `pe`/`offset` are in range for this allocation (fn contract); the destination is the spare capacity
        // of `dst`, live and exclusively borrowed until the blocking get returns.
        unsafe {
            blocking_get_staged(
                self,
                pe,
                offset,
                &mut dst.spare_capacity_mut()[..len],
                false,
                "error in blocking_get_buffer",
            )
        };
        // SAFETY: the blocking get above has returned, so the first `len` elements of `dst`'s spare capacity were
        // written, by the local or same-node copy or by the network get (straight into the spare capacity or copied out
        // of its staging block after completion). A failed get does not return here: every error of the issue or of the
        // wait panics in this backend, and a failed transfer never counts as complete. So the length never covers
        // unwritten bytes; the bytes are the source PE's `T`s, valid by the caller's contract.
        unsafe { dst.set_len(len) };
        dst
    }
    unsafe fn get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B> {
        LibfabricSafeBasicGetIntoBufferFuture::new(
            self.clone(),
            scheduler,
            counters,
            pe,
            offset,
            dst,
        )
        .into()
    }
    unsafe fn blocking_get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        mut dst: LamellarBuffer<T, B>,
    ) {
        if dst.is_registered() {
            unsafe {
                LibfabricSafeBasicAlloc::inner_get(&self, pe, offset, dst.as_mut_slice(), true)
                    .expect("error in blocking_get_into_buffer")
            };
        } else {
            unsafe {
                blocking_get_staged(
                    self,
                    pe,
                    offset,
                    dst.as_mut_slice(),
                    false,
                    "error in blocking_get_into_buffer",
                )
            };
        }
    }

    unsafe fn get_into_buffer_unmanaged<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        mut dst: LamellarBuffer<T, B>,
    ) {
        unsafe { get_into_buffer_unmanaged_impl(self, pe, offset, &mut dst) };
    }
}

impl CommAllocRdma for OneSidedLibfabricSafeBasicAlloc {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "put called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );

        LibfabricSafeBasicPutFuture {
            my_pe: self.alloc.ofi.my_pe,
            alloc: self.alloc.clone(),
            offset: offset,
            op: AllocOp::Put(pe, src),
            staging: None,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            local_op: pe == self.alloc.ofi.my_pe,
            wait_cnt: None,
            in_flight: false,
        }
        .into()
    }
    unsafe fn put_blocking<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        src: T,
        pe: usize,
        offset: usize,
    ) {
        assert_eq!(
            pe, self.remote_pe,
            "put_blocking called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        unsafe {
            LibfabricSafeBasicAlloc::inner_put(
                &self.alloc,
                pe,
                offset,
                std::slice::from_ref(&src),
                true,
            )
            .expect("error in put_blocking")
        };
    }
    unsafe fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        assert_eq!(
            pe, self.remote_pe,
            "put_unmanaged called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        unsafe {
            LibfabricSafeBasicAlloc::inner_put(
                &self.alloc,
                pe,
                offset,
                std::slice::from_ref(&src),
                std::mem::size_of::<T>() >= self.alloc.ofi.inject_size(), // stack src: only inject copies it
            )
            .expect("error in put_unmanaged")
        };
    }
    unsafe fn put_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "put_buffer called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );

        LibfabricSafeBasicPutFuture {
            my_pe: self.alloc.ofi.my_pe,
            alloc: self.alloc.clone(),
            offset,
            op: AllocOp::PutBuf(pe, src.into()),
            staging: None,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            local_op: pe == self.alloc.ofi.my_pe,
            wait_cnt: None,
            in_flight: false,
        }
        .into()
    }
    unsafe fn put_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) {
        assert_eq!(
            pe, self.remote_pe,
            "put_buffer_unmanaged called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let src = src.into();
        unsafe {
            put_buffer_unmanaged_impl(
                &self.alloc,
                std::iter::once(pe),
                offset,
                &src,
                "error in put_buffer_unmanaged",
            )
        };
    }
    unsafe fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        offset: usize,
    ) -> RdmaHandle<T> {
        // SAFETY: this method's `CommAllocRdma` contract for every PE of the allocation, which for a one-sided
        // allocation is `self.remote_pe` only.
        unsafe { self.put(scheduler, counters, src, self.remote_pe, offset) }
    }
    unsafe fn put_all_unmanaged<T: Remote>(&self, src: T, offset: usize) {
        // SAFETY: this method's `CommAllocRdma` contract for every PE of the allocation, which for a one-sided
        // allocation is `self.remote_pe` only.
        unsafe { self.put_unmanaged(src, self.remote_pe, offset) };
    }
    unsafe fn put_all_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) -> RdmaHandle<T> {
        // SAFETY: this method's `CommAllocRdma` contract for every PE of the allocation, which for a one-sided
        // allocation is `self.remote_pe` only.
        unsafe { self.put_buffer(scheduler, counters, src, self.remote_pe, offset) }
    }
    unsafe fn put_all_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) {
        // SAFETY: this method's `CommAllocRdma` contract for every PE of the allocation, which for a one-sided
        // allocation is `self.remote_pe` only.
        unsafe { self.put_buffer_unmanaged(src, self.remote_pe, offset) };
    }

    unsafe fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "get called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricSafeBasicGetFuture::new(self.alloc.clone(), scheduler, counters, pe, offset).into()
    }
    unsafe fn blocking_get<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
    ) -> T {
        assert_eq!(
            pe, self.remote_pe,
            "blocking_get called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let mut val = MaybeUninit::<T>::uninit();
        unsafe {
            blocking_get_staged(
                &self.alloc,
                pe,
                offset,
                std::slice::from_mut(&mut val),
                true,
                "error in blocking_get",
            )
        };
        // SAFETY: the blocking get above has returned, so every byte of `val` was written, by the local or same-node
        // copy or by the network get (straight into `val` or copied out of its staging block after completion). A
        // failed get does not return here: every error of the issue or of the wait panics in this backend, and a failed
        // transfer never counts as complete. So no unwritten byte is read; the bytes are the source PE's `T`, a valid
        // `T` by the caller's contract.
        unsafe { val.assume_init() }
    }
    unsafe fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "get_buffer called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricSafeBasicGetBufferFuture::new(
            self.alloc.clone(),
            scheduler,
            counters,
            pe,
            offset,
            len,
        )
        .into()
    }
    unsafe fn blocking_get_buffer<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> Vec<T> {
        assert_eq!(
            pe, self.remote_pe,
            "blocking_get_buffer called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let mut dst = Vec::<T>::with_capacity(len);
        // SAFETY: `pe`/`offset` are in range for this allocation (fn contract); the destination is the spare capacity
        // of `dst`, live and exclusively borrowed until the blocking get returns.
        unsafe {
            blocking_get_staged(
                &self.alloc,
                pe,
                offset,
                &mut dst.spare_capacity_mut()[..len],
                false,
                "error in blocking_get_buffer",
            )
        };
        // SAFETY: the blocking get above has returned, so the first `len` elements of `dst`'s spare capacity were
        // written, by the local or same-node copy or by the network get (straight into the spare capacity or copied out
        // of its staging block after completion). A failed get does not return here: every error of the issue or of the
        // wait panics in this backend, and a failed transfer never counts as complete. So the length never covers
        // unwritten bytes; the bytes are the source PE's `T`s, valid by the caller's contract.
        unsafe { dst.set_len(len) };
        dst
    }
    unsafe fn get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B> {
        assert_eq!(
            pe, self.remote_pe,
            "get_into_buffer called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricSafeBasicGetIntoBufferFuture::new(
            self.alloc.clone(),
            scheduler,
            counters,
            pe,
            offset,
            dst,
        )
        .into()
    }
    unsafe fn blocking_get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        mut dst: LamellarBuffer<T, B>,
    ) {
        assert_eq!(
            pe, self.remote_pe,
            "blocking_get_into_buffer called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        if dst.is_registered() {
            unsafe {
                LibfabricSafeBasicAlloc::inner_get(
                    &self.alloc,
                    pe,
                    offset,
                    dst.as_mut_slice(),
                    true,
                )
                .expect("error in blocking_get_into_buffer")
            };
        } else {
            unsafe {
                blocking_get_staged(
                    &self.alloc,
                    pe,
                    offset,
                    dst.as_mut_slice(),
                    false,
                    "error in blocking_get_into_buffer",
                )
            };
        }
    }
    unsafe fn get_into_buffer_unmanaged<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        mut dst: LamellarBuffer<T, B>,
    ) {
        assert_eq!(
            pe, self.remote_pe,
            "get_into_buffer_unmanaged called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        unsafe { get_into_buffer_unmanaged_impl(&self.alloc, pe, offset, &mut dst) };
    }
}
