use std::future::Future;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::task::Poll;

use crate::Distribution;
use crate::array::private::ArrayExecAm;
use crate::memregion::{CollTicket, coll_gate::desc};
use crate::scheduler::Scheduler;
use crate::utils::yield_now;
use crate::{
    ActiveMessaging, AsLamellarBuffer, Dist, ElementArithmeticOps, ElementBitWiseOps,
    ElementComparePartialEqOps, GenericAtomicArray, GlobalLockArray, LamellarArray, LamellarBuffer,
    LamellarEnv, NativeAtomicArray, ReadOnlyOps,
    array::NetworkAtomicArray,
    lamellae::{
        CommAlloc, CommAllocRdma, Remote,
        collective::{ReduceOp, RootOrLamellarBuffer, RootSrcOrLamellarBuffer},
    },
};
use futures_util::StreamExt;
use tracing::debug;

/// Panics unless an into-buffer reduce's result buffer holds exactly the `len` reduced elements (BE-COLL5).
///
/// Every into-buffer all-reduce / reduce checks this before it starts, on every backend and on both the native and the
/// put/get (Manual) path: `RegionCollective` (shared memory regions, and `UnsafeArray`, which the other arrays use for
/// their native path) and the Manual algorithms below (used directly by the atomic and lock arrays). The backends used
/// to differ on a length mismatch: some panicked part-way, some wrote the common prefix.
pub(crate) fn assert_reduce_buffer_len(what: &str, len: usize, buffer_len: usize) {
    assert!(
        buffer_len == len,
        "{what} into buffer: the buffer holds {buffer_len} elements but the reduction is over {len} elements; \
         the buffer length must equal `len`"
    );
}

// Where a put/get algorithm below writes its result: a vector it builds (the forms that return the result) or the
// caller's buffer (the `_in_buffer` forms; non-root PEs pass an empty one). The owned vector starts empty and only grows
// by appending values read from the source, so it never holds a placeholder element. There is no scratch `T` made up
// from zero bytes: `Remote` is a safe blanket trait (`Copy + Send + Sync + 'static`), so all-zero bytes need not be a
// value of `T` (a `Dist` type holding a `NonZeroU32`, for example), BE-COLL1.
pub(crate) enum CollOut<'a, T> {
    Owned(&'a mut Vec<T>),
    Buffer(&'a mut [T]),
}

impl<T: Copy> CollOut<'_, T> {
    // Writes `src` at element `offset`. The owned form appends, so the chunks must come in order and complete; the
    // assertion catches a chunk that was skipped or came back short.
    fn write(&mut self, offset: usize, src: &[T]) {
        match self {
            CollOut::Owned(v) => {
                assert_eq!(v.len(), offset, "collective result written out of order");
                v.extend_from_slice(src);
            }
            CollOut::Buffer(b) => b[offset..offset + src.len()].copy_from_slice(src),
        }
    }

    // Writes the reduced window: all of it for the owned form, as much as fits for a buffer (a buffer of another
    // length gets the common prefix, as before).
    fn write_reduced(&mut self, src: &[T]) {
        match self {
            CollOut::Owned(v) => {
                assert!(v.is_empty(), "collective result written twice");
                v.extend_from_slice(src);
            }
            CollOut::Buffer(b) => b.iter_mut().zip(src).for_each(|(dst, val)| *dst = *val),
        }
    }
}

// A copy of the local window `index..index + count`, checked to be complete (the algorithms rely on that: it is what
// they restore or return).
fn local_copy<A: ManualCollectiveSource<T>, T: Remote>(
    array: &A,
    index: usize,
    count: usize,
) -> Vec<T> {
    let data = array.read_local_data(index, count);
    assert_eq!(
        data.len(),
        count,
        "local window {index}..{index}+{count} is incomplete"
    );
    data
}

// H-14 mismatch detection for one run of a put/get algorithm on this PE (see `memregion::coll_gate`). Slot 1 of this
// PE's sync allocation holds the descriptor the collective's wrapper published (`CollTicket::start`); the allocation's
// last word is this PE's receive slot. Right after the algorithm's first barrier every PE puts its descriptor into its
// ring successor's receive slot; before its last barrier it takes (swaps out) its own receive slot, waiting for the put if
// it has not arrived yet, and compares it with its own descriptor: if any two PEs run different collectives, some pair
// of ring neighbours differs. The PE that sees the difference writes a poison word to slot 1 on every PE and panics;
// the others panic when they see the poison in their wait loops and barriers (`tick`, `barrier`).
//
// Reuse: the predecessor's next push comes from its next collective, which it starts only after this collective's last
// barrier, which needs this PE to have arrived there, after its check; so a receive slot holds at most one descriptor.
// Visibility: no barrier is relied on to make the put visible (the barriers flush only their own allocation); the
// receiver waits for the value itself. If nothing arrives within the deadlock-warning timeout, it reads the
// predecessor's slot 1 once, so a predecessor that is not in a put/get collective at all is still reported.
// On a correct program the cost is one small put and a local swap, and a local load per wait-loop iteration.
struct CollCheck<'a> {
    sync_alloc: &'a CommAlloc,
    scheduler: &'a Arc<Scheduler>,
    slot: &'a AtomicUsize,
    recv: &'a AtomicUsize,
    mine: usize,
    my_world_pe: usize,
    // the predecessor's world PE, until its descriptor has been compared
    pred: Option<usize>,
    // the successor's world PE and the receive slot's index, until this PE's descriptor has been pushed
    push: Option<(usize, usize)>,
}

impl<'a> CollCheck<'a> {
    // Before the algorithm's first barrier; `sync_slice` is this PE's view of `sync_alloc`.
    fn new<A: ManualCollectiveSource<T>, T: Remote>(
        array: &A,
        scheduler: &'a Arc<Scheduler>,
        sync_alloc: &'a CommAlloc,
        sync_slice: &'a [AtomicUsize],
    ) -> Self {
        let num_pes = array.num_pes();
        let my_pe = array.my_pe();
        let recv_slot = sync_slice.len() - 1;
        let (pred, push) = if num_pes >= 2 {
            (
                Some(array.world_pe((my_pe + num_pes - 1) % num_pes)),
                Some((array.world_pe((my_pe + 1) % num_pes), recv_slot)),
            )
        } else {
            (None, None)
        };
        let check = CollCheck {
            sync_alloc,
            scheduler,
            slot: &sync_slice[1],
            recv: &sync_slice[recv_slot],
            mine: sync_slice[1].load(Ordering::SeqCst),
            my_world_pe: array.world_pe(my_pe),
            pred,
            push,
        };
        check.poll_poison();
        check
    }

    // Right after the algorithm's first barrier, not before it: a region's first collective may otherwise reach a
    // successor that is still zeroing its fresh sync allocation, which would wipe the descriptor.
    fn push(&mut self) {
        let Some((succ, recv_slot)) = self.push.take() else {
            return;
        };
        // SAFETY: the last word (a `usize`) of PE `succ`'s sync allocation, `team size + 3` `AtomicUsize`s per PE
        // allocated with their alignment for this region's team, so in range and aligned; `world_pe` maps the team rank
        // to a PE of that allocation. Only this PE (`succ`'s ring predecessor) writes it, once per collective, and
        // `succ` swaps it out atomically before its last barrier, which this PE's next push cannot precede; the value
        // is sent by value.
        unsafe { self.sync_alloc.put_unmanaged(self.mine, succ, recv_slot) };
    }

    // Takes the predecessor's descriptor if it has arrived; on a mismatch returns the predecessor and its descriptor.
    fn poll_check(&mut self) -> Option<(usize, usize)> {
        let pred = self.pred?;
        let theirs = self.recv.swap(desc::IDLE, Ordering::SeqCst);
        if theirs == desc::IDLE {
            return None;
        }
        self.pred = None;
        (theirs != self.mine).then_some((pred, theirs))
    }

    // Completes the predecessor check, if still open. On a mismatch, poisons the region on every PE and panics.
    async fn verified(&mut self) {
        let mut since = std::time::Instant::now();
        while let Some(pred) = self.pred {
            if let Some((pe, theirs)) = self.poll_check() {
                self.mismatch(pe, theirs).await;
            }
            if self.pred.is_none() {
                return;
            }
            self.poll_poison();
            if since.elapsed().as_secs_f64() > crate::config().deadlock_warning_timeout {
                // nothing pushed: is the predecessor in this collective at all?
                // SAFETY: slot 1 (a `usize`) of PE `pred`'s sync allocation, `team size + 3` `AtomicUsize`s per PE,
                // `usize`-aligned, so in range and aligned; `pred` is a PE of the allocation. Peers write it only with
                // whole-word atomic operations; the get returns the value by value.
                let theirs =
                    unsafe { self.sync_alloc.get::<usize>(self.scheduler, None, pred, 1) }.await;
                if theirs != self.mine {
                    self.mismatch(pred, theirs).await;
                }
                since = std::time::Instant::now();
            }
            yield_now().await;
        }
    }

    async fn mismatch(&self, pred: usize, theirs: usize) -> ! {
        if desc::is_poison(theirs) {
            self.fail(theirs);
        }
        let word = desc::poison(self.mine, desc::Reason::Mismatch, self.my_world_pe);
        // SAFETY: slot 1 (a `usize`) of every PE's sync allocation (`team size + 3` `AtomicUsize`s per PE,
        // `usize`-aligned), so in range and aligned; peers access it only with atomic operations, and the value is
        // sent by value. Awaited, so the peers have the poison before this PE panics.
        unsafe { self.sync_alloc.put_all(self.scheduler, None, word, 1) }.await;
        panic!(
            "[LAMELLAR ERROR] collective mismatch on an array or memory region: PE {} is running {} but PE {pred} is \
             running {} (H-14). Every PE must issue the same collectives on an array or memory region in the same \
             order, and poll each collective handle to completion on every PE or drop it unpolled on every PE.",
            self.my_world_pe,
            desc::explain(self.mine),
            desc::explain(theirs)
        );
    }

    fn fail(&self, poison: usize) -> ! {
        panic!(
            "[LAMELLAR ERROR] collective {} on PE {} aborted: {} (H-14); see that PE's message.",
            desc::explain(self.mine),
            self.my_world_pe,
            desc::explain(poison)
        );
    }

    // Panics if a peer has poisoned the region.
    fn poll_poison(&self) {
        let word = self.slot.load(Ordering::Relaxed);
        if desc::is_poison(word) {
            self.fail(word);
        }
    }

    // One iteration of an algorithm's wait loop: advances the predecessor check and fails if a peer poisoned the region.
    async fn tick(&mut self) {
        if let Some((pred, theirs)) = self.poll_check() {
            self.mismatch(pred, theirs).await;
        }
        self.poll_poison();
    }

    // One of the algorithm's barriers before its last, advancing the predecessor check meanwhile and failing if a peer
    // poisons the region.
    async fn barrier<A: ManualCollectiveSource<T>, T: Remote>(&mut self, array: &A) {
        let barrier = array.async_barrier();
        let mut barrier = std::pin::pin!(barrier);
        let found = std::future::poll_fn(|cx| {
            if let Some(found) = self.poll_check() {
                return Poll::Ready(Some(found));
            }
            self.poll_poison();
            barrier.as_mut().poll(cx).map(|()| None)
        })
        .await;
        if let Some((pred, theirs)) = found {
            self.mismatch(pred, theirs).await;
        }
        self.push();
    }

    // The algorithm's last barrier: the predecessor check completes first, since past this barrier the predecessor may
    // push its next collective's descriptor.
    async fn last_barrier<A: ManualCollectiveSource<T>, T: Remote>(&mut self, array: &A) {
        self.verified().await;
        self.barrier(array).await;
    }
}

pub(crate) trait AtomicArrayOpsForCollectiveOps<T: Dist>:
    LamellarArray<T> + ActiveMessaging + ReadOnlyOps<T> + ArrayExecAm<T>
{
    fn read_local_data(&self, index: usize, count: usize) -> Vec<T>;
    fn store_to_local_data(&self, index: usize, count: usize, data: &[T]);
    fn get_global_indices(
        &self,
        pe: usize,
        num_pes: usize,
        start: usize,
        count: usize,
    ) -> Vec<usize>;
    async fn batch_load(&self, pe: usize, num_pes: usize, start: usize, count: usize) -> Vec<T>;
}

pub(crate) trait AtomicArrayOpsForCollectiveOpsUpdate<T: ElementArithmeticOps>:
    AtomicArrayOpsForCollectiveOps<T>
{
    fn update_local_data(&self, index: usize, count: usize, data: &[T], op: ReduceOp);
}
pub(crate) trait AtomicArrayOpsForCollectiveOpsUpdateBitwise<T: ElementBitWiseOps>:
    AtomicArrayOpsForCollectiveOps<T>
{
    fn update_local_data_bitwise(&self, index: usize, count: usize, data: &[T], op: ReduceOp);
}
pub(crate) trait AtomicArrayOpsForCollectiveOpsUpdateComparison<T: ElementComparePartialEqOps>:
    AtomicArrayOpsForCollectiveOps<T>
{
    fn update_local_data_comparison(&self, index: usize, count: usize, data: &[T], op: ReduceOp);
}

// What the put/get "Manual" collective algorithms below need from the object they run on: the position in the
// team, a barrier, a remote read, and access to the local window. They are written against these traits and not
// against arrays, so memory regions (which are `Remote` only, with no global indexing) can use them too. Arrays
// get the traits through the blanket impls below, from the `AtomicArrayOpsForCollectiveOps*` traits above.
pub(crate) trait ManualCollectiveSource<T: Remote>: Clone {
    fn my_pe(&self) -> usize;
    fn num_pes(&self) -> usize;
    // The algorithms talk about PEs by their rank in the team, but the allocation-level calls they make (the puts and
    // gets on the sync allocation) address world PEs; this is the translation.
    fn world_pe(&self, team_pe: usize) -> usize;
    async fn async_barrier(&self);
    fn read_local_data(&self, index: usize, count: usize) -> Vec<T>;
    fn store_to_local_data(&self, index: usize, count: usize, data: &[T]);
    async fn batch_load(&self, pe: usize, num_pes: usize, start: usize, count: usize) -> Vec<T>;
}

// Folds `data` into the local window with a sum/product, bitwise, or min/max reduction respectively.
pub(crate) trait ManualCollectiveUpdate<T: Remote>: ManualCollectiveSource<T> {
    fn update_local_data(&self, index: usize, count: usize, data: &[T], op: ReduceOp);
}
pub(crate) trait ManualCollectiveUpdateBitwise<T: Remote>:
    ManualCollectiveSource<T>
{
    fn update_local_data_bitwise(&self, index: usize, count: usize, data: &[T], op: ReduceOp);
}
pub(crate) trait ManualCollectiveUpdateComparison<T: Remote>:
    ManualCollectiveSource<T>
{
    fn update_local_data_comparison(&self, index: usize, count: usize, data: &[T], op: ReduceOp);
}

impl<T: Dist, A: AtomicArrayOpsForCollectiveOps<T> + Clone> ManualCollectiveSource<T> for A {
    fn my_pe(&self) -> usize {
        LamellarEnv::my_pe(self)
    }
    fn num_pes(&self) -> usize {
        LamellarEnv::num_pes(self)
    }
    fn world_pe(&self, team_pe: usize) -> usize {
        <A as ArrayExecAm<T>>::team_rt(self)
            .arch
            .world_pe(team_pe)
            .expect("the PE is in the array's team")
    }
    async fn async_barrier(&self) {
        ActiveMessaging::async_barrier(self).await
    }
    fn read_local_data(&self, index: usize, count: usize) -> Vec<T> {
        AtomicArrayOpsForCollectiveOps::read_local_data(self, index, count)
    }
    fn store_to_local_data(&self, index: usize, count: usize, data: &[T]) {
        AtomicArrayOpsForCollectiveOps::store_to_local_data(self, index, count, data)
    }
    async fn batch_load(&self, pe: usize, num_pes: usize, start: usize, count: usize) -> Vec<T> {
        AtomicArrayOpsForCollectiveOps::batch_load(self, pe, num_pes, start, count).await
    }
}

impl<T: ElementArithmeticOps, A: AtomicArrayOpsForCollectiveOpsUpdate<T> + Clone>
    ManualCollectiveUpdate<T> for A
{
    fn update_local_data(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        AtomicArrayOpsForCollectiveOpsUpdate::update_local_data(self, index, count, data, op)
    }
}
impl<T: ElementBitWiseOps, A: AtomicArrayOpsForCollectiveOpsUpdateBitwise<T> + Clone>
    ManualCollectiveUpdateBitwise<T> for A
{
    fn update_local_data_bitwise(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        AtomicArrayOpsForCollectiveOpsUpdateBitwise::update_local_data_bitwise(
            self, index, count, data, op,
        )
    }
}
impl<T: ElementComparePartialEqOps, A: AtomicArrayOpsForCollectiveOpsUpdateComparison<T> + Clone>
    ManualCollectiveUpdateComparison<T> for A
{
    fn update_local_data_comparison(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        AtomicArrayOpsForCollectiveOpsUpdateComparison::update_local_data_comparison(
            self, index, count, data, op,
        )
    }
}

// The local window `index..index + count` of a GlobalLockArray, as a raw slice built from the base pointer, so the
// references made from it cover exactly the elements the collective touches and never the rest of the PE's data
// (a whole-slice `&mut` would also claim elements other tasks and remote gets may be reading).
//
// Turning it into a reference relies on the GlobalLockArray collective contract: they are called through
// `GlobalLockCollectiveMutLocalData`, the collective write guard, which keeps other local GlobalLockArray accesses out,
// and other PEs read this window only where the algorithm's barriers and flags allow. Open (BACKLOG): the
// handle does not keep the guard alive, so a caller may drop the guard while the collective still runs.
fn global_lock_window<T: Dist>(array: &GlobalLockArray<T>, index: usize, count: usize) -> *mut [T] {
    let len = array.array.num_elems_local();
    assert!(
        index.checked_add(count).is_some_and(|end| end <= len),
        "collective window {index}..{index}+{count} exceeds the {len} local elements"
    );
    // SAFETY: `index + count <= len` (checked above), so the offset stays within this PE's local elements.
    let start = unsafe { array.array.local_as_mut_ptr().add(index) };
    std::ptr::slice_from_raw_parts_mut(start, count)
}

impl<T: Dist> AtomicArrayOpsForCollectiveOps<T> for GlobalLockArray<T> {
    fn read_local_data(&self, index: usize, count: usize) -> Vec<T> {
        // SAFETY: see `global_lock_window`; this only reads the window.
        unsafe { &*global_lock_window(self, index, count) }.to_vec()
    }

    fn store_to_local_data(&self, index: usize, count: usize, data: &[T]) {
        // SAFETY: see `global_lock_window`.
        unsafe { &mut *global_lock_window(self, index, count) }
            .iter_mut()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                *elem = *val;
            });
    }

    fn get_global_indices(
        &self,
        pe: usize,
        num_pes: usize,
        start: usize,
        count: usize,
    ) -> Vec<usize> {
        let first_global_index = self.array.first_global_index_for_pe(pe).unwrap();
        match self.array.inner.distribution {
            Distribution::Block => ((start + first_global_index)
                ..(start + first_global_index + count))
                .collect::<Vec<_>>(),
            Distribution::Cyclic => (0..count)
                .map(|i| first_global_index + (i + start) * num_pes)
                .collect::<Vec<_>>(),
        }
    }

    async fn batch_load(&self, pe: usize, _num_pes: usize, start: usize, count: usize) -> Vec<T> {
        // `start` is an index into PE `pe`'s window of this (sub-)array; the sealed get takes an offset into that PE's
        // whole allocation, so add where the window begins on `pe` (non-zero for a sub-array that starts part-way in).
        // SAFETY: as for `global_lock_window`: every PE runs this collective under the collective write guard, so no
        // GlobalLockArray access writes `pe`'s window during the get, and the algorithm's barriers and flags order the
        // get after `pe`'s data is in place. `pe` is a team PE from the algorithm; the backend checks the range against
        // `pe`'s allocation. NOT fully justified while the guard's own `DerefMut` stays usable (BE-GLC1).
        unsafe {
            <crate::UnsafeArray<T> as crate::array::rdma::private::LamellarRdmaGet<T>>::get_buffer_pe(&self.array, pe, start + self.array.inner.local_start_index_for_pe(pe), count, crate::array::rdma::private::Sealed).await
        }
    }
}

impl<T: ElementArithmeticOps> AtomicArrayOpsForCollectiveOpsUpdate<T> for GlobalLockArray<T> {
    fn update_local_data(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        // SAFETY: see `global_lock_window`.
        unsafe { &mut *global_lock_window(self, index, count) }
            .iter_mut()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                match op {
                    ReduceOp::Sum => *elem += *val,
                    ReduceOp::Prod => *elem *= *val,
                    _ => panic!("Unsupported operation for non-bitwise update"),
                };
            });
    }
}

impl<T: ElementBitWiseOps> AtomicArrayOpsForCollectiveOpsUpdateBitwise<T> for GlobalLockArray<T> {
    fn update_local_data_bitwise(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        // SAFETY: see `global_lock_window`.
        unsafe { &mut *global_lock_window(self, index, count) }
            .iter_mut()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                match op {
                    ReduceOp::BitOr => *elem |= *val,
                    ReduceOp::BitXor => *elem ^= *val,
                    ReduceOp::BitAnd => *elem &= *val,
                    _ => panic!("Unsupported operation for bitwise update"),
                };
            });
    }
}

impl<T: ElementComparePartialEqOps> AtomicArrayOpsForCollectiveOpsUpdateComparison<T>
    for GlobalLockArray<T>
{
    fn update_local_data_comparison(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        // SAFETY: see `global_lock_window`.
        unsafe { &mut *global_lock_window(self, index, count) }
            .iter_mut()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                match op {
                    ReduceOp::Max => {
                        if *val > *elem {
                            *elem = *val
                        }
                    }
                    ReduceOp::Min => {
                        if *val < *elem {
                            *elem = *val
                        }
                    }
                    _ => panic!("Unsupported operation for comparison update"),
                };
            });
    }
}

impl<T: Dist> AtomicArrayOpsForCollectiveOps<T> for NetworkAtomicArray<T> {
    fn read_local_data(&self, index: usize, count: usize) -> Vec<T> {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .map(|elem| elem.load())
            .collect()
    }

    fn store_to_local_data(&self, index: usize, count: usize, data: &[T]) {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                elem.store(*val);
            });
    }

    fn get_global_indices(
        &self,
        pe: usize,
        num_pes: usize,
        start: usize,
        count: usize,
    ) -> Vec<usize> {
        let first_global_index = self.array.first_global_index_for_pe(pe).unwrap();
        match self.array.inner.distribution {
            Distribution::Block => ((start + first_global_index)
                ..(start + first_global_index + count))
                .collect::<Vec<_>>(),
            Distribution::Cyclic => (0..count)
                .map(|i| first_global_index + (i + start) * num_pes)
                .collect::<Vec<_>>(),
        }
    }

    async fn batch_load(&self, pe: usize, num_pes: usize, start: usize, count: usize) -> Vec<T> {
        let indices = self.get_global_indices(pe, num_pes, start, count);
        ReadOnlyOps::batch_load(self, indices).await
    }
}

impl<T: ElementArithmeticOps> AtomicArrayOpsForCollectiveOpsUpdate<T> for NetworkAtomicArray<T> {
    fn update_local_data(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                match op {
                    ReduceOp::Sum => elem.fetch_add(*val),
                    ReduceOp::Prod => elem.fetch_mul(*val),
                    _ => panic!("Unsupported operation for non-arithmetic update"),
                };
            });
    }
}

impl<T: ElementBitWiseOps> AtomicArrayOpsForCollectiveOpsUpdateBitwise<T>
    for NetworkAtomicArray<T>
{
    fn update_local_data_bitwise(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                match op {
                    ReduceOp::BitOr => elem.fetch_or(*val),
                    ReduceOp::BitXor => elem.fetch_xor(*val),
                    ReduceOp::BitAnd => elem.fetch_and(*val),
                    _ => panic!("Unsupported operation for bitwise update"),
                };
            });
    }
}

impl<T: ElementComparePartialEqOps> AtomicArrayOpsForCollectiveOpsUpdateComparison<T>
    for NetworkAtomicArray<T>
{
    fn update_local_data_comparison(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                match op {
                    ReduceOp::Max => elem.fetch_max(*val),
                    ReduceOp::Min => elem.fetch_min(*val),
                    _ => panic!("Unsupported operation for comparison update"),
                };
            });
    }
}

impl<T: ElementBitWiseOps> AtomicArrayOpsForCollectiveOpsUpdateBitwise<T> for NativeAtomicArray<T> {
    fn update_local_data_bitwise(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                match op {
                    ReduceOp::BitOr => elem.fetch_or(*val),
                    ReduceOp::BitXor => elem.fetch_xor(*val),
                    ReduceOp::BitAnd => elem.fetch_and(*val),
                    _ => panic!("Unsupported operation for bitwise update"),
                };
            });
    }
}

impl<T: ElementComparePartialEqOps> AtomicArrayOpsForCollectiveOpsUpdateComparison<T>
    for NativeAtomicArray<T>
{
    fn update_local_data_comparison(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                match op {
                    ReduceOp::Max => elem.fetch_max(*val),
                    ReduceOp::Min => elem.fetch_min(*val),
                    _ => panic!("Unsupported operation for comparison update"),
                };
            });
    }
}

impl<T: ElementBitWiseOps> AtomicArrayOpsForCollectiveOpsUpdateBitwise<T>
    for GenericAtomicArray<T>
{
    fn update_local_data_bitwise(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                match op {
                    ReduceOp::BitOr => elem.fetch_or(*val),
                    ReduceOp::BitXor => elem.fetch_xor(*val),
                    ReduceOp::BitAnd => elem.fetch_and(*val),
                    _ => panic!("Unsupported operation for bitwise update"),
                };
            });
    }
}

impl<T: ElementComparePartialEqOps> AtomicArrayOpsForCollectiveOpsUpdateComparison<T>
    for GenericAtomicArray<T>
{
    fn update_local_data_comparison(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                match op {
                    ReduceOp::Max => elem.fetch_max(*val),
                    ReduceOp::Min => elem.fetch_min(*val),
                    _ => panic!("Unsupported operation for comparison update"),
                };
            });
    }
}

impl<T: Dist> AtomicArrayOpsForCollectiveOps<T> for NativeAtomicArray<T> {
    fn read_local_data(&self, index: usize, count: usize) -> Vec<T> {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .map(|elem| elem.load())
            .collect()
    }

    fn store_to_local_data(&self, index: usize, count: usize, data: &[T]) {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                elem.store(*val);
            });
    }

    fn get_global_indices(
        &self,
        pe: usize,
        num_pes: usize,
        start: usize,
        count: usize,
    ) -> Vec<usize> {
        let first_global_index = self.array.first_global_index_for_pe(pe).unwrap();
        match self.array.inner.distribution {
            Distribution::Block => ((start + first_global_index)
                ..(start + first_global_index + count))
                .collect::<Vec<_>>(),
            Distribution::Cyclic => (0..count)
                .map(|i| first_global_index + (i + start) * num_pes)
                .collect::<Vec<_>>(),
        }
    }

    async fn batch_load(&self, pe: usize, num_pes: usize, start: usize, count: usize) -> Vec<T> {
        let indices = self.get_global_indices(pe, num_pes, start, count);
        ReadOnlyOps::batch_load(self, indices).await
    }
}

impl<T: Dist + ElementArithmeticOps> AtomicArrayOpsForCollectiveOpsUpdate<T>
    for NativeAtomicArray<T>
{
    fn update_local_data(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                match op {
                    ReduceOp::Sum => elem.fetch_add(*val),
                    ReduceOp::Prod => elem.fetch_mul(*val),
                    _ => panic!("Unsupported operation for non-arithmetic update"),
                };
            });
    }
}

impl<T: Dist> AtomicArrayOpsForCollectiveOps<T> for GenericAtomicArray<T> {
    fn read_local_data(&self, index: usize, count: usize) -> Vec<T> {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .map(|elem| elem.load())
            .collect()
    }

    fn store_to_local_data(&self, index: usize, count: usize, data: &[T]) {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                elem.store(*val);
            });
    }

    fn get_global_indices(
        &self,
        pe: usize,
        num_pes: usize,
        start: usize,
        count: usize,
    ) -> Vec<usize> {
        let first_global_index = self.array.first_global_index_for_pe(pe).unwrap();
        match self.array.inner.distribution {
            Distribution::Block => ((start + first_global_index)
                ..(start + first_global_index + count))
                .collect::<Vec<_>>(),
            Distribution::Cyclic => (0..count)
                .map(|i| first_global_index + (i + start) * num_pes)
                .collect::<Vec<_>>(),
        }
    }

    async fn batch_load(&self, pe: usize, num_pes: usize, start: usize, count: usize) -> Vec<T> {
        let indices = self.get_global_indices(pe, num_pes, start, count);
        ReadOnlyOps::batch_load(self, indices).await
    }
}

impl<T: Dist + ElementArithmeticOps> AtomicArrayOpsForCollectiveOpsUpdate<T>
    for GenericAtomicArray<T>
{
    fn update_local_data(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.local_data()
            .sub_data(index, index + count)
            .iter()
            .zip(data.iter())
            .for_each(|(elem, val)| {
                match op {
                    ReduceOp::Sum => elem.fetch_add(*val),
                    ReduceOp::Prod => elem.fetch_mul(*val),
                    _ => panic!("Unsupported operation for non-arithmetic update"),
                };
            });
    }
}

pub(crate) async fn do_scatter<A: ManualCollectiveSource<T>, T: Remote>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    root: usize,
) -> Vec<T> {
    debug!(target: "collective::ticket", func = "do_scatter", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::SCATTER, local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_scatter", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let res = do_scatter_impl(array, &scheduler, sync_alloc, index, local_length, root).await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_scatter", my_ticket = my_ticket.number(), "released next ticket holder");
    res
}

pub(crate) async fn do_scatter_in_buffer<
    A: ManualCollectiveSource<T>,
    T: Remote,
    B: AsLamellarBuffer<T>,
>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    root: usize,
    mut result: LamellarBuffer<T, B>,
) {
    debug!(target: "collective::ticket", func = "do_scatter_in_buffer", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::SCATTER, local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_scatter_in_buffer", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let res = do_scatter_impl(array, &scheduler, sync_alloc, index, local_length, root).await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_scatter_in_buffer", my_ticket = my_ticket.number(), "released next ticket holder");
    result
        .as_mut_slice()
        .iter_mut()
        .zip(res.iter())
        .for_each(|(dst, src)| {
            *dst = *src;
        });
}

// Ticketing is handled by callers (do_scatter/do_scatter_in_buffer/do_reduce_scatter_impl)
// since do_reduce_scatter_impl composes a reduce phase followed by a call into this
// function as a second phase of the SAME logical call -- it must not draw/wait on a new
// ticket.
pub(crate) async fn do_scatter_impl<A, T>(
    array: A,
    scheduler: &Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    index: usize,
    local_length: usize,
    root: usize,
) -> Vec<T>
where
    A: ManualCollectiveSource<T>,
    T: Remote,
{
    let local = array.my_pe();
    let num_pes = array.num_pes();
    let count = local_length; // number of elements in the array each PE is responsible for
    // (no store over the whole sync array here: slot 1 holds this collective's H-14 descriptor; slot 0 and the flags
    // are set below)
    let comm_slice = sync_alloc.as_comm_slice::<AtomicUsize>();
    // A shared view: peers write these slots by RDMA while this PE stores to and spins on them, so a `&mut` over
    // them would be wrong; atomics need only `&`.
    let sync_slice = comm_slice.as_slice();
    sync_slice[0].store(index, std::sync::atomic::Ordering::SeqCst); // store index in sync array to signal to other PEs that we are ready to start the scatter
    sync_slice
        .iter()
        .skip(2)
        .for_each(|elem| elem.store(0, std::sync::atomic::Ordering::SeqCst)); // initialize sync array to 0
    let mut chk = CollCheck::new(&array, scheduler, &sync_alloc, sync_slice);
    chk.barrier(&array).await; // ensure all PEs have initialized their sync array

    // PE `p` receives the `p`-th chunk of the root's data, whichever PE is the root (as in UCC's scatterv)
    let local_offset = local * count;
    let start = if local == root {
        index + local_offset
    } else {
        // SAFETY: slot 0 (a `usize`) of PE `root`'s sync allocation: `team size + 3` `AtomicUsize`s per PE, allocated
        // with their alignment for this region's team, so it is in range and aligned; `world_pe` maps the team rank to a
        // PE of that allocation. `root` stored its index there before the algorithm's first barrier and does not change
        // it during this call.
        let remote_index: usize =
            unsafe { sync_alloc.blocking_get(scheduler, array.world_pe(root), 0) };
        remote_index + local_offset
    };
    // let indices = array.get_global_indices(root, num_pes, start, count);
    let res = ManualCollectiveSource::batch_load(&array, root, num_pes, start, count).await;
    chk.last_barrier(&array).await; // ensure all PEs have received their data before returning
    res
}

pub(crate) async fn do_gather_in_buffer<
    A: ManualCollectiveSource<T>,
    T: Remote,
    B: AsLamellarBuffer<T>,
>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    target: RootOrLamellarBuffer<T, B>,
) {
    debug!(target: "collective::ticket", func = "do_gather_in_buffer", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::GATHER, local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_gather_in_buffer", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let my_pe = array.my_pe();
    match target {
        RootOrLamellarBuffer::Root(mut buffer) => {
            do_gather_impl(
                array,
                &scheduler,
                sync_alloc,
                index,
                local_length,
                my_pe,
                CollOut::Buffer(buffer.as_mut_slice()),
            )
            .await;
        }
        RootOrLamellarBuffer::NotRoot(root) => {
            do_gather_impl(
                array,
                &scheduler,
                sync_alloc,
                index,
                local_length,
                root,
                CollOut::Buffer(&mut []), // non-root PEs don't receive a result
            )
            .await;
        }
    };
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_gather_in_buffer", my_ticket = my_ticket.number(), "released next ticket holder");
}

pub(crate) async fn do_gather<A: ManualCollectiveSource<T>, T: Remote>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    root: usize,
) -> Option<Vec<T>> {
    debug!(target: "collective::ticket", func = "do_gather", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::GATHER, local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_gather", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let my_pe = array.my_pe();
    let num_pes = array.num_pes();
    let mut res = if my_pe == root {
        Vec::with_capacity(num_pes * local_length) // the result, filled in PE order on the root
    } else {
        Vec::new() // non-root PEs don't need to allocate a result buffer
    };
    do_gather_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        root,
        CollOut::Owned(&mut res),
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_gather", my_ticket = my_ticket.number(), "released next ticket holder");

    if my_pe == root { Some(res) } else { None }
}

pub(crate) async fn do_gather_impl<A, T>(
    array: A,
    scheduler: &Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    index: usize,
    local_length: usize,
    root: usize,
    mut res: CollOut<'_, T>,
) where
    A: ManualCollectiveSource<T>,
    T: Remote,
{
    let local = array.my_pe();
    let num_pes = array.num_pes();
    let count = local_length; // number of elements in the array each PE is responsible for
    let comm_slice = sync_alloc.as_comm_slice::<AtomicUsize>();
    // A shared view: peers write these slots by RDMA while this PE stores to and spins on them, so a `&mut` over
    // them would be wrong; atomics need only `&`.
    let sync_slice = comm_slice.as_slice();
    sync_slice[0].store(index, std::sync::atomic::Ordering::SeqCst); // store index in sync array to signal to other PEs that we are ready to start the gather
    sync_slice
        .iter()
        .skip(2)
        .for_each(|elem| elem.store(0, std::sync::atomic::Ordering::SeqCst)); // initialize sync array to 0
    let mut chk = CollCheck::new(&array, scheduler, &sync_alloc, sync_slice);
    chk.barrier(&array).await; // ensure all PEs have initialized their sync array

    if local == root {
        for i in 0..num_pes {
            // SAFETY: slot 0 (a `usize`) of PE `i`'s sync allocation: `team size + 3` `AtomicUsize`s per PE, allocated
            // with their alignment for this region's team, so it is in range and aligned; `world_pe` maps the team rank
            // to a PE of that allocation. `i` stored its index there before the algorithm's first barrier and does not
            // change it during this call.
            let remote_index: usize =
                unsafe { sync_alloc.blocking_get(scheduler, array.world_pe(i), 0) };
            // let indices = array.get_global_indices(i, num_pes, remote_index, count);
            let tmp =
                ManualCollectiveSource::batch_load(&array, i, num_pes, remote_index, count).await;
            // let tmp = array.batch_load(indices).await;
            res.write(i * count, &tmp); // copy data from neighbor into correct location in res array
        }
    }
    chk.last_barrier(&array).await; // ensure all PEs have received their data before returning
}

pub(crate) async fn do_all_to_all_impl<A, T>(
    array: A,
    scheduler: &Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    index: usize,
    local_length: usize,
    mut res: CollOut<'_, T>,
) where
    A: ManualCollectiveSource<T>,
    T: Remote,
{
    let num_pes = array.num_pes();
    let count = local_length; // number of elements in the array each PE is responsible for
    let comm_slice = sync_alloc.as_comm_slice::<AtomicUsize>();
    // A shared view: peers write these slots by RDMA while this PE stores to and spins on them, so a `&mut` over
    // them would be wrong; atomics need only `&`.
    let sync_slice = comm_slice.as_slice();
    sync_slice[0].store(index, std::sync::atomic::Ordering::SeqCst); // store index in sync array to signal to other PEs that we are ready to start the all-to-all
    sync_slice
        .iter()
        .skip(2)
        .for_each(|elem| elem.store(0, std::sync::atomic::Ordering::SeqCst)); // initialize sync array to 0
    let mut chk = CollCheck::new(&array, scheduler, &sync_alloc, sync_slice);
    chk.barrier(&array).await; // ensure all PEs have initialized their sync array

    for i in 0..num_pes {
        // SAFETY: slot 0 (a `usize`) of PE `i`'s sync allocation: `team size + 3` `AtomicUsize`s per PE, allocated with
        // their alignment for this region's team, so it is in range and aligned; `world_pe` maps the team rank to a PE
        // of that allocation. `i` stored its index there before the algorithm's first barrier and does not change it
        // during this call.
        let remote_index: usize =
            unsafe { sync_alloc.blocking_get(scheduler, array.world_pe(i), 0) };
        // let indices = array.get_global_indices(i, num_pes, remote_index, count);
        let tmp = ManualCollectiveSource::batch_load(&array, i, num_pes, remote_index, count).await;

        // let tmp = array.batch_load(indices).await;
        res.write(i * count, &tmp); // copy data from neighbor into correct location in res array
    }
    chk.last_barrier(&array).await; // ensure all PEs have received their data before returning
}

pub(crate) async fn do_all_to_all<A: ManualCollectiveSource<T>, T: Remote>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
) -> Vec<T> {
    debug!(target: "collective::ticket", func = "do_all_to_all", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::ALL_TO_ALL, local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_all_to_all", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let num_pes = array.num_pes();
    let mut res = Vec::with_capacity(num_pes * local_length); // the result, filled in PE order
    do_all_to_all_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        CollOut::Owned(&mut res),
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_all_to_all", my_ticket = my_ticket.number(), "released next ticket holder");
    res
}

pub(crate) async fn do_all_to_all_in_buffer<
    A: ManualCollectiveSource<T>,
    T: Remote,
    B: AsLamellarBuffer<T>,
>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    mut result: LamellarBuffer<T, B>,
) {
    debug!(target: "collective::ticket", func = "do_all_to_all_in_buffer", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::ALL_TO_ALL, local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_all_to_all_in_buffer", my_ticket = my_ticket.number(), "ticket served, proceeding");
    do_all_to_all_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        CollOut::Buffer(result.as_mut_slice()),
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_all_to_all_in_buffer", my_ticket = my_ticket.number(), "released next ticket holder");
}

pub(crate) async fn do_broadcast_impl<A, T>(
    array: A,
    scheduler: &Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    index: usize,
    local_length: usize,
    root: usize,
) -> Option<Vec<T>>
where
    A: ManualCollectiveSource<T>,
    T: Remote,
{
    let local = array.my_pe();
    let count = local_length; // number of elements in the array each PE is responsible for
    let comm_slice = sync_alloc.as_comm_slice::<AtomicUsize>();
    // A shared view: peers write these slots by RDMA while this PE stores to and spins on them, so a `&mut` over
    // them would be wrong; atomics need only `&`.
    let sync_slice = comm_slice.as_slice();
    sync_slice[0].store(index, std::sync::atomic::Ordering::SeqCst); // store index in sync array to signal to other PEs that we are ready to start the broadcast
    sync_slice
        .iter()
        .skip(2)
        .for_each(|elem| elem.store(0, std::sync::atomic::Ordering::SeqCst)); // initialize sync array to 0
    let mut chk = CollCheck::new(&array, scheduler, &sync_alloc, sync_slice);
    chk.barrier(&array).await; // ensure all PEs have initialized their sync array

    let res = if local != root {
        // SAFETY: slot 0 (a `usize`) of PE `root`'s sync allocation: `team size + 3` `AtomicUsize`s per PE, allocated
        // with their alignment for this region's team, so it is in range and aligned; `world_pe` maps the team rank to a
        // PE of that allocation. `root` stored its index there before the algorithm's first barrier and does not change
        // it during this call.
        let remote_index: usize =
            unsafe { sync_alloc.blocking_get(scheduler, array.world_pe(root), 0) };
        // let indices = array.get_global_indices(root, array.num_pes(), remote_index, count);
        Some(
            ManualCollectiveSource::batch_load(&array, root, array.num_pes(), remote_index, count)
                .await,
        )
    } else {
        None
    };
    chk.last_barrier(&array).await; // ensure all PEs (including root) run the same number of barrier rounds and root's data isn't overwritten before all reads complete
    res
}

pub(crate) async fn do_broadcast<A: ManualCollectiveSource<T>, T: Remote>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    root: usize,
) -> Option<Vec<T>> {
    debug!(target: "collective::ticket", func = "do_broadcast", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::BROADCAST, local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_broadcast", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let res = do_broadcast_impl(array, &scheduler, sync_alloc, index, local_length, root).await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_broadcast", my_ticket = my_ticket.number(), "released next ticket holder");
    res
}

pub(crate) async fn do_broadcast_in_buffer<
    A: ManualCollectiveSource<T>,
    T: Remote,
    B: AsLamellarBuffer<T>,
>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    local_length: usize,
    target: RootSrcOrLamellarBuffer<T, B>,
) {
    debug!(target: "collective::ticket", func = "do_broadcast_in_buffer", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::BROADCAST, local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_broadcast_in_buffer", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let my_pe = array.my_pe();
    match target {
        RootSrcOrLamellarBuffer::Root(index) => {
            do_broadcast_impl(array, &scheduler, sync_alloc, index, local_length, my_pe).await;
        }
        RootSrcOrLamellarBuffer::NotRoot(mut result, root) => {
            let res = do_broadcast_impl(array, &scheduler, sync_alloc, 0, local_length, root).await;

            if let Some(data) = res {
                result
                    .as_mut_slice()
                    .iter_mut()
                    .zip(data.iter())
                    .for_each(|(dst, src)| {
                        *dst = *src;
                    });
            }
        }
    };
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_broadcast_in_buffer", my_ticket = my_ticket.number(), "released next ticket holder");
}

pub(crate) async fn do_all_gather<A, T>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
) -> Vec<T>
where
    A: ManualCollectiveSource<T>,
    T: Remote,
{
    debug!(target: "collective::ticket", func = "do_all_gather", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::ALL_GATHER, local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_all_gather", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let mut result = Vec::with_capacity(array.num_pes() * local_length); // the result, filled in PE order
    do_all_gather_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        CollOut::Owned(&mut result),
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_all_gather", my_ticket = my_ticket.number(), "released next ticket holder");
    result
}

pub(crate) async fn do_all_gather_in_buffer<A, T, B: AsLamellarBuffer<T>>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    mut result: LamellarBuffer<T, B>,
) where
    A: ManualCollectiveSource<T>,
    T: Remote,
{
    debug!(target: "collective::ticket", func = "do_all_gather_in_buffer", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::ALL_GATHER, local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_all_gather_in_buffer", my_ticket = my_ticket.number(), "ticket served, proceeding");
    do_all_gather_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        CollOut::Buffer(result.as_mut_slice()),
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_all_gather_in_buffer", my_ticket = my_ticket.number(), "released next ticket holder");
}

pub(crate) async fn do_all_gather_impl<A, T>(
    array: A,
    scheduler: &Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    index: usize,
    local_length: usize,
    mut res: CollOut<'_, T>,
) where
    A: ManualCollectiveSource<T>,
    T: Remote,
{
    let num_pes = array.num_pes();
    let count = local_length; // number of elements in the array each PE is responsible for

    // (no store over the whole sync array here: slot 1 holds this collective's H-14 descriptor; slot 0 and the flags
    // are set below)
    let comm_slice = sync_alloc.as_comm_slice::<AtomicUsize>();
    // A shared view: peers write these slots by RDMA while this PE stores to and spins on them, so a `&mut` over
    // them would be wrong; atomics need only `&`.
    let sync_slice = comm_slice.as_slice();
    sync_slice[0].store(index, std::sync::atomic::Ordering::SeqCst); // store index in sync array to signal to other PEs that we are ready to start the gather
    sync_slice
        .iter()
        .skip(2)
        .for_each(|elem| elem.store(0, std::sync::atomic::Ordering::SeqCst)); // initialize sync array to 0
    let mut chk = CollCheck::new(&array, scheduler, &sync_alloc, sync_slice);
    // Every PE has stored its index (slot 0) before this barrier and leaves its data untouched until the last one, so
    // one barrier is enough before the loads (LF-COLL2: a second one used to follow here, with nothing between them).
    chk.barrier(&array).await;

    // LF-COLL2: the loads of all PEs are in flight together, at most `ALL_GATHER_WINDOW` at a time, instead of one PE
    // after another (a blocking index read and a data load per PE, each a full round trip). `buffered` yields them in
    // PE order, so the result is written exactly as before.
    let sync_alloc_ref = &sync_alloc;
    let array_ref = &array;
    let mut loads = futures_util::stream::iter((0..num_pes).map(|i| async move {
        // SAFETY: slot 0 (a `usize`) of PE `i`'s sync allocation: `team size + 3` `AtomicUsize`s per PE, allocated with
        // their alignment for this region's team, so it is in range and aligned; `world_pe` maps the team rank to a PE
        // of that allocation. `i` stored its index there before the algorithm's first barrier and does not change it
        // during this call.
        let remote_index: usize =
            unsafe { sync_alloc_ref.get::<usize>(scheduler, None, array_ref.world_pe(i), 0) }.await;
        ManualCollectiveSource::batch_load(array_ref, i, num_pes, remote_index, count).await
    }))
    .buffered(ALL_GATHER_WINDOW);
    let mut i = 0;
    while let Some(tmp) = loads.next().await {
        res.write(i * count, &tmp); // copy data from PE `i` into its place in the result
        i += 1;
    }
    drop(loads);

    chk.last_barrier(&array).await; // ensure all PEs have received their data before returning
}

/// LF-COLL2: how many PEs' loads a put/get all-gather keeps in flight at once.
const ALL_GATHER_WINDOW: usize = 64;

fn round_up_power_of_two(mut val: usize) -> usize {
    if (val == 0) || (val & (val - 1) == 0) {
        return val; // already a power of two
    }

    val |= val >> 1;
    val |= val >> 2;
    val |= val >> 4;
    val |= val >> 8;
    val |= val >> 16;
    if usize::BITS == 64 {
        val |= val >> 32;
    }
    val + 1
}

fn round_down_power_of_two(val: usize) -> usize {
    let mut pof2 = round_up_power_of_two(val);
    if pof2 > val {
        pof2 /= 2;
    }
    pof2
}

async fn do_all_reduce_impl<A, T, F>(
    array: A,
    scheduler: &Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    index: usize,
    local_length: usize,
    apply_op: F,
    mut res: CollOut<'_, T>,
) where
    A: ManualCollectiveSource<T>,
    T: Remote,
    F: Fn(&A, &[T]),
{
    let my_pe = array.my_pe();
    let num_pes = array.num_pes();
    let pof2 = round_down_power_of_two(num_pes);
    let rem = num_pes - pof2;
    let local = array.my_pe();
    let mut mask = 1;
    let count = local_length; // number of elements in the array each PE is responsible for reducing

    // (no store over the whole sync array here: slot 1 holds this collective's H-14 descriptor; slot 0 and the flags
    // are set below)
    let comm_slice = sync_alloc.as_comm_slice::<AtomicUsize>();
    // A shared view: peers write these slots by RDMA while this PE stores to and spins on them, so a `&mut` over
    // them would be wrong; atomics need only `&`.
    let sync_slice = comm_slice.as_slice();
    sync_slice[0].store(index, std::sync::atomic::Ordering::SeqCst); // store index in sync array to signal to other PEs that we are ready to start the gather
    sync_slice
        .iter()
        .skip(2)
        .for_each(|elem| elem.store(0, std::sync::atomic::Ordering::SeqCst)); // initialize sync array to 0
    debug!(target: "collective::all_reduce", pe = my_pe, index, local_length, "sync array reset, entering barrier");
    let mut chk = CollCheck::new(&array, scheduler, &sync_alloc, sync_slice);
    chk.barrier(&array).await; // ensure all PEs have written the index before starting the gather
    debug!(target: "collective::all_reduce", pe = my_pe, index, "passed initial barrier");
    let my_new_id;

    let replace = local_copy(&array, index, count); // restored at the end

    let mut round = 1;

    if local < 2 * rem {
        if local.is_multiple_of(2) {
            // SAFETY: slot `2 + my_pe` (`my_pe` is a team rank, below the team size) of PE `local + 1`'s sync
            // allocation (`team size + 3` `AtomicUsize`s per PE, `usize`-aligned), so in range and aligned; `world_pe`
            // maps the rank to a PE of the allocation. Only this PE writes that slot and `local + 1` reads it with
            // atomic loads (the flag protocol); the value is by value.
            unsafe { sync_alloc.put_unmanaged(round, array.world_pe(local + 1), 2 + my_pe) };
            debug!(target: "collective::all_reduce", pe = my_pe, index, round, partner = local + 1, "signaled partner (even leaf), waiting for ack");
            while sync_slice[2 + local + 1].load(std::sync::atomic::Ordering::SeqCst) < round {
                chk.tick().await;
                yield_now().await; // wait for remote PE to signal that data is ready to move on to the next round
            }
            debug!(target: "collective::all_reduce", pe = my_pe, index, round, partner = local + 1, "leaf exiting reduction (out of tree)");
            my_new_id = usize::MAX; // this PE is out of the all reduce
        } else {
            // receive data from local - 1 and reduce into local data
            debug!(target: "collective::all_reduce", pe = my_pe, index, round, partner = local - 1, "odd leaf waiting for partner data-ready signal");
            while sync_slice[2 + local - 1].load(std::sync::atomic::Ordering::SeqCst) < round {
                chk.tick().await;
                yield_now().await; // wait for data to arrive
            }
            // SAFETY: slot 0 (a `usize`) of PE `local - 1`'s sync allocation: `team size + 3` `AtomicUsize`s per PE,
            // allocated with their alignment for this region's team, so it is in range and aligned; `world_pe` maps the
            // team rank to a PE of that allocation. `local - 1` stored its index there before the algorithm's first
            // barrier and does not change it during this call.
            let remote_index: usize =
                unsafe { sync_alloc.blocking_get(scheduler, array.world_pe(local - 1), 0) };
            // let first_global_index = array.first_global_index_for_pe(local - 1).unwrap();
            // let indices = ((remote_index+first_global_index)..(remote_index+first_global_index+count)).collect::<Vec<_>>();
            // let indices = array.get_global_indices(local - 1, num_pes, remote_index, count);
            let tmp =
                ManualCollectiveSource::batch_load(&array, local - 1, num_pes, remote_index, count)
                    .await;

            // let tmp = array.batch_load(indices).await; // copy data from local - 1 into result
            // println!("PE {} received: {:?} data from PE {}", local, tmp, local-1);

            // array.update_local_data(index, count, tmp.as_slice(), apply_op);
            apply_op(&array, tmp.as_slice());
            // for i in 0..count {
            //     result.fetch_add(i, tmp[i]).await; // reduce data from local - 1 with local data
            // }
            // SAFETY: slot `2 + my_pe` (`my_pe` is a team rank, below the team size) of PE `local - 1`'s sync
            // allocation (`team size + 3` `AtomicUsize`s per PE, `usize`-aligned), so in range and aligned; `world_pe`
            // maps the rank to a PE of the allocation. Only this PE writes that slot and `local - 1` reads it with
            // atomic loads (the flag protocol); the value is by value.
            unsafe { sync_alloc.put_unmanaged(round, array.world_pe(local - 1), 2 + my_pe) }; // signal local - 1 that reduction is complete and they can move on to the next round
            debug!(target: "collective::all_reduce", pe = my_pe, index, round, partner = local - 1, "merged leaf data, my_new_id set");
            my_new_id = local / 2;
        }
        round += 1;
    } else {
        my_new_id = local - rem;
        round += 1;
    }

    debug!(target: "collective::all_reduce", pe = my_pe, index, my_new_id, mask, pof2, "entering hypercube exchange phase");

    if my_new_id != usize::MAX {
        while mask < pof2 {
            let partner = my_new_id ^ mask;
            let partner_pe = if partner < rem {
                partner * 2 + 1
            } else {
                partner + rem
            };

            // SAFETY: slot `2 + my_pe` (`my_pe` is a team rank, below the team size) of PE `partner_pe`'s sync
            // allocation (`team size + 3` `AtomicUsize`s per PE, `usize`-aligned), so in range and aligned; `world_pe`
            // maps the rank to a PE of the allocation. Only this PE writes that slot and `partner_pe` reads it with
            // atomic loads (the flag protocol); the value is by value.
            unsafe { sync_alloc.put_unmanaged(round, array.world_pe(partner_pe), 2 + my_pe) }; // signal partner PE that data is ready
            debug!(target: "collective::all_reduce", pe = my_pe, index, round, my_new_id, partner, partner_pe, "signaled partner ready, waiting for partner ready signal");
            let mut spin_count: u64 = 0;
            while sync_slice[2 + partner_pe].load(std::sync::atomic::Ordering::SeqCst) < round {
                spin_count += 1;
                if spin_count.is_multiple_of(200_000) {
                    debug!(target: "collective::all_reduce", pe = my_pe, index, round, partner_pe, spin_count, observed = sync_slice[2 + partner_pe].load(std::sync::atomic::Ordering::SeqCst), expected = round, "still spinning on partner ready signal");
                }
                chk.tick().await;
                yield_now().await; // wait for partner PE to signal that their data is ready
            }
            round += 1;

            // receive data from partner
            // SAFETY: slot 0 (a `usize`) of PE `partner_pe`'s sync allocation: `team size + 3` `AtomicUsize`s per PE,
            // allocated with their alignment for this region's team, so it is in range and aligned; `world_pe` maps the
            // team rank to a PE of that allocation. `partner_pe` stored its index there before the algorithm's first
            // barrier and does not change it during this call.
            let remote_index: usize =
                unsafe { sync_alloc.blocking_get(scheduler, array.world_pe(partner_pe), 0) };
            let tmp = ManualCollectiveSource::batch_load(
                &array,
                partner_pe,
                num_pes,
                remote_index,
                count,
            )
            .await;

            // SAFETY: slot `2 + my_pe` (`my_pe` is a team rank, below the team size) of PE `partner_pe`'s sync
            // allocation (`team size + 3` `AtomicUsize`s per PE, `usize`-aligned), so in range and aligned; `world_pe`
            // maps the rank to a PE of the allocation. Only this PE writes that slot and `partner_pe` reads it with
            // atomic loads (the flag protocol); the value is by value.
            unsafe { sync_alloc.put_unmanaged(round, array.world_pe(partner_pe), 2 + my_pe) }; // signal partner PE that I'm done processing their data
            debug!(target: "collective::all_reduce", pe = my_pe, index, round, partner_pe, "fetched partner data, signaled done-processing, waiting for partner done-processing");

            let mut spin_count2: u64 = 0;
            while sync_slice[2 + partner_pe].load(std::sync::atomic::Ordering::SeqCst) < round {
                spin_count2 += 1;
                if spin_count2.is_multiple_of(200_000) {
                    debug!(target: "collective::all_reduce", pe = my_pe, index, round, partner_pe, spin_count2, observed = sync_slice[2 + partner_pe].load(std::sync::atomic::Ordering::SeqCst), expected = round, "still spinning on partner done-processing signal");
                }
                chk.tick().await;
                yield_now().await; // wait for partner PE to signal that they are done processing my data
            }

            apply_op(&array, tmp.as_slice());
            debug!(target: "collective::all_reduce", pe = my_pe, index, round, partner_pe, mask, "applied partner data, round complete");
            round += 1;
            mask <<= 1;
        }
    } else {
        while mask < pof2 {
            mask <<= 1;
            round += 2;
        }
    }

    if local < 2 * rem {
        if local % 2 != 0 {
            // send reduced data to local - 1
            // SAFETY: slot `2 + my_pe` (`my_pe` is a team rank, below the team size) of PE `local - 1`'s sync
            // allocation (`team size + 3` `AtomicUsize`s per PE, `usize`-aligned), so in range and aligned; `world_pe`
            // maps the rank to a PE of the allocation. Only this PE writes that slot and `local - 1` reads it with
            // atomic loads (the flag protocol); the value is by value.
            unsafe { sync_alloc.put_unmanaged(round, array.world_pe(local - 1), 2 + my_pe) }; // signal local - 1 that reduction is complete and they can move on to the next round
            debug!(target: "collective::all_reduce", pe = my_pe, index, round, partner = local - 1, "final: signaled odd->leaf partner with reduced data");
        } else {
            debug!(target: "collective::all_reduce", pe = my_pe, index, round, partner = local + 1, "final: leaf waiting for reduced data from partner");
            while sync_slice[2 + local + 1].load(std::sync::atomic::Ordering::SeqCst) < round {
                chk.tick().await;
                yield_now().await; // wait for reduced data to arrive
            }
            // SAFETY: slot 0 (a `usize`) of PE `local + 1`'s sync allocation: `team size + 3` `AtomicUsize`s per PE,
            // allocated with their alignment for this region's team, so it is in range and aligned; `world_pe` maps the
            // team rank to a PE of that allocation. `local + 1` stored its index there before the algorithm's first
            // barrier and does not change it during this call.
            let remote_index: usize =
                unsafe { sync_alloc.blocking_get(scheduler, array.world_pe(local + 1), 0) };
            // let first_global_index = array.first_global_index_for_pe(local + 1).unwrap();
            // let indices = ((remote_index+first_global_index)..(remote_index+first_global_index+count)).collect::<Vec<_>>();
            // let indices = array.get_global_indices(local + 1, array.num_pes(), remote_index, count);
            // let tmp = array.batch_load(indices).await;
            let tmp = ManualCollectiveSource::batch_load(
                &array,
                local + 1,
                array.num_pes(),
                remote_index,
                count,
            )
            .await;

            // This leaf's own value was already folded into the reduction (its partner
            // applied it during the leaf-merge step above), so the fully-reduced value
            // received here must overwrite rather than merge again via apply_op --
            // otherwise this leaf's contribution gets counted twice.
            array.store_to_local_data(index, count, tmp.as_slice());
            debug!(target: "collective::all_reduce", pe = my_pe, index, round, "final: leaf applied reduced data from partner");
        }
    }

    debug!(target: "collective::all_reduce", pe = my_pe, index, "entering final barrier");
    chk.last_barrier(&array).await; // ensure all PEs have finished reduction before returning
    debug!(target: "collective::all_reduce", pe = my_pe, index, "passed final barrier, returning result");
    res.write_reduced(&local_copy(&array, index, count));
    array.store_to_local_data(index, count, &replace); // restore original data in case this PE needs to be used for another operation after the reduce
}

pub(crate) async fn do_all_reduce<A: ManualCollectiveUpdate<T>, T: Remote>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
) -> Vec<T> {
    debug!(target: "collective::ticket", func = "do_all_reduce", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::all_reduce(&op), local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_all_reduce", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let mut result = Vec::with_capacity(local_length); // filled from the reduced window at the end
    do_all_reduce_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        |dst, val| {
            dst.update_local_data(index, local_length, val, op.clone());
        },
        CollOut::Owned(&mut result),
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_all_reduce", my_ticket = my_ticket.number(), "released next ticket holder");

    result
}

pub(crate) async fn do_all_reduce_bitwise<A, T>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
) -> Vec<T>
where
    A: ManualCollectiveUpdateBitwise<T>,
    T: Remote,
{
    debug!(target: "collective::ticket", func = "do_all_reduce_bitwise", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::all_reduce(&op), local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_all_reduce_bitwise", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let mut result = Vec::with_capacity(local_length); // filled from the reduced window at the end
    do_all_reduce_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        |dst, val| {
            dst.update_local_data_bitwise(index, local_length, val, op.clone());
        },
        CollOut::Owned(&mut result),
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_all_reduce_bitwise", my_ticket = my_ticket.number(), "released next ticket holder");

    result
}

pub(crate) fn do_all_reduce_in_buffer<
    A: ManualCollectiveUpdate<T>,
    T: Remote,
    B: AsLamellarBuffer<T>,
>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
    mut result: LamellarBuffer<T, B>,
) -> impl Future<Output = ()> {
    assert_reduce_buffer_len("all-reduce", local_length, result.len());
    async move {
        debug!(target: "collective::ticket", func = "do_all_reduce_in_buffer", my_ticket = my_ticket.number(), "waiting for ticket");
        my_ticket
            .start(&sync_alloc, desc::CollOp::all_reduce(&op), local_length)
            .await; // our turn; H-14 descriptor published
        debug!(target: "collective::ticket", func = "do_all_reduce_in_buffer", my_ticket = my_ticket.number(), "ticket served, proceeding");
        do_all_reduce_impl(
            array,
            &scheduler,
            sync_alloc,
            index,
            local_length,
            |dst, val| {
                dst.update_local_data(index, local_length, val, op.clone());
            },
            CollOut::Buffer(result.as_mut_slice()),
        )
        .await;
        my_ticket.release(); // release the next ticket holder
        debug!(target: "collective::ticket", func = "do_all_reduce_in_buffer", my_ticket = my_ticket.number(), "released next ticket holder");
    }
}

// The in-place all-reduce reduces a caller's buffer, which peers cannot read. As the native implementations do, it stages
// the buffer in the first `len` elements of the window the algorithm runs on (the only memory peers can read), reduces
// there, and puts the window's contents back once every PE is done (the algorithm ends with a barrier).
macro_rules! all_reduce_in_place {
    ($name:ident, $bound:ident, $update:ident) => {
        pub(crate) async fn $name<A: $bound<T>, T: Remote, B: AsLamellarBuffer<T>>(
            array: A,
            scheduler: Arc<Scheduler>,
            sync_alloc: Arc<CommAlloc>,
            mut my_ticket: CollTicket,
            op: ReduceOp,
            mut buffer: LamellarBuffer<T, B>,
        ) {
            my_ticket
                .start(&sync_alloc, desc::CollOp::all_reduce(&op), buffer.len())
                .await; // our turn; H-14 descriptor published
            let len = buffer.len();
            let saved = local_copy(&array, 0, len);
            array.store_to_local_data(0, len, buffer.as_slice());
            do_all_reduce_impl(
                array.clone(),
                &scheduler,
                sync_alloc,
                0,
                len,
                |dst, val| {
                    dst.$update(0, len, val, op.clone());
                },
                CollOut::Buffer(buffer.as_mut_slice()),
            )
            .await;
            array.store_to_local_data(0, len, &saved);
            my_ticket.release(); // release the next ticket holder
        }
    };
}

all_reduce_in_place!(
    do_all_reduce_in_place,
    ManualCollectiveUpdate,
    update_local_data
);
all_reduce_in_place!(
    do_all_reduce_bitwise_in_place,
    ManualCollectiveUpdateBitwise,
    update_local_data_bitwise
);
all_reduce_in_place!(
    do_all_reduce_comparison_in_place,
    ManualCollectiveUpdateComparison,
    update_local_data_comparison
);

pub(crate) fn do_all_reduce_bitwise_in_buffer<A, T, B: AsLamellarBuffer<T>>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
    mut result: LamellarBuffer<T, B>,
) -> impl Future<Output = ()>
where
    A: ManualCollectiveUpdateBitwise<T>,
    T: Remote,
{
    assert_reduce_buffer_len("all-reduce", local_length, result.len());
    async move {
        debug!(target: "collective::ticket", func = "do_all_reduce_bitwise_in_buffer", my_ticket = my_ticket.number(), "waiting for ticket");
        my_ticket
            .start(&sync_alloc, desc::CollOp::all_reduce(&op), local_length)
            .await; // our turn; H-14 descriptor published
        debug!(target: "collective::ticket", func = "do_all_reduce_bitwise_in_buffer", my_ticket = my_ticket.number(), "ticket served, proceeding");
        do_all_reduce_impl(
            array,
            &scheduler,
            sync_alloc,
            index,
            local_length,
            |dst, val| {
                dst.update_local_data_bitwise(index, local_length, val, op.clone());
            },
            CollOut::Buffer(result.as_mut_slice()),
        )
        .await;
        my_ticket.release(); // release the next ticket holder
        debug!(target: "collective::ticket", func = "do_all_reduce_bitwise_in_buffer", my_ticket = my_ticket.number(), "released next ticket holder");
    }
}

pub(crate) async fn do_all_reduce_comparison<A, T>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
) -> Vec<T>
where
    A: ManualCollectiveUpdateComparison<T>,
    T: Remote,
{
    debug!(target: "collective::ticket", func = "do_all_reduce_comparison", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::all_reduce(&op), local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_all_reduce_comparison", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let mut result = Vec::with_capacity(local_length); // filled from the reduced window at the end
    do_all_reduce_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        |dst, val| {
            dst.update_local_data_comparison(index, local_length, val, op.clone());
        },
        CollOut::Owned(&mut result),
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_all_reduce_comparison", my_ticket = my_ticket.number(), "released next ticket holder");

    result
}

pub(crate) fn do_all_reduce_comparison_in_buffer<A, T, B: AsLamellarBuffer<T>>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
    mut result: LamellarBuffer<T, B>,
) -> impl Future<Output = ()>
where
    A: ManualCollectiveUpdateComparison<T>,
    T: Remote,
{
    assert_reduce_buffer_len("all-reduce", local_length, result.len());
    async move {
        debug!(target: "collective::ticket", func = "do_all_reduce_comparison_in_buffer", my_ticket = my_ticket.number(), "waiting for ticket");
        my_ticket
            .start(&sync_alloc, desc::CollOp::all_reduce(&op), local_length)
            .await; // our turn; H-14 descriptor published
        debug!(target: "collective::ticket", func = "do_all_reduce_comparison_in_buffer", my_ticket = my_ticket.number(), "ticket served, proceeding");
        do_all_reduce_impl(
            array,
            &scheduler,
            sync_alloc,
            index,
            local_length,
            |dst, val| {
                dst.update_local_data_comparison(index, local_length, val, op.clone());
            },
            CollOut::Buffer(result.as_mut_slice()),
        )
        .await;
        my_ticket.release(); // release the next ticket holder
        debug!(target: "collective::ticket", func = "do_all_reduce_comparison_in_buffer", my_ticket = my_ticket.number(), "released next ticket holder");
    }
}

async fn do_reduce_impl<A, T, F>(
    array: A,
    scheduler: &Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    index: usize,
    local_length: usize,
    root: usize,
    apply_op: F,
    mut res: CollOut<'_, T>,
) where
    A: ManualCollectiveSource<T>,
    T: Remote,
    F: Copy + Fn(&A, &[T]),
{
    let my_pe = array.my_pe();
    let num_pes = array.num_pes();
    let local = array.my_pe();
    let count = local_length; // number of elements in the array each PE is responsible for reducing

    let comm_slice = sync_alloc.as_comm_slice::<AtomicUsize>();
    // A shared view: peers write these slots by RDMA while this PE stores to and spins on them, so a `&mut` over
    // them would be wrong; atomics need only `&`.
    let sync_slice = comm_slice.as_slice();
    sync_slice[0].store(index, std::sync::atomic::Ordering::SeqCst); // store index in sync array to signal to other PEs that we are ready to start the gather
    sync_slice
        .iter()
        .skip(2)
        .for_each(|elem| elem.store(0, std::sync::atomic::Ordering::SeqCst)); // initialize sync array to 0
    debug!(target: "collective::reduce", pe = my_pe, index, root, "sync array reset, entering barrier");
    let mut chk = CollCheck::new(&array, scheduler, &sync_alloc, sync_slice);
    chk.barrier(&array).await; // ensure all PEs have written the index before starting the gather
    debug!(target: "collective::reduce", pe = my_pe, index, "passed initial barrier");

    let mut step = 1;
    let replace = local_copy(&array, index, count); // restored at the end
    let virtual_id = (local + num_pes - root) % num_pes;

    while step < num_pes {
        if virtual_id.is_multiple_of(2 * step) {
            let virtual_partner = virtual_id + step;
            if virtual_partner < num_pes {
                let partner = (virtual_partner + root) % num_pes;
                debug!(target: "collective::reduce", pe = my_pe, index, step, virtual_id, partner, "waiting for partner data-ready signal");
                while sync_slice[2 + partner].load(std::sync::atomic::Ordering::SeqCst) != step {
                    chk.tick().await;
                    yield_now().await; // wait for remote PE to signal that data is ready to move on to the next round
                }
                // SAFETY: slot 0 (a `usize`) of PE `partner`'s sync allocation: `team size + 3` `AtomicUsize`s per PE,
                // allocated with their alignment for this region's team, so it is in range and aligned; `world_pe` maps
                // the team rank to a PE of that allocation. `partner` stored its index there before the algorithm's
                // first barrier and does not change it during this call.
                let remote_index: usize =
                    unsafe { sync_alloc.blocking_get(scheduler, array.world_pe(partner), 0) };
                let tmp = ManualCollectiveSource::batch_load(
                    &array,
                    partner,
                    num_pes,
                    remote_index,
                    count,
                )
                .await;

                apply_op(&array, tmp.as_slice());
                debug!(target: "collective::reduce", pe = my_pe, index, step, partner, "merged partner data");
            }
        } else {
            let virtual_parent = virtual_id - step;
            let partner = (virtual_parent + root) % num_pes;
            // SAFETY: slot `2 + my_pe` (`my_pe` is a team rank, below the team size) of PE `partner`'s sync allocation
            // (`team size + 3` `AtomicUsize`s per PE, `usize`-aligned), so in range and aligned; `world_pe` maps the
            // rank to a PE of the allocation. Only this PE writes that slot and `partner` reads it with atomic loads
            // (the flag protocol); the value is by value.
            unsafe { sync_alloc.put_unmanaged(step, array.world_pe(partner), 2 + my_pe) }; // signal partner PE that data is ready
            debug!(target: "collective::reduce", pe = my_pe, index, step, virtual_id, partner, "sent data to parent, exiting tree");
            break; // this PE is done after sending its data to the partner
        }
        step *= 2;
    }
    debug!(target: "collective::reduce", pe = my_pe, index, "entering final barrier");
    chk.last_barrier(&array).await; // ensure all PEs have finished reduction before returning
    debug!(target: "collective::reduce", pe = my_pe, index, "passed final barrier");
    if local == root {
        res.write_reduced(&local_copy(&array, index, count));
    }
    array.store_to_local_data(index, count, &replace); // restore original data in case this PE needs to be used for another operation after the reduce

    // src.iter().zip(replace.iter()).for_each(|(dst, src)| {
    //     dst.store(*src);
    // }); // restore original data in case this PE needs to be used for another operation after the reduce
    // res
}

pub(crate) async fn do_reduce<T: Remote, A: ManualCollectiveUpdate<T>>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    root: usize,
    op: ReduceOp,
) -> Option<Vec<T>> {
    debug!(target: "collective::ticket", func = "do_reduce", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::reduce(&op), local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_reduce", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let my_pe = array.my_pe();
    let mut res = if my_pe == root {
        Vec::with_capacity(local_length) // filled from the reduced window at the end
    } else {
        Vec::new() // non-root PEs don't need to allocate a result buffer
    };
    do_reduce_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        root,
        |dst, val| {
            dst.update_local_data(index, local_length, val, op.clone());
        },
        CollOut::Owned(&mut res),
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_reduce", my_ticket = my_ticket.number(), "released next ticket holder");

    if my_pe == root { Some(res) } else { None }
}

pub(crate) async fn do_reduce_bitwise<T: Remote, A: ManualCollectiveUpdateBitwise<T>>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    root: usize,
    op: ReduceOp,
) -> Option<Vec<T>> {
    debug!(target: "collective::ticket", func = "do_reduce_bitwise", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::reduce(&op), local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_reduce_bitwise", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let my_pe = array.my_pe();
    let mut res = if my_pe == root {
        Vec::with_capacity(local_length) // filled from the reduced window at the end
    } else {
        Vec::new() // non-root PEs don't need to allocate a result buffer
    };
    do_reduce_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        root,
        |dst, val| {
            dst.update_local_data_bitwise(index, local_length, val, op.clone());
        },
        CollOut::Owned(&mut res),
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_reduce_bitwise", my_ticket = my_ticket.number(), "released next ticket holder");

    if my_pe == root { Some(res) } else { None }
}

pub(crate) fn do_reduce_in_buffer<
    T: Remote,
    A: ManualCollectiveUpdate<T>,
    B: AsLamellarBuffer<T>,
>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
    target: RootOrLamellarBuffer<T, B>,
) -> impl Future<Output = ()> {
    if let RootOrLamellarBuffer::Root(buffer) = &target {
        assert_reduce_buffer_len("reduce", local_length, buffer.len());
    }
    async move {
        debug!(target: "collective::ticket", func = "do_reduce_in_buffer", my_ticket = my_ticket.number(), "waiting for ticket");
        my_ticket
            .start(&sync_alloc, desc::CollOp::reduce(&op), local_length)
            .await; // our turn; H-14 descriptor published
        debug!(target: "collective::ticket", func = "do_reduce_in_buffer", my_ticket = my_ticket.number(), "ticket served, proceeding");
        match target {
            RootOrLamellarBuffer::Root(mut result) => {
                let root = array.my_pe();
                do_reduce_impl(
                    array,
                    &scheduler,
                    sync_alloc,
                    index,
                    local_length,
                    root,
                    |dst, val| {
                        dst.update_local_data(index, local_length, val, op.clone());
                    },
                    CollOut::Buffer(result.as_mut_slice()),
                )
                .await
            }
            RootOrLamellarBuffer::NotRoot(root) => {
                do_reduce_impl(
                    array,
                    &scheduler,
                    sync_alloc,
                    index,
                    local_length,
                    root,
                    |dst, val| {
                        dst.update_local_data(index, local_length, val, op.clone());
                    },
                    CollOut::Buffer(&mut []), // non-root PEs don't receive a result
                )
                .await
            }
        };
        my_ticket.release(); // release the next ticket holder
        debug!(target: "collective::ticket", func = "do_reduce_in_buffer", my_ticket = my_ticket.number(), "released next ticket holder");
    }
}

pub(crate) fn do_reduce_bitwise_in_buffer<
    T: Remote,
    A: ManualCollectiveUpdateBitwise<T>,
    B: AsLamellarBuffer<T>,
>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
    target: RootOrLamellarBuffer<T, B>,
) -> impl Future<Output = ()> {
    if let RootOrLamellarBuffer::Root(buffer) = &target {
        assert_reduce_buffer_len("reduce", local_length, buffer.len());
    }
    async move {
        debug!(target: "collective::ticket", func = "do_reduce_bitwise_in_buffer", my_ticket = my_ticket.number(), "waiting for ticket");
        my_ticket
            .start(&sync_alloc, desc::CollOp::reduce(&op), local_length)
            .await; // our turn; H-14 descriptor published
        debug!(target: "collective::ticket", func = "do_reduce_bitwise_in_buffer", my_ticket = my_ticket.number(), "ticket served, proceeding");
        match target {
            RootOrLamellarBuffer::Root(mut result) => {
                let root = array.my_pe();
                do_reduce_impl(
                    array,
                    &scheduler,
                    sync_alloc,
                    index,
                    local_length,
                    root,
                    |dst, val| {
                        dst.update_local_data_bitwise(index, local_length, val, op.clone());
                    },
                    CollOut::Buffer(result.as_mut_slice()),
                )
                .await
            }
            RootOrLamellarBuffer::NotRoot(root) => {
                do_reduce_impl(
                    array,
                    &scheduler,
                    sync_alloc,
                    index,
                    local_length,
                    root,
                    |dst, val| {
                        dst.update_local_data_bitwise(index, local_length, val, op.clone());
                    },
                    CollOut::Buffer(&mut []), // non-root PEs don't receive a result
                )
                .await
            }
        };
        my_ticket.release(); // release the next ticket holder
        debug!(target: "collective::ticket", func = "do_reduce_bitwise_in_buffer", my_ticket = my_ticket.number(), "released next ticket holder");
    }
}

pub(crate) async fn do_reduce_comparison<T: Remote, A: ManualCollectiveUpdateComparison<T>>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    root: usize,
    op: ReduceOp,
) -> Option<Vec<T>> {
    debug!(target: "collective::ticket", func = "do_reduce_comparison", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::reduce(&op), local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_reduce_comparison", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let my_pe = array.my_pe();
    let mut res = if my_pe == root {
        Vec::with_capacity(local_length) // filled from the reduced window at the end
    } else {
        Vec::new() // non-root PEs don't need to allocate a result buffer
    };
    do_reduce_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        root,
        |dst, val| {
            dst.update_local_data_comparison(index, local_length, val, op.clone());
        },
        CollOut::Owned(&mut res),
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_reduce_comparison", my_ticket = my_ticket.number(), "released next ticket holder");

    if my_pe == root { Some(res) } else { None }
}

pub(crate) fn do_reduce_comparison_in_buffer<
    T: Remote,
    A: ManualCollectiveUpdateComparison<T>,
    B: AsLamellarBuffer<T>,
>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
    target: RootOrLamellarBuffer<T, B>,
) -> impl Future<Output = ()> {
    if let RootOrLamellarBuffer::Root(buffer) = &target {
        assert_reduce_buffer_len("reduce", local_length, buffer.len());
    }
    async move {
        debug!(target: "collective::ticket", func = "do_reduce_comparison_in_buffer", my_ticket = my_ticket.number(), "waiting for ticket");
        my_ticket
            .start(&sync_alloc, desc::CollOp::reduce(&op), local_length)
            .await; // our turn; H-14 descriptor published
        debug!(target: "collective::ticket", func = "do_reduce_comparison_in_buffer", my_ticket = my_ticket.number(), "ticket served, proceeding");
        match target {
            RootOrLamellarBuffer::Root(mut result) => {
                let root = array.my_pe();
                do_reduce_impl(
                    array,
                    &scheduler,
                    sync_alloc,
                    index,
                    local_length,
                    root,
                    |dst, val| {
                        dst.update_local_data_comparison(index, local_length, val, op.clone());
                    },
                    CollOut::Buffer(result.as_mut_slice()),
                )
                .await
            }
            RootOrLamellarBuffer::NotRoot(root) => {
                do_reduce_impl(
                    array,
                    &scheduler,
                    sync_alloc,
                    index,
                    local_length,
                    root,
                    |dst, val| {
                        dst.update_local_data_comparison(index, local_length, val, op.clone());
                    },
                    CollOut::Buffer(&mut []), // non-root PEs don't receive a result
                )
                .await
            }
        };
        my_ticket.release(); // release the next ticket holder
        debug!(target: "collective::ticket", func = "do_reduce_comparison_in_buffer", my_ticket = my_ticket.number(), "released next ticket holder");
    }
}

async fn do_reduce_scatter_impl<T, A, F>(
    array: A,
    scheduler: &Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    index: usize,
    local_length: usize,
    apply_op: F,
) -> Vec<T>
where
    A: ManualCollectiveSource<T>,
    T: Remote,
    F: Fn(&A, &[T]),
{
    let local = array.my_pe();
    let num_pes = array.num_pes();
    let count = local_length; // number of elements in the array each PE is responsible for

    let mut step = 1;
    let replace = local_copy(&array, index, count); // restored at the end
    // let replace = src.iter().map(|v| v.load()).collect::<Vec<_>>();
    let root = 0;
    let virtual_id = (local + num_pes - root) % num_pes;
    let comm_slice = sync_alloc.as_comm_slice::<AtomicUsize>();
    // A shared view: peers write these slots by RDMA while this PE stores to and spins on them, so a `&mut` over
    // them would be wrong; atomics need only `&`.
    let sync_slice = comm_slice.as_slice();
    sync_slice[0].store(index, std::sync::atomic::Ordering::SeqCst); // store index in sync array to signal to other PEs that we are ready to start the reduction
    sync_slice
        .iter()
        .skip(2)
        .for_each(|elem| elem.store(0, std::sync::atomic::Ordering::SeqCst)); // initialize sync array to 0
    debug!(target: "collective::reduce_scatter", pe = local, index, "sync array reset, entering barrier");
    let mut chk = CollCheck::new(&array, scheduler, &sync_alloc, sync_slice);
    chk.barrier(&array).await; // ensure all PEs have initialized their sync array
    debug!(target: "collective::reduce_scatter", pe = local, index, "passed initial barrier, entering reduce phase");

    while step < num_pes {
        if virtual_id % (2 * step) == 0 {
            let virtual_partner = virtual_id + step;
            if virtual_partner < num_pes {
                let partner = (virtual_partner + root) % num_pes;
                debug!(target: "collective::reduce_scatter", pe = local, index, step, virtual_id, partner, "waiting for partner data-ready signal");
                while sync_slice[2 + partner].load(std::sync::atomic::Ordering::SeqCst) != step {
                    chk.tick().await;
                    yield_now().await; // wait for remote PE to signal that data is ready to move on to the next round
                }
                // SAFETY: slot 0 (a `usize`) of PE `partner`'s sync allocation: `team size + 3` `AtomicUsize`s per PE,
                // allocated with their alignment for this region's team, so it is in range and aligned; `world_pe` maps
                // the team rank to a PE of that allocation. `partner` stored its index there before the algorithm's
                // first barrier and does not change it during this call.
                let remote_index: usize =
                    unsafe { sync_alloc.blocking_get(scheduler, array.world_pe(partner), 0) };
                // let first_global_index = array.first_global_index_for_pe(partner).unwrap();
                // let indices = ((remote_index+first_global_index)..(remote_index+first_global_index+count)).collect::<Vec<_>>();
                // let indices = array.get_global_indices(partner, num_pes, remote_index, count);

                // let tmp = array.batch_load(indices).await; // copy data from partner into result
                let tmp = ManualCollectiveSource::batch_load(
                    &array,
                    partner,
                    num_pes,
                    remote_index,
                    count,
                )
                .await;

                // println!("PE {} received: {:?} data from PE {}", local, tmp, partner);
                apply_op(&array, &tmp[..]);
                debug!(target: "collective::reduce_scatter", pe = local, index, step, partner, "merged partner data");
            }
        } else {
            let virtual_parent = virtual_id - step;
            let partner = (virtual_parent + root) % num_pes;
            // SAFETY: slot `2 + local` (`local` is a team rank, below the team size) of PE `partner`'s sync allocation
            // (`team size + 3` `AtomicUsize`s per PE, `usize`-aligned), so in range and aligned; `world_pe` maps the
            // rank to a PE of the allocation. Only this PE writes that slot and `partner` reads it with atomic loads
            // (the flag protocol); the value is by value.
            unsafe { sync_alloc.put_unmanaged(step, array.world_pe(partner), 2 + local) }; // signal partner PE that data is ready
            debug!(target: "collective::reduce_scatter", pe = local, index, step, virtual_id, partner, "sent data to parent, exiting reduce tree");
            break; // this PE is done after sending its data to the partner
        }
        step *= 2;
    }

    // the scatter sub-phase reuses this same sync_alloc region and will reset sync_slice[0]
    // (briefly zeroing it before restoring it) -- a PE still mid-reduce-phase may be doing a
    // remote blocking_get of a leaf's sync_slice[0] and could observe that transient zero
    // instead of the real index, silently corrupting its merge. Barrier here so no PE starts
    // the scatter sub-phase's reset until every PE has fully finished the reduce phase.
    chk.last_barrier(&array).await;
    debug!(target: "collective::reduce_scatter", pe = local, index, "reduce phase complete, entering scatter sub-phase (same ticket, no re-wait)");
    // `chk` ends here: the scatter sub-phase runs its own check (and push) on the same descriptor
    let res = do_scatter_impl(
        array.clone(),
        scheduler,
        sync_alloc,
        index,
        count / num_pes,
        0,
    )
    .await; // scatter the reduced data to all PEs
    debug!(target: "collective::reduce_scatter", pe = local, index, "scatter sub-phase complete");

    // let res = if local == root {
    //     Some(src.local_data().iter().map(|v| v.load()).collect::<Vec<_>>())
    // } else {
    //     None
    // };

    array.store_to_local_data(index, count, &replace); // restore original data in case this PE needs to be used for another operation after the reduce
    res
}

pub(crate) async fn do_reduce_scatter<T, A>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
) -> Vec<T>
where
    A: ManualCollectiveUpdate<T>,
    T: Remote,
{
    debug!(target: "collective::ticket", func = "do_reduce_scatter", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::reduce_scatter(&op), local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_reduce_scatter", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let res = do_reduce_scatter_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        |dst, data| {
            dst.update_local_data(index, local_length, data, op.clone());
        },
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_reduce_scatter", my_ticket = my_ticket.number(), "released next ticket holder");
    res
}

pub(crate) async fn do_reduce_scatter_bitwise<T, A>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
) -> Vec<T>
where
    A: ManualCollectiveUpdateBitwise<T>,
    T: Remote,
{
    debug!(target: "collective::ticket", func = "do_reduce_scatter_bitwise", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::reduce_scatter(&op), local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_reduce_scatter_bitwise", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let res = do_reduce_scatter_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        |dst, val| {
            dst.update_local_data_bitwise(index, local_length, val, op.clone());
        },
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_reduce_scatter_bitwise", my_ticket = my_ticket.number(), "released next ticket holder");
    res
}

pub(crate) async fn do_reduce_scatter_in_buffer<T, A, B: AsLamellarBuffer<T>>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
    mut result: LamellarBuffer<T, B>,
) where
    A: ManualCollectiveUpdate<T>,
    T: Remote,
{
    // the buffer must hold each PE's share (`local_length / num_pes`); this fails with a message if it does not
    crate::lamellae::collective::reduce_scatter_dst(
        result.as_mut_slice(),
        local_length,
        array.num_pes(),
    );
    debug!(target: "collective::ticket", func = "do_reduce_scatter_in_buffer", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::reduce_scatter(&op), local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_reduce_scatter_in_buffer", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let res = do_reduce_scatter_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        |dst, data| {
            dst.update_local_data(index, local_length, data, op.clone());
        },
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_reduce_scatter_in_buffer", my_ticket = my_ticket.number(), "released next ticket holder");

    result
        .as_mut_slice()
        .iter_mut()
        .zip(res)
        .for_each(|(dst, src)| {
            *dst = src;
        });
}

pub(crate) async fn do_reduce_scatter_comparison<T, A>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
) -> Vec<T>
where
    A: ManualCollectiveUpdateComparison<T>,
    T: Remote,
{
    debug!(target: "collective::ticket", func = "do_reduce_scatter_comparison", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::reduce_scatter(&op), local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_reduce_scatter_comparison", my_ticket = my_ticket.number(), "ticket served, proceeding");
    let res = do_reduce_scatter_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        |dst, val| {
            dst.update_local_data_comparison(index, local_length, val, op.clone());
        },
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_reduce_scatter_comparison", my_ticket = my_ticket.number(), "released next ticket holder");
    res
}

pub(crate) async fn do_reduce_scatter_comparison_in_buffer<T, A, B: AsLamellarBuffer<T>>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
    mut result: LamellarBuffer<T, B>,
) where
    A: ManualCollectiveUpdateComparison<T>,
    T: Remote,
{
    // the buffer must hold each PE's share (`local_length / num_pes`); this fails with a message if it does not
    crate::lamellae::collective::reduce_scatter_dst(
        result.as_mut_slice(),
        local_length,
        array.num_pes(),
    );
    debug!(target: "collective::ticket", func = "do_reduce_scatter_comparison_in_buffer", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::reduce_scatter(&op), local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_reduce_scatter_comparison_in_buffer", my_ticket = my_ticket.number(), "ticket served, proceeding");

    let res = do_reduce_scatter_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        |dst, val| {
            dst.update_local_data_comparison(index, local_length, val, op.clone());
        },
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_reduce_scatter_comparison_in_buffer", my_ticket = my_ticket.number(), "released next ticket holder");

    result
        .as_mut_slice()
        .iter_mut()
        .zip(res)
        .for_each(|(dst, src)| {
            *dst = src;
        });
}

pub(crate) async fn do_reduce_scatter_bitwise_in_buffer<T, A, B: AsLamellarBuffer<T>>(
    array: A,
    scheduler: Arc<Scheduler>,
    sync_alloc: Arc<CommAlloc>,
    mut my_ticket: CollTicket,
    index: usize,
    local_length: usize,
    op: ReduceOp,
    mut result: LamellarBuffer<T, B>,
) where
    A: ManualCollectiveUpdateBitwise<T>,
    T: Remote,
{
    // the buffer must hold each PE's share (`local_length / num_pes`); this fails with a message if it does not
    crate::lamellae::collective::reduce_scatter_dst(
        result.as_mut_slice(),
        local_length,
        array.num_pes(),
    );
    debug!(target: "collective::ticket", func = "do_reduce_scatter_bitwise_in_buffer", my_ticket = my_ticket.number(), "waiting for ticket");
    my_ticket
        .start(&sync_alloc, desc::CollOp::reduce_scatter(&op), local_length)
        .await; // our turn; H-14 descriptor published
    debug!(target: "collective::ticket", func = "do_reduce_scatter_bitwise_in_buffer", my_ticket = my_ticket.number(), "ticket served, proceeding");

    let res = do_reduce_scatter_impl(
        array,
        &scheduler,
        sync_alloc,
        index,
        local_length,
        |dst, val| {
            dst.update_local_data_bitwise(index, local_length, val, op.clone());
        },
    )
    .await;
    my_ticket.release(); // release the next ticket holder
    debug!(target: "collective::ticket", func = "do_reduce_scatter_bitwise_in_buffer", my_ticket = my_ticket.number(), "released next ticket holder");

    result
        .as_mut_slice()
        .iter_mut()
        .zip(res)
        .for_each(|(dst, src)| {
            *dst = src;
        });
}
