use lamellar_ucx_sys::*;
use std::{mem::MaybeUninit, sync::Arc, task::Poll};

use super::{context::Context, error::Error};

use pmi::pmi::Pmi;

use tracing::*;

#[derive(Debug)]
pub(crate) struct Worker {
    _context: Arc<Context>,
    pub(crate) handle: ucp_worker_h,
}

unsafe impl Sync for Worker {}
unsafe impl Send for Worker {}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) enum FlushState {
    #[default]
    NotIssued,
    Pending(ucs_status_ptr_t),
    Done,
}

unsafe impl Sync for FlushState {}
unsafe impl Send for FlushState {}

impl Worker {
    pub(crate) fn new(context: Arc<Context>) -> Result<Arc<Worker>, Error> {
        let mut params = MaybeUninit::<ucp_worker_params_t>::uninit();
        unsafe {
            (*params.as_mut_ptr()).field_mask =
                ucp_worker_params_field::UCP_WORKER_PARAM_FIELD_THREAD_MODE.0 as _;
            (*params.as_mut_ptr()).thread_mode = ucs_thread_mode_t::UCS_THREAD_MODE_MULTI;
        };
        let mut handle = MaybeUninit::uninit();
        let status =
            unsafe { ucp_worker_create(context.handle, params.as_ptr(), handle.as_mut_ptr()) };
        Error::from_status(status)?;

        // Worker created; take the handle and query the worker to see which
        // attributes UCX actually set (thread mode, max AM header, address flags)
        let h = unsafe { handle.assume_init() };
        let mut wattr = MaybeUninit::<ucp_worker_attr_t>::uninit();
        unsafe {
            (*wattr.as_mut_ptr()).field_mask =
                (ucp_worker_attr_field::UCP_WORKER_ATTR_FIELD_THREAD_MODE
                    | ucp_worker_attr_field::UCP_WORKER_ATTR_FIELD_MAX_AM_HEADER
                    | ucp_worker_attr_field::UCP_WORKER_ATTR_FIELD_ADDRESS_FLAGS)
                    .0 as _;
        }
        let qstatus = unsafe { ucp_worker_query(h, wattr.as_mut_ptr()) };
        match Error::from_status(qstatus) {
            Ok(()) => {
                let wattr = unsafe { wattr.assume_init() };
                debug!(
                    "ucx worker attrs: thread_mode={:?}, address_flags={}, max_am_header={}",
                    wattr.thread_mode, wattr.address_flags, wattr.max_am_header
                );
                // UCX-BASIC-PROG1: `progress()` takes no lock of ours. The runtime's threads (and the progressing PMI
                // barrier's caller) call it concurrently, which is safe only because the worker is
                // UCS_THREAD_MODE_MULTI: ucp_worker_progress then enters the worker's own lock. UCX grants MULTI only
                // when it was built with --enable-mt (the vendored build is); a system UCX without it silently gives
                // a single-threaded worker, so say so.
                if wattr.thread_mode != ucs_thread_mode_t::UCS_THREAD_MODE_MULTI {
                    warn!(
                        "ucx-basic: UCX gave this worker thread mode {:?}, not UCS_THREAD_MODE_MULTI (UCX built without \
                         --enable-mt?); the runtime calls UCX from several threads, so use a multi-threaded UCX build",
                        wattr.thread_mode
                    );
                }
            }
            Err(e) => debug!("ucp_worker_query failed: {:?}", e),
        }

        Ok(Arc::new(Worker {
            _context: context,
            handle: h,
            // progress_lock: Arc::new(Mutex::new(std::time::Instant::now())),
        }))
    }

    // pub(crate) fn request_size(&self) -> usize {
    //     self.context.query().unwrap().request_size as usize
    // }

    /// One `ucp_worker_progress` pass. Safe to call from any thread at the same time as other threads: the worker is
    /// created with UCS_THREAD_MODE_MULTI, so UCX serializes the calls with the worker's own lock (see `new`).
    pub(crate) fn progress(&self) -> u32 {
        unsafe { ucp_worker_progress(self.handle) }
    }

    fn flush_params() -> ucp_request_param_t {
        let mut p: ucp_request_param_t = unsafe { std::mem::zeroed() };
        p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
        p
    }

    /// This routine flushes all outstanding AMO and RMA communications on the worker.
    pub(crate) fn wait_all(&self) -> Result<(), Error> {
        let params = Self::flush_params();
        let request = unsafe { ucp_worker_flush_nbx(self.handle, &raw const params) };
        if request.is_null() {
            // F1: an inline flush does not progress the worker; make one pass (see the `ucx` backend's `wait_all`).
            self.progress();
            Ok(())
        } else if UCS_PTR_IS_PTR(request) {
            loop {
                let _res = self.progress();
                if UCS_PTR_IS_PTR(request)
                    && unsafe { ucp_request_check_status(request.cast()) }
                        != ucs_status_t::UCS_INPROGRESS
                {
                    break;
                }
            }
            unsafe { ucp_request_free(request.cast()) };
            Ok(())
        } else {
            Error::from_ptr(request)
        }
    }

    /// Non-blocking, single-shot-per-call version of `wait_all`. Caller owns
    /// `state` across polls and is responsible for re-polling (e.g. via a
    /// waker) until this returns `Poll::Ready`.
    pub(crate) fn poll_wait_all(&self, state: &mut FlushState) -> Poll<Result<(), Error>> {
        loop {
            match state {
                FlushState::Done => return Poll::Ready(Ok(())),
                FlushState::NotIssued => {
                    let params = Self::flush_params();
                    let request = unsafe { ucp_worker_flush_nbx(self.handle, &raw const params) };
                    if request.is_null() {
                        *state = FlushState::Done;
                        return Poll::Ready(Ok(()));
                    } else if UCS_PTR_IS_PTR(request) {
                        *state = FlushState::Pending(request);
                    } else {
                        *state = FlushState::Done;
                        return Poll::Ready(Error::from_ptr(request));
                    }
                }
                FlushState::Pending(request) => {
                    let request = *request;
                    let _ = self.progress();
                    if unsafe { ucp_request_check_status(request.cast()) }
                        == ucs_status_t::UCS_INPROGRESS
                    {
                        return Poll::Pending;
                    }
                    unsafe { ucp_request_free(request.cast()) };
                    *state = FlushState::Done;
                    return Poll::Ready(Ok(()));
                }
            }
        }
    }

    /// Get the address of the worker object.
    ///
    /// This address can be passed to remote instances of the UCP library
    /// in order to connect to this worker.
    pub(crate) fn address(&self) -> Result<WorkerAddress<'_>, Error> {
        let mut handle = MaybeUninit::uninit();
        let mut length = MaybeUninit::uninit();
        let status = unsafe {
            ucp_worker_get_address(self.handle, handle.as_mut_ptr(), length.as_mut_ptr())
        };
        Error::from_status(status)?;

        Ok(WorkerAddress {
            handle: unsafe { handle.assume_init() },
            length: unsafe { length.assume_init() },
            worker: self,
        })
    }

    pub(crate) fn exchange_address(&self, pmi: Arc<dyn Pmi>) -> Result<Vec<Vec<u8>>, Error> {
        let my_address = self.address().unwrap();
        let addr_key = "worker_address".to_string();
        pmi.put(&addr_key, my_address.as_ref()).unwrap();
        pmi.exchange().unwrap();
        let mut all_addresses = Vec::new();
        for pe in 0..pmi.ranks().len() {
            let res = pmi.get(&addr_key, &pe).unwrap();
            all_addresses.push(res);
        }

        Ok(all_addresses)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop Worker");
        debug!("dropping worker");
        unsafe { ucp_worker_destroy(self.handle) }
        trace!(target: "drop", "end drop Worker");
    }
}

// extern "C" {
//     static _stderr: *mut FILE;
// }

/// The address of the worker object.
#[derive(Debug)]
pub(crate) struct WorkerAddress<'a> {
    handle: *mut ucp_address_t,
    length: usize,
    worker: &'a Worker,
}

impl<'a> AsRef<[u8]> for WorkerAddress<'a> {
    fn as_ref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.handle as *const u8, self.length) }
    }
}

impl<'a> Drop for WorkerAddress<'a> {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop WorkerAddress");
        unsafe { ucp_worker_release_address(self.worker.handle, self.handle) }
        trace!(target: "drop", "end drop WorkerAddress");
    }
}
