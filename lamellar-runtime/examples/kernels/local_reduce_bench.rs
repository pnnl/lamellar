/// ----------------Local reduction micro-benchmark---------------------------------------------
/// Times `sum` and `prod` over a ReadOnlyArray of f64 and of usize. The reductions run a local kernel over each PE's
/// slice and then combine across PEs, so with one PE this is the local kernel plus a little fixed overhead. Used to
/// compare builds (default x86-64 code vs `-Ctarget-cpu=native`, see PERFORMANCE_TIPS.md).
///
/// usage: local_reduce_bench [elements per PE (default 33554432)] [iterations (default 20)]
///----------------------------------------------------------------------------------
use lamellar::array::prelude::*;
use std::time::Instant;

fn best_of<F: FnMut()>(iters: usize, mut f: F) -> f64 {
    let mut best = f64::MAX;
    for _ in 0..iters {
        let t = Instant::now();
        f();
        best = best.min(t.elapsed().as_secs_f64());
    }
    best
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let per_pe = args
        .get(1)
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1 << 25);
    let iters = args
        .get(2)
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20);

    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let total = per_pe * world.num_pes();

    let floats = UnsafeArray::<f64>::new(&world, total, Distribution::Block).block();
    let ints = UnsafeArray::<usize>::new(&world, total, Distribution::Block).block();
    unsafe {
        for (i, x) in floats.local_as_mut_slice().iter_mut().enumerate() {
            *x = 1.0 + (i % 7) as f64 * 1e-3;
        }
        for (i, x) in ints.local_as_mut_slice().iter_mut().enumerate() {
            *x = i % 5;
        }
    }
    world.barrier();
    let floats = floats.into_read_only().block();
    let ints = ints.into_read_only().block();
    world.barrier();

    let mut check = (0.0f64, 0usize);
    let f_sum = best_of(iters, || check.0 = floats.sum().block().unwrap_or(0.0));
    let f_prod = best_of(iters, || check.0 += floats.prod().block().unwrap_or(0.0));
    let i_sum = best_of(iters, || check.1 = ints.sum().block().unwrap_or(0));
    // the same sums over the local slice with plain iterator code: what the kernel alone costs on this node
    let mut raw = (0.0f64, 0usize);
    let raw_f = best_of(iters, || {
        raw.0 = std::hint::black_box(floats.local_data())
            .iter()
            .sum::<f64>()
    });
    let raw_i = best_of(iters, || {
        raw.1 = std::hint::black_box(ints.local_data())
            .iter()
            .sum::<usize>()
    });
    if my_pe == 0 {
        let gb = |bytes: usize, s: f64| bytes as f64 / s / 1e9;
        println!(
            "RESULT f64_sum   {:.6} s  {:.2} GB/s",
            f_sum,
            gb(total * 8, f_sum)
        );
        println!(
            "RESULT f64_prod  {:.6} s  {:.2} GB/s",
            f_prod,
            gb(total * 8, f_prod)
        );
        println!(
            "RESULT usize_sum {:.6} s  {:.2} GB/s",
            i_sum,
            gb(total * 8, i_sum)
        );
        println!(
            "RESULT raw_f64_sum   {:.6} s  {:.2} GB/s",
            raw_f,
            gb(total * 8, raw_f)
        );
        println!(
            "RESULT raw_usize_sum {:.6} s  {:.2} GB/s",
            raw_i,
            gb(total * 8, raw_i)
        );
        println!("CHECK {:?} raw {:?}", check, raw);
    }
}
