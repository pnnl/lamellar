//! Distributed vectors over a Lamellar team: [`HaloPlan`] and the halo exchange [`Halo`] (feature `lamellar`), over a
//! [`Partition`] of the rows (re-exported from [`crate::layout`] with [`BlockLayout`]).
//!
//! A `Halo<T>` publishes `width` elements of type `T` per row (`T` = `f64`, `u32`, `u64`, ...); a complex vector is
//! `T = f64` with `width = 2` (re, im), which the `_c64` methods handle.
//!
//! An operator whose rows read entries owned by other PEs (its *ghosts*) publishes its input vector, fetches the
//! ghosts its rows need by one-sided gets, computes, and releases the vector:
//!
//! ```text
//! halo.with_published_c64(x, |p| {
//!     for pi in 0..p.parts() {
//!         let view = p.fetch_part(pi)?;           // one-sided: this part's ghost runs
//!         for r in view.rows() { /* y[r - lo] = sum_c H[r, c] * view.at(c) */ }
//!     }
//!     Ok(())
//! })??;
//! ```
//!
//! Rows that change on every publication (sampled neighbours, for example) need no plan:
//! [`Published::start_fetch_ids`] starts a batched, non-blocking fetch of a sorted id list and
//! [`Published::wait_ids`] returns its [`IdsView`]. For element types that implement [`RowFetchElem`] (`f32`, `f64`,
//! `u32`, `u64`), [`Published::start_fetch_rows`] does the same with one active message per owner that carries one
//! local row offset per row and returns the rows contiguously (instead of one index per element).
//!
//! # Collective rules
//!
//! - [`Halo::with_published`] is the only way to publish, so the release barrier cannot be forgotten; it takes
//!   `&mut self`, so nested publishing on one `Halo` does not compile. It completes both of its barriers on every
//!   path (all or none), including when `x` has the wrong length or `f` returns an error.
//! - Every PE calls `with_published` and [`Halo::gather_to_root`] the same number of times, in the same order.
//!   Inside `f`, gets are one-sided and may differ between PEs (PEs may have different numbers of parts); any
//!   collective call inside `f` must be made by every PE.
//! - Blocking SPMD calls: not from inside an active message or async task; from one thread per PE at a time (a rayon
//!   worker inside `pool.install` is fine). The Krylov path uses no active messages, so it works with one Lamellar
//!   thread per PE.
//!
//! # Safety argument for the `unsafe` inside
//!
//! A PE writes only its own local block of the publish array, and only between the release barrier of the previous
//! publication and the publish barrier of the next; readers get only between the publish and the release barriers.
//! One array is enough.
//!
//! # Memory
//!
//! The publish array holds `L * width` elements per PE (`L` = [`Partition::max_len`], the longest range), the ghost
//! buffer `G * width` (`G` = the largest part's ghost rows, [`HaloPlan::ghost_len`]); for `c64` that is `16 L` and `16 G`
//! bytes. Gets are issued in pieces of at most [`HaloOpts::get_piece`] rows, which bounds the runtime's transient
//! buffers.

#![allow(unsafe_code)]

use crate::c64;
pub use crate::layout::{BlockLayout, LayoutError, Partition};
use lamellar::LamellarTask;
use lamellar::active_messaging::prelude::*;
use lamellar::array::ArrayFetchBatchOpHandle;
use lamellar::array::prelude::*;
use lamellar::memregion::prelude::{Dist, LamellarBuffer};
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

/// Errors of the `dist` module.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DistError {
    /// A vector of the wrong length (`what` names it).
    Shape {
        /// the argument
        what: &'static str,
        /// the expected length
        expected: u64,
        /// the given length
        got: u64,
    },
    /// Invalid layout parameters (or a layout that does not fit the team).
    BadLayout(&'static str),
    /// A part index out of range.
    BadPart,
    /// A range outside the global vector.
    OutOfRange,
    /// This process is not a member of the team.
    NotInTeam,
    /// The runtime could not complete an operation.
    Runtime(&'static str),
    /// A distributed operation failed on another PE (errors are agreed collectively).
    Remote,
}

impl std::fmt::Display for DistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DistError::Shape {
                what,
                expected,
                got,
            } => write!(f, "{what}: length {got}, expected {expected}"),
            DistError::Remote => write!(f, "another PE failed"),
            DistError::BadLayout(s) => write!(f, "bad layout: {s}"),
            DistError::BadPart => write!(f, "part index out of range"),
            DistError::OutOfRange => write!(f, "range outside the global vector"),
            DistError::NotInTeam => write!(f, "this PE is not a member of the team"),
            DistError::Runtime(s) => write!(f, "runtime: {s}"),
        }
    }
}

impl std::error::Error for DistError {}

impl From<LayoutError> for DistError {
    fn from(e: LayoutError) -> Self {
        match e {
            LayoutError::Invalid(s) => DistError::BadLayout(s),
            _ => DistError::BadLayout("layout construction failed"),
        }
    }
}

/// A contiguous run of remote rows: global indices `start .. start + len`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    /// first global index
    pub start: u64,
    /// number of elements
    pub len: usize,
}

/// One part of a PE's rows and its ghost runs.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Part {
    rows: Range<u64>,
    runs: Vec<Run>,
    /// offset of each run in the ghost buffer
    off: Vec<usize>,
}

/// This PE's rows cut into parts, each with its sorted, merged ghost runs (outside the PE's own block).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HaloPlan {
    parts: Vec<Part>,
    ghost_len: usize,
}

impl HaloPlan {
    /// Local (not collective). The plan of PE `me` of `part`. `runs_of(rows)` is the operator's geometry: the global
    /// indices that rows `rows` read, as runs, in any order. The plan clips them to the global range, removes the
    /// local block, sorts them and merges runs separated by at most `gap` rows (the gap is fetched too). `part_rows`
    /// rows per part; 0 for one part. On an empty local block `runs_of` is called once with the empty range: no
    /// runs gives a plan with no parts, runs give one part with no rows that fetches them (a caller with a fixed
    /// list of rows to fetch gets them on every PE).
    pub fn build(
        part: &Partition,
        me: usize,
        part_rows: usize,
        gap: u64,
        mut runs_of: impl FnMut(Range<u64>) -> Vec<Run>,
    ) -> Result<Self, DistError> {
        if me >= part.np() {
            return Err(DistError::BadLayout("PE index out of range"));
        }
        let Range { start: lo, end: hi } = part.range(me);
        let n = part.n();
        let step = if part_rows == 0 {
            (hi - lo).max(1)
        } else {
            part_rows as u64
        };
        let mut parts = Vec::new();
        let mut rlo = lo;
        while rlo < hi {
            let rhi = (rlo + step).min(hi);
            let runs = normalize(runs_of(rlo..rhi), n, lo, hi, gap)?;
            let mut off = Vec::with_capacity(runs.len());
            let mut tot = 0usize;
            for r in &runs {
                off.push(tot);
                tot = tot.checked_add(r.len).ok_or(DistError::OutOfRange)?;
            }
            parts.push(Part {
                rows: rlo..rhi,
                runs,
                off,
            });
            rlo = rhi;
        }
        // An empty local block reads no rows of its own, but a caller whose runs do not depend on the rows (a
        // fixed list of global rows to fetch) still needs them: `runs_of` is asked once for the empty range, and
        // a non-empty answer is one part with no rows. A row geometry answers nothing, so its plan stays empty.
        if lo == hi {
            let runs = normalize(runs_of(lo..lo), n, lo, hi, gap)?;
            if !runs.is_empty() {
                let mut off = Vec::with_capacity(runs.len());
                let mut tot = 0usize;
                for r in &runs {
                    off.push(tot);
                    tot = tot.checked_add(r.len).ok_or(DistError::OutOfRange)?;
                }
                parts.push(Part {
                    rows: lo..lo,
                    runs,
                    off,
                });
            }
        }
        let ghost_len = parts
            .iter()
            .map(|p| p.runs.iter().map(|r| r.len).sum::<usize>())
            .max()
            .unwrap_or(0);
        Ok(Self { parts, ghost_len })
    }

    /// Number of parts (0 for an empty block that fetches nothing).
    pub fn parts(&self) -> usize {
        self.parts.len()
    }

    /// Ghost buffer size in elements: the largest part's ghosts.
    pub fn ghost_len(&self) -> usize {
        self.ghost_len
    }

    /// Ghost runs over all parts.
    pub fn ghost_runs(&self) -> usize {
        self.parts.iter().map(|p| p.runs.len()).sum()
    }

    /// Ghost elements fetched per product (all parts).
    pub fn ghost_total(&self) -> usize {
        self.parts
            .iter()
            .map(|p| p.runs.iter().map(|r| r.len).sum::<usize>())
            .sum()
    }

    /// The rows and runs of part `pi`.
    pub fn part(&self, pi: usize) -> Option<(Range<u64>, &[Run])> {
        self.parts
            .get(pi)
            .map(|p| (p.rows.clone(), p.runs.as_slice()))
    }
}

/// Clip to `[0, n)`, remove `[lo, hi)`, sort, merge with `gap`.
fn normalize(runs: Vec<Run>, n: u64, lo: u64, hi: u64, gap: u64) -> Result<Vec<Run>, DistError> {
    let mut iv: Vec<(u64, u64)> = Vec::with_capacity(runs.len());
    for r in runs {
        let a = r.start.min(n);
        let b = r.start.saturating_add(r.len as u64).min(n);
        if a >= b {
            continue;
        }
        // remove the local block
        if a < lo {
            iv.push((a, b.min(lo)));
        }
        if b > hi {
            iv.push((a.max(hi), b));
        }
    }
    iv.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(iv.len());
    for (a, b) in iv {
        match out.last_mut() {
            Some(last) if a <= last.1.saturating_add(gap) && !(last.1 <= lo && a >= hi) => {
                // merge (never across the local block, which is not fetched)
                last.1 = last.1.max(b);
            }
            _ => out.push((a, b)),
        }
    }
    out.into_iter()
        .map(|(a, b)| {
            usize::try_from(b - a)
                .map(|len| Run { start: a, len })
                .map_err(|_| DistError::OutOfRange)
        })
        .collect()
}

/// An element type a [`Halo`] can publish: any Lamellar array element (`f64`, `u32`, `u64`, ...).
pub trait HaloElem: Dist + _ArrayOps + Copy + Default + 'static {}
impl<T: Dist + _ArrayOps + Copy + Default + 'static> HaloElem for T {}

/// Options of a [`Halo`] (by value to [`Halo::new`], which keeps them).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[must_use]
pub struct HaloOpts {
    /// Largest single get, in rows (default 2^20; 16 MiB of `c64`): bounds the runtime's transient buffers.
    pub get_piece: usize,
}

impl Default for HaloOpts {
    fn default() -> Self {
        Self { get_piece: 1 << 20 }
    }
}

impl HaloOpts {
    /// Set [`Self::get_piece`] (at least 1).
    pub fn with_get_piece(mut self, n: usize) -> Self {
        self.get_piece = n.max(1);
        self
    }
}

/// Timings and traffic of a [`Halo`] on this PE.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct HaloStats {
    /// calls of [`Halo::with_published`]
    pub publishes: u64,
    /// seconds writing the block and in the publish barrier
    pub t_publish: f64,
    /// seconds fetching ghosts and ranges
    pub t_fetch: f64,
    /// seconds in `f` minus the fetches
    pub t_compute: f64,
    /// seconds in the release barrier
    pub t_release: f64,
    /// bytes fetched
    pub bytes_fetched: u64,
}

/// One published vector per operator: an `UnsafeArray<T>` holding `max_len * width` elements per PE (every PE holds
/// the same amount; PE `p`'s rows start at array index `p * max_len * width`), plus the ghost buffer of one part. See
/// the [module documentation](self).
pub struct Halo<T: HaloElem = f64> {
    team: Arc<LamellarTeam>,
    part: Partition,
    me: usize,
    width: usize,
    cap: usize,
    buf: UnsafeArray<T>,
    plan: HaloPlan,
    ghost: Vec<T>,
    opts: HaloOpts,
    stats: HaloStats,
    /// id fetches of the current publication not yet waited for (drained before the release barrier)
    pending: Vec<Option<PendingIds<T>>>,
}

/// The in-flight loads of one [`Published::start_fetch_ids`] (element loads) or [`Published::start_fetch_rows`]
/// (row messages); one of the two lists is empty.
struct PendingIds<T: HaloElem> {
    loads: Vec<ArrayFetchBatchOpHandle<T>>,
    rows: Vec<LamellarTask<Vec<T>>>,
    ids: Vec<u64>,
}

impl<T: HaloElem> Halo<T> {
    /// **Collective** (every PE of `team` calls it or none): allocate the publish array over `team`, which must be
    /// the team `part` describes; `width` elements of `T` per row (>= 1). A local argument error is returned after
    /// the collective allocation, so the other PEs do not hang.
    pub fn new(
        team: &Arc<LamellarTeam>,
        part: Partition,
        plan: HaloPlan,
        width: usize,
        opts: HaloOpts,
    ) -> Result<Self, DistError> {
        let me = team.team_pe_id().map_err(|_| DistError::NotInTeam)?;
        let np = team.num_pes();
        let ok = part.np() == np && width >= 1;
        let cap = part.max_len().max(1);
        let len = cap
            .checked_mul(width.max(1))
            .and_then(|x| x.checked_mul(np))
            .ok_or(DistError::BadLayout("array too large"))?;
        // allocate on every PE even after a local error, so that the collective allocation matches
        let buf = UnsafeArray::<T>::new(team, len, Distribution::Block).block();
        team.barrier();
        if !ok {
            return Err(DistError::BadLayout(
                "partition does not match the team, or width 0",
            ));
        }
        Ok(Self {
            team: team.clone(),
            part,
            me,
            width,
            cap,
            buf,
            ghost: vec![T::default(); width * plan.ghost_len],
            plan,
            opts: HaloOpts {
                get_piece: opts.get_piece.max(1),
            },
            stats: HaloStats::default(),
            pending: Vec::new(),
        })
    }

    /// The partition of the rows.
    pub fn partition(&self) -> &Partition {
        &self.part
    }

    /// This PE's rows.
    pub fn local_rows(&self) -> Range<u64> {
        self.part.range(self.me)
    }

    /// Elements per row.
    pub fn width(&self) -> usize {
        self.width
    }

    /// The plan.
    pub fn plan(&self) -> &HaloPlan {
        &self.plan
    }

    /// The counters.
    pub fn stats(&self) -> &HaloStats {
        &self.stats
    }

    /// The team.
    pub fn team(&self) -> &Arc<LamellarTeam> {
        &self.team
    }

    /// **Collective** (every PE calls it or none): publish `x` (this PE's rows, `width` elements each), barrier, run
    /// `f`, release barrier. Both barriers run on every path; if `x` has the wrong length, `f` is not called and
    /// `Shape` is returned (on this PE).
    pub fn with_published<R>(
        &mut self,
        x: &[T],
        f: impl FnOnce(&mut Published<'_, T>) -> R,
    ) -> Result<R, DistError> {
        let w = self.width;
        self.with_published_width(x, w, f)
    }

    /// **Collective** (every PE calls it or none, with the same `w`): [`Halo::with_published`] for rows of `w`
    /// elements, `1 <= w <= width()`: `x` holds this PE's rows with `w` elements each, and the gets and part views
    /// inside `f` see rows of `w` elements, so the traffic follows `w` rather than the halo's capacity (a block method
    /// whose active width shrinks or grows keeps one halo allocated at its largest width). `w == width()` is
    /// `with_published`. A `w` out of range is `Shape` after both barriers (on this PE).
    pub fn with_published_width<R>(
        &mut self,
        x: &[T],
        w: usize,
        f: impl FnOnce(&mut Published<'_, T>) -> R,
    ) -> Result<R, DistError> {
        let nl = self.part.len_of(self.me) * w;
        let ok = x.len() == nl && w >= 1 && w <= self.width;
        let t0 = Instant::now();
        if ok {
            // SAFETY: only this PE writes its local block; every reader of the previous contents finished its gets
            // before it entered the release barrier of the previous publication, and nobody reads the new contents
            // before the barrier below.
            let loc = unsafe { self.buf.mut_local_data() };
            loc[..nl].copy_from_slice(x);
        }
        self.publish_and_run(ok, w, x, nl, t0, f)
    }

    /// The publish barrier, `f` (if `ok`), the release barrier, after this PE's block was written.
    fn publish_and_run<R>(
        &mut self,
        ok: bool,
        w: usize,
        x: &[T],
        nl: usize,
        t0: Instant,
        f: impl FnOnce(&mut Published<'_, T>) -> R,
    ) -> Result<R, DistError> {
        self.team.barrier();
        self.stats.publishes += 1;
        self.stats.t_publish += t0.elapsed().as_secs_f64();
        let t1 = Instant::now();
        let fetch0 = self.stats.t_fetch;
        let epoch = self.stats.publishes;
        let r = if ok {
            let mut p = Published {
                team: &self.team,
                part: &self.part,
                me: self.me,
                width: w,
                stride: self.width,
                cap: self.cap,
                buf: &self.buf,
                plan: &self.plan,
                ghost: &mut self.ghost,
                opts: &self.opts,
                stats: &mut self.stats,
                pending: &mut self.pending,
                epoch,
                x,
            };
            Some(f(&mut p))
        } else {
            None
        };
        // id fetches that `f` started and did not wait for complete here, before the release barrier (the owners
        // read their blocks only between the two barriers)
        let tw = Instant::now();
        let mut drained = false;
        for p in self.pending.drain(..).flatten() {
            for l in p.loads {
                drop(l.block());
            }
            for t in p.rows {
                drop(t.block());
            }
            drained = true;
        }
        if drained {
            self.stats.t_fetch += tw.elapsed().as_secs_f64();
        }
        self.stats.t_compute += t1.elapsed().as_secs_f64() - (self.stats.t_fetch - fetch0);
        let t2 = Instant::now();
        self.team.barrier();
        self.stats.t_release += t2.elapsed().as_secs_f64();
        r.ok_or(DistError::Shape {
            what: "published vector",
            expected: nl as u64,
            got: x.len() as u64,
        })
    }

    /// **Collective** (every PE calls it or none): the whole vector on PE 0 (`None` elsewhere). For small vectors
    /// (dumps, tests).
    pub fn gather_to_root(&mut self, x: &[T]) -> Result<Option<Vec<T>>, DistError> {
        let n = usize::try_from(self.part.n()).map_err(|_| DistError::OutOfRange)?;
        let root = self.me == 0;
        let w = self.width;
        self.with_published(x, |p| {
            if root {
                let mut v = vec![T::default(); n * w];
                p.get(0..n as u64, &mut v).map(|_| Some(v))
            } else {
                Ok(None)
            }
        })?
    }
}

impl Halo<f64> {
    /// Crate-internal **collective**: publish columns `c0..c0 + cols` of the row-major `rows x b` block `x` of
    /// scalars as `cols * S::WORDS` words per row ([`Halo::with_published_width`]), written into the publish array
    /// straight from `x` (one copy, as `with_published`; no contiguous copy of the columns first). The local rows
    /// are not available through the [`Published`] view (`local()` is empty): the caller reads them from `x`.
    /// `Shape` (after both barriers) unless the block and the width fit.
    pub(crate) fn with_published_scalar_rows<S: crate::scalar::Scalar, R>(
        &mut self,
        x: &[S],
        b: usize,
        c0: usize,
        cols: usize,
        f: impl FnOnce(&mut Published<'_, f64>) -> R,
    ) -> Result<R, DistError> {
        let w = cols * S::WORDS;
        let rows = self.part.len_of(self.me);
        let nl = rows * w;
        let ok = x.len() == rows * b && c0 + cols <= b && w >= 1 && w <= self.width;
        let t0 = Instant::now();
        if ok {
            // SAFETY: as in `with_published_width`: this PE writes only its own block, between the release barrier
            // of the previous publication and the publish barrier below.
            let loc = unsafe { self.buf.mut_local_data() };
            for (xr, o) in x.chunks_exact(b.max(1)).zip(loc[..nl].chunks_exact_mut(w)) {
                for (v, ow) in xr[c0..c0 + cols].iter().zip(o.chunks_exact_mut(S::WORDS)) {
                    v.to_words(ow);
                }
            }
        }
        self.publish_and_run(ok, w.max(1), &[], nl, t0, f)
    }

    /// **Collective** (every PE of `team` calls it or none): a halo of complex rows (`T = f64`, `width = 2`).
    pub fn new_c64(
        team: &Arc<LamellarTeam>,
        part: Partition,
        plan: HaloPlan,
        opts: HaloOpts,
    ) -> Result<Self, DistError> {
        Self::new(team, part, plan, 2, opts)
    }

    /// **Collective** (every PE calls it or none): [`Halo::with_published`] for a complex vector (`width` must be 2;
    /// otherwise `Shape` after both barriers).
    pub fn with_published_c64<R>(
        &mut self,
        x: &[c64],
        f: impl FnOnce(&mut Published<'_, f64>) -> R,
    ) -> Result<R, DistError> {
        let xs: &[f64] = bytemuck::cast_slice(x);
        if self.width != 2 {
            // keep the barriers (all or none), then report the mismatch
            let expected = self.part.len_of(self.me) * self.width;
            let _ = self.with_published(&[], |_| ());
            return Err(DistError::Shape {
                what: "halo width (c64 needs 2)",
                expected: expected as u64,
                got: xs.len() as u64,
            });
        }
        self.with_published(xs, f)
    }

    /// **Collective** (every PE calls it or none): [`Halo::gather_to_root`] for a complex vector.
    pub fn gather_to_root_c64(&mut self, x: &[c64]) -> Result<Option<Vec<c64>>, DistError> {
        let r = self.gather_to_root(bytemuck::cast_slice(x))?;
        Ok(r.map(|v| bytemuck::cast_slice(&v).to_vec()))
    }
}

/// The published vector, inside [`Halo::with_published`].
pub struct Published<'h, T: HaloElem> {
    team: &'h Arc<LamellarTeam>,
    part: &'h Partition,
    me: usize,
    /// elements per row of this publication
    width: usize,
    /// elements per row of the array (the halo's width)
    stride: usize,
    cap: usize,
    buf: &'h UnsafeArray<T>,
    plan: &'h HaloPlan,
    ghost: &'h mut Vec<T>,
    opts: &'h HaloOpts,
    stats: &'h mut HaloStats,
    pending: &'h mut Vec<Option<PendingIds<T>>>,
    /// the publication number, to reject a ticket of another publication
    epoch: u64,
    x: &'h [T],
}

impl<T: HaloElem> Published<'_, T> {
    /// Number of parts of this PE's plan.
    pub fn parts(&self) -> usize {
        self.plan.parts()
    }

    /// This PE's rows (the published vector's local part).
    pub fn local(&self) -> &[T] {
        self.x
    }

    /// The pieces of global rows `start .. start + len`: (array index, rows), split at PE boundaries and at
    /// `get_piece` rows.
    fn pieces(&self, start: u64, len: usize) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let end = start + len as u64;
        let mut r = start;
        while r < end {
            let Some(p) = self.part.owner(r) else { break };
            let pr = self.part.range(p);
            let seg_end = pr.end.min(end);
            let mut a = r;
            while a < seg_end {
                let k = (self.opts.get_piece as u64).min(seg_end - a) as usize;
                let idx = p * self.cap * self.stride + (a - pr.start) as usize * self.width;
                out.push((idx, k));
                a += k as u64;
            }
            r = seg_end;
        }
        out
    }

    /// Get rows at array index `idx` into `dst`, blocking.
    fn get_into(&self, idx: usize, dst: LamellarBuffer<T, Vec<T>>) {
        // SAFETY: the range lies in the array (pieces come from the partition, whose ranges fit in `cap` rows per PE),
        // and the array is not written until every PE has passed the release barrier of this publication, which this
        // PE enters only after this blocking get returned.
        unsafe { self.buf.blocking_get_into_buffer(idx, dst) };
    }

    /// One-sided: fetch part `pi`'s ghost rows (in pieces of at most `get_piece` rows) and return a view of the part.
    pub fn fetch_part(&mut self, pi: usize) -> Result<PartView<'_, T>, DistError> {
        let part = self.plan.parts.get(pi).ok_or(DistError::BadPart)?;
        let t0 = Instant::now();
        let cap = self.ghost.len();
        let mut lb = LamellarBuffer::from_vec(self.team, std::mem::take(self.ghost));
        let mut fetched = 0u64;
        for r in &part.runs {
            for (idx, k) in self.pieces(r.start, r.len) {
                let tail = lb.split_off(k * self.width);
                let head = std::mem::replace(&mut lb, tail);
                self.get_into(idx, head);
                fetched += (k * self.width * std::mem::size_of::<T>()) as u64;
            }
        }
        let back = if lb.try_reset() {
            lb.try_unwrap().ok()
        } else {
            None
        };
        let ok = back.is_some();
        *self.ghost = back.unwrap_or_else(|| vec![T::default(); cap]);
        self.stats.bytes_fetched += fetched;
        self.stats.t_fetch += t0.elapsed().as_secs_f64();
        if !ok {
            return Err(DistError::Runtime(
                "ghost buffer still referenced after the gets",
            ));
        }
        let lr = self.part.range(self.me);
        Ok(PartView {
            rows: part.rows.clone(),
            lo: lr.start,
            hi: lr.end,
            width: self.width,
            x: self.x,
            ghost: &self.ghost[..],
            runs: &part.runs,
            off: &part.off,
        })
    }

    /// One-sided: global rows `range` of the published vector into `out` (`width` elements per row), in pieces of
    /// at most `get_piece` rows; for example a halo of `k` rows past this PE's block.
    pub fn get(&mut self, range: Range<u64>, out: &mut [T]) -> Result<(), DistError> {
        if range.end > self.part.n() || range.start > range.end {
            return Err(DistError::OutOfRange);
        }
        let rows = (range.end - range.start) as usize;
        if out.len() != rows * self.width {
            return Err(DistError::Shape {
                what: "get buffer",
                expected: (rows * self.width) as u64,
                got: out.len() as u64,
            });
        }
        let t0 = Instant::now();
        let mut at = 0usize;
        for (idx, k) in self.pieces(range.start, rows) {
            let n = k * self.width;
            let mut keep = LamellarBuffer::from_vec(self.team, vec![T::default(); n]);
            let head = keep.split_off(0);
            self.get_into(idx, head);
            let v = keep
                .try_reset()
                .then(|| keep.try_unwrap().ok())
                .flatten()
                .ok_or(DistError::Runtime(
                    "transfer buffer still referenced after the get",
                ))?;
            out[at..at + n].copy_from_slice(&v);
            at += n;
        }
        self.stats.bytes_fetched += std::mem::size_of_val(out) as u64;
        self.stats.t_fetch += t0.elapsed().as_secs_f64();
        Ok(())
    }
}

impl<T: HaloElem> Published<'_, T> {
    /// One-sided: the global row ranges `runs` of the published vector, one after the other, straight into
    /// `dst[at..]` (`width` elements per row), in pieces of at most `get_piece` rows: no staging buffer and no copy
    /// (the gets land in `dst`, which is lent to the runtime as one buffer and split per piece, as in
    /// [`Self::fetch_part`]). `dst` keeps its length; on `Err` its contents are unspecified.
    #[cfg(feature = "modp")]
    pub(crate) fn get_runs_into<I>(
        &mut self,
        runs: I,
        dst: &mut Vec<T>,
        at: usize,
    ) -> Result<(), DistError>
    where
        I: IntoIterator<Item = Range<u64>>,
        I::IntoIter: Clone,
    {
        let runs = runs.into_iter();
        let mut need = 0usize;
        for r in runs.clone() {
            if r.end > self.part.n() || r.start > r.end {
                return Err(DistError::OutOfRange);
            }
            need += (r.end - r.start) as usize * self.width;
        }
        if at > dst.len() || dst.len() - at < need {
            return Err(DistError::Shape {
                what: "get buffer",
                expected: (at + need) as u64,
                got: dst.len() as u64,
            });
        }
        if need == 0 {
            return Ok(());
        }
        let t0 = Instant::now();
        let cap = dst.len();
        let mut lb = LamellarBuffer::from_vec(self.team, std::mem::take(dst));
        let mut rest = lb.split_off(at);
        for r in runs {
            for (idx, k) in self.pieces(r.start, (r.end - r.start) as usize) {
                let tail = rest.split_off(k * self.width);
                let head = std::mem::replace(&mut rest, tail);
                self.get_into(idx, head);
            }
        }
        drop(rest);
        let back = if lb.try_reset() {
            lb.try_unwrap().ok()
        } else {
            None
        };
        let ok = back.is_some();
        *dst = back.unwrap_or_else(|| vec![T::default(); cap]);
        self.stats.bytes_fetched += (need * std::mem::size_of::<T>()) as u64;
        self.stats.t_fetch += t0.elapsed().as_secs_f64();
        if !ok {
            return Err(DistError::Runtime(
                "transfer buffer still referenced after the gets",
            ));
        }
        Ok(())
    }
}

/// A started id fetch of the current publication ([`Published::start_fetch_ids`]); [`Published::wait_ids`] turns it
/// into the rows. Not `Clone`: each ticket is waited for at most once. A ticket that is never waited for is completed
/// (and its rows discarded) before the release barrier of its publication.
#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub struct IdsTicket {
    slot: usize,
    epoch: u64,
}

impl<T: HaloElem> Published<'_, T> {
    /// One-sided, **non-blocking**: start fetching the rows `ids` (global indices, strictly increasing, below
    /// `n`) of the published vector, `width` elements per row. Rows of this PE's own block are not fetched (the
    /// view reads them from the local part); the others are requested from their owners with one batched load per
    /// owner and piece of at most [`HaloOpts::get_piece`] rows (Lamellar's `batch_load`, which aggregates the
    /// indices per destination PE), all in flight at once. Returns at once with a ticket; compute on [`Self::local`]
    /// or start more fetches, then call [`Self::wait_ids`]. Unlike [`Self::fetch_part`] the rows need no plan, so
    /// the list may change on every publication.
    ///
    /// The loads are served by the owners' Lamellar threads (active messages), so a PE with
    /// `LAMELLAR_THREADS=1` serves them only while it waits in the runtime (in `wait_ids` or a barrier).
    pub fn start_fetch_ids(&mut self, ids: &[u64]) -> Result<IdsTicket, DistError> {
        let n = self.part.n();
        if ids.windows(2).any(|w| w[0] >= w[1]) || ids.last().is_some_and(|&l| l >= n) {
            return Err(DistError::OutOfRange);
        }
        let t0 = Instant::now();
        let lr = self.part.range(self.me);
        let remote: Vec<u64> = ids.iter().copied().filter(|r| !lr.contains(r)).collect();
        let w = self.width;
        let piece = self.opts.get_piece.max(1);
        let mut loads = Vec::new();
        let mut i = 0;
        while i < remote.len() {
            // one owner per load, at most `piece` rows
            let p = self.part.owner(remote[i]).ok_or(DistError::OutOfRange)?;
            let pr = self.part.range(p);
            let mut j = i;
            while j < remote.len() && remote[j] < pr.end && j - i < piece {
                j += 1;
            }
            let base = p * self.cap * self.stride;
            let mut idx = Vec::with_capacity((j - i) * w);
            for &r in &remote[i..j] {
                let at = base + (r - pr.start) as usize * w;
                idx.extend(at..at + w);
            }
            // SAFETY: the indices lie in the owner's block (rows of its partition range, `width` elements each,
            // inside `cap * stride`); the owner does not write its block before every PE has entered the release
            // barrier of this publication, and every load of this publication completes before this PE enters it
            // (`wait_ids`, or the drain in `with_published`).
            loads.push(unsafe { self.buf.batch_load(idx) });
            i = j;
        }
        self.stats.t_fetch += t0.elapsed().as_secs_f64();
        let slot = self.pending.len();
        self.pending.push(Some(PendingIds {
            loads,
            rows: Vec::new(),
            ids: remote,
        }));
        Ok(IdsTicket {
            slot,
            epoch: self.epoch,
        })
    }

    /// Wait for the fetch of `ticket` and return its rows. `BadPart` for a ticket of another publication or one
    /// already waited for.
    pub fn wait_ids(&mut self, ticket: IdsTicket) -> Result<IdsView<'_, T>, DistError> {
        if ticket.epoch != self.epoch {
            return Err(DistError::BadPart);
        }
        let p = self
            .pending
            .get_mut(ticket.slot)
            .and_then(Option::take)
            .ok_or(DistError::BadPart)?;
        let t0 = Instant::now();
        let mut data = Vec::with_capacity(p.ids.len() * self.width);
        for l in p.loads {
            data.extend(l.block());
        }
        for t in p.rows {
            data.extend(t.block());
        }
        self.stats.t_fetch += t0.elapsed().as_secs_f64();
        self.stats.bytes_fetched += (data.len() * std::mem::size_of::<T>()) as u64;
        if data.len() != p.ids.len() * self.width {
            return Err(DistError::Runtime("batched load returned the wrong length"));
        }
        let lr = self.part.range(self.me);
        Ok(IdsView {
            lo: lr.start,
            hi: lr.end,
            width: self.width,
            x: self.x,
            ids: p.ids,
            data,
        })
    }

    /// One-sided, blocking: [`Self::start_fetch_ids`] then [`Self::wait_ids`].
    pub fn fetch_ids(&mut self, ids: &[u64]) -> Result<IdsView<'_, T>, DistError> {
        let t = self.start_fetch_ids(ids)?;
        self.wait_ids(t)
    }
}

impl<T: RowFetchElem> Published<'_, T> {
    /// **Non-blocking**, row-granular [`Self::start_fetch_ids`]: the same rows, ticket, view and rules, but each owner
    /// receives one active message per piece of at most [`HaloOpts::get_piece`] rows, carrying one `u32` local row
    /// offset per row, and returns the rows back to back (`width` elements each). Traffic per row is 4 bytes of
    /// request and the row itself, against one index per element for `start_fetch_ids`, so it is the better choice
    /// for short rows (an embedding of 2 coordinates, say) and random id lists. Wait with [`Self::wait_ids`].
    ///
    /// The messages are executed by the owners' Lamellar threads, so (as for `start_fetch_ids`) a PE with
    /// `LAMELLAR_THREADS=1` serves them only while it waits in the runtime. `BadLayout` if a PE owns more than
    /// `u32::MAX` rows.
    pub fn start_fetch_rows(&mut self, ids: &[u64]) -> Result<IdsTicket, DistError> {
        let n = self.part.n();
        if ids.windows(2).any(|w| w[0] >= w[1]) || ids.last().is_some_and(|&l| l >= n) {
            return Err(DistError::OutOfRange);
        }
        if self.cap > u32::MAX as usize {
            return Err(DistError::BadLayout("more than u32::MAX rows on a PE"));
        }
        let t0 = Instant::now();
        let lr = self.part.range(self.me);
        let remote: Vec<u64> = ids.iter().copied().filter(|r| !lr.contains(r)).collect();
        let piece = self.opts.get_piece.max(1);
        let mut rows = Vec::new();
        let mut i = 0;
        while i < remote.len() {
            // one owner per message, at most `piece` rows
            let p = self.part.owner(remote[i]).ok_or(DistError::OutOfRange)?;
            let pr = self.part.range(p);
            let mut j = i;
            while j < remote.len() && remote[j] < pr.end && j - i < piece {
                j += 1;
            }
            // local row offsets at the owner (below `cap`, checked above)
            let offsets: Vec<u32> = remote[i..j]
                .iter()
                .map(|&r| (r - pr.start) as u32)
                .collect();
            // The owner reads rows of its block only; it does not write its block before every PE has entered the
            // release barrier of this publication, and every message of this publication completes before this PE
            // enters it (`wait_ids`, or the drain in `with_published`).
            rows.push(T::start_rows(self.team, p, self.buf, self.width, offsets));
            i = j;
        }
        self.stats.t_fetch += t0.elapsed().as_secs_f64();
        let slot = self.pending.len();
        self.pending.push(Some(PendingIds {
            loads: Vec::new(),
            rows,
            ids: remote,
        }));
        Ok(IdsTicket {
            slot,
            epoch: self.epoch,
        })
    }

    /// One-sided, blocking: [`Self::start_fetch_rows`] then [`Self::wait_ids`].
    pub fn fetch_rows(&mut self, ids: &[u64]) -> Result<IdsView<'_, T>, DistError> {
        let t = self.start_fetch_rows(ids)?;
        self.wait_ids(t)
    }
}

mod row_fetch_sealed {
    pub trait Sealed {}
}

/// Element types of the row-granular id fetch [`Published::start_fetch_rows`]: `f32`, `f64`, `u32` and `u64`.
/// Sealed: each type needs its own (non-generic) active message, which this module defines.
pub trait RowFetchElem: HaloElem + row_fetch_sealed::Sealed {
    /// Send one row request to `pe` (rows at local offsets `offsets`, `width` elements each, of `pe`'s block of
    /// `buf`) and return the running task.
    #[doc(hidden)]
    fn start_rows(
        team: &Arc<LamellarTeam>,
        pe: usize,
        buf: &UnsafeArray<Self>,
        width: usize,
        offsets: Vec<u32>,
    ) -> LamellarTask<Vec<Self>>;
}

/// The request of [`Published::start_fetch_rows`] for one element type: the owner copies the rows at `offsets`
/// (local row offsets, `width` elements each) of its block of `buf` into the reply. An offset outside the block
/// ends the reply early, which the requester reports as a wrong length.
macro_rules! row_fetch_elem {
    ($t:ident, $am:ident) => {
        #[lamellar::AmData(Clone, Debug)]
        struct $am {
            buf: UnsafeArray<$t>,
            width: u32,
            offsets: Vec<u32>,
        }

        #[lamellar::am]
        impl LamellarAM for $am {
            async fn exec(self) -> Vec<$t> {
                let w = self.width as usize;
                // SAFETY: only reads of this PE's block, which its owner does not write while a publication's
                // fetches are outstanding (see `Published::start_fetch_rows`).
                let loc = unsafe { self.buf.local_data() };
                let mut out = Vec::with_capacity(self.offsets.len() * w);
                for &o in &self.offsets {
                    let s = o as usize * w;
                    match loc.get(s..s + w) {
                        Some(r) => out.extend_from_slice(r),
                        None => break,
                    }
                }
                out
            }
        }

        impl row_fetch_sealed::Sealed for $t {}

        impl RowFetchElem for $t {
            fn start_rows(
                team: &Arc<LamellarTeam>,
                pe: usize,
                buf: &UnsafeArray<Self>,
                width: usize,
                offsets: Vec<u32>,
            ) -> LamellarTask<Vec<Self>> {
                let am = $am {
                    buf: buf.clone(),
                    width: width as u32,
                    offsets,
                };
                team.exec_am_pe(pe, am).spawn()
            }
        }
    };
}

row_fetch_elem!(f32, RowsAmF32);
row_fetch_elem!(f64, RowsAmF64);
row_fetch_elem!(u32, RowsAmU32);
row_fetch_elem!(u64, RowsAmU64);

/// The rows of an id fetch ([`Published::wait_ids`]): the fetched remote rows and this PE's local rows.
pub struct IdsView<'p, T> {
    lo: u64,
    hi: u64,
    width: usize,
    x: &'p [T],
    ids: Vec<u64>,
    data: Vec<T>,
}

impl<T: Copy> IdsView<'_, T> {
    /// The fetched (remote) ids, increasing; row `i` of [`Self::remote_rows`] is `ids()[i]`.
    pub fn ids(&self) -> &[u64] {
        &self.ids
    }

    /// The fetched rows back to back (`width` elements each), in the order of [`Self::ids`].
    pub fn remote_rows(&self) -> &[T] {
        &self.data
    }

    /// Fetched row number `i` (the `i`-th entry of [`Self::ids`]), without a search.
    #[inline]
    pub fn remote_row(&self, i: usize) -> Option<&[T]> {
        let w = self.width;
        self.data.get(i * w..(i + 1) * w)
    }

    /// Row `r` of the global vector if it is local or was fetched (binary search over the fetched ids).
    #[inline]
    pub fn row(&self, r: u64) -> Option<&[T]> {
        let w = self.width;
        if r >= self.lo && r < self.hi {
            let i = (r - self.lo) as usize * w;
            return self.x.get(i..i + w);
        }
        let i = self.ids.binary_search(&r).ok()?;
        self.remote_row(i)
    }

    /// Give back the fetched rows (to reuse the allocation).
    pub fn into_remote(self) -> (Vec<u64>, Vec<T>) {
        (self.ids, self.data)
    }
}

impl Published<'_, f64> {
    /// [`Published::get`] for a complex vector (`width` 2).
    pub fn get_c64(&mut self, range: Range<u64>, out: &mut [c64]) -> Result<(), DistError> {
        self.get(range, bytemuck::cast_slice_mut(out))
    }

    /// This PE's rows as complex numbers (`width` 2; empty otherwise).
    pub fn local_c64(&self) -> &[c64] {
        if self.width == 2 {
            bytemuck::cast_slice(self.x)
        } else {
            &[]
        }
    }
}

/// A part's rows and the rows they may read, inside [`Published::fetch_part`].
pub struct PartView<'p, T> {
    rows: Range<u64>,
    lo: u64,
    hi: u64,
    width: usize,
    x: &'p [T],
    ghost: &'p [T],
    runs: &'p [Run],
    off: &'p [usize],
}

impl<T: Copy> PartView<'_, T> {
    /// Crate-internal: the ghost buffer of this part (the runs back to back, `width` elements per row, in run order).
    pub(crate) fn ghost_slice(&self) -> &[T] {
        self.ghost
    }

    /// The global rows of this part.
    pub fn rows(&self) -> Range<u64> {
        self.rows.clone()
    }

    /// Row `r` of the global vector (`width` elements) if it is local or in this part's ghost runs.
    #[inline]
    pub fn row(&self, r: u64) -> Option<&[T]> {
        let w = self.width;
        if r >= self.lo && r < self.hi {
            let i = (r - self.lo) as usize * w;
            return self.x.get(i..i + w);
        }
        let i = self
            .runs
            .partition_point(|run| run.start <= r)
            .checked_sub(1)?;
        let run = self.runs.get(i)?;
        let k = (r - run.start) as usize;
        if k >= run.len {
            return None;
        }
        let g = (self.off[i] + k) * w;
        self.ghost.get(g..g + w)
    }
}

impl PartView<'_, f64> {
    /// Row `r` as a complex number (`width` 2); NaN if `r` is neither local nor in this part's ghost runs (a geometry
    /// bug, which the propagator then reports as a non-finite value).
    #[inline]
    pub fn at(&self, r: u64) -> c64 {
        match self.row(r) {
            Some(&[re, im]) => c64::new(re, im),
            _ => c64::new(f64::NAN, f64::NAN),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_normalizes() {
        let l = Partition::equal(100, 4).unwrap(); // PE 1: [25, 50)
        let p = HaloPlan::build(&l, 1, 0, 2, |_| {
            vec![
                Run { start: 60, len: 5 },
                Run { start: 20, len: 10 }, // crosses into the block: 20..25 kept
                Run { start: 66, len: 3 },  // gap of 1 to 60..65: merged
                Run { start: 95, len: 10 }, // clipped to 95..100
                Run { start: 30, len: 4 },  // local: dropped
            ]
        })
        .unwrap();
        assert_eq!(p.parts(), 1);
        let (_, runs) = p.part(0).unwrap();
        assert_eq!(
            runs,
            &[
                Run { start: 20, len: 5 },
                Run { start: 60, len: 9 },
                Run { start: 95, len: 5 }
            ]
        );
        assert_eq!(p.ghost_len(), 19);
        // parts of 10 rows
        let p = HaloPlan::build(&l, 1, 10, 0, |r| {
            vec![Run {
                start: r.start + 25,
                len: 1,
            }]
        })
        .unwrap();
        assert_eq!(p.parts(), 3);
        // empty block, row geometry (no runs for no rows): no parts
        let e = Partition::equal(2, 4).unwrap();
        let p = HaloPlan::build(&e, 3, 0, 0, |r| {
            if r.is_empty() {
                Vec::new()
            } else {
                vec![Run { start: 0, len: 1 }]
            }
        })
        .unwrap();
        assert_eq!((p.parts(), p.ghost_len()), (0, 0));
        // empty block, a fixed list of rows: one part with no rows that fetches them
        let p = HaloPlan::build(&e, 3, 0, 0, |_| vec![Run { start: 0, len: 1 }]).unwrap();
        assert_eq!((p.parts(), p.ghost_len()), (1, 1));
        assert!(p.part(0).unwrap().0.is_empty());
    }

    #[test]
    fn no_merge_across_local_block() {
        let l = Partition::equal(100, 4).unwrap(); // PE 1: [25, 50)
        let p = HaloPlan::build(&l, 1, 0, 1000, |_| {
            vec![Run { start: 24, len: 1 }, Run { start: 50, len: 1 }]
        })
        .unwrap();
        assert_eq!(p.part(0).unwrap().1.len(), 2);
    }
}
