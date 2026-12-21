//! LI-14: peak resident memory and time of one large multi-PE get on PE 0, by `get_buffer` or by
//! `blocking_get_into_buffer` into a `Vec` (an unregistered destination).
//!
//! Usage: `large_get_rss <mode> [total_mib] [reps] [range]`
//!   mode:      `get_buffer` | `get_into`
//!   total_mib: size of the block-distributed `UnsafeArray<u64>` (default 1024)
//!   reps:      gets after the first, for the time (default 5)
//!   range:     `full` (the whole array: PE 0's own part plus the others') or `remote` (every PE's part but PE 0's)
//!
//! Before each get PE 0 resets its peak RSS (writes 5 to /proc/self/clear_refs) and records VmRSS; after it, VmHWM. The
//! line `LI14 ...` reports the peak above the start (`peak_mib`), what stayed resident (`kept_mib`) and the bandwidth.
//! Run one mode per process: the first get's peak is the transient memory (staging blocks, once touched, stay resident).
use lamellar::array::prelude::*;
use lamellar::memregion::prelude::*;
use std::time::Instant;

fn status_kib(key: &str) -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    s.lines()
        .find(|l| l.starts_with(key))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

fn reset_peak() -> bool {
    std::fs::write("/proc/self/clear_refs", "5").is_ok()
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).cloned().unwrap_or_else(|| "get_into".into());
    let total_mib: usize = args.get(2).and_then(|a| a.parse().ok()).unwrap_or(1024);
    let reps: usize = args.get(3).and_then(|a| a.parse().ok()).unwrap_or(5);
    let range = args.get(4).cloned().unwrap_or_else(|| "full".into());
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let len = (total_mib << 20) / 8 / num_pes * num_pes;
    let array: UnsafeArray<u64> = UnsafeArray::new(&world, len, Distribution::Block).block();
    unsafe {
        array
            .dist_iter_mut()
            .enumerate()
            .for_each(|(i, x)| *x = i as u64)
            .block();
    }
    array.barrier();
    let (start, n) = match range.as_str() {
        "remote" => (len / num_pes, len - len / num_pes),
        _ => (0, len),
    };
    let bytes = (n * 8) as f64;
    if my_pe == 0 {
        // the destination of `get_into`, touched before the measurement
        let mut dst: Option<Vec<u64>> = (mode == "get_into").then(|| vec![u64::MAX; n]);
        for rep in 0..=reps {
            let ok_reset = reset_peak();
            let rss0 = status_kib("VmRSS:");
            let t = Instant::now();
            let data = match mode.as_str() {
                "get_buffer" => unsafe { array.blocking_get_buffer(start, n) },
                _ => {
                    let mut buf = LamellarBuffer::from_vec(&world, dst.take().unwrap_or_default());
                    let h = buf.split_off(0);
                    unsafe { array.blocking_get_into_buffer(start, h) };
                    buf.try_unwrap().expect("sole handle")
                }
            };
            let secs = t.elapsed().as_secs_f64();
            let hwm = status_kib("VmHWM:");
            let rss1 = status_kib("VmRSS:");
            let wrong = data
                .iter()
                .enumerate()
                .filter(|(i, v)| **v != (start + i) as u64)
                .count();
            println!(
                "LI14 mode={mode} range={range} pes={num_pes} mib={:.0} rep={rep} peak_mib={:.1} kept_mib={:.1} \
                 secs={secs:.4} gbs={:.3} wrong={wrong} reset={ok_reset} rss0_mib={:.1}",
                bytes / (1 << 20) as f64,
                (hwm.saturating_sub(rss0)) as f64 / 1024.0,
                rss1.saturating_sub(rss0) as f64 / 1024.0,
                bytes / secs / 1e9,
                rss0 as f64 / 1024.0,
            );
            if mode == "get_into" {
                dst = Some(data);
            } else {
                drop(data);
            }
        }
    }
    array.barrier();
}
