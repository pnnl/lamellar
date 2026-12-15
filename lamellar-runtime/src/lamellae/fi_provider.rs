//! Start-up check of `FI_PROVIDER` for the libfabric and ROFI backends (OFI-ENV1).
//!
//! `ofi_rxm` opens libfabric's utility collective provider, `off_coll`, for every domain on which Lamellar asks for
//! collectives. An include list such as `FI_PROVIDER=verbs` filters `off_coll` out as well, and `fi_cq_open` then fails
//! with `-38` (`FI_ENOSYS`), which the backends report as `InitError(38)` or worse. The check below only warns: it
//! cannot know whether the provider it would pick is a layered one.

// not every build has an OFI backend; the parser is unit-tested in every build
#![cfg_attr(
    not(any(
        feature = "enable-rofi-c",
        feature = "enable-libfabric",
        feature = "enable-libfabric-basic",
        feature = "enable-libfabric-safe-basic"
    )),
    allow(dead_code)
)]

/// Whether an `FI_PROVIDER` value lets libfabric load `off_coll`. Follows libfabric's filter syntax: a comma-separated
/// list of provider names (layered names such as `verbs;ofi_rxm` are split on `;` too), which is an exclude list when
/// it starts with `^`. Unset or empty means no filter.
pub(crate) fn fi_provider_allows_off_coll(value: Option<&str>) -> bool {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return true;
    };
    let (exclude, list) = match value.strip_prefix('^') {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    let names_off_coll = list
        .split([',', ';'])
        .any(|name| name.trim().eq_ignore_ascii_case("off_coll"));
    names_off_coll != exclude
}

/// The rank the launcher gave this process, read from the environment (the fabric is not up yet when the check runs).
fn launcher_rank() -> Option<usize> {
    [
        "PMIX_RANK",
        "PMI_RANK",
        "OMPI_COMM_WORLD_RANK",
        "FLUX_TASK_RANK",
        "SLURM_PROCID",
    ]
    .iter()
    .find_map(|v| std::env::var(v).ok()?.trim().parse().ok())
}

/// Warn once, from PE 0 (or a process without a launcher rank), when `FI_PROVIDER` filters out `off_coll`.
pub(crate) fn warn_if_off_coll_filtered() {
    let value = std::env::var("FI_PROVIDER").ok();
    if fi_provider_allows_off_coll(value.as_deref()) {
        return;
    }
    if launcher_rank().is_some_and(|rank| rank != 0) {
        return;
    }
    crate::warnings::RuntimeWarning::FiProviderWithoutOffColl(value.as_deref().unwrap_or_default())
        .print();
}

#[cfg(test)]
mod tests {
    use super::fi_provider_allows_off_coll as allows;

    #[test]
    fn unset_or_empty_allows() {
        assert!(allows(None));
        assert!(allows(Some("")));
        assert!(allows(Some("  ")));
    }

    #[test]
    fn include_list_needs_off_coll() {
        assert!(!allows(Some("verbs")));
        assert!(!allows(Some("verbs;ofi_rxm")));
        assert!(!allows(Some("verbs,ofi_rxm")));
        assert!(allows(Some("verbs,off_coll")));
        assert!(allows(Some("verbs,ofi_rxm,off_coll")));
        assert!(allows(Some(" verbs , OFF_COLL ")));
        assert!(allows(Some("verbs;ofi_rxm,off_coll")));
    }

    #[test]
    fn exclude_list_must_not_name_off_coll() {
        assert!(allows(Some("^psm3")));
        assert!(allows(Some("^psm3,opx,shm,sm2,sockets,tcp,udp")));
        assert!(!allows(Some("^off_coll")));
        assert!(!allows(Some("^psm3,off_coll")));
    }
}
