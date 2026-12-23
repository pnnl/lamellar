/// Single-element atomic operation latency: every PE issues blocking operations, each to one element owned by a
/// pseudo-random other PE, and the program reports the mean time per operation (min / mean / max over the PEs).
///
/// Cases (`OPLAT_CASES`, comma separated; default all):
///   `fetch_add_u64`  `AtomicArray<u64>::blocking_fetch_add`        `fetch_add_u16`  the same on `AtomicArray<u16>`
///   `fetch_add_f64`  `AtomicArray<f64>` (the generic, lock-based variant)
///   `sub_fetch_add_u64`  `fetch_add` on `AtomicArray<u64>` through a sub-array (checks the sum on the parent array)
///   `load_u64` `add_u64` `cas_u64`  `blocking_load`, `blocking_add`, `blocking_compare_exchange` on `AtomicArray<u64>`
///   `net_fetch_add_u64`  `NetworkAtomicArray<u64>::blocking_fetch_add` (network atomics)
///   `am_rtt`  a returning active message with an empty body (the active-message round trip on its own)
///
/// Other settings: `OPLAT_ITERS` (default 20000) operations per PE, `OPLAT_PPN` PEs per node (default: all PEs on one
/// node; PEs are assumed to be placed in blocks of `OPLAT_PPN`), `OPLAT_TARGET` = `any` (default), `node` (only PEs
/// on the same node) or `remote` (only PEs on other nodes).
///
/// The add cases also check the result: the elements must sum to the number of adds issued by all PEs.
use lamellar::active_messaging::prelude::*;
use lamellar::array::prelude::*;
use std::time::Instant;

#[lamellar::AmData(Debug, Clone)]
struct Ping {}

#[lamellar::am]
impl LamellarAM for Ping {
    async fn exec(&self) -> u64 {
        1
    }
}

fn next(x: &mut u64) -> u64 {
    *x ^= *x << 13;
    *x ^= *x >> 7;
    *x ^= *x << 17;
    *x
}

struct Targets {
    pes: Vec<usize>,
    state: u64,
}

impl Targets {
    fn new(me: usize, num_pes: usize, ppn: usize, mode: &str) -> Targets {
        let node = me / ppn;
        let pes: Vec<usize> = (0..num_pes)
            .filter(|&pe| pe != me)
            .filter(|&pe| match mode {
                "node" => pe / ppn == node,
                "remote" => pe / ppn != node,
                _ => true,
            })
            .collect();
        Targets {
            pes,
            state: 0x9E37_79B9_7F4A_7C15u64 ^ (me as u64 + 1),
        }
    }
    fn pick(&mut self) -> usize {
        self.pes[(next(&mut self.state) % self.pes.len() as u64) as usize]
    }
}

/// Runs `warm` untimed and `iters` timed operations; returns the mean time per timed operation in microseconds.
fn time_loop(
    world: &LamellarWorld,
    t: &mut Targets,
    warm: usize,
    iters: usize,
    mut op: impl FnMut(usize),
) -> f64 {
    for _ in 0..warm {
        op(t.pick());
    }
    world.barrier();
    let start = Instant::now();
    for _ in 0..iters {
        op(t.pick());
    }
    let us = start.elapsed().as_secs_f64() * 1e6 / iters as f64;
    world.barrier();
    us
}

fn report(world: &LamellarWorld, name: &str, per_op_us: f64, check: Option<bool>) {
    let me = world.my_pe();
    let n = world.num_pes();
    let stats = AtomicArray::<u64>::new(world, n, Distribution::Block).block();
    stats.local_data().at(0).store((per_op_us * 1000.0) as u64);
    world.barrier();
    if me == 0 {
        let v: Vec<f64> = (0..n)
            .map(|pe| stats.blocking_load(pe) as f64 / 1000.0)
            .collect();
        let mean = v.iter().sum::<f64>() / n as f64;
        let min = v.iter().cloned().fold(f64::MAX, f64::min);
        let max = v.iter().cloned().fold(0.0, f64::max);
        let check = match check {
            None => "",
            Some(true) => " check=ok",
            Some(false) => " check=FAIL",
        };
        println!(
            "RESULT case={name:<18} pes={n:<4} us/op min={min:8.2} mean={mean:8.2} max={max:8.2}{check}"
        );
    }
    world.barrier();
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let me = world.my_pe();
    let n = world.num_pes();
    assert!(n >= 2, "needs at least 2 PEs");
    let env = |k: &str| std::env::var(k).ok();
    let iters: usize = env("OPLAT_ITERS")
        .and_then(|s| s.parse().ok())
        .unwrap_or(20000);
    let ppn: usize = env("OPLAT_PPN")
        .and_then(|s| s.parse().ok())
        .unwrap_or(n)
        .max(1);
    let mode = env("OPLAT_TARGET").unwrap_or_else(|| "any".into());
    let all = "fetch_add_u64,sub_fetch_add_u64,fetch_add_u16,fetch_add_f64,load_u64,add_u64,cas_u64,net_fetch_add_u64,am_rtt";
    let cases = env("OPLAT_CASES").unwrap_or_else(|| all.into());
    let warm = (iters / 100).max(10);
    let mut t = Targets::new(me, n, ppn, &mode);
    if t.pes.is_empty() {
        panic!("no target PEs for OPLAT_TARGET={mode} with OPLAT_PPN={ppn}");
    }
    if me == 0 {
        println!(
            "# atomic_op_latency pes={n} threads={} ppn={ppn} target={mode} iters={iters}",
            world.num_threads_per_pe()
        );
    }
    let total_adds = (n * (warm + iters)) as u64;
    for case in cases.split(',') {
        world.barrier();
        match case {
            "fetch_add_u64" | "add_u64" | "load_u64" | "cas_u64" => {
                let a = AtomicArray::<u64>::new(&world, n, Distribution::Block).block();
                let us = match case {
                    "fetch_add_u64" => time_loop(&world, &mut t, warm, iters, |pe| {
                        a.blocking_fetch_add(pe, 1);
                    }),
                    "add_u64" => time_loop(&world, &mut t, warm, iters, |pe| a.blocking_add(pe, 1)),
                    "load_u64" => time_loop(&world, &mut t, warm, iters, |pe| {
                        a.blocking_load(pe);
                    }),
                    _ => time_loop(&world, &mut t, warm, iters, |pe| {
                        let _ = a.blocking_compare_exchange(pe, 0, 0);
                    }),
                };
                let check = matches!(case, "fetch_add_u64" | "add_u64").then(|| {
                    world.wait_all();
                    world.barrier();
                    let sum = a.sum().block();
                    sum == Some(total_adds)
                });
                report(&world, case, us, check);
            }
            "sub_fetch_add_u64" => {
                // through a sub-array that starts one element in, so the sub-array's index translation is exercised
                let a = AtomicArray::<u64>::new(&world, 4 * n, Distribution::Block).block();
                let sub = a.sub_array(1..4 * n - 1);
                let us = time_loop(&world, &mut t, warm, iters, |pe| {
                    sub.blocking_fetch_add(4 * pe, 1);
                });
                world.wait_all();
                world.barrier();
                let sum = a.sum().block();
                let owner_ok = a.local_data().at(1).load() > 0; // every PE is a target many times
                report(&world, case, us, Some(sum == Some(total_adds) && owner_ok));
            }
            "fetch_add_u16" => {
                let a = AtomicArray::<u16>::new(&world, n, Distribution::Block).block();
                let us = time_loop(&world, &mut t, warm, iters, |pe| {
                    a.blocking_fetch_add(pe, 1);
                });
                report(&world, case, us, None);
            }
            "fetch_add_f64" => {
                let a = AtomicArray::<f64>::new(&world, n, Distribution::Block).block();
                let us = time_loop(&world, &mut t, warm, iters, |pe| {
                    a.blocking_fetch_add(pe, 1.0);
                });
                world.barrier();
                let sum = a.sum().block();
                report(&world, case, us, Some(sum == Some(total_adds as f64)));
            }
            "net_fetch_add_u64" => {
                let a = NetworkAtomicArray::<u64>::new(&world, n, Distribution::Block).block();
                let us = time_loop(&world, &mut t, warm, iters, |pe| {
                    a.blocking_fetch_add(pe, 1);
                });
                report(&world, case, us, None);
            }
            "am_rtt" => {
                let us = time_loop(&world, &mut t, warm, iters, |pe| {
                    world.exec_am_pe(pe, Ping {}).block();
                });
                report(&world, case, us, None);
            }
            "" => {}
            other => panic!("unknown case {other}"),
        }
    }
    world.wait_all();
    world.barrier();
}
