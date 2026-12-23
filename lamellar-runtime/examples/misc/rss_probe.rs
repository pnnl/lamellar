//! UCX-THREAD-MEM1: where a PE's resident memory goes. Builds the world, reports the PE's memory, runs a short RDMA
//! phase that reaches every PE from several tasks at once (so every UCX worker and endpoint is in use), and reports
//! again. One `RSSPROBE` line per PE and phase:
//!
//! `RSSPROBE pe=<pe> phase=<build|traffic> rss_kb= hwm_kb= anon_kb= ib_kb= shm_kb= file_kb= stack_kb= threads=`
//!
//! where `ib` is mappings of `/dev/infiniband/*` (NIC doorbell and queue pages), `shm` shared-memory files and SysV
//! segments (`/dev/shm`, `SYSV*`, deleted `ucx_*` files), `file` other file-backed pages (libraries), `anon` the rest
//! (heap, `mmap`'d pools, thread stacks besides the main one). With `RSSPROBE_TOP=<n>` PE 0 also prints its `n` largest
//! mappings by RSS (`RSSPROBE_MAP` lines), and with `RSSPROBE_HOLD=<s>` every PE sleeps `s` seconds after the build
//! phase so its memory can be sampled from outside.
//!
//! `./rss_probe -- --pes 2` (or under srun); no arguments.

use std::time::Instant;

use lamellar::active_messaging::prelude::*;
use lamellar::memregion::prelude::*;

#[derive(Default, Clone, Copy)]
struct Usage {
    anon: u64,
    ib: u64,
    shm: u64,
    file: u64,
    stack: u64,
}

fn status_kb(key: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with(key))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

/// Sum the `Rss:` of each mapping in `/proc/self/smaps` by kind; also returns every mapping as (rss kB, size kB, name).
fn smaps() -> (Usage, Vec<(u64, u64, String)>) {
    let text = std::fs::read_to_string("/proc/self/smaps").unwrap_or_default();
    let mut u = Usage::default();
    let mut maps = Vec::new();
    let mut name = String::new();
    let mut size = 0u64;
    for line in text.lines() {
        let first = line.split_whitespace().next().unwrap_or("");
        if first.contains('-')
            && first.chars().next().is_some_and(|c| c.is_ascii_hexdigit())
            && !first.ends_with(':')
        {
            let mut parts = first.split('-');
            let lo = u64::from_str_radix(parts.next().unwrap_or("0"), 16).unwrap_or(0);
            let hi = u64::from_str_radix(parts.next().unwrap_or("0"), 16).unwrap_or(0);
            size = (hi - lo) / 1024;
            name = line
                .split_whitespace()
                .skip(5)
                .collect::<Vec<_>>()
                .join(" ");
        } else if let Some(v) = line.strip_prefix("Rss:") {
            let kb: u64 = v.trim().trim_end_matches("kB").trim().parse().unwrap_or(0);
            if name.starts_with("/dev/infiniband") {
                u.ib += kb;
            } else if name.starts_with("/dev/shm")
                || name.starts_with("/SYSV")
                || name.contains("ucx_")
                || name.contains("(deleted)")
            {
                u.shm += kb;
            } else if name.starts_with("[stack") {
                u.stack += kb;
            } else if name.starts_with('/') {
                u.file += kb;
            } else {
                u.anon += kb;
            }
            maps.push((kb, size, name.clone()));
        }
    }
    (u, maps)
}

fn report(pe: usize, phase: &str, top: usize) {
    let (u, mut maps) = smaps();
    let threads = status_kb("Threads:");
    println!(
        "RSSPROBE pe={pe} phase={phase} rss_kb={} hwm_kb={} anon_kb={} ib_kb={} shm_kb={} file_kb={} stack_kb={} threads={threads}",
        status_kb("VmRSS:"),
        status_kb("VmHWM:"),
        u.anon,
        u.ib,
        u.shm,
        u.file,
        u.stack
    );
    if pe == 0 && top > 0 {
        maps.sort_by(|a, b| b.0.cmp(&a.0));
        for (rss, size, name) in maps.iter().take(top) {
            println!(
                "RSSPROBE_MAP phase={phase} rss_kb={rss} size_kb={size} name={}",
                if name.is_empty() { "[anon]" } else { name }
            );
        }
    }
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let top = std::env::var("RSSPROBE_TOP")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    world.barrier();
    report(my_pe, "build", top);
    if let Some(s) = std::env::var("RSSPROBE_HOLD")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        std::thread::sleep(std::time::Duration::from_secs(s));
    }
    world.barrier();

    const LEN: usize = 1 << 14;
    let region = world.alloc_shared_mem_region::<u64>(LEN).block();
    world.barrier();
    let t = Instant::now();
    let tasks = (0..2 * world.num_threads_per_pe().max(1))
        .map(|k| {
            let region = region.clone();
            world.spawn(async move {
                let mut sum = 0u64;
                for round in 0..4 {
                    for i in 0..num_pes {
                        let pe = (my_pe + i + k) % num_pes;
                        let idx = (k * 64 + round) % LEN;
                        unsafe { region.put(pe, idx, (k + round) as u64) }.await;
                        sum = sum.wrapping_add(unsafe { region.get(pe, idx) }.await);
                        sum = sum.wrapping_add(
                            unsafe { region.atomic_fetch_add(pe, LEN - 1 - k, 1) }.await,
                        );
                    }
                }
                sum
            })
        })
        .collect::<Vec<_>>();
    let _ = world.block_on_all(tasks);
    world.barrier();
    if my_pe == 0 {
        println!("RSSPROBE_TRAFFIC secs={:.3}", t.elapsed().as_secs_f64());
    }
    report(my_pe, "traffic", top);
    drop(region);
    world.barrier();
}
