//! H-17: a panic caught on the main thread or on a program's own thread leaves the runtime usable, and an uncaught
//! panic still ends the whole job promptly with status 101, with LAMELLAR_PANIC_ABORT on (default) or off.
//! Runs the `panic_recovery_test` example as a launched job on the shmem backend (one node).

use assert_cmd::Command;
use serial_test::serial;
use std::time::{Duration, Instant};

mod common;

fn run(mode: &str, target: usize, pes: usize, abort: &str) -> (Option<i32>, String, Duration) {
    common::ensure_example_built("panic_recovery_test");
    let start = Instant::now();
    let output = Command::new(format!(
        "./target/{}/examples/panic_recovery_test",
        common::profile()
    ))
    .env("LAMELLAR_BACKEND", "shmem")
    .env("LAMELLAR_PANIC_ABORT", abort)
    .arg(mode)
    .arg(target.to_string())
    .arg("--")
    .arg("--pes")
    .arg(pes.to_string())
    .arg("--threads-per-pe")
    .arg("2")
    .arg("--timeout")
    .arg("60")
    .timeout(Duration::from_secs(90))
    .output()
    .expect("launch panic_recovery_test");
    let out = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    println!("{out}");
    (output.status.code(), out, start.elapsed())
}

fn caught(pes: usize) {
    let (rc, out, _) = run("caught", 0, pes, "1");
    assert_eq!(rc, Some(0), "caught panics, {pes} PEs: exit status");
    assert_eq!(
        out.matches("PANIC_RECOVERY ok").count(),
        pes,
        "every PE used the runtime after its caught panics"
    );
}

fn uncaught_main(abort: &str) {
    let (rc, out, took) = run("uncaught_main", 0, 2, abort);
    assert_eq!(
        rc,
        Some(101),
        "uncaught main-thread panic, LAMELLAR_PANIC_ABORT={abort}: exit status"
    );
    assert!(
        !out.contains("peer passed the barrier"),
        "the other PE must not pass the barrier"
    );
    assert!(
        took < Duration::from_secs(30),
        "the job must end promptly, took {took:?}"
    );
}

#[test]
#[serial]
fn caught_panics_leave_the_runtime_usable_1_pe() {
    caught(1);
}

#[test]
#[serial]
fn caught_panics_leave_the_runtime_usable_2_pes() {
    caught(2);
}

#[test]
#[serial]
fn uncaught_main_panic_ends_the_job() {
    uncaught_main("1");
}

#[test]
#[serial]
fn uncaught_main_panic_ends_the_job_without_panic_abort() {
    uncaught_main("0");
}

#[test]
#[serial]
fn joined_user_thread_panic_leaves_the_runtime_usable() {
    // the panicking thread owns a world clone; joining it catches the panic, so the job carries on (as in 0.9.0)
    let (rc, out, _) = run("uncaught_user", 0, 2, "1");
    assert_eq!(rc, Some(0), "joined user-thread panic: exit status");
    assert!(
        out.contains("PANIC_RECOVERY user thread joined pe=0 err=true"),
        "{out}"
    );
    assert_eq!(out.matches("PANIC_RECOVERY ok").count(), 2, "{out}");
}

#[test]
#[serial]
fn runtime_thread_panic_ends_the_job() {
    let (rc, out, took) = run("am_panic", 0, 2, "1");
    assert!(
        out.contains("AM panic on thread") && !out.contains("AM panic on thread main"),
        "the AM must panic on a runtime thread:\n{out}"
    );
    assert_eq!(rc, Some(101), "AM panic on a worker thread: exit status");
    assert!(
        took < Duration::from_secs(30),
        "the job must end promptly, took {took:?}"
    );
}
