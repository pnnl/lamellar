//! How a global index range is split over the PEs: [`Partition`] (arbitrary contiguous ranges) and its common case
//! [`BlockLayout`] (equal blocks); and [`DistOperator`], the layout of an operator, the supertrait of both families'
//! operator traits, with its collective check [`check_layout`].
//!
//! Both are plain data, replicated on every PE, and need no Lamellar; the `dist` module (feature `lamellar`) and the
//! checkpoint module use them. A `Partition` can describe any row distribution, so later modules (load-balanced rows,
//! a repartition step) can build on it without changing it.

#![forbid(unsafe_code)]

use crate::comm::{Comm, CommError, ReduceOp};
use crate::error::SolverError;
use std::convert::Infallible;
use std::ops::Range;

/// Errors of layout construction.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LayoutError {
    /// Inconsistent parameters (no PEs, a PE index out of range, decreasing offsets, ...).
    Invalid(&'static str),
    /// The communicator failed.
    Comm(CommError),
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LayoutError::Invalid(s) => write!(f, "invalid layout: {s}"),
            LayoutError::Comm(e) => write!(f, "communicator: {e}"),
        }
    }
}

impl std::error::Error for LayoutError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LayoutError::Comm(e) => Some(e),
            LayoutError::Invalid(_) => None,
        }
    }
}

impl From<CommError> for LayoutError {
    fn from(e: CommError) -> Self {
        LayoutError::Comm(e)
    }
}

/// A partition of `0..n` into `P` contiguous ranges with arbitrary boundaries: PE `p` owns
/// `offsets[p]..offsets[p + 1]`. Ranges may be empty.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[must_use]
pub struct Partition {
    offsets: Vec<u64>,
}

impl Partition {
    /// The equal-block split of [`BlockLayout`]: `l = max(1, ceil(n / np))` per PE, the last blocks short or empty.
    pub fn equal(n: u64, np: usize) -> Result<Self, LayoutError> {
        if np == 0 {
            return Err(LayoutError::Invalid("np must be >= 1"));
        }
        let l = n.div_ceil(np as u64).max(1);
        let offsets = (0..=np as u64)
            .map(|p| p.saturating_mul(l).min(n))
            .collect();
        Ok(Self { offsets })
    }

    /// From `P + 1` non-decreasing offsets starting at 0.
    pub fn from_offsets(offsets: Vec<u64>) -> Result<Self, LayoutError> {
        if offsets.len() < 2 || offsets[0] != 0 || offsets.windows(2).any(|w| w[0] > w[1]) {
            return Err(LayoutError::Invalid(
                "offsets must have P + 1 >= 2 non-decreasing entries starting at 0",
            ));
        }
        Ok(Self { offsets })
    }

    /// **Collective** (every PE calls it or none): the partition in which PE `p` owns the next `local_rows` rows
    /// after PE `p - 1`'s, from each PE's own count. One `allreduce_u64` of `P` words (the communicator must support
    /// it). The argument check is agreed in the same reduction, so every PE returns the same result.
    pub fn from_local_rows<C: Comm + ?Sized>(
        comm: &mut C,
        local_rows: u64,
    ) -> Result<Self, LayoutError> {
        let (me, np) = (comm.rank(), comm.size());
        if np == 0 || me >= np {
            return Err(LayoutError::Invalid("communicator rank out of range"));
        }
        let mut counts = vec![0u64; np];
        counts[me] = local_rows;
        // one contribution per word: the sums are exact
        comm.allreduce_u64(&mut counts, ReduceOp::Sum)?;
        let mut offsets = Vec::with_capacity(np + 1);
        let mut acc = 0u64;
        offsets.push(0);
        for c in &counts {
            acc = acc
                .checked_add(*c)
                .ok_or(LayoutError::Invalid("total row count overflows u64"))?;
            offsets.push(acc);
        }
        Ok(Self { offsets })
    }

    /// Number of PEs.
    pub fn np(&self) -> usize {
        self.offsets.len() - 1
    }

    /// Global length.
    pub fn n(&self) -> u64 {
        self.offsets[self.offsets.len() - 1]
    }

    /// The offsets (`P + 1` entries).
    pub fn offsets(&self) -> &[u64] {
        &self.offsets
    }

    /// PE `p`'s range (empty if `p >= np`).
    pub fn range(&self, p: usize) -> Range<u64> {
        match (self.offsets.get(p), self.offsets.get(p + 1)) {
            (Some(&a), Some(&b)) => a..b,
            _ => self.n()..self.n(),
        }
    }

    /// PE `p`'s length.
    pub fn len_of(&self, p: usize) -> usize {
        let r = self.range(p);
        (r.end - r.start) as usize
    }

    /// The longest range (the padded block size of an array that holds every PE's range).
    pub fn max_len(&self) -> usize {
        (0..self.np()).map(|p| self.len_of(p)).max().unwrap_or(0)
    }

    /// The PE that owns global index `i` (`None` if `i >= n`). For empty ranges, the owner is the PE whose range
    /// contains `i`, so it is unique.
    pub fn owner(&self, i: u64) -> Option<usize> {
        if i >= self.n() {
            return None;
        }
        // the last p with offsets[p] <= i
        Some(self.offsets.partition_point(|&o| o <= i) - 1)
    }
}

/// Block distribution of `n` elements over `np` PEs, seen from PE `me`: `l = max(1, ceil(n / np))` per PE; PE `p`
/// owns `[min(p l, n), min((p + 1) l, n))`. The last PEs' blocks may be short or empty. A special case of
/// [`Partition`] ([`BlockLayout::partition`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct BlockLayout {
    /// global length
    pub n: u64,
    /// number of PEs
    pub np: usize,
    /// this PE
    pub me: usize,
    /// elements per PE (padded block size)
    pub l: usize,
    /// first global index of this PE's block
    pub lo: u64,
    /// one past the last global index of this PE's block
    pub hi: u64,
}

impl BlockLayout {
    /// The layout of `n` elements over `np` PEs, seen from PE `me`.
    pub fn new(n: u64, np: usize, me: usize) -> Result<Self, LayoutError> {
        if np == 0 || me >= np {
            return Err(LayoutError::Invalid("need np >= 1 and me < np"));
        }
        let l = usize::try_from(n.div_ceil(np as u64))
            .map_err(|_| LayoutError::Invalid("block too large"))?
            .max(1);
        let lo = (me as u64).saturating_mul(l as u64).min(n);
        let hi = (me as u64 + 1).saturating_mul(l as u64).min(n);
        Ok(Self {
            n,
            np,
            me,
            l,
            lo,
            hi,
        })
    }

    /// Length of this PE's block.
    pub fn local_len(&self) -> usize {
        (self.hi - self.lo) as usize
    }

    /// The global range of PE `p`'s block.
    pub fn range_of_pe(&self, p: usize) -> Range<u64> {
        let lo = (p as u64).saturating_mul(self.l as u64).min(self.n);
        let hi = (p as u64 + 1).saturating_mul(self.l as u64).min(self.n);
        lo..hi
    }

    /// The PE that owns global index `i` (`None` if `i >= n`).
    pub fn owner(&self, i: u64) -> Option<usize> {
        (i < self.n).then(|| (i / self.l as u64) as usize)
    }

    /// The same split as a [`Partition`].
    pub fn partition(&self) -> Partition {
        Partition {
            offsets: (0..=self.np).map(|p| self.range_of_pe(p).start).collect(),
        }
    }
}

/// An operator (or vector) distributed by contiguous rows, one block per PE, in PE order: the supertrait of
/// [`HermitianOperator`](crate::krylov::HermitianOperator) and `modp::wiedemann::ModpOperator`.
///
/// Over the PEs of the team, the ranges are contiguous, in rank order, and cover `0..global_len()` (a
/// [`Partition`]); every collective entry point checks this once ([`check_layout`], folded into its argument
/// agreement). A serial operator owns `0..global_len()`.
pub trait DistOperator {
    /// The global dimension `N` (the same on every PE).
    fn global_len(&self) -> u64;
    /// This PE's rows, as global indices. Constant for the operator's lifetime.
    fn local_range(&self) -> Range<u64>;
    /// `local_range().len()` (0 for an inverted range, which [`check_layout`] reports). Provided; an override must
    /// agree.
    fn local_len(&self) -> usize {
        let r = self.local_range();
        r.end.saturating_sub(r.start) as usize
    }
    /// Checkpoint identity entries (`key = value`, keys prefixed, for example `grid_*`) that say what this PE's block
    /// means beyond its offsets: a grid's dimensions and decomposition, whose box-blocked numbering changes with the
    /// decomposition while the offsets may not. [`Checkpointer::for_operator`](crate::checkpoint::Checkpointer::for_operator)
    /// records them, so a resume under another decomposition is refused. Provided: none (a contiguous block of a
    /// globally numbered vector). Wrappers forward them.
    fn identity_entries(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

impl<O: DistOperator + ?Sized> DistOperator for &mut O {
    fn global_len(&self) -> u64 {
        (**self).global_len()
    }
    fn local_range(&self) -> Range<u64> {
        (**self).local_range()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        (**self).identity_entries()
    }
    fn local_len(&self) -> usize {
        (**self).local_len()
    }
}

/// **Collective.** Check that the PEs' ranges form a partition of `0..global_len()` in rank order, with the same
/// `global_len()` on every PE, and return it: one `allreduce_sum` of `3 P + 1` words (no `allreduce_u64`, so any
/// [`Comm`] works). `Shape { what: "layout", .. }` on a PE whose range or length does not fit (`expected` the first
/// row or length that would fit, `got` its own), `Remote` on the others. Values must be below `2^53` (exact in
/// `f64`). The collective entry points run the same check inside their first argument agreement.
pub fn check_layout<O: DistOperator + ?Sized, C: Comm + ?Sized, K>(
    op: &O,
    comm: &mut C,
) -> Result<Partition, SolverError<Infallible, K>> {
    agree_entry(comm, Ok(()), op)
}

/// The first agreement of a collective entry point (the crate documentation's collective rules), with the layout
/// check folded in: one all-reduce of `[flag, lo_0, hi_0, n_0, .., lo_{P-1}, hi_{P-1}, n_{P-1}]` (each PE writes its
/// own slots; every slot has one nonzero contribution, so the sums are exact). Every PE sees every range and decides identically.
pub(crate) fn agree_entry<E, K, C: Comm + ?Sized, O: DistOperator + ?Sized>(
    comm: &mut C,
    local: Result<(), SolverError<E, K>>,
    op: &O,
) -> Result<Partition, SolverError<E, K>> {
    const EXACT: u64 = 1 << 53;
    let (me, np) = (comm.rank(), comm.size());
    let r = op.local_range();
    let n = op.global_len();
    let mut local = local;
    if local.is_ok() {
        if me >= np {
            local = Err(SolverError::InvalidInput("communicator rank out of range"));
        } else if let Some(&v) = [r.start, r.end, n].iter().find(|&&v| v >= EXACT) {
            local = Err(SolverError::Shape {
                what: "layout",
                expected: EXACT - 1,
                got: v,
            });
        }
    }
    let mut buf = vec![0.0f64; 1 + 3 * np];
    buf[0] = if local.is_err() { 1.0 } else { 0.0 };
    if local.is_ok() {
        buf[1 + 3 * me] = r.start as f64;
        buf[2 + 3 * me] = r.end as f64;
        buf[3 + 3 * me] = n as f64;
    }
    comm.allreduce_sum(&mut buf)?;
    if buf[0] > 0.5 {
        local.map_err(SolverError::normalize)?;
        return Err(SolverError::Remote);
    }
    let lo = |p: usize| buf[1 + 3 * p] as u64;
    let hi = |p: usize| buf[2 + 3 * p] as u64;
    let nn = |p: usize| buf[3 + 3 * p] as u64;
    // the global length most PEs report (ties: the smallest), so that a single odd PE is the one blamed
    let mut ns: Vec<u64> = (0..np).map(nn).collect();
    ns.sort_unstable();
    let (mut best, mut run, mut nref) = (0usize, 0usize, ns.first().copied().unwrap_or(0));
    for (k, v) in ns.iter().enumerate() {
        run = if k > 0 && ns[k - 1] == *v { run + 1 } else { 1 };
        if run > best {
            best = run;
            nref = *v;
        }
    }
    // (expected, got) of PE p's first misfit
    let fault = |p: usize| -> Option<(u64, u64)> {
        let want_lo = if p == 0 { 0 } else { hi(p - 1) };
        if nn(p) != nref {
            Some((nref, nn(p)))
        } else if lo(p) != want_lo {
            Some((want_lo, lo(p)))
        } else if hi(p) < lo(p) {
            Some((lo(p), hi(p)))
        } else if p + 1 == np && hi(p) != nref {
            Some((nref, hi(p)))
        } else {
            None
        }
    };
    if (0..np).any(|p| fault(p).is_some()) {
        return Err(match fault(me) {
            Some((expected, got)) => SolverError::Shape {
                what: "layout",
                expected,
                got,
            },
            None => SolverError::Remote,
        });
    }
    let mut offsets: Vec<u64> = (0..np).map(lo).collect();
    offsets.push(nref);
    Partition::from_offsets(offsets).map_err(SolverError::from)
}

/// The default `apply_block` of both operator traits: for `j in 0..b`, gather column `j` of the row-major
/// `n x b` block `x`, apply, scatter into column `j` of `y`.
///
/// All or none: every column is applied even after an error, so every PE makes `b` sets of `apply`'s collective
/// calls; the first error is returned after the loop. Wrong lengths are padded with `zero` (reads past `x`) and
/// truncated (writes past `y`), so that the collective calls still match; the library checks the lengths before it
/// calls, and debug builds assert them.
pub(crate) fn column_loop<T: Copy, E>(
    n: usize,
    b: usize,
    zero: T,
    x: &[T],
    y: &mut [T],
    mut apply: impl FnMut(&[T], &mut [T]) -> Result<(), E>,
) -> Result<(), E> {
    debug_assert!(
        x.len() == n * b && y.len() == n * b,
        "apply_block: blocks of {} and {} elements, expected local_len * b = {}",
        x.len(),
        y.len(),
        n * b
    );
    let (mut xc, mut yc) = (vec![zero; n], vec![zero; n]);
    let mut first = None;
    for j in 0..b {
        for (i, v) in xc.iter_mut().enumerate() {
            *v = x.get(i * b + j).copied().unwrap_or(zero);
        }
        match apply(&xc, &mut yc) {
            Ok(()) => {
                for (i, v) in yc.iter().enumerate() {
                    if let Some(o) = y.get_mut(i * b + j) {
                        *o = *v;
                    }
                }
            }
            Err(e) => {
                first.get_or_insert(e);
            }
        }
    }
    first.map_or(Ok(()), Err)
}

/// `y = B x` through a block product of width `w`: `x` becomes column 0 of an otherwise zero `n x w` block
/// (`n = x.len()`), `apply_block(w, X, Y)` runs once, and column 0 of `Y` is copied into `y`. For an operator whose
/// natural kernel has a fixed block width; exact for a linear operator, and it costs one product of width `w`
/// (`w` times a single product). The families' `apply_via_block` functions call it with the operator's
/// `apply_block`, which must then be overridden (the default `apply_block` calls `apply`).
pub(crate) fn embed_column<T: Copy, E>(
    w: usize,
    zero: T,
    x: &[T],
    y: &mut [T],
    apply_block: impl FnOnce(usize, &[T], &mut [T]) -> Result<(), E>,
) -> Result<(), E> {
    let (n, w) = (x.len(), w.max(1));
    let mut xb = vec![zero; n * w];
    for (i, v) in x.iter().enumerate() {
        xb[i * w] = *v;
    }
    let mut yb = vec![zero; n * w];
    apply_block(w, &xb, &mut yb)?;
    for (i, o) in y.iter_mut().enumerate().take(n) {
        *o = yb[i * w];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comm::SerialComm;

    #[test]
    fn block_layout() {
        let l = BlockLayout::new(10, 4, 3).unwrap();
        assert_eq!((l.l, l.lo, l.hi, l.local_len()), (3, 9, 10, 1));
        let l = BlockLayout::new(2, 4, 3).unwrap();
        assert_eq!((l.l, l.lo, l.hi, l.local_len()), (1, 2, 2, 0));
        assert_eq!(l.owner(1), Some(1));
        assert_eq!(l.owner(2), None);
        assert!(BlockLayout::new(5, 0, 0).is_err());
        assert!(BlockLayout::new(5, 2, 2).is_err());
        let l = BlockLayout::new(0, 3, 1).unwrap();
        assert_eq!((l.l, l.local_len()), (1, 0));
    }

    #[test]
    fn partition_matches_block_layout() {
        for (n, np) in [(10u64, 4usize), (2, 4), (0, 3), (100, 7), (7, 7), (8, 3)] {
            let p = Partition::equal(n, np).unwrap();
            for me in 0..np {
                let b = BlockLayout::new(n, np, me).unwrap();
                assert_eq!(p.range(me), b.lo..b.hi);
                assert_eq!(b.partition(), p);
            }
            for i in 0..n {
                let o = p.owner(i).unwrap();
                assert!(p.range(o).contains(&i));
                assert_eq!(Some(o), BlockLayout::new(n, np, 0).unwrap().owner(i));
            }
        }
    }

    #[test]
    fn uneven_partition() {
        let p = Partition::from_offsets(vec![0, 0, 5, 5, 9]).unwrap();
        assert_eq!((p.np(), p.n(), p.max_len()), (4, 9, 5));
        assert_eq!(p.owner(0), Some(1));
        assert_eq!(p.owner(5), Some(3));
        assert_eq!(p.owner(9), None);
        assert!(Partition::from_offsets(vec![0, 3, 2]).is_err());
        assert!(Partition::from_offsets(vec![1, 3]).is_err());
        let s = Partition::from_local_rows(&mut SerialComm, 7).unwrap();
        assert_eq!(s.offsets(), &[0, 7]);
    }
}
