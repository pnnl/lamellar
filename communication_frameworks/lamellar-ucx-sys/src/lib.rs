#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

pub fn ucp_dt_make_contig(element_size: usize) -> ucp_datatype_t {
    ((element_size as ucp_datatype_t) << (ucp_dt_type::UCP_DATATYPE_SHIFT as ucp_datatype_t))
        | (ucp_dt_type::UCP_DATATYPE_CONTIG as ucp_datatype_t)
}

pub fn UCS_PTR_IS_ERR(ptr: ucs_status_ptr_t) -> bool {
    ptr as usize >= ucs_status_t::UCS_ERR_LAST as usize
}

pub fn UCS_PTR_IS_PTR(ptr: ucs_status_ptr_t) -> bool {
    // UCX's uintptr_t macro intentionally wraps null - 1 to exclude immediate success.
    (ptr as usize).wrapping_sub(1) < (ucs_status_t::UCS_ERR_LAST as usize).wrapping_sub(1)
}

pub fn UCS_PTR_RAW_STATUS(ptr: ucs_status_ptr_t) -> ucs_status_t {
    unsafe { std::mem::transmute(ptr as i8) }
}

pub fn UCS_PTR_STATUS(ptr: ucs_status_ptr_t) -> ucs_status_t {
    if UCS_PTR_IS_PTR(ptr) {
        ucs_status_t::UCS_INPROGRESS
    } else {
        UCS_PTR_RAW_STATUS(ptr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_is_immediate_success_not_a_request() {
        let ptr = std::ptr::null_mut();
        assert!(!UCS_PTR_IS_PTR(ptr));
        assert!(!UCS_PTR_IS_ERR(ptr));
        assert_eq!(UCS_PTR_STATUS(ptr), ucs_status_t::UCS_OK);
    }

    #[test]
    fn live_pointer_is_an_in_progress_request() {
        let mut byte = 0u8;
        let ptr = (&mut byte as *mut u8).cast();
        assert!(UCS_PTR_IS_PTR(ptr));
        assert!(!UCS_PTR_IS_ERR(ptr));
        assert_eq!(UCS_PTR_STATUS(ptr), ucs_status_t::UCS_INPROGRESS);
    }

    #[test]
    fn encoded_error_range_is_not_a_request() {
        let first_error = ucs_status_t::UCS_ERR_LAST as isize;
        for status in first_error..=-1 {
            // Encoded statuses are only compared, never dereferenced.
            let ptr = status as ucs_status_ptr_t;
            assert!(!UCS_PTR_IS_PTR(ptr), "status {status}");
            assert!(UCS_PTR_IS_ERR(ptr), "status {status}");
        }
        let below_errors = (first_error - 1) as ucs_status_ptr_t;
        assert!(UCS_PTR_IS_PTR(below_errors));
        assert!(!UCS_PTR_IS_ERR(below_errors));
        assert_eq!(
            UCS_PTR_STATUS(first_error as ucs_status_ptr_t),
            ucs_status_t::UCS_ERR_LAST
        );
        assert_eq!(
            UCS_PTR_STATUS(usize::MAX as ucs_status_ptr_t),
            ucs_status_t::UCS_ERR_NO_MESSAGE
        );
    }
}
