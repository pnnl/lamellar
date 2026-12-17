// Shared body of the array reduction checks (ARRAY-SUM1), `include!`d by the multi-PE example
// `tests/array/reduce/array_reduce_test.rs` and by the one-PE integration test `tests/array_reduce.rs`.
//
// Every builtin reduction (sum, prod, max, min, and for integers and, or, xor) runs on every array type
// (UnsafeArray, ReadOnlyArray, AtomicArray, LocalLockArray, GlobalLockArray, and for integers NetworkAtomicArray), with
// native atomic element types (usize, i32) and generic ones (f64, u128), both distributions, lengths that leave some PEs
// with no local elements or with uneven parts, sub-arrays that start and end inside a PE's part (or miss it), and on the
// world and on a sub-team. Each PE computes the expected value from the fill formula and compares it with the result
// exactly: every value is a small integer, so no sum or product is rounded and the answer does not depend on the order.

use lamellar::array::prelude::*;

/// Element `g` of the arrays the sums, maxima, minima and bitwise reductions run on.
fn fill_sum(g: usize) -> u64 {
    (g % 13 + 1) as u64
}

/// Element `g` of the arrays the products run on: mostly 1, a few 2s, so a product never overflows.
fn fill_prod(g: usize) -> u64 {
    if g % 97 == 3 { 2 } else { 1 }
}

/// Lengths for an array on `num_pes` PEs: one element (every PE but one has an empty part), one element fewer than the
/// PEs (a Block PE with nothing), as many as the PEs, and two uneven ones.
fn lengths(num_pes: usize) -> Vec<usize> {
    let mut v = vec![1, num_pes.saturating_sub(1), num_pes, 7, 1003];
    v.retain(|&l| l > 0);
    v.sort_unstable();
    v.dedup();
    v
}

/// Non-empty strict sub-ranges of `0..len` (the whole array is checked separately).
fn sub_ranges(len: usize) -> Vec<std::ops::Range<usize>> {
    let mut v = vec![1..len, 0..len.saturating_sub(1), len / 3..len / 3 + 1, len / 2..len];
    if len >= 3 {
        v.push(1..len - 1);
    }
    v.retain(|r| r.start < r.end && r.end <= len && *r != (0..len));
    v.dedup();
    v
}

macro_rules! convert {
    (UnsafeArray, $a:expr) => {
        $a
    };
    (ReadOnlyArray, $a:expr) => {
        $a.into_read_only().block()
    };
    (AtomicArray, $a:expr) => {
        $a.into_atomic().block()
    };
    (LocalLockArray, $a:expr) => {
        $a.into_local_lock().block()
    };
    (GlobalLockArray, $a:expr) => {
        $a.into_global_lock().block()
    };
    (NetworkAtomicArray, $a:expr) => {
        $a.into_network_atomic().block()
    };
}

/// An UnsafeArray of `$len` `$ty` on `$team` whose element `g` is `$fill(g)`.
macro_rules! make {
    ($team:expr, $len:expr, $dist:expr, $ty:ty, $fill:expr) => {{
        let a = UnsafeArray::<$ty>::new($team.clone(), $len, $dist).block();
        // SAFETY: each element is written once, by the PE that owns it, and nothing else touches the array until the barrier.
        unsafe {
            a.dist_iter_mut()
                .enumerate()
                .for_each(move |(g, e)| *e = $fill(g) as $ty)
                .block();
        }
        a.barrier();
        a
    }};
}

macro_rules! check {
    ($out:ident, $label:expr, $op:literal, $got:expr, $want:expr) => {{
        let got = $got;
        let want = $want;
        if got != want {
            $out.push(format!("MISMATCH {} {}: got {:?}, want {:?}", $label, $op, got, want));
        }
    }};
}

/// One reduction `$op` on `$v`: the lock arrays reduce through a read guard, the others directly.
macro_rules! red {
    (LocalLockArray, $v:expr, $op:ident) => {
        $v.read_lock().block().$op().block()
    };
    (GlobalLockArray, $v:expr, $op:ident) => {
        $v.read_lock().block().$op().block()
    };
    // SAFETY (UnsafeArray): nothing writes the array while the reductions run.
    ($arr:ident, $v:expr, $op:ident) => {
        unsafe { $v.$op().block() }
    };
}

/// Runs the reductions of one class (`arith`: sum, max, min; `bits`: and, or, xor; `prod`) on `$v`, a `$arr` view of
/// global range `$r`.
macro_rules! reductions_on {
    (arith, $arr:ident, $v:expr, $r:expr, $ty:ty, $label:expr, $out:ident) => {{
        let want = |op: fn($ty, $ty) -> $ty| $r.clone().map(|g| fill_sum(g) as $ty).reduce(op);
        check!($out, $label, "sum", red!($arr, $v, sum), want(|a, b| a + b));
        check!($out, $label, "max", red!($arr, $v, max), want(|a, b| if a > b { a } else { b }));
        check!($out, $label, "min", red!($arr, $v, min), want(|a, b| if a < b { a } else { b }));
    }};
    (bits, $arr:ident, $v:expr, $r:expr, $ty:ty, $label:expr, $out:ident) => {{
        let want = |op: fn($ty, $ty) -> $ty| $r.clone().map(|g| fill_sum(g) as $ty).reduce(op);
        check!($out, $label, "and", red!($arr, $v, and), want(|a, b| a & b));
        check!($out, $label, "or", red!($arr, $v, or), want(|a, b| a | b));
        check!($out, $label, "xor", red!($arr, $v, xor), want(|a, b| a ^ b));
    }};
    (prod, $arr:ident, $v:expr, $r:expr, $ty:ty, $label:expr, $out:ident) => {{
        let want = $r.clone().map(|g| fill_prod(g) as $ty).reduce(|a, b| a * b);
        check!($out, $label, "prod", red!($arr, $v, prod), want);
    }};
}

/// All views (the whole array and its sub-arrays) of one array type, for one element type, length and distribution.
macro_rules! one_array_type {
    ($arr:ident, $team:expr, $tname:expr, $len:expr, $dist:expr, $ty:ty, [$($class:ident),*], $out:ident) => {{
        let label = |r: &std::ops::Range<usize>| {
            format!("{} {:?} len {} {} {} {:?}", $tname, $dist, $len, stringify!($ty), stringify!($arr), r)
        };
        let a: $arr<$ty> = convert!($arr, make!($team, $len, $dist, $ty, fill_sum));
        let whole = 0..$len;
        $( reductions_on!($class, $arr, a, whole, $ty, label(&whole), $out); )*
        for r in sub_ranges($len) {
            let v = a.sub_array(r.clone());
            $( reductions_on!($class, $arr, v, r, $ty, label(&r), $out); )*
        }
        drop(a);
        let p: $arr<$ty> = convert!($arr, make!($team, $len, $dist, $ty, fill_prod));
        reductions_on!(prod, $arr, p, whole, $ty, label(&whole), $out);
        for r in sub_ranges($len) {
            let v = p.sub_array(r.clone());
            reductions_on!(prod, $arr, v, r, $ty, label(&r), $out);
        }
        $team.barrier();
    }};
}

/// Runs every case on `team` (named `tname` in the messages); returns one line per mismatch and the number of cases run.
fn reduce_cases(team: &std::sync::Arc<LamellarTeam>, tname: &str) -> (Vec<String>, usize) {
    let mut out: Vec<String> = Vec::new();
    let mut cases = 0;
    for dist in [Distribution::Block, Distribution::Cyclic] {
        for len in lengths(team.num_pes()) {
            macro_rules! ints {
                ($ty:ty) => {{
                    one_array_type!(UnsafeArray, team, tname, len, dist, $ty, [arith, bits], out);
                    one_array_type!(ReadOnlyArray, team, tname, len, dist, $ty, [arith, bits], out);
                    one_array_type!(AtomicArray, team, tname, len, dist, $ty, [arith, bits], out);
                    one_array_type!(LocalLockArray, team, tname, len, dist, $ty, [arith, bits], out);
                    one_array_type!(GlobalLockArray, team, tname, len, dist, $ty, [arith, bits], out);
                    one_array_type!(NetworkAtomicArray, team, tname, len, dist, $ty, [arith, bits], out);
                    cases += 6;
                }};
            }
            macro_rules! others {
                ($ty:ty, [$($class:ident),*]) => {{
                    one_array_type!(UnsafeArray, team, tname, len, dist, $ty, [$($class),*], out);
                    one_array_type!(ReadOnlyArray, team, tname, len, dist, $ty, [$($class),*], out);
                    one_array_type!(AtomicArray, team, tname, len, dist, $ty, [$($class),*], out);
                    one_array_type!(LocalLockArray, team, tname, len, dist, $ty, [$($class),*], out);
                    one_array_type!(GlobalLockArray, team, tname, len, dist, $ty, [$($class),*], out);
                    cases += 5;
                }};
            }
            ints!(usize); // native atomics
            ints!(i32);
            others!(f64, [arith]); // generic atomics
            others!(u128, [arith, bits]);
        }
    }
    (out, cases)
}
