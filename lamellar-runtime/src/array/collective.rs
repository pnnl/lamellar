pub(crate) mod algorithm;
pub(crate) mod atomic_collectives;
pub(crate) mod broadcast_handle;
pub(crate) mod gather_handle;
pub(crate) mod reduce_handle;
pub(crate) mod reduce_scatter_handle;

use std::sync::Arc;

use crate::{
    AsLamellarBuffer, Dist, LamellarTask, active_messaging::AMCounters,
    darc::global_rw_darc::GlobalRwDarcCollectiveWriteGuard, scheduler::Scheduler,
};
use broadcast_handle::{
    ArrayCollectiveAllToAllHandle, ArrayCollectiveAllToAllIntoBufferHandle,
    ArrayCollectiveBroadcastHandle, ArrayCollectiveBroadcastIntoBufferHandle,
    ArrayCollectiveScatterHandle, ArrayCollectiveScatterIntoBufferHandle,
};
use gather_handle::{
    ArrayCollectiveAllGatherHandle, ArrayCollectiveAllGatherIntoBufferHandle,
    ArrayCollectiveGatherHandle, ArrayCollectiveGatherIntoBufferHandle,
};
use reduce_handle::{
    ArrayCollectiveAllReduceHandle, ArrayCollectiveAllReduceInPlaceHandle,
    ArrayCollectiveAllReduceIntoBufferHandle, ArrayCollectiveReduceHandle,
    ArrayCollectiveReduceIntoBufferHandle,
};
use reduce_scatter_handle::{
    ArrayCollectiveReduceScatterHandle, ArrayCollectiveReduceScatterIntoBufferHandle,
};

/// A shared clone of a `GlobalLockCollectiveMutLocalData`'s collective write guard, carried by the collective
/// handles that guard creates. The global lock is released only when the last clone drops, so a collective issued
/// through the guard keeps the lock held until it completes, even if the caller drops the guard binding first.
///
/// Every `ArrayCollective*Handle` has an `Option` of this; it is `None` for all array types except `GlobalLockArray`.
/// The handle drops it when its future returns `Ready`, after `block()` returns, or, for `spawn()`, when the spawned
/// operation's task completes (see [`CollectiveLockKeepalive::hold_until`]).
#[derive(Clone)]
pub(crate) struct CollectiveLockKeepalive {
    guard: Arc<GlobalRwDarcCollectiveWriteGuard<()>>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
}

impl CollectiveLockKeepalive {
    pub(crate) fn new(
        guard: Arc<GlobalRwDarcCollectiveWriteGuard<()>>,
        scheduler: Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
    ) -> Self {
        Self {
            guard,
            scheduler,
            counters,
        }
    }

    /// Returns a task that completes with `task` and only then drops `keepalive`. With `None` this is `task` itself.
    /// `task` has already been spawned (and for native backends, initiated on the calling thread) before this is
    /// called, so the order in which collectives are issued is unchanged; the extra task only owns the guard.
    pub(crate) fn hold_until<R: Send + 'static>(
        keepalive: Option<Self>,
        task: LamellarTask<R>,
    ) -> LamellarTask<R> {
        match keepalive {
            None => task,
            Some(keepalive) => {
                let scheduler = keepalive.scheduler.clone();
                let counters = keepalive.counters.clone();
                scheduler.spawn_task(
                    async move {
                        let res = task.await;
                        drop(keepalive.guard);
                        res
                    },
                    counters,
                )
            }
        }
    }
}

/// Lets `GlobalLockCollectiveMutLocalData` attach its keepalive to a handle returned by the underlying
/// `UnsafeArray` collective.
pub(crate) trait HoldsCollectiveLock {
    fn set_lock_keepalive(&mut self, keepalive: CollectiveLockKeepalive);
}

macro_rules! impl_holds_collective_lock {
    (plain: [$($plain:ty),+ $(,)?], buffered: [$($buf:ty),+ $(,)?] $(,)?) => {
        $(
            impl<T: Dist> HoldsCollectiveLock for $plain {
                fn set_lock_keepalive(&mut self, keepalive: CollectiveLockKeepalive) {
                    self.lock_keepalive = Some(keepalive);
                }
            }
        )+
        $(
            impl<T: Dist, B: AsLamellarBuffer<T>> HoldsCollectiveLock for $buf {
                fn set_lock_keepalive(&mut self, keepalive: CollectiveLockKeepalive) {
                    self.lock_keepalive = Some(keepalive);
                }
            }
        )+
    };
}

impl_holds_collective_lock!(
    plain: [
        ArrayCollectiveAllGatherHandle<T>,
        ArrayCollectiveGatherHandle<T>,
        ArrayCollectiveAllToAllHandle<T>,
        ArrayCollectiveBroadcastHandle<T>,
        ArrayCollectiveScatterHandle<T>,
        ArrayCollectiveAllReduceHandle<T>,
        ArrayCollectiveReduceHandle<T>,
        ArrayCollectiveReduceScatterHandle<T>,
    ],
    buffered: [
        ArrayCollectiveAllGatherIntoBufferHandle<T, B>,
        ArrayCollectiveGatherIntoBufferHandle<T, B>,
        ArrayCollectiveAllToAllIntoBufferHandle<T, B>,
        ArrayCollectiveBroadcastIntoBufferHandle<T, B>,
        ArrayCollectiveScatterIntoBufferHandle<T, B>,
        ArrayCollectiveAllReduceIntoBufferHandle<T, B>,
        ArrayCollectiveAllReduceInPlaceHandle<T, B>,
        ArrayCollectiveReduceIntoBufferHandle<T, B>,
        ArrayCollectiveReduceScatterIntoBufferHandle<T, B>,
    ],
);
