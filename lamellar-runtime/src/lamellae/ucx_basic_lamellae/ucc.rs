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
    unsafe fn flags_u8(&self) -> &mut [u8] {
        // SAFETY: as_mut_slice views this allocation's local bytes as u8; the OOB protocol is the only user of them while it runs.
        unsafe { self.as_mut_slice::<u8>() }
    }
    fn wait_rma(&self) {
        UcxBasicAlloc::wait_rma(self)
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
