use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use pin_project::{pin_project, pinned_drop};

use crate::{
    AsLamellarBuffer, BroadcastInput, LamellarBuffer, LamellarTask, Remote, ScatterInput,
    active_messaging::AMCounters,
    lamellae::{
        collective::{
            CollectiveAllGatherIntoBufferOpFuture, CollectiveAllGatherIntoBufferOpHandle,
            CollectiveAllGatherOpFuture, CollectiveAllGatherOpHandle,
            CollectiveAllReduceInPlaceOpFuture, CollectiveAllReduceInPlaceOpHandle,
            CollectiveAllReduceIntoBufferOpFuture, CollectiveAllReduceIntoBufferOpHandle,
            CollectiveAllReduceOpFuture, CollectiveAllReduceOpHandle,
            CollectiveAllToAllIntoBufferOpFuture, CollectiveAllToAllIntoBufferOpHandle,
            CollectiveAllToAllOpFuture, CollectiveAllToAllOpHandle,
            CollectiveBroadcastIntoBufferOpFuture, CollectiveBroadcastIntoBufferOpHandle,
            CollectiveBroadcastOpFuture, CollectiveBroadcastOpHandle,
            CollectiveGatherIntoBufferOpFuture, CollectiveGatherIntoBufferOpHandle,
            CollectiveGatherOpFuture, CollectiveGatherOpHandle, CollectiveReduceIntoBufferOpFuture,
            CollectiveReduceIntoBufferOpHandle, CollectiveReduceOpFuture, CollectiveReduceOpHandle,
            CollectiveReduceScatterIntoBufferOpFuture, CollectiveReduceScatterIntoBufferOpHandle,
            CollectiveReduceScatterOpFuture, CollectiveReduceScatterOpHandle,
            CollectiveScatterIntoBufferOpFuture, CollectiveScatterIntoBufferOpHandle,
            CollectiveScatterOpFuture, CollectiveScatterOpHandle, CommAllocCollectiveAllGather,
            CommAllocCollectiveAllReduce, CommAllocCollectiveAllToAll,
            CommAllocCollectiveBroadcast, CommAllocCollectiveGather, CommAllocCollectiveReduce,
            CommAllocCollectiveReduceScatter, CommAllocCollectiveScatter, ReduceOp, RootOrBuffer,
            RootOrLamellarBuffer, RootSrcOrBuffer, RootSrcOrLamellarBuffer,
            RootSrcOrLamellarBufferInner, ScatterInputInner, local_reduce,
        },
        comm::atomic::atomic_type_supported,
        shmem_lamellae::fabric::{COLL_EAGER_BYTES, COLL_RD_BYTES, ShmemAlloc},
    },
    scheduler::Scheduler,
    warnings::RuntimeWarning,
};

// Chunk the reduction so the accumulator stays in L1 while every peer is folded in.
const REDUCE_CHUNK_BYTES: usize = 16 * 1024;

/// `out = op over all alloc PEs of peer[off..off + out.len()]`, where `base(idx)` is where the
/// `idx`-th PE's data starts (its published index, or its eager slot). The fold order is the
/// same on every PE, so float results match bit for bit. Call only after every peer has arrived.
fn reduce_peers<T: Remote>(
    alloc: &ShmemAlloc,
    base: impl Fn(usize) -> *const T,
    off: usize,
    out: &mut [T],
    op: &ReduceOp,
) {
    let peer = |idx: usize, start: usize, n: usize| {
        // SAFETY: `base(idx)` starts PE `idx`'s input for this collective (its published element, or its eager slot,
        // sized by the caller's `eager` check), which covers `off + out.len()` elements under the collective range
        // contract (the public `# Safety`: every range fits its backing); `start + n <= out.len()`.
        let p = unsafe { base(idx).add(off + start) };
        // SAFETY: those `n` elements lie in that input, hold valid `T`s, and are not rewritten before every PE marks
        // done (zero copy) or two epochs later (eager); the caller waited for `idx` to arrive.
        unsafe { std::slice::from_raw_parts(p, n) }
    };
    let chunk = std::cmp::max(
        REDUCE_CHUNK_BYTES / std::cmp::max(std::mem::size_of::<T>(), 1),
        1,
    );
    let mut start = 0;
    while start < out.len() {
        let n = std::cmp::min(chunk, out.len() - start);
        let acc = &mut out[start..start + n];
        acc.copy_from_slice(peer(0, start, n));
        for idx in 1..alloc.num_pes() {
            local_reduce(op, acc, peer(idx, start, n));
        }
        start += n;
    }
}

// Synchronization for all collectives below (flags in fabric.rs). Two modes, chosen from the
// op's size, which is the same on every PE:
// - zero copy: arrive publishes this PE's index, readers wait for the arrivals they need and
//   read the input in place, and a PE returns only once every PE that reads its data has
//   marked done. The input memory is never modified.
// - eager (input fits `COLL_EAGER_BYTES`): arrive copies the input into a parity scratch slot,
//   readers read the slots, and nobody waits for done, so the op costs one sync.

#[inline(always)]
fn eager<T>(elems: usize) -> bool {
    elems * std::mem::size_of::<T>() <= COLL_EAGER_BYTES
}

/// This PE's `len` elements at `index`, as bytes for an eager arrive.
#[inline(always)]
fn my_bytes<T>(alloc: &ShmemAlloc, index: usize, len: usize) -> &[u8] {
    let n = len * std::mem::size_of::<T>();
    assert!(
        index * std::mem::size_of::<T>() + n <= alloc.num_bytes(),
        "collective range {index}..{index}+{len} exceeds the allocation"
    );
    // SAFETY: the offset was just checked to lie inside this PE's allocation.
    let start = unsafe {
        alloc
            .data
            .cast_const()
            .add(index * std::mem::size_of::<T>())
    };
    // SAFETY: the `n` bytes at `start` lie inside the allocation (checked above), mapped while `alloc` lives; `T` is a
    // plain integer here (see `zeroed_result`), so its bytes are all initialized.
    unsafe { std::slice::from_raw_parts(start, n) }
}

/// This PE's `len` elements at `index`.
#[inline(always)]
fn my_elems<T>(alloc: &ShmemAlloc, index: usize, len: usize) -> &[T] {
    let bytes = my_bytes::<T>(alloc, index, len);
    // SAFETY: `my_bytes` checked the range; the allocation is aligned for `T` (collective allocations use the
    // element alignment) and holds valid `T`s.
    unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast::<T>(), len) }
}

/// A result vector of `len` zeros. The shmem collectives only take the integer types of `atomic_type_supported`
/// (`collective_avail`; everything else runs the manual algorithms), and all-zero is a valid integer.
fn zeroed_result<T: Remote>(len: usize) -> Vec<T> {
    assert!(
        atomic_type_supported::<T>(),
        "shmem collective on unsupported type {}",
        std::any::type_name::<T>()
    );
    // SAFETY: `T` is one of the primitive integer types (asserted), for which the all-zero pattern is valid.
    (0..len).map(|_| unsafe { std::mem::zeroed() }).collect()
}

/// Every PE reduces all peers' `len` elements into `out`.
fn all_reduce<T: Remote>(alloc: &ShmemAlloc, index: usize, op: &ReduceOp, out: &mut [T]) {
    let p = alloc.num_pes();
    if alloc.coll_rd_avail() && std::mem::size_of_val(out) <= COLL_RD_BYTES {
        return all_reduce_rd(alloc, index, op, out);
    }
    if eager::<T>(out.len()) {
        let epoch = alloc.coll_eager_arrive(my_bytes::<T>(alloc, index, out.len()));
        alloc.coll_wait_all_arrive(epoch);
        reduce_peers(alloc, |i| alloc.coll_eager_peer::<T>(i, epoch), 0, out, op);
        return;
    }
    if p >= RSAG_MIN_PES && eager::<T>(out.len().div_ceil(p)) {
        return all_reduce_rsag(alloc, index, op, out);
    }
    let epoch = alloc.coll_arrive(index);
    alloc.coll_wait_all_arrive(epoch);
    reduce_peers(
        alloc,
        |i| alloc.coll_peer_addr::<T>(i) as *const T,
        0,
        out,
        op,
    );
    alloc.coll_done(epoch);
    alloc.coll_wait_all_done(epoch);
}

/// Small all-reduce by recursive doubling: log2(P) rounds, each waiting on one partner's
/// subslot (flag and data share a line), instead of every PE reading all P peers. PEs past the
/// largest power of two fold into a partner first and get the result copied back. Each pair
/// combines the lower rank's data first, so every PE ends with the same bits.
fn all_reduce_rd<T: Remote>(alloc: &ShmemAlloc, index: usize, op: &ReduceOp, out: &mut [T]) {
    let p = alloc.num_pes();
    let me = alloc.my_alloc_pe;
    let p2 = 1 << p.ilog2();
    let n = out.len();
    // SAFETY: a view of initialized integer `T`s (no padding) as their bytes, for the same lifetime.
    let bytes = |s: &[T]| unsafe {
        std::slice::from_raw_parts(s.as_ptr().cast::<u8>(), std::mem::size_of_val(s))
    };
    let epoch = alloc.coll_rd_begin();
    // SAFETY: `coll_rd_get` waited for PE `idx`'s subslot `k` flag at `epoch`, after which the peer does not rewrite
    // it for two epochs; `size_of_val(out) <= COLL_RD_BYTES` (the caller's check), so `n` elements fit the subslot.
    let sub = |idx: usize, k: usize| unsafe {
        std::slice::from_raw_parts(alloc.coll_rd_get::<T>(idx, epoch, k), n)
    };
    out.copy_from_slice(my_elems::<T>(alloc, index, n));
    if me >= p2 {
        alloc.coll_rd_put(epoch, 0, bytes(out));
        out.copy_from_slice(sub(me - p2, alloc.coll_rd_post()));
        alloc.coll_rd_end(epoch);
        return;
    }
    if me + p2 < p {
        local_reduce(op, out, sub(me + p2, 0));
    }
    let (mut dist, mut k) = (1, 1);
    while dist < p2 {
        let partner = me ^ dist;
        alloc.coll_rd_put(epoch, k, bytes(out));
        if me < partner {
            local_reduce(op, out, sub(partner, k));
        } else {
            out.copy_from_slice(sub(partner, k));
            local_reduce(op, out, sub(me, k));
        }
        dist <<= 1;
        k += 1;
    }
    if me + p2 < p {
        alloc.coll_rd_put(epoch, alloc.coll_rd_post(), bytes(out));
    }
    alloc.coll_rd_end(epoch);
}

// Reduce-scatter + allgather pays off once each PE would otherwise read P full inputs.
const RSAG_MIN_PES: usize = 4;

/// Mid-size all-reduce: PE i reduces chunk i of every peer's input (read in place) into its own
/// eager slot, then everyone copies all chunks out of the slots. Each PE reads 2 * len instead
/// of P * len. `done` doubles as "my chunk is ready" and "I've finished reading your input".
///
/// Slot reuse: the slot for `epoch` was last read at `epoch - 2`; writing it only after every PE
/// arrived at `epoch` implies everyone has returned from that op.
fn all_reduce_rsag<T: Remote>(alloc: &ShmemAlloc, index: usize, op: &ReduceOp, out: &mut [T]) {
    let p = alloc.num_pes();
    let me = alloc.my_alloc_pe;
    let (q, r) = (out.len() / p, out.len() % p);
    let range = |i: usize| {
        let start = i * q + std::cmp::min(i, r);
        start..start + q + (i < r) as usize
    };
    let epoch = alloc.coll_arrive(index);
    alloc.coll_wait_all_arrive(epoch);
    let mine = range(me);
    // SAFETY: this PE's own eager slot for `epoch`: `mine.len()` elements fit it (the caller's
    // `eager(len.div_ceil(p))` check), it is 64-byte aligned, peers read it only after `coll_done` below, and the
    // previous reads of this parity ended before `coll_wait_all_arrive` returned. No other reference to it exists.
    let slot = unsafe {
        std::slice::from_raw_parts_mut(alloc.coll_eager_peer::<T>(me, epoch).cast_mut(), mine.len())
    };
    reduce_peers(
        alloc,
        |i| alloc.coll_peer_addr::<T>(i) as *const T,
        mine.start,
        slot,
        op,
    );
    alloc.coll_done(epoch);
    // start with our own chunk, then rotate so PEs don't all poll the same peer first
    for k in 0..p {
        let i = (me + k) % p;
        alloc.coll_wait_done(i, epoch);
        let ri = range(i);
        // SAFETY: PE `i` filled its eager slot with `ri.len()` reduced elements and marked done (waited for above);
        // it is not rewritten for two epochs.
        let src =
            unsafe { std::slice::from_raw_parts(alloc.coll_eager_peer::<T>(i, epoch), ri.len()) };
        out[ri].copy_from_slice(src);
    }
}

/// Only `root` reads, so the others only wait for it (zero copy) or not at all (eager).
fn reduce<T: Remote>(
    root: usize,
    alloc: &ShmemAlloc,
    index: usize,
    len: usize,
    op: &ReduceOp,
    out: Option<&mut [T]>,
) {
    if eager::<T>(len) {
        let epoch = alloc.coll_eager_arrive(my_bytes::<T>(alloc, index, len));
        if let Some(out) = out {
            alloc.coll_wait_all_arrive(epoch);
            reduce_peers(alloc, |i| alloc.coll_eager_peer::<T>(i, epoch), 0, out, op);
        }
        return;
    }
    let epoch = alloc.coll_arrive(index);
    if let Some(out) = out {
        alloc.coll_wait_all_arrive(epoch);
        reduce_peers(
            alloc,
            |i| alloc.coll_peer_addr::<T>(i) as *const T,
            0,
            out,
            op,
        );
        alloc.coll_done(epoch);
    } else {
        alloc.coll_done(epoch);
        alloc.coll_wait_done(root, epoch);
    }
}

/// PE i reduces chunk i of every peer's `len` elements.
fn reduce_scatter<T: Remote>(
    alloc: &ShmemAlloc,
    index: usize,
    len: usize,
    op: &ReduceOp,
    out: &mut [T],
) {
    let chunk = len / alloc.num_pes();
    let off = alloc.my_alloc_pe * chunk;
    if eager::<T>(len) {
        let epoch = alloc.coll_eager_arrive(my_bytes::<T>(alloc, index, len));
        alloc.coll_wait_all_arrive(epoch);
        reduce_peers(
            alloc,
            |i| alloc.coll_eager_peer::<T>(i, epoch),
            off,
            &mut out[..chunk],
            op,
        );
        return;
    }
    let epoch = alloc.coll_arrive(index);
    alloc.coll_wait_all_arrive(epoch);
    reduce_peers(
        alloc,
        |i| alloc.coll_peer_addr::<T>(i) as *const T,
        off,
        &mut out[..chunk],
        op,
    );
    alloc.coll_done(epoch);
    alloc.coll_wait_all_done(epoch);
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveAllReduceFuture<T: Remote> {
    pub(crate) alloc: ShmemAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemCollectiveAllReduceFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        all_reduce(
            &self.alloc,
            self.index,
            &self.op,
            &mut self.result[..self.len],
        );
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
        let mut res = Vec::new();
        std::mem::swap(&mut self.result, &mut res);
        res
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ShmemCollectiveAllReduceFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveAllReduceFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemCollectiveAllReduceFuture<T>> for CollectiveAllReduceOpHandle<T> {
    fn from(f: ShmemCollectiveAllReduceFuture<T>) -> CollectiveAllReduceOpHandle<T> {
        CollectiveAllReduceOpHandle {
            future: CollectiveAllReduceOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote> Future for ShmemCollectiveAllReduceFuture<T> {
    type Output = Vec<T>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let mut res = Vec::new();
        std::mem::swap(&mut self.result, &mut res);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveAllReduceIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: ShmemAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemCollectiveAllReduceIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        all_reduce(
            &self.alloc,
            self.index,
            &self.op,
            &mut self.result.as_mut_slice()[..self.len],
        );
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemCollectiveAllReduceIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveAllReduceIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemCollectiveAllReduceIntoBufferFuture<T, B>>
    for CollectiveAllReduceIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemCollectiveAllReduceIntoBufferFuture<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        CollectiveAllReduceIntoBufferOpHandle {
            future: CollectiveAllReduceIntoBufferOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for ShmemCollectiveAllReduceIntoBufferFuture<T, B> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveAllReduceInPlaceFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: ShmemAlloc,
    pub(super) op: ReduceOp,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    phantom: std::marker::PhantomData<T>,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemCollectiveAllReduceInPlaceFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let len = self.result.len();
        assert!(
            len * std::mem::size_of::<T>() <= self.alloc.num_bytes(),
            "reduce_all_in_place buffer ({} bytes) exceeds shmem collective scratch capacity ({} bytes)",
            len * std::mem::size_of::<T>(),
            self.alloc.num_bytes(),
        );
        // stage the caller's (possibly off-alloc) buffer in this alloc's own memory, the only
        // memory peers can read, and put the alloc's contents back once every peer is done
        // Raw copies only: a `&mut` over the allocation would be live across `all_reduce`, which reads the same
        // memory through `alloc.data` (and peers read it too).
        let to_replace: Vec<T> = my_elems::<T>(&self.alloc, 0, len).to_vec();
        let base = self.alloc.data.cast::<T>();
        // SAFETY: `len` elements fit the allocation (asserted above, and by `my_elems`); the caller's buffer is not
        // shared memory, so the ranges are disjoint; no reference to the allocation is live.
        unsafe { std::ptr::copy_nonoverlapping(self.result.as_slice().as_ptr(), base, len) };
        all_reduce(&self.alloc, 0, &self.op, self.result.as_mut_slice());
        // SAFETY: as above; every peer is done reading when `all_reduce` returns.
        unsafe { std::ptr::copy_nonoverlapping(to_replace.as_ptr(), base, len) };
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop for ShmemCollectiveAllReduceInPlaceFuture<T, B> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveAllReduceInPlaceFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemCollectiveAllReduceInPlaceFuture<T, B>>
    for CollectiveAllReduceInPlaceOpHandle<T, B>
{
    fn from(
        f: ShmemCollectiveAllReduceInPlaceFuture<T, B>,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        CollectiveAllReduceInPlaceOpHandle {
            future: CollectiveAllReduceInPlaceOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for ShmemCollectiveAllReduceInPlaceFuture<T, B> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveReduceFuture<T: Remote> {
    pub(crate) alloc: ShmemAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(super) op: ReduceOp,
    pub(crate) target: RootOrBuffer<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemCollectiveReduceFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        match &mut self.target {
            RootOrBuffer::Root(result) => {
                let root = self.alloc.my_alloc_pe;
                reduce(
                    root,
                    &self.alloc,
                    self.index,
                    self.len,
                    &self.op,
                    Some(&mut result[..self.len]),
                );
            }
            RootOrBuffer::NotRoot(root) => {
                reduce::<T>(*root, &self.alloc, self.index, self.len, &self.op, None);
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        self.exec_op();
        match &mut self.target {
            RootOrBuffer::Root(r) => {
                let mut res = Vec::new();
                std::mem::swap(&mut res, r);
                Some(res)
            }
            RootOrBuffer::NotRoot(_) => None,
        }
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Option<Vec<T>>> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ShmemCollectiveReduceFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveReduceFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemCollectiveReduceFuture<T>> for CollectiveReduceOpHandle<T> {
    fn from(f: ShmemCollectiveReduceFuture<T>) -> CollectiveReduceOpHandle<T> {
        CollectiveReduceOpHandle {
            future: CollectiveReduceOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote> Future for ShmemCollectiveReduceFuture<T> {
    type Output = Option<Vec<T>>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match &mut self.target {
            RootOrBuffer::Root(r) => {
                let mut res = Vec::new();
                std::mem::swap(&mut res, r);
                Poll::Ready(Some(res))
            }
            RootOrBuffer::NotRoot(_) => Poll::Ready(None),
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveReduceIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: ShmemAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(super) op: ReduceOp,
    pub(crate) target: RootOrLamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemCollectiveReduceIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        match &mut self.target {
            RootOrLamellarBuffer::Root(result) => {
                let root = self.alloc.my_alloc_pe;
                let out = &mut result.as_mut_slice()[..self.len];
                reduce(root, &self.alloc, self.index, self.len, &self.op, Some(out));
            }
            RootOrLamellarBuffer::NotRoot(root) => {
                reduce::<T>(*root, &self.alloc, self.index, self.len, &self.op, None);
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
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop for ShmemCollectiveReduceIntoBufferFuture<T, B> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveReduceIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemCollectiveReduceIntoBufferFuture<T, B>>
    for CollectiveReduceIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemCollectiveReduceIntoBufferFuture<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        CollectiveReduceIntoBufferOpHandle {
            future: CollectiveReduceIntoBufferOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for ShmemCollectiveReduceIntoBufferFuture<T, B> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}
/// PEs with a `result` copy every peer's `len` elements as soon as that peer arrives.
/// `all_read`: every PE has a result, so all wait for all; otherwise only `root` reads.
fn gather<T: Remote>(
    root: usize,
    alloc: &ShmemAlloc,
    result: Option<&mut [T]>,
    index: usize,
    len: usize,
    all_read: bool,
) {
    if eager::<T>(len) {
        let epoch = alloc.coll_eager_arrive(my_bytes::<T>(alloc, index, len));
        if let Some(result) = result {
            for pe in 0..alloc.num_pes() {
                alloc.coll_wait_arrive(pe, epoch);
                // SAFETY: PE `pe` copied its `len` elements into its eager slot before the arrive waited for above,
                // and does not rewrite it for two epochs.
                let src = unsafe {
                    std::slice::from_raw_parts(alloc.coll_eager_peer::<T>(pe, epoch), len)
                };
                result[(pe * len)..((pe + 1) * len)].copy_from_slice(src);
            }
        }
        return;
    }
    let epoch = alloc.coll_arrive(index);
    if let Some(result) = result {
        for pe in 0..alloc.num_pes() {
            alloc.coll_wait_arrive(pe, epoch);
            // SAFETY: PE `pe` published its element index and arrived (waited for above); its `len` elements there
            // fit its backing (range contract) and stay unmodified until every PE marks done.
            let src = unsafe {
                std::slice::from_raw_parts(alloc.coll_peer_addr::<T>(pe) as *const T, len)
            };
            result[(pe * len)..((pe + 1) * len)].copy_from_slice(src);
        }
    }
    alloc.coll_done(epoch);
    if all_read {
        alloc.coll_wait_all_done(epoch);
    } else {
        alloc.coll_wait_done(root, epoch);
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveAllGatherFuture<T: Remote> {
    pub(crate) alloc: ShmemAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemCollectiveAllGatherFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        gather(
            0,
            &self.alloc,
            Some(&mut self.result),
            self.index,
            self.len,
            true,
        );
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);

        res
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ShmemCollectiveAllGatherFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveAllGatherFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemCollectiveAllGatherFuture<T>> for CollectiveAllGatherOpHandle<T> {
    fn from(f: ShmemCollectiveAllGatherFuture<T>) -> CollectiveAllGatherOpHandle<T> {
        CollectiveAllGatherOpHandle {
            future: CollectiveAllGatherOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote> Future for ShmemCollectiveAllGatherFuture<T> {
    type Output = Vec<T>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveAllGatherIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: ShmemAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemCollectiveAllGatherIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        gather(
            0,
            &self.alloc,
            Some(self.result.as_mut_slice()),
            self.index,
            self.len,
            true,
        );
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemCollectiveAllGatherIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveAllGatherIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemCollectiveAllGatherIntoBufferFuture<T, B>>
    for CollectiveAllGatherIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemCollectiveAllGatherIntoBufferFuture<T, B>,
    ) -> CollectiveAllGatherIntoBufferOpHandle<T, B> {
        CollectiveAllGatherIntoBufferOpHandle {
            future: CollectiveAllGatherIntoBufferOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for ShmemCollectiveAllGatherIntoBufferFuture<T, B> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveGatherFuture<T: Remote> {
    pub(crate) alloc: ShmemAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) target: RootOrBuffer<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemCollectiveGatherFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        match &mut self.target {
            RootOrBuffer::Root(result) => {
                gather(
                    self.alloc.my_alloc_pe,
                    &self.alloc,
                    Some(result.as_mut_slice()),
                    self.index,
                    self.len,
                    false,
                );
            }
            RootOrBuffer::NotRoot(root) => {
                gather::<T>(*root, &self.alloc, None, self.index, self.len, false);
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        self.exec_op();
        match &mut self.target {
            RootOrBuffer::Root(r) => {
                let mut res = Vec::new();
                std::mem::swap(&mut res, r);
                Some(res)
            }
            RootOrBuffer::NotRoot(_) => None,
        }
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Option<Vec<T>>> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ShmemCollectiveGatherFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveGatherFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemCollectiveGatherFuture<T>> for CollectiveGatherOpHandle<T> {
    fn from(f: ShmemCollectiveGatherFuture<T>) -> CollectiveGatherOpHandle<T> {
        CollectiveGatherOpHandle {
            future: CollectiveGatherOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote> Future for ShmemCollectiveGatherFuture<T> {
    type Output = Option<Vec<T>>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match &mut self.target {
            RootOrBuffer::Root(r) => {
                let mut res = Vec::new();
                std::mem::swap(&mut res, r);
                Poll::Ready(Some(res))
            }
            RootOrBuffer::NotRoot(_) => Poll::Ready(None),
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveGatherIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: ShmemAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) target: RootOrLamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemCollectiveGatherIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        match &mut self.target {
            RootOrLamellarBuffer::Root(result) => {
                gather(
                    self.alloc.my_alloc_pe,
                    &self.alloc,
                    Some(result.as_mut_slice()),
                    self.index,
                    self.len,
                    false,
                );
            }
            RootOrLamellarBuffer::NotRoot(root) => {
                gather::<T>(*root, &self.alloc, None, self.index, self.len, false);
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
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop for ShmemCollectiveGatherIntoBufferFuture<T, B> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveGatherIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemCollectiveGatherIntoBufferFuture<T, B>>
    for CollectiveGatherIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemCollectiveGatherIntoBufferFuture<T, B>,
    ) -> CollectiveGatherIntoBufferOpHandle<T, B> {
        CollectiveGatherIntoBufferOpHandle {
            future: CollectiveGatherIntoBufferOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for ShmemCollectiveGatherIntoBufferFuture<T, B> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveAllToAllFuture<T: Remote> {
    pub(crate) alloc: ShmemAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemCollectiveAllToAllFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        gather(
            0,
            &self.alloc,
            Some(&mut self.result),
            self.index,
            self.len,
            true,
        );
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);
        res
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ShmemCollectiveAllToAllFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveAllToAllFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemCollectiveAllToAllFuture<T>> for CollectiveAllToAllOpHandle<T> {
    fn from(f: ShmemCollectiveAllToAllFuture<T>) -> CollectiveAllToAllOpHandle<T> {
        CollectiveAllToAllOpHandle {
            future: CollectiveAllToAllOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote> Future for ShmemCollectiveAllToAllFuture<T> {
    type Output = Vec<T>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveAllToAllIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: ShmemAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemCollectiveAllToAllIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        gather(
            0,
            &self.alloc,
            Some(self.result.as_mut_slice()),
            self.index,
            self.len,
            true,
        );
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemCollectiveAllToAllIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveAllToAllIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemCollectiveAllToAllIntoBufferFuture<T, B>>
    for CollectiveAllToAllIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemCollectiveAllToAllIntoBufferFuture<T, B>,
    ) -> CollectiveAllToAllIntoBufferOpHandle<T, B> {
        CollectiveAllToAllIntoBufferOpHandle {
            future: CollectiveAllToAllIntoBufferOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for ShmemCollectiveAllToAllIntoBufferFuture<T, B> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveBroadcastFuture<T: Remote> {
    pub(crate) alloc: ShmemAlloc,
    pub(crate) target: RootSrcOrBuffer<T>,
    pub(crate) len: usize,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

fn broadcast_root_side<T: Remote>(alloc: &ShmemAlloc, root_index: usize, len: usize) {
    if eager::<T>(len) {
        alloc.coll_eager_arrive(my_bytes::<T>(alloc, root_index, len));
        return;
    }
    let epoch = alloc.coll_arrive(root_index);
    alloc.coll_done(epoch);
    alloc.coll_wait_all_done(epoch);
}

fn broadcast_non_root_side<T: Remote>(
    alloc: &ShmemAlloc,
    root_index: usize,
    len: usize,
    res: &mut [T],
) {
    if eager::<T>(len) {
        let epoch = alloc.coll_eager_arrive(&[]);
        alloc.coll_wait_arrive(root_index, epoch);
        // SAFETY: the root copied its `len` elements into its eager slot before the arrive waited for above, and does
        // not rewrite it for two epochs.
        res.copy_from_slice(unsafe {
            std::slice::from_raw_parts(alloc.coll_eager_peer::<T>(root_index, epoch), len)
        });
        return;
    }
    let epoch = alloc.coll_arrive(0);
    alloc.coll_wait_arrive(root_index, epoch);
    // SAFETY: the root published its element index and arrived (waited for above); its `len` elements there fit its
    // backing (range contract) and stay unmodified until every PE marks done.
    let src = unsafe {
        std::slice::from_raw_parts(alloc.coll_peer_addr::<T>(root_index) as *const T, len)
    };
    res.copy_from_slice(src);
    alloc.coll_done(epoch);
}

impl<T: Remote> ShmemCollectiveBroadcastFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        match self.target {
            RootSrcOrBuffer::Root(index) => {
                broadcast_root_side::<T>(&self.alloc, index, self.len);
            }
            RootSrcOrBuffer::NotRoot(ref mut res, root) => {
                broadcast_non_root_side(&self.alloc, root, self.len, res.as_mut_slice());
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        self.exec_op();
        match &mut self.target {
            RootSrcOrBuffer::Root(_) => None,
            RootSrcOrBuffer::NotRoot(items, _) => {
                let mut res = Vec::new();
                std::mem::swap(items, &mut res);
                Some(res)
            }
        }
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Option<Vec<T>>> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ShmemCollectiveBroadcastFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveBroadcastFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemCollectiveBroadcastFuture<T>> for CollectiveBroadcastOpHandle<T> {
    fn from(f: ShmemCollectiveBroadcastFuture<T>) -> CollectiveBroadcastOpHandle<T> {
        CollectiveBroadcastOpHandle {
            future: CollectiveBroadcastOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote> Future for ShmemCollectiveBroadcastFuture<T> {
    type Output = Option<Vec<T>>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match &mut self.target {
            RootSrcOrBuffer::Root(_) => Poll::Ready(None),
            RootSrcOrBuffer::NotRoot(items, _) => {
                let mut res = Vec::new();
                std::mem::swap(items, &mut res);
                Poll::Ready(Some(res))
            }
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveBroadcastIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: ShmemAlloc,
    pub(crate) target: RootSrcOrLamellarBufferInner<T, B>,
    pub(crate) len: usize,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemCollectiveBroadcastIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        match self.target {
            RootSrcOrLamellarBufferInner::Root(index) => {
                broadcast_root_side::<T>(&self.alloc, index, self.len);
            }
            RootSrcOrLamellarBufferInner::NotRoot(ref mut res, root) => {
                broadcast_non_root_side(&self.alloc, root, self.len, res.as_mut_slice());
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
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemCollectiveBroadcastIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveBroadcastIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemCollectiveBroadcastIntoBufferFuture<T, B>>
    for CollectiveBroadcastIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemCollectiveBroadcastIntoBufferFuture<T, B>,
    ) -> CollectiveBroadcastIntoBufferOpHandle<T, B> {
        CollectiveBroadcastIntoBufferOpHandle {
            future: CollectiveBroadcastIntoBufferOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for ShmemCollectiveBroadcastIntoBufferFuture<T, B> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

fn scatter_root_side<T: Remote>(alloc: &ShmemAlloc, index: usize, len: usize, res: &mut [T]) {
    // the root is a receiver too: it takes the chunk for its own rank, like the other PEs
    let own = index + alloc.my_alloc_pe * len;
    res.copy_from_slice(my_elems::<T>(alloc, own, len));
    if eager::<T>(len * alloc.num_pes()) {
        alloc.coll_eager_arrive(my_bytes::<T>(alloc, index, len * alloc.num_pes()));
        return;
    }
    let epoch = alloc.coll_arrive(index);
    alloc.coll_done(epoch);
    alloc.coll_wait_all_done(epoch);
}

fn scatter_non_root_side<T: Remote>(
    alloc: &ShmemAlloc,
    root_index: usize,
    len: usize,
    res: &mut [T],
) {
    if eager::<T>(len * alloc.num_pes()) {
        let epoch = alloc.coll_eager_arrive(&[]);
        alloc.coll_wait_arrive(root_index, epoch);
        // SAFETY: the root copied `len * num_pes` elements into its eager slot (the caller's `eager` check sizes them)
        // before the arrive waited for above; this PE's chunk is at `my_alloc_pe * len`.
        let src = unsafe {
            alloc
                .coll_eager_peer::<T>(root_index, epoch)
                .add(alloc.my_alloc_pe * len)
        };
        // SAFETY: as above; the slot is not rewritten for two epochs.
        res.copy_from_slice(unsafe { std::slice::from_raw_parts(src, len) });
        return;
    }
    let epoch = alloc.coll_arrive(0);
    alloc.coll_wait_arrive(root_index, epoch);
    // SAFETY: the root published its index and arrived (waited for above); its `len * num_pes` elements there fit its
    // backing (range contract), and this PE's chunk is at `my_alloc_pe * len`.
    let src =
        unsafe { (alloc.coll_peer_addr::<T>(root_index) as *const T).add(alloc.my_alloc_pe * len) };
    // SAFETY: as above; unmodified until every PE marks done.
    let src = unsafe { std::slice::from_raw_parts(src, len) };
    res.copy_from_slice(src);
    alloc.coll_done(epoch);
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveScatterFuture<T: Remote> {
    pub(crate) alloc: ShmemAlloc,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    src_or_root_pe: ScatterInputInner,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemCollectiveScatterFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        match self.src_or_root_pe {
            ScatterInputInner::Root(index) => {
                scatter_root_side(&self.alloc, index, self.len, &mut self.result);
            }
            ScatterInputInner::NotRoot(root) => {
                scatter_non_root_side(&self.alloc, root, self.len, &mut self.result);
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);
        res
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ShmemCollectiveScatterFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveScatterFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemCollectiveScatterFuture<T>> for CollectiveScatterOpHandle<T> {
    fn from(f: ShmemCollectiveScatterFuture<T>) -> CollectiveScatterOpHandle<T> {
        CollectiveScatterOpHandle {
            future: CollectiveScatterOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote> Future for ShmemCollectiveScatterFuture<T> {
    type Output = Vec<T>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveScatterIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: ShmemAlloc,
    pub(crate) len: usize,
    src_or_root_pe: ScatterInputInner,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemCollectiveScatterIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        match self.src_or_root_pe {
            ScatterInputInner::Root(index) => {
                scatter_root_side(&self.alloc, index, self.len, self.result.as_mut_slice());
            }
            ScatterInputInner::NotRoot(root) => {
                scatter_non_root_side(&self.alloc, root, self.len, self.result.as_mut_slice());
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
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemCollectiveScatterIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveScatterIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemCollectiveScatterIntoBufferFuture<T, B>>
    for CollectiveScatterIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemCollectiveScatterIntoBufferFuture<T, B>,
    ) -> CollectiveScatterIntoBufferOpHandle<T, B> {
        CollectiveScatterIntoBufferOpHandle {
            future: CollectiveScatterIntoBufferOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for ShmemCollectiveScatterIntoBufferFuture<T, B> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveReduceScatterFuture<T: Remote> {
    pub(crate) alloc: ShmemAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemCollectiveReduceScatterFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        reduce_scatter(
            &self.alloc,
            self.index,
            self.len,
            &self.op,
            &mut self.result,
        );
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);
        res
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ShmemCollectiveReduceScatterFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveReduceScatterFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemCollectiveReduceScatterFuture<T>> for CollectiveReduceScatterOpHandle<T> {
    fn from(f: ShmemCollectiveReduceScatterFuture<T>) -> CollectiveReduceScatterOpHandle<T> {
        CollectiveReduceScatterOpHandle {
            future: CollectiveReduceScatterOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote> Future for ShmemCollectiveReduceScatterFuture<T> {
    type Output = Vec<T>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemCollectiveReduceScatterIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: ShmemAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemCollectiveReduceScatterIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        reduce_scatter(
            &self.alloc,
            self.index,
            self.len,
            &self.op,
            crate::lamellae::collective::reduce_scatter_dst(
                self.result.as_mut_slice(),
                self.len,
                self.alloc.num_pes(),
            ),
        );
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemCollectiveReduceScatterIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemCollectiveReduceScatterIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemCollectiveReduceScatterIntoBufferFuture<T, B>>
    for CollectiveReduceScatterIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemCollectiveReduceScatterIntoBufferFuture<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        CollectiveReduceScatterIntoBufferOpHandle {
            future: CollectiveReduceScatterIntoBufferOpFuture::Shmem(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for ShmemCollectiveReduceScatterIntoBufferFuture<T, B>
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

impl CommAllocCollectiveAllReduce for ShmemAlloc {
    fn reduce_all<T: crate::Remote>(
        &self,
        scheduler: &std::sync::Arc<crate::scheduler::Scheduler>,
        counters: Option<std::sync::Arc<[std::sync::Arc<crate::active_messaging::AMCounters>]>>,
        index: usize,
        len: usize,
        op: crate::lamellae::collective::ReduceOp,
    ) -> crate::lamellae::collective::CollectiveAllReduceOpHandle<T> {
        ShmemCollectiveAllReduceFuture {
            alloc: self.clone(),
            op,
            index,
            len,
            result: zeroed_result(len),
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
        }
        .into()
    }

    fn reduce_all_into_buffer<T: crate::Remote, B: crate::AsLamellarBuffer<T>>(
        &self,
        scheduler: &std::sync::Arc<crate::scheduler::Scheduler>,
        counters: Option<std::sync::Arc<[std::sync::Arc<crate::active_messaging::AMCounters>]>>,
        index: usize,
        len: usize,
        op: crate::lamellae::collective::ReduceOp,
        dst: crate::LamellarBuffer<T, B>,
    ) -> crate::lamellae::collective::CollectiveAllReduceIntoBufferOpHandle<T, B> {
        ShmemCollectiveAllReduceIntoBufferFuture {
            alloc: self.clone(),
            op,
            index,
            len,
            result: dst,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
        }
        .into()
    }

    fn reduce_all_in_place<T: crate::Remote, B: crate::AsLamellarBuffer<T>>(
        &self, // TODO: This should probably take a multiple reference to self.
        scheduler: &std::sync::Arc<crate::scheduler::Scheduler>,
        counters: Option<std::sync::Arc<[std::sync::Arc<crate::active_messaging::AMCounters>]>>,
        src_and_dst: crate::LamellarBuffer<T, B>,
        op: crate::lamellae::collective::ReduceOp,
    ) -> crate::lamellae::collective::CollectiveAllReduceInPlaceOpHandle<T, B> {
        ShmemCollectiveAllReduceInPlaceFuture {
            alloc: self.clone(),
            op,
            result: src_and_dst,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
            phantom: std::marker::PhantomData,
        }
        .into()
    }
}

impl CommAllocCollectiveReduce for ShmemAlloc {
    fn reduce<T: crate::Remote>(
        &self,
        scheduler: &std::sync::Arc<crate::scheduler::Scheduler>,
        counters: Option<std::sync::Arc<[std::sync::Arc<crate::active_messaging::AMCounters>]>>,
        op: crate::lamellae::collective::ReduceOp,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> crate::lamellae::collective::CollectiveReduceOpHandle<T> {
        let target = if root_pe != self.my_alloc_pe {
            RootOrBuffer::NotRoot(root_pe)
        } else {
            RootOrBuffer::Root(zeroed_result(len))
        };
        ShmemCollectiveReduceFuture {
            alloc: self.clone(),
            index,
            len,
            op,
            target,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
        }
        .into()
    }

    fn reduce_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
        root_or_buffer: crate::lamellae::collective::RootOrLamellarBuffer<T, B>,
    ) -> crate::lamellae::collective::CollectiveReduceIntoBufferOpHandle<T, B> {
        ShmemCollectiveReduceIntoBufferFuture {
            alloc: self.clone(),
            index,
            len,
            op,
            target: root_or_buffer,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
        }
        .into()
    }
}

impl CommAllocCollectiveBroadcast for ShmemAlloc {
    fn broadcast<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src_or_pe: BroadcastInput,
        len: usize,
    ) -> CollectiveBroadcastOpHandle<T> {
        let target = match src_or_pe {
            BroadcastInput::Root(index) => RootSrcOrBuffer::Root(index),
            BroadcastInput::NotRoot(root) => RootSrcOrBuffer::NotRoot(zeroed_result(len), root),
        };
        ShmemCollectiveBroadcastFuture {
            alloc: self.clone(),
            target,
            len,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
        }
        .into()
    }

    fn broadcast_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        root_or_buffer: RootSrcOrLamellarBuffer<T, B>,
        len: usize,
    ) -> CollectiveBroadcastIntoBufferOpHandle<T, B> {
        ShmemCollectiveBroadcastIntoBufferFuture {
            alloc: self.clone(),
            target: root_or_buffer.into(),
            len,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveGather for ShmemAlloc {
    fn gather<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveGatherOpHandle<T> {
        let target = if root_pe != self.my_alloc_pe {
            RootOrBuffer::NotRoot(root_pe)
        } else {
            RootOrBuffer::Root(zeroed_result(len * self.num_pes()))
        };
        ShmemCollectiveGatherFuture {
            alloc: self.clone(),
            index,
            len,
            target,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn gather_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        root_or_buffer: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveGatherIntoBufferOpHandle<T, B> {
        ShmemCollectiveGatherIntoBufferFuture {
            alloc: self.clone(),
            index,
            len,
            target: root_or_buffer,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveAllGather for ShmemAlloc {
    fn gather_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
    ) -> CollectiveAllGatherOpHandle<T> {
        ShmemCollectiveAllGatherFuture {
            alloc: self.clone(),
            index,
            len,
            result: zeroed_result(len * self.num_pes()),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn gather_all_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllGatherIntoBufferOpHandle<T, B> {
        ShmemCollectiveAllGatherIntoBufferFuture {
            alloc: self.clone(),
            index,
            len,
            result: dst,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveAllToAll for ShmemAlloc {
    fn alltoall<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
    ) -> CollectiveAllToAllOpHandle<T> {
        ShmemCollectiveAllToAllFuture {
            alloc: self.clone(),
            index,
            len,
            result: zeroed_result(len * self.num_pes()),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn alltoall_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllToAllIntoBufferOpHandle<T, B> {
        ShmemCollectiveAllToAllIntoBufferFuture {
            alloc: self.clone(),
            index,
            len,
            result: dst,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveScatter for ShmemAlloc {
    fn scatter<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterOpHandle<T> {
        ShmemCollectiveScatterFuture {
            alloc: self.clone(),
            len,
            src_or_root_pe: src_or_root_pe.into(),
            result: zeroed_result(len),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn scatter_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        result: LamellarBuffer<T, B>,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterIntoBufferOpHandle<T, B> {
        ShmemCollectiveScatterIntoBufferFuture {
            alloc: self.clone(),
            len,
            result,
            src_or_root_pe: src_or_root_pe.into(),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveReduceScatter for ShmemAlloc {
    fn reduce_scatter<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        ShmemCollectiveReduceScatterFuture {
            alloc: self.clone(),
            op,
            index,
            len,
            result: zeroed_result(len / self.num_pes()),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn reduce_scatter_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
        dst: LamellarBuffer<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        ShmemCollectiveReduceScatterIntoBufferFuture {
            alloc: self.clone(),
            op,
            index,
            len,
            result: dst,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}
