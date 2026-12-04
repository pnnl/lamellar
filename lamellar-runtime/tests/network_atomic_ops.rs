//! `NetworkAtomicArray` operation tests: every operation class on the integer element types, from 2 and 4 PEs, through the
//! single-element and the batched paths (see `tests/array/atomic_ops/network_atomic_ops_test.rs`).
//!
//! `NetworkAtomicArray` warns on stderr when the backend has no NIC atomics, runs its batched operations as blocking NIC
//! atomics, or emulates an operation with a compare-and-swap loop; those warnings are expected and ignored, anything else on stderr fails the test.

use assert_cmd::Command;
use serial_test::serial;

mod common;

/// The runtime warns about `NetworkAtomicArray` on backends without NIC atomics, or whose batched path is blocking NIC atomics.
fn is_known_warning(line: &str) -> bool {
    line.starts_with("[LAMELLAR WARNING]")
        && (line.contains("NetworkAtomicArray")
            || line.contains("emulated with a compare-and-swap loop on the NIC"))
}

fn run_case(op: &str, dist: &str, elem: &str, num_pes: usize, len: usize) {
    common::ensure_example_built("network_atomic_ops_test");
    let profile = common::profile();
    let result = Command::new(format!(
        "./target/{}/examples/network_atomic_ops_test",
        profile
    ))
    .arg(op)
    .arg(dist)
    .arg(elem)
    .arg(len.to_string())
    .arg("--")
    .arg("--pes")
    .arg(num_pes.to_string())
    .arg("--threads-per-pe")
    .arg("4")
    .arg("--timeout")
    .arg("90")
    .assert();
    let output = result.get_output().clone();
    println!("{:?}", output);
    assert!(
        output.status.success(),
        "{op} {dist} {elem} {num_pes} PEs {len}: exit status {:?}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let unexpected: Vec<&str> = stderr
        .lines()
        .filter(|l| !l.trim().is_empty() && !is_known_warning(l))
        .collect();
    assert!(unexpected.is_empty(), "unexpected stderr: {unexpected:#?}");
}

macro_rules! create_test {
    ($op:ident, $dist:ident, $elem:ident, $num_pes:expr, $len:expr) => {
        paste::paste! {
            #[test]
            #[serial]
            #[allow(non_snake_case)]
            fn [<NetworkAtomicArray_ $dist _ $elem _ $num_pes _ $len _ $op>]() {
                run_case(stringify!($op), stringify!($dist), stringify!($elem), $num_pes, $len);
            }
        }
    };
}

macro_rules! iter_lens {
    ($op:ident, $dist:ident, $elem:ident, $num_pes:expr, ($($len:expr),*)) => {
        $( create_test!($op, $dist, $elem, $num_pes, $len); )*
    };
}

macro_rules! iter_num_pes {
    ($op:ident, $dist:ident, $elem:ident, ($($num_pes:expr),*), $lens:tt) => {
        $( iter_lens!($op, $dist, $elem, $num_pes, $lens); )*
    };
}

macro_rules! iter_elems {
    ($op:ident, $dist:ident, ($($elem:ident),*), $pes:tt, $lens:tt) => {
        $( iter_num_pes!($op, $dist, $elem, $pes, $lens); )*
    };
}

macro_rules! iter_dists {
    ($op:ident, ($($dist:ident),*), $elems:tt, $pes:tt, $lens:tt) => {
        $( iter_elems!($op, $dist, $elems, $pes, $lens); )*
    };
}

macro_rules! create_tests {
    (($($op:ident),*), $dists:tt, $elems:tt, $pes:tt, $lens:tt) => {
        $( iter_dists!($op, $dists, $elems, $pes, $lens); )*
    };
}

create_tests!(
    (
        add,
        sub,
        mul,
        div,
        rem,
        bit_or,
        bit_and,
        bit_xor,
        fetch_add,
        swap,
        compare_exchange,
        load_store
    ),
    (Block, Cyclic),
    (u16, u32, u64, i32, usize),
    (2, 4),
    (19, 128)
);
