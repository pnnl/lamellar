//! Software `Load` on a PE that holds no elements of the array.
//!
//! Each array is `len = 1`, `Distribution::Block`, so only PE 0 has a local element and every other PE's local part is
//! empty. PE 0 stores a value; every PE then reads index 0 with `load`, `blocking_load`, `batch_load` (one index and
//! several) and the blocking form of the batch load (`batch_load(..).block()`; there is no separate
//! `blocking_batch_load`), and checks the value.
//!
//! For built-in scalar element types the Load operand is now zeroed bytes; before, it was a copy of the calling PE's
//! local element 0 (on an empty PE, the unused slot of its allocation, which always has at least one). This checks the
//! new path from the PEs where the old one read a slot that holds no element.
//!
//! Usage: `empty_local_load_test [AtomicArray|LocalLockArray|GlobalLockArray|NetworkAtomicArray|Custom|all] --
//! <launcher args>` (default `all`). Needs at least 2 PEs. Each PE prints one `PASS`/`FAIL` line per case; the process
//! exits non-zero if any check failed on that PE, and a watchdog turns a hang into a `FAIL` after 120 s.
//!
//! `NetworkAtomicArray<usize>` takes its AM load fallback only where the backend has no NIC atomic load (shmem, local);
//! on UCX the load is a NIC atomic and this case checks that path instead.
//!
//! `Custom` is an `AtomicArray` of a `#[derive(ArrayOps)]` type. Until 0.10 its Load still sends the calling PE's local
//! element 0 (here: the unused, zero-filled slot) as the operand, because the derive's generated AMs decode the operand
//! as a `T`; it is expected to pass (all-zero is a valid `Custom`) and is included as the user-type control.
use lamellar::array::prelude::*;
use std::time::Duration;

const VAL: usize = 0x5a5a_1234;

#[lamellar::AmData(Default, Debug, ArrayOps(Arithmetic), PartialEq, PartialOrd)]
struct Custom {
    int: usize,
    float: f32,
}

impl std::ops::AddAssign for Custom {
    fn add_assign(&mut self, other: Self) {
        self.int = self.int.wrapping_add(other.int);
        self.float += other.float;
    }
}
impl std::ops::SubAssign for Custom {
    fn sub_assign(&mut self, other: Self) {
        self.int = self.int.wrapping_sub(other.int);
        self.float -= other.float;
    }
}
impl std::ops::MulAssign for Custom {
    fn mul_assign(&mut self, other: Self) {
        self.int = self.int.wrapping_mul(other.int);
        self.float *= other.float;
    }
}
impl std::ops::DivAssign for Custom {
    fn div_assign(&mut self, other: Self) {
        self.int /= other.int;
        self.float /= other.float;
    }
}
impl std::ops::RemAssign for Custom {
    fn rem_assign(&mut self, other: Self) {
        self.int %= other.int;
        self.float %= other.float;
    }
}

const CUSTOM_VAL: Custom = Custom {
    int: VAL,
    float: 2.5,
};

macro_rules! run_case {
    ($world:ident, $array_ty:ident) => {
        run_case!($world, $array_ty, usize, VAL)
    };
    ($world:ident, $array_ty:ident, $t:ty, $val:expr) => {{
        let expect: $t = $val;
        let world = &$world;
        let my_pe = world.my_pe();
        let array = $array_ty::<$t>::new(world, 1, Distribution::Block).block();
        if my_pe == 0 {
            array.blocking_store(0, expect);
        }
        array.wait_all();
        array.barrier();

        let mut errors: Vec<String> = Vec::new();
        let empty = array.num_elems_local() == 0;
        if my_pe != 0 && !empty {
            errors.push(format!(
                "PE {my_pe} unexpectedly holds {} local elements",
                array.num_elems_local()
            ));
        }
        // every PE loads (PE 0 is the non-empty control)
        let got = array.load(0).block();
        if got != expect {
            errors.push(format!("load(0) = {got:?}"));
        }
        let got = array.blocking_load(0);
        if got != expect {
            errors.push(format!("blocking_load(0) = {got:?}"));
        }
        let got = array.batch_load(0usize).block();
        if got != vec![expect] {
            errors.push(format!("batch_load(0) = {got:?}"));
        }
        let got = array.batch_load(vec![0usize; 3]).block();
        if got != vec![expect; 3] {
            errors.push(format!("batch_load([0, 0, 0]) = {got:?}"));
        }
        let got = world.block_on(array.batch_load(vec![0usize, 0]));
        if got != vec![expect; 2] {
            errors.push(format!("batch_load([0, 0]).await = {got:?}"));
        }
        array.wait_all();
        array.barrier();
        let name = concat!(stringify!($array_ty), "<", stringify!($t), ">");
        if errors.is_empty() {
            println!(
                "PE {my_pe}: empty_local_load_test {name} (local elems {}): PASS",
                array.num_elems_local()
            );
            true
        } else {
            println!(
                "PE {my_pe}: empty_local_load_test {name} (local elems {}): FAIL: {}",
                array.num_elems_local(),
                errors.join("; ")
            );
            false
        }
    }};
}

#[lamellar::main]
fn main() {
    let which = std::env::args().nth(1).unwrap_or_else(|| "all".to_string());
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(120));
        println!("empty_local_load_test: FAIL: timed out after 120 s");
        std::process::exit(2);
    });
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    if world.num_pes() < 2 {
        println!(
            "PE {my_pe}: empty_local_load_test: FAIL: needs at least 2 PEs (got {})",
            world.num_pes()
        );
        drop(world);
        std::process::exit(1);
    }
    let mut ok = true;
    let all = which == "all";
    if all || which == "AtomicArray" {
        ok &= run_case!(world, AtomicArray);
    }
    if all || which == "LocalLockArray" {
        ok &= run_case!(world, LocalLockArray);
    }
    if all || which == "GlobalLockArray" {
        ok &= run_case!(world, GlobalLockArray);
    }
    if all || which == "NetworkAtomicArray" {
        ok &= run_case!(world, NetworkAtomicArray);
    }
    if all || which == "Custom" {
        ok &= run_case!(world, AtomicArray, Custom, CUSTOM_VAL);
    }
    if !all
        && ![
            "AtomicArray",
            "LocalLockArray",
            "GlobalLockArray",
            "NetworkAtomicArray",
            "Custom",
        ]
        .contains(&which.as_str())
    {
        println!("PE {my_pe}: empty_local_load_test: FAIL: unknown array type {which}");
        ok = false;
    }
    world.barrier();
    drop(world);
    if !ok {
        std::process::exit(1);
    }
}
