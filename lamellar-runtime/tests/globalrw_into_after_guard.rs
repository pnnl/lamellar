//! Harness for `tests/darc/globalrw_into_after_guard_test.rs` (GRWD-T1). Builds and runs the example on 1, 2 and 4
//! PEs at 1, 2 and 4 threads per PE. Before the fix, at one thread per PE, `into_darc` right after a guard's drop
//! hung: the conversion's wait loop yielded inside `block_on`, which then never ran the unlock AM it waited for.

use assert_cmd::Command;
use serial_test::serial;

mod common;

fn run(pes: usize, threads: usize) {
    common::ensure_example_built("globalrw_into_after_guard_test");
    let result = Command::new(common::example_path("globalrw_into_after_guard_test"))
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
            stdout.contains(&format!("PE {pe}: globalrw_into_after_guard ok")),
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
fn globalrw_into_after_guard_1pe() {
    for threads in [1, 2, 4] {
        run(1, threads);
    }
}

#[test]
#[serial]
fn globalrw_into_after_guard_2pe() {
    for threads in [1, 2, 4] {
        run(2, threads);
    }
}

#[test]
#[serial]
fn globalrw_into_after_guard_4pe() {
    for threads in [1, 2, 4] {
        run(4, threads);
    }
}
