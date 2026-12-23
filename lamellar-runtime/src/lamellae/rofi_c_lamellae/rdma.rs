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
        CommAllocAddr,
        comm::rdma::{
            CommAllocRdma, RdmaGetBufferFuture, RdmaGetBufferHandle, RdmaGetFuture, RdmaGetHandle,
            RdmaGetIntoBufferFuture, RdmaGetIntoBufferHandle, RdmaHandle, RdmaPutFuture, Remote,
            take_filled_vec,
        },
    },
    memregion::{AsLamellarBuffer, LamellarBuffer, MemregionRdmaInputInner},
    warnings::RuntimeWarning,
};

use super::{Scheduler, fabric::*, rofi::*};

// Mirror libfabric_safe_basic_lamellae's structure: separate futures for put/get/get_buffer/get_into_buffer.

pub(super) enum AllocOp<T: Remote> {
    Put(usize, T),
    PutBuf(usize, MemregionRdmaInputInner<T>),
    PutAll(Vec<usize>, T),
    PutAllBuf(Vec<usize>, MemregionRdmaInputInner<T>),
}

#[pin_project(PinnedDrop)]
pub(crate) struct RofiCPutFuture<T: Remote> {
    my_pe: usize,
    addr: CommAllocAddr,
    offset: usize,
    op: AllocOp<T>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    alloc: RofiCAlloc,
    wait_cnt: Option<usize>,
}

impl<T: Remote> RofiCPutFuture<T> {
    fn exec_put_val(&self, pe: usize, val: &T) {
        trace!("rofi_c put val to pe {} addr: {:?}", pe, self.addr);
        let dst = (self.addr.0 + self.offset * std::mem::size_of::<T>()) as usize;
        if pe != self.my_pe {
            unsafe {
                rofi_c_put(std::slice::from_ref(val), dst, pe)
                    .unwrap_or_else(|e| panic!("rofi_c_put failed {}: {e:?}", pe))
            }
        } else {
            unsafe { std::ptr::copy(std::ptr::from_ref::<T>(val), dst as *mut T, 1) }
        }
    }
    fn exec_put_buf(&self, pe: usize, src: &MemregionRdmaInputInner<T>) {
        trace!("rofi_c put buf to pe {} addr: {:?}", pe, self.addr);
        let dst = (self.addr.0 + self.offset * std::mem::size_of::<T>()) as usize;
        if pe != self.my_pe {
            unsafe {
                rofi_c_put(src.as_slice(), dst, pe).unwrap_or_else(|e| {
                    panic!(
                        "rofi_c_put failed dst: {} offset: {} addr: 0x{:x} len: {}: {e:?}",
                        pe,
                        self.offset,
                        dst,
                        src.len()
                    )
                })
            }
        } else {
            unsafe { std::ptr::copy(src.as_ptr(), dst as *mut T, src.len()) }
        }
    }

    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        match &self.op {
            AllocOp::Put(pe, src) => self.exec_put_val(*pe, src),
            AllocOp::PutBuf(pe, src) => self.exec_put_buf(*pe, src),
            AllocOp::PutAll(pes, src) => {
                for pe in pes {
                    self.exec_put_val(*pe, src);
                }
            }
            AllocOp::PutAllBuf(pes, src) => {
                for pe in pes {
                    self.exec_put_buf(*pe, src);
                }
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
        self.alloc.wait().expect("rofi_c_wait failed");
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for RofiCPutFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T: Remote> From<RofiCPutFuture<T>> for RdmaHandle<T> {
    fn from(f: RofiCPutFuture<T>) -> RdmaHandle<T> {
        RdmaHandle {
            future: RdmaPutFuture::RofiC(f),
        }
    }
}

impl<T: Remote> Future for RofiCPutFuture<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }

        let mut wait_cnt = self.wait_cnt;
        self.alloc.try_wait(&mut wait_cnt);
        self.wait_cnt = wait_cnt;
        if let Some(_my_cnt) = self.wait_cnt {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct RofiCGetFuture<T: Remote> {
    my_pe: usize,
    addr: CommAllocAddr,
    pe: usize,
    offset: usize,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    issued_network: bool,
    /// The get's destination; initialised once the get has completed.
    result: Box<MaybeUninit<T>>,
    alloc: RofiCAlloc,
    wait_cnt: Option<usize>,
}

impl<T: Remote> RofiCGetFuture<T> {
    fn exec_at(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        trace!("rofi_c get at: {:?} {:?}", self.pe, self.offset);
        let src = (self.addr.0 + self.offset * std::mem::size_of::<T>()) as usize;
        if self.pe == self.my_pe {
            // SAFETY: `src` is this PE's copy of the allocation at `offset` (in range by the `get` contract); the
            // destination is `result`'s storage (one `MaybeUninit<T>`, heap-allocated), which nothing else references.
            unsafe {
                std::ptr::copy(
                    src as *const u8,
                    self.result.as_mut_ptr().cast::<u8>(),
                    std::mem::size_of::<T>(),
                )
            }
            self.issued_network = false;
        } else {
            // SAFETY: `src` is `pe`'s copy of the allocation at `offset` (in range by the `get` contract); the
            // destination is `result`'s storage (one `MaybeUninit<T>`, heap-allocated), which this future owns and
            // keeps alive until the get completes.
            unsafe {
                rofi_c_get(src, std::slice::from_mut(&mut *self.result), self.pe)
                    .expect("rofi_c_get failed")
            };
            self.issued_network = true;
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> T {
        self.exec_at();
        if self.issued_network {
            self.alloc.wait().expect("rofi_c_wait failed");
            self.issued_network = false;
        }
        // SAFETY: Either the get was a local copy that finished in `exec_at` (`issued_network` false), or `rofi_c_get`
        // returned Ok and a later `rofi_c_wait` covering it has returned (`wait`, or `try_wait` clearing `wait_cnt`). A
        // failed issue panics in `exec_at` (`expect`) and a failed wait panics in `wait`/`try_wait`; so every byte of
        // `result` holds the source PE's `T`, a valid `T` by the `get` contract.
        unsafe { self.result.assume_init_read() }
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<T> {
        self.exec_at();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for RofiCGetFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaGetHandle").print();
        }
        // Dropped while the get is in flight (select, timeout, task abort, or polled and then dropped): the NIC may
        // still be writing the destination, which is freed right after this returns. Wait for it (H-9).
        if self.issued_network
            && let Err(e) = self.alloc.wait()
        {
            tracing::warn!("rofi_c get of a dropped handle failed: {:?}", e);
        }
    }
}

impl<T: Remote> From<RofiCGetFuture<T>> for RdmaGetHandle<T> {
    fn from(f: RofiCGetFuture<T>) -> RdmaGetHandle<T> {
        RdmaGetHandle {
            future: RdmaGetFuture::RofiC(f),
        }
    }
}

impl<T: Remote> Future for RofiCGetFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_at();
        }
        if self.issued_network {
            let mut wait_cnt = self.wait_cnt;
            self.alloc.try_wait(&mut wait_cnt);
            self.wait_cnt = wait_cnt;
            if let Some(_my_cnt) = self.wait_cnt {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            // complete: the drop guard has nothing to wait for
            self.issued_network = false;
        }
        // SAFETY: Either the get was a local copy that finished in `exec_at` (`issued_network` false), or `rofi_c_get`
        // returned Ok and a later `rofi_c_wait` covering it has returned (`wait`, or `try_wait` clearing `wait_cnt`). A
        // failed issue panics in `exec_at` (`expect`) and a failed wait panics in `wait`/`try_wait`; so every byte of
        // `result` holds the source PE's `T`, a valid `T` by the `get` contract. `T: Copy`, so a later poll may read it
        // again.
        Poll::Ready(unsafe { self.result.assume_init_read() })
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct RofiCGetBufferFuture<T: Remote> {
    my_pe: usize,
    addr: CommAllocAddr,
    pe: usize,
    offset: usize,
    len: usize,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    issued_network: bool,
    /// Capacity `len`, length 0 until the get completes: its spare capacity is the get's destination.
    result: Vec<T>,
    alloc: RofiCAlloc,
    wait_cnt: Option<usize>,
}

impl<T: Remote> RofiCGetBufferFuture<T> {
    fn exec_at(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        trace!("rofi_c get buffer at: {:?} {:?}", self.pe, self.offset);
        let src = (self.addr.0 + self.offset * std::mem::size_of::<T>()) as usize;
        if self.pe == self.my_pe {
            // SAFETY: `src` is this PE's copy of the allocation at `offset` (in range by the `get` contract); the
            // destination is `result`'s storage (`len` elements of spare capacity), which nothing else references.
            unsafe {
                std::ptr::copy(
                    src as *const u8,
                    self.result.as_mut_ptr().cast::<u8>(),
                    self.len * std::mem::size_of::<T>(),
                )
            }
            self.issued_network = false;
        } else {
            // SAFETY: `src` is `pe`'s copy of the allocation at `offset` (in range by the `get` contract); the
            // destination is `result`'s storage (`len` elements of spare capacity), which this future owns and keeps
            // alive until the get completes.
            unsafe {
                rofi_c_get(
                    src,
                    &mut self.result.spare_capacity_mut()[..self.len],
                    self.pe,
                )
                .expect("rofi_c_get failed")
            };
            self.issued_network = true;
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_at();
        if self.issued_network {
            self.alloc.wait().expect("rofi_c_wait failed");
            self.issued_network = false;
        }
        // SAFETY: Either the get was a local copy that finished in `exec_at` (`issued_network` false), or `rofi_c_get`
        // returned Ok and a later `rofi_c_wait` covering it has returned (`wait`, or `try_wait` clearing `wait_cnt`). A
        // failed issue panics in `exec_at` (`expect`) and a failed wait panics in `wait`/`try_wait`; so the first `len`
        // spare elements of `result` hold the source PE's `T`s, valid by the `get_buffer` contract.
        unsafe { take_filled_vec(&mut self.result, self.len) }
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_at();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for RofiCGetBufferFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaGetBufferHandle").print();
        }
        // Dropped while the get is in flight (select, timeout, task abort, or polled and then dropped): the NIC may
        // still be writing the destination, which is freed right after this returns. Wait for it (H-9).
        if self.issued_network
            && let Err(e) = self.alloc.wait()
        {
            tracing::warn!("rofi_c get of a dropped handle failed: {:?}", e);
        }
    }
}

impl<T: Remote> From<RofiCGetBufferFuture<T>> for RdmaGetBufferHandle<T> {
    fn from(f: RofiCGetBufferFuture<T>) -> RdmaGetBufferHandle<T> {
        RdmaGetBufferHandle {
            future: RdmaGetBufferFuture::RofiC(f),
        }
    }
}

impl<T: Remote> Future for RofiCGetBufferFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_at();
        }
        if self.issued_network {
            let mut wait_cnt = self.wait_cnt;
            self.alloc.try_wait(&mut wait_cnt);
            self.wait_cnt = wait_cnt;
            if let Some(_my_cnt) = self.wait_cnt {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            // complete: the drop guard has nothing to wait for
            self.issued_network = false;
        }
        let len = self.len;
        // SAFETY: Either the get was a local copy that finished in `exec_at` (`issued_network` false), or `rofi_c_get`
        // returned Ok and a later `rofi_c_wait` covering it has returned (`wait`, or `try_wait` clearing `wait_cnt`). A
        // failed issue panics in `exec_at` (`expect`) and a failed wait panics in `wait`/`try_wait`; so the first `len`
        // spare elements of `result` hold the source PE's `T`s, valid by the `get_buffer` contract. A later poll gets
        // an empty Vec.
        Poll::Ready(unsafe { take_filled_vec(&mut self.result, len) })
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct RofiCGetIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    my_pe: usize,
    addr: CommAllocAddr,
    pe: usize,
    offset: usize,
    dst: LamellarBuffer<T, B>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    issued_network: bool,
    alloc: RofiCAlloc,
    wait_cnt: Option<usize>,
}

impl<T: Remote, B: AsLamellarBuffer<T>> RofiCGetIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = (self.addr.0 + self.offset * std::mem::size_of::<T>()) as usize;
        if self.pe == self.my_pe {
            unsafe {
                std::ptr::copy(
                    src as *const u8,
                    self.dst.as_mut_slice().as_mut_ptr().cast::<u8>(),
                    self.dst.len() * std::mem::size_of::<T>(),
                )
            }
            self.issued_network = false;
        } else {
            unsafe {
                rofi_c_get(src, self.dst.as_mut_slice(), self.pe).expect("rofi_c_get failed")
            };
            self.issued_network = true;
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
        if self.issued_network {
            self.alloc.wait().expect("rofi_c_wait failed");
            self.issued_network = false;
        }
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop for RofiCGetIntoBufferFuture<T, B> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaGetIntoBufferHandle").print();
        }
        // Dropped while the get is in flight (select, timeout, task abort, or polled and then dropped): the NIC may
        // still be writing the destination, which is freed right after this returns. Wait for it (H-9).
        if self.issued_network
            && let Err(e) = self.alloc.wait()
        {
            tracing::warn!("rofi_c get of a dropped handle failed: {:?}", e);
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<RofiCGetIntoBufferFuture<T, B>>
    for RdmaGetIntoBufferHandle<T, B>
{
    fn from(f: RofiCGetIntoBufferFuture<T, B>) -> RdmaGetIntoBufferHandle<T, B> {
        RdmaGetIntoBufferHandle {
            future: RdmaGetIntoBufferFuture::RofiC(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for RofiCGetIntoBufferFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        if self.issued_network {
            let mut wait_cnt = self.wait_cnt;
            self.alloc.try_wait(&mut wait_cnt);
            self.wait_cnt = wait_cnt;
            if let Some(_my_cnt) = self.wait_cnt {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            // complete: the drop guard has nothing to wait for
            self.issued_network = false;
        }
        Poll::Ready(())
    }
}

// Note: the actual wiring between CommAllocInner::Raw and these RofiC futures
// requires adding a RofiC-specific CommAllocInner variant or routing calls
// from `CommAllocInner::Raw`. That change lives in shared modules; here we
// only provide the backend futures and conversions.

/// L3: whether C ROFI injects a put of `bytes` (`rofi_transport_put`: `len < inject_size` goes to `fi_inject_write`). An
/// unmanaged put (no handle; completion is only promised by a later `wait_all`, barrier or `wait`, see the
/// `CommAllocRdma` contract) need not wait for an injected put before returning:
/// - Buffer reuse: `fi_inject_write` copies the payload before it returns ("the data buffer may be reused immediately"),
///   so the by-value source on this stack frame may be dropped as soon as `rofi_c_put` returns. That was the only reason
///   for the wait. A put that is not injected still reads the source after `rofi_put` returns, and still waits.
/// - Completion accounting: an injected put is still counted (`pending_put_cntr`, and the put counter it is bound to),
///   so the next `wait_all`/`wait`/barrier covers it exactly as before; errors are reported there.
/// - Ordering: the old per-put wait was never an ordering guarantee between the puts a caller had in flight (those were
///   always unordered), only "this put has landed before the next operation of this thread is issued". The callers of
///   the unmanaged by-value forms do not need that: the command queues write a slot only after its owner has released
///   it (the Free acknowledgement, which the owner sends only after it consumed the command), the owner checks each
///   command with a hash, and a sender's next action on the command's data waits for that acknowledgement (the
///   pool-allocation handshake sends its Clear only after the collective pool allocation, which a peer enters only
///   once it has seen this PE's Alloc command); the barrier,
///   Darc state, team drop and panic paths call `wait_rma`/`thread_wait`/`wait_all` after their puts. The libfabric
///   backend has used this rule for its unmanaged puts (`put_unmanaged`: wait only when `size >= inject_size`) all
///   along.
fn put_is_injected(bytes: usize) -> bool {
    bytes < rofi_c_inject_size()
}

impl CommAllocRdma for crate::lamellae::rofi_c_lamellae::fabric::RofiCAlloc {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(offset * std::mem::size_of::<T>() + std::mem::size_of::<T>() <= self.num_bytes());
        RofiCPutFuture {
            my_pe: self.my_pe,
            addr: CommAllocAddr(self.start()),
            offset,
            op: AllocOp::Put(pe, src),
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
            alloc: self.clone(),
            wait_cnt: None,
        }
        .into()
    }

    unsafe fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(offset * std::mem::size_of::<T>() + std::mem::size_of::<T>() <= self.num_bytes());
        let dst = (self.start() + offset * std::mem::size_of::<T>()) as usize;
        if pe != self.my_pe {
            trace!(
                "rofi_c put unmanaged val to pe {} addr: {:x?}",
                pe,
                self.start()
            );
            unsafe { rofi_c_put(std::slice::from_ref(&src), dst, pe).expect("rofi_c_put failed") }
            // L3: wait here only when the put was not injected. This is the path of the active-message command and
            // acknowledgement words (command queues), the barrier and Darc flag words and the team-drop words.
            if !put_is_injected(std::mem::size_of::<T>()) {
                // `src` is a stack local that a non-injected put reads after rofi_put returns, so it must complete
                // before we return.
                self.wait().expect("rofi_c_wait failed");
            }
        } else {
            trace!("rofi_c put unmanaged val locally addr: {:x?}", self.start());
            unsafe { std::ptr::copy(&raw const src, dst as *mut T, 1) }
        }
    }

    unsafe fn put_blocking<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        src: T,
        pe: usize,
        offset: usize,
    ) {
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(offset * std::mem::size_of::<T>() + std::mem::size_of::<T>() <= self.num_bytes());
        let dst = (self.start() + offset * std::mem::size_of::<T>()) as usize;
        if pe != self.my_pe {
            trace!(
                "rofi_c put blocking val to pe {} addr: {:x?}",
                pe,
                self.start()
            );
            unsafe { rofi_c_put(std::slice::from_ref(&src), dst, pe).expect("rofi_c_put failed") }
            self.wait().expect("rofi_c_wait failed");
        } else {
            trace!("rofi_c put blocking val locally addr: {:x?}", self.start());
            unsafe { std::ptr::copy(&raw const src, dst as *mut T, 1) }
        }
    }

    unsafe fn put_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        let src = src.into();
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(
            offset * std::mem::size_of::<T>() + src.len() * std::mem::size_of::<T>()
                <= self.num_bytes()
        );
        RofiCPutFuture {
            my_pe: self.my_pe,
            addr: CommAllocAddr(self.start()),
            offset,
            op: AllocOp::PutBuf(pe, src),
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
            alloc: self.clone(),
            wait_cnt: None,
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
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(
            offset * std::mem::size_of::<T>() + src.len() * std::mem::size_of::<T>()
                <= self.num_bytes()
        );
        let dst = (self.start() + offset * std::mem::size_of::<T>()) as usize;
        if pe != self.my_pe {
            let bytes = src.len() * std::mem::size_of::<T>();
            if bytes < rofi_c_inject_size() {
                // injected: rofi copies the payload while it posts the put, so `src` may be dropped on return
                unsafe { rofi_c_put(src.as_slice(), dst, pe).expect("rofi_c_put failed") }
            } else {
                // not injected: the transfer reads `src` after rofi_put returns. Box it first (an `Owned` input holds its value inline, so
                // moving the enum would move the bytes being read), then keep it until a wait has completed the put.
                let src = Box::new(src);
                unsafe { rofi_c_put(src.as_slice(), dst, pe).expect("rofi_c_put failed") }
                let heap = matches!(
                    &*src,
                    MemregionRdmaInputInner::ArcVec(_) | MemregionRdmaInputInner::Owned(_)
                );
                rofi_c_park(src, if heap { bytes } else { 0 });
            }
        } else {
            unsafe { std::ptr::copy(src.as_ptr(), dst as *mut T, src.len()) }
        }
    }

    unsafe fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        offset: usize,
    ) -> RdmaHandle<T> {
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(offset * std::mem::size_of::<T>() + std::mem::size_of::<T>() <= self.num_bytes());
        RofiCPutFuture {
            my_pe: self.my_pe,
            addr: CommAllocAddr(self.start()),
            offset,
            op: AllocOp::PutAll(self.all_pes(), src),
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
            alloc: self.clone(),
            wait_cnt: None,
        }
        .into()
    }

    unsafe fn put_all_unmanaged<T: Remote>(&self, src: T, offset: usize) {
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(offset * std::mem::size_of::<T>() + std::mem::size_of::<T>() <= self.num_bytes());
        for pe in self.all_pes() {
            let dst = (self.start() + offset * std::mem::size_of::<T>()) as usize;
            if pe != self.my_pe {
                unsafe {
                    rofi_c_put(std::slice::from_ref(&src), dst, pe).expect("rofi_c_put failed")
                }
            } else {
                unsafe { std::ptr::copy(&raw const src, dst as *mut T, 1) }
            }
        }
        // L3: as in `put_unmanaged`: only a put that was not injected still reads the stack local `src` after rofi_put
        // returns, so only then must every put complete before we return.
        if !put_is_injected(std::mem::size_of::<T>()) {
            self.wait().expect("rofi_c_wait failed");
        }
    }

    unsafe fn put_all_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) -> RdmaHandle<T> {
        let src = src.into();
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(
            offset * std::mem::size_of::<T>() + src.len() * std::mem::size_of::<T>()
                <= self.num_bytes()
        );
        RofiCPutFuture {
            my_pe: self.my_pe,
            addr: CommAllocAddr(self.start()),
            offset,
            op: AllocOp::PutAllBuf(self.all_pes(), src),
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
            alloc: self.clone(),
            wait_cnt: None,
        }
        .into()
    }

    unsafe fn put_all_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) {
        let src = src.into();
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(
            offset * std::mem::size_of::<T>() + src.len() * std::mem::size_of::<T>()
                <= self.num_bytes()
        );
        let bytes = src.len() * std::mem::size_of::<T>();
        // see `put_buffer_unmanaged`: a payload of at least the inject size is read after rofi_put returns, so the (boxed) input is kept
        // until a wait has completed every put that reads it
        let large = bytes >= rofi_c_inject_size();
        let src = Box::new(src);
        for pe in self.all_pes() {
            let dst = (self.start() + offset * std::mem::size_of::<T>()) as usize;
            if pe != self.my_pe {
                unsafe { rofi_c_put(src.as_slice(), dst, pe).expect("rofi_c_put failed") }
            } else {
                unsafe { std::ptr::copy(src.as_ptr(), dst as *mut T, src.len()) }
            }
        }
        if large {
            let heap = matches!(
                &*src,
                MemregionRdmaInputInner::ArcVec(_) | MemregionRdmaInputInner::Owned(_)
            );
            rofi_c_park(src, if heap { bytes } else { 0 });
        }
    }

    unsafe fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T> {
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(offset * std::mem::size_of::<T>() + std::mem::size_of::<T>() <= self.num_bytes());
        RofiCGetFuture {
            my_pe: self.my_pe,
            addr: CommAllocAddr(self.start()),
            pe,
            offset,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
            issued_network: false,
            result: Box::new_uninit(),
            alloc: self.clone(),
            wait_cnt: None,
        }
        .into()
    }

    unsafe fn blocking_get<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
    ) -> T {
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(offset * std::mem::size_of::<T>() + std::mem::size_of::<T>() <= self.num_bytes());
        let mut val = MaybeUninit::<T>::uninit();
        let val_slice = std::slice::from_mut(&mut val);
        let src = (self.start() + offset * std::mem::size_of::<T>()) as usize;
        if pe == self.my_pe {
            unsafe {
                std::ptr::copy(
                    src as *const u8,
                    val.as_mut_ptr().cast::<u8>(),
                    std::mem::size_of::<T>(),
                )
            }
        } else {
            unsafe { rofi_c_get(src, val_slice, pe).expect("rofi_c_get failed") };
            self.wait().expect("rofi_c_wait failed");
        }
        // SAFETY: every byte of `val` was written, by the local copy or by the network get, which `rofi_c_get` issued
        // successfully and `wait` completed. A failed issue or wait panics (`expect`, and `rofi_c_wait` errors panic
        // in `wait`) before this point, so no unwritten byte is read. The bytes are the source PE's `T`, a valid `T`
        // by the caller's contract.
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
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(
            offset * std::mem::size_of::<T>() + len * std::mem::size_of::<T>() <= self.num_bytes()
        );
        RofiCGetBufferFuture {
            my_pe: self.my_pe,
            addr: CommAllocAddr(self.start()),
            pe,
            offset,
            len,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
            issued_network: false,
            result: Vec::with_capacity(len),
            alloc: self.clone(),
            wait_cnt: None,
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
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(
            offset * std::mem::size_of::<T>() + len * std::mem::size_of::<T>() <= self.num_bytes()
        );
        let mut dst = Vec::<T>::with_capacity(len);
        let src = (self.start() + offset * std::mem::size_of::<T>()) as usize;
        if pe == self.my_pe {
            unsafe {
                std::ptr::copy(
                    src as *const u8,
                    dst.as_mut_ptr().cast::<u8>(),
                    len * std::mem::size_of::<T>(),
                )
            }
        } else {
            // SAFETY: `src` is `pe`'s copy of this allocation at `offset` (in range by the fn contract); the
            // destination is the spare capacity of `dst`, live until `wait` below completes the get.
            unsafe {
                rofi_c_get(src, &mut dst.spare_capacity_mut()[..len], pe)
                    .expect("rofi_c_get failed")
            };
            self.wait().expect("rofi_c_wait failed");
        }
        // SAFETY: the first `len` elements of `dst`'s spare capacity were written, by the local copy or by the network
        // get, which `rofi_c_get` issued successfully and `wait` completed. A failed issue or wait panics (`expect`,
        // and `rofi_c_wait` errors panic in `wait`) before this point, so the length never covers unwritten bytes.
        // The bytes are the source PE's `T`s, valid by the caller's contract.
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
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(
            offset * std::mem::size_of::<T>() + dst.len() * std::mem::size_of::<T>()
                <= self.num_bytes()
        );
        RofiCGetIntoBufferFuture {
            my_pe: self.my_pe,
            addr: CommAllocAddr(self.start()),
            pe,
            offset,
            dst,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
            issued_network: false,
            alloc: self.clone(),
            wait_cnt: None,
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
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(
            offset * std::mem::size_of::<T>() + dst.len() * std::mem::size_of::<T>()
                <= self.num_bytes()
        );
        let src = (self.start() + offset * std::mem::size_of::<T>()) as usize;
        if pe == self.my_pe {
            unsafe { std::ptr::copy(src as *const T, dst.as_mut_slice().as_mut_ptr(), dst.len()) }
        } else {
            unsafe {
                rofi_c_get(src, dst.as_mut_slice(), pe).expect("rofi_c_get failed");
            }
            self.wait().expect("rofi_c_wait failed");
        }
    }

    unsafe fn get_into_buffer_unmanaged<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        mut dst: LamellarBuffer<T, B>,
    ) {
        // ROFI-OOB1: the same window check as the shmem, ucx and libfabric backends, before any address is formed.
        assert!(
            offset * std::mem::size_of::<T>() + dst.len() * std::mem::size_of::<T>()
                <= self.num_bytes()
        );
        let src = (self.start() + offset * std::mem::size_of::<T>()) as usize;
        if pe == self.my_pe {
            unsafe { std::ptr::copy(src as *const T, dst.as_mut_slice().as_mut_ptr(), dst.len()) }
        } else {
            unsafe {
                rofi_c_get(src, dst.as_mut_slice(), pe).expect("rofi_c_get failed");
            }
        }
    }
}

impl CommAllocRdma for crate::lamellae::rofi_c_lamellae::fabric::OneSidedRofiCAlloc {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.alloc.put(scheduler, counters, src, pe, offset) }
    }
    unsafe fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.alloc.put_unmanaged(src, pe, offset) }
    }
    unsafe fn put_blocking<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        src: T,
        pe: usize,
        offset: usize,
    ) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.alloc.put_blocking(_scheduler, src, pe, offset) }
    }
    unsafe fn put_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.alloc.put_buffer(scheduler, counters, src, pe, offset) }
    }
    unsafe fn put_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.alloc.put_buffer_unmanaged(src, pe, offset) }
    }
    unsafe fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        offset: usize,
    ) -> RdmaHandle<T> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.alloc.put_all(scheduler, counters, src, offset) }
    }
    unsafe fn put_all_unmanaged<T: Remote>(&self, src: T, offset: usize) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.alloc.put_all_unmanaged(src, offset) }
    }
    unsafe fn put_all_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) -> RdmaHandle<T> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.alloc.put_all_buffer(scheduler, counters, src, offset) }
    }
    unsafe fn put_all_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.alloc.put_all_buffer_unmanaged(src, offset) }
    }
    unsafe fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.alloc.get(scheduler, counters, pe, offset) }
    }
    unsafe fn blocking_get<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
    ) -> T {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.alloc.blocking_get(_scheduler, pe, offset) }
    }
    unsafe fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.alloc.get_buffer(scheduler, counters, pe, offset, len) }
    }
    unsafe fn blocking_get_buffer<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> Vec<T> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.alloc.blocking_get_buffer(_scheduler, pe, offset, len) }
    }
    unsafe fn get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe {
            self.alloc
                .get_into_buffer(scheduler, counters, pe, offset, dst)
        }
    }
    unsafe fn blocking_get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe {
            self.alloc
                .blocking_get_into_buffer(_scheduler, pe, offset, dst)
        }
    }
    unsafe fn get_into_buffer_unmanaged<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged.
        unsafe { self.alloc.get_into_buffer_unmanaged(pe, offset, dst) }
    }
}
