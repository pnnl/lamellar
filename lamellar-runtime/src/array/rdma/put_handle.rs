use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use crate::{
    AmHandle, AtomicOpHandle, Dist, LamellarTask, RdmaHandle,
    active_messaging::{LocalAmHandle, MultiAmHandle},
    array::{ArrayOpHandle, LamellarByteArray},
    warnings::RuntimeWarning,
};

/// Handle returned by array RDMA put operations.
///
/// Represents a pending remote write. The transfer is not guaranteed to be
/// complete until `spawn()`, `block()`, or `.await` is used to drive it to
/// completion. Dropping this handle without doing so will only ensure
/// completion if [`wait_all`][crate::ActiveMessaging::wait_all] or a barrier is
/// subsequently called on the owning array or world.
pub struct ArrayRdmaPutHandle<T: Dist> {
    pub(crate) array: LamellarByteArray, //prevents prematurely performing a local drop
    pub(crate) state: ArrayRdmaPutState<T>,
    pub(crate) spawned: bool,
}

pub(crate) enum ArrayRdmaPutState<T: Dist> {
    LocalAmPut(LocalAmHandle<()>),     //Am is initiated as a local am
    RemoteAmPut(AmHandle<()>),         //Am is initiated as a remote am
    RemoteAmPutAll(MultiAmHandle<()>), //Am is initiated as a remote am to all PEs
    StoreOp(ArrayOpHandle<T>),
    RdmaPut(RdmaHandle<T>),
    AtomicPut(AtomicOpHandle<T>),
    MultiRdmaPut(Vec<RdmaHandle<T>>),
}

impl<T: Dist> ArrayRdmaPutHandle<T> {
    /// A handle for an empty put (zero elements): it moves nothing and completes at once, as the UnsafeArray put
    /// paths do for an empty range (review finding ARR-12c).
    pub(crate) fn empty(array: LamellarByteArray) -> Self {
        ArrayRdmaPutHandle {
            array,
            state: ArrayRdmaPutState::MultiRdmaPut(Vec::new()),
            spawned: false,
        }
    }

    /// Enqueues the put operation on the runtime work queue and returns a [`LamellarTask`]
    /// that resolves to `()` when the transfer is complete.
    ///
    /// Prefer `spawn()` or `.await` over `block()` inside async contexts to avoid stalling
    /// the executor.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes, Distribution::Block).block();
    ///
    /// if my_pe == 0 {
    ///     let handle = unsafe { array.put(0, my_pe) };
    ///     let task = handle.spawn();
    ///     // do other work …
    ///     task.block();
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(mut self) -> LamellarTask<()> {
        let task = match self.state {
            ArrayRdmaPutState::LocalAmPut(req) => req.spawn(),
            ArrayRdmaPutState::RemoteAmPut(req) => req.spawn(),
            ArrayRdmaPutState::RemoteAmPutAll(req) => {
                let req = req.spawn();
                self.array.team().spawn(async move {
                    req.await;
                })
            }
            ArrayRdmaPutState::StoreOp(req) => req.spawn(),
            ArrayRdmaPutState::RdmaPut(req) => req.spawn(),
            ArrayRdmaPutState::AtomicPut(req) => req.spawn(),
            ArrayRdmaPutState::MultiRdmaPut(ref mut reqs) => {
                let tasks = reqs.drain(..).map(|req| req.spawn()).collect::<Vec<_>>();
                self.array.team().spawn(async move {
                    for task in tasks {
                        task.await;
                    }
                })
            }
        };
        self.spawned = true;
        task
    }
    /// Blocks the current thread until the put transfer is complete.
    ///
    /// Emits a `RuntimeWarning` when called inside an async
    /// context; use `spawn()` or `.await` there instead.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes, Distribution::Block).block();
    ///
    /// if my_pe == 0 {
    ///     unsafe { array.put(0, my_pe) }.block();
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    pub fn block(mut self) {
        RuntimeWarning::BlockingCall(
            "ArrayRdmaHandle::block",
            "<handle>.spawn() or <handle>.await",
        )
        .print();
        self.spawned = true;
        match self.state {
            ArrayRdmaPutState::LocalAmPut(req) => req.block(),
            ArrayRdmaPutState::RemoteAmPut(req) => req.block(),
            ArrayRdmaPutState::RemoteAmPutAll(req) => {
                req.block();
            }
            ArrayRdmaPutState::StoreOp(req) => req.block(),
            ArrayRdmaPutState::RdmaPut(req) => req.block(),
            ArrayRdmaPutState::AtomicPut(req) => req.block(),
            ArrayRdmaPutState::MultiRdmaPut(ref mut reqs) => {
                let tasks = reqs.drain(..).map(|req| req.spawn()).collect::<Vec<_>>();
                self.array.team().block_on(async move {
                    for task in tasks {
                        task.await;
                    }
                })
            }
        }
    }
}

impl<T: Dist> Future for ArrayRdmaPutHandle<T> {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        let res = match &mut this.state {
            ArrayRdmaPutState::LocalAmPut(req) => {
                if Pin::new(req).poll(cx).is_ready() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
            ArrayRdmaPutState::RemoteAmPut(req) => {
                if Pin::new(req).poll(cx).is_ready() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
            ArrayRdmaPutState::RemoteAmPutAll(req) => {
                if Pin::new(req).poll(cx).is_ready() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
            ArrayRdmaPutState::StoreOp(req) => {
                if Pin::new(req).poll(cx).is_ready() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
            ArrayRdmaPutState::RdmaPut(req) => {
                if Pin::new(req).poll(cx).is_ready() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
            ArrayRdmaPutState::AtomicPut(req) => {
                if Pin::new(req).poll(cx).is_ready() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
            ArrayRdmaPutState::MultiRdmaPut(reqs) => {
                reqs.retain_mut(|req| !Pin::new(req).poll(cx).is_ready());
                if reqs.is_empty() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
        };
        this.spawned = true;
        res
    }
}
