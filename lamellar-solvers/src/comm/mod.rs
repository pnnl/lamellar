//! Sums over the PEs of a team, barriers, and the collective agreement helpers built on them.
//!
//! [`Comm`] is the only communication the numerical modules need. [`SerialComm`] is the one-process case;
//! `TeamComm` (feature `lamellar`) is a Lamellar team with a fixed-order all-reduce.
//!
//! # The reduction order
//!
//! [`Comm::allreduce_sum`] must give **bitwise identical** results on every PE (the library's control decisions
//! depend on reduced values, so a last-bit difference between PEs would send them down different branches and leave
//! them in mismatched collectives). `TeamComm` also fixes the summation order: element `i` of the result is the
//! left fold, in PE order, of the PEs' contributions,
//!
//! ```text
//! r[i] = ((x_0[i] + x_1[i]) + x_2[i]) + ... + x_{P-1}[i]
//! ```
//!
//! independently of the buffer length, of the Lamellar backend and of the network. A serial left fold in the same
//! order is the test oracle.

// unsafe is allowed only in the `team` submodule (crate-level `deny(unsafe_code)`).

pub mod profile;
#[cfg(feature = "lamellar")]
mod team;
#[cfg(feature = "lamellar")]
pub use team::{
    ALLGATHER_MAX, CommOpts, CommStats, DEFAULT_FLAG_TIMEOUT_S, NODE_AWARE_HOSTS, NODE_AWARE_SMALL,
    NodeAware, TREE_MAX, TeamComm, TreeSync,
};

/// Errors of a [`Comm`] and of the agreement helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommError {
    /// This process is not a member of the team.
    NotInTeam,
    /// [`check_agreement`]: value number `index` differs between PEs.
    Disagreement {
        /// position in the slice passed to [`check_agreement`]
        index: usize,
    },
    /// A buffer longer than the communicator supports, or another argument error.
    InvalidArgument(&'static str),
    /// The runtime could not complete an operation (for example a transfer buffer that was still referenced).
    Runtime(&'static str),
    /// The communicator does not implement this operation (returned on every PE, before any collective call).
    Unsupported(&'static str),
}

/// The element-wise operation of [`Comm::allreduce_u64`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReduceOp {
    /// wrapping sum (exact as long as the true sum is below 2^64)
    Sum,
    /// maximum
    Max,
    /// bitwise or
    Or,
}

impl ReduceOp {
    /// Apply the operation to two values.
    pub fn apply(self, a: u64, b: u64) -> u64 {
        match self {
            ReduceOp::Sum => a.wrapping_add(b),
            ReduceOp::Max => a.max(b),
            ReduceOp::Or => a | b,
        }
    }
}

impl std::fmt::Display for CommError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommError::NotInTeam => write!(f, "this PE is not a member of the team"),
            CommError::Disagreement { index } => {
                write!(f, "value {index} differs between PEs (check_agreement)")
            }
            CommError::InvalidArgument(s) => write!(f, "invalid argument: {s}"),
            CommError::Runtime(s) => write!(f, "runtime error: {s}"),
            CommError::Unsupported(s) => write!(f, "not supported by this communicator: {s}"),
        }
    }
}

impl std::error::Error for CommError {}

/// Sum over the PEs of a team, and a barrier.
///
/// Every method is **collective**: all PEs of the team call it or none does, in the same order, with the same buffer
/// length. On one PE, calls come from one thread at a time.
pub trait Comm {
    /// This PE's index in the team, `0..size()`.
    fn rank(&self) -> usize;
    /// Number of PEs in the team.
    fn size(&self) -> usize;
    /// In-place element-wise sum over all PEs.
    ///
    /// Postcondition: `buf` is bitwise identical on every PE. Implementations should also make the summation order
    /// independent of anything but the team size (as `TeamComm` does), so that results are reproducible.
    fn allreduce_sum(&mut self, buf: &mut [f64]) -> Result<(), CommError>;
    /// Wait until every PE of the team has called `barrier`.
    fn barrier(&mut self) -> Result<(), CommError>;
    /// In-place element-wise reduction of integers over all PEs with `op`, in PE order (for `Sum` with wrapping, the
    /// order does not matter: integer results are exact and independent of the backend). Postcondition: `buf` is
    /// identical on every PE.
    ///
    /// `TeamComm` implements it on the same transport as [`Comm::allreduce_sum`]. The default returns
    /// [`CommError::Unsupported`] on every PE without any collective call (so the all-or-none rule holds).
    fn allreduce_u64(&mut self, buf: &mut [u64], op: ReduceOp) -> Result<(), CommError> {
        let _ = (buf, op);
        Err(CommError::Unsupported("allreduce_u64"))
    }
    /// **Collective** over this communicator (every PE calls it, with the same `members`): a communicator over the
    /// PEs `members` (ranks of this communicator, strictly increasing), with rank `i` for `members[i]`. Returns
    /// `Some` on the members and `None` on every other PE. The new communicator's collectives involve only the
    /// members; it must be dropped before this one's team.
    ///
    /// [`check_members`] states the argument rules (`InvalidArgument` on every PE otherwise, before any collective
    /// call). `TeamComm` implements it with a Lamellar sub-team; the default returns [`CommError::Unsupported`] on
    /// every PE without any collective call.
    fn split(&mut self, members: &[u32]) -> Result<Option<Box<dyn Comm + Send>>, CommError> {
        let _ = members;
        Err(CommError::Unsupported("split"))
    }
    /// In-place element-wise maximum of f32 values over all PEs, in the IEEE 754 totalOrder (`f32::total_cmp`:
    /// `-0 < +0`, a positive NaN above `+inf`, a negative NaN below `-inf`). Postcondition: `buf` is bitwise
    /// identical on every PE and equal to the left fold in PE order with that maximum (which does not depend on the
    /// order). The provided method is one [`Comm::allreduce_u64`] with [`ReduceOp::Max`] of order-preserving keys,
    /// so it returns [`CommError::Unsupported`] (on every PE) on a communicator without `allreduce_u64`.
    fn allreduce_max_f32(&mut self, buf: &mut [f32]) -> Result<(), CommError> {
        collectives::minmax_f32(self, buf, false)
    }
    /// [`Comm::allreduce_max_f32`] with the minimum in the same order.
    fn allreduce_min_f32(&mut self, buf: &mut [f32]) -> Result<(), CommError> {
        collectives::minmax_f32(self, buf, true)
    }
    /// Variable-length all-gather: every PE passes its own number of words (zero allowed) and gets every PE's words
    /// in rank order with their offsets ([`AllGatherV`]), identical on every PE and exact for any u64 (floats as
    /// `to_bits`). The provided method costs one all-gather of the lengths and one [`Comm::allreduce_sum`] of
    /// `4 * total` values, so it suits gathers of modest size (setup data, counts, small tables).
    fn allgatherv_u64(&mut self, mine: &[u64]) -> Result<AllGatherV, CommError> {
        collectives::allgatherv_u64(self, mine)
    }
}

/// The argument rules of [`Comm::split`]: `members` non-empty, strictly increasing, every entry below `size`.
pub fn check_members(members: &[u32], size: usize) -> Result<(), CommError> {
    if members.is_empty()
        || members.windows(2).any(|w| w[0] >= w[1])
        || members.last().is_some_and(|&l| l as usize >= size)
    {
        return Err(CommError::InvalidArgument(
            "split members must be non-empty, strictly increasing ranks of the communicator",
        ));
    }
    Ok(())
}

/// The one-process communicator: the whole vector is local, the all-reduce is the identity, the barrier a no-op.
#[derive(Clone, Copy, Debug, Default)]
pub struct SerialComm;

impl Comm for SerialComm {
    fn rank(&self) -> usize {
        0
    }
    fn size(&self) -> usize {
        1
    }
    fn allreduce_sum(&mut self, _buf: &mut [f64]) -> Result<(), CommError> {
        Ok(())
    }
    fn barrier(&mut self) -> Result<(), CommError> {
        Ok(())
    }
    fn allreduce_u64(&mut self, _buf: &mut [u64], _op: ReduceOp) -> Result<(), CommError> {
        Ok(())
    }
    fn split(&mut self, members: &[u32]) -> Result<Option<Box<dyn Comm + Send>>, CommError> {
        check_members(members, 1)?;
        Ok(Some(Box::new(SerialComm)))
    }
}

impl<C: Comm + ?Sized> Comm for &mut C {
    fn rank(&self) -> usize {
        (**self).rank()
    }
    fn size(&self) -> usize {
        (**self).size()
    }
    fn allreduce_sum(&mut self, buf: &mut [f64]) -> Result<(), CommError> {
        (**self).allreduce_sum(buf)
    }
    fn barrier(&mut self) -> Result<(), CommError> {
        (**self).barrier()
    }
    fn allreduce_u64(&mut self, buf: &mut [u64], op: ReduceOp) -> Result<(), CommError> {
        (**self).allreduce_u64(buf, op)
    }
    fn split(&mut self, members: &[u32]) -> Result<Option<Box<dyn Comm + Send>>, CommError> {
        (**self).split(members)
    }
    fn allreduce_max_f32(&mut self, buf: &mut [f32]) -> Result<(), CommError> {
        (**self).allreduce_max_f32(buf)
    }
    fn allreduce_min_f32(&mut self, buf: &mut [f32]) -> Result<(), CommError> {
        (**self).allreduce_min_f32(buf)
    }
    fn allgatherv_u64(&mut self, mine: &[u64]) -> Result<AllGatherV, CommError> {
        (**self).allgatherv_u64(mine)
    }
}

/// The serial oracle of [`Comm::allreduce_u64`]: the left fold with `op` of `parts` (one slice per PE, in PE order).
pub fn left_fold_u64(parts: &[&[u64]], op: ReduceOp) -> Option<Vec<u64>> {
    let (first, rest) = parts.split_first()?;
    let mut acc = first.to_vec();
    for p in rest {
        if p.len() != acc.len() {
            return None;
        }
        for (a, b) in acc.iter_mut().zip(p.iter()) {
            *a = op.apply(*a, *b);
        }
    }
    Some(acc)
}

/// The serial oracle of `TeamComm`'s order: the left fold of `parts` (one slice per PE, in PE order).
///
/// Returns `None` if `parts` is empty or the slices differ in length.
pub fn left_fold(parts: &[&[f64]]) -> Option<Vec<f64>> {
    let (first, rest) = parts.split_first()?;
    let mut acc = first.to_vec();
    for p in rest {
        if p.len() != acc.len() {
            return None;
        }
        for (a, b) in acc.iter_mut().zip(p.iter()) {
            *a += *b;
        }
    }
    Some(acc)
}

/// **Collective** (all PEs call it or none): has any PE failed? One all-reduce of a flag; the answer is the same on every PE.
pub fn any_failed<C: Comm + ?Sized>(comm: &mut C, failed: bool) -> Result<bool, CommError> {
    let mut b = [if failed { 1.0 } else { 0.0 }];
    comm.allreduce_sum(&mut b)?;
    Ok(b[0] > 0.5)
}

/// **Collective** (all PEs call it or none): which of `flags.len()` conditions hold on at least one PE (one all-reduce). Used to agree on the
/// kind of an error.
pub fn any_of<C: Comm + ?Sized>(comm: &mut C, flags: &[bool]) -> Result<Vec<bool>, CommError> {
    let mut b: Vec<f64> = flags.iter().map(|&f| if f { 1.0 } else { 0.0 }).collect();
    comm.allreduce_sum(&mut b)?;
    Ok(b.iter().map(|&x| x > 0.5).collect())
}

/// 16-bit limbs of a u64, as exact f64 values.
fn limbs(v: u64) -> [f64; 4] {
    [
        (v & 0xffff) as f64,
        ((v >> 16) & 0xffff) as f64,
        ((v >> 32) & 0xffff) as f64,
        (v >> 48) as f64,
    ]
}

/// A non-negative integer-valued f64 below 2^53 as an integer. All callers pass exact sums of small integers.
fn exact_u128(x: f64) -> u128 {
    if x.is_finite() && x >= 0.0 {
        // exact: x is an integer below 2^53 (sums of at most 2^21 limbs or squared limbs)
        x as u128
    } else {
        u128::MAX
    }
}

/// **Collective** (all PEs call it or none, each with `k` words, the same `k` everywhere): every PE's words in rank
/// order (`size() * k` values), exact for any u64 (16-bit limbs in one all-reduce of `4 k size()` values).
pub(crate) fn allgather_u64<C: Comm + ?Sized>(
    comm: &mut C,
    mine: &[u64],
) -> Result<Vec<u64>, CommError> {
    let (me, np, k) = (comm.rank(), comm.size(), mine.len());
    let mut buf = vec![0.0f64; 4 * k * np];
    for (i, &w) in mine.iter().enumerate() {
        buf[4 * (me * k + i)..4 * (me * k + i) + 4].copy_from_slice(&limbs(w));
    }
    comm.allreduce_sum(&mut buf)?;
    Ok(buf
        .as_chunks::<4>()
        .0
        .iter()
        .map(|l| {
            let v = exact_u128(l[0])
                | (exact_u128(l[1]) << 16)
                | (exact_u128(l[2]) << 32)
                | (exact_u128(l[3]) << 48);
            v as u64
        })
        .collect())
}

/// **Collective** (all PEs call it or none): `value` as given on PE `root` (the other PEs' arguments are ignored). One all-reduce of four
/// values; exact for any u64. Returns `InvalidArgument` (on every PE) if `root >= size()`.
pub fn broadcast_u64<C: Comm + ?Sized>(
    comm: &mut C,
    root: usize,
    value: u64,
) -> Result<u64, CommError> {
    if root >= comm.size() {
        return Err(CommError::InvalidArgument("broadcast root out of range"));
    }
    let mut b = if comm.rank() == root {
        limbs(value)
    } else {
        [0.0; 4]
    };
    comm.allreduce_sum(&mut b)?;
    let mut v = 0u64;
    for (k, x) in b.iter().enumerate() {
        // each limb is an integer in 0..2^16 (only the root contributed)
        let l = exact_u128(*x).min(0xffff) as u64;
        v |= l << (16 * k);
    }
    Ok(v)
}

/// **Collective** (all PEs call it or none): check that every PE passed the same `values` (bit patterns; use `f64::to_bits` for floats).
///
/// One all-reduce of `8 * values.len()` doubles: per 16-bit limb the sum and the sum of squares, which are exact
/// integers for up to 2^21 PEs. All PEs agree on a limb exactly when `sum^2 == P * sum_of_squares`. Since the reduced
/// values are identical on every PE, every PE returns the same answer: `Ok(())`, or
/// `Err(CommError::Disagreement { index })` with the first differing value. Every PE must pass a slice of the same
/// length.
pub fn check_agreement<C: Comm + ?Sized>(comm: &mut C, values: &[u64]) -> Result<(), CommError> {
    if comm.size() <= 1 || values.is_empty() {
        return Ok(());
    }
    if comm.size() >= 1 << 21 {
        return Err(CommError::InvalidArgument(
            "check_agreement supports up to 2^21 PEs",
        ));
    }
    let mut b = Vec::with_capacity(8 * values.len());
    for &v in values {
        for l in limbs(v) {
            b.push(l);
            b.push(l * l);
        }
    }
    comm.allreduce_sum(&mut b)?;
    let p = comm.size() as u128;
    for (i, ch) in b.as_chunks::<8>().0.iter().enumerate() {
        for pair in ch.as_chunks::<2>().0 {
            let (s, q) = (exact_u128(pair[0]), exact_u128(pair[1]));
            if s == u128::MAX || q == u128::MAX || s * s != p * q {
                return Err(CommError::Disagreement { index: i });
            }
        }
    }
    Ok(())
}

mod collectives;
pub use collectives::AllGatherV;

#[cfg(test)]
mod tests {
    use super::*;

    /// A simulated team of P PEs inside one process, for testing the helpers: each "PE" is driven in turn by a
    /// closure, and the reduction is the serial left fold of what they passed.
    fn simulate<F: Fn(usize, &mut Vec<f64>)>(np: usize, f: F) -> Vec<f64> {
        let parts: Vec<Vec<f64>> = (0..np)
            .map(|p| {
                let mut v = Vec::new();
                f(p, &mut v);
                v
            })
            .collect();
        let refs: Vec<&[f64]> = parts.iter().map(|v| v.as_slice()).collect();
        left_fold(&refs).unwrap()
    }

    #[test]
    fn left_fold_order() {
        let a = [1e16, 1.0];
        let b = [1.0, 1e16];
        let c = [-1e16, -1e16];
        let r = left_fold(&[&a, &b, &c]).unwrap();
        assert_eq!(r[0], ((1e16 + 1.0) + -1e16));
        assert_eq!(r[1], ((1.0 + 1e16) + -1e16));
        assert!(left_fold(&[]).is_none());
        assert!(left_fold(&[&a[..], &a[..1]]).is_none());
    }

    #[test]
    fn agreement_limbs() {
        // equal values: sum^2 == P * sumsq for every limb
        for &v in &[0u64, 1, u64::MAX, 0x1234_5678_9abc_def0] {
            let r = simulate(5, |_, b| {
                for l in limbs(v) {
                    b.push(l);
                    b.push(l * l);
                }
            });
            for pair in r.as_chunks::<2>().0 {
                let (s, q) = (exact_u128(pair[0]), exact_u128(pair[1]));
                assert_eq!(s * s, 5 * q);
            }
        }
        // one PE differs in one bit
        let r = simulate(4, |p, b| {
            let v = if p == 2 { 1u64 << 40 } else { 0 };
            for l in limbs(v) {
                b.push(l);
                b.push(l * l);
            }
        });
        let bad = r
            .as_chunks::<2>()
            .0
            .iter()
            .any(|pair| exact_u128(pair[0]).pow(2) != 4 * exact_u128(pair[1]));
        assert!(bad);
    }

    #[test]
    fn serial_comm_helpers() {
        let mut c = SerialComm;
        assert!(!any_failed(&mut c, false).unwrap());
        assert!(any_failed(&mut c, true).unwrap());
        assert_eq!(broadcast_u64(&mut c, 0, u64::MAX).unwrap(), u64::MAX);
        assert_eq!(
            broadcast_u64(&mut c, 1, 3),
            Err(CommError::InvalidArgument("broadcast root out of range"))
        );
        check_agreement(&mut c, &[1, 2, 3]).unwrap();
        assert_eq!(any_of(&mut c, &[true, false]).unwrap(), vec![true, false]);
        let sub = c.split(&[0]).unwrap().unwrap();
        assert_eq!((sub.rank(), sub.size()), (0, 1));
        assert!(c.split(&[]).is_err() && c.split(&[1]).is_err());
        assert!(check_members(&[0, 2, 1], 4).is_err() && check_members(&[0, 2, 3], 4).is_ok());
    }
}
