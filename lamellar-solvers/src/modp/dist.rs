//! Distributed `Y = A X` and `X = A^T Y` mod p over a [`DistCsr`] (feature `lamellar`), and the distributed
//! [`RankOperator`] backend.
//!
//! - `A X`: the ghost runs of `X` are fetched by one-sided gets from one publication ([`Halo`], width `b`), then the
//!   local product runs on `[X_own | ghosts]`.
//! - `A^T Y` (`Transpose::ScatterAdd`, M9a): each PE computes the partial sums of every column its rows touch;
//!   owned columns go straight into its output, ghost columns into a publish buffer laid out like its ghost buffer
//!   (same runs, width `b`). Each owner gets, from every PE with ghost runs in its column range, those runs (the run
//!   lists are exchanged once at [`DistSpmv::new`]) and adds them in source-PE order. No AMs.
//!
//! The arithmetic is exact, so results are bitwise independent of the PE count and the backend.

use crate::comm::{Comm, ReduceOp, TeamComm};
use crate::dist::{DistError, Halo, HaloElem, HaloOpts, HaloPlan};
use crate::layout::Partition;
use crate::modp::ModpError;
use crate::modp::field::{PrimeField, Sampler};
use crate::modp::spmm::{ModpValue, SpmmModp};
use crate::modp::wiedemann::operator::{
    OperatorError, Products, Stage, remote_partner_runs, scale_rows, stage_crosses, stage_local,
};
use crate::modp::wiedemann::{Preconditioner, RankOperator, RankOperatorOpts};
use crate::sparse::SparseValue;
use crate::sparse::dist::{DistCsr, agree};
use lamellar::LamellarTeam;
use std::convert::Infallible;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

/// How `A^T Y` is computed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Transpose {
    /// No `A^T Y`.
    None,
    /// `A^T` formed once and distributed by `cols`. **Not implemented in 0.1** (refused by [`DistSpmv::new`]).
    Stored,
    /// Run-based slots, the reverse of the forward halo (M9a; default).
    ScatterAdd,
}

/// Options of [`DistSpmv`] (by value to [`DistSpmv::new`], which keeps them).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[must_use]
pub struct SpmvOpts {
    /// Vectors per product (block width `b`). 1 = SpMV.
    pub block: usize,
    /// The transpose product.
    pub transpose: Transpose,
    /// The largest single get, in rows (as in [`HaloOpts`]).
    pub get_piece: usize,
    /// rayon in the local products. A no-op without the `rayon` feature; never changes results. Off by default; enable inside `pool.install` (see `TsqrOpts::par`).
    pub par: bool,
}

impl SpmvOpts {
    /// Width `block`, `ScatterAdd`, default get size, `par = false`.
    pub fn new(block: usize) -> Self {
        Self {
            block,
            transpose: Transpose::ScatterAdd,
            get_piece: HaloOpts::default().get_piece,
            par: false,
        }
    }

    /// Set [`Self::block`].
    pub fn with_block(mut self, block: usize) -> Self {
        self.block = block;
        self
    }

    /// Set [`Self::transpose`].
    pub fn with_transpose(mut self, t: Transpose) -> Self {
        self.transpose = t;
        self
    }

    /// Set [`Self::get_piece`].
    pub fn with_get_piece(mut self, n: usize) -> Self {
        self.get_piece = n;
        self
    }

    /// Set [`Self::par`].
    pub fn with_par(mut self, par: bool) -> Self {
        self.par = par;
        self
    }

    /// Check the options: `block >= 1`, `get_piece >= 1`.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.block == 0 {
            return Err("block width must be >= 1");
        }
        if self.get_piece == 0 {
            return Err("get_piece must be >= 1");
        }
        Ok(())
    }
}

/// Counters of one PE.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct SpmvStats {
    /// `A X` products
    pub applies: u64,
    /// `A^T Y` products
    pub applies_t: u64,
    /// seconds in the exchanges (publish, gets, release)
    pub t_exchange: f64,
    /// seconds in the local products
    pub t_compute: f64,
    /// elements fetched
    pub fetched: u64,
}

/// Distributed `Y = A X` and `X = A^T Y` mod p. `x` and `y` are this PE's blocks, row-major `n_local x b`.
pub struct DistSpmv<F: PrimeField, V>
where
    F::Elem: HaloElem,
{
    f: F,
    a: DistCsr<V>,
    opts: SpmvOpts,
    team: Arc<LamellarTeam>,
    hx: Halo<F::Elem>,
    hs: Option<Halo<F::Elem>>,
    /// scatter-add receipts: (global slot index, len, owned local column), in source-PE order
    recv: Vec<(u64, usize, usize)>,
    /// workspace of `(n_own + ghost_len) * b`: `[x_own | ghosts]` in `apply`, the local `A^T y` in `apply_t`
    ws: Vec<F::Elem>,
    /// workspace of the longest receipt (`apply_t`)
    rbuf: Vec<F::Elem>,
    stats: SpmvStats,
}

impl<F: PrimeField, V: ModpValue<F> + SparseValue + HaloElem> DistSpmv<F, V>
where
    F::Elem: HaloElem,
{
    /// **Collective** (allocates the publish arrays and exchanges the ghost-run lists once). The options must be the
    /// same on every PE (checked). All PEs or none. Errors: `InvalidOpts` (block width 0, options that differ
    /// between PEs), `Unsupported` (`Transpose::Stored`), `Dist` (a layout that does not fit the team, a failed
    /// exchange); `Remote` on the other PEs.
    pub fn new(
        comm: &mut TeamComm,
        a: DistCsr<V>,
        f: F,
        opts: SpmvOpts,
    ) -> Result<Self, ModpError<Infallible>> {
        let me = comm.rank();
        let np = comm.size();
        let local = if let Err(s) = opts.validate() {
            Err(ModpError::InvalidOpts(s))
        } else if opts.transpose == Transpose::Stored {
            Err(ModpError::Unsupported(
                "Transpose::Stored (not implemented in 0.1)",
            ))
        } else if a.rows().np() != np {
            Err(ModpError::Dist(DistError::BadLayout(
                "matrix layout does not match the team",
            )))
        } else {
            Ok(())
        };
        crate::error::agree(comm, local, false)?;
        let code = [opts.block as u64, opts.transpose as u64, f.modulus()];
        let mut mx = code;
        comm.allreduce_u64(&mut mx, ReduceOp::Max)?;
        crate::error::agree(
            comm,
            if mx == code {
                Ok(())
            } else {
                Err(ModpError::InvalidOpts("PEs passed different options"))
            },
            false,
        )?;
        let team = comm.team().clone();
        let hopts = HaloOpts::default().with_get_piece(opts.get_piece);
        let w = opts.block;
        let plan = HaloPlan::build(a.cols(), me, 0, 0, |_| Vec::new())?;
        let hx = Halo::new(&team, a.cols().clone(), plan, w, hopts.clone())?;
        let (hs, recv) = if opts.transpose == Transpose::ScatterAdd {
            // slot partition: PE q owns ghost_len(q) slots
            let spart =
                Partition::from_local_rows(comm, a.ghost_len() as u64).map_err(DistError::from)?;
            // exchange every PE's run list (start, len) once
            let rpart = Partition::from_local_rows(comm, a.ghost_runs().len() as u64)
                .map_err(DistError::from)?;
            let mine: Vec<u64> = a
                .ghost_runs()
                .iter()
                .flat_map(|r| [r.start, r.len as u64])
                .collect();
            let rplan = HaloPlan::build(&rpart, me, 0, 0, |_| Vec::new())?;
            let mut hr: Halo<u64> = Halo::new(&team, rpart.clone(), rplan, 2, HaloOpts::default())?;
            let mut all = vec![0u64; rpart.n() as usize * 2];
            let r = hr
                .with_published(&mine, |p| p.get(0..rpart.n(), &mut all))
                .and_then(|x| x);
            agree(comm, r)?;
            let own = a.cols().range(me);
            let mut recv = Vec::new();
            for q in 0..np {
                if q == me {
                    continue;
                }
                let mut off = spart.range(q).start;
                for k in rpart.range(q) {
                    let (s, l) = (all[2 * k as usize], all[2 * k as usize + 1]);
                    let (x0, x1) = (s.max(own.start), (s + l).min(own.end));
                    if x0 < x1 {
                        recv.push((
                            off + (x0 - s),
                            (x1 - x0) as usize,
                            (x0 - own.start) as usize,
                        ));
                    }
                    off += l;
                }
            }
            let splan = HaloPlan::build(&spart, me, 0, 0, |_| Vec::new())?;
            (Some(Halo::new(&team, spart, splan, w, hopts)?), recv)
        } else {
            (None, Vec::new())
        };
        let ws = vec![f.zero(); (a.n_own() + a.ghost_len()) * w];
        let rbuf = vec![f.zero(); recv.iter().map(|r| r.1).max().unwrap_or(0) * w];
        Ok(Self {
            f,
            a,
            opts,
            team,
            hx,
            hs,
            recv,
            ws,
            rbuf,
            stats: SpmvStats::default(),
        })
    }

    /// **Collective:** `y = A x`. A block of the wrong length is replaced by zeros so that every collective call is
    /// still made; the error is returned afterwards (on this PE).
    pub fn apply(&mut self, x: &[F::Elem], y: &mut [F::Elem]) -> Result<(), DistError> {
        let f = self.f;
        let w = self.opts.block;
        let n_own = self.a.n_own();
        let nrows = self.a.local().nrows;
        let bad = (x.len() != n_own * w)
            .then_some(DistError::Shape {
                what: "x block",
                expected: (n_own * w) as u64,
                got: x.len() as u64,
            })
            .or((y.len() != nrows * w).then_some(DistError::Shape {
                what: "y block",
                expected: (nrows * w) as u64,
                got: y.len() as u64,
            }));
        let zx;
        let xs: &[F::Elem] = if x.len() == n_own * w {
            x
        } else {
            zx = vec![f.zero(); n_own * w];
            &zx
        };
        let t0 = Instant::now();
        // [x_own | ghosts] in the persistent workspace; the ghost gets land in its tail
        let own = n_own * w;
        let mut xf = std::mem::take(&mut self.ws);
        xf.resize((n_own + self.a.ghost_len()) * w, f.zero());
        xf[..own].copy_from_slice(xs);
        let a = &self.a;
        let r = self.hx.with_published(xs, |p| {
            p.get_runs_into(
                a.ghost_runs()
                    .iter()
                    .map(|r| r.start..r.start + r.len as u64),
                &mut xf,
                own,
            )
        });
        self.stats.t_exchange += t0.elapsed().as_secs_f64();
        self.stats.fetched += (self.a.ghost_len() * w) as u64;
        let r = r.and_then(|x| x);
        // the product goes straight into y; with a bad block or a failed exchange, y is left as it was
        let mut c = Ok(());
        if bad.is_none() && r.is_ok() {
            let t0 = Instant::now();
            c = self
                .a
                .local()
                .spmm(&f, w, &xf, y, self.opts.par)
                .map_err(|_| DistError::Runtime("local product"));
            self.stats.t_compute += t0.elapsed().as_secs_f64();
        }
        self.ws = xf;
        self.stats.applies += 1;
        if let Some(e) = bad {
            return Err(e);
        }
        r?;
        c
    }

    /// **Collective:** `x = A^T y`. With `Transpose::None`, `Err` on every PE before any collective call.
    pub fn apply_t(&mut self, y: &[F::Elem], x: &mut [F::Elem]) -> Result<(), DistError> {
        self.apply_t_scaled(y, x, None)
    }

    /// [`Self::apply_t`], with row `i` of `x` then multiplied by `d[i]` (`d.len() == n_own`) in the same pass that
    /// writes `x` (the same products as a separate scaling pass).
    pub(crate) fn apply_t_scaled(
        &mut self,
        y: &[F::Elem],
        x: &mut [F::Elem],
        d: Option<&[F::Elem]>,
    ) -> Result<(), DistError> {
        let f = self.f;
        let w = self.opts.block;
        let n_own = self.a.n_own();
        let nrows = self.a.local().nrows;
        let Some(hs) = self.hs.as_mut() else {
            return Err(DistError::BadLayout("no transpose (Transpose::None)"));
        };
        let bad = (y.len() != nrows * w)
            .then_some(DistError::Shape {
                what: "y block",
                expected: (nrows * w) as u64,
                got: y.len() as u64,
            })
            .or((x.len() != n_own * w).then_some(DistError::Shape {
                what: "x block",
                expected: (n_own * w) as u64,
                got: x.len() as u64,
            }))
            .or(d
                .is_some_and(|d| d.len() != n_own)
                .then_some(DistError::Shape {
                    what: "scaling",
                    expected: n_own as u64,
                    got: d.map_or(0, |d| d.len()) as u64,
                }));
        let zy;
        let ys: &[F::Elem] = if y.len() == nrows * w {
            y
        } else {
            zy = vec![f.zero(); nrows * w];
            &zy
        };
        let t0 = Instant::now();
        let ncl = n_own + self.a.ghost_len();
        // the local A^T y in the persistent workspace: [owned columns | partial sums of the ghost columns]
        let mut t = std::mem::take(&mut self.ws);
        t.resize(ncl * w, f.zero());
        let c = self
            .a
            .local()
            .spmm_t(&f, w, ys, &mut t, self.opts.par)
            .map_err(|_| DistError::Runtime("local product"));
        self.stats.t_compute += t0.elapsed().as_secs_f64();
        let t0 = Instant::now();
        let (own, partial) = t.split_at_mut(n_own * w);
        let recv = &self.recv;
        let rbuf = &mut self.rbuf;
        // the receipts are added into the owned part in place, in source-PE order
        let r = hs.with_published(partial, |p| -> Result<u64, DistError> {
            let mut got = 0u64;
            for &(slot, len, col) in recv {
                p.get_runs_into(std::iter::once(slot..slot + len as u64), rbuf, 0)?;
                for (o, &v) in own[col * w..(col + len) * w]
                    .iter_mut()
                    .zip(&rbuf[..len * w])
                {
                    *o = f.add(*o, v);
                }
                got += (len * w) as u64;
            }
            Ok(got)
        });
        self.stats.t_exchange += t0.elapsed().as_secs_f64();
        self.stats.applies_t += 1;
        let done = (|| {
            if let Some(e) = bad {
                return Err(e);
            }
            self.stats.fetched += r.and_then(|x| x)?;
            c?;
            match d {
                None => x.copy_from_slice(own),
                Some(d) => {
                    for ((xr, or), &di) in x.chunks_mut(w).zip(own.chunks(w)).zip(d) {
                        for (xv, &ov) in xr.iter_mut().zip(or) {
                            *xv = f.mul(ov, di);
                        }
                    }
                }
            }
            Ok(())
        })();
        self.ws = t;
        done
    }

    /// The field.
    pub fn field(&self) -> &F {
        &self.f
    }
    /// The matrix.
    pub fn matrix(&self) -> &DistCsr<V> {
        &self.a
    }
    /// The options.
    pub fn opts(&self) -> &SpmvOpts {
        &self.opts
    }
    /// The counters.
    pub fn stats(&self) -> &SpmvStats {
        &self.stats
    }
}

struct DistProducts<F: PrimeField, V>
where
    F::Elem: HaloElem,
{
    spmv: DistSpmv<F, V>,
    on_rows: bool,
    bf: Option<Halo<F::Elem>>,
}

impl<F: PrimeField, V: ModpValue<F> + SparseValue + HaloElem> Products<F> for DistProducts<F, V>
where
    F::Elem: HaloElem,
{
    fn op_range(&self) -> Range<u64> {
        let a = self.spmv.matrix();
        if self.on_rows {
            a.rows().range(a.me())
        } else {
            a.cols().range(a.me())
        }
    }
    fn other_range(&self) -> Range<u64> {
        let a = self.spmv.matrix();
        if self.on_rows {
            a.cols().range(a.me())
        } else {
            a.rows().range(a.me())
        }
    }
    fn sizes(&self) -> (u64, u64) {
        let (m, n) = self.spmv.matrix().shape();
        if self.on_rows { (m, n) } else { (n, m) }
    }
    fn id_part(&self, f: &F) -> crate::modp::wiedemann::operator::IdPart {
        let a = self.spmv.matrix();
        let (h, nnz) = crate::modp::cert::dist_partial_id(a, |v| V::int_value(f, v));
        let (m, n) = a.shape();
        (h, nnz, m, n, self.on_rows)
    }
    fn out(
        &mut self,
        f: &F,
        w: usize,
        v: &[F::Elem],
        t: &mut [F::Elem],
        d: &[F::Elem],
    ) -> Result<(), OperatorError> {
        if self.on_rows {
            // D2 in the pass that writes t
            self.spmv.apply_t_scaled(v, t, Some(d))?
        } else {
            self.spmv.apply(v, t)?;
            scale_rows(f, d, w, t);
        }
        Ok(())
    }
    fn back(
        &mut self,
        _f: &F,
        _w: usize,
        t: &[F::Elem],
        y: &mut [F::Elem],
    ) -> Result<(), OperatorError> {
        if self.on_rows {
            self.spmv.apply(t, y)?
        } else {
            self.spmv.apply_t(t, y)?
        }
        Ok(())
    }
    fn stage(
        &mut self,
        f: &F,
        smp: &Sampler,
        bl: &[(u64, u32)],
        s: Stage,
        transpose: bool,
        w: usize,
        x: &[F::Elem],
        out: &mut [F::Elem],
    ) -> Result<(), OperatorError> {
        let m = self.sizes().0;
        let range = self.op_range();
        let Some(h) = self.bf.as_mut() else {
            return Err(OperatorError::Internal("no butterfly exchange array"));
        };
        let mut remote: Vec<(u64, u64, Vec<F::Elem>)> = Vec::new();
        let mut err = None;
        if stage_crosses(m, bl, s, h.partition().offsets()) {
            let runs = remote_partner_runs(m, bl, s, range.clone());
            let r = h.with_published(x, |p| -> Result<(), DistError> {
                for &(st, len) in &runs {
                    let mut d = vec![f.zero(); len as usize * w];
                    p.get(st..st + len, &mut d)?;
                    remote.push((st, len, d));
                }
                Ok(())
            });
            if let Err(e) = r.and_then(|x| x) {
                err = Some(OperatorError::Dist(e));
            }
        }
        if let Some(e) = err {
            return Err(e);
        }
        stage_local(f, smp, m, bl, s, transpose, range, w, x, &remote, out)
            .map_err(|_| OperatorError::Dist(DistError::Runtime("butterfly partner row missing")))
    }
}

impl<F: PrimeField> RankOperator<F> {
    /// **Collective.** The rank operator over the distributed product `spmv`, which must have a transpose
    /// (`Transpose::ScatterAdd`); blocks of the product's width. With `Butterfly`, allocates the exchange array on the
    /// operator's layout. `opts.width` must be 0 or the product's block width, and `opts.par` is ignored (see
    /// [`RankOperatorOpts`]). All PEs or none (the checks are deterministic when the options agree: the product's
    /// were agreed at [`DistSpmv::new`]; `opts` must be the same on every PE).
    pub fn new<V: ModpValue<F> + SparseValue + HaloElem>(
        spmv: DistSpmv<F, V>,
        opts: RankOperatorOpts,
    ) -> Result<Self, ModpError<Infallible>>
    where
        F::Elem: HaloElem,
    {
        if spmv.opts.transpose != Transpose::ScatterAdd {
            return Err(ModpError::InvalidOpts(
                "RankOperator needs a DistSpmv with a transpose",
            ));
        }
        let w = spmv.opts.block;
        if opts.width != 0 && opts.width != w {
            return Err(ModpError::InvalidOpts(
                "RankOperatorOpts::width must be 0 or the DistSpmv block width",
            ));
        }
        let (precond, seed) = (opts.precond, opts.precond_seed);
        let f = spmv.f;
        let (m, n) = spmv.a.shape();
        let on_rows = m <= n;
        let bf = if precond == Preconditioner::Butterfly {
            let part = if on_rows {
                spmv.a.rows().clone()
            } else {
                spmv.a.cols().clone()
            };
            let plan = HaloPlan::build(&part, spmv.a.me(), 0, 0, |_| Vec::new())
                .map_err(ModpError::Dist)?;
            Some(
                Halo::new(&spmv.team, part, plan, w, HaloOpts::default())
                    .map_err(ModpError::Dist)?,
            )
        } else {
            None
        };
        Ok(Self::from_products(
            f,
            Box::new(DistProducts { spmv, on_rows, bf }),
            precond,
            seed,
            w,
        ))
    }
}
