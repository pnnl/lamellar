/// Per-op latency of element-wise `add` on AtomicArray, LocalLockArray and GlobalLockArray.
///
/// For each array type and each count `n`, every PE (or only PE 0 with `solo`) runs:
///   - `block`: `n` x `add(i, 1).block()` one at a time (one op outstanding: the uncontended cost)
///   - `spawn`: `n` x `add(i, 1).spawn()` then `wait_all` (n ops outstanding per PE)
///   - `batch`: one `batch_add(&indices[..n], 1).block()`
///
/// Indices are random over the whole array (so with several PEs most are remote). After each phase the
/// array sum is checked against the number of adds issued. A phase is skipped once a smaller `n` for the
/// same type and mode took longer than the budget (`LOCK_LAT_BUDGET_S`, default 20 s).
///
///   lock_array_op_latency [types=atomic,local,global] [counts=10,100,1000] [modes=block,spawn,batch] [all|solo]
use lamellar::array::prelude::*;
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::time::Instant;

fn arg_list(args: &[String], i: usize, default: &str) -> Vec<String> {
    args.get(i)
        .map(|s| s.as_str())
        .unwrap_or(default)
        .split(',')
        .map(|s| s.to_string())
        .collect()
}

macro_rules! run_type {
    ($world:ident, $flag:ident, $arr:expr, $name:expr, |$a:ident| $sum:expr, $counts:ident, $modes:ident, $idx:ident, $solo:ident, $budget:ident) => {{
        let array = $arr;

        let my_pe = $world.my_pe();
        let num_pes = $world.num_pes();
        let issuers = if $solo { 1 } else { num_pes };
        let mut expected = 0usize;
        for mode in $modes.iter() {
            let mut skip = false;
            $world.barrier();
            if my_pe == 0 {
                $flag.store(0, 0).block();
            }
            $world.barrier();
            for &n in $counts.iter() {
                // the skip decision is PE 0's, broadcast through an array element so all PEs agree
                $world.barrier();
                skip = skip || $flag.load(0).block() == 1;
                if skip {
                    if my_pe == 0 {
                        println!("RES type={} mode={} n={} SKIPPED (budget)", $name, mode, n);
                    }
                    continue;
                }
                let active = !$solo || my_pe == 0;
                let t = Instant::now();
                if active {
                    let idx = &$idx[..n];
                    match mode.as_str() {
                        "block" => {
                            for &i in idx {
                                array.add(i, 1).block();
                            }
                        }
                        "spawn" => {
                            for &i in idx {
                                let _ = array.add(i, 1).spawn();
                            }
                            array.wait_all();
                        }
                        "batch" => {
                            array.batch_add(idx, 1).block();
                        }
                        m => panic!("unknown mode {m}"),
                    }
                }
                let local_s = t.elapsed().as_secs_f64();
                $world.barrier();
                let all_s = t.elapsed().as_secs_f64();
                expected += n * issuers;
                if my_pe == 0 {
                    let $a = &array;
                    let sum: usize = $sum.unwrap_or(0);
                    let ok = sum == expected;
                    println!(
                        "RES type={} mode={} n={} pe0_s={:.4} all_s={:.4} us_per_op_pe0={:.2} sum_ok={}",
                        $name,
                        mode,
                        n,
                        local_s,
                        all_s,
                        local_s * 1e6 / n as f64,
                        ok
                    );
                    if !ok {
                        println!("CHECK FAIL type={} sum={} expected={}", $name, sum, expected);
                    }
                }
                if my_pe == 0 && all_s > $budget {
                    $flag.store(0, 1).block();
                }
                $world.barrier();
            }
        }
    }};
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let types = arg_list(&args, 1, "atomic,local,global");
    let counts: Vec<usize> = arg_list(&args, 2, "10,100,1000")
        .iter()
        .map(|s| s.parse().expect("count"))
        .collect();
    let modes = arg_list(&args, 3, "block,spawn,batch");
    let solo = args.get(4).map(|s| s == "solo").unwrap_or(false);
    let budget: f64 = std::env::var("LOCK_LAT_BUDGET_S")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20.0);

    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let len = 1000 * num_pes;
    let max_n = *counts.iter().max().unwrap_or(&1);
    let mut rng = StdRng::seed_from_u64(7 + my_pe as u64);
    let idx: Vec<usize> = (0..max_n).map(|_| rng.random_range(0..len)).collect();
    let flag = AtomicArray::<usize>::new(&world, num_pes, Distribution::Block).block();
    if my_pe == 0 {
        println!(
            "# lock_array_op_latency pes={num_pes} threads={} len={len} solo={solo} budget={budget}",
            world.num_threads_per_pe()
        );
    }
    for ty in types.iter() {
        match ty.as_str() {
            "atomic" => run_type!(
                world,
                flag,
                AtomicArray::<usize>::new(&world, len, Distribution::Block).block(),
                "AtomicArray",
                |a| a.sum().block(),
                counts,
                modes,
                idx,
                solo,
                budget
            ),
            "local" => run_type!(
                world,
                flag,
                LocalLockArray::<usize>::new(&world, len, Distribution::Block).block(),
                "LocalLockArray",
                |a| a.read_lock().block().sum().block(),
                counts,
                modes,
                idx,
                solo,
                budget
            ),
            "global" => run_type!(
                world,
                flag,
                GlobalLockArray::<usize>::new(&world, len, Distribution::Block).block(),
                "GlobalLockArray",
                |a| a.read_lock().block().sum().block(),
                counts,
                modes,
                idx,
                solo,
                budget
            ),
            t => panic!("unknown type {t}"),
        }
    }
    world.barrier();
    if my_pe == 0 {
        println!("DONE");
    }
}
