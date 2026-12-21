//! Harness for `tests/darc/globalrw_conversion_lock_test.rs` (GRWD-DROP1). Builds and runs the example on 1, 2 and 4
//! PEs at 1, 2 and 4 threads per PE (1 since the GRWD-T1 fix). Before the fix a lock AM sent right after
//! `into_globalrw` could reach the lock-owner PE before that PE had put its `DistRwLock` in place, and read the old
//! item as the lock.

use assert_cmd::Command;
use serial_test::serial;

mod common;

fn run(pes: usize, threads: usize) {
    common::ensure_example_built("globalrw_conversion_lock_test");
    let result = Command::new(common::example_path("globalrw_conversion_lock_test"))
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
            stdout.contains(&format!("PE {pe}: globalrw_conversion_lock ok")),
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
fn globalrw_lock_right_after_conversion_1pe() {
    for threads in [1, 2, 4] {
        run(1, threads);
    }
}

#[test]
#[serial]
fn globalrw_lock_right_after_conversion_2pe() {
    for threads in [1, 2, 4] {
        run(2, threads);
    }
}

#[test]
#[serial]
fn globalrw_lock_right_after_conversion_4pe() {
    for threads in [1, 2, 4] {
        run(4, threads);
    }
}
