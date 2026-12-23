//! Test-only fault injection for the collective memory registrations (REG-ERR1).
//!
//! With the `test-fault-injection` feature (never a default, not for production builds) a test can make the next
//! collective registration on one chosen PE fail as if the backend had refused it: `ucp_mem_map` on ucx, `fi_mr_reg` on
//! libfabric, the ROFI registration on rofi_c. That PE then takes the same path as a real failure: it contributes the
//! failed-entry marker to the key exchange, and every PE of the allocation returns an error.
//!
//! Without the feature, `registration_fails` is a constant `false` and the hooks compile away.

/// Whether the collective registration that PE `my_pe` is about to make must fail (test-only, see the module doc).
#[cfg(all(
    not(feature = "test-fault-injection"),
    any(
        feature = "enable-ucx",
        feature = "enable-libfabric",
        feature = "enable-rofi-c"
    )
))]
#[inline(always)]
pub(crate) fn registration_fails(_my_pe: usize) -> bool {
    false
}

#[cfg(all(
    feature = "test-fault-injection",
    any(
        feature = "enable-ucx",
        feature = "enable-libfabric",
        feature = "enable-rofi-c"
    )
))]
pub(crate) use injection::registration_fails;

#[cfg(feature = "test-fault-injection")]
pub mod injection {
    //! The public side of the test-only hook (`lamellar::__test_fault_injection`).
    use std::sync::atomic::{AtomicUsize, Ordering};

    const DISARMED: usize = usize::MAX;
    static TARGET_PE: AtomicUsize = AtomicUsize::new(DISARMED);
    static SKIP: AtomicUsize = AtomicUsize::new(0);

    /// **Test-only.** Make a collective memory registration fail on PE `pe`: the first `skip` registrations that PE
    /// makes from now on succeed, and the one after fails. A shared memory region or array allocation makes two (the
    /// collective sync area, then the data); registering external memory makes one. Call it on every PE with the same
    /// arguments (only PE `pe` acts on it) before the collective call. One-shot: it disarms when it fires.
    pub fn fail_registration(pe: usize, skip: usize) {
        SKIP.store(skip, Ordering::SeqCst);
        TARGET_PE.store(pe, Ordering::SeqCst);
    }

    /// **Test-only.** Cancel a [`fail_registration`] that has not fired yet.
    pub fn disarm() {
        TARGET_PE.store(DISARMED, Ordering::SeqCst);
    }

    #[cfg(any(
        feature = "enable-ucx",
        feature = "enable-libfabric",
        feature = "enable-rofi-c"
    ))]
    pub(crate) fn registration_fails(my_pe: usize) -> bool {
        if TARGET_PE.load(Ordering::SeqCst) != my_pe {
            return false;
        }
        if SKIP
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |s| s.checked_sub(1))
            .is_ok()
        {
            return false;
        }
        TARGET_PE
            .compare_exchange(my_pe, DISARMED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}
