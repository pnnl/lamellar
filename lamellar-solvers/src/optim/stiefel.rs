//! The product manifold [`StiefelProduct`], its vectors [`ProductVec`], the retraction curves [`Curve`], and the
//! checkpoint region map [`PieceRegions`].

#![forbid(unsafe_code)]

use super::kernels as kn;
use super::{Factor, LbfgsFailure, OptimError, Retraction, SLOT_ROWS};
use crate::checkpoint::{Piece as CkptPiece, RegionMap};
use crate::comm::{Comm, CommError, any_failed, check_agreement};
use crate::dense::{DenseError, Mat, MatMut, MatRef, eigh};
use crate::error::SolverError;
use crate::scalar::Scalar;
use std::marker::PhantomData;
use std::sync::Mutex;

/// The index of a piece: pieces are numbered factor by factor, `0..total`.
pub type PieceId = usize;

/// The checkpoint region map's limit: owned-piece bit masks of at most 63 words (and one word for the vector count).
pub const MAX_CKPT_PIECES: usize = 63 * 64;

#[derive(Clone, Debug)]
pub(crate) struct PieceInfo {
    pub factor: usize,
    pub row0: u64,
    pub rows: usize,
    /// the global dot slot of the piece's first chunk
    pub slot0: usize,
    pub owner: u32,
}

/// The product manifold `St(n_1, p_1) x ... x St(n_K, p_K)` over `S`, its piece decomposition and placement.
///
/// Built once (collectively); cheap to share by reference. It holds a sub-team communicator for every factor whose
/// pieces have more than one owner ([`Comm::split`]); drop it on every PE before the world.
pub struct StiefelProduct<S> {
    factors: Vec<Factor>,
    pieces: Vec<PieceInfo>,
    fpieces: Vec<std::ops::Range<usize>>,
    nslots: usize,
    me: usize,
    np: usize,
    local: Vec<PieceId>,
    pos: Vec<Option<usize>>,
    lead: Vec<u32>,
    owns: Vec<bool>,
    shared: Vec<bool>,
    subs: Mutex<Vec<Option<Box<dyn Comm + Send>>>>,
    hash: u64,
    _s: PhantomData<fn() -> S>,
}

impl<S> std::fmt::Debug for StiefelProduct<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StiefelProduct")
            .field("factors", &self.factors)
            .field("pieces", &self.pieces.len())
            .field("me", &self.me)
            .field("np", &self.np)
            .finish()
    }
}

/// This PE's pieces of a point or an (ambient) tangent vector: one allocation per piece, row-major `rows x cols`.
#[derive(Clone, Debug, PartialEq)]
pub struct ProductVec<S> {
    pub(crate) parts: Vec<Part<S>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Part<S> {
    pub id: PieceId,
    pub rows: usize,
    pub cols: usize,
    pub data: Vec<S>,
}

impl<S: Scalar> ProductVec<S> {
    /// This PE's pieces in piece order, as `rows x cols` matrices.
    pub fn pieces(&self) -> impl Iterator<Item = (PieceId, MatRef<'_, S>)> {
        self.parts.iter().filter_map(|p| {
            MatRef::from_slice(p.rows, p.cols, &p.data)
                .ok()
                .map(|m| (p.id, m))
        })
    }
    /// Piece `j` if this PE holds it.
    pub fn piece_mut(&mut self, j: PieceId) -> Option<MatMut<'_, S>> {
        self.parts
            .iter_mut()
            .find(|p| p.id == j)
            .and_then(|p| MatMut::from_slice(p.rows, p.cols, &mut p.data).ok())
    }
    /// Piece `j` if this PE holds it.
    pub fn piece(&self, j: PieceId) -> Option<MatRef<'_, S>> {
        self.parts
            .iter()
            .find(|p| p.id == j)
            .and_then(|p| MatRef::from_slice(p.rows, p.cols, &p.data).ok())
    }
    /// Elements held on this PE.
    pub fn local_len(&self) -> usize {
        self.parts.iter().map(|p| p.data.len()).sum()
    }
    /// The piece slices in piece order (row-major).
    pub fn slices(&self) -> impl Iterator<Item = &[S]> {
        self.parts.iter().map(|p| p.data.as_slice())
    }
    /// The mutable piece slices in piece order (row-major).
    pub fn slices_mut(&mut self) -> impl Iterator<Item = &mut [S]> {
        self.parts.iter_mut().map(|p| p.data.as_mut_slice())
    }
    /// Every element is finite.
    pub(crate) fn is_finite(&self) -> bool {
        self.parts
            .iter()
            .all(|p| p.data.iter().all(|v| v.is_finite()))
    }
    pub(crate) fn same_shape(&self, o: &Self) -> bool {
        self.parts.len() == o.parts.len()
            && self.parts.iter().zip(&o.parts).all(|(a, b)| {
                a.id == b.id && a.rows == b.rows && a.cols == b.cols && a.data.len() == b.data.len()
            })
    }
    /// Bitwise equality of every element.
    pub fn bits_eq(&self, o: &Self) -> bool {
        self.same_shape(o)
            && self
                .parts
                .iter()
                .zip(&o.parts)
                .all(|(a, b)| a.data.iter().zip(&b.data).all(|(x, y)| x.bits_eq(*y)))
    }
}

/// Negative zero becomes positive zero (each exact slot has one contributor; the others add `+0.0`).
#[inline]
fn nz(x: f64) -> f64 {
    if x == 0.0 { 0.0 } else { x }
}

fn hash_mix(h: u64, v: u64) -> u64 {
    crate::seed::mix(h ^ v.wrapping_mul(0x9e37_79b9_7f4a_7c15))
}

type Res<T> = Result<T, OptimError>;

fn dense_err(e: DenseError) -> OptimError {
    SolverError::Method(LbfgsFailure::Dense(e))
}

impl<S: Scalar> StiefelProduct<S> {
    /// **Collective.** `owner[j]` is the PE (rank of `comm`) of piece `j` (pieces numbered factor by factor; a
    /// factor's rows split into `pieces` contiguous pieces at multiples of [`SLOT_ROWS`]). Creates one sub-team
    /// communicator ([`Comm::split`]) per factor whose pieces have more than one owner. Checks the arguments
    /// ([`Factor::validate`], `owner.len()`, every owner `< comm.size()`) and that every PE passed the same ones.
    /// PEs that own nothing are allowed; they take part in every collective.
    pub fn new<C: Comm + ?Sized>(comm: &mut C, factors: Vec<Factor>, owner: Vec<u32>) -> Res<Self> {
        let (me, np) = (comm.rank(), comm.size());
        let local = (|| -> Res<()> {
            for f in &factors {
                f.validate().map_err(SolverError::InvalidInput)?;
            }
            let total: u64 = factors.iter().map(|f| f.pieces as u64).sum();
            if owner.len() as u64 != total {
                return Err(SolverError::Shape {
                    what: "owner",
                    expected: total,
                    got: owner.len() as u64,
                });
            }
            if owner.iter().any(|&o| o as usize >= np) {
                return Err(SolverError::InvalidInput(
                    "an owner is not a rank of the communicator",
                ));
            }
            if factors.is_empty() {
                return Err(SolverError::InvalidInput("no factors"));
            }
            Ok(())
        })();
        crate::error::agree_result(comm, local)?;
        let mut h = 0x5332_5354_4945_4645u64;
        for f in &factors {
            h = hash_mix(h, f.rows);
            h = hash_mix(h, f.cols as u64);
            h = hash_mix(h, f.weight.to_bits());
            h = hash_mix(h, f.pieces as u64);
        }
        let shape_hash = h;
        for &o in &owner {
            h = hash_mix(h, o as u64);
        }
        match check_agreement(comm, &[h, S::WORDS as u64]) {
            Ok(()) => {}
            Err(CommError::Disagreement { .. }) => {
                return Err(SolverError::InvalidInput(
                    "PEs passed different factors or owner maps",
                ));
            }
            Err(e) => return Err(e.into()),
        }
        let mut pieces = Vec::new();
        let mut fpieces = Vec::new();
        let mut slot = 0usize;
        for (i, f) in factors.iter().enumerate() {
            let c = f.rows.div_ceil(SLOT_ROWS);
            let k = f.pieces as u64;
            let start = pieces.len();
            for j in 0..k {
                let (c0, c1) = (j * c / k, (j + 1) * c / k);
                let (r0, r1) = (c0 * SLOT_ROWS, (c1 * SLOT_ROWS).min(f.rows));
                pieces.push(PieceInfo {
                    factor: i,
                    row0: r0,
                    rows: (r1 - r0) as usize,
                    slot0: slot,
                    owner: owner[pieces.len()],
                });
                slot += (c1 - c0) as usize;
            }
            fpieces.push(start..pieces.len());
        }
        let mut pos = vec![None; pieces.len()];
        let mut local = Vec::new();
        for (j, p) in pieces.iter().enumerate() {
            if p.owner as usize == me {
                pos[j] = Some(local.len());
                local.push(j);
            }
        }
        let k = factors.len();
        let mut lead = vec![0u32; k];
        let mut owns = vec![false; k];
        let mut shared = vec![false; k];
        let mut subs: Vec<Option<Box<dyn Comm + Send>>> = (0..k).map(|_| None).collect();
        for i in 0..k {
            let r = fpieces[i].clone();
            lead[i] = pieces[r.start].owner;
            let mut members: Vec<u32> = pieces[r.clone()].iter().map(|p| p.owner).collect();
            members.sort_unstable();
            members.dedup();
            owns[i] = members.binary_search(&(me as u32)).is_ok();
            if members.len() > 1 {
                shared[i] = true;
                // collective over the world in factor order
                subs[i] = comm.split(&members)?;
                if owns[i] != subs[i].is_some() {
                    return Err(SolverError::Comm(CommError::Runtime(
                        "split returned an unexpected membership",
                    )));
                }
            }
        }
        let _ = shape_hash;
        Ok(Self {
            factors,
            pieces,
            fpieces,
            nslots: slot,
            me,
            np,
            local,
            pos,
            lead,
            owns,
            shared,
            subs: Mutex::new(subs),
            hash: h,
            _s: PhantomData,
        })
    }

    /// One PE, every piece local (tests, small cases).
    pub fn serial(factors: Vec<Factor>) -> Res<Self> {
        let total: usize = factors.iter().map(|f| f.pieces as usize).sum();
        Self::new(&mut crate::comm::SerialComm, factors, vec![0; total])
    }

    /// A balanced owner map for `n_pe` PEs: pieces by decreasing work (`rows * cols^2`, ties by piece number) go to
    /// the PE with the least work so far (ties: the lowest rank) among those whose memory stays within `cap_bytes`
    /// for `vectors` vectors (`vectors * rows * cols * size_of::<S>()` bytes per piece). Local and deterministic.
    pub fn plan_owners(
        factors: &[Factor],
        n_pe: usize,
        vectors: usize,
        cap_bytes: u64,
    ) -> Res<Vec<u32>> {
        if n_pe == 0 {
            return Err(SolverError::InvalidInput("n_pe must be at least 1"));
        }
        let mut items = Vec::new();
        for f in factors {
            f.validate().map_err(SolverError::InvalidInput)?;
            let c = f.rows.div_ceil(SLOT_ROWS);
            let k = f.pieces as u64;
            for j in 0..k {
                let (c0, c1) = (j * c / k, (j + 1) * c / k);
                let rows = (c1 * SLOT_ROWS).min(f.rows) - c0 * SLOT_ROWS;
                let work = rows as f64 * (f.cols * f.cols) as f64;
                let bytes = vectors as u64 * rows * f.cols as u64 * std::mem::size_of::<S>() as u64;
                items.push((items.len(), work, bytes));
            }
        }
        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by(|&a, &b| items[b].1.total_cmp(&items[a].1).then(a.cmp(&b)));
        let mut work = vec![0.0f64; n_pe];
        let mut mem = vec![0u64; n_pe];
        let mut owner = vec![0u32; items.len()];
        for j in order {
            let (_, w, b) = items[j];
            let mut best: Option<usize> = None;
            for p in 0..n_pe {
                if mem[p].saturating_add(b) > cap_bytes {
                    continue;
                }
                if best.is_none_or(|q| work[p] < work[q]) {
                    best = Some(p);
                }
            }
            let Some(p) = best else {
                return Err(SolverError::InvalidInput(
                    "no PE has room for a piece under the memory cap",
                ));
            };
            work[p] += w;
            mem[p] += b;
            owner[j] = p as u32;
        }
        Ok(owner)
    }

    /// The factors.
    pub fn factors(&self) -> &[Factor] {
        &self.factors
    }
    /// Total number of pieces.
    pub fn num_pieces(&self) -> usize {
        self.pieces.len()
    }
    /// The owner of piece `j`.
    pub fn owner(&self, j: PieceId) -> Option<u32> {
        self.pieces.get(j).map(|p| p.owner)
    }
    /// `(factor, first global row, rows)` of piece `j`.
    pub fn piece_info(&self, j: PieceId) -> Option<(usize, u64, usize)> {
        self.pieces.get(j).map(|p| (p.factor, p.row0, p.rows))
    }
    /// The pieces this PE holds, in piece order.
    pub fn local_pieces(&self) -> &[PieceId] {
        &self.local
    }
    /// A hash of the factors, pieces and owner map (the same on every PE).
    pub fn layout_hash(&self) -> u64 {
        self.hash
    }
    pub(crate) fn pinfo(&self, j: PieceId) -> &PieceInfo {
        &self.pieces[j]
    }

    /// A zero vector (this PE's pieces).
    pub fn zeros(&self) -> ProductVec<S> {
        ProductVec {
            parts: self
                .local
                .iter()
                .map(|&j| {
                    let p = &self.pieces[j];
                    let cols = self.factors[p.factor].cols;
                    Part {
                        id: j,
                        rows: p.rows,
                        cols,
                        data: vec![S::zero(); p.rows * cols],
                    }
                })
                .collect(),
        }
    }

    /// Whether `v` has this PE's pieces with the right shapes.
    pub(crate) fn fits(&self, v: &ProductVec<S>) -> bool {
        v.parts.len() == self.local.len()
            && v.parts.iter().zip(&self.local).all(|(p, &j)| {
                let pi = &self.pieces[j];
                p.id == j
                    && p.rows == pi.rows
                    && p.cols == self.factors[pi.factor].cols
                    && p.data.len() == p.rows * p.cols
            })
    }

    // ------------------------------------------------------------------------------------------- reductions

    /// **Collective (world).** `n` weighted inner products: `parts(d, l)` gives dot `d`'s chunk partials of local
    /// piece `l` (unweighted). Exact slots, folded in slot order with the factor weights.
    pub(crate) fn dots<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        n: usize,
        parts: impl Fn(usize, usize) -> Vec<f64>,
    ) -> Result<Vec<f64>, CommError> {
        let ns = self.nslots;
        let mut buf = vec![0.0f64; n * ns];
        for d in 0..n {
            for (l, &j) in self.local.iter().enumerate() {
                let s0 = self.pieces[j].slot0;
                for (c, v) in parts(d, l).into_iter().enumerate() {
                    buf[d * ns + s0 + c] = nz(v);
                }
            }
        }
        if self.np > 1 {
            comm.allreduce_sum(&mut buf)?;
        }
        let mut out = vec![0.0f64; n];
        for (d, o) in out.iter_mut().enumerate() {
            let mut acc = 0.0f64;
            for (j, p) in self.pieces.iter().enumerate() {
                let w = self.factors[p.factor].weight;
                let nc = self.slots_of(j);
                for c in 0..nc {
                    acc += w * buf[d * ns + p.slot0 + c];
                }
            }
            *o = acc;
        }
        Ok(out)
    }

    fn slots_of(&self, j: PieceId) -> usize {
        let next = self.pieces.get(j + 1).map_or(self.nslots, |p| p.slot0);
        next - self.pieces[j].slot0
    }

    /// **Collective (world).** One value per factor, contributed by the factor's lead owner (exact slots); every PE
    /// gets all `K`.
    pub(crate) fn factor_values<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        mine: &[f64],
    ) -> Result<Vec<f64>, CommError> {
        let mut buf: Vec<f64> = (0..self.factors.len())
            .map(|i| {
                if self.lead[i] as usize == self.me {
                    nz(mine[i])
                } else {
                    0.0
                }
            })
            .collect();
        if self.np > 1 {
            comm.allreduce_sum(&mut buf)?;
        }
        Ok(buf)
    }

    /// **Collective (sub-teams).** Per factor this PE owns, the `p x q` Gram summed over the factor's pieces in piece
    /// order: `g(l)` gives the Gram of local piece `l` (only called for pieces of the factors in `want`). For a factor
    /// with several owners the piece Grams travel as exact slots over its sub-team.
    pub(crate) fn factor_grams(
        &self,
        want: &[bool],
        q: &dyn Fn(usize) -> usize,
        g: &(dyn Fn(usize) -> Vec<S> + Sync),
        par: bool,
    ) -> Result<Vec<Option<Vec<S>>>, CommError> {
        let k = self.factors.len();
        let mut out: Vec<Option<Vec<S>>> = (0..k).map(|_| None).collect();
        let mut subs = self
            .subs
            .lock()
            .map_err(|_| CommError::Runtime("a sub-team lock is poisoned"))?;
        // piece Grams of every wanted local piece, in parallel over pieces (each Gram is itself fixed-order)
        let todo: Vec<usize> = (0..self.local.len())
            .filter(|&l| want[self.pieces[self.local[l]].factor])
            .collect();
        let grams: Vec<Vec<S>> = map_par(todo.len(), par, |t| g(todo[t]));
        let mut got: Vec<Option<Vec<S>>> = (0..self.local.len()).map(|_| None).collect();
        for (t, gr) in todo.into_iter().zip(grams) {
            got[t] = Some(gr);
        }
        for i in 0..k {
            if !want[i] || !self.owns[i] {
                continue;
            }
            let p = self.factors[i].cols;
            let len = p * q(i) * S::WORDS;
            let r = self.fpieces[i].clone();
            let kp = r.len();
            let mut buf = vec![0.0f64; kp * len];
            for (s, j) in r.clone().enumerate() {
                if let Some(l) = self.pos[j]
                    && let Some(gr) = got[l].as_ref()
                {
                    let dst = &mut buf[s * len..(s + 1) * len];
                    for (e, v) in gr.iter().enumerate() {
                        let mut w = [0.0f64; 2];
                        v.to_words(&mut w);
                        for c in 0..S::WORDS {
                            dst[e * S::WORDS + c] = nz(w[c]);
                        }
                    }
                }
            }
            if self.shared[i] {
                let Some(sub) = subs[i].as_mut() else {
                    return Err(CommError::Runtime("missing sub-team of a shared factor"));
                };
                sub.allreduce_sum(&mut buf)?;
            }
            let mut acc = buf[..len].to_vec();
            for s in 1..kp {
                for (a, b) in acc.iter_mut().zip(&buf[s * len..(s + 1) * len]) {
                    *a += *b;
                }
            }
            out[i] = Some(acc.chunks_exact(S::WORDS).map(S::from_words).collect());
        }
        Ok(out)
    }

    /// Per owned factor, `X_i^H V_i` (`p x p`).
    pub(crate) fn grams_xv(
        &self,
        x: &ProductVec<S>,
        v: &ProductVec<S>,
        want: &[bool],
        par: bool,
    ) -> Result<Vec<Option<Vec<S>>>, CommError> {
        let cols = |i: usize| self.factors[i].cols;
        self.factor_grams(
            want,
            &cols,
            &|l| {
                let (a, b) = (&x.parts[l], &v.parts[l]);
                kn::gram(&a.data, &b.data, a.rows, a.cols, b.cols, par)
            },
            par,
        )
    }

    fn all(&self) -> Vec<bool> {
        vec![true; self.factors.len()]
    }

    // ------------------------------------------------------------------------------------------- manifold ops

    /// **Collective.** The weighted inner product `sum_i w_i Re tr(x_i^H y_i)` (fixed-order slots, independent of the
    /// layout).
    pub fn inner<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        x: &ProductVec<S>,
        y: &ProductVec<S>,
    ) -> Res<f64> {
        self.check2(comm, x, y)?;
        Ok(self.inner_par(comm, x, y, false)?)
    }

    pub(crate) fn inner_par<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        x: &ProductVec<S>,
        y: &ProductVec<S>,
        par: bool,
    ) -> Result<f64, CommError> {
        let r = self.dots(comm, 1, |_, l| {
            let (a, b) = (&x.parts[l], &y.parts[l]);
            kn::dot_slots(a.data.as_slice(), b.data.as_slice(), a.rows, a.cols, par)
        })?;
        Ok(r[0])
    }

    fn check2<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        x: &ProductVec<S>,
        y: &ProductVec<S>,
    ) -> Res<()> {
        let ok = self.fits(x) && self.fits(y);
        crate::error::agree_result(
            comm,
            if ok {
                Ok(())
            } else {
                Err(SolverError::Shape {
                    what: "product vector",
                    expected: 0,
                    got: 0,
                })
            },
        )
    }

    /// **Collective.** `v <- P_x(v) = v - x sym(x^H v)`, per factor.
    pub fn project<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        x: &ProductVec<S>,
        v: &mut ProductVec<S>,
    ) -> Res<()> {
        self.check2(comm, x, v)?;
        self.project_par(x, v, false)?;
        Ok(())
    }

    pub(crate) fn project_par(
        &self,
        x: &ProductVec<S>,
        v: &mut ProductVec<S>,
        par: bool,
    ) -> Result<(), CommError> {
        let all = self.all();
        let h = self.grams_xv(x, v, &all, par)?;
        let syms: Vec<Option<Vec<S>>> = h
            .iter()
            .enumerate()
            .map(|(i, g)| g.as_ref().map(|g| kn::sym(g, self.factors[i].cols)))
            .collect();
        for (pv, px) in v.parts.iter_mut().zip(&x.parts) {
            let i = self.pieces[pv.id].factor;
            if let Some(sm) = syms[i].as_ref() {
                kn::mul_into(
                    &mut pv.data,
                    &px.data,
                    pv.rows,
                    pv.cols,
                    sm,
                    pv.cols,
                    -1.0,
                    false,
                    par,
                );
            }
        }
        Ok(())
    }

    /// `v <- v / w_i` per factor (the weighted gradient).
    pub(crate) fn unweight(&self, v: &mut ProductVec<S>, par: bool) {
        for pv in v.parts.iter_mut() {
            let w = self.factors[self.pieces[pv.id].factor].weight;
            if w != 1.0 {
                kn::scale(&mut pv.data, 1.0 / w, par);
            }
        }
    }

    /// **Collective.** `max_i ||x_i^H x_i - I||_max` from a fresh Gram.
    pub fn ortho_defect<C: Comm + ?Sized>(&self, comm: &mut C, x: &ProductVec<S>) -> Res<f64> {
        self.check2(comm, x, x)?;
        Ok(self.defect_par(comm, x, false)?)
    }

    pub(crate) fn defect_par<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        x: &ProductVec<S>,
        par: bool,
    ) -> Result<f64, CommError> {
        let all = self.all();
        let h = self.grams_xv(x, x, &all, par)?;
        let mine: Vec<f64> = h
            .iter()
            .enumerate()
            .map(|(i, g)| {
                g.as_ref()
                    .map_or(0.0, |g| kn::defect_from_identity(g, self.factors[i].cols))
            })
            .collect();
        // NaN would not survive the exact-slot sum as a NaN on other PEs in every order; report it as +inf
        let mine: Vec<f64> = mine
            .into_iter()
            .map(|v| if v.is_nan() { f64::INFINITY } else { v })
            .collect();
        let all = self.factor_values(comm, &mine)?;
        Ok(all.into_iter().fold(0.0f64, f64::max))
    }

    /// One Newton-Schulz step `x <- x (3 I - x^H x) / 2` per factor (deterministic, no factorisation).
    pub(crate) fn newton_schulz(&self, x: &mut ProductVec<S>, par: bool) -> Result<(), CommError> {
        let all = self.all();
        let h = self.grams_xv(x, x, &all, par)?;
        let ms: Vec<Option<Vec<S>>> = h
            .iter()
            .enumerate()
            .map(|(i, g)| {
                g.as_ref().map(|g| {
                    let p = self.factors[i].cols;
                    let mut m = vec![S::zero(); p * p];
                    for a in 0..p {
                        for b in 0..p {
                            let id = if a == b { 3.0 } else { 0.0 };
                            m[a * p + b] = (S::from_real(id) - g[a * p + b]).mul_real(0.5);
                        }
                    }
                    m
                })
            })
            .collect();
        for px in x.parts.iter_mut() {
            if let Some(m) = ms[self.pieces[px.id].factor].as_ref() {
                kn::mul_inplace(&mut px.data, px.rows, px.cols, m, par);
            }
        }
        Ok(())
    }

    /// **Collective.** A seeded random point: Gaussian entries `seed::normal(seed, factor, global row * p + col)`
    /// (`c64`: indices `2 k` and `2 k + 1` for the real and imaginary parts; layout-independent), orthonormalised by
    /// CholQR2. If a Cholesky fails, an unsplit factor falls back to Householder QR; a split one returns
    /// `InvalidInput`. Uses `seed::normal` (libm `ln`, `cos`): bitwise on one machine type.
    pub fn random_point<C: Comm + ?Sized>(&self, comm: &mut C, seed: u64) -> Res<ProductVec<S>> {
        let mut x = self.zeros();
        for px in x.parts.iter_mut() {
            let pi = &self.pieces[px.id];
            let p = px.cols;
            for r in 0..px.rows {
                for c in 0..p {
                    let k = (pi.row0 + r as u64) * p as u64 + c as u64;
                    let v = if S::IS_REAL {
                        S::from_real(crate::seed::normal(seed, pi.factor as u64, k))
                    } else {
                        S::from_parts(
                            crate::seed::normal(seed, pi.factor as u64, 2 * k),
                            crate::seed::normal(seed, pi.factor as u64, 2 * k + 1),
                        )
                    };
                    px.data[r * p + c] = v;
                }
            }
        }
        for _ in 0..2 {
            let r = self.cholqr_step(&mut x);
            crate::error::agree_result(comm, r)?;
        }
        Ok(x)
    }

    /// One CholQR step `x <- x T^{-1}`, `T^H T = x^H x`, with the Householder fallback for unsplit factors.
    fn cholqr_step(&self, x: &mut ProductVec<S>) -> Res<()> {
        let all = self.all();
        let h = self.grams_xv(x, x, &all, false)?;
        for i in 0..self.factors.len() {
            let Some(g) = h[i].as_ref() else { continue };
            let p = self.factors[i].cols;
            let gm = Mat::from_row_major(p, p, g.clone()).map_err(dense_err)?;
            match kn::cholesky(&gm) {
                Ok(t) => {
                    let ti = kn::upper_inverse(&t);
                    for px in x
                        .parts
                        .iter_mut()
                        .filter(|px| self.pieces[px.id].factor == i)
                    {
                        kn::mul_inplace(&mut px.data, px.rows, px.cols, ti.as_slice(), false);
                    }
                }
                Err(e) => {
                    if self.shared[i] {
                        return Err(SolverError::InvalidInput(
                            "random point: CholQR failed on a split factor",
                        ));
                    }
                    let _ = e;
                    self.householder_factor(x, i)?;
                }
            }
        }
        Ok(())
    }

    /// Replace the (unsplit, local) factor `i` of `x` by the Q factor of its Householder QR, with the columns signed
    /// so that `diag(R) > 0`.
    fn householder_factor(&self, x: &mut ProductVec<S>, i: usize) -> Res<()> {
        let p = self.factors[i].cols;
        let mut rows = Vec::new();
        for px in x.parts.iter().filter(|px| self.pieces[px.id].factor == i) {
            rows.extend_from_slice(&px.data);
        }
        let n = rows.len() / p.max(1);
        let a = MatRef::from_slice(n, p, &rows).map_err(dense_err)?;
        let (q, r) = crate::dense::qr(a).map_err(dense_err)?;
        let mut sg = vec![1.0; p];
        for (j, s) in sg.iter_mut().enumerate() {
            let d = r.get(j, j).re();
            if d == 0.0 {
                return Err(SolverError::InvalidInput(
                    "random point: a rank-deficient Gaussian block",
                ));
            }
            if d < 0.0 {
                *s = -1.0;
            }
        }
        let mut at = 0usize;
        for px in x
            .parts
            .iter_mut()
            .filter(|px| self.pieces[px.id].factor == i)
        {
            for rr in 0..px.rows {
                for c in 0..p {
                    px.data[rr * p + c] = q.get(at + rr, c).mul_real(sg[c]);
                }
            }
            at += px.rows;
        }
        Ok(())
    }

    /// **Collective.** `out <- R_x(t xi)` (perturbed starts; the optimiser uses the curve form internally). `xi`
    /// should be tangent at `x`.
    pub fn retract<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        kind: Retraction,
        x: &ProductVec<S>,
        xi: &ProductVec<S>,
        t: f64,
        out: &mut ProductVec<S>,
    ) -> Res<()> {
        self.check2(comm, x, xi)?;
        self.check2(comm, x, out)?;
        let mut a = self.zeros();
        let mut b = xi.clone();
        let data = self.curve_setup(comm, kind, x, &mut a, &mut b, false)?;
        let base = if kind == Retraction::Polar { &a } else { x };
        let curve = Curve {
            m: self,
            kind,
            a: base,
            b: &b,
            fac: data,
            par: false,
        };
        curve.point_into(t, out);
        Ok(())
    }

    /// **Collective.** The per-factor curve data of the line through `x` along `xi`: `S = xi^H xi`; Polar:
    /// `S = U diag(s) U^H` (eigh, `s` clipped at 0), `a <- x U`, `xi <- xi U`. Qr: `a` unused.
    pub(crate) fn curve_setup<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        kind: Retraction,
        x: &ProductVec<S>,
        a: &mut ProductVec<S>,
        xi: &mut ProductVec<S>,
        par: bool,
    ) -> Res<Vec<Option<CurveFactor<S>>>> {
        let all = self.all();
        let sg = self.grams_xv(xi, xi, &all, par)?;
        let res = (|| -> Res<Vec<Option<CurveFactor<S>>>> {
            let mut fac = Vec::with_capacity(self.factors.len());
            for (i, g) in sg.into_iter().enumerate() {
                let Some(g) = g else {
                    fac.push(None);
                    continue;
                };
                let p = self.factors[i].cols;
                match kind {
                    Retraction::Polar => {
                        let gm = Mat::from_row_major(p, p, g).map_err(dense_err)?;
                        let (mut s, u) = eigh(gm.as_ref()).map_err(dense_err)?;
                        s.iter_mut().for_each(|v| *v = v.max(0.0));
                        fac.push(Some(CurveFactor::Polar { u, s }));
                    }
                    Retraction::Qr => fac.push(Some(CurveFactor::Qr { sg: g })),
                }
            }
            Ok(fac)
        })();
        let fac = crate::error::agree_result(comm, res)?;
        if kind == Retraction::Polar {
            for ((pa, px), pxi) in a.parts.iter_mut().zip(&x.parts).zip(xi.parts.iter_mut()) {
                let i = self.pieces[px.id].factor;
                if let Some(CurveFactor::Polar { u, .. }) = fac[i].as_ref() {
                    kn::mul_into(
                        &mut pa.data,
                        &px.data,
                        px.rows,
                        px.cols,
                        u.as_slice(),
                        px.cols,
                        1.0,
                        true,
                        par,
                    );
                    kn::mul_inplace(&mut pxi.data, pxi.rows, pxi.cols, u.as_slice(), par);
                }
            }
        }
        Ok(fac)
    }
}

/// Run `f(i)` for `i in 0..n` on the rayon pool if `par` (results in index order).
fn map_par<T: Send>(n: usize, par: bool, f: impl Fn(usize) -> T + Sync + Send) -> Vec<T> {
    #[cfg(feature = "rayon")]
    {
        if par && n > 1 {
            use rayon::prelude::*;
            return (0..n).into_par_iter().map(f).collect();
        }
    }
    let _ = par;
    (0..n).map(f).collect()
}

/// Per-factor data of a retraction curve.
#[derive(Clone, Debug)]
pub(crate) enum CurveFactor<S> {
    Polar { u: Mat<S>, s: Vec<f64> },
    Qr { sg: Vec<S> },
}

/// A retraction curve `R(t) = (A + t B) M_t` per factor: Polar `A = x U`, `B = xi U`,
/// `M_t = diag((1 + t^2 s)^{-1/2}) U^H`; Qr `A = x`, `B = xi`, `M_t = T_t^{-1}` with `T_t^H T_t = I + t^2 xi^H xi`.
pub struct Curve<'a, S> {
    pub(crate) m: &'a StiefelProduct<S>,
    pub(crate) kind: Retraction,
    pub(crate) a: &'a ProductVec<S>,
    pub(crate) b: &'a ProductVec<S>,
    pub(crate) fac: Vec<Option<CurveFactor<S>>>,
    pub(crate) par: bool,
}

impl<S: Scalar> Curve<'_, S> {
    /// The retraction.
    pub fn kind(&self) -> Retraction {
        self.kind
    }
    /// `(A, B)`: this PE's pieces of the curve's base vectors.
    pub fn base(&self) -> (&ProductVec<S>, &ProductVec<S>) {
        (self.a, self.b)
    }
    /// `M_t` of factor `i` (`p x p`) if this PE owns pieces of it. For Qr a failed Cholesky (only possible with
    /// non-finite data) gives a NaN matrix.
    pub fn coeffs(&self, i: usize, t: f64) -> Option<Mat<S>> {
        let f = self.fac.get(i)?.as_ref()?;
        let p = self.m.factors[i].cols;
        Some(match f {
            CurveFactor::Polar { u, s } => {
                let mut m = Mat::zeros(p, p);
                let ms = m.as_mut_slice();
                for j in 0..p {
                    let d = 1.0 / (1.0 + t * t * s[j]).sqrt();
                    for k in 0..p {
                        ms[j * p + k] = u.get(k, j).conj().mul_real(d);
                    }
                }
                m
            }
            CurveFactor::Qr { sg } => match qr_t(sg, p, t) {
                Some(tm) => kn::upper_inverse(&tm),
                None => Mat::from_row_major(p, p, vec![S::from_real(f64::NAN); p * p])
                    .unwrap_or_else(|_| Mat::zeros(p, p)),
            },
        })
    }

    /// `out <- R(t)` (this PE's pieces). Local: no communication.
    pub fn point_into(&self, t: f64, out: &mut ProductVec<S>) {
        let k = self.m.factors.len();
        let ms: Vec<Option<Mat<S>>> = (0..k).map(|i| self.coeffs(i, t)).collect();
        for ((po, pa), pb) in out.parts.iter_mut().zip(&self.a.parts).zip(&self.b.parts) {
            let i = self.m.pieces[po.id].factor;
            if let Some(mt) = ms[i].as_ref() {
                kn::combine_mul(
                    &mut po.data,
                    &pa.data,
                    &pb.data,
                    t,
                    po.rows,
                    po.cols,
                    mt.as_slice(),
                    po.cols,
                    self.par,
                );
            }
        }
    }

    /// **Collective.** `phi'(t) = sum_i Re tr(G_i^H R_i'(t))` (the **unweighted** pairing with the Euclidean gradient
    /// `g_e` at `R(t)`), by exact formulas: two Grams per factor.
    pub(crate) fn dphi<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        g_e: &ProductVec<S>,
        t: f64,
    ) -> Res<f64> {
        let m = self.m;
        let all = m.all();
        let ha = m.grams_xv(self.a, g_e, &all, self.par)?;
        let hb = m.grams_xv(self.b, g_e, &all, self.par)?;
        let mut mine = vec![0.0f64; m.factors.len()];
        for i in 0..m.factors.len() {
            let (Some(f), Some(ha), Some(hb)) =
                (self.fac[i].as_ref(), ha[i].as_ref(), hb[i].as_ref())
            else {
                continue;
            };
            let p = m.factors[i].cols;
            mine[i] = match f {
                CurveFactor::Polar { u, s } => {
                    let mut acc = 0.0;
                    for j in 0..p {
                        let (mut au, mut bu) = (S::zero(), S::zero());
                        for k in 0..p {
                            au += ha[j * p + k] * u.get(k, j);
                            bu += hb[j * p + k] * u.get(k, j);
                        }
                        let den = 1.0 + t * t * s[j];
                        let d = 1.0 / den.sqrt();
                        let kk = -t * s[j] / den;
                        acc += d * (bu.re() + kk * (au.re() + t * bu.re()));
                    }
                    acc
                }
                CurveFactor::Qr { sg } => match qr_t(sg, p, t) {
                    None => f64::NAN,
                    Some(tm) => {
                        let ti = kn::upper_inverse(&tm);
                        let tis = ti.as_slice();
                        // HR = T^{-H} (HA + t HB); Q = T^{-H} (2 t S) T^{-1}; W = up(Q), half diagonal
                        let comb: Vec<S> = ha
                            .iter()
                            .zip(hb)
                            .map(|(&x, &y)| x + y.mul_real(t))
                            .collect();
                        let hr = small_mul(tis, true, &comb, p);
                        let s2: Vec<S> = sg.iter().map(|v| v.mul_real(2.0 * t)).collect();
                        let q1 = small_mul(tis, true, &s2, p);
                        let q = small_mul(&q1, false, tis, p);
                        let mut acc = 0.0;
                        for a in 0..p {
                            for b in 0..p {
                                acc += kn::rdot(hb[a * p + b], tis[a * p + b]);
                                let w = if a < b {
                                    q[a * p + b]
                                } else if a == b {
                                    S::from_real(0.5 * q[a * p + a].re())
                                } else {
                                    S::zero()
                                };
                                acc -= kn::rdot(hr[a * p + b], w);
                            }
                        }
                        acc
                    }
                },
            };
        }
        let mine: Vec<f64> = mine
            .into_iter()
            .map(|v| if v.is_finite() { v } else { f64::NAN })
            .collect();
        let nan = mine.iter().any(|v| v.is_nan());
        let any_nan = any_failed(comm, nan)?;
        if any_nan {
            return Ok(f64::NAN);
        }
        let vals = m.factor_values(comm, &mine)?;
        Ok(vals.iter().sum())
    }
}

/// `out <- xi`, the curve's direction in the original basis (Polar `B U^H`, Qr a copy of `B`), from the curve data
/// and `b`.
pub(crate) fn direction_from<S: Scalar>(
    m: &StiefelProduct<S>,
    fac: &[Option<CurveFactor<S>>],
    b: &ProductVec<S>,
    out: &mut ProductVec<S>,
    par: bool,
) {
    for (po, pb) in out.parts.iter_mut().zip(&b.parts) {
        let i = m.pieces[po.id].factor;
        match fac[i].as_ref() {
            Some(CurveFactor::Polar { u, .. }) => {
                let p = po.cols;
                let uh = u.adjoint();
                kn::mul_into(
                    &mut po.data,
                    &pb.data,
                    po.rows,
                    p,
                    uh.as_slice(),
                    p,
                    1.0,
                    true,
                    par,
                );
            }
            _ => kn::copy_from(&mut po.data, pb.data.as_slice(), par),
        }
    }
}

/// `T_t` (upper, `T^H T = I + t^2 S`), or `None` if the Cholesky fails.
fn qr_t<S: Scalar>(sg: &[S], p: usize, t: f64) -> Option<Mat<S>> {
    let mut g = vec![S::zero(); p * p];
    for a in 0..p {
        for b in 0..p {
            let id = if a == b { 1.0 } else { 0.0 };
            g[a * p + b] = S::from_real(id) + sg[a * p + b].mul_real(t * t);
        }
    }
    let gm = Mat::from_row_major(p, p, g).ok()?;
    kn::cholesky(&gm).ok()
}

/// `op(A) B` of `p x p` row-major matrices, `op(A) = A^H` if `adj`.
fn small_mul<S: Scalar>(a: &[S], adj: bool, b: &[S], p: usize) -> Vec<S> {
    let mut c = vec![S::zero(); p * p];
    let (la, conj) = if adj {
        (
            crate::dense::gemm::Lay::tr(0, p),
            crate::dense::gemm::Conj::Yes,
        )
    } else {
        (
            crate::dense::gemm::Lay::rm(0, p),
            crate::dense::gemm::Conj::No,
        )
    };
    crate::dense::gemm::gemm(
        p,
        p,
        p,
        1.0,
        a,
        la,
        conj,
        b,
        crate::dense::gemm::Lay::rm(0, p),
        0.0,
        &mut c,
        crate::dense::gemm::Lay::rm(0, p),
    );
    c
}

// ------------------------------------------------------------------------------------------------ checkpoints

/// The checkpoint regions of `nvec` product vectors stored as f64 words (kind `stiefel-pieces`): every PE's block
/// is its pieces in piece order, vector after vector. The region words are the bit mask of owned pieces and the
/// vector count, so a checkpoint loads under another owner map or PE count ([`crate::checkpoint::Checkpointer::load_blocks_remap`]).
#[derive(Clone, Debug)]
pub struct PieceRegions {
    lens: Vec<u64>,
    mask: Vec<u64>,
    nvec: u64,
}

impl PieceRegions {
    /// The global length (f64 words) of the `nvec` vectors.
    pub fn global_len(&self) -> u64 {
        self.nvec * self.lens.iter().sum::<u64>()
    }
    /// This PE's block length (f64 words).
    pub fn local_len(&self) -> u64 {
        self.nvec * self.owned_len(&self.mask)
    }
    fn owned_len(&self, mask: &[u64]) -> u64 {
        (0..self.lens.len())
            .filter(|&j| bit(mask, j))
            .map(|j| self.lens[j])
            .sum()
    }
}

fn bit(mask: &[u64], j: usize) -> bool {
    mask.get(j / 64).is_some_and(|w| (w >> (j % 64)) & 1 == 1)
}

impl RegionMap for PieceRegions {
    fn kind(&self) -> String {
        "stiefel-pieces".into()
    }
    fn region(&self) -> Vec<u64> {
        let mut v = self.mask.clone();
        v.push(self.nvec);
        v
    }
    fn plan(&self, old: &[&[u64]]) -> Result<Vec<CkptPiece>, &'static str> {
        let words = self.mask.len();
        let mut owner = vec![usize::MAX; self.lens.len()];
        for (q, r) in old.iter().enumerate() {
            if r.len() != words + 1 || r[words] != self.nvec {
                return Err("old regions of another piece table or vector count");
            }
            for (j, o) in owner.iter_mut().enumerate() {
                if bit(&r[..words], j) {
                    if *o != usize::MAX {
                        return Err("a piece owned twice in the old regions");
                    }
                    *o = q;
                }
            }
        }
        if owner.contains(&usize::MAX) {
            return Err("a piece not owned in the old regions");
        }
        let old_len: Vec<u64> = old.iter().map(|r| self.owned_len(&r[..words])).collect();
        let mine = self.owned_len(&self.mask);
        let mut out = Vec::new();
        for v in 0..self.nvec {
            let mut at_new = v * mine;
            for j in 0..self.lens.len() {
                if !bit(&self.mask, j) {
                    continue;
                }
                let q = owner[j];
                let before: u64 = (0..j)
                    .filter(|&k| owner[k] == q)
                    .map(|k| self.lens[k])
                    .sum();
                out.push(CkptPiece::new(
                    q,
                    v * old_len[q] + before,
                    at_new,
                    self.lens[j],
                ));
                at_new += self.lens[j];
            }
        }
        Ok(out)
    }
}

impl<S: Scalar> StiefelProduct<S> {
    /// The checkpoint regions of `nvec` vectors (f64 words). `None` above [`MAX_CKPT_PIECES`] pieces.
    pub fn regions(&self, nvec: u64) -> Option<PieceRegions> {
        if self.pieces.len() > MAX_CKPT_PIECES {
            return None;
        }
        let mut mask = vec![0u64; self.pieces.len().div_ceil(64).max(1)];
        for &j in &self.local {
            mask[j / 64] |= 1 << (j % 64);
        }
        Some(PieceRegions {
            lens: self
                .pieces
                .iter()
                .map(|p| (p.rows * self.factors[p.factor].cols * S::WORDS) as u64)
                .collect(),
            mask,
            nvec,
        })
    }

    /// Checkpoint identity entries (keys `s2_*`): the scalar, every factor (rows, cols, weight bits, pieces),
    /// [`SLOT_ROWS`] and the GEMM kernel identifier. The owner map is not part of the identity (a checkpoint
    /// continues bitwise under another owner map).
    pub fn identity_entries(&self) -> Vec<(String, String)> {
        let f: Vec<String> = self
            .factors
            .iter()
            .map(|f| {
                format!(
                    "{}x{}w{:016x}k{}",
                    f.rows,
                    f.cols,
                    f.weight.to_bits(),
                    f.pieces
                )
            })
            .collect();
        vec![
            (
                "s2_scalar".into(),
                if S::IS_REAL {
                    "f64".into()
                } else {
                    "c64".into()
                },
            ),
            ("s2_factors".into(), f.join(",")),
            ("s2_slot_rows".into(), SLOT_ROWS.to_string()),
            ("s2_kernel".into(), crate::dense::gemm::kernel_id().into()),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c64;
    use crate::comm::SerialComm;
    use crate::optim::Factor;

    /// Brockett `f = sum a_r n_k |x_rk|^2` and its Euclidean gradient.
    fn brockett<S: Scalar>(
        m: &StiefelProduct<S>,
        x: &ProductVec<S>,
        g: Option<&mut ProductVec<S>>,
    ) -> f64 {
        let mut f = 0.0;
        let a = |r: usize| 1.0 + 0.37 * ((r * 7) % 11) as f64;
        for p in &x.parts {
            for r in 0..p.rows {
                for k in 0..p.cols {
                    f += a(r) * (k + 1) as f64 * p.data[r * p.cols + k].abs2();
                }
            }
        }
        if let Some(g) = g {
            for (pg, px) in g.parts.iter_mut().zip(&x.parts) {
                for r in 0..px.rows {
                    for k in 0..px.cols {
                        pg.data[r * px.cols + k] =
                            px.data[r * px.cols + k].mul_real(2.0 * a(r) * (k + 1) as f64);
                    }
                }
            }
        }
        let _ = m;
        f
    }

    fn dphi_case<S: Scalar>(kind: Retraction) {
        let m = StiefelProduct::<S>::serial(vec![
            Factor::new(30, 4),
            Factor::new(9, 3).with_weight(2.0),
            Factor::new(5, 5),
        ])
        .unwrap();
        let c = &mut SerialComm;
        let x = m.random_point(c, 3).unwrap();
        let mut xi = m.random_point(c, 4).unwrap();
        m.project(c, &x, &mut xi).unwrap();
        let mut a = m.zeros();
        let mut b = xi.clone();
        let fac = m.curve_setup(c, kind, &x, &mut a, &mut b, false).unwrap();
        let base = if kind == Retraction::Polar { &a } else { &x };
        let curve = Curve {
            m: &m,
            kind,
            a: base,
            b: &b,
            fac,
            par: false,
        };
        let mut pt = m.zeros();
        let mut g = m.zeros();
        // R(0) = x
        curve.point_into(0.0, &mut pt);
        for (u, v) in pt.parts.iter().zip(&x.parts) {
            assert!(
                u.data
                    .iter()
                    .zip(&v.data)
                    .all(|(p, q)| (*p - *q).abs() < 1e-14)
            );
        }
        for t in [0.0, 0.05, 0.4, 1.3] {
            curve.point_into(t, &mut pt);
            assert!(m.ortho_defect(c, &pt).unwrap() < 1e-13);
            brockett(&m, &pt, Some(&mut g));
            let d = curve.dphi(c, &g, t).unwrap();
            let h = 1e-5;
            curve.point_into(t + h, &mut pt);
            let fp = brockett(&m, &pt, None);
            curve.point_into(t - h, &mut pt);
            let fm = brockett(&m, &pt, None);
            let fd = (fp - fm) / (2.0 * h);
            assert!(
                (d - fd).abs() <= 1e-7 * fd.abs().max(1.0),
                "{kind:?} t={t}: phi' {d} vs central {fd}"
            );
        }
        // phi'(0) is the Euclidean pairing <G, xi> (the direction the curve leaves x in)
        brockett(&m, &x, Some(&mut g));
        let d0 = curve.dphi(c, &g, 0.0).unwrap();
        let mut e = 0.0;
        for (pg, pv) in g.parts.iter().zip(&xi.parts) {
            e += pg
                .data
                .iter()
                .zip(&pv.data)
                .map(|(u, v)| (u.conj() * *v).re())
                .sum::<f64>();
        }
        assert!((d0 - e).abs() <= 1e-12 * e.abs().max(1.0));
    }

    #[test]
    fn dphi_matches_central_differences() {
        for kind in [Retraction::Polar, Retraction::Qr] {
            dphi_case::<f64>(kind);
            dphi_case::<c64>(kind);
        }
    }

    /// The GEMM kernel fingerprint is in the identity, and a checkpoint written under another kernel id is refused.
    #[test]
    fn other_kernel_id_is_refused() {
        use crate::checkpoint::{BlockResume, CheckpointConfig, Checkpointer, CkptError};
        let m = StiefelProduct::<f64>::serial(vec![Factor::new(6, 2)]).unwrap();
        let id = m.identity_entries();
        let kernel = id.iter().find(|(k, _)| k == "s2_kernel").map(|(_, v)| v);
        assert_eq!(
            kernel.map(String::as_str),
            Some(crate::dense::gemm::kernel_id())
        );
        let tamper = |mut id: Vec<(String, String)>| {
            for (k, v) in id.iter_mut() {
                if k == "s2_kernel" {
                    *v = "matrixmultiply-0.3-noavx512-0000000000000000".into();
                }
            }
            id
        };
        let d = std::env::temp_dir().join(format!("ls-s2-kernel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let cfg = || CheckpointConfig::new(&d, 7).with_sync(false);
        let c = &mut SerialComm;
        let data = [1.0f64, 2.0, 3.0];
        let mut out = [0.0f64; 3];
        let mut ck = Checkpointer::with_identity(c, cfg(), 0, 3, 3, tamper(id.clone())).unwrap();
        ck.write_blocks(c, &data, &[], None).unwrap();
        let mut ck2 = Checkpointer::with_identity(c, cfg(), 0, 3, 3, id).unwrap();
        assert!(matches!(
            ck2.load_blocks(c, &mut out),
            Err(CkptError::OptsMismatch)
        ));
        // the kernel id it was written with resumes
        let mut ck3 =
            Checkpointer::with_identity(c, cfg(), 0, 3, 3, tamper(m.identity_entries())).unwrap();
        assert!(matches!(
            ck3.load_blocks(c, &mut out),
            Ok(BlockResume::Resumed { .. })
        ));
        assert_eq!(out, data);
        let _ = std::fs::remove_dir_all(&d);
    }
}
