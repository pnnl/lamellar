//! ARR-SKCH1: one-sided iterator adapters and their combinations (`skip(n).chunks(k)`, `step_by(s).chunks(k)`,
//! `chunks(k).step_by(s)`, `zip`, ...) match the std adapters on a `Vec`. Runs the `one_sided_adapters_test` example as
//! a launched job on the shmem and shmem-dist-emu backends (one node).

use assert_cmd::Command;
use serial_test::serial;
use std::time::Duration;

mod common;

fn run(backend: &str, pes: usize) {
    common::ensure_example_built("one_sided_adapters_test");
    let output = Command::new(format!(
        "./target/{}/examples/one_sided_adapters_test",
        common::profile()
    ))
    .env("LAMELLAR_BACKEND", backend)
    .arg("--")
    .arg("--pes")
    .arg(pes.to_string())
    .arg("--threads-per-pe")
    .arg("2")
    .arg("--timeout")
    .arg("600")
    .timeout(Duration::from_secs(660))
    .output()
    .expect("launch one_sided_adapters_test");
    let out = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let fails: Vec<&str> = out
        .lines()
        .filter(|l| l.contains("FAIL"))
        .take(40)
        .collect();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{backend}, {pes} PEs: exit status; first failures:\n{}\n",
        fails.join("\n")
    );
    assert_eq!(
        out.matches("ONE_SIDED_ADAPTERS PASSED").count(),
        pes,
        "{backend}, {pes} PEs: every PE passed\n{out}"
    );
}

#[test]
#[serial]
fn one_sided_adapters_shmem_1_pe() {
    run("shmem", 1);
}
#[test]
#[serial]
fn one_sided_adapters_shmem_2_pes() {
    run("shmem", 2);
}
#[test]
#[serial]
fn one_sided_adapters_shmem_4_pes() {
    run("shmem", 4);
}
#[test]
#[serial]
fn one_sided_adapters_shmem_dist_emu_1_pe() {
    run("shmem-dist-emu", 1);
}
#[test]
#[serial]
fn one_sided_adapters_shmem_dist_emu_2_pes() {
    run("shmem-dist-emu", 2);
}
#[test]
#[serial]
fn one_sided_adapters_shmem_dist_emu_4_pes() {
    run("shmem-dist-emu", 4);
}
