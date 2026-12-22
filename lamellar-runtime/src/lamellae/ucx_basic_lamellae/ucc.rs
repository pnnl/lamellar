//! UCC collectives for the `ucx` lamellae: the shared implementation in `lamellae/ucc.rs`, bootstrapped over this
//! lamellae's own allocation.
use super::fabric::UcxBasicAlloc;
pub(crate) use crate::lamellae::ucc::*;

impl UccOobAlloc for UcxBasicAlloc {
    fn my_pe(&self) -> usize {
        self.my_pe
    }
    fn num_pes(&self) -> usize {
        self.num_pes
    }
    fn flags_ptr(&self) -> *mut u8 {
        self.local_range_ptr().0
    }
    fn flags_len(&self) -> usize {
        self.local_range_ptr().1
    }
    fn wait_rma(&self) {
        UcxBasicAlloc::wait_rma(self)
    }
    fn progress(&self) {
        self.progress_rma()
    }
    unsafe fn put_u8(&self, pe: usize, offset: usize, src: &[u8], blocking: bool, managed: bool) {
        // SAFETY: the trait method's contract is forwarded unchanged to the UcxBasicAlloc method (flags are this PE's local bytes; src/dst are live slices for the call).
        unsafe { self.put_inner(pe, offset, src, blocking, managed) };
    }
    unsafe fn get_u8(&self, pe: usize, offset: usize, blocking: bool, dst: &mut [u8]) {
        // SAFETY: the trait method's contract is forwarded unchanged to the UcxBasicAlloc method (flags are this PE's local bytes; src/dst are live slices for the call).
        unsafe { self.inner_get(pe, offset, blocking, dst) };
    }
}
