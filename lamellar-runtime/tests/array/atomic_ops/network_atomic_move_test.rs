//! LF-ATOMOP1: network atomics whose futures are moved after the op was posted, checked against exact final values.
//!
//! A network atomic's future posts pointers to its operand (and to a fetch's result, a compare-exchange's compare and
//! new values) and the provider may read or write them until the op completes. `block()` moves the future after
//! posting, and these handles are `Unpin`, so an awaiting owner can move one between polls. This test does both, many
//! times, and overwrites the memory the futures were moved out of before they complete:
//! - `block()` on single `add`, `store`, `fetch_add` and `compare_exchange` ops;
//! - async: each handle is polled once (which posts its op), then the handles are moved into a new `Vec`, the old
//!   one is freed and poison buffers of the same size are allocated over it, and only then are they awaited.
//!   A handle whose first poll already returned `Ready` keeps that output and is not awaited again: a completed
//!   handle panics when it is polled again (OP-REPOST1), and its value is the one checked.
//!
//! Every PE targets every PE (itself included) and the final values are exact: an operand read from moved or freed
//! storage would add, store or swap a wrong value. On rxm (verbs) and on cxi's IDC path the provider copies the
//! operand when the op is posted, so a stale pointer would not be caught there; it would be on a provider, or a cxi
//! DMA path, that reads the operand later. The unit test `operand_address_survives_moves` (lamellae::comm::atomic)
//! checks the address itself, on any build.
//!
//! Usage: `network_atomic_move_test [iters] -- <launcher args>`
use lamellar::array::prelude::*;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

/// A handle after its first poll: still in flight, or done with its output kept.
enum Polled<F: Future> {
    Pending(F),
    Ready(F::Output),
}

impl<F: Future + Unpin> Polled<F> {
    /// The handle's output: the one its first poll returned, or what awaiting the still-pending handle returns.
    /// A handle that returned `Ready` is never polled again.
    async fn output(self) -> F::Output {
        match self {
            Polled::Pending(f) => f.await,
            Polled::Ready(v) => v,
        }
    }
}

/// Polls `f` once, which posts its op, without waiting for it. Keeps the output if the op already completed.
fn poll_once<F: Future + Unpin>(mut f: F) -> Polled<F> {
    let mut cx = Context::from_waker(Waker::noop());
    match Pin::new(&mut f).poll(&mut cx) {
        Poll::Ready(v) => Polled::Ready(v),
        Poll::Pending => Polled::Pending(f),
    }
}

/// Moves `v`'s elements into a new allocation, frees the old one and allocates poison over the freed memory.
fn move_and_poison<H>(v: Vec<H>) -> (Vec<H>, Vec<Vec<u64>>) {
    let words = (v.capacity() * std::mem::size_of::<H>()).div_ceil(8).max(1);
    let mut moved = Vec::with_capacity(v.len() + 1);
    moved.extend(v);
    // the old allocation is free now; poison buffers of its size are likely to land on it
    let poison: Vec<Vec<u64>> = (0..4)
        .map(|_| vec![0xdead_beef_dead_beef_u64; words])
        .collect();
    (moved, poison)
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let iters: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(200);
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let p = num_pes as u64;

    // per target PE: [0] add counter, [1] fetch_add counter, [2 + pe] CAS chain of PE `pe`, then `iters` store slots
    // and `iters` async-CAS slots per PE
    let per_pe = 2 + num_pes + 2 * iters * num_pes;
    let array =
        NetworkAtomicArray::<u64>::new(&world, per_pe * num_pes, Distribution::Block).block();
    if !array.supports_ops(&["load", "store", "add", "fetch_add", "compare_exchange"]) {
        println!("PE {my_pe}: network_atomic_move_test: UNSUPPORTED (no network atomics for u64)");
        return;
    }
    if my_pe == 0 {
        array.print_network_atomic_avail();
    }
    let base = |pe: usize| pe * per_pe;
    let add_idx = |pe: usize| base(pe);
    let fadd_idx = |pe: usize| base(pe) + 1;
    let cas_idx = |pe: usize, owner: usize| base(pe) + 2 + owner;
    let store_idx = |pe: usize, owner: usize, j: usize| base(pe) + 2 + num_pes + owner * iters + j;
    let acas_idx = |pe: usize, owner: usize, j: usize| {
        base(pe) + 2 + num_pes + num_pes * iters + owner * iters + j
    };
    let tag = |owner: usize, j: usize| ((owner as u64 + 1) << 32) | (j as u64 + 1);
    array.barrier();
    if my_pe == 0 {
        for i in 0..per_pe * num_pes {
            array.blocking_store(i, 0);
        }
    }
    array.barrier();

    // per target PE, the values this PE's fetch_adds returned
    let mut fetched: Vec<Vec<u64>> = vec![Vec::new(); num_pes];
    for pe in 0..num_pes {
        // block(): the future is moved into block_in_place after posting
        for j in 0..iters {
            array.add(add_idx(pe), 1).block();
            fetched[pe].push(array.fetch_add(fadd_idx(pe), 1).block());
            array.store(store_idx(pe, my_pe, j), tag(my_pe, j)).block();
            // a CAS chain only this PE advances: every step must find the value the previous one left
            let cur = j as u64;
            if array
                .compare_exchange(cas_idx(pe, my_pe), cur, cur + 1)
                .block()
                != Ok(cur)
            {
                println!(
                    "PE {my_pe}: network_atomic_move_test FAILED: blocking CAS on PE {pe} step {j}"
                );
                std::process::exit(1);
            }
        }
        // async: poll once (posts), move, poison the old storage, then await
        // each handle is polled (its op posted) as soon as it is created
        let adds: Vec<_> = (0..iters)
            .map(|_| poll_once(array.add(add_idx(pe), 1)))
            .collect();
        let fadds: Vec<_> = (0..iters)
            .map(|_| poll_once(array.fetch_add(fadd_idx(pe), 1)))
            .collect();
        // the async stores overwrite the slots the blocking ones wrote, which have completed (block())
        let stores: Vec<_> = (0..iters)
            .map(|j| poll_once(array.store(store_idx(pe, my_pe, j), tag(my_pe, j) | (1 << 63))))
            .collect();
        let cases: Vec<_> = (0..iters)
            .map(|j| poll_once(array.compare_exchange(acas_idx(pe, my_pe, j), 0, tag(my_pe, j))))
            .collect();
        let (adds, p1) = move_and_poison(adds);
        let (fadds, p2) = move_and_poison(fadds);
        let (stores, p3) = move_and_poison(stores);
        let (cases, p4) = move_and_poison(cases);
        let (got_f, got_c) = world.block_on(async move {
            for h in adds {
                h.output().await;
            }
            for h in stores {
                h.output().await;
            }
            let mut f = Vec::new();
            for h in fadds {
                f.push(h.output().await);
            }
            let mut c = Vec::new();
            for h in cases {
                c.push(h.output().await);
            }
            (f, c)
        });
        fetched[pe].extend(got_f);
        for (j, r) in got_c.into_iter().enumerate() {
            if r != Ok(0) {
                println!(
                    "PE {my_pe}: network_atomic_move_test FAILED: async CAS on PE {pe} slot {j} returned {r:?}"
                );
                std::process::exit(1);
            }
        }
        // keep the poison alive until here
        assert!(
            p1.iter()
                .chain(&p2)
                .chain(&p3)
                .chain(&p4)
                .all(|b| b[0] == 0xdead_beef_dead_beef)
        );
    }
    array.wait_all();
    array.barrier();

    let mut bad = 0usize;
    let mut check = |what: &str, idx: usize, want: u64| {
        let got = array.blocking_load(idx);
        if got != want {
            bad += 1;
            if bad <= 20 {
                println!("PE {my_pe}: wrong value {what} at {idx}: got {got:#x} want {want:#x}");
            }
        }
    };
    let n = 2 * iters as u64; // per PE and target: iters blocking + iters async
    for pe in 0..num_pes {
        check("add", add_idx(pe), n * p);
        check("fetch_add", fadd_idx(pe), n * p);
        for owner in 0..num_pes {
            check("cas chain", cas_idx(pe, owner), iters as u64);
            for j in 0..iters {
                check("store", store_idx(pe, owner, j), tag(owner, j) | (1 << 63));
                check("async cas", acas_idx(pe, owner, j), tag(owner, j));
            }
        }
    }
    // the values this PE fetched from one counter are distinct (each fetch_add saw a different count) and below its
    // final value
    for (pe, f) in fetched.iter_mut().enumerate() {
        let len = f.len();
        f.sort_unstable();
        f.dedup();
        if f.len() != len || f.iter().any(|&v| v >= n * p) {
            bad += 1;
            println!(
                "PE {my_pe}: wrong values fetch_add results from PE {pe}: {} distinct of {len}, max {:?}, final {}",
                f.len(),
                f.last(),
                n * p
            );
        }
    }
    array.barrier();
    if bad == 0 {
        println!("PE {my_pe}: network_atomic_move_test PASSED ({iters} iters, {num_pes} PEs)");
    } else {
        println!("PE {my_pe}: network_atomic_move_test FAILED: {bad} wrong values");
        std::process::exit(1);
    }
}
