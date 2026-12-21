//! Harness for `tests/darc/darc_am_return_test.rs` (DARC-REVIEW1 C3). Builds and runs the example at 1 and 4
//! threads per PE on two PEs and at 2 threads on three PEs. Before the fix a Darc returned from a remote AM to a
//! held handle was counted twice on the receiving PE, so its drop never finished (a hang, or the drop-count check
//! failed).

use assert_cmd::Command;
use serial_test::serial;

mod common;

fn run(pes: usize, threads: usize) {
    common::ensure_example_built("darc_am_return_test");
    let result = Command::new(common::example_path("darc_am_return_test"))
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
            stdout.contains(&format!("PE {pe}: darc_am_return ok")),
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
fn darc_returned_from_am_is_counted_once_2pe() {
    for threads in [1, 4] {
        run(2, threads);
    }
}

#[test]
#[serial]
fn darc_returned_from_am_is_counted_once_3pe() {
    run(3, 2);
}
