//! Harness for `tests/barrier/barrier_turn_wait_test.rs` (CORE-11 / H-16). Builds and runs the example with two
//! PEs and a 1 s deadlock-warning timeout; the example asserts on each PE and exits non-zero on failure.
//!
//! The runtime prints its barrier-timeout warning on stdout, not stderr, so the usual `stderr("")` assertion
//! holds while the warning is expected to appear.

use assert_cmd::Command;
use serial_test::serial;

mod common;

#[test]
#[serial]
fn barrier_turn_wait_keeps_waiting_past_the_timeout() {
    common::ensure_example_built("barrier_turn_wait_test");
    let profile = common::profile();
    let result = Command::new(format!(
        "./target/{profile}/examples/barrier_turn_wait_test"
    ))
    .env("LAMELLAR_DEADLOCK_WARNING_TIMEOUT", "1")
    .arg("--")
    .arg("--pes")
    .arg("2")
    .arg("--threads-per-pe")
    .arg("4")
    .arg("--timeout")
    .arg("90")
    .assert();
    println!("Result:  {result:?}");
    result.stderr("").success();
}
