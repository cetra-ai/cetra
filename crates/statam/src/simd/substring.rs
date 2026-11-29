//! SIMD-accelerated two-byte (`PackedPair`) ASCII case-insensitive prefilter.

#![allow(unsafe_code)]

/// Finds the smallest index `i` in `0..haystack.len().saturating_sub(dist)` such that:
/// - `haystack[i]` matches `b0` (case-insensitively if `b0_alpha`, else literally), and
/// - `haystack[i + dist]` matches `b1` (case-insensitively if `b1_alpha`, else literally).
///
/// Caller invariant: `b0` (when `b0_alpha`) and `b1` (when `b1_alpha`) are lowercase ASCII
/// letters (`b'a'..=b'z'`), and `dist >= 1`.
#[inline]
pub fn find_ascii_icase_pair(
    haystack: &[u8],
    b0: u8,
    b0_alpha: bool,
    dist: usize,
    b1: u8,
    b1_alpha: bool,
) -> Option<usize> {
    if dist == 0 || haystack.len() <= dist {
        return None;
    }
    let limit = haystack.len() - dist;

    #[cfg(all(target_arch = "x86_64", not(miri)))]
    {
        if limit >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: `limit >= 32` (`haystack.len() >= dist + 32`), `dist >= 1`, and
            // `is_x86_feature_detected!("avx2")` verified above.
            return unsafe {
                find_ascii_icase_pair_avx2(haystack, b0, b0_alpha, dist, b1, b1_alpha)
            };
        }
    }

    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little",
        not(miri)
    ))]
    {
        if limit >= 16 {
            // SAFETY: `limit >= 16` (`haystack.len() >= dist + 16`), `dist >= 1`, and
            // `cfg(target_feature = "neon")` guarantees NEON at compile time.
            return unsafe {
                find_ascii_icase_pair_neon(haystack, b0, b0_alpha, dist, b1, b1_alpha)
            };
        }
    }

    let _ = limit;
    find_ascii_icase_pair_scalar_from(haystack, b0, b0_alpha, dist, b1, b1_alpha, 0)
}

#[cfg(all(target_arch = "x86_64", not(miri)))]
#[target_feature(enable = "avx2")]
unsafe fn find_ascii_icase_pair_avx2(
    haystack: &[u8],
    b0: u8,
    b0_alpha: bool,
    dist: usize,
    b1: u8,
    b1_alpha: bool,
) -> Option<usize> {
    use std::arch::x86_64::*;

    let limit = haystack.len() - dist;
    let ptr = haystack.as_ptr();
    let mask0 = _mm256_set1_epi8(if b0_alpha { 0x20i8 } else { 0 });
    let mask1 = _mm256_set1_epi8(if b1_alpha { 0x20i8 } else { 0 });
    let target0 = _mm256_set1_epi8(b0 as i8);
    let target1 = _mm256_set1_epi8(b1 as i8);

    let mut i = 0usize;
    while i + 32 <= limit {
        // SAFETY: `i + 32 <= limit = haystack.len() - dist`, so both `[i..i + 32)` and
        // `[i + dist..i + dist + 32)` lie strictly in `[0..haystack.len())`.
        let (raw0, raw1) = unsafe {
            (
                _mm256_loadu_si256(ptr.add(i).cast()),
                _mm256_loadu_si256(ptr.add(i + dist).cast()),
            )
        };
        let v0 = _mm256_or_si256(raw0, mask0);
        let v1 = _mm256_or_si256(raw1, mask1);
        let eq = _mm256_and_si256(
            _mm256_cmpeq_epi8(v0, target0),
            _mm256_cmpeq_epi8(v1, target1),
        );
        let bits = _mm256_movemask_epi8(eq) as u32;
        if bits != 0 {
            return Some(i + bits.trailing_zeros() as usize);
        }
        i += 32;
    }

    find_ascii_icase_pair_scalar_from(haystack, b0, b0_alpha, dist, b1, b1_alpha, i)
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little",
    not(miri)
))]
#[target_feature(enable = "neon")]
unsafe fn find_ascii_icase_pair_neon(
    haystack: &[u8],
    b0: u8,
    b0_alpha: bool,
    dist: usize,
    b1: u8,
    b1_alpha: bool,
) -> Option<usize> {
    use std::arch::aarch64::*;

    let limit = haystack.len() - dist;
    let ptr = haystack.as_ptr();
    let mask0 = vdupq_n_u8(if b0_alpha { 0x20 } else { 0 });
    let mask1 = vdupq_n_u8(if b1_alpha { 0x20 } else { 0 });
    let target0 = vdupq_n_u8(b0);
    let target1 = vdupq_n_u8(b1);

    let mut i = 0usize;
    while i + 16 <= limit {
        // SAFETY: `i + 16 <= limit = haystack.len() - dist`, so both `[i..i + 16)` and
        // `[i + dist..i + dist + 16)` lie strictly in `[0..haystack.len())`.
        let (raw0, raw1) = unsafe { (vld1q_u8(ptr.add(i)), vld1q_u8(ptr.add(i + dist))) };
        let v0 = vorrq_u8(raw0, mask0);
        let v1 = vorrq_u8(raw1, mask1);
        let eq = vandq_u8(vceqq_u8(v0, target0), vceqq_u8(v1, target1));
        if vmaxvq_u8(eq) != 0 {
            let eq64 = vreinterpretq_u64_u8(eq);
            let lo = vgetq_lane_u64::<0>(eq64);
            if lo != 0 {
                return Some(i + (lo.trailing_zeros() / 8) as usize);
            }
            let hi = vgetq_lane_u64::<1>(eq64);
            return Some(i + 8 + (hi.trailing_zeros() / 8) as usize);
        }
        i += 16;
    }

    find_ascii_icase_pair_scalar_from(haystack, b0, b0_alpha, dist, b1, b1_alpha, i)
}

#[inline]
fn find_ascii_icase_pair_scalar_from(
    haystack: &[u8],
    b0: u8,
    b0_alpha: bool,
    dist: usize,
    b1: u8,
    b1_alpha: bool,
    start: usize,
) -> Option<usize> {
    if dist == 0 || haystack.len() <= dist {
        return None;
    }
    let limit = haystack.len() - dist;
    let mask0 = if b0_alpha { 0x20u8 } else { 0 };
    let mask1 = if b1_alpha { 0x20u8 } else { 0 };
    let mut i = start;
    while i < limit {
        if (haystack[i] | mask0) == b0 && (haystack[i + dist] | mask1) == b1 {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn find_ascii_icase_pair_edge_cases_and_alpha_combinations() {
        // dist == 0 always returns None.
        assert_eq!(
            find_ascii_icase_pair(b"aaaa", b'a', true, 0, b'a', true),
            None
        );
        assert_eq!(find_ascii_icase_pair(b"", b'a', true, 0, b'a', true), None);

        // haystack.len() <= dist returns None.
        assert_eq!(find_ascii_icase_pair(b"", b'a', true, 1, b'b', true), None);
        assert_eq!(find_ascii_icase_pair(b"a", b'a', true, 1, b'b', true), None);
        assert_eq!(
            find_ascii_icase_pair(b"ab", b'a', true, 2, b'b', true),
            None
        );
        assert_eq!(
            find_ascii_icase_pair(b"aXb", b'a', true, 2, b'b', true),
            Some(0)
        );

        // All 4 (b0_alpha, b1_alpha) combinations across SIMD boundaries and tails.
        for &(b0_alpha, b1_alpha) in &[(true, true), (true, false), (false, true), (false, false)] {
            let b0 = if b0_alpha { b'q' } else { b'_' };
            let b1 = if b1_alpha { b'z' } else { b'9' };
            let hit0 = if b0_alpha { b'Q' } else { b'_' };
            let hit1 = if b1_alpha { b'Z' } else { b'9' };

            for dist in [1usize, 3, 16, 31, 32] {
                for len in 0usize..=160 {
                    let mut buf = vec![b'.'; len + 33];
                    for align in 0usize..=32 {
                        if len > dist {
                            let pos = len - dist - 1;
                            buf[align + pos] = hit0;
                            buf[align + pos + dist] = hit1;
                            // Also plant a decoy where only one byte matches.
                            if pos > 0 {
                                buf[align + pos - 1] = hit0;
                            }
                        }
                        let hay = &buf[align..align + len];
                        let simd = find_ascii_icase_pair(hay, b0, b0_alpha, dist, b1, b1_alpha);
                        let scalar = find_ascii_icase_pair_scalar_from(
                            hay, b0, b0_alpha, dist, b1, b1_alpha, 0,
                        );
                        assert_eq!(
                            simd, scalar,
                            "mismatch for ({b0_alpha}, {b1_alpha}), dist={dist}, len={len}, align={align}"
                        );
                        if len > dist {
                            let pos = len - dist - 1;
                            buf[align + pos] = b'.';
                            buf[align + pos + dist] = b'.';
                            if pos > 0 {
                                buf[align + pos - 1] = b'.';
                            }
                        }
                    }
                }
            }
        }

        // Literal mode must not fold ASCII case.
        assert_eq!(
            find_ascii_icase_pair(b"aB", b'A', false, 1, b'B', false),
            None
        );
        assert_eq!(
            find_ascii_icase_pair(b"AB", b'A', false, 1, b'B', false),
            Some(0)
        );
        assert_eq!(
            find_ascii_icase_pair(b"Pp", b'P', false, 1, b'p', true),
            Some(0)
        );
        assert_eq!(
            find_ascii_icase_pair(b"pp", b'P', false, 1, b'p', true),
            None
        );
    }

    proptest! {
        #[test]
        fn proptest_find_ascii_icase_pair_simd_matches_scalar(
            hay_base in prop::collection::vec(
                prop_oneof![
                    2 => any::<u8>(),
                    3 => prop::sample::select(vec![
                        b'a', b'A', b'q', b'Q', b'z', b'Z', b'_', b'0', b'9', b' ', 0xC5, 0xBF,
                    ]),
                ],
                0..=192,
            ),
            offset in 0usize..=31,
            len in 0usize..=160,
            dist in 0usize..=32,
            b0_alpha in any::<bool>(),
            b1_alpha in any::<bool>(),
            b0_raw in any::<u8>(),
            b1_raw in any::<u8>(),
        ) {
            let b0 = if b0_alpha { b'a' + (b0_raw % 26) } else { b0_raw };
            let b1 = if b1_alpha { b'a' + (b1_raw % 26) } else { b1_raw };
            let start = offset.min(hay_base.len());
            let end = (start + len).min(hay_base.len());
            let hay = &hay_base[start..end];

            let simd = find_ascii_icase_pair(hay, b0, b0_alpha, dist, b1, b1_alpha);
            let scalar =
                find_ascii_icase_pair_scalar_from(hay, b0, b0_alpha, dist, b1, b1_alpha, 0);
            prop_assert_eq!(simd, scalar);
        }
    }
}
