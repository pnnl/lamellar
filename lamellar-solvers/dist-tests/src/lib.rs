//! Distributed test operators of the lamellar-solvers harness: a tight-binding chain (the one-excitation XX chain),
//! the XXZ chain in the full `2^L` space (scattered ghost rows) and the 2D heat equation, each over a [`Halo`] of
//! complex rows, plus a wrapper that injects a failure on one PE. Each has a serial twin for the oracles.

use lamellar::LamellarTeam;
use lamellar_solvers::c64;
use lamellar_solvers::dist::{DistError, Halo, HaloOpts, HaloPlan, Partition, Run};
use lamellar_solvers::krylov::{DistOperator, HermitianOperator};
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

/// The operators' error.
#[derive(Debug)]
pub enum OpError {
    /// a halo error
    Dist(DistError),
    /// the failure injected by [`FailAt`]
    Injected,
}

impl fmt::Display for OpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpError::Dist(e) => write!(f, "halo: {e}"),
            OpError::Injected => write!(f, "injected failure"),
        }
    }
}

impl std::error::Error for OpError {}

impl From<DistError> for OpError {
    fn from(e: DistError) -> Self {
        OpError::Dist(e)
    }
}

/// The geometry and the row formula of an operator: `rows -> ghost runs` and `y_r = sum_c a_rc x_c`.
pub trait Stencil {
    /// global dimension
    fn n(&self) -> u64;
    /// the global indices rows `rows` read (any order; the plan clips, sorts and merges them)
    fn runs_of(&self, rows: Range<u64>) -> Vec<Run>;
    /// `(H x)_r`, reading `x` through `at`
    fn row(&self, r: u64, at: &dyn Fn(u64) -> c64) -> c64;
}

/// Open tight-binding chain `H = J (|i><i+1| + h.c.) + mu` (the one-excitation sector of the open XX chain).
#[derive(Clone, Copy, Debug)]
pub struct Chain {
    /// sites
    pub n: u64,
    /// hopping
    pub j: f64,
    /// on-site energy
    pub mu: f64,
}

impl Stencil for Chain {
    fn n(&self) -> u64 {
        self.n
    }
    fn runs_of(&self, rows: Range<u64>) -> Vec<Run> {
        let a = rows.start.saturating_sub(1);
        vec![Run {
            start: a,
            len: (rows.end + 1 - a) as usize,
        }]
    }
    fn row(&self, r: u64, at: &dyn Fn(u64) -> c64) -> c64 {
        let mut s = at(r) * self.mu;
        if r > 0 {
            s += at(r - 1) * self.j;
        }
        if r + 1 < self.n {
            s += at(r + 1) * self.j;
        }
        s
    }
}

/// Open XXZ chain `H = J sum_i (Sx Sx + Sy Sy + delta Sz Sz)` on `l` sites in the full `2^l` space: row `s` reads the
/// states with one antiparallel neighbor pair of `s` flipped, scattered over the whole vector.
#[derive(Clone, Copy, Debug)]
pub struct Xxz {
    /// sites
    pub l: u32,
    /// exchange
    pub j: f64,
    /// anisotropy
    pub delta: f64,
}

impl Stencil for Xxz {
    fn n(&self) -> u64 {
        1 << self.l
    }
    fn runs_of(&self, rows: Range<u64>) -> Vec<Run> {
        let mut v = Vec::new();
        for s in rows {
            for i in 0..self.l - 1 {
                if ((s >> i) & 1) != ((s >> (i + 1)) & 1) {
                    v.push(Run {
                        start: s ^ (0b11 << i),
                        len: 1,
                    });
                }
            }
        }
        v
    }
    fn row(&self, s: u64, at: &dyn Fn(u64) -> c64) -> c64 {
        let mut acc = c64::new(0.0, 0.0);
        let xs = at(s);
        for i in 0..self.l - 1 {
            if ((s >> i) & 1) == ((s >> (i + 1)) & 1) {
                acc += xs * (0.25 * self.j * self.delta);
            } else {
                acc -= xs * (0.25 * self.j * self.delta);
                acc += at(s ^ (0b11 << i)) * (0.5 * self.j);
            }
        }
        acc
    }
}

/// `A = -kappa Laplace_h` on an `nx x ny` interior grid of the unit square (zero boundary values), row-major.
#[derive(Clone, Copy, Debug)]
pub struct Heat {
    /// grid points in x
    pub nx: u64,
    /// grid points in y
    pub ny: u64,
    /// diffusivity
    pub kappa: f64,
}

impl Stencil for Heat {
    fn n(&self) -> u64 {
        self.nx * self.ny
    }
    fn runs_of(&self, rows: Range<u64>) -> Vec<Run> {
        let a = rows.start.saturating_sub(self.nx);
        vec![Run {
            start: a,
            len: (rows.end + self.nx - a) as usize,
        }]
    }
    fn row(&self, k: u64, at: &dyn Fn(u64) -> c64) -> c64 {
        let (nx, ny) = (self.nx, self.ny);
        let (ix, iy) = (k % nx, k / nx);
        let cx = self.kappa * ((nx + 1) * (nx + 1)) as f64;
        let cy = self.kappa * ((ny + 1) * (ny + 1)) as f64;
        let mut s = at(k) * (2.0 * (cx + cy));
        if ix > 0 {
            s -= at(k - 1) * cx;
        }
        if ix + 1 < nx {
            s -= at(k + 1) * cx;
        }
        if iy > 0 {
            s -= at(k - nx) * cy;
        }
        if iy + 1 < ny {
            s -= at(k + nx) * cy;
        }
        s
    }
}

/// A [`Stencil`] on one process: the serial oracle.
pub struct Serial<S>(pub S);

impl<S: Stencil> DistOperator for Serial<S> {
    fn global_len(&self) -> u64 {
        self.0.n()
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        0..self.global_len()
    }
}

impl<S: Stencil> HermitianOperator for Serial<S> {
    type Error = std::convert::Infallible;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
        let at = |r: u64| x[r as usize];
        for (r, yr) in y.iter_mut().enumerate() {
            *yr = self.0.row(r as u64, &at);
        }
        Ok(())
    }
}

/// A [`Stencil`] distributed over a team: this PE's rows of the [`Partition`], ghost rows through a [`Halo`].
pub struct Distributed<S> {
    /// the operator
    pub s: S,
    /// the halo (complex rows: `f64`, width 2)
    pub halo: Halo<f64>,
}

impl<S: Stencil> Distributed<S> {
    /// **Collective** (every PE of `team` calls it or none). `part_rows` rows per halo part (0: one part).
    pub fn new(
        team: &Arc<LamellarTeam>,
        s: S,
        part: Partition,
        part_rows: usize,
        opts: HaloOpts,
    ) -> Result<Self, DistError> {
        let me = team.team_pe_id().map_err(|_| DistError::NotInTeam)?;
        // a local plan error must not skip the collective allocation: build an empty plan instead and report after
        let plan = HaloPlan::build(&part, me, part_rows, 4, |r| s.runs_of(r));
        let (plan, err) = match plan {
            Ok(p) => (p, None),
            Err(e) => (
                HaloPlan::build(&Partition::equal(0, part.np())?, me, 0, 0, |_| Vec::new())?,
                Some(e),
            ),
        };
        let halo = Halo::new_c64(team, part, plan, opts)?;
        match err {
            Some(e) => Err(e),
            None => Ok(Self { s, halo }),
        }
    }

    /// This PE's rows.
    pub fn rows(&self) -> Range<u64> {
        self.halo.local_rows()
    }
}

fn dist_apply<S: Stencil>(d: &mut Distributed<S>, x: &[c64], y: &mut [c64]) -> Result<(), OpError> {
    let lo = d.halo.local_rows().start;
    let s = &d.s;
    let r = d.halo.with_published_c64(x, |p| -> Result<(), DistError> {
        for pi in 0..p.parts() {
            let v = p.fetch_part(pi)?;
            let at = |r: u64| v.at(r);
            for r in v.rows() {
                y[(r - lo) as usize] = s.row(r, &at);
            }
        }
        Ok(())
    })?;
    Ok(r?)
}

impl<S: Stencil> DistOperator for Distributed<S> {
    fn global_len(&self) -> u64 {
        self.halo.partition().n()
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        self.halo.local_rows()
    }
}

impl<S: Stencil> HermitianOperator for Distributed<S> {
    type Error = OpError;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), OpError> {
        dist_apply(self, x, y)
    }
}

/// Wraps a distributed operator; product number `at` (1-based) fails on PE `pe`, after the halo exchange (the
/// all-or-none rule for a PE-local failure): the propagator's error agreement must make every PE return.
pub struct FailAt<S> {
    /// the operator
    pub inner: Distributed<S>,
    /// the failing PE
    pub pe: usize,
    /// the failing product
    pub at: usize,
    /// this PE
    pub me: usize,
    /// products so far
    pub count: usize,
}

impl<S: Stencil> DistOperator for FailAt<S> {
    fn global_len(&self) -> u64 {
        self.inner.global_len()
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        self.inner.local_range()
    }
}

impl<S: Stencil> HermitianOperator for FailAt<S> {
    type Error = OpError;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), OpError> {
        self.count += 1;
        dist_apply(&mut self.inner, x, y)?;
        if self.me == self.pe && self.count == self.at {
            return Err(OpError::Injected);
        }
        Ok(())
    }
}

/// FNV-1a over the bit patterns: a digest to compare runs across backends and processes.
pub fn digest(v: &[c64]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for z in v {
        for w in [z.re.to_bits(), z.im.to_bits()] {
            for b in w.to_le_bytes() {
                h = (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    }
    h
}

/// FNV-1a of words.
pub fn digest_u64(v: &[u64]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for w in v {
        for b in w.to_le_bytes() {
            h = (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// splitmix64 of `x`.
pub fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// A deterministic test value of wide dynamic range for element `i` of PE `p` (sign, mantissa and a binary exponent
/// in `[-40, 40]`), so that the order of additions changes the rounded sum.
pub fn val(seed: u64, p: usize, i: usize) -> f64 {
    let h = mix(seed ^ mix(p as u64 ^ mix(i as u64)));
    let m = (h >> 11) as f64 / (1u64 << 53) as f64 + 0.5;
    let e = ((h & 0xff) % 81) as i32 - 40;
    let s = if h & 0x100 != 0 { -1.0 } else { 1.0 };
    s * m * 2f64.powi(e)
}

/// The maximum absolute difference.
pub fn max_diff(a: &[c64], b: &[c64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| (x - y).norm()).fold(
        if a.len() == b.len() {
            0.0
        } else {
            f64::INFINITY
        },
        f64::max,
    )
}

/// The Rust code blocks of the crate README, compiled (and the serial ones run) as doctests of this package, which has
/// the `lamellar` and `modp` features and a Lamellar launcher.
#[cfg(doctest)]
#[doc = include_str!("../../README.md")]
pub struct ReadmeDoctests;
