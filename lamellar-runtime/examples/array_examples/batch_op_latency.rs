/// Batched array operation latency: PE 0 issues `batch_add`, `batch_load`, `batch_store` (one value for every index)
/// and a many-values `batch_add` (one value per index) on an `AtomicArray<usize>` and blocks on each call; the other
/// PEs serve the remote parts. The indices are random over the whole array, so with several PEs most of them are
/// remote. Reports the per-call latency (min, p50, mean) for each batch size.
///
/// Arguments (all optional): a comma-separated list of batch sizes, then the ops to run
/// (`add,load,store,add_mv`; `check_mv` checks the result of a many-values add instead of timing it).
///   batch_op_latency 10,100,1000 add,load
///
/// Settings that change how a batch is split into tasks: `LAMELLAR_THREADS`, `LAMELLAR_BATCH_OP_THREADS`.
use lamellar::array::prelude::*;
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::time::Instant;

const DEFAULT_SIZES: &[usize] = &[10, 100, 500, 999, 1000, 2000, 10_000, 100_000, 1_000_000];

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let idx = ((sorted.len() as f64 * p / 100.0) as usize).min(sorted.len() - 1);
    sorted[idx]
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let sizes: Vec<usize> = match args.get(1) {
        Some(s) => s
            .split(',')
            .map(|v| v.parse().expect("batch size"))
            .collect(),
        None => DEFAULT_SIZES.to_vec(),
    };
    let ops: Vec<String> = match args.get(2) {
        Some(s) => s.split(',').map(|v| v.to_string()).collect(),
        None => ["add", "load", "store", "add_mv"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
    };

    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let array_len = 1_000_000 * num_pes;
    let array = AtomicArray::<usize>::new(&world, array_len, Distribution::Block).block();
    let mut rng = StdRng::seed_from_u64(42);
    let max_size = *sizes.iter().max().unwrap_or(&1);
    let all_indices: Vec<usize> = (0..max_size)
        .map(|_| rng.random_range(0..array_len))
        .collect();
    let vals: Vec<usize> = vec![1; max_size];

    if my_pe == 0 {
        println!(
            "# batch_op_latency pes={num_pes} threads={} LAMELLAR_BATCH_OP_THREADS={}",
            world.num_threads_per_pe(),
            std::env::var("LAMELLAR_BATCH_OP_THREADS").unwrap_or_else(|_| "unset".into())
        );
    }
    world.barrier();
    for op in ops.iter() {
        for &n in sizes.iter() {
            world.barrier();
            if my_pe == 0 {
                let idx = &all_indices[..n];
                let v = &vals[..n];
                if op == "check_mv" {
                    // a many-values add with a `Vec` of indices and a slice of values (the two inputs go through
                    // different `OpInput` impls, which must cut them at the same places)
                    let before = array.batch_load(idx).block();
                    array.batch_add(idx.to_vec(), v).block();
                    let after = array.batch_load(idx).block();
                    let mut count = std::collections::HashMap::new();
                    for i in idx {
                        *count.entry(*i).or_insert(0usize) += 1;
                    }
                    let bad = (0..n)
                        .filter(|&k| after[k] - before[k] != count[&idx[k]])
                        .count();
                    println!(
                        "CHECK op=check_mv n={n} {}",
                        if bad == 0 {
                            "ok".to_string()
                        } else {
                            format!("FAIL wrong={bad}")
                        }
                    );
                } else {
                    time_op(&array, op, idx, v);
                }
            }
            world.barrier();
        }
    }
    world.wait_all();
    world.barrier();
}

fn time_op(array: &AtomicArray<usize>, op: &str, idx: &[usize], v: &[usize]) {
    let n = idx.len();
    let iters = (4_000_000 / n).clamp(20, 5000);
    let warm = (iters / 10).max(2);
    let mut times = Vec::with_capacity(iters);
    for i in 0..warm + iters {
        let t = Instant::now();
        match op {
            "add" => array.batch_add(idx, 1).block(),
            "store" => array.batch_store(idx, 1).block(),
            "load" => {
                let r = array.batch_load(idx).block();
                assert_eq!(r.len(), n);
            }
            "add_mv" => array.batch_add(idx, v).block(),
            other => panic!("unknown op {other}"),
        }
        if i >= warm {
            times.push(t.elapsed().as_secs_f64() * 1e6);
        }
    }
    let mean = times.iter().sum::<f64>() / times.len() as f64;
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!(
        "RESULT op={op} n={n} iters={iters} min_us={:.2} p50_us={:.2} mean_us={:.2}",
        times[0],
        percentile(&times, 50.0),
        mean
    );
}
