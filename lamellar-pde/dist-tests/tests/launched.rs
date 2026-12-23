//! Runs the harness under the built-in launcher on one node (shmem backend) with 1 to 8 PEs: every subcommand must
//! pass; and the redistributing restart across PE counts. The 2-node runs on network backends are driven by `ci/two-node.sh`. The test clears the `SLURM_*` and
//! `PMI*_` variables of the launched harness, so it runs the same on a login node and inside `srun`.

use std::process::Command;

/// The harness with `args` on `pes` shmem PEs: (exit success, stdout, stderr).
fn launch(pes: usize, args: &[&str]) -> (bool, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pde-dist"));
    for (k, _) in std::env::vars_os() {
        if let Some(k) = k.to_str()
            && ["SLURM_", "PMI_", "PMIX_"].iter().any(|p| k.starts_with(p))
        {
            cmd.env_remove(k);
        }
    }
    let out = cmd
        .args(args)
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
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn run(pes: usize) {
    let dir = std::env::temp_dir().join(format!(
        "lamellar-pde-launched-{}-{pes}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pde-dist"));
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
        out.status.success() && passes == 10 && !stdout.contains("FAIL "),
        "{pes} PEs: status {:?}, {passes} passes\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn shmem_1_to_8_pes() {
    for pes in 1..=8 {
        run(pes);
    }
}

/// The redistributing restart: killed after 2 checkpoints at P = 4, resumed at P = 2, 3, 8 (redistributed, tier 2)
/// and at P = 4 (bitwise), each also onto another decomposition at that P.
#[test]
fn restart_kill_at_4_resume_at_2_3_8() {
    let dir = std::env::temp_dir().join(format!("lamellar-pde-restart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let d = dir.to_string_lossy().into_owned();
    let (ok, out, err) = launch(4, &["restart", &d, "write"]);
    assert!(ok && out.contains("PASS restart"), "write: {out}\n{err}");
    for pes in [2, 3, 8, 4] {
        let (ok, out, err) = launch(pes, &["restart", &d, "resume"]);
        assert!(
            ok && out.contains("PASS restart") && !out.contains("FAIL "),
            "resume at {pes}: {out}\n{err}"
        );
        if pes == 4 {
            assert!(
                out.contains("resumed from P=4") && out.contains("bitwise true"),
                "{out}"
            );
        } else {
            assert!(out.contains("remapped from P=4"), "{out}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
