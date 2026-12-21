use super::already_completed;
#[cfg(feature = "enable-libfabric-basic")]
use crate::lamellae::libfabric_basic_lamellae::rdma::{
    LibfabricBasicGetBufferFuture, LibfabricBasicGetFuture, LibfabricBasicGetIntoBufferFuture,
    LibfabricBasicPutFuture,
};
#[cfg(feature = "enable-libfabric")]
use crate::lamellae::libfabric_lamellae::rdma::{
    LibfabricGetBufferFuture, LibfabricGetFuture, LibfabricGetIntoBufferFuture, LibfabricPutFuture,
};
#[cfg(feature = "enable-libfabric-safe-basic")]
use crate::lamellae::libfabric_safe_basic_lamellae::rdma::{
    LibfabricSafeBasicGetBufferFuture, LibfabricSafeBasicGetFuture,
    LibfabricSafeBasicGetIntoBufferFuture, LibfabricSafeBasicPutFuture,
};
#[cfg(feature = "enable-rofi-c")]
use crate::lamellae::rofi_c_lamellae::rdma::{
    RofiCGetBufferFuture, RofiCGetFuture, RofiCGetIntoBufferFuture, RofiCPutFuture,
};
use crate::lamellae::shmem_lamellae::rdma::{
    ShmemFuture, ShmemGetBufferFuture, ShmemGetFuture, ShmemGetIntoBufferFuture,
};
#[cfg(feature = "enable-ucx-basic")]
use crate::lamellae::ucx_basic_lamellae::rdma::{
    UcxBasicGetBufferFuture, UcxBasicGetFuture, UcxBasicGetIntoBufferFuture, UcxBasicPutFuture,
};
#[cfg(feature = "enable-ucx")]
use crate::lamellae::ucx_lamellae::rdma::{
    UcxGetBufferFuture, UcxGetFuture, UcxGetIntoBufferFuture, UcxPutFuture,
};
use crate::{
    LamellarTask,
    active_messaging::AMCounters,
    lamellae::{
        Scheduler,
        local_lamellae::rdma::{
            LocalFuture, LocalGetBufferFuture, LocalGetFuture, LocalGetIntoBufferFuture,
        },
        shmem_dist_emu_lamellae::rdma::{
            ShmemDistEmuFuture, ShmemDistEmuGetBufferFuture, ShmemDistEmuGetFuture,
            ShmemDistEmuGetIntoBufferFuture,
        },
    },
    memregion::{AsLamellarBuffer, LamellarBuffer, MemregionRdmaInputInner},
};

use enum_dispatch::enum_dispatch;
use pin_project::pin_project;
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

/// Marker trait for types that can be used as the element type of an RDMA operation.
///
/// A type is `Remote` if it is `Copy + Sync + Send + 'static` (there is a blanket impl, and `Default` is not required).
/// This is a blanket requirement because RDMA transfers raw bytes and the receiving
/// PE must be able to construct a valid `T` from those bytes without any allocations.
///
/// Gets and the put/get collective algorithms never make a placeholder `T`: received elements land in uninitialised
/// storage and become `T`s only once the transfer has written them, so `T` need not have a valid all-zero pattern.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be used in a remote memory operation",
    label = "`{Self}` does not implement `Remote`",
    note = "types used in remote memory operations must be `Copy + Send + Sync + 'static`"
)]
pub trait Remote: Copy + Sync + Send + 'static {}
impl<T: Copy + Sync + Send + 'static> Remote for T {}

/// Takes the result of a get-buffer future whose destination was the spare capacity of `result` (a
/// `Vec::with_capacity(len)` that the get writes the first `len` elements of), giving it length `len`. A result that
/// was already taken (a future polled again after it returned) comes back empty, as the earlier `mem::take` did.
///
/// # Safety
///
/// Either `result` was already taken by this function, or the get into `result`'s spare capacity has completed and
/// wrote every byte of its first `len` elements with a valid `T`. A get that failed or is still in flight does not
/// qualify: the caller must only get here after its completion check reported success.
#[cfg(any(
    feature = "enable-libfabric",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric-safe-basic",
    feature = "enable-ucx",
    feature = "enable-ucx-basic",
    feature = "enable-rofi-c"
))]
pub(crate) unsafe fn take_filled_vec<T>(result: &mut Vec<T>, len: usize) -> Vec<T> {
    let mut result = std::mem::take(result);
    if result.capacity() < len {
        // Already taken: the `Vec::new()` left behind by the first call.
        return Vec::new();
    }
    // SAFETY: `len <= capacity` (checked above) and the first `len` elements were written by the completed get with
    // valid `T`s (this fn's contract).
    unsafe { result.set_len(len) };
    result
}

/// A task handle for raw RMDA (put/get) operation
#[must_use = " RdmaHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct RdmaHandle<T: Remote> {
    #[pin]
    pub(crate) future: RdmaPutFuture<T>,
}

#[pin_project(project = RdmaPutFutureProj)]
pub(crate) enum RdmaPutFuture<T: Remote> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicPutFuture<T>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricPutFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicPutFuture<T>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicPutFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxPutFuture<T>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCPutFuture<T>),
    ShmemDistEmu(#[pin] ShmemDistEmuFuture<T>),
    Shmem(#[pin] ShmemFuture<T>),
    // Local(#[pin] LocalFuture<T>),
    Local(#[pin] LocalFuture<T>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote> RdmaHandle<T> {
    /// This method will block the calling thread until the associated Array RDMA Operation completes
    pub fn block(self) {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaPutFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            RdmaPutFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaPutFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            RdmaPutFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            RdmaPutFuture::Ucx(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaPutFuture::RofiC(f) => f.block(),
            RdmaPutFuture::ShmemDistEmu(f) => f.block(),
            RdmaPutFuture::Shmem(f) => f.block(),
            RdmaPutFuture::Local(f) => f.block(),
            RdmaPutFuture::Done => already_completed("RdmaHandle"),
        }
    }

    /// This method will spawn the associated (raw) RDMA Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<()> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaPutFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            RdmaPutFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaPutFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            RdmaPutFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            RdmaPutFuture::Ucx(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaPutFuture::RofiC(f) => f.spawn(),
            RdmaPutFuture::ShmemDistEmu(f) => f.spawn(),
            RdmaPutFuture::Shmem(f) => f.spawn(),
            RdmaPutFuture::Local(f) => f.spawn(),
            RdmaPutFuture::Done => already_completed("RdmaHandle"),
        }
    }
}

impl<T: Remote> Future for RdmaHandle<T> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaPutFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            RdmaPutFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaPutFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            RdmaPutFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            RdmaPutFutureProj::Ucx(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            RdmaPutFutureProj::RofiC(f) => f.poll(cx),
            RdmaPutFutureProj::ShmemDistEmu(f) => f.poll(cx),
            RdmaPutFutureProj::Shmem(f) => f.poll(cx),
            RdmaPutFutureProj::Local(f) => f.poll(cx),
            RdmaPutFutureProj::Done => already_completed("RdmaHandle"),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(RdmaPutFuture::Done);
        }
        res
    }
}

/// A task handle for a raw RDMA get (read) operation that returns a single value of type `T`.
///
/// Can be awaited as a `Future`, [spawned][RdmaGetHandle::spawn] onto the work queue,
/// or [blocked on][RdmaGetHandle::block] from a synchronous context.
#[must_use = " RdmaGetHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct RdmaGetHandle<T: Remote> {
    #[pin]
    pub(crate) future: RdmaGetFuture<T>,
}

#[pin_project(project = RdmaGetFutureProj)]
pub(crate) enum RdmaGetFuture<T: Remote> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicGetFuture<T>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricGetFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicGetFuture<T>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicGetFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxGetFuture<T>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCGetFuture<T>),
    ShmemDistEmu(#[pin] ShmemDistEmuGetFuture<T>),
    Shmem(#[pin] ShmemGetFuture<T>),
    Local(#[pin] LocalGetFuture<T>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote> RdmaGetHandle<T> {
    /// This method will block the calling thread until the associated Array RDMA Operation completes
    pub fn block(self) -> T {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            RdmaGetFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            RdmaGetFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            RdmaGetFuture::Ucx(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetFuture::RofiC(f) => f.block(),
            RdmaGetFuture::ShmemDistEmu(f) => f.block(),
            RdmaGetFuture::Shmem(f) => f.block(),
            RdmaGetFuture::Local(f) => f.block(),
            RdmaGetFuture::Done => already_completed("RdmaGetHandle"),
        }
    }

    /// This method will spawn the associated (raw) RDMA Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<T> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            RdmaGetFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            RdmaGetFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            RdmaGetFuture::Ucx(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetFuture::RofiC(f) => f.spawn(),
            RdmaGetFuture::ShmemDistEmu(f) => f.spawn(),
            RdmaGetFuture::Shmem(f) => f.spawn(),
            RdmaGetFuture::Local(f) => f.spawn(),
            RdmaGetFuture::Done => already_completed("RdmaGetHandle"),
        }
    }
}

impl<T: Remote> Future for RdmaGetHandle<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            RdmaGetFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            RdmaGetFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            RdmaGetFutureProj::Ucx(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetFutureProj::RofiC(f) => f.poll(cx),
            RdmaGetFutureProj::ShmemDistEmu(f) => f.poll(cx),
            RdmaGetFutureProj::Shmem(f) => f.poll(cx),
            RdmaGetFutureProj::Local(f) => f.poll(cx),
            RdmaGetFutureProj::Done => already_completed("RdmaGetHandle"),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(RdmaGetFuture::Done);
        }
        res
    }
}

/// A task handle for a raw RDMA get (read) operation that returns a `Vec<T>` buffer.
///
/// Can be awaited as a `Future`, [spawned][RdmaGetBufferHandle::spawn] onto the work queue,
/// or [blocked on][RdmaGetBufferHandle::block] from a synchronous context.
#[must_use = " RdmaGetHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct RdmaGetBufferHandle<T: Remote> {
    #[pin]
    pub(crate) future: RdmaGetBufferFuture<T>,
}

#[pin_project(project = RdmaGetBufFutureProj)]
pub(crate) enum RdmaGetBufferFuture<T: Remote> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicGetBufferFuture<T>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricGetBufferFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicGetBufferFuture<T>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicGetBufferFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxGetBufferFuture<T>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCGetBufferFuture<T>),
    ShmemDistEmu(#[pin] ShmemDistEmuGetBufferFuture<T>),
    Shmem(#[pin] ShmemGetBufferFuture<T>),
    Local(#[pin] LocalGetBufferFuture<T>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote> RdmaGetBufferHandle<T> {
    /// This method will block the calling thread until the associated Array RDMA Operation completes
    pub fn block(self) -> Vec<T> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetBufferFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            RdmaGetBufferFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetBufferFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            RdmaGetBufferFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            RdmaGetBufferFuture::Ucx(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetBufferFuture::RofiC(f) => f.block(),
            RdmaGetBufferFuture::ShmemDistEmu(f) => f.block(),
            RdmaGetBufferFuture::Shmem(f) => f.block(),
            RdmaGetBufferFuture::Local(f) => f.block(),
            RdmaGetBufferFuture::Done => already_completed("RdmaGetBufferHandle"),
        }
    }

    /// This method will spawn the associated (raw) RDMA Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<Vec<T>> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetBufferFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            RdmaGetBufferFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetBufferFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            RdmaGetBufferFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            RdmaGetBufferFuture::Ucx(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetBufferFuture::RofiC(f) => f.spawn(),
            RdmaGetBufferFuture::ShmemDistEmu(f) => f.spawn(),
            RdmaGetBufferFuture::Shmem(f) => f.spawn(),
            RdmaGetBufferFuture::Local(f) => f.spawn(),
            RdmaGetBufferFuture::Done => already_completed("RdmaGetBufferHandle"),
        }
    }
}

impl<T: Remote> Future for RdmaGetBufferHandle<T> {
    type Output = Vec<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetBufFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            RdmaGetBufFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetBufFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            RdmaGetBufFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            RdmaGetBufFutureProj::Ucx(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetBufFutureProj::RofiC(f) => f.poll(cx),
            RdmaGetBufFutureProj::ShmemDistEmu(f) => f.poll(cx),
            RdmaGetBufFutureProj::Shmem(f) => f.poll(cx),
            RdmaGetBufFutureProj::Local(f) => f.poll(cx),
            RdmaGetBufFutureProj::Done => already_completed("RdmaGetBufferHandle"),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(RdmaGetBufferFuture::Done);
        }
        res
    }
}

/// A task handle for a raw RDMA get (read) operation that reads directly into a user-provided buffer `B`.
///
/// Can be awaited as a `Future`, [spawned][RdmaGetIntoBufferHandle::spawn] onto the work queue,
/// or [blocked on][RdmaGetIntoBufferHandle::block] from a synchronous context.
#[must_use = " RdmaGetIntoBufferHandle: 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project]
pub struct RdmaGetIntoBufferHandle<T: Remote, B: AsLamellarBuffer<T>> {
    #[pin]
    pub(crate) future: RdmaGetIntoBufferFuture<T, B>,
}

#[pin_project(project = RdmaGetIntoBufferFutureProj)]
pub(crate) enum RdmaGetIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(#[pin] LibfabricBasicGetIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(#[pin] LibfabricGetIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicGetIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(#[pin] UcxBasicGetIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxGetIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCGetIntoBufferFuture<T, B>),
    ShmemDistEmu(#[pin] ShmemDistEmuGetIntoBufferFuture<T, B>),
    Shmem(#[pin] ShmemGetIntoBufferFuture<T, B>),
    // Local(#[pin] LocalFuture<T>),
    Local(#[pin] LocalGetIntoBufferFuture<T, B>),
    /// OP-REPOST1: `poll` returned the output (and the backend future was dropped); see `already_completed`.
    Done,
}

impl<T: Remote, B: AsLamellarBuffer<T>> RdmaGetIntoBufferHandle<T, B> {
    /// This method will block the calling thread until the associated Array RDMA Operation completes
    pub fn block(self) {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetIntoBufferFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric")]
            RdmaGetIntoBufferFuture::Libfabric(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetIntoBufferFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx-basic")]
            RdmaGetIntoBufferFuture::UcxBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            RdmaGetIntoBufferFuture::Ucx(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetIntoBufferFuture::RofiC(f) => f.block(),
            RdmaGetIntoBufferFuture::ShmemDistEmu(f) => f.block(),
            RdmaGetIntoBufferFuture::Shmem(f) => f.block(),
            RdmaGetIntoBufferFuture::Local(f) => f.block(),
            RdmaGetIntoBufferFuture::Done => already_completed("RdmaGetIntoBufferHandle"),
        }
    }

    /// This method will spawn the associated (raw) RDMA Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(self) -> LamellarTask<()> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetIntoBufferFuture::LibfabricBasic(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric")]
            RdmaGetIntoBufferFuture::Libfabric(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetIntoBufferFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-basic")]
            RdmaGetIntoBufferFuture::UcxBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            RdmaGetIntoBufferFuture::Ucx(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetIntoBufferFuture::RofiC(f) => f.spawn(),
            RdmaGetIntoBufferFuture::ShmemDistEmu(f) => f.spawn(),
            RdmaGetIntoBufferFuture::Shmem(f) => f.spawn(),
            RdmaGetIntoBufferFuture::Local(f) => f.spawn(),
            RdmaGetIntoBufferFuture::Done => already_completed("RdmaGetIntoBufferHandle"),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for RdmaGetIntoBufferHandle<T, B> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.future.as_mut().project() {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetIntoBufferFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric")]
            RdmaGetIntoBufferFutureProj::Libfabric(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetIntoBufferFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-basic")]
            RdmaGetIntoBufferFutureProj::UcxBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            RdmaGetIntoBufferFutureProj::Ucx(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetIntoBufferFutureProj::RofiC(f) => f.poll(cx),
            RdmaGetIntoBufferFutureProj::ShmemDistEmu(f) => f.poll(cx),
            RdmaGetIntoBufferFutureProj::Shmem(f) => f.poll(cx),
            RdmaGetIntoBufferFutureProj::Local(f) => f.poll(cx),
            RdmaGetIntoBufferFutureProj::Done => already_completed("RdmaGetIntoBufferHandle"),
        };
        // OP-REPOST1: the output is handed out once; a later `block`, `spawn` or `poll` panics instead of
        // reaching the backend future, whose op must not run again
        if res.is_ready() {
            this.future.set(RdmaGetIntoBufferFuture::Done);
        }
        res
    }
}

// Note that offsets and lengths are with respect to number of elements, not bytes
// the internal lamellae implementations will convert to bytes as needed
// e.g. offset of 1 for a type T of size 8 bytes means an offset of 8 bytes
//
// # Safety
// Every method is an `unsafe fn` with this one contract. Each moves data between this PE and the target range: element
// `offset` (of `T`) of this allocation, or slice, on `pe` (every PE of the allocation for the `put_all*` forms), for `n`
// elements: 1 for the by-value forms, the source length for the `put*_buffer*` forms, `len` or the buffer length for
// the gets. Some backends assert the range, others (UCX, rofi) do not, so the caller must ensure:
// - Range: `pe` is a PE of the allocation (for a one-sided allocation, its one remote PE), and the `n` elements at
//   `offset` lie inside that PE's part of it.
// - Alignment: for the buffer forms (`put*_buffer*`, `get_buffer`, `*get_into_buffer*`), the target address
//   (`start + offset * size_of::<T>()`) is aligned for `T`: the shared-memory backends copy with typed pointers. The
//   by-value forms (`put`, `put_blocking`, `put_unmanaged`, `put_all`, `put_all_unmanaged`, `get`, `blocking_get`) need
//   no alignment: every backend reads or writes the single value unaligned or as bytes.
// - Access: nothing else accesses the target range in a way that conflicts with the transfer while it runs, except
//   that a peer may poll a flag or command word that a put writes, with atomic, hash-checked or unaligned polling reads
//   (the protocol the collectives, barrier, Darc and command queues use). A get reads bytes that are a valid `T`.
// - Sources: a buffer source is not written (locally or by RDMA) until the put completes (the handle, or `wait_all` for
//   the unmanaged forms); this is `MemregionRdmaInputInner::as_slice`'s contract. By-value sources and get destinations
//   are owned by the operation.
#[enum_dispatch]
pub(crate) trait CommAllocRdma {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T>;
    unsafe fn put_blocking<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        src: T,
        pe: usize,
        offset: usize,
    );
    unsafe fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize);
    /// `put_unmanaged` of a flag: a word that tells `pe` that data this PE put to it earlier, and whose put has
    /// completed, is in place (a command queue's done word, a barrier round). Under PCIe relaxed ordering a later RDMA
    /// write can become visible at the target before an earlier one, even after the earlier put completed (an RC ACK
    /// does not mean the data is visible), so a plain put of the flag can be seen before the data it guards. This form
    /// is written without relaxed ordering where the backend can do so, and a write without it cannot pass earlier
    /// writes into the target's memory: libfabric writes through a strict-order alias of the registration. The default
    /// is `put_unmanaged`: right for backends that never register with relaxed ordering (rofi_c, shmem, local). UCX
    /// also uses the default for now: a `ucp_worker_fence` before the flag (the next put then uses UCX's strict-order
    /// key) corrupted memory under the `puteager` queue even with relaxed ordering off (LFBW-RO2). Same contract as
    /// `put_unmanaged`.
    unsafe fn put_flag_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        // SAFETY: same contract as `put_unmanaged`, forwarded unchanged.
        unsafe { self.put_unmanaged(src, pe, offset) }
    }
    unsafe fn put_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T>;
    unsafe fn put_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    );
    unsafe fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        offset: usize,
    ) -> RdmaHandle<T>;
    unsafe fn put_all_unmanaged<T: Remote>(&self, src: T, offset: usize);
    unsafe fn put_all_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) -> RdmaHandle<T>;
    unsafe fn put_all_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    );
    unsafe fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T>;
    unsafe fn blocking_get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
    ) -> T;
    unsafe fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T>;
    unsafe fn blocking_get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> Vec<T>;
    unsafe fn get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B>;
    unsafe fn blocking_get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    );
    unsafe fn get_into_buffer_unmanaged<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    );
}
