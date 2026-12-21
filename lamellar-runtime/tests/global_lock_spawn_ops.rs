//! Harness for `tests/array/global_lock_spawn_ops_test.rs` (GLA-SLOW1). Builds and runs the example on 1, 2 and 4
//! PEs at 1 and 4 threads per PE: 5000 spawned single-element `GlobalLockArray` adds per PE must finish within 20 s.
//! Before the FIFO waiter queue they took about 30 s on 2 PEs (O(n^2) in the ops in flight).

use assert_cmd::Command;
use serial_test::serial;

mod common;

fn run(pes: usize, threads: usize) {
    common::ensure_example_built("global_lock_spawn_ops_test");
    let result = Command::new(common::example_path("global_lock_spawn_ops_test"))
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
            stdout.contains(&format!("PE {pe}: global_lock_spawn_ops ok")),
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
fn global_lock_spawn_ops_1pe() {
    for threads in [1, 4] {
        run(1, threads);
    }
}

#[test]
#[serial]
fn global_lock_spawn_ops_2pe() {
    for threads in [1, 4] {
        run(2, threads);
    }
}

#[test]
#[serial]
fn global_lock_spawn_ops_4pe() {
    for threads in [1, 4] {
        run(4, threads);
    }
}
