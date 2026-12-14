pub(crate) mod algorithm;
pub(crate) mod atomic_collectives;
pub(crate) mod broadcast_handle;
pub(crate) mod gather_handle;
pub(crate) mod reduce_handle;
pub(crate) mod reduce_scatter_handle;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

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

/// Tracks the collectives issued through one `GlobalLockCollectiveMutLocalData` guard that have started (been
/// spawned, blocked on or polled) and not yet finished on this PE (BE-GLC1). The guard's `Deref`/`DerefMut` check
/// `pending` and panic while it is nonzero, because the running collective (and, through RDMA, its peers) reads or
/// writes the same local elements.
#[derive(Debug, Default)]
pub(crate) struct CollectiveActivity {
    pending: AtomicUsize,
    // Names of the running collectives, for the panic message only (never touched on the guard's fast path).
    names: Mutex<Vec<&'static str>>,
}

impl CollectiveActivity {
    /// Panics if a collective issued through the guard is running. `access` names the guard operation.
    #[inline]
    pub(crate) fn check_idle(&self, access: &str) {
        if self.pending.load(Ordering::Acquire) != 0 {
            self.pending_panic(access);
        }
    }

    #[cold]
    #[inline(never)]
    fn pending_panic(&self, access: &str) -> ! {
        let names = self
            .names
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", ");
        panic!(
            "GlobalLockCollectiveMutLocalData::{access}: the local data was accessed while the collective {names} \
             issued through this guard is still running; the collective reads or writes these elements. Finish it \
             first (`.await` or `.block()` its handle, or await the task returned by `.spawn()`), or drop its handle \
             if it was never spawned, then access the guard again (BE-GLC1)"
        );
    }
}

// Marks one started collective as running until it is dropped.
struct RunningCollective {
    activity: Arc<CollectiveActivity>,
    name: &'static str,
}

impl RunningCollective {
    fn new(activity: Arc<CollectiveActivity>, name: &'static str) -> Self {
        activity
            .names
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(name);
        activity.pending.fetch_add(1, Ordering::AcqRel);
        Self { activity, name }
    }
}

impl Drop for RunningCollective {
    fn drop(&mut self) {
        self.activity.pending.fetch_sub(1, Ordering::AcqRel);
        let mut names = self
            .activity
            .names
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(i) = names.iter().position(|n| *n == self.name) {
            names.swap_remove(i);
        }
    }
}

/// A shared clone of a `GlobalLockCollectiveMutLocalData`'s collective write guard, carried by the collective
/// handles that guard creates. The global lock is released only when the last clone drops, so a collective issued
/// through the guard keeps the lock held until it completes, even if the caller drops the guard binding first.
///
/// Every `ArrayCollective*Handle` has an `Option` of this; it is `None` for all array types except `GlobalLockArray`.
/// The handle drops it when its future returns `Ready`, after `block()` returns, or, for `spawn()`, when the spawned
/// operation's task completes (see [`CollectiveLockKeepalive::hold_until`]).
///
/// It also marks the collective as running in the guard's [`CollectiveActivity`] from the moment the handle is
/// started ([`CollectiveLockKeepalive::mark_started`]) until the keepalive drops. A handle that was created but not
/// yet started does not count: the collective has not touched the local data yet.
pub(crate) struct CollectiveLockKeepalive {
    // Held only for its `Drop`: the lock is released when the last clone goes.
    _guard: Arc<GlobalRwDarcCollectiveWriteGuard<()>>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    activity: Arc<CollectiveActivity>,
    name: &'static str,
    running: Option<RunningCollective>,
}

impl CollectiveLockKeepalive {
    pub(crate) fn new(
        guard: Arc<GlobalRwDarcCollectiveWriteGuard<()>>,
        scheduler: Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        activity: Arc<CollectiveActivity>,
        name: &'static str,
    ) -> Self {
        Self {
            _guard: guard,
            scheduler,
            counters,
            activity,
            name,
            running: None,
        }
    }

    /// Marks the handle's collective as running (idempotent). Called by the handle's `spawn`, `block` and `poll`
    /// before the collective is started, so that the guard's `Deref`/`DerefMut` panic until the keepalive drops.
    pub(crate) fn mark_started(keepalive: &mut Option<Self>) {
        if let Some(k) = keepalive
            && k.running.is_none()
        {
            k.running = Some(RunningCollective::new(k.activity.clone(), k.name));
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
                        drop(keepalive);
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
