//! Regression test for the local buffers of network atomics: the operand, compare value and result of a fetch or
//! compare-exchange atomic, and the operand of an unmanaged (fire-and-forget) atomic, which the caller no longer holds
//! once the call returns. Every PE works on elements of the next PE only (no contention), so each fetched old value is
//! known exactly; after each unmanaged op the test reuses freed heap memory of the operand's size and fills it with a
//! pattern, so an operand freed before the provider read it shows up as a wrong element.
//!
//!   atomic_operand_test [type|all] [section|all] [len]
//!   type:    u8 u16 u32 u64 i64 usize
//!   section: fetch cas unmanaged put_all
//!
//! Types the backend has no network atomics for (UCX: 8- and 16-bit) are reported as unsupported and skipped.
use lamellar::array::prelude::*;

fn want(filter: &str, name: &str) -> bool {
    filter == "all" || filter == name
}

/// Allocate and fill a few heap blocks of an operand's size, so that an operand box just freed is reused and
/// overwritten before the provider might read it.
#[inline(never)]
fn churn() {
    let g: Vec<Box<[u8; 8]>> = (0..4).map(|_| Box::new([0xA5u8; 8])).collect();
    std::hint::black_box(&g);
}

fn chk<T: PartialEq + std::fmt::Display>(
    tag: &str,
    sec: &str,
    what: &str,
    j: usize,
    got: T,
    exp: T,
    bad: &mut usize,
) {
    if got != exp {
        if *bad < 8 {
            println!("CHECK {tag} {sec} {what} j={j} FAIL got={got} expected={exp}");
        }
        *bad += 1;
    }
}

fn section_end(tag: &str, sec: &str, me: usize, bad: &mut usize, fails: &mut usize) {
    if *bad == 0 {
        println!("CHECK {tag} {sec} pe={me} ok");
    } else {
        println!("CHECK {tag} {sec} pe={me} FAIL bad={bad}");
        *fails += 1;
    }
    *bad = 0;
}

macro_rules! run {
    ($t:ty, $world:ident, $sections:ident, $len:ident, $fails:ident) => {{
        let world = &$world;
        let tag = stringify!($t);
        let n = world.num_pes();
        let me = world.my_pe();
        let l: usize = $len;
        let array = NetworkAtomicArray::<$t>::new(world, l * n, Distribution::Block).block();
        if !array.supports_ops(&["load", "store", "add", "swap", "compare_exchange"]) {
            if me == 0 {
                println!(
                    "CHECK {tag} all UNSUPPORTED (no network atomics for {tag} on this backend)"
                );
            }
        } else {
            let q = (me + 1) % n; // the PE whose elements this PE uses
            let idx = |j: usize| q * l + j;
            let s = |j: usize| (j % 50) as $t + 1; // s + 40 fits in u8
            let mut bad = 0usize;
            world.barrier();
            if want(&$sections, "fetch") {
                for j in 0..l {
                    let i = idx(j);
                    array.blocking_store(i, s(j));
                    chk(
                        tag,
                        "fetch",
                        "blocking_fetch_add",
                        j,
                        array.blocking_fetch_add(i, 3),
                        s(j),
                        &mut bad,
                    );
                    chk(
                        tag,
                        "fetch",
                        "fetch_add",
                        j,
                        array.fetch_add(i, 5).block(),
                        s(j) + 3,
                        &mut bad,
                    );
                    chk(
                        tag,
                        "fetch",
                        "blocking_swap",
                        j,
                        array.blocking_swap(i, s(j) + 20),
                        s(j) + 8,
                        &mut bad,
                    );
                    chk(
                        tag,
                        "fetch",
                        "swap",
                        j,
                        array.swap(i, s(j) + 21).block(),
                        s(j) + 20,
                        &mut bad,
                    );
                    chk(
                        tag,
                        "fetch",
                        "blocking_load",
                        j,
                        array.blocking_load(i),
                        s(j) + 21,
                        &mut bad,
                    );
                    chk(
                        tag,
                        "fetch",
                        "load",
                        j,
                        array.load(i).block(),
                        s(j) + 21,
                        &mut bad,
                    );
                    chk(
                        tag,
                        "fetch",
                        "blocking_get",
                        j,
                        array.blocking_get(i),
                        s(j) + 21,
                        &mut bad,
                    );
                }
                section_end(tag, "fetch", me, &mut bad, &mut $fails);
            }
            if want(&$sections, "cas") {
                for j in 0..l {
                    let i = idx(j);
                    array.blocking_store(i, s(j) + 20);
                    let r = array.blocking_compare_exchange(i, s(j) + 20, s(j) + 30);
                    chk(
                        tag,
                        "cas",
                        "blocking_ok",
                        j,
                        format!("{r:?}"),
                        format!("{:?}", Ok::<$t, $t>(s(j) + 20)),
                        &mut bad,
                    );
                    let r = array.blocking_compare_exchange(i, s(j) + 20, s(j) + 40);
                    chk(
                        tag,
                        "cas",
                        "blocking_err",
                        j,
                        format!("{r:?}"),
                        format!("{:?}", Err::<$t, $t>(s(j) + 30)),
                        &mut bad,
                    );
                    let r = array.compare_exchange(i, s(j) + 30, s(j) + 35).block();
                    chk(
                        tag,
                        "cas",
                        "ok",
                        j,
                        format!("{r:?}"),
                        format!("{:?}", Ok::<$t, $t>(s(j) + 30)),
                        &mut bad,
                    );
                    let r = array.compare_exchange(i, s(j) + 30, s(j) + 40).block();
                    chk(
                        tag,
                        "cas",
                        "err",
                        j,
                        format!("{r:?}"),
                        format!("{:?}", Err::<$t, $t>(s(j) + 35)),
                        &mut bad,
                    );
                    chk(
                        tag,
                        "cas",
                        "blocking_load",
                        j,
                        array.blocking_load(i),
                        s(j) + 35,
                        &mut bad,
                    );
                }
                section_end(tag, "cas", me, &mut bad, &mut $fails);
            }
            if want(&$sections, "unmanaged") {
                for j in 0..l {
                    array.store_unmanaged(idx(j), s(j) + 2);
                    churn();
                }
                array.wait_all();
                for j in 0..l {
                    chk(
                        tag,
                        "unmanaged",
                        "store_unmanaged",
                        j,
                        array.blocking_load(idx(j)),
                        s(j) + 2,
                        &mut bad,
                    );
                }
                for j in 0..l {
                    array.put_unmanaged(idx(j), s(j) + 9);
                    churn();
                }
                array.wait_all();
                for j in 0..l {
                    chk(
                        tag,
                        "unmanaged",
                        "put_unmanaged",
                        j,
                        array.blocking_load(idx(j)),
                        s(j) + 9,
                        &mut bad,
                    );
                }
                for j in 0..l {
                    array.add_unmanaged(idx(j), 7);
                    churn();
                }
                array.wait_all();
                for j in 0..l {
                    chk(
                        tag,
                        "unmanaged",
                        "add_unmanaged",
                        j,
                        array.blocking_load(idx(j)),
                        s(j) + 16,
                        &mut bad,
                    );
                }
                section_end(tag, "unmanaged", me, &mut bad, &mut $fails);
            }
            world.barrier();
            if want(&$sections, "put_all") {
                // PE 0 broadcasts; every PE then checks its own segment
                if me == 0 {
                    for k in 0..l {
                        array.put_all_unmanaged(k, s(k) + 11);
                        churn();
                    }
                }
                array.wait_all();
                world.barrier();
                for k in 0..l {
                    chk(
                        tag,
                        "put_all",
                        "put_all_unmanaged",
                        k,
                        array.blocking_load(me * l + k),
                        s(k) + 11,
                        &mut bad,
                    );
                }
                section_end(tag, "put_all", me, &mut bad, &mut $fails);
            }
            world.barrier();
        }
    }};
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let types = args.get(1).cloned().unwrap_or_else(|| "all".into());
    let sections = args.get(2).cloned().unwrap_or_else(|| "all".into());
    let len: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(256);
    let world = LamellarWorldBuilder::new().build();
    assert!(world.num_pes() >= 2, "run with at least 2 PEs");
    let mut fails = 0usize;
    if want(&types, "u8") {
        run!(u8, world, sections, len, fails);
    }
    if want(&types, "u16") {
        run!(u16, world, sections, len, fails);
    }
    if want(&types, "u32") {
        run!(u32, world, sections, len, fails);
    }
    if want(&types, "u64") {
        run!(u64, world, sections, len, fails);
    }
    if want(&types, "i64") {
        run!(i64, world, sections, len, fails);
    }
    if want(&types, "usize") {
        run!(usize, world, sections, len, fails);
    }
    world.barrier();
    println!("RESULT pe={} fails={fails}", world.my_pe());
    assert_eq!(fails, 0, "{fails} sections returned wrong values");
}
