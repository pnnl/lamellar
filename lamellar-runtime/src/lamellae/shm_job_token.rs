//! The per-job token in the shared-memory lamellae's segment names (T-22).
//!
//! Every name the shared-memory lamellae create in `/dev/shm` (`lamellar_<token>_...`, see `shmem_lamellae::heap`,
//! `shmem_lamellae::external` and `shmem_utils`) carries this token, so the PEs of one job on a node find each other's
//! segments and two jobs on the same node never use the same names. All PEs of a job on a node must compute the same
//! token without talking to each other first (the names are how they find each other), so it is built only from what the
//! launcher gave every PE alike:
//!
//! 1. the allocation: `SLURM_JOB_ID` with `SLURM_STEP_ID` (an `srun` step), else `PBS_JOBID`, `LSB_JOBID` or
//!    `FLUX_JOB_ID`;
//! 2. the launch: the PMI job id (PMIx `PMIX_JOBID`, PMI-2 `PMI2_Job_GetId`, PMI-1's job id; one per `prterun`,
//!    `mpirun` or `srun` step), else `LAMELLAR_JOB_ID` (set by `oshrun`), else `PMIX_NAMESPACE` (set by every PMIx
//!    server: PRRTE's `prterun`, Open MPI 5's `mpirun`, `srun --mpi=pmix`), else `OMPI_MCA_ess_base_jobid` (Open MPI 4),
//!    else `PMI_JOBID` (`srun --mpi=pmi2`, `<job>.<step>`).
//!
//! The allocation alone is not enough: two launches inside one allocation (two `prterun`s in one batch script, two
//! `srun --overlap` steps) share `SLURM_JOB_ID`, and before this token they shared the names too (with no launcher id at
//! all, every job was job 0). When there is no launch id:
//!
//! * a 1-PE job (nobody to agree with) adds its pid and a time-based nonce;
//! * a multi-PE job with a PMI session takes PE 0's nonce through the PMI key-value store (the existing bootstrap);
//! * a multi-PE job started by hand, with neither PMI nor `LAMELLAR_JOB_ID`, has nothing it can agree on: its token is the
//!   allocation part alone, as unique as the job id 0 it had before (`LAMELLAR_JOB_ID` makes it unique).
//!
//! The parts are hashed (FNV-1a, the same in every build) into a `usize`, which is how the names have always printed the
//! job id, so the names keep their shape and the `lamellar_` prefix that the start-up sweep (`shm_sweep`) matches.

/// The allocation part: Slurm's job and step, else another resource manager's job id.
const ALLOC_VARS: &[&str] = &["PBS_JOBID", "LSB_JOBID", "FLUX_JOB_ID"];
/// Launch ids from the environment, in order, after the PMI job id and `LAMELLAR_JOB_ID`.
const LAUNCH_VARS: &[&str] = &["PMIX_NAMESPACE", "OMPI_MCA_ess_base_jobid", "PMI_JOBID"];

/// The token's parts, in order (see the module docs). `env` reads a variable (empty values count as unset),
/// `pmi_job_id` is the PMI session's job id string ("" when there is none or it has none), `nonce` makes a fresh nonce
/// and `agree` returns PE 0's nonce to every PE (through PMI; `None` without a PMI session).
fn token_parts(
    env: &dyn Fn(&str) -> Option<String>,
    pmi_job_id: &str,
    num_pes: usize,
    nonce: &dyn Fn() -> String,
    agree: Option<&dyn Fn(&str) -> String>,
) -> Vec<String> {
    let env = |k: &str| env(k).filter(|v| !v.trim().is_empty());
    let mut parts = Vec::new();
    if let Some(job) = env("SLURM_JOB_ID").or_else(|| env("SLURM_JOBID")) {
        let step = env("SLURM_STEP_ID")
            .or_else(|| env("SLURM_STEPID"))
            .unwrap_or_default();
        parts.push(format!("slurm={job}.{step}"));
    } else if let Some((k, v)) = ALLOC_VARS.iter().find_map(|k| env(k).map(|v| (*k, v))) {
        parts.push(format!("{k}={v}"));
    }
    let launch = Some(pmi_job_id.trim())
        .filter(|s| !s.is_empty())
        .map(|s| format!("pmi={s}"))
        .or_else(|| env("LAMELLAR_JOB_ID").map(|v| format!("LAMELLAR_JOB_ID={v}")))
        .or_else(|| {
            LAUNCH_VARS
                .iter()
                .find_map(|k| env(k).map(|v| format!("{k}={v}")))
        });
    match launch {
        Some(l) => parts.push(l),
        None if num_pes <= 1 => parts.push(format!("solo={}", nonce())),
        None => {
            if let Some(agree) = agree {
                parts.push(format!("agreed={}", agree(&nonce())));
            }
        }
    }
    parts
}

/// FNV-1a over the parts, each followed by a 0 byte.
fn hash_parts(parts: &[String]) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in p.bytes().chain(std::iter::once(0)) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a hash: on a 32-bit target the low half is as good a token"
    )]
    let token = h as usize;
    token
}

/// This process's pid and the time, as a nonce no other live process on the node has.
fn fresh_nonce() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}.{nanos:x}", std::process::id())
}

/// The token from the process environment, the PMI job id and, when it is needed, PE 0's nonce through `agree`.
pub(crate) fn shm_job_token(
    pmi_job_id: &str,
    num_pes: usize,
    agree: Option<&dyn Fn(&str) -> String>,
) -> usize {
    let parts = token_parts(
        &|k| std::env::var(k).ok(),
        pmi_job_id,
        num_pes,
        &fresh_nonce,
        agree,
    );
    let token = hash_parts(&parts);
    tracing::debug!(target: "shmem", "shm job token {token} from {parts:?}");
    token
}

/// The token for a job with a PMI session: PE 0's nonce is agreed through the PMI key-value store when the launcher
/// gave no job id (every PE takes the same branch: the PMI job id and the launcher's environment are the same on all of
/// them).
#[cfg(feature = "pmi")]
pub(crate) fn shm_job_token_pmi<P: pmi::pmi::Pmi + ?Sized>(pmi: &P) -> usize {
    const KEY: &str = "lamellar_shm_job_token";
    let agree = |nonce: &str| -> String {
        if pmi.rank() == 0 {
            pmi.put(KEY, nonce.as_bytes())
                .expect("PMI put of the shared-memory job token failed");
        }
        pmi.exchange()
            .expect("PMI exchange of the shared-memory job token failed");
        let v = pmi
            .get(KEY, &0)
            .expect("PMI get of the shared-memory job token failed");
        String::from_utf8_lossy(&v).into_owned()
    };
    shm_job_token(&pmi.job_id_str(), pmi.ranks().len(), Some(&agree))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    fn token(vars: &[(&str, &str)], pmi: &str, num_pes: usize) -> usize {
        hash_parts(&token_parts(
            &env_of(vars),
            pmi,
            num_pes,
            &fresh_nonce,
            None,
        ))
    }

    /// The PEs of one job on a node see the same launcher environment and PMI job id, so they agree.
    #[test]
    fn same_job_same_token() {
        let pe0 = [
            ("SLURM_JOB_ID", "77"),
            ("SLURM_STEP_ID", "3"),
            ("PMIX_RANK", "0"),
        ];
        let pe1 = [
            ("SLURM_JOB_ID", "77"),
            ("SLURM_STEP_ID", "3"),
            ("PMIX_RANK", "1"),
        ];
        assert_eq!(
            token(&pe0, "prterun-n1-123@1", 4),
            token(&pe1, "prterun-n1-123@1", 4)
        );
        // stable across calls and builds (FNV-1a, no random hasher state)
        assert_eq!(token(&pe0, "x", 4), token(&pe0, "x", 4));
    }

    /// Two launches in one Slurm allocation (same SLURM_JOB_ID) get different tokens, through the PMI job id, the
    /// oshrun job id, the PMIx namespace or the srun step.
    #[test]
    fn concurrent_launches_in_one_allocation_differ() {
        let alloc = [("SLURM_JOB_ID", "77")];
        assert_ne!(
            token(&alloc, "prterun-a@1", 2),
            token(&alloc, "prterun-b@1", 2)
        );
        let osh = |id| [("SLURM_JOB_ID", "77"), ("LAMELLAR_JOB_ID", id)];
        assert_ne!(token(&osh("1001"), "", 2), token(&osh("1002"), "", 2));
        let ns = |id| [("SLURM_JOB_ID", "77"), ("PMIX_NAMESPACE", id)];
        assert_ne!(token(&ns("prte-1@1"), "", 2), token(&ns("prte-2@1"), "", 2));
        let step = |s| [("SLURM_JOB_ID", "77"), ("SLURM_STEP_ID", s)];
        assert_ne!(token(&step("4"), "", 2), token(&step("5"), "", 2));
        // the same launch id in two allocations differs too
        assert_ne!(
            token(&[("SLURM_JOB_ID", "77")], "1", 2),
            token(&[("SLURM_JOB_ID", "78")], "1", 2)
        );
    }

    /// The PMI job id comes first; LAMELLAR_JOB_ID next; empty values count as unset.
    #[test]
    fn launch_id_precedence() {
        let parts = |vars: &[(&str, &str)], pmi: &str| {
            token_parts(&env_of(vars), pmi, 2, &fresh_nonce, None)
        };
        let all = [
            ("LAMELLAR_JOB_ID", "9"),
            ("PMIX_NAMESPACE", "ns"),
            ("PMI_JOBID", "5.1"),
        ];
        assert_eq!(parts(&all, "job-7"), vec!["pmi=job-7"]);
        assert_eq!(parts(&all, " "), vec!["LAMELLAR_JOB_ID=9"]);
        assert_eq!(parts(&all[1..], ""), vec!["PMIX_NAMESPACE=ns"]);
        assert_eq!(
            parts(&[("LAMELLAR_JOB_ID", ""), ("PMI_JOBID", "5.1")], ""),
            vec!["PMI_JOBID=5.1"]
        );
        assert_eq!(
            parts(&[("SLURM_JOBID", "8"), ("PBS_JOBID", "1.pbs")], "j"),
            vec!["slurm=8.", "pmi=j"]
        );
        assert_eq!(
            parts(&[("PBS_JOBID", "1.pbs")], "j"),
            vec!["PBS_JOBID=1.pbs", "pmi=j"]
        );
    }

    /// Without a launch id: 1 PE uses a fresh nonce (two such runs differ), a PMI job uses the agreed nonce (every PE
    /// gets PE 0's), a hand-started multi-PE job keeps the allocation part alone.
    #[test]
    fn fallbacks_without_a_launch_id() {
        let none: [(&str, &str); 0] = [];
        let a = hash_parts(&token_parts(&env_of(&none), "", 1, &|| "1.a".into(), None));
        let b = hash_parts(&token_parts(&env_of(&none), "", 1, &|| "2.b".into(), None));
        assert_ne!(a, b);
        assert_ne!(
            token(&none, "", 1),
            token(&none, "", 1),
            "fresh nonces differ"
        );

        // PE 0 and PE 1 make different nonces but both use PE 0's
        let pe0_nonce = "100.ff".to_string();
        let agree = |_mine: &str| pe0_nonce.clone();
        let t0 = hash_parts(&token_parts(
            &env_of(&none),
            "",
            4,
            &|| "100.ff".into(),
            Some(&agree),
        ));
        let t1 = hash_parts(&token_parts(
            &env_of(&none),
            "",
            4,
            &|| "101.ee".into(),
            Some(&agree),
        ));
        assert_eq!(t0, t1);
        let other = |_mine: &str| "200.aa".to_string();
        let t2 = hash_parts(&token_parts(
            &env_of(&none),
            "",
            4,
            &|| "x".into(),
            Some(&other),
        ));
        assert_ne!(t0, t2);

        let hand = [("SLURM_JOB_ID", "77"), ("SLURM_STEP_ID", "1")];
        assert_eq!(
            token_parts(&env_of(&hand), "", 4, &fresh_nonce, None),
            vec!["slurm=77.1"]
        );
    }

    /// The names built from the token still start with `lamellar_`, so the start-up sweep still sees them.
    #[test]
    fn names_keep_the_sweep_prefix() {
        let t = token(&[("SLURM_JOB_ID", "77")], "prterun-a@1", 2);
        for name in [
            format!("lamellar_{t}_ctl"),
            format!("lamellar_{t}_ext3_1"),
            format!("lamellar_{t}_4096_alloc.memfd"),
        ] {
            assert!(name.starts_with("lamellar_") && name.len() < 255, "{name}");
        }
    }
}
