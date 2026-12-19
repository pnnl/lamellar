//! Harness for `tests/darc/darc_drop_stall_test.rs` (DARC-REVIEW1 C4). Runs the example on two PEs with a 2 s deadlock
//! timeout while PE 1 holds its Darc for 5 s: PE 0 must warn (naming PE 1) a bounded number of times, never restart
//! the drop, and both PEs must finish.

use assert_cmd::Command;

mod common;

#[test]
fn darc_drop_stall_warns_and_completes() {
    common::ensure_example_built("darc_drop_stall_test");
    let result = Command::new(common::example_path("darc_drop_stall_test"))
        .env("LAMELLAR_DEADLOCK_WARNING_TIMEOUT", "2")
        .env("DDS_HOLD_MS", "5000")
        .arg("--")
        .arg("--pes")
        .arg("2")
        .arg("--threads-per-pe")
        .arg("2")
        .arg("--timeout")
        .arg("60")
        .assert();
    println!("Result:  {result:?}");
    let result = result.success();
    let stdout = String::from_utf8_lossy(&result.get_output().stdout).into_owned();
    for pe in 0..2 {
        assert!(
            stdout.contains(&format!("PE {pe}: darc_drop_stall ok")),
            "PE {pe} did not finish:\n{stdout}"
        );
    }
    let warnings = stdout.matches("on PE 0 has waited").count();
    assert!(
        (1..=4).contains(&warnings),
        "expected 1 to 4 stall warnings from PE 0 over a 5 s hold with a 2 s timeout, got {warnings}:\n{stdout}"
    );
    assert!(
        stdout.contains("PEs not there yet (team ranks): [1]"),
        "the warning does not name PE 1:\n{stdout}"
    );
    assert!(
        !stdout.contains("RestartDrop"),
        "the drop restarted:\n{stdout}"
    );
    let stderr = String::from_utf8_lossy(&result.get_output().stderr).into_owned();
    assert!(!stderr.contains("panicked"), "a PE panicked:\n{stderr}");
}
