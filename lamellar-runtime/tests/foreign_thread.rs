//! SCHED-ST1: tasks and AMs submitted from a program's own `std::thread`, which then blocks on them (`block_on_all`,
//! `.block()`, `wait_all`, a task group's `wait_all`) while the main thread waits in `join`, complete on every executor;
//! the single thread executor used to hang at 2 and 4 PEs.
//! SCHED-WARN1: `block_on` and the other blocking calls from such a thread print no "from within an async context"
//! warning, while `block_on` inside a task still does (and panics with the `runtime-warnings-panic` feature).
//! Runs the `foreign_thread_test` example as a launched job on the shmem and shmem-dist-emu backends (one node).

use assert_cmd::Command;
use serial_test::serial;
use std::time::Duration;

mod common;

const ASYNC_WARNING: &str = "from within an async context";
const BLOCK_ON_WARNING: &str = "You are calling block_on from within an async context";

/// The executors to run. `foreign` leaves out the deprecated lamellar2 and lamellar3 executors: both panic on work
/// submitted from a thread they did not create (`Thread ID Should be registered`, and an unwrap in lamellar3's
/// `submit_io_task`), known limitations of executors that are removed in 0.10.
fn executors(foreign: bool) -> Vec<&'static str> {
    let mut v = vec!["lamellar", "single_thread", "smol"];
    if !foreign {
        v.extend(["lamellar2", "lamellar3"]);
    }
    // tokio refuses `block_on` inside a task (it panics itself), so only `foreign` runs there
    if foreign && cfg!(feature = "tokio-executor") {
        v.push("tokio");
    }
    v
}

/// How many `block_on`s inside a task one PE of `nested` makes (see the example).
fn nested_warnings(executor: &str) -> usize {
    match executor {
        "lamellar2" | "single_thread" => 1,
        _ => 2,
    }
}

fn run(mode: &str, backend: &str, executor: &str, pes: usize) -> (Option<i32>, String) {
    common::ensure_example_built("foreign_thread_test");
    let output = Command::new(common::example_path("foreign_thread_test"))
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
    for executor in executors(true) {
        let (rc, out) = run("foreign", backend, executor, pes);
        let what = format!("foreign, {backend}, {executor}, {pes} PEs");
        assert_eq!(rc, Some(0), "{what}: exit status\n{out}");
        assert_eq!(
            out.matches("FOREIGN_THREAD ok").count(),
            pes,
            "{what}: every PE finished\n{out}"
        );
        assert_eq!(
            out.matches(ASYNC_WARNING).count(),
            0,
            "{what}: no async-context warning from a user thread\n{out}"
        );
    }
}

fn nested(backend: &str, pes: usize) {
    for executor in executors(false) {
        let (rc, out) = run("nested", backend, executor, pes);
        let what = format!("nested, {backend}, {executor}, {pes} PEs");
        if cfg!(feature = "disable-runtime-warnings") {
            assert_eq!(rc, Some(0), "{what}: exit status\n{out}");
            assert_eq!(out.matches(ASYNC_WARNING).count(), 0, "{what}\n{out}");
        } else if cfg!(feature = "runtime-warnings-panic") {
            assert_ne!(rc, Some(0), "{what}: the warning must panic\n{out}");
            // the PE that panicked first got past the plain block_ons (no false positive there)
            assert!(out.contains("PLAIN_BLOCK_ON main ok"), "{what}\n{out}");
            if executor != "lamellar2" {
                assert!(out.contains("PLAIN_BLOCK_ON user ok"), "{what}\n{out}");
            }
            assert!(
                out.contains(BLOCK_ON_WARNING) && out.contains("`runtime-warnings-panic` feature"),
                "{what}: the panic is the block_on warning\n{out}"
            );
        } else {
            assert_eq!(rc, Some(0), "{what}: exit status\n{out}");
            assert_eq!(
                out.matches("NESTED_BLOCK_ON ok").count(),
                pes,
                "{what}: every PE finished\n{out}"
            );
            // the block_ons inside tasks warn; the blocking calls on the main and the user thread print nothing
            let expect = pes * nested_warnings(executor);
            assert_eq!(
                out.matches(BLOCK_ON_WARNING).count(),
                expect,
                "{what}: one warning per block_on inside a task\n{out}"
            );
            assert_eq!(out.matches(ASYNC_WARNING).count(), expect, "{what}\n{out}");
        }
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

#[test]
#[serial]
fn block_on_in_task_warns_shmem_1_pe() {
    nested("shmem", 1);
}
#[test]
#[serial]
fn block_on_in_task_warns_shmem_2_pes() {
    nested("shmem", 2);
}
#[test]
#[serial]
fn block_on_in_task_warns_shmem_4_pes() {
    nested("shmem", 4);
}
#[test]
#[serial]
fn block_on_in_task_warns_shmem_dist_emu_1_pe() {
    nested("shmem-dist-emu", 1);
}
#[test]
#[serial]
fn block_on_in_task_warns_shmem_dist_emu_2_pes() {
    nested("shmem-dist-emu", 2);
}
#[test]
#[serial]
fn block_on_in_task_warns_shmem_dist_emu_4_pes() {
    nested("shmem-dist-emu", 4);
}
