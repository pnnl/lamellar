//! Harness for `tests/darc/weak_darc_generation_test.rs` (H-1 / CORE-1). Runs the prebuilt example at 1 and 4
//! threads per PE on one PE and at 1 and 2 threads on two PEs. Before the fix the first check failed: a `WeakDarc`
//! from before `into_localrw` upgraded to the replaced item.

use assert_cmd::Command;
use serial_test::serial;

fn run(pes: usize, threads: usize) {
    let profile = std::env::var("LAMELLAR_TEST_PROFILE").unwrap_or_else(|_| "release".to_string());
    let result = Command::new(format!(
        "./target/{profile}/examples/weak_darc_generation_test"
    ))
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
            stdout.contains(&format!("PE {pe}: weak_darc_generation ok")),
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
fn weak_darc_does_not_upgrade_across_conversions_1pe() {
    for threads in [1, 4] {
        run(1, threads);
    }
}

#[test]
#[serial]
fn weak_darc_does_not_upgrade_across_conversions_2pe() {
    for threads in [1, 2] {
        run(2, threads);
    }
}
