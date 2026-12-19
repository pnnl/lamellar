//! Harness for `tests/darc/darc_upgrade_drop_test.rs` (DARC-UPG2). Builds and runs the example at 1 and 4 threads per
//! PE on two PEs and at 2 threads on three PEs. Before the fix a Darc upgraded after this PE's drop had started was
//! unseen by the drop consensus: sent on, it reached a PE that had freed the Darc (a panic), or the drop hung.

use assert_cmd::Command;
use serial_test::serial;

mod common;

fn run(pes: usize, threads: usize) {
    common::ensure_example_built("darc_upgrade_drop_test");
    let result = Command::new(common::example_path("darc_upgrade_drop_test"))
        .env("LAMELLAR_DEADLOCK_WARNING_TIMEOUT", "20")
        .arg("--")
        .arg("--pes")
        .arg(pes.to_string())
        .arg("--threads-per-pe")
        .arg(threads.to_string())
        .arg("--timeout")
        .arg("120")
        .assert();
    println!("Result:  {result:?}");
    let result = result.success();
    // stdout, not stderr: with no network backend compiled in, lamellar_main notes on stderr that it picked shmem
    let stdout = String::from_utf8_lossy(&result.get_output().stdout).into_owned();
    for pe in 0..pes {
        assert!(
            stdout.contains(&format!("PE {pe}: darc_upgrade_drop ok")),
            "PE {pe} did not finish ({pes} PEs, {threads} threads):\n{stdout}"
        );
    }
    let stderr = String::from_utf8_lossy(&result.get_output().stderr).into_owned();
    assert!(
        !stderr.contains("panicked"),
        "a PE panicked ({pes} PEs, {threads} threads):\n{stderr}"
    );
}

#[test]
#[serial]
fn upgrade_after_drop_started_2pe() {
    for threads in [1, 4] {
        run(2, threads);
    }
}

#[test]
#[serial]
fn upgrade_after_drop_started_3pe() {
    run(3, 2);
}
