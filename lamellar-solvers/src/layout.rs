//! How a global index range is split over the PEs: [`Partition`] (arbitrary contiguous ranges) and its common case
//! [`BlockLayout`] (equal blocks).
//!
//! Both are plain data, replicated on every PE, and need no Lamellar; the `dist` module (feature `lamellar`) and the
//! checkpoint module use them. A `Partition` can describe any row distribution, so later modules (load-balanced rows,
//! a repartition step) can build on it without changing it.

#![forbid(unsafe_code)]

use crate::comm::{Comm, CommError, ReduceOp};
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
