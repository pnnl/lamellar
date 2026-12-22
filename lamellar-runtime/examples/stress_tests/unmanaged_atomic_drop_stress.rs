/// ------------Lamellar stress test: unmanaged atomics whose operand is freed right away -------------------
/// Every PE adds to its own slot on every PE of a `NetworkAtomicArray<u64>` with `add_unmanaged`, `UAD_ITERS` rounds,
/// with an operand that differs per PE and per round. An unmanaged op boxes its operand and frees the box as soon as
/// the call returns. If the backend hands the network that box and the operation is still pending inside it (no send
/// resources, a lane still wiring up), the network later reads freed memory: this test refills that memory at once
/// with poison values, so such a read shows up as a wrong sum. Every PE checks its slots at the end.
///
/// Environment variables:
///   UAD_ITERS   rounds per PE (default 20000); each round adds once to this PE's slot on every PE
///   UAD_POISON  how many freshly allocated poison boxes are kept alive per round (default 8)
///   UAD_LOG     if set, a `tracing` filter (e.g. `ucx_amo=debug`): the `ucx` backend then logs at teardown how many
///               unmanaged atomics were still in flight when their call returned
///
/// Result: one line per PE, `unmanaged_atomic_drop_stress: pe=.. slots=.. bad=.. time=..`; on a wrong sum it prints
/// `WRONG SUM` lines to stderr and exits with status 1. Needs at least 2 PEs; use 2 nodes to exercise the network.
/// --------------------------------------------------------------------
use lamellar::array::prelude::*;

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// The operand PE `pe` adds in round `round`: distinct per PE and round, never zero.
fn operand(pe: usize, round: usize) -> u64 {
    ((pe as u64 + 1) << 20) + (round as u64 % 997) + 1
}

#[lamellar::main]
fn main() {
    if let Ok(filter) = std::env::var("UAD_LOG") {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_writer(std::io::stderr)
            .try_init();
    }
    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let iters = env_usize("UAD_ITERS", 20_000);
    let poison_n = env_usize("UAD_POISON", 8);
    // slot (q * num_pes + p) lives on PE q and is written only by PE p
    let array =
        NetworkAtomicArray::<u64>::new(&world, num_pes * num_pes, Distribution::Block).block();
    array.dist_iter_mut().for_each(|e| e.store(0)).block();
    world.barrier();

    let t = std::time::Instant::now();
    let mut poison: Vec<Box<u64>> = Vec::with_capacity(poison_n);
    for round in 0..iters {
        for i in 0..num_pes {
            // start with the next PE, so the PEs do not all hit the same target at once
            let q = (my_pe + 1 + i) % num_pes;
            array.add_unmanaged(q * num_pes + my_pe, operand(my_pe, round));
            // the operand's box was freed by the call above: reuse that memory with poison straight away
            if poison.len() == poison_n {
                poison.clear();
            }
            poison.push(Box::new(0xDEAD_BEEF_0000_0000 | round as u64));
        }
    }
    std::hint::black_box(&poison);
    array.wait_all();
    world.barrier();
    let issue_s = t.elapsed().as_secs_f64();

    let expect: Vec<u64> = (0..num_pes)
        .map(|p| {
            (0..iters)
                .map(|r| operand(p, r))
                .fold(0u64, u64::wrapping_add)
        })
        .collect();
    let local = array.local_data();
    let mut bad = 0usize;
    for (p, want) in expect.iter().enumerate() {
        let got = local.at(p).load();
        if got != *want {
            bad += 1;
            eprintln!(
                "WRONG SUM pe={my_pe} slot_of_pe={p} got={got} expected={want} diff={}",
                got.wrapping_sub(*want) as i64
            );
        }
    }
    println!(
        "unmanaged_atomic_drop_stress: pe={my_pe} slots={num_pes} iters={iters} bad={bad} time={issue_s:.2}s"
    );
    world.barrier();
    if bad > 0 {
        std::process::exit(1);
    }
}
