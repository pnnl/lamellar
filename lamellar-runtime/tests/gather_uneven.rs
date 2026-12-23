//! Harness for `tests/array/collective/gather_uneven_test.rs` (LI-08). Before the fix, `gather_all(0,
//! num_elems_local())` on a `Block` array whose length is not a multiple of the number of PEs returned wrong data
//! (each PE got `num_pes` times its own length: short PEs lost elements, long PEs got padding); now it panics on every
//! PE with the H-14 mismatch message. Gathers of a length every PE agrees on must stay correct on uneven arrays.

use assert_cmd::Command;
use serial_test::serial;

mod common;

fn launch(pes: usize, args: &[&str]) -> (bool, String, String) {
    common::ensure_example_built("gather_uneven_test");
    let out = Command::new(common::example_path("gather_uneven_test"))
        .env("LAMELLAR_DEADLOCK_WARNING_TIMEOUT", "20")
        .args(args)
        .arg("--")
        .arg("--pes")
        .arg(pes.to_string())
        .arg("--threads-per-pe")
        .arg("2")
        .arg("--timeout")
        .arg("120")
        .output()
        .expect("failed to start gather_uneven_test");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn equal_lengths(pes: usize) {
    let (ok, stdout, stderr) = launch(pes, &["ok"]);
    assert!(ok, "{pes} PEs failed:\n{stdout}\n{stderr}");
    for pe in 0..pes {
        assert!(
            stdout.contains(&format!("PE {pe}: gather_uneven ok")),
            "PE {pe} did not finish ({pes} PEs):\n{stdout}\n{stderr}"
        );
    }
}

#[test]
#[serial]
fn gather_equal_lengths_on_uneven_arrays() {
    for pes in [1, 3, 5] {
        equal_lengths(pes);
    }
}

#[test]
#[serial]
fn gather_all_local_lengths_on_uneven_array_panics() {
    for kind in [
        "UnsafeArray",
        "AtomicArray",
        "GlobalLockArray",
        "NetworkAtomicArray",
    ] {
        for pes in [2, 3] {
            let (ok, stdout, stderr) = launch(pes, &["mismatch", kind]);
            assert!(
                !stdout.contains("WRONG RESULT"),
                "{kind}, {pes} PEs: wrong data returned:\n{stdout}"
            );
            assert!(
                !ok && stderr.contains("(H-14)"),
                "{kind}, {pes} PEs: expected the H-14 length mismatch panic:\n{stdout}\n{stderr}"
            );
        }
    }
}
