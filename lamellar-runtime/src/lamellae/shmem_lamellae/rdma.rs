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
        shmem_lamellae::fabric::{OneSidedShmemAlloc, ShmemAlloc},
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
pub(crate) struct ShmemFuture<T: Remote> {
    op: Op<T>,
    scheduler: Arc<Scheduler>,
    spawned: bool,
}

/// Copy between a remote PE's mapping and a local buffer. Overlapping ranges use memmove. Otherwise memcpy, except when
/// `dst - src` is a small positive number of bytes modulo 4096 (a malloc'd buffer, which sits 16 bytes into its page, against a
/// page-aligned heap): the stores then alias the loads in flight and memcpy, memmove and `rep movsb` all fall from ~56 GB/s
/// to 3.5 GB/s for blocks of 64 KiB and up. Copying 4 KiB chunks from the end backwards avoids that (measured 19 GB/s).
#[inline]
///
/// # Safety
/// `src` must be valid for reads and `dst` valid for writes of `n` bytes.
unsafe fn copy_bytes(src: *const u8, dst: *mut u8, n: usize) {
    let (s, d) = (src as usize, dst as usize);
    if s + n > d && d + n > s {
        // SAFETY: the caller of this unsafe fn guarantees `src` and `dst` are valid for reads/writes of `n` bytes; `ptr::copy` permits the overlap detected by the condition above.
        unsafe { std::ptr::copy(src, dst, n) };
    } else if n >= 16 * 1024 && d.wrapping_sub(s) & 4095 < 64 {
        let mut off = n;
        while off > 0 {
            let c = off.min(4096);
            off -= c;
            // SAFETY: `off + c <= n`, and the caller guarantees both ranges are `n` bytes, so the offsets stay in bounds.
            let s = unsafe { src.add(off) };
            // SAFETY: as for `s`.
            let d = unsafe { dst.add(off) };
            // SAFETY: the caller of this unsafe fn guarantees `src` and `dst` are valid for reads/writes of `n` bytes; `off + c <= n` so each chunk stays inside both ranges, and the ranges do not overlap (the check above failed).
            unsafe { std::ptr::copy_nonoverlapping(s, d, c) };
        }
    } else {
        // SAFETY: the caller of this unsafe fn guarantees `src` and `dst` are valid for reads/writes of `n` bytes; the ranges were just checked not to overlap.
        unsafe { std::ptr::copy_nonoverlapping(src, dst, n) };
    }
}

/// Copy `src` to the shared-heap address `dst`. `src` may itself live in the shared heap (a shared or one-sided
/// region of this PE), so a put of a region into itself can overlap; that uses `ptr::copy`.
///
/// # Safety
/// `dst` must be valid for writes of `src.num_bytes()` bytes (the callers bounds-check the offset against the
/// allocation) and no reference to those bytes may be live.
pub(crate) unsafe fn put_copy<T: Remote>(src: &MemregionRdmaInputInner<T>, dst: CommAllocAddr) {
    // Both ranges are `src.num_bytes()` long, so they overlap exactly when one contains the start of the other; the
    // `dst + n` probe covers `dst` starting below `src` (half-open `contains`).
    let overlap = src.contains(&dst) || src.contains(&(dst + src.num_bytes()));
    let dst = dst.as_mut_ptr::<T>();
    if overlap {
        // SAFETY: `src.as_ptr()` is valid for `src.len()` reads (it is the input's own storage) and the caller
        // guarantees `dst` for that many writes; `ptr::copy` permits the overlap.
        unsafe { std::ptr::copy(src.as_ptr(), dst, src.len()) };
    } else {
        // SAFETY: as above, and the ranges were just checked to be disjoint.
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len()) };
    }
}

impl<T: Remote> ShmemFuture<T> {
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
        // for the allocation `dst` points into.
        unsafe { put_copy(src, *dst) };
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
                ShmemFuture::inner_put_buf(src, dst);
            }
            Op::PutAll(src, dsts) => {
                for dst in dsts {
                    // SAFETY: as for `Op::Put`, for each PE of the allocation.
                    unsafe { dst.as_mut_ptr::<T>().write_unaligned(*src) };
                }
            }
            Op::PutAllBuf(src, dsts) => {
                for dst in dsts {
                    ShmemFuture::inner_put_buf(src, dst);
                }
            }
        }
        // Order the payload before any later completion signal (a store). Release suffices here:
        // only the *_unmanaged paths back the CommandQueue's Dekker-style flag protocol, which
        // needs StoreLoad and keeps SeqCst. On x86 this is a compiler barrier only.
        fence(Ordering::Release);

        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        self.exec_op();
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // a store is complete once issued: hand back a finished task, no executor round-trip
        self.exec_op();
        self.scheduler.ready_task(())
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ShmemFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T: Remote> From<ShmemFuture<T>> for RdmaHandle<T> {
    fn from(f: ShmemFuture<T>) -> RdmaHandle<T> {
        RdmaHandle {
            future: RdmaPutFuture::Shmem(f),
        }
    }
}

impl<T: Remote> Future for ShmemFuture<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemGetFuture<T> {
    src: CommAllocAddr,
    alloc: Option<super::fabric::ShmemAlloc>,
    scheduler: Arc<Scheduler>,
    spawned: bool,
    result: MaybeUninit<T>, // written by exec_at; T: Copy so never needs dropping
}

impl<T: Remote> ShmemGetFuture<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn exec_at(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        trace!("getting src: {:?} ", self.src);
        // Whatever told us the data is ready was a prior load (flag/CmdMsg); Acquire keeps this
        // read after it, pairing with the writer's Release/SeqCst fence.
        fence(Ordering::Acquire);
        // SAFETY: the constructor asserted `offset + size_of::<T>() <= num_bytes()`, and `alloc` keeps the allocation
        // alive; the region holds valid `T`s per the memregion RDMA contract (`T: Remote`, the caller excludes racing writers).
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
        self.scheduler
            // SAFETY: `exec_at` just initialized `result`.
            .ready_task(unsafe { self.result.assume_init() })
    }
}

#[pinned_drop]
impl<T> PinnedDrop for ShmemGetFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T: Remote> From<ShmemGetFuture<T>> for RdmaGetHandle<T> {
    fn from(f: ShmemGetFuture<T>) -> RdmaGetHandle<T> {
        RdmaGetHandle {
            future: RdmaGetFuture::Shmem(f),
        }
    }
}

impl<T: Remote> Future for ShmemGetFuture<T> {
    type Output = T;
    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: no field is `#[pin]`, so nothing is structurally pinned; the value is never moved out of, only
        // `result` is written and then copied (T may be !Unpin, but it is `Copy`).
        let this = unsafe { self.get_unchecked_mut() };
        if !this.spawned {
            this.exec_at();
        }
        // SAFETY: `result` is initialized: either just now, or by the `exec_at` that set `spawned`.
        Poll::Ready(unsafe { this.result.assume_init() })
    }
}
#[pin_project(PinnedDrop)]
pub(crate) struct ShmemGetBufferFuture<T> {
    src: CommAllocAddr,
    alloc: Option<super::fabric::ShmemAlloc>,
    len: usize,
    scheduler: Arc<Scheduler>,
    spawned: bool,
    result: Vec<T>, // capacity `len`, length set once exec_at has filled it
}

impl<T: Remote> ShmemGetBufferFuture<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn exec_at(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        trace!("getting src: {:?} ", self.src);
        fence(Ordering::Acquire);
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
        let result = std::mem::take(&mut self.result);
        self.scheduler.ready_task(result)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for ShmemGetBufferFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T: Remote> From<ShmemGetBufferFuture<T>> for RdmaGetBufferHandle<T> {
    fn from(f: ShmemGetBufferFuture<T>) -> RdmaGetBufferHandle<T> {
        RdmaGetBufferHandle {
            future: RdmaGetBufferFuture::Shmem(f),
        }
    }
}

impl<T: Remote> Future for ShmemGetBufferFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_at();
        }
        Poll::Ready(std::mem::take(&mut self.result))
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemGetIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    src: CommAllocAddr,
    alloc: Option<super::fabric::ShmemAlloc>,
    buffer: LamellarBuffer<T, B>,
    scheduler: Arc<Scheduler>,
    spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemGetIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        fence(Ordering::Acquire);
        let dst = self.buffer.as_mut_slice();
        // SAFETY: the constructor asserted `offset + dst.len() * size_of::<T>() <= num_bytes()` for `src`; `dst` is an
        // exclusive borrow of the buffer, valid for `size_of_val(dst)` writes. `copy_bytes` handles overlap.
        unsafe {
            copy_bytes(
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
        self.scheduler.ready_task(())
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop for ShmemGetIntoBufferFuture<T, B> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemGetIntoBufferFuture<T, B>>
    for RdmaGetIntoBufferHandle<T, B>
{
    fn from(f: ShmemGetIntoBufferFuture<T, B>) -> RdmaGetIntoBufferHandle<T, B> {
        RdmaGetIntoBufferHandle {
            future: RdmaGetIntoBufferFuture::Shmem(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for ShmemGetIntoBufferFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

impl CommAllocRdma for ShmemAlloc {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        ShmemFuture {
            op: Op::Put(src, CommAllocAddr(self.pe_base_offset(pe) + offset)),
            spawned: false,
            scheduler: scheduler.clone(),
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
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let dst = CommAllocAddr(self.pe_base_offset(pe) + offset);
        // SAFETY: `offset + size_of::<T>() <= num_bytes()` was asserted above.
        unsafe { dst.as_mut_ptr::<T>().write_unaligned(src) };
        fence(Ordering::Release);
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
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        let src = src.into();
        assert!(offset + src.len() * std::mem::size_of::<T>() <= self.num_bytes());
        ShmemFuture {
            op: Op::PutBuf(src, CommAllocAddr(self.pe_base_offset(pe) + offset)),
            spawned: false,
            scheduler: scheduler.clone(),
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
        unsafe { put_copy(&src, dst) };
        fence(Ordering::SeqCst);
    }
    unsafe fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        _counters: Option<Arc<[Arc<AMCounters>]>>,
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
        ShmemFuture {
            op: Op::PutAll(src, pe_addrs),
            spawned: false,
            scheduler: scheduler.clone(),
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
        _counters: Option<Arc<[Arc<AMCounters>]>>,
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
        ShmemFuture {
            op: Op::PutAllBuf(src, pe_addrs),
            spawned: false,
            scheduler: scheduler.clone(),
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
            unsafe { put_copy(&src, dst) };
        }
        fence(Ordering::SeqCst);
    }

    unsafe fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.pe_base_offset(pe);
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemGetFuture {
            src: remote_src_addr,
            alloc: Some(self.clone()),
            spawned: false,
            scheduler: scheduler.clone(),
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
        fence(Ordering::Acquire);
        // SAFETY: `offset + size_of::<T>() <= num_bytes()` was asserted above; the region holds valid `T`s per the
        // memregion RDMA contract.
        unsafe { remote_src_addr.as_ptr::<T>().read_unaligned() }
    }

    unsafe fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + len * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.pe_base_offset(pe);
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemGetBufferFuture {
            src: remote_src_addr,
            alloc: Some(self.clone()),
            len,
            spawned: false,
            scheduler: scheduler.clone(),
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
        fence(Ordering::Acquire);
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
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + dst.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.pe_base_offset(pe);
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemGetIntoBufferFuture {
            src: remote_src_addr,
            alloc: Some(self.clone()),
            buffer: dst,
            spawned: false,
            scheduler: scheduler.clone(),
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
        fence(Ordering::Acquire);
        // SAFETY: `offset + dst.len() * size_of::<T>() <= num_bytes()` was asserted above; `dst` is owned here and
        // valid for that many writes. `copy_bytes` handles overlap.
        unsafe {
            copy_bytes(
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
        // valid for that many writes. `copy_bytes` handles overlap.
        unsafe {
            copy_bytes(
                remote_src_addr.as_ptr::<T>().cast::<u8>(),
                dst.as_mut_slice().as_mut_ptr().cast::<u8>(),
                dst.len() * std::mem::size_of::<T>(),
            );
        }
    }
}

impl CommAllocRdma for OneSidedShmemAlloc {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "put called on OneSidedShmemAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        ShmemFuture {
            op: Op::Put(src, CommAllocAddr(self.start() + offset)),
            spawned: false,
            scheduler: scheduler.clone(),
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
            "put_blocking called on OneSidedShmemAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let dst = CommAllocAddr(self.start() + offset);
        // SAFETY: `offset + size_of::<T>() <= num_bytes()` was asserted above.
        unsafe { dst.as_mut_ptr::<T>().write_unaligned(src) };
        fence(Ordering::Release);
    }
    unsafe fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        assert_eq!(
            pe, self.remote_pe,
            "put_unmanaged called on OneSidedShmemAlloc with incorrect pe: {} expected pe: {}",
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
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "put_buffer called on OneSidedShmemAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        let src = src.into();
        assert!(offset + src.len() * std::mem::size_of::<T>() <= self.num_bytes());
        ShmemFuture {
            op: Op::PutBuf(src, CommAllocAddr(self.start() + offset)),
            spawned: false,
            scheduler: scheduler.clone(),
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
            "put_buffer_unmanaged called on OneSidedShmemAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        let src = src.into();
        assert!(offset + src.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let dst = CommAllocAddr(self.start() + offset);
        // SAFETY: the offset was bounds-checked against `num_bytes()` above.
        unsafe { put_copy(&src, dst) };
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
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "get called on OneSidedShmemAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.start();
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemGetFuture {
            src: remote_src_addr,
            alloc: Some(self.alloc.clone()),
            spawned: false,
            scheduler: scheduler.clone(),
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
            "blocking_get called on OneSidedShmemAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.start();
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        fence(Ordering::Acquire);
        // SAFETY: `offset + size_of::<T>() <= num_bytes()` was asserted above; the region holds valid `T`s per the
        // memregion RDMA contract.
        unsafe { remote_src_addr.as_ptr::<T>().read_unaligned() }
    }

    unsafe fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "get_buffer called on OneSidedShmemAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + len * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.start();
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemGetBufferFuture {
            src: remote_src_addr,
            alloc: Some(self.alloc.clone()),
            len,
            spawned: false,
            scheduler: scheduler.clone(),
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
            "blocking_get_buffer called on OneSidedShmemAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + len * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.start();
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        let mut dst: Vec<T> = Vec::with_capacity(len);
        fence(Ordering::Acquire);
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
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B> {
        assert_eq!(
            pe, self.remote_pe,
            "get_into_buffer called on OneSidedShmemAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + dst.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.start();
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemGetIntoBufferFuture {
            src: remote_src_addr,
            alloc: Some(self.alloc.clone()),
            buffer: dst,
            spawned: false,
            scheduler: scheduler.clone(),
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
            "blocking_get_into_buffer called on OneSidedShmemAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + dst.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.start();
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        fence(Ordering::Acquire);
        // SAFETY: `offset + dst.len() * size_of::<T>() <= num_bytes()` was asserted above; `dst` is owned here and
        // valid for that many writes. `copy_bytes` handles overlap.
        unsafe {
            copy_bytes(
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
            "get_into_buffer_unmanaged called on OneSidedShmemAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + dst.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.start();
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        fence(Ordering::SeqCst);
        // SAFETY: `offset + dst.len() * size_of::<T>() <= num_bytes()` was asserted above; `dst` is owned here and
        // valid for that many writes. `copy_bytes` handles overlap.
        unsafe {
            copy_bytes(
                remote_src_addr.as_ptr::<T>().cast::<u8>(),
                dst.as_mut_slice().as_mut_ptr().cast::<u8>(),
                dst.len() * std::mem::size_of::<T>(),
            );
        }
    }
}

// --- generated: ShmemExternAlloc (copy of the ShmemAlloc impl above) ---
impl CommAllocRdma for super::external::ShmemExternAlloc {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        ShmemFuture {
            op: Op::Put(src, CommAllocAddr(self.pe_base_offset(pe) + offset)),
            spawned: false,
            scheduler: scheduler.clone(),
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
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let dst = CommAllocAddr(self.pe_base_offset(pe) + offset);
        // SAFETY: `offset + size_of::<T>() <= num_bytes()` was asserted above.
        unsafe { dst.as_mut_ptr::<T>().write_unaligned(src) };
        fence(Ordering::Release);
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
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        let src = src.into();
        assert!(offset + src.len() * std::mem::size_of::<T>() <= self.num_bytes());
        ShmemFuture {
            op: Op::PutBuf(src, CommAllocAddr(self.pe_base_offset(pe) + offset)),
            spawned: false,
            scheduler: scheduler.clone(),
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
        unsafe { put_copy(&src, dst) };
        fence(Ordering::SeqCst);
    }
    unsafe fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        _counters: Option<Arc<[Arc<AMCounters>]>>,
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
        ShmemFuture {
            op: Op::PutAll(src, pe_addrs),
            spawned: false,
            scheduler: scheduler.clone(),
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
        _counters: Option<Arc<[Arc<AMCounters>]>>,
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
        ShmemFuture {
            op: Op::PutAllBuf(src, pe_addrs),
            spawned: false,
            scheduler: scheduler.clone(),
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
            unsafe { put_copy(&src, dst) };
        }
        fence(Ordering::SeqCst);
    }

    unsafe fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.pe_base_offset(pe);
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemGetFuture {
            src: remote_src_addr,
            alloc: None,
            spawned: false,
            scheduler: scheduler.clone(),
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
        fence(Ordering::Acquire);
        // SAFETY: `offset + size_of::<T>() <= num_bytes()` was asserted above; the region holds valid `T`s per the
        // memregion RDMA contract.
        unsafe { remote_src_addr.as_ptr::<T>().read_unaligned() }
    }

    unsafe fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + len * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.pe_base_offset(pe);
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemGetBufferFuture {
            src: remote_src_addr,
            alloc: None,
            len,
            spawned: false,
            scheduler: scheduler.clone(),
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
        fence(Ordering::Acquire);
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
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + dst.len() * std::mem::size_of::<T>() <= self.num_bytes());
        let remote_src_base = self.pe_base_offset(pe);
        let remote_src_addr = CommAllocAddr(remote_src_base + offset);
        ShmemGetIntoBufferFuture {
            src: remote_src_addr,
            alloc: None,
            buffer: dst,
            spawned: false,
            scheduler: scheduler.clone(),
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
        fence(Ordering::Acquire);
        // SAFETY: `offset + dst.len() * size_of::<T>() <= num_bytes()` was asserted above; `dst` is owned here and
        // valid for that many writes. `copy_bytes` handles overlap.
        unsafe {
            copy_bytes(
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
        // valid for that many writes. `copy_bytes` handles overlap.
        unsafe {
            copy_bytes(
                remote_src_addr.as_ptr::<T>().cast::<u8>(),
                dst.as_mut_slice().as_mut_ptr().cast::<u8>(),
                dst.len() * std::mem::size_of::<T>(),
            );
        }
    }
}
