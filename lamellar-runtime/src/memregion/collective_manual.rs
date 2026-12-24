//! Collectives on a [`SharedMemoryRegion`], choosing between the backend's native implementation and the put/get
//! ("Manual") algorithms of `array/collective/algorithm.rs`.
//!
//! A backend reports what it can do natively through `CommInfo::collective_avail`. When it cannot do an operation for
//! the element type (`rofi_c` has no collectives at all), the operation runs as the same put/get algorithms the array
//! collectives fall back to. They use the region's sync allocation (`coll_sync_alloc`) as scratch and flag space and the
//! ticket gate (`coll_ticket` / `coll_now_serving`) to keep pipelined collectives in order, so, as for arrays, every PE
//! must issue collectives on a region in the same order. A collective that runs against a different one on another PE
//! (another operation or length, or another place in that order, for example after a handle was dropped on only some
//! PEs) panics on every PE with both descriptions, and a collective dropped part-way through makes the later ones on the
//! region panic, instead of returning wrong values or hanging (H-14; see `memregion::coll_gate`).
//!
//! Memory without a sync allocation (external memory, local regions) cannot run the algorithms, so it keeps calling
//! the native implementation and gets its panic message if the backend has none.

use std::{pin::Pin, sync::Arc};

use crate::{
    AsLamellarBuffer, LamellarBuffer,
    array::collective::algorithm::{
        ManualCollectiveSource, ManualCollectiveUpdate, ManualCollectiveUpdateBitwise,
        ManualCollectiveUpdateComparison, assert_reduce_buffer_len, do_all_gather,
        do_all_gather_in_buffer, do_all_reduce, do_all_reduce_bitwise,
        do_all_reduce_bitwise_in_buffer, do_all_reduce_bitwise_in_place, do_all_reduce_comparison,
        do_all_reduce_comparison_in_buffer, do_all_reduce_comparison_in_place,
        do_all_reduce_in_buffer, do_all_reduce_in_place, do_all_to_all, do_all_to_all_in_buffer,
        do_broadcast, do_broadcast_in_buffer, do_gather, do_gather_in_buffer, do_reduce,
        do_reduce_bitwise, do_reduce_bitwise_in_buffer, do_reduce_comparison,
        do_reduce_comparison_in_buffer, do_reduce_in_buffer, do_reduce_scatter,
        do_reduce_scatter_bitwise, do_reduce_scatter_bitwise_in_buffer,
        do_reduce_scatter_comparison, do_reduce_scatter_comparison_in_buffer,
        do_reduce_scatter_in_buffer, do_scatter, do_scatter_in_buffer,
    },
    darc::Darc,
    lamellae::{
        CollectiveOpKind, CommAlloc, CommInfo, Remote,
        collective::{
            BroadcastInput, CollectiveAllGatherIntoBufferOpFuture,
            CollectiveAllGatherIntoBufferOpHandle, CollectiveAllGatherOpFuture,
            CollectiveAllGatherOpHandle, CollectiveAllReduceInPlaceOpFuture,
            CollectiveAllReduceInPlaceOpHandle, CollectiveAllReduceIntoBufferOpFuture,
            CollectiveAllReduceIntoBufferOpHandle, CollectiveAllReduceOpFuture,
            CollectiveAllReduceOpHandle, CollectiveAllToAllIntoBufferOpFuture,
            CollectiveAllToAllIntoBufferOpHandle, CollectiveAllToAllOpFuture,
            CollectiveAllToAllOpHandle, CollectiveBroadcastIntoBufferOpFuture,
            CollectiveBroadcastIntoBufferOpHandle, CollectiveBroadcastOpFuture,
            CollectiveBroadcastOpHandle, CollectiveGatherIntoBufferOpFuture,
            CollectiveGatherIntoBufferOpHandle, CollectiveGatherOpFuture, CollectiveGatherOpHandle,
            CollectiveReduceIntoBufferOpFuture, CollectiveReduceIntoBufferOpHandle,
            CollectiveReduceOpFuture, CollectiveReduceOpHandle,
            CollectiveReduceScatterIntoBufferOpFuture, CollectiveReduceScatterIntoBufferOpHandle,
            CollectiveReduceScatterOpFuture, CollectiveReduceScatterOpHandle,
            CollectiveScatterIntoBufferOpFuture, CollectiveScatterIntoBufferOpHandle,
            CollectiveScatterOpFuture, CollectiveScatterOpHandle, ManualCollectiveFuture, ReduceOp,
            RootOrLamellarBuffer, RootSrcOrLamellarBuffer, ScatterInput, local_reduce,
        },
    },
    lamellar_team::LamellarTeamRT,
    memregion::{CollTicket, MemoryRegion, SharedMemoryRegion},
};

// A region is a valid source for the Manual algorithms: they only need the position in the team, a barrier, a remote
// read and the local window, all of which the region has. The region handed to them is the whole allocation (see
// `SharedMemoryRegion::collective_ops`), so the indices they use are the absolute ones the native path also takes.
/// `base + index`, after checking that `index..index + count` lies inside the `len` local elements at `base`.
///
/// The collective helpers below go through this instead of a slice over the whole region: other PEs (and the
/// user's own RDMA) may be using the rest of the region while one range takes part in a collective, so only that
/// range may be borrowed.
fn range_ptr<T>(base: *mut T, len: usize, index: usize, count: usize) -> *mut T {
    let end = index
        .checked_add(count)
        .expect("collective range overflows usize");
    assert!(
        end <= len,
        "collective range {index}..{end} out of bounds (local length {len})"
    );
    base.wrapping_add(index)
}

/// Shared view of `count` elements at `ptr`.
///
/// # Safety
/// `ptr` must come from [`range_ptr`] for a live region, and nothing may write those elements while the view lives.
unsafe fn range_ref<'a, T>(ptr: *mut T, count: usize) -> &'a [T] {
    // SAFETY: `range_ptr` checked that the `count` elements lie in the local allocation, which is aligned for `T`
    // and initialised; the caller excludes writers.
    unsafe { std::slice::from_raw_parts(ptr.cast_const(), count) }
}

/// Exclusive view of `count` elements at `ptr`.
///
/// # Safety
/// `ptr` must come from [`range_ptr`] for a live region, and nothing else may read or write those elements while the
/// view lives.
unsafe fn range_mut<'a, T>(ptr: *mut T, count: usize) -> &'a mut [T] {
    // SAFETY: as `range_ref`, and the caller guarantees no other access to the range.
    unsafe { std::slice::from_raw_parts_mut(ptr, count) }
}

impl<T: Remote> SharedMemoryRegion<T> {
    fn local_range(&self, index: usize, count: usize) -> *mut T {
        // SAFETY: only the local address is taken; every dereference goes through `range_ref`/`range_mut`.
        let base = unsafe { self.as_mut_ptr() }.expect("the PE is in the region's team");
        range_ptr(base, self.len(), index, count)
    }
}

impl<T: Remote> ManualCollectiveSource<T> for SharedMemoryRegion<T> {
    // These use the runtime team directly (`rt_team`) and not `self.mr.team()`: that builds a user-facing team handle,
    // and dropping the handle of a sub-team tears the team down (a barrier and its removal from the parent), so
    // calling it from inside a collective hangs.
    fn my_pe(&self) -> usize {
        self.mr
            .inner()
            .rt_team()
            .team_pe_id()
            .expect("the PE is in the region's team")
    }
    fn num_pes(&self) -> usize {
        self.mr.inner().rt_team().num_pes()
    }
    fn world_pe(&self, team_pe: usize) -> usize {
        self.mr
            .inner()
            .rt_team()
            .arch
            .world_pe(team_pe)
            .expect("the PE is in the region's team")
    }
    async fn async_barrier(&self) {
        self.mr.inner().rt_team().async_barrier().await
    }
    fn read_local_data(&self, index: usize, count: usize) -> Vec<T> {
        let src = self.local_range(index, count);
        // SAFETY: the manual collective algorithms (`array/collective/algorithm.rs`) touch `index..index + count` on this PE only while no other PE reads or writes that range (partners read it after the round's sync signal or a barrier).
        unsafe { range_ref(src, count) }.to_vec()
    }
    fn store_to_local_data(&self, index: usize, count: usize, data: &[T]) {
        let dst = self.local_range(index, count);
        // SAFETY: the manual collective algorithms (`array/collective/algorithm.rs`) touch `index..index + count` on this PE only while no other PE reads or writes that range (partners read it after the round's sync signal or a barrier).
        unsafe { range_mut(dst, count) }.copy_from_slice(data);
    }
    async fn batch_load(&self, pe: usize, _num_pes: usize, start: usize, count: usize) -> Vec<T> {
        // `pe` is a rank in the region's team and the region's get addresses a world PE
        // SAFETY: the partner's range is read only after its sync signal / barrier, while it does not write it
        // (same algorithm argument as `read_local_data`, from the reader's side).
        unsafe { self.get_buffer(self.world_pe(pe), start, count).await }
    }
}

// The reduction itself is the one the native shared-memory backends use, which handles every integer and float type.
impl<T: Remote> ManualCollectiveUpdate<T> for SharedMemoryRegion<T> {
    fn update_local_data(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        let dst = self.local_range(index, count);
        // SAFETY: the manual collective algorithms (`array/collective/algorithm.rs`) touch `index..index + count` on this PE only while no other PE reads or writes that range (partners read it after the round's sync signal or a barrier).
        local_reduce(&op, unsafe { range_mut(dst, count) }, data);
    }
}
impl<T: Remote> ManualCollectiveUpdateBitwise<T> for SharedMemoryRegion<T> {
    fn update_local_data_bitwise(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.update_local_data(index, count, data, op)
    }
}
impl<T: Remote> ManualCollectiveUpdateComparison<T> for SharedMemoryRegion<T> {
    fn update_local_data_comparison(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.update_local_data(index, count, data, op)
    }
}

/// The source of the put/get algorithms for an `UnsafeArray`: its memory region (the whole allocation, so the indices are
/// the absolute ones the native path takes) and the runtime team it is distributed over. An array is not behind a `Darc`
/// the way a [`SharedMemoryRegion`] is, so it cannot be turned into one without a collective call; this has the same
/// handful of operations over the pieces the array does have.
pub(crate) struct ArrayRegionSource<T: Remote> {
    mr: MemoryRegion<T>,
    team: Darc<LamellarTeamRT>,
}

impl<T: Remote> Clone for ArrayRegionSource<T> {
    fn clone(&self) -> Self {
        Self {
            // SAFETY: same element type, so the new handle views the allocation exactly as `self.mr` does.
            mr: unsafe { self.mr.as_base::<T>() },
            team: self.team.clone(),
        }
    }
}

impl<T: Remote> ArrayRegionSource<T> {
    pub(crate) fn new(mr: MemoryRegion<T>, team: Darc<LamellarTeamRT>) -> Self {
        Self { mr, team }
    }
    // the runtime team, not the `Darc` around it: a method call on the `Darc` finds its own `LamellarEnv` and
    // `ActiveMessaging` methods before it dereferences to the team
    fn rt_team(&self) -> &LamellarTeamRT {
        &self.team
    }
    fn local_range(&self, index: usize, count: usize) -> *mut T {
        let base = self
            .mr
            .as_casted_mut_ptr::<T>()
            .expect("the array's region is local to this PE");
        let len = self.mr.local_len();
        range_ptr(base, len, index, count)
    }
}

impl<T: Remote> ManualCollectiveSource<T> for ArrayRegionSource<T> {
    fn my_pe(&self) -> usize {
        self.rt_team()
            .team_pe_id()
            .expect("the PE is in the array's team")
    }
    fn num_pes(&self) -> usize {
        self.rt_team().num_pes
    }
    fn world_pe(&self, team_pe: usize) -> usize {
        self.rt_team()
            .arch
            .world_pe(team_pe)
            .expect("the PE is in the array's team")
    }
    async fn async_barrier(&self) {
        self.rt_team().async_barrier().await
    }
    fn read_local_data(&self, index: usize, count: usize) -> Vec<T> {
        let src = self.local_range(index, count);
        // SAFETY: the manual collective algorithms (`array/collective/algorithm.rs`) touch `index..index + count` on this PE only while no other PE reads or writes that range (partners read it after the round's sync signal or a barrier).
        unsafe { range_ref(src, count) }.to_vec()
    }
    fn store_to_local_data(&self, index: usize, count: usize, data: &[T]) {
        let dst = self.local_range(index, count);
        // SAFETY: the manual collective algorithms (`array/collective/algorithm.rs`) touch `index..index + count` on this PE only while no other PE reads or writes that range (partners read it after the round's sync signal or a barrier).
        unsafe { range_mut(dst, count) }.copy_from_slice(data);
    }
    async fn batch_load(&self, pe: usize, _num_pes: usize, start: usize, count: usize) -> Vec<T> {
        // `pe` is a team PE of the array and the region's get addresses a world PE
        // SAFETY: the partner's range is read only after its sync signal / barrier, while it does not write it.
        unsafe {
            self.mr
                .get_buffer::<T>(self.world_pe(pe), start, count)
                .await
        }
    }
}

impl<T: Remote> ManualCollectiveUpdate<T> for ArrayRegionSource<T> {
    fn update_local_data(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        let dst = self.local_range(index, count);
        // SAFETY: the manual collective algorithms (`array/collective/algorithm.rs`) touch `index..index + count` on this PE only while no other PE reads or writes that range (partners read it after the round's sync signal or a barrier).
        local_reduce(&op, unsafe { range_mut(dst, count) }, data);
    }
}
impl<T: Remote> ManualCollectiveUpdateBitwise<T> for ArrayRegionSource<T> {
    fn update_local_data_bitwise(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.update_local_data(index, count, data, op)
    }
}
impl<T: Remote> ManualCollectiveUpdateComparison<T> for ArrayRegionSource<T> {
    fn update_local_data_comparison(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.update_local_data(index, count, data, op)
    }
}

/// What a [`RegionCollective`] runs the put/get algorithms over: a shared memory region or an array's region. A concrete
/// enum and not a type parameter, so the compiler can see that the algorithms' futures are `Send` (the trait's `async fn`s
/// say nothing about that for an unknown type).
pub(crate) enum CollSource<T: Remote> {
    Region(SharedMemoryRegion<T>),
    Array(ArrayRegionSource<T>),
}

impl<T: Remote> Clone for CollSource<T> {
    fn clone(&self) -> Self {
        match self {
            CollSource::Region(r) => CollSource::Region(r.clone()),
            CollSource::Array(a) => CollSource::Array(a.clone()),
        }
    }
}

impl<T: Remote> ManualCollectiveSource<T> for CollSource<T> {
    fn my_pe(&self) -> usize {
        match self {
            CollSource::Region(s) => ManualCollectiveSource::my_pe(s),
            CollSource::Array(s) => ManualCollectiveSource::my_pe(s),
        }
    }
    fn num_pes(&self) -> usize {
        match self {
            CollSource::Region(s) => ManualCollectiveSource::num_pes(s),
            CollSource::Array(s) => ManualCollectiveSource::num_pes(s),
        }
    }
    fn world_pe(&self, team_pe: usize) -> usize {
        match self {
            CollSource::Region(s) => ManualCollectiveSource::world_pe(s, team_pe),
            CollSource::Array(s) => ManualCollectiveSource::world_pe(s, team_pe),
        }
    }
    async fn async_barrier(&self) {
        match self {
            CollSource::Region(s) => ManualCollectiveSource::async_barrier(s).await,
            CollSource::Array(s) => ManualCollectiveSource::async_barrier(s).await,
        }
    }
    fn read_local_data(&self, index: usize, count: usize) -> Vec<T> {
        match self {
            CollSource::Region(s) => ManualCollectiveSource::read_local_data(s, index, count),
            CollSource::Array(s) => ManualCollectiveSource::read_local_data(s, index, count),
        }
    }
    fn store_to_local_data(&self, index: usize, count: usize, data: &[T]) {
        match self {
            CollSource::Region(s) => {
                ManualCollectiveSource::store_to_local_data(s, index, count, data)
            }
            CollSource::Array(s) => {
                ManualCollectiveSource::store_to_local_data(s, index, count, data)
            }
        }
    }
    async fn batch_load(&self, pe: usize, num_pes: usize, start: usize, count: usize) -> Vec<T> {
        match self {
            CollSource::Region(s) => {
                ManualCollectiveSource::batch_load(s, pe, num_pes, start, count).await
            }
            CollSource::Array(s) => {
                ManualCollectiveSource::batch_load(s, pe, num_pes, start, count).await
            }
        }
    }
}

impl<T: Remote> ManualCollectiveUpdate<T> for CollSource<T> {
    fn update_local_data(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        match self {
            CollSource::Region(s) => {
                ManualCollectiveUpdate::update_local_data(s, index, count, data, op)
            }
            CollSource::Array(s) => {
                ManualCollectiveUpdate::update_local_data(s, index, count, data, op)
            }
        }
    }
}
impl<T: Remote> ManualCollectiveUpdateBitwise<T> for CollSource<T> {
    fn update_local_data_bitwise(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.update_local_data(index, count, data, op)
    }
}
impl<T: Remote> ManualCollectiveUpdateComparison<T> for CollSource<T> {
    fn update_local_data_comparison(&self, index: usize, count: usize, data: &[T], op: ReduceOp) {
        self.update_local_data(index, count, data, op)
    }
}

// The algorithms are split by the kind of reduction, as the array ones are.
enum Family {
    Arithmetic,
    Bitwise,
    Comparison,
}

fn family(op: &ReduceOp) -> Family {
    match op {
        ReduceOp::Sum | ReduceOp::Prod => Family::Arithmetic,
        ReduceOp::BitOr | ReduceOp::BitXor | ReduceOp::BitAnd => Family::Bitwise,
        ReduceOp::Min | ReduceOp::Max => Family::Comparison,
    }
}

fn boxed<R, F: Future<Output = R> + Send + 'static>(
    future: F,
) -> Pin<Box<dyn Future<Output = R> + Send>> {
    Box::pin(future)
}

// What a Manual collective needs besides its arguments; taking it draws this call's ticket.
struct ManualCtx {
    sync_alloc: Arc<CommAlloc>,
    ticket: CollTicket,
}

// Calls a `do_*` algorithm on this region with the common leading arguments.
macro_rules! run {
    ($s:ident, $c:ident, $algorithm:ident, ($($arg:expr),*)) => {
        $algorithm(
            $s.region.clone(),
            $s.base.scheduler.clone(),
            $c.sync_alloc,
            $c.ticket,
            $($arg),*
        )
    };
}

// Picks the algorithm for the reduction family of `$op`.
macro_rules! run_family {
    ($s:ident, $c:ident, $op:expr, ($arith:ident, $bitwise:ident, $comparison:ident), ($($arg:expr),*)) => {
        match family(&$op) {
            Family::Arithmetic => boxed(run!($s, $c, $arith, ($($arg),*))),
            Family::Bitwise => boxed(run!($s, $c, $bitwise, ($($arg),*))),
            Family::Comparison => boxed(run!($s, $c, $comparison, ($($arg),*))),
        }
    };
}

// Wraps a Manual future in the handle the caller expects.
macro_rules! handle {
    ($s:ident, $handle:ident, $future:ident, $fut:expr) => {
        $handle {
            future: $future::Manual($s.manual($fut)),
        }
    };
}

/// The collectives of one shared memory region. Each method has the signature of the matching [`MemoryRegion`]
/// collective and calls it when the backend supports the operation natively.
pub(crate) struct RegionCollective<T: Remote> {
    // the region in the element type of the collective, for the native calls
    base: MemoryRegion<T>,
    // what the put/get algorithms read and write through; the whole allocation, with no sub-region offset
    region: CollSource<T>,
    // The element index, in this PE's allocation, where the window the collectives are named in begins: 0 for a
    // region or an array covering the whole allocation, and non-zero on the PEs where a sub-array starts part-way in.
    // The `index` arguments below count from the window start; everything underneath works on the whole allocation.
    shift: usize,
    // LI-08: the PEs hold different numbers of elements (an array whose length does not divide evenly), so a caller
    // that passes its own `num_elems_local()` as the length gives each PE a different one. The native gathers trust
    // that every PE passed the same length (each PE sized the result from its own and read that many elements from
    // every peer: short PEs lost elements, long PEs got padding); the put/get algorithms compare the lengths (H-14) and
    // panic on every PE instead, so the gathers take them for such an array.
    uneven_counts: bool,
}

impl<T: Remote> RegionCollective<T> {
    pub(crate) fn new(base: MemoryRegion<T>, region: SharedMemoryRegion<T>) -> Self {
        Self {
            base,
            region: CollSource::Region(region),
            shift: 0,
            uneven_counts: false,
        }
    }

    /// The collectives of an `UnsafeArray`, over the array's region and team.
    ///
    /// `shift` is where the array's window on this PE begins in the PE's allocation (see
    /// `UnsafeArrayInner::local_start_index_for_pe`); it is 0 unless the array is a sub-array.
    pub(crate) fn for_array(
        base: MemoryRegion<T>,
        source: ArrayRegionSource<T>,
        shift: usize,
    ) -> Self {
        Self {
            base,
            region: CollSource::Array(source),
            shift,
            uneven_counts: false,
        }
    }

    /// Marks the array's PEs as holding different numbers of elements (LI-08, see `uneven_counts`).
    pub(crate) fn with_uneven_counts(mut self, uneven_counts: bool) -> Self {
        self.uneven_counts = uneven_counts;
        self
    }

    // a window index as an index into this PE's whole allocation
    fn at(&self, index: usize) -> usize {
        self.shift + index
    }

    // `Some` when this operation should run as the put/get algorithms: the backend has no native implementation of
    // it for `T`, and the region has the sync allocation they need.
    //
    // LF-COLL2: also when the backend has it natively but prefers the put/get algorithm for `len` elements per PE on
    // this team (`CommInfo::collective_prefer_manual`; libfabric's ring all-gather and broadcast, large all-reduces).
    // `len` is the same on every PE of a collective, so every PE takes the same path.
    fn manual_ctx(&self, kind: CollectiveOpKind, len: usize) -> Option<ManualCtx> {
        self.manual_ctx_if(kind, len, true)
    }

    // `manual_ctx`, with the backend's preference (`collective_prefer_manual`) taken into account only when
    // `may_prefer`; otherwise the put/get algorithms run only where the backend has no native implementation.
    // `may_prefer` must be the same on every PE of the collective.
    fn manual_ctx_if(
        &self,
        kind: CollectiveOpKind,
        len: usize,
        may_prefer: bool,
    ) -> Option<ManualCtx> {
        let comm = self.base.rdma.comm();
        let prefer_manual = may_prefer
            && comm.collective_prefer_manual::<T>(
                &kind,
                len,
                ManualCollectiveSource::num_pes(&self.region),
            );
        if !prefer_manual && comm.collective_avail::<T>(kind) {
            return None;
        }
        let sync_alloc = self.base.get_collective_sync_alloc()?;
        Some(ManualCtx {
            sync_alloc,
            ticket: self.base.take_collective_ticket(),
        })
    }

    // `manual_ctx` for the gathers, whose PEs may pass different lengths: also `Some` for an array whose PEs hold
    // different numbers of elements, so the lengths are checked (LI-08).
    fn manual_ctx_gather(&self, kind: CollectiveOpKind, len: usize) -> Option<ManualCtx> {
        if self.uneven_counts
            && let Some(sync_alloc) = self.base.get_collective_sync_alloc()
        {
            return Some(ManualCtx {
                sync_alloc,
                ticket: self.base.take_collective_ticket(),
            });
        }
        self.manual_ctx(kind, len)
    }

    fn manual<R: Send + 'static>(
        &self,
        future: Pin<Box<dyn Future<Output = R> + Send>>,
    ) -> ManualCollectiveFuture<R> {
        ManualCollectiveFuture::new(future, &self.base.scheduler, self.base.counters.clone())
    }

    pub(crate) fn reduce_all(
        &self,
        index: usize,
        len: usize,
        op: ReduceOp,
    ) -> CollectiveAllReduceOpHandle<T> {
        let index = self.at(index);
        let Some(c) = self.manual_ctx(CollectiveOpKind::AllReduce(op.clone()), len) else {
            return self.base.reduce_all(index, len, op);
        };
        let fut = run_family!(
            self,
            c,
            op,
            (
                do_all_reduce,
                do_all_reduce_bitwise,
                do_all_reduce_comparison
            ),
            (index, len, op.clone())
        );
        handle!(
            self,
            CollectiveAllReduceOpHandle,
            CollectiveAllReduceOpFuture,
            fut
        )
    }

    pub(crate) fn reduce_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        op: ReduceOp,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        assert_reduce_buffer_len("all-reduce", len, buffer.len());
        let index = self.at(index);
        let Some(c) = self.manual_ctx(CollectiveOpKind::AllReduce(op.clone()), len) else {
            return self.base.reduce_all_into_buffer(index, len, op, buffer);
        };
        let fut = run_family!(
            self,
            c,
            op,
            (
                do_all_reduce_in_buffer,
                do_all_reduce_bitwise_in_buffer,
                do_all_reduce_comparison_in_buffer
            ),
            (index, len, op.clone(), buffer)
        );
        handle!(
            self,
            CollectiveAllReduceIntoBufferOpHandle,
            CollectiveAllReduceIntoBufferOpFuture,
            fut
        )
    }

    // The caller's buffer is not memory peers can read, so the algorithms stage it in the first `len` elements of the
    // region for the duration of the call and put the region's contents back afterwards (as the native ones do).
    pub(crate) fn reduce_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
        op: ReduceOp,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        // LF-COLL2: the backend's preference for the put/get algorithm does not apply here. That algorithm stages the
        // buffer in the first `len` elements of this PE's allocation and restores them afterwards, so it fails for a
        // buffer longer than the allocation and loses the result when the buffer is that memory (a buffer made from
        // this region); the native in-place all-reduce handles both. It runs only where the backend has no native one.
        let len = src_and_dst.len();
        let Some(c) = self.manual_ctx_if(CollectiveOpKind::AllReduce(op.clone()), len, false)
        else {
            return self.base.reduce_all_in_place(src_and_dst, op);
        };
        let fut = run_family!(
            self,
            c,
            op,
            (
                do_all_reduce_in_place,
                do_all_reduce_bitwise_in_place,
                do_all_reduce_comparison_in_place
            ),
            (op.clone(), src_and_dst)
        );
        handle!(
            self,
            CollectiveAllReduceInPlaceOpHandle,
            CollectiveAllReduceInPlaceOpFuture,
            fut
        )
    }

    pub(crate) fn reduce(
        &self,
        op: ReduceOp,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveReduceOpHandle<T> {
        let index = self.at(index);
        let Some(c) = self.manual_ctx(CollectiveOpKind::Reduce(op.clone()), len) else {
            return self.base.reduce(op, index, len, root_pe);
        };
        let fut = run_family!(
            self,
            c,
            op,
            (do_reduce, do_reduce_bitwise, do_reduce_comparison),
            (index, len, root_pe, op.clone())
        );
        handle!(
            self,
            CollectiveReduceOpHandle,
            CollectiveReduceOpFuture,
            fut
        )
    }

    pub(crate) fn reduce_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        op: ReduceOp,
        index: usize,
        len: usize,
        root_or_buffer: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        if let RootOrLamellarBuffer::Root(buffer) = &root_or_buffer {
            assert_reduce_buffer_len("reduce", len, buffer.len());
        }
        let index = self.at(index);
        let Some(c) = self.manual_ctx(CollectiveOpKind::Reduce(op.clone()), len) else {
            return self.base.reduce_into_buffer(op, index, len, root_or_buffer);
        };
        let fut = run_family!(
            self,
            c,
            op,
            (
                do_reduce_in_buffer,
                do_reduce_bitwise_in_buffer,
                do_reduce_comparison_in_buffer
            ),
            (index, len, op.clone(), root_or_buffer)
        );
        handle!(
            self,
            CollectiveReduceIntoBufferOpHandle,
            CollectiveReduceIntoBufferOpFuture,
            fut
        )
    }

    pub(crate) fn gather_all(&self, index: usize, len: usize) -> CollectiveAllGatherOpHandle<T> {
        let index = self.at(index);
        let Some(c) = self.manual_ctx_gather(CollectiveOpKind::AllGather, len) else {
            return self.base.gather_all(index, len);
        };
        let fut = boxed(run!(self, c, do_all_gather, (index, len)));
        handle!(
            self,
            CollectiveAllGatherOpHandle,
            CollectiveAllGatherOpFuture,
            fut
        )
    }

    pub(crate) fn gather_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllGatherIntoBufferOpHandle<T, B> {
        let index = self.at(index);
        let Some(c) = self.manual_ctx_gather(CollectiveOpKind::AllGather, len) else {
            return self.base.gather_all_into_buffer(index, len, buffer);
        };
        let fut = boxed(run!(self, c, do_all_gather_in_buffer, (index, len, buffer)));
        handle!(
            self,
            CollectiveAllGatherIntoBufferOpHandle,
            CollectiveAllGatherIntoBufferOpFuture,
            fut
        )
    }

    pub(crate) fn gather(
        &self,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveGatherOpHandle<T> {
        let index = self.at(index);
        let Some(c) = self.manual_ctx_gather(CollectiveOpKind::Gather, len) else {
            return self.base.gather(index, len, root_pe);
        };
        let fut = boxed(run!(self, c, do_gather, (index, len, root_pe)));
        handle!(
            self,
            CollectiveGatherOpHandle,
            CollectiveGatherOpFuture,
            fut
        )
    }

    pub(crate) fn gather_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        root_or_buffer: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveGatherIntoBufferOpHandle<T, B> {
        let index = self.at(index);
        let Some(c) = self.manual_ctx_gather(CollectiveOpKind::Gather, len) else {
            return self.base.gather_into_buffer(index, len, root_or_buffer);
        };
        let fut = boxed(run!(
            self,
            c,
            do_gather_in_buffer,
            (index, len, root_or_buffer)
        ));
        handle!(
            self,
            CollectiveGatherIntoBufferOpHandle,
            CollectiveGatherIntoBufferOpFuture,
            fut
        )
    }

    pub(crate) fn alltoall(&self, index: usize, len: usize) -> CollectiveAllToAllOpHandle<T> {
        let index = self.at(index);
        let Some(c) = self.manual_ctx(CollectiveOpKind::AllToAll, len) else {
            return self.base.alltoall(index, len);
        };
        let fut = boxed(run!(self, c, do_all_to_all, (index, len)));
        handle!(
            self,
            CollectiveAllToAllOpHandle,
            CollectiveAllToAllOpFuture,
            fut
        )
    }

    pub(crate) fn alltoall_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllToAllIntoBufferOpHandle<T, B> {
        let index = self.at(index);
        let Some(c) = self.manual_ctx(CollectiveOpKind::AllToAll, len) else {
            return self.base.alltoall_into_buffer(index, len, buffer);
        };
        let fut = boxed(run!(self, c, do_all_to_all_in_buffer, (index, len, buffer)));
        handle!(
            self,
            CollectiveAllToAllIntoBufferOpHandle,
            CollectiveAllToAllIntoBufferOpFuture,
            fut
        )
    }

    pub(crate) fn broadcast(
        &self,
        src_or_root_pe: BroadcastInput,
        len: usize,
    ) -> CollectiveBroadcastOpHandle<T> {
        let src_or_root_pe = match src_or_root_pe {
            BroadcastInput::Root(index) => BroadcastInput::Root(self.at(index)),
            not_root => not_root,
        };
        let Some(c) = self.manual_ctx(CollectiveOpKind::Broadcast, len) else {
            return self.base.broadcast(src_or_root_pe, len);
        };
        // the root passes the index of its data and is its own root; the others only name the root
        let (index, root) = match src_or_root_pe {
            BroadcastInput::Root(index) => (index, ManualCollectiveSource::my_pe(&self.region)),
            BroadcastInput::NotRoot(root) => (0, root),
        };
        let fut = boxed(run!(self, c, do_broadcast, (index, len, root)));
        handle!(
            self,
            CollectiveBroadcastOpHandle,
            CollectiveBroadcastOpFuture,
            fut
        )
    }

    pub(crate) fn broadcast_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        target: RootSrcOrLamellarBuffer<T, B>,
        len: usize,
    ) -> CollectiveBroadcastIntoBufferOpHandle<T, B> {
        let target = match target {
            RootSrcOrLamellarBuffer::Root(index) => RootSrcOrLamellarBuffer::Root(self.at(index)),
            not_root => not_root,
        };
        let Some(c) = self.manual_ctx(CollectiveOpKind::Broadcast, len) else {
            return self.base.broadcast_into_buffer(target, len);
        };
        let fut = boxed(run!(self, c, do_broadcast_in_buffer, (len, target)));
        handle!(
            self,
            CollectiveBroadcastIntoBufferOpHandle,
            CollectiveBroadcastIntoBufferOpFuture,
            fut
        )
    }

    pub(crate) fn scatter(
        &self,
        src_or_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterOpHandle<T> {
        let src_or_pe = match src_or_pe {
            ScatterInput::Root(index) => ScatterInput::Root(self.at(index)),
            not_root => not_root,
        };
        let Some(c) = self.manual_ctx(CollectiveOpKind::Scatter, len) else {
            return self.base.scatter(src_or_pe, len);
        };
        let (index, root) = match src_or_pe {
            ScatterInput::Root(index) => (index, ManualCollectiveSource::my_pe(&self.region)),
            ScatterInput::NotRoot(root) => (0, root),
        };
        let fut = boxed(run!(self, c, do_scatter, (index, len, root)));
        handle!(
            self,
            CollectiveScatterOpHandle,
            CollectiveScatterOpFuture,
            fut
        )
    }

    pub(crate) fn scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        result: LamellarBuffer<T, B>,
        src_or_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterIntoBufferOpHandle<T, B> {
        let src_or_pe = match src_or_pe {
            ScatterInput::Root(index) => ScatterInput::Root(self.at(index)),
            not_root => not_root,
        };
        let Some(c) = self.manual_ctx(CollectiveOpKind::Scatter, len) else {
            return self.base.scatter_into_buffer(result, src_or_pe, len);
        };
        let (index, root) = match src_or_pe {
            ScatterInput::Root(index) => (index, ManualCollectiveSource::my_pe(&self.region)),
            ScatterInput::NotRoot(root) => (0, root),
        };
        let fut = boxed(run!(
            self,
            c,
            do_scatter_in_buffer,
            (index, len, root, result)
        ));
        handle!(
            self,
            CollectiveScatterIntoBufferOpHandle,
            CollectiveScatterIntoBufferOpFuture,
            fut
        )
    }

    pub(crate) fn reduce_scatter(
        &self,
        op: ReduceOp,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        let index = self.at(index);
        let Some(c) = self.manual_ctx(CollectiveOpKind::ReduceScatter(op.clone()), len) else {
            return self.base.reduce_scatter(op, index, len);
        };
        let fut = run_family!(
            self,
            c,
            op,
            (
                do_reduce_scatter,
                do_reduce_scatter_bitwise,
                do_reduce_scatter_comparison
            ),
            (index, len, op.clone())
        );
        handle!(
            self,
            CollectiveReduceScatterOpHandle,
            CollectiveReduceScatterOpFuture,
            fut
        )
    }

    pub(crate) fn reduce_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        op: ReduceOp,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        let index = self.at(index);
        let Some(c) = self.manual_ctx(CollectiveOpKind::ReduceScatter(op.clone()), len) else {
            return self.base.reduce_scatter_into_buffer(op, index, len, buffer);
        };
        let fut = run_family!(
            self,
            c,
            op,
            (
                do_reduce_scatter_in_buffer,
                do_reduce_scatter_bitwise_in_buffer,
                do_reduce_scatter_comparison_in_buffer
            ),
            (index, len, op.clone(), buffer)
        );
        handle!(
            self,
            CollectiveReduceScatterIntoBufferOpHandle,
            CollectiveReduceScatterIntoBufferOpFuture,
            fut
        )
    }
}
