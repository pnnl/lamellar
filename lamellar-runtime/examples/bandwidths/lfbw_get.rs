/// ------------Lamellar Bandwidth: concurrent inter-node gets (LF-BW1 study) -------------------------
/// The first `k` PEs of every node issue gets, all at once, from the PE with the same node-local index on the next
/// node (`(me + ppn) % num_pes`), `w` gets in flight per issuer (issued as a batch of `w`, then joined, the shape of
/// the butterfly bench's fetch), until `LFBW_BYTES` bytes or `LFBW_SECS` seconds per point. The other PEs idle in the
/// barrier. Every issuer prints one line per point:
/// `LFBW api=<a> dst=<d> k=<k> size=<bytes> w=<w> pe=<pe> node=<n> gets=<n> secs=<s> gbs=<GB/s>`.
///
/// Configuration (environment, so the launcher's arguments stay untouched):
/// - `LFBW_PPN` PEs per node (default 16); `LFBW_K` issuers per node (default `1,2,4,8,16`);
/// - `LFBW_SIZES` bytes per get (default `8,4096,65536,524288,4194304`); `LFBW_WINDOWS` (default `1,32`);
/// - `LFBW_APIS`: `arr` (`UnsafeArray::get_into_buffer_pe`, managed, joined), `mr` (`SharedMemoryRegion::
///   get_into_buffer`, managed, joined), `mru` (`get_into_buffer_unmanaged`, then `wait_all` per batch), `abuf`
///   (`UnsafeArray::get_buffer_pe`: a new `Vec` per get, which libfabric stages, LI14-PIECE1; the
///   destination setting is ignored); default `arr`;
/// - `LFBW_DSTS`: `vec` (an unregistered `Vec`, which the backends stage) or `reg` (a `OneSidedMemoryRegion`), default
///   `vec,reg`;
/// - `LFBW_BYTES` per issuer and point (default 256 MiB), `LFBW_SECS` cap per point (default 0.5), `LFBW_MIN_GETS`
///   (default 64).
///----------------------------------------------------------------
use lamellar::array::prelude::*;
use lamellar::memregion::prelude::*;
use std::time::Instant;

fn env_list(name: &str, default: &str) -> Vec<String> {
    std::env::var(name)
        .unwrap_or_else(|_| default.to_string())
        .split(',')
        .filter(|s| !s.is_empty())
        .map(|s| s.trim().to_string())
        .collect()
}

fn env_num<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

struct Pt<'a> {
    world: &'a LamellarWorld,
    arr: &'a UnsafeArray<u8>,
    smr: &'a SharedMemoryRegion<u8>,
    api: &'a str,
    partner: usize,
    size: usize,
    w: usize,
    target: usize,
    secs: f64,
    min_gets: usize,
}

/// Runs one point on an issuer; returns the backing and (gets, seconds).
fn run_point<B: AsLamellarBuffer<u8>>(
    p: &Pt<'_>,
    mut backing: B,
    mk: impl Fn(B) -> LamellarBuffer<u8, B>,
) -> (B, usize, f64) {
    let t = Instant::now();
    let mut gets = 0usize;
    loop {
        if p.api == "abuf" {
            let (size, want) = (p.size, (p.partner % 256) as u8);
            let tasks: Vec<_> = (0..p.w)
                .map(|_| {
                    // SAFETY: as below; the result is a new `Vec`.
                    let h = unsafe { p.arr.get_buffer_pe(p.partner, 0, size) };
                    p.world.spawn(async move {
                        let v = h.await;
                        assert_eq!(v.len(), size, "abuf: short result");
                        assert_eq!(v[size - 1], want, "abuf: wrong data");
                    })
                })
                .collect();
            p.world.block_on(p.world.join_all(tasks));
            gets += p.w;
            let el = t.elapsed().as_secs_f64();
            if gets >= p.min_gets && (gets * p.size >= p.target || el >= p.secs) {
                return (backing, gets, el);
            }
            continue;
        }
        let mut buf = mk(backing);
        let mut tasks = Vec::with_capacity(p.w);
        for _ in 0..p.w {
            let tail = buf.split_off(p.size);
            // SAFETY: the source range [0, size) of the partner's data is never written during the run; each
            // destination piece is exclusively this get's.
            unsafe {
                match p.api {
                    "arr" => tasks.push(p.arr.get_into_buffer_pe(p.partner, 0, buf).spawn()),
                    "mr" => tasks.push(p.smr.get_into_buffer(p.partner, 0, buf).spawn()),
                    _ => p.smr.get_into_buffer_unmanaged(p.partner, 0, buf),
                }
            }
            buf = tail;
        }
        if tasks.is_empty() {
            p.world.wait_all();
        } else {
            p.world.block_on(p.world.join_all(tasks));
        }
        backing = match buf.try_unwrap() {
            Ok(v) => v,
            Err(b) => p.world.block_on(b.async_unwrap()),
        };
        gets += p.w;
        let el = t.elapsed().as_secs_f64();
        if gets >= p.min_gets && (gets * p.size >= p.target || el >= p.secs) {
            return (backing, gets, el);
        }
    }
}

/// `dst=fresh` (LF-GET-SMALL1 round 2, a data check): every batch gets into a newly allocated, zeroed `Vec` (so a large
/// one is a new mapping, often at a recycled address) and every byte is checked; returns (gets, seconds).
fn run_fresh(p: &Pt<'_>, expected: u8) -> (usize, f64) {
    let t = Instant::now();
    let mut gets = 0usize;
    loop {
        let mut buf = LamellarBuffer::from_vec(p.world, vec![0u8; p.size * p.w]);
        let mut tasks = Vec::with_capacity(p.w);
        for _ in 0..p.w {
            let tail = buf.split_off(p.size);
            // SAFETY: as in `run_point`.
            unsafe { tasks.push(p.arr.get_into_buffer_pe(p.partner, 0, buf).spawn()) };
            buf = tail;
        }
        p.world.block_on(p.world.join_all(tasks));
        let v = match buf.try_unwrap() {
            Ok(v) => v,
            Err(b) => p.world.block_on(b.async_unwrap()),
        };
        let bad = v.iter().filter(|&&x| x != expected).count();
        assert_eq!(
            bad,
            0,
            "fresh destination: {bad} of {} bytes wrong",
            v.len()
        );
        drop(v);
        gets += p.w;
        let el = t.elapsed().as_secs_f64();
        if gets >= p.min_gets && (gets * p.size >= p.target || el >= p.secs) {
            return (gets, el);
        }
    }
}

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let me = world.my_pe();
    let np = world.num_pes();
    let ppn: usize = env_num("LFBW_PPN", 16);
    let ks: Vec<usize> = env_list("LFBW_K", "1,2,4,8,16")
        .iter()
        .filter_map(|s| s.parse().ok())
        .collect();
    let sizes: Vec<usize> = env_list("LFBW_SIZES", "8,4096,65536,524288,4194304")
        .iter()
        .filter_map(|s| s.parse().ok())
        .collect();
    let windows: Vec<usize> = env_list("LFBW_WINDOWS", "1,32")
        .iter()
        .filter_map(|s| s.parse().ok())
        .collect();
    let apis = env_list("LFBW_APIS", "arr");
    let dsts = env_list("LFBW_DSTS", "vec,reg");
    let target: usize = env_num("LFBW_BYTES", 256usize << 20);
    let secs: f64 = env_num("LFBW_SECS", 0.5);
    let min_gets: usize = env_num("LFBW_MIN_GETS", 64);
    assert!(
        np >= 2 * ppn && np % ppn == 0,
        "needs at least 2 nodes of {ppn} PEs"
    );
    let maxs = *sizes.iter().max().unwrap();
    let maxw = *windows.iter().max().unwrap();
    let partner = (me + ppn) % np;
    let local = me % ppn;
    let node = me / ppn;

    let arr = UnsafeArray::<u8>::new(&world, maxs * np, Distribution::Block).block();
    let smr = world.alloc_shared_mem_region::<u8>(maxs).block();
    unsafe {
        arr.mut_local_data().fill(me as u8);
        smr.as_mut_slice().fill(me as u8);
    }
    let mut vec_dst: Vec<u8> = vec![0u8; maxs * maxw];
    let mut reg_dst = world.alloc_one_sided_mem_region::<u8>(maxs * maxw);
    unsafe { reg_dst.as_mut_slice().fill(0) };
    world.barrier();
    // warm-up: connect every pair used below
    for api in ["arr", "mr"] {
        let p = Pt {
            world: &world,
            arr: &arr,
            smr: &smr,
            api,
            partner,
            size: 8,
            w: 4,
            target: 0,
            secs: 0.0,
            min_gets: 4,
        };
        vec_dst = run_point(&p, vec_dst, |v| LamellarBuffer::from_vec(&world, v)).0;
    }
    world.barrier();
    if me == 0 {
        println!(
            "LFBW_START np={np} ppn={ppn} ks={ks:?} sizes={sizes:?} windows={windows:?} apis={apis:?} dsts={dsts:?} \
             bytes={target} secs={secs} backend={}",
            std::env::var("LAMELLAR_BACKEND").unwrap_or_default()
        );
    }
    for api in &apis {
        for dst in &dsts {
            for &w in &windows {
                for &size in &sizes {
                    for &k in &ks {
                        world.barrier();
                        if local < k {
                            let p = Pt {
                                world: &world,
                                arr: &arr,
                                smr: &smr,
                                api,
                                partner,
                                size,
                                w,
                                target,
                                secs,
                                min_gets,
                            };
                            let (gets, el) = if dst == "fresh" {
                                run_fresh(&p, (partner % 256) as u8)
                            } else if dst == "reg" {
                                let (b, g, e) = run_point(&p, reg_dst, |m| unsafe {
                                    LamellarBuffer::from_one_sided_memory_region(m)
                                });
                                reg_dst = b;
                                (g, e)
                            } else {
                                let (b, g, e) =
                                    run_point(&p, vec_dst, |v| LamellarBuffer::from_vec(&world, v));
                                vec_dst = b;
                                (g, e)
                            };
                            // `fresh` and `abuf` check their own results
                            let last = if dst == "fresh" || api == "abuf" {
                                (partner % 256) as u8
                            } else if dst == "reg" {
                                unsafe { reg_dst.as_slice()[size - 1] }
                            } else {
                                vec_dst[size - 1]
                            };
                            assert_eq!(last as usize, partner % 256, "wrong data");
                            println!(
                                "LFBW api={api} dst={dst} k={k} size={size} w={w} pe={me} node={node} gets={gets} \
                                 secs={el:.6} gbs={:.4}",
                                (gets * size) as f64 / el / 1e9
                            );
                        }
                        world.barrier();
                    }
                }
            }
        }
    }
    world.barrier();
    if me == 0 {
        println!("LFBW_DONE");
    }
}
