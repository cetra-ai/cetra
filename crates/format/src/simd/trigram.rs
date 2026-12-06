//! SIMD ASCII lowercasing, deterministic trigram hashing, and adaptive `TrigramBloom`.

#![allow(unsafe_code)]

use std::fmt;

use crate::FormatError;

/// Minimum allowed byte length for a [`TrigramBloom`] bitset.
pub const MIN_TRIGRAM_BLOOM_BYTES: usize = 256;
/// Maximum allowed byte length for a [`TrigramBloom`] bitset.
pub const MAX_TRIGRAM_BLOOM_BYTES: usize = 32_768;

/// Appends ASCII-lowercased `src` onto `dst` without clearing `dst`.
///
/// Only ASCII uppercase bytes (`'A'..='Z'`) are mapped to `'a'..='z'`; all
/// other bytes including non-ASCII UTF-8 bytes (`>= 0x80`) are preserved verbatim.
pub fn ascii_lowercase_append(src: &[u8], dst: &mut Vec<u8>) {
    if src.is_empty() {
        return;
    }
    let old_len = dst.len();
    dst.resize(old_len + src.len(), 0);
    let out = &mut dst[old_len..];

    #[cfg(all(target_arch = "x86_64", not(miri)))]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: `is_x86_feature_detected!("avx2")` verified above and
            // `out.len() == src.len()`.
            unsafe {
                ascii_lowercase_avx2(src, out);
            }
            return;
        }
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little",
        not(miri)
    ))]
    {
        // SAFETY: `cfg(target_feature = "neon")` guarantees NEON at compile time.
        unsafe {
            ascii_lowercase_neon(src, out);
        }
        return;
    }
    #[allow(unreachable_code)]
    ascii_lowercase_scalar(src, out);
}

/// Writes ASCII-lowercased `src` into `dst` (clearing `dst` first).
///
/// Only ASCII uppercase bytes (`'A'..='Z'`) are mapped to `'a'..='z'`; all
/// other bytes including non-ASCII UTF-8 bytes (`>= 0x80`) are preserved verbatim.
pub fn ascii_lowercase_into(src: &[u8], dst: &mut Vec<u8>) {
    dst.clear();
    ascii_lowercase_append(src, dst);
}

/// Returns `true` if `bytes` contains UTF-8 Kelvin sign `K` (`U+212A` = `[0xE2, 0x84, 0xAA]`),
/// Latin small letter long s `ſ` (`U+017F` = `[0xC5, 0xBF]`), or Church Slavonic Cyrillic letters
/// `ᲀ..=ᲈ` (`U+1C80..=U+1C88` = `[0xE1, 0xB2, 0x80..=0x88]`).
///
/// Zero-cost on pure-ASCII inputs (`bytes.is_ascii()` fast reject).
#[inline]
pub(crate) fn contains_kelvin_or_long_s(bytes: &[u8]) -> bool {
    if bytes.is_ascii() {
        return false;
    }
    let mut i = 0usize;
    while let Some(rel) = memchr::memchr3(0xC5, 0xE2, 0xE1, &bytes[i..]) {
        let pos = i + rel;
        let b = bytes[pos];
        if b == 0xC5 && pos + 1 < bytes.len() && bytes[pos + 1] == 0xBF {
            return true;
        }
        if b == 0xE2 && pos + 2 < bytes.len() && bytes[pos + 1] == 0x84 && bytes[pos + 2] == 0xAA {
            return true;
        }
        if b == 0xE1
            && pos + 2 < bytes.len()
            && bytes[pos + 1] == 0xB2
            && (0x80..=0x88).contains(&bytes[pos + 2])
        {
            return true;
        }
        i = pos + 1;
    }
    false
}

/// Writes ASCII-lowercased `src` into `dst`, also folding UTF-8 `K` (`U+212A`) -> `b'k'`,
/// `ſ` (`U+017F`) -> `b's'`, and Church Slavonic `U+1C80..=U+1C88` -> lowercase Cyrillic peers
/// (`в`, `д`, `о`, `с`, `т`, `т`, `ъ`, `ѣ`, `ꙋ`) for exact Unicode simple-case-fold `ILIKE`
/// parity with `cetra-query`'s `regex (?i)` matcher.
pub(crate) fn ascii_lowercase_fold_ks_into(src: &[u8], dst: &mut Vec<u8>) {
    dst.clear();
    dst.reserve(src.len());
    let mut i = 0usize;
    while i < src.len() {
        let b = src[i];
        if b == 0xC5 && i + 1 < src.len() && src[i + 1] == 0xBF {
            dst.push(b's');
            i += 2;
        } else if b == 0xE2 && i + 2 < src.len() && src[i + 1] == 0x84 && src[i + 2] == 0xAA {
            dst.push(b'k');
            i += 3;
        } else if b == 0xE1
            && i + 2 < src.len()
            && src[i + 1] == 0xB2
            && let Some(rep) = match src[i + 2] {
                0x80 => Some([0xD0, 0xB2].as_slice()), // ᲀ -> в (U+0432)
                0x81 => Some([0xD0, 0xB4].as_slice()), // ᲁ -> д (U+0434)
                0x82 => Some([0xD0, 0xBE].as_slice()), // ᲂ -> о (U+043E)
                0x83 => Some([0xD1, 0x81].as_slice()), // ᲃ -> с (U+0441)
                0x84 | 0x85 => Some([0xD1, 0x82].as_slice()), // ᲄ, ᲅ -> т (U+0442)
                0x86 => Some([0xD1, 0x8A].as_slice()), // ᲆ -> ъ (U+044A)
                0x87 => Some([0xD1, 0xA3].as_slice()), // ᲇ -> ѣ (U+0463)
                0x88 => Some([0xEA, 0x99, 0x8B].as_slice()), // ᲈ -> ꙋ (U+A64B)
                _ => None,
            }
        {
            dst.extend_from_slice(rep);
            i += 3;
        } else {
            dst.push(b.to_ascii_lowercase());
            i += 1;
        }
    }
}

/// Packs 3 trigram bytes into a canonical 24-bit little-endian key (`0..16_777_216`).
#[inline]
pub const fn trigram_key_u24(b0: u8, b1: u8, b2: u8) -> u32 {
    (b0 as u32) | ((b1 as u32) << 8) | ((b2 as u32) << 16)
}

/// Deterministic 32-bit avalanche hash (1-to-1 bijection) over a 24-bit trigram key.
#[inline]
pub const fn trigram_hash_key(key: u32) -> u32 {
    let mut x = key;
    x ^= x >> 16;
    x = x.wrapping_mul(0x85eb_ca6b);
    x ^= x >> 13;
    x = x.wrapping_mul(0xc2b2_ae35);
    x ^ (x >> 16)
}

/// Computes a deterministic 32-bit hash for a 3-byte trigram.
#[inline]
pub fn trigram_hash(b0: u8, b1: u8, b2: u8) -> u32 {
    trigram_hash_key(trigram_key_u24(b0, b1, b2))
}

/// Extracts ASCII-lowercased trigram hashes from `bytes`, appending to `out`.
///
/// When `ascii_only` is `true` (used for `ILIKE` query pruning), only trigrams
/// whose three bytes are all `< 128` are emitted so multi-byte UTF-8 case folding
/// never produces false negatives.
pub fn extract_trigram_hashes(bytes: &[u8], ascii_only: bool, out: &mut Vec<u32>) {
    if bytes.len() < 3 {
        return;
    }
    let mut lowered = Vec::new();
    ascii_lowercase_into(bytes, &mut lowered);
    out.reserve(lowered.len() - 2);
    for w in lowered.windows(3) {
        let (b0, b1, b2) = (w[0], w[1], w[2]);
        if !ascii_only || (b0 < 128 && b1 < 128 && b2 < 128) {
            out.push(trigram_hash(b0, b1, b2));
        }
    }
}

/// Adaptive power-of-two byte-sized trigram bloom filter (`256..=32_768` bytes).
#[derive(Clone, PartialEq, Eq)]
pub struct TrigramBloom {
    bits: Vec<u8>,
}

impl fmt::Debug for TrigramBloom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrigramBloom")
            .field("byte_len", &self.bits.len())
            .finish()
    }
}

impl TrigramBloom {
    /// Creates an empty `TrigramBloom` clamped and rounded to a power of two in `256..=32_768` bytes.
    pub fn new(byte_len: usize) -> Self {
        let clamped = byte_len
            .clamp(MIN_TRIGRAM_BLOOM_BYTES, MAX_TRIGRAM_BLOOM_BYTES)
            .next_power_of_two()
            .min(MAX_TRIGRAM_BLOOM_BYTES);
        Self {
            bits: vec![0u8; clamped],
        }
    }

    /// Wraps serialized filter bytes after validating power-of-two size in `256..=32_768`.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, FormatError> {
        let len = bytes.len();
        if !(MIN_TRIGRAM_BLOOM_BYTES..=MAX_TRIGRAM_BLOOM_BYTES).contains(&len)
            || !len.is_power_of_two()
        {
            return Err(FormatError::Corrupt {
                reason: "invalid trigram bloom length",
            });
        }
        Ok(Self { bits: bytes })
    }

    /// Returns the raw bitset bytes.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bits
    }

    /// Folds this power-of-two trigram bloom filter down to `target_bytes` (power-of-two,
    /// `MIN_TRIGRAM_BLOOM_BYTES..=MAX_TRIGRAM_BLOOM_BYTES`) by bitwise-ORing equal-sized stripes.
    /// Because `TrigramBloom` hashes via `h & (8 * N - 1)`, folding `N -> M` (`M <= N`, both powers
    /// of two) is mathematically identical to building a `TrigramBloom::new(M)` from the same
    /// trigrams (zero false negatives). If `self.bits.len() <= target_bytes`, returns a clone.
    pub fn fold_to(&self, target_bytes: usize) -> Result<Self, FormatError> {
        if !target_bytes.is_power_of_two()
            || !(MIN_TRIGRAM_BLOOM_BYTES..=MAX_TRIGRAM_BLOOM_BYTES).contains(&target_bytes)
        {
            return Err(FormatError::Corrupt {
                reason: "invalid target trigram bloom size",
            });
        }
        if self.bits.len() <= target_bytes {
            return Ok(self.clone());
        }
        let mut folded = vec![0u8; target_bytes];
        for chunk in self.bits.chunks_exact(target_bytes) {
            for (dst, &src) in folded.iter_mut().zip(chunk) {
                *dst |= src;
            }
        }
        Self::from_bytes(folded)
    }

    /// Inserts precomputed 32-bit trigram hashes into the filter.
    #[inline]
    pub fn insert_hashes(&mut self, hashes: &[u32]) {
        let bit_mask = (self.bits.len() * 8) - 1;
        for &h in hashes {
            self.set_hash_bits(h, bit_mask);
        }
    }

    /// ASCII-lowercases `bytes` and inserts every 3-byte trigram into the filter.
    pub fn insert_bytes(&mut self, bytes: &[u8]) {
        let _ = self.insert_bytes_detect_fold(bytes);
    }

    /// Inserts ASCII-lowercased trigrams from `bytes` AND, on non-ASCII inputs containing
    /// `K` (`U+212A`), `ſ` (`U+017F`), or Church Slavonic `U+1C80..=U+1C88`, also inserts trigrams
    /// from the folded byte stream (`K -> k`, `ſ -> s`, `U+1C80..=U+1C88 ->` lowercase Cyrillic
    /// peers) so `ILIKE` needles never false-negative while preserving exact `LIKE` trigrams and
    /// 0 overhead on ASCII inputs.
    pub fn insert_bytes_ilike_folded(&mut self, bytes: &[u8]) {
        let saw_fold_lead = self.insert_bytes_detect_fold(bytes);
        if saw_fold_lead && contains_kelvin_or_long_s(bytes) {
            let mut folded = Vec::new();
            ascii_lowercase_fold_ks_into(bytes, &mut folded);
            self.insert_bytes(&folded);
        }
    }

    /// Inserts ASCII-lowercased trigrams from `bytes`, returning `true` if `bytes.len() >= 3`
    /// and any byte in `bytes` is a UTF-8 lead byte (`0xC5`, `0xE1`, or `0xE2`) for a foldable
    /// sequence checked by [`contains_kelvin_or_long_s`].
    ///
    /// Returns `false` when `bytes.len() < 3` because every folded replacement is at most as long
    /// as its UTF-8 source (`folded.len() <= bytes.len() < 3`), so the folded insert would be a no-op.
    fn insert_bytes_detect_fold(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() < 3 || !self.bits.len().is_power_of_two() {
            return false;
        }
        #[cfg(all(target_arch = "x86_64", not(miri)))]
        {
            if bytes.len() >= 16 && std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: `is_x86_feature_detected!("avx2")` verified above and
                // `self.bits.len()` is a non-zero power of two in `256..=32_768`.
                return unsafe { self.insert_bytes_avx2(bytes) };
            }
        }
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little",
            not(miri)
        ))]
        {
            if bytes.len() >= 16 {
                // SAFETY: `cfg(target_feature = "neon")` guarantees NEON at compile time.
                return unsafe { self.insert_bytes_neon(bytes) };
            }
        }
        self.insert_bytes_scalar(bytes)
    }

    #[inline]
    fn insert_bytes_scalar(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() < 3 || !self.bits.len().is_power_of_two() {
            return false;
        }
        let byte_mask = self.bits.len() - 1;
        let bit_mask = (self.bits.len() * 8) - 1;
        let bits = &mut self.bits;
        let mut saw_fold_lead = false;
        let mut i = 0usize;
        let end = bytes.len().saturating_sub(2);
        while i < end {
            let b0 = bytes[i];
            saw_fold_lead |= matches!(b0, 0xC5 | 0xE1 | 0xE2);
            let h = trigram_hash(
                b0.to_ascii_lowercase(),
                bytes[i + 1].to_ascii_lowercase(),
                bytes[i + 2].to_ascii_lowercase(),
            );
            let p1 = (h as usize) & bit_mask;
            let p2 = (h.rotate_right(16) as usize) & bit_mask;
            bits[(p1 >> 3) & byte_mask] |= 1u8 << (p1 & 7);
            bits[(p2 >> 3) & byte_mask] |= 1u8 << (p2 & 7);
            i += 1;
        }
        for &b in &bytes[end..] {
            saw_fold_lead |= matches!(b, 0xC5 | 0xE1 | 0xE2);
        }
        saw_fold_lead
    }

    #[cfg(all(target_arch = "x86_64", not(miri)))]
    #[target_feature(enable = "avx2")]
    unsafe fn insert_bytes_avx2(&mut self, bytes: &[u8]) -> bool {
        use std::arch::x86_64::*;

        #[inline(always)]
        unsafe fn set_two_lanes(ptr: *mut u8, byte_mask: usize, word: u64) {
            let idx0 = (word as usize) & byte_mask;
            let mask0 = (word >> 16) as u8;
            let idx1 = ((word >> 32) as usize) & byte_mask;
            let mask1 = (word >> 48) as u8;
            // SAFETY: caller ensures `byte_mask == bits.len() - 1` and `bits.len()` is a power of two
            // (`<= MAX_TRIGRAM_BLOOM_BYTES == 32_768`), so `idx0 < bits.len()` and `idx1 < bits.len()`.
            unsafe {
                *ptr.add(idx0) |= mask0;
                *ptr.add(idx1) |= mask1;
            }
        }

        if !self.bits.len().is_power_of_two() || self.bits.len() > MAX_TRIGRAM_BLOOM_BYTES {
            return self.insert_bytes_scalar(bytes);
        }
        const { assert!(MAX_TRIGRAM_BLOOM_BYTES <= 65_536) };
        let byte_mask = self.bits.len() - 1;
        let bit_mask = (self.bits.len() * 8) - 1;
        let bits = &mut self.bits;
        let ptr = bits.as_mut_ptr();

        let mask_v = _mm256_set1_epi32(bit_mask as i32);
        let ones_v = _mm256_set1_epi32(1);
        let seven_v = _mm256_set1_epi32(7);

        let offset_256 = _mm256_set1_epi8(0x3Fi8);
        let upper_256 = _mm256_set1_epi8(-102i8);
        let bit20_256 = _mm256_set1_epi8(0x20i8);
        let offset_128 = _mm_set1_epi8(0x3Fi8);
        let upper_128 = _mm_set1_epi8(-102i8);
        let bit20_128 = _mm_set1_epi8(0x20i8);
        let c5_256 = _mm256_set1_epi8(0xC5u8 as i8);
        let e1_256 = _mm256_set1_epi8(0xE1u8 as i8);
        let e2_256 = _mm256_set1_epi8(0xE2u8 as i8);
        let c5_128 = _mm_set1_epi8(0xC5u8 as i8);
        let e1_128 = _mm_set1_epi8(0xE1u8 as i8);
        let e2_128 = _mm_set1_epi8(0xE2u8 as i8);
        let shuf_mask = _mm256_setr_epi8(
            0, 1, 2, -1, 1, 2, 3, -1, 2, 3, 4, -1, 3, 4, 5, -1, 4, 5, 6, -1, 5, 6, 7, -1, 6, 7, 8,
            -1, 7, 8, 9, -1,
        );
        let c1 = _mm256_set1_epi32(0x85eb_ca6bu32 as i32);
        let c2 = _mm256_set1_epi32(0xc2b2_ae35u32 as i32);

        let mut fold_acc_256 = _mm256_setzero_si256();
        let mut fold_acc_128 = _mm_setzero_si128();

        let mut i = 0usize;
        // Wide 32-byte path: lowercase 32 bytes once and hash 24 trigrams (3 × 8 lanes) interleaved.
        while i + 32 <= bytes.len() {
            // SAFETY: `i + 32 <= bytes.len()`, so unaligned 32-byte load is within bounds.
            let v = unsafe { _mm256_loadu_si256(bytes.as_ptr().add(i) as *const __m256i) };
            fold_acc_256 = _mm256_or_si256(
                fold_acc_256,
                _mm256_or_si256(
                    _mm256_cmpeq_epi8(v, c5_256),
                    _mm256_or_si256(_mm256_cmpeq_epi8(v, e1_256), _mm256_cmpeq_epi8(v, e2_256)),
                ),
            );
            let shifted = _mm256_add_epi8(v, offset_256);
            let is_upper = _mm256_cmpgt_epi8(upper_256, shifted);
            let lowered = _mm256_or_si256(v, _mm256_and_si256(is_upper, bit20_256));

            let lo_128 = _mm256_castsi256_si128(lowered);
            let hi_128 = _mm256_extracti128_si256::<1>(lowered);
            let mid_128 = _mm_alignr_epi8::<8>(hi_128, lo_128);

            let mut x0 = _mm256_shuffle_epi8(_mm256_broadcastsi128_si256(lo_128), shuf_mask);
            let mut x1 = _mm256_shuffle_epi8(_mm256_broadcastsi128_si256(mid_128), shuf_mask);
            let mut x2 = _mm256_shuffle_epi8(_mm256_broadcastsi128_si256(hi_128), shuf_mask);

            x0 = _mm256_xor_si256(x0, _mm256_srli_epi32(x0, 16));
            x1 = _mm256_xor_si256(x1, _mm256_srli_epi32(x1, 16));
            x2 = _mm256_xor_si256(x2, _mm256_srli_epi32(x2, 16));
            x0 = _mm256_mullo_epi32(x0, c1);
            x1 = _mm256_mullo_epi32(x1, c1);
            x2 = _mm256_mullo_epi32(x2, c1);
            x0 = _mm256_xor_si256(x0, _mm256_srli_epi32(x0, 13));
            x1 = _mm256_xor_si256(x1, _mm256_srli_epi32(x1, 13));
            x2 = _mm256_xor_si256(x2, _mm256_srli_epi32(x2, 13));
            x0 = _mm256_mullo_epi32(x0, c2);
            x1 = _mm256_mullo_epi32(x1, c2);
            x2 = _mm256_mullo_epi32(x2, c2);
            x0 = _mm256_xor_si256(x0, _mm256_srli_epi32(x0, 16));
            x1 = _mm256_xor_si256(x1, _mm256_srli_epi32(x1, 16));
            x2 = _mm256_xor_si256(x2, _mm256_srli_epi32(x2, 16));

            for x in [x0, x1, x2] {
                let p1_vec = _mm256_and_si256(x, mask_v);
                let rot16 = _mm256_or_si256(_mm256_srli_epi32(x, 16), _mm256_slli_epi32(x, 16));
                let p2_vec = _mm256_and_si256(rot16, mask_v);
                let idx1_vec = _mm256_srli_epi32(p1_vec, 3);
                let mask1_vec = _mm256_sllv_epi32(ones_v, _mm256_and_si256(p1_vec, seven_v));
                let idx2_vec = _mm256_srli_epi32(p2_vec, 3);
                let mask2_vec = _mm256_sllv_epi32(ones_v, _mm256_and_si256(p2_vec, seven_v));

                let v1 = _mm256_or_si256(idx1_vec, _mm256_slli_epi32(mask1_vec, 16));
                let v2 = _mm256_or_si256(idx2_vec, _mm256_slli_epi32(mask2_vec, 16));

                // SAFETY: `ptr` points to `bits` of length `byte_mask + 1` (power of two, `<= 32_768`).
                unsafe {
                    set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<0>(v1) as u64);
                    set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<1>(v1) as u64);
                    set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<2>(v1) as u64);
                    set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<3>(v1) as u64);
                    set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<0>(v2) as u64);
                    set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<1>(v2) as u64);
                    set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<2>(v2) as u64);
                    set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<3>(v2) as u64);
                }
            }
            i += 24;
        }

        while i + 16 <= bytes.len() {
            // SAFETY: `i + 16 <= bytes.len()`, so unaligned 16-byte load is within bounds.
            let v = unsafe { _mm_loadu_si128(bytes.as_ptr().add(i) as *const __m128i) };
            fold_acc_128 = _mm_or_si128(
                fold_acc_128,
                _mm_or_si128(
                    _mm_cmpeq_epi8(v, c5_128),
                    _mm_or_si128(_mm_cmpeq_epi8(v, e1_128), _mm_cmpeq_epi8(v, e2_128)),
                ),
            );
            let shifted = _mm_add_epi8(v, offset_128);
            let is_upper = _mm_cmpgt_epi8(upper_128, shifted);
            let lowered = _mm_or_si128(v, _mm_and_si128(is_upper, bit20_128));
            let broad = _mm256_broadcastsi128_si256(lowered);
            let mut x = _mm256_shuffle_epi8(broad, shuf_mask);

            x = _mm256_xor_si256(x, _mm256_srli_epi32(x, 16));
            x = _mm256_mullo_epi32(x, c1);
            x = _mm256_xor_si256(x, _mm256_srli_epi32(x, 13));
            x = _mm256_mullo_epi32(x, c2);
            x = _mm256_xor_si256(x, _mm256_srli_epi32(x, 16));

            let p1_vec = _mm256_and_si256(x, mask_v);
            let rot16 = _mm256_or_si256(_mm256_srli_epi32(x, 16), _mm256_slli_epi32(x, 16));
            let p2_vec = _mm256_and_si256(rot16, mask_v);
            let idx1_vec = _mm256_srli_epi32(p1_vec, 3);
            let mask1_vec = _mm256_sllv_epi32(ones_v, _mm256_and_si256(p1_vec, seven_v));
            let idx2_vec = _mm256_srli_epi32(p2_vec, 3);
            let mask2_vec = _mm256_sllv_epi32(ones_v, _mm256_and_si256(p2_vec, seven_v));

            let v1 = _mm256_or_si256(idx1_vec, _mm256_slli_epi32(mask1_vec, 16));
            let v2 = _mm256_or_si256(idx2_vec, _mm256_slli_epi32(mask2_vec, 16));

            // SAFETY: `ptr` points to `bits` of length `byte_mask + 1` (power of two, `<= 32_768`).
            unsafe {
                set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<0>(v1) as u64);
                set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<1>(v1) as u64);
                set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<2>(v1) as u64);
                set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<3>(v1) as u64);
                set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<0>(v2) as u64);
                set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<1>(v2) as u64);
                set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<2>(v2) as u64);
                set_two_lanes(ptr, byte_mask, _mm256_extract_epi64::<3>(v2) as u64);
            }
            i += 8;
        }

        let mut saw_fold_lead =
            (_mm256_movemask_epi8(fold_acc_256) != 0) || (_mm_movemask_epi8(fold_acc_128) != 0);
        for &b in &bytes[i..] {
            saw_fold_lead |= matches!(b, 0xC5 | 0xE1 | 0xE2);
        }

        let end = bytes.len().saturating_sub(2);
        while i < end {
            let h = trigram_hash(
                bytes[i].to_ascii_lowercase(),
                bytes[i + 1].to_ascii_lowercase(),
                bytes[i + 2].to_ascii_lowercase(),
            );
            let p1 = (h as usize) & bit_mask;
            let p2 = (h.rotate_right(16) as usize) & bit_mask;
            bits[p1 >> 3] |= 1u8 << (p1 & 7);
            bits[p2 >> 3] |= 1u8 << (p2 & 7);
            i += 1;
        }
        saw_fold_lead
    }

    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little",
        not(miri)
    ))]
    #[target_feature(enable = "neon")]
    fn insert_bytes_neon(&mut self, bytes: &[u8]) -> bool {
        use std::arch::aarch64::*;

        const SHUF0: [u8; 16] = [0, 1, 2, 255, 1, 2, 3, 255, 2, 3, 4, 255, 3, 4, 5, 255];
        const SHUF1: [u8; 16] = [4, 5, 6, 255, 5, 6, 7, 255, 6, 7, 8, 255, 7, 8, 9, 255];
        const SHUF2: [u8; 16] = [
            8, 9, 10, 255, 9, 10, 11, 255, 10, 11, 12, 255, 11, 12, 13, 255,
        ];

        if !self.bits.len().is_power_of_two() || self.bits.len() > MAX_TRIGRAM_BLOOM_BYTES {
            return self.insert_bytes_scalar(bytes);
        }
        let bit_mask = (self.bits.len() * 8) - 1;
        let bits = &mut self.bits;
        let ptr = bits.as_mut_ptr();

        let cap_a = vdupq_n_u8(b'A');
        let alpha_len = vdupq_n_u8(26);
        let bit20 = vdupq_n_u8(0x20);
        let c5 = vdupq_n_u8(0xC5);
        let e1 = vdupq_n_u8(0xE1);
        let e2 = vdupq_n_u8(0xE2);
        let mut fold_acc = vdupq_n_u8(0);
        // SAFETY: `SHUF0`, `SHUF1`, and `SHUF2` are `[u8; 16]`.
        let (shuf0, shuf1, shuf2) = unsafe {
            (
                vld1q_u8(SHUF0.as_ptr()),
                vld1q_u8(SHUF1.as_ptr()),
                vld1q_u8(SHUF2.as_ptr()),
            )
        };
        let c1 = vdupq_n_u32(0x85eb_ca6b);
        let c2 = vdupq_n_u32(0xc2b2_ae35);

        let mut i = 0usize;
        while i + 16 <= bytes.len() {
            // SAFETY: `i + 16 <= bytes.len()`, so unaligned 16-byte load is within bounds.
            let v = unsafe { vld1q_u8(bytes.as_ptr().add(i)) };
            fold_acc = vorrq_u8(
                fold_acc,
                vorrq_u8(vceqq_u8(v, c5), vorrq_u8(vceqq_u8(v, e1), vceqq_u8(v, e2))),
            );
            let is_upper = vcltq_u8(vsubq_u8(v, cap_a), alpha_len);
            let lowered = vorrq_u8(v, vandq_u8(is_upper, bit20));

            let mut x0 = vreinterpretq_u32_u8(vqtbl1q_u8(lowered, shuf0));
            let mut x1 = vreinterpretq_u32_u8(vqtbl1q_u8(lowered, shuf1));
            let mut x2 = vreinterpretq_u32_u8(vqtbl1q_u8(lowered, shuf2));

            x0 = veorq_u32(x0, vshrq_n_u32::<16>(x0));
            x1 = veorq_u32(x1, vshrq_n_u32::<16>(x1));
            x2 = veorq_u32(x2, vshrq_n_u32::<16>(x2));
            x0 = vmulq_u32(x0, c1);
            x1 = vmulq_u32(x1, c1);
            x2 = vmulq_u32(x2, c1);
            x0 = veorq_u32(x0, vshrq_n_u32::<13>(x0));
            x1 = veorq_u32(x1, vshrq_n_u32::<13>(x1));
            x2 = veorq_u32(x2, vshrq_n_u32::<13>(x2));
            x0 = vmulq_u32(x0, c2);
            x1 = vmulq_u32(x1, c2);
            x2 = vmulq_u32(x2, c2);
            x0 = veorq_u32(x0, vshrq_n_u32::<16>(x0));
            x1 = veorq_u32(x1, vshrq_n_u32::<16>(x1));
            x2 = veorq_u32(x2, vshrq_n_u32::<16>(x2));

            let mut hashes = [0u32; 12];
            // SAFETY: `hashes` has 12 `u32` elements; offsets 0, 4, and 8 each write 4 `u32`
            // elements within bounds; `ptr` and `bit_mask` satisfy `scatter_trigram_hashes`'s contract.
            unsafe {
                vst1q_u32(hashes.as_mut_ptr(), x0);
                vst1q_u32(hashes.as_mut_ptr().add(4), x1);
                vst1q_u32(hashes.as_mut_ptr().add(8), x2);
                scatter_trigram_hashes(ptr, bit_mask, &hashes);
            }
            i += 12;
        }

        let mut saw_fold_lead = vmaxvq_u8(fold_acc) != 0;
        for &b in &bytes[i..] {
            saw_fold_lead |= matches!(b, 0xC5 | 0xE1 | 0xE2);
        }

        let end = bytes.len().saturating_sub(2);
        while i < end {
            let h = trigram_hash(
                bytes[i].to_ascii_lowercase(),
                bytes[i + 1].to_ascii_lowercase(),
                bytes[i + 2].to_ascii_lowercase(),
            );
            let p1 = (h as usize) & bit_mask;
            let p2 = (h.rotate_right(16) as usize) & bit_mask;
            bits[p1 >> 3] |= 1u8 << (p1 & 7);
            bits[p2 >> 3] |= 1u8 << (p2 & 7);
            i += 1;
        }
        saw_fold_lead
    }

    #[inline]
    fn set_hash_bits(&mut self, h: u32, bit_mask: usize) {
        let p1 = (h as usize) & bit_mask;
        let p2 = (h.rotate_right(16) as usize) & bit_mask;
        self.bits[p1 >> 3] |= 1u8 << (p1 & 7);
        self.bits[p2 >> 3] |= 1u8 << (p2 & 7);
    }

    /// Zero-copy two-hash bit probe on a raw power-of-two `TrigramBloom` byte slice.
    ///
    /// Returns `true` if `slice` is empty or not a power of two (conservative fallback).
    #[inline]
    pub fn slice_may_contain_hash(slice: &[u8], h: u32) -> bool {
        if slice.is_empty() || !slice.len().is_power_of_two() {
            return true;
        }
        let Some(bit_len) = slice.len().checked_mul(8) else {
            return true;
        };
        let bit_mask = bit_len - 1;
        let p1 = (h as usize) & bit_mask;
        if (slice[p1 >> 3] & (1u8 << (p1 & 7))) == 0 {
            return false;
        }
        let p2 = (h.rotate_right(16) as usize) & bit_mask;
        (slice[p2 >> 3] & (1u8 << (p2 & 7))) != 0
    }

    /// Returns `true` if `h` may be present (`false` guarantees it is absent).
    #[inline]
    pub fn may_contain_hash(&self, h: u32) -> bool {
        Self::slice_may_contain_hash(&self.bits, h)
    }

    /// Returns `true` if all `hashes` may be present (`false` guarantees at least one is absent).
    #[inline]
    pub fn may_contain_hashes(&self, hashes: &[u32]) -> bool {
        hashes.iter().all(|&h| self.may_contain_hash(h))
    }

    /// Returns `true` if `hashes` is empty or at least one hash in `hashes` may be present.
    #[inline]
    pub fn may_contain_any_hash(&self, hashes: &[u32]) -> bool {
        hashes.is_empty() || hashes.iter().any(|&h| self.may_contain_hash(h))
    }

    /// Bitwise-ORs `other` into `self` when both blooms share the exact same byte length.
    ///
    /// Returns `false` if their lengths differ (leaving `self` unchanged).
    pub fn merge_same_size(&mut self, other: &Self) -> bool {
        if self.bits.len() != other.bits.len() {
            return false;
        }
        for (dst, &src) in self.bits.iter_mut().zip(other.bits.iter()) {
            *dst |= src;
        }
        true
    }

    /// Fraction of set bits in `0.0..=1.0`.
    pub fn bit_density(&self) -> f64 {
        let ones: usize = self.bits.iter().map(|b| b.count_ones() as usize).sum();
        (ones as f64) / ((self.bits.len() * 8) as f64)
    }

    /// Folds the filter in half by OR-ing the upper half into the lower half.
    ///
    /// Valid when `self.bits.len() > MIN_TRIGRAM_BLOOM_BYTES`; the result is bit-identical
    /// to inserting the same trigrams directly into a half-sized [`TrigramBloom`].
    pub fn fold_half(&self) -> Self {
        if self.bits.len() <= MIN_TRIGRAM_BLOOM_BYTES {
            return self.clone();
        }
        let half = self.bits.len() / 2;
        let mut out = Vec::with_capacity(half);
        for i in 0..half {
            out.push(self.bits[i] | self.bits[i + half]);
        }
        Self { bits: out }
    }
}

/// Scatters precomputed 32-bit trigram hashes into `ptr[0..=(bit_mask >> 3)]`.
///
/// # Safety
/// Caller must guarantee `bit_mask == bits.len() * 8 - 1` where `bits.len()` is a non-zero
/// power of two and `ptr` is valid for writes across `bits.len()` bytes.
#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little",
    not(miri)
))]
#[inline(always)]
unsafe fn scatter_trigram_hashes(ptr: *mut u8, bit_mask: usize, hashes: &[u32]) {
    for &h in hashes {
        let p1 = (h as usize) & bit_mask;
        let p2 = (h.rotate_right(16) as usize) & bit_mask;
        // SAFETY: `p1 <= bit_mask == bits.len() * 8 - 1`, so `(p1 >> 3) < bits.len()`,
        // and likewise `(p2 >> 3) < bits.len()`.
        unsafe {
            *ptr.add(p1 >> 3) |= 1u8 << (p1 & 7);
            *ptr.add(p2 >> 3) |= 1u8 << (p2 & 7);
        }
    }
}

fn ascii_lowercase_scalar(src: &[u8], dst: &mut [u8]) {
    for (out, &b) in dst.iter_mut().zip(src) {
        *out = b.to_ascii_lowercase();
    }
}

#[cfg(all(target_arch = "x86_64", not(miri)))]
#[target_feature(enable = "avx2")]
unsafe fn ascii_lowercase_avx2(src: &[u8], dst: &mut [u8]) {
    use std::arch::x86_64::*;

    debug_assert_eq!(src.len(), dst.len());
    let len = src.len().min(dst.len());
    // Map 'A'..='Z' (0x41..=0x5A) to -128..=-103 via wrapping +0x3F so signed
    // `cmpgt(-102, x)` selects strictly 'A'..='Z' and leaves non-ASCII untouched.
    let offset = _mm256_set1_epi8(0x3Fi8);
    let upper_bound = _mm256_set1_epi8(-102i8);
    let bit20 = _mm256_set1_epi8(0x20i8);

    let full_chunks = len / 32;
    for i in 0..full_chunks {
        let byte_off = i * 32;
        // SAFETY: `i * 32 + 32 <= len <= min(src.len(), dst.len())`; unaligned load/store are valid.
        unsafe {
            let v = _mm256_loadu_si256(src.as_ptr().add(byte_off) as *const __m256i);
            let shifted = _mm256_add_epi8(v, offset);
            let is_upper = _mm256_cmpgt_epi8(upper_bound, shifted);
            let lowered = _mm256_or_si256(v, _mm256_and_si256(is_upper, bit20));
            _mm256_storeu_si256(dst.as_mut_ptr().add(byte_off) as *mut __m256i, lowered);
        }
    }

    let rem_start = full_chunks * 32;
    if rem_start < len {
        ascii_lowercase_scalar(&src[rem_start..len], &mut dst[rem_start..len]);
    }
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little",
    not(miri)
))]
#[target_feature(enable = "neon")]
fn ascii_lowercase_neon(src: &[u8], dst: &mut [u8]) {
    use std::arch::aarch64::*;

    debug_assert_eq!(src.len(), dst.len());
    let len = src.len().min(dst.len());
    let cap_a = vdupq_n_u8(b'A');
    let alpha_len = vdupq_n_u8(26);
    let bit20 = vdupq_n_u8(0x20);

    let full_chunks = len / 16;
    for i in 0..full_chunks {
        let byte_off = i * 16;
        // SAFETY: `i * 16 + 16 <= len <= min(src.len(), dst.len())`; byte load allows any alignment.
        let v = unsafe { vld1q_u8(src.as_ptr().add(byte_off)) };
        let is_upper = vcltq_u8(vsubq_u8(v, cap_a), alpha_len);
        let lowered = vorrq_u8(v, vandq_u8(is_upper, bit20));
        // SAFETY: `i * 16 + 16 <= len <= dst.len()`; byte store allows any alignment.
        unsafe {
            vst1q_u8(dst.as_mut_ptr().add(byte_off), lowered);
        }
    }

    let rem_start = full_chunks * 16;
    if rem_start < len {
        ascii_lowercase_scalar(&src[rem_start..len], &mut dst[rem_start..len]);
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn trigram_ascii_lowercase_simd_matches_scalar_preserves_utf8() {
        // Test every single byte value 0..=255 multiple times across 32-byte boundaries.
        let mut all_bytes: Vec<u8> = (0..=255u8).collect();
        all_bytes
            .extend_from_slice("Hello Café ÜBER Ñoño 🚀 JSON: {\"KEY\": \"VALUE\"}!".as_bytes());

        let mut simd_out = Vec::new();
        ascii_lowercase_into(&all_bytes, &mut simd_out);

        let mut scalar_out = vec![0u8; all_bytes.len()];
        ascii_lowercase_scalar(&all_bytes, &mut scalar_out);
        assert_eq!(simd_out, scalar_out);

        // Verify UTF-8 non-ASCII bytes are untouched (e.g. 'Ü' = [0xC3, 0x9C] stays uppercase UTF-8).
        let text = "ÜBER_Café_ABC";
        ascii_lowercase_into(text.as_bytes(), &mut simd_out);
        assert_eq!(simd_out, "Über_café_abc".as_bytes());

        // Verify ascii_only filtering skips non-ASCII trigrams for ILIKE.
        let mut ilike_hashes = Vec::new();
        extract_trigram_hashes("Üabc".as_bytes(), true, &mut ilike_hashes);
        // 'Ü' is 2 bytes (0xC3, 0x9C), so only "abc" has all bytes < 128.
        assert_eq!(ilike_hashes.len(), 1);
        assert_eq!(ilike_hashes[0], trigram_hash(b'a', b'b', b'c'));

        // TrigramBloom roundtrip and query check.
        let mut tb = TrigramBloom::new(256);
        tb.insert_bytes(b"Authorization: Bearer SECRET_TOKEN_123");
        assert!(tb.bit_density() > 0.0 && tb.bit_density() < 0.5);

        let mut tb_from_hashes = TrigramBloom::new(256);
        let mut all_tris = Vec::new();
        extract_trigram_hashes(
            b"Authorization: Bearer SECRET_TOKEN_123",
            false,
            &mut all_tris,
        );
        tb_from_hashes.insert_hashes(&all_tris);
        assert_eq!(tb_from_hashes, tb);

        let mut needle_hashes = Vec::new();
        extract_trigram_hashes(b"bearer secret", true, &mut needle_hashes);
        assert!(tb.may_contain_hashes(&needle_hashes));
        assert!(
            needle_hashes
                .iter()
                .all(|&h| TrigramBloom::slice_may_contain_hash(tb.as_bytes(), h))
        );

        let mut missing_hashes = Vec::new();
        extract_trigram_hashes(b"nonexistent_xyz", true, &mut missing_hashes);
        assert!(!tb.may_contain_hashes(&missing_hashes));
        assert!(
            !missing_hashes
                .iter()
                .all(|&h| TrigramBloom::slice_may_contain_hash(tb.as_bytes(), h))
        );
        // Empty or non-power-of-two slices conservatively return true.
        assert!(TrigramBloom::slice_may_contain_hash(&[], missing_hashes[0]));
        assert!(TrigramBloom::slice_may_contain_hash(
            &[0u8; 300],
            missing_hashes[0]
        ));

        let round = TrigramBloom::from_bytes(tb.as_bytes().to_vec()).unwrap();
        assert_eq!(round, tb);
        assert!(matches!(
            TrigramBloom::from_bytes(vec![0u8; 300]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            TrigramBloom::from_bytes(vec![0u8; 128]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            TrigramBloom::from_bytes(vec![0u8; 65_536]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(TrigramBloom::from_bytes(vec![0u8; 32_768]).is_ok());
        assert!(TrigramBloom::from_bytes(vec![0u8; 16_384]).is_ok());
    }

    #[test]
    fn trigram_bloom_32kib_roundtrip() {
        let mut bloom = TrigramBloom::new(32_768);
        assert_eq!(bloom.as_bytes().len(), 32_768);
        let sample = b"{\"role\":\"user\",\"content\":\"32 KiB pack trigram bloom roundtrip\"}";
        bloom.insert_bytes(sample);
        let round = TrigramBloom::from_bytes(bloom.as_bytes().to_vec()).unwrap();
        assert_eq!(round, bloom);
        let mut hashes = Vec::new();
        extract_trigram_hashes(b"32 kib pack trigram", true, &mut hashes);
        assert!(round.may_contain_hashes(&hashes));
        assert!(matches!(
            TrigramBloom::from_bytes(vec![0u8; 65_536]),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn trigram_bloom_fold_half_matches_direct_half_sized_insert() {
        let sample =
            b"{\"role\":\"assistant\",\"content\":\"Tool call trace: Bearer TOKEN_ABC_12345\"}";
        let mut big = TrigramBloom::new(16_384);
        big.insert_bytes(sample);

        let folded_8192 = big.fold_half();
        let mut direct_8192 = TrigramBloom::new(8_192);
        direct_8192.insert_bytes(sample);
        assert_eq!(folded_8192.as_bytes(), direct_8192.as_bytes());

        let folded_4096 = folded_8192.fold_half();
        let mut direct_4096 = TrigramBloom::new(4_096);
        direct_4096.insert_bytes(sample);
        assert_eq!(folded_4096.as_bytes(), direct_4096.as_bytes());

        let folded_2048 = folded_4096.fold_half();
        let mut direct_2048 = TrigramBloom::new(2048);
        direct_2048.insert_bytes(sample);
        assert_eq!(folded_2048.as_bytes(), direct_2048.as_bytes());

        let folded_1024 = folded_2048.fold_half();
        let mut direct_1024 = TrigramBloom::new(1024);
        direct_1024.insert_bytes(sample);
        assert_eq!(folded_1024.as_bytes(), direct_1024.as_bytes());

        let folded_256 = folded_1024.fold_half().fold_half();
        let mut direct_256 = TrigramBloom::new(256);
        direct_256.insert_bytes(sample);
        assert_eq!(folded_256.as_bytes(), direct_256.as_bytes());
    }

    proptest! {
        #[test]
        fn proptest_ascii_lowercase_parity(bytes in prop::collection::vec(any::<u8>(), 0..=512)) {
            let mut simd_out = Vec::new();
            ascii_lowercase_into(&bytes, &mut simd_out);
            let mut scalar_out = vec![0u8; bytes.len()];
            ascii_lowercase_scalar(&bytes, &mut scalar_out);
            prop_assert_eq!(simd_out, scalar_out);
        }

        #[test]
        fn proptest_trigram_bloom_zero_false_negatives(
            haystack in prop::collection::vec(any::<u8>(), 3..=256),
            start in 0usize..=250,
            len in 3usize..=32,
        ) {
            if start < haystack.len() {
                let end = (start + len).min(haystack.len());
                let needle = &haystack[start..end];
                if needle.len() >= 3 {
                    let mut tb = TrigramBloom::new(512);
                    tb.insert_bytes(&haystack);
                    let mut hashes = Vec::new();
                    extract_trigram_hashes(needle, true, &mut hashes);
                    prop_assert!(tb.may_contain_hashes(&hashes));
                }
            }
        }

        #[test]
        fn proptest_trigram_bloom_simd_scalar_parity(
            bytes in prop::collection::vec(any::<u8>(), 0..=512),
            cap_shift in 0usize..=7,
        ) {
            let cap = 256usize << cap_shift;
            let mut simd = TrigramBloom::new(cap);
            let mut scalar = TrigramBloom::new(cap);
            simd.insert_bytes(&bytes);
            scalar.insert_bytes_scalar(&bytes);
            prop_assert_eq!(simd.as_bytes(), scalar.as_bytes());
        }
    }

    #[test]
    fn pass14a_ascii_lowercase_append_unaligned_prefixes_and_empty_src() {
        let src: Vec<u8> = (0u8..=255).collect();
        let expected_src: Vec<u8> = src.iter().map(u8::to_ascii_lowercase).collect();
        for prefix_len in 0usize..=33 {
            let prefix: Vec<u8> = (0..prefix_len).map(|i| b'A' + (i as u8 % 26)).collect();
            let mut dst = prefix.clone();
            ascii_lowercase_append(&[], &mut dst);
            assert_eq!(dst, prefix);
            ascii_lowercase_append(&src, &mut dst);
            assert_eq!(&dst[..prefix_len], prefix.as_slice());
            assert_eq!(&dst[prefix_len..], expected_src.as_slice());
        }
    }

    #[test]
    fn contains_kelvin_or_long_s_matches_scalar_oracle_on_utf8_edge_cases() {
        fn scalar_oracle(bytes: &[u8]) -> bool {
            if bytes.is_ascii() {
                return false;
            }
            let mut i = 0usize;
            while i + 1 < bytes.len() {
                let b = bytes[i];
                if b == 0xC5 && bytes[i + 1] == 0xBF {
                    return true;
                }
                if b == 0xE2 && i + 2 < bytes.len() && bytes[i + 1] == 0x84 && bytes[i + 2] == 0xAA
                {
                    return true;
                }
                if b == 0xE1
                    && i + 2 < bytes.len()
                    && bytes[i + 1] == 0xB2
                    && (0x80..=0x88).contains(&bytes[i + 2])
                {
                    return true;
                }
                i += 1;
            }
            false
        }

        let cases: &[(&[u8], bool)] = &[
            // Empty & pure ASCII.
            (b"", false),
            (b"a", false),
            (b"pure ascii payload with Kelvin and long s words", false),
            // Non-ASCII Spanish / Russian / Chinese / emoji without target code points.
            ("¡Hola señor! Café crème, über niño.".as_bytes(), false),
            ("Привет, мир! Тестовая строка.".as_bytes(), false),
            ("你好世界，这是一个测试字符串。".as_bytes(), false),
            ("🚀✨🔥 JSON: {\"k\":\"v\"}".as_bytes(), false),
            // False-positive 0xC5 / 0xE2 / 0xE1 lead bytes.
            ("Łódź".as_bytes(), false), // Ł = [0xC5, 0x81]
            ("a—b".as_bytes(), false),  // — = [0xE2, 0x80, 0x94]
            ("Ᲊ".as_bytes(), false),    // Ᲊ = [0xE1, 0xB2, 0x89]
            // False-positive lead bytes followed later by target code points.
            (b"\xC5\x81\xC5\xBF", true),
            (b"\xE2\x80\x94\xE2\x84\xAA", true),
            (b"\xE1\xB2\x89\xE1\xB2\x80", true),
            // Overlapping lead bytes.
            (b"\xC5\xC5\xBF", true),
            (b"\xE2\xE1\xB2\x80", true),
            (b"\xE2\x84\xE2\x84\xAA", true),
            (b"\xE1\xB2\xE1\xB2\x88", true),
            // Target code points at start / middle / end.
            ("Kelvin".as_bytes(), true),
            ("abcKxyz".as_bytes(), true),
            ("abcK".as_bytes(), true),
            ("ſhort".as_bytes(), true),
            ("abcſxyz".as_bytes(), true),
            ("abcſ".as_bytes(), true),
            ("ᲀabc".as_bytes(), true),
            ("abcᲀxyz".as_bytes(), true),
            ("abcᲈ".as_bytes(), true),
            // All 9 Church Slavonic code points U+1C80..=U+1C88.
            ("ᲀ".as_bytes(), true),
            ("ᲁ".as_bytes(), true),
            ("ᲂ".as_bytes(), true),
            ("ᲃ".as_bytes(), true),
            ("ᲄ".as_bytes(), true),
            ("ᲅ".as_bytes(), true),
            ("ᲆ".as_bytes(), true),
            ("ᲇ".as_bytes(), true),
            ("ᲈ".as_bytes(), true),
            // Truncated trailing sequences.
            (b"prefix\xC5", false),
            (b"prefix\xE2", false),
            (b"prefix\xE2\x84", false),
            (b"prefix\xE1", false),
            (b"prefix\xE1\xB2", false),
            (b"\xC5", false),
            (b"\xE2\x84", false),
            (b"\xE1\xB2", false),
        ];

        for &(bytes, expected) in cases {
            assert_eq!(
                contains_kelvin_or_long_s(bytes),
                expected,
                "expected {expected} for {bytes:?}"
            );
            assert_eq!(
                contains_kelvin_or_long_s(bytes),
                scalar_oracle(bytes),
                "oracle mismatch for {bytes:?}"
            );
        }

        // Long non-ASCII buffer exercising multi-block SIMD scanning with target at the tail.
        let mut long = "Café—Łódź—Привет—你好—".repeat(16).into_bytes();
        assert!(!contains_kelvin_or_long_s(&long));
        assert!(!scalar_oracle(&long));
        long.extend_from_slice("K".as_bytes());
        assert!(contains_kelvin_or_long_s(&long));
        assert!(scalar_oracle(&long));
    }

    #[test]
    fn insert_bytes_simd_matches_scalar_across_all_sizes_and_lengths() {
        let pattern: Vec<u8> = b"AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_{}\"':,."
            .iter()
            .copied()
            .chain("Café_ÜBER_Привет_🚀".bytes())
            .collect();
        let mut big_input = Vec::with_capacity(4096);
        while big_input.len() < 4096 {
            big_input.extend_from_slice(&pattern);
        }
        big_input.truncate(4096);

        let mut lengths: Vec<usize> = (0..=96).collect();
        lengths.push(4096);

        for &bloom_size in &[256usize, 512, 2048, 8192, 32_768] {
            for &len in &lengths {
                let input = &big_input[..len];
                let mut simd = TrigramBloom::new(bloom_size);
                let mut scalar = TrigramBloom::new(bloom_size);
                simd.insert_bytes(input);
                scalar.insert_bytes_scalar(input);
                assert_eq!(
                    simd.as_bytes(),
                    scalar.as_bytes(),
                    "mismatch for bloom_size={bloom_size}, len={len}"
                );
            }
        }
    }

    #[test]
    fn insert_bytes_ilike_folded_detects_fold_sequences_at_every_tail_offset() {
        let sequences: &[&[u8]] = &[
            &[0xC5, 0xBF],       // ſ (U+017F)
            &[0xE2, 0x84, 0xAA], // K (U+212A)
            &[0xE1, 0xB2, 0x80], // ᲀ (U+1C80)
        ];
        let lengths = [3usize, 4, 15, 16, 17, 18, 24, 31, 32, 33, 34, 35, 48, 65];

        for &seq in sequences {
            for &len in &lengths {
                let max_off = len - seq.len();
                let mut offsets = vec![0usize, max_off / 2, max_off];
                offsets.sort_unstable();
                offsets.dedup();

                for off in offsets {
                    let mut buf = vec![b'A'; len];
                    for (idx, b) in buf.iter_mut().enumerate() {
                        *b = b'A' + (idx as u8 % 26);
                    }
                    buf[off..off + seq.len()].copy_from_slice(seq);

                    let mut actual = TrigramBloom::new(1024);
                    actual.insert_bytes_ilike_folded(&buf);

                    let mut expected = TrigramBloom::new(1024);
                    expected.insert_bytes_scalar(&buf);
                    let mut folded = Vec::new();
                    ascii_lowercase_fold_ks_into(&buf, &mut folded);
                    expected.insert_bytes_scalar(&folded);

                    assert_eq!(
                        actual.as_bytes(),
                        expected.as_bytes(),
                        "folded mismatch for seq={seq:?}, len={len}, off={off}"
                    );
                }
            }
        }
    }

    #[test]
    fn insert_bytes_detect_fold_returns_false_for_ascii_and_unrelated_utf8() {
        let mut bloom = TrigramBloom::new(256);

        // len < 3 must always return false, including 2-byte "ſ".
        assert!(!bloom.insert_bytes_detect_fold(b""));
        assert!(!bloom.insert_bytes_detect_fold(b"a"));
        assert!(!bloom.insert_bytes_detect_fold(b"ab"));
        assert!(!bloom.insert_bytes_detect_fold("ſ".as_bytes()));
        assert!(!bloom.insert_bytes_detect_fold(b"\xC5\xBF"));

        // Pure ASCII of various lengths (including multi-block SIMD lengths).
        let long_ascii = b"Authorization: Bearer TOKEN_12345_ABCDEFGHIJKLMNOPQRSTUVWXYZ".repeat(4);
        assert!(!bloom.insert_bytes_detect_fold(b"abc"));
        assert!(!bloom.insert_bytes_detect_fold(&long_ascii));

        // Unrelated UTF-8 without 0xC5 / 0xE1 / 0xE2.
        assert!(!bloom.insert_bytes_detect_fold("привет".as_bytes()));
        assert!(!bloom.insert_bytes_detect_fold("café".as_bytes()));
        assert!(!bloom.insert_bytes_detect_fold("🚀".as_bytes()));
        let long_utf8 = "привет_café_🚀_".repeat(8).into_bytes();
        assert!(!bloom.insert_bytes_detect_fold(&long_utf8));

        // Lead byte 0xC5 / 0xE1 / 0xE2 anywhere in len >= 3, including the final 2 bytes.
        for &lead in &[0xC5u8, 0xE1u8, 0xE2u8] {
            for &len in &[3usize, 16, 17, 32, 33, 34, 48] {
                for pos in [0usize, len / 2, len - 2, len - 1] {
                    let mut buf = vec![b'a'; len];
                    buf[pos] = lead;
                    assert!(
                        bloom.insert_bytes_detect_fold(&buf),
                        "expected true for lead={lead:#x}, len={len}, pos={pos}"
                    );
                }
            }
        }
    }

    #[test]
    fn simd_matches_scalar_for_small_and_large_blooms() {
        let mut mixed = Vec::with_capacity(160);
        let chunk =
            "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_{}\"':,.Café_ÜBER_Привет_🚀ſKᲀ".as_bytes();
        while mixed.len() < 160 {
            mixed.extend_from_slice(chunk);
        }
        mixed.truncate(160);

        // Also test a buffer starting with fold-lead bytes and a pure-ASCII buffer.
        let mut fold_first = Vec::with_capacity(160);
        fold_first.extend_from_slice("ſKᲀ".as_bytes());
        fold_first.extend_from_slice(&mixed[..160 - fold_first.len()]);

        let mut pure_ascii = Vec::with_capacity(160);
        let ascii_chunk =
            b"Authorization: Bearer SECRET_TOKEN_0123456789_abcdefghijklmnopqrstuvwxyz";
        while pure_ascii.len() < 160 {
            pure_ascii.extend_from_slice(ascii_chunk);
        }
        pure_ascii.truncate(160);

        for &bloom_size in &[256usize, 4_096, 8_192, 16_384, 32_768] {
            for pattern in [&mixed, &fold_first, &pure_ascii] {
                for len in 0usize..=160 {
                    let input = &pattern[..len];
                    let mut simd = TrigramBloom::new(bloom_size);
                    let mut scalar = TrigramBloom::new(bloom_size);
                    let simd_fold = simd.insert_bytes_detect_fold(input);
                    let scalar_fold = scalar.insert_bytes_scalar(input);
                    assert_eq!(
                        simd_fold, scalar_fold,
                        "fold_lead mismatch for bloom_size={bloom_size}, len={len}"
                    );
                    assert_eq!(
                        simd.as_bytes(),
                        scalar.as_bytes(),
                        "bloom mismatch for bloom_size={bloom_size}, len={len}"
                    );
                }
            }
        }
    }

    #[test]
    fn trigram_bloom_fold_to_matches_fresh_smaller_bloom_bit_for_bit() {
        let mut large = TrigramBloom::new(32_768);
        let mut fresh_4k = TrigramBloom::new(4_096);
        let samples = [
            "openai.chat.completions",
            "User_Prompt_With_UPPER_and_lower_123",
            "Café_ÜBER_Привет_🚀",
            "ſpecial_Kelvin_ᲀcyrillic_ILIKE",
            "{\"model\":\"gpt-4o\",\"temperature\":0.7,\"messages\":[{\"role\":\"user\"}]}",
        ];
        for i in 0..500usize {
            let s = format!("{}_idx_{i}_{}", samples[i % samples.len()], i * 31);
            large.insert_bytes_ilike_folded(s.as_bytes());
            fresh_4k.insert_bytes_ilike_folded(s.as_bytes());
        }
        let folded = large.fold_to(4_096).unwrap();
        assert_eq!(folded.as_bytes(), fresh_4k.as_bytes());

        // No-op when already <= target_bytes; error on invalid sizes.
        assert_eq!(folded.fold_to(8_192).unwrap().as_bytes(), folded.as_bytes());
        assert!(folded.fold_to(0).is_err());
        assert!(folded.fold_to(128).is_err());
        assert!(folded.fold_to(3000).is_err());
        assert!(folded.fold_to(65_536).is_err());
    }
}
