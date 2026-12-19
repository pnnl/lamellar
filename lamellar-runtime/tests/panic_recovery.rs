//! H-17: a panic caught on the main thread or on a program's own thread leaves the runtime usable, and an uncaught
//! panic still ends the whole job promptly with status 101, with LAMELLAR_PANIC_ABORT on (default) or off.
//! PANIC-SHUT1: a runtime-thread panic shuts the runtime down (force_shutdown runs) and ends the job with status 101,
//! also with LAMELLAR_PANIC_ABORT off, while a panic an active message catches itself leaves the job running.
//! Runs the `panic_recovery_test` example as a launched job on the shmem backend (one node), some cases on
//! shmem-dist-emu as well.

use assert_cmd::Command;
use serial_test::serial;
use std::time::{Duration, Instant};

mod common;

fn run(mode: &str, target: usize, pes: usize, abort: &str) -> (Option<i32>, String, Duration) {
    run_on("shmem", mode, target, pes, abort)
}

fn run_on(
    backend: &str,
    mode: &str,
    target: usize,
    pes: usize,
    abort: &str,
) -> (Option<i32>, String, Duration) {
    run_threads(backend, mode, target, pes, abort, 2)
}

fn run_threads(
    backend: &str,
    mode: &str,
    target: usize,
    pes: usize,
    abort: &str,
    threads: usize,
) -> (Option<i32>, String, Duration) {
    common::ensure_example_built("panic_recovery_test");
    let start = Instant::now();
    let output = Command::new(common::example_path("panic_recovery_test"))
        .env("LAMELLAR_BACKEND", backend)
        .env("LAMELLAR_PANIC_ABORT", abort)
        .arg(mode)
        .arg(target.to_string())
        .arg("--")
        .arg("--pes")
        .arg(pes.to_string())
        .arg("--threads-per-pe")
        .arg(threads.to_string())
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

fn runtime_thread_panic(backend: &str, abort: &str) {
    let (rc, out, took) = run_on(backend, "am_panic", 0, 2, abort);
    assert!(
        out.contains("AM panic on thread") && !out.contains("AM panic on thread main"),
        "the AM must panic on a runtime thread:\n{out}"
    );
    assert_eq!(
        rc,
        Some(101),
        "AM panic on a worker thread, {backend}, LAMELLAR_PANIC_ABORT={abort}: exit status"
    );
    assert!(
        took < Duration::from_secs(30),
        "the job must end promptly, took {took:?}"
    );
    assert!(
        !out.contains("passed the barrier"),
        "no PE may pass the barrier after the panic:\n{out}"
    );
    // the panic hook (abort on) or the worker's unwinding (abort off) reached the runtime and shut it down
    assert!(
        out.contains("[PE 0] trying to shutdown Lamellar Runtime"),
        "force_shutdown must run on the panicking PE:\n{out}"
    );
    assert!(
        !out.contains("unable to shutdown Lamellar Runtime gracefully"),
        "{out}"
    );
}

#[test]
#[serial]
fn runtime_thread_panic_shuts_the_runtime_down() {
    runtime_thread_panic("shmem", "1");
}

#[test]
#[serial]
fn runtime_thread_panic_ends_the_job_without_panic_abort() {
    runtime_thread_panic("shmem", "0");
}

#[test]
#[serial]
fn runtime_thread_panic_ends_the_job_without_panic_abort_shmem_dist_emu() {
    runtime_thread_panic("shmem-dist-emu", "0");
}

#[test]
#[serial]
fn runtime_thread_panic_shuts_the_runtime_down_shmem_dist_emu() {
    runtime_thread_panic("shmem-dist-emu", "1");
}

#[test]
#[serial]
fn panic_caught_in_an_am_leaves_the_runtime_usable_without_panic_abort() {
    // with LAMELLAR_PANIC_ABORT off the hook leaves a runtime-thread panic alone, as it may be caught: one caught inside
    // the AM does not shut anything down
    let (rc, out, _) = run("am_caught", 0, 2, "0");
    assert_eq!(rc, Some(0), "panic caught inside an AM: exit status");
    assert!(
        out.contains("PANIC_RECOVERY am caught pe=1 caught=true"),
        "{out}"
    );
    assert!(!out.contains("trying to shutdown"), "{out}");
    assert_eq!(out.matches("PANIC_RECOVERY ok").count(), 2, "{out}");
}

/// BE-SCHED1: a task that the main thread runs while it waits in `block_on` panics, with the `block_on` future (which
/// borrows the main thread's stack) still pending. The unwind must not go past that future: the PE takes the world's
/// panic exit path (exit 101, the other PE is told and ends too), and the `catch_unwind` around the `block_on` never
/// returns. One thread per PE (single_thread executor), so the main thread is the one that runs the task.
fn block_on_other_panic(abort: &str) {
    let (rc, out, took) = run_threads("shmem", "block_on_other_panic", 0, 2, abort, 1);
    assert_eq!(rc, Some(101), "LAMELLAR_PANIC_ABORT={abort}: exit status");
    assert!(
        out.contains("[Lamellar] ending the process: a panic unwound out of `block_on`"),
        "the BE-SCHED1 message:\n{out}"
    );
    assert!(
        out.contains("a task panics while main waits in block_on"),
        "the original panic is reported:\n{out}"
    );
    assert!(
        !out.contains("PANIC_RECOVERY unwound past block_on"),
        "the unwind went past the live block_on future:\n{out}"
    );
    assert!(
        !out.contains("no live world to shut down"),
        "a live world exists here, so no abort:\n{out}"
    );
    assert!(
        !out.contains("peer passed the barrier pe=0"),
        "PE 0 must not pass the barrier:\n{out}"
    );
    assert!(
        took < Duration::from_secs(30),
        "the job must end promptly, took {took:?}"
    );
}

#[test]
#[serial]
fn block_on_other_panic_ends_the_job() {
    block_on_other_panic("1");
}

#[test]
#[serial]
fn block_on_other_panic_ends_the_job_without_panic_abort() {
    block_on_other_panic("0");
}
