use std::{
    mem::MaybeUninit,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use pin_project::{pin_project, pinned_drop};

use crate::{
    LamellarTask,
    active_messaging::AMCounters,
    lamellae::{
        CommAllocRdma, RdmaGetBufferFuture, RdmaGetBufferHandle, RdmaGetFuture, RdmaGetHandle,
        RdmaGetIntoBufferFuture, RdmaGetIntoBufferHandle,
        comm::rdma::{RdmaHandle, RdmaPutFuture, Remote},
        local_lamellae::comm::LocalAlloc,
    },
    memregion::{AsLamellarBuffer, LamellarBuffer, MemregionRdmaInputInner},
    warnings::RuntimeWarning,
};

use super::Scheduler;

pub(super) enum AllocOp<T: Remote> {
    Put(T),
    PutBuf(MemregionRdmaInputInner<T>), //for local lamellae put_all is equivalent to put
}

#[pin_project(PinnedDrop)]
pub(crate) struct LocalFuture<T: Remote> {
    alloc: Arc<LocalAlloc>,
    index: usize,
    op: AllocOp<T>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
}

impl<T: Remote> LocalFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        match &mut self.op {
            AllocOp::Put(src) => {
                // SAFETY: the memregion RDMA contract makes the caller exclude other accesses to the destination elements.
                unsafe { self.alloc.write_from::<T>(self.index, &raw const *src, 1) };
            }
            AllocOp::PutBuf(src) => {
                // SAFETY: the memregion RDMA contract makes the caller exclude other accesses to the destination elements. `src` is a live input of `src.len()` elements.
                unsafe {
                    self.alloc
                        .write_from::<T>(self.index, src.as_ptr(), src.len())
                };
            }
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
impl<T: Remote> PinnedDrop for LocalFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T: Remote> Future for LocalFuture<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

impl<T: Remote> From<LocalFuture<T>> for RdmaHandle<T> {
    fn from(f: LocalFuture<T>) -> RdmaHandle<T> {
        RdmaHandle {
            future: RdmaPutFuture::Local(f),
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LocalGetFuture<T> {
    alloc: Arc<LocalAlloc>,
    index: usize,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    result: MaybeUninit<T>, // written by exec_at; T: Copy so never needs dropping
}

impl<T: Remote> LocalGetFuture<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn exec_at(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = self.alloc.elem_ptr::<T>(self.index, 1);
        // SAFETY: the memregion RDMA contract makes the caller exclude writes to the source elements, which hold valid `T`s. `elem_ptr` checked the bounds; the read is unaligned-safe.
        self.result = MaybeUninit::new(unsafe { src.read_unaligned() });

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
impl<T> PinnedDrop for LocalGetFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T: Remote> Future for LocalGetFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_at();
        }
        // SAFETY: `result` is initialized: just now, or by the `exec_at` that set `spawned`.
        Poll::Ready(unsafe { self.result.assume_init() })
    }
}

impl<T: Remote> From<LocalGetFuture<T>> for RdmaGetHandle<T> {
    fn from(f: LocalGetFuture<T>) -> RdmaGetHandle<T> {
        RdmaGetHandle {
            future: RdmaGetFuture::Local(f),
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LocalGetBufferFuture<T> {
    alloc: Arc<LocalAlloc>,
    index: usize,
    len: usize,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    result: Vec<T>,
}

impl<T: Remote> LocalGetBufferFuture<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn exec_at(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        // SAFETY: the memregion RDMA contract makes the caller exclude writes to the source elements, which hold valid `T`s.
        self.result = unsafe { self.alloc.read_vec::<T>(self.index, self.len) };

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
impl<T> PinnedDrop for LocalGetBufferFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T: Remote> Future for LocalGetBufferFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_at();
        }
        Poll::Ready(std::mem::take(&mut self.result))
    }
}

impl<T: Remote> From<LocalGetBufferFuture<T>> for RdmaGetBufferHandle<T> {
    fn from(f: LocalGetBufferFuture<T>) -> RdmaGetBufferHandle<T> {
        RdmaGetBufferHandle {
            future: RdmaGetBufferFuture::Local(f),
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LocalGetIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    alloc: Arc<LocalAlloc>,
    index: usize,
    buffer: LamellarBuffer<T, B>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LocalGetIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        // SAFETY: the memregion RDMA contract makes the caller exclude writes to the source elements, which hold valid `T`s.
        unsafe {
            self.alloc
                .read_into::<T>(self.index, self.buffer.as_mut_slice())
        };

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
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop for LocalGetIntoBufferFuture<T, B> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for LocalGetIntoBufferFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<LocalGetIntoBufferFuture<T, B>>
    for RdmaGetIntoBufferHandle<T, B>
{
    fn from(f: LocalGetIntoBufferFuture<T, B>) -> RdmaGetIntoBufferHandle<T, B> {
        RdmaGetIntoBufferHandle {
            future: RdmaGetIntoBufferFuture::Local(f),
        }
    }
}

impl CommAllocRdma for Arc<LocalAlloc> {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        _pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        // self.put_amt
        //     .fetch_add(src.len() * std::mem::size_of::<T>(), Ordering::SeqCst);

        LocalFuture {
            alloc: self.clone(),
            index: offset, //no need to go to bytes since local lamellae, we can reason in number of T
            op: AllocOp::Put(src),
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
        _pe: usize,
        offset: usize,
    ) {
        // SAFETY: the memregion RDMA contract makes the caller exclude other accesses to the destination elements.
        unsafe { self.write_from::<T>(offset, &raw const src, 1) };
    }
    unsafe fn put_unmanaged<T: Remote>(&self, src: T, _pe: usize, offset: usize) {
        // SAFETY: the memregion RDMA contract makes the caller exclude other accesses to the destination elements.
        unsafe { self.write_from::<T>(offset, &raw const src, 1) };
    }
    unsafe fn put_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        _pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        // self.put_amt
        //     .fetch_add(src.len() * std::mem::size_of::<T>(), Ordering::SeqCst);
        LocalFuture {
            alloc: self.clone(),
            index: offset, //no need to go to bytes since local lamellae, we can reason in number of T
            op: AllocOp::PutBuf(src.into()),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    unsafe fn put_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        _pe: usize,
        offset: usize,
    ) {
        let src = src.into();
        // SAFETY: the memregion RDMA contract makes the caller exclude other accesses to the destination elements. `src` is a live input of `src.len()` elements.
        unsafe { self.write_from::<T>(offset, src.as_ptr(), src.len()) };
    }
    unsafe fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        offset: usize,
    ) -> RdmaHandle<T> {
        // self.put_amt.fetch_add(
        //     src.len() * std::mem::size_of::<T>() * self.num_pes,
        //     Ordering::SeqCst,
        // );
        LocalFuture {
            alloc: self.clone(),
            index: offset, //no need to go to bytes since local lamellae, we can reason in number of T
            op: AllocOp::Put(src),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    unsafe fn put_all_unmanaged<T: Remote>(&self, src: T, offset: usize) {
        // SAFETY: the memregion RDMA contract makes the caller exclude other accesses to the destination elements.
        unsafe { self.write_from::<T>(offset, &raw const src, 1) };
    }
    unsafe fn put_all_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) -> RdmaHandle<T> {
        // self.put_amt.fetch_add(
        //     src.len() * std::mem::size_of::<T>() * self.num_pes,
        //     Ordering::SeqCst,
        // );
        LocalFuture {
            alloc: self.clone(),
            index: offset, //no need to go to bytes since local lamellae, we can reason in number of T
            op: AllocOp::PutBuf(src.into()),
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
        let src = src.into();
        // SAFETY: the memregion RDMA contract makes the caller exclude other accesses to the destination elements. `src` is a live input of `src.len()` elements.
        unsafe { self.write_from::<T>(offset, src.as_ptr(), src.len()) };
    }
    unsafe fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        _pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T> {
        // self.get_amt
        //     .fetch_add(std::mem::size_of::<T>(), Ordering::SeqCst);
        LocalGetFuture {
            alloc: self.clone(),
            index: offset, //no need to go to bytes since local lamellae, we can reason in number of T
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
        _pe: usize,
        offset: usize,
    ) -> T {
        let src = self.elem_ptr::<T>(offset, 1);
        // SAFETY: the memregion RDMA contract makes the caller exclude writes to the source elements, which hold valid `T`s. `elem_ptr` checked the bounds; the read is unaligned-safe.
        unsafe { src.read_unaligned() }
    }
    unsafe fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        _pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T> {
        LocalGetBufferFuture {
            alloc: self.clone(),
            index: offset, //no need to go to bytes since local lamellae, we can reason in number of T
            len,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            result: Vec::new(),
        }
        .into()
    }
    unsafe fn blocking_get_buffer<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        _pe: usize,
        offset: usize,
        len: usize,
    ) -> Vec<T> {
        // SAFETY: the memregion RDMA contract makes the caller exclude writes to the source elements, which hold valid `T`s.
        unsafe { self.read_vec::<T>(offset, len) }
    }
    unsafe fn get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        _pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B> {
        LocalGetIntoBufferFuture {
            alloc: self.clone(),
            index: offset, //no need to go to bytes since local lamellae, we can reason in number of T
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
        _pe: usize,
        offset: usize,
        mut dst: LamellarBuffer<T, B>,
    ) {
        // SAFETY: the memregion RDMA contract makes the caller exclude writes to the source elements, which hold valid `T`s.
        unsafe { self.read_into::<T>(offset, dst.as_mut_slice()) };
    }
    unsafe fn get_into_buffer_unmanaged<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        _pe: usize,
        offset: usize,
        mut dst: LamellarBuffer<T, B>,
    ) {
        // SAFETY: the memregion RDMA contract makes the caller exclude writes to the source elements, which hold valid `T`s.
        unsafe { self.read_into::<T>(offset, dst.as_mut_slice()) };
    }
}
