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
//! UCX installs its hooks in a load-time constructor, before `main`, whatever backend the program then picks, so
//! changing UCX's settings at fabric initialization is too late, and changing the process environment once threads may
//! exist is unsound. Lamellar never changes it. The self-launching `#[lamellar::main]` configures its children's
//! environment before exec instead: hooks off by default, or the cache off if the user explicitly enables hooks without
//! an MR-cache override. Every other launch (`srun`, an external `prterun` or `mpirun`, `#[lamellar::test]`) has to
//! carry `UCX_MEM_EVENTS=no` (or `UCX_MEM_MMAP_HOOK_MODE=none`, or `FI_MR_CACHE_MAX_COUNT=0`) in its pre-start
//! environment.
//!
//! Two checks reject a run that lacks it, before any libfabric endpoint is opened:
//! - `check_ucx_hooks_before_start`, at world build, before the process manager or the fabric starts: UCX is linked
//!   in, the backend being started is libfabric-based, and the user set none of `UCX_MEM_EVENTS`,
//!   `UCX_MEM_MMAP_HOOK_MODE`, `FI_MR_CACHE_MONITOR` or `FI_MR_CACHE_MAX_COUNT`. Its message says what to export for
//!   each launcher, and how to pick the ucx backend instead.
//! - [`configure_mr_cache_monitor`], the backstop when each libfabric fabric opens: UCX's hooks are still on (set
//!   explicitly, e.g. `UCX_MEM_EVENTS=yes`) and there is no MR-cache override. This also covers a shared system UCX
//!   (`UCX_DIR`), whose constructor installs the hooks the same way.
//!
//! Explicit `FI_MR_CACHE_MONITOR` or `FI_MR_CACHE_MAX_COUNT` values remain the user's responsibility and are left
//! alone.

use std::env;

/// This process's rank as the launcher reports it, for backends that learn their rank only after the fabric is open
/// (rofi), and for the start-up check, which runs before any backend knows it. Only used in diagnostics, so an unset or
/// unparsable variable just means rank 0.
#[cfg(any(
    feature = "enable-rofi-c",
    feature = "enable-ucx-basic",
    feature = "enable-ucx"
))]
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
         results (UCX_MEM_EVENTS={events:?}, UCX_MEM_MMAP_HOOK_MODE={hook_mode:?}). UCX installs them while the program \
         loads, whichever backend it then uses; this includes a shared system UCX (UCX_DIR). Set UCX_MEM_EVENTS=no (or \
         UCX_MEM_MMAP_HOOK_MODE=none) or FI_MR_CACHE_MAX_COUNT=0 in the environment BEFORE starting the program \
         (srun, prterun, mpirun, #[lamellar::test]), use the ucx backend (LAMELLAR_BACKEND=ucx), or recompile without \
         UCX support. The self-launching #[lamellar::main] sets UCX_MEM_EVENTS=no for the PEs it starts unless it is \
         already set."
    );
}

/// The start-up check (UCX-LF-COEXIST1): this program links UCX next to a libfabric-based backend, `backend` is the
/// libfabric-based backend the world is starting, and the environment leaves UCX's memory hooks at their default (on).
/// Called by the world builder before the process manager or the fabric starts; ends the process with an error that
/// says what to set. Never changes the environment.
#[cfg(any(feature = "enable-ucx-basic", feature = "enable-ucx"))]
pub(crate) fn check_ucx_hooks_before_start(backend: &str) {
    if !hooks_left_at_default(|name| env::var_os(name).is_some()) {
        return;
    }
    let pe = launcher_rank();
    let ucx = if cfg!(feature = "enable-ucx") {
        "ucx"
    } else {
        "ucx-basic"
    };
    if pe != 0 {
        panic!(
            "[LAMELLAR ERROR] PE {pe}: UCX_MEM_EVENTS is not set; the {backend} backend cannot start in a program \
             that links UCX (see PE 0's message: export UCX_MEM_EVENTS=no, or use LAMELLAR_BACKEND={ucx})"
        );
    }
    panic!(
        "[LAMELLAR ERROR] PE {pe}: the {backend} backend cannot start safely: this program also links UCX, and \
         UCX_MEM_EVENTS is not set.\n\
         \n\
         The UCX library built into this program installs memory hooks (on mmap, munmap, brk, ...) while the program \
         loads, before main, whichever backend is chosen afterwards. Those hooks stop libfabric's memory-registration \
         (MR) cache from seeing memory being unmapped, so it can hand the NIC stale registrations: wrong results or \
         crashes. They can only be switched off in the environment the program starts with; Lamellar does not change \
         it.\n\
         \n\
         To use {backend}, export UCX_MEM_EVENTS=no to every PE before the program starts:\n\
         \x20   export UCX_MEM_EVENTS=no\n\
         \x20   srun ... ./program               (with --export=<list>, add UCX_MEM_EVENTS=no to the list)\n\
         \x20   prterun -x UCX_MEM_EVENTS ... ./program\n\
         \x20   mpirun -x UCX_MEM_EVENTS ... ./program   (Open MPI; MPICH / Hydra: mpirun -genv UCX_MEM_EVENTS no ...)\n\
         The built-in launcher (a #[lamellar::main] program started without srun, prterun or mpirun, which launches \
         its own PEs) sets UCX_MEM_EVENTS=no for them automatically.\n\
         \n\
         To use UCX instead, set LAMELLAR_BACKEND={ucx} (or pick it in LamellarWorldBuilder::with_lamellae); UCX keeps \
         its hooks. Or build without UCX support (no enable-ucx / enable-ucx-basic feature)."
    );
}

/// Whether the user left UCX's memory hooks at their default (on) and gave no MR-cache override either: none of
/// `UCX_MEM_EVENTS`, `UCX_MEM_MMAP_HOOK_MODE`, `FI_MR_CACHE_MONITOR`, `FI_MR_CACHE_MAX_COUNT` is in the environment.
/// An explicit value of any of them is left to [`configure_mr_cache_monitor`].
#[cfg(any(feature = "enable-ucx-basic", feature = "enable-ucx", test))]
fn hooks_left_at_default(is_set: impl Fn(&str) -> bool) -> bool {
    ![
        "UCX_MEM_EVENTS",
        "UCX_MEM_MMAP_HOOK_MODE",
        "FI_MR_CACHE_MONITOR",
        "FI_MR_CACHE_MAX_COUNT",
    ]
    .iter()
    .any(|name| is_set(name))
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

    #[test]
    fn start_up_check_only_when_everything_is_unset() {
        let with = |vars: &'static [&'static str]| move |name: &str| vars.contains(&name);
        assert!(hooks_left_at_default(with(&[])));
        assert!(hooks_left_at_default(with(&[
            "LAMELLAR_BACKEND",
            "FI_MR_CACHE_MAX_SIZE"
        ])));
        for set in [
            "UCX_MEM_EVENTS",
            "UCX_MEM_MMAP_HOOK_MODE",
            "FI_MR_CACHE_MONITOR",
            "FI_MR_CACHE_MAX_COUNT",
        ] {
            let vars: &'static [&'static str] = Box::leak(Box::new([set]));
            assert!(!hooks_left_at_default(with(vars)), "{set}");
        }
    }
}
