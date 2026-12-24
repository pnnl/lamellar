/// Collective latency benchmark: world barrier, sum_all (all-reduce), gather_all (all-gather) and, with COLL_BCAST=1,
/// broadcast_from_pe on a SharedMemoryRegion<u64>. Reports avg/min/max/p50/p99 per op in microseconds (PE 0 prints).
/// Results are checked on every PE. Knobs: COLL_MAX_BYTES, COLL_ITERS_MAX, COLL_ITERS (exact iterations per size),
/// COLL_BCAST=1, COLL_DIGEST=1 (bit digests of f64 all-reduces, to compare two implementations), COLL_OPS (a comma list of
/// barrier, sum_all, gather_all, broadcast: run only those; default all of them, broadcast only with COLL_BCAST=1) and
/// COLL_SIZES (a comma list of sizes in bytes, multiples of 8; default 8 B times powers of 8 up to COLL_MAX_BYTES).
use lamellar::memregion::prelude::*;
use std::time::Instant;

fn iters_for(bytes: usize) -> usize {
    (((64 << 20) / bytes.max(64)).clamp(20, 2000)) as usize
}

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    // A/B harness knob: COLL_MAX_BYTES caps the largest sum_all/gather_all size (default 1 MiB of u64, as before)
    let max_elems = std::env::var("COLL_MAX_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map(|b| (b / 8).clamp(1, 1 << 17))
        .unwrap_or(1 << 17);
    // LF-COLL3 harness knob: COLL_OPS runs only the named ops (unset: all, as before)
    let ops = std::env::var("COLL_OPS").ok();
    let want = |op: &str| {
        ops.as_deref()
            .is_none_or(|l| l.split(',').any(|o| o.trim() == op))
    };
    let bcast =
        want("broadcast") && (ops.is_some() || std::env::var("COLL_BCAST").is_ok_and(|v| v == "1"));
    // LF-COLL3 harness knob: COLL_SIZES lists the sizes in bytes (unset: 8 B times powers of 8 up to COLL_MAX_BYTES)
    let sizes: Vec<usize> = match std::env::var("COLL_SIZES") {
        Ok(l) => l
            .split(',')
            .map(|b| {
                let b: usize = b
                    .trim()
                    .parse()
                    .expect("COLL_SIZES: a comma list of byte counts");
                assert!(
                    b >= 8 && b.is_multiple_of(8),
                    "COLL_SIZES: sizes are multiples of 8 bytes"
                );
                b / 8
            })
            .collect(),
        Err(_) => std::iter::successors(Some(1usize), |e| Some(e * 8))
            .take_while(|e| *e <= max_elems)
            .collect(),
    };
    let max_elems = sizes.iter().copied().fold(max_elems, usize::max);
    let mr: SharedMemoryRegion<u64> = world.alloc_shared_mem_region(max_elems * num_pes).block();

    let report = |name: &str, bytes: usize, t: &mut Vec<f64>| {
        let n = t.len() as f64;
        let avg = t.iter().sum::<f64>() / n;
        let min = t.iter().cloned().fold(f64::MAX, f64::min);
        let max = t.iter().cloned().fold(0.0, f64::max);
        // LF-COLL2: median and p99 as well (appended, so parsers of the first columns are unaffected)
        t.sort_by(f64::total_cmp);
        let p50 = t[t.len() / 2];
        let p99 = t[((t.len() * 99).div_ceil(100)).saturating_sub(1)];
        if my_pe == 0 {
            println!(
                "{name:<10} {bytes:>9} avg {avg:>10.2} min {min:>10.2} max {max:>10.2} p50 {p50:>10.2} p99 {p99:>10.2}"
            );
        }
    };

    world.barrier();
    if want("barrier") {
        let mut t = Vec::new();
        for _ in 0..5000 {
            let s = Instant::now();
            world.barrier();
            t.push(s.elapsed().as_secs_f64() * 1e6);
        }
        report("barrier", 0, &mut t);
    }

    for &elems in &sizes {
        let bytes = elems * 8;
        // A/B harness knob: COLL_ITERS_MAX caps the iterations per size (default: no cap, as before)
        let iters = iters_for(bytes).min(
            std::env::var("COLL_ITERS_MAX")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(usize::MAX),
        );
        // LF-COLL2 profiling knob: COLL_ITERS sets the iterations per size exactly (overrides the two above)
        let iters = std::env::var("COLL_ITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(iters);
        if want("sum_all") {
            let mut t = Vec::with_capacity(iters);
            for it in 0..iters {
                unsafe {
                    for (i, x) in mr.as_mut_slice()[..elems].iter_mut().enumerate() {
                        *x = (my_pe + i + it) as u64;
                    }
                }
                let s = Instant::now();
                let res = unsafe { mr.sum_all(0, elems).block() };
                t.push(s.elapsed().as_secs_f64() * 1e6);
                if it == 0 || it + 1 == iters {
                    let base = (num_pes * (num_pes - 1) / 2) as u64;
                    for (i, r) in res.iter().enumerate() {
                        let exp = base + (num_pes * (i + it)) as u64;
                        assert_eq!(*r, exp, "sum_all mismatch pe {my_pe} elems {elems} i {i}");
                    }
                }
            }
            report("sum_all", bytes, &mut t);
        }

        if want("gather_all") {
            let mut t = Vec::with_capacity(iters);
            for it in 0..iters {
                unsafe {
                    for (i, x) in mr.as_mut_slice()[..elems].iter_mut().enumerate() {
                        *x = (my_pe * 1_000_000 + i + it) as u64;
                    }
                }
                let s = Instant::now();
                let res = unsafe { mr.gather_all(0, elems).block() };
                t.push(s.elapsed().as_secs_f64() * 1e6);
                if it == 0 || it + 1 == iters {
                    assert_eq!(res.len(), elems * num_pes);
                    for pe in 0..num_pes {
                        for i in 0..elems {
                            let exp = (pe * 1_000_000 + i + it) as u64;
                            assert_eq!(
                                res[pe * elems + i],
                                exp,
                                "gather_all mismatch pe {my_pe} src {pe} i {i}"
                            );
                        }
                    }
                }
            }
            report("gather_all", bytes, &mut t);
        }

        // LF-COLL2: COLL_BCAST=1 adds `broadcast_from_pe` from PE 0 (off by default, so the default output is unchanged)
        if bcast {
            let mut t = Vec::with_capacity(iters);
            for it in 0..iters {
                if my_pe == 0 {
                    unsafe {
                        for (i, x) in mr.as_mut_slice()[..elems].iter_mut().enumerate() {
                            *x = (7 + i + it) as u64;
                        }
                    }
                }
                let input = if my_pe == 0 {
                    lamellar::BroadcastInput::root(0)
                } else {
                    lamellar::BroadcastInput::not_root(0)
                };
                let s = Instant::now();
                let res = unsafe { mr.broadcast_from_pe(input, elems).block() };
                t.push(s.elapsed().as_secs_f64() * 1e6);
                if (it == 0 || it + 1 == iters)
                    && let Some(res) = res
                {
                    assert_eq!(res.len(), elems);
                    for (i, r) in res.iter().enumerate() {
                        assert_eq!(
                            *r,
                            (7 + i + it) as u64,
                            "broadcast mismatch pe {my_pe} i {i}"
                        );
                    }
                }
            }
            report("broadcast", bytes, &mut t);
        }
    }
    // LF-COLL2: COLL_DIGEST=1 prints an FNV-1a digest of the bits of f64 sum_all/prod_all/max_all results (PE 0, and
    // whether every PE got the same bits), to compare the reduction order of two collective implementations bitwise
    if std::env::var("COLL_DIGEST").is_ok_and(|v| v == "1") {
        let n_max = 4099;
        let fr: SharedMemoryRegion<f64> = world.alloc_shared_mem_region(n_max).block();
        let fnv = |v: &[f64]| {
            v.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, x| {
                x.to_bits()
                    .to_le_bytes()
                    .iter()
                    .fold(h, |h, b| (h ^ *b as u64).wrapping_mul(0x100_0000_01b3))
            })
        };
        for &n in &[1usize, 7, 512, 4099] {
            for op in ["sum", "prod", "max"] {
                unsafe {
                    for (i, x) in fr.as_mut_slice()[..n].iter_mut().enumerate() {
                        let k = ((my_pe * 7919 + i * 104_729) % 1_000_003) as f64;
                        *x = match op {
                            "prod" => 1.0 + (k - 500_000.0) * 1e-9,
                            _ => k * 1e-3 + 1.0 / (i + 1 + my_pe) as f64,
                        };
                    }
                }
                let res = unsafe {
                    match op {
                        "sum" => fr.sum_all(0, n).block(),
                        "prod" => fr.prod_all(0, n).block(),
                        _ => fr.max_all(0, n).block(),
                    }
                };
                let d = fnv(&res);
                // every PE's digest, gathered through a u64 region of `num_pes` slots
                let dr: SharedMemoryRegion<u64> = world.alloc_shared_mem_region(1).block();
                unsafe { dr.as_mut_slice()[0] = d };
                let all = unsafe { dr.gather_all(0, 1).block() };
                if my_pe == 0 {
                    println!(
                        "DIGEST {op}_all f64 n={n} {d:016x} same_on_all_pes={}",
                        all.iter().all(|x| *x == d)
                    );
                }
            }
        }
    }
    world.barrier();
    if my_pe == 0 {
        println!("done");
    }
}
