//! A row-distributed sparse matrix ([`DistCsr`]) with local column renumbering and ghost runs, its repartition
//! (a variable-size all-to-all by one-sided gets, M8), an nnz-balanced row layout and the redistribution of dense
//! blocks between layouts. Every exchange is a [`Halo`] publication (publish, barrier, gets, release); no AMs.
//!
//! Layouts are [`Partition`]s (arbitrary offsets, one range per PE).

use super::{CsrMatrix, SparseValue};
use crate::comm::{Comm, ReduceOp, TeamComm, any_failed};
use crate::dist::{DistError, Halo, HaloElem, HaloOpts, HaloPlan, Run};
use crate::layout::Partition;
use std::ops::Range;

/// Ghost columns separated by at most this many columns are fetched as one run.
pub const GHOST_GAP: u64 = 8;

/// A sparse matrix distributed by rows: PE `p` holds the rows `rows.range(p)` with every column. Local column
/// indices: `0 .. n_own` are the owned columns `cols.range(me)`, then the ghost runs in order (gap columns included).
#[derive(Clone, Debug)]
pub struct DistCsr<V> {
    rows: Partition,
    cols: Partition,
    me: usize,
    local: CsrMatrix<V>,
    ghost: Vec<Run>,
    ghost_off: Vec<usize>,
}

fn empty_halo<T: HaloElem>(
    comm: &TeamComm,
    part: &Partition,
    width: usize,
) -> Result<Halo<T>, DistError> {
    let plan = HaloPlan::build(part, comm.rank(), 0, 0, |_| Vec::new())?;
    Halo::new(comm.team(), part.clone(), plan, width, HaloOpts::default())
}

/// Agree a local result: `Ok` everywhere, or this PE's error / `Runtime("another PE failed")` elsewhere.
pub(crate) fn agree<T>(comm: &mut TeamComm, r: Result<T, DistError>) -> Result<T, DistError> {
    let any = any_failed(comm, r.is_err()).map_err(|_| DistError::Runtime("agreement failed"))?;
    let v = r?;
    if any {
        Err(DistError::Runtime("another PE failed"))
    } else {
        Ok(v)
    }
}

impl<V: SparseValue + HaloElem> DistCsr<V> {
    /// **Collective.** From this PE's rows `rows.range(me)` with **global** column indices (`local.ncols` =
    /// `cols.n()`). The layouts must be the same on every PE (checked). All PEs or none.
    pub fn from_local_rows(
        comm: &mut TeamComm,
        rows: Partition,
        cols: Partition,
        local: CsrMatrix<V>,
    ) -> Result<Self, DistError> {
        let me = comm.rank();
        let np = comm.size();
        let check = (|| {
            if rows.np() != np || cols.np() != np {
                return Err(DistError::BadLayout("layout does not match the team"));
            }
            if local.nrows != rows.len_of(me) || local.ncols as u64 != cols.n() {
                return Err(DistError::BadLayout("local rows do not match the layouts"));
            }
            local
                .validate()
                .map_err(|_| DistError::BadLayout("invalid local CSR"))?;
            Ok(())
        })();
        let check = agree(comm, check);
        // the layouts must agree
        let mut h = vec![rows.n(), cols.n(), fnv(rows.offsets()), fnv(cols.offsets())];
        let mine = h.clone();
        check?;
        comm.allreduce_u64(&mut h, ReduceOp::Max)
            .map_err(|_| DistError::Runtime("all-reduce failed"))?;
        agree(
            comm,
            if h == mine {
                Ok(())
            } else {
                Err(DistError::BadLayout("PEs passed different layouts"))
            },
        )?;
        Ok(Self::build(rows, cols, me, local))
    }

    /// Local: renumber the columns of `local` (global indices).
    fn build(rows: Partition, cols: Partition, me: usize, local: CsrMatrix<V>) -> Self {
        let own = cols.range(me);
        let mut g: Vec<u64> = local
            .indices
            .iter()
            .map(|&c| c as u64)
            .filter(|c| !own.contains(c))
            .collect();
        g.sort_unstable();
        g.dedup();
        // runs, merged across gaps of at most GHOST_GAP but never across the owned block
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for c in g {
            match runs.last_mut() {
                Some(l) if c <= l.1 + GHOST_GAP && !(l.1 <= own.start && c >= own.end) => {
                    l.1 = c + 1
                }
                _ => runs.push((c, c + 1)),
            }
        }
        let ghost: Vec<Run> = runs
            .iter()
            .map(|&(a, b)| Run {
                start: a,
                len: (b - a) as usize,
            })
            .collect();
        let mut ghost_off = Vec::with_capacity(ghost.len() + 1);
        let mut t = 0usize;
        for r in &ghost {
            ghost_off.push(t);
            t += r.len;
        }
        ghost_off.push(t);
        let n_own = (own.end - own.start) as usize;
        let starts: Vec<u64> = ghost.iter().map(|r| r.start).collect();
        let map = |c: u64| -> u32 {
            if own.contains(&c) {
                (c - own.start) as u32
            } else {
                let k = starts.partition_point(|&s| s <= c) - 1;
                (n_own + ghost_off[k] + (c - starts[k]) as usize) as u32
            }
        };
        let indices: Vec<u32> = local.indices.iter().map(|&c| map(c as u64)).collect();
        // renumbering is monotone within the owned block and within the ghosts but not across: re-sort each row
        let mut m = CsrMatrix {
            nrows: local.nrows,
            ncols: n_own + t,
            indptr: local.indptr,
            indices,
            vals: local.vals,
        };
        for i in 0..m.nrows {
            let r = m.row_range(i);
            let mut e: Vec<(u32, V)> = m.indices[r.clone()]
                .iter()
                .copied()
                .zip(m.vals[r.clone()].iter().copied())
                .collect();
            e.sort_unstable_by_key(|x| x.0);
            for (k, (c, v)) in e.into_iter().enumerate() {
                m.indices[r.start + k] = c;
                m.vals[r.start + k] = v;
            }
        }
        Self {
            rows,
            cols,
            me,
            local: m,
            ghost,
            ghost_off,
        }
    }

    /// **Collective.** From the global matrix held on every PE (tests, small inputs).
    pub fn from_global(
        comm: &mut TeamComm,
        rows: Partition,
        cols: Partition,
        a: &CsrMatrix<V>,
    ) -> Result<Self, DistError> {
        let me = comm.rank();
        let r = rows.range(me);
        let ok =
            rows.np() == comm.size() && rows.n() == a.nrows as u64 && cols.n() == a.ncols as u64;
        let local = if ok {
            a.row_block(r.start as usize..r.end as usize)
        } else {
            CsrMatrix::zeros(0, a.ncols)
        };
        agree(
            comm,
            if ok {
                Ok(())
            } else {
                Err(DistError::BadLayout("layouts do not match the matrix"))
            },
        )?;
        Self::from_local_rows(comm, rows, cols, local)
    }

    /// The global column of local column `c`.
    pub fn global_col(&self, c: u32) -> u64 {
        let own = self.cols.range(self.me);
        let n_own = (own.end - own.start) as usize;
        let c = c as usize;
        if c < n_own {
            return own.start + c as u64;
        }
        let t = c - n_own;
        let k = self.ghost_off.partition_point(|&o| o <= t) - 1;
        self.ghost[k].start + (t - self.ghost_off[k]) as u64
    }

    /// This PE's rows with global column indices (requires `cols.n() <= 2^32`).
    pub fn local_global(&self) -> CsrMatrix<V> {
        let mut m = CsrMatrix {
            nrows: self.local.nrows,
            ncols: self.cols.n() as usize,
            indptr: self.local.indptr.clone(),
            indices: self
                .local
                .indices
                .iter()
                .map(|&c| self.global_col(c) as u32)
                .collect(),
            vals: self.local.vals.clone(),
        };
        for i in 0..m.nrows {
            let r = m.row_range(i);
            let mut e: Vec<(u32, V)> = m.indices[r.clone()]
                .iter()
                .copied()
                .zip(m.vals[r.clone()].iter().copied())
                .collect();
            e.sort_unstable_by_key(|x| x.0);
            for (k, (c, v)) in e.into_iter().enumerate() {
                m.indices[r.start + k] = c;
                m.vals[r.start + k] = v;
            }
        }
        m
    }

    /// **Collective** (M8). Move the rows to the layout `new_rows` (same global row count, same team): each PE
    /// publishes its rows' global entry offsets, column indices and values; every PE gets the contiguous entry range
    /// of its new rows (a few runs per source); then the ghost runs are rebuilt. No AMs. Peak memory: the old and
    /// new local rows together. All PEs or none.
    pub fn repartition(self, comm: &mut TeamComm, new_rows: Partition) -> Result<Self, DistError> {
        let me = self.me;
        let n = self.rows.n();
        agree(
            comm,
            if new_rows.np() == comm.size() && new_rows.n() == n {
                Ok(())
            } else {
                Err(DistError::BadLayout("new layout does not match"))
            },
        )?;
        let epart = Partition::from_local_rows(comm, self.local.nnz())?;
        let e0 = epart.range(me).start;
        let total = epart.n();
        let starts: Vec<u64> = self.local.indptr[..self.local.nrows]
            .iter()
            .map(|&o| e0 + o)
            .collect();
        let gidx: Vec<u64> = self
            .local
            .indices
            .iter()
            .map(|&c| self.global_col(c))
            .collect();
        let nr = new_rows.range(me);
        let mut st = vec![0u64; (nr.end - nr.start) as usize];
        let mut end = [total];
        let mut err: Option<DistError> = None;
        {
            let mut h: Halo<u64> = empty_halo(comm, &self.rows, 1)?;
            let r = h.with_published(&starts, |p| -> Result<(), DistError> {
                p.get(nr.clone(), &mut st)?;
                if nr.end < n {
                    p.get(nr.end..nr.end + 1, &mut end)?;
                }
                Ok(())
            });
            if let Err(e) = r.and_then(|x| x) {
                err.get_or_insert(e);
            }
        }
        let ea = st.first().copied().unwrap_or(end[0]).min(end[0]);
        let eb = end[0];
        let ne = (eb - ea) as usize;
        let mut idx = vec![0u64; ne];
        let mut vals = vec![V::default(); ne];
        {
            let mut h: Halo<u64> = empty_halo(comm, &epart, 1)?;
            if let Err(e) = h
                .with_published(&gidx, |p| p.get(ea..eb, &mut idx))
                .and_then(|x| x)
            {
                err.get_or_insert(e);
            }
            let mut h: Halo<V> = empty_halo(comm, &epart, 1)?;
            if let Err(e) = h
                .with_published(&self.local.vals, |p| p.get(ea..eb, &mut vals))
                .and_then(|x| x)
            {
                err.get_or_insert(e);
            }
        }
        let built = match err {
            Some(e) => Err(e),
            None => {
                let mut indptr: Vec<u64> = st.iter().map(|&s| s - ea).collect();
                indptr.push(eb - ea);
                let ok = self.cols.n() <= u32::MAX as u64 + 1;
                if ok {
                    Ok(CsrMatrix {
                        nrows: st.len(),
                        ncols: self.cols.n() as usize,
                        indptr,
                        indices: idx.iter().map(|&c| c as u32).collect(),
                        vals,
                    })
                } else {
                    Err(DistError::OutOfRange)
                }
            }
        };
        let local = agree(comm, built)?;
        Ok(Self::build(new_rows, self.cols, me, local))
    }

    /// `(rows, cols)` of the global matrix.
    pub fn shape(&self) -> (u64, u64) {
        (self.rows.n(), self.cols.n())
    }
    /// The row layout.
    pub fn rows(&self) -> &Partition {
        &self.rows
    }
    /// The column layout (of `x` in `A x`).
    pub fn cols(&self) -> &Partition {
        &self.cols
    }
    /// This PE.
    pub fn me(&self) -> usize {
        self.me
    }
    /// Ghost columns (fetched per product, gap columns included).
    pub fn ghost_len(&self) -> usize {
        self.ghost_off.last().copied().unwrap_or(0)
    }
    /// The ghost runs (global columns).
    pub fn ghost_runs(&self) -> &[Run] {
        &self.ghost
    }
    /// This PE's rows, local column numbering.
    pub fn local(&self) -> &CsrMatrix<V> {
        &self.local
    }
    /// Owned columns.
    pub fn n_own(&self) -> usize {
        self.cols.len_of(self.me)
    }
}

fn fnv(v: &[u64]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for x in v {
        for b in x.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
    }
    h
}

/// **Collective.** A row layout balancing `local_weights` (for example nnz per row) over the PEs: PE `k` starts at
/// the first row whose weight prefix reaches `k W / P`. `current` is the layout of `local_weights`. Two all-reduces.
/// All PEs or none.
pub fn balanced_layout<C: Comm + ?Sized>(
    comm: &mut C,
    current: &Partition,
    local_weights: &[u64],
) -> Result<Partition, DistError> {
    let (me, np) = (comm.rank(), comm.size());
    let ok = current.np() == np && local_weights.len() == current.len_of(me);
    let mine: u64 = local_weights.iter().fold(0u64, |a, &w| a.saturating_add(w));
    let mut tot = vec![0u64; np + 1];
    tot[me] = mine;
    tot[np] = u64::from(!ok);
    comm.allreduce_u64(&mut tot, ReduceOp::Sum)
        .map_err(|_| DistError::Runtime("all-reduce failed"))?;
    if !ok {
        return Err(DistError::BadLayout("weights do not match the layout"));
    }
    if tot[np] > 0 {
        return Err(DistError::Runtime("another PE failed"));
    }
    let w: u128 = tot[..np].iter().map(|&x| x as u128).sum();
    let before: u128 = tot[..me].iter().map(|&x| x as u128).sum();
    let r = current.range(me);
    let mut offs = vec![0u64; np + 1];
    // offsets[k] = smallest row i with prefix(i) >= k W / P (rounded up); reported by the PE whose range contains
    // the crossing (prefix(lo) < t <= prefix(hi), lo < hi), so each boundary by exactly one PE
    if r.start < r.end {
        let mut pre = before;
        let mut k = 1usize;
        let target = |k: usize| (w * k as u128).div_ceil(np as u128);
        while k < np && target(k) <= pre {
            k += 1;
        }
        for (i, &wt) in local_weights.iter().enumerate() {
            let next = pre + wt as u128;
            while k < np && target(k) > pre && target(k) <= next {
                // prefix(r.start + i + 1) = next >= t, prefix(r.start + i) = pre < t
                offs[k] = r.start + i as u64 + 1;
                k += 1;
            }
            pre = next;
        }
    }
    comm.allreduce_u64(&mut offs, ReduceOp::Max)
        .map_err(|_| DistError::Runtime("all-reduce failed"))?;
    offs[np] = current.n();
    // boundaries with target 0 (W = 0) and those nobody reported stay 0: make them monotone
    for k in 1..=np {
        offs[k] = offs[k].max(offs[k - 1]);
    }
    Ok(Partition::from_offsets(offs)?)
}

/// **Collective.** Redistribute a dense row-major block (`local_len x width`) from the layout `from` to `to`, by
/// gets from one publication (for example a Wiedemann iterate on another layout). All PEs or none.
pub fn redistribute_block<T: HaloElem>(
    comm: &mut TeamComm,
    from: &Partition,
    to: &Partition,
    width: usize,
    local: &[T],
) -> Result<Vec<T>, DistError> {
    let me = comm.rank();
    let ok = from.n() == to.n() && to.np() == comm.size() && width >= 1;
    agree(
        comm,
        if ok {
            Ok(())
        } else {
            Err(DistError::BadLayout("layouts do not match"))
        },
    )?;
    let r: Range<u64> = to.range(me);
    let mut out = vec![T::default(); (r.end - r.start) as usize * width];
    let mut h: Halo<T> = empty_halo(comm, from, width)?;
    let res = h
        .with_published(local, |p| p.get(r.clone(), &mut out))
        .and_then(|x| x);
    agree(comm, res)?;
    Ok(out)
}
