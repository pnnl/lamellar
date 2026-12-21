//! Lamellar-specific launcher wrapper around [`hpc_launch`], providing
//! `#[lamellar_main::main]` / `#[lamellar_main::test]`. Adds
//! `--lamellae`/`--cmd-queue`/`--batcher` launch flags, lamellar's backend
//! list in `--help`, backend-aware PE defaulting, and `enable-prof` support
//! on top of the generic launch support `hpc_launch` provides standalone.
//!
//! Most users get this for free via `lamellar`'s `enable-lamellar-main`
//! feature, which reexports [`main`]/[`test`] as `#[lamellar::main]`/
//! `#[lamellar::test]`.

pub use lamellar_main_impl::{main, test};

pub use hpc_launch::{
    core_count, cores_per_package, default_threads_per_pe, explicit_cores_per_pe, in_slurm_step,
    numa_domain_count, package_count, pe_id, pu_count, resolve_pe_defaults, use_srun,
};

/// Whether this process was already started as a PE, so the generated `main` runs the program body instead of
/// re-executing itself under `prterun`/`srun`: [`hpc_launch::already_launched`], or a PE started by hand (or by a
/// launcher that only sets Lamellar's variables, such as `oshrun`) with both `LAMELLAR_PE_ID` and `LAMELLAR_NUM_PES`
/// set (LI-10). Such a PE already has its place in the job (the shared-memory backends read both variables, and
/// `LAMELLAR_JOB_ID` when set, to find their peers); started again under `prterun --np 1` it would instead run as a
/// separate one-PE job.
pub fn already_launched(own_env_var: &str) -> bool {
    hpc_launch::already_launched(own_env_var) || started_as_pe(&|k| std::env::var_os(k))
}

// LAMELLAR_PE_ID and LAMELLAR_NUM_PES both set (non-empty); `env` reads a variable
fn started_as_pe(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    ["LAMELLAR_PE_ID", "LAMELLAR_NUM_PES"]
        .iter()
        .all(|k| env(k).is_some_and(|v| !v.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::started_as_pe;
    use std::ffi::OsString;

    fn with(vars: &[(&str, &str)]) -> bool {
        let vars: Vec<(String, OsString)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        started_as_pe(&|k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()))
    }

    #[test]
    fn pe_id_and_num_pes_mean_launched() {
        assert!(with(&[("LAMELLAR_PE_ID", "0"), ("LAMELLAR_NUM_PES", "1")]));
        assert!(with(&[
            ("LAMELLAR_PE_ID", "3"),
            ("LAMELLAR_NUM_PES", "4"),
            ("LAMELLAR_JOB_ID", "77")
        ]));
        assert!(!with(&[]));
        assert!(
            !with(&[("LAMELLAR_PE_ID", "0")]),
            "PE id alone is not a launch"
        );
        assert!(
            !with(&[("LAMELLAR_NUM_PES", "4")]),
            "a PE count alone is not a launch"
        );
        assert!(!with(&[("LAMELLAR_JOB_ID", "77")]));
        assert!(
            !with(&[("LAMELLAR_PE_ID", ""), ("LAMELLAR_NUM_PES", "4")]),
            "empty counts as unset"
        );
    }
}

/// Base `--help` body text for the generic launch flags, naming the
/// `LAMELLAR_*` environment variables behind them.
pub fn generic_help_text() -> String {
    hpc_launch::generic_help_text_with_prefix("LAMELLAR")
}

/// Initializes a `tracing-subscriber` global subscriber from the
/// `LAMELLAR_LOG` environment variable, if set. Mirrors `RUST_LOG` syntax.
pub fn init_tracing_from_env() {
    hpc_launch::init_tracing_from_env_var("LAMELLAR_LOG");
}

#[cfg(feature = "use-prterun")]
pub use hpc_launch::prrte_sys;
