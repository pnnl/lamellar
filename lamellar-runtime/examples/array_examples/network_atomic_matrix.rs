/// Operation matrix for `NetworkAtomicArray<T>`: every operation family, single and batched, fetching and not, on one
/// element type, checked against a model computed on every PE. Run with the element type as the argument, e.g.
/// `network_atomic_matrix i32 -- --nodes 2 --pes-per-node 2`. On every backend the results must be the same: a backend
/// with device atomics emulates what the device cannot do, and one with CPU-coherent atomics runs them as CPU atomics.
///
/// The 8 and 16-bit types have no device atomics and no compare-and-swap on the UCX backends, where an operation on them
/// panics (by design) when it is issued, so this test skips them there.
use lamellar::array::prelude::*;

trait Num: Copy + PartialEq + std::fmt::Debug {
    fn n(x: i128) -> Self;
    fn v(self) -> i128;
}
macro_rules! num {
    ($($t:ty),*) => {$(
        impl Num for $t {
            fn n(x: i128) -> Self { x as $t }
            fn v(self) -> i128 { self as i128 }
        }
    )*};
}
num!(u8, i8, u16, i16, u32, i32, u64, i64, usize, isize);

struct Run<'a, T: Dist + ElementArithmeticOps + 'static> {
    array: &'a NetworkAtomicArray<T>,
    model: Vec<i128>,
    ok: bool,
    my_pe: usize,
}

impl<'a, T> Run<'a, T>
where
    T: Num
        + Dist
        + ElementArithmeticOps
        + ElementBitWiseOps
        + ElementShiftOps
        + ElementMinMaxOps
        + ElementCompareEqOps
        + ArrayOps
        + Default
        + 'static,
{
    /// Every PE compares every element against the model.
    fn check(&mut self, phase: &str) {
        self.array.barrier();
        let mut bad = 0;
        for i in 0..self.array.len() {
            let got = self.array.blocking_load(i).v();
            let want = T::n(self.model[i]).v();
            if got != want {
                if bad < 3 && self.my_pe == 0 {
                    println!("  [{phase}] index {i}: got {got}, expected {want}");
                }
                bad += 1;
            }
        }
        if bad == 0 {
            if self.my_pe == 0 {
                println!("  [{phase}] OK");
            }
        } else {
            println!(
                "  [{phase}] FAILED on PE {}: {bad} of {} elements wrong",
                self.my_pe,
                self.array.len()
            );
            self.ok = false;
        }
        self.array.barrier();
    }

    fn reset(&mut self, val: i128) {
        self.array.barrier();
        if self.my_pe == 0 {
            for i in 0..self.array.len() {
                self.array.blocking_store(i, T::n(val));
            }
        }
        self.model.iter_mut().for_each(|m| *m = val);
        self.array.barrier();
    }

    fn run(&mut self, world: &lamellar::LamellarWorld) {
        let num_pes = world.num_pes();
        let len = self.array.len();
        let all: Vec<usize> = (0..len).collect();
        let pe = self.my_pe as i128;
        let p = num_pes as i128;

        // add / sub: batched on every word, single on some, so both paths hit the same words
        self.reset(3);
        let _ = self.array.batch_add(all.clone(), T::n(1 + pe)).spawn();
        for i in (0..len).filter(|i| i % 3 == 0) {
            self.array.add_unmanaged(i, T::n(1 + pe));
        }
        self.array.wait_all();
        for i in 0..len {
            self.model[i] += (p * (p + 1) / 2) * if i % 3 == 0 { 2 } else { 1 };
        }
        self.check("add");
        let _ = self.array.batch_sub(all.clone(), T::n(1)).spawn();
        for i in (0..len).filter(|i| i % 2 == 1) {
            self.array.sub_unmanaged(i, T::n(1));
        }
        self.array.wait_all();
        for i in 0..len {
            self.model[i] -= p * if i % 2 == 1 { 2 } else { 1 };
        }
        self.check("sub");

        // fetching single-element forms (PE 0 only, so the old values are deterministic)
        if self.my_pe == 0 {
            for i in 0..len {
                let old = self.array.blocking_fetch_add(i, T::n(2)).v();
                assert_eq!(old, T::n(self.model[i]).v(), "fetch_add old value");
            }
        }
        self.model.iter_mut().for_each(|m| *m += 2);
        self.check("fetch_add");

        // mul / div / rem
        if self.my_pe == 0 {
            for i in 0..len {
                self.array.blocking_mul(i, T::n(2));
            }
        }
        self.model.iter_mut().for_each(|m| *m *= 2);
        self.check("mul");
        if self.my_pe == 0 {
            for i in 0..len {
                let _ = self.array.blocking_fetch_div(i, T::n(3));
            }
        }
        self.model.iter_mut().for_each(|m| *m /= 3);
        self.check("div");
        if self.my_pe == 0 {
            for i in 0..len {
                self.array.blocking_rem(i, T::n(5));
            }
        }
        self.model.iter_mut().for_each(|m| *m %= 5);
        self.check("rem");

        // bit ops: every PE sets its own bit, batched on some words and single on the rest, then masks and flips
        self.reset(0);
        let bit = 1i128 << (self.my_pe % 6);
        let evens: Vec<usize> = (0..len).filter(|i| i % 2 == 0).collect();
        let _ = self.array.batch_bit_or(evens, T::n(bit)).spawn();
        for i in (0..len).filter(|i| i % 2 == 1) {
            self.array.bit_or_unmanaged(i, T::n(bit));
        }
        self.array.wait_all();
        let mut all_bits = 0i128;
        for q in 0..num_pes {
            all_bits |= 1i128 << (q % 6);
        }
        self.model.iter_mut().for_each(|m| *m |= all_bits);
        self.check("bit_or");
        let _ = self.array.batch_bit_and(all.clone(), T::n(0x3b)).spawn();
        self.array.wait_all();
        self.model.iter_mut().for_each(|m| *m &= 0x3b);
        self.check("bit_and");
        if self.my_pe == 0 {
            for i in 0..len {
                self.array.bit_xor_unmanaged(i, T::n(0x15));
            }
        }
        self.array.wait_all();
        self.model.iter_mut().for_each(|m| *m ^= 0x15);
        self.check("bit_xor");

        // shifts
        if self.my_pe == 0 {
            for i in 0..len {
                let _ = self.array.fetch_shl(i, T::n(1)).block();
            }
        }
        self.model.iter_mut().for_each(|m| *m <<= 1);
        self.check("shl");
        if self.my_pe == 0 {
            for i in 0..len {
                let _ = self.array.fetch_shr(i, T::n(2)).block();
            }
        }
        self.model.iter_mut().for_each(|m| *m >>= 2);
        self.check("shr");

        // min / max from every PE
        self.reset(50);
        let _ = self.array.batch_min(all.clone(), T::n(10 + pe)).spawn();
        self.array.wait_all();
        self.model.iter_mut().for_each(|m| *m = (*m).min(10));
        self.check("min");
        let _ = self.array.batch_max(all.clone(), T::n(20 + pe)).spawn();
        for i in (0..len).filter(|i| i % 2 == 0) {
            self.array.max_unmanaged(i, T::n(20 + pe));
        }
        self.array.wait_all();
        self.model
            .iter_mut()
            .for_each(|m| *m = (*m).max(20 + p - 1));
        self.check("max");

        // swap: PE 0 swaps in a marker and gets the old value back
        if self.my_pe == 0 {
            for i in 0..len {
                let old = self.array.blocking_swap(i, T::n(7)).v();
                assert_eq!(old, T::n(self.model[i]).v(), "swap old value");
            }
        }
        self.model.iter_mut().for_each(|m| *m = 7);
        self.check("swap");

        // the element accessors of `local_data()` on words this PE owns, mixed with single-element adds from every PE: on a
        // backend with device-only atomics the accessors must use the device too, or updates are lost
        self.reset(0);
        let iters = (100 / (num_pes + 1)).max(1);
        let local = self.array.local_data();
        for _ in 0..iters {
            for i in 0..len {
                self.array.add_unmanaged(i, T::n(1));
            }
            for j in 0..local.len() {
                // all three accessors hand out the same reference type, so all must go through the device
                let _ = match j % 3 {
                    0 => local.at(j).fetch_add(T::n(1)),
                    1 => local.at_ref(j).fetch_add(T::n(1)),
                    _ => local
                        .get_ref(j)
                        .expect("index in bounds")
                        .fetch_add(T::n(1)),
                };
            }
        }
        self.array.wait_all();
        self.model
            .iter_mut()
            .for_each(|m| *m += iters as i128 * (p + 1));
        self.check("element_ref");

        // compare_exchange: every PE races for every word; exactly one wins, and all PEs agree on the result
        self.reset(0);
        let mut wins = 0usize;
        for i in 0..len {
            if self
                .array
                .blocking_compare_exchange(i, T::n(0), T::n(1 + pe))
                .is_ok()
            {
                wins += 1;
            }
        }
        self.array.barrier();
        for i in 0..len {
            let v = self.array.blocking_load(i).v();
            if v < 1 || v > p {
                println!("  [compare_exchange] index {i}: value {v} not written by any PE");
                self.ok = false;
            }
        }
        // the winners across all PEs add up to `len`: each PE adds its wins into a shared counter word 0 of a scratch array
        let tally = NetworkAtomicArray::<T>::new(world, num_pes, Distribution::Block).block();
        tally.blocking_store(self.my_pe, T::n(wins as i128));
        tally.barrier();
        let total: i128 = (0..num_pes).map(|q| tally.blocking_load(q).v()).sum();
        if total != len as i128 {
            println!(
                "  [compare_exchange] PE {}: {total} winners for {len} words",
                self.my_pe
            );
            self.ok = false;
        } else if self.my_pe == 0 {
            println!("  [compare_exchange] OK");
        }
        tally.barrier();
    }
}

fn main_for<T>(world: &lamellar::LamellarWorld, name: &str) -> bool
where
    T: Num
        + Dist
        + ElementArithmeticOps
        + ElementBitWiseOps
        + ElementShiftOps
        + ElementMinMaxOps
        + ElementCompareEqOps
        + ArrayOps
        + Default
        + 'static,
{
    let num_pes = world.num_pes();
    let my_pe = world.my_pe();
    let len = num_pes * 8;
    let array = NetworkAtomicArray::<T>::new(world, len, Distribution::Block).block();
    if my_pe == 0 {
        println!("network_atomic_matrix<{name}>, {num_pes} PEs:");
        array.print_network_atomic_avail();
    }
    let mut run = Run::<T> {
        array: &array,
        model: vec![0; len],
        ok: true,
        my_pe,
    };
    run.run(world);
    array.barrier();
    let ok = run.ok;
    if my_pe == 0 {
        println!(
            "network_atomic_matrix<{name}>: {}",
            if ok { "PASSED" } else { "FAILED" }
        );
    }
    ok
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let elem = args.get(1).cloned().unwrap_or_else(|| "usize".to_string());
    let world = lamellar::LamellarWorldBuilder::new().build();
    let device_backend = std::env::var("LAMELLAR_BACKEND").is_ok_and(|b| b.starts_with("ucx"));
    if device_backend && matches!(elem.as_str(), "u8" | "i8" | "u16" | "i16") {
        if world.my_pe() == 0 {
            println!(
                "network_atomic_matrix<{elem}>: SKIPPED (8 and 16-bit elements have no device atomics on the UCX backends)"
            );
        }
        return;
    }
    let ok = match elem.as_str() {
        "u8" => main_for::<u8>(&world, "u8"),
        "i8" => main_for::<i8>(&world, "i8"),
        "u16" => main_for::<u16>(&world, "u16"),
        "i16" => main_for::<i16>(&world, "i16"),
        "u32" => main_for::<u32>(&world, "u32"),
        "i32" => main_for::<i32>(&world, "i32"),
        "u64" => main_for::<u64>(&world, "u64"),
        "i64" => main_for::<i64>(&world, "i64"),
        "usize" => main_for::<usize>(&world, "usize"),
        "isize" => main_for::<isize>(&world, "isize"),
        other => panic!("unsupported element type {other}"),
    };
    if !ok {
        std::process::exit(1);
    }
}
