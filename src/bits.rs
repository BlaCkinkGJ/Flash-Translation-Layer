//! Bitmap helpers used by the FTL and the device layer.
//!
//! The Rust port fixes two C bugs: `find_first_*_bit` stays in `[idx, size)`,
//! where C can return a position `>= size`, and honours an `idx` that is not a
//! multiple of 64, where C can return a position `< idx`.

/// Sentinel returned when no matching bit is found.
pub const BITS_NOT_FOUND: u64 = u64::MAX;

/// Number of bits packed in one `u64` bucket.
pub const BITS_PER_UINT64: usize = 64;

/// Set the bit at `index` (a bit position, not a bucket position).
///
/// The caller must ensure `index / BITS_PER_UINT64` is in range for `bits`.
pub fn set_bit(bits: &mut [u64], index: u64) {
    bits[index as usize / BITS_PER_UINT64] |= 1u64 << (index % BITS_PER_UINT64 as u64) as u32;
}

/// Returns `true` if the bit at `index` is set.
#[must_use]
pub fn get_bit(bits: &[u64], index: u64) -> bool {
    (bits[index as usize / BITS_PER_UINT64] & (1u64 << (index % BITS_PER_UINT64 as u64) as u32)) > 0
}

/// Clear the bit at `index`.
pub fn reset_bit(bits: &mut [u64], index: u64) {
    bits[index as usize / BITS_PER_UINT64] &= !(1u64 << (index % BITS_PER_UINT64 as u64) as u32);
}

/// First bit equal to `want` at or after `idx`, within `[idx, size)`, or
/// `BITS_NOT_FOUND` when none exists. `bits` must hold at least
/// `size.div_ceil(BITS_PER_UINT64 as u64)` elements (C's `BITS_TO_UINT64_ALIGN`
/// macro covers this).
fn find_first_bit_matching(bits: &[u64], size: u64, idx: u64, want: bool) -> u64 {
    if idx >= size {
        return BITS_NOT_FOUND;
    }
    let first_bucket = idx as usize / BITS_PER_UINT64;
    let end_bucket = size.div_ceil(BITS_PER_UINT64 as u64) as usize;
    (first_bucket..end_bucket)
        .find_map(|bucket_idx| {
            let bucket = bits[bucket_idx];
            // Mask off bits below `idx` so the result is never `< idx`.
            let lo = if bucket_idx == first_bucket {
                (idx % BITS_PER_UINT64 as u64) as u32
            } else {
                0
            };
            let mask = if lo == 0 { u64::MAX } else { u64::MAX << lo };
            let probe = if want {
                bucket & mask
            } else {
                (!bucket) & mask
            };
            let pos = (bucket_idx as u64) * BITS_PER_UINT64 as u64 + probe.trailing_zeros() as u64;
            (probe != 0 && pos < size).then_some(pos)
        })
        .unwrap_or(BITS_NOT_FOUND)
}

/// First `1` bit at or after `idx`. Returns `BITS_NOT_FOUND` when none, and
/// never a position `>= size` (C's inline can). `bits` must hold
/// `size.div_ceil(BITS_PER_UINT64 as u64)` elements.
#[must_use]
pub fn find_first_one_bit(bits: &[u64], size: u64, idx: u64) -> u64 {
    find_first_bit_matching(bits, size, idx, true)
}

/// First `0` bit at or after `idx`. Returns `BITS_NOT_FOUND` when none, and
/// never a position `>= size` (C's inline can). `bits` must hold
/// `size.div_ceil(BITS_PER_UINT64 as u64)` elements.
#[must_use]
pub fn find_first_zero_bit(bits: &[u64], size: u64, idx: u64) -> u64 {
    find_first_bit_matching(bits, size, idx, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_reset_bit_round_trip() {
        let mut bits = [0u64; 4];
        for i in 0u64..256 {
            assert!(!get_bit(&bits, i), "bit {i} should start cleared");
            set_bit(&mut bits, i);
            assert!(get_bit(&bits, i), "bit {i} should be set after set_bit");
            reset_bit(&mut bits, i);
            assert!(
                !get_bit(&bits, i),
                "bit {i} should be cleared after reset_bit"
            );
        }
    }

    #[test]
    fn set_bit_does_not_touch_neighbours() {
        let mut bits = [0u64; 2];
        set_bit(&mut bits, 5);
        assert_eq!(bits[0], 1u64 << 5);
        set_bit(&mut bits, 63);
        assert_eq!(bits[0], (1u64 << 5) | (1u64 << 63));
        set_bit(&mut bits, 64);
        assert_eq!(bits[0], (1u64 << 5) | (1u64 << 63));
        assert_eq!(bits[1], 1u64);
    }

    #[test]
    fn reset_bit_does_not_touch_neighbours() {
        let mut bits = [u64::MAX; 2];
        reset_bit(&mut bits, 0);
        reset_bit(&mut bits, 64);
        assert_eq!(bits[0], u64::MAX - 1);
        assert_eq!(bits[1], u64::MAX - 1);
    }

    #[test]
    fn find_first_one_bit_empty_map_returns_not_found() {
        let bits = [0u64; 4];
        assert_eq!(find_first_one_bit(&bits, 256, 0), BITS_NOT_FOUND);
    }

    #[test]
    fn find_first_one_bit_returns_first_set_bit() {
        let mut bits = [0u64; 1];
        set_bit(&mut bits, 3);
        set_bit(&mut bits, 7);
        set_bit(&mut bits, 40);
        assert_eq!(find_first_one_bit(&bits, 64, 0), 3);
    }

    #[test]
    fn find_first_one_bit_respects_unaligned_idx() {
        let mut bits = [0u64; 2];
        set_bit(&mut bits, 3);
        assert_eq!(find_first_one_bit(&bits, 128, 3), 3);
        assert_eq!(find_first_one_bit(&bits, 128, 2), 3);
        assert_eq!(find_first_one_bit(&bits, 128, 4), BITS_NOT_FOUND);
    }

    #[test]
    fn find_first_one_bit_idx_beyond_size() {
        let bits = [u64::MAX; 4];
        assert_eq!(find_first_one_bit(&bits, 256, 256), BITS_NOT_FOUND);
        assert_eq!(find_first_one_bit(&bits, 256, 1000), BITS_NOT_FOUND);
    }

    #[test]
    fn find_first_one_bit_bit_beyond_size_returns_not_found() {
        // A bit set outside [0,size) must not be returned.
        let mut bits = [0u64; 4];
        set_bit(&mut bits, 200);
        assert_eq!(find_first_one_bit(&bits, 100, 0), BITS_NOT_FOUND);
    }

    #[test]
    fn find_first_one_bit_size_zero() {
        let bits: &[u64] = &[];
        assert_eq!(find_first_one_bit(bits, 0, 0), BITS_NOT_FOUND);
    }

    #[test]
    fn find_first_one_bit_bucket_aligned_idx() {
        let bits = [0u64, 1u64];
        assert_eq!(find_first_one_bit(&bits, 128, 64), 64);
        assert_eq!(find_first_one_bit(&bits, 128, 65), BITS_NOT_FOUND);
    }

    #[test]
    fn find_first_one_bit_size_not_multiple_of_64() {
        let bits = [u64::MAX, u64::MAX];
        assert_eq!(find_first_one_bit(&bits, 65, 0), 0);
        assert_eq!(find_first_one_bit(&bits, 63, 0), 0);
        let bits = [u64::MAX, u64::MAX];
        assert_eq!(find_first_zero_bit(&bits, 65, 0), BITS_NOT_FOUND);
    }

    #[test]
    fn find_first_zero_bit_empty_map_returns_zero() {
        let bits = [0u64; 4];
        assert_eq!(find_first_zero_bit(&bits, 256, 0), 0);
    }

    #[test]
    fn find_first_zero_bit_skips_full_buckets() {
        let mut bits = [u64::MAX, u64::MAX];
        reset_bit(&mut bits, 70);
        assert_eq!(find_first_zero_bit(&bits, 128, 0), 70);
    }

    #[test]
    fn find_first_zero_bit_respects_unaligned_idx() {
        let mut bits = [u64::MAX; 2];
        reset_bit(&mut bits, 70);
        assert_eq!(find_first_zero_bit(&bits, 128, 66), 70);
        assert_eq!(find_first_zero_bit(&bits, 128, 70), 70);
        assert_eq!(find_first_zero_bit(&bits, 128, 71), BITS_NOT_FOUND);
    }

    #[test]
    fn find_first_zero_bit_idx_beyond_size() {
        let bits = [0u64; 4];
        assert_eq!(find_first_zero_bit(&bits, 256, 256), BITS_NOT_FOUND);
    }

    #[test]
    fn find_first_zero_bit_bit_beyond_size() {
        let mut bits = [0u64; 4];
        set_bit(&mut bits, 200);
        assert_eq!(find_first_zero_bit(&bits, 100, 0), 0);
    }

    #[test]
    fn find_first_zero_bit_size_zero() {
        let bits: &[u64] = &[];
        assert_eq!(find_first_zero_bit(bits, 0, 0), BITS_NOT_FOUND);
    }

    #[test]
    fn find_first_zero_bit_size_not_multiple_of_64() {
        let mut bits = [u64::MAX, u64::MAX];
        reset_bit(&mut bits, 64);
        assert_eq!(find_first_zero_bit(&bits, 65, 0), 64);
        assert_eq!(find_first_zero_bit(&bits, 63, 0), BITS_NOT_FOUND);
    }
}
