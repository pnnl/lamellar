//! Harness for `tests/darc/darc_drop_inflight_test.rs` (DARC-REVIEW1 C1). Builds and runs the example at 1 and 4
//! threads per PE on three PEs and at 2 threads on four PEs. Before the fix the drop consensus let the PEs free the
//! Darc while an AM on PE 0 still held it, and the AM's forwarded copies then hit the freed allocation (a panic or a
//! hang).

use assert_cmd::Command;
use serial_test::serial;

mod common;

fn run(pes: usize, threads: usize) {
    common::ensure_example_built("darc_drop_inflight_test");
    let result = Command::new(common::example_path("darc_drop_inflight_test"))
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
            stdout.contains(&format!("PE {pe}: darc_drop_inflight ok")),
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
fn darc_held_by_am_survives_drop_3pe() {
    for threads in [1, 4] {
        run(3, threads);
    }
}

#[test]
#[serial]
fn darc_held_by_am_survives_drop_4pe() {
    run(4, 2);
}
