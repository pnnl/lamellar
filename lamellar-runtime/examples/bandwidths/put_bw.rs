/// ------------Lamellar Bandwidth: RDMA Put  -------------------------
/// Test the bandwidth between two PEs using an RDMA Put of N bytes
/// from a local array into a remote PE.
/// --------------------------------------------------------------------
use lamellar::memregion::prelude::*;
use std::time::Instant;

const ARRAY_LEN: usize = 2 * 1024 * 1024 * 1024;

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let array = world.alloc_shared_mem_region::<u8>(ARRAY_LEN).block();
    let data = world.alloc_one_sided_mem_region::<u8>(ARRAY_LEN);
    unsafe {
        for i in data.as_mut_slice() {
            *i = my_pe as u8;
        }
        for i in array.as_mut_slice() {
            *i = 255 as u8;
        }
    }

    world.barrier();
    let s = Instant::now();
    world.barrier();
    let b = s.elapsed().as_secs_f64();
    println!("Barrier latency: {:?}s {:?}us", b, b * 1_000_000 as f64);

    if my_pe == 0 {
        println!("==================Bandwidth test===========================");
    }
    let mut bws = vec![];
    // The per-put clock reads serialize the CPU and dominate small-put loops; PUT_NO_SUBTIME=1 skips them (the second time in each result line then reads 0).
    let sub_timing = std::env::var_os("PUT_NO_SUBTIME").is_none();
    // PUT_SIZE=<bytes> [PUT_ROUNDS=<n>] repeats one size instead of sweeping 1 B..512 MiB (and skips the array reset), for profiling.
    let fixed_size: Option<u64> = std::env::var("PUT_SIZE").ok().and_then(|v| v.parse().ok());
    let rounds: u32 = match fixed_size {
        Some(_) => std::env::var("PUT_ROUNDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(20),
        None => 30,
    };
    let check = std::env::var_os("PUT_NO_CHECK").is_none();
    let mut checked = 0u32;
    // number of puts PE 0 issues in a round (the receiver does not see PE 0's `cnt`)
    let cnt_rx = |exp: u32, num_bytes: u64| (2_usize.pow(exp)).div_ceil(num_bytes as usize);
    for i in 0..rounds {
        let num_bytes = fixed_size.unwrap_or(2_u64.pow(i));
        let mut sum = 0;
        let mut cnt = 0;
        let mut exp = 20;
        if num_bytes <= 2048 {
            exp = 18
                + if fixed_size.is_some() {
                    num_bytes.ilog2()
                } else {
                    i
                };
        } else if num_bytes >= 4096 {
            exp = 30;
        }
        let timer = Instant::now();
        let mut sub_time = 0f64;
        if my_pe == 0 {
            for j in (0..2_u64.pow(exp) as usize).step_by(num_bytes as usize) {
                let sub_timer = sub_timing.then(Instant::now);
                unsafe {
                    let _ = array.put_buffer_unmanaged(
                        num_pes - 1,
                        j,
                        data.sub_region(..num_bytes as usize),
                    );
                }

                // println!("j: {:?}",j);
                // unsafe { array.put_slice(num_pes - 1, j, &data[..num_bytes as usize]) };
                if let Some(t) = sub_timer {
                    sub_time += t.elapsed().as_secs_f64();
                }
                sum += num_bytes * 1 as u64;
                cnt += 1;
            }
            println!("issue time: {:?}", timer.elapsed());
            array.wait_all();
        }
        world.barrier();
        let cur_t = timer.elapsed().as_secs_f64();
        // Receiver-side arrival check (T-26), after the timer is read so the timing is unaffected: every byte PE 0 put
        // this round must now hold PE 0's value (0); the array was reset to 255 after the previous round. The barrier
        // above follows PE 0's wait_all, so the puts are complete. PUT_NO_CHECK=1 skips it (profiling).
        if check && my_pe == num_pes - 1 {
            let array_slice = unsafe { array.as_slice() };
            let mut missing = 0usize;
            let mut first = None;
            for j in (0..2_u64.pow(exp) as usize).step_by(num_bytes as usize) {
                let put = &array_slice[j..j + num_bytes as usize];
                if let Some(k) = put.iter().position(|&b| b != 0) {
                    first.get_or_insert(j + k);
                    missing += put.iter().filter(|&&b| b != 0).count();
                }
            }
            if let Some(at) = first {
                panic!(
                    "put_bw: {missing} of {sum_rx} bytes of the {num_bytes}-byte puts did not arrive (first at offset {at}, value {})",
                    array_slice[at],
                    sum_rx = cnt_rx(exp, num_bytes) * num_bytes as usize,
                );
            }
            checked += 1;
        }
        if my_pe == 0 {
            println!(
                "tx_size: {:?}B num_tx: {:?} num_bytes: {:?}MB time: {:?} ({:?}) throughput (avg): {:?}MB/s (cuml): {:?}MB/s latency: {:?}us",
                num_bytes, //transfer size
                cnt,       //num transfers
                sum as f64 / 1048576.0,
                cur_t, //transfer time
                sub_time,
                (sum as f64 / 1048576.0) / cur_t, // throughput of user payload
                ((sum * (num_pes - 1) as u64) as f64 / 1048576.0) / cur_t,
                (cur_t / cnt as f64) * 1_000_000 as f64,
            );
        }
        bws.push((sum as f64 / 1048576.0) / cur_t);
        if fixed_size.is_none() {
            unsafe {
                for i in array.as_mut_slice() {
                    *i = 255 as u8;
                }
            };
        }
        world.barrier();
    }
    if check && my_pe == num_pes - 1 {
        println!("put_bw arrival check ok: {checked} of {rounds} rounds");
    }
    if my_pe == 0 {
        println!(
            "bandwidths: {}",
            bws.iter()
                .fold(String::new(), |acc, &num| acc + &num.to_string() + ", ")
        );
    }
    world.barrier();
}
