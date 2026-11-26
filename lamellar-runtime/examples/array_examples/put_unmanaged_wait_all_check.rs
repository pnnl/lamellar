/// ----------------put_unmanaged + wait_all completion check---------------------------------
/// Every PE writes distinct values into elements spread over all owners with `put_unmanaged`, calls `wait_all`, and then (after a barrier
/// so every PE has returned from `wait_all`) every owner checks that ALL of its elements hold the value written. If `wait_all` returned
/// before the stores were applied, some owners would still see zeros. Repeated for several rounds with fresh values.
/// Checked array types: AtomicArray and NetworkAtomicArray.
///
/// usage: put_unmanaged_wait_all_check [elements per PE (default 1048576)] [rounds (default 5)]
///----------------------------------------------------------------------------------
use lamellar::array::prelude::*;
use std::time::Instant;

macro_rules! check_array {
    ($world:expr, $ty:ident, $name:literal, $per_pe:expr, $rounds:expr) => {{
        let world = &$world;
        let my_pe = world.my_pe();
        let n = world.num_pes();
        let per_pe: usize = $per_pe;
        let array = $ty::<usize>::new(world, per_pe * n, Distribution::Block).block();
        world.barrier();
        let mut bad_total = 0usize;
        let mut worst_secs = 0f64;
        for round in 1..=$rounds {
            let t = Instant::now();
            // this PE writes the indices i = my_pe + k * n (all distinct across PEs); the value encodes the round
            for k in 0..per_pe {
                let i = my_pe + k * n;
                unsafe { array.put_unmanaged(i, i * 8 + round) };
            }
            array.wait_all();
            let secs = t.elapsed().as_secs_f64();
            worst_secs = f64::max(worst_secs, secs);
            world.barrier(); // every PE has returned from wait_all
            let start = my_pe * per_pe; // Block distribution: this PE owns [start, start + per_pe)
            let bad = array
                .local_data()
                .iter()
                .enumerate()
                .filter(|(l, e)| e.load() != (start + l) * 8 + round)
                .count();
            bad_total += bad;
            world.barrier();
        }
        println!("PE {my_pe} {}: {} rounds, mismatching local elements: {bad_total}, slowest put+wait_all {worst_secs:.4}s", $name, $rounds);
        bad_total
    }};
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let per_pe = args
        .get(1)
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1 << 20);
    let rounds = args
        .get(2)
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(5);
    let world = lamellar::LamellarWorldBuilder::new().build();
    let a = check_array!(world, AtomicArray, "AtomicArray", per_pe, rounds);
    let b = check_array!(
        world,
        NetworkAtomicArray,
        "NetworkAtomicArray",
        per_pe,
        rounds
    );
    world.barrier();
    if world.my_pe() == 0 {
        println!(
            "{}",
            if a + b == 0 {
                "PUT CHECK PASS (PE 0 view)"
            } else {
                "PUT CHECK FAIL (PE 0 view)"
            }
        );
    }
}
