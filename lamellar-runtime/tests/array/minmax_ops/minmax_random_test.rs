//! Multi-PE correctness test for `min`, `fetch_min`, `max`, `fetch_max` (batch forms).
//!
//! Every PE applies `reps` batches of seeded pseudo random (index, value) pairs to a shared array.
//! After a barrier every PE regenerates the streams of *all* PEs locally, computes the expected
//! min (max) per element sequentially, and compares it with every element of the distributed array.
//! For the fetch variants every returned old value is checked to never be beyond the final value.
//! Float types use negative values and NaNs (a NaN argument must never replace anything) and then
//! pin the NaN semantics: a stored NaN is never replaced.
use lamellar::array::prelude::*;

const SEED: u64 = 0x5DEECE66D_u64;
const REPS: usize = 20;
const BATCH: usize = 256;

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

trait FromRand {
    fn from_rand(r: u64) -> Self;
    fn nan() -> Self;
}

macro_rules! impl_from_rand_int {
    ($($t:ty),*) => {
        $(
            impl FromRand for $t {
                fn from_rand(r: u64) -> Self {
                    // range [-1000, 1000]; negative values wrap for unsigned types, which is fine (deterministic)
                    (((r >> 8) % 2001) as i64 - 1000) as $t
                }
                fn nan() -> Self { 0 as $t }
            }
        )*
    };
}
macro_rules! impl_from_rand_float {
    ($($t:ty),*) => {
        $(
            impl FromRand for $t {
                fn from_rand(r: u64) -> Self {
                    if r & 0xF == 0 {
                        <$t>::NAN // roughly 1/16 of the values are NaN
                    } else {
                        (((r >> 8) % 2001) as i64 - 1000) as $t / 8.0
                    }
                }
                fn nan() -> Self { <$t>::NAN }
            }
        )*
    };
}
impl_from_rand_int!(
    u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize
);
impl_from_rand_float!(f32, f64);

macro_rules! initialize_array {
    (AtomicArray,$array:ident,$init_val:ident) => {
        $array
            .dist_iter()
            .for_each(move |x| x.store($init_val))
            .block();
        $array.barrier();
    };
    (LocalLockArray,$array:ident,$init_val:ident) => {
        $array
            .dist_iter_mut()
            .for_each(move |x| *x = $init_val)
            .block();
        $array.barrier();
    };
    (GlobalLockArray,$array:ident,$init_val:ident) => {
        $array
            .dist_iter_mut()
            .for_each(move |x| *x = $init_val)
            .block();
        $array.barrier();
    };
}

macro_rules! onesided_iter {
    (GlobalLockArray,$array:ident) => {
        $array.read_lock().block().onesided_iter()
    };
    ($arraytype:ident,$array:ident) => {
        $array.onesided_iter()
    };
}

/// `is_min`: min semantics (`val < stored` replaces), otherwise max semantics (`val > stored` replaces)
macro_rules! run_op {
    ($array_ty:ident, $t:ty, $world:ident, $array:ident, $streams:ident, $is_min:expr, $fetch:expr, $success:ident) => {{
        let num_pes = $world.num_pes();
        let my_pe = $world.my_pe();
        let array_len = $array.len();
        let init_val: $t = if $is_min { <$t>::MAX } else { <$t>::MIN };
        initialize_array!($array_ty, $array, init_val);
        $array.wait_all();
        $array.barrier();

        let mut fetched: Vec<(usize, $t)> = vec![];
        for rep in 0..REPS {
            let (idxs, vals) = &$streams[my_pe][rep];
            if $fetch {
                let olds = if $is_min {
                    $world.block_on($array.batch_fetch_min(idxs.clone(), vals.clone()))
                } else {
                    $world.block_on($array.batch_fetch_max(idxs.clone(), vals.clone()))
                };
                for (i, old) in olds.into_iter().enumerate() {
                    fetched.push((idxs[i], old));
                }
            } else if $is_min {
                $world.block_on($array.batch_min(idxs.clone(), vals.clone()));
            } else {
                $world.block_on($array.batch_max(idxs.clone(), vals.clone()));
            }
        }
        $array.wait_all();
        $array.barrier();

        // sequentially compute the expected result from every PE's stream
        let mut expected = vec![init_val; array_len];
        for pe in 0..num_pes {
            for rep in 0..REPS {
                let (idxs, vals) = &$streams[pe][rep];
                for (idx, val) in idxs.iter().zip(vals.iter()) {
                    let better = if $is_min {
                        *val < expected[*idx]
                    } else {
                        *val > expected[*idx]
                    };
                    if better {
                        expected[*idx] = *val;
                    }
                }
            }
        }

        #[allow(unused_unsafe)]
        for (i, elem) in unsafe { onesided_iter!($array_ty, $array).into_iter().enumerate() } {
            if elem != expected[i] {
                eprintln!(
                    "[{}] mismatch at {}: got {:?} expected {:?} (min: {}, fetch: {})",
                    my_pe, i, elem, expected[i], $is_min, $fetch
                );
                $success = false;
                break;
            }
        }
        if $fetch {
            for (idx, old) in fetched {
                let bad = if $is_min {
                    old < expected[idx]
                } else {
                    old > expected[idx]
                };
                if bad {
                    eprintln!(
                        "[{}] fetched old value {:?} at {} is beyond final value {:?} (min: {})",
                        my_pe, old, idx, expected[idx], $is_min
                    );
                    $success = false;
                    break;
                }
            }
        }
        $array.barrier();
    }};
}

macro_rules! minmax_random_test {
    ($array_ty:ident, $t:ty, $len:expr, $dist:ident, $is_float:expr) => {{
        let world = lamellar::LamellarWorldBuilder::new().build();
        let num_pes = world.num_pes();
        let my_pe = world.my_pe();
        let array_len = $len;
        #[allow(unused_mut)]
        let mut success = true;
        let array: $array_ty<$t> = $array_ty::<$t>::new(world.team(), array_len, $dist).block();

        // regenerate every PE's stream locally (this is what makes the expected result checkable on every PE)
        let streams: Vec<Vec<(Vec<usize>, Vec<$t>)>> = (0..num_pes)
            .map(|pe| {
                let mut state = SEED ^ ((pe as u64 + 1).wrapping_mul(0xD1B5_4A32_D192_ED03));
                (0..REPS)
                    .map(|_| {
                        let mut idxs = Vec::with_capacity(BATCH);
                        let mut vals = Vec::with_capacity(BATCH);
                        for _ in 0..BATCH {
                            idxs.push((splitmix64(&mut state) % array_len as u64) as usize);
                            vals.push(<$t as FromRand>::from_rand(splitmix64(&mut state)));
                        }
                        (idxs, vals)
                    })
                    .collect()
            })
            .collect();

        run_op!($array_ty, $t, world, array, streams, true, false, success);
        run_op!($array_ty, $t, world, array, streams, true, true, success);
        run_op!($array_ty, $t, world, array, streams, false, false, success);
        run_op!($array_ty, $t, world, array, streams, false, true, success);

        if $is_float {
            // pin the NaN semantics: a stored NaN is never replaced, a NaN argument never replaces anything
            let nan = <$t as FromRand>::nan();
            if my_pe == 0 && array_len >= 3 {
                world.block_on(array.store(0, nan));
                world.block_on(array.store(1, 2.0 as $t));
                world.block_on(array.store(2, -10.0 as $t));
            }
            array.wait_all();
            array.barrier();
            if my_pe == 0 && array_len >= 3 {
                world.block_on(MinMaxOps::min(&array, 0, -5.0 as $t));
                world.block_on(MinMaxOps::max(&array, 0, 5.0 as $t));
                let old = world.block_on(array.fetch_min(0, 1.0 as $t));
                if old == old {
                    eprintln!("fetch_min on stored NaN returned a non-NaN old value {:?}", old);
                    success = false;
                }
                let old = world.block_on(array.fetch_max(0, 1.0 as $t));
                if old == old {
                    eprintln!("fetch_max on stored NaN returned a non-NaN old value {:?}", old);
                    success = false;
                }
                let v = world.block_on(array.load(0));
                if v == v {
                    eprintln!("stored NaN was replaced by {:?}", v);
                    success = false;
                }
                // NaN argument never replaces
                world.block_on(MinMaxOps::min(&array, 1, nan));
                world.block_on(MinMaxOps::max(&array, 1, nan));
                let v = world.block_on(array.load(1));
                if v != 2.0 as $t {
                    eprintln!("NaN argument replaced a stored value: {:?}", v);
                    success = false;
                }
                // negative values
                world.block_on(MinMaxOps::min(&array, 1, -3.5 as $t));
                let v = world.block_on(array.load(1));
                if v != -3.5 as $t {
                    eprintln!("min with negative value failed: {:?}", v);
                    success = false;
                }
                world.block_on(MinMaxOps::max(&array, 2, -3.5 as $t));
                let old = world.block_on(array.fetch_max(2, -20.0 as $t));
                let v = world.block_on(array.load(2));
                if old != -3.5 as $t || v != -3.5 as $t {
                    eprintln!("max with negative values failed: old {:?} now {:?}", old, v);
                    success = false;
                }
            }
            array.wait_all();
            array.barrier();
        }

        if !success {
            eprintln!("failed");
        }
    }};
}

macro_rules! dispatch_elem {
    ($array_ty:ident, $elem:expr, $len:expr, $dist:ident) => {
        match $elem {
            "u8" => minmax_random_test!($array_ty, u8, $len, $dist, false),
            "u16" => minmax_random_test!($array_ty, u16, $len, $dist, false),
            "u32" => minmax_random_test!($array_ty, u32, $len, $dist, false),
            "u64" => minmax_random_test!($array_ty, u64, $len, $dist, false),
            "u128" => minmax_random_test!($array_ty, u128, $len, $dist, false),
            "usize" => minmax_random_test!($array_ty, usize, $len, $dist, false),
            "i8" => minmax_random_test!($array_ty, i8, $len, $dist, false),
            "i16" => minmax_random_test!($array_ty, i16, $len, $dist, false),
            "i32" => minmax_random_test!($array_ty, i32, $len, $dist, false),
            "i64" => minmax_random_test!($array_ty, i64, $len, $dist, false),
            "i128" => minmax_random_test!($array_ty, i128, $len, $dist, false),
            "isize" => minmax_random_test!($array_ty, isize, $len, $dist, false),
            "f32" => minmax_random_test!($array_ty, f32, $len, $dist, true),
            "f64" => minmax_random_test!($array_ty, f64, $len, $dist, true),
            _ => eprintln!("unsupported element type"),
        }
    };
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let array = args[1].clone();
    let dist = args[2].clone();
    let elem = args[3].clone();
    let len = args[4].parse::<usize>().unwrap();

    let dist_type = match dist.as_str() {
        "Block" => lamellar::array::Distribution::Block,
        "Cyclic" => lamellar::array::Distribution::Cyclic,
        _ => panic!("unsupported dist type"),
    };

    match array.as_str() {
        "AtomicArray" => dispatch_elem!(AtomicArray, elem.as_str(), len, dist_type),
        "LocalLockArray" => dispatch_elem!(LocalLockArray, elem.as_str(), len, dist_type),
        "GlobalLockArray" => dispatch_elem!(GlobalLockArray, elem.as_str(), len, dist_type),
        _ => eprintln!("unsupported array type"),
    }
}
