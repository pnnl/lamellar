use crate::lamellae::shmem_opt_lamellae::rdma::{ShmemOptFuture, ShmemOptGetBufferFuture, ShmemOptGetFuture, ShmemOptGetIntoBufferFuture};
#[cfg(feature = "enable-libfabric-safe-basic")]
use crate::lamellae::libfabric_safe_basic_lamellae::rdma::{
    LibfabricSafeBasicGetBufferFuture, LibfabricSafeBasicGetFuture, LibfabricSafeBasicGetIntoBufferFuture, LibfabricSafeBasicPutFuture,
};
#[cfg(feature = "enable-libfabric-basic")]
use crate::lamellae::libfabric_basic_lamellae::rdma::{
    LibfabricBasicGetBufferFuture, LibfabricBasicGetFuture, LibfabricBasicGetIntoBufferFuture,
    LibfabricBasicPutFuture,
};
#[cfg(feature = "enable-libfabric-sys-opt")]
use crate::lamellae::libfabric_sys_opt_lamellae::rdma::{
    LibfabricSysOptGetBufferFuture, LibfabricSysOptGetFuture, LibfabricSysOptGetIntoBufferFuture,
    LibfabricSysOptPutFuture,
};
#[cfg(feature = "enable-rofi-c")]
use crate::lamellae::rofi_c_lamellae::rdma::{
    RofiCGetBufferFuture, RofiCGetFuture, RofiCGetIntoBufferFuture, RofiCPutFuture,
};
#[cfg(feature = "enable-ucx")]
use crate::lamellae::ucx_lamellae::rdma::{
    UcxGetBufferFuture, UcxGetFuture, UcxGetIntoBufferFuture, UcxPutFuture,
};
#[cfg(feature = "enable-ucx-opt")]
use crate::lamellae::ucx_opt_lamellae::rdma::{
    UcxOptGetBufferFuture, UcxOptGetFuture, UcxOptGetIntoBufferFuture, UcxOptPutFuture,
};
use crate::{
    active_messaging::AMCounters,
    lamellae::{
        local_lamellae::rdma::{
            LocalFuture, LocalGetBufferFuture, LocalGetFuture, LocalGetIntoBufferFuture,
        },
        shmem_lamellae::rdma::{
            ShmemFuture, ShmemGetBufferFuture, ShmemGetFuture, ShmemGetIntoBufferFuture,
        },
        Scheduler,
    },
    memregion::{AsLamellarBuffer, LamellarBuffer, MemregionRdmaInputInner},
    LamellarTask,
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
/// Region collectives that run as put/get algorithms (the backend has no native version for the operation or element
/// type) build their scratch buffers zero-filled, so for those the all-zero bit pattern must be a valid `T`. That holds
/// for the integer and float types the reductions support; it does not hold for types such as `NonZeroU32`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be used in a remote memory operation",
    label = "`{Self}` does not implement `Remote`",
    note = "types used in remote memory operations must be `Copy + Send + Sync + 'static`"
)]
pub trait Remote: Copy + Sync + Send + 'static {}
impl<T: Copy + Sync + Send + 'static> Remote for T {}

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
    #[cfg(feature = "enable-libfabric-sys-opt")]
    LibfabricSysOpt(#[pin] LibfabricSysOptPutFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicPutFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxPutFuture<T>),
    #[cfg(feature = "enable-ucx-opt")]
    UcxOpt(#[pin] UcxOptPutFuture<T>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCPutFuture<T>),
    Shmem(#[pin] ShmemFuture<T>),
    ShmemOpt(#[pin] ShmemOptFuture<T>),
    // Local(#[pin] LocalFuture<T>),
    Local(#[pin] LocalFuture<T>),
}

impl<T: Remote> RdmaHandle<T> {
    /// This method will block the calling thread until the associated Array RDMA Operation completes
    pub fn block(self) {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaPutFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric-sys-opt")]
            RdmaPutFuture::LibfabricSysOpt(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaPutFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            RdmaPutFuture::Ucx(f) => f.block(),
            #[cfg(feature = "enable-ucx-opt")]
            RdmaPutFuture::UcxOpt(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaPutFuture::RofiC(f) => f.block(),
            RdmaPutFuture::Shmem(f) => f.block(),
            RdmaPutFuture::ShmemOpt(f) => f.block(),
            RdmaPutFuture::Local(f) => f.block(),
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
            #[cfg(feature = "enable-libfabric-sys-opt")]
            RdmaPutFuture::LibfabricSysOpt(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaPutFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            RdmaPutFuture::Ucx(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-opt")]
            RdmaPutFuture::UcxOpt(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaPutFuture::RofiC(f) => f.spawn(),
            RdmaPutFuture::Shmem(f) => f.spawn(),
            RdmaPutFuture::ShmemOpt(f) => f.spawn(),
            RdmaPutFuture::Local(f) => f.spawn(),
        }
    }
}

impl<T: Remote> Future for RdmaHandle<T> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        match this.future.project() {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaPutFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-sys-opt")]
            RdmaPutFutureProj::LibfabricSysOpt(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaPutFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            RdmaPutFutureProj::Ucx(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-opt")]
            RdmaPutFutureProj::UcxOpt(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            RdmaPutFutureProj::RofiC(f) => f.poll(cx),
            RdmaPutFutureProj::Shmem(f) => f.poll(cx),
            RdmaPutFutureProj::ShmemOpt(f) => f.poll(cx),
            RdmaPutFutureProj::Local(f) => f.poll(cx),
        }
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
    #[cfg(feature = "enable-libfabric-sys-opt")]
    LibfabricSysOpt(#[pin] LibfabricSysOptGetFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicGetFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxGetFuture<T>),
    #[cfg(feature = "enable-ucx-opt")]
    UcxOpt(#[pin] UcxOptGetFuture<T>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCGetFuture<T>),
    Shmem(#[pin] ShmemGetFuture<T>),
    ShmemOpt(#[pin] ShmemOptGetFuture<T>),
    Local(#[pin] LocalGetFuture<T>),
}

impl<T: Remote> RdmaGetHandle<T> {
    /// This method will block the calling thread until the associated Array RDMA Operation completes
    pub fn block(self) -> T {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric-sys-opt")]
            RdmaGetFuture::LibfabricSysOpt(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            RdmaGetFuture::Ucx(f) => f.block(),
            #[cfg(feature = "enable-ucx-opt")]
            RdmaGetFuture::UcxOpt(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetFuture::RofiC(f) => f.block(),
            RdmaGetFuture::Shmem(f) => f.block(),
            RdmaGetFuture::ShmemOpt(f) => f.block(),
            RdmaGetFuture::Local(f) => f.block(),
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
            #[cfg(feature = "enable-libfabric-sys-opt")]
            RdmaGetFuture::LibfabricSysOpt(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            RdmaGetFuture::Ucx(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-opt")]
            RdmaGetFuture::UcxOpt(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetFuture::RofiC(f) => f.spawn(),
            RdmaGetFuture::Shmem(f) => f.spawn(),
            RdmaGetFuture::ShmemOpt(f) => f.spawn(),
            RdmaGetFuture::Local(f) => f.spawn(),
        }
    }
}

impl<T: Remote> Future for RdmaGetHandle<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        match this.future.project() {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-sys-opt")]
            RdmaGetFutureProj::LibfabricSysOpt(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            RdmaGetFutureProj::Ucx(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-opt")]
            RdmaGetFutureProj::UcxOpt(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetFutureProj::RofiC(f) => f.poll(cx),
            RdmaGetFutureProj::Shmem(f) => f.poll(cx),
            RdmaGetFutureProj::ShmemOpt(f) => f.poll(cx),
            RdmaGetFutureProj::Local(f) => f.poll(cx),
        }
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
    #[cfg(feature = "enable-libfabric-sys-opt")]
    LibfabricSysOpt(#[pin] LibfabricSysOptGetBufferFuture<T>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicGetBufferFuture<T>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxGetBufferFuture<T>),
    #[cfg(feature = "enable-ucx-opt")]
    UcxOpt(#[pin] UcxOptGetBufferFuture<T>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCGetBufferFuture<T>),
    Shmem(#[pin] ShmemGetBufferFuture<T>),
    ShmemOpt(#[pin] ShmemOptGetBufferFuture<T>),
    Local(#[pin] LocalGetBufferFuture<T>),
}

impl<T: Remote> RdmaGetBufferHandle<T> {
    /// This method will block the calling thread until the associated Array RDMA Operation completes
    pub fn block(self) -> Vec<T> {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetBufferFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric-sys-opt")]
            RdmaGetBufferFuture::LibfabricSysOpt(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetBufferFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            RdmaGetBufferFuture::Ucx(f) => f.block(),
            #[cfg(feature = "enable-ucx-opt")]
            RdmaGetBufferFuture::UcxOpt(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetBufferFuture::RofiC(f) => f.block(),
            RdmaGetBufferFuture::Shmem(f) => f.block(),
            RdmaGetBufferFuture::ShmemOpt(f) => f.block(),
            RdmaGetBufferFuture::Local(f) => f.block(),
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
            #[cfg(feature = "enable-libfabric-sys-opt")]
            RdmaGetBufferFuture::LibfabricSysOpt(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetBufferFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            RdmaGetBufferFuture::Ucx(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-opt")]
            RdmaGetBufferFuture::UcxOpt(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetBufferFuture::RofiC(f) => f.spawn(),
            RdmaGetBufferFuture::Shmem(f) => f.spawn(),
            RdmaGetBufferFuture::ShmemOpt(f) => f.spawn(),
            RdmaGetBufferFuture::Local(f) => f.spawn(),
        }
    }
}

impl<T: Remote> Future for RdmaGetBufferHandle<T> {
    type Output = Vec<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        match this.future.project() {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetBufFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-sys-opt")]
            RdmaGetBufFutureProj::LibfabricSysOpt(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetBufFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            RdmaGetBufFutureProj::Ucx(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-opt")]
            RdmaGetBufFutureProj::UcxOpt(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetBufFutureProj::RofiC(f) => f.poll(cx),
            RdmaGetBufFutureProj::Shmem(f) => f.poll(cx),
            RdmaGetBufFutureProj::ShmemOpt(f) => f.poll(cx),
            RdmaGetBufFutureProj::Local(f) => f.poll(cx),
        }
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
    #[cfg(feature = "enable-libfabric-sys-opt")]
    LibfabricSysOpt(#[pin] LibfabricSysOptGetIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(#[pin] LibfabricSafeBasicGetIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx")]
    Ucx(#[pin] UcxGetIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-ucx-opt")]
    UcxOpt(#[pin] UcxOptGetIntoBufferFuture<T, B>),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(#[pin] RofiCGetIntoBufferFuture<T, B>),
    Shmem(#[pin] ShmemGetIntoBufferFuture<T, B>),
    ShmemOpt(#[pin] ShmemOptGetIntoBufferFuture<T, B>),
    // Local(#[pin] LocalFuture<T>),
    Local(#[pin] LocalGetIntoBufferFuture<T, B>),
}

impl<T: Remote, B: AsLamellarBuffer<T>> RdmaGetIntoBufferHandle<T, B> {
    /// This method will block the calling thread until the associated Array RDMA Operation completes
    pub fn block(self) {
        match self.future {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetIntoBufferFuture::LibfabricBasic(f) => f.block(),
            #[cfg(feature = "enable-libfabric-sys-opt")]
            RdmaGetIntoBufferFuture::LibfabricSysOpt(f) => f.block(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetIntoBufferFuture::LibfabricSafeBasic(f) => f.block(),
            #[cfg(feature = "enable-ucx")]
            RdmaGetIntoBufferFuture::Ucx(f) => f.block(),
            #[cfg(feature = "enable-ucx-opt")]
            RdmaGetIntoBufferFuture::UcxOpt(f) => f.block(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetIntoBufferFuture::RofiC(f) => f.block(),
            RdmaGetIntoBufferFuture::Shmem(f) => f.block(),
            RdmaGetIntoBufferFuture::ShmemOpt(f) => f.block(),
            RdmaGetIntoBufferFuture::Local(f) => f.block(),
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
            #[cfg(feature = "enable-libfabric-sys-opt")]
            RdmaGetIntoBufferFuture::LibfabricSysOpt(f) => f.spawn(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetIntoBufferFuture::LibfabricSafeBasic(f) => f.spawn(),
            #[cfg(feature = "enable-ucx")]
            RdmaGetIntoBufferFuture::Ucx(f) => f.spawn(),
            #[cfg(feature = "enable-ucx-opt")]
            RdmaGetIntoBufferFuture::UcxOpt(f) => f.spawn(),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetIntoBufferFuture::RofiC(f) => f.spawn(),
            RdmaGetIntoBufferFuture::Shmem(f) => f.spawn(),
            RdmaGetIntoBufferFuture::ShmemOpt(f) => f.spawn(),
            RdmaGetIntoBufferFuture::Local(f) => f.spawn(),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for RdmaGetIntoBufferHandle<T, B> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        match this.future.project() {
            #[cfg(feature = "enable-libfabric-basic")]
            RdmaGetIntoBufferFutureProj::LibfabricBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-sys-opt")]
            RdmaGetIntoBufferFutureProj::LibfabricSysOpt(f) => f.poll(cx),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            RdmaGetIntoBufferFutureProj::LibfabricSafeBasic(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx")]
            RdmaGetIntoBufferFutureProj::Ucx(f) => f.poll(cx),
            #[cfg(feature = "enable-ucx-opt")]
            RdmaGetIntoBufferFutureProj::UcxOpt(f) => f.poll(cx),
            #[cfg(feature = "enable-rofi-c")]
            RdmaGetIntoBufferFutureProj::RofiC(f) => f.poll(cx),
            RdmaGetIntoBufferFutureProj::Shmem(f) => f.poll(cx),
            RdmaGetIntoBufferFutureProj::ShmemOpt(f) => f.poll(cx),
            RdmaGetIntoBufferFutureProj::Local(f) => f.poll(cx),
        }
    }
}

// Note that offsets and lengths are with respect to number of elements, not bytes
// the internal lamellae implementations will convert to bytes as needed
// e.g. offset of 1 for a type T of size 8 bytes means an offset of 8 bytes
#[enum_dispatch]
pub(crate) trait CommAllocRdma {
    fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T>;
    fn put_blocking<T: Remote>(&self, scheduler: &Arc<Scheduler>, src: T, pe: usize, offset: usize);
    fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize);
    fn put_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T>;
    fn put_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    );
    fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        offset: usize,
    ) -> RdmaHandle<T>;
    fn put_all_unmanaged<T: Remote>(&self, src: T, offset: usize);
    fn put_all_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) -> RdmaHandle<T>;
    fn put_all_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    );
    fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T>;
    fn blocking_get<T: Remote>(&self, scheduler: &Arc<Scheduler>, pe: usize, offset: usize) -> T;
    fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T>;
    fn blocking_get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> Vec<T>;
    fn get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B>;
    fn blocking_get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    );
    fn get_into_buffer_unmanaged<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    );
}
