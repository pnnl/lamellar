use super::already_completed;
#[cfg(feature = "enable-libfabric-basic")]
use crate::lamellae::libfabric_basic_lamellae::collective::{
    LibfabricBasicCollectiveAllGatherFuture, LibfabricBasicCollectiveAllGatherIntoBufferFuture,
    LibfabricBasicCollectiveAllReduceFuture, LibfabricBasicCollectiveAllReduceInPlaceFuture,
    LibfabricBasicCollectiveAllReduceIntoBufferFuture, LibfabricBasicCollectiveAllToAllFuture,
    LibfabricBasicCollectiveAllToAllIntoBufferFuture, LibfabricBasicCollectiveBroadcastFuture,
    LibfabricBasicCollectiveBroadcastIntoBufferFuture, LibfabricBasicCollectiveGatherFuture,
    LibfabricBasicCollectiveGatherIntoBufferFuture, LibfabricBasicCollectiveReduceFuture,
    LibfabricBasicCollectiveReduceIntoBufferFuture, LibfabricBasicCollectiveReduceScatterFuture,
    LibfabricBasicCollectiveReduceScatterIntoBufferFuture, LibfabricBasicCollectiveScatterFuture,
    LibfabricBasicCollectiveScatterIntoBufferFuture,
};
#[cfg(feature = "enable-libfabric")]
use crate::lamellae::libfabric_lamellae::collective::{
    LibfabricCollectiveAllGatherFuture, LibfabricCollectiveAllGatherIntoBufferFuture,
    LibfabricCollectiveAllReduceFuture, LibfabricCollectiveAllReduceInPlaceFuture,
    LibfabricCollectiveAllReduceIntoBufferFuture, LibfabricCollectiveAllToAllFuture,
    LibfabricCollectiveAllToAllIntoBufferFuture, LibfabricCollectiveBroadcastFuture,
    LibfabricCollectiveBroadcastIntoBufferFuture, LibfabricCollectiveGatherFuture,
    LibfabricCollectiveGatherIntoBufferFuture, LibfabricCollectiveReduceFuture,
    LibfabricCollectiveReduceIntoBufferFuture, LibfabricCollectiveReduceScatterFuture,
    LibfabricCollectiveReduceScatterIntoBufferFuture, LibfabricCollectiveScatterFuture,
    LibfabricCollectiveScatterIntoBufferFuture,
};
#[cfg(feature = "enable-libfabric-safe-basic")]
use crate::lamellae::libfabric_safe_basic_lamellae::collective::{
    LibfabricSafeBasicCollectiveAllGatherFuture,
    LibfabricSafeBasicCollectiveAllGatherIntoBufferFuture,
    LibfabricSafeBasicCollectiveAllReduceFuture,
    LibfabricSafeBasicCollectiveAllReduceInPlaceFuture,
    LibfabricSafeBasicCollectiveAllReduceIntoBufferFuture,
    LibfabricSafeBasicCollectiveAllToAllFuture,
    LibfabricSafeBasicCollectiveAllToAllIntoBufferFuture,
    LibfabricSafeBasicCollectiveBroadcastFuture,
    LibfabricSafeBasicCollectiveBroadcastIntoBufferFuture,
    LibfabricSafeBasicCollectiveGatherFuture, LibfabricSafeBasicCollectiveGatherIntoBufferFuture,
    LibfabricSafeBasicCollectiveReduceFuture, LibfabricSafeBasicCollectiveReduceIntoBufferFuture,
    LibfabricSafeBasicCollectiveReduceScatterFuture,
    LibfabricSafeBasicCollectiveReduceScatterIntoBufferFuture,
    LibfabricSafeBasicCollectiveScatterFuture, LibfabricSafeBasicCollectiveScatterIntoBufferFuture,
};
#[cfg(feature = "enable-rofi-c")]
use crate::lamellae::rofi_c_lamellae::collective::RofiCCollectiveFuture;
use crate::{
    AsLamellarBuffer, LamellarBuffer, LamellarTask, Remote, active_messaging::AMCounters,
    scheduler::Scheduler,
};

#[cfg(feature = "enable-ucx-basic")]
use crate::lamellae::ucx_basic_lamellae::collective::{
    UcxBasicCollectiveAllGatherFuture, UcxBasicCollectiveAllGatherIntoBufferFuture,
    UcxBasicCollectiveAllReduceFuture, UcxBasicCollectiveAllReduceInPlaceFuture,
    UcxBasicCollectiveAllReduceIntoBufferFuture, UcxBasicCollectiveAllToAllFuture,
    UcxBasicCollectiveAllToAllIntoBufferFuture, UcxBasicCollectiveBroadcastFuture,
    UcxBasicCollectiveBroadcastIntoBufferFuture, UcxBasicCollectiveGatherFuture,
    UcxBasicCollectiveGatherIntoBufferFuture, UcxBasicCollectiveReduceFuture,
    UcxBasicCollectiveReduceIntoBufferFuture, UcxBasicCollectiveReduceScatterFuture,
    UcxBasicCollectiveReduceScatterIntoBufferFuture, UcxBasicCollectiveScatterFuture,
    UcxBasicCollectiveScatterIntoBufferFuture,
};
#[cfg(feature = "enable-ucx")]
use crate::lamellae::ucx_lamellae::collective::{
    UcxCollectiveAllGatherFuture, UcxCollectiveAllGatherIntoBufferFuture,
    UcxCollectiveAllReduceFuture, UcxCollectiveAllReduceInPlaceFuture,
    UcxCollectiveAllReduceIntoBufferFuture, UcxCollectiveAllToAllFuture,
    UcxCollectiveAllToAllIntoBufferFuture, UcxCollectiveBroadcastFuture,
    UcxCollectiveBroadcastIntoBufferFuture, UcxCollectiveGatherFuture,
    UcxCollectiveGatherIntoBufferFuture, UcxCollectiveReduceFuture,
    UcxCollectiveReduceIntoBufferFuture, UcxCollectiveReduceScatterFuture,
    UcxCollectiveReduceScatterIntoBufferFuture, UcxCollectiveScatterFuture,
    UcxCollectiveScatterIntoBufferFuture,
};

use crate::lamellae::shmem_dist_emu_lamellae::collective::{
    ShmemDistEmuCollectiveAllGatherFuture, ShmemDistEmuCollectiveAllGatherIntoBufferFuture,
    ShmemDistEmuCollectiveAllReduceFuture, ShmemDistEmuCollectiveAllReduceInPlaceFuture,
    ShmemDistEmuCollectiveAllReduceIntoBufferFuture, ShmemDistEmuCollectiveAllToAllFuture,
    ShmemDistEmuCollectiveAllToAllIntoBufferFuture, ShmemDistEmuCollectiveBroadcastFuture,
    ShmemDistEmuCollectiveBroadcastIntoBufferFuture, ShmemDistEmuCollectiveGatherFuture,
    ShmemDistEmuCollectiveGatherIntoBufferFuture, ShmemDistEmuCollectiveReduceFuture,
    ShmemDistEmuCollectiveReduceIntoBufferFuture, ShmemDistEmuCollectiveReduceScatterFuture,
    ShmemDistEmuCollectiveReduceScatterIntoBufferFuture, ShmemDistEmuCollectiveScatterFuture,
    ShmemDistEmuCollectiveScatterIntoBufferFuture,
};

use crate::lamellae::shmem_lamellae::collective::{
    ShmemCollectiveAllGatherFuture, ShmemCollectiveAllGatherIntoBufferFuture,
    ShmemCollectiveAllReduceFuture, ShmemCollectiveAllReduceInPlaceFuture,
    ShmemCollectiveAllReduceIntoBufferFuture, ShmemCollectiveAllToAllFuture,
    ShmemCollectiveAllToAllIntoBufferFuture, ShmemCollectiveBroadcastFuture,
    ShmemCollectiveBroadcastIntoBufferFuture, ShmemCollectiveGatherFuture,
    ShmemCollectiveGatherIntoBufferFuture, ShmemCollectiveReduceFuture,
    ShmemCollectiveReduceIntoBufferFuture, ShmemCollectiveReduceScatterFuture,
    ShmemCollectiveReduceScatterIntoBufferFuture, ShmemCollectiveScatterFuture,
    ShmemCollectiveScatterIntoBufferFuture,
};

use crate::lamellae::local_lamellae::collective::{
    LocalCollectiveAllGatherFuture, LocalCollectiveAllGatherIntoBufferFuture,
    LocalCollectiveAllReduceFuture, LocalCollectiveAllReduceInPlaceFuture,
    LocalCollectiveAllReduceIntoBufferFuture, LocalCollectiveAllToAllFuture,
    LocalCollectiveAllToAllIntoBufferFuture, LocalCollectiveBroadcastFuture,
    LocalCollectiveBroadcastIntoBufferFuture, LocalCollectiveGatherFuture,
    LocalCollectiveGatherIntoBufferFuture, LocalCollectiveReduceFuture,
    LocalCollectiveReduceIntoBufferFuture, LocalCollectiveReduceScatterFuture,
    LocalCollectiveReduceScatterIntoBufferFuture, LocalCollectiveScatterFuture,
    LocalCollectiveScatterIntoBufferFuture,
};

use pin_project::pin_project;
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

/// The put/get ("Manual") implementation of a collective, for allocations whose backend has no native one (e.g.
/// `rofi_c`) or does not support the element type. It is the `Manual` variant of every `Collective*OpFuture` below.
/// The wrapped future is one of the `do_*` algorithms in `array/collective/algorithm.rs`.
#[pin_project]
pub(crate) struct ManualCollectiveFuture<R: Send + 'static> {
    #[pin]
    future: Pin<Box<dyn Future<Output = R> + Send>>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
}

impl<R: Send + 'static> ManualCollectiveFuture<R> {
    pub(crate) fn new(
        future: impl Future<Output = R> + Send + 'static,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
    ) -> Self {
        Self {
            future: Box::pin(future),
            scheduler: scheduler.clone(),
            counters,
        }
    }

    pub(crate) fn block(self) -> R {
        self.scheduler.clone().block_on(self)
    }

    pub(crate) fn spawn(self) -> LamellarTask<R> {
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

impl<R: Send + 'static> Future for ManualCollectiveFuture<R> {
    type Output = R;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<R> {
        self.project().future.poll(cx)
    }
}

#[must_use = " CollectiveAllReduceOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveAllReduceOpHandle<T: Remote> {
    #[pin]
    pub(crate) future: CollectiveAllReduceOpFuture<T>,
}

#[pin_project(project = CollectiveAllReduceOpFutureProj)]
pub(crate) enum CollectiveAllReduceOpFuture<T: Remote> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveAllReduceFuture<T>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveAllReduceFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveAllReduceFuture<T>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveAllReduceFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveAllReduceFuture<T>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveAllReduceFuture<T>),
    Shmem(#[pin] ShmemCollectiveAllReduceFuture<T>),
    Manual(#[pin] ManualCollectiveFuture<Vec<T>>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<Vec<T>>),
    Local(#[pin] LocalCollectiveAllReduceFuture<T>),
    _Phantom(std::marker::PhantomData<T>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote> CollectiveAllReduceOpHandle<T> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) -> Vec<T> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllReduceOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllReduceOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllReduceOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllReduceOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllReduceOpFuture::Ucx(f) => f.block(),
            CollectiveAllReduceOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveAllReduceOpFuture::Shmem(f) => f.block(),
            CollectiveAllReduceOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllReduceOpFuture::RofiC(f) => f.block(),
            CollectiveAllReduceOpFuture::Local(f) => f.block(),
            CollectiveAllReduceOpFuture::Done => already_completed("CollectiveAllReduceOpHandle"),
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<Vec<T>> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllReduceOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllReduceOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllReduceOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllReduceOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllReduceOpFuture::Ucx(f) => f.spawn(),
            CollectiveAllReduceOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveAllReduceOpFuture::Shmem(f) => f.spawn(),
            CollectiveAllReduceOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllReduceOpFuture::RofiC(f) => f.spawn(),
            CollectiveAllReduceOpFuture::Local(f) => f.spawn(),
            CollectiveAllReduceOpFuture::Done => already_completed("CollectiveAllReduceOpHandle"),
            _ => unreachable!(),
        }
    }
}

impl<T: Remote> Future for CollectiveAllReduceOpHandle<T> {
    type Output = Vec<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllReduceOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllReduceOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllReduceOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllReduceOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllReduceOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveAllReduceOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveAllReduceOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveAllReduceOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllReduceOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveAllReduceOpFutureProj::Local(f) => f.poll(cx),
            CollectiveAllReduceOpFutureProj::Done => {
                already_completed("CollectiveAllReduceOpHandle")
            }
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveAllReduceOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveAllReduceIntoBufferOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveAllReduceIntoBufferOpHandle<T: Remote, B: AsLamellarBuffer<T>> {
    #[pin]
    pub(crate) future: CollectiveAllReduceIntoBufferOpFuture<T, B>,
}

#[pin_project(project = CollectiveAllReduceIntoBufferOpFutureProj)]
pub(crate) enum CollectiveAllReduceIntoBufferOpFuture<T: Remote, B: AsLamellarBuffer<T>> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveAllReduceIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveAllReduceIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveAllReduceIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveAllReduceIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveAllReduceIntoBufferFuture<T, B>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveAllReduceIntoBufferFuture<T, B>),
    Shmem(#[pin] ShmemCollectiveAllReduceIntoBufferFuture<T, B>),
    Manual(#[pin] ManualCollectiveFuture<()>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<()>),
    Local(#[pin] LocalCollectiveAllReduceIntoBufferFuture<T, B>),
    _Phantom(std::marker::PhantomData<(T, B)>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote, B: AsLamellarBuffer<T>> CollectiveAllReduceIntoBufferOpHandle<T, B> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllReduceIntoBufferOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllReduceIntoBufferOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllReduceIntoBufferOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllReduceIntoBufferOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllReduceIntoBufferOpFuture::Ucx(f) => f.block(),
            CollectiveAllReduceIntoBufferOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveAllReduceIntoBufferOpFuture::Shmem(f) => f.block(),
            CollectiveAllReduceIntoBufferOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllReduceIntoBufferOpFuture::RofiC(f) => f.block(),
            CollectiveAllReduceIntoBufferOpFuture::Local(f) => f.block(),
            CollectiveAllReduceIntoBufferOpFuture::Done => {
                already_completed("CollectiveAllReduceIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<()> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllReduceIntoBufferOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllReduceIntoBufferOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllReduceIntoBufferOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllReduceIntoBufferOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllReduceIntoBufferOpFuture::Ucx(f) => f.spawn(),
            CollectiveAllReduceIntoBufferOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveAllReduceIntoBufferOpFuture::Shmem(f) => f.spawn(),
            CollectiveAllReduceIntoBufferOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllReduceIntoBufferOpFuture::RofiC(f) => f.spawn(),
            CollectiveAllReduceIntoBufferOpFuture::Local(f) => f.spawn(),
            CollectiveAllReduceIntoBufferOpFuture::Done => {
                already_completed("CollectiveAllReduceIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for CollectiveAllReduceIntoBufferOpHandle<T, B> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllReduceIntoBufferOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllReduceIntoBufferOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllReduceIntoBufferOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllReduceIntoBufferOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllReduceIntoBufferOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveAllReduceIntoBufferOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveAllReduceIntoBufferOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveAllReduceIntoBufferOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllReduceIntoBufferOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveAllReduceIntoBufferOpFutureProj::Local(f) => f.poll(cx),
            CollectiveAllReduceIntoBufferOpFutureProj::Done => {
                already_completed("CollectiveAllReduceIntoBufferOpHandle")
            }
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveAllReduceIntoBufferOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveAllReduceInPlaceOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveAllReduceInPlaceOpHandle<T: Remote, B: AsLamellarBuffer<T>> {
    #[pin]
    pub(crate) future: CollectiveAllReduceInPlaceOpFuture<T, B>,
}

#[pin_project(project = CollectiveAllReduceInPlaceOpFutureProj)]
pub(crate) enum CollectiveAllReduceInPlaceOpFuture<T: Remote, B: AsLamellarBuffer<T>> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveAllReduceInPlaceFuture<T, B>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveAllReduceInPlaceFuture<T, B>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveAllReduceInPlaceFuture<T, B>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveAllReduceInPlaceFuture<T, B>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveAllReduceInPlaceFuture<T, B>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveAllReduceInPlaceFuture<T, B>),
    Shmem(#[pin] ShmemCollectiveAllReduceInPlaceFuture<T, B>),
    Manual(#[pin] ManualCollectiveFuture<()>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<()>),
    Local(#[pin] LocalCollectiveAllReduceInPlaceFuture<T, B>),
    _Phantom(std::marker::PhantomData<(T, B)>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote, B: AsLamellarBuffer<T>> CollectiveAllReduceInPlaceOpHandle<T, B> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllReduceInPlaceOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllReduceInPlaceOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllReduceInPlaceOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllReduceInPlaceOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllReduceInPlaceOpFuture::Ucx(f) => f.block(),
            CollectiveAllReduceInPlaceOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveAllReduceInPlaceOpFuture::Shmem(f) => f.block(),
            CollectiveAllReduceInPlaceOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllReduceInPlaceOpFuture::RofiC(f) => f.block(),
            CollectiveAllReduceInPlaceOpFuture::Local(f) => f.block(),
            CollectiveAllReduceInPlaceOpFuture::Done => {
                already_completed("CollectiveAllReduceInPlaceOpHandle")
            }
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<()> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllReduceInPlaceOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllReduceInPlaceOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllReduceInPlaceOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllReduceInPlaceOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllReduceInPlaceOpFuture::Ucx(f) => f.spawn(),
            CollectiveAllReduceInPlaceOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveAllReduceInPlaceOpFuture::Shmem(f) => f.spawn(),
            CollectiveAllReduceInPlaceOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllReduceInPlaceOpFuture::RofiC(f) => f.spawn(),
            CollectiveAllReduceInPlaceOpFuture::Local(f) => f.spawn(),
            CollectiveAllReduceInPlaceOpFuture::Done => {
                already_completed("CollectiveAllReduceInPlaceOpHandle")
            }
            _ => unreachable!(),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for CollectiveAllReduceInPlaceOpHandle<T, B> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllReduceInPlaceOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllReduceInPlaceOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllReduceInPlaceOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllReduceInPlaceOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllReduceInPlaceOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveAllReduceInPlaceOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveAllReduceInPlaceOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveAllReduceInPlaceOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllReduceInPlaceOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveAllReduceInPlaceOpFutureProj::Local(f) => f.poll(cx),
            CollectiveAllReduceInPlaceOpFutureProj::Done => {
                already_completed("CollectiveAllReduceInPlaceOpHandle")
            }
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveAllReduceInPlaceOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveReduceOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveReduceOpHandle<T: Remote> {
    #[pin]
    pub(crate) future: CollectiveReduceOpFuture<T>,
}

#[pin_project(project = CollectiveReduceOpFutureProj)]
pub(crate) enum CollectiveReduceOpFuture<T: Remote> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveReduceFuture<T>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveReduceFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveReduceFuture<T>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveReduceFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveReduceFuture<T>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveReduceFuture<T>),
    Shmem(#[pin] ShmemCollectiveReduceFuture<T>),
    Manual(#[pin] ManualCollectiveFuture<Option<Vec<T>>>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<Option<Vec<T>>>),
    Local(#[pin] LocalCollectiveReduceFuture<T>),
    _Phantom(std::marker::PhantomData<T>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote> CollectiveReduceOpHandle<T> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) -> Option<Vec<T>> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveReduceOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveReduceOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveReduceOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveReduceOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveReduceOpFuture::Ucx(f) => f.block(),
            CollectiveReduceOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveReduceOpFuture::Shmem(f) => f.block(),
            CollectiveReduceOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveReduceOpFuture::RofiC(f) => f.block(),
            CollectiveReduceOpFuture::Local(f) => f.block(),
            CollectiveReduceOpFuture::Done => already_completed("CollectiveReduceOpHandle"),
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<Option<Vec<T>>> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveReduceOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveReduceOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveReduceOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveReduceOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveReduceOpFuture::Ucx(f) => f.spawn(),
            CollectiveReduceOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveReduceOpFuture::Shmem(f) => f.spawn(),
            CollectiveReduceOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveReduceOpFuture::RofiC(f) => f.spawn(),
            CollectiveReduceOpFuture::Local(f) => f.spawn(),
            CollectiveReduceOpFuture::Done => already_completed("CollectiveReduceOpHandle"),
            _ => unreachable!(),
        }
    }
}

impl<T: Remote> Future for CollectiveReduceOpHandle<T> {
    type Output = Option<Vec<T>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveReduceOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveReduceOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveReduceOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveReduceOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveReduceOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveReduceOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveReduceOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveReduceOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveReduceOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveReduceOpFutureProj::Local(f) => f.poll(cx),
            CollectiveReduceOpFutureProj::Done => already_completed("CollectiveReduceOpHandle"),
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveReduceOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveReduceIntoBufferOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveReduceIntoBufferOpHandle<T: Remote, B: AsLamellarBuffer<T>> {
    #[pin]
    pub(crate) future: CollectiveReduceIntoBufferOpFuture<T, B>,
}

#[pin_project(project = CollectiveReduceIntoBufferOpFutureProj)]
pub(crate) enum CollectiveReduceIntoBufferOpFuture<T: Remote, B: AsLamellarBuffer<T>> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveReduceIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveReduceIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveReduceIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveReduceIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveReduceIntoBufferFuture<T, B>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveReduceIntoBufferFuture<T, B>),
    Shmem(#[pin] ShmemCollectiveReduceIntoBufferFuture<T, B>),
    Manual(#[pin] ManualCollectiveFuture<()>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<()>),
    Local(#[pin] LocalCollectiveReduceIntoBufferFuture<T, B>),
    _Phantom(std::marker::PhantomData<(T, B)>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote, B: AsLamellarBuffer<T>> CollectiveReduceIntoBufferOpHandle<T, B> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveReduceIntoBufferOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveReduceIntoBufferOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveReduceIntoBufferOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveReduceIntoBufferOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveReduceIntoBufferOpFuture::Ucx(f) => f.block(),
            CollectiveReduceIntoBufferOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveReduceIntoBufferOpFuture::Shmem(f) => f.block(),
            CollectiveReduceIntoBufferOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveReduceIntoBufferOpFuture::RofiC(f) => f.block(),
            CollectiveReduceIntoBufferOpFuture::Local(f) => f.block(),
            CollectiveReduceIntoBufferOpFuture::Done => {
                already_completed("CollectiveReduceIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<()> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveReduceIntoBufferOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveReduceIntoBufferOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveReduceIntoBufferOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveReduceIntoBufferOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveReduceIntoBufferOpFuture::Ucx(f) => f.spawn(),
            CollectiveReduceIntoBufferOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveReduceIntoBufferOpFuture::Shmem(f) => f.spawn(),
            CollectiveReduceIntoBufferOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveReduceIntoBufferOpFuture::RofiC(f) => f.spawn(),
            CollectiveReduceIntoBufferOpFuture::Local(f) => f.spawn(),
            CollectiveReduceIntoBufferOpFuture::Done => {
                already_completed("CollectiveReduceIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for CollectiveReduceIntoBufferOpHandle<T, B> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveReduceIntoBufferOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveReduceIntoBufferOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveReduceIntoBufferOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveReduceIntoBufferOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveReduceIntoBufferOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveReduceIntoBufferOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveReduceIntoBufferOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveReduceIntoBufferOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveReduceIntoBufferOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveReduceIntoBufferOpFutureProj::Local(f) => f.poll(cx),
            CollectiveReduceIntoBufferOpFutureProj::Done => {
                already_completed("CollectiveReduceIntoBufferOpHandle")
            }
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveReduceIntoBufferOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveAllGatherOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveAllGatherOpHandle<T: Remote> {
    #[pin]
    pub(crate) future: CollectiveAllGatherOpFuture<T>,
}

#[pin_project(project = CollectiveAllGatherOpFutureProj)]
pub(crate) enum CollectiveAllGatherOpFuture<T: Remote> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveAllGatherFuture<T>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveAllGatherFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveAllGatherFuture<T>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveAllGatherFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveAllGatherFuture<T>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveAllGatherFuture<T>),
    Shmem(#[pin] ShmemCollectiveAllGatherFuture<T>),
    Manual(#[pin] ManualCollectiveFuture<Vec<T>>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<Vec<T>>),
    Local(#[pin] LocalCollectiveAllGatherFuture<T>),
    _Phantom(std::marker::PhantomData<T>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote> CollectiveAllGatherOpHandle<T> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) -> Vec<T> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllGatherOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllGatherOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllGatherOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllGatherOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllGatherOpFuture::Ucx(f) => f.block(),
            CollectiveAllGatherOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveAllGatherOpFuture::Shmem(f) => f.block(),
            CollectiveAllGatherOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllGatherOpFuture::RofiC(f) => f.block(),
            CollectiveAllGatherOpFuture::Local(f) => f.block(),
            CollectiveAllGatherOpFuture::Done => already_completed("CollectiveAllGatherOpHandle"),
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<Vec<T>> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllGatherOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllGatherOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllGatherOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllGatherOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllGatherOpFuture::Ucx(f) => f.spawn(),
            CollectiveAllGatherOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveAllGatherOpFuture::Shmem(f) => f.spawn(),
            CollectiveAllGatherOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllGatherOpFuture::RofiC(f) => f.spawn(),
            CollectiveAllGatherOpFuture::Local(f) => f.spawn(),
            CollectiveAllGatherOpFuture::Done => already_completed("CollectiveAllGatherOpHandle"),
            _ => unreachable!(),
        }
    }
}

impl<T: Remote> Future for CollectiveAllGatherOpHandle<T> {
    type Output = Vec<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllGatherOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllGatherOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllGatherOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllGatherOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllGatherOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveAllGatherOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveAllGatherOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveAllGatherOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllGatherOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveAllGatherOpFutureProj::Local(f) => f.poll(cx),
            CollectiveAllGatherOpFutureProj::Done => {
                already_completed("CollectiveAllGatherOpHandle")
            }
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveAllGatherOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveAllGatherIntoBufferOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveAllGatherIntoBufferOpHandle<T: Remote, B: AsLamellarBuffer<T>> {
    #[pin]
    pub(crate) future: CollectiveAllGatherIntoBufferOpFuture<T, B>,
}

#[pin_project(project = CollectiveAllGatherIntoBufferOpFutureProj)]
pub(crate) enum CollectiveAllGatherIntoBufferOpFuture<T: Remote, B: AsLamellarBuffer<T>> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveAllGatherIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveAllGatherIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveAllGatherIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveAllGatherIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveAllGatherIntoBufferFuture<T, B>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveAllGatherIntoBufferFuture<T, B>),
    Shmem(#[pin] ShmemCollectiveAllGatherIntoBufferFuture<T, B>),
    Manual(#[pin] ManualCollectiveFuture<()>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<()>),
    Local(#[pin] LocalCollectiveAllGatherIntoBufferFuture<T, B>),
    _Phantom(std::marker::PhantomData<(T, B)>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote, B: AsLamellarBuffer<T>> CollectiveAllGatherIntoBufferOpHandle<T, B> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllGatherIntoBufferOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllGatherIntoBufferOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllGatherIntoBufferOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllGatherIntoBufferOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllGatherIntoBufferOpFuture::Ucx(f) => f.block(),
            CollectiveAllGatherIntoBufferOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveAllGatherIntoBufferOpFuture::Shmem(f) => f.block(),
            CollectiveAllGatherIntoBufferOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllGatherIntoBufferOpFuture::RofiC(f) => f.block(),
            CollectiveAllGatherIntoBufferOpFuture::Local(f) => f.block(),
            CollectiveAllGatherIntoBufferOpFuture::Done => {
                already_completed("CollectiveAllGatherIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) CollectiveAllGatherIntoBufferOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<()> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllGatherIntoBufferOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllGatherIntoBufferOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllGatherIntoBufferOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllGatherIntoBufferOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllGatherIntoBufferOpFuture::Ucx(f) => f.spawn(),
            CollectiveAllGatherIntoBufferOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveAllGatherIntoBufferOpFuture::Shmem(f) => f.spawn(),
            CollectiveAllGatherIntoBufferOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllGatherIntoBufferOpFuture::RofiC(f) => f.spawn(),
            CollectiveAllGatherIntoBufferOpFuture::Local(f) => f.spawn(),
            CollectiveAllGatherIntoBufferOpFuture::Done => {
                already_completed("CollectiveAllGatherIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for CollectiveAllGatherIntoBufferOpHandle<T, B> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllGatherIntoBufferOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllGatherIntoBufferOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllGatherIntoBufferOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllGatherIntoBufferOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllGatherIntoBufferOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveAllGatherIntoBufferOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveAllGatherIntoBufferOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveAllGatherIntoBufferOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllGatherIntoBufferOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveAllGatherIntoBufferOpFutureProj::Local(f) => f.poll(cx),
            CollectiveAllGatherIntoBufferOpFutureProj::Done => {
                already_completed("CollectiveAllGatherIntoBufferOpHandle")
            }
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveAllGatherIntoBufferOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveGatherOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveGatherOpHandle<T: Remote> {
    #[pin]
    pub(crate) future: CollectiveGatherOpFuture<T>,
}

#[pin_project(project = CollectiveGatherOpFutureProj)]
pub(crate) enum CollectiveGatherOpFuture<T: Remote> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveGatherFuture<T>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveGatherFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveGatherFuture<T>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveGatherFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveGatherFuture<T>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveGatherFuture<T>),
    Shmem(#[pin] ShmemCollectiveGatherFuture<T>),
    Manual(#[pin] ManualCollectiveFuture<Option<Vec<T>>>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<Option<Vec<T>>>),
    Local(#[pin] LocalCollectiveGatherFuture<T>),
    _Phantom(std::marker::PhantomData<T>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote> CollectiveGatherOpHandle<T> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) -> Option<Vec<T>> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveGatherOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveGatherOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveGatherOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveGatherOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveGatherOpFuture::Ucx(f) => f.block(),
            CollectiveGatherOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveGatherOpFuture::Shmem(f) => f.block(),
            CollectiveGatherOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveGatherOpFuture::RofiC(f) => f.block(),
            CollectiveGatherOpFuture::Local(f) => f.block(),
            CollectiveGatherOpFuture::Done => already_completed("CollectiveGatherOpHandle"),
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<Option<Vec<T>>> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveGatherOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveGatherOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveGatherOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveGatherOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveGatherOpFuture::Ucx(f) => f.spawn(),
            CollectiveGatherOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveGatherOpFuture::Shmem(f) => f.spawn(),
            CollectiveGatherOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveGatherOpFuture::RofiC(f) => f.spawn(),
            CollectiveGatherOpFuture::Local(f) => f.spawn(),
            CollectiveGatherOpFuture::Done => already_completed("CollectiveGatherOpHandle"),
            _ => unreachable!(),
        }
    }
}

impl<T: Remote> Future for CollectiveGatherOpHandle<T> {
    type Output = Option<Vec<T>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveGatherOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveGatherOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveGatherOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveGatherOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveGatherOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveGatherOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveGatherOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveGatherOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveGatherOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveGatherOpFutureProj::Local(f) => f.poll(cx),
            CollectiveGatherOpFutureProj::Done => already_completed("CollectiveGatherOpHandle"),
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveGatherOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveGatherIntoBufferOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveGatherIntoBufferOpHandle<T: Remote, B: AsLamellarBuffer<T>> {
    #[pin]
    pub(crate) future: CollectiveGatherIntoBufferOpFuture<T, B>,
}

#[pin_project(project = CollectiveGatherIntoBufferOpFutureProj)]
pub(crate) enum CollectiveGatherIntoBufferOpFuture<T: Remote, B: AsLamellarBuffer<T>> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveGatherIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveGatherIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveGatherIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveGatherIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveGatherIntoBufferFuture<T, B>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveGatherIntoBufferFuture<T, B>),
    Shmem(#[pin] ShmemCollectiveGatherIntoBufferFuture<T, B>),
    Manual(#[pin] ManualCollectiveFuture<()>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<()>),
    Local(#[pin] LocalCollectiveGatherIntoBufferFuture<T, B>),
    _Phantom(std::marker::PhantomData<(T, B)>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote, B: AsLamellarBuffer<T>> CollectiveGatherIntoBufferOpHandle<T, B> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveGatherIntoBufferOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveGatherIntoBufferOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveGatherIntoBufferOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveGatherIntoBufferOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveGatherIntoBufferOpFuture::Ucx(f) => f.block(),
            CollectiveGatherIntoBufferOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveGatherIntoBufferOpFuture::Shmem(f) => f.block(),
            CollectiveGatherIntoBufferOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveGatherIntoBufferOpFuture::RofiC(f) => f.block(),
            CollectiveGatherIntoBufferOpFuture::Local(f) => f.block(),
            CollectiveGatherIntoBufferOpFuture::Done => {
                already_completed("CollectiveGatherIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<()> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveGatherIntoBufferOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveGatherIntoBufferOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveGatherIntoBufferOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveGatherIntoBufferOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveGatherIntoBufferOpFuture::Ucx(f) => f.spawn(),
            CollectiveGatherIntoBufferOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveGatherIntoBufferOpFuture::Shmem(f) => f.spawn(),
            CollectiveGatherIntoBufferOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveGatherIntoBufferOpFuture::RofiC(f) => f.spawn(),
            CollectiveGatherIntoBufferOpFuture::Local(f) => f.spawn(),
            CollectiveGatherIntoBufferOpFuture::Done => {
                already_completed("CollectiveGatherIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for CollectiveGatherIntoBufferOpHandle<T, B> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveGatherIntoBufferOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveGatherIntoBufferOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveGatherIntoBufferOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveGatherIntoBufferOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveGatherIntoBufferOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveGatherIntoBufferOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveGatherIntoBufferOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveGatherIntoBufferOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveGatherIntoBufferOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveGatherIntoBufferOpFutureProj::Local(f) => f.poll(cx),
            CollectiveGatherIntoBufferOpFutureProj::Done => {
                already_completed("CollectiveGatherIntoBufferOpHandle")
            }
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveGatherIntoBufferOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveAllBroadcastOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveAllToAllOpHandle<T: Remote> {
    #[pin]
    pub(crate) future: CollectiveAllToAllOpFuture<T>,
}

#[pin_project(project = CollectiveAllToAllOpFutureProj)]
pub(crate) enum CollectiveAllToAllOpFuture<T: Remote> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveAllToAllFuture<T>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveAllToAllFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveAllToAllFuture<T>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveAllToAllFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveAllToAllFuture<T>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveAllToAllFuture<T>),
    Shmem(#[pin] ShmemCollectiveAllToAllFuture<T>),
    Manual(#[pin] ManualCollectiveFuture<Vec<T>>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<Vec<T>>),
    Local(#[pin] LocalCollectiveAllToAllFuture<T>),
    _Phantom(std::marker::PhantomData<T>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote> CollectiveAllToAllOpHandle<T> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) -> Vec<T> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllToAllOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllToAllOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllToAllOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllToAllOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllToAllOpFuture::Ucx(f) => f.block(),
            CollectiveAllToAllOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveAllToAllOpFuture::Shmem(f) => f.block(),
            CollectiveAllToAllOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllToAllOpFuture::RofiC(f) => f.block(),
            CollectiveAllToAllOpFuture::Local(f) => f.block(),
            CollectiveAllToAllOpFuture::Done => already_completed("CollectiveAllToAllOpHandle"),
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<Vec<T>> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllToAllOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllToAllOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllToAllOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllToAllOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllToAllOpFuture::Ucx(f) => f.spawn(),
            CollectiveAllToAllOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveAllToAllOpFuture::Shmem(f) => f.spawn(),
            CollectiveAllToAllOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllToAllOpFuture::RofiC(f) => f.spawn(),
            CollectiveAllToAllOpFuture::Local(f) => f.spawn(),
            CollectiveAllToAllOpFuture::Done => already_completed("CollectiveAllToAllOpHandle"),
            _ => unreachable!(),
        }
    }
}

impl<T: Remote> Future for CollectiveAllToAllOpHandle<T> {
    type Output = Vec<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllToAllOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllToAllOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllToAllOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllToAllOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllToAllOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveAllToAllOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveAllToAllOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveAllToAllOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllToAllOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveAllToAllOpFutureProj::Local(f) => f.poll(cx),
            CollectiveAllToAllOpFutureProj::Done => already_completed("CollectiveAllToAllOpHandle"),
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveAllToAllOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveAllBroadcastIntoBufferOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveAllToAllIntoBufferOpHandle<T: Remote, B: AsLamellarBuffer<T>> {
    #[pin]
    pub(crate) future: CollectiveAllToAllIntoBufferOpFuture<T, B>,
}

#[pin_project(project = CollectiveAllToAllIntoBufferOpFutureProj)]
pub(crate) enum CollectiveAllToAllIntoBufferOpFuture<T: Remote, B: AsLamellarBuffer<T>> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveAllToAllIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveAllToAllIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveAllToAllIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveAllToAllIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveAllToAllIntoBufferFuture<T, B>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveAllToAllIntoBufferFuture<T, B>),
    Shmem(#[pin] ShmemCollectiveAllToAllIntoBufferFuture<T, B>),
    Manual(#[pin] ManualCollectiveFuture<()>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<()>),
    Local(#[pin] LocalCollectiveAllToAllIntoBufferFuture<T, B>),
    _Phantom(std::marker::PhantomData<(T, B)>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote, B: AsLamellarBuffer<T>> CollectiveAllToAllIntoBufferOpHandle<T, B> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllToAllIntoBufferOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllToAllIntoBufferOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllToAllIntoBufferOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllToAllIntoBufferOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllToAllIntoBufferOpFuture::Ucx(f) => f.block(),
            CollectiveAllToAllIntoBufferOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveAllToAllIntoBufferOpFuture::Shmem(f) => f.block(),
            CollectiveAllToAllIntoBufferOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllToAllIntoBufferOpFuture::RofiC(f) => f.block(),
            CollectiveAllToAllIntoBufferOpFuture::Local(f) => f.block(),
            CollectiveAllToAllIntoBufferOpFuture::Done => {
                already_completed("CollectiveAllToAllIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<()> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllToAllIntoBufferOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllToAllIntoBufferOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllToAllIntoBufferOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllToAllIntoBufferOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllToAllIntoBufferOpFuture::Ucx(f) => f.spawn(),
            CollectiveAllToAllIntoBufferOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveAllToAllIntoBufferOpFuture::Shmem(f) => f.spawn(),
            CollectiveAllToAllIntoBufferOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllToAllIntoBufferOpFuture::RofiC(f) => f.spawn(),
            CollectiveAllToAllIntoBufferOpFuture::Local(f) => f.spawn(),
            CollectiveAllToAllIntoBufferOpFuture::Done => {
                already_completed("CollectiveAllToAllIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for CollectiveAllToAllIntoBufferOpHandle<T, B> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveAllToAllIntoBufferOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveAllToAllIntoBufferOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveAllToAllIntoBufferOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveAllToAllIntoBufferOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveAllToAllIntoBufferOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveAllToAllIntoBufferOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveAllToAllIntoBufferOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveAllToAllIntoBufferOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveAllToAllIntoBufferOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveAllToAllIntoBufferOpFutureProj::Local(f) => f.poll(cx),
            CollectiveAllToAllIntoBufferOpFutureProj::Done => {
                already_completed("CollectiveAllToAllIntoBufferOpHandle")
            }
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveAllToAllIntoBufferOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveBroadcastOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveBroadcastOpHandle<T: Remote> {
    #[pin]
    pub(crate) future: CollectiveBroadcastOpFuture<T>,
}

#[pin_project(project = CollectiveBroadcastOpFutureProj)]
pub(crate) enum CollectiveBroadcastOpFuture<T: Remote> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveBroadcastFuture<T>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveBroadcastFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveBroadcastFuture<T>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveBroadcastFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveBroadcastFuture<T>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveBroadcastFuture<T>),
    Shmem(#[pin] ShmemCollectiveBroadcastFuture<T>),
    Manual(#[pin] ManualCollectiveFuture<Option<Vec<T>>>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<Option<Vec<T>>>),
    Local(#[pin] LocalCollectiveBroadcastFuture<T>),
    _Phantom(std::marker::PhantomData<T>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote> CollectiveBroadcastOpHandle<T> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) -> Option<Vec<T>> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveBroadcastOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveBroadcastOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveBroadcastOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveBroadcastOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveBroadcastOpFuture::Ucx(f) => f.block(),
            CollectiveBroadcastOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveBroadcastOpFuture::Shmem(f) => f.block(),
            CollectiveBroadcastOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveBroadcastOpFuture::RofiC(f) => f.block(),
            CollectiveBroadcastOpFuture::Local(f) => f.block(),
            CollectiveBroadcastOpFuture::Done => already_completed("CollectiveBroadcastOpHandle"),
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<Option<Vec<T>>> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveBroadcastOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveBroadcastOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveBroadcastOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveBroadcastOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveBroadcastOpFuture::Ucx(f) => f.spawn(),
            CollectiveBroadcastOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveBroadcastOpFuture::Shmem(f) => f.spawn(),
            CollectiveBroadcastOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveBroadcastOpFuture::RofiC(f) => f.spawn(),
            CollectiveBroadcastOpFuture::Local(f) => f.spawn(),
            CollectiveBroadcastOpFuture::Done => already_completed("CollectiveBroadcastOpHandle"),
            _ => unreachable!(),
        }
    }
}

impl<T: Remote> Future for CollectiveBroadcastOpHandle<T> {
    type Output = Option<Vec<T>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveBroadcastOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveBroadcastOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveBroadcastOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveBroadcastOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveBroadcastOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveBroadcastOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveBroadcastOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveBroadcastOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveBroadcastOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveBroadcastOpFutureProj::Local(f) => f.poll(cx),
            CollectiveBroadcastOpFutureProj::Done => {
                already_completed("CollectiveBroadcastOpHandle")
            }
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveBroadcastOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveBroadcastIntoBufferOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveBroadcastIntoBufferOpHandle<T: Remote, B: AsLamellarBuffer<T>> {
    #[pin]
    pub(crate) future: CollectiveBroadcastIntoBufferOpFuture<T, B>,
}

#[pin_project(project = CollectiveBroadcastIntoBufferOpFutureProj)]
pub(crate) enum CollectiveBroadcastIntoBufferOpFuture<T: Remote, B: AsLamellarBuffer<T>> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveBroadcastIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveBroadcastIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveBroadcastIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveBroadcastIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveBroadcastIntoBufferFuture<T, B>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveBroadcastIntoBufferFuture<T, B>),
    Shmem(#[pin] ShmemCollectiveBroadcastIntoBufferFuture<T, B>),
    Manual(#[pin] ManualCollectiveFuture<()>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<()>),
    Local(#[pin] LocalCollectiveBroadcastIntoBufferFuture<T, B>),
    _Phantom(std::marker::PhantomData<(T, B)>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote, B: AsLamellarBuffer<T>> CollectiveBroadcastIntoBufferOpHandle<T, B> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveBroadcastIntoBufferOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveBroadcastIntoBufferOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveBroadcastIntoBufferOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveBroadcastIntoBufferOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveBroadcastIntoBufferOpFuture::Ucx(f) => f.block(),
            CollectiveBroadcastIntoBufferOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveBroadcastIntoBufferOpFuture::Shmem(f) => f.block(),
            CollectiveBroadcastIntoBufferOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveBroadcastIntoBufferOpFuture::RofiC(f) => f.block(),
            CollectiveBroadcastIntoBufferOpFuture::Local(f) => f.block(),
            CollectiveBroadcastIntoBufferOpFuture::Done => {
                already_completed("CollectiveBroadcastIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<()> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveBroadcastIntoBufferOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveBroadcastIntoBufferOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveBroadcastIntoBufferOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveBroadcastIntoBufferOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveBroadcastIntoBufferOpFuture::Ucx(f) => f.spawn(),
            CollectiveBroadcastIntoBufferOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveBroadcastIntoBufferOpFuture::Shmem(f) => f.spawn(),
            CollectiveBroadcastIntoBufferOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveBroadcastIntoBufferOpFuture::RofiC(f) => f.spawn(),
            CollectiveBroadcastIntoBufferOpFuture::Local(f) => f.spawn(),
            CollectiveBroadcastIntoBufferOpFuture::Done => {
                already_completed("CollectiveBroadcastIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for CollectiveBroadcastIntoBufferOpHandle<T, B> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveBroadcastIntoBufferOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveBroadcastIntoBufferOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveBroadcastIntoBufferOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveBroadcastIntoBufferOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveBroadcastIntoBufferOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveBroadcastIntoBufferOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveBroadcastIntoBufferOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveBroadcastIntoBufferOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveBroadcastIntoBufferOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveBroadcastIntoBufferOpFutureProj::Local(f) => f.poll(cx),
            CollectiveBroadcastIntoBufferOpFutureProj::Done => {
                already_completed("CollectiveBroadcastIntoBufferOpHandle")
            }
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveBroadcastIntoBufferOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveScatterOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveScatterOpHandle<T: Remote> {
    #[pin]
    pub(crate) future: CollectiveScatterOpFuture<T>,
}

#[pin_project(project = CollectiveScatterOpFutureProj)]
pub(crate) enum CollectiveScatterOpFuture<T: Remote> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveScatterFuture<T>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveScatterFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveScatterFuture<T>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveScatterFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveScatterFuture<T>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveScatterFuture<T>),
    Shmem(#[pin] ShmemCollectiveScatterFuture<T>),
    Manual(#[pin] ManualCollectiveFuture<Vec<T>>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<Vec<T>>),
    Local(#[pin] LocalCollectiveScatterFuture<T>),
    _Phantom(std::marker::PhantomData<T>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote> CollectiveScatterOpHandle<T> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) -> Vec<T> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveScatterOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveScatterOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveScatterOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveScatterOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveScatterOpFuture::Ucx(f) => f.block(),
            CollectiveScatterOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveScatterOpFuture::Shmem(f) => f.block(),
            CollectiveScatterOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveScatterOpFuture::RofiC(f) => f.block(),
            CollectiveScatterOpFuture::Local(f) => f.block(),
            CollectiveScatterOpFuture::Done => already_completed("CollectiveScatterOpHandle"),
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<Vec<T>> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveScatterOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveScatterOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveScatterOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveScatterOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveScatterOpFuture::Ucx(f) => f.spawn(),
            CollectiveScatterOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveScatterOpFuture::Shmem(f) => f.spawn(),
            CollectiveScatterOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveScatterOpFuture::RofiC(f) => f.spawn(),
            CollectiveScatterOpFuture::Local(f) => f.spawn(),
            CollectiveScatterOpFuture::Done => already_completed("CollectiveScatterOpHandle"),
            _ => unreachable!(),
        }
    }
}

impl<T: Remote> Future for CollectiveScatterOpHandle<T> {
    type Output = Vec<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveScatterOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveScatterOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveScatterOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveScatterOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveScatterOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveScatterOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveScatterOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveScatterOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveScatterOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveScatterOpFutureProj::Local(f) => f.poll(cx),
            CollectiveScatterOpFutureProj::Done => already_completed("CollectiveScatterOpHandle"),
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveScatterOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveScatterIntoBufferOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveScatterIntoBufferOpHandle<T: Remote, B: AsLamellarBuffer<T>> {
    #[pin]
    pub(crate) future: CollectiveScatterIntoBufferOpFuture<T, B>,
}

#[pin_project(project = CollectiveScatterIntoBufferOpFutureProj)]
pub(crate) enum CollectiveScatterIntoBufferOpFuture<T: Remote, B: AsLamellarBuffer<T>> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveScatterIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveScatterIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveScatterIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveScatterIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveScatterIntoBufferFuture<T, B>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveScatterIntoBufferFuture<T, B>),
    Shmem(#[pin] ShmemCollectiveScatterIntoBufferFuture<T, B>),
    Manual(#[pin] ManualCollectiveFuture<()>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<()>),
    Local(#[pin] LocalCollectiveScatterIntoBufferFuture<T, B>),
    _Phantom(std::marker::PhantomData<(T, B)>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote, B: AsLamellarBuffer<T>> CollectiveScatterIntoBufferOpHandle<T, B> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveScatterIntoBufferOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveScatterIntoBufferOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveScatterIntoBufferOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveScatterIntoBufferOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveScatterIntoBufferOpFuture::Ucx(f) => f.block(),
            CollectiveScatterIntoBufferOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveScatterIntoBufferOpFuture::Shmem(f) => f.block(),
            CollectiveScatterIntoBufferOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveScatterIntoBufferOpFuture::RofiC(f) => f.block(),
            CollectiveScatterIntoBufferOpFuture::Local(f) => f.block(),
            CollectiveScatterIntoBufferOpFuture::Done => {
                already_completed("CollectiveScatterIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<()> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveScatterIntoBufferOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveScatterIntoBufferOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveScatterIntoBufferOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveScatterIntoBufferOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveScatterIntoBufferOpFuture::Ucx(f) => f.spawn(),
            CollectiveScatterIntoBufferOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveScatterIntoBufferOpFuture::Shmem(f) => f.spawn(),
            CollectiveScatterIntoBufferOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveScatterIntoBufferOpFuture::RofiC(f) => f.spawn(),
            CollectiveScatterIntoBufferOpFuture::Local(f) => f.spawn(),
            CollectiveScatterIntoBufferOpFuture::Done => {
                already_completed("CollectiveScatterIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for CollectiveScatterIntoBufferOpHandle<T, B> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveScatterIntoBufferOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveScatterIntoBufferOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveScatterIntoBufferOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveScatterIntoBufferOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveScatterIntoBufferOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveScatterIntoBufferOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveScatterIntoBufferOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveScatterIntoBufferOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveScatterIntoBufferOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveScatterIntoBufferOpFutureProj::Local(f) => f.poll(cx),
            CollectiveScatterIntoBufferOpFutureProj::Done => {
                already_completed("CollectiveScatterIntoBufferOpHandle")
            }
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveScatterIntoBufferOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveReduceScatterOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveReduceScatterOpHandle<T: Remote> {
    #[pin]
    pub(crate) future: CollectiveReduceScatterOpFuture<T>,
}

#[pin_project(project = CollectiveReduceScatterOpFutureProj)]
pub(crate) enum CollectiveReduceScatterOpFuture<T: Remote> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveReduceScatterFuture<T>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveReduceScatterFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveReduceScatterFuture<T>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveReduceScatterFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveReduceScatterFuture<T>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveReduceScatterFuture<T>),
    Shmem(#[pin] ShmemCollectiveReduceScatterFuture<T>),
    Manual(#[pin] ManualCollectiveFuture<Vec<T>>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<Vec<T>>),
    Local(#[pin] LocalCollectiveReduceScatterFuture<T>),
    _Phantom(std::marker::PhantomData<T>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote> CollectiveReduceScatterOpHandle<T> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) -> Vec<T> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveReduceScatterOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveReduceScatterOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveReduceScatterOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveReduceScatterOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveReduceScatterOpFuture::Ucx(f) => f.block(),
            CollectiveReduceScatterOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveReduceScatterOpFuture::Shmem(f) => f.block(),
            CollectiveReduceScatterOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveReduceScatterOpFuture::RofiC(f) => f.block(),
            CollectiveReduceScatterOpFuture::Local(f) => f.block(),
            CollectiveReduceScatterOpFuture::Done => {
                already_completed("CollectiveReduceScatterOpHandle")
            }
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<Vec<T>> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveReduceScatterOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveReduceScatterOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveReduceScatterOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveReduceScatterOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveReduceScatterOpFuture::Ucx(f) => f.spawn(),
            CollectiveReduceScatterOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveReduceScatterOpFuture::Shmem(f) => f.spawn(),
            CollectiveReduceScatterOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveReduceScatterOpFuture::RofiC(f) => f.spawn(),
            CollectiveReduceScatterOpFuture::Local(f) => f.spawn(),
            CollectiveReduceScatterOpFuture::Done => {
                already_completed("CollectiveReduceScatterOpHandle")
            }
            _ => unreachable!(),
        }
    }
}

impl<T: Remote> Future for CollectiveReduceScatterOpHandle<T> {
    type Output = Vec<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveReduceScatterOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveReduceScatterOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveReduceScatterOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveReduceScatterOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveReduceScatterOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveReduceScatterOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveReduceScatterOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveReduceScatterOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveReduceScatterOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveReduceScatterOpFutureProj::Local(f) => f.poll(cx),
            CollectiveReduceScatterOpFutureProj::Done => {
                already_completed("CollectiveReduceScatterOpHandle")
            }
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(CollectiveReduceScatterOpFuture::Done);
        }
        res
    }
}

#[must_use = " CollectiveReduceScatterIntoBufferOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct CollectiveReduceScatterIntoBufferOpHandle<T: Remote, B: AsLamellarBuffer<T>> {
    #[pin]
    pub(crate) future: CollectiveReduceScatterIntoBufferOpFuture<T, B>,
}

#[pin_project(project = CollectiveReduceScatterIntoBufferOpFutureProj)]
pub(crate) enum CollectiveReduceScatterIntoBufferOpFuture<T: Remote, B: AsLamellarBuffer<T>> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicCollectiveReduceScatterIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricCollectiveReduceScatterIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicCollectiveReduceScatterIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicCollectiveReduceScatterIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxCollectiveReduceScatterIntoBufferFuture<T, B>),
    ShmemDistEmu(#[pin] ShmemDistEmuCollectiveReduceScatterIntoBufferFuture<T, B>),
    Shmem(#[pin] ShmemCollectiveReduceScatterIntoBufferFuture<T, B>),
    Manual(#[pin] ManualCollectiveFuture<()>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCCollectiveFuture<()>),
    Local(#[pin] LocalCollectiveReduceScatterIntoBufferFuture<T, B>),
    _Phantom(std::marker::PhantomData<(T, B)>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote, B: AsLamellarBuffer<T>> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveReduceScatterIntoBufferOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveReduceScatterIntoBufferOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveReduceScatterIntoBufferOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveReduceScatterIntoBufferOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            CollectiveReduceScatterIntoBufferOpFuture::Ucx(f) => f.block(),
            CollectiveReduceScatterIntoBufferOpFuture::ShmemDistEmu(f) => f.block(),
            CollectiveReduceScatterIntoBufferOpFuture::Shmem(f) => f.block(),
            CollectiveReduceScatterIntoBufferOpFuture::Manual(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveReduceScatterIntoBufferOpFuture::RofiC(f) => f.block(),
            CollectiveReduceScatterIntoBufferOpFuture::Local(f) => f.block(),
            CollectiveReduceScatterIntoBufferOpFuture::Done => {
                already_completed("CollectiveReduceScatterIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<()> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveReduceScatterIntoBufferOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            CollectiveReduceScatterIntoBufferOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveReduceScatterIntoBufferOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveReduceScatterIntoBufferOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            CollectiveReduceScatterIntoBufferOpFuture::Ucx(f) => f.spawn(),
            CollectiveReduceScatterIntoBufferOpFuture::ShmemDistEmu(f) => f.spawn(),
            CollectiveReduceScatterIntoBufferOpFuture::Shmem(f) => f.spawn(),
            CollectiveReduceScatterIntoBufferOpFuture::Manual(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveReduceScatterIntoBufferOpFuture::RofiC(f) => f.spawn(),
            CollectiveReduceScatterIntoBufferOpFuture::Local(f) => f.spawn(),
            CollectiveReduceScatterIntoBufferOpFuture::Done => {
                already_completed("CollectiveReduceScatterIntoBufferOpHandle")
            }
            _ => unreachable!(),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for CollectiveReduceScatterIntoBufferOpHandle<T, B> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            CollectiveReduceScatterIntoBufferOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            CollectiveReduceScatterIntoBufferOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CollectiveReduceScatterIntoBufferOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            CollectiveReduceScatterIntoBufferOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            CollectiveReduceScatterIntoBufferOpFutureProj::Ucx(f) => f.poll(cx),
            CollectiveReduceScatterIntoBufferOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            CollectiveReduceScatterIntoBufferOpFutureProj::Shmem(f) => f.poll(cx),
            CollectiveReduceScatterIntoBufferOpFutureProj::Manual(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            CollectiveReduceScatterIntoBufferOpFutureProj::RofiC(f) => f.poll(cx),
            CollectiveReduceScatterIntoBufferOpFutureProj::Local(f) => f.poll(cx),
            CollectiveReduceScatterIntoBufferOpFutureProj::Done => {
                already_completed("CollectiveReduceScatterIntoBufferOpHandle")
            }
            _ => unreachable!(),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future
                .set(CollectiveReduceScatterIntoBufferOpFuture::Done);
        }
        res
    }
}

/// The part of a reduce-scatter's destination buffer that is written. A reduce-scatter of `len` elements reduces them
/// and gives each of the `num_pes` PEs `len / num_pes` of the result, so `result` must hold at least that many
/// elements and the first `len / num_pes` are written; a longer buffer is left alone beyond that. Every backend slices
/// its destination with this, so they agree about what the buffer length means (the length of the buffer is never the
/// per-PE count) and a buffer that is too short fails with a message.
pub(crate) fn reduce_scatter_dst<T>(result: &mut [T], len: usize, num_pes: usize) -> &mut [T] {
    let per_pe = len / num_pes;
    assert!(
        result.len() >= per_pe,
        "reduce_scatter into a buffer: each of the {} PEs receives len / num_pes = {} / {} = {} elements, \
         but the buffer holds only {}",
        num_pes,
        len,
        num_pes,
        per_pe,
        result.len()
    );
    &mut result[..per_pe]
}

/// Broadcasts `buf` with `post`, working around an overrun in libfabric's collective provider. `prov/coll`'s
/// `coll_ep_broadcast` (libfabric 1.22, and still in the vendored 2.7.0 and 2.8.0: read in `prov/coll/src/coll_coll.c`, 2026-11-25 and 2026-12-17, it still
/// allgathers `ceil(count / ranks)` elements per rank into the caller's buffer) scatters and then allgathers `ceil(len / ranks)` elements per rank through the caller's buffer, so it reads and
/// writes `ceil(len / ranks) * ranks` elements. When `len` is not a multiple of `ranks` that is past the end of `buf`
/// (8 bytes on 64 PEs wrote 64 bytes): heap corruption that shows up as hangs, wrong data or errors closing the domain.
///
/// In that case the broadcast runs on a zero-padded copy of `buf` of `ceil(len / ranks) * ranks` elements, and on a
/// non-root PE the first `len` elements are copied back into `buf` once it completes; the copy can only be read after the
/// collective, so that path waits for it (`post` is called with `blocking == true`). Otherwise `post` gets `buf` and the
/// `blocking` flag unchanged. `post` is called exactly once and gets the slice to broadcast: it posts the collective on it
/// (retrying as needed) and, when `blocking`, waits. The elements are only ever copied bitwise (they are what the
/// collective moves as bytes), so `T` needs no bound beyond being the plain data of the buffer.
#[cfg(any(
    test,
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric"
))]
///
/// The padding elements are all-zero bytes, so `T` must be a type for which that is a valid value; the callers only
/// use it for the numeric types `rust_type_to_fi_type` admits.
pub(crate) fn broadcast_padded<T, R>(
    buf: &mut [T],
    ranks: usize,
    is_root: bool,
    blocking: bool,
    post: impl FnOnce(&mut [T], bool) -> R,
) -> R {
    let len = buf.len();
    if ranks > 1 && len != 0 && !len.is_multiple_of(ranks) {
        let padded_len = len.div_ceil(ranks) * ranks;
        // zero-filled: the padding is never read back
        let mut padded: Vec<std::mem::MaybeUninit<T>> = (0..padded_len)
            .map(|_| std::mem::MaybeUninit::<T>::zeroed())
            .collect();
        // SAFETY: `padded` holds `padded_len >= len` elements, `buf` is a live slice of `len`, and a fresh `Vec`
        // cannot overlap it; `MaybeUninit<T>` has the layout of `T`.
        unsafe {
            std::ptr::copy_nonoverlapping(buf.as_ptr(), padded.as_mut_ptr().cast::<T>(), len);
        }
        // SAFETY: the first `len` elements are copies of valid `T`s and the rest are zero bytes, valid for the numeric
        // types this is used with (see the doc comment); `padded` outlives the slice and is not otherwise accessed.
        let padded_slice =
            unsafe { std::slice::from_raw_parts_mut(padded.as_mut_ptr().cast::<T>(), padded_len) };
        let result = post(padded_slice, true);
        if !is_root {
            // SAFETY: as above: `padded` holds at least `len` initialized elements and does not overlap `buf`.
            unsafe {
                std::ptr::copy_nonoverlapping(padded.as_ptr().cast::<T>(), buf.as_mut_ptr(), len);
            }
        }
        return result;
    }
    post(buf, blocking)
}

#[cfg(test)]
mod broadcast_padded_tests {
    use super::broadcast_padded;

    // the way libfabric's broadcast behaves: the root's `ceil(len / ranks) * ranks` elements reach everyone
    fn fake_broadcast(root: &[i32], dst: &mut [i32]) {
        assert_eq!(root.len(), dst.len());
        dst.copy_from_slice(root);
    }

    #[test]
    fn a_multiple_of_the_group_size_is_passed_through() {
        let mut buf = [1, 2, 3, 4, 5, 6];
        let mut seen = (0, false);
        broadcast_padded(&mut buf, 3, true, false, |b, blocking| {
            seen = (b.len(), blocking);
        });
        assert_eq!(seen, (6, false));
        // and the blocking flag is the caller's
        broadcast_padded(&mut buf, 3, false, true, |_, blocking| assert!(blocking));
    }

    #[test]
    fn a_single_pe_or_an_empty_buffer_is_passed_through() {
        let mut buf = [1, 2, 3, 4, 5];
        broadcast_padded(&mut buf, 1, true, false, |b, blocking| {
            assert_eq!((b.len(), blocking), (5, false));
        });
        let mut empty: [i32; 0] = [];
        broadcast_padded(&mut empty, 4, false, false, |b, blocking| {
            assert_eq!((b.len(), blocking), (0, false));
        });
    }

    #[test]
    fn anything_else_is_padded_to_a_multiple_and_waited_for() {
        let mut buf = [1, 2, 3, 4, 5, 6, 7];
        let mut padded_len = 0;
        broadcast_padded(&mut buf, 3, true, false, |b, blocking| {
            padded_len = b.len();
            assert!(
                blocking,
                "a padded broadcast has to complete before the copy back"
            );
            assert_eq!(
                &b[..7],
                &[1, 2, 3, 4, 5, 6, 7],
                "the root's data goes out first"
            );
            assert!(b[7..].iter().all(|e| *e == 0), "the padding is zeroed");
        });
        assert_eq!(padded_len, 9);
        assert_eq!(
            buf,
            [1, 2, 3, 4, 5, 6, 7],
            "the root's buffer is left as it was"
        );
    }

    #[test]
    fn a_non_root_gets_the_first_len_elements_back() {
        let root = [10, 20, 30, 40, 50, 60, 70, 80, 90, 0, 0, 0, 0, 0]; // 14 elements on 4 ranks pad to 16
        let mut buf = [0; 14];
        let r = broadcast_padded(&mut buf, 4, false, false, |b, _| {
            assert_eq!(b.len(), 16);
            let mut data = vec![0; 16];
            data[..14].copy_from_slice(&root);
            fake_broadcast(&data, b);
            "done"
        });
        assert_eq!(r, "done", "the closure's result is returned");
        assert_eq!(buf, root, "the broadcast data reaches the caller's buffer");
    }

    #[test]
    fn only_len_elements_come_back_from_the_padded_copy() {
        // the buffer sits in a larger array: a copy back of the padded length (8) instead of `len` (5) would overwrite
        // the guard bytes after it
        let mut backing = [0u8; 8];
        let (buf, guard) = backing.split_at_mut(5);
        guard.fill(7);
        broadcast_padded(buf, 4, false, false, |b, _| {
            assert_eq!(b.len(), 8);
            b.iter_mut().for_each(|e| *e = 9);
        });
        assert_eq!(backing, [9, 9, 9, 9, 9, 7, 7, 7]);
    }
}

/// Elementwise `acc[i] = acc[i] op src[i]` on the host, for the shared-memory lamellae that reduce by reading their peers'
/// data. Integers wrap, like the atomic ops they replace; floats use the ordinary operators (no bitwise ops on floats).
pub(crate) fn local_reduce<T: crate::Remote>(op: &ReduceOp, acc: &mut [T], src: &[T]) {
    macro_rules! int {
        ($t:ty) => {{
            let acc =
                // SAFETY: the macro is only expanded under a `TypeId` check that `T` is `$t`, so this reborrows `acc`
                // at its own type.
                unsafe { std::slice::from_raw_parts_mut(acc.as_mut_ptr().cast::<$t>(), acc.len()) };
            // SAFETY: as above, for `src`.
            let src = unsafe { std::slice::from_raw_parts(src.as_ptr().cast::<$t>(), src.len()) };
            let it = acc.iter_mut().zip(src.iter());
            match op {
                ReduceOp::Sum => it.for_each(|(a, s)| *a = a.wrapping_add(*s)),
                ReduceOp::Prod => it.for_each(|(a, s)| *a = a.wrapping_mul(*s)),
                ReduceOp::Min => it.for_each(|(a, s)| *a = (*a).min(*s)),
                ReduceOp::Max => it.for_each(|(a, s)| *a = (*a).max(*s)),
                ReduceOp::BitOr => it.for_each(|(a, s)| *a |= *s),
                ReduceOp::BitXor => it.for_each(|(a, s)| *a ^= *s),
                ReduceOp::BitAnd => it.for_each(|(a, s)| *a &= *s),
            }
            return;
        }};
    }
    macro_rules! float {
        ($t:ty) => {{
            let acc =
                // SAFETY: the macro is only expanded under a `TypeId` check that `T` is `$t`, so this reborrows `acc`
                // at its own type.
                unsafe { std::slice::from_raw_parts_mut(acc.as_mut_ptr().cast::<$t>(), acc.len()) };
            // SAFETY: as above, for `src`.
            let src = unsafe { std::slice::from_raw_parts(src.as_ptr().cast::<$t>(), src.len()) };
            let it = acc.iter_mut().zip(src.iter());
            match op {
                ReduceOp::Sum => it.for_each(|(a, s)| *a += *s),
                ReduceOp::Prod => it.for_each(|(a, s)| *a *= *s),
                ReduceOp::Min => it.for_each(|(a, s)| *a = a.min(*s)),
                ReduceOp::Max => it.for_each(|(a, s)| *a = a.max(*s)),
                _ => panic!("bitwise reduction on a float type"),
            }
            return;
        }};
    }
    let id = std::any::TypeId::of::<T>();
    if id == std::any::TypeId::of::<u8>() {
        int!(u8)
    }
    if id == std::any::TypeId::of::<u16>() {
        int!(u16)
    }
    if id == std::any::TypeId::of::<u32>() {
        int!(u32)
    }
    if id == std::any::TypeId::of::<u64>() {
        int!(u64)
    }
    if id == std::any::TypeId::of::<u128>() {
        int!(u128)
    }
    if id == std::any::TypeId::of::<usize>() {
        int!(usize)
    }
    if id == std::any::TypeId::of::<i8>() {
        int!(i8)
    }
    if id == std::any::TypeId::of::<i16>() {
        int!(i16)
    }
    if id == std::any::TypeId::of::<i32>() {
        int!(i32)
    }
    if id == std::any::TypeId::of::<i64>() {
        int!(i64)
    }
    if id == std::any::TypeId::of::<i128>() {
        int!(i128)
    }
    if id == std::any::TypeId::of::<isize>() {
        int!(isize)
    }
    if id == std::any::TypeId::of::<f32>() {
        float!(f32)
    }
    if id == std::any::TypeId::of::<f64>() {
        float!(f64)
    }
    panic!("unsupported reduction type {}", std::any::type_name::<T>());
}

#[derive(Clone)]
pub(crate) enum ReduceOp {
    Min,
    Max,
    Sum,
    Prod,
    BitOr,
    BitXor,
    BitAnd,
}

#[allow(dead_code)] // used only by libfabric/ucx-family fabric.rs, feature-gated out of default build
pub(crate) type AllReduceOp = ReduceOp;

pub(crate) enum RootOrBuffer<T> {
    Root(Vec<T>),
    NotRoot(usize),
}

/// Input type for broadcast collective operations, indicating whether this PE is the root (source) or not.
pub enum BroadcastInput {
    /// This PE is the root; `usize` is the local array index of the data to broadcast.
    Root(usize),
    /// This PE is not the root; `usize` is the PE index of the root.
    NotRoot(usize),
}

#[expect(dead_code)] // WIP: broadcast inner representation not yet consumed
pub(crate) enum BroadcastInputInner {
    Root(usize),
    NotRoot(usize),
}

impl From<BroadcastInput> for BroadcastInputInner {
    fn from(value: BroadcastInput) -> Self {
        match value {
            BroadcastInput::Root(index) => BroadcastInputInner::Root(index),
            BroadcastInput::NotRoot(root_pe) => BroadcastInputInner::NotRoot(root_pe),
        }
    }
}

impl BroadcastInput {
    /// Construct a [`BroadcastInput`] for the root PE, providing the local array `index` of the data to broadcast.
    pub fn root(index: usize) -> Self {
        Self::Root(index)
    }

    /// Construct a [`BroadcastInput`] for a non-root PE, providing the `root_pe` index.
    pub fn not_root(root_pe: usize) -> Self {
        Self::NotRoot(root_pe)
    }
}

pub(crate) enum RootSrcOrBuffer<T: Remote> {
    Root(usize),
    NotRoot(Vec<T>, usize),
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<RootSrcOrLamellarBuffer<T, B>>
    for RootSrcOrLamellarBufferInner<T, B>
{
    fn from(value: RootSrcOrLamellarBuffer<T, B>) -> Self {
        match value {
            RootSrcOrLamellarBuffer::Root(index) => RootSrcOrLamellarBufferInner::Root(index),
            RootSrcOrLamellarBuffer::NotRoot(lamellar_buffer, root_pe) => {
                RootSrcOrLamellarBufferInner::NotRoot(lamellar_buffer, root_pe)
            }
        }
    }
}

pub(crate) enum RootSrcOrLamellarBufferInner<T: Remote, B: AsLamellarBuffer<T>> {
    Root(usize),
    NotRoot(LamellarBuffer<T, B>, usize),
}

/// Input type for scatter/broadcast operations where the root PE provides a source index and non-root PEs provide a destination buffer.
pub enum RootSrcOrLamellarBuffer<T: Remote, B: AsLamellarBuffer<T>> {
    /// Root PE: local array index of the source data.
    Root(usize),
    /// Non-root PE: destination buffer and root PE index.
    NotRoot(LamellarBuffer<T, B>, usize),
}

/// Input type for scatter collective operations, indicating whether this PE is the root (source) or not.
pub enum ScatterInput {
    /// This PE is the root; `usize` is the local array index of the data to scatter.
    Root(usize),
    /// This PE is not the root; `usize` is the PE index of the root.
    NotRoot(usize),
}

impl ScatterInput {
    /// Construct a [`ScatterInput`] for the root PE, providing the local array `index` of the data to scatter.
    pub fn root(index: usize) -> Self {
        Self::Root(index)
    }

    /// Construct a [`ScatterInput`] for a non-root PE, providing the `root_pe` index.
    pub fn not_root(root_pe: usize) -> Self {
        Self::NotRoot(root_pe)
    }
}

pub(crate) enum ScatterInputInner {
    Root(usize),
    NotRoot(usize),
}

impl From<ScatterInput> for ScatterInputInner {
    fn from(value: ScatterInput) -> Self {
        match value {
            ScatterInput::Root(index) => ScatterInputInner::Root(index),
            ScatterInput::NotRoot(root_pe) => ScatterInputInner::NotRoot(root_pe),
        }
    }
}

#[allow(dead_code)] // consumed only by libfabric/ucx-family fabric.rs, feature-gated out of default build
pub(crate) enum RootSrcSliceOrNone<'a, T> {
    Root(&'a [T]),
    NotRoot(usize),
}

#[allow(dead_code)] // consumed only by libfabric/ucx-family fabric.rs, feature-gated out of default build
pub(crate) enum RootSrcOrSliceMut<'a, T> {
    Root(&'a mut [T]),
    NotRoot(&'a mut [T], usize),
}

/// `&mut` to elements `index..index + len` of the allocation at `alloc`, bounds-checked like slice indexing.
///
/// # Safety
/// As for [`RootSrcOrBuffer::as_mut_slice`].
unsafe fn root_window<'a, T>(alloc: *mut [T], index: usize, len: usize) -> &'a mut [T] {
    let total = alloc.len();
    assert!(
        index.checked_add(len).is_some_and(|end| end <= total),
        "broadcast source window {index}..{index}+{len} exceeds the {total} local elements"
    );
    // SAFETY: `index + len <= total` (checked above), so the offset stays inside the allocation.
    let start = unsafe { alloc.cast::<T>().add(index) };
    // SAFETY: the window is inside the live allocation, aligned and initialised, and not otherwise referenced for 'a
    // (caller).
    unsafe { &mut *std::ptr::slice_from_raw_parts_mut(start, len) }
}

impl<T: Remote> RootSrcOrBuffer<T> {
    /// The root's source window `index..index + len` of the allocation at `alloc` (a raw slice pointer, so the rest
    /// of the allocation, which peers may be writing by RDMA, is not borrowed), or a non-root PE's own buffer.
    ///
    /// # Safety
    /// `alloc` must be this PE's live local allocation, aligned for `T`, holding valid `T`s in the window, and nothing
    /// else may reference or write the window for `'a` (it is the broadcast's source).
    #[allow(dead_code)] // consumed only by libfabric/ucx-family fabric.rs, feature-gated out of default build
    pub(crate) unsafe fn as_mut_slice<'a>(
        &'a mut self,
        alloc: *mut [T],
        len: usize,
    ) -> RootSrcOrSliceMut<'a, T> {
        match self {
            RootSrcOrBuffer::Root(index) => {
                // SAFETY: forwarded from this fn's contract.
                RootSrcOrSliceMut::Root(unsafe { root_window(alloc, *index, len) })
            }
            RootSrcOrBuffer::NotRoot(vec, pe) => RootSrcOrSliceMut::NotRoot(vec, *pe),
        }
    }
}

impl ScatterInputInner {
    #[allow(dead_code)] // consumed only by libfabric/ucx-family fabric.rs, feature-gated out of default build
    pub(crate) fn as_slice<'a, T>(
        &'a self,
        alloc_slice: &'a [T],
        len: usize,
    ) -> RootSrcSliceOrNone<'a, T> {
        match self {
            ScatterInputInner::Root(index) => {
                RootSrcSliceOrNone::Root(&alloc_slice[*index..*index + len])
            }
            ScatterInputInner::NotRoot(pe) => RootSrcSliceOrNone::NotRoot(*pe),
        }
    }
}

impl<T> RootOrBuffer<T> {
    #[allow(dead_code)] // consumed only by libfabric/ucx-family fabric.rs, feature-gated out of default build
    pub(crate) fn as_mut_slice<'a>(&'a mut self) -> RootOrSliceMut<'a, T> {
        match self {
            RootOrBuffer::Root(items) => RootOrSliceMut::Root(items),
            RootOrBuffer::NotRoot(pe) => RootOrSliceMut::NotRoot(*pe),
        }
    }
}

/// Input type for gather-to-root collective operations, providing the root PE's destination buffer or a non-root PE's root index.
pub enum RootOrLamellarBuffer<T: Remote, B: AsLamellarBuffer<T>> {
    /// This PE is the root; buffer to gather results into.
    Root(LamellarBuffer<T, B>),
    /// This PE is not the root; `usize` is the PE index of the root.
    NotRoot(usize),
}

impl<T: Remote, B: AsLamellarBuffer<T>> RootOrLamellarBuffer<T, B> {
    #[allow(dead_code)] // consumed only by libfabric/ucx-family fabric.rs, feature-gated out of default build
    pub(crate) fn as_mut_slice<'a>(&'a mut self) -> RootOrSliceMut<'a, T> {
        match self {
            RootOrLamellarBuffer::Root(lamellar_buffer) => {
                RootOrSliceMut::Root(lamellar_buffer.as_mut_slice())
            }
            RootOrLamellarBuffer::NotRoot(pe) => RootOrSliceMut::NotRoot(*pe),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> RootSrcOrLamellarBufferInner<T, B> {
    /// The root's source window `index..index + len` of the allocation at `alloc` (a raw slice pointer, so the rest
    /// of the allocation, which peers may be writing by RDMA, is not borrowed), or a non-root PE's own buffer.
    ///
    /// # Safety
    /// `alloc` must be this PE's live local allocation, aligned for `T`, holding valid `T`s in the window, and nothing
    /// else may reference or write the window for `'a` (it is the broadcast's source).
    #[allow(dead_code)] // consumed only by libfabric/ucx-family fabric.rs, feature-gated out of default build
    pub(crate) unsafe fn as_mut_slice<'a>(
        &'a mut self,
        alloc: *mut [T],
        len: usize,
    ) -> RootSrcOrSliceMut<'a, T> {
        match self {
            RootSrcOrLamellarBufferInner::Root(index) => {
                // SAFETY: forwarded from this fn's contract.
                RootSrcOrSliceMut::Root(unsafe { root_window(alloc, *index, len) })
            }
            RootSrcOrLamellarBufferInner::NotRoot(lamellar_buffer, pe) => {
                let buf_slice = lamellar_buffer.as_mut_slice();
                if buf_slice.len() < len {
                    panic!(
                        "RootSrcOrLamellarBufferInner::NotRoot buffer size {} is smaller than required len {}",
                        buf_slice.len(),
                        len
                    );
                }
                RootSrcOrSliceMut::NotRoot(&mut buf_slice[..len], *pe)
            }
        }
    }
}

#[allow(dead_code)] // consumed only by libfabric/ucx-family fabric.rs, feature-gated out of default build
pub(crate) enum RootOrSliceMut<'a, T> {
    Root(&'a mut [T]),
    NotRoot(usize),
}

impl std::fmt::Debug for ReduceOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReduceOp::Min => write!(f, "Min"),
            ReduceOp::Max => write!(f, "Max"),
            ReduceOp::Sum => write!(f, "Sum"),
            ReduceOp::Prod => write!(f, "Prod"),
            ReduceOp::BitOr => write!(f, "BitOr"),
            ReduceOp::BitXor => write!(f, "BitXor"),
            ReduceOp::BitAnd => write!(f, "BitAnd"),
        }
    }
}

pub(crate) trait CommAllocCollectiveAllReduce {
    fn reduce_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        op: ReduceOp,
    ) -> CollectiveAllReduceOpHandle<T>;

    fn reduce_all_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        op: ReduceOp,
        dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B>;

    fn reduce_all_in_place<T: Remote, B: AsLamellarBuffer<T>>(
        &self, // TODO: This should probably take a multiple reference to self.
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src_and_dst: LamellarBuffer<T, B>,
        op: ReduceOp,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B>;
}

pub(crate) trait CommAllocCollectiveReduce {
    fn reduce<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveReduceOpHandle<T>;

    fn reduce_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
        root_or_buffer: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B>;

    // fn reduce_in_place<T: Remote>(
    //     &self,
    //     scheduler: &Arc<Scheduler>,
    //     counters: Option<Arc<[Arc<AMCounters>]>>,
    //     op: ReduceOp,
    //     root_pe: usize,
    // ) -> CollectiveReduceInPlaceOpHandle<T>;
}

pub(crate) trait CommAllocCollectiveAllGather {
    fn gather_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
    ) -> CollectiveAllGatherOpHandle<T>;
    fn gather_all_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllGatherIntoBufferOpHandle<T, B>;
}

pub(crate) trait CommAllocCollectiveGather {
    fn gather<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveGatherOpHandle<T>;
    fn gather_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        root_or_buffer: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveGatherIntoBufferOpHandle<T, B>;
}

/// KNOWN SHORTCOMING: despite the name, this is not an MPI / OpenSHMEM style all-to-all (a personalized exchange where
/// PE `i` sends a different block to every PE `j`, so the source holds `len * num_pes` elements). As implemented on at
/// least some lamellae it is an all-gather: every PE contributes the same `len` elements (`src[index..index + len]`) and
/// receives `len * num_pes` elements (every PE's contribution, in PE order).
///   * `ucx`: `alltoall_inner` calls `ucc_team.allgather(src, result)`.
///   * `shmem`: `ShmemCollectiveAllToAllFuture::exec_op` calls `gather(...)` with the result sized `len * num_pes`.
///   * `libfabric`: `alltoall_inner` calls `fi_alltoall` with the source length as the count; whether that is a
///     true all-to-all was not verified, so the lamellae may not agree with each other.
/// The region wrapper is `SharedMemoryRegion::broadcast_all`, whose doc describes a root broadcast, which matches neither.
/// Do not rely on this for a personalized exchange. The OpenSHMEM shim therefore leaves `shmem_alltoall*` /
/// `shmem_alltoalls*` unimplemented until the runtime has a true all-to-all (source `len * num_pes`, block `j` to PE `j`)
/// that behaves the same on every lamellae.
pub(crate) trait CommAllocCollectiveAllToAll {
    fn alltoall<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
    ) -> CollectiveAllToAllOpHandle<T>;
    fn alltoall_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllToAllIntoBufferOpHandle<T, B>;
}

pub(crate) trait CommAllocCollectiveBroadcast {
    fn broadcast<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src_or_root_pe: BroadcastInput,
        len: usize,
    ) -> CollectiveBroadcastOpHandle<T>;
    fn broadcast_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        dst: RootSrcOrLamellarBuffer<T, B>,
        len: usize,
    ) -> CollectiveBroadcastIntoBufferOpHandle<T, B>;
}

pub(crate) trait CommAllocCollectiveScatter {
    fn scatter<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterOpHandle<T>;
    fn scatter_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        dst: LamellarBuffer<T, B>,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterIntoBufferOpHandle<T, B>;
}

pub(crate) trait CommAllocCollectiveReduceScatter {
    fn reduce_scatter<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T>;

    fn reduce_scatter_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
        dst: LamellarBuffer<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B>;

    // fn reduce_scatter_in_place<T: Remote, B: AsLamellarBuffer<T>>(
    //     &self, // TODO: This should probably take a multiple reference to self.
    //     scheduler: &Arc<Scheduler>,
    //     counters: Option<Arc<[Arc<AMCounters>]>>,
    //     src_and_dst: LamellarBuffer<T, B>,
    //     op: ReduceOp,
    // ) -> CollectiveAllReduceInPlaceOpHandle<T, B>;
}
