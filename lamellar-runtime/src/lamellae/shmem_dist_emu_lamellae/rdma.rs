use std::{
    mem::MaybeUninit,
    pin::Pin,
    sync::{
        Arc,
        atomic::{Ordering, fence},
    },
    task::{Context, Poll},
};

use pin_project::{pin_project, pinned_drop};
use tracing::trace;

use crate::{
    LamellarTask,
    active_messaging::AMCounters,
    lamellae::{
        CommAllocAddr, CommAllocRdma, RdmaGetBufferFuture, RdmaGetBufferHandle, RdmaGetFuture,
        RdmaGetHandle, RdmaGetIntoBufferFuture, RdmaGetIntoBufferHandle,
        comm::rdma::{RdmaHandle, RdmaPutFuture, Remote},
        shmem_dist_emu_lamellae::fabric::{OneSidedShmemDistEmuAlloc, ShmemDistEmuAlloc},
    },
    memregion::{AsLamellarBuffer, LamellarBuffer, MemregionRdmaInputInner},
    warnings::RuntimeWarning,
};

use super::Scheduler;

pub(super) enum Op<T: Remote> {
    Put(T, CommAllocAddr),
    PutBuf(MemregionRdmaInputInner<T>, CommAllocAddr),
    PutAll(T, Vec<CommAllocAddr>),
    PutAllBuf(MemregionRdmaInputInner<T>, Vec<CommAllocAddr>),
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuFuture<T: Remote> {
    op: Op<T>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
}

impl<T: Remote> ShmemDistEmuFuture<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn inner_put_buf(src: &MemregionRdmaInputInner<T>, dst: &CommAllocAddr) {
        trace!(
            "putting src: {:?} dst: {:?} len: {} num bytes {}",
            src.as_ptr(),
            dst,
            src.len(),
            src.len() * std::mem::size_of::<T>()
        );
        // SAFETY: every constructor of `Op::PutBuf`/`Op::PutAllBuf` asserted `offset + src.num_bytes() <= num_bytes()`
        // for the allocation `dst` points into. `put_copy` handles a region put into itself (overlap).
        unsafe { crate::lamellae::shmem_lamellae::rdma::put_copy(src, *dst) };
    }

    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        match &mut self.op {
            // SAFETY: the constructor asserted `offset + size_of::<T>() <= num_bytes()` for `dst`'s allocation.
            Op::Put(src, dst) => unsafe { dst.as_mut_ptr::<T>().write_unaligned(*src) },
            Op::PutBuf(src, dst) => {
                ShmemDistEmuFuture::inner_put_buf(src, dst);
            }
            Op::PutAll(src, dsts) => {
                for dst in dsts {
                    // SAFETY: as for `Op::Put`, for each PE of the allocation.
                    unsafe { dst.as_mut_ptr::<T>().write_unaligned(*src) };
                }
            }
            Op::PutAllBuf(src, dsts) => {
                for dst in dsts {
                    ShmemDistEmuFuture::inner_put_buf(src, dst);
                }
            }
        }
        // Ensure the payload write above is visible to other PEs (separate
        // processes over shmem) before any completion notification referencing
        // it can be observed.
        fence(Ordering::SeqCst);

        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        self.exec_op();
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.spawn_task(async {}, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ShmemDistEmuFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T: Remote> From<ShmemDistEmuFuture<T>> for RdmaHandle<T> {
    fn from(f: ShmemDistEmuFuture<T>) -> RdmaHandle<T> {
        RdmaHandle {
            future: RdmaPutFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote> Future for ShmemDistEmuFuture<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuGetFuture<T> {
    src: CommAllocAddr,
    alloc: Option<super::fabric::ShmemDistEmuAlloc>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    result: MaybeUninit<T>, // written by exec_at; T: Copy so never needs dropping
}

impl<T: Remote> ShmemDistEmuGetFuture<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn exec_at(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        trace!("getting src: {:?} ", self.src);
        // The completion signal telling us this data is ready to read arrives
        // over a separate shmem write (the command queue's CmdMsg); pair with
        // the fence(Release) in put_unmanaged/exec_op to guarantee the payload
        // write is visible before we read it here.
        fence(Ordering::SeqCst);
        // SAFETY: the constructor asserted `offset + size_of::<T>() <= num_bytes()`, and `alloc` keeps the allocation
        // alive; the region holds valid `T`s per the memregion RDMA contract (the caller excludes racing writers).
        self.result = MaybeUninit::new(unsafe { self.src.as_ptr::<T>().read_unaligned() });
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> T {
        self.exec_at();
        // SAFETY: `exec_at` just initialized `result`.
        unsafe { self.result.assume_init() }
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<T> {
        self.exec_at();
        // SAFETY: `exec_at` just initialized `result`.
        let result = unsafe { self.result.assume_init() };
        let counters = self.counters.clone();
        self.scheduler
            .clone()
            .spawn_task(async move { result }, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for ShmemDistEmuGetFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T: Remote> From<ShmemDistEmuGetFuture<T>> for RdmaGetHandle<T> {
    fn from(f: ShmemDistEmuGetFuture<T>) -> RdmaGetHandle<T> {
        RdmaGetHandle {
            future: RdmaGetFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote> Future for ShmemDistEmuGetFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_at();
        }
        // SAFETY: `result` is initialized: just now, or by the `exec_at` that set `spawned`.
        Poll::Ready(unsafe { self.result.assume_init() })
    }
}
#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuGetBufferFuture<T> {
    src: CommAllocAddr,
    alloc: Option<super::fabric::ShmemDistEmuAlloc>,
    len: usize,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    result: Vec<T>,
}

impl<T: Remote> ShmemDistEmuGetBufferFuture<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn exec_at(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        trace!("getting src: {:?} ", self.src);
        fence(Ordering::SeqCst);
        // SAFETY: the constructor asserted `offset + len * size_of::<T>() <= num_bytes()` for `src` and allocated
        // `result` with capacity `len`; a fresh `Vec` cannot overlap the shared heap. `alloc` keeps the source alive.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.src.as_ptr::<T>(),
                self.result.as_mut_ptr(),
                self.len,
            )
        };
        // SAFETY: the copy above initialized all `len` elements, within capacity.
        unsafe { self.result.set_len(self.len) };
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_at();
        std::mem::take(&mut self.result)
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_at();
        let counters = self.counters.clone();
        self.scheduler
            .clone()
            .spawn_task(async move { std::mem::take(&mut self.result) }, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for ShmemDistEmuGetBufferFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T: Remote> From<ShmemDistEmuGetBufferFuture<T>> for RdmaGetBufferHandle<T> {
    fn from(f: ShmemDistEmuGetBufferFuture<T>) -> RdmaGetBufferHandle<T> {
        RdmaGetBufferHandle {
            future: RdmaGetBufferFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote> Future for ShmemDistEmuGetBufferFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_at();
        }
        Poll::Ready(std::mem::take(&mut self.result))
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuGetIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    src: CommAllocAddr,
    alloc: Option<super::fabric::ShmemDistEmuAlloc>,
    buffer: LamellarBuffer<T, B>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemDistEmuGetIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        fence(Ordering::SeqCst);
        let dst = self.buffer.as_mut_slice();
        // SAFETY: the constructor asserted `offset + dst.len() * size_of::<T>() <= num_bytes()` for `src`; `dst` is an
        // exclusive borrow of the buffer, valid for `size_of_val(dst)` writes. `ptr::copy` allows overlap.
        unsafe {
            std::ptr::copy(
                self.src.as_ptr::<T>().cast::<u8>(),
                dst.as_mut_ptr().cast::<u8>(),
                std::mem::size_of_val(dst),
            );
        }
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        self.exec_op();
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.spawn_task(async {}, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop for ShmemDistEmuGetIntoBufferFuture<T, B> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemDistEmuGetIntoBufferFuture<T, B>>
    for RdmaGetIntoBufferHandle<T, B>
{
    fn from(f: ShmemDistEmuGetIntoBufferFuture<T, B>) -> RdmaGetIntoBufferHandle<T, B> {
        RdmaGetIntoBufferHandle {
            future: RdmaGetIntoBufferFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for ShmemDistEmuGetIntoBufferFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

impl CommAllocRdma for ShmemDistEmuAlloc {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        ShmemDistEmuFuture {
            op: Op::Put(src, CommAllocAddr(self.pe_base_offset(pe) + offset)),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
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
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.put_unmanaged(src, pe, offset) }
    }
    unsafe fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let dst = CommAllocAddr(self.pe_base_offset(pe) + offset);
        // SAFETY: `offset + size_of::<T>() <= num_bytes()` was asserted above.
        unsafe { dst.as_mut_ptr::<T>().write_unaligned(src) };
        fence(Ordering::SeqCst);
    }
    unsafe fn put_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        let src = src.into();
        assert!(offset + src.len() * std::mem::size_of::<T>() <= self.num_bytes());
        ShmemDistEmuFuture {
            op: Op::PutBuf(src, CommAllocAddr(self.pe_base_offset(pe) + offset)),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    unsafe fn put_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) {
        let offset = offset * std::mem::size_of::<T>();
        let src = src.into();
        assert!(offset + src.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let dst = CommAllocAddr(self.pe_base_offset(pe) + offset);
        // SAFETY: the offset was bounds-checked against `num_bytes()` above.
        unsafe { crate::lamellae::shmem_lamellae::rdma::put_copy(&src, dst) };
        fence(Ordering::SeqCst);
    }
    unsafe fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        offset: usize,
    ) -> RdmaHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let pe_addrs = (0..self.num_pes())
            .map(|pe| {
                let real_dst_base = self.pe_base_offset_rel(pe);
                let real_dst_addr = real_dst_base + offset;
                CommAllocAddr(real_dst_addr)
            })
            .collect::<Vec<_>>();
        ShmemDistEmuFuture {
            op: Op::PutAll(src, pe_addrs),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    unsafe fn put_all_unmanaged<T: Remote>(&self, src: T, offset: usize) {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        for pe in 0..self.num_pes() {
            let real_dst_base = self.pe_base_offset_rel(pe);
            let real_dst_addr = real_dst_base + offset;
            let dst = CommAllocAddr(real_dst_addr);
            // SAFETY: `offset + size_of::<T>() <= num_bytes()` was asserted above; `dst` is this allocation on PE `pe`.
            unsafe { dst.as_mut_ptr::<T>().write_unaligned(src) };
        }
        fence(Ordering::SeqCst);
    }
    unsafe fn put_all_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) -> RdmaHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        let src = src.into();
        assert!(offset + src.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let pe_addrs = (0..self.num_pes())
            .map(|pe| {
                let real_dst_base = self.pe_base_offset_rel(pe);
                let real_dst_addr = real_dst_base + offset;
                CommAllocAddr(real_dst_addr)
            })
            .collect::<Vec<_>>();
        ShmemDistEmuFuture {
            op: Op::PutAllBuf(src, pe_addrs),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    unsafe fn put_all_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) {
        let offset = offset * std::mem::size_of::<T>();
        let src = src.into();
        assert!(offset + src.len() * std::mem::size_of::<T>() <= self.num_bytes());
        for pe in 0..self.num_pes() {
            let real_dst_base = self.pe_base_offset_rel(pe);
            let real_dst_addr = real_dst_base + offset;
            let dst = CommAllocAddr(real_dst_addr);
            // SAFETY: the offset was bounds-checked against `num_bytes()` above.
            unsafe { crate::lamellae::shmem_lamellae::rdma::put_copy(&src, dst) };
        }
        fence(Ordering::SeqCst);
    }

    unsafe fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.pe_base_offset(pe);
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemDistEmuGetFuture {
            src: remote_src_addr,
            alloc: Some(self.clone()),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            result: MaybeUninit::uninit(),
        }
        .into()
    }

    unsafe fn blocking_get<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
    ) -> T {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.pe_base_offset(pe);
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        fence(Ordering::SeqCst);
        // SAFETY: `offset + size_of::<T>() <= num_bytes()` was asserted above; the region holds valid `T`s per the
        // memregion RDMA contract.
        unsafe { remote_src_addr.as_ptr::<T>().read_unaligned() }
    }

    unsafe fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + len * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.pe_base_offset(pe);
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemDistEmuGetBufferFuture {
            src: remote_src_addr,
            alloc: Some(self.clone()),
            len,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            result: Vec::with_capacity(len),
        }
        .into()
    }
    unsafe fn blocking_get_buffer<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> Vec<T> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + len * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.pe_base_offset(pe);
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        let mut dst: Vec<T> = Vec::with_capacity(len);
        fence(Ordering::SeqCst);
        // SAFETY: `offset + len * size_of::<T>() <= num_bytes()` was asserted above and `dst` was just allocated with
        // capacity `len`, so the ranges are valid and disjoint.
        unsafe {
            std::ptr::copy_nonoverlapping(remote_src_addr.as_ptr::<T>(), dst.as_mut_ptr(), len)
        };
        // SAFETY: all `len` elements were initialized by the copy above.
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
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + dst.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.pe_base_offset(pe);
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemDistEmuGetIntoBufferFuture {
            src: remote_src_addr,
            alloc: Some(self.clone()),
            buffer: dst,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }

    unsafe fn blocking_get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        mut dst: LamellarBuffer<T, B>,
    ) {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + dst.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.pe_base_offset(pe);
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        fence(Ordering::SeqCst);
        // SAFETY: `offset + dst.len() * size_of::<T>() <= num_bytes()` was asserted above; `dst` is owned here and
        // valid for that many writes. `ptr::copy` allows overlap.
        unsafe {
            std::ptr::copy(
                remote_src_addr.as_ptr::<T>().cast::<u8>(),
                dst.as_mut_slice().as_mut_ptr().cast::<u8>(),
                dst.len() * std::mem::size_of::<T>(),
            );
        }
    }

    unsafe fn get_into_buffer_unmanaged<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        mut dst: LamellarBuffer<T, B>,
    ) {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + dst.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.pe_base_offset(pe);
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        fence(Ordering::SeqCst);
        // SAFETY: `offset + dst.len() * size_of::<T>() <= num_bytes()` was asserted above; `dst` is owned here and
        // valid for that many writes. `ptr::copy` allows overlap.
        unsafe {
            std::ptr::copy(
                remote_src_addr.as_ptr::<T>().cast::<u8>(),
                dst.as_mut_slice().as_mut_ptr().cast::<u8>(),
                dst.len() * std::mem::size_of::<T>(),
            );
        }
    }
}

impl CommAllocRdma for OneSidedShmemDistEmuAlloc {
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
            "put called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        ShmemDistEmuFuture {
            op: Op::Put(src, CommAllocAddr(self.start() + offset)),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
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
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.put_unmanaged(src, pe, offset) }
    }
    unsafe fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        assert_eq!(
            pe, self.remote_pe,
            "put_unmanaged called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let dst = CommAllocAddr(self.start() + offset);
        // SAFETY: `offset + size_of::<T>() <= num_bytes()` was asserted above.
        unsafe { dst.as_mut_ptr::<T>().write_unaligned(src) };
        fence(Ordering::SeqCst);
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
            "put_buffer called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        let src = src.into();
        assert!(offset + src.len() * std::mem::size_of::<T>() <= self.num_bytes());
        ShmemDistEmuFuture {
            op: Op::PutBuf(src, CommAllocAddr(self.start() + offset)),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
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
            "put_buffer_unmanaged called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        let src = src.into();
        assert!(offset + src.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let dst = CommAllocAddr(self.start() + offset);
        // SAFETY: the offset was bounds-checked against `num_bytes()` above.
        unsafe { crate::lamellae::shmem_lamellae::rdma::put_copy(&src, dst) };
        fence(Ordering::SeqCst);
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
            "get called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.start();
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemDistEmuGetFuture {
            src: remote_src_addr,
            alloc: Some(self.alloc.clone()),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            result: MaybeUninit::uninit(),
        }
        .into()
    }

    unsafe fn blocking_get<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
    ) -> T {
        assert_eq!(
            pe, self.remote_pe,
            "blocking_get called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.start();
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        fence(Ordering::SeqCst);
        // SAFETY: `offset + size_of::<T>() <= num_bytes()` was asserted above; the region holds valid `T`s per the
        // memregion RDMA contract.
        unsafe { remote_src_addr.as_ptr::<T>().read_unaligned() }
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
            "get_buffer called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + len * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.start();
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemDistEmuGetBufferFuture {
            src: remote_src_addr,
            alloc: Some(self.alloc.clone()),
            len,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            result: Vec::with_capacity(len),
        }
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
            "blocking_get_buffer called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + len * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.start();
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        let mut dst: Vec<T> = Vec::with_capacity(len);
        fence(Ordering::SeqCst);
        // SAFETY: `offset + len * size_of::<T>() <= num_bytes()` was asserted above and `dst` was just allocated with
        // capacity `len`, so the ranges are valid and disjoint.
        unsafe {
            std::ptr::copy_nonoverlapping(remote_src_addr.as_ptr::<T>(), dst.as_mut_ptr(), len)
        };
        // SAFETY: all `len` elements were initialized by the copy above.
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
            "get_into_buffer called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + dst.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.start();
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemDistEmuGetIntoBufferFuture {
            src: remote_src_addr,
            alloc: Some(self.alloc.clone()),
            buffer: dst,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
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
            "blocking_get_into_buffer called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + dst.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.start();
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        fence(Ordering::SeqCst);
        // SAFETY: `offset + dst.len() * size_of::<T>() <= num_bytes()` was asserted above; `dst` is owned here and
        // valid for that many writes. `ptr::copy` allows overlap.
        unsafe {
            std::ptr::copy(
                remote_src_addr.as_ptr::<T>().cast::<u8>(),
                dst.as_mut_slice().as_mut_ptr().cast::<u8>(),
                dst.len() * std::mem::size_of::<T>(),
            );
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
            "get_into_buffer_unmanaged called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + dst.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.start();
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        fence(Ordering::SeqCst);
        // SAFETY: `offset + dst.len() * size_of::<T>() <= num_bytes()` was asserted above; `dst` is owned here and
        // valid for that many writes. `ptr::copy` allows overlap.
        unsafe {
            std::ptr::copy(
                remote_src_addr.as_ptr::<T>().cast::<u8>(),
                dst.as_mut_slice().as_mut_ptr().cast::<u8>(),
                dst.len() * std::mem::size_of::<T>(),
            );
        }
    }
}
