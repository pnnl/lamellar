//! Collectives built on [`Comm::allreduce_u64`] and [`Comm::allreduce_sum`]: the f32 minimum / maximum all-reduce and
//! the variable-length all-gather. They are the provided methods of [`Comm`], so every communicator has them; a
//! communicator with a faster transport may override them, with the same results.

use super::{Comm, CommError, ReduceOp, allgather_u64};

/// The order-preserving key of an f32: `key(a) < key(b)` exactly when `a.total_cmp(&b)` is `Less` (IEEE 754
/// totalOrder: -NaN < -inf < ... < -0 < +0 < ... < +inf < +NaN, payloads ordered by bits).
#[inline]
pub(crate) fn f32_key(x: f32) -> u64 {
    let b = x.to_bits();
    u64::from(if b & 0x8000_0000 != 0 {
        !b
    } else {
        b | 0x8000_0000
    })
}

/// The inverse of [`f32_key`] (for keys of at most 32 bits).
#[inline]
pub(crate) fn f32_from_key(k: u64) -> f32 {
    let k = k as u32;
    f32::from_bits(if k & 0x8000_0000 != 0 {
        k & 0x7fff_ffff
    } else {
        !k
    })
}

/// [`Comm::allreduce_max_f32`] (`min == false`) and [`Comm::allreduce_min_f32`] (`min == true`): one
/// [`Comm::allreduce_u64`] with [`ReduceOp::Max`] of the keys (complemented for the minimum).
pub(crate) fn minmax_f32<C: Comm + ?Sized>(
    comm: &mut C,
    buf: &mut [f32],
    min: bool,
) -> Result<(), CommError> {
    let flip = if min { 0xffff_ffffu64 } else { 0 };
    let mut keys: Vec<u64> = buf.iter().map(|&x| f32_key(x) ^ flip).collect();
    comm.allreduce_u64(&mut keys, ReduceOp::Max)?;
    for (x, k) in buf.iter_mut().zip(keys) {
        *x = f32_from_key(k ^ flip);
    }
    Ok(())
}

/// The result of [`Comm::allgatherv_u64`]: every PE's words, in rank order, back to back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllGatherV {
    /// the words of rank 0, then rank 1, ...
    pub data: Vec<u64>,
    /// `size() + 1` offsets: rank `p`'s words are `data[offsets[p]..offsets[p + 1]]`
    pub offsets: Vec<usize>,
}

impl AllGatherV {
    /// Rank `p`'s words (empty if `p` is out of range).
    pub fn part(&self, p: usize) -> &[u64] {
        match (self.offsets.get(p), self.offsets.get(p + 1)) {
            (Some(&a), Some(&b)) => &self.data[a..b],
            _ => &[],
        }
    }

    /// Number of ranks.
    pub fn parts(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }
}

/// [`Comm::allgatherv_u64`]: the lengths by one all-gather of one word per PE, then the words, each PE's at its
/// offset, by one all-reduce of `4 * total` limbs (exact for any u64; no reduction happens, each slot has one
/// contributor). Every PE gets the same result.
pub(crate) fn allgatherv_u64<C: Comm + ?Sized>(
    comm: &mut C,
    mine: &[u64],
) -> Result<AllGatherV, CommError> {
    let lens = allgather_u64(comm, &[mine.len() as u64])?;
    let mut offsets = Vec::with_capacity(lens.len() + 1);
    let mut total = 0usize;
    offsets.push(0);
    for &l in &lens {
        // the same lengths on every PE, so the same error on every PE
        total = usize::try_from(l)
            .ok()
            .and_then(|l| total.checked_add(l))
            .filter(|t| t.checked_mul(4).is_some())
            .ok_or(CommError::InvalidArgument(
                "allgatherv_u64: total length overflows",
            ))?;
        offsets.push(total);
    }
    if total == 0 {
        return Ok(AllGatherV {
            data: Vec::new(),
            offsets,
        });
    }
    let me = comm.rank();
    let mut buf = vec![0.0f64; 4 * total];
    for (i, &w) in mine.iter().enumerate() {
        let at = 4 * (offsets[me] + i);
        buf[at..at + 4].copy_from_slice(&super::limbs(w));
    }
    comm.allreduce_sum(&mut buf)?;
    let data = buf
        .as_chunks::<4>()
        .0
        .iter()
        .map(|l| {
            (super::exact_u128(l[0])
                | (super::exact_u128(l[1]) << 16)
                | (super::exact_u128(l[2]) << 32)
                | (super::exact_u128(l[3]) << 48)) as u64
        })
        .collect();
    Ok(AllGatherV { data, offsets })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comm::SerialComm;

    const SAMPLES: [f32; 12] = [
        f32::NEG_INFINITY,
        -1.5,
        -f32::MIN_POSITIVE,
        -0.0,
        0.0,
        f32::MIN_POSITIVE / 4.0,
        1.0,
        f32::MAX,
        f32::INFINITY,
        f32::NAN,
        -f32::NAN,
        f32::from_bits(0x7fc0_0001),
    ];

    #[test]
    fn key_is_total_order() {
        for &a in &SAMPLES {
            assert_eq!(f32_from_key(f32_key(a)).to_bits(), a.to_bits());
            for &b in &SAMPLES {
                assert_eq!(f32_key(a).cmp(&f32_key(b)), a.total_cmp(&b), "{a} {b}");
                let fa = f32_key(a) ^ 0xffff_ffff;
                assert_eq!(f32_from_key(fa ^ 0xffff_ffff).to_bits(), a.to_bits());
            }
        }
    }

    #[test]
    fn serial_collectives() {
        let mut c = SerialComm;
        let mut v = SAMPLES.to_vec();
        c.allreduce_max_f32(&mut v).unwrap();
        assert!(
            v.iter()
                .zip(SAMPLES)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
        c.allreduce_min_f32(&mut v).unwrap();
        assert!(
            v.iter()
                .zip(SAMPLES)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
        let g = c.allgatherv_u64(&[1, u64::MAX, 3]).unwrap();
        assert_eq!(g.data, vec![1, u64::MAX, 3]);
        assert_eq!(
            (g.parts(), g.part(0), g.part(1)),
            (1, &[1, u64::MAX, 3][..], &[][..])
        );
        let e = c.allgatherv_u64(&[]).unwrap();
        assert_eq!((e.data.len(), e.offsets.clone()), (0, vec![0, 0]));
    }
}
