//! Packed bitset module for `cetra-format`.

use crate::FormatError;

/// Packed bitset storing `len` bits in little-endian `u64` words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitmap {
    words: Vec<u64>,
    len: usize,
}

fn clear_trailing_bits(words: &mut [u64], len: usize) {
    if len == 0 {
        for w in words.iter_mut() {
            *w = 0;
        }
        return;
    }
    let rem = len % 64;
    if rem != 0
        && let Some(last) = words.last_mut()
    {
        let mask = (1u64 << rem) - 1;
        *last &= mask;
    }
}

impl Bitmap {
    /// Creates an empty bitmap with capacity for at least `bits` bits.
    pub fn with_capacity(bits: usize) -> Self {
        Self {
            words: Vec::with_capacity(bits.div_ceil(64)),
            len: 0,
        }
    }

    /// Creates an all-zero bitmap of `len` bits.
    pub fn new_zeroed(len: usize) -> Self {
        let words_len = len.div_ceil(64);
        Self {
            words: vec![0; words_len],
            len,
        }
    }

    /// Creates an all-one bitmap of `len` bits.
    pub fn new_ones(len: usize) -> Self {
        let words_len = len.div_ceil(64);
        let mut words = vec![!0u64; words_len];
        clear_trailing_bits(&mut words, len);
        Self { words, len }
    }

    /// Builds a bitmap from a slice of booleans.
    pub fn from_bools(bools: &[bool]) -> Self {
        let len = bools.len();
        let words_len = len.div_ceil(64);
        let mut words = vec![0u64; words_len];
        for (i, &b) in bools.iter().enumerate() {
            if b {
                words[i / 64] |= 1u64 << (i % 64);
            }
        }
        clear_trailing_bits(&mut words, len);
        Self { words, len }
    }

    /// Builds a bitmap from little-endian bytes.
    ///
    /// Returns `FormatError::Corrupt` if `bytes.len() != len.div_ceil(8)` or unused
    /// high bits in the final byte are non-zero.
    pub fn from_bytes(bytes: &[u8], len: usize) -> Result<Self, FormatError> {
        if bytes.len() != len.div_ceil(8) {
            return Err(FormatError::Corrupt {
                reason: "bitmap byte count does not match length",
            });
        }
        let rem = len % 8;
        if rem != 0
            && let Some(&last) = bytes.last()
        {
            let mask = (1u8 << rem) - 1;
            if (last & !mask) != 0 {
                return Err(FormatError::Corrupt {
                    reason: "bitmap byte has non-zero trailing bits",
                });
            }
        }
        let words_len = len.div_ceil(64);
        let mut words = vec![0u64; words_len];
        for (i, &b) in bytes.iter().enumerate() {
            let word_idx = i / 8;
            let byte_shift = (i % 8) * 8;
            if word_idx < words.len() {
                words[word_idx] |= (b as u64) << byte_shift;
            }
        }
        Ok(Self { words, len })
    }

    /// Builds a bitmap from raw `u64` words.
    ///
    /// Returns `FormatError::Corrupt` if `words.len() != len.div_ceil(64)` or unused
    /// high bits in the final word are non-zero.
    pub fn from_words(words: Vec<u64>, len: usize) -> Result<Self, FormatError> {
        if words.len() != len.div_ceil(64) {
            return Err(FormatError::Corrupt {
                reason: "bitmap word count does not match length",
            });
        }
        let rem = len % 64;
        if rem != 0
            && let Some(&last) = words.last()
        {
            let mask = (1u64 << rem) - 1;
            if (last & !mask) != 0 {
                return Err(FormatError::Corrupt {
                    reason: "bitmap word has non-zero trailing bits",
                });
            }
        }
        Ok(Self { words, len })
    }

    /// Consumes the bitmap and returns its packed `u64` words zero-copy.
    pub fn into_words(self) -> Vec<u64> {
        self.words
    }

    /// Raw backing words.
    #[inline(always)]
    pub fn words(&self) -> &[u64] {
        &self.words
    }

    /// Serializes to little-endian bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let byte_len = self.len.div_ceil(8);
        let mut bytes = vec![0u8; byte_len];
        for (i, b) in bytes.iter_mut().enumerate() {
            let word_idx = i / 8;
            let byte_shift = (i % 8) * 8;
            if word_idx < self.words.len() {
                *b = (self.words[word_idx] >> byte_shift) as u8;
            }
        }
        bytes
    }

    /// Total number of bits.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// True when `len == 0`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns bit at `idx` (`false` if out of bounds).
    #[inline(always)]
    pub fn get(&self, idx: usize) -> bool {
        if idx >= self.len {
            return false;
        }
        (self.words[idx / 64] & (1u64 << (idx % 64))) != 0
    }

    /// Sets bit `idx`; returns `Err(FormatError::BoundsExceeded { reason: "bitmap index out of bounds" })`
    /// when `idx >= len`.
    #[inline(always)]
    pub fn set(&mut self, idx: usize, value: bool) -> Result<(), FormatError> {
        if idx >= self.len {
            return Err(FormatError::BoundsExceeded {
                reason: "bitmap index out of bounds",
            });
        }
        let w = &mut self.words[idx / 64];
        let bit = 1u64 << (idx % 64);
        if value {
            *w |= bit;
        } else {
            *w &= !bit;
        }
        Ok(())
    }

    /// Appends one bit.
    pub fn push(&mut self, value: bool) {
        let idx = self.len;
        self.len += 1;
        let words_len = self.len.div_ceil(64);
        if words_len > self.words.len() {
            self.words.push(0);
        }
        if value {
            let _ = self.set(idx, true);
        }
    }

    /// Number of set bits (`1`).
    pub fn count_ones(&self) -> usize {
        self.words.iter().map(|w| w.count_ones() as usize).sum()
    }

    /// Number of clear bits (`0`).
    pub fn count_zeros(&self) -> usize {
        self.len - self.count_ones()
    }

    /// True if all `len` bits are `0`.
    #[inline]
    pub fn all_zeros(&self) -> bool {
        if self.len == 0 {
            return true;
        }
        self.count_ones() == 0
    }

    /// True if all `len` bits are `1`.
    #[inline]
    pub fn all_ones(&self) -> bool {
        if self.len == 0 {
            return true;
        }
        self.count_ones() == self.len
    }

    /// Bitwise AND; returns `FormatError::InvalidBatch` on length mismatch.
    pub fn and(&self, other: &Self) -> Result<Self, FormatError> {
        if self.len != other.len {
            return Err(FormatError::InvalidBatch {
                reason: "bitmap length mismatch for AND",
            });
        }
        let mut words: Vec<u64> = self
            .words
            .iter()
            .zip(&other.words)
            .map(|(&a, &b)| a & b)
            .collect();
        clear_trailing_bits(&mut words, self.len);
        Ok(Self {
            words,
            len: self.len,
        })
    }

    /// Bitwise OR; returns `FormatError::InvalidBatch` on length mismatch.
    pub fn or(&self, other: &Self) -> Result<Self, FormatError> {
        if self.len != other.len {
            return Err(FormatError::InvalidBatch {
                reason: "bitmap length mismatch for OR",
            });
        }
        let mut words: Vec<u64> = self
            .words
            .iter()
            .zip(&other.words)
            .map(|(&a, &b)| a | b)
            .collect();
        clear_trailing_bits(&mut words, self.len);
        Ok(Self {
            words,
            len: self.len,
        })
    }

    /// Bitwise NOT.
    ///
    /// Masks off unused trailing high bits (`>= self.len()`) in the final `u64` word so
    /// `count_ones()`, `all_ones()`, `PartialEq`, and `into_words()`/`from_words()` invariants hold.
    pub fn not(&self) -> Self {
        let mut words: Vec<u64> = self.words.iter().map(|w| !w).collect();
        clear_trailing_bits(&mut words, self.len);
        Self {
            words,
            len: self.len,
        }
    }

    /// Slices `offset..offset + len`; returns `FormatError::BoundsExceeded` if `offset + len > self.len()`.
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError> {
        if offset.checked_add(len).is_none_or(|end| end > self.len) {
            return Err(FormatError::BoundsExceeded {
                reason: "bitmap slice out of bounds",
            });
        }
        let mut res = Self::new_zeroed(len);
        for i in 0..len {
            res.set(i, self.get(offset + i))?;
        }
        Ok(res)
    }

    /// Iterates indices of all set bits in ascending order.
    #[inline]
    pub fn iter_ones(&self) -> impl Iterator<Item = usize> + '_ {
        BitmapIter {
            bitmap: self,
            word_idx: 0,
            bit_idx: 0,
            current_word: self.words.first().copied().unwrap_or(0),
        }
    }

    /// Deterministic logical byte footprint.
    pub fn memory_bytes(&self) -> usize {
        self.words.len() * 8
    }
}

struct BitmapIter<'a> {
    bitmap: &'a Bitmap,
    word_idx: usize,
    bit_idx: usize,
    current_word: u64,
}

impl Iterator for BitmapIter<'_> {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        while self.current_word == 0 {
            self.word_idx += 1;
            if self.word_idx >= self.bitmap.words.len() {
                return None;
            }
            self.current_word = self.bitmap.words[self.word_idx];
            self.bit_idx = self.word_idx * 64;
        }
        let tz = self.current_word.trailing_zeros() as usize;
        let pos = self.bit_idx + tz;
        if pos >= self.bitmap.len {
            return None;
        }
        self.current_word &= self.current_word - 1;
        Some(pos)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn set_out_of_bounds_returns_bounds_exceeded() {
        let mut bm = Bitmap::new_zeroed(5);
        let err = bm.set(5, true).unwrap_err();
        assert!(matches!(
            err,
            FormatError::BoundsExceeded {
                reason: "bitmap index out of bounds"
            }
        ));

        let mut empty = Bitmap::new_zeroed(0);
        let err_empty = empty.set(0, true).unwrap_err();
        assert!(matches!(
            err_empty,
            FormatError::BoundsExceeded {
                reason: "bitmap index out of bounds"
            }
        ));

        let slice_err = bm.slice(3, 3).unwrap_err();
        assert!(matches!(slice_err, FormatError::BoundsExceeded { .. }));
    }

    #[test]
    fn from_bytes_and_from_words_reject_nonzero_trailing_bits_and_bad_lengths() {
        assert!(matches!(
            Bitmap::from_bytes(&[0xFF], 5),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            Bitmap::from_bytes(&[0x1F, 0x00], 5),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(Bitmap::from_bytes(&[0x1F], 5).is_ok());

        assert!(matches!(
            Bitmap::from_words(vec![!0u64], 5),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            Bitmap::from_words(vec![0u64; 2], 5),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(Bitmap::from_words(vec![0x1Fu64], 5).is_ok());
    }

    #[test]
    fn trailing_bits_are_always_zero() {
        for len in [0, 1, 63, 64, 65, 127, 128, 129] {
            let ones = Bitmap::new_ones(len);
            assert_eq!(ones.count_ones(), len);
            assert!(ones.all_ones());
            let inverted = ones.not();
            assert!(inverted.all_zeros());
            assert_eq!(inverted.not(), ones);
            let words = ones.clone().into_words();
            assert_eq!(Bitmap::from_words(words, len).unwrap(), ones);
            assert_eq!(Bitmap::from_bytes(&ones.to_bytes(), len).unwrap(), ones);
        }
    }

    proptest! {
        #[test]
        fn round_trip_bytes_words_and_iter_ones(bools in prop::collection::vec(any::<bool>(), 0..=200)) {
            let bm = Bitmap::from_bools(&bools);
            prop_assert_eq!(bm.len(), bools.len());
            let expected: Vec<usize> = bools
                .iter()
                .enumerate()
                .filter_map(|(i, &b)| b.then_some(i))
                .collect();
            let actual: Vec<usize> = bm.iter_ones().collect();
            prop_assert_eq!(&actual, &expected);
            prop_assert_eq!(bm.count_ones(), expected.len());
            prop_assert_eq!(bm.count_zeros(), bools.len() - expected.len());
            prop_assert_eq!(&Bitmap::from_bytes(&bm.to_bytes(), bools.len()).unwrap(), &bm);
            prop_assert_eq!(&Bitmap::from_words(bm.clone().into_words(), bools.len()).unwrap(), &bm);
            prop_assert_eq!(&bm.not().not(), &bm);
            if !bools.is_empty() {
                let mid = bools.len() / 2;
                let sliced = bm.slice(mid, bools.len() - mid).unwrap();
                prop_assert_eq!(sliced, Bitmap::from_bools(&bools[mid..]));
            }
        }
    }
}
