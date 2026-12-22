//! Runs the harness under the built-in launcher on one node (shmem backend) with 1 to 4 PEs: every subcommand must
//! pass. The 2-node runs on network backends are driven by `ci/two-node.sh`. The test clears the `SLURM_*` and
//! `PMI*_` variables of the launched harness, so it runs the same on a login node and inside `srun`.

use std::process::Command;

fn run(pes: usize) {
    let dir = std::env::temp_dir().join(format!(
        "lamellar-solvers-launched-{}-{pes}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_solvers-dist"));
    // Inside an srun step (or a Slurm allocation) the launcher would see the job's SLURM_* / PMI variables and
    // try to join that job instead of spawning local PEs: clear them, so the test also runs on a compute node.
    for (k, _) in std::env::vars_os() {
        if let Some(k) = k.to_str()
            && ["SLURM_", "PMI_", "PMIX_"].iter().any(|p| k.starts_with(p))
        {
            cmd.env_remove(k);
        }
    }
    let out = cmd
        .arg("all")
        .arg(&dir)
        .args([
            "--",
            "--pes",
            &pes.to_string(),
            "--lamellae",
            "shmem",
            "--threads-per-pe",
            "2",
        ])
        .env("LAMELLAR_DEADLOCK_WARNING_TIMEOUT", "60")
        .output()
        .expect("launch");
    let _ = std::fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let passes = stdout.lines().filter(|l| l.starts_with("PASS ")).count();
    assert!(
        out.status.success() && passes == 15 && !stdout.contains("FAIL "),
        "{pes} PEs: status {:?}, {passes} passes\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn shmem_1_to_4_pes() {
    for pes in 1..=4 {
        run(pes);
    }
}
