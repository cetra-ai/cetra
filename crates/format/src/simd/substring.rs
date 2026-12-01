//! SIMD-accelerated two-byte (`PackedPair`) masked byte-pair prefilter.

#![allow(unsafe_code)]

/// Finds the first index `i` in `haystack` where `i + dist < haystack.len()` and
/// `(haystack[i] | mask0) == b0 && (haystack[i + dist] | mask1) == b1`.
///
/// Caller invariants: `dist >= 1`, `(b0 & mask0) == mask0`, `(b1 & mask1) == mask1`.
/// Returns `None` if `dist == 0 || haystack.len() <= dist`.
#[inline]
pub fn find_masked_pair(
    haystack: &[u8],
    b0: u8,
    mask0: u8,
    dist: usize,
    b1: u8,
    mask1: u8,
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
            return unsafe { find_masked_pair_avx2(haystack, b0, mask0, dist, b1, mask1) };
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
            return unsafe { find_masked_pair_neon(haystack, b0, mask0, dist, b1, mask1) };
        }
    }

    let _ = limit;
    find_masked_pair_scalar_from(haystack, b0, mask0, dist, b1, mask1, 0)
}

#[cfg(all(target_arch = "x86_64", not(miri)))]
#[target_feature(enable = "avx2")]
unsafe fn find_masked_pair_avx2(
    haystack: &[u8],
    b0: u8,
    mask0: u8,
    dist: usize,
    b1: u8,
    mask1: u8,
) -> Option<usize> {
    use std::arch::x86_64::*;

    let limit = haystack.len() - dist;
    let ptr = haystack.as_ptr();
    let v_mask0 = _mm256_set1_epi8(mask0 as i8);
    let v_mask1 = _mm256_set1_epi8(mask1 as i8);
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
        let v0 = _mm256_or_si256(raw0, v_mask0);
        let v1 = _mm256_or_si256(raw1, v_mask1);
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

    find_masked_pair_scalar_from(haystack, b0, mask0, dist, b1, mask1, i)
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little",
    not(miri)
))]
#[target_feature(enable = "neon")]
unsafe fn find_masked_pair_neon(
    haystack: &[u8],
    b0: u8,
    mask0: u8,
    dist: usize,
    b1: u8,
    mask1: u8,
) -> Option<usize> {
    use std::arch::aarch64::*;

    let limit = haystack.len() - dist;
    let ptr = haystack.as_ptr();
    let v_mask0 = vdupq_n_u8(mask0);
    let v_mask1 = vdupq_n_u8(mask1);
    let target0 = vdupq_n_u8(b0);
    let target1 = vdupq_n_u8(b1);

    let mut i = 0usize;
    while i + 16 <= limit {
        // SAFETY: `i + 16 <= limit = haystack.len() - dist`, so both `[i..i + 16)` and
        // `[i + dist..i + dist + 16)` lie strictly in `[0..haystack.len())`.
        let (raw0, raw1) = unsafe { (vld1q_u8(ptr.add(i)), vld1q_u8(ptr.add(i + dist))) };
        let v0 = vorrq_u8(raw0, v_mask0);
        let v1 = vorrq_u8(raw1, v_mask1);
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

    find_masked_pair_scalar_from(haystack, b0, mask0, dist, b1, mask1, i)
}

#[inline]
fn find_masked_pair_scalar_from(
    haystack: &[u8],
    b0: u8,
    mask0: u8,
    dist: usize,
    b1: u8,
    mask1: u8,
    start: usize,
) -> Option<usize> {
    if dist == 0 || haystack.len() <= dist {
        return None;
    }
    let limit = haystack.len() - dist;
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
    fn find_masked_pair_edge_cases_and_alpha_combinations() {
        // dist == 0 always returns None.
        assert_eq!(find_masked_pair(b"aaaa", b'a', 0x20, 0, b'a', 0x20), None);
        assert_eq!(find_masked_pair(b"", b'a', 0x20, 0, b'a', 0x20), None);

        // haystack.len() <= dist returns None.
        assert_eq!(find_masked_pair(b"", b'a', 0x20, 1, b'b', 0x20), None);
        assert_eq!(find_masked_pair(b"a", b'a', 0x20, 1, b'b', 0x20), None);
        assert_eq!(find_masked_pair(b"ab", b'a', 0x20, 2, b'b', 0x20), None);
        assert_eq!(find_masked_pair(b"aXb", b'a', 0x20, 2, b'b', 0x20), Some(0));

        // All 4 (b0_alpha, b1_alpha) combinations across SIMD boundaries and tails.
        for &(b0_alpha, b1_alpha) in &[(true, true), (true, false), (false, true), (false, false)] {
            let mask0 = if b0_alpha { 0x20u8 } else { 0x00u8 };
            let mask1 = if b1_alpha { 0x20u8 } else { 0x00u8 };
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
                        let simd = find_masked_pair(hay, b0, mask0, dist, b1, mask1);
                        let scalar =
                            find_masked_pair_scalar_from(hay, b0, mask0, dist, b1, mask1, 0);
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
        assert_eq!(find_masked_pair(b"aB", b'A', 0x00, 1, b'B', 0x00), None);
        assert_eq!(find_masked_pair(b"AB", b'A', 0x00, 1, b'B', 0x00), Some(0));
        assert_eq!(find_masked_pair(b"Pp", b'P', 0x00, 1, b'p', 0x20), Some(0));
        assert_eq!(find_masked_pair(b"pp", b'P', 0x00, 1, b'p', 0x20), None);
    }

    #[test]
    fn find_masked_pair_matches_scalar_across_non_ascii_masks() {
        // Test non-ASCII 2-byte UTF-8 masks (Cyrillic, Greek 3-way sigma, Latin-1) across 0..=256.
        let cases: &[(u8, u8, u8, u8, u8, u8)] = &[
            // Cyrillic П/п trail + Р/р lead: mask0=0x20 (hit 0x9F -> 0xBF), mask1=0x01 (hit 0xD0 -> 0xD1)
            (0xBF, 0x20, 0x9F, 0xD1, 0x01, 0xD0),
            // Cyrillic Р/р: [0xD0, 0xA0] vs [0xD1, 0x80] -> mask0=0x01, mask1=0x20
            (0xD1, 0x01, 0xD0, 0xA0, 0x20, 0x80),
            // Greek Σ/σ/ς: [0xCE, 0xA3] vs [0xCF, 0x83] vs [0xCF, 0x82] -> mask0=0x01, mask1=0x21
            (0xCF, 0x01, 0xCE, 0xA3, 0x21, 0x82),
            // Latin-1 É/é: [0xC3, 0x89] vs [0xC3, 0xA9] -> mask0=0x00, mask1=0x20
            (0xC3, 0x00, 0xC3, 0xA9, 0x20, 0x89),
        ];
        for &(b0, mask0, hit0, b1, mask1, hit1) in cases {
            assert_eq!(b0 & mask0, mask0);
            assert_eq!(b1 & mask1, mask1);
            for dist in [1usize, 2, 15, 16, 31, 32, 33] {
                for len in 0usize..=256 {
                    let mut buf = vec![0x80u8; len + 33];
                    for align in 0usize..=16 {
                        if len > dist {
                            let pos = len - dist - 1;
                            buf[align + pos] = hit0;
                            buf[align + pos + dist] = hit1;
                            if pos > 0 {
                                buf[align + pos - 1] = hit0;
                            }
                        }
                        let hay = &buf[align..align + len];
                        let simd = find_masked_pair(hay, b0, mask0, dist, b1, mask1);
                        let scalar =
                            find_masked_pair_scalar_from(hay, b0, mask0, dist, b1, mask1, 0);
                        assert_eq!(
                            simd, scalar,
                            "non-ASCII mask mismatch: b0={b0:#x} m0={mask0:#x} b1={b1:#x} m1={mask1:#x} dist={dist} len={len} align={align}"
                        );
                        if len > dist {
                            let pos = len - dist - 1;
                            buf[align + pos] = 0x80;
                            buf[align + pos + dist] = 0x80;
                            if pos > 0 {
                                buf[align + pos - 1] = 0x80;
                            }
                        }
                    }
                }
            }
        }
    }

    proptest! {
        #[test]
        fn proptest_find_masked_pair_simd_matches_scalar(
            hay_base in prop::collection::vec(
                prop_oneof![
                    2 => any::<u8>(),
                    3 => prop::sample::select(vec![
                        b'a', b'A', b'q', b'Q', b'z', b'Z', b'_', b'0', b'9', b' ',
                        0xC3, 0xA9, 0x89, 0xCE, 0xCF, 0xA3, 0x83, 0x82, 0xD0, 0xD1, 0xBF,
                    ]),
                ],
                0..=256,
            ),
            offset in 0usize..=31,
            len in 0usize..=256,
            dist in 0usize..=32,
            mask0 in any::<u8>(),
            mask1 in any::<u8>(),
            b0_raw in any::<u8>(),
            b1_raw in any::<u8>(),
        ) {
            let b0 = b0_raw | mask0;
            let b1 = b1_raw | mask1;
            let start = offset.min(hay_base.len());
            let end = (start + len).min(hay_base.len());
            let hay = &hay_base[start..end];

            let simd = find_masked_pair(hay, b0, mask0, dist, b1, mask1);
            let scalar =
                find_masked_pair_scalar_from(hay, b0, mask0, dist, b1, mask1, 0);
            prop_assert_eq!(simd, scalar);
        }
    }
}
