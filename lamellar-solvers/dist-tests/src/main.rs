//! The distributed harness of lamellar-solvers. Every PE runs the same subcommands; each ends with an agreed
//! PASS / FAIL line on PE 0, and `DIGEST` lines (bit-pattern hashes of results) that a driver script compares across
//! backends and processes.
//!
//! ```text
//! solvers-dist [all | fold | tree | node | agree | layout | xx | heat | parts | fail | empty | ckpt-inproc DIR
//!               | ckpt DIR full|die:K|resume | ckpt-reuse DIR ROUNDS | modp-spmv | modp-wiedemann | modp-fail | modp-ckpt DIR | modp-kill DIR full|run|resume
//!               | s1-oracle ROOT OUT auto|chfsi|lobpcg|lanczos [standard|pencil|all|IDS] | s1-bench chfsi|lobpcg|lanczos NX NY NZ K [REPS] [TOL]
//!               | s4-oracle ROOT OUT case|even [GROUPS] [tsqr|tall_svd] | s4-bench weak|strong ROWS N r|c REPS [factors|inplace]
//!               | s2 [DIR] | s2-ckpt-rate DIR GB | s2-oracle CASES OUT | lseda | allreduce-bench [WORDS,..] [ITERS]]
//!               -- <launcher options, e.g. --pes 4 --lamellae shmem>
//! ```

// `ensure!(x <= bound)` negates the comparison on purpose: a NaN must fail the check. The expansion of
// `#[lamellar::main]` (runtime code) trips `manual_div_ceil`.
#![allow(clippy::neg_cmp_op_on_partial_ord, clippy::manual_div_ceil)]

use lamellar::{LamellarTeam, LamellarWorld};
use lamellar_solvers::c64;
use lamellar_solvers::checkpoint::{
    BlockResume, CheckpointConfig, Checkpointer, CrashPoint, Resume, Slots,
};
use lamellar_solvers::comm::{
    Comm, CommError, CommOpts, NodeAware, ReduceOp, TeamComm, TreeSync, any_failed,
    check_agreement, left_fold, left_fold_u64,
};
use lamellar_solvers::dist::{HaloOpts, Partition};
use lamellar_solvers::krylov::{
    Cursor, Evolution, Evolver, KrylovCounts, KrylovError, KrylovOpts, KrylovStats, Start,
    check_layout,
};
use lamellar_solvers_dist_tests::{
    Chain, Distributed, FailAt, Heat, OpError, Serial, Stencil, Xxz, digest, digest_u64, max_diff,
    mix, val,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

mod lseda_tests;
mod modp_tests;
mod pool;
mod s1_bench;
mod s1_io;
mod s1_oracle;
mod s2;
mod s4_bench;
mod s4_io;
mod s4_oracle;

type R = Result<(), String>;

/// The documented tier-2 bound (README): serial vs distributed, unit-norm states, `tol <= 1e-10`.
const TIER2: f64 = 1e-13;

macro_rules! ensure {
    ($c:expr, $($fmt:tt)*) => {
        if !$c {
            return Err(format!($($fmt)*));
        }
    };
}

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

struct Ctx {
    team: Arc<LamellarTeam>,
    comm: TeamComm,
    me: usize,
    np: usize,
}

impl Ctx {
    fn digest(&self, name: &str, d: u64) {
        if self.me == 0 {
            println!("DIGEST np={} {name} {d:016x}", self.np);
        }
    }
}

// ------------------------------------------------------------------------------------------------ reductions

/// f64 and u64 all-reduces against the serial left fold in PE order, bitwise, on both sides of the all-gather /
/// reduce-scatter switch (4096) and of the scratch round (65536).
fn fold(cx: &mut Ctx) -> R {
    let (me, np) = (cx.me, cx.np);
    for &len in &[1usize, 60, 4096, 4097, 65536, 70000, 200_000] {
        let seed = 0x5eed ^ len as u64;
        let mut x: Vec<f64> = (0..len).map(|i| val(seed, me, i)).collect();
        cx.comm.allreduce_sum(&mut x).map_err(e2s)?;
        let parts: Vec<Vec<f64>> = (0..np)
            .map(|p| (0..len).map(|i| val(seed, p, i)).collect())
            .collect();
        let refs: Vec<&[f64]> = parts.iter().map(|v| v.as_slice()).collect();
        let oracle = left_fold(&refs).ok_or("left_fold")?;
        let bad = x
            .iter()
            .zip(&oracle)
            .filter(|(a, b)| a.to_bits() != b.to_bits())
            .count();
        ensure!(
            bad == 0,
            "f64 len {len}: {bad} elements differ from the PE-order fold"
        );
        // the reverse order differs somewhere (the test has teeth) once there are 3 or more PEs
        let rev: Vec<&[f64]> = refs.iter().rev().copied().collect();
        let rv = left_fold(&rev).ok_or("left_fold")?;
        let order_matters = x
            .iter()
            .zip(&rv)
            .filter(|(a, b)| a.to_bits() != b.to_bits())
            .count();
        let xb: Vec<u64> = x.iter().map(|v| v.to_bits()).collect();
        let mut line = format!("fold-{len}");
        for op in [ReduceOp::Sum, ReduceOp::Max, ReduceOp::Or] {
            let gen_u = |p: usize, i: usize| mix(seed ^ (p as u64) << 32 ^ i as u64) >> (i % 17);
            let mut y: Vec<u64> = (0..len).map(|i| gen_u(me, i)).collect();
            cx.comm.allreduce_u64(&mut y, op).map_err(e2s)?;
            let up: Vec<Vec<u64>> = (0..np)
                .map(|p| (0..len).map(|i| gen_u(p, i)).collect())
                .collect();
            let ur: Vec<&[u64]> = up.iter().map(|v| v.as_slice()).collect();
            let o = left_fold_u64(&ur, op).ok_or("left_fold_u64")?;
            ensure!(y == o, "u64 {op:?} len {len} differs from the fold");
            line += &format!(" {op:?}={:016x}", digest_u64(&y));
        }
        if me == 0 {
            println!(
                "  len {len}: f64 bitwise = PE-order fold; reverse order differs in {order_matters}"
            );
        }
        cx.digest(&format!("{line} f64"), digest_u64(&xb));
    }
    Ok(())
}

/// The node-aware reduce-scatter ([`NodeAware::On`] and the default [`NodeAware::Auto`]) gives the same bits as
/// [`CommOpts::legacy`] at lengths around `allgather_max`, [`lamellar_solvers::comm::NODE_AWARE_SMALL`] and the
/// 8192-word round, over consecutive calls (both slots) with tree calls in between.
fn node(cx: &mut Ctx) -> R {
    let me = cx.me;
    let mut legacy = TeamComm::with_opts(&cx.team, CommOpts::legacy()).map_err(e2s)?;
    let mut on = TeamComm::with_opts(&cx.team, CommOpts::default().with_node_aware(NodeAware::On))
        .map_err(e2s)?;
    let mut auto = TeamComm::with_opts(&cx.team, CommOpts::default()).map_err(e2s)?;
    // the node-aware rounds with team barriers instead of flags
    let mut on_bar = TeamComm::with_opts(
        &cx.team,
        CommOpts::default()
            .with_node_aware(NodeAware::On)
            .with_tree_sync(TreeSync::Barrier),
    )
    .map_err(e2s)?;
    let mut total = 0usize;
    for len in [65usize, 100, 1152, 1153, 4096, 8192, 8193, 20000] {
        for rep in 0..3u64 {
            let seed = 0x40de ^ (len as u64) << 8 ^ rep;
            let x: Vec<f64> = (0..len).map(|i| val(seed, me, i)).collect();
            let (mut a, mut b, mut c, mut d) = (x.clone(), x.clone(), x.clone(), x);
            legacy.allreduce_sum(&mut a).map_err(e2s)?;
            on.allreduce_sum(&mut b).map_err(e2s)?;
            auto.allreduce_sum(&mut c).map_err(e2s)?;
            on_bar.allreduce_sum(&mut d).map_err(e2s)?;
            ensure!(
                a.iter().zip(&d).all(|(p, q)| p.to_bits() == q.to_bits()),
                "node-aware (barriers) f64 len {len}: differs from the legacy all-reduce"
            );
            ensure!(
                a.iter().zip(&b).all(|(p, q)| p.to_bits() == q.to_bits()),
                "node-aware f64 len {len}: differs from the legacy all-reduce"
            );
            ensure!(
                a.iter().zip(&c).all(|(p, q)| p.to_bits() == q.to_bits()),
                "default (auto) f64 len {len}: differs from the legacy all-reduce"
            );
            let y: Vec<u64> = (0..len)
                .map(|i| mix(seed ^ (me as u64) << 40 ^ i as u64))
                .collect();
            let (mut a, mut b) = (y.clone(), y);
            legacy.allreduce_u64(&mut a, ReduceOp::Max).map_err(e2s)?;
            on.allreduce_u64(&mut b, ReduceOp::Max).map_err(e2s)?;
            ensure!(a == b, "node-aware u64 len {len}: differs");
            // a tree call in between (the tree keeps its own slots and epochs)
            let mut z = [me as f64];
            on.allreduce_sum(&mut z).map_err(e2s)?;
            total += 1;
        }
    }
    if me == 0 {
        println!(
            "  node: {total} reductions compared, node groups {:?} (auto {:?})",
            on.node_group(),
            auto.node_group()
        );
    }
    Ok(())
}

/// check_agreement: equal values pass; one bit on the last PE fails on every PE.
/// The tree reduction (both synchronizations, the flag one with stress delays) gives the same bits as the default
/// all-gather for every length up to `tree_max` (and past it, where it falls back), for f64 sums and the u64 ops,
/// over many consecutive calls (both slots, several epochs).
fn tree(cx: &mut Ctx) -> R {
    let me = cx.me;
    let syncs = [
        TreeSync::Barrier,
        TreeSync::EpochFlag {
            timeout_s: 120.0,
            stress: true,
        },
    ];
    let mut total = 0usize;
    for sync in syncs {
        let mut tc = TeamComm::with_opts(
            &cx.team,
            CommOpts::tree().with_tree_max(64).with_tree_sync(sync),
        )
        .map_err(e2s)?;
        for len in (1usize..=66).chain([4096]) {
            for rep in 0..3u64 {
                let seed = 0x7ee ^ (len as u64) << 8 ^ rep;
                let x: Vec<f64> = (0..len).map(|i| val(seed, me, i)).collect();
                let (mut a, mut b) = (x.clone(), x);
                cx.comm.allreduce_sum(&mut a).map_err(e2s)?;
                tc.allreduce_sum(&mut b).map_err(e2s)?;
                ensure!(
                    a.iter().zip(&b).all(|(p, q)| p.to_bits() == q.to_bits()),
                    "{sync:?} f64 len {len}: the tree differs from the all-gather"
                );
                for op in [ReduceOp::Sum, ReduceOp::Max, ReduceOp::Or] {
                    let y: Vec<u64> = (0..len)
                        .map(|i| mix(seed ^ (me as u64) << 40 ^ i as u64))
                        .collect();
                    let (mut a, mut b) = (y.clone(), y);
                    cx.comm.allreduce_u64(&mut a, op).map_err(e2s)?;
                    tc.allreduce_u64(&mut b, op).map_err(e2s)?;
                    ensure!(a == b, "{sync:?} u64 {op:?} len {len}: the tree differs");
                }
                total += 1;
            }
        }
        let used = tc.stats().tree_reductions;
        if me == 0 {
            println!("  tree {sync:?}: {total} reductions compared, {used} went by the tree");
        }
        ensure!(cx.np == 1 || used > 0, "the tree was never used");
    }
    Ok(())
}

fn agree(cx: &mut Ctx) -> R {
    check_agreement(&mut cx.comm, &[1, 2, u64::MAX, 0xdead_beef]).map_err(e2s)?;
    if cx.np >= 2 {
        let v = if cx.me == cx.np - 1 { 1u64 << 40 } else { 0 };
        let r = check_agreement(&mut cx.comm, &[7, v, 9]);
        ensure!(
            matches!(r, Err(CommError::Disagreement { index: 1 })),
            "expected Disagreement at 1 on every PE, got {r:?}"
        );
    }
    Ok(())
}

/// Partition::from_local_rows with empty PEs; the same offsets on every PE.
fn layout(cx: &mut Ctx) -> R {
    let rows = if cx.me % 2 == 1 { 0 } else { 3 + cx.me as u64 };
    let p = Partition::from_local_rows(&mut cx.comm, rows).map_err(e2s)?;
    ensure!(
        p.np() == cx.np && p.len_of(cx.me) as u64 == rows,
        "local rows"
    );
    check_agreement(&mut cx.comm, p.offsets()).map_err(e2s)?;
    let exp: u64 = (0..cx.np)
        .map(|q| if q % 2 == 1 { 0 } else { 3 + q as u64 })
        .sum();
    ensure!(p.n() == exp, "n = {} != {exp}", p.n());
    Ok(())
}

// ------------------------------------------------------------------------------------------------ evolutions

/// Distributed run of `s` from `psi0` (the global vector; each PE takes its block): the gathered outputs on the root.
fn run_dist<S: Stencil + Copy>(
    cx: &mut Ctx,
    s: S,
    part: Partition,
    part_rows: usize,
    psi0: &[c64],
    times: &[f64],
    opts: &KrylovOpts,
) -> Result<(Vec<Vec<c64>>, KrylovStats), String> {
    let mut op =
        Distributed::new(&cx.team, s, part, part_rows, HaloOpts::default()).map_err(e2s)?;
    let r = op.rows();
    let mut psi = psi0[r.start as usize..r.end as usize].to_vec();
    let mut outs = Vec::new();
    let st = Evolver::new(opts.clone())
        .map_err(e2s)?
        .evolve(&mut op, &mut cx.comm, &mut psi, times, |op, _, _, p| {
            if let Some(g) = op.halo.gather_to_root_c64(p)? {
                outs.push(g);
            }
            Ok(())
        })
        .map_err(e2s)?;
    Ok((outs, st.stats))
}

fn run_serial<S: Stencil>(
    s: S,
    psi0: &[c64],
    times: &[f64],
    opts: &KrylovOpts,
) -> Result<Vec<Vec<c64>>, String> {
    let mut psi = psi0.to_vec();
    let mut outs = Vec::new();
    let _ = lamellar_solvers::krylov::evolve(
        &mut Serial(s),
        &mut lamellar_solvers::comm::SerialComm,
        &mut psi,
        times,
        opts,
        |_, _, _, p| {
            outs.push(p.to_vec());
            Ok(())
        },
    )
    .map_err(e2s)?;
    Ok(outs)
}

/// Tier 2 against the serial run (and bitwise on one PE); a digest for tier 1 across backends.
fn compare(cx: &Ctx, name: &str, dist: &[Vec<c64>], serial: &[Vec<c64>], bound: f64) -> R {
    if cx.me != 0 {
        return Ok(());
    }
    ensure!(
        dist.len() == serial.len(),
        "{name}: {} outputs vs {}",
        dist.len(),
        serial.len()
    );
    // relative to the state's norm (the documented tier-2 bound is for unit-norm states)
    let scale = serial
        .iter()
        .map(|v| v.iter().map(|z| z.norm_sqr()).sum::<f64>().sqrt())
        .fold(1.0, f64::max);
    let dev = dist
        .iter()
        .zip(serial)
        .map(|(a, b)| max_diff(a, b))
        .fold(0.0, f64::max)
        / scale;
    let same = dist.iter().zip(serial).all(|(a, b)| digest(a) == digest(b));
    println!("  {name}: max |psi_P - psi_serial| / |psi| = {dev:.3e} (bitwise equal: {same})");
    ensure!(dev <= bound, "{name}: deviation {dev:e} > {bound:e}");
    let all: Vec<c64> = dist.iter().flatten().copied().collect();
    cx.digest(name, digest(&all));
    Ok(())
}

fn neel(l: u32) -> Vec<c64> {
    let s: u64 = (0..l).filter(|i| i % 2 == 1).map(|i| 1u64 << i).sum();
    let mut v = vec![c64::new(0.0, 0.0); 1 << l];
    v[s as usize] = c64::new(1.0, 0.0);
    v
}

fn wave(n: usize) -> Vec<c64> {
    let mut v: Vec<c64> = (0..n)
        .map(|i| c64::new((i as f64 * 0.37).sin(), (i as f64 * 0.11).cos() * 0.5))
        .collect();
    let s = v.iter().map(|z| z.norm_sqr()).sum::<f64>().sqrt();
    v.iter_mut().for_each(|z| *z /= s);
    v
}

/// XX (tight-binding) chain over several chunks and the Heisenberg chain with scattered ghosts, with
/// check_agreement on.
fn xx(cx: &mut Ctx) -> R {
    let times = [0.5, 1.0, 2.0, 3.5];
    let opts = KrylovOpts::new(30, 1e-10).with_check_agreement(true);
    let ch = Chain {
        n: 50_000,
        j: 1.0,
        mu: 0.1,
    };
    let psi0 = wave(ch.n as usize);
    let part = Partition::equal(ch.n, cx.np).map_err(e2s)?;
    let (d, st) = run_dist(cx, ch, part, 0, &psi0, &times, &opts)?;
    let s = if cx.me == 0 {
        run_serial(ch, &psi0, &times, &opts)?
    } else {
        Vec::new()
    };
    compare(cx, "xx-chain", &d, &s, TIER2)?;
    check_agreement(
        &mut cx.comm,
        &[
            st.counts.builds,
            st.counts.matvecs,
            st.counts.max_err.to_bits(),
        ],
    )
    .map_err(e2s)?;

    let h = Xxz {
        l: 14,
        j: 1.0,
        delta: 1.0,
    };
    let psi0 = neel(h.l);
    let part = Partition::equal(h.n(), cx.np).map_err(e2s)?;
    let (d, _) = run_dist(cx, h, part, 0, &psi0, &times, &opts)?;
    let s = if cx.me == 0 {
        run_serial(h, &psi0, &times, &opts)?
    } else {
        Vec::new()
    };
    compare(cx, "heisenberg-14", &d, &s, TIER2)?;
    Ok(())
}

/// One halo part vs many parts (and an uneven partition): bitwise equal results.
fn parts(cx: &mut Ctx) -> R {
    let times = [0.7, 1.4];
    let opts = KrylovOpts::new(25, 1e-10);
    let h = Xxz {
        l: 12,
        j: 1.0,
        delta: 0.5,
    };
    let psi0 = neel(h.l);
    let part = Partition::equal(h.n(), cx.np).map_err(e2s)?;
    let (a, _) = run_dist(cx, h, part.clone(), 0, &psi0, &times, &opts)?;
    let (b, _) = run_dist(cx, h, part, 97, &psi0, &times, &opts)?;
    // an uneven partition: PE p holds a share proportional to p + 1
    let w: u64 = (1..=cx.np as u64).sum();
    let mut off = vec![0u64];
    for p in 0..cx.np as u64 {
        off.push(if p + 1 == cx.np as u64 {
            h.n()
        } else {
            off[p as usize] + h.n() * (p + 1) / w
        });
    }
    let (c, _) = run_dist(
        cx,
        h,
        Partition::from_offsets(off).map_err(e2s)?,
        33,
        &psi0,
        &times,
        &opts,
    )?;
    if cx.me == 0 {
        let da: Vec<u64> = a.iter().map(|v| digest(v)).collect();
        let db: Vec<u64> = b.iter().map(|v| digest(v)).collect();
        ensure!(da == db, "many halo parts differ from one part");
        let dev = a
            .iter()
            .zip(&c)
            .map(|(x, y)| max_diff(x, y))
            .fold(0.0, f64::max);
        println!(
            "  parts: one vs 97-row parts bitwise equal; uneven partition deviates by {dev:.3e}"
        );
        ensure!(dev <= TIER2, "uneven partition deviates by {dev:e}");
    }
    Ok(())
}

/// Heat equation, against the exact discrete solution and the serial run.
fn heat(cx: &mut Ctx) -> R {
    let hs = Heat {
        nx: 128,
        ny: 100,
        kappa: 0.1,
    };
    let (nx, ny) = (hs.nx as usize, hs.ny as usize);
    let (hx, hy) = (1.0 / (nx + 1) as f64, 1.0 / (ny + 1) as f64);
    let pi = std::f64::consts::PI;
    let m: Vec<c64> = (0..nx * ny)
        .map(|k| {
            c64::new(
                ((k % nx + 1) as f64 * pi * hx).sin() * ((k / nx + 1) as f64 * 2.0 * pi * hy).sin(),
                0.0,
            )
        })
        .collect();
    let lam = hs.kappa
        * (4.0 / (hx * hx) * (pi * hx / 2.0).sin().powi(2)
            + 4.0 / (hy * hy) * (pi * hy).sin().powi(2));
    let times = [0.01, 0.1, 0.3];
    let opts = KrylovOpts::new(30, 1e-11).with_evolution(Evolution::Diffusive);
    let part = Partition::equal(hs.n(), cx.np).map_err(e2s)?;
    let (d, _) = run_dist(cx, hs, part, 0, &m, &times, &opts)?;
    if cx.me == 0 {
        let mut err = 0.0f64;
        for (o, t) in d.iter().zip(times) {
            let f = (-t * lam).exp();
            err = err.max(
                o.iter()
                    .zip(&m)
                    .map(|(a, b)| (a - b * f).norm())
                    .fold(0.0, f64::max),
            );
        }
        println!("  heat2d: max |u - exact| = {err:.3e}");
        ensure!(
            err <= 1e-9,
            "heat2d deviates from the exact solution by {err:e}"
        );
    }
    let s = if cx.me == 0 {
        run_serial(hs, &m, &times, &opts)?
    } else {
        Vec::new()
    };
    compare(cx, "heat2d", &d, &s, TIER2)
}

/// One PE fails at its third product: every PE returns an error (Operator there, Remote elsewhere) within the time
/// limit, and the team stays usable.
fn fail(cx: &mut Ctx) -> R {
    let ch = Chain {
        n: 20_000,
        j: 1.0,
        mu: 0.0,
    };
    let part = Partition::equal(ch.n, cx.np).map_err(e2s)?;
    let inner =
        Distributed::new(&cx.team, ch, part.clone(), 0, HaloOpts::default()).map_err(e2s)?;
    let pe = cx.np - 1;
    let mut op = FailAt {
        inner,
        pe,
        at: 3,
        me: cx.me,
        count: 0,
    };
    let psi0 = wave(ch.n as usize);
    let r = op.inner.rows();
    let mut psi = psi0[r.start as usize..r.end as usize].to_vec();
    let t0 = Instant::now();
    let res = Evolver::new(KrylovOpts::new(30, 1e-10))
        .map_err(e2s)?
        .evolve(
            &mut op,
            &mut cx.comm,
            &mut psi,
            &[1.0, 2.0],
            |_, _, _, _| Ok(()),
        );
    let dt = t0.elapsed().as_secs_f64();
    match (&res, cx.me == pe) {
        (Err(KrylovError::Operator(OpError::Injected)), true)
        | (Err(KrylovError::Remote), false) => {}
        _ => return Err(format!("PE {}: unexpected {res:?}", cx.me)),
    }
    println!(
        "  fail: PE {} returned {:?} after {dt:.3}s",
        cx.me,
        res.err().map(|e| e.to_string())
    );
    ensure!(dt < 30.0, "returned after {dt}s");
    // a layout misfit on the last PE (its range starts one row late): Shape there, Remote elsewhere
    struct Lay(std::ops::Range<u64>, u64);
    impl lamellar_solvers::krylov::DistOperator for Lay {
        fn global_len(&self) -> u64 {
            self.1
        }
        fn local_range(&self) -> std::ops::Range<u64> {
            self.0.clone()
        }
    }
    let mut lr = part.range(cx.me);
    if cx.me == pe {
        lr.start += 1;
    }
    let lay = check_layout::<_, _, lamellar_solvers::KrylovFailure>(&Lay(lr, ch.n), &mut cx.comm);
    match (&lay, cx.me == pe) {
        (Err(KrylovError::Shape { what: "layout", .. }), true)
        | (Err(KrylovError::Remote), false) => {}
        _ => return Err(format!("PE {}: layout check {lay:?}", cx.me)),
    }
    let good = check_layout::<_, _, lamellar_solvers::KrylovFailure>(
        &Lay(part.range(cx.me), ch.n),
        &mut cx.comm,
    )
    .map_err(e2s)?;
    ensure!(good == part, "check_layout {good:?} != {part:?}");
    // the team is still usable
    let s: Vec<c64> = (0..ch.n as usize)
        .map(|i| c64::new(1.0 / (1.0 + i as f64), 0.0))
        .collect();
    run_dist(cx, ch, part, 0, &s, &[0.5], &KrylovOpts::new(20, 1e-10)).map(|_| ())
}

/// n < P (some PEs own no rows): evolve with a checkpoint every step, load the last one, compare.
fn empty(cx: &mut Ctx, dir: &Path) -> R {
    if cx.np < 2 {
        if cx.me == 0 {
            println!("  empty: skipped (needs 2 or more PEs)");
        }
        return Ok(());
    }
    let ch = Chain {
        n: (cx.np - 1) as u64,
        j: 1.0,
        mu: 0.3,
    };
    let part = Partition::equal(ch.n, cx.np).map_err(e2s)?;
    let mut op =
        Distributed::new(&cx.team, ch, part.clone(), 0, HaloOpts::default()).map_err(e2s)?;
    let r = op.rows();
    let psi0: Vec<c64> = (0..ch.n).map(|i| c64::new(1.0, i as f64)).collect();
    let mut psi = psi0[r.start as usize..r.end as usize].to_vec();
    let times = [0.3, 0.9];
    let opts = KrylovOpts::new(8, 1e-12);
    let cfg = CheckpointConfig::new(dir.join("empty"), 11);
    let mut ck = Checkpointer::new(&mut cx.comm, cfg, r.start, psi.len(), ch.n, &opts, &times)
        .map_err(e2s)?;
    let mut last = Vec::new();
    let _ = Evolver::new(opts.clone())
        .map_err(e2s)?
        .evolve_resumable(
            &mut op,
            &mut cx.comm,
            &mut psi,
            &times,
            None,
            |op, _, _, p| {
                if let Some(g) = op.halo.gather_to_root_c64(p)? {
                    last = g;
                }
                Ok(())
            },
            |_, comm, at| Ok(ck.write(comm, &at, Some(b"empty"))?),
        )
        .map_err(e2s)?;
    let mut back = vec![c64::new(0.0, 0.0); psi.len()];
    match ck.load(&mut cx.comm, &mut back).map_err(e2s)? {
        Resume::Resumed { start, .. } => {
            ensure!(start.cursor.ti == times.len(), "cursor {:?}", start.cursor)
        }
        o => return Err(format!("expected Resumed, got {o:?}")),
    }
    ensure!(digest(&back) == digest(&psi), "loaded block differs");
    if cx.me == 0 {
        let s = run_serial(ch, &psi0, &times, &opts)?;
        let dev = max_diff(&last, &s[1]);
        println!(
            "  empty: n = {} on {} PEs, max deviation {dev:.3e}",
            ch.n, cx.np
        );
        ensure!(dev <= TIER2, "deviation {dev:e}");
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------ checkpoints

type Problem = (Chain, Partition, Vec<c64>, Vec<f64>, KrylovOpts);

fn ckpt_problem(np: usize) -> Result<Problem, String> {
    let ch = Chain {
        n: 40_000,
        j: 1.0,
        mu: 0.05,
    };
    let part = Partition::equal(ch.n, np).map_err(e2s)?;
    let times: Vec<f64> = (1..=6).map(|k| k as f64 * 0.75).collect();
    Ok((
        ch,
        part,
        wave(ch.n as usize),
        times,
        KrylovOpts::new(10, 1e-9),
    ))
}

/// A run with a checkpoint after every step. `stop_after`: return a callback error after that many checkpoints;
/// `die_after`: exit the process right after that checkpoint (all PEs); `resume`: load first. Returns the digest of
/// the final state (gathered) and of all outputs after the start.
fn ckpt_run(
    cx: &mut Ctx,
    dir: &Path,
    slots: Slots,
    resume: bool,
    stop_after: Option<u64>,
    die_after: Option<u64>,
) -> Result<Option<(u64, Vec<u64>)>, String> {
    let (ch, part, psi0, times, opts) = ckpt_problem(cx.np)?;
    let mut op = Distributed::new(&cx.team, ch, part, 0, HaloOpts::default()).map_err(e2s)?;
    let r = op.rows();
    let mut psi = psi0[r.start as usize..r.end as usize].to_vec();
    let cfg = CheckpointConfig::new(dir, 0xc0ffee).with_slots(slots);
    let mut ck = Checkpointer::new(&mut cx.comm, cfg, r.start, psi.len(), ch.n, &opts, &times)
        .map_err(e2s)?;
    let start: Option<Start<Cursor, KrylovCounts>> = if resume {
        match ck.load(&mut cx.comm, &mut psi).map_err(e2s)? {
            Resume::Resumed { start, .. } => Some(start),
            o => return Err(format!("expected a checkpoint, got {o:?}")),
        }
    } else {
        None
    };
    let mut outs = Vec::new();
    let mut written = 0u64;
    let team = cx.team.clone();
    let res = Evolver::new(opts).map_err(e2s)?.evolve_resumable(
        &mut op,
        &mut cx.comm,
        &mut psi,
        &times,
        start,
        |op, _, _, p| {
            if let Some(g) = op.halo.gather_to_root_c64(p)? {
                outs.push(digest(&g));
            }
            Ok(())
        },
        |_, comm, at| {
            ck.write(comm, &at, None)?;
            written += 1;
            if die_after == Some(written) {
                // a kill right after a published checkpoint: no drops, no world teardown
                comm.barrier()?;
                team.barrier();
                std::thread::sleep(std::time::Duration::from_millis(500));
                std::process::exit(42);
            }
            if stop_after == Some(written) {
                return Err("stop".into());
            }
            Ok(())
        },
    );
    match res {
        Ok(_) => {}
        Err(KrylovError::Callback(_)) | Err(KrylovError::Remote) if stop_after.is_some() => {
            return Ok(None);
        }
        Err(e) => return Err(e.to_string()),
    }
    let g = op.halo.gather_to_root_c64(&psi).map_err(e2s)?;
    Ok(Some((g.map(|v| digest(&v)).unwrap_or(0), outs)))
}

/// Stop after 3 checkpoints, resume in the same process, compare bitwise with an uninterrupted run; both slot modes.
fn ckpt_inproc(cx: &mut Ctx, dir: &Path) -> R {
    let full = ckpt_run(cx, &dir.join("full"), Slots::Two, false, None, None)?.ok_or("full")?;
    for (name, slots) in [("two", Slots::Two), ("one", Slots::One)] {
        let d = dir.join(name);
        ensure!(
            ckpt_run(cx, &d, slots, false, Some(3), None)?.is_none(),
            "stop"
        );
        let (fin, outs) = ckpt_run(cx, &d, slots, true, None, None)?.ok_or("resume")?;
        if cx.me == 0 {
            ensure!(fin == full.0, "{name}: final state differs after resume");
            ensure!(
                full.1.ends_with(&outs),
                "{name}: outputs after resume differ"
            );
            println!(
                "  ckpt {name}: resumed after 3 checkpoints, {} outputs, bitwise equal",
                outs.len()
            );
        }
    }
    cx.digest("ckpt-final", full.0);
    Ok(())
}

/// The cross-process form: `full` (no resume), `die:K` (exit after checkpoint K), `resume`.
fn ckpt(cx: &mut Ctx, dir: &Path, mode: &str) -> R {
    let r = match mode {
        "full" => ckpt_run(cx, dir, Slots::Two, false, None, None)?,
        "resume" => ckpt_run(cx, dir, Slots::Two, true, None, None)?,
        m => {
            let k: u64 = m.strip_prefix("die:").ok_or("mode")?.parse().map_err(e2s)?;
            ckpt_run(cx, dir, Slots::Two, false, None, Some(k))?
        }
    };
    let (fin, _) = r.ok_or("no result")?;
    cx.digest(&format!("ckpt-{mode}"), fin);
    Ok(())
}

/// A crashed write followed by a resumed write, `rounds` times per crash point (AfterBlocks, AfterDirRename), all in
/// one directory shared by the nodes: each round a checkpointer with the crash point fails in its write (leaving
/// `.step-N.tmp`, or `step-N` without `LATEST`, holding every PE's block), then a new checkpointer loads the latest
/// checkpoint and writes the next one, which must succeed and be loadable. Reports the number the resumed write used.
fn ckpt_reuse(cx: &mut Ctx, dir: &Path, rounds: usize) -> R {
    let len = 64usize;
    let lo = (cx.me * len) as u64;
    let ng = (cx.np * len) as u64;
    let mk = |comm: &mut TeamComm, at: Option<CrashPoint>| {
        let mut c = CheckpointConfig::new(dir, 0x7265_7573);
        if let Some(at) = at {
            c = c.with_crash_point(at);
        }
        Checkpointer::with_identity(comm, c, lo, len, ng, Vec::new()).map_err(e2s)
    };
    let block = |v: u64| {
        (0..len as u64)
            .map(|i| v * 1_000_000 + lo + i)
            .collect::<Vec<u64>>()
    };
    let mut buf = vec![0u64; len];
    let mut v = 1u64;
    mk(&mut cx.comm, None)?
        .write_blocks(&mut cx.comm, &block(v), &[], None)
        .map_err(e2s)?;
    let mut fails = 0usize;
    for round in 0..rounds {
        for at in [CrashPoint::AfterBlocks, CrashPoint::AfterDirRename] {
            let mut k = mk(&mut cx.comm, Some(at))?;
            ensure!(
                k.write_blocks(&mut cx.comm, &block(v + 1), &[], None)
                    .is_err(),
                "round {round} {at:?}: the crash point did not fire"
            );
            drop(k);
            let mut k = mk(&mut cx.comm, None)?;
            let got = k.load_blocks(&mut cx.comm, &mut buf).map_err(e2s)?;
            ensure!(
                matches!(got, BlockResume::Resumed { .. }) && buf == block(v),
                "round {round} {at:?}: resume did not give the last published block"
            );
            let n = k.next_step();
            match k.write_blocks(&mut cx.comm, &block(v + 1), &[], None) {
                Ok(()) => v += 1,
                Err(e) => {
                    fails += 1;
                    eprintln!(
                        "PE {}: round {round} {at:?}: resumed write of {n}: {e}",
                        cx.me
                    );
                    // start the next round from a clean directory state
                    let mut k = mk(&mut cx.comm, None)?;
                    k.load_blocks(&mut cx.comm, &mut buf).map_err(e2s)?;
                    k.write_blocks(&mut cx.comm, &block(v), &[], None)
                        .map_err(e2s)?;
                    continue;
                }
            }
            let mut k = mk(&mut cx.comm, None)?;
            k.load_blocks(&mut cx.comm, &mut buf).map_err(e2s)?;
            ensure!(
                buf == block(v),
                "round {round} {at:?}: reload after the resumed write"
            );
        }
    }
    if cx.me == 0 {
        println!(
            "  ckpt-reuse: {fails} of {} resumed writes failed",
            2 * rounds
        );
    }
    ensure!(fails == 0, "{fails} resumed writes failed");
    Ok(())
}

// ------------------------------------------------------------------------------------------------ main

fn run(cx: &mut Ctx, cmd: &str, rest: &[String]) -> R {
    let dir = || -> Result<PathBuf, String> {
        rest.first()
            .map(PathBuf::from)
            .ok_or("needs a directory".into())
    };
    match cmd {
        "lseda" => lseda_tests::run(&cx.team, &mut cx.comm),
        "fold" => fold(cx),
        "tree" => tree(cx),
        "node" => node(cx),
        "agree" => agree(cx),
        "layout" => layout(cx),
        "xx" => xx(cx),
        "parts" => parts(cx),
        "heat" => heat(cx),
        "fail" => fail(cx),
        "empty" => empty(cx, &dir()?),
        "ckpt-inproc" => ckpt_inproc(cx, &dir()?),
        "ckpt-reuse" => ckpt_reuse(
            cx,
            &dir()?,
            rest.get(1).map_or(Ok(20), |s| s.parse()).map_err(e2s)?,
        ),
        "ckpt" => ckpt(
            cx,
            &dir()?,
            rest.get(1).map(String::as_str).unwrap_or("full"),
        ),
        "modp-spmv" => modp_tests::spmv(&cx.team, &mut cx.comm),
        "modp-wiedemann" => {
            for (name, d) in modp_tests::wiedemann(&mut cx.comm)? {
                cx.digest(&name, d);
            }
            Ok(())
        }
        "modp-fail" => modp_tests::fail(&mut cx.comm),
        "modp-kill" => {
            let mode = rest.get(1).map(String::as_str).unwrap_or("full");
            let (r, resumed) = modp_tests::kill(&mut cx.comm, &dir()?, mode)?;
            if cx.me == 0 {
                println!("  modp-kill {mode}: rank {r} resumed {resumed}");
            }
            cx.digest(
                &format!(
                    "modp-kill-rank-{}",
                    if mode == "full" { "full" } else { "run" }
                ),
                r,
            );
            Ok(())
        }
        "s1-oracle" => s1_oracle::run(&mut cx.comm, rest),
        "s1-bench" => s1_bench::run(&mut cx.comm, rest),
        "s4-oracle" => s4_oracle::run(&mut cx.comm, rest),
        "s2" => {
            for (name, d) in s2::run(&mut cx.comm, rest)? {
                cx.digest(&name, d);
            }
            Ok(())
        }
        "s2-ckpt-rate" => s2::ckpt_rate(&mut cx.comm, rest),
        "s2-oracle" => s2::oracle(&mut cx.comm, rest),
        "s4-bench" => s4_bench::run(&mut cx.comm, rest),
        "allreduce-bench" => allreduce_bench(cx, rest),
        "modp-ckpt" => {
            let r = modp_tests::ckpt(&mut cx.comm, &dir()?)?;
            cx.digest("modp-ckpt-rank", r);
            Ok(())
        }
        c => Err(format!("unknown subcommand {c}")),
    }
}

/// The communicator options of the harness: the default, or `SOLVERS_COMM=legacy` (the earlier
/// all-gather default), then (experiments) `SOLVERS_COMM_TREE_MAX` words by the tree with `SOLVERS_COMM_TREE_SYNC=barrier`
/// or `flag`, the all-gather / reduce-scatter switch at `SOLVERS_COMM_ALLGATHER_MAX` words, and the node-aware
/// reduce-scatter with `SOLVERS_COMM_NODE=1`, each only if set.
fn comm_opts_from_env() -> CommOpts {
    let num = |k: &str| -> Option<usize> { std::env::var(k).ok().and_then(|s| s.parse().ok()) };
    let mut o = match std::env::var("SOLVERS_COMM").as_deref() {
        Ok("legacy") => CommOpts::legacy(),
        _ => CommOpts::default(),
    };
    if let Some(m) = num("SOLVERS_COMM_TREE_MAX") {
        o = o.with_tree_max(m);
    }
    match std::env::var("SOLVERS_COMM_TREE_SYNC").as_deref() {
        Ok("flag") => {
            o = o.with_tree_sync(TreeSync::EpochFlag {
                timeout_s: 300.0,
                stress: false,
            })
        }
        Ok("barrier") => o = o.with_tree_sync(TreeSync::Barrier),
        _ => {}
    }
    if let Some(m) = num("SOLVERS_COMM_ALLGATHER_MAX") {
        o = o.with_allgather_max(m);
    }
    match std::env::var("SOLVERS_COMM_NODE").as_deref() {
        Ok("1") => o = o.with_node_aware(NodeAware::On),
        Ok("0") => o = o.with_node_aware(NodeAware::Off),
        _ => {}
    }
    o
}

/// The all-reduce micro-benchmark: `allreduce-bench [WORDS,..] [ITERS]`. For each communicator (`default`: the
/// harness communicator; `node`: the default with [`NodeAware::On`]; `node-bar`: the same with team barriers
/// ([`TreeSync::Barrier`]) instead of epoch flags; `flat`: the default with [`NodeAware::Off`];
/// `gather`: [`CommOpts::legacy`], the earlier all-gather default) and each size, `ITERS` timed f64 all-reduces after 10 untimed ones; one `ARBENCH` line each (mean
/// microseconds per call over the PEs and the max over the PEs of the per-PE mean; the per-PE median and 90th
/// percentile of the calls, mean and max over the PEs; the longest call; with the comm profile on, the mean split
/// into waiting for the other PEs and the rest). Also the team barrier alone.
fn allreduce_bench(cx: &mut Ctx, rest: &[String]) -> R {
    use lamellar_solvers::comm::profile;
    let sizes: Vec<usize> = rest
        .first()
        .map(|s| s.split(',').filter_map(|x| x.parse().ok()).collect())
        .unwrap_or_else(|| vec![1, 24, 576, 1152, 2304, 5184]);
    let iters: usize = rest.get(1).and_then(|s| s.parse().ok()).unwrap_or(200);
    let (me, np) = (cx.me, cx.np);
    let stats = |cx: &mut Ctx, v: f64| -> Result<(f64, f64), String> {
        let mut s = [v];
        cx.comm.allreduce_sum(&mut s).map_err(e2s)?;
        let mut m = [v.to_bits()];
        cx.comm.allreduce_u64(&mut m, ReduceOp::Max).map_err(e2s)?;
        Ok((s[0] / np as f64, f64::from_bits(m[0])))
    };
    // per-call microseconds of this PE: (median, 90th percentile, max)
    let pct = |t: &mut Vec<f64>| -> (f64, f64, f64) {
        t.sort_by(f64::total_cmp);
        let at = |q: f64| t[((t.len() - 1) as f64 * q).round() as usize];
        (at(0.5), at(0.9), at(1.0))
    };
    // the barrier alone
    for _ in 0..10 {
        cx.team.barrier();
    }
    let mut tc = Vec::with_capacity(iters);
    let t0 = Instant::now();
    for _ in 0..iters {
        let t1 = Instant::now();
        cx.team.barrier();
        tc.push(t1.elapsed().as_secs_f64() * 1e6);
    }
    let per = t0.elapsed().as_secs_f64() / iters as f64 * 1e6;
    let (p50, p90, pmax) = pct(&mut tc);
    let (mean, max) = stats(cx, per)?;
    let (p50m, p50x) = stats(cx, p50)?;
    let (p90m, _) = stats(cx, p90)?;
    let (_, pmaxx) = stats(cx, pmax)?;
    if me == 0 {
        println!(
            "ARBENCH variant=barrier np={np} words=0 iters={iters} us_mean={mean:.2} us_max={max:.2} \
             p50_mean={p50m:.2} p50_max={p50x:.2} p90_mean={p90m:.2} call_max={pmaxx:.0}"
        );
    }
    // the harness communicator, the node path forced on, the flat reduce-scatter (the default without the node
    // path) and the earlier all-gather default
    let variants: [(&str, Option<CommOpts>); 5] = [
        ("default", None),
        (
            "node",
            Some(CommOpts::default().with_node_aware(NodeAware::On)),
        ),
        (
            "node-bar",
            Some(
                CommOpts::default()
                    .with_node_aware(NodeAware::On)
                    .with_tree_sync(TreeSync::Barrier),
            ),
        ),
        (
            "flat",
            Some(CommOpts::default().with_node_aware(NodeAware::Off)),
        ),
        ("gather", Some(CommOpts::legacy())),
    ];
    for (name, o) in variants {
        let mut own = match o {
            Some(o) => Some(TeamComm::with_opts(&cx.team, o).map_err(e2s)?),
            None => None,
        };
        if me == 0 && name == "node" {
            println!(
                "ARBENCH node_group={:?}",
                own.as_ref().and_then(TeamComm::node_group)
            );
        }
        for &n in &sizes {
            let mut x: Vec<f64> = (0..n).map(|i| val(0xa11 ^ n as u64, me, i)).collect();
            let x0 = x.clone();
            let mut run = |x: &mut Vec<f64>| -> Result<(), String> {
                x.copy_from_slice(&x0);
                match own.as_mut() {
                    Some(c) => c.allreduce_sum(x).map_err(e2s),
                    None => cx.comm.allreduce_sum(x).map_err(e2s),
                }
            };
            for _ in 0..10 {
                run(&mut x)?;
            }
            let it = if n > 4096 { iters.div_ceil(2) } else { iters };
            profile::reset();
            let mut tc = Vec::with_capacity(it);
            let t0 = Instant::now();
            for _ in 0..it {
                let t1 = Instant::now();
                run(&mut x)?;
                tc.push(t1.elapsed().as_secs_f64() * 1e6);
            }
            let per = t0.elapsed().as_secs_f64() / it as f64 * 1e6;
            let (p50, p90, pmax) = pct(&mut tc);
            let pr = profile::take();
            let (sync, restt) = pr.phases.iter().fold((0.0, 0.0), |(a, b), (_, p)| {
                (a + p.t_ar_barrier, b + p.t_ar_fetch)
            });
            let digest_x = digest_u64(&x.iter().map(|v| v.to_bits()).collect::<Vec<_>>());
            let (mean, max) = stats(cx, per)?;
            let (smean, _) = stats(cx, sync / it as f64 * 1e6)?;
            let (rmean, _) = stats(cx, restt / it as f64 * 1e6)?;
            let (p50m, p50x) = stats(cx, p50)?;
            let (p90m, _) = stats(cx, p90)?;
            let (_, pmaxx) = stats(cx, pmax)?;
            if me == 0 {
                println!(
                    "ARBENCH variant={name} np={np} words={n} iters={it} us_mean={mean:.2} us_max={max:.2} \
                     sync_us={smean:.2} rest_us={rmean:.2} p50_mean={p50m:.2} p50_max={p50x:.2} \
                     p90_mean={p90m:.2} call_max={pmaxx:.0} digest={digest_x:016x}"
                );
            }
        }
        drop(own);
        cx.team.barrier();
    }
    Ok(())
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).take_while(|a| a != "--").collect();
    // before the world, which pins the main thread to one core (see `pool`)
    if let Err(e) = pool::build_before_world(args.first().map(String::as_str)) {
        eprintln!("{e}");
        std::process::exit(2);
    }
    let world: LamellarWorld = lamellar::LamellarWorldBuilder::new().build();
    let team = world.team();
    let (me, np) = (world.my_pe(), world.num_pes());
    let comm = match TeamComm::with_opts(&team, comm_opts_from_env()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("PE {me}: TeamComm: {e}");
            std::process::exit(2);
        }
    };
    let mut cx = Ctx { team, comm, me, np };
    {
        // the kernels of the Krylov propagator and GMRES (the default options; `LAMELLAR_SOLVERS_SIMD` overrides),
        // checked to agree on every PE, so that every DIGEST line has its configuration
        let kv = lamellar_solvers::krylov::KrylovOpts::new(30, 1e-10).kernel_variant();
        let gv = lamellar_solvers::linear::LinearOpts::default().gmres_kernel_variant();
        let code = |v: lamellar_solvers::outcome::KernelVariant| {
            ["off", "lanes", "lanes-fma", "avx2", "avx2-fma"]
                .iter()
                .position(|n| *n == v.as_str())
                .unwrap_or(9) as u64
        };
        let agreed =
            lamellar_solvers::comm::check_agreement(&mut cx.comm, &[code(kv) * 16 + code(gv)])
                .is_ok();
        if me == 0 {
            println!("CONFIG kernels krylov={kv} gmres={gv} agreed={agreed}");
        }
    }
    let (cmds, rest): (Vec<String>, Vec<String>) = match args.first().map(String::as_str) {
        None | Some("all") => (
            [
                "fold",
                "tree",
                "node",
                "agree",
                "layout",
                "xx",
                "parts",
                "heat",
                "fail",
                "empty",
                "ckpt-inproc",
                "modp-spmv",
                "modp-wiedemann",
                "modp-fail",
                "modp-ckpt",
                "s2",
                "lseda",
            ]
            .map(String::from)
            .to_vec(),
            args.get(1).cloned().into_iter().collect(),
        ),
        Some(c) => (vec![c.to_string()], args[1..].to_vec()),
    };
    let mut failed = false;
    for c in &cmds {
        let t0 = Instant::now();
        let r = run(&mut cx, c, &rest);
        if let Err(e) = &r {
            eprintln!("PE {me}: {c}: {e}");
        }
        let any = any_failed(&mut cx.comm, r.is_err()).unwrap_or(true);
        if me == 0 {
            println!(
                "{} {c} np={np} ({:.2}s)",
                if any { "FAIL" } else { "PASS" },
                t0.elapsed().as_secs_f64()
            );
        }
        failed |= any;
    }
    // drop order: library objects before the world
    drop(cx);
    drop(world);
    if failed {
        std::process::exit(1);
    }
}
