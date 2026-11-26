use std::pin::Pin;
use std::task::{Context, Poll};

use super::{ArrayOps, NetworkAtomicArray, NetworkAtomicType};
use crate::scheduler::LamellarTask;
use crate::warnings::RuntimeWarning;
use crate::{Darc, Dist, LamellarTeamRT, UnsafeArray};

use pin_project::{pin_project, pinned_drop};
use std::task::ready;

/// A handle to the creation of a [NetworkAtomicArray](crate::array::NetworkAtomicArray), returned by
/// [`NetworkAtomicArray::new`](crate::array::NetworkAtomicArray::new).
///
/// Creation is collective: every PE in the team must create the array. Call `.block()` to wait for the array on the
/// calling thread, `.spawn()` to run the creation as a task, or `.await` it from async code.
#[must_use = " NetworkAtomicArray 'new' handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called"]
#[pin_project(PinnedDrop)]
#[doc(alias = "Collective")]
pub struct NetworkAtomicArrayHandle<T: Dist + ArrayOps + 'static> {
    pub(crate) team: Darc<LamellarTeamRT>,
    pub(crate) launched: bool,
    #[pin]
    pub(crate) creation_future: Pin<Box<dyn Future<Output = UnsafeArray<T>> + Send>>,
}

#[pinned_drop]
impl<T: Dist + ArrayOps + 'static> PinnedDrop for NetworkAtomicArrayHandle<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.launched {
            RuntimeWarning::DroppedHandle("a NetworkAtomicArrayHandle").print();
        }
    }
}

impl<T: Dist + ArrayOps + 'static> Future for NetworkAtomicArrayHandle<T> {
    type Output = NetworkAtomicArray<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.launched = true;
        let mut this = self.project();
        let array = ready!(this.creation_future.as_mut().poll(cx));
        let op_support = NetworkAtomicArray::detect_op_support(&array);
        NetworkAtomicArray::warn_if_no_nic_atomics(&array, &op_support);
        Poll::Ready(NetworkAtomicArray {
            op_support,
            collective_support: NetworkAtomicArray::detect_collective_support(&array),
            array,
            orig_t: NetworkAtomicType::of::<T>(),
        })
    }
}

impl<T: Dist + ArrayOps + 'static> NetworkAtomicArrayHandle<T> {
    /// Block the calling thread until the creation of the NetworkAtomicArray completes.
    pub fn block(mut self) -> NetworkAtomicArray<T> {
        self.launched = true;
        RuntimeWarning::BlockingCall(
            "NetworkAtomicArrayHandle::block",
            "<handle>.spawn() or<handle>.await",
        )
        .print();
        self.team.clone().block_on(self)
    }

    /// Spawn the creation of the NetworkAtomicArray on the work queue.
    #[must_use = "this function returns a future [LamellarTask] used to poll for completion. Call '.await' on the returned future in an async context or '.block()' in a non async context.  Alternatively it may be acceptable to call '.block()' instead of 'spawn()' on this handle"]
    pub fn spawn(mut self) -> LamellarTask<NetworkAtomicArray<T>> {
        self.launched = true;
        self.team.clone().spawn(self)
    }
}
