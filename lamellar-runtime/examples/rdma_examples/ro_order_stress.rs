/// ------------Lamellar stress test: put ordering under PCIe relaxed ordering (UCX-RO1) -------------------------
/// Every PE is paired with the PE half the world away (`(me + n/2) % n`, a PE on another node when PEs are placed by
/// node), and both send to each other at once. Modes (`RO_MODES`, default all):
/// - `flush`:   put the data (`put_buffer(..).block()`, remotely complete), then put a flag word with `put_unmanaged`.
///              This is the done-flag protocol of the put-based command queues and of the barrier.
/// - `flushm`:  as `flush`, but the flag is a managed `put(..).block()` (the ucx backend fences that one).
/// - `atomic`:  as `flush`, but the flag is an `atomic_store(..).block()`.
/// - `nowait`:  put the data with `put_buffer_unmanaged` and the flag with `put_unmanaged`, no wait in between. Lamellar
///              promises no order here: does the hardware reorder two back-to-back writes at all?
/// - `flagfirst`: the flag, then the data, no wait: wrong on purpose. It must report violations, which shows that the
///              detector sees stale data when there is some (not in the default `RO_MODES`).
/// - `barrier`: put the data (`.block()`), `barrier()`, then check (the "put; barrier; read" pattern).
/// - `am`:      active messages carrying `RO_AM_SIZES` bytes, checked word by word where they run (command queues).
/// The receiver spins on its flag word until it holds this iteration's value, issues an `Acquire` fence and checks every
/// data word. A stale word is a VIOLATION; the receiver then re-reads until the data is complete and reports how long
/// that took. One line per point and PE:
/// `RO mode=<m> size=<bytes> iters=<n> pe=<pe> violations=<v> stale_words=<w> max_late_us=<us> secs=<s>`,
/// then `RO_TOTAL pe=<pe> violations=<v>` and `RO_STRESS ok` (no violation) or `RO_STRESS VIOLATION` per PE.
///
/// Environment: `RO_SIZES` data bytes per put (default `65536,1048576`); `RO_BYTES` per point and PE (default 1 GiB,
/// at least 64 iterations); `RO_AM_SIZES` (default `512,3072,65536,1048576`); `RO_AM_N` AMs per size (default 2000,
/// scaled down for large sizes); `RO_TIMEOUT_S` per wait (default 60).
///----------------------------------------------------------------
use lamellar::active_messaging::prelude::*;
use lamellar::memregion::prelude::*;
use std::sync::atomic::{Ordering, fence};
use std::time::{Duration, Instant};

fn env_list(name: &str, default: &str) -> Vec<String> {
    std::env::var(name)
        .unwrap_or_else(|_| default.to_string())
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn env_num<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[lamellar::AmData(Clone, Debug)]
struct CheckAm {
    seq: u64,
    data: Vec<u64>,
}

#[lamellar::am]
impl LamellarAM for CheckAm {
    async fn exec(&self) -> usize {
        self.data
            .iter()
            .enumerate()
            .filter(|(i, w)| **w != self.seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (*i as u64))
            .count()
    }
}

/// Volatile read of word `i` of the local part of `mr`.
fn rd(mr: &SharedMemoryRegion<u64>, i: usize) -> u64 {
    // SAFETY: `i` is in bounds (callers pass indices below `mr.len()`); the word is written by the partner's NIC
    // behind Rust's back, so it is read with a volatile load and never through a reference held across the write.
    unsafe { mr.as_ptr().expect("local region").add(i).read_volatile() }
}

fn spin_until(
    mr: &SharedMemoryRegion<u64>,
    i: usize,
    v: u64,
    tmo: Duration,
    what: &str,
    me: usize,
) {
    let t = Instant::now();
    let mut n = 0u64;
    while rd(mr, i) != v {
        n += 1;
        if n % 1024 == 0 {
            std::thread::yield_now();
            if t.elapsed() > tmo {
                panic!(
                    "RO_HANG pe {me}: {what} word {i} = {:#x}, waiting for {v:#x}",
                    rd(mr, i)
                );
            }
        }
    }
}

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let me = world.my_pe();
    let np = world.num_pes();
    assert!(np >= 2 && np % 2 == 0, "needs an even number of PEs");
    let partner = (me + np / 2) % np;
    let modes = env_list("RO_MODES", "flush,flushm,atomic,nowait,barrier,am");
    let sizes: Vec<usize> = env_list("RO_SIZES", "65536,1048576")
        .iter()
        .filter_map(|s| s.parse().ok())
        .collect();
    let am_sizes: Vec<usize> = env_list("RO_AM_SIZES", "512,3072,65536,1048576")
        .iter()
        .filter_map(|s| s.parse().ok())
        .collect();
    let bytes: usize = env_num("RO_BYTES", 1usize << 30);
    let am_n: usize = env_num("RO_AM_N", 2000);
    let tmo = Duration::from_secs(env_num("RO_TIMEOUT_S", 60));
    let maxw = sizes.iter().copied().max().unwrap_or(8) / 8;
    // [0, maxw) data written by the partner, maxw: flag written by the partner, maxw + 1: the partner's ack of my data.
    let mr: SharedMemoryRegion<u64> = world.alloc_shared_mem_region(maxw + 2).block();
    let src = world.alloc_one_sided_mem_region::<u64>(maxw);
    // SAFETY: the region is this PE's, nothing remote writes it before the first barrier.
    unsafe {
        for w in mr.as_mut_slice().iter_mut() {
            *w = 0;
        }
    }
    world.barrier();
    let mut total = 0usize;
    for (mi, mode) in modes.iter().enumerate() {
        let list = if mode == "am" { &am_sizes } else { &sizes };
        for (si, &size) in list.iter().enumerate() {
            let words = (size / 8).max(1);
            world.barrier();
            let t = Instant::now();
            let (mut viol, mut stale, mut late_us) = (0usize, 0usize, 0u128);
            let iters = if mode == "am" {
                (am_n * 65536 / size.max(65536)).max(64)
            } else {
                (bytes / size).max(64)
            };
            if mode == "am" {
                let n = iters;
                let mut hs = Vec::with_capacity(64);
                for k in 0..n {
                    let seq = ((me as u64) << 40) | ((si as u64) << 32) | k as u64;
                    let key = seq.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    let data: Vec<u64> = (0..words as u64).map(|i| key ^ i).collect();
                    hs.push(world.exec_am_pe(partner, CheckAm { seq, data }).spawn());
                    if hs.len() == 64 {
                        for bad in world.block_on(world.join_all(std::mem::take(&mut hs))) {
                            if bad > 0 {
                                viol += 1;
                                stale += bad;
                            }
                        }
                    }
                }
                for bad in world.block_on(world.join_all(hs)) {
                    if bad > 0 {
                        viol += 1;
                        stale += bad;
                    }
                }
                world.wait_all();
            } else {
                assert!(words <= maxw);
                for k in 0..iters {
                    let v = ((mi as u64 + 1) << 56) | ((si as u64 + 1) << 48) | (k as u64 + 1);
                    // SAFETY: `src` is this PE's one-sided region, not in use by an earlier put (each iteration waits for
                    // the partner's ack, and `nowait` for `wait_all`, before the next one refills it).
                    unsafe {
                        for w in src.as_mut_slice()[..words].iter_mut() {
                            *w = v;
                        }
                    }
                    let data = src.sub_region(0..words);
                    // SAFETY: the partner reads [0, words) and the flag only after this iteration's flag value, and
                    // writes back only the ack word; only this PE writes into the partner's data and flag words.
                    unsafe {
                        match mode.as_str() {
                            "flush" => {
                                mr.put_buffer(partner, 0, &data).block();
                                mr.put_unmanaged(partner, maxw, v);
                            }
                            "flushm" => {
                                mr.put_buffer(partner, 0, &data).block();
                                mr.put(partner, maxw, v).block();
                            }
                            "atomic" => {
                                mr.put_buffer(partner, 0, &data).block();
                                mr.atomic_store(partner, maxw, v).block();
                            }
                            "nowait" => {
                                mr.put_buffer_unmanaged(partner, 0, &data);
                                mr.put_unmanaged(partner, maxw, v);
                            }
                            "flagfirst" => {
                                mr.put_unmanaged(partner, maxw, v);
                                mr.put_buffer_unmanaged(partner, 0, &data);
                            }
                            "barrier" => {
                                mr.put_buffer(partner, 0, &data).block();
                                world.barrier();
                            }
                            other => panic!("unknown RO_MODES entry {other:?}"),
                        }
                    }
                    if mode != "barrier" {
                        spin_until(&mr, maxw, v, tmo, "flag", me);
                    }
                    fence(Ordering::Acquire);
                    let bad = (0..words).filter(|&i| rd(&mr, i) != v).count();
                    if bad > 0 {
                        viol += 1;
                        stale += bad;
                        let t0 = Instant::now();
                        for i in 0..words {
                            spin_until(&mr, i, v, tmo, "late data", me);
                        }
                        late_us = late_us.max(t0.elapsed().as_micros());
                    }
                    if mode == "barrier" {
                        world.barrier();
                    } else {
                        // SAFETY: the ack word of the partner's region is written only by this PE.
                        unsafe { mr.put_unmanaged(partner, maxw + 1, v) };
                        spin_until(&mr, maxw + 1, v, tmo, "ack", me);
                        if mode == "nowait" || mode == "flagfirst" {
                            world.wait_all();
                        }
                    }
                }
                world.wait_all();
            }
            total += viol;
            println!(
                "RO mode={mode} size={size} iters={iters} pe={me} violations={viol} stale_words={stale} max_late_us={late_us} secs={:.2}",
                t.elapsed().as_secs_f64()
            );
        }
    }
    world.barrier();
    // Per PE (the harness sums them): a put-and-barrier tally here would itself depend on put ordering.
    println!("RO_TOTAL pe={me} violations={total}");
    println!(
        "RO_STRESS {} pe={me}",
        if total == 0 { "ok" } else { "VIOLATION" }
    );
}
