//! Structured grids and their box decomposition: [`Grid`], [`IndexBox`], [`BoxDecomp`], [`GridLayout`], the
//! field views of [`field`], and [`gather_grid`].
//!
//! # Numbering
//!
//! A `D`-dimensional grid of `n[0] x .. x n[D-1]` unknowns is split into a tensor product of `pes[d]` near-equal
//! slabs per dimension (the first `n[d] % pes[d]` slabs one point longer). PE ranks run over the PE grid in
//! row-major order (the last dimension fastest). Each PE owns one box and stores it row-major (the last index
//! fastest), without ghosts. The global index of a point is **PE-blocked**: the offset of its owner (the sum of the
//! sizes of the boxes of lower rank) plus its row-major index in the box. So every grid operator is a
//! [`DistOperator`] whose partition is the box sizes in rank order, and the krylov, linear, checkpoint and `dist`
//! modules of `lamellar-solvers` apply unchanged. [`GridLayout::lex_index`] is the decomposition-independent
//! lexicographic index (seeded fields, [`gather_grid`]).
//!
//! # Coordinates
//!
//! | Boundary | Centring | spacing `h` | coordinate of index `i` |
//! |---|---|---|---|
//! | `Periodic` | `Vertex` | `(hi - lo) / n` | `lo + i h` |
//! | `Periodic` | `Cell` | `(hi - lo) / n` | `lo + (i + 1/2) h` |
//! | `Dirichlet` | `Vertex` | `(hi - lo) / (n + 1)` | `lo + (i + 1) h`: the boundary points `lo`, `hi` (indices `-1`, `n`) are not unknowns |
//!
//! Cell-centred Dirichlet grids are refused in this version.

#![forbid(unsafe_code)]

pub mod field;

use crate::error::{PdeError, PdeLocalError};
use lamellar_solvers::Scalar;
use lamellar_solvers::comm::{Comm, ReduceOp};
use lamellar_solvers::layout::{DistOperator, Partition};
use std::convert::Infallible;
use std::ops::Range;

/// The boundary condition of one dimension.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Boundary {
    /// periodic
    Periodic,
    /// Dirichlet (the data are in `bc::BoundaryData`; homogeneous for the linear part)
    Dirichlet,
}

/// Where the unknowns sit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Centring {
    /// at the vertices (the default)
    #[default]
    Vertex,
    /// at the cell centres (periodic dimensions only in this version)
    Cell,
}

/// A structured grid.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Grid<const D: usize> {
    /// unknowns per dimension
    pub n: [u64; D],
    /// lower end of the domain
    pub lo: [f64; D],
    /// upper end of the domain
    pub hi: [f64; D],
    /// boundary condition per dimension
    pub bc: [Boundary; D],
    /// where the unknowns sit
    pub centring: Centring,
}

impl<const D: usize> Grid<D> {
    /// A vertex-centred grid (checked).
    pub fn new(
        n: [u64; D],
        lo: [f64; D],
        hi: [f64; D],
        bc: [Boundary; D],
    ) -> Result<Self, PdeLocalError> {
        let g = Self {
            n,
            lo,
            hi,
            bc,
            centring: Centring::Vertex,
        };
        g.validate()?;
        Ok(g)
    }

    /// The same grid with another centring (checked).
    pub fn with_centring(mut self, c: Centring) -> Result<Self, PdeLocalError> {
        self.centring = c;
        self.validate()?;
        Ok(self)
    }

    /// A cube `[lo, hi)^D` with `n` points per dimension and one boundary condition everywhere.
    pub fn cube(n: u64, lo: f64, hi: f64, bc: Boundary) -> Result<Self, PdeLocalError> {
        Self::new([n; D], [lo; D], [hi; D], [bc; D])
    }

    /// Check the parameters.
    pub fn validate(&self) -> Result<(), PdeLocalError> {
        if D == 0 {
            return Err(PdeLocalError::Invalid(
                "a grid needs at least one dimension",
            ));
        }
        for d in 0..D {
            if self.n[d] == 0 {
                return Err(PdeLocalError::Invalid(
                    "every dimension needs at least one point",
                ));
            }
            if !(self.lo[d].is_finite() && self.hi[d].is_finite() && self.hi[d] > self.lo[d]) {
                return Err(PdeLocalError::Invalid(
                    "the domain must be finite with hi > lo",
                ));
            }
            if self.bc[d] == Boundary::Dirichlet && self.centring == Centring::Cell {
                return Err(PdeLocalError::Invalid(
                    "cell-centred Dirichlet grids are not supported in this version",
                ));
            }
        }
        self.n
            .iter()
            .try_fold(1u64, |a, &b| a.checked_mul(b))
            .filter(|&t| t < (1u64 << 53))
            .ok_or(PdeLocalError::Invalid("the grid has 2^53 points or more"))?;
        Ok(())
    }

    /// Number of unknowns.
    pub fn len(&self) -> u64 {
        self.n.iter().product()
    }

    /// Never empty (every dimension has a point).
    pub fn is_empty(&self) -> bool {
        false
    }

    /// The spacing of dimension `d`.
    pub fn h(&self, d: usize) -> f64 {
        let n = self.n[d] as f64;
        match self.bc[d] {
            Boundary::Periodic => (self.hi[d] - self.lo[d]) / n,
            Boundary::Dirichlet => (self.hi[d] - self.lo[d]) / (n + 1.0),
        }
    }

    /// The coordinate of (possibly out-of-range) index `i` in dimension `d`.
    pub fn coord(&self, d: usize, i: i64) -> f64 {
        let h = self.h(d);
        let i = i as f64;
        match (self.bc[d], self.centring) {
            (Boundary::Periodic, Centring::Vertex) => self.lo[d] + i * h,
            (Boundary::Periodic, Centring::Cell) => self.lo[d] + (i + 0.5) * h,
            (Boundary::Dirichlet, _) => self.lo[d] + (i + 1.0) * h,
        }
    }

    /// The coordinates of grid index `i`.
    pub fn point(&self, i: [u64; D]) -> [f64; D] {
        std::array::from_fn(|d| self.coord(d, i[d] as i64))
    }

    /// The volume element `prod h_d`.
    pub fn cell_volume(&self) -> f64 {
        (0..D).map(|d| self.h(d)).product()
    }
}

/// An index box `lo[d] <= i[d] < hi[d]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IndexBox<const D: usize> {
    /// first index per dimension
    pub lo: [u64; D],
    /// one past the last index per dimension
    pub hi: [u64; D],
}

impl<const D: usize> IndexBox<D> {
    /// Extents per dimension.
    pub fn extent(&self) -> [usize; D] {
        std::array::from_fn(|d| self.hi[d].saturating_sub(self.lo[d]) as usize)
    }
    /// Number of points.
    pub fn len(&self) -> usize {
        self.extent().iter().product()
    }
    /// No points.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Whether `i` is in the box.
    pub fn contains(&self, i: [u64; D]) -> bool {
        (0..D).all(|d| self.lo[d] <= i[d] && i[d] < self.hi[d])
    }
}

/// A tensor-product decomposition: `pes[d]` slabs in dimension `d`, one box per PE.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct BoxDecomp<const D: usize> {
    /// PEs per dimension
    pub pes: [usize; D],
    /// explicit slab boundaries per dimension (`pes[d] + 1` increasing values from 0 to `n[d]`); `None`: the even
    /// split (the first `n % p` slabs one point longer)
    splits: Option<[Vec<u64>; D]>,
}

impl<const D: usize> BoxDecomp<D> {
    /// The decomposition with `pes[d]` slabs in dimension `d`.
    pub fn new(pes: [usize; D]) -> Self {
        Self { pes, splits: None }
    }

    /// The decomposition with the slab boundaries `splits[d]` (`pes[d] = splits[d].len() - 1`; checked against the
    /// grid by [`GridLayout::new`]: from 0 to `n[d]`, strictly increasing). Used by the multigrid coarsening, whose
    /// coarse boxes follow the fine ones ([`crate::mg::coarsen`]).
    pub fn from_splits(splits: [Vec<u64>; D]) -> Self {
        Self {
            pes: std::array::from_fn(|d| splits[d].len().saturating_sub(1)),
            splits: Some(splits),
        }
    }

    /// The slab boundaries of this decomposition on `grid`, per dimension (`pes[d] + 1` values).
    pub fn splits_on(&self, grid: &Grid<D>) -> [Vec<u64>; D] {
        match &self.splits {
            Some(s) => s.clone(),
            None => std::array::from_fn(|d| {
                let (n, p) = (grid.n[d], self.pes[d] as u64);
                let (q, r) = (n / p.max(1), n % p.max(1));
                (0..=p).map(|k| k * q + k.min(r)).collect()
            }),
        }
    }

    /// Whether the slab boundaries are explicit ([`Self::from_splits`]).
    pub fn has_explicit_splits(&self) -> bool {
        self.splits.is_some()
    }

    /// Number of PEs.
    pub fn np(&self) -> usize {
        self.pes.iter().product()
    }

    /// `np` slabs along dimension 0.
    pub fn slabs(np: usize) -> Self {
        let mut pes = [1; D];
        if D > 0 {
            pes[0] = np;
        }
        Self::new(pes)
    }

    /// Pencils along `axis` (`pes[axis] = 1`), the other dimensions split as evenly as possible.
    pub fn pencils(np: usize, axis: usize) -> Result<Self, PdeLocalError> {
        if axis >= D || D < 2 {
            return Err(PdeLocalError::Invalid("pencils need D >= 2 and axis < D"));
        }
        let mut best: Option<[usize; D]> = None;
        for f in factorizations::<D>(np) {
            if f[axis] != 1 {
                continue;
            }
            let worst = f.iter().copied().max().unwrap_or(1);
            if best.is_none_or(|b| worst < b.iter().copied().max().unwrap_or(1)) {
                best = Some(f);
            }
        }
        best.map(Self::new)
            .ok_or(PdeLocalError::Invalid("no pencil decomposition"))
    }

    /// [`Self::balanced`] with the width of `stencil` (so the width cannot disagree with the operator's: an FD4
    /// Laplacian needs boxes 2 points wide, an FD2 one 1).
    pub fn balanced_for<St: crate::stencil::StencilWidth + ?Sized>(
        grid: &Grid<D>,
        np: usize,
        stencil: &St,
    ) -> Result<Self, PdeLocalError> {
        Self::balanced(grid, np, stencil.stencil_width())
    }

    /// The decomposition of `np` PEs that minimizes the largest box surface, with every box at least `width`
    /// points wide in every dimension that is split or periodic (the halo of a width-`w` stencil). Ties: the first
    /// in the enumeration (more PEs in earlier dimensions).
    pub fn balanced(grid: &Grid<D>, np: usize, width: usize) -> Result<Self, PdeLocalError> {
        let mut best: Option<([usize; D], u128)> = None;
        for f in factorizations::<D>(np) {
            if !Self::fits(grid, &f, width) {
                continue;
            }
            let ext: [u128; D] = std::array::from_fn(|d| grid.n[d].div_ceil(f[d] as u64) as u128);
            let surf: u128 = (0..D)
                .map(|d| (0..D).filter(|&e| e != d).map(|e| ext[e]).product::<u128>())
                .sum();
            if best.is_none_or(|(_, s)| surf < s) {
                best = Some((f, surf));
            }
        }
        best.map(|(pes, _)| Self::new(pes))
            .ok_or(PdeLocalError::Invalid(
                "no decomposition with boxes at least `width` wide",
            ))
    }

    /// Whether `pes` gives every box at least `width` points in every split or periodic dimension (and at least
    /// one point everywhere).
    fn fits(grid: &Grid<D>, pes: &[usize; D], width: usize) -> bool {
        (0..D).all(|d| {
            let p = pes[d] as u64;
            let min = grid.n[d] / p.max(1);
            p >= 1
                && min >= 1
                && (!(p > 1 || grid.bc[d] == Boundary::Periodic) || min >= width as u64)
        })
    }
}

/// Every ordered factorization of `np` into `D` factors, in lexicographic order of the factors (descending in
/// dimension 0 first).
pub fn factorizations<const D: usize>(np: usize) -> Vec<[usize; D]> {
    fn rec<const D: usize>(d: usize, rest: usize, cur: &mut [usize; D], out: &mut Vec<[usize; D]>) {
        if d + 1 == D {
            cur[d] = rest;
            out.push(*cur);
            return;
        }
        let mut divs: Vec<usize> = (1..=rest).filter(|k| rest.is_multiple_of(*k)).collect();
        divs.reverse();
        for k in divs {
            cur[d] = k;
            rec(d + 1, rest / k, cur, out);
        }
    }
    let mut out = Vec::new();
    if D == 0 || np == 0 {
        return out;
    }
    let mut cur = [1usize; D];
    rec(0, np, &mut cur, &mut out);
    out
}

/// One PE's view of a decomposed grid: its box, the partition of the PE-blocked numbering, the neighbours.
#[derive(Clone, Debug, PartialEq)]
pub struct GridLayout<const D: usize> {
    grid: Grid<D>,
    decomp: BoxDecomp<D>,
    me: usize,
    /// slab boundaries per dimension (`pes[d] + 1` entries)
    splits: [Vec<u64>; D],
    coords: [usize; D],
    local: IndexBox<D>,
    part: Partition,
}

impl<const D: usize> GridLayout<D> {
    /// PE `me`'s layout of `grid` under `decomp` (local; the same on every PE for the same arguments).
    pub fn new(grid: &Grid<D>, decomp: &BoxDecomp<D>, me: usize) -> Result<Self, PdeLocalError> {
        grid.validate()?;
        let np = decomp.np();
        if np == 0 || me >= np {
            return Err(PdeLocalError::Invalid("PE index outside the decomposition"));
        }
        if (0..D).any(|d| decomp.pes[d] == 0 || decomp.pes[d] as u64 > grid.n[d]) {
            return Err(PdeLocalError::Invalid(
                "every dimension needs 1 <= pes[d] <= n[d] (no empty boxes)",
            ));
        }
        let splits = decomp.splits_on(grid);
        if (0..D).any(|d| {
            let s = &splits[d];
            s.len() != decomp.pes[d] + 1
                || s.first() != Some(&0)
                || s.last() != Some(&grid.n[d])
                || s.windows(2).any(|w| w[0] >= w[1])
        }) {
            return Err(PdeLocalError::Invalid(
                "slab boundaries must increase from 0 to n[d] (no empty boxes)",
            ));
        }
        let coords_of = |p: usize| -> [usize; D] {
            let mut c = [0usize; D];
            let mut rem = p;
            for d in (0..D).rev() {
                c[d] = rem % decomp.pes[d];
                rem /= decomp.pes[d];
            }
            c
        };
        let box_of = |p: usize| -> IndexBox<D> {
            let c = coords_of(p);
            IndexBox {
                lo: std::array::from_fn(|d| splits[d][c[d]]),
                hi: std::array::from_fn(|d| splits[d][c[d] + 1]),
            }
        };
        let mut offsets = Vec::with_capacity(np + 1);
        let mut acc = 0u64;
        offsets.push(0);
        for p in 0..np {
            acc += box_of(p).len() as u64;
            offsets.push(acc);
        }
        let part =
            Partition::from_offsets(offsets).map_err(|_| PdeLocalError::Invalid("partition"))?;
        let coords = coords_of(me);
        let local = box_of(me);
        Ok(Self {
            grid: grid.clone(),
            decomp: decomp.clone(),
            me,
            splits,
            coords,
            local,
            part,
        })
    }

    /// The serial layout (one PE owns the grid).
    pub fn serial(grid: &Grid<D>) -> Result<Self, PdeLocalError> {
        Self::new(grid, &BoxDecomp::new([1; D]), 0)
    }

    /// The grid.
    pub fn grid(&self) -> &Grid<D> {
        &self.grid
    }

    /// The decomposition.
    pub fn decomp(&self) -> &BoxDecomp<D> {
        &self.decomp
    }

    /// This PE.
    pub fn me(&self) -> usize {
        self.me
    }

    /// Number of PEs.
    pub fn np(&self) -> usize {
        self.decomp.np()
    }

    /// This PE's box.
    pub fn local_box(&self) -> IndexBox<D> {
        self.local
    }

    /// This PE's box extents.
    pub fn extent(&self) -> [usize; D] {
        self.local.extent()
    }

    /// This PE's coordinates in the PE grid.
    pub fn pe_coords(&self) -> [usize; D] {
        self.coords
    }

    /// The coordinates of PE `p` in the PE grid.
    pub fn coords_of(&self, p: usize) -> [usize; D] {
        let mut c = [0usize; D];
        let mut rem = p;
        for d in (0..D).rev() {
            c[d] = rem % self.decomp.pes[d];
            rem /= self.decomp.pes[d];
        }
        c
    }

    /// The rank of the PE at coordinates `c`.
    pub fn rank_of(&self, c: [usize; D]) -> usize {
        let mut r = 0;
        for d in 0..D {
            r = r * self.decomp.pes[d] + c[d];
        }
        r
    }

    /// PE `p`'s box.
    pub fn box_of(&self, p: usize) -> IndexBox<D> {
        let c = self.coords_of(p);
        IndexBox {
            lo: std::array::from_fn(|d| self.splits[d][c[d]]),
            hi: std::array::from_fn(|d| self.splits[d][c[d] + 1]),
        }
    }

    /// This PE's number of points (the box volume; the same as `DistOperator::local_len`, without the trait
    /// import).
    pub fn local_len(&self) -> usize {
        let r = self.part.range(self.me);
        (r.end - r.start) as usize
    }

    /// The partition of the PE-blocked numbering (the box sizes in rank order).
    pub fn partition(&self) -> &Partition {
        &self.part
    }

    /// The PE owning grid index `i`.
    pub fn owner(&self, i: [u64; D]) -> Option<usize> {
        let mut c = [0usize; D];
        for d in 0..D {
            if i[d] >= self.grid.n[d] {
                return None;
            }
            // the slab k with splits[k] <= i < splits[k + 1]
            c[d] = self.splits[d].partition_point(|&s| s <= i[d]) - 1;
        }
        Some(self.rank_of(c))
    }

    /// Grid index to PE-blocked global index.
    pub fn global_index(&self, i: [u64; D]) -> Option<u64> {
        let p = self.owner(i)?;
        let b = self.box_of(p);
        let ext = b.extent();
        let mut k = 0u64;
        for d in 0..D {
            k = k * ext[d] as u64 + (i[d] - b.lo[d]);
        }
        Some(self.part.range(p).start + k)
    }

    /// The decomposition-independent row-major index of grid index `i` (seeds, gathers).
    pub fn lex_index(&self, i: [u64; D]) -> u64 {
        let mut k = 0u64;
        for d in 0..D {
            k = k * self.grid.n[d] + i[d];
        }
        k
    }

    /// The grid index of this PE's local point `k` (row-major in the box).
    pub fn local_to_grid(&self, k: usize) -> [u64; D] {
        let ext = self.extent();
        let mut i = [0u64; D];
        let mut rem = k;
        for d in (0..D).rev() {
            i[d] = self.local.lo[d] + (rem % ext[d].max(1)) as u64;
            rem /= ext[d].max(1);
        }
        i
    }

    /// The neighbour at `offset` (each component in `-1..=1`) in the PE grid, wrapping periodic dimensions;
    /// `None` past a non-periodic edge. May be this PE (a periodic dimension with one or two slabs).
    pub fn neighbour(&self, offset: [i8; D]) -> Option<usize> {
        let mut c = self.coords;
        for d in 0..D {
            let p = self.decomp.pes[d] as i64;
            let mut k = self.coords[d] as i64 + offset[d] as i64;
            if k < 0 || k >= p {
                if self.grid.bc[d] != Boundary::Periodic {
                    return None;
                }
                k = k.rem_euclid(p);
            }
            c[d] = k as usize;
        }
        Some(self.rank_of(c))
    }

    /// The neighbour of PE `p` at `offset` (as [`Self::neighbour`] from `p`'s point of view).
    pub fn neighbour_of(&self, p: usize, offset: [i8; D]) -> Option<usize> {
        let base = self.coords_of(p);
        let mut c = base;
        for d in 0..D {
            let np = self.decomp.pes[d] as i64;
            let mut k = base[d] as i64 + offset[d] as i64;
            if k < 0 || k >= np {
                if self.grid.bc[d] != Boundary::Periodic {
                    return None;
                }
                k = k.rem_euclid(np);
            }
            c[d] = k as usize;
        }
        Some(self.rank_of(c))
    }

    /// The checkpoint identity entries (keys `grid_*`): `n`, `lo`, `hi` (hex bit patterns), `bc`, `centring` and
    /// the decomposition `pes` (and `splits` when explicit). A resumed checkpoint must match all of them (the
    /// decomposition decides the grid-to-index map, so a mismatch is never silently accepted).
    pub fn identity(&self) -> Vec<(String, String)> {
        let join = |v: Vec<String>| v.join(",");
        let g = &self.grid;
        let mut v: Vec<(String, String)> = vec![
            ("grid_d".into(), D.to_string()),
            (
                "grid_n".into(),
                join(g.n.iter().map(|x| x.to_string()).collect()),
            ),
            (
                "grid_lo".into(),
                join(
                    g.lo.iter()
                        .map(|x| format!("{:016x}", x.to_bits()))
                        .collect(),
                ),
            ),
            (
                "grid_hi".into(),
                join(
                    g.hi.iter()
                        .map(|x| format!("{:016x}", x.to_bits()))
                        .collect(),
                ),
            ),
            (
                "grid_bc".into(),
                join(
                    g.bc.iter()
                        .map(|b| match b {
                            Boundary::Periodic => "periodic".to_string(),
                            Boundary::Dirichlet => "dirichlet".to_string(),
                        })
                        .collect(),
                ),
            ),
            (
                "grid_centring".into(),
                match g.centring {
                    Centring::Vertex => "vertex".into(),
                    Centring::Cell => "cell".into(),
                },
            ),
            (
                "grid_pes".into(),
                join(self.decomp.pes.iter().map(|x| x.to_string()).collect()),
            ),
        ];
        if self.decomp.has_explicit_splits() {
            v.push((
                "grid_splits".into(),
                self.splits
                    .iter()
                    .map(|s| join(s.iter().map(|x| x.to_string()).collect()))
                    .collect::<Vec<_>>()
                    .join(";"),
            ));
        }
        v
    }
}

/// A grid layout's regions for a redistributing checkpoint load
/// ([`Checkpointer::load_blocks_remap`](lamellar_solvers::checkpoint::Checkpointer::load_blocks_remap)): kind
/// `gridD`, each PE's box as words `lo[0..D], hi[0..D]`, the decomposition entry `grid_pes` may differ, and the plan
/// copies the intersection of this PE's box with every old box row by row (runs along the last dimension).
impl<const D: usize> lamellar_solvers::checkpoint::RegionMap for GridLayout<D> {
    fn kind(&self) -> String {
        format!("grid{D}")
    }
    fn region(&self) -> Vec<u64> {
        let b = self.local_box();
        b.lo.iter().chain(b.hi.iter()).copied().collect()
    }
    fn decomposition_keys(&self) -> Vec<String> {
        vec!["grid_pes".into(), "grid_splits".into()]
    }
    fn plan(
        &self,
        old: &[&[u64]],
    ) -> Result<Vec<lamellar_solvers::checkpoint::Piece>, &'static str> {
        use lamellar_solvers::checkpoint::Piece;
        if D == 0 {
            return Err("a grid of dimension 0");
        }
        let me = self.local_box();
        let nst = field::strides(me.extent());
        let mut out = Vec::new();
        for (q, r) in old.iter().enumerate() {
            if r.len() != 2 * D {
                return Err("grid regions have 2 D words");
            }
            let olo: [u64; D] = std::array::from_fn(|d| r[d]);
            let ohi: [u64; D] = std::array::from_fn(|d| r[D + d]);
            if (0..D).any(|d| olo[d] > ohi[d] || ohi[d] > self.grid.n[d]) {
                return Err("an old box outside the grid");
            }
            let lo: [u64; D] = std::array::from_fn(|d| me.lo[d].max(olo[d]));
            let hi: [u64; D] = std::array::from_fn(|d| me.hi[d].min(ohi[d]));
            if (0..D).any(|d| lo[d] >= hi[d]) {
                continue;
            }
            let oext: [usize; D] = std::array::from_fn(|d| (ohi[d] - olo[d]) as usize);
            let ost = field::strides(oext);
            let run = hi[D - 1] - lo[D - 1];
            // one piece per row: the rows' first points (the last dimension pinned to lo; `run` points each)
            let rlo: [usize; D] = std::array::from_fn(|d| lo[d] as usize);
            let mut rhi: [usize; D] = std::array::from_fn(|d| hi[d] as usize);
            rhi[D - 1] = rlo[D - 1] + 1;
            field::for_each_index(rlo, rhi, |i| {
                let (mut o, mut n) = (0u64, 0u64);
                for d in 0..D {
                    o += (i[d] as u64 - olo[d]) * ost[d] as u64;
                    n += (i[d] as u64 - me.lo[d]) * nst[d] as u64;
                }
                out.push(Piece::new(q, o, n, run));
            });
        }
        Ok(out)
    }
}

impl<const D: usize> DistOperator for GridLayout<D> {
    fn global_len(&self) -> u64 {
        self.part.n()
    }
    fn local_range(&self) -> Range<u64> {
        self.part.range(self.me)
    }
    /// [`Self::identity`]: the grid and the decomposition (the box-blocked numbering depends on it).
    fn identity_entries(&self) -> Vec<(String, String)> {
        self.identity()
    }
}

/// Largest grid [`gather_grid`] accepts (`2^24` points).
pub const GATHER_MAX: u64 = 1 << 24;

/// **Collective.** The whole field in lexicographic order on PE 0 (`None` on the others), bitwise: each word is an
/// all-reduce `or` of its bit pattern, to which only its owner contributes. For tests and small dumps
/// ([`GATHER_MAX`] points). `x` is this PE's block; the communicator must support `allreduce_u64`.
pub fn gather_grid<S: Scalar, C: Comm + ?Sized, const D: usize>(
    comm: &mut C,
    layout: &GridLayout<D>,
    x: &[S],
) -> Result<Option<Vec<S>>, PdeError<Infallible>> {
    let n = layout.grid().len();
    let nl = layout.local_len();
    if n > GATHER_MAX || x.len() != nl {
        // the same decision on every PE for the size; a wrong local length is agreed below
        if n > GATHER_MAX {
            return Err(lamellar_solvers::SolverError::Unsupported(
                "gather_grid: grid too large",
            ));
        }
    }
    let w = S::WORDS;
    let mut words = vec![0u64; n as usize * w + 1];
    if x.len() == nl {
        let mut buf = [0.0f64; 2];
        for (k, v) in x.iter().enumerate() {
            let li = layout.lex_index(layout.local_to_grid(k)) as usize;
            v.to_words(&mut buf);
            for t in 0..w {
                words[li * w + t] = buf[t].to_bits();
            }
        }
    } else {
        words[n as usize * w] = 1;
    }
    comm.allreduce_u64(&mut words, ReduceOp::Or)?;
    if words[n as usize * w] != 0 {
        return Err(if x.len() != nl {
            lamellar_solvers::SolverError::Shape {
                what: "gather_grid block",
                expected: nl as u64,
                got: x.len() as u64,
            }
        } else {
            lamellar_solvers::SolverError::Remote
        });
    }
    if comm.rank() != 0 {
        return Ok(None);
    }
    let mut out = vec![S::zero(); n as usize];
    let mut buf = [0.0f64; 2];
    for (i, o) in out.iter_mut().enumerate() {
        for t in 0..w {
            buf[t] = f64::from_bits(words[i * w + t]);
        }
        *o = S::from_words(&buf[..w]);
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factorizations_cover() {
        let f = factorizations::<3>(12);
        assert_eq!(f.len(), 18);
        assert_eq!(f[0], [12, 1, 1]);
        assert!(f.iter().all(|x| x.iter().product::<usize>() == 12));
    }

    #[test]
    fn layout_numbering() {
        let g = Grid::<2>::new(
            [7, 5],
            [0.0; 2],
            [1.0; 2],
            [Boundary::Periodic, Boundary::Dirichlet],
        )
        .unwrap();
        let dec = BoxDecomp::new([3, 2]);
        let lays: Vec<_> = (0..6)
            .map(|p| GridLayout::new(&g, &dec, p).unwrap())
            .collect();
        // every grid point has exactly one PE-blocked index, in its owner's range
        let mut seen = [false; 35];
        for i in 0..7 {
            for j in 0..5 {
                let k = lays[0].global_index([i, j]).unwrap() as usize;
                let p = lays[0].owner([i, j]).unwrap();
                assert!(lays[p].local_box().contains([i, j]));
                assert!(lays[0].partition().range(p).contains(&(k as u64)));
                assert!(!seen[k]);
                seen[k] = true;
                // local_to_grid inverts the numbering
                let lk = k - lays[p].partition().range(p).start as usize;
                assert_eq!(lays[p].local_to_grid(lk), [i, j]);
            }
        }
        // slabs: 7 = 3 + 2 + 2, 5 = 3 + 2
        assert_eq!(lays[0].extent(), [3, 3]);
        assert_eq!(lays[5].extent(), [2, 2]);
        // neighbours: periodic in dimension 0, not in 1
        assert_eq!(lays[0].neighbour([-1, 0]), Some(4));
        assert_eq!(lays[0].neighbour([0, -1]), None);
        assert_eq!(lays[0].neighbour([0, 1]), Some(1));
        assert_eq!(lays[0].neighbour_of(4, [1, 1]), Some(1));
        assert_eq!(lays[0].identity().len(), 7);
    }

    #[test]
    fn balanced_prefers_cubes() {
        let g = Grid::<3>::cube(64, 0.0, 1.0, Boundary::Periodic).unwrap();
        assert_eq!(BoxDecomp::balanced(&g, 8, 1).unwrap().pes, [2, 2, 2]);
        let g = Grid::<2>::new([4, 64], [0.0; 2], [1.0; 2], [Boundary::Periodic; 2]).unwrap();
        // 4 PEs: [1, 4] gives 4 x 16 boxes; [2, 2] gives 2 x 32
        assert_eq!(BoxDecomp::balanced(&g, 4, 3).unwrap().pes, [1, 4]);
        assert!(
            BoxDecomp::balanced(
                &Grid::<1>::cube(4, 0.0, 1.0, Boundary::Periodic).unwrap(),
                4,
                2
            )
            .is_err()
        );
        assert_eq!(BoxDecomp::<3>::pencils(8, 0).unwrap().pes[0], 1);
    }

    #[test]
    fn coordinates() {
        let g = Grid::<1>::cube(9, 0.0, 1.0, Boundary::Dirichlet).unwrap();
        assert_eq!(g.h(0), 0.1);
        assert_eq!(g.coord(0, -1), 0.0);
        assert!((g.coord(0, 9) - 1.0).abs() < 1e-15);
        let p = Grid::<1>::cube(10, -1.0, 1.0, Boundary::Periodic).unwrap();
        assert_eq!(p.coord(0, 0), -1.0);
        let c = p.clone().with_centring(Centring::Cell).unwrap();
        assert!((c.coord(0, 0) + 0.9).abs() < 1e-15);
        assert!(g.with_centring(Centring::Cell).is_err());
    }
}
