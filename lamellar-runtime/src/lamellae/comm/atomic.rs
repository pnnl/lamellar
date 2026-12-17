use super::already_completed;
#[cfg(feature = "enable-libfabric-basic")]
use crate::lamellae::libfabric_basic_lamellae::atomic::{
    LibfabricBasicAtomicCompareExchangeFuture, LibfabricBasicAtomicFetchFuture,
    LibfabricBasicAtomicFuture,
};
#[cfg(feature = "enable-libfabric")]
use crate::lamellae::libfabric_lamellae::atomic::{
    LibfabricAtomicCompareExchangeFuture, LibfabricAtomicFetchFuture, LibfabricAtomicFuture,
};
#[cfg(feature = "enable-libfabric-safe-basic")]
use crate::lamellae::libfabric_safe_basic_lamellae::atomic::{
    LibfabricSafeBasicAtomicCompareExchangeFuture, LibfabricSafeBasicAtomicFetchFuture,
    LibfabricSafeBasicAtomicFuture,
};
#[cfg(feature = "enable-rofi-c")]
use crate::lamellae::rofi_c_lamellae::atomic::RofiCAtomicFuture;
#[cfg(feature = "enable-rofi-c")]
use crate::lamellae::rofi_c_lamellae::atomic::{
    RofiCAtomicCompareExchangeFuture, RofiCAtomicFetchFuture,
};
use crate::lamellae::shmem_lamellae::atomic::{
    ShmemAtomicCompareExchangeFuture, ShmemAtomicFetchFuture, ShmemAtomicFuture,
};
#[cfg(feature = "enable-ucx-basic")]
use crate::lamellae::ucx_basic_lamellae::atomic::UcxBasicAtomicCompareExchangeFuture;
#[cfg(feature = "enable-ucx-basic")]
use crate::lamellae::ucx_basic_lamellae::atomic::{
    UcxBasicAtomicFetchFuture, UcxBasicAtomicFuture,
};
#[cfg(feature = "enable-ucx")]
use crate::lamellae::ucx_lamellae::atomic::UcxAtomicCompareExchangeFuture;
#[cfg(feature = "enable-ucx")]
use crate::lamellae::ucx_lamellae::atomic::{UcxAtomicFetchFuture, UcxAtomicFuture};
use crate::{
    LamellarTask, Remote,
    active_messaging::AMCounters,
    lamellae::{
        CommAllocAddr,
        local_lamellae::atomic::{
            LocalAtomicCompareExchangeFuture, LocalAtomicFetchFuture, LocalAtomicFuture,
        },
        shmem_dist_emu_lamellae::atomic::{
            ShmemDistEmuAtomicCompareExchangeFuture, ShmemDistEmuAtomicFetchFuture,
            ShmemDistEmuAtomicFuture,
        },
    },
    scheduler::Scheduler,
};
use std::any::TypeId;

pub(crate) fn atomic_type_supported<T: 'static>() -> bool {
    let type_id = std::any::TypeId::of::<T>();
    type_id == std::any::TypeId::of::<u8>()
        || type_id == std::any::TypeId::of::<u16>()
        || type_id == std::any::TypeId::of::<u32>()
        || type_id == std::any::TypeId::of::<u64>()
        || type_id == std::any::TypeId::of::<usize>()
        || type_id == std::any::TypeId::of::<i8>()
        || type_id == std::any::TypeId::of::<i16>()
        || type_id == std::any::TypeId::of::<i32>()
        || type_id == std::any::TypeId::of::<i64>()
        || type_id == std::any::TypeId::of::<isize>()
}

use pin_project::pin_project;
use std::{
    cmp::PartialEq,
    mem::MaybeUninit,
    pin::Pin,
    sync::{Arc, atomic::*},
    task::{Context, Poll},
};
// pub(crate) trait NetworkAtomic {
//     fn supported() -> bool {
//         false
//     }
// }
// impl NetworkAtomic for u8 {
//     fn supported() -> bool {
//         true
//     }
// }
// impl NetworkAtomic for u16 {
//     fn supported() -> bool {
//         true
//     }
// }
// impl NetworkAtomic for u32 {
//     fn supported() -> bool {
//         true
//     }
// }
// impl NetworkAtomic for u64 {
//     fn supported() -> bool {
//         true
//     }
// }
// impl NetworkAtomic for usize {
//     fn supported() -> bool {
//         true
//     }
// }
// impl NetworkAtomic for i8 {
//     fn supported() -> bool {
//         true
//     }
// }
// impl NetworkAtomic for i16 {
//     fn supported() -> bool {
//         true
//     }
// }
// impl NetworkAtomic for i32 {
//     fn supported() -> bool {
//         true
//     }
// }
// impl NetworkAtomic for i64 {
//     fn supported() -> bool {
//         true
//     }
// }
// impl NetworkAtomic for isize {
//     fn supported() -> bool {
//         true
//     }
// }

// impl NetworkAtomic for () {}

// impl<T> NetworkAtomic for &T {}

/// A task handle for raw RMDA (put/get) operation
#[must_use = " AtomicOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct AtomicOpHandle<T> {
    #[pin]
    pub(crate) future: AtomicOpFuture<T>,
}

#[pin_project(project = AtomicOpFutureProj)]
pub(crate) enum AtomicOpFuture<T> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicAtomicFuture<T>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricAtomicFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicAtomicFuture<T>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicAtomicFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxAtomicFuture<T>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCAtomicFuture<T>),
    ShmemDistEmu(#[pin] ShmemDistEmuAtomicFuture<T>),
    Shmem(#[pin] ShmemAtomicFuture<T>),
    Local(#[pin] LocalAtomicFuture<T>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote> AtomicOpHandle<T> {
    /// This method will block the calling thread until the associated Array AtomicOp Operation completes
    pub fn block(self) {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            AtomicOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            AtomicOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            AtomicOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            AtomicOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            AtomicOpFuture::Ucx(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            AtomicOpFuture::RofiC(f) => f.block(),
            AtomicOpFuture::ShmemDistEmu(f) => f.block(),
            AtomicOpFuture::Shmem(f) => f.block(),
            AtomicOpFuture::Local(f) => f.block(),
            AtomicOpFuture::Done => already_completed("AtomicOpHandle"),
        }
    }

    /// This method will spawn the associated (raw) AtomicOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<()> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            AtomicOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            AtomicOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            AtomicOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            AtomicOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            AtomicOpFuture::Ucx(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            AtomicOpFuture::RofiC(f) => f.spawn(),
            AtomicOpFuture::ShmemDistEmu(f) => f.spawn(),
            AtomicOpFuture::Shmem(f) => f.spawn(),
            AtomicOpFuture::Local(f) => f.spawn(),
            AtomicOpFuture::Done => already_completed("AtomicOpHandle"),
        }
    }
}

impl<T: Remote> Future for AtomicOpHandle<T> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            AtomicOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            AtomicOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            AtomicOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            AtomicOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            AtomicOpFutureProj::Ucx(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            AtomicOpFutureProj::RofiC(f) => f.poll(cx),
            AtomicOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            AtomicOpFutureProj::Shmem(f) => f.poll(cx),
            AtomicOpFutureProj::Local(f) => f.poll(cx),
            AtomicOpFutureProj::Done => already_completed("AtomicOpHandle"),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(AtomicOpFuture::Done);
        }
        res
    }
}

/// A task handle for a remote atomic fetch-and-modify operation (e.g. `fetch_add`, `fetch_and`, etc.)
/// that returns the previous value of the modified element.
///
/// Can be awaited as a `Future`, [spawned][AtomicFetchOpHandle::spawn] onto the work queue,
/// or [blocked on][AtomicFetchOpHandle::block] from a synchronous context.
#[must_use = " AtomicFetchOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct AtomicFetchOpHandle<T> {
    #[pin]
    pub(crate) future: AtomicFetchOpFuture<T>,
}

#[pin_project(project = AtomicFetchOpFutureProj)]
pub(crate) enum AtomicFetchOpFuture<T> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicAtomicFetchFuture<T>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricAtomicFetchFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicAtomicFetchFuture<T>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicAtomicFetchFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxAtomicFetchFuture<T>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCAtomicFetchFuture<T>),
    ShmemDistEmu(#[pin] ShmemDistEmuAtomicFetchFuture<T>),
    Shmem(#[pin] ShmemAtomicFetchFuture<T>),
    Local(#[pin] LocalAtomicFetchFuture<T>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote> AtomicFetchOpHandle<T> {
    /// This method will block the calling thread until the associated Array AtomicFetchOp Operation completes
    pub fn block(self) -> T {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            AtomicFetchOpFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            AtomicFetchOpFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            AtomicFetchOpFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            AtomicFetchOpFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            AtomicFetchOpFuture::Ucx(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            AtomicFetchOpFuture::RofiC(f) => f.block(),
            AtomicFetchOpFuture::ShmemDistEmu(f) => f.block(),
            AtomicFetchOpFuture::Shmem(f) => f.block(),
            AtomicFetchOpFuture::Local(f) => f.block(),
            AtomicFetchOpFuture::Done => already_completed("AtomicFetchOpHandle"),
        }
    }

    /// This method will spawn the associated (raw) AtomicFetchOp Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<T> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            AtomicFetchOpFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            AtomicFetchOpFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            AtomicFetchOpFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            AtomicFetchOpFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            AtomicFetchOpFuture::Ucx(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            AtomicFetchOpFuture::RofiC(f) => f.spawn(),
            AtomicFetchOpFuture::ShmemDistEmu(f) => f.spawn(),
            AtomicFetchOpFuture::Shmem(f) => f.spawn(),
            AtomicFetchOpFuture::Local(f) => f.spawn(),
            AtomicFetchOpFuture::Done => already_completed("AtomicFetchOpHandle"),
        }
    }
}

impl<T: Remote> Future for AtomicFetchOpHandle<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            AtomicFetchOpFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            AtomicFetchOpFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            AtomicFetchOpFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            AtomicFetchOpFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            AtomicFetchOpFutureProj::Ucx(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            AtomicFetchOpFutureProj::RofiC(f) => f.poll(cx),
            AtomicFetchOpFutureProj::ShmemDistEmu(f) => f.poll(cx),
            AtomicFetchOpFutureProj::Shmem(f) => f.poll(cx),
            AtomicFetchOpFutureProj::Local(f) => f.poll(cx),
            AtomicFetchOpFutureProj::Done => already_completed("AtomicFetchOpHandle"),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(AtomicFetchOpFuture::Done);
        }
        res
    }
}

/// A task handle for a remote atomic compare-and-exchange operation.
///
/// Resolves to `Ok(previous_value)` if the exchange succeeded (the current value matched `old`)
/// or `Err(current_value)` if it failed (the current value did not match `old`).
///
/// Can be awaited as a `Future`, [spawned][AtomicCompareExchangeOpHandle::spawn] onto the work queue,
/// or [blocked on][AtomicCompareExchangeOpHandle::block] from a synchronous context.
#[must_use = " AtomicCompareExchangeOpHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct AtomicCompareExchangeOpHandle<T> {
    #[pin]
    pub(crate) future: AtomicCompareExchangeFuture<T>,
}

#[pin_project(project = AtomicCompareExchangeFutureProj)]
pub(crate) enum AtomicCompareExchangeFuture<T> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicAtomicCompareExchangeFuture<T>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricAtomicCompareExchangeFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicAtomicCompareExchangeFuture<T>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicAtomicCompareExchangeFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxAtomicCompareExchangeFuture<T>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCAtomicCompareExchangeFuture<T>),
    ShmemDistEmu(#[pin] ShmemDistEmuAtomicCompareExchangeFuture<T>),
    Shmem(#[pin] ShmemAtomicCompareExchangeFuture<T>),
    Local(#[pin] LocalAtomicCompareExchangeFuture<T>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote + PartialEq> AtomicCompareExchangeOpHandle<T> {
    /// This method will block the calling thread until the associated AtomicCompareExchange Operation completes.
    ///
    /// Returns `Ok(previous_value)` if the exchange succeeded, or `Err(current_value)` if it failed.
    pub fn block(self) -> Result<T, T> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            AtomicCompareExchangeFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            AtomicCompareExchangeFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            AtomicCompareExchangeFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            AtomicCompareExchangeFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            AtomicCompareExchangeFuture::Ucx(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            AtomicCompareExchangeFuture::RofiC(f) => f.block(),
            AtomicCompareExchangeFuture::ShmemDistEmu(f) => f.block(),
            AtomicCompareExchangeFuture::Shmem(f) => f.block(),
            AtomicCompareExchangeFuture::Local(f) => f.block(),
            AtomicCompareExchangeFuture::Done => already_completed("AtomicCompareExchangeOpHandle"),
        }
    }

    /// This method will spawn the associated (raw) AtomicCompareExchange Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete.
    /// Resolves to `Ok(previous_value)` on success or `Err(current_value)` on failure.
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<Result<T, T>> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            AtomicCompareExchangeFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            AtomicCompareExchangeFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            AtomicCompareExchangeFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            AtomicCompareExchangeFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            AtomicCompareExchangeFuture::Ucx(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            AtomicCompareExchangeFuture::RofiC(f) => f.spawn(),
            AtomicCompareExchangeFuture::ShmemDistEmu(f) => f.spawn(),
            AtomicCompareExchangeFuture::Shmem(f) => f.spawn(),
            AtomicCompareExchangeFuture::Local(f) => f.spawn(),
            AtomicCompareExchangeFuture::Done => already_completed("AtomicCompareExchangeOpHandle"),
        }
    }
}

impl<T: Remote + PartialEq> Future for AtomicCompareExchangeOpHandle<T> {
    type Output = Result<T, T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            AtomicCompareExchangeFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            AtomicCompareExchangeFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            AtomicCompareExchangeFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            AtomicCompareExchangeFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            AtomicCompareExchangeFutureProj::Ucx(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            AtomicCompareExchangeFutureProj::RofiC(f) => f.poll(cx),
            AtomicCompareExchangeFutureProj::ShmemDistEmu(f) => f.poll(cx),
            AtomicCompareExchangeFutureProj::Shmem(f) => f.poll(cx),
            AtomicCompareExchangeFutureProj::Local(f) => f.poll(cx),
            AtomicCompareExchangeFutureProj::Done => {
                already_completed("AtomicCompareExchangeOpHandle")
            }
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(AtomicCompareExchangeFuture::Done);
        }
        res
    }
}

// we need to pin box the values in the AtomicOp because these will be passed as input to the remote operation, and their address need to remain stable for the duration of the operation,
//
// LF-ATOMOP1: this is what makes a network atomic's operand outlive every move of the future that owns it. The
// ticketed libfabric atomics post `src()`, a pointer into this box, without FI_INJECT, so the provider may read it at
// any time until the op's completion is seen. `block()` moves its future into the
// `block_in_place` closure after posting, and an `Unpin` handle can be moved by its owner between polls; neither
// moves the box's contents. The box is freed with the future, after completion (or in its `Drop`, which waits for
// the op first, LF-COLLDROP1). Keep every operand boxed: an inline `T` here would give the provider a stale pointer
// after such a move. A compile-time assertion below and the `operand_address_survives_moves` test check this.
// #[allow(dead_code)]
pub(crate) enum AtomicOp<T> {
    // Non-fetch operations
    Min(Pin<Box<T>>),
    Max(Pin<Box<T>>),
    Sum(Pin<Box<T>>),
    Sub(Pin<Box<T>>), // backends only expose a sum/add op, we expose subtraction via negating the value and using sum/add
    Prod(Pin<Box<T>>),
    BitOr(Pin<Box<T>>),
    BitXor(Pin<Box<T>>),
    BitAnd(Pin<Box<T>>),
    Write(Pin<Box<T>>),
    // Fetch operations (return the old value)
    FetchMin(Pin<Box<T>>),
    FetchMax(Pin<Box<T>>),
    FetchSum(Pin<Box<T>>),
    FetchSub(Pin<Box<T>>),
    FetchProd(Pin<Box<T>>),
    FetchBitOr(Pin<Box<T>>),
    FetchBitXor(Pin<Box<T>>),
    FetchBitAnd(Pin<Box<T>>),
    // The operand is only a zero-filled buffer that some backends need as a source (ucx atomic_get, the rofi and
    // libfabric operand pointers); it is never read as a `T`, so it is a `MaybeUninit` and any `T` is allowed
    // (an all-zero `T` need not be valid). Build it with `AtomicOp::read`.
    #[allow(
        dead_code,
        reason = "the operand is read only by the ucx, rofi_c and libfabric backends"
    )]
    Read(Pin<Box<MaybeUninit<T>>>), // ucx requires us to do a fetch-add with an addend of 0 in order to do a remote read, so we can use the FetchSum variant with an addend of 0 for that case, but we want to be able to distinguish that from an actual fetch-add operation where the addend is 0, so we have a separate Read variant for that case
    // Only matched since the capability checks take `AtomicOpType`; dropping it touches every backend's atomic paths, so it
    // goes with the backend merges (C-2).
    #[expect(dead_code, reason = "no longer constructed; see the comment above")]
    // Compare-and-swap  we have a CAS variant to report if the backend supports native CAS, but the actual old and new values will be passed directly to the CommAllocAtomic::atomic_compare_exchange method rather than being stored in the AtomicOp variant
    Cas,
}

// LF-ATOMOP1: an `AtomicOp` holds its operand behind a pointer, never inline (see the comment on the type), so its
// size does not grow with the operand's.
const _: () =
    assert!(std::mem::size_of::<AtomicOp<[u64; 8]>>() == std::mem::size_of::<AtomicOp<u8>>());

/// The operation of an [`AtomicOp`] without its operand: what the capability checks (`CommInfo::atomic_op_avail`) take,
/// so asking whether a backend supports an op for `T` needs no `T` value. There is no `Sub`: every backend implements
/// subtraction as a sum of the negated operand, so `Sub`/`FetchSub` map to `Sum`/`FetchSum`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AtomicOpType {
    Min,
    Max,
    Sum,
    Prod,
    BitOr,
    BitXor,
    BitAnd,
    Write,
    FetchMin,
    FetchMax,
    FetchSum,
    FetchProd,
    FetchBitOr,
    FetchBitXor,
    FetchBitAnd,
    Read,
    Cas,
}

impl<T> AtomicOp<T> {
    /// This op's [`AtomicOpType`].
    #[cfg(feature = "enable-rofi-c")]
    pub(crate) fn op_type(&self) -> AtomicOpType {
        match self {
            AtomicOp::Min(_) => AtomicOpType::Min,
            AtomicOp::Max(_) => AtomicOpType::Max,
            AtomicOp::Sum(_) => AtomicOpType::Sum,
            AtomicOp::Sub(_) => AtomicOpType::Sum,
            AtomicOp::Prod(_) => AtomicOpType::Prod,
            AtomicOp::BitOr(_) => AtomicOpType::BitOr,
            AtomicOp::BitXor(_) => AtomicOpType::BitXor,
            AtomicOp::BitAnd(_) => AtomicOpType::BitAnd,
            AtomicOp::Write(_) => AtomicOpType::Write,
            AtomicOp::FetchMin(_) => AtomicOpType::FetchMin,
            AtomicOp::FetchMax(_) => AtomicOpType::FetchMax,
            AtomicOp::FetchSum(_) => AtomicOpType::FetchSum,
            AtomicOp::FetchSub(_) => AtomicOpType::FetchSum,
            AtomicOp::FetchProd(_) => AtomicOpType::FetchProd,
            AtomicOp::FetchBitOr(_) => AtomicOpType::FetchBitOr,
            AtomicOp::FetchBitXor(_) => AtomicOpType::FetchBitXor,
            AtomicOp::FetchBitAnd(_) => AtomicOpType::FetchBitAnd,
            AtomicOp::Read(_) => AtomicOpType::Read,
            AtomicOp::Cas => AtomicOpType::Cas,
        }
    }
}

impl<T> AtomicOp<T> {
    /// An atomic load: [`AtomicOp::Read`] with its zero-filled placeholder operand.
    pub(crate) fn read() -> Self {
        AtomicOp::Read(Box::pin(MaybeUninit::zeroed()))
    }
}

/// AUDIT-ATOMSUB1: `-v` as a new value, for the element types the network atomics support; `None` for any other type.
/// Integers wrap (two's complement), so `x + (-v) == x - v` for signed and unsigned types alike. Floats flip the sign,
/// and IEEE 754 defines `x - v` as `x + (-v)`, so the sum is exact. (The negation this replaces complemented the bytes
/// of any `T`, which for `f32`/`f64` is not `-v`.) The type tests compare `TypeId`s, which are known at compile time,
/// so each instance compiles to one `wrapping_neg` or one sign flip.
fn negated<T: Copy + 'static>(v: T) -> Option<T> {
    use std::any::Any;
    let v = &v as &dyn Any;
    macro_rules! negate_as {
        ($($t:ty => $neg:expr),* $(,)?) => {
            $(
                if let Some(&x) = v.downcast_ref::<$t>() {
                    let n: $t = $neg(x);
                    return (&n as &dyn Any).downcast_ref::<T>().copied();
                }
            )*
        };
    }
    negate_as!(
        u8 => u8::wrapping_neg, u16 => u16::wrapping_neg, u32 => u32::wrapping_neg, u64 => u64::wrapping_neg,
        u128 => u128::wrapping_neg, usize => usize::wrapping_neg, i8 => i8::wrapping_neg, i16 => i16::wrapping_neg,
        i32 => i32::wrapping_neg, i64 => i64::wrapping_neg, i128 => i128::wrapping_neg, isize => isize::wrapping_neg,
        f32 => |x: f32| -x, f64 => |x: f64| -x,
    );
    None
}

impl<T: Copy + 'static> AtomicOp<T> {
    /// AUDIT-ATOMSUB1: rewrites `Sub(v)` as `Sum(-v)` and `FetchSub(v)` as `FetchSum(-v)`, once, before the op reaches a
    /// backend; every other op is returned unchanged.
    ///
    /// The network backends only have an add, and each used to negate the operand in place every time it issued the op.
    /// `atomic_op_all` issues one op to every PE, so the sign flipped from PE to PE: PEs 0, 2, ... were subtracted from
    /// and PEs 1, 3, ... added to (and on the backends with an on-node CPU path, an on-node PE after a remote one got the
    /// already negated operand through a native subtract). The op is owned here, so nothing else can observe its
    /// operand; it is negated in its own box (which stays where the backends need it: the operand of a non-injected
    /// atomic must live until the op completes) and retagged as a sum, so no issue path writes to it and issuing it any
    /// number of times is the same. It replaces one negation per issued PE, which also allocated, so this costs less.
    /// Types other than the integers and floats (which no network backend supports) keep their `Sub`/`FetchSub`.
    pub(crate) fn sub_as_sum(self) -> Self {
        match self {
            AtomicOp::Sub(mut v) => match negated(*v) {
                Some(n) => {
                    v.set(n);
                    AtomicOp::Sum(v)
                }
                None => AtomicOp::Sub(v),
            },
            AtomicOp::FetchSub(mut v) => match negated(*v) {
                Some(n) => {
                    v.set(n);
                    AtomicOp::FetchSum(v)
                }
                None => AtomicOp::FetchSub(v),
            },
            op => op,
        }
    }
}

impl<T> std::fmt::Debug for AtomicOp<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AtomicOp::Min(_) => write!(f, "Min"),
            AtomicOp::Max(_) => write!(f, "Max"),
            AtomicOp::Sum(_) => write!(f, "Sum"),
            AtomicOp::Sub(_) => write!(f, "Sub"),
            AtomicOp::Prod(_) => write!(f, "Prod"),
            AtomicOp::BitOr(_) => write!(f, "BitOr"),
            AtomicOp::BitXor(_) => write!(f, "BitXor"),
            AtomicOp::BitAnd(_) => write!(f, "BitAnd"),
            AtomicOp::Write(_) => write!(f, "Write"),
            AtomicOp::FetchMin(_) => write!(f, "FetchMin"),
            AtomicOp::FetchMax(_) => write!(f, "FetchMax"),
            AtomicOp::FetchSum(_) => write!(f, "FetchSum"),
            AtomicOp::FetchSub(_) => write!(f, "FetchSub"),
            AtomicOp::FetchProd(_) => write!(f, "FetchProd"),
            AtomicOp::FetchBitOr(_) => write!(f, "FetchBitOr"),
            AtomicOp::FetchBitXor(_) => write!(f, "FetchBitXor"),
            AtomicOp::FetchBitAnd(_) => write!(f, "FetchBitAnd"),
            AtomicOp::Read(_) => write!(f, "Read"),
            AtomicOp::Cas => write!(f, "Cas"),
        }
    }
}

impl<T> AtomicOp<T> {
    #[cfg(any(
        feature = "enable-libfabric-safe-basic",
        feature = "enable-libfabric-basic",
        feature = "enable-libfabric",
    ))]
    pub(crate) fn src(&self) -> *const T {
        match self {
            AtomicOp::Min(val)
            | AtomicOp::Max(val)
            | AtomicOp::Sum(val)
            | AtomicOp::Sub(val)
            | AtomicOp::Prod(val)
            | AtomicOp::BitOr(val)
            | AtomicOp::BitXor(val)
            | AtomicOp::BitAnd(val)
            | AtomicOp::Write(val)
            | AtomicOp::FetchMin(val)
            | AtomicOp::FetchMax(val)
            | AtomicOp::FetchSum(val)
            | AtomicOp::FetchSub(val)
            | AtomicOp::FetchProd(val)
            | AtomicOp::FetchBitOr(val)
            | AtomicOp::FetchBitXor(val)
            | AtomicOp::FetchBitAnd(val) => val.as_ref().get_ref(),
            AtomicOp::Read(zero) => zero.as_ptr(),
            AtomicOp::Cas => panic!("CAS operations do not have a source value"),
        }
    }
}

pub(crate) trait CommAllocAtomic {
    fn atomic_op<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> AtomicOpHandle<T>;
    fn atomic_op_blocking<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    );
    fn atomic_op_unmanaged<T: Remote>(&self, op: AtomicOp<T>, pe: usize, offset: usize);
    fn atomic_op_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        offset: usize,
    ) -> AtomicOpHandle<T>;
    fn atomic_op_all_unmanaged<T: Remote>(&self, op: AtomicOp<T>, offset: usize);
    fn atomic_fetch_op<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> AtomicFetchOpHandle<T>;
    fn atomic_fetch_op_blocking<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> T;
    fn atomic_compare_exchange<T: Remote + PartialEq>(
        &self,
        _scheduler: &Arc<Scheduler>,
        _counters: Option<Arc<[Arc<AMCounters>]>>,
        _current: T,
        _new: T,
        _pe: usize,
        _offset: usize,
    ) -> AtomicCompareExchangeOpHandle<T> {
        panic!("atomic_compare_exchange not supported for this backend")
    }
    fn atomic_compare_exchange_blocking<T: Remote + PartialEq>(
        &self,
        _scheduler: &Arc<Scheduler>,
        _current: T,
        _new: T,
        _pe: usize,
        _offset: usize,
    ) -> Result<T, T> {
        panic!("atomic_compare_exchange_blocking not supported for this backend")
    }
}

/// Atomic operations on a plain integer that lives in memory shared with other threads or PEs.
///
/// Every method takes a raw pointer, not a reference: the word is concurrently modified by others, so no `&` or
/// `&mut` to the integer may exist while an operation runs.
///
/// # Safety
///
/// For every method, `ptr` must point to a valid, properly aligned `Self` that is only accessed atomically (by this
/// trait or any other atomic operation) for the duration of the call.
pub(crate) trait AsAtomic: Copy + std::fmt::Debug {
    unsafe fn load(ptr: *const Self) -> Self;
    unsafe fn store(ptr: *mut Self, val: Self);
    unsafe fn swap(ptr: *mut Self, val: Self) -> Self;
    unsafe fn fetch_add(ptr: *mut Self, val: Self) -> Self;
    unsafe fn fetch_mul(ptr: *mut Self, val: Self) -> Self;
    unsafe fn fetch_sub(ptr: *mut Self, val: Self) -> Self;
    unsafe fn fetch_and(ptr: *mut Self, val: Self) -> Self;
    unsafe fn fetch_or(ptr: *mut Self, val: Self) -> Self;
    unsafe fn fetch_xor(ptr: *mut Self, val: Self) -> Self;
    unsafe fn fetch_max(ptr: *mut Self, val: Self) -> Self;
    unsafe fn fetch_min(ptr: *mut Self, val: Self) -> Self;
    unsafe fn compare_exchange(ptr: *mut Self, current: Self, new: Self) -> Result<Self, Self>;
}

//create a macro the implements AsAtomic for all the primitive integer types
macro_rules! impl_as_atomic {
    ($(($t:ty,$a:ty)),*) => {
        $(
            impl AsAtomic for $t {
                unsafe fn load(ptr: *const Self) -> Self {
                    // SAFETY: the caller guarantees `ptr` is valid, aligned and only accessed atomically.
                    unsafe { <$a>::from_ptr(ptr.cast_mut()) }.load(Ordering::SeqCst)
                }
                unsafe fn store(ptr: *mut Self, val: Self) {
                    // SAFETY: the caller guarantees `ptr` is valid, aligned and only accessed atomically.
                    unsafe { <$a>::from_ptr(ptr) }.store(val, Ordering::SeqCst);
                }
                unsafe fn swap(ptr: *mut Self, val: Self) -> Self {
                    // SAFETY: the caller guarantees `ptr` is valid, aligned and only accessed atomically.
                    unsafe { <$a>::from_ptr(ptr) }.swap(val, Ordering::SeqCst)
                }
                unsafe fn fetch_add(ptr: *mut Self, val: Self) -> Self {
                    // SAFETY: the caller guarantees `ptr` is valid, aligned and only accessed atomically.
                    unsafe { <$a>::from_ptr(ptr) }.fetch_add(val, Ordering::SeqCst)
                }
                unsafe fn fetch_mul(ptr: *mut Self, val: Self) -> Self {
                    // SAFETY: the caller guarantees `ptr` is valid, aligned and only accessed atomically.
                    let atomic = unsafe { <$a>::from_ptr(ptr) };
                    let mut cur = atomic.load(Ordering::SeqCst);
                    let mut new = cur.wrapping_mul(val);
                    while atomic
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = atomic.load(Ordering::SeqCst);
                        new = cur.wrapping_mul(val);
                    }
                    cur
                }
                unsafe fn fetch_sub(ptr: *mut Self, val: Self) -> Self {
                    // SAFETY: the caller guarantees `ptr` is valid, aligned and only accessed atomically.
                    unsafe { <$a>::from_ptr(ptr) }.fetch_sub(val, Ordering::SeqCst)
                }
                unsafe fn fetch_and(ptr: *mut Self, val: Self) -> Self {
                    // SAFETY: the caller guarantees `ptr` is valid, aligned and only accessed atomically.
                    unsafe { <$a>::from_ptr(ptr) }.fetch_and(val, Ordering::SeqCst)
                }
                unsafe fn fetch_or(ptr: *mut Self, val: Self) -> Self {
                    // SAFETY: the caller guarantees `ptr` is valid, aligned and only accessed atomically.
                    unsafe { <$a>::from_ptr(ptr) }.fetch_or(val, Ordering::SeqCst)
                }
                unsafe fn fetch_xor(ptr: *mut Self, val: Self) -> Self {
                    // SAFETY: the caller guarantees `ptr` is valid, aligned and only accessed atomically.
                    unsafe { <$a>::from_ptr(ptr) }.fetch_xor(val, Ordering::SeqCst)
                }
                unsafe fn fetch_max(ptr: *mut Self, val: Self) -> Self {
                    // SAFETY: the caller guarantees `ptr` is valid, aligned and only accessed atomically.
                    unsafe { <$a>::from_ptr(ptr) }.fetch_max(val, Ordering::SeqCst)
                }
                unsafe fn fetch_min(ptr: *mut Self, val: Self) -> Self {
                    // SAFETY: the caller guarantees `ptr` is valid, aligned and only accessed atomically.
                    unsafe { <$a>::from_ptr(ptr) }.fetch_min(val, Ordering::SeqCst)
                }
                unsafe fn compare_exchange(ptr: *mut Self, current: Self, new: Self) -> Result<Self, Self> {
                    // SAFETY: the caller guarantees `ptr` is valid, aligned and only accessed atomically.
                    unsafe { <$a>::from_ptr(ptr) }.compare_exchange(current, new, Ordering::SeqCst, Ordering::SeqCst)
                }
            }
        )*
    };
}

impl_as_atomic!(
    (u8, AtomicU8),
    (u16, AtomicU16),
    (u32, AtomicU32),
    (u64, AtomicU64),
    (usize, AtomicUsize),
    (i8, AtomicI8),
    (i16, AtomicI16),
    (i32, AtomicI32),
    (i64, AtomicI64),
    (isize, AtomicIsize)
);

//TODO maybe I need to change this to mutable reference? so that the compiler knows we are changing the data?

// The `net_atomic_*` fns pick the `typed_*` instance whose integer type `A` is `T` itself (by TypeId; the chains fold
// to a constant per instantiation) and call it through one unsafe call.
//
// NOT fully justified (BE-COMM1): they are safe fns, but the `typed_*` contract needs `dst_addr` (and `result`) to be a
// valid, aligned, live `T` with no conflicting non-atomic access. Every caller (the shmem-dist-emu, local and
// libfabric-basic backends) passes an address it resolved from a registered allocation plus an offset, which is what
// makes the calls sound today; the fns should be `unsafe fn` with those callers stating it.

pub(crate) fn net_atomic_op<T: 'static>(op: &AtomicOp<T>, dst_addr: &CommAllocAddr) {
    let typed: unsafe fn(&AtomicOp<T>, *const ()) = if TypeId::of::<T>() == TypeId::of::<u8>() {
        erase_op::<u8, T>
    } else if TypeId::of::<T>() == TypeId::of::<u16>() {
        erase_op::<u16, T>
    } else if TypeId::of::<T>() == TypeId::of::<u32>() {
        erase_op::<u32, T>
    } else if TypeId::of::<T>() == TypeId::of::<u64>() {
        erase_op::<u64, T>
    } else if TypeId::of::<T>() == TypeId::of::<usize>() {
        erase_op::<usize, T>
    } else if TypeId::of::<T>() == TypeId::of::<i8>() {
        erase_op::<i8, T>
    } else if TypeId::of::<T>() == TypeId::of::<i16>() {
        erase_op::<i16, T>
    } else if TypeId::of::<T>() == TypeId::of::<i32>() {
        erase_op::<i32, T>
    } else if TypeId::of::<T>() == TypeId::of::<i64>() {
        erase_op::<i64, T>
    } else if TypeId::of::<T>() == TypeId::of::<isize>() {
        erase_op::<isize, T>
    } else {
        panic!("Unsupported atomic operation type");
    };
    // SAFETY: `typed` is `erase_op::<A, T>` (so `typed_atomic_op::<A, T>`) with `A` == `T` (TypeId), so the type
    // requirement holds; the address requirements are the callers' obligation, see BE-COMM1 above.
    unsafe { typed(op, dst_addr.as_ptr::<()>()) }
}

pub(crate) fn net_atomic_fetch_op<T: 'static>(
    op: &AtomicOp<T>,
    dst_addr: &CommAllocAddr,
    result: *mut T,
) {
    let typed: unsafe fn(&AtomicOp<T>, *const (), *mut T) =
        if TypeId::of::<T>() == TypeId::of::<u8>() {
            erase_fetch_op::<u8, T>
        } else if TypeId::of::<T>() == TypeId::of::<u16>() {
            erase_fetch_op::<u16, T>
        } else if TypeId::of::<T>() == TypeId::of::<u32>() {
            erase_fetch_op::<u32, T>
        } else if TypeId::of::<T>() == TypeId::of::<u64>() {
            erase_fetch_op::<u64, T>
        } else if TypeId::of::<T>() == TypeId::of::<usize>() {
            erase_fetch_op::<usize, T>
        } else if TypeId::of::<T>() == TypeId::of::<i8>() {
            erase_fetch_op::<i8, T>
        } else if TypeId::of::<T>() == TypeId::of::<i16>() {
            erase_fetch_op::<i16, T>
        } else if TypeId::of::<T>() == TypeId::of::<i32>() {
            erase_fetch_op::<i32, T>
        } else if TypeId::of::<T>() == TypeId::of::<i64>() {
            erase_fetch_op::<i64, T>
        } else if TypeId::of::<T>() == TypeId::of::<isize>() {
            erase_fetch_op::<isize, T>
        } else {
            panic!("Unsupported atomic operation type");
        };
    // SAFETY: `typed` is `erase_fetch_op::<A, T>` (so `typed_atomic_fetch_op`) with `A` == `T` (TypeId), so the type
    // requirement holds; the address and `result` requirements are the callers' obligation, see BE-COMM1 above.
    unsafe { typed(op, dst_addr.as_ptr::<()>(), result) }
}

pub(crate) fn net_atomic_compare_exchange<T: Copy + 'static>(
    current: T,
    new: T,
    dst_addr: &CommAllocAddr,
) -> Result<T, T> {
    let typed: unsafe fn(T, T, *const ()) -> Result<T, T> =
        if TypeId::of::<T>() == TypeId::of::<u8>() {
            erase_compare_exchange::<u8, T>
        } else if TypeId::of::<T>() == TypeId::of::<u16>() {
            erase_compare_exchange::<u16, T>
        } else if TypeId::of::<T>() == TypeId::of::<u32>() {
            erase_compare_exchange::<u32, T>
        } else if TypeId::of::<T>() == TypeId::of::<u64>() {
            erase_compare_exchange::<u64, T>
        } else if TypeId::of::<T>() == TypeId::of::<usize>() {
            erase_compare_exchange::<usize, T>
        } else if TypeId::of::<T>() == TypeId::of::<i8>() {
            erase_compare_exchange::<i8, T>
        } else if TypeId::of::<T>() == TypeId::of::<i16>() {
            erase_compare_exchange::<i16, T>
        } else if TypeId::of::<T>() == TypeId::of::<i32>() {
            erase_compare_exchange::<i32, T>
        } else if TypeId::of::<T>() == TypeId::of::<i64>() {
            erase_compare_exchange::<i64, T>
        } else if TypeId::of::<T>() == TypeId::of::<isize>() {
            erase_compare_exchange::<isize, T>
        } else {
            panic!("Unsupported atomic operation type");
        };
    // SAFETY: `typed` is `erase_compare_exchange::<A, T>` with `A` == `T` (TypeId), so the type requirement
    // holds; the address requirements are the callers' obligation, see BE-COMM1 above.
    unsafe { typed(current, new, dst_addr.as_ptr::<()>()) }
}

/// `typed_atomic_op` with an untyped destination, so that every `A` instance has the same fn pointer type.
///
/// # Safety
/// As `typed_atomic_op`, with `dst` pointing to the `A`.
unsafe fn erase_op<A: AsAtomic, T>(op: &AtomicOp<T>, dst: *const ()) {
    // SAFETY: forwarded; the caller upholds `typed_atomic_op`'s contract for `dst` as an `A`.
    unsafe { typed_atomic_op::<A, T>(op, dst.cast::<A>()) }
}

/// `typed_atomic_fetch_op` with an untyped destination (see `erase_op`).
///
/// # Safety
/// As `typed_atomic_fetch_op`, with `dst` pointing to the `A`.
unsafe fn erase_fetch_op<A: AsAtomic, T>(op: &AtomicOp<T>, dst: *const (), result: *mut T) {
    // SAFETY: forwarded; the caller upholds `typed_atomic_fetch_op`'s contract for `dst` as an `A` and for `result`.
    unsafe { typed_atomic_fetch_op::<A, T>(op, dst.cast::<A>(), result) }
}

/// `typed_atomic_compare_exchange` with an untyped destination (see `erase_op`).
///
/// # Safety
/// As `typed_atomic_compare_exchange`, with `dst` pointing to the `A`.
unsafe fn erase_compare_exchange<A: AsAtomic, T: Copy>(
    current: T,
    new: T,
    dst: *const (),
) -> Result<T, T> {
    // SAFETY: forwarded; the caller upholds `typed_atomic_compare_exchange`'s contract for `dst` as an `A`.
    unsafe { typed_atomic_compare_exchange::<A, T>(current, new, dst.cast::<A>()) }
}

/// # Safety
/// `dst` must point to a valid, aligned `A`, `A` must be the integer type matching `T` (same size and layout), and no conflicting non-atomic access to `*dst` may occur during the call.
unsafe fn typed_atomic_op<A: AsAtomic, T>(op: &AtomicOp<T>, dst: *const A) {
    // SAFETY: `AtomicOp<A>` and `AtomicOp<T>` are only transmuted for `A` being the same-size integer type matching `T` (selected by the TypeId dispatch in the callers), so the layouts agree.
    let op = unsafe { std::mem::transmute::<&AtomicOp<T>, &AtomicOp<A>>(op) };
    match op {
        AtomicOp::Write(val) => {
            // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
            unsafe { A::store(dst.cast_mut(), **val) };
        }
        AtomicOp::Sum(val) => {
            // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
            unsafe { A::fetch_add(dst.cast_mut(), **val) };
        }
        AtomicOp::Sub(val) => {
            // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
            unsafe { A::fetch_sub(dst.cast_mut(), **val) };
        }
        AtomicOp::Prod(val) => {
            // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
            unsafe { A::fetch_mul(dst.cast_mut(), **val) };
        }
        AtomicOp::BitOr(val) => {
            // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
            unsafe { A::fetch_or(dst.cast_mut(), **val) };
        }
        AtomicOp::BitXor(val) => {
            // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
            unsafe { A::fetch_xor(dst.cast_mut(), **val) };
        }
        AtomicOp::BitAnd(val) => {
            // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
            unsafe { A::fetch_and(dst.cast_mut(), **val) };
        }
        AtomicOp::Read(_) => {
            panic!("Read atomic op not supported in this context");
        }
        AtomicOp::Cas => {
            panic!("Cas atomic op not supported in this context");
        }
        AtomicOp::Min(val) => {
            // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
            unsafe { A::fetch_min(dst.cast_mut(), **val) };
        }
        AtomicOp::Max(val) => {
            // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
            unsafe { A::fetch_max(dst.cast_mut(), **val) };
        }
        AtomicOp::FetchMin(_)
        | AtomicOp::FetchMax(_)
        | AtomicOp::FetchSum(_)
        | AtomicOp::FetchSub(_)
        | AtomicOp::FetchProd(_)
        | AtomicOp::FetchBitOr(_)
        | AtomicOp::FetchBitXor(_)
        | AtomicOp::FetchBitAnd(_) => {
            panic!("Fetch atomic ops must use the fetch path");
        }
    }
}

/// # Safety
/// As for `typed_atomic_op`, and `result` must additionally point to writable, aligned storage for a `T`.
unsafe fn typed_atomic_fetch_op<A: AsAtomic, T>(op: &AtomicOp<T>, dst: *const A, result: *mut T) {
    // SAFETY: `AtomicOp<A>` and `AtomicOp<T>` are only transmuted for `A` being the same-size integer type matching `T` (selected by the TypeId dispatch in the callers), so the layouts agree.
    let op = unsafe { std::mem::transmute::<&AtomicOp<T>, &AtomicOp<A>>(op) };
    let res = match op {
        // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
        AtomicOp::FetchMin(val) => unsafe { A::fetch_min(dst.cast_mut(), **val) },
        // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
        AtomicOp::FetchMax(val) => unsafe { A::fetch_max(dst.cast_mut(), **val) },
        // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
        AtomicOp::FetchSum(val) => unsafe { A::fetch_add(dst.cast_mut(), **val) },
        // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
        AtomicOp::FetchSub(val) => unsafe { A::fetch_sub(dst.cast_mut(), **val) },
        // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
        AtomicOp::FetchProd(val) => unsafe { A::fetch_mul(dst.cast_mut(), **val) },
        // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
        AtomicOp::FetchBitOr(val) => unsafe { A::fetch_or(dst.cast_mut(), **val) },
        // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
        AtomicOp::FetchBitXor(val) => unsafe { A::fetch_xor(dst.cast_mut(), **val) },
        // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
        AtomicOp::FetchBitAnd(val) => unsafe { A::fetch_and(dst.cast_mut(), **val) },
        // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
        AtomicOp::Read(_) => unsafe { A::load(dst) },
        // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, properly aligned `A` that is only accessed atomically-by-protocol (no conflicting non-atomic access) for the duration of the op.
        AtomicOp::Write(val) => unsafe { A::swap(dst.cast_mut(), **val) },
        AtomicOp::Cas => panic!("Cas atomic op not supported in this context"),
        // Reject non-fetch variants in fetch path
        AtomicOp::Min(_)
        | AtomicOp::Max(_)
        | AtomicOp::Sum(_)
        | AtomicOp::Sub(_)
        | AtomicOp::Prod(_)
        | AtomicOp::BitOr(_)
        | AtomicOp::BitXor(_)
        | AtomicOp::BitAnd(_) => {
            panic!("Non-fetch atomic ops must use the non-fetch path");
        }
    };
    // SAFETY: the caller guarantees `result` points to writable, aligned storage for a `T`, which has the same size and layout as `A` here.
    unsafe { result.cast::<A>().write(res) };
}

/// # Safety
/// `dst` must point to a valid, aligned `A`, `A` must be the integer type matching `T` (same size and layout), and no conflicting non-atomic access to `*dst` may occur during the call.
unsafe fn typed_atomic_compare_exchange<A: AsAtomic, T: Copy>(
    current: T,
    new: T,
    dst: *const A,
) -> Result<T, T> {
    // SAFETY: `A` is the same-size integer type matching `T` (TypeId dispatch in the callers); the reference is to a live local, so reading it as `A` is valid (alignment of `A` is assumed to be satisfied by the local `T`).
    let current = unsafe { *(&raw const current).cast::<A>() };
    // SAFETY: `A` is the same-size integer type matching `T` (TypeId dispatch in the callers); the reference is to a live local, so reading it as `A` is valid (alignment of `A` is assumed to be satisfied by the local `T`).
    let new = unsafe { *(&raw const new).cast::<A>() };
    // SAFETY: the caller of this unsafe fn guarantees `dst` points to a valid, aligned `A` with no conflicting non-atomic access for the duration of the op.
    match unsafe { A::compare_exchange(dst.cast_mut(), current, new) } {
        // SAFETY: `old` is a live local `A` with the same size as `T`; the read reinterprets it back as the original `T`.
        Ok(old) => Ok(unsafe { *(&raw const old).cast::<T>() }),
        // SAFETY: `old` is a live local `A` with the same size as `T`; the read reinterprets it back as the original `T`.
        Err(old) => Err(unsafe { *(&raw const old).cast::<T>() }),
    }
}

//TODO compare and swap

#[cfg(test)]
mod tests {
    use super::AtomicOp;
    use std::num::NonZeroU64;
    use std::pin::Pin;

    fn assert_zero_filled<T>() {
        let AtomicOp::Read(zero) = AtomicOp::<T>::read() else {
            panic!("AtomicOp::read() must build a Read")
        };
        assert_eq!(size_of_val(&*zero), size_of::<T>());
        // SAFETY: `MaybeUninit::zeroed` initialized all `size_of::<T>()` bytes behind `zero`, so they can be read as
        // `u8`s (no `T` is formed).
        let bytes =
            unsafe { std::slice::from_raw_parts(zero.as_ptr().cast::<u8>(), size_of::<T>()) };
        assert!(bytes.iter().all(|&b| b == 0));
    }

    /// MR-ATOM-ZERO: the load placeholder used to be `mem::zeroed::<T>()`, which aborts (std's zero-init check) for
    /// a `Remote` type with no all-zero value. It is now zeroed `MaybeUninit<T>` bytes, valid for any `T`.
    #[test]
    fn read_placeholder_needs_no_all_zero_t() {
        assert_zero_filled::<NonZeroU64>();
        assert_zero_filled::<&'static u8>();
        assert_zero_filled::<fn()>();
        assert_zero_filled::<u32>();
    }

    fn operand<T: Copy>(op: &AtomicOp<T>) -> T {
        match op {
            AtomicOp::Sum(v) | AtomicOp::FetchSum(v) | AtomicOp::Sub(v) | AtomicOp::FetchSub(v) => {
                **v
            }
            other => panic!("unexpected op {other:?}"),
        }
    }

    /// AUDIT-ATOMSUB1: `Sub(v)` becomes `Sum(-v)` and `FetchSub(v)` becomes `FetchSum(-v)` exactly once (rewriting the
    /// result again changes nothing), with wrapping negation for integers and a sign flip for floats.
    #[test]
    fn sub_as_sum_negates_once() {
        fn check<T: Copy + PartialEq + std::fmt::Debug + 'static>(v: T, neg: T) {
            let op = AtomicOp::Sub(Box::pin(v)).sub_as_sum();
            assert!(matches!(op, AtomicOp::Sum(_)), "{op:?}");
            assert_eq!(operand(&op), neg);
            let op = op.sub_as_sum();
            assert_eq!(operand(&op), neg, "a second rewrite must not negate again");
            let op = AtomicOp::FetchSub(Box::pin(v)).sub_as_sum();
            assert!(matches!(op, AtomicOp::FetchSum(_)), "{op:?}");
            assert_eq!(operand(&op), neg);
            assert_eq!(operand(&op.sub_as_sum()), neg);
            let op = AtomicOp::Sum(Box::pin(v)).sub_as_sum();
            assert_eq!(operand(&op), v, "a sum is left alone");
        }
        check(3u8, 253u8);
        check(3u16, u16::MAX - 2);
        check(3u32, u32::MAX - 2);
        check(3u64, u64::MAX - 2);
        check(3u128, u128::MAX - 2);
        check(3usize, usize::MAX - 2);
        check(-7i8, 7i8);
        check(i8::MIN, i8::MIN);
        check(7i16, -7i16);
        check(7i32, -7i32);
        check(7i64, -7i64);
        check(7i128, -7i128);
        check(7isize, -7isize);
        check(2.5f32, -2.5f32);
        check(2.5f64, -2.5f64);
        // the byte-wise two's complement this replaces gave -1.75 for 2.5f64 (bits 0x4004.. -> 0xbffc..)
        assert_eq!(f64::from_bits((!2.5f64.to_bits()).wrapping_add(1)), -1.75);
        assert_eq!(
            1000u64.wrapping_add(operand(&AtomicOp::Sub(Box::pin(7u64)).sub_as_sum())),
            993
        );
        // a type no backend has atomics for keeps its Sub
        #[derive(Clone, Copy, Debug, PartialEq)]
        struct Pair(u8, u8);
        let op = AtomicOp::Sub(Box::pin(Pair(1, 2))).sub_as_sum();
        assert!(matches!(op, AtomicOp::Sub(_)), "{op:?}");
    }

    /// LF-ATOMOP1: the address a backend posts (`src()`) stays the same, and still holds the operand, when the op is
    /// moved the ways a future that owns it is moved after posting (into a closure, a `Vec` that reallocates, a box),
    /// for every variant that has an operand, and after `sub_as_sum`, with poison memory allocated in between.
    // `AtomicOp::src()` exists only with a libfabric backend
    #[cfg(any(
        feature = "enable-libfabric-safe-basic",
        feature = "enable-libfabric-basic",
        feature = "enable-libfabric",
    ))]
    #[test]
    fn operand_address_survives_moves() {
        fn check(op: AtomicOp<u64>, want: u64) {
            let posted = op.src();
            // move it into a closure (as `block()` moves its future into `block_in_place`)
            let op = (move || op)();
            assert_eq!(op.src(), posted);
            // into a Vec that then reallocates (freeing the storage it moved out of), with a poison allocation between
            let mut v = vec![op];
            let poison = vec![u64::MAX; 64];
            v.reserve(1024);
            assert_eq!(v[0].src(), posted);
            drop(poison);
            // into a box and out again
            let op = *Box::new(v.pop().unwrap());
            assert_eq!(op.src(), posted);
            // SAFETY: `posted` points into the op's live operand box, which holds an initialised `u64` (or, for
            // `Read`, the zero-filled placeholder).
            assert_eq!(unsafe { *posted }, want);
        }
        let ops: Vec<fn(Pin<Box<u64>>) -> AtomicOp<u64>> = vec![
            AtomicOp::Min,
            AtomicOp::Max,
            AtomicOp::Sum,
            AtomicOp::Prod,
            AtomicOp::BitOr,
            AtomicOp::BitXor,
            AtomicOp::BitAnd,
            AtomicOp::Write,
            AtomicOp::FetchMin,
            AtomicOp::FetchMax,
            AtomicOp::FetchSum,
            AtomicOp::FetchProd,
            AtomicOp::FetchBitOr,
            AtomicOp::FetchBitXor,
            AtomicOp::FetchBitAnd,
        ];
        for (i, make) in ops.into_iter().enumerate() {
            let v = 0x1234_5678_0000 + i as u64;
            check(make(Box::pin(v)), v);
        }
        check(
            AtomicOp::Sub(Box::pin(5u64)).sub_as_sum(),
            5u64.wrapping_neg(),
        );
        check(
            AtomicOp::FetchSub(Box::pin(5u64)).sub_as_sum(),
            5u64.wrapping_neg(),
        );
        check(AtomicOp::read(), 0);
    }
}
