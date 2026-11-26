//! Keeps libfabric's memory-registration cache from serving stale registrations.
//!
//! The libfabric providers register memory for the NIC on demand and cache the registrations, keyed by address
//! range. A cached entry is only valid while the pages behind it are unchanged, so the cache relies on a "memory
//! monitor" to learn about `munmap` / `mmap`. libfabric's default monitor (memhooks) works by patching the libc entry
//! points. When UCX is linked into the same program (any build with `enable-ucx-basic` or `enable-ucx`) its `ucm`
//! library installs its own hooks on the same functions when the program starts, even if the UCX backend is not the
//! one in use, and with both in place memhooks no longer sees the unmaps: a large buffer that is freed and allocated
//! again at the same address then hits the old entry and the NIC reads or writes the old physical pages.
//!
//! This showed up as an all-reduce that finished but returned only the calling PE's own contribution. The
//! collective provider allocates a fresh temporary buffer for every operation, and rxm registers it on the fly for
//! any message that goes through the rendezvous protocol (256 KiB here). Eager and segmented (SAR) messages copy
//! through bounce buffers and are not affected.
//! The results were correct with UCX's memory hooks switched off (`UCX_MEM_EVENTS=no`) and with the cache disabled.
//! The userfaultfd monitor, whose notifications come from the kernel, also fixed that case, but it is not a safe
//! choice: with it, libfabric runs failed intermittently (a runtime allocation reporting out of memory, or a
//! segfault) in tests that create many arrays, with or without UCX's hooks.
//!
//! The self-launching `#[lamellar::main]` configures its children's environment before exec: hooks off by default,
//! or the cache off if the user explicitly enables hooks without an MR-cache override. Fabric initialization cannot
//! safely mutate process environment: the caller or PMI may already have created threads. It instead rejects the
//! conflicting default configuration before opening the fabric. External launches and `#[lamellar::test]` must set
//! `UCX_MEM_EVENTS=no` (or `UCX_MEM_MMAP_HOOK_MODE=none`) or `FI_MR_CACHE_MAX_COUNT=0` in the pre-start environment.
//! UCX installs its hooks in a load-time constructor, so changing its settings after startup is too late. Explicit
//! `FI_MR_CACHE_MONITOR` or `FI_MR_CACHE_MAX_COUNT` values remain the user's responsibility and are left alone.

use std::env;

/// This process's rank as the launcher reports it, for backends that learn their rank only after the fabric is open
/// (rofi). Only used in the validation diagnostic, so an unset or unparsable variable just means rank 0.
#[cfg(feature = "enable-rofi-c")]
pub(crate) fn launcher_rank() -> usize {
    ["PMIX_RANK", "PMI_RANK", "SLURM_PROCID"]
        .iter()
        .find_map(|name| env::var(name).ok()?.trim().parse().ok())
        .unwrap_or(0)
}

/// Validate, without mutating process environment, before opening any libfabric endpoint (including ROFI's).
/// Explicit MR-cache overrides retain their existing user-responsibility semantics.
pub(crate) fn configure_mr_cache_monitor(my_pe: usize) {
    let events = env::var("UCX_MEM_EVENTS").ok();
    let hook_mode = env::var("UCX_MEM_MMAP_HOOK_MODE").ok();
    assert!(
        !configuration_conflicts(
            cfg!(any(feature = "enable-ucx-basic", feature = "enable-ucx")),
            env::var_os("FI_MR_CACHE_MONITOR").is_some()
                || env::var_os("FI_MR_CACHE_MAX_COUNT").is_some(),
            events.as_deref(),
            hook_mode.as_deref(),
        ),
        "[LAMELLAR ERROR] PE {my_pe}: UCX memory hooks conflict with libfabric's MR cache and can produce incorrect \
         results. Set UCX_MEM_EVENTS=no or FI_MR_CACHE_MAX_COUNT=0 in the environment BEFORE starting the program \
         (including external launches and #[lamellar::test]), or recompile without UCX support. The self-launching \
         #[lamellar::main] configures its children; an already-launched process bypasses that setup."
    );
}

fn configuration_conflicts(
    ucx_linked: bool,
    explicit_mr_override: bool,
    events: Option<&str>,
    hook_mode: Option<&str>,
) -> bool {
    ucx_linked
        && !explicit_mr_override
        && crate::launch_env::ucx_memory_hooks_active(events, hook_mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_requires_prestart_setup_or_explicit_override() {
        assert!(configuration_conflicts(true, false, None, None));
        assert!(configuration_conflicts(true, false, Some("yes"), None));
        assert!(!configuration_conflicts(false, false, None, None));
        assert!(!configuration_conflicts(true, true, None, None));
        assert!(!configuration_conflicts(true, false, Some(" NO "), None));
        assert!(!configuration_conflicts(true, false, None, Some("none")));
    }
}
