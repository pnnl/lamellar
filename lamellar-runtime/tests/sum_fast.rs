//! `sum_fast` / `prod_fast` against `sum` / `prod` on every array type that has them.
//!
//! The fast calls add or multiply each PE's slice with eight independent accumulators, so a floating point result may
//! differ from the left-to-right one in the last bits; an integer result must be identical. A world can only be built once
//! per process, so everything runs in one test on the `Local` backend (one PE: the local kernel plus the one-element merge).

use lamellar::array::prelude::*;
use lamellar::{Backend, LamellarWorldBuilder};

/// Lengths that are not multiples of the 8 lanes, so the remainder loop runs too.
const SUM_LEN: usize = 1003;
const PROD_LEN: usize = 37;

/// `(sum, sum_fast, prod, prod_fast)` of one array type.
type Row<T> = (&'static str, [Option<T>; 4]);

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-12 * a.abs().max(b.abs())
}

/// Builds an `UnsafeArray<$ty>` of `$len` elements with `$fill(index)`, then runs the four reductions on it as every array type.
macro_rules! reductions {
    ($world:expr, $ty:ty, $len:expr, $fill:expr, $network:expr) => {{
        let make = || {
            let array = UnsafeArray::<$ty>::new(&$world, $len, Distribution::Block).block();
            unsafe {
                for (i, x) in array.local_as_mut_slice().iter_mut().enumerate() {
                    *x = $fill(i);
                }
            }
            $world.barrier();
            array
        };
        let mut rows: Vec<Row<$ty>> = Vec::new();
        {
            let a = make();
            rows.push(("UnsafeArray", unsafe {
                [
                    a.sum().block(),
                    a.sum_fast().block(),
                    a.prod().block(),
                    a.prod_fast().block(),
                ]
            }));
        }
        {
            let a = make().into_read_only().block();
            rows.push((
                "ReadOnlyArray",
                [
                    a.sum().block(),
                    a.sum_fast().block(),
                    a.prod().block(),
                    a.prod_fast().block(),
                ],
            ));
        }
        {
            let a = make().into_atomic().block();
            rows.push((
                "AtomicArray",
                [
                    a.sum().block(),
                    a.sum_fast().block(),
                    a.prod().block(),
                    a.prod_fast().block(),
                ],
            ));
        }
        // NetworkAtomicArray only takes integer element types
        if $network {
            let a = make().into_network_atomic().block();
            rows.push((
                "NetworkAtomicArray",
                [
                    a.sum().block(),
                    a.sum_fast().block(),
                    a.prod().block(),
                    a.prod_fast().block(),
                ],
            ));
        }
        {
            let a = make().into_local_lock().block();
            rows.push((
                "LocalLockArray",
                [
                    a.read_lock().block().sum().block(),
                    a.read_lock().block().sum_fast().block(),
                    a.read_lock().block().prod().block(),
                    a.read_lock().block().prod_fast().block(),
                ],
            ));
        }
        {
            let a = make().into_global_lock().block();
            rows.push((
                "GlobalLockArray",
                [
                    a.read_lock().block().sum().block(),
                    a.read_lock().block().sum_fast().block(),
                    a.read_lock().block().prod().block(),
                    a.read_lock().block().prod_fast().block(),
                ],
            ));
        }
        rows
    }};
}

#[test]
fn fast_reductions_match_the_left_to_right_ones() {
    let world = LamellarWorldBuilder::new()
        .with_lamellae(Backend::Local)
        .build();

    // integers: the fast result must be identical, and equal to the plain iterator result.
    // `reductions!` also computes `prod` over this fill, so keep it mostly ones: 16 elements of 2-4 give a product of at
    // most 4^16, which does not overflow `usize` (an overflow panics in a debug build).
    let int_sum_fill = |i: usize| if i % 64 == 0 { 2 + i % 3 } else { 1 };
    let int_sum_expected: usize = (0..SUM_LEN).map(int_sum_fill).sum();
    for (name, [sum, sum_fast, _, _]) in reductions!(world, usize, SUM_LEN, int_sum_fill, true) {
        assert_eq!(sum, Some(int_sum_expected), "{name}: sum");
        assert_eq!(sum_fast, Some(int_sum_expected), "{name}: sum_fast");
    }
    // products of small values so that nothing overflows: 2^(number of even indices)
    let int_prod_expected: usize = (0..PROD_LEN).map(|i| i % 2 + 1).product();
    for (name, [_, _, prod, prod_fast]) in
        reductions!(world, usize, PROD_LEN, |i: usize| i % 2 + 1, true)
    {
        assert_eq!(prod, Some(int_prod_expected), "{name}: prod");
        assert_eq!(prod_fast, Some(int_prod_expected), "{name}: prod_fast");
    }

    // floating point: the same up to rounding
    let float_fill = |i: usize| 1.0 + (i % 7) as f64 * 1e-3;
    let float_sum_expected: f64 = (0..SUM_LEN).map(float_fill).sum();
    for (name, [sum, sum_fast, _, _]) in reductions!(world, f64, SUM_LEN, float_fill, false) {
        let (sum, sum_fast) = (sum.expect(name), sum_fast.expect(name));
        assert!(
            close(sum, float_sum_expected),
            "{name}: sum {sum} vs {float_sum_expected}"
        );
        assert!(
            close(sum_fast, sum),
            "{name}: sum_fast {sum_fast} vs sum {sum}"
        );
    }
    let float_prod_fill = |i: usize| 1.0 + (i % 7) as f64 * 1e-4;
    let float_prod_expected: f64 = (0..SUM_LEN).map(float_prod_fill).product();
    for (name, [_, _, prod, prod_fast]) in reductions!(world, f64, SUM_LEN, float_prod_fill, false)
    {
        let (prod, prod_fast) = (prod.expect(name), prod_fast.expect(name));
        assert!(
            close(prod, float_prod_expected),
            "{name}: prod {prod} vs {float_prod_expected}"
        );
        assert!(
            close(prod_fast, prod),
            "{name}: prod_fast {prod_fast} vs prod {prod}"
        );
    }
}
