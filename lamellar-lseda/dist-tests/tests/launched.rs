//! Runs the harness under the built-in launcher on one node (shmem backend) with 1 to 4 PEs and 1 and 3 threads
//! per PE: every subcommand must pass, and the layout digests must agree across thread counts (and, for one round
//! per epoch, across PE counts). The 16-PE runs on a network backend are driven by the Slurm scripts of the study.
//! The `SLURM_*` and `PMI*_` variables are cleared, so the test runs the same on a login node and inside `srun`.

use std::collections::BTreeMap;
use std::process::Command;

fn run(pes: usize, threads: usize) -> Vec<(String, String)> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lseda-dist"));
    for (k, _) in std::env::vars_os() {
        if let Some(k) = k.to_str()
            && ["SLURM_", "PMI_", "PMIX_"].iter().any(|p| k.starts_with(p))
        {
            cmd.env_remove(k);
        }
    }
    let out = cmd
        .args([
            "all",
            "--",
            "--pes",
            &pes.to_string(),
            "--lamellae",
            "shmem",
            "--threads-per-pe",
            "2",
        ])
        .env("LSEDA_THREADS", threads.to_string())
        .env("LAMELLAR_DEADLOCK_WARNING_TIMEOUT", "60")
        .output()
        .expect("launch");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let passes = stdout.lines().filter(|l| l.starts_with("PASS ")).count();
    assert!(
        out.status.success() && passes == 4 && !stdout.contains("FAIL "),
        "{pes} PEs, {threads} threads: status {:?}, {passes} passes\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
        .lines()
        .filter_map(|l| l.strip_prefix("DIGEST "))
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            (w.len() == 4).then(|| (w[2].to_string(), w[3].to_string()))
        })
        .collect()
}

#[test]
fn shmem_1_to_4_pes() {
    let mut r1: BTreeMap<String, String> = BTreeMap::new();
    for pes in 1..=4 {
        let a = run(pes, 1);
        let b = run(pes, 3);
        assert_eq!(a, b, "{pes} PEs: digests differ between 1 and 3 threads");
        for (name, d) in a {
            if name == "layout-e2-r1" {
                let prev = r1.entry(name).or_insert(d.clone());
                assert_eq!(*prev, d, "{pes} PEs: one-round layout differs from 1 PE");
            }
        }
    }
}
