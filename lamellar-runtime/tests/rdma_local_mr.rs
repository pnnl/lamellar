//! LF-LLGB1: RDMA transfers whose local buffer lies in a different registered memory region than the remote one
//! (array get_buffer / put_buffer from a Vec or a shared region, memregion to memregion) return the right data.
//! The bug was in the libfabric backend; on one node this runs the `rdma_local_mr_test` example as a launched
//! 2-PE job on the shmem and shmem-dist-emu backends, which guards the same data paths. The libfabric case itself
//! needs a fabric and runs on the cluster (`rdma_local_mr_test` with LAMELLAR_BACKEND=libfabric).

use assert_cmd::Command;
use serial_test::serial;
use std::time::Duration;

mod common;

fn run(backend: &str) {
    common::ensure_example_built("rdma_local_mr_test");
    let output = Command::new(common::example_path("rdma_local_mr_test"))
        .env("LAMELLAR_BACKEND", backend)
        .arg("all")
        .arg("all")
        .arg("--")
        .arg("--pes")
        .arg("2")
        .arg("--threads-per-pe")
        .arg("2")
        .arg("--timeout")
        .arg("300")
        .timeout(Duration::from_secs(360))
        .output()
        .expect("launch rdma_local_mr_test");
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
        "{backend}: exit status; first failures:\n{}\n",
        fails.join("\n")
    );
    assert!(
        out.contains("RESULT fails=0"),
        "{backend}: no RESULT fails=0 line\n{out}"
    );
}

#[test]
#[serial]
fn rdma_local_mr_shmem_2_pes() {
    run("shmem");
}

#[test]
#[serial]
fn rdma_local_mr_shmem_dist_emu_2_pes() {
    run("shmem-dist-emu");
}
