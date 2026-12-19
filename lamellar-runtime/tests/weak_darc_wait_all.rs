//! Harness for `tests/darc/weak_darc_wait_all_test.rs` (DARC-WAIT1). Builds and runs the example at 1, 2 and 4 threads
//! per PE on one PE and at 1 and 2 threads on two PEs; before the fix every run hung in its first `wait_all` (and the
//! 60 s launcher timeout failed it).

use assert_cmd::Command;
use serial_test::serial;

mod common;

fn run(pes: usize, threads: usize) {
    common::ensure_example_built("weak_darc_wait_all_test");
    let profile = common::profile();
    let result = Command::new(format!(
        "./target/{profile}/examples/weak_darc_wait_all_test"
    ))
    .env("LAMELLAR_DEADLOCK_WARNING_TIMEOUT", "20")
    .arg("--")
    .arg("--pes")
    .arg(pes.to_string())
    .arg("--threads-per-pe")
    .arg(threads.to_string())
    .arg("--timeout")
    .arg("60")
    .assert();
    println!("Result:  {result:?}");
    let result = result.success();
    // stdout, not stderr: with no network backend compiled in, lamellar_main notes on stderr that it picked shmem
    let stdout = String::from_utf8_lossy(&result.get_output().stdout).into_owned();
    for pe in 0..pes {
        assert!(
            stdout.contains(&format!("PE {pe}: weak_darc_wait_all ok")),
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
fn weak_darc_held_across_wait_all_1pe() {
    for threads in [1, 2, 4] {
        run(1, threads);
    }
}

#[test]
#[serial]
fn weak_darc_held_across_wait_all_2pe() {
    for threads in [1, 2] {
        run(2, threads);
    }
}
