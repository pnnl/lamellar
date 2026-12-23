use std::{
    mem::MaybeUninit,
    sync::{Arc, atomic::AtomicUsize},
    task::Poll,
};

// use ucx1_sys::*;

use lamellar_ucx_sys::{
    UCS_PTR_IS_PTR, ucp_atomic_op_nbx, ucp_atomic_op_t, ucp_dt_make_contig, ucp_ep_close_nbx,
    ucp_ep_create, ucp_ep_flush_nbx, ucp_ep_h, ucp_ep_params, ucp_ep_params_field, ucp_err_handler,
    ucp_err_handling_mode_t, ucp_get_nbx, ucp_mem_h, ucp_op_attr_t, ucp_put_nbx,
    ucp_request_check_status, ucp_request_free, ucp_request_param_t, ucs_memory_type,
    ucs_sock_addr, ucs_status_ptr_t, ucs_status_t,
};

use super::{
    error::Error,
    memory_region::RKey,
    worker::{FlushState, Worker},
};

use tracing::*;

pub(crate) struct UcxBasicRequest {
    pub(crate) request: ucs_status_ptr_t,
    pub(crate) worker: Arc<Worker>,
    pub(crate) managed_put: bool,
    flush_state: FlushState,
}

unsafe impl Sync for UcxBasicRequest {}
unsafe impl Send for UcxBasicRequest {}

impl UcxBasicRequest {
    pub(crate) fn new(request: ucs_status_ptr_t, worker: Arc<Worker>, managed_put: bool) -> Self {
        Self {
            request,
            worker,
            managed_put,
            flush_state: FlushState::default(),
        }
    }

    /// Non-blocking, single-shot-per-call version of `wait`. Caller must keep
    /// polling (e.g. via a waker) until this returns `Poll::Ready`.
    pub(crate) fn poll_wait(&mut self) -> Poll<Result<(), Error>> {
        if self.managed_put {
            return self.worker.poll_wait_all(&mut self.flush_state);
        }
        if self.request.is_null() {
            return Poll::Ready(Ok(()));
        }
        if UCS_PTR_IS_PTR(self.request) {
            let _ = self.worker.progress();
            let status = unsafe { ucp_request_check_status(self.request.cast()) };
            if status == ucs_status_t::UCS_INPROGRESS {
                return Poll::Pending;
            }
            unsafe { ucp_request_free(self.request.cast()) };
            self.request = std::ptr::null_mut();
            // A request that finished with an error status must report it, not look like success.
            Poll::Ready(Error::from_status(status))
        } else {
            Poll::Ready(Error::from_ptr(self.request))
        }
    }

    /// Blocks until a get (or any non-`managed_put` request) is no longer in flight, so its buffer can be freed.
    /// For a future dropped while its get is in flight (H-9): dropping an in-flight request only releases it to
    /// UCX, which keeps writing the destination. A `managed_put` request tracks only remote visibility (the put
    /// itself completed locally before it was returned), so there is nothing to wait for. Free when complete.
    pub(crate) fn wait_local(&mut self) -> Result<(), Error> {
        if self.managed_put || !UCS_PTR_IS_PTR(self.request) {
            return Ok(());
        }
        let status = loop {
            let _ = self.worker.progress();
            // SAFETY: `request` is a live UCX request pointer (UCS_PTR_IS_PTR above, and it is nulled once freed).
            let status = unsafe { ucp_request_check_status(self.request.cast()) };
            if status != ucs_status_t::UCS_INPROGRESS {
                break status;
            }
        };
        // SAFETY: the request is complete and was not freed yet; it is nulled right after so it is freed only once.
        unsafe { ucp_request_free(self.request.cast()) };
        self.request = std::ptr::null_mut();
        Error::from_status(status)
    }

    pub(crate) fn wait(mut self) -> Result<(), Error> {
        if self.managed_put {
            self.worker
                .wait_all()
                .expect("Failed to wait for all requests");
            Ok(())
        } else {
            if self.request.is_null() {
                // println!("Request is null");
                return Ok(());
            }
            if UCS_PTR_IS_PTR(self.request) {
                // println!("Request is not null");
                let status = loop {
                    let _ = self.worker.progress();
                    let status = unsafe { ucp_request_check_status(self.request.cast()) };
                    if status != ucs_status_t::UCS_INPROGRESS {
                        break status;
                    }
                };
                unsafe { ucp_request_free(self.request.cast()) };
                self.request = std::ptr::null_mut();
                // A request that finished with an error status must report it, not look like success.
                Error::from_status(status)
            } else {
                // println!("Request is not valid");
                Error::from_ptr(self.request)
            }
        }
    }
}

impl Drop for UcxBasicRequest {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop UcxBasicRequest");
        if UCS_PTR_IS_PTR(self.request) {
            unsafe { ucp_request_free(self.request.cast()) };
        }
        // UCX-HARD2: a managed put's flush still pending (the future was dropped mid-flush) is released too; see
        // `AllocFlushState`'s drop.
        if let FlushState::Pending(request) = std::mem::take(&mut self.flush_state) {
            // SAFETY: a live flush request that `poll_wait_all` has not freed (it leaves `Pending` once it frees one).
            unsafe { ucp_request_free(request.cast()) };
        }
        trace!(target: "drop", "end drop UcxBasicRequest");
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Endpoint {
    pub(crate) worker: Arc<Worker>,
    pub(crate) handle: ucp_ep_h,
}

unsafe impl Send for Endpoint {}
unsafe impl Sync for Endpoint {}

pub(crate) static ATOMIC_PUT_TMP: AtomicUsize = AtomicUsize::new(0);

impl Endpoint {
    pub(crate) fn new(worker: Arc<Worker>, remote_address: &[u8]) -> Result<Arc<Endpoint>, Error> {
        let params = ucp_ep_params {
            field_mask: (ucp_ep_params_field::UCP_EP_PARAM_FIELD_REMOTE_ADDRESS).0 as u64,
            address: remote_address.as_ptr().cast_mut().cast(),
            flags: 0,
            name: std::ptr::null(),
            conn_request: std::ptr::null_mut(),
            user_data: std::ptr::null_mut(),
            err_handler: ucp_err_handler {
                cb: None,
                arg: std::ptr::null_mut(),
            },
            err_mode: ucp_err_handling_mode_t::UCP_ERR_HANDLING_MODE_NONE,
            sockaddr: ucs_sock_addr {
                addr: std::ptr::null_mut(),
                addrlen: 0,
            },
            local_sockaddr: ucs_sock_addr {
                addr: std::ptr::null_mut(),
                addrlen: 0,
            },
        };
        let mut handle = MaybeUninit::uninit();
        // let lock_handle = worker.lock.lock();
        let status =
            unsafe { ucp_ep_create(worker.handle, &raw const params, handle.as_mut_ptr()) };
        Error::from_status(status)?;
        // let request_size = worker.request_size();
        // drop(lock_handle);

        Ok(Arc::new(Endpoint {
            worker,
            // request_size,
            handle: unsafe { handle.assume_init() },
        }))
    }

    // When to use ep_wait_all vs worker wait all?
    // #[allow(dead_code)]
    pub(crate) fn ep_wait_all(&self) -> Result<(), Error> {
        let params = {
            let mut p: ucp_request_param_t = unsafe { std::mem::zeroed() };
            p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
            p
        };
        let request = unsafe { ucp_ep_flush_nbx(self.handle, &raw const params) };
        UcxBasicRequest::new(request, self.worker.clone(), false).wait()
    }

    /// Stores a contiguous block of data into remote memory.
    /// blocking here means until the input buffer would be reusable
    /// not until the put has completed remotely
    pub(crate) fn put(
        &self,
        buf: *const u8,
        size: usize,
        remote_addr: usize,
        rkey: &RKey,
        managed: bool,
    ) -> Option<UcxBasicRequest> {
        // unsafe extern "C" fn callback(request: *mut c_void, status: ucs_status_t) {
        //     let request = &mut *(request as *mut Request);
        //     request.waker.wake();
        // }

        let request = unsafe {
            ucp_put_nbx(
                self.handle,
                buf.cast(),
                size as _,
                remote_addr as _,
                rkey.handle,
                std::ptr::from_ref(&{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FLAG_FAST_CMPL as u32;
                    // | ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32,
                    p.flags = 0;
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                }),
            )
        };
        // println!("after inner put");
        UcxBasicRequest::new(request, self.worker.clone(), false)
            .wait()
            .expect("Failed to wait for UcxBasicRequest"); //ensures local buffer can be reused
        if managed {
            Some(UcxBasicRequest::new(
                std::ptr::null_mut(),
                self.worker.clone(),
                true,
            ))
        } else {
            None
        }

        // UcxBasicRequest::new(request, self.worker.clone(), managed)
    }

    pub(crate) fn get(
        &self,
        buf: *const u8,
        size: usize,
        remote_addr: usize,
        rkey: &RKey,
    ) -> UcxBasicRequest {
        self.get_with_memh(buf, size, remote_addr, rkey, std::ptr::null_mut())
    }

    /// A get into `buf`, which lies inside the memory registered as `memh` (null: not registered, UCX will register or
    /// copy it itself). With a handle UCX can use the buffer zero-copy straight away, so the fast-completion hint (which
    /// steers it to the copying protocols) is left off.
    pub(crate) fn get_with_memh(
        &self,
        buf: *const u8,
        size: usize,
        remote_addr: usize,
        rkey: &RKey,
        memh: ucp_mem_h,
    ) -> UcxBasicRequest {
        let attr_mask = if memh.is_null() {
            ucp_op_attr_t::UCP_OP_ATTR_FLAG_FAST_CMPL as u32
                | ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32
        } else {
            ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32
                | ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMH as u32
        };
        let request = unsafe {
            ucp_get_nbx(
                self.handle,
                buf as _,
                size as _,
                remote_addr as _,
                rkey.handle,
                std::ptr::from_ref(&{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = attr_mask;
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p.memh = memh;
                    p
                }),
            )
        };
        UcxBasicRequest::new(request, self.worker.clone(), false)
    }
    pub(crate) fn atomic_op<T>(
        &self,
        op: ucp_atomic_op_t,
        value: *const T,
        remote_addr: usize,
        rkey: &RKey,
        managed: bool,
    ) -> Option<UcxBasicRequest> {
        assert!(std::mem::size_of::<T>() == 8 || std::mem::size_of::<T>() == 4);
        // println!("Val: {value:?}");

        let request = unsafe {
            ucp_atomic_op_nbx(
                self.handle,
                op,
                value.cast(),
                1 as _,
                remote_addr as _,
                rkey.handle,
                &{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_DATATYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32;
                    p.datatype = ucp_dt_make_contig(std::mem::size_of::<T>() as _);
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                },
            )
        };
        let req = UcxBasicRequest::new(request, self.worker.clone(), false);
        if managed { Some(req) } else { None }
    }

    pub(crate) fn atomic_get<T>(
        &self,
        zero: *const T,
        reply_buf: *mut T,
        remote_addr: usize,
        rkey: &RKey,
    ) -> UcxBasicRequest {
        assert!(std::mem::size_of::<T>() == 8 || std::mem::size_of::<T>() == 4);
        // println!("Val: {value:?}");
        // let zero: MaybeUninit<T> = MaybeUninit::uninit();
        let request = unsafe {
            ucp_atomic_op_nbx(
                self.handle,
                ucp_atomic_op_t::UCP_ATOMIC_OP_ADD,
                zero.cast(),
                1 as _,
                remote_addr as _,
                rkey.handle,
                &{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_DATATYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_REPLY_BUFFER as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32;
                    p.datatype = ucp_dt_make_contig(std::mem::size_of::<T>() as _);
                    p.reply_buffer = reply_buf.cast();
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                },
            )
        };
        UcxBasicRequest::new(request, self.worker.clone(), false)
    }
    pub(crate) fn atomic_swap<T>(
        &self,
        // buf: *const u8,
        value: *const T,
        reply_buf: *mut T,
        remote_addr: usize,
        rkey: &RKey,
        managed: bool,
    ) -> Option<UcxBasicRequest> {
        assert!(std::mem::size_of::<T>() == 8 || std::mem::size_of::<T>() == 4);
        // println!("Val: {value:?}");
        let request = unsafe {
            ucp_atomic_op_nbx(
                self.handle,
                ucp_atomic_op_t::UCP_ATOMIC_OP_SWAP,
                value.cast(),
                1 as _,
                remote_addr as _,
                rkey.handle,
                &{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_DATATYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_REPLY_BUFFER as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32;
                    p.datatype = ucp_dt_make_contig(std::mem::size_of::<T>() as _);
                    p.reply_buffer = reply_buf.cast();
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                },
            )
        };
        let req = UcxBasicRequest::new(request, self.worker.clone(), false);
        if managed { Some(req) } else { None }
    }

    pub(crate) fn atomic_compare_swap<T>(
        &self,
        compare: *const T,
        reply_buf: *mut T,
        remote_addr: usize,
        rkey: &RKey,
    ) -> UcxBasicRequest {
        assert!(std::mem::size_of::<T>() == 8 || std::mem::size_of::<T>() == 4);
        let request = unsafe {
            ucp_atomic_op_nbx(
                self.handle,
                ucp_atomic_op_t::UCP_ATOMIC_OP_CSWAP,
                compare.cast(),
                1 as _,
                remote_addr as _,
                rkey.handle,
                &{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_DATATYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_REPLY_BUFFER as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32;
                    p.datatype = ucp_dt_make_contig(std::mem::size_of::<T>() as _);
                    p.reply_buffer = reply_buf.cast();
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                },
            )
        };
        UcxBasicRequest::new(request, self.worker.clone(), false)
    }

    pub(crate) fn atomic_fetch_op<T>(
        &self,
        op: ucp_atomic_op_t,
        value: *const T,
        reply_buf: *mut T,
        remote_addr: usize,
        rkey: &RKey,
    ) -> UcxBasicRequest {
        assert!(std::mem::size_of::<T>() == 8 || std::mem::size_of::<T>() == 4);
        let request = unsafe {
            ucp_atomic_op_nbx(
                self.handle,
                op,
                value.cast(),
                1 as _,
                remote_addr as _,
                rkey.handle,
                &{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_DATATYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_REPLY_BUFFER as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32;
                    p.datatype = ucp_dt_make_contig(std::mem::size_of::<T>() as _);
                    p.reply_buffer = reply_buf.cast();
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                },
            )
        };
        UcxBasicRequest::new(request, self.worker.clone(), false)
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop Endpoint");
        // println!("dropping endpoint");
        debug!("Dropping Endpoint");
        unsafe {
            let request = ucp_ep_close_nbx(self.handle, &{
                let mut p: ucp_request_param_t = std::mem::zeroed();
                p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                p
            });
            if request.is_null() {
                // println!("Close return null");
            } else if UCS_PTR_IS_PTR(request) {
                loop {
                    let _ = self.worker.progress();
                    if UCS_PTR_IS_PTR(request) {
                        // println!("Close request in progress");
                        if ucp_request_check_status(request.cast()) != ucs_status_t::UCS_INPROGRESS
                        {
                            // println!("Close request completed");
                            break;
                        }
                    }
                }
                ucp_request_free(request.cast());
                // println!("Close request freed");
            } else {
                // println!("Close error");
                let _ = Error::from_ptr(request);
            }
        };
        trace!(target: "drop", "end drop Endpoint");
    }
}

// unsafe extern "C" fn cb(request: *mut std::ffi::c_void, _status: ucs_status_t) {
//     // This is a placeholder for the callback function.
//     // In practice, you would implement the logic to handle the completion of the request.
//     // For example, you might wake up a thread or signal an event.
//     unsafe { ucp_request_free(request as _) };
// }
