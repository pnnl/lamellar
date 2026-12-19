/// Correctness check for `NetworkAtomicArray` load / store / swap / fetch_add with concurrent writers, for every
/// integer size (`NetworkAtomicArray` admits only the ten integer types). It checks whichever load path the backend
/// uses: a NIC fetch-atomic read where the provider supports one, else an active message with a CPU atomic.
/// Run with, for example, `network_atomic_load_check -- --nodes 2 --pes-per-node 2`; exits 1 if any check fails.
/// Prints `LOADPATH <type> <how>` from `print_network_atomic_avail` (PE 0) and `RESULT <type> OK|FAIL`.
use lamellar::array::prelude::*;

trait Num: Copy + PartialEq + std::fmt::Debug {
    fn n(x: u64) -> Self;
    fn v(self) -> u64;
}
macro_rules! num { ($($t:ty),*) => {$( impl Num for $t {
    fn n(x: u64) -> Self { x as $t }
    fn v(self) -> u64 { self as u64 }
} )*}; }
num!(u8, i8, u16, i16, u32, i32, u64, i64, usize, isize);

fn run<T>(world: &LamellarWorld, name: &str) -> bool
where
    T: Num + Dist + ElementArithmeticOps + ArrayOps + Default + 'static,
{
    let me = world.my_pe();
    let np = world.num_pes();
    let len = np * 8;
    let a = NetworkAtomicArray::<T>::new(world, len, Distribution::Cyclic).block();
    if me == 0 {
        a.print_network_atomic_avail();
    }
    if !a.supports_ops(&["load", "store", "swap", "add"]) {
        // UCX device-domain atomics: 8/16-bit types panic by design when issued (see network_atomic_matrix)
        println!("RESULT {name} PE{me} SKIP");
        return true;
    }
    let mut ok = true;
    let mut bad = |what: &str, i: usize, got: u64, want: String| {
        if ok {
            println!("  [{name} {what}] PE {me} index {i}: got {got}, expected {want}");
        }
        ok = false;
    };

    // 1. store / load exact: PE p writes the indices i % np == p (spread over every owner, incl. itself)
    a.barrier();
    for i in (0..len).filter(|i| i % np == me) {
        if i % 2 == 0 {
            a.blocking_store(i, T::n((i * 3 + 1) as u64 % 100));
        } else {
            a.store(i, T::n((i * 3 + 1) as u64 % 100)).block();
        }
    }
    a.barrier();
    for i in 0..len {
        let want = (i * 3 + 1) as u64 % 100;
        let g1 = a.blocking_load(i).v();
        let g2 = a.load(i).block().v();
        if g1 != want || g2 != want {
            bad("store/load", i, g1.max(g2), want.to_string());
        }
    }

    // 2. concurrent fetch_add from every PE with interleaved loads: per-PE monotone, read-your-writes, final total
    a.barrier();
    for i in (0..len).filter(|i| i % np == me) {
        a.blocking_store(i, T::n(0));
    }
    a.barrier();
    let rounds = (100 / np).max(1) as u64; // total stays < 128 for the 8-bit types
    let mut last = vec![0u64; len];
    let mut mine = vec![0u64; len];
    for r in 0..rounds {
        for i in 0..len {
            if (i + r as usize) % 2 == 0 {
                let _ = a.blocking_fetch_add(i, T::n(1));
            } else {
                a.add(i, T::n(1)).block();
            }
            mine[i] += 1;
            let g = if r % 2 == 0 {
                a.blocking_load(i).v()
            } else {
                a.load(i).block().v()
            };
            if g < last[i] || g < mine[i] || g > rounds * np as u64 {
                bad(
                    "add/load",
                    i,
                    g,
                    format!(
                        "in [{}, {}] (last {})",
                        mine[i].max(last[i]),
                        rounds * np as u64,
                        last[i]
                    ),
                );
            }
            last[i] = g;
        }
    }
    a.wait_all();
    a.barrier();
    for i in 0..len {
        let g = a.blocking_load(i).v();
        if g != rounds * np as u64 {
            bad("add final", i, g, (rounds * np as u64).to_string());
        }
    }

    // 3. concurrent swap conservation: sum(returned) + sum(final) == sum(initial) + sum(tokens), over all PEs
    a.barrier();
    for i in (0..len).filter(|i| i % np == me) {
        a.blocking_store(i, T::n(1));
    }
    a.barrier();
    let swaps = (40 / np).max(1);
    let mut ret_sum = 0u64;
    let mut tok_sum = 0u64;
    for s in 0..swaps {
        for i in 0..len {
            let tok = (1 + me * swaps + s) as u64 % 120 + 1;
            tok_sum += tok;
            ret_sum += if s % 2 == 0 {
                a.blocking_swap(i, T::n(tok)).v()
            } else {
                a.swap(i, T::n(tok)).block().v()
            };
            let g = a.blocking_load(i).v();
            if g == 0 || g > 121 {
                bad("swap/load", i, g, "a token or 1".into());
            }
        }
    }
    a.barrier();
    let tally = AtomicArray::<u64>::new(world, 2, Distribution::Block).block();
    let _ = tally.add(0, ret_sum).block();
    let _ = tally.add(1, tok_sum).block();
    tally.barrier();
    let fin: u64 = (0..len).map(|i| a.blocking_load(i).v()).sum();
    let (rs, ts) = (tally.blocking_load(0), tally.blocking_load(1));
    if rs + fin != len as u64 + ts {
        bad(
            "swap conservation",
            0,
            rs + fin,
            (len as u64 + ts).to_string(),
        );
    }
    a.barrier();
    println!("RESULT {name} PE{me} {}", if ok { "OK" } else { "FAIL" });
    ok
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let mut ok = true;
    ok &= run::<u8>(&world, "u8");
    ok &= run::<i8>(&world, "i8");
    ok &= run::<u16>(&world, "u16");
    ok &= run::<i16>(&world, "i16");
    ok &= run::<u32>(&world, "u32");
    ok &= run::<i32>(&world, "i32");
    ok &= run::<u64>(&world, "u64");
    ok &= run::<i64>(&world, "i64");
    ok &= run::<usize>(&world, "usize");
    ok &= run::<isize>(&world, "isize");
    world.barrier();
    if !ok {
        std::process::exit(1);
    }
}
