//! Child-only defaults for the self-launching `#[lamellar::main]` path.
//!
//! External launchers and `#[lamellar::test]` do not use this hook: supply UCX/OFI safety settings in their
//! pre-start environment. Runtime fabric initialization validates that environment but never changes it.

use std::{ffi::OsString, process::Command};

/// Configure the launcher's child environment without mutating the current process environment.
///
/// MR-cache sizing uses the launching parent's physical memory, which may differ from remote nodes on a
/// heterogeneous allocation. Set `FI_MR_CACHE_MAX_SIZE` explicitly to override it. External/test launches that
/// leave it unset use the provider's default instead of Lamellar's former per-rank physical-memory default.
#[doc(hidden)]
pub fn configure_libfabric_launch_env(command: &mut Command, backend: &str) {
    configure_with(
        command,
        backend,
        cfg!(any(feature = "enable-ucx-basic", feature = "enable-ucx")),
        |name| std::env::var_os(name),
        node_total_memory_bytes,
    );
}

pub(crate) fn ucx_memory_hooks_active(events: Option<&str>, hook_mode: Option<&str>) -> bool {
    let is = |value: Option<&str>, values: &[&str]| {
        value.is_some_and(|v| values.contains(&v.trim().to_ascii_lowercase().as_str()))
    };
    !is(events, &["n", "no", "off", "0", "f", "false"]) && !is(hook_mode, &["none"])
}

fn configure_with(
    command: &mut Command,
    backend: &str,
    ucx_linked: bool,
    get_env: impl Fn(&str) -> Option<OsString>,
    memory_bytes: impl FnOnce() -> Option<u64>,
) {
    let libfabric = backend.starts_with("libfabric");
    let rofi = matches!(backend, "rofi" | "rofi_c" | "rofi-c");
    if !libfabric && !rofi {
        return;
    }

    if libfabric && get_env("FI_MR_CACHE_MAX_SIZE").is_none() {
        if let Some(bytes) = memory_bytes() {
            command.env("FI_MR_CACHE_MAX_SIZE", bytes.to_string());
        } else {
            eprintln!(
                "Warning: unable to determine parent system memory for FI_MR_CACHE_MAX_SIZE; using provider default"
            );
        }
    }

    // ofi_rxm without a shared receive queue keeps a private receive queue per connection
    // (FI_OFI_RXM_MSG_RX_SIZE x FI_OFI_RXM_BUFFER_SIZE, 2 MiB by default), and every PE opens a connection to each PE it
    // talks to: about 2 MiB of anonymous memory per remote PE per PE, which grows with the total number of PEs
    // (9 GB per node for every node added at 64 PEs per node). A shared receive queue removes that growth and
    // measured no performance difference. Set FI_OFI_RXM_USE_SRX=0 to get the previous behaviour.
    if libfabric && get_env("FI_OFI_RXM_USE_SRX").is_none() {
        command.env("FI_OFI_RXM_USE_SRX", "1");
    }

    // UCX installs its hooks at load time. Only child env, before exec, can turn them off safely.
    let events = get_env("UCX_MEM_EVENTS");
    let hook_mode = get_env("UCX_MEM_MMAP_HOOK_MODE");
    if events.is_none() {
        command.env("UCX_MEM_EVENTS", "no");
    } else if ucx_linked
        && ucx_memory_hooks_active(
            events.as_deref().and_then(|v| v.to_str()),
            hook_mode.as_deref().and_then(|v| v.to_str()),
        )
        && get_env("FI_MR_CACHE_MONITOR").is_none()
        && get_env("FI_MR_CACHE_MAX_COUNT").is_none()
    {
        // Respect explicitly active UCX hooks; retain the old cache-disable fallback, but before child startup.
        command.env("FI_MR_CACHE_MAX_COUNT", "0");
        eprintln!(
            "[LAMELLAR WARNING] UCX memory hooks are enabled; disabling libfabric's MR cache for the launched job (FI_MR_CACHE_MAX_COUNT=0)"
        );
    }
}

#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric",
    feature = "enable-rofi-c"
))]
fn node_total_memory_bytes() -> Option<u64> {
    // SAFETY: sysconf reads these numeric system properties; neither call mutates process environment.
    let (pages, page_size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    if pages <= 0 || page_size <= 0 {
        return None;
    }
    (pages as u64).checked_mul(page_size as u64)
}

#[cfg(not(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric",
    feature = "enable-rofi-c"
)))]
fn node_total_memory_bytes() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured(backend: &str, ucx: bool, env: &[(&str, &str)]) -> Command {
        let mut command = Command::new("unused-test-command");
        command.env_clear();
        for (key, value) in env {
            command.env(key, value);
        }
        configure_with(
            &mut command,
            backend,
            ucx,
            |name| {
                env.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(*value))
            },
            || Some(123456),
        );
        command
    }

    fn value(command: &Command, key: &str) -> Option<OsString> {
        command
            .get_envs()
            .find(|(name, _)| *name == key)
            .and_then(|(_, value)| value.map(OsString::from))
    }

    #[test]
    fn libfabric_defaults_are_child_only() {
        for backend in ["libfabric-safe-basic", "libfabric-basic", "libfabric"] {
            let command = configured(backend, true, &[]);
            assert_eq!(
                value(&command, "FI_MR_CACHE_MAX_SIZE"),
                Some("123456".into())
            );
            assert_eq!(value(&command, "UCX_MEM_EVENTS"), Some("no".into()));
            assert_eq!(value(&command, "FI_MR_CACHE_MAX_COUNT"), None);
            assert_eq!(value(&command, "FI_OFI_RXM_USE_SRX"), Some("1".into()));
            assert_eq!(value(&command, "FI_UNIVERSE"), None);
            assert_eq!(value(&command, "FI_UNIVERSE_SIZE"), None);
        }
        assert_eq!(configured("ucx-basic", true, &[]).get_envs().count(), 0);
    }

    #[test]
    fn rofi_aliases_get_safety_defaults_not_new_size_tuning() {
        for backend in ["rofi", "rofi_c", "rofi-c"] {
            let command = configured(backend, true, &[]);
            assert_eq!(value(&command, "UCX_MEM_EVENTS"), Some("no".into()));
            assert_eq!(value(&command, "FI_MR_CACHE_MAX_SIZE"), None);
            assert_eq!(value(&command, "FI_OFI_RXM_USE_SRX"), None);
            let command = configured(backend, true, &[("UCX_MEM_EVENTS", "yes")]);
            assert_eq!(value(&command, "UCX_MEM_EVENTS"), Some("yes".into()));
            assert_eq!(value(&command, "FI_MR_CACHE_MAX_COUNT"), Some("0".into()));
        }
    }

    #[test]
    fn explicit_overrides_and_disabled_hooks_are_preserved() {
        let command = configured(
            "libfabric-safe-basic",
            true,
            &[("FI_MR_CACHE_MAX_SIZE", "77"), ("UCX_MEM_EVENTS", "yes")],
        );
        assert_eq!(value(&command, "FI_MR_CACHE_MAX_SIZE"), Some("77".into()));
        assert_eq!(value(&command, "FI_MR_CACHE_MAX_COUNT"), Some("0".into()));
        for env in [
            vec![("UCX_MEM_EVENTS", "yes"), ("FI_MR_CACHE_MAX_COUNT", "17")],
            vec![
                ("UCX_MEM_EVENTS", "yes"),
                ("FI_MR_CACHE_MONITOR", "disabled"),
            ],
            vec![
                ("UCX_MEM_EVENTS", "yes"),
                ("UCX_MEM_MMAP_HOOK_MODE", " NoNe "),
            ],
            vec![("UCX_MEM_EVENTS", " OFF ")],
        ] {
            let command = configured("libfabric-basic", true, &env);
            assert_ne!(value(&command, "FI_MR_CACHE_MAX_COUNT"), Some("0".into()));
            for (key, expected) in env {
                assert_eq!(value(&command, key), Some(expected.into()));
            }
        }
        let command = configured("libfabric-safe-basic", false, &[("UCX_MEM_EVENTS", "yes")]);
        assert_eq!(value(&command, "FI_MR_CACHE_MAX_COUNT"), None);
    }

    #[test]
    fn missing_memory_query_keeps_provider_default() {
        let mut command = Command::new("unused-test-command");
        command.env_clear();
        configure_with(
            &mut command,
            "libfabric-safe-basic",
            true,
            |_| None,
            || None,
        );
        assert_eq!(value(&command, "FI_MR_CACHE_MAX_SIZE"), None);
        assert_eq!(value(&command, "UCX_MEM_EVENTS"), Some("no".into()));
    }

    #[test]
    fn hook_boolean_spellings() {
        for off in ["n", "no", "off", "0", "f", "false", " FALSE "] {
            assert!(!ucx_memory_hooks_active(Some(off), None));
        }
        assert!(!ucx_memory_hooks_active(None, Some(" NONE ")));
        assert!(ucx_memory_hooks_active(None, None));
        assert!(ucx_memory_hooks_active(Some("yes"), None));
    }
}
