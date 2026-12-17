//! OP-REPOST1: an operation runs exactly once per handle, whichever mix of `poll`, `block` and `spawn` drives it.
//!
//! Before the fix, a handle polled once (which posts its op) and then blocked on, or spawned, posted the op again:
//! atomics were applied twice, a put's first staging buffer was freed while still in flight, a get read twice, and a
//! collective posted twice on one PE mismatched (or hung) the team's later collectives. Array fetch and
//! compare-exchange handles also re-ran their op when blocked on after a `Ready` poll.
//!
//! For every op this test drives handles three ways, with exact expected results:
//! - `pend`: poll once (posts the op), then `block()`. A first poll that is already `Ready` returns the output, and
//!   the test then calls `block()` anyway (the `ready` rule below applies).
//! - `ready`: drive the handle to `Ready` with `block_on(&mut handle)`, then call `block()` on it. A handle with an
//!   output must panic with the "handle already completed" message, and run nothing again. (The array handles that
//!   return `()`, `ArrayOpHandle`, return `()` without running again; so do they after `spawn`.)
//! - `spawn`: poll once, then `spawn()` and wait for the task (after a `Ready` first poll the `ready` rule applies).
//! - `drop` (NetworkAtomicArray, LF-BASICDROP1): poll once, then drop the handle. The op still runs exactly once, and the
//!   result boxes freed with the handle must not be written afterwards (poison boxes allocated over them stay intact).
//!
//! Ops: `add`, `fetch_add` and `compare_exchange` on a `NetworkAtomicArray` and an `AtomicArray` (counters on the
//! next PE, so remote when the PEs are on different nodes); `put_buffer` of a 64 KiB unregistered `Vec` (staged),
//! single `put`, `get`, and `get_buffer` on a shared memory region; collectives `sum_all`, `gather_all` and
//! `broadcast_from_pe`, including an asymmetric case where PE 0 polls and then blocks while the others only block.
//! Each collective is followed by a check collective with different data, which a re-posted (extra) collective on one
//! PE would pair with.
//!
//! Put staging check: after every staged put completes, the test immediately posts a staged put of poison bytes to a
//! scratch slot, which takes a staging block from the same pool (the one a re-post freed, if any) and overwrites it.
//! A provider still reading a freed block would then deliver poison into a checked slot. (On an in-order transport a
//! re-post rewrites the slot with correct data afterwards, so this cannot catch every such case; the fix removes the
//! re-post itself.)
//!
//! A watchdog ends the PE with FAILED after `timeout_s` seconds (a mismatched collective hangs).
//!
//! Usage: `op_repost_test [iters] [timeout_s] -- <launcher args>`. Prints `PASSED` or `FAILED` per PE.
use lamellar::array::prelude::*;
use lamellar::memregion::prelude::*;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

const DONE_MSG: &str = "handle already completed";

/// Polls `f` once with a no-op waker; `Ready` carries the output.
fn poll_once<F: Future + Unpin>(f: &mut F) -> Poll<F::Output> {
    let mut cx = Context::from_waker(Waker::noop());
    Pin::new(f).poll(&mut cx)
}

/// Runs `f`, which must panic with the OP-REPOST1 message. Returns an error text if it returned or panicked otherwise.
fn expect_done_panic<R>(what: &str, f: impl FnOnce() -> R) -> Option<String> {
    match std::panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(_) => Some(format!(
            "{what}: returned, expected the \"{DONE_MSG}\" panic"
        )),
        Err(e) => {
            let msg = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_string()))
                .unwrap_or_default();
            (!msg.contains(DONE_MSG))
                .then(|| format!("{what}: panicked with an unexpected message: {msg}"))
        }
    }
}

/// The errors grouped by kind (the message with its numbers taken out), in first-seen order: one example of each
/// kind and how often it occurred, so that e.g. a doubled counter is not hidden behind hundreds of other errors.
fn by_kind(errors: &[String]) -> Vec<(usize, String)> {
    let mut kinds: Vec<(String, usize, String)> = Vec::new();
    for e in errors {
        let k: String = e.chars().filter(|c| !c.is_ascii_digit()).collect();
        match kinds.iter_mut().find(|(kk, _, _)| *kk == k) {
            Some(entry) => entry.1 += 1,
            None => kinds.push((k, 1, e.clone())),
        }
    }
    kinds.into_iter().map(|(_, n, e)| (n, e)).collect()
}

/// Every error so far, for the watchdog's report.
static SEEN_ERRORS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Failures and coverage counters of one PE.
#[derive(Default)]
struct Report {
    errors: Vec<String>,
    pending: usize, // first polls that returned Pending (the re-post case before the fix)
    ready_first: usize,
    done_panics: usize,
}

impl Report {
    fn err(&mut self, e: String) {
        // also kept where the watchdog can print it, should a later step hang
        if let Ok(mut seen) = SEEN_ERRORS.lock() {
            seen.push(e.clone());
        }
        self.errors.push(e);
    }
    fn check_panic<R>(&mut self, what: &str, f: impl FnOnce() -> R) {
        match expect_done_panic(what, f) {
            None => self.done_panics += 1,
            Some(e) => self.err(e),
        }
    }
}

/// Elements per target PE: the add, fetch_add and compare_exchange counters of the three cases, then the counters of
/// the dropped-in-flight case (add, fetch_add, compare_exchange).
const STRIDE: usize = 6;

/// `OP_REPOST_NO_DROP=1`: skip the dropped-in-flight case.
/// `OP_REPOST_TRACE=1`: print each phase as a PE reaches it (to locate a hang).
fn trace(my_pe: usize, phase: &str) {
    if std::env::var_os("OP_REPOST_TRACE").is_some() {
        println!("PE {my_pe}: op_repost_test phase {phase}");
    }
}

/// The three cases for one array type's `add`, `fetch_add` and `compare_exchange`. Every handle applies its op once,
/// so each of this PE's three counters on the next PE ends at exactly `3 * iters`. Then a fourth case, LF-BASICDROP1:
/// a handle polled once and dropped. Its op still runs once (the dropped add and fetch_add counters end at `iters`),
/// and the result boxes the backend frees must not be written after the drop: small poison boxes allocated right
/// after each drop, likely on that memory, must be intact at the end.
macro_rules! atomic_cases {
    ($world:expr, $array:expr, $name:expr, $iters:expr, $rep:expr, $drop_case:expr) => {{
        let world = &$world;
        let array = &$array;
        let iters: usize = $iters;
        let rep: &mut Report = $rep;
        let my_pe = world.my_pe();
        let num_pes = world.num_pes();
        let tgt = (my_pe + 1) % num_pes;
        let (add_i, fadd_i, cas_i) = (STRIDE * tgt, STRIDE * tgt + 1, STRIDE * tgt + 2);
        let (dadd_i, dfadd_i, dcas_i) = (STRIDE * tgt + 3, STRIDE * tgt + 4, STRIDE * tgt + 5);
        let mut poison: Vec<Box<u64>> = Vec::new();
        let mut fetched = Vec::new();
        let mut cas_next = 0u64;
        let cas_check =
            |rep: &mut Report, case: &str, got: Result<u64, u64>, cas_next: &mut u64| {
                if got != Ok(*cas_next) {
                    rep.err(format!(
                        "{} {case} compare_exchange step {}: got {got:?}",
                        $name, *cas_next
                    ));
                }
                *cas_next += 1;
            };
        trace(my_pe, $name);
        for _ in 0..iters {
            // pend
            let mut h = array.add(add_i, 1);
            match poll_once(&mut h) {
                Poll::Pending => {
                    rep.pending += 1;
                    h.block();
                }
                // `()` output: block again returns without running the op again
                Poll::Ready(()) => {
                    rep.ready_first += 1;
                    h.block();
                }
            }
            let mut h = array.fetch_add(fadd_i, 1);
            match poll_once(&mut h) {
                Poll::Pending => {
                    rep.pending += 1;
                    fetched.push(h.block());
                }
                Poll::Ready(v) => {
                    rep.ready_first += 1;
                    fetched.push(v);
                    rep.check_panic(
                        &format!("{} pend fetch_add block after Ready", $name),
                        move || h.block(),
                    );
                }
            }
            let mut h = array.compare_exchange(cas_i, cas_next, cas_next + 1);
            match poll_once(&mut h) {
                Poll::Pending => {
                    rep.pending += 1;
                    let got = h.block();
                    cas_check(rep, "pend", got, &mut cas_next);
                }
                Poll::Ready(got) => {
                    rep.ready_first += 1;
                    cas_check(rep, "pend", got, &mut cas_next);
                    rep.check_panic(
                        &format!("{} pend compare_exchange block after Ready", $name),
                        move || h.block(),
                    );
                }
            }
            // ready
            let mut h = array.add(add_i, 1);
            world.block_on(&mut h);
            h.block();
            let mut h = array.fetch_add(fadd_i, 1);
            fetched.push(world.block_on(&mut h));
            rep.check_panic(&format!("{} ready fetch_add block", $name), move || {
                h.block()
            });
            let mut h = array.compare_exchange(cas_i, cas_next, cas_next + 1);
            let got = world.block_on(&mut h);
            cas_check(rep, "ready", got, &mut cas_next);
            rep.check_panic(
                &format!("{} ready compare_exchange block", $name),
                move || h.block(),
            );
            // spawn
            let mut h = array.add(add_i, 1);
            if poll_once(&mut h).is_pending() {
                rep.pending += 1;
            }
            h.spawn().block();
            let mut h = array.fetch_add(fadd_i, 1);
            match poll_once(&mut h) {
                Poll::Pending => {
                    rep.pending += 1;
                    fetched.push(h.spawn().block());
                }
                Poll::Ready(v) => {
                    fetched.push(v);
                    rep.check_panic(
                        &format!("{} spawn fetch_add after Ready", $name),
                        move || h.spawn(),
                    );
                }
            }
            let mut h = array.compare_exchange(cas_i, cas_next, cas_next + 1);
            match poll_once(&mut h) {
                Poll::Pending => {
                    rep.pending += 1;
                    let got = h.spawn().block();
                    cas_check(rep, "spawn", got, &mut cas_next);
                }
                Poll::Ready(got) => {
                    cas_check(rep, "spawn", got, &mut cas_next);
                    rep.check_panic(
                        &format!("{} spawn compare_exchange after Ready", $name),
                        move || h.spawn(),
                    );
                }
            }
        }
        trace(my_pe, concat!($name, " drop"));
        // dropped after one poll (in flight when the poll was Pending); the backend must keep its buffers until done.
        // Only for handles over a backend future (NetworkAtomicArray): an AtomicArray op goes through an active
        // message, and dropping its handle may cancel it (the runtime warns that it will not run).
        // `OP_REPOST_NO_DROP=1` skips it (to see the other cases on a backend whose dropped handles corrupt memory).
        let drop_iters = if $drop_case && std::env::var_os("OP_REPOST_NO_DROP").is_none() { iters } else { 0 };
        for _ in 0..drop_iters {
            let mut h = array.add(dadd_i, 1);
            let _ = poll_once(&mut h);
            drop(h);
            let mut h = array.fetch_add(dfadd_i, 1);
            if poll_once(&mut h).is_pending() {
                rep.pending += 1;
            }
            drop(h);
            poison.extend((0..16).map(|_| Box::new(0xdead_beef_dead_beef_u64)));
            let mut h = array.compare_exchange(dcas_i, 0, 1);
            if poll_once(&mut h).is_pending() {
                rep.pending += 1;
            }
            drop(h);
            poison.extend((0..16).map(|_| Box::new(0xdead_beef_dead_beef_u64)));
        }
        array.wait_all();
        array.barrier();
        // this PE's counters were advanced by the previous PE only
        trace(my_pe, concat!($name, " check"));
        let want = 3 * iters as u64;
        let me = STRIDE * my_pe;
        for (what, i) in [
            ("add", me),
            ("fetch_add", me + 1),
            ("compare_exchange", me + 2),
        ] {
            let got = array.load(i).block();
            if got != want {
                rep.err(format!("{} {what} counter: got {got}, want {want}", $name));
            }
        }
        for (what, i, want) in [
            ("dropped add", me + 3, drop_iters as u64),
            ("dropped fetch_add", me + 4, drop_iters as u64),
            ("dropped compare_exchange", me + 5, drop_iters.min(1) as u64),
        ] {
            let got = array.load(i).block();
            if got != want {
                rep.err(format!("{} {what} counter: got {got}, want {want}", $name));
            }
        }
        let bad = poison.iter().filter(|b| ***b != 0xdead_beef_dead_beef).count();
        if bad > 0 {
            rep.err(format!("{} {bad} poison boxes overwritten after dropped fetch/compare-exchange handles", $name));
        }
        fetched.sort_unstable();
        if fetched != (0..want).collect::<Vec<_>>() {
            rep.err(format!(
                "{} fetch_add returned {} values, not exactly 0..{want} once each (first {:?})",
                $name,
                fetched.len(),
                &fetched[..fetched.len().min(8)]
            ));
        }
        array.barrier();
    }};
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let iters: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(100);
    let timeout_s: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(150);
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let tgt = (my_pe + 1) % num_pes;
    let n = num_pes as u64;

    // the expected panics are silent; any other panic goes to the hooks installed before (the runtime's)
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("");
        if !msg.contains(DONE_MSG) {
            prev_hook(info);
        }
    }));
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(timeout_s));
        println!(
            "PE {my_pe}: op_repost_test FAILED: TIMEOUT after {timeout_s} s (a hung collective?)"
        );
        if let Ok(seen) = SEEN_ERRORS.lock() {
            for (n, e) in by_kind(&seen).iter().take(40) {
                println!("PE {my_pe}: op_repost_test error before the timeout (x{n}): {e}");
            }
            println!(
                "PE {my_pe}: op_repost_test: {} errors before the timeout",
                seen.len()
            );
        }
        std::process::exit(3);
    });

    let mut rep = Report::default();

    // ---- atomics
    let na = NetworkAtomicArray::<u64>::new(&world, STRIDE * num_pes, Distribution::Block).block();
    if na.supports_ops(&["load", "add", "compare_exchange"]) {
        atomic_cases!(world, na, "NetworkAtomicArray", iters, &mut rep, true);
    } else {
        println!(
            "PE {my_pe}: op_repost_test: NetworkAtomicArray<u64> has no network atomics here; skipped"
        );
    }
    let aa = AtomicArray::<u64>::new(&world, STRIDE * num_pes, Distribution::Block).block();
    atomic_cases!(world, aa, "AtomicArray", iters, &mut rep, false);
    world.barrier();

    // ---- put / get on a shared region: `slots` staged slots per source PE, a scratch slot, and a u64 slot area
    let slot = 64 * 1024;
    let slots = iters.min(32);
    let cases = 3; // pend, ready, spawn
    let region = world
        .alloc_shared_mem_region::<u8>(slot * (slots * cases + 1))
        .block();
    let words = world.alloc_shared_mem_region::<u64>(iters * cases).block();
    unsafe {
        region.as_mut_slice().fill(0);
        words.as_mut_slice().fill(0);
    }
    world.barrier();
    let scratch = slot * slots * cases;
    let pattern = |case: usize, j: usize| ((case * slots + j) % 251 + 1) as u8;
    let poison_put = || {
        // takes the staging block the last put released (and, before the fix, the one a re-post freed in flight)
        unsafe { region.put_buffer(tgt, scratch, vec![0xEEu8; slot]) }.block();
        std::hint::black_box(vec![0xEEu8; slot]);
    };
    for j in 0..slots {
        // pend
        let mut h = unsafe { region.put_buffer(tgt, j * slot, vec![pattern(0, j); slot]) };
        match poll_once(&mut h) {
            Poll::Pending => {
                rep.pending += 1;
                h.block();
            }
            Poll::Ready(()) => {
                rep.ready_first += 1;
                rep.check_panic("pend put_buffer block after Ready", move || h.block());
            }
        }
        poison_put();
        // ready
        let mut h =
            unsafe { region.put_buffer(tgt, (slots + j) * slot, vec![pattern(1, j); slot]) };
        world.block_on(&mut h);
        rep.check_panic("ready put_buffer block", move || h.block());
        poison_put();
        // spawn
        let mut h =
            unsafe { region.put_buffer(tgt, (2 * slots + j) * slot, vec![pattern(2, j); slot]) };
        match poll_once(&mut h) {
            Poll::Pending => {
                rep.pending += 1;
                h.spawn().block();
            }
            Poll::Ready(()) => {
                rep.ready_first += 1;
                rep.check_panic("spawn put_buffer after Ready", move || h.spawn());
            }
        }
        poison_put();
    }
    for j in 0..iters {
        let v = |case: usize| ((my_pe as u64) << 40) | ((case as u64) << 32) | (j as u64 + 1);
        let mut h = unsafe { words.put(tgt, j, v(0)) };
        match poll_once(&mut h) {
            Poll::Pending => {
                rep.pending += 1;
                h.block();
            }
            Poll::Ready(()) => {
                rep.ready_first += 1;
                rep.check_panic("pend put block after Ready", move || h.block());
            }
        }
        let mut h = unsafe { words.put(tgt, iters + j, v(1)) };
        world.block_on(&mut h);
        rep.check_panic("ready put block", move || h.block());
        let mut h = unsafe { words.put(tgt, 2 * iters + j, v(2)) };
        if poll_once(&mut h).is_pending() {
            rep.pending += 1;
            h.spawn().block();
        } else {
            rep.check_panic("spawn put after Ready", move || h.spawn());
        }
    }
    world.wait_all();
    world.barrier();
    {
        let from = (my_pe + num_pes - 1) % num_pes;
        let mine = unsafe { region.as_slice() };
        for case in 0..cases {
            let bad = (0..slots)
                .filter(|&j| {
                    let s = &mine[(case * slots + j) * slot..(case * slots + j + 1) * slot];
                    s.iter().any(|&b| b != pattern(case, j))
                })
                .count();
            if bad > 0 {
                rep.err(format!("put_buffer case {case}: {bad}/{slots} slots wrong"));
            }
        }
        let w = unsafe { words.as_slice() };
        for case in 0..cases {
            for j in 0..iters {
                let want = ((from as u64) << 40) | ((case as u64) << 32) | (j as u64 + 1);
                if w[case * iters + j] != want {
                    rep.err(format!(
                        "put case {case} slot {j}: got {:#x} want {want:#x}",
                        w[case * iters + j]
                    ));
                    break;
                }
            }
        }
    }
    world.barrier();
    // get: read back what this PE wrote into the next PE
    for j in 0..iters {
        let want = |case: usize| ((my_pe as u64) << 40) | ((case as u64) << 32) | (j as u64 + 1);
        let mut h = unsafe { words.get(tgt, j) };
        let got = match poll_once(&mut h) {
            Poll::Pending => {
                rep.pending += 1;
                h.block()
            }
            Poll::Ready(v) => {
                rep.ready_first += 1;
                rep.check_panic("pend get block after Ready", move || h.block());
                v
            }
        };
        if got != want(0) {
            rep.err(format!("pend get {j}: got {got:#x}"));
        }
        let mut h = unsafe { words.get(tgt, iters + j) };
        let got = world.block_on(&mut h);
        rep.check_panic("ready get block", move || h.block());
        if got != want(1) {
            rep.err(format!("ready get {j}: got {got:#x}"));
        }
        let mut h = unsafe { words.get(tgt, 2 * iters + j) };
        let got = match poll_once(&mut h) {
            Poll::Pending => {
                rep.pending += 1;
                h.spawn().block()
            }
            Poll::Ready(v) => {
                rep.check_panic("spawn get after Ready", move || h.spawn());
                v
            }
        };
        if got != want(2) {
            rep.err(format!("spawn get {j}: got {got:#x}"));
        }
    }
    for j in 0..slots {
        let mut h = unsafe { region.get_buffer(tgt, j * slot, slot) };
        let got = match poll_once(&mut h) {
            Poll::Pending => {
                rep.pending += 1;
                h.block()
            }
            Poll::Ready(v) => {
                rep.ready_first += 1;
                rep.check_panic("pend get_buffer block after Ready", move || h.block());
                v
            }
        };
        // this PE wrote slot j of case 0 on `tgt` (the pattern does not depend on the writer)
        if got.len() != slot || got.iter().any(|&b| b != pattern(0, j)) {
            rep.err(format!(
                "pend get_buffer {j}: wrong data (len {})",
                got.len()
            ));
        }
        let mut h = unsafe { region.get_buffer(tgt, (slots + j) * slot, slot) };
        let got = world.block_on(&mut h);
        rep.check_panic("ready get_buffer block", move || h.block());
        if got.len() != slot || got.iter().any(|&b| b != pattern(1, j)) {
            rep.err(format!(
                "ready get_buffer {j}: wrong data (len {})",
                got.len()
            ));
        }
    }
    world.wait_all();
    world.barrier();

    // ---- collectives
    let cr = world.alloc_shared_mem_region::<u64>(8).block();
    let rounds = iters.min(20);
    let sum_n = n * (n + 1) / 2; // element 0 holds my_pe + 1
    let gathered: Vec<u64> = (0..num_pes as u64)
        .flat_map(|p| [p * 10, p * 10 + 1])
        .collect();
    unsafe {
        let s = cr.as_mut_slice();
        s[0] = my_pe as u64 + 1;
        s[1] = 1000;
        s[2] = my_pe as u64 * 10;
        s[3] = my_pe as u64 * 10 + 1;
        s[4] = 7;
        s[5] = 8;
    }
    world.barrier();
    let check_sum = |rep: &mut Report, what: &str, got: Vec<u64>, want: u64| {
        if got != vec![want] {
            rep.err(format!("{what}: got {got:?} want [{want}]"));
        }
    };
    let bcast = |root: bool| {
        if root {
            lamellar::BroadcastInput::root(4)
        } else {
            lamellar::BroadcastInput::not_root(0)
        }
    };
    let check_bcast = |rep: &mut Report, what: &str, got: Option<Vec<u64>>| {
        let ok = match &got {
            Some(v) => v == &vec![7, 8],
            None => my_pe == 0,
        };
        if !ok {
            rep.err(format!("{what}: got {got:?} want Some([7, 8])"));
        }
    };
    for r in 0..rounds {
        // asymmetric: PE 0 polls, then blocks; the others only block
        let mut h = unsafe { cr.sum_all(0, 1) };
        let got = if my_pe == 0 {
            match poll_once(&mut h) {
                Poll::Pending => {
                    rep.pending += 1;
                    h.block()
                }
                Poll::Ready(v) => {
                    rep.ready_first += 1;
                    rep.check_panic("asym sum_all block after Ready", move || h.block());
                    v
                }
            }
        } else {
            h.block()
        };
        check_sum(&mut rep, &format!("round {r} asym sum_all"), got, sum_n);
        let got = unsafe { cr.sum_all(1, 1) }.block();
        check_sum(
            &mut rep,
            &format!("round {r} check sum_all after asym"),
            got,
            1000 * n,
        );

        // pend, every PE
        let mut h = unsafe { cr.sum_all(0, 1) };
        let got = match poll_once(&mut h) {
            Poll::Pending => {
                rep.pending += 1;
                h.block()
            }
            Poll::Ready(v) => {
                rep.ready_first += 1;
                rep.check_panic("pend sum_all block after Ready", move || h.block());
                v
            }
        };
        check_sum(&mut rep, &format!("round {r} pend sum_all"), got, sum_n);
        let mut h = unsafe { cr.gather_all(2, 2) };
        let got = match poll_once(&mut h) {
            Poll::Pending => {
                rep.pending += 1;
                h.block()
            }
            Poll::Ready(v) => {
                rep.ready_first += 1;
                rep.check_panic("pend gather_all block after Ready", move || h.block());
                v
            }
        };
        if got != gathered {
            rep.err(format!(
                "round {r} pend gather_all: got {got:?} want {gathered:?}"
            ));
        }
        let mut h = unsafe { cr.broadcast_from_pe(bcast(my_pe == 0), 2) };
        let got = match poll_once(&mut h) {
            Poll::Pending => {
                rep.pending += 1;
                h.block()
            }
            Poll::Ready(v) => {
                rep.ready_first += 1;
                rep.check_panic("pend broadcast block after Ready", move || h.block());
                v
            }
        };
        check_bcast(&mut rep, &format!("round {r} pend broadcast"), got);
        let got = unsafe { cr.sum_all(1, 1) }.block();
        check_sum(
            &mut rep,
            &format!("round {r} check sum_all after pend"),
            got,
            1000 * n,
        );

        // ready: driven to completion, then blocked on (panics; posts nothing)
        let mut h = unsafe { cr.sum_all(0, 1) };
        let got = world.block_on(&mut h);
        rep.check_panic("ready sum_all block", move || h.block());
        check_sum(&mut rep, &format!("round {r} ready sum_all"), got, sum_n);
        let mut h = unsafe { cr.gather_all(2, 2) };
        let got = world.block_on(&mut h);
        rep.check_panic("ready gather_all block", move || h.block());
        if got != gathered {
            rep.err(format!("round {r} ready gather_all: got {got:?}"));
        }
        let mut h = unsafe { cr.broadcast_from_pe(bcast(my_pe == 0), 2) };
        let got = world.block_on(&mut h);
        rep.check_panic("ready broadcast block", move || h.block());
        check_bcast(&mut rep, &format!("round {r} ready broadcast"), got);
        let got = unsafe { cr.sum_all(1, 1) }.block();
        check_sum(
            &mut rep,
            &format!("round {r} check sum_all after ready"),
            got,
            1000 * n,
        );

        // spawn after one poll
        let mut h = unsafe { cr.sum_all(0, 1) };
        let got = match poll_once(&mut h) {
            Poll::Pending => {
                rep.pending += 1;
                h.spawn().block()
            }
            Poll::Ready(v) => {
                rep.check_panic("spawn sum_all after Ready", move || h.spawn());
                v
            }
        };
        check_sum(&mut rep, &format!("round {r} spawn sum_all"), got, sum_n);
        let mut h = unsafe { cr.gather_all(2, 2) };
        let got = match poll_once(&mut h) {
            Poll::Pending => {
                rep.pending += 1;
                h.spawn().block()
            }
            Poll::Ready(v) => {
                rep.check_panic("spawn gather_all after Ready", move || h.spawn());
                v
            }
        };
        if got != gathered {
            rep.err(format!("round {r} spawn gather_all: got {got:?}"));
        }
        let mut h = unsafe { cr.broadcast_from_pe(bcast(my_pe == 0), 2) };
        let got = match poll_once(&mut h) {
            Poll::Pending => {
                rep.pending += 1;
                h.spawn().block()
            }
            Poll::Ready(v) => {
                rep.check_panic("spawn broadcast after Ready", move || h.spawn());
                v
            }
        };
        check_bcast(&mut rep, &format!("round {r} spawn broadcast"), got);
        let got = unsafe { cr.sum_all(1, 1) }.block();
        check_sum(
            &mut rep,
            &format!("round {r} check sum_all after spawn"),
            got,
            1000 * n,
        );
    }
    world.wait_all();
    world.barrier();

    let cov = format!(
        "{iters} iters, {num_pes} PEs; pending first polls {}, ready first polls {}, expected panics {}",
        rep.pending, rep.ready_first, rep.done_panics
    );
    if rep.errors.is_empty() {
        println!("PE {my_pe}: op_repost_test PASSED ({cov})");
    } else {
        for (n, e) in by_kind(&rep.errors).iter().take(40) {
            println!("PE {my_pe}: op_repost_test error (x{n}): {e}");
        }
        println!(
            "PE {my_pe}: op_repost_test FAILED: {} errors ({cov})",
            rep.errors.len()
        );
    }
    world.barrier();
    if !rep.errors.is_empty() {
        std::process::exit(1);
    }
}
