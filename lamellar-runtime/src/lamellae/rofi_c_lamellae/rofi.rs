extern crate libc;

use crate::lamellae::comm::CollectiveOpKind;
use crate::lamellae::comm::atomic::{AtomicOp, AtomicOpType};
use crate::lamellae::comm::collective::ReduceOp;
use crate::lamellae::{AllocError, AllocResult, AllocationType, RdmaError, RdmaResult};

use std::any::{Any, TypeId};
use std::ffi::CString;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tracing::{error, trace};

pub(crate) fn rofi_c_init(provider: &str, domain: &str) -> Result<(), &'static str> {
    let prov_str = CString::new(provider).expect("rofi_c provider name contains a NUL byte");
    let domain_str = CString::new(domain).expect("rofi_c domain name contains a NUL byte");
    let retval = unsafe {
        rofisys::rofi_init(prov_str.as_ptr().cast_mut(), domain_str.as_ptr().cast_mut()) as i32
    };
    if retval == 0 {
        Ok(())
    } else {
        Err("unable to initialize rofi_c")
    }
}

pub(crate) fn rofi_c_finit() -> Result<(), &'static str> {
    trace!("finalizing rofi_c");
    let retval = unsafe { rofisys::rofi_finit() as i32 };
    if retval == 0 {
        Ok(())
    } else {
        Err("unable to finit rofi_c")
    }
}

pub(crate) fn rofi_c_get_size() -> usize {
    unsafe { rofisys::rofi_get_size() as usize }
}

pub(crate) fn rofi_c_get_id() -> usize {
    unsafe { rofisys::rofi_get_id() as usize }
}

pub(crate) fn rofi_c_barrier() {
    unsafe { rofisys::rofi_barrier() };
}

///
/// A registration failure on any PE makes the call fail on every PE of the allocation (REG-ERR1, done inside ROFI's MR
/// exchange with a failed-entry marker).
pub(crate) fn rofi_c_alloc(size: usize, alloc: AllocationType) -> AllocResult<*mut u8> {
    // test-only fault injection: a 0-byte request makes ROFI's registration fail on this PE (it still joins the exchange)
    let size = if crate::lamellae::comm::fault::registration_fails(rofi_c_get_id()) {
        0
    } else {
        size
    };
    let mut base_ptr: *mut u8 = std::ptr::null_mut();
    let base_ptr_ptr = (&raw mut base_ptr).cast::<*mut std::ffi::c_void>();
    // println!("rofi_c_alloc");
    unsafe {
        let ret = match &alloc {
            AllocationType::Sub(pes) => rofisys::rofi_sub_alloc(
                size,
                0x0,
                base_ptr_ptr,
                pes.as_ptr() as *mut _,
                pes.len() as u64,
            ),
            AllocationType::Global => rofisys::rofi_alloc(size, 0x0, base_ptr_ptr),
            _ => return Err(AllocError::UnexpectedAllocationType(alloc.clone())),
        };

        if ret != 0 {
            return Err(AllocError::FabricAllocationError(ret));
        }
        // the collective that created a team's allocation is where every PE of the team is known to arrive: join the team's
        // collective group now (see `rofi_c_collective_join`)
        if let AllocationType::Sub(pes) = &alloc {
            rofi_c_collective_join(Some(pes));
        }
    }
    //println!("[{:?}] ({:?}:{:?}) rofi_c_alloc addr: {:x} size {:?}",rofi_c_get_id(),file!(),line!(),base_ptr as usize, size);

    Ok(base_ptr)
}

/// Collectively registers `len` bytes at `ptr` (memory this process owns, for example its data and bss segments) with ROFI so
/// other PEs can reach them, and exchanges each PE's address and key. `ptr` may differ between PEs. ROFI never maps or frees
/// the memory: `rofi_c_release` of `ptr` only deregisters it.
pub(crate) fn rofi_c_register_external(ptr: *mut u8, len: usize) -> AllocResult<()> {
    // test-only fault injection: a null address makes ROFI's registration fail on this PE (it still joins the exchange)
    let ptr = if crate::lamellae::comm::fault::registration_fails(rofi_c_get_id()) {
        std::ptr::null_mut()
    } else {
        ptr
    };
    // SAFETY: `ptr..ptr+len` is memory the caller owns and keeps alive until the registration is released.
    let ret = unsafe { rofisys::rofi_register_external(ptr.cast::<std::ffi::c_void>(), len, 0x0) };
    if ret != 0 {
        return Err(AllocError::FabricAllocationError(ret));
    }
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn rofi_c_release(addr: usize) {
    let base_ptr = addr as *mut u8;
    // println!("rofi_c_release");
    unsafe {
        if rofisys::rofi_release(base_ptr.cast::<std::ffi::c_void>()) != 0 {
            panic!("unable to release memory region");
        }
    }
    //println!("[{:?}] ({:?}:{:?}) rofi_c_release addr: {:x} ",rofi_c_get_id(),file!(),line!(),base_ptr as usize);
}

pub(crate) fn rofi_c_local_addr(remote_pe: usize, remote_addr: usize) -> AllocResult<usize> {
    let addr = unsafe {
        // println!("{:x} {:?} {:?} {:?}",remote_addr,(remote_addr as *mut u8) as *mut std::ffi::c_void,remote_pe,remote_pe as u32);
        rofisys::rofi_get_local_addr_from_remote_addr(
            (remote_addr as *mut u8).cast::<std::ffi::c_void>(),
            remote_pe as u32,
        ) as usize
    };

    if addr == 0 {
        error!("remote_pe: {remote_pe:?} {remote_addr:x}");
        Err(AllocError::LocalNotFound(remote_addr.into()))
    } else {
        Ok(addr)
    }
}

pub(crate) fn rofi_c_remote_addr(pe: usize, local_addr: usize) -> AllocResult<usize> {
    let addr = unsafe {
        // println!("{:x} {:?} {:?} {:?}",local_addr,(local_addr as *mut u8) as *mut std::ffi::c_void,pe,pe as u32);
        rofisys::rofi_get_remote_addr(
            (local_addr as *mut u8).cast::<std::ffi::c_void>(),
            pe as u32,
        ) as usize
    };
    // println!("remote addr {:?} 0x{:x}", addr as *mut u8 ,addr as usize);
    if addr == 0 {
        error!("unable to locate local memory addr");
        use crate::lamellae::comm::alloc::CommAllocAddr;
        Err(AllocError::LocalNotFound(CommAllocAddr(local_addr)))
    } else {
        Ok(addr)
    }
}

pub(crate) fn rofi_c_flush() -> i32 {
    unsafe { rofisys::rofi_flush() as i32 }
}

pub(crate) fn rofi_c_wait() -> i32 {
    // Buffers parked by `rofi_c_park` were parked after their put was posted. Taking them out *before* the wait starts means the wait
    // covers every put they belong to (rofi_wait completes everything posted so far), so they can be freed once it returns. Buffers
    // parked while the wait runs stay parked for the next one.
    let completed = {
        let mut parked = PARKED.lock().expect("rofi_c parked-buffer mutex poisoned");
        parked.bytes = 0;
        std::mem::take(&mut parked.bufs)
    };
    let ret = unsafe { rofisys::rofi_wait() };
    drop(completed);
    ret
}

// ---- source buffers of asynchronous puts
//
// `rofi_put` is asynchronous. A payload smaller than the transport's inject size is copied while the call runs, so the caller's buffer
// is free on return. A payload of that size or larger is read from the buffer *after* the call returns, until a `rofi_wait` completes
// it, so a buffer that is owned by the call (an unmanaged put) must be kept alive until then. The owner is handed to `rofi_c_park`
// right after the put is posted and is freed by the next `rofi_c_wait` (a barrier, `wait_all`, or the cap below).

/// Heap bytes of parked buffers after which `rofi_c_park` waits for the puts in flight, so memory stays bounded. Off by default (0): the
/// parked buffers are then freed by the next `rofi_c_wait` (a barrier or `wait_all`) only. Set `LAMELLAR_ROFI_PARK_MB` to enable it.
fn park_cap_bytes() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| crate::config().rofi_park_mb << 20)
}

struct Parked {
    bufs: Vec<std::pin::Pin<Box<dyn Any + Send>>>,
    bytes: usize,
}

static PARKED: Mutex<Parked> = Mutex::new(Parked {
    bufs: Vec::new(),
    bytes: 0,
});

/// The transport's inject size: puts smaller than this are copied while they are posted. Read once from rofi.
pub(crate) fn rofi_c_inject_size() -> usize {
    static CACHED: AtomicUsize = AtomicUsize::new(usize::MAX);
    let cached = CACHED.load(Ordering::Relaxed);
    if cached != usize::MAX {
        return cached;
    }
    let size = unsafe { rofisys::rofi_get_inject_size() } as usize;
    CACHED.store(size, Ordering::Relaxed);
    size
}

/// Keep `owner` (the buffer a put reads from) alive until a later `rofi_c_wait` has completed the put. Call it after posting the put,
/// never before. `heap_bytes` is the Rust heap memory the owner holds (0 when it only refers to a registered memory region); it counts
/// towards the optional cap (`LAMELLAR_ROFI_PARK_MB`).
pub(crate) fn rofi_c_park(owner: Box<dyn Any + Send>, heap_bytes: usize) {
    rofi_c_park_pinned(Box::into_pin(owner), heap_bytes);
}

/// [`rofi_c_park`] for an owner that is already a pinned box (an atomic's operand, see `park_operand` in atomic.rs), so
/// parking it needs no allocation.
pub(crate) fn rofi_c_park_pinned(owner: std::pin::Pin<Box<dyn Any + Send>>, heap_bytes: usize) {
    let cap = park_cap_bytes();
    let over_cap = {
        let mut parked = PARKED.lock().expect("rofi_c parked-buffer mutex poisoned");
        parked.bufs.push(owner);
        if cap > 0 {
            parked.bytes += heap_bytes;
        }
        cap > 0 && parked.bytes > cap
    };
    if over_cap {
        rofi_c_wait();
    }
}

fn get_rofi_c_dt<T: 'static>() -> Option<rofisys::rofi_datatype_t> {
    let id = TypeId::of::<T>();
    if id == TypeId::of::<u8>() {
        Some(rofisys::rofi_datatype_t_ROFI_DATATYPE_UINT8)
    } else if id == TypeId::of::<u16>() {
        Some(rofisys::rofi_datatype_t_ROFI_DATATYPE_UINT16)
    } else if id == TypeId::of::<u32>() {
        Some(rofisys::rofi_datatype_t_ROFI_DATATYPE_UINT32)
    } else if id == TypeId::of::<u64>() || id == TypeId::of::<usize>() {
        Some(rofisys::rofi_datatype_t_ROFI_DATATYPE_UINT64)
    } else if id == TypeId::of::<i8>() {
        Some(rofisys::rofi_datatype_t_ROFI_DATATYPE_INT8)
    } else if id == TypeId::of::<i16>() {
        Some(rofisys::rofi_datatype_t_ROFI_DATATYPE_INT16)
    } else if id == TypeId::of::<i32>() {
        Some(rofisys::rofi_datatype_t_ROFI_DATATYPE_INT32)
    } else if id == TypeId::of::<i64>() || id == TypeId::of::<isize>() {
        Some(rofisys::rofi_datatype_t_ROFI_DATATYPE_INT64)
    } else if id == TypeId::of::<f32>() {
        Some(rofisys::rofi_datatype_t_ROFI_DATATYPE_FLOAT)
    } else if id == TypeId::of::<f64>() {
        Some(rofisys::rofi_datatype_t_ROFI_DATATYPE_DOUBLE)
    } else {
        None
    }
}

fn rofi_c_op(op: AtomicOpType) -> Option<rofisys::rofi_atomic_op_t> {
    match op {
        AtomicOpType::Min | AtomicOpType::FetchMin => {
            Some(rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_MIN)
        }
        AtomicOpType::Max | AtomicOpType::FetchMax => {
            Some(rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_MAX)
        }
        AtomicOpType::Sum | AtomicOpType::FetchSum => {
            Some(rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_SUM)
        }
        AtomicOpType::Prod | AtomicOpType::FetchProd => {
            Some(rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_PROD)
        }
        AtomicOpType::BitOr | AtomicOpType::FetchBitOr => {
            Some(rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_BOR)
        }
        AtomicOpType::BitXor | AtomicOpType::FetchBitXor => {
            Some(rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_BXOR)
        }
        AtomicOpType::BitAnd | AtomicOpType::FetchBitAnd => {
            Some(rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_BAND)
        }
        AtomicOpType::Read => Some(rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_READ),
        AtomicOpType::Cas => Some(rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_CSWAP),
        AtomicOpType::Write => Some(rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_WRITE),
    }
}

fn rofi_retry_status(ret: i32) -> RdmaResult {
    if ret == 0 {
        Ok(())
    } else {
        Err(RdmaError::FabricPutError(ret))
    }
}

/// The operand of `op`. AUDIT-ATOMSUB1: this used to negate a `Sub`/`FetchSub` operand in place on every call, and
/// `atomic_op_all` calls it once per PE with the same op, so the sign alternated from PE to PE. The memory region now
/// rewrites those ops as sums of the negated operand before they reach the backend (`AtomicOp::sub_as_sum`), and this
/// only reads.
fn operand_ptr<T: Copy + 'static>(op: &AtomicOp<T>) -> *const T {
    match op {
        AtomicOp::Min(val)
        | AtomicOp::Max(val)
        | AtomicOp::Sum(val)
        | AtomicOp::Prod(val)
        | AtomicOp::BitOr(val)
        | AtomicOp::BitXor(val)
        | AtomicOp::BitAnd(val)
        | AtomicOp::Write(val)
        | AtomicOp::FetchMin(val)
        | AtomicOp::FetchMax(val)
        | AtomicOp::FetchSum(val)
        | AtomicOp::FetchProd(val)
        | AtomicOp::FetchBitOr(val)
        | AtomicOp::FetchBitXor(val)
        | AtomicOp::FetchBitAnd(val) => val.as_ref().get_ref(),
        AtomicOp::Read(zero) => zero.as_ptr(),
        AtomicOp::Cas => unreachable!("CAS operations do not have a source value"),
        AtomicOp::Sub(_) | AtomicOp::FetchSub(_) => {
            unreachable!(
                "AUDIT-ATOMSUB1: Sub/FetchSub reach the backend as Sum/FetchSum (AtomicOp::sub_as_sum)"
            )
        }
    }
}

/// The atomic domain ROFI's atomics live in, from the provider ROFI was compiled for.
///
/// ROFI opens a reliable-datagram endpoint (`FI_EP_RDM`). On `verbs` that is `verbs;ofi_rxm`: rxm executes the atomics on the
/// target CPU, so they are coherent with CPU atomics (checked against the other libfabric backends, see
/// `atomic_domain::libfabric_atomic_domain`). On `cxi` (HPE Slingshot) the atomics are performed by the NIC, and nothing
/// establishes that they are coherent with CPU atomics, so the domain is unknown, which callers treat as device-only.
pub(crate) fn rofi_c_atomic_domain() -> crate::lamellae::AtomicDomain {
    static DOMAIN: std::sync::OnceLock<crate::lamellae::AtomicDomain> = std::sync::OnceLock::new();
    *DOMAIN.get_or_init(|| {
        // SAFETY: `rofi_compiled_provider` returns a pointer to a static NUL-terminated string.
        let provider = unsafe { std::ffi::CStr::from_ptr(rofisys::rofi_compiled_provider()) };
        domain_for_rofi_provider(&provider.to_string_lossy())
    })
}

fn domain_for_rofi_provider(provider: &str) -> crate::lamellae::AtomicDomain {
    use crate::lamellae::AtomicDomain;
    match provider {
        "verbs" => AtomicDomain::Cpu,
        _ => AtomicDomain::Unknown,
    }
}

#[cfg(test)]
mod domain_tests {
    use super::domain_for_rofi_provider;
    use crate::lamellae::AtomicDomain;

    #[test]
    fn verbs_is_cpu_coherent_and_other_providers_are_unknown() {
        assert_eq!(domain_for_rofi_provider("verbs"), AtomicDomain::Cpu);
        assert_eq!(domain_for_rofi_provider("cxi"), AtomicDomain::Unknown);
        assert_eq!(
            domain_for_rofi_provider("something-new"),
            AtomicDomain::Unknown
        );
    }
}

pub(crate) fn rofi_c_atomic_avail<T: 'static>() -> bool {
    (unsafe { rofisys::rofi_has_atomics() != 0 }) && get_rofi_c_dt::<T>().is_some()
}

pub(crate) fn rofi_c_atomic_op_avail<T: 'static>(op: AtomicOpType) -> bool {
    if unsafe { rofisys::rofi_has_atomics() } == 0 {
        return false;
    }
    if let Some(dt) = get_rofi_c_dt::<T>() {
        match op {
            AtomicOpType::Cas => unsafe {
                rofisys::rofi_query_compare_atomic(
                    dt,
                    rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_CSWAP,
                ) == 0
            },
            AtomicOpType::Read
            | AtomicOpType::FetchMin
            | AtomicOpType::FetchMax
            | AtomicOpType::FetchSum
            | AtomicOpType::FetchProd
            | AtomicOpType::FetchBitOr
            | AtomicOpType::FetchBitXor
            | AtomicOpType::FetchBitAnd => {
                if let Some(rop) = rofi_c_op(op) {
                    unsafe { rofisys::rofi_query_fetch_atomic(dt, rop) == 0 }
                } else {
                    false
                }
            }
            _ => {
                if let Some(rop) = rofi_c_op(op) {
                    unsafe { rofisys::rofi_query_atomic(dt, rop) == 0 }
                } else {
                    false
                }
            }
        }
    } else {
        false
    }
}

pub(crate) fn rofi_c_atomic_op<T: Copy + 'static>(
    addr: *mut T,
    op: &AtomicOp<T>,
    pe: usize,
) -> RdmaResult {
    let dt = get_rofi_c_dt::<T>().expect("type should be atomic");
    let rop = rofi_c_op(op.op_type()).expect("atomic op unsupported by rofi-c");
    let value = operand_ptr(op);
    let mut ret = unsafe {
        rofisys::rofi_atomic_op(
            addr.cast::<std::ffi::c_void>(),
            value.cast(),
            1,
            dt,
            rop,
            pe as u32,
        ) as i32
    };
    while ret == -11 {
        std::thread::yield_now();
        ret = unsafe {
            rofisys::rofi_atomic_op(
                addr.cast::<std::ffi::c_void>(),
                value.cast(),
                1,
                dt,
                rop,
                pe as u32,
            ) as i32
        };
    }
    rofi_retry_status(ret)
}

pub(crate) fn rofi_c_atomic_fetch<T: Copy + 'static>(
    addr: *mut T,
    op: &AtomicOp<T>,
    result: &mut T,
    pe: usize,
) -> RdmaResult {
    let dt = get_rofi_c_dt::<T>().expect("type should be atomic");
    let rop = rofi_c_op(op.op_type()).expect("atomic op unsupported by rofi-c");
    let value = operand_ptr(op);
    let mut ret = unsafe {
        rofisys::rofi_atomic_fetch(
            addr.cast::<std::ffi::c_void>(),
            value.cast(),
            std::ptr::from_mut::<T>(result).cast::<std::ffi::c_void>(),
            1,
            dt,
            rop,
            pe as u32,
        ) as i32
    };
    while ret == -11 {
        std::thread::yield_now();
        ret = unsafe {
            rofisys::rofi_atomic_fetch(
                addr.cast::<std::ffi::c_void>(),
                value.cast(),
                std::ptr::from_mut::<T>(result).cast::<std::ffi::c_void>(),
                1,
                dt,
                rop,
                pe as u32,
            ) as i32
        };
    }
    rofi_retry_status(ret)
}

pub(crate) fn rofi_c_compare_atomic<T: Copy + 'static>(
    addr: *mut T,
    current: *const T,
    new: *const T,
    result: &mut T,
    pe: usize,
) -> RdmaResult {
    let dt = get_rofi_c_dt::<T>().expect("type should be atomic");
    let mut ret = unsafe {
        rofisys::rofi_compare_atomic(
            addr.cast::<std::ffi::c_void>(),
            new.cast::<std::ffi::c_void>(),
            current.cast::<std::ffi::c_void>(),
            std::ptr::from_mut::<T>(result).cast::<std::ffi::c_void>(),
            1,
            dt,
            rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_CSWAP,
            pe as u32,
        ) as i32
    };
    while ret == -11 {
        std::thread::yield_now();
        ret = unsafe {
            rofisys::rofi_compare_atomic(
                addr.cast::<std::ffi::c_void>(),
                new.cast::<std::ffi::c_void>(),
                current.cast::<std::ffi::c_void>(),
                std::ptr::from_mut::<T>(result).cast::<std::ffi::c_void>(),
                1,
                dt,
                rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_CSWAP,
                pe as u32,
            ) as i32
        };
    }
    rofi_retry_status(ret)
}

// data is a reference, user must ensure lifetime is valid until underlying put is complete, thus is unsafe
pub(crate) unsafe fn rofi_c_put<T>(src: &[T], dst: usize, pe: usize) -> RdmaResult {
    let src_addr = src.as_ptr().cast::<std::ffi::c_void>().cast_mut();
    let size = std::mem::size_of_val(src);

    // SAFETY: src_addr/size describe the live `src` slice, which the fn contract requires to stay valid until the put completes; dst is a remote address supplied by the caller.
    let mut ret =
        unsafe { rofisys::rofi_put(dst as *mut std::ffi::c_void, src_addr, size, pe as u32, 0) };
    //FI_EAGAIN should this be handled here, at c-rofi_c layer, or application layer?

    while ret == -11 {
        std::thread::yield_now();
        // SAFETY: same as the initial rofi_put above (retry with identical arguments).
        ret = unsafe {
            rofisys::rofi_put(dst as *mut std::ffi::c_void, src_addr, size, pe as u32, 0)
        };
        // println!("[{:?}] ({:?}:{:?}) rofi_c_put src_addr {:?} dst_addr 0x{:x} {:?}",rofi_c_get_id(),file!(),line!(),src.as_ptr(),dst,ret);
    }
    if ret == 0 {
        Ok(())
    } else {
        Err(RdmaError::FabricPutError(ret))
    }
}

#[expect(dead_code)]
pub(crate) fn rofi_c_blocking_put<T>(src: &[T], dst: usize, pe: usize) -> RdmaResult {
    let src_addr = src.as_ptr().cast::<std::ffi::c_void>().cast_mut();
    let size = std::mem::size_of_val(src);
    let mut ret =
        unsafe { rofisys::rofi_iput(dst as *mut std::ffi::c_void, src_addr, size, pe as u32, 0) };
    //FI_EAGAIN should this be handled here, at c-rofi_c layer, or application layer?
    // println!("putting {:?} to {:?} @ {:x}",src,pe,dst);
    while ret == -11 {
        std::thread::yield_now();
        ret = unsafe {
            rofisys::rofi_iput(dst as *mut std::ffi::c_void, src_addr, size, pe as u32, 0)
        };
        //println!("[{:?}] ({:?}:{:?}) rofi_c_iput src_addr {:?} dst_addr 0x{:x} pe {:?} {:?}",rofi_c_get_id(),file!(),line!(),src_addr,dst,pe,ret);
    }
    if ret == 0 {
        Ok(())
    } else {
        Err(RdmaError::FabricPutError(ret))
    }
}

#[allow(dead_code)]
pub(crate) unsafe fn rofi_c_get<T>(src: usize, dst: &mut [T], pe: usize) -> RdmaResult {
    let src_addr = src as *mut std::ffi::c_void;
    let dst_addr = dst.as_ptr().cast::<std::ffi::c_void>().cast_mut();
    let size = std::mem::size_of_val(dst);
    // SAFETY: dst_addr/size describe the live `dst` slice, which must stay valid until the get completes (fn contract); src is a remote address supplied by the caller.
    let mut ret = unsafe { rofisys::rofi_get(dst_addr, src_addr, size, pe as u32, 0) };
    while ret == -11 {
        std::thread::yield_now();
        // SAFETY: same as the initial rofi_get above (retry with identical arguments).
        ret = unsafe { rofisys::rofi_get(dst_addr, src_addr, size, pe as u32, 0) };
        //println!("[{:?}] ({:?}:{:?}) rofi_c_get src_addr {:?} dst_addr{:?} pe {:?} {:?}",rofi_c_get_id(),file!(),line!(),src_addr, dst_addr,pe, ret);
    }
    if ret == 0 {
        Ok(())
    } else {
        Err(RdmaError::FabricGetError(ret))
    }
}

pub(crate) fn rofi_c_blocking_get<T>(src: usize, dst: &mut [T], pe: usize) -> RdmaResult {
    let src_addr = src as *mut std::ffi::c_void;
    let dst_addr = dst.as_ptr().cast::<std::ffi::c_void>().cast_mut();
    let size = std::mem::size_of_val(dst);
    // println!(
    //     "[{:?}] ({:?}{:?}) rofi_c_iget src: {:x} dst: {:?} pe: {:?} size: {:?}",
    //     rofi_c_get_id(),
    //     file!(),
    //     line!(),
    //     src,
    //     dst.as_ptr(),
    //     pe,
    //     size
    // );
    let mut ret = unsafe { rofisys::rofi_iget(dst_addr, src_addr, size, pe as u32, 0) }; //, &mut txid) };
    while ret == -11 {
        std::thread::yield_now();
        ret = unsafe { rofisys::rofi_iget(dst_addr, src_addr, size, pe as u32, 0) };
        // println!("[{:?}] ({:?}:{:?}) rofi_c_get src_addr {:?} dst_addr{:?} pe {:?} {:?}",rofi_c_get_id(),file!(),line!(),src_addr, dst_addr,pe, ret);
    }
    if ret == 0 {
        Ok(())
    } else {
        Err(RdmaError::FabricGetError(ret))
    }
}

// fn get_rofi_c_dt<T>() -> Option<rofisys::rofi_datatype> {
//     let dt = type_name::<T>();
//     // println!("T type name:  {} {}",dt, type_name::<usize>());
//     if dt == type_name::<u8>() {
//         Some(rofisys::rofi_datatype_ROFI_U8)
//     } else if dt == type_name::<u16>() {
//         Some(rofisys::rofi_datatype_ROFI_U16)
//     } else if dt == type_name::<u32>() {
//         Some(rofisys::rofi_datatype_ROFI_U32)
//     } else if dt == type_name::<u64>() {
//         Some(rofisys::rofi_datatype_ROFI_U64)
//     } else if dt == type_name::<usize>() {
//         Some(rofisys::rofi_datatype_ROFI_U64)
//     } else if dt == type_name::<i8>() {
//         Some(rofisys::rofi_datatype_ROFI_I8)
//     } else if dt == type_name::<i16>() {
//         Some(rofisys::rofi_datatype_ROFI_I16)
//     } else if dt == type_name::<i32>() {
//         Some(rofisys::rofi_datatype_ROFI_I32)
//     } else if dt == type_name::<i64>() {
//         Some(rofisys::rofi_datatype_ROFI_I64)
//     } else if dt == type_name::<isize>() {
//         Some(rofisys::rofi_datatype_ROFI_I64)
//     } else {
//         None
//     }
// }

// pub(crate) fn rofi_c_atomic_avail<T>() -> bool {
//     get_rofi_c_dt::<T>().is_some()
// }

// pub(crate) fn rofi_c_atomic_store<T>(local: &[T], remote: usize, pe: usize) -> Result<c_ulong, i32> {
//     let local_addr = local.as_ptr() as *mut std::ffi::c_void;
//     let remote_addr = remote as *mut std::ffi::c_void;
//     let size = local.len();
//     let txid: c_ulong = 0;
//     let dt = get_rofi_c_dt::<T>().expect("type should be atomic");

//     let mut ret = unsafe {
//         rofisys::rofi_atomic(
//             rofisys::rofi_atomic_op_ROFI_STORE,
//             dt,
//             local_addr,
//             remote_addr,
//             size,
//             pe as u32,
//             0,
//         )
//     };
//     while ret == -11 {
//         std::thread::yield_now();
//         ret = unsafe {
//             rofisys::rofi_atomic(
//                 rofisys::rofi_atomic_op_ROFI_STORE,
//                 dt,
//                 local_addr,
//                 remote_addr,
//                 size,
//                 pe as u32,
//                 0,
//             )
//         };
//     }
//     if ret == 0 {
//         Ok(txid)
//     } else {
//         Err(ret)
//     }
// }

// pub(crate) fn rofi_c_atomic_load<T>(
//     result: &mut [T],
//     remote: usize,
//     pe: usize,
// ) -> Result<c_ulong, i32> {
//     let result_addr = result.as_ptr() as *mut std::ffi::c_void;
//     let remote_addr = remote as *mut std::ffi::c_void;
//     let size = result.len();
//     let txid: c_ulong = 0;
//     let dt = get_rofi_c_dt::<T>().expect("type should be atomic");

//     let mut ret = unsafe {
//         rofisys::rofi_atomic_fetch(
//             rofisys::rofi_atomic_op_ROFI_LOAD,
//             dt,
//             std::ptr::null_mut(),
//             remote_addr,
//             result_addr,
//             size,
//             pe as u32,
//             0,
//         )
//     };
//     while ret == -11 {
//         std::thread::yield_now();
//         ret = unsafe {
//             rofisys::rofi_atomic_fetch(
//                 rofisys::rofi_atomic_op_ROFI_LOAD,
//                 dt,
//                 std::ptr::null_mut(),
//                 remote_addr,
//                 result_addr,
//                 size,
//                 pe as u32,
//                 0,
//             )
//         };
//     }
//     if ret == 0 {
//         Ok(txid)
//     } else {
//         Err(ret)
//     }
// }

// pub(crate) fn rofi_c_atomic_swap<T>(
//     operand: &[T],
//     result: &mut [T],
//     remote: usize,
//     pe: usize,
// ) -> Result<c_ulong, i32> {
//     let operand_addr = operand.as_ptr() as *mut std::ffi::c_void;
//     let result_addr = result.as_ptr() as *mut std::ffi::c_void;
//     let remote_addr = remote as *mut std::ffi::c_void;
//     let size = result.len();
//     let txid: c_ulong = 0;
//     let dt = get_rofi_c_dt::<T>().expect("type should be atomic");

//     let mut ret = unsafe {
//         rofisys::rofi_atomic_fetch(
//             rofisys::rofi_atomic_op_ROFI_STORE,
//             dt,
//             operand_addr,
//             remote_addr,
//             result_addr,
//             size,
//             pe as u32,
//             0,
//         )
//     };
//     while ret == -11 {
//         std::thread::yield_now();
//         ret = unsafe {
//             rofisys::rofi_atomic_fetch(
//                 rofisys::rofi_atomic_op_ROFI_STORE,
//                 dt,
//                 operand_addr,
//                 remote_addr,
//                 result_addr,
//                 size,
//                 pe as u32,
//                 0,
//             )
//         };
//     }
//     if ret == 0 {
//         Ok(txid)
//     } else {
//         Err(ret)
//     }
// }

// pub(crate) fn rofi_c_atomic_compare_exchange<T>(
//     local: &[T],
//     remote: usize,
//     compare: &[T],
//     result: &mut [T],
//     pe: usize,
// ) -> Result<c_ulong, i32> {
//     let local_addr = local.as_ptr() as *mut std::ffi::c_void;
//     let compare_addr = compare.as_ptr() as *mut std::ffi::c_void;
//     let result_addr = result.as_ptr() as *mut std::ffi::c_void;
//     let remote_addr = remote as *mut std::ffi::c_void;
//     let size = local.len();
//     let txid: c_ulong = 0;
//     let dt = get_rofi_c_dt::<T>().expect("type should be atomic");

//     let mut ret = unsafe {
//         rofisys::rofi_atomic_compare_exchange(
//             dt,
//             local_addr,
//             remote_addr,
//             compare_addr,
//             result_addr,
//             size,
//             pe as u32,
//             0,
//         )
//     };
//     while ret == -11 {
//         std::thread::yield_now();
//         ret = unsafe {
//             rofisys::rofi_atomic_compare_exchange(
//                 dt,
//                 local_addr,
//                 remote_addr,
//                 compare_addr,
//                 result_addr,
//                 size,
//                 pe as u32,
//                 0,
//             )
//         };
//     }
//     if ret == 0 {
//         Ok(txid)
//     } else {
//         Err(ret)
//     }
// }

// pub(crate) fn rofi_c_iatomic_store<T>(local: &[T], remote: usize, pe: usize) -> Result<c_ulong, i32> {
//     let local_addr = local.as_ptr() as *mut std::ffi::c_void;
//     let remote_addr = remote as *mut std::ffi::c_void;
//     let size = local.len();
//     let txid: c_ulong = 0;
//     let dt = get_rofi_c_dt::<T>().expect("type should be atomic");

//     let mut ret = unsafe {
//         rofisys::rofi_iatomic(
//             rofisys::rofi_atomic_op_ROFI_STORE,
//             dt,
//             local_addr,
//             remote_addr,
//             size,
//             pe as u32,
//             0,
//         )
//     };
//     while ret == -11 {
//         std::thread::yield_now();
//         ret = unsafe {
//             rofisys::rofi_iatomic(
//                 rofisys::rofi_atomic_op_ROFI_STORE,
//                 dt,
//                 local_addr,
//                 remote_addr,
//                 size,
//                 pe as u32,
//                 0,
//             )
//         };
//     }
//     if ret == 0 {
//         Ok(txid)
//     } else {
//         Err(ret)
//     }
// }

// pub(crate) fn rofi_c_iatomic_load<T>(
//     result: &mut [T],
//     remote: usize,
//     pe: usize,
// ) -> Result<c_ulong, i32> {
//     let result_addr = result.as_ptr() as *mut std::ffi::c_void;
//     let remote_addr = remote as *mut std::ffi::c_void;
//     let size = result.len();
//     let txid: c_ulong = 0;
//     let dt = get_rofi_c_dt::<T>().expect("type should be atomic");

//     let mut ret = unsafe {
//         rofisys::rofi_iatomic_fetch(
//             rofisys::rofi_atomic_op_ROFI_LOAD,
//             dt,
//             std::ptr::null_mut(),
//             remote_addr,
//             result_addr,
//             size,
//             pe as u32,
//             0,
//         )
//     };
//     while ret == -11 {
//         std::thread::yield_now();
//         ret = unsafe {
//             rofisys::rofi_iatomic_fetch(
//                 rofisys::rofi_atomic_op_ROFI_LOAD,
//                 dt,
//                 std::ptr::null_mut(),
//                 remote_addr,
//                 result_addr,
//                 size,
//                 pe as u32,
//                 0,
//             )
//         };
//     }
//     if ret == 0 {
//         Ok(txid)
//     } else {
//         Err(ret)
//     }
// }

// pub(crate) fn rofi_c_iatomic_swap<T>(
//     operand: &[T],
//     result: &mut [T],
//     remote: usize,
//     pe: usize,
// ) -> Result<c_ulong, i32> {
//     let operand_addr = operand.as_ptr() as *mut std::ffi::c_void;
//     let result_addr = result.as_ptr() as *mut std::ffi::c_void;
//     let remote_addr = remote as *mut std::ffi::c_void;
//     let size = result.len();
//     let txid: c_ulong = 0;
//     let dt = get_rofi_c_dt::<T>().expect("type should be atomic");

//     let mut ret = unsafe {
//         rofisys::rofi_iatomic_fetch(
//             rofisys::rofi_atomic_op_ROFI_STORE,
//             dt,
//             operand_addr,
//             remote_addr,
//             result_addr,
//             size,
//             pe as u32,
//             0,
//         )
//     };
//     while ret == -11 {
//         std::thread::yield_now();
//         ret = unsafe {
//             rofisys::rofi_iatomic_fetch(
//                 rofisys::rofi_atomic_op_ROFI_STORE,
//                 dt,
//                 operand_addr,
//                 remote_addr,
//                 result_addr,
//                 size,
//                 pe as u32,
//                 0,
//             )
//         };
//     }
//     if ret == 0 {
//         Ok(txid)
//     } else {
//         Err(ret)
//     }
// }

// pub(crate) fn rofi_c_iatomic_compare_exchange<T>(
//     local: &[T],
//     remote: usize,
//     compare: &[T],
//     result: &mut [T],
//     pe: usize,
// ) -> Result<c_ulong, i32> {
//     let local_addr = local.as_ptr() as *mut std::ffi::c_void;
//     let compare_addr = compare.as_ptr() as *mut std::ffi::c_void;
//     let result_addr = result.as_ptr() as *mut std::ffi::c_void;
//     let remote_addr = remote as *mut std::ffi::c_void;
//     let size = local.len();
//     let txid: c_ulong = 0;
//     let dt = get_rofi_c_dt::<T>().expect("type should be atomic");

//     let mut ret = unsafe {
//         rofisys::rofi_iatomic_compare_exchange(
//             dt,
//             local_addr,
//             remote_addr,
//             compare_addr,
//             result_addr,
//             size,
//             pe as u32,
//             0,
//         )
//     };
//     while ret == -11 {
//         std::thread::yield_now();
//         ret = unsafe {
//             rofisys::rofi_iatomic_compare_exchange(
//                 dt,
//                 local_addr,
//                 remote_addr,
//                 compare_addr,
//                 result_addr,
//                 size,
//                 pe as u32,
//                 0,
//             )
//         };
//     }
//     if ret == 0 {
//         Ok(txid)
//     } else {
//         Err(ret)
//     }
// }

// ---- collectives ------------------------------------------------------------------------------------------------
//
// ROFI runs collectives on libfabric's collective support (see `rofi_collective_post` in rofi.h). Only the reductions
// look at the element type; everything else moves bytes, so those are posted as `count * size_of::<T>()` bytes and work
// for every `T`.

fn rofi_c_reduce_op(op: &ReduceOp) -> rofisys::rofi_atomic_op_t {
    match op {
        ReduceOp::Min => rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_MIN,
        ReduceOp::Max => rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_MAX,
        ReduceOp::Sum => rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_SUM,
        ReduceOp::Prod => rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_PROD,
        ReduceOp::BitOr => rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_BOR,
        ReduceOp::BitXor => rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_BXOR,
        ReduceOp::BitAnd => rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_BAND,
    }
}

/// The ROFI collective `kind` runs as, and its reduction if it has one. Barriers are not offered: `comm.barrier()` already
/// has ROFI's own barrier, and nothing asks the allocation for one.
fn rofi_c_collective_op(
    kind: &CollectiveOpKind,
) -> Option<(rofisys::rofi_collective_op_t, Option<&ReduceOp>)> {
    match kind {
        CollectiveOpKind::Barrier => None,
        CollectiveOpKind::Broadcast => Some((
            rofisys::rofi_collective_op_t_ROFI_COLLECTIVE_BROADCAST,
            None,
        )),
        // the region/array `alltoall` is an all-gather on every lamellae that implements it natively (see
        // `CommAllocCollectiveAllToAll`), so it is asked of, and run as, ROFI's all-gather
        CollectiveOpKind::AllToAll | CollectiveOpKind::AllGather => Some((
            rofisys::rofi_collective_op_t_ROFI_COLLECTIVE_ALLGATHER,
            None,
        )),
        CollectiveOpKind::AllReduce(op) => Some((
            rofisys::rofi_collective_op_t_ROFI_COLLECTIVE_ALLREDUCE,
            Some(op),
        )),
        CollectiveOpKind::ReduceScatter(op) => Some((
            rofisys::rofi_collective_op_t_ROFI_COLLECTIVE_REDUCE_SCATTER,
            Some(op),
        )),
        CollectiveOpKind::Reduce(op) => Some((
            rofisys::rofi_collective_op_t_ROFI_COLLECTIVE_REDUCE,
            Some(op),
        )),
        CollectiveOpKind::Scatter => {
            Some((rofisys::rofi_collective_op_t_ROFI_COLLECTIVE_SCATTER, None))
        }
        CollectiveOpKind::Gather => {
            Some((rofisys::rofi_collective_op_t_ROFI_COLLECTIVE_GATHER, None))
        }
    }
}

/// Datatype and element-count scale a collective on `T` is posted with.
fn rofi_c_collective_type<T: 'static>(
    reduce: Option<&ReduceOp>,
) -> Option<(rofisys::rofi_datatype_t, usize)> {
    if reduce.is_some() {
        get_rofi_c_dt::<T>().map(|dt| (dt, 1))
    } else if std::mem::size_of::<T>() == 0 {
        None
    } else {
        Some((
            rofisys::rofi_datatype_t_ROFI_DATATYPE_UINT8,
            std::mem::size_of::<T>(),
        ))
    }
}

static COLLECTIVE_AVAIL: std::sync::LazyLock<
    Mutex<std::collections::HashMap<(TypeId, u32, u32), bool>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Joins ROFI's collective group over `team` (all PEs when `None`) ahead of the first collective that uses it.
///
/// The first collective over a set of PEs joins its group, and the join finishes only once every PE of the set has joined,
/// blocking the calling thread until then. With the single-thread executor that thread is also the one that answers messages,
/// so a PE that reaches its first collective while a peer still needs an answer from it would deadlock the pair. Joining
/// where every PE of the set is known to arrive (the startup of the lamellae, the creation of a team) means that no later
/// collective waits for a join. Collective: every PE of `team` must call it. Does nothing when the provider has no collectives.
pub(crate) fn rofi_c_collective_join(team: Option<&[usize]>) {
    let (pes, num_pes) = match team {
        Some(team) => (team.as_ptr().cast::<u64>(), team.len() as u64),
        None => (std::ptr::null(), 0),
    };
    // SAFETY: pes/num_pes come from the live `team` slice (or null/0). A non-zero result (no collectives, or a failed join)
    // is not an error here: the first collective that needs the group reports the failure itself.
    let _ = unsafe { rofisys::rofi_collective_join(pes, num_pes) };
}

/// Whether the provider implements `kind` for `T` (and the reduction in `kind`). Asked of libfabric once per combination.
pub(crate) fn rofi_c_collective_avail<T: 'static>(kind: &CollectiveOpKind) -> bool {
    let Some((op, reduce)) = rofi_c_collective_op(kind) else {
        return false;
    };
    let Some((dt, _)) = rofi_c_collective_type::<T>(reduce) else {
        return false;
    };
    let reduce_op = reduce.map(rofi_c_reduce_op);
    let key = (TypeId::of::<T>(), op, reduce_op.map(|r| r + 1).unwrap_or(0));
    if let Some(avail) = COLLECTIVE_AVAIL
        .lock()
        .expect("rofi_c collective table mutex poisoned")
        .get(&key)
    {
        return *avail;
    }
    let avail = unsafe {
        rofisys::rofi_query_collective(
            op,
            dt,
            reduce_op.unwrap_or(rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_MIN),
        ) == 0
    };
    COLLECTIVE_AVAIL
        .lock()
        .expect("rofi_c collective table mutex poisoned")
        .insert(key, avail);
    avail
}

/// A collective that has been handed to ROFI and not yet seen to complete.
pub(crate) struct RofiCCollectiveReq(*mut std::ffi::c_void);
unsafe impl Send for RofiCCollectiveReq {}

impl RofiCCollectiveReq {
    /// Makes progress and returns whether the collective has completed. After `true` the request is released: do not
    /// call this on it again.
    pub(crate) fn progress(&self) -> bool {
        let ret = unsafe { rofisys::rofi_collective_progress(self.0) };
        if ret < 0 {
            panic!("rofi_c collective failed with error code {ret}");
        }
        ret == 1
    }
}

/// Starts collective `kind` over `team` (every PE when `None`) without waiting for it. `count` is in elements of `T`: per PE
/// for gather-like and scatter, the whole buffer otherwise (libfabric's convention). `root` is the root's rank in the team.
///
/// # Safety
/// `src` and `dst` must be valid for what the collective reads and writes, and stay valid until the returned request
/// has completed (`progress` returned `true`). Every PE of the team must start the same collectives in the same order.
pub(crate) unsafe fn rofi_c_collective_post<T: 'static>(
    kind: &CollectiveOpKind,
    team: Option<&[usize]>,
    root: usize,
    src: *const T,
    dst: *mut T,
    count: usize,
) -> RofiCCollectiveReq {
    let (op, reduce) =
        rofi_c_collective_op(kind).expect("rofi_c collective kind has no ROFI collective");
    let (dt, scale) =
        rofi_c_collective_type::<T>(reduce).expect("rofi_c collective on an unsupported type");
    let (pes, num_pes) = match team {
        Some(team) => (team.as_ptr().cast::<u64>(), team.len() as u64),
        None => (std::ptr::null(), 0),
    };
    let mut req: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: src/dst validity until completion and identical collective ordering on all PEs are the fn's contract; pes/num_pes come from the live `team` slice (or null/0) and req is a live out-pointer.
    let ret = unsafe {
        rofisys::rofi_collective_post(
            op,
            pes,
            num_pes,
            root as u64,
            src.cast::<std::ffi::c_void>(),
            dst.cast::<std::ffi::c_void>(),
            count * scale,
            dt,
            reduce
                .map(rofi_c_reduce_op)
                .unwrap_or(rofisys::rofi_atomic_op_t_ROFI_ATOMIC_OP_MIN),
            &raw mut req,
        )
    };
    if ret != 0 {
        panic!("rofi_c collective (ROFI op {op}) could not be started: error code {ret}");
    }
    RofiCCollectiveReq(req)
}
