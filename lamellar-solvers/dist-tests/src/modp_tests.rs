//! Distributed tests of `modp` (feature `modp` of lamellar-solvers): SpMV / SpMV^T, repartition and block
//! redistribution bitwise equal to serial; the Wiedemann sequence bitwise equal to the serial one (so the result does
//! not depend on the PE count or the backend); collective failure; checkpoint and resume.

use lamellar::LamellarTeam;
use lamellar_solvers::checkpoint::{CheckpointConfig, CheckpointPolicy};
use lamellar_solvers::comm::{Comm, TeamComm};
use lamellar_solvers::dist::Partition;
use lamellar_solvers::modp::cert::{matrix_id, matrix_id_dist};
use lamellar_solvers::modp::dist::{DistSpmv, SpmvOpts};
use lamellar_solvers::modp::elim;
use lamellar_solvers::modp::field::{Barrett31, Mont64, PrimeField};
use lamellar_solvers::modp::spmm::SpmmModp;
use lamellar_solvers::modp::wiedemann::{
    BmMethod, DistOperator, MinPolyOrRank, ModpOperator, OperatorError, OperatorIdent,
    Preconditioner, RankOperator, RankOperatorOpts, Target, WiedemannCheckpoint, WiedemannOpts,
    block_wiedemann, block_wiedemann_checkpointed, check_apply_block, matrix_berlekamp_massey,
    sequence,
};
use lamellar_solvers::modp::{ModpError, ModpFailure};
use lamellar_solvers::sparse::CsrMatrix;
use lamellar_solvers::sparse::dist::{DistCsr, balanced_layout, redistribute_block};
use std::path::Path;
use std::sync::Arc;

type R = Result<(), String>;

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

const P_BIG: u64 = 4_611_686_018_427_387_847;

fn lcg(s: &mut u64) -> u64 {
    *s = s
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *s >> 17
}

/// A seeded sparse matrix with small entries, zero rows, repeated rows and a dense-ish band, rank-deficient.
fn matrix(m: usize, n: usize, seed: u64) -> CsrMatrix<i32> {
    let mut s = seed;
    let mut rows: Vec<Vec<i64>> = Vec::with_capacity(m);
    for i in 0..m {
        let mut r = vec![0i64; n];
        match i % 11 {
            3 => {}
            7 if i > 0 => r.clone_from(&rows[i - 1]),
            9 if i > 1 => {
                for j in 0..n {
                    r[j] = rows[i - 1][j] - 2 * rows[i - 2][j];
                }
            }
            _ => {
                for _ in 0..4 {
                    let c = (lcg(&mut s) % n as u64) as usize;
                    r[c] = (lcg(&mut s) % 7) as i64 - 3;
                }
                r[i * n / m] += 1;
            }
        }
        rows.push(r);
    }
    let a = CsrMatrix::from_dense(&rows, n);
    a.to_small::<i32>()
        .unwrap_or_else(|_| CsrMatrix::zeros(m, n))
}

/// An uneven layout of `n` over `np` PEs (PE 0 gets little, the middle more, possibly empty ranges).
fn uneven(n: u64, np: usize) -> Partition {
    let w: Vec<u64> = (0..np as u64).map(|k| 1 + (k * 7) % 5).collect();
    let tot: u64 = w.iter().sum();
    let mut off = vec![0u64];
    let mut acc = 0;
    for x in &w {
        acc += x;
        off.push(n * acc / tot);
    }
    Partition::from_offsets(off).unwrap_or_else(|_| Partition::equal(n, np).expect("layout"))
}

fn slice<T: Copy>(v: &[T], r: std::ops::Range<u64>, w: usize) -> Vec<T> {
    v[r.start as usize * w..r.end as usize * w].to_vec()
}

fn spmv_check<F: PrimeField>(
    team: &Arc<LamellarTeam>,
    comm: &mut TeamComm,
    f: F,
    a: &CsrMatrix<i32>,
    rows: Partition,
    cols: Partition,
) -> R
where
    F::Elem: lamellar_solvers::dist::HaloElem,
{
    let _ = team;
    let me = comm.rank();
    let (m, n) = (a.nrows, a.ncols);
    for b in [1usize, 8] {
        let x: Vec<F::Elem> = (0..n * b)
            .map(|i| f.from_u64((i as u64).wrapping_mul(0x9e37_79b9) % 1_000_003))
            .collect();
        let y: Vec<F::Elem> = (0..m * b)
            .map(|i| f.from_u64((i as u64).wrapping_mul(0x85eb_ca6b) % 999_983))
            .collect();
        let mut ys = vec![f.zero(); m * b];
        a.spmm(&f, b, &x, &mut ys, false).map_err(e2s)?;
        let mut xs = vec![f.zero(); n * b];
        a.spmm_t(&f, b, &y, &mut xs, false).map_err(e2s)?;
        let d = DistCsr::from_global(comm, rows.clone(), cols.clone(), a).map_err(e2s)?;
        let mut sp = DistSpmv::new(comm, d, f, SpmvOpts::new(b)).map_err(e2s)?;
        let xl = slice(&x, cols.range(me), b);
        let mut yl = vec![f.zero(); rows.len_of(me) * b];
        sp.apply(&xl, &mut yl).map_err(e2s)?;
        ensure!(yl == slice(&ys, rows.range(me), b), "A x differs (b = {b})");
        let yl2 = slice(&y, rows.range(me), b);
        let mut xl2 = vec![f.zero(); cols.len_of(me) * b];
        sp.apply_t(&yl2, &mut xl2).map_err(e2s)?;
        ensure!(
            xl2 == slice(&xs, cols.range(me), b),
            "A^T y differs (b = {b})"
        );
        // a wrong length on one PE: every PE returns, that PE with Shape
        let bad = if me == 0 {
            vec![f.zero(); xl.len() + 1]
        } else {
            xl.clone()
        };
        let r = sp.apply(&bad, &mut yl);
        ensure!(r.is_err() == (me == 0), "wrong-length apply on PE 0: {r:?}");
        // repartition to the nnz-balanced layout, then apply again
        let d = DistCsr::from_global(comm, rows.clone(), cols.clone(), a).map_err(e2s)?;
        let rr = rows.range(me);
        let wts: Vec<u64> = (rr.start..rr.end)
            .map(|i| a.row(i as usize).0.len() as u64 + 1)
            .collect();
        let bal = balanced_layout(comm, &rows, &wts).map_err(e2s)?;
        let d2 = d.repartition(comm, bal.clone()).map_err(e2s)?;
        ensure!(
            d2.local_global()
                == a.row_block(bal.range(me).start as usize..bal.range(me).end as usize),
            "repartition rows differ"
        );
        let mut sp2 = DistSpmv::new(comm, d2, f, SpmvOpts::new(b)).map_err(e2s)?;
        let mut yb = vec![f.zero(); bal.len_of(me) * b];
        sp2.apply(&xl, &mut yb).map_err(e2s)?;
        ensure!(
            yb == slice(&ys, bal.range(me), b),
            "A x after repartition differs"
        );
        // the block back to the old layout
        let back = redistribute_block(comm, &bal, &rows, b, &yb).map_err(e2s)?;
        ensure!(
            back == slice(&ys, rows.range(me), b),
            "redistribute_block differs"
        );
    }
    Ok(())
}

pub fn spmv(team: &Arc<LamellarTeam>, comm: &mut TeamComm) -> R {
    let np = comm.size();
    for (m, n) in [(97usize, 131usize), (150, 60), (5, 3)] {
        let a = matrix(m, n, 11 + m as u64);
        spmv_check(
            team,
            comm,
            Mont64::new(P_BIG).map_err(e2s)?,
            &a,
            uneven(m as u64, np),
            Partition::equal(n as u64, np).map_err(e2s)?,
        )?;
        spmv_check(
            team,
            comm,
            Barrett31::new(65_521).map_err(e2s)?,
            &a,
            Partition::equal(m as u64, np).map_err(e2s)?,
            uneven(n as u64, np),
        )?;
    }
    Ok(())
}

/// Returns the digest of the sequence (root) for the DIGEST line.
fn seq_check<F: PrimeField>(
    comm: &mut TeamComm,
    f: F,
    a: &CsrMatrix<i32>,
    pre: Preconditioner,
    b: usize,
) -> Result<u64, String>
where
    F::Elem: lamellar_solvers::dist::HaloElem,
{
    let np = comm.size();
    let (m, n) = (a.nrows as u64, a.ncols as u64);
    let d = DistCsr::from_global(comm, uneven(m, np), uneven(n, np), a).map_err(e2s)?;
    let sp = DistSpmv::new(comm, d, f, SpmvOpts::new(b)).map_err(e2s)?;
    let mut op = RankOperator::new(
        sp,
        RankOperatorOpts::default()
            .with_precond(pre)
            .with_precond_seed(77),
    )
    .map_err(e2s)?;
    let opts = WiedemannOpts::new(Target::Rank)
        .with_blocks(b, b)
        .with_seed(5);
    let s = sequence(&mut op, comm, &opts, 0..b, None, |_, _, _| Ok(()))
        .map_err(e2s)?
        .result;
    // the iterative BM, then the default divide-and-conquer BM: the same result on every PE
    let it = opts.clone().with_bm(BmMethod::Iterative);
    let r = block_wiedemann(&mut op, comm, &it).map_err(e2s)?.result;
    let dc = opts.clone();
    ensure!(
        dc.bm == BmMethod::DivideAndConquer { ntt_from: 0 },
        "the default BM is not divide and conquer"
    );
    let r2 = block_wiedemann(&mut op, comm, &dc).map_err(e2s)?.result;
    ensure!(r2 == r, "D&C {r2:?} != Iterative {r:?} ({pre:?}, b = {b})");
    // apply_block equals the column loop over apply (any b, the native width is b)
    {
        let r = op.local_range();
        let nl = (r.end - r.start) as usize;
        for bb in [1usize, b + 1] {
            let x: Vec<F::Elem> = (0..nl * bb)
                .map(|i| f.from_u64((r.start * bb as u64 + i as u64).wrapping_mul(0x9e37) % 65_521))
                .collect();
            ensure!(
                check_apply_block(&mut op, comm, bb, &x).map_err(e2s)?,
                "apply_block != column loop ({pre:?}, width {b}, b = {bb})"
            );
        }
    }
    // the operator identity is partition-independent: equal to the serial operator's
    let id = op.ident(comm).map_err(e2s)?.ok_or("no identity")?;
    let mut dig = 0u64;
    if comm.rank() == 0 {
        let s = s.ok_or("no sequence on the root")?;
        let mut sop = RankOperator::serial(
            a.clone(),
            f,
            RankOperatorOpts::default()
                .with_precond(pre)
                .with_precond_seed(77)
                .with_width(b)
                .with_par(false),
        )
        .map_err(e2s)?;
        let mut sc = lamellar_solvers::comm::SerialComm;
        let ss = sequence(&mut sop, &mut sc, &opts, 0..b, None, |_, _, _| Ok(()))
            .map_err(e2s)?
            .result
            .ok_or("serial")?;
        ensure!(
            s == ss,
            "distributed sequence differs from the serial one ({pre:?}, b = {b})"
        );
        let sid = sop
            .ident(&mut lamellar_solvers::comm::SerialComm)
            .map_err(e2s)?
            .ok_or("no serial identity")?;
        ensure!(id == sid, "operator identity {id:?} != serial {sid:?}");
        let g1 = matrix_berlekamp_massey(&f, &ss, BmMethod::Iterative, false).map_err(e2s)?;
        let g2 = matrix_berlekamp_massey(&f, &ss, dc.bm, true).map_err(e2s)?;
        ensure!(
            g1 == g2,
            "D&C generator differs from Iterative ({pre:?}, b = {b})"
        );
        let want = elim::rank(a, &f).map_err(e2s)?;
        match r {
            MinPolyOrRank::Rank { rank, .. } => {
                ensure!(rank == want, "rank {rank}, elimination {want} ({pre:?})")
            }
            _ => return Err("not a rank".into()),
        }
        dig = lamellar_solvers_dist_tests::digest_u64(&ss.terms);
    } else {
        ensure!(s.is_none(), "sequence stored off the root");
    }
    Ok(dig)
}

pub fn wiedemann(comm: &mut TeamComm) -> Result<Vec<(String, u64)>, String> {
    let mut out = Vec::new();
    for (m, n) in [(60usize, 85usize), (90, 41)] {
        let a = matrix(m, n, 3 + n as u64);
        // matrix_id_dist: the serial MatrixId, on every PE, for two layouts
        let want = matrix_id(&a.to_i64());
        let np = comm.size();
        for rows in [
            uneven(m as u64, np),
            Partition::equal(m as u64, np).map_err(e2s)?,
        ] {
            let d = DistCsr::from_global(comm, rows, uneven(n as u64, np), &a).map_err(e2s)?;
            let id = matrix_id_dist(comm, &d).map_err(e2s)?;
            ensure!(id == want, "matrix_id_dist {id:?} != matrix_id {want:?}");
        }
        out.push((
            format!("modp-matrix-id-{m}x{n}"),
            u64::from_le_bytes(want.digest[..8].try_into().map_err(e2s)?),
        ));
        for pre in [Preconditioner::Diagonal, Preconditioner::Butterfly] {
            for b in [1usize, 4] {
                let d = seq_check(comm, Mont64::new(P_BIG).map_err(e2s)?, &a, pre, b)?;
                out.push((format!("modp-seq-{m}x{n}-{pre:?}-b{b}"), d));
            }
        }
        let d = seq_check(
            comm,
            Barrett31::new(2_147_483_647).map_err(e2s)?,
            &a,
            Preconditioner::Butterfly,
            3,
        )?;
        out.push((format!("modp-seq31-{m}x{n}"), d));
    }
    Ok(out)
}

/// An operator failing on one PE at one step.
struct FailOp<O> {
    inner: O,
    pe: usize,
    me: usize,
    at: u64,
    calls: u64,
}

#[derive(Debug)]
struct Injected;
impl std::fmt::Display for Injected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "injected")
    }
}
impl std::error::Error for Injected {}

#[derive(Debug)]
enum FErr {
    Op(OperatorError),
    Injected(Injected),
}
impl std::fmt::Display for FErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FErr::Op(e) => write!(f, "{e}"),
            FErr::Injected(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for FErr {}

impl<O: DistOperator> DistOperator for FailOp<O> {
    fn global_len(&self) -> u64 {
        self.inner.global_len()
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        self.inner.local_range()
    }
}

impl<F: PrimeField, O: ModpOperator<F, Error = OperatorError>> ModpOperator<F> for FailOp<O> {
    type Error = FErr;
    fn field(&self) -> &F {
        self.inner.field()
    }
    fn apply(&mut self, x: &[F::Elem], y: &mut [F::Elem]) -> Result<(), FErr> {
        self.inner.apply(x, y).map_err(FErr::Op)
    }
    fn apply_block(&mut self, b: usize, x: &[F::Elem], y: &mut [F::Elem]) -> Result<(), FErr> {
        self.calls += 1;
        // the inner product runs on every PE (it is collective); the failure is reported afterwards
        let r = self.inner.apply_block(b, x, y).map_err(FErr::Op);
        if self.calls == self.at && self.me == self.pe {
            return Err(FErr::Injected(Injected));
        }
        r
    }
}

pub fn fail(comm: &mut TeamComm) -> R {
    let np = comm.size();
    let me = comm.rank();
    let f = Mont64::new(P_BIG).map_err(e2s)?;
    let a = matrix(40, 50, 9);
    for pe in [0, np - 1] {
        let d = DistCsr::from_global(comm, uneven(40, np), uneven(50, np), &a).map_err(e2s)?;
        let sp = DistSpmv::new(comm, d, f, SpmvOpts::new(2)).map_err(e2s)?;
        let op = RankOperator::new(
            sp,
            RankOperatorOpts::default()
                .with_precond(Preconditioner::Butterfly)
                .with_precond_seed(1),
        )
        .map_err(e2s)?;
        let mut fo = FailOp {
            inner: op,
            pe,
            me,
            at: 5,
            calls: 0,
        };
        let opts = WiedemannOpts::new(Target::Rank).with_blocks(2, 2);
        let r = block_wiedemann(&mut fo, comm, &opts);
        match (&r, me == pe) {
            (Err(ModpError::Operator(FErr::Injected(_))), true)
            | (Err(ModpError::Remote), false) => {}
            _ => return Err(format!("PE {me}: unexpected {:?}", r.map(|x| x.result))),
        }
    }
    // a local argument error on one PE (a different seed changes nothing local; a bad column range does)
    let d = DistCsr::from_global(comm, uneven(40, np), uneven(50, np), &a).map_err(e2s)?;
    let sp = DistSpmv::new(comm, d, f, SpmvOpts::new(2)).map_err(e2s)?;
    let mut op = RankOperator::new(
        sp,
        RankOperatorOpts::default()
            .with_precond(Preconditioner::Diagonal)
            .with_precond_seed(1),
    )
    .map_err(e2s)?;
    let opts = WiedemannOpts::new(Target::Rank).with_blocks(2, 2);
    let cols = if me == np - 1 { 0..3 } else { 0..2 };
    let r = sequence(&mut op, comm, &opts, cols, None, |_, _, _| Ok(()));
    match (&r, me == np - 1) {
        (Err(ModpError::InvalidOpts(_)), true) | (Err(ModpError::Remote), false) => {}
        _ => return Err(format!("PE {me}: unexpected {:?}", r.map(|_| ()))),
    }
    // the callback fails on PE 0 only
    let r = sequence(&mut op, comm, &opts, 0..2, None, |_, c, st| {
        if c.rank() == 0 && st.step == 3 {
            Err("stop".into())
        } else {
            Ok(())
        }
    });
    match (&r, me == 0) {
        (Err(ModpError::Callback(_)), true) | (Err(ModpError::Remote), false) => {}
        _ => return Err(format!("PE {me}: unexpected {:?}", r.map(|_| ()))),
    }
    // and the operator still works afterwards
    let r = block_wiedemann(&mut op, comm, &opts).map_err(e2s)?.result;
    let want = elim::rank(&a, &f).map_err(e2s)?;
    ensure!(
        matches!(r, MinPolyOrRank::Rank { rank, .. } if rank == want),
        "rank after failures"
    );
    Ok(())
}

/// Checkpoint every 3 steps; an interrupted run (`max_steps`), then a resumed run: equal to an uninterrupted run.
pub fn ckpt(comm: &mut TeamComm, dir: &Path) -> Result<u64, String> {
    let np = comm.size();
    let f = Mont64::new(P_BIG).map_err(e2s)?;
    let a = matrix(70, 52, 21);
    let mk = |comm: &mut TeamComm| -> Result<RankOperator<Mont64>, String> {
        let d = DistCsr::from_global(comm, uneven(70, np), uneven(52, np), &a).map_err(e2s)?;
        let sp = DistSpmv::new(comm, d, f, SpmvOpts::new(3)).map_err(e2s)?;
        RankOperator::new(
            sp,
            RankOperatorOpts::default()
                .with_precond(Preconditioner::Butterfly)
                .with_precond_seed(4),
        )
        .map_err(e2s)
    };
    let opts = WiedemannOpts::new(Target::Rank)
        .with_blocks(3, 3)
        .with_seed(8);
    let mut op = mk(comm)?;
    let full = block_wiedemann(&mut op, comm, &opts).map_err(e2s)?;
    let full_counts = full.stats.counts;
    let full = full.result;
    let d = dir.join(format!("modp-np{np}"));
    if comm.rank() == 0 {
        let _ = std::fs::remove_dir_all(&d);
    }
    comm.barrier().map_err(e2s)?;
    let cfg = || CheckpointConfig::new(d.clone(), 0x6d6f_6470);
    let mut op = mk(comm)?;
    let mut ck =
        WiedemannCheckpoint::new(comm, cfg(), CheckpointPolicy::every_steps(3), &op, &opts)
            .map_err(e2s)?;
    let mut short = opts.clone();
    short.max_steps = Some(20);
    let r = block_wiedemann_checkpointed(&mut op, comm, &short, &mut ck);
    ensure!(
        matches!(r, Err(ModpError::Method(ModpFailure::NotConverged { .. }))),
        "interrupted run: {:?}",
        r.map(|x| x.result)
    );
    let mut op = mk(comm)?;
    let mut ck =
        WiedemannCheckpoint::new(comm, cfg(), CheckpointPolicy::every_steps(3), &op, &opts)
            .map_err(e2s)?;
    let out = block_wiedemann_checkpointed(&mut op, comm, &opts, &mut ck).map_err(e2s)?;
    ensure!(out.resumed, "did not resume");
    let res = out.result;
    ensure!(res == full, "resumed {res:?} != uninterrupted {full:?}");
    ensure!(
        out.stats.counts.steps == opts.full_length(52),
        "steps {}",
        out.stats.counts.steps
    );
    ensure!(
        out.stats.counts == full_counts,
        "resumed counts {:?} != uninterrupted {full_counts:?}",
        out.stats.counts
    );
    // another operator (same matrix, another preconditioner) is refused by the identity
    let d2 = DistCsr::from_global(comm, uneven(70, np), uneven(52, np), &a).map_err(e2s)?;
    let sp = DistSpmv::new(comm, d2, f, SpmvOpts::new(3)).map_err(e2s)?;
    let op = RankOperator::new(
        sp,
        RankOperatorOpts::default()
            .with_precond(Preconditioner::Diagonal)
            .with_precond_seed(4),
    )
    .map_err(e2s)?;
    let r = WiedemannCheckpoint::new(comm, cfg(), CheckpointPolicy::every_steps(3), &op, &opts);
    let mut op = op;
    if let Ok(mut ck) = r {
        let r = block_wiedemann_checkpointed(&mut op, comm, &opts, &mut ck);
        ensure!(r.is_err(), "a checkpoint of another operator was accepted");
    }
    if comm.rank() == 0 {
        let _ = std::fs::remove_dir_all(&d);
    }
    Ok(match res {
        MinPolyOrRank::Rank { rank, .. } => rank,
        _ => 0,
    })
}

/// An operator that sleeps after each application (so a run can be killed mid-way); forwards the identity.
struct SlowOp<O> {
    inner: O,
    ms: u64,
}

impl<O: DistOperator> DistOperator for SlowOp<O> {
    fn global_len(&self) -> u64 {
        self.inner.global_len()
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        self.inner.local_range()
    }
}

impl<F: PrimeField, O: ModpOperator<F>> ModpOperator<F> for SlowOp<O> {
    type Error = O::Error;
    fn field(&self) -> &F {
        self.inner.field()
    }
    fn apply(&mut self, x: &[F::Elem], y: &mut [F::Elem]) -> Result<(), O::Error> {
        self.inner.apply(x, y)
    }
    fn apply_block(&mut self, b: usize, x: &[F::Elem], y: &mut [F::Elem]) -> Result<(), O::Error> {
        let r = self.inner.apply_block(b, x, y);
        std::thread::sleep(std::time::Duration::from_millis(self.ms));
        r
    }
    fn ident(
        &self,
        comm: &mut dyn Comm,
    ) -> Result<Option<OperatorIdent>, lamellar_solvers::comm::CommError> {
        self.inner.ident(comm)
    }
}

/// The process-kill form (the job script kills the process with SIGKILL during `run`):
/// `full` (uninterrupted, no checkpoint), `run` (checkpoint every 2 steps, slowed down; meant to be killed),
/// `resume` (must resume, and give the uninterrupted result). Returns the rank and `resumed`.
pub fn kill(comm: &mut TeamComm, dir: &Path, mode: &str) -> Result<(u64, bool), String> {
    let np = comm.size();
    let f = Mont64::new(P_BIG).map_err(e2s)?;
    let (m, n) = (300usize, 220usize);
    let a = matrix(m, n, 99);
    let d =
        DistCsr::from_global(comm, uneven(m as u64, np), uneven(n as u64, np), &a).map_err(e2s)?;
    let sp = DistSpmv::new(comm, d, f, SpmvOpts::new(2)).map_err(e2s)?;
    let op = RankOperator::new(
        sp,
        RankOperatorOpts::default()
            .with_precond(Preconditioner::Diagonal)
            .with_precond_seed(4),
    )
    .map_err(e2s)?;
    let opts = WiedemannOpts::new(Target::Rank)
        .with_blocks(2, 2)
        .with_seed(8)
        .with_bm(BmMethod::DivideAndConquer { ntt_from: 0 });
    let mut op = SlowOp {
        inner: op,
        ms: if mode == "run" { 50 } else { 0 },
    };
    let rank = |r: MinPolyOrRank| match r {
        MinPolyOrRank::Rank { rank, .. } => rank,
        _ => u64::MAX,
    };
    if mode == "full" {
        let r = block_wiedemann(&mut op, comm, &opts).map_err(e2s)?.result;
        return Ok((rank(r), false));
    }
    let cfg = CheckpointConfig::new(dir.join("modp-kill"), 0x6b69_6c6c);
    let mut ck = WiedemannCheckpoint::new(comm, cfg, CheckpointPolicy::every_steps(2), &op, &opts)
        .map_err(e2s)?;
    let out = block_wiedemann_checkpointed(&mut op, comm, &opts, &mut ck).map_err(e2s)?;
    let (r, st, resumed) = (out.result, out.stats.counts, out.resumed);
    ensure!(
        st.steps == opts.full_length(n.min(m) as u64),
        "steps {}",
        st.steps
    );
    if mode == "resume" {
        ensure!(resumed, "did not resume");
    }
    Ok((rank(r), resumed))
}
