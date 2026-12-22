/// ------------Lamellar check: the PMI layer frees what it allocates -------------------
/// Loops the `pmi` crate's `get` and `put` (no Lamellar world: this program opens its own PMI session) and checks that the
/// process's heap stays bounded. Each PE publishes one value, then gets every PE's value `GETS` times and re-puts its own
/// value `PUTS` times. Before the loops, and after each, it reads the C heap in use (glibc `mallinfo`, which also counts
/// the PMI library's own allocations) and `VmRSS`. It prints one line per PE:
///   `PMI_LEAK pe=<p> n=<N> backend=<..> gets=<g> get_bytes_per_op=<b> puts=<u> put_bytes_per_op=<b> limits=<g>/<p> rss_kb=<a>-><b>-><c> ok=<bool>`
/// and exits with status 1 on any PE whose heap grew by more than the limit per operation.
///
/// Limits: `LIMIT` bytes per get and per put (default 16; the smallest leak fixed in PMI-LEAK1 is a key string, a 32-byte
/// chunk), plus what the process-manager library itself keeps, measured with every allocation of this crate freed:
/// - a PMIx get: one value-sized allocation (allowed: `2 * VALUE_LEN + 128` bytes; measured 961 B/op, OpenPMIx 6 client);
/// - a put, any backend: the library's per-put/commit/fence bookkeeping (allowed: 128 bytes; measured 56-79 B/op on
///   PMIx and 57 B/op on Slurm's PMI-2 at 16 PEs, 8-13 B/op on PMIx at 32 PEs).
/// Before the fix a PMIx get leaked about three value-sized allocations (2864 B/op here) and a PMIx put one (1060 B/op);
/// a PMI-2 get leaked its key (32 B/op), which the get limit catches. A PMI-2 put's key leak (30 B/op) is within the put
/// allowance, so this check does not catch that one.
///
/// The value is 448 bytes, so that its hex encoding fits PMI-2's 1024-byte value limit.
/// Run it under the self-launcher (prterun, PMIx) or `srun --mpi=pmi2`. Arguments (all optional): `GETS PUTS LIMIT`.
/// --------------------------------------------------------------------
use pmi::pmi::{Pmi, PmiBuilder};

const VALUE_LEN: usize = 448;

/// C heap in use in bytes: the arenas' allocated chunks plus the mmapped blocks. `None` where glibc's mallinfo is not
/// available.
fn heap_in_use() -> Option<usize> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: mallinfo takes no arguments and returns a plain struct of counters.
        let mi = unsafe { libc::mallinfo() };
        // The counters are C ints (they wrap above 2 GiB); this program's heap stays far below that.
        Some(mi.uordblks as u32 as usize + mi.hblkhd as u32 as usize)
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        None
    }
}

fn rss_kb() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
        })
        .unwrap_or(0)
}

fn value_of(pe: usize) -> Vec<u8> {
    (0..VALUE_LEN)
        .map(|i| (i.wrapping_mul(31) ^ pe) as u8)
        .collect()
}

fn per_op(before: Option<usize>, after: Option<usize>, ops: usize) -> Option<f64> {
    match (before, after) {
        (Some(b), Some(a)) if ops > 0 => Some((a as f64 - b as f64) / ops as f64),
        _ => None,
    }
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let gets: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(200);
    let puts: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(100);
    let limit: f64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(16.0);

    let backend = pmi::pmi::Backend::detect();
    // what the PMI library itself keeps per call (see the header)
    let get_limit = if format!("{backend:?}") == "Pmix" {
        limit + (2 * VALUE_LEN + 128) as f64
    } else {
        limit
    };
    let put_limit = limit + 128.0;
    let pmi = PmiBuilder::init().expect("could not open a PMI session");
    let me = pmi.rank();
    let n = pmi.ranks().len();
    let mine = value_of(me);

    pmi.put("leakchk", &mine).expect("put");
    pmi.exchange().expect("exchange");
    // warm-up: the first get of a peer's value fills the PMI library's local cache, which is not a leak
    for _ in 0..2 {
        for pe in 0..n {
            assert_eq!(pmi.get("leakchk", &pe).expect("get"), value_of(pe));
        }
    }

    let (h0, r0) = (heap_in_use(), rss_kb());
    for _ in 0..gets {
        for pe in 0..n {
            let v = pmi.get("leakchk", &pe).expect("get");
            assert_eq!(
                v.len(),
                VALUE_LEN,
                "value from PE {pe} has the wrong length"
            );
        }
    }
    let (h1, r1) = (heap_in_use(), rss_kb());
    // the same key and value every time, so the store itself does not grow
    for _ in 0..puts {
        pmi.put("leakchk", &mine).expect("put");
    }
    pmi.barrier(false).expect("barrier");
    let (h2, r2) = (heap_in_use(), rss_kb());

    let get_ops = gets * n;
    let g = per_op(h0, h1, get_ops);
    let p = per_op(h1, h2, puts);
    let ok = g.is_none_or(|g| g <= get_limit) && p.is_none_or(|p| p <= put_limit);
    let fmt = |x: Option<f64>| x.map_or("na".to_string(), |x| format!("{x:.1}"));
    println!(
        "PMI_LEAK pe={me} n={n} backend={backend:?} gets={get_ops} get_bytes_per_op={} puts={puts} put_bytes_per_op={} \
         limits={get_limit:.0}/{put_limit:.0} rss_kb={r0}->{r1}->{r2} ok={ok}",
        fmt(g),
        fmt(p)
    );
    drop(pmi);
    if !ok {
        std::process::exit(1);
    }
}
