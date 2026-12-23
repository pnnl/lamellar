use crate::active_messaging::{AmHandleInner, LamellarAny, MultiAmHandleInner, RemotePtr};
use crate::lamellar_task_group::{TaskGroupAmHandleInner, TaskGroupMultiAmHandleInner};

use std::sync::Arc;
use std::task::Waker;

#[derive(Debug)]
pub(crate) enum InternalResult {
    Local(LamellarAny), // a local result from a local am (possibly a returned one)
    // Remote(SubSerializedData, Vec<RemotePtr>), // a remote result from a remote am
    NewRemote(Vec<u8>, Vec<RemotePtr>), // a remote result from a remote am
    Unit,
}

impl InternalResult {
    /// Gives back the references the sender counted for the Darcs serialized in a result nobody will decode: the
    /// handle was dropped before the result arrived, or (AMH-DROP1) after it arrived but before it was polled. Without
    /// this the Darcs' drops never finish on the PEs that own them.
    pub(crate) fn release_unclaimed(self) {
        if let InternalResult::NewRemote(_, darcs) = self {
            // the sender counted a reference for every Darc in the result: give each back
            for darc in darcs {
                match darc {
                    RemotePtr::NetworkDarc(darc) => {
                        darc.release_unclaimed();
                    }
                    RemotePtr::NetMemRegionHandle(_mr) => {
                        // let temp: Arc<MemRegionHandleInner> = mr.into();
                        // temp.local_ref.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        }
    }
}

// #[enum_dispatch]
pub(crate) trait LamellarRequest: Future {
    fn launch(&mut self);
    fn blocking_wait(self) -> Self::Output;
    fn ready_or_set_waker(&mut self, waker: &Waker) -> bool;
    fn val(&self) -> Self::Output;
}

// #[async_trait]
// pub trait LamellarMultiRequest: Sync + Send {
//     type Output;
//     async fn into_future(mut self: Box<Self>) -> Vec<Self::Output>;
//     fn blocking_wait(&self) -> Vec<Self::Output>;
// }

pub(crate) trait LamellarRequestAddResult: Sync + Send {
    fn user_held(&self) -> bool;
    fn add_result(&self, pe: usize, sub_id: usize, data: InternalResult);
    fn update_counters(&self, sub_id: usize);
}

pub(crate) enum LamellarRequestResult {
    Am(Arc<AmHandleInner>),
    MultiAm(Arc<MultiAmHandleInner>),
    TgAm(Arc<TaskGroupAmHandleInner>),
    TgMultiAm(Arc<TaskGroupMultiAmHandleInner>),
}
//todo make this an enum instead...
// will need to include the task group requests as well...
// pub(crate) struct LamellarRequestResult {
//     pub(crate) req: Arc<dyn LamellarRequestAddResult>,
// }
impl std::fmt::Debug for LamellarRequestResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Am(_) => write!(f, "Am"),
            Self::MultiAm(_) => write!(f, "MultiAm"),
            Self::TgAm(_) => write!(f, "TgAm"),
            Self::TgMultiAm(_) => write!(f, "TgMultiAm"),
        }
    }
}
#[lamellar_prof::prof]
impl LamellarRequestResult {
    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn add_result_inner<T: LamellarRequestAddResult>(
        req: &Arc<T>,
        pe: usize,
        sub_id: usize,
        data: InternalResult,
    ) -> bool {
        let mut added = false;

        if req.user_held() {
            req.add_result(pe, sub_id, data);
            added = true;
        } else {
            // if the user dropped the handle we still need to handle if Darcs are returned
            data.release_unclaimed();
        }
        req.update_counters(sub_id);
        added
    }

    pub(crate) fn add_result(&self, pe: usize, sub_id: usize, data: InternalResult) -> bool {
        match self {
            Self::Am(req) => Self::add_result_inner(req, pe, sub_id, data),
            Self::MultiAm(req) => Self::add_result_inner(req, pe, sub_id, data),
            Self::TgAm(req) => Self::add_result_inner(req, pe, sub_id, data),
            Self::TgMultiAm(req) => Self::add_result_inner(req, pe, sub_id, data),
        }
    }
}
