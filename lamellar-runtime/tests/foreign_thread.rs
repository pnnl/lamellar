//! SCHED-ST1: tasks and AMs submitted from a program's own `std::thread`, which then blocks on them (`block_on_all`,
//! `.block()`, `wait_all`, a task group's `wait_all`) while the main thread waits in `join`, complete on every executor;
//! the single thread executor used to hang at 2 and 4 PEs.
//! Runs the `foreign_thread_test` example as a launched job on the shmem and shmem-dist-emu backends (one node).

use assert_cmd::Command;
use serial_test::serial;
use std::time::Duration;

mod common;

/// The executors to run. This leaves out the deprecated lamellar2 and lamellar3 executors: both panic on work
/// submitted from a thread they did not create (`Thread ID Should be registered`, and an unwrap in lamellar3's
/// `submit_io_task`), known limitations of executors that are removed in 0.10.
fn executors() -> Vec<&'static str> {
    let mut v = vec!["lamellar", "single_thread", "smol"];
    if cfg!(feature = "tokio-executor") {
        v.push("tokio");
    }
    v
}

fn run(mode: &str, backend: &str, executor: &str, pes: usize) -> (Option<i32>, String) {
    common::ensure_example_built("foreign_thread_test");
    let output = Command::new(format!(
        "./target/{}/examples/foreign_thread_test",
        common::profile()
    ))
    .env("LAMELLAR_BACKEND", backend)
    .env("LAMELLAR_EXECUTOR", executor)
    .env("LAMELLAR_PANIC_ABORT", "1")
    .env_remove("LAMELLAR_BLOCKING_CALL_WARNING")
    .arg(mode)
    .arg("--")
    .arg("--pes")
    .arg(pes.to_string())
    .arg("--threads-per-pe")
    .arg("2")
    .arg("--timeout")
    .arg("60")
    .timeout(Duration::from_secs(90))
    .output()
    .expect("launch foreign_thread_test");
    let out = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.code(), out)
}

fn foreign(backend: &str, pes: usize) {
    for executor in executors() {
        let (rc, out) = run("foreign", backend, executor, pes);
        let what = format!("foreign, {backend}, {executor}, {pes} PEs");
        assert_eq!(rc, Some(0), "{what}: exit status\n{out}");
        assert_eq!(
            out.matches("FOREIGN_THREAD ok").count(),
            pes,
            "{what}: every PE finished\n{out}"
        );
    }
}

#[test]
#[serial]
fn foreign_thread_shmem_1_pe() {
    foreign("shmem", 1);
}
#[test]
#[serial]
fn foreign_thread_shmem_2_pes() {
    foreign("shmem", 2);
}
#[test]
#[serial]
fn foreign_thread_shmem_4_pes() {
    foreign("shmem", 4);
}
#[test]
#[serial]
fn foreign_thread_shmem_dist_emu_1_pe() {
    foreign("shmem-dist-emu", 1);
}
#[test]
#[serial]
fn foreign_thread_shmem_dist_emu_2_pes() {
    foreign("shmem-dist-emu", 2);
}
#[test]
#[serial]
fn foreign_thread_shmem_dist_emu_4_pes() {
    foreign("shmem-dist-emu", 4);
}
