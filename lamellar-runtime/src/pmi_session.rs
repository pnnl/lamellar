//! The process's one PMI session.
//!
//! The world builder opens it before any network backend starts (the placement code needs to know which PEs share the node, and only the
//! process manager can say), and every backend takes a clone of it instead of opening a session of its own. Opening PMI more than once
//! per process is not safe on every flavour (PMIx counts its initialisations, PMI2 does not), and the session that starts PMIx is the one
//! that has to finalize it: a session stored in a `static` is never dropped, so the process would exit without a finalize.
//!
//! The session is closed when the last holder drops it: the world releases its own reference at the end of its teardown, after the
//! lamellae (which hold the others) have been dropped.

use parking_lot::Mutex;
use pmi::pmi::{Pmi, PmiBuilder, PmiError};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

static SESSION: Mutex<Option<Arc<dyn Pmi>>> = Mutex::new(None);

/// What to tell a user whose PMI session could not be opened: which PMIs this build speaks, which the launcher offered, and how the
/// two usually come about. `is_set` looks up an environment variable (a parameter so the text can be tested).
fn failure_hint(code: i32, compiled: &[&str], is_set: impl Fn(&str) -> bool) -> String {
    let mut offered = Vec::new();
    if is_set("PMIX_RANK") {
        offered.push("PMIx (PMIX_RANK)");
    }
    if is_set("PMI_FD") || is_set("PMI_RANK") {
        offered.push("PMI-1 or PMI-2 (PMI_FD/PMI_RANK)");
    }
    let offered = if offered.is_empty() {
        "no PMI at all (neither PMIX_RANK nor PMI_RANK/PMI_FD is set)".to_string()
    } else {
        offered.join(" and ")
    };
    format!(
        "lamellar: could not open a PMI session (PMI error {code}).\n  \
         this build can use:  {}\n  \
         the launcher offered: {offered}\n  \
         prterun and `srun --mpi=pmix` provide PMIx, `srun --mpi=pmi2` provides PMI-2, and a plain `srun` on a site whose default is \
         `--mpi=none` provides none (`srun --mpi=list` shows what the site offers).\n  \
         Start the job with a launcher that provides one of the PMIs this build can use, or rebuild with the feature that matches \
         the launcher (with-pmix, with-pmi2).",
        compiled.join(", ")
    )
}

/// The process's PMI session, opened on the first call.
pub(crate) fn get() -> Result<Arc<dyn Pmi>, PmiError> {
    let mut session = SESSION.lock();
    if let Some(pmi) = session.as_ref() {
        return Ok(pmi.clone());
    }
    let pmi: Arc<dyn Pmi> = match PmiBuilder::init() {
        Ok(pmi) => Arc::new(pmi),
        Err(error) => {
            // said once per process, whoever asked first: the backends that need PMI fail right after, the others carry on without
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "{}",
                    failure_hint(error.c_err(), &pmi::pmi::Backend::compiled(), |name| {
                        std::env::var_os(name).is_some()
                    })
                );
            }
            return Err(error);
        }
    };
    *session = Some(pmi.clone());
    Ok(pmi)
}

#[cfg(test)]
mod tests {
    use super::failure_hint;

    #[test]
    fn the_hint_names_what_the_build_has_and_what_the_launcher_gave() {
        let none = failure_hint(-25, &["PMIx", "PMI-2"], |_| false);
        assert!(none.contains("PMI error -25"));
        assert!(none.contains("this build can use:  PMIx, PMI-2"));
        assert!(none.contains("no PMI at all"));
        assert!(none.contains("--mpi=none"));

        let pmix = failure_hint(1, &["PMIx"], |v| v == "PMIX_RANK");
        assert!(pmix.contains("the launcher offered: PMIx (PMIX_RANK)"));
        assert!(!pmix.contains("no PMI at all"));

        let legacy = failure_hint(1, &["PMIx"], |v| v == "PMI_FD");
        assert!(legacy.contains("PMI-1 or PMI-2"));

        let both = failure_hint(1, &["PMIx", "PMI-2"], |v| {
            v == "PMIX_RANK" || v == "PMI_RANK"
        });
        assert!(both.contains("PMIx (PMIX_RANK) and PMI-1 or PMI-2"));
    }
}

/// Drops the world's own reference to the session. It closes once the backends that took clones have dropped theirs.
pub(crate) fn release() {
    *SESSION.lock() = None;
}
