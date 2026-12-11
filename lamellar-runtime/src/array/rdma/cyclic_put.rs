//! Staging of cyclic put shards in per-PE byte buffers without forming `T` references over byte storage.

/// Copies `value` into element slot `slot` of a per-PE byte staging buffer.
///
/// The buffer is plain `Vec<u8>` storage: it has no alignment guarantee for `T` and its zeroed contents are
/// not necessarily a valid `T`, so no `&T`/`&mut [T]` may ever be created over it. The value's object bytes
/// (including any padding, exactly as the Block and per-PE put paths transfer them) are written unaligned.
///
/// # Panics
/// Panics if slot `slot` does not lie entirely inside `bytes`.
pub(crate) fn write_slot<T: Copy>(bytes: &mut [u8], slot: usize, value: T) {
    let size = std::mem::size_of::<T>();
    let start = slot
        .checked_mul(size)
        .expect("cyclic put slot offset overflow");
    let end = start
        .checked_add(size)
        .expect("cyclic put slot offset overflow");
    assert!(
        end <= bytes.len(),
        "cyclic put slot {slot} is outside the staging buffer"
    );
    // SAFETY: `start < end <= bytes.len()` (checked above), so the offset stays inside `bytes`.
    let dst = unsafe { bytes.as_mut_ptr().add(start) };
    // SAFETY: `start..end` was checked to lie inside `bytes`, which is exclusively borrowed here, so the
    // destination is valid for a write of `size_of::<T>()` bytes. `write_unaligned` has no alignment
    // requirement and never reads or drops the previous bytes; `T: Copy` means no ownership is duplicated.
    unsafe { dst.cast::<T>().write_unaligned(value) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU64;

    #[derive(Copy, Clone, Debug, PartialEq)]
    #[repr(C, align(32))]
    struct OverAligned {
        small: u8,
        nonzero: NonZeroU64,
    }

    /// Mirrors the production cyclic staging loop and compares it with a safe typed reference.
    fn check<T: Copy + PartialEq + std::fmt::Debug>(make: impl Fn(usize) -> T) {
        let size = std::mem::size_of::<T>();
        for pes in 1..=6 {
            for start in 0..2 * pes {
                for len in 0..=3 * pes + 1 {
                    let input: Vec<T> = (0..len).map(&make).collect();
                    let mut reference: Vec<Vec<T>> = vec![Vec::new(); pes];
                    for (buf_index, value) in input.iter().enumerate() {
                        reference[(start + buf_index) % pes].push(*value);
                    }
                    // one extra leading byte so the element storage is deliberately misaligned for `T`
                    let mut staged: Vec<Vec<u8>> = reference
                        .iter()
                        .map(|shard| vec![0u8; 1 + shard.len() * size])
                        .collect();
                    for (buf_index, value) in input.iter().enumerate() {
                        let pe = (start + buf_index) % pes;
                        write_slot(&mut staged[pe][1..], buf_index / pes, *value);
                    }
                    for (pe, shard) in reference.iter().enumerate() {
                        for (slot, want) in shard.iter().enumerate() {
                            // SAFETY: every slot of this shard was written with a valid `T` above and
                            // `1 + slot * size .. 1 + (slot + 1) * size` lies inside the staging buffer.
                            let got = unsafe {
                                staged[pe]
                                    .as_ptr()
                                    .add(1 + slot * size)
                                    .cast::<T>()
                                    .read_unaligned()
                            };
                            assert_eq!(got, *want);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn over_aligned_nonzero_values_match_safe_reference() {
        check(|i| OverAligned {
            small: (i + 1) as u8,
            nonzero: NonZeroU64::new(0x0102_0304_0506_0708 + i as u64).unwrap(),
        });
    }

    #[test]
    fn nonzero_and_wide_primitives_match_safe_reference() {
        check(|i| NonZeroU64::new(0x1122_3344_5566_7788 + i as u64).unwrap());
        check(|i| 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10u128 + i as u128);
    }

    #[test]
    #[should_panic(expected = "outside the staging buffer")]
    fn slot_past_the_buffer_is_rejected() {
        let mut bytes = vec![0u8; 16];
        write_slot(&mut bytes, 2, 7u64);
    }
}
