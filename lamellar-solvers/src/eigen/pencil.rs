//! The block reduction of a pencil with a block-diagonal `B` (route (a)), its reduced route for
//! [`Problem::pencil_csr`](super::Problem::pencil_csr), and the block-Jacobi preconditioner.
//!
//! See [`BlockReduction`] for the method, the hypothesis and the determinism rules.

#![forbid(unsafe_code)]

use super::rr::eigh_rep;
use super::{
    BKind, ChFsiOpts, EigApplyError, EigCounts, EigOpts, EigResult, EigStats, EigenError,
    EigenFailure, Method, NormEst, Problem, ResidualTol, Route, kernel_stats, tol_of,
};
use crate::comm::{Comm, ReduceOp};
use crate::dense::UNIT_ROUNDOFF;
use crate::error::{SolverError, agree_result};
use crate::layout::{DistOperator, Partition};
use crate::linear::{LinearOperator, OpProps, Preconditioner};
use crate::outcome::Outcome;
use crate::scalar::Scalar;
use crate::sparse::op::TeamArc;
use crate::sparse::{CsrMatrix, CsrOperator};
use crate::tsqr::DistTallMat;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::ops::Range;

#[cfg(feature = "lamellar")]
use crate::dist::{Halo, HaloOpts, HaloPlan, Run};

type RedErr = SolverError<Infallible, EigenFailure>;

/// The most entries of `B` gathered to every PE.
const MAX_B_ENTRIES: u64 = 1 << 27;

/// The rank threshold constant (S4's `C_EIG`).
const C_EIG: f64 = 10.0;

/// The block reduction of a Hermitian positive semidefinite, block-diagonal `B`. Replicated on every PE: the
/// blocks, their `T_beta` and `N_beta`, the reduced layout.
///
/// # The reduction
///
/// `B` is block diagonal on a partition of the rows into blocks (the connected components of `B`'s graph, or a
/// caller's block map). Per block `beta`, `B_beta = W Lambda W^H` (S4's `eigh`, on every PE, so every PE holds the
/// same bits); the kept columns are `lambda > 10 d u max|lambda|` and `T_beta = W_kept Lambda_kept^{-1/2}`, the
/// dropped ones `N_beta` span `ker B_beta`. `T = blockdiag(T_beta)` maps the reduced space onto `range(B)` with
/// `T^H B T = I`, and `M = T^H A T` is a standard Hermitian problem of dimension `rank B`.
///
/// **Hypothesis.** `M` is the pencil on `range(B)` only when `A(ker B) ⊆ ker B` (equivalently `T^H A N = 0`).
/// [`BlockReduction::reduce`] forms `C = T^H A N` alongside `M` and refuses (`Unsupported`) when
/// `||C||_F > 10 d_max^2 u ||A||_inf ||T||_2^2 sqrt(rank B)`; the ratio is kept. General singular pencils (the
/// Schur complement) are out of scope.
///
/// # Layouts and determinism
///
/// Blocks are numbered by their smallest row. The reduced index enumerates the kept columns block by block; a PE
/// owns the reduced rows of the blocks whose first row it owns (so the reduced layout is contiguous). An entry of `M`
/// is summed over the rows `i` of its block ascending, then the columns `j` of `A`'s row ascending, from zero, with
/// replicated `T`: `M` is bitwise independent of the PE count. `x = T y` sums over the block's kept columns
/// ascending: also P-independent. `B`'s entries (and the block map) are gathered to every PE once (a zero-padded
/// all-reduce, capped at 2^27 entries); `A`'s rows of the owned blocks that live on other PEs come by one halo fetch.
pub struct BlockReduction<S> {
    part: Partition,
    me: usize,
    /// rows of every block, ascending within a block; block `beta` is `rows[start[beta]..start[beta + 1]]`
    start: Vec<usize>,
    rows: Vec<u64>,
    /// the block and the position in it of every global row
    block_of: Vec<u32>,
    pos: Vec<u32>,
    /// per block: rank, first reduced row, `T_beta` and `N_beta` (row-major `d x rank`, `d x (d - rank)`) offsets,
    /// first null column
    rank: Vec<u32>,
    red_off: Vec<u64>,
    t_off: Vec<usize>,
    t: Vec<S>,
    n_off: Vec<usize>,
    nmat: Vec<S>,
    null_off: Vec<u64>,
    /// the largest eigenvalue of `B` and the smallest kept one
    lam_max: f64,
    lam_min_kept: f64,
    red_part: Partition,
    own: Range<usize>,
    team: Option<TeamArc>,
    max_size: usize,
    ker_b_ratio: Option<f64>,
}

impl<S> std::fmt::Debug for BlockReduction<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockReduction")
            .field("n", &self.part.n())
            .field("blocks", &self.rank.len())
            .field("rank", &self.red_off.last())
            .field("max_block", &self.max_size)
            .field("ker_b_ratio", &self.ker_b_ratio)
            .finish()
    }
}

/// Zero-padded all-reduce gathers (S4's transport A): every PE contributes its slice at `off`.
fn gather_u64<C: Comm + ?Sized>(
    comm: &mut C,
    mine: &[u64],
    off: usize,
    total: usize,
) -> Result<Vec<u64>, RedErr> {
    let mut v = vec![0u64; total];
    v[off..off + mine.len()].copy_from_slice(mine);
    comm.allreduce_u64(&mut v, ReduceOp::Sum)?;
    Ok(v)
}

fn gather_f64<C: Comm + ?Sized>(
    comm: &mut C,
    mine: &[f64],
    off: usize,
    total: usize,
) -> Result<Vec<f64>, RedErr> {
    let mut v = vec![0.0f64; total];
    v[off..off + mine.len()].copy_from_slice(mine);
    comm.allreduce_sum(&mut v)?;
    Ok(v)
}

/// The maximum over PEs of non-negative values (by their bits, which order like the values).
pub(crate) fn max_nonneg<C: Comm + ?Sized>(comm: &mut C, v: &mut [f64]) -> Result<(), RedErr> {
    let mut b: Vec<u64> = v.iter().map(|x| x.max(0.0).to_bits()).collect();
    comm.allreduce_u64(&mut b, ReduceOp::Max)?;
    for (x, b) in v.iter_mut().zip(b) {
        *x = f64::from_bits(b);
    }
    Ok(())
}

/// `(offset of this PE, total)` of a per-PE count.
fn offsets<C: Comm + ?Sized>(comm: &mut C, mine: u64) -> Result<(usize, usize), RedErr> {
    let (me, np) = (comm.rank(), comm.size());
    let mut c = vec![0u64; np];
    c[me] = mine;
    comm.allreduce_u64(&mut c, ReduceOp::Sum)?;
    let off: u64 = c[..me].iter().sum();
    let tot: u64 = c.iter().sum();
    Ok((off as usize, tot as usize))
}

/// Union-find with path halving.
fn find(p: &mut [u32], mut i: u32) -> u32 {
    while p[i as usize] != i {
        p[i as usize] = p[p[i as usize] as usize];
        i = p[i as usize];
    }
    i
}

/// Runs `(start, len)` of a sorted list of distinct indices.
fn runs(g: &[u64]) -> Vec<(u64, usize)> {
    let mut out: Vec<(u64, usize)> = Vec::new();
    for &r in g {
        match out.last_mut() {
            Some((s, l)) if *s + *l as u64 == r => *l += 1,
            _ => out.push((r, 1)),
        }
    }
    out
}

impl<S: Scalar> BlockReduction<S> {
    /// **Collective.** The blocks of `B` and the per-block `eigh`. With `block_map` (this PE's rows' block labels,
    /// any `u64` values; a block is the rows of one label) `B` must not couple two blocks (`InvalidInput`); without
    /// it, the blocks are the connected components of `B`'s graph. A block above `max_block_b` rows is
    /// `Unsupported`, a negative eigenvalue below the threshold `BNotPositive`; `expected_rank` (for example
    /// `rank B` from `modp`) is checked against the blockwise rank sum (`RankMismatch`). Costs: `B` and the map
    /// gathered to every PE once (refused above 2^27 entries), every block's `eigh` on every PE.
    pub fn new<C: Comm + ?Sized>(
        comm: &mut C,
        b: &CsrOperator<S>,
        block_map: Option<&[u64]>,
        max_block_b: usize,
        expected_rank: Option<u64>,
    ) -> Result<Self, RedErr> {
        let (me, np) = (comm.rank(), comm.size());
        let part = b.partition().clone();
        let range = part.range(me);
        let n = part.n();
        let nl = b.local_len();
        let local = (|| {
            if part.np() != np {
                return Err(SolverError::InvalidInput(
                    "BlockReduction: B's layout does not match the communicator",
                ));
            }
            if let Some(m) = block_map
                && m.len() != nl
            {
                return Err(SolverError::Shape {
                    what: "block_map",
                    expected: nl as u64,
                    got: m.len() as u64,
                });
            }
            if n > u32::MAX as u64 {
                return Err(SolverError::Unsupported(
                    "BlockReduction: more than 2^32 rows",
                ));
            }
            if max_block_b == 0 {
                return Err(SolverError::InvalidInput(
                    "BlockReduction: max_block_b must be at least 1",
                ));
            }
            Ok(())
        })();
        agree_result(comm, local)?;
        let mut flag = [block_map.is_some() as u64];
        comm.allreduce_u64(&mut flag, ReduceOp::Sum)?;
        agree_result(
            comm,
            if flag[0] == 0 || flag[0] == np as u64 {
                Ok(())
            } else {
                Err(SolverError::InvalidInput(
                    "BlockReduction: some PEs passed a block map and others not",
                ))
            },
        )?;
        // B's entries in global row order (each PE's rows are a contiguous range, in PE order)
        let nnz = b.local_nnz() as u64;
        let (off, tot) = offsets(comm, nnz)?;
        if tot as u64 > MAX_B_ENTRIES {
            return Err(SolverError::Unsupported(
                "BlockReduction: B has more than 2^27 entries",
            ));
        }
        let mut ri = Vec::with_capacity(nnz as usize);
        let mut ci = Vec::with_capacity(nnz as usize);
        let mut vw = Vec::with_capacity(nnz as usize * S::WORDS);
        let mut w = [0.0f64; 2];
        for i in 0..nl {
            let (c, v) = b.local_row(i);
            for (&cc, &vv) in c.iter().zip(v) {
                ri.push(range.start + i as u64);
                ci.push(cc);
                vv.to_words(&mut w[..S::WORDS]);
                vw.extend_from_slice(&w[..S::WORDS]);
            }
        }
        let gr = gather_u64(comm, &ri, off, tot)?;
        let gc = gather_u64(comm, &ci, off, tot)?;
        let gv = gather_f64(comm, &vw, off * S::WORDS, tot * S::WORDS)?;
        let gmap = match block_map {
            Some(m) => Some(gather_u64(comm, m, range.start as usize, n as usize)?),
            None => None,
        };
        let nu = n as usize;
        // the block of every row, numbered by the smallest row
        let mut block_of = vec![0u32; nu];
        let nb;
        match &gmap {
            Some(m) => {
                let mut ids: BTreeMap<u64, u32> = BTreeMap::new();
                for (i, &l) in m.iter().enumerate() {
                    let k = ids.len() as u32;
                    block_of[i] = *ids.entry(l).or_insert(k);
                }
                nb = ids.len();
                if gr
                    .iter()
                    .zip(&gc)
                    .any(|(&i, &j)| block_of[i as usize] != block_of[j as usize])
                {
                    return Err(SolverError::InvalidInput(
                        "BlockReduction: B couples two blocks of the block map",
                    ));
                }
            }
            None => {
                let mut p: Vec<u32> = (0..nu as u32).collect();
                for (&i, &j) in gr.iter().zip(&gc) {
                    let (x, y) = (find(&mut p, i as u32), find(&mut p, j as u32));
                    if x != y {
                        p[x.max(y) as usize] = x.min(y);
                    }
                }
                let mut id = vec![u32::MAX; nu];
                let mut k = 0u32;
                for (i, bo) in block_of.iter_mut().enumerate() {
                    let r = find(&mut p, i as u32) as usize;
                    if id[r] == u32::MAX {
                        id[r] = k;
                        k += 1;
                    }
                    *bo = id[r];
                }
                nb = k as usize;
            }
        }
        // the rows of every block (ascending) and the positions
        let mut start = vec![0usize; nb + 1];
        for &bk in &block_of {
            start[bk as usize + 1] += 1;
        }
        for k in 0..nb {
            start[k + 1] += start[k];
        }
        let mut fill = start.clone();
        let mut rows = vec![0u64; nu];
        let mut pos = vec![0u32; nu];
        for (i, &bk) in block_of.iter().enumerate() {
            let f = &mut fill[bk as usize];
            pos[i] = (*f - start[bk as usize]) as u32;
            rows[*f] = i as u64;
            *f += 1;
        }
        let max_size = (0..nb).map(|k| start[k + 1] - start[k]).max().unwrap_or(0);
        if max_size > max_block_b {
            return Err(SolverError::Unsupported(
                "BlockReduction: a block of B has more than max_block_b rows",
            ));
        }
        // B's global row pointers (the gathered entries are in row order)
        let mut rp = vec![0usize; nu + 1];
        for &i in &gr {
            rp[i as usize + 1] += 1;
        }
        for i in 0..nu {
            rp[i + 1] += rp[i];
        }
        // per-block eigh
        let mut rank = vec![0u32; nb];
        let mut t_off = vec![0usize; nb + 1];
        let mut n_off = vec![0usize; nb + 1];
        let mut t: Vec<S> = Vec::new();
        let mut nmat: Vec<S> = Vec::new();
        let (mut lam_max, mut lam_min_kept) = (0.0f64, f64::INFINITY);
        let mut dense: Vec<S> = Vec::new();
        for k in 0..nb {
            let br = &rows[start[k]..start[k + 1]];
            let d = br.len();
            dense.clear();
            dense.resize(d * d, S::zero());
            for (pi, &i) in br.iter().enumerate() {
                for e in rp[i as usize]..rp[i as usize + 1] {
                    let pj = pos[gc[e] as usize] as usize;
                    dense[pi * d + pj] = S::from_words(&gv[e * S::WORDS..(e + 1) * S::WORDS]);
                }
            }
            let (lam, z) = eigh_rep::<S, Infallible>(&dense, d, "BlockReduction: a block of B")?;
            let lmax = lam.iter().fold(0.0f64, |m, &l| m.max(l.abs()));
            let thr = C_EIG * d as f64 * UNIT_ROUNDOFF * lmax;
            if lam.first().is_some_and(|&l| l < -thr) {
                return Err(SolverError::Method(EigenFailure::BNotPositive {
                    what: "a block of B has a negative eigenvalue",
                }));
            }
            let kept: Vec<usize> = (0..d).filter(|&q| lam[q] > thr).collect();
            let drop: Vec<usize> = (0..d).filter(|&q| lam[q] <= thr).collect();
            rank[k] = kept.len() as u32;
            lam_max = lam_max.max(lmax);
            for r in 0..d {
                for &q in &kept {
                    t.push(z[r * d + q].mul_real(1.0 / lam[q].sqrt()));
                }
                for &q in &drop {
                    nmat.push(z[r * d + q]);
                }
            }
            if let Some(&q) = kept.first() {
                lam_min_kept = lam_min_kept.min(lam[q]);
            }
            t_off[k + 1] = t.len();
            n_off[k + 1] = nmat.len();
        }
        let mut red_off = vec![0u64; nb + 1];
        let mut null_off = vec![0u64; nb + 1];
        for k in 0..nb {
            let d = (start[k + 1] - start[k]) as u64;
            red_off[k + 1] = red_off[k] + rank[k] as u64;
            null_off[k + 1] = null_off[k] + d - rank[k] as u64;
        }
        let di = red_off[nb];
        if let Some(e) = expected_rank
            && e != di
        {
            return Err(SolverError::Method(EigenFailure::RankMismatch {
                expected: e,
                got: di,
            }));
        }
        // the reduced layout: PE p owns the blocks whose first row it owns (consecutive in the numbering)
        let mut offs = vec![0u64; np + 1];
        let mut own = 0..0;
        let mut k = 0usize;
        for p in 0..np {
            let pr = part.range(p);
            let k0 = k;
            while k < nb && rows[start[k]] < pr.end {
                k += 1;
            }
            offs[p + 1] = red_off[k];
            if p == me {
                own = k0..k;
            }
        }
        let red_part = Partition::from_offsets(offs).map_err(SolverError::from)?;
        Ok(Self {
            part,
            me,
            start,
            rows,
            block_of,
            pos,
            rank,
            red_off,
            t_off,
            t,
            n_off,
            nmat,
            null_off,
            lam_max,
            lam_min_kept,
            red_part,
            own,
            team: b.team().cloned(),
            max_size,
            ker_b_ratio: None,
        })
    }

    /// The number of blocks.
    pub fn blocks(&self) -> usize {
        self.rank.len()
    }

    /// The rank of every block, by block number (blocks numbered by their smallest row).
    pub fn block_ranks(&self) -> Vec<u64> {
        self.rank.iter().map(|&r| r as u64).collect()
    }

    /// `rank B`, the dimension of the reduced problem.
    pub fn rank(&self) -> u64 {
        self.red_off.last().copied().unwrap_or(0)
    }

    /// The largest block size.
    pub fn max_block_size(&self) -> usize {
        self.max_size
    }

    /// The largest eigenvalue of `B` and the smallest kept one (`||T||_2^2 = 1 / lambda_min_kept`).
    pub fn b_extremes(&self) -> (f64, f64) {
        (self.lam_max, self.lam_min_kept)
    }

    /// The layout of the reduced problem (`M`, `y`).
    pub fn reduced_partition(&self) -> &Partition {
        &self.red_part
    }

    /// The ratio `||T^H A N||_F / (u ||A||_inf ||T||_2^2 sqrt(rank B))` of the last [`BlockReduction::reduce`].
    pub fn ker_b_ratio(&self) -> Option<f64> {
        self.ker_b_ratio
    }

    fn t_row(&self, k: usize, p: usize) -> &[S] {
        let r = self.rank[k] as usize;
        &self.t[self.t_off[k] + p * r..self.t_off[k] + (p + 1) * r]
    }

    fn n_row(&self, k: usize, p: usize) -> &[S] {
        let d = self.start[k + 1] - self.start[k];
        let r = d - self.rank[k] as usize;
        &self.nmat[self.n_off[k] + p * r..self.n_off[k] + (p + 1) * r]
    }

    /// **Collective.** `M = T^H A T` on the reduced layout (see [`BlockReduction`]), with the check of
    /// `A(ker B) ⊆ ker B` (`Unsupported` when `||T^H A N||_F` exceeds its rounding bound; the ratio is kept,
    /// [`BlockReduction::ker_b_ratio`]). `A` must have `B`'s layout. Costs: one halo fetch of `A`'s rows of the owned
    /// blocks held elsewhere, the block-sparse triple product, the collective construction of `M`.
    pub fn reduce<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        a: &CsrOperator<S>,
    ) -> Result<CsrOperator<S>, RedErr> {
        let range = self.part.range(self.me);
        agree_result(
            comm,
            if a.partition() == &self.part {
                Ok(())
            } else {
                Err(SolverError::InvalidInput(
                    "BlockReduction::reduce: A's layout differs from B's",
                ))
            },
        )?;
        // the rows of A of the owned blocks: local, or fetched (length, columns as bits, values as words; padded)
        let nl = a.local_len();
        let mut wmax = [(0..nl).map(|i| a.local_row(i).0.len()).max().unwrap_or(0) as u64];
        comm.allreduce_u64(&mut wmax, ReduceOp::Max)?;
        let rw = wmax[0] as usize;
        let width = 1 + rw * (1 + S::WORDS);
        let mut g: Vec<u64> = self
            .own
            .clone()
            .flat_map(|k| self.rows[self.start[k]..self.start[k + 1]].iter().copied())
            .filter(|r| !range.contains(r))
            .collect();
        g.sort_unstable();
        let ghosts = runs(&g);
        let part = self.part.clone();
        let gbuf = self.fetch_rows(comm, &part, &ghosts, width, |i, out| {
            let (c, v) = a.local_row(i);
            out[0] = c.len() as f64;
            let mut w = [0.0f64; 2];
            for (e, (&cc, &vv)) in c.iter().zip(v).enumerate() {
                out[1 + e] = f64::from_bits(cc);
                vv.to_words(&mut w[..S::WORDS]);
                out[1 + rw + e * S::WORDS..1 + rw + (e + 1) * S::WORDS]
                    .copy_from_slice(&w[..S::WORDS]);
            }
        })?;
        let row_of = |r: u64| -> (Vec<u64>, Vec<S>) {
            if range.contains(&r) {
                let (c, v) = a.local_row((r - range.start) as usize);
                (c.to_vec(), v.to_vec())
            } else {
                let gi = g.partition_point(|&x| x < r);
                let o = &gbuf[gi * width..(gi + 1) * width];
                let len = o[0] as usize;
                let c: Vec<u64> = o[1..1 + len].iter().map(|x| x.to_bits()).collect();
                let v: Vec<S> = (0..len)
                    .map(|e| S::from_words(&o[1 + rw + e * S::WORDS..1 + rw + (e + 1) * S::WORDS]))
                    .collect();
                (c, v)
            }
        };
        // the triple product, block row by block row
        let di = self.rank();
        let nn = self.null_off.last().copied().unwrap_or(0);
        let mut acc = vec![S::zero(); di as usize];
        let mut cacc = vec![S::zero(); nn as usize];
        let mut touched: Vec<u64> = Vec::new();
        let mut ctouched: Vec<u64> = Vec::new();
        let mut seen = vec![false; di as usize];
        let mut cseen = vec![false; nn as usize];
        let mut indptr: Vec<u64> = vec![0];
        let mut indices: Vec<u32> = Vec::new();
        let mut vals: Vec<S> = Vec::new();
        let mut c2 = 0.0f64;
        for k in self.own.clone() {
            let arows: Vec<(Vec<u64>, Vec<S>)> = self.rows[self.start[k]..self.start[k + 1]]
                .iter()
                .map(|&r| row_of(r))
                .collect();
            for q in 0..self.rank[k] as usize {
                for (pi, (c, v)) in arows.iter().enumerate() {
                    let tq = self.t_row(k, pi)[q].conj();
                    for (&j, &aij) in c.iter().zip(v) {
                        let gb = self.block_of[j as usize] as usize;
                        let pj = self.pos[j as usize] as usize;
                        let f = tq * aij;
                        let o = self.red_off[gb];
                        for (r, &tv) in self.t_row(gb, pj).iter().enumerate() {
                            let col = (o + r as u64) as usize;
                            if !seen[col] {
                                seen[col] = true;
                                touched.push(col as u64);
                            }
                            acc[col] += f * tv;
                        }
                        let o = self.null_off[gb];
                        for (r, &nv) in self.n_row(gb, pj).iter().enumerate() {
                            let col = (o + r as u64) as usize;
                            if !cseen[col] {
                                cseen[col] = true;
                                ctouched.push(col as u64);
                            }
                            cacc[col] += f * nv;
                        }
                    }
                }
                touched.sort_unstable();
                for &col in &touched {
                    let v = acc[col as usize];
                    if v != S::zero() {
                        indices.push(col as u32);
                        vals.push(v);
                    }
                    acc[col as usize] = S::zero();
                    seen[col as usize] = false;
                }
                touched.clear();
                ctouched.sort_unstable();
                for &col in &ctouched {
                    c2 += cacc[col as usize].abs2();
                    cacc[col as usize] = S::zero();
                    cseen[col as usize] = false;
                }
                ctouched.clear();
                indptr.push(indices.len() as u64);
            }
        }
        // the hypothesis check
        let mut s = [c2];
        comm.allreduce_sum(&mut s)?;
        let mut am = [a.local_abs_row_sum_max()];
        max_nonneg(comm, &mut am)?;
        let t2 = if self.lam_min_kept.is_finite() {
            1.0 / self.lam_min_kept
        } else {
            0.0
        };
        let denom = UNIT_ROUNDOFF * am[0] * t2 * (di.max(1) as f64).sqrt();
        let ratio = if s[0] == 0.0 {
            0.0
        } else if denom > 0.0 {
            s[0].sqrt() / denom
        } else {
            f64::INFINITY
        };
        self.ker_b_ratio = Some(ratio);
        let cmax = 10.0 * (self.max_size * self.max_size) as f64;
        if ratio.partial_cmp(&cmax) == Some(std::cmp::Ordering::Greater) || ratio.is_nan() {
            return Err(SolverError::Unsupported(
                "BlockReduction: ker B is not invariant under A (T^H A N is not zero)",
            ));
        }
        let rr = self.red_part.range(self.me);
        let local = CsrMatrix {
            nrows: (rr.end - rr.start) as usize,
            ncols: di as usize,
            indptr,
            indices,
            vals,
        };
        let props = OpProps::GENERAL.with_hermitian(a.properties().hermitian);
        CsrOperator::assemble(
            comm,
            self.team.as_ref(),
            self.red_part.clone(),
            self.red_part.clone(),
            local,
            props,
            a.max_width(),
        )
    }

    /// **Collective.** `x = T y` for `y` on the reduced layout (`rank B x k`), on `B`'s layout. Costs: one halo fetch
    /// of the reduced rows of this PE's blocks owned elsewhere.
    pub fn lift<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        y: &DistTallMat<S>,
    ) -> Result<DistTallMat<S>, RedErr> {
        let k = y.cols();
        let rr = self.red_part.range(self.me);
        let yl = y.local();
        let ys = yl.as_slice().unwrap_or(&[]);
        agree_result(
            comm,
            if y.global_rows() == self.rank() && ys.len() == (rr.end - rr.start) as usize * k {
                Ok(())
            } else {
                Err(SolverError::Shape {
                    what: "lift: y",
                    expected: self.rank(),
                    got: y.global_rows(),
                })
            },
        )?;
        let range = self.part.range(self.me);
        let mut blocks: Vec<usize> = (range.start..range.end)
            .map(|i| self.block_of[i as usize] as usize)
            .collect();
        blocks.sort_unstable();
        blocks.dedup();
        let mut g: Vec<u64> = blocks
            .iter()
            .flat_map(|&b| self.red_off[b]..self.red_off[b + 1])
            .filter(|r| !rr.contains(r))
            .collect();
        g.sort_unstable();
        let ghosts = runs(&g);
        let mut kk = [k as u64];
        comm.allreduce_u64(&mut kk, ReduceOp::Max)?;
        let width = (kk[0] as usize * S::WORDS).max(1);
        let red = self.red_part.clone();
        let gbuf = self.fetch_rows(comm, &red, &ghosts, width, |i, out| {
            for (c, v) in ys[i * k..(i + 1) * k].iter().enumerate() {
                v.to_words(&mut out[c * S::WORDS..(c + 1) * S::WORDS]);
            }
        })?;
        let yv = |r: u64, c: usize| -> S {
            if rr.contains(&r) {
                ys[(r - rr.start) as usize * k + c]
            } else {
                let gi = g.partition_point(|&x| x < r);
                S::from_words(&gbuf[gi * width + c * S::WORDS..gi * width + (c + 1) * S::WORDS])
            }
        };
        let nl = (range.end - range.start) as usize;
        let mut x = vec![S::zero(); nl * k];
        for i in 0..nl {
            let gi = range.start + i as u64;
            let b = self.block_of[gi as usize] as usize;
            let tr = self.t_row(b, self.pos[gi as usize] as usize);
            for c in 0..k {
                let mut s = S::zero();
                for (q, &tv) in tr.iter().enumerate() {
                    s += tv * yv(self.red_off[b] + q as u64, c);
                }
                x[i * k + c] = s;
            }
        }
        DistTallMat::from_local(self.part.n(), range, k, x)
            .map_err(|e| SolverError::Method(EigenFailure::Dense(e)))
    }

    /// Fetch the rows `ghosts` (runs over `part`) of a `width`-word encoding of this PE's rows (`enc(local row,
    /// out)`). One PE, or no ghosts on any PE: nothing beyond one all-reduce.
    fn fetch_rows<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        part: &Partition,
        ghosts: &[(u64, usize)],
        width: usize,
        enc: impl Fn(usize, &mut [f64]),
    ) -> Result<Vec<f64>, RedErr> {
        let np = comm.size();
        let mut any = [ghosts.iter().map(|g| g.1 as u64).sum::<u64>()];
        comm.allreduce_u64(&mut any, ReduceOp::Max)?;
        if np == 1 || any[0] == 0 {
            return Ok(Vec::new());
        }
        #[cfg(not(feature = "lamellar"))]
        {
            let _ = (part, width, &enc);
            Err(SolverError::Unsupported(
                "BlockReduction: more than one PE needs the lamellar feature",
            ))
        }
        #[cfg(feature = "lamellar")]
        {
            let team = self.team.as_ref().ok_or(SolverError::Unsupported(
                "BlockReduction: more than one PE needs the operators' team",
            ))?;
            // a PE with rows of its own fetches its ghosts by the plan (one part); a PE without rows still may need
            // ghosts, which a stencil plan of its empty block does not fetch: it uses explicit gets
            let nl = part.len_of(self.me);
            let rs: Vec<Run> = if nl > 0 {
                ghosts
                    .iter()
                    .map(|&(start, len)| Run { start, len })
                    .collect()
            } else {
                Vec::new()
            };
            let plan =
                HaloPlan::build(part, self.me, 0, 0, |_| rs.clone()).map_err(SolverError::from)?;
            let mut halo: Halo<f64> =
                Halo::new(team, part.clone(), plan, width, HaloOpts::default())
                    .map_err(SolverError::from)?;
            let mut x = vec![0.0f64; nl * width];
            for (i, out) in x.chunks_mut(width).enumerate() {
                enc(i, out);
            }
            let ng: usize = ghosts.iter().map(|g| g.1).sum();
            let mut out = vec![0.0f64; ng * width];
            let r = halo
                .with_published(&x, |p| -> Result<(), crate::dist::DistError> {
                    if p.parts() > 0 {
                        let v = p.fetch_part(0)?;
                        let gs = v.ghost_slice();
                        let len = out.len().min(gs.len());
                        out[..len].copy_from_slice(&gs[..len]);
                    } else {
                        let mut at = 0usize;
                        for &(start, len) in ghosts {
                            p.get(start..start + len as u64, &mut out[at..at + len * width])?;
                            at += len * width;
                        }
                    }
                    Ok(())
                })
                .map_err(SolverError::from)
                .and_then(|r| r.map_err(SolverError::from));
            agree_result(comm, r)?;
            Ok(out)
        }
    }
}

/// The block-Jacobi preconditioner of LOBPCG: the exact inverse of the diagonal blocks of `A + delta B` (S1 §2
/// Q4), on blocks of this PE's rows. **Local** (no communication): a block that straddles PEs is cut at the PE
/// boundary, so the preconditioner (still fixed, Hermitian positive definite) depends on the layout and the LOBPCG
/// iterates match across PE counts to tier 2 only. Each block is factorised once by S4's `eigh`; eigenvalues with
/// `|lambda| <= 10 d u max|lambda|` are replaced by 1 (counted by [`BlockJacobi::singular_blocks`]), the others by
/// `|lambda|`, so the inverse is positive definite.
#[derive(Debug)]
pub struct BlockJacobi<S> {
    /// per block: its local rows (ascending) and the row-major `d x d` inverse
    blocks: Vec<(Vec<usize>, Vec<S>)>,
    n: usize,
    global: u64,
    range: Range<u64>,
    singular: usize,
    max_size: usize,
}

impl<S: Scalar> BlockJacobi<S> {
    /// **Local.** The blocks: this PE's rows grouped by `block_map` (labels of this PE's rows), else by the
    /// connected components of `B`'s graph among this PE's rows (`b` given), else single rows; blocks above
    /// `max_block` rows are split in row order. `A` and `B` need the same layout.
    pub fn new(
        a: &CsrOperator<S>,
        b: Option<&CsrOperator<S>>,
        block_map: Option<&[u64]>,
        max_block: usize,
        delta: f64,
    ) -> Result<Self, RedErr> {
        let n = a.local_len();
        let r0 = a.local_range().start;
        if let Some(bo) = b
            && bo.partition() != a.partition()
        {
            return Err(SolverError::InvalidInput(
                "BlockJacobi: A and B have different layouts",
            ));
        }
        if let Some(m) = block_map
            && m.len() != n
        {
            return Err(SolverError::Shape {
                what: "block_map",
                expected: n as u64,
                got: m.len() as u64,
            });
        }
        if max_block == 0 || !delta.is_finite() {
            return Err(SolverError::InvalidInput(
                "BlockJacobi: max_block must be at least 1 and delta finite",
            ));
        }
        // the groups, numbered by their first row
        let mut gid = vec![0u32; n];
        let ng;
        if let Some(m) = block_map {
            let mut ids: BTreeMap<u64, u32> = BTreeMap::new();
            for (i, &l) in m.iter().enumerate() {
                let k = ids.len() as u32;
                gid[i] = *ids.entry(l).or_insert(k);
            }
            ng = ids.len();
        } else {
            let mut p: Vec<u32> = (0..n as u32).collect();
            if let Some(bo) = b {
                for i in 0..n {
                    for &c in bo.local_row(i).0 {
                        if c >= r0 && c < r0 + n as u64 {
                            let (x, y) = (find(&mut p, i as u32), find(&mut p, (c - r0) as u32));
                            if x != y {
                                p[x.max(y) as usize] = x.min(y);
                            }
                        }
                    }
                }
            }
            let mut id = vec![u32::MAX; n];
            let mut k = 0u32;
            for (i, g) in gid.iter_mut().enumerate() {
                let r = find(&mut p, i as u32) as usize;
                if id[r] == u32::MAX {
                    id[r] = k;
                    k += 1;
                }
                *g = id[r];
            }
            ng = k as usize;
        }
        let mut groups: Vec<Vec<usize>> = vec![Vec::new(); ng];
        for (i, &g) in gid.iter().enumerate() {
            groups[g as usize].push(i);
        }
        let mut out = Self {
            blocks: Vec::new(),
            n,
            global: a.global_len(),
            range: a.local_range(),
            singular: 0,
            max_size: 0,
        };
        let mut pos = vec![usize::MAX; n];
        for g in groups {
            for rows in g.chunks(max_block) {
                let d = rows.len();
                for (q, &i) in rows.iter().enumerate() {
                    pos[i] = q;
                }
                let mut m = vec![S::zero(); d * d];
                for (q, &i) in rows.iter().enumerate() {
                    let (c, v) = a.local_row(i);
                    for (&cc, &vv) in c.iter().zip(v) {
                        if cc >= r0 && cc < r0 + n as u64 && rows.contains(&((cc - r0) as usize)) {
                            m[q * d + pos[(cc - r0) as usize]] += vv;
                        }
                    }
                    if let Some(bo) = b {
                        let (c, v) = bo.local_row(i);
                        for (&cc, &vv) in c.iter().zip(v) {
                            if cc >= r0
                                && cc < r0 + n as u64
                                && rows.contains(&((cc - r0) as usize))
                            {
                                m[q * d + pos[(cc - r0) as usize]] += vv.mul_real(delta);
                            }
                        }
                    }
                }
                let (lam, w) = eigh_rep::<S, Infallible>(&m, d, "BlockJacobi: a block")?;
                let lmax = lam.iter().fold(0.0f64, |x, &l| x.max(l.abs()));
                let thr = C_EIG * d as f64 * UNIT_ROUNDOFF * lmax;
                let mut sing = false;
                let inv: Vec<f64> = lam
                    .iter()
                    .map(|&l| {
                        if l.abs() <= thr {
                            sing = true;
                            1.0
                        } else {
                            1.0 / l.abs()
                        }
                    })
                    .collect();
                out.singular += sing as usize;
                let mut mi = vec![S::zero(); d * d];
                for r in 0..d {
                    for c in 0..d {
                        let mut s = S::zero();
                        for (k, &il) in inv.iter().enumerate() {
                            s += (w[r * d + k] * w[c * d + k].conj()).mul_real(il);
                        }
                        mi[r * d + c] = s;
                    }
                }
                out.max_size = out.max_size.max(d);
                out.blocks.push((rows.to_vec(), mi));
            }
        }
        Ok(out)
    }

    /// The number of blocks (on this PE).
    pub fn blocks(&self) -> usize {
        self.blocks.len()
    }

    /// The blocks with an eigenvalue replaced by 1 (singular blocks of `A + delta B`, on this PE).
    pub fn singular_blocks(&self) -> usize {
        self.singular
    }

    /// The largest block (on this PE).
    pub fn max_block_size(&self) -> usize {
        self.max_size
    }
}

impl<S: Scalar> DistOperator for BlockJacobi<S> {
    fn global_len(&self) -> u64 {
        self.global
    }
    fn local_range(&self) -> Range<u64> {
        self.range.clone()
    }
}

impl<S: Scalar> Preconditioner<S> for BlockJacobi<S> {
    type Error = Infallible;
    fn apply_inv(&mut self, r: &[S], z: &mut [S]) -> Result<(), Infallible> {
        self.apply_inv_block(1, r, z)
    }
    /// Block by block: `z[i, c] = sum_j inv[i, j] r[j, c]`, `j` ascending (the same bits as the column loop).
    fn apply_inv_block(&mut self, b: usize, r: &[S], z: &mut [S]) -> Result<(), Infallible> {
        if b == 0 || self.n == 0 {
            return Ok(());
        }
        for (rows, mi) in &self.blocks {
            let d = rows.len();
            for (q, &i) in rows.iter().enumerate() {
                for c in 0..b {
                    let mut s = S::zero();
                    for (k, &j) in rows.iter().enumerate() {
                        s += mi[q * d + k] * r[j * b + c];
                    }
                    z[i * b + c] = s;
                }
            }
        }
        Ok(())
    }
    fn is_fixed(&self) -> bool {
        true
    }
    fn is_hpd(&self) -> bool {
        true
    }
    fn is_symmetric(&self) -> bool {
        true
    }
}

fn no_op_error(e: EigenError<Infallible, Infallible, Infallible>) -> RedErr {
    e.map_operator(|e| match e {
        EigApplyError::A(x) | EigApplyError::B(x) | EigApplyError::Precond(x) => match x {},
    })
}

/// The reduced route of [`Problem::pencil_csr`] with `Method::Auto`: `Ok(None)` when a block of `B` exceeds
/// `max_block_b` (the caller takes LOBPCG). ChFSI on `M` with the absolute target `eta / sqrt(lambda_max(B))`
/// (`||r|| <= ||B T|| ||r_M||` under the hypothesis), then `x = T y` and the pencil residuals from fresh products;
/// when one exceeds its tolerance the target on `M` is tightened and the solve repeated (at most 3 solves).
#[allow(clippy::type_complexity)]
pub(crate) fn reduced_route<S: Scalar>(
    a: &mut CsrOperator<S>,
    b: &mut CsrOperator<S>,
    kind: BKind,
    comm: &mut dyn Comm,
    opts: &EigOpts,
) -> Result<Option<Outcome<EigResult<S>, EigStats>>, RedErr> {
    let mut br = match BlockReduction::new(comm, b, None, opts.max_block_b, None) {
        Ok(r) => r,
        Err(SolverError::Unsupported(m)) if m.contains("max_block_b") => return Ok(None),
        Err(e) => return Err(e),
    };
    if kind == BKind::Spd && br.rank() != b.global_len() {
        return Err(SolverError::Method(EigenFailure::BNotPositive {
            what: "B declared SPD is singular blockwise",
        }));
    }
    let mut m = br.reduce(comm, a)?;
    let (lmax_b, _) = br.b_extremes();
    let mut na = [a.local_abs_row_sum_max(), b.local_abs_row_sum_max()];
    max_nonneg(comm, &mut na)?;
    let ne = NormEst { a: na[0], b: na[1] };
    let chf = match &opts.method {
        Method::ChFsi(c) => c.clone(),
        _ => ChFsiOpts::new(),
    };
    let base = match opts.tol {
        ResidualTol::Absolute(t) => t,
        // the backward target at theta = 0, the smallest any pair gets
        ResidualTol::Backward(r) => r * ne.a,
    };
    let mut target = base / lmax_b.max(f64::MIN_POSITIVE).sqrt();
    let mut counts = EigCounts::default();
    let nev = opts.nev;
    for _ in 0..3 {
        let mut mo = opts
            .clone()
            .with_method(Method::ChFsi(chf.clone()))
            .with_want_vectors(true);
        mo.tol = ResidualTol::Absolute(target);
        let out = super::resumable_inner(
            comm,
            &mut Problem::standard(&mut m),
            &mo,
            None,
            |_, _, _| Ok(()),
        )
        .map_err(no_op_error)?;
        let it = &out.stats.counts;
        counts.iterations += it.iterations;
        counts.products_a += it.products_a;
        counts.tsqr_calls += it.tsqr_calls;
        counts.growths += it.growths;
        counts.bound_raises += it.bound_raises;
        counts.reorth += it.reorth;
        counts.locked = it.locked;
        counts.block = it.block;
        counts.degree = it.degree;
        counts.bounds = it.bounds;
        let timings = out.stats.timings.clone();
        let tau = out.result.tau;
        let theta = out.result.values.clone();
        let y = out
            .result
            .into_x()
            .ok_or(SolverError::Method(EigenFailure::NonFinite {
                what: "reduced route: no vectors",
            }))?;
        let x = br.lift(comm, &y)?;
        // fresh pencil residuals, x_j^H B x_j = 1 up to rounding (normalised as the oracle does)
        let xl = x.local();
        let xs = xl.as_slice().unwrap_or(&[]);
        let nl = a.local_len();
        let mut ax = vec![S::zero(); nl * nev];
        let mut bx = vec![S::zero(); nl * nev];
        if let Err(e) = a.apply_block(nev, xs, &mut ax) {
            match e {}
        }
        if let Err(e) = b.apply_block(nev, xs, &mut bx) {
            match e {}
        }
        counts.products_a += nev as u64;
        counts.products_b += nev as u64;
        let mut s = vec![0.0f64; 2 * nev];
        for i in 0..nl {
            for j in 0..nev {
                let o = i * nev + j;
                let r = ax[o] - bx[o].mul_real(theta[j]);
                s[j] += r.abs2();
                s[nev + j] += (xs[o].conj() * bx[o]).re();
            }
        }
        comm.allreduce_sum(&mut s)?;
        let res: Vec<f64> = (0..nev)
            .map(|j| s[j].sqrt() / s[nev + j].max(f64::MIN_POSITIVE).sqrt())
            .collect();
        let worst = (0..nev)
            .map(|j| res[j] / tol_of(opts.tol, theta[j], ne))
            .fold(0.0f64, f64::max);
        if worst <= 1.0 {
            let (kernel_dim, kernel_margin) = kernel_stats(&theta, &res, tau);
            counts.max_residual = res.iter().copied().fold(0.0, f64::max);
            counts.route = Some(Route::ChFsiReduced);
            counts.ker_b_ratio = br.ker_b_ratio().unwrap_or(0.0);
            let result = EigResult {
                values: theta,
                residuals: res,
                vectors: opts.want_vectors.then_some(x),
                kernel_dim,
                kernel_margin,
                tau,
                norm_est: ne,
                route: Route::ChFsiReduced,
                block_ranks: Some(br.block_ranks()),
            };
            return Ok(Some(Outcome::new(
                result,
                EigStats { counts, timings },
                false,
            )));
        }
        if !worst.is_finite() {
            break;
        }
        target /= 2.0 * worst;
    }
    Err(SolverError::Method(EigenFailure::NotConverged {
        iterations: counts.iterations,
        converged: 0,
        max_residual: f64::NAN,
    }))
}
