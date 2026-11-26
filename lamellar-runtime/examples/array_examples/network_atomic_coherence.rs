/// Coherence test for `NetworkAtomicArray`: batched operations and single-element operations (issued from every PE,
/// including to elements the issuing PE owns) hit the same words. If CPU atomics and NIC atomics were mixed on a
/// device-only backend, updates would be lost and the final values below would be too small.
///
/// Run: `network_atomic_coherence -- --nodes 2 --pes-per-node 1 --salloc-opts "--time=00:05:00 --exclusive"`
use lamellar::array::prelude::*;

fn check(name: &str, array: &NetworkAtomicArray<usize>, expected: impl Fn(usize) -> usize) -> bool {
    let mut bad = 0usize;
    for i in 0..array.len() {
        let got = array.blocking_load(i);
        let want = expected(i);
        if got != want {
            if bad < 4 {
                println!("  [{name}] index {i}: got {got}, expected {want}");
            }
            bad += 1;
        }
    }
    if bad == 0 {
        println!("  [{name}] OK ({} elements)", array.len());
    } else {
        println!("  [{name}] FAILED: {bad} of {} elements wrong", array.len());
    }
    bad == 0
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let num_pes = world.num_pes();
    let my_pe = world.my_pe();
    // small array so every PE hammers the same words
    let len = num_pes * 32;
    let iters = 256usize;
    let array = NetworkAtomicArray::<usize>::new(&world, len, Distribution::Block).block();
    if my_pe == 0 {
        array.print_network_atomic_avail();
    }
    let mut ok = true;
    let all: Vec<usize> = (0..len).collect();

    // ---- phase 1: add (batched + single + fetch) on the same words ----
    array.barrier();
    for _ in 0..iters {
        let _ = array.batch_add(all.clone(), 1usize).spawn(); // batched
        for i in 0..len {
            array.add_unmanaged(i, 1); // single
        }
        for i in (0..len).step_by(7) {
            let _ = array.blocking_fetch_add(i, 1); // single fetching (extra on every 7th word)
        }
    }
    array.wait_all();
    array.barrier();
    let extra = (0..len).step_by(7).collect::<Vec<_>>();
    ok &= check("add", &array, |i| {
        num_pes * iters * 2
            + if extra.contains(&i) {
                num_pes * iters
            } else {
                0
            }
    });

    // ---- phase 2: bit_or (each PE sets its own bit, batched on even words, single on odd words, both on 0) ----
    array.barrier();
    if my_pe == 0 {
        for i in 0..len {
            array.blocking_store(i, 0);
        }
    }
    array.barrier();
    let bit = 1usize << my_pe;
    let evens: Vec<usize> = (0..len).filter(|i| i % 2 == 0 || *i == 0).collect();
    let _ = array.batch_bit_or(evens, bit).spawn();
    for i in (0..len).filter(|i| i % 2 == 1 || *i == 0) {
        array.bit_or_unmanaged(i, bit);
    }
    array.wait_all();
    array.barrier();
    let all_bits = (1usize << num_pes) - 1;
    ok &= check("bit_or", &array, |_| all_bits);

    // ---- phase 3: mul (no native NIC op: CAS emulation on the single path and the batched leaf) ----
    // only while 2^(muls) fits in a usize
    let muls_per_pe = 6usize;
    if num_pes * muls_per_pe * 2 < usize::BITS as usize {
        array.barrier();
        if my_pe == 0 {
            for i in 0..len {
                array.blocking_store(i, 1);
            }
        }
        array.barrier();
        for _ in 0..muls_per_pe {
            let _ = array.batch_mul(all.clone(), 2usize).spawn();
            for i in 0..len {
                array.mul_unmanaged(i, 2);
            }
        }
        array.wait_all();
        array.barrier();
        ok &= check("mul", &array, |_| 1usize << (num_pes * muls_per_pe * 2));
    } else {
        println!("  [mul] skipped for {num_pes} PEs");
    }

    array.barrier();
    println!(
        "PE {my_pe}: coherence test {}",
        if ok { "PASSED" } else { "FAILED" }
    );
    if !ok {
        std::process::exit(1);
    }
}
