/// ------------Lamellar Test: collective futures dropped while in flight (LF-COLLDROP1) -------------------
/// Every SharedMemoryRegion collective is issued by polling its future once and the future is then dropped, while the
/// collective is (usually) still in flight. The backend must keep the collective's buffers alive until it completes:
/// freeing them lets the provider write into freed memory.
///
/// Each iteration:
/// 1. issue the collective under test and drop its future after one poll; on every PE ("all") or on PE 0 only, the
///    other PEs completing the same collective with `.block()` ("pe0");
/// 2. fill a few fresh heap vectors of the sizes the dropped future's buffers had with a poison pattern: the allocator
///    hands out the chunks just freed, so a buffer freed too early is now a poison vector;
/// 3. run a blocking `sum_all` and `gather_all` and check their results (the collective accounting is intact), then an
///    awaited `sum_all`, which returns only once every collective issued so far, the dropped one included, has
///    completed;
/// 4. check that the poison vectors are untouched: a late write by the provider into a freed buffer shows up here.
///
/// Run it with `LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT=fence` (default) and `=own` to cover both blocking waits.
///
/// usage: coll_inflight_drop_test [iters] [lens] [timeout_s] [ops]
///   iters: iterations per collective and length (default 200); lens: comma-separated element counts per PE, each
///   rounded up to a multiple of the number of PEs (default 1,1024,32768); timeout_s: watchdog (default 600); ops:
///   comma-separated collectives to run (default all). Only the collectives the backend runs natively may be given:
///   dropping a put/get ("Manual") collective part-way is a documented error (H-14) that panics every later one. On
///   libfabric, broadcasts, larger all-gathers on teams of up to 128 PEs and all-reduces from 16 KiB per PE run as
///   Manual by default (LF-COLL2, LF-COLL3): set `LAMELLAR_LIBFABRIC_COLL_MANUAL=none` to keep them on the provider.
/// Each PE prints one PASS/FAIL line per collective and a summary; the process exits non-zero on any failure.
/// -----------------------------------------------------------------------------------------------
use lamellar::memregion::prelude::*;
use lamellar::{BroadcastInput, RootOrLamellarBuffer, RootSrcOrLamellarBuffer, ScatterInput};
use std::future::Future;
use std::task::{Context, Waker};
use std::time::Duration;

const POISON: u64 = 0xDEAD_BEEF_0BAD_F00D;
const POISON_COPIES: usize = 4;

/// Polls `f` once (which issues the collective) and drops it. True when it was still pending, i.e. dropped in flight.
fn poll_once_then_drop<F: Future>(f: F) -> bool {
    let mut f = Box::pin(f);
    let mut cx = Context::from_waker(Waker::noop());
    let pending = f.as_mut().poll(&mut cx).is_pending();
    drop(f);
    pending
}

fn poison(sizes: &[usize]) -> Vec<Vec<u64>> {
    let mut v = Vec::new();
    for &s in sizes {
        for _ in 0..POISON_COPIES {
            v.push(vec![POISON; s.max(1)]);
        }
    }
    v
}

fn poison_intact(p: &[Vec<u64>]) -> bool {
    p.iter().all(|v| v.iter().all(|&e| e == POISON))
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let iters: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(200);
    let lens_arg = args
        .get(2)
        .cloned()
        .unwrap_or_else(|| "1,1024,32768".to_string());
    let timeout: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(600);
    let only: Option<Vec<String>> = args
        .get(4)
        .filter(|s| s.as_str() != "all")
        .map(|s| s.split(',').map(|o| o.trim().to_string()).collect());
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(timeout));
        println!("coll_inflight_drop_test: FAIL: timed out after {timeout} s");
        std::process::exit(2);
    });

    let world = lamellar::LamellarWorldBuilder::new().build();
    let num_pes = world.num_pes();
    let my_pe = world.my_pe();
    let root = 1 % num_pes;
    let mode =
        std::env::var("LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT").unwrap_or_else(|_| "fence".into());
    let lens: Vec<usize> = lens_arg
        .split(',')
        .filter_map(|s| s.trim().parse::<usize>().ok())
        .map(|l| l.max(1).div_ceil(num_pes) * num_pes)
        .collect();
    let max_len = *lens.iter().max().expect("no lengths");
    let n = max_len * num_pes;

    // element i of PE p is (i % 7 + 1) * (p + 1); it is never written during the test
    let value = |i: usize, pe: usize| ((i % 7 + 1) * (pe + 1)) as u64;
    let region: SharedMemoryRegion<u64> = world.alloc_shared_mem_region(n).block();
    unsafe {
        for (i, e) in region.as_mut_slice().iter_mut().enumerate() {
            *e = value(i, my_pe);
        }
    }
    world.barrier();
    let pe_sum = (num_pes * (num_pes + 1) / 2) as u64;

    let mut all_ok = true;
    let mut total_inflight = 0usize;
    let mut total_drops = 0usize;
    let ops = [
        "sum_all",
        "sum_all_into_buffer",
        "sum_all_in_place",
        "sum_at_pe",
        "sum_at_pe_into_buffer",
        "gather_all",
        "gather_all_into_buffer",
        "gather_at_pe",
        "gather_at_pe_into_buffer",
        "broadcast_all",
        "broadcast_all_into_buffer",
        "broadcast_from_pe",
        "broadcast_from_pe_into_buffer",
        "scatter_from_pe",
        "scatter_from_pe_into_buffer",
        "sum_scatter",
        "sum_scatter_into_buffer",
    ];
    for op in ops {
        if only.as_ref().is_some_and(|o| !o.iter().any(|x| x == op)) {
            continue;
        }
        let mut errors: Vec<String> = Vec::new();
        let mut inflight = 0usize;
        let mut drops = 0usize;
        for &len in &lens {
            let share = len / num_pes;
            let vbuf = |size: usize| LamellarBuffer::from_vec(&world, vec![0u64; size]);
            for it in 0..iters {
                // the first half of the iterations every PE drops the future, the second half only PE 0 does
                let drop_here = it < iters / 2 || my_pe == 0;
                // SAFETY (every collective below): every PE issues the same collectives in the same order, the
                // region is only read, and each output is a buffer of the size the collective needs.
                macro_rules! run {
                    ($fut:expr) => {{
                        let f = unsafe { $fut };
                        if drop_here {
                            drops += 1;
                            if poll_once_then_drop(f) {
                                inflight += 1;
                            }
                        } else {
                            let _ = f.block();
                        }
                    }};
                }
                let bcast = || {
                    if my_pe == root {
                        BroadcastInput::root(0)
                    } else {
                        BroadcastInput::not_root(root)
                    }
                };
                let scat = || {
                    if my_pe == root {
                        ScatterInput::root(0)
                    } else {
                        ScatterInput::not_root(root)
                    }
                };
                let at_root = |size: usize| {
                    if my_pe == root {
                        RootOrLamellarBuffer::Root(vbuf(size))
                    } else {
                        RootOrLamellarBuffer::NotRoot(root)
                    }
                };
                // the sizes of the buffers the dropped future owned
                let sizes: Vec<usize> = match op {
                    "sum_all" => {
                        run!(region.sum_all(0, len));
                        vec![len]
                    }
                    "sum_all_into_buffer" => {
                        run!(region.sum_all_into_buffer(0, len, vbuf(len)));
                        vec![len]
                    }
                    "sum_all_in_place" => {
                        let b = LamellarBuffer::from_vec(
                            &world,
                            (0..len).map(|i| value(i, my_pe)).collect(),
                        );
                        run!(region.sum_all_in_place(b));
                        vec![len]
                    }
                    "sum_at_pe" => {
                        run!(region.sum_at_pe(0, len, root));
                        vec![len]
                    }
                    "sum_at_pe_into_buffer" => {
                        run!(region.sum_at_pe_into_buffer(0, len, at_root(len)));
                        vec![len]
                    }
                    "gather_all" => {
                        run!(region.gather_all(0, len));
                        vec![len * num_pes]
                    }
                    "gather_all_into_buffer" => {
                        run!(region.gather_all_into_buffer(0, len, vbuf(len * num_pes)));
                        vec![len * num_pes]
                    }
                    "gather_at_pe" => {
                        run!(region.gather_at_pe(0, len, root));
                        vec![len * num_pes]
                    }
                    "gather_at_pe_into_buffer" => {
                        run!(region.gather_at_pe_into_buffer(0, len, at_root(len * num_pes)));
                        vec![len * num_pes]
                    }
                    "broadcast_all" => {
                        run!(region.broadcast_all(0, len));
                        vec![len * num_pes]
                    }
                    "broadcast_all_into_buffer" => {
                        run!(region.broadcast_all_into_buffer(0, len, vbuf(len * num_pes)));
                        vec![len * num_pes]
                    }
                    "broadcast_from_pe" => {
                        run!(region.broadcast_from_pe(bcast(), len));
                        vec![len]
                    }
                    "broadcast_from_pe_into_buffer" => {
                        let target = if my_pe == root {
                            RootSrcOrLamellarBuffer::Root(0)
                        } else {
                            RootSrcOrLamellarBuffer::NotRoot(vbuf(len), root)
                        };
                        run!(region.broadcast_from_pe_into_buffer(target, len));
                        vec![len]
                    }
                    "scatter_from_pe" => {
                        run!(region.scatter_from_pe(scat(), len));
                        vec![len]
                    }
                    "scatter_from_pe_into_buffer" => {
                        run!(region.scatter_from_pe_into_buffer(vbuf(len), scat(), len));
                        vec![len]
                    }
                    "sum_scatter" => {
                        run!(region.sum_scatter(0, len));
                        vec![share]
                    }
                    "sum_scatter_into_buffer" => {
                        run!(region.sum_scatter_into_buffer(0, len, vbuf(share)));
                        vec![share]
                    }
                    _ => unreachable!(),
                };
                let poisoned = if drop_here {
                    poison(&sizes)
                } else {
                    Vec::new()
                };

                // later collectives still match and give the right results, in either blocking wait mode
                let small = num_pes.min(len);
                let sum = unsafe { region.sum_all(0, small) }.block();
                let want: Vec<u64> = (0..small).map(|j| (j as u64 % 7 + 1) * pe_sum).collect();
                if sum != want {
                    errors.push(format!(
                        "len {len} it {it}: sum_all after the drop = {sum:?}, want {want:?}"
                    ));
                }
                let gathered = unsafe { region.gather_all(0, small) }.block();
                let want: Vec<u64> = (0..num_pes)
                    .flat_map(|p| (0..small).map(move |j| value(j, p)))
                    .collect();
                if gathered != want {
                    errors.push(format!(
                        "len {len} it {it}: gather_all after the drop = {gathered:?}"
                    ));
                }
                // an awaited collective is ready only once every collective issued before it has completed
                let awaited = world.block_on(unsafe { region.sum_all(0, 1) });
                if awaited != vec![pe_sum] {
                    errors.push(format!("len {len} it {it}: awaited sum_all = {awaited:?}"));
                }
                if !poison_intact(&poisoned) {
                    errors.push(format!(
                        "len {len} it {it}: a poison vector was overwritten: the dropped {op} wrote into freed memory"
                    ));
                }
                if errors.len() > 5 {
                    break;
                }
            }
        }
        world.wait_all();
        world.barrier();
        total_inflight += inflight;
        total_drops += drops;
        if errors.is_empty() {
            println!(
                "PE {my_pe}: coll_inflight_drop_test {op} mode={mode}: PASS ({drops} dropped, {inflight} still in flight)"
            );
        } else {
            all_ok = false;
            println!(
                "PE {my_pe}: coll_inflight_drop_test {op} mode={mode}: FAIL: {}",
                errors.join("; ")
            );
        }
    }
    world.barrier();
    println!(
        "PE {my_pe}: coll_inflight_drop_test summary mode={mode} lens={lens:?} iters={iters}: {} ({total_drops} dropped, {total_inflight} in flight)",
        if all_ok { "PASS" } else { "FAIL" }
    );
    drop(region);
    drop(world);
    if !all_ok {
        std::process::exit(1);
    }
}
