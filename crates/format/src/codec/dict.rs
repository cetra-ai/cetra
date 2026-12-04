//! File-level dictionary builder, `DT01` wire codec, and `Dict` mini-block codec.
//!
//! Supports `L0Fast` insertion-order dictionaries (bounded `<= 4096` entries,
//! bailing out cleanly if exceeded) and `L1Compact` lexicographically sorted
//! dictionaries, plus zero-expansion `DecodedColumn::Dict` pass-through up to 256 KiB.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::BuildHasherDefault;
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct FastSliceHasher(u64);

impl std::hash::Hasher for FastSliceHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0 ^ (bytes.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &c in chunks {
            let v = u64::from_le_bytes(c);
            h = (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        if !rem.is_empty() {
            let mut tail = [0u8; 8];
            tail[..rem.len()].copy_from_slice(rem);
            let v = u64::from_le_bytes(tail);
            h = (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        self.0 = h;
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0 = (self.0 ^ (i as u64)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    #[inline]
    fn finish(&self) -> u64 {
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

use crate::bitmap::Bitmap;
use crate::column::{
    BinaryBuffer, DecodedColumn, DecodedDictColumn, DecodedFlat, DecodedFlatColumn,
    FixedBinaryBuffer, Utf8Buffer,
};
#[cfg(feature = "write")]
use crate::format::compress_guarded;
use crate::format::{Codec, DICT_MAGIC, decompress_checked};
#[cfg(feature = "write")]
use crate::simd::bitpack::{min_bits_u32, pack_u32};
use crate::simd::bitpack::{packed_bytes_len, unpack_u32, unpack_u32_at};
use crate::types::{MAX_FIXED_BINARY_WIDTH, PhysicalType, ScalarValue};
use crate::{FormatError, MAX_BLOCK_RAW_BYTES, MAX_DICT_BYTES};

/// Header length of a `DT01` dictionary section (20 bytes).
pub const DICT_HEADER_LEN: usize = 20;

/// Maximum dictionary `memory_bytes()` for zero-expansion `DecodedColumn::Dict` pass-through (256 KiB).
pub const DICT_PASSTHROUGH_MAX_BYTES: usize = 256 * 1024;

/// Maximum distinct entries permitted in an `L0Fast` dictionary.
pub const L0_DICT_MAX_ENTRIES: usize = 4_096;

/// Value representation inside a [`FileDict`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DictValueKind {
    /// UTF-8 variable-length strings (`wire_tag == 0`).
    Utf8,
    /// Variable-length raw binary bytes (`wire_tag == 1`).
    Binary,
    /// Fixed 8-byte values (`wire_tag == 2`).
    Fixed8,
    /// Fixed 16-byte values (`wire_tag == 3`).
    Fixed16,
    /// Fixed N-byte values (`wire_tag == 4`, `1..=MAX_FIXED_BINARY_WIDTH`, `N != 8 && N != 16`).
    FixedN(u32),
}

impl DictValueKind {
    /// Returns the wire `u8` tag stored at byte 9 of the `DT01` header.
    pub const fn wire_tag(self) -> u8 {
        match self {
            Self::Utf8 => 0,
            Self::Binary => 1,
            Self::Fixed8 => 2,
            Self::Fixed16 => 3,
            Self::FixedN(_) => 4,
        }
    }

    /// Maps a [`PhysicalType`] to its [`DictValueKind`], if dictionary-encodable.
    pub fn from_data_type(dt: &PhysicalType) -> Option<Self> {
        match dt {
            PhysicalType::Utf8 => Some(Self::Utf8),
            PhysicalType::Binary => Some(Self::Binary),
            PhysicalType::FixedSizeBinary(8) => Some(Self::Fixed8),
            PhysicalType::FixedSizeBinary(16) => Some(Self::Fixed16),
            PhysicalType::FixedSizeBinary(w) if (1..=MAX_FIXED_BINARY_WIDTH).contains(w) => {
                Some(Self::FixedN(*w))
            }
            _ => None,
        }
    }
}

/// File-level (or inline-list) dictionary storing distinct non-null entries.
#[derive(Clone, PartialEq)]
pub struct FileDict {
    values: Arc<DecodedFlatColumn>,
    sorted: bool,
    max_entry_len: usize,
}

impl fmt::Debug for FileDict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileDict")
            .field("entry_count", &self.values.len())
            .field("data_type", &self.values.data_type())
            .field("sorted", &self.sorted)
            .field("max_entry_len", &self.max_entry_len)
            .field("memory_bytes", &self.values.memory_bytes())
            .finish()
    }
}

impl FileDict {
    /// Constructs a [`FileDict`] from a validated non-null [`DecodedFlatColumn`].
    ///
    /// Enforces strict ascending order (`prev < cur`) when `sorted == true`, and
    /// entry uniqueness (via HashDoS-safe `HashSet`) when `sorted == false`.
    pub fn from_flat(values: DecodedFlatColumn, sorted: bool) -> Result<Self, FormatError> {
        if values.has_nulls() {
            return Err(FormatError::SchemaMismatch {
                reason: "dictionary values cannot contain nulls",
            });
        }
        if DictValueKind::from_data_type(&values.data_type()).is_none() {
            return Err(FormatError::SchemaMismatch {
                reason: "unsupported dictionary value data type",
            });
        }
        validate_dict_entries(&values, sorted)?;
        let max_entry_len = compute_dict_max_entry_len(&values);
        Ok(Self {
            values: Arc::new(values),
            sorted,
            max_entry_len,
        })
    }

    /// Maximum raw byte length across all entries in this dictionary (`0` if empty).
    #[inline]
    pub(crate) fn max_entry_len(&self) -> usize {
        self.max_entry_len
    }

    /// Underlying [`DecodedFlatColumn`] holding the dictionary entries (`nulls == None`).
    pub fn values(&self) -> &DecodedFlatColumn {
        &self.values
    }

    /// Whether entries are sorted lexicographically by raw byte representation.
    pub fn is_sorted(&self) -> bool {
        self.sorted
    }

    /// Number of dictionary entries.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// True when the dictionary has zero entries.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Deterministic logical heap bytes of the dictionary values.
    pub fn memory_bytes(&self) -> usize {
        self.values.memory_bytes()
    }

    /// [`DictValueKind`] of this dictionary.
    pub fn value_kind(&self) -> DictValueKind {
        match self.values.data() {
            DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => DictValueKind::Utf8,
            DecodedFlat::Binary(_) => DictValueKind::Binary,
            DecodedFlat::FixedSizeBinary(v) => match v.width() {
                8 => DictValueKind::Fixed8,
                16 => DictValueKind::Fixed16,
                w => DictValueKind::FixedN(w),
            },
            _ => unreachable!("validated on construction"),
        }
    }

    /// Returns the raw bytes for dictionary code `code`.
    pub fn entry_bytes(&self, code: u32) -> Option<&[u8]> {
        let idx = code as usize;
        match self.values.data() {
            DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => self
                .values
                .data()
                .as_utf8_raw_parts()
                .and_then(|(offs, bytes)| crate::codec::utf8_bytes_at(offs, bytes, idx)),
            DecodedFlat::Binary(b) => b.get(idx),
            DecodedFlat::FixedSizeBinary(v) => v.get(idx),
            _ => None,
        }
    }

    /// Looks up `target` in the dictionary, using binary search when `sorted == true`.
    pub fn lookup_code(&self, target: &[u8]) -> Option<u32> {
        let len = self.len();
        if len == 0 {
            return None;
        }
        if self.sorted {
            let mut lo = 0usize;
            let mut hi = len;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let entry = self.entry_bytes(mid as u32)?;
                match entry.cmp(target) {
                    Ordering::Less => lo = mid + 1,
                    Ordering::Greater => hi = mid,
                    Ordering::Equal => return Some(mid as u32),
                }
            }
            None
        } else {
            for i in 0..len {
                if self.entry_bytes(i as u32) == Some(target) {
                    return Some(i as u32);
                }
            }
            None
        }
    }

    /// Maps every non-null row of `col` to its code in `self`.
    ///
    /// Returns `Ok(None)` if any non-null value is absent from `self` or if `col`
    /// does not match `self.values().data_type()`.
    pub fn try_map_column(&self, col: &DecodedFlatColumn) -> Result<Option<Vec<u32>>, FormatError> {
        if col.data_type() != self.values.data_type() {
            return Ok(None);
        }
        let n = col.len();
        let nulls = col.nulls();
        let mut codes = Vec::with_capacity(n);

        if !self.sorted || (n >= 128 && self.len() >= 16) {
            let mut map: HashMap<&[u8], u32, BuildHasherDefault<FastSliceHasher>> =
                HashMap::with_capacity_and_hasher(self.len(), BuildHasherDefault::default());
            for i in 0..self.len() {
                if let Some(b) = self.entry_bytes(i as u32) {
                    map.insert(b, i as u32);
                }
            }
            for row in 0..n {
                if nulls.is_some_and(|bm| !bm.get(row)) {
                    codes.push(0);
                    continue;
                }
                let Some(val) = flat_row_bytes(col, row) else {
                    return Ok(None);
                };
                let Some(&code) = map.get(val) else {
                    return Ok(None);
                };
                codes.push(code);
            }
        } else {
            for row in 0..n {
                if nulls.is_some_and(|bm| !bm.get(row)) {
                    codes.push(0);
                    continue;
                }
                let Some(val) = flat_row_bytes(col, row) else {
                    return Ok(None);
                };
                let Some(code) = self.lookup_code(val) else {
                    return Ok(None);
                };
                codes.push(code);
            }
        }

        Ok(Some(codes))
    }

    /// Encodes the dictionary using the `DT01` 20-byte header + guarded compressed body.
    #[cfg(feature = "write")]
    pub fn encode(&self, codec: Codec, zstd_level: i32) -> Result<Vec<u8>, FormatError> {
        let entry_count = u32::try_from(self.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "dictionary entry_count exceeds u32::MAX",
        })?;
        let kind = self.value_kind();

        let mut raw_body = Vec::new();
        match self.values.data() {
            DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
                if let Some((offs, bytes)) = self.values.data().as_utf8_raw_parts() {
                    raw_body.reserve(offs.len() * 4 + bytes.len());
                    for &off in offs {
                        raw_body.extend_from_slice(&off.to_le_bytes());
                    }
                    raw_body.extend_from_slice(bytes);
                }
            }
            DecodedFlat::Binary(b) => {
                raw_body.reserve((b.len() + 1) * 4 + b.bytes().len());
                for &off in b.offsets() {
                    raw_body.extend_from_slice(&off.to_le_bytes());
                }
                raw_body.extend_from_slice(b.bytes());
            }
            DecodedFlat::FixedSizeBinary(v) => {
                if matches!(kind, DictValueKind::FixedN(_)) {
                    raw_body.extend_from_slice(&v.width().to_le_bytes());
                }
                raw_body.extend_from_slice(v.bytes());
            }
            _ => unreachable!("validated on construction"),
        }

        if raw_body.len() > MAX_DICT_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "dictionary raw body exceeds MAX_DICT_BYTES",
            });
        }
        let raw_len = u32::try_from(raw_body.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "dictionary raw_len exceeds u32::MAX",
        })?;

        let (actual_codec, stored_body) = compress_guarded(&raw_body, codec, zstd_level)?;
        let crc = crc32c::crc32c(&stored_body);

        let mut out = Vec::with_capacity(DICT_HEADER_LEN + stored_body.len());
        out.extend_from_slice(&DICT_MAGIC);
        out.extend_from_slice(&entry_count.to_le_bytes());
        out.push(actual_codec as u8);
        out.push(kind.wire_tag());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&raw_len.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&stored_body);
        Ok(out)
    }

    /// Decodes a `DT01` dictionary section, checking bounds & CRC-32C before allocating.
    pub fn decode(bytes: &[u8], sorted: bool) -> Result<Self, FormatError> {
        if bytes.len() < DICT_HEADER_LEN {
            return Err(FormatError::Corrupt {
                reason: "truncated DT01 dictionary header",
            });
        }
        if bytes[0..4] != DICT_MAGIC {
            return Err(FormatError::Corrupt {
                reason: "invalid DT01 dictionary magic",
            });
        }
        let entry_count = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
        let codec = Codec::from_u8(bytes[8])?;
        let kind_tag = bytes[9];
        if kind_tag > 4 {
            return Err(FormatError::Corrupt {
                reason: "unknown dictionary value kind",
            });
        }
        let reserved = u16::from_le_bytes([bytes[10], bytes[11]]);
        if reserved != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero reserved bytes in DT01 header",
            });
        }
        let raw_len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
        let expected_crc = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);

        let stored_body = &bytes[DICT_HEADER_LEN..];
        let actual_crc = crc32c::crc32c(stored_body);
        if actual_crc != expected_crc {
            return Err(FormatError::ChecksumMismatch {
                context: "dictionary section",
            });
        }

        let raw_body = decompress_checked(stored_body, codec, raw_len, MAX_DICT_BYTES)?;
        let data = match kind_tag {
            0 | 1 => {
                let offsets_count =
                    entry_count
                        .checked_add(1)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "dictionary entry_count overflow",
                        })?;
                let offsets_bytes =
                    offsets_count
                        .checked_mul(4)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "dictionary offsets size overflow",
                        })?;
                if raw_body.len() < offsets_bytes {
                    return Err(FormatError::Corrupt {
                        reason: "dictionary raw_len smaller than offset table",
                    });
                }
                let mut offsets = Vec::with_capacity(offsets_count);
                for &chunk in raw_body[..offsets_bytes].as_chunks::<4>().0 {
                    offsets.push(u32::from_le_bytes(chunk));
                }
                let data_bytes = raw_body[offsets_bytes..].to_vec();
                if kind_tag == 0 {
                    DecodedFlat::Utf8(Utf8Buffer::try_new(offsets, data_bytes)?)
                } else {
                    DecodedFlat::Binary(BinaryBuffer::try_new(offsets, data_bytes)?)
                }
            }
            2 => {
                let expected_bytes =
                    entry_count
                        .checked_mul(8)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "dictionary Fixed8 size overflow",
                        })?;
                if raw_body.len() != expected_bytes {
                    return Err(FormatError::Corrupt {
                        reason: "dictionary Fixed8 length mismatch",
                    });
                }
                DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(8, raw_body)?)
            }
            3 => {
                let expected_bytes =
                    entry_count
                        .checked_mul(16)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "dictionary Fixed16 size overflow",
                        })?;
                if raw_body.len() != expected_bytes {
                    return Err(FormatError::Corrupt {
                        reason: "dictionary Fixed16 length mismatch",
                    });
                }
                DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(16, raw_body)?)
            }
            4 => {
                if raw_body.len() < 4 {
                    return Err(FormatError::Corrupt {
                        reason: "truncated FixedN dictionary width prefix",
                    });
                }
                let width =
                    u32::from_le_bytes([raw_body[0], raw_body[1], raw_body[2], raw_body[3]]);
                if width == 0 || width > MAX_FIXED_BINARY_WIDTH || width == 8 || width == 16 {
                    return Err(FormatError::Corrupt {
                        reason: "invalid FixedN dictionary width",
                    });
                }
                let expected_bytes =
                    entry_count
                        .checked_mul(width as usize)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "dictionary FixedN size overflow",
                        })?;
                if raw_body.len() - 4 != expected_bytes {
                    return Err(FormatError::Corrupt {
                        reason: "dictionary FixedN length mismatch",
                    });
                }
                DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(
                    width,
                    raw_body[4..].to_vec(),
                )?)
            }
            _ => unreachable!("validated above"),
        };

        let flat = DecodedFlatColumn::try_new(data, None)?;
        Self::from_flat(flat, sorted)
    }
}

fn compute_dict_max_entry_len(values: &DecodedFlatColumn) -> usize {
    let n = values.len();
    if n == 0 {
        return 0;
    }
    match values.data() {
        DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
            values.data().as_utf8_raw_parts().map_or(0, |(offs, _)| {
                let mut max_len = 0usize;
                for i in 0..n {
                    let len = (offs[i + 1] - offs[i]) as usize;
                    if len > max_len {
                        max_len = len;
                    }
                }
                max_len
            })
        }
        DecodedFlat::Binary(b) => {
            let offs = b.offsets();
            let mut max_len = 0usize;
            for i in 0..n {
                let len = (offs[i + 1] - offs[i]) as usize;
                if len > max_len {
                    max_len = len;
                }
            }
            max_len
        }
        DecodedFlat::FixedSizeBinary(v) => v.width() as usize,
        _ => 0,
    }
}

fn validate_dict_entries(values: &DecodedFlatColumn, sorted: bool) -> Result<(), FormatError> {
    let n = values.len();
    if n <= 1 {
        return Ok(());
    }
    if sorted {
        let mut prev = flat_row_bytes(values, 0).ok_or(FormatError::Corrupt {
            reason: "dictionary entry missing",
        })?;
        for i in 1..n {
            let cur = flat_row_bytes(values, i).ok_or(FormatError::Corrupt {
                reason: "dictionary entry missing",
            })?;
            if prev >= cur {
                return Err(FormatError::Corrupt {
                    reason: "sorted dictionary entries are not strictly ascending",
                });
            }
            prev = cur;
        }
    } else {
        // Use std HashSet (SipHash-1-3) so untrusted unsorted dicts cannot trigger HashDoS,
        // and cap initial reservation so a duplicate-heavy dict fails before large allocations.
        let mut seen: HashSet<&[u8]> = HashSet::with_capacity(n.min(4_096));
        for i in 0..n {
            let cur = flat_row_bytes(values, i).ok_or(FormatError::Corrupt {
                reason: "dictionary entry missing",
            })?;
            if !seen.insert(cur) {
                return Err(FormatError::Corrupt {
                    reason: "dictionary contains duplicate entries",
                });
            }
        }
    }
    Ok(())
}

/// Profile mode for [`DictBuilder`].
#[cfg(feature = "write")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DictBuildMode {
    /// Bounded insertion-order dictionary (`<= max_entries`, default 4096).
    L0Fast {
        /// Maximum distinct entries before bailing out.
        max_entries: usize,
    },
    /// Lexicographically sorted dictionary (`<= max_entries`, default unbounded).
    L1Compact {
        /// Maximum distinct entries before bailing out.
        max_entries: usize,
    },
}

/// Builds a [`FileDict`] and row codes from a [`DecodedFlatColumn`].
#[cfg(feature = "write")]
#[derive(Debug, Clone)]
pub struct DictBuilder {
    mode: DictBuildMode,
}

#[cfg(feature = "write")]
impl DictBuilder {
    /// Creates an `L0Fast` dictionary builder capped at `4096` entries.
    pub fn l0_fast() -> Self {
        Self {
            mode: DictBuildMode::L0Fast {
                max_entries: L0_DICT_MAX_ENTRIES,
            },
        }
    }

    /// Creates an `L0Fast` dictionary builder with a custom entry cap.
    pub fn l0_with_max(max_entries: usize) -> Self {
        Self {
            mode: DictBuildMode::L0Fast { max_entries },
        }
    }

    /// Creates an `L1Compact` sorted dictionary builder.
    pub fn l1_compact() -> Self {
        Self {
            mode: DictBuildMode::L1Compact {
                max_entries: usize::MAX,
            },
        }
    }

    /// Creates an `L1Compact` sorted dictionary builder with a custom entry cap.
    pub fn l1_with_max(max_entries: usize) -> Self {
        Self {
            mode: DictBuildMode::L1Compact { max_entries },
        }
    }

    /// Builds a `(FileDict, codes)` pair from `col`.
    ///
    /// Returns `Ok(None)` if `col` is not dictionary-encodable, has zero non-null rows,
    /// or exceeds the `L0Fast` entry cap.
    pub fn build(
        &self,
        col: &DecodedFlatColumn,
    ) -> Result<Option<(FileDict, Vec<u32>)>, FormatError> {
        let Some(kind) = DictValueKind::from_data_type(&col.data_type()) else {
            return Ok(None);
        };
        let n = col.len();
        if n == 0 {
            return Ok(None);
        }
        let nulls = col.nulls();

        let max_entries = match self.mode {
            DictBuildMode::L0Fast { max_entries } | DictBuildMode::L1Compact { max_entries } => {
                max_entries
            }
        };

        let mut seen: HashMap<&[u8], u32, BuildHasherDefault<FastSliceHasher>> = HashMap::default();
        let mut unique: Vec<&[u8]> = Vec::new();
        let mut codes = Vec::with_capacity(n);
        let mut any_valid = false;

        for row in 0..n {
            if nulls.is_some_and(|bm| !bm.get(row)) {
                codes.push(0);
                continue;
            }
            any_valid = true;
            let Some(val) = flat_row_bytes(col, row) else {
                return Ok(None);
            };
            if let Some(&code) = seen.get(val) {
                codes.push(code);
            } else {
                if unique.len() >= max_entries {
                    return Ok(None);
                }
                let code =
                    u32::try_from(unique.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "dictionary entry_count exceeds u32::MAX",
                    })?;
                seen.insert(val, code);
                unique.push(val);
                codes.push(code);
            }
        }

        if !any_valid {
            return Ok(None);
        }

        let sorted = matches!(self.mode, DictBuildMode::L1Compact { .. });
        if sorted {
            let mut order: Vec<u32> = (0..unique.len() as u32).collect();
            order.sort_unstable_by(|&a, &b| unique[a as usize].cmp(unique[b as usize]));
            let mut remap = vec![0u32; unique.len()];
            let mut sorted_unique = Vec::with_capacity(unique.len());
            for (new_code, &old_idx) in order.iter().enumerate() {
                remap[old_idx as usize] = new_code as u32;
                sorted_unique.push(unique[old_idx as usize]);
            }
            for (row, code) in codes.iter_mut().enumerate() {
                if nulls.is_none_or(|bm| bm.get(row)) {
                    *code = remap[*code as usize];
                }
            }
            unique = sorted_unique;
        }

        let dict_flat = build_flat_from_slices(kind, &unique)?;
        let dict = FileDict::from_flat(dict_flat, sorted)?;
        Ok(Some((dict, codes)))
    }
}

fn flat_row_bytes(col: &DecodedFlatColumn, row: usize) -> Option<&[u8]> {
    match col.data() {
        DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => col
            .data()
            .as_utf8_raw_parts()
            .and_then(|(offs, bytes)| crate::codec::utf8_bytes_at(offs, bytes, row)),
        DecodedFlat::Binary(b) => b.get(row),
        DecodedFlat::FixedSizeBinary(v) => v.get(row),
        _ => None,
    }
}

#[cfg(feature = "write")]
fn build_flat_from_slices(
    kind: DictValueKind,
    slices: &[&[u8]],
) -> Result<DecodedFlatColumn, FormatError> {
    let data = match kind {
        DictValueKind::Utf8 => {
            let mut offsets = Vec::with_capacity(slices.len() + 1);
            offsets.push(0);
            let mut total = 0usize;
            for &s in slices {
                total = total
                    .checked_add(s.len())
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "dictionary utf8 byte size overflow",
                    })?;
            }
            let _ = u32::try_from(total).map_err(|_| FormatError::BoundsExceeded {
                reason: "dictionary utf8 byte size exceeds u32::MAX",
            })?;
            let mut bytes = Vec::with_capacity(total);
            for &s in slices {
                bytes.extend_from_slice(s);
                offsets.push(bytes.len() as u32);
            }
            DecodedFlat::Utf8(Utf8Buffer::try_new(offsets, bytes)?)
        }
        DictValueKind::Binary => {
            let mut offsets = Vec::with_capacity(slices.len() + 1);
            offsets.push(0);
            let mut total = 0usize;
            for &s in slices {
                total = total
                    .checked_add(s.len())
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "dictionary binary byte size overflow",
                    })?;
            }
            let _ = u32::try_from(total).map_err(|_| FormatError::BoundsExceeded {
                reason: "dictionary binary byte size exceeds u32::MAX",
            })?;
            let mut bytes = Vec::with_capacity(total);
            for &s in slices {
                bytes.extend_from_slice(s);
                offsets.push(bytes.len() as u32);
            }
            DecodedFlat::Binary(BinaryBuffer::try_new(offsets, bytes)?)
        }
        DictValueKind::Fixed8 | DictValueKind::Fixed16 | DictValueKind::FixedN(_) => {
            let width = match kind {
                DictValueKind::Fixed8 => 8u32,
                DictValueKind::Fixed16 => 16u32,
                DictValueKind::FixedN(w) => w,
                _ => unreachable!(),
            };
            let w = width as usize;
            let total_bytes = slices
                .len()
                .checked_mul(w)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "dictionary fixed binary byte size overflow",
                })?;
            let mut bytes = Vec::with_capacity(total_bytes);
            for &s in slices {
                if s.len() != w {
                    return Err(FormatError::Corrupt {
                        reason: "dictionary fixed binary entry length mismatch",
                    });
                }
                bytes.extend_from_slice(s);
            }
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(width, bytes)?)
        }
    };
    DecodedFlatColumn::try_new(data, None)
}

/// Encodes `u32` dictionary codes (without leading row null bitmap) using `ForBitpack` or `Rle`.
#[cfg(feature = "write")]
pub fn encode_dict_codes_body(
    codes: &[u32],
    nulls: Option<&Bitmap>,
) -> Result<Vec<u8>, FormatError> {
    if codes.is_empty() {
        return Ok(Vec::new());
    }

    // Normalize null slots to first valid code (or 0) so RLE/ForBitpack stays compact.
    let first_valid = (0..codes.len())
        .find(|&i| nulls.is_none_or(|bm| bm.get(i)))
        .map_or(0, |i| codes[i]);
    let mut norm = Vec::with_capacity(codes.len());
    for (i, &c) in codes.iter().enumerate() {
        if nulls.is_some_and(|bm| !bm.get(i)) {
            norm.push(first_valid);
        } else {
            norm.push(c);
        }
    }

    // Option 0: ForBitpack.
    let min_code = norm.iter().copied().min().unwrap_or(0);
    let deltas: Vec<u32> = norm.iter().map(|&c| c - min_code).collect();
    let bw = min_bits_u32(&deltas);
    let for_packed_len = packed_bytes_len(norm.len(), bw)?;
    let for_total = 1 + 4 + 1 + for_packed_len;

    // Option 1: Rle over codes when runs are long enough.
    let mut run_ends: Vec<u32> = Vec::new();
    let mut run_vals: Vec<u32> = Vec::new();
    let mut cur = norm[0];
    for (i, &c) in norm.iter().enumerate().skip(1) {
        if c != cur {
            run_ends.push(i as u32);
            run_vals.push(cur);
            cur = c;
        }
    }
    run_ends.push(norm.len() as u32);
    run_vals.push(cur);

    if run_vals.len() >= 2 && run_vals.len() * 4 <= norm.len() {
        let re_bw = min_bits_u32(&run_ends);
        let rv_base = run_vals.iter().copied().min().unwrap_or(0);
        let rv_deltas: Vec<u32> = run_vals.iter().map(|&v| v - rv_base).collect();
        let rv_bw = min_bits_u32(&rv_deltas);
        let rle_total = 1
            + 4
            + 1
            + packed_bytes_len(run_ends.len(), re_bw)?
            + 4
            + 1
            + packed_bytes_len(rv_deltas.len(), rv_bw)?;

        if rle_total < for_total {
            let mut out = Vec::with_capacity(rle_total);
            out.push(1); // sub_enc = Rle
            out.extend_from_slice(&(run_ends.len() as u32).to_le_bytes());
            out.push(re_bw);
            pack_u32(&run_ends, re_bw, &mut out)?;
            out.extend_from_slice(&rv_base.to_le_bytes());
            out.push(rv_bw);
            pack_u32(&rv_deltas, rv_bw, &mut out)?;
            return Ok(out);
        }
    }

    let mut out = Vec::with_capacity(for_total);
    out.push(0); // sub_enc = ForBitpack
    out.extend_from_slice(&min_code.to_le_bytes());
    out.push(bw);
    pack_u32(&deltas, bw, &mut out)?;
    Ok(out)
}

struct DictRleHeader {
    num_runs: usize,
    re_bw: u8,
    pos_after_re: usize,
    rv_base: u32,
    rv_bw: u8,
}

fn validate_dict_rle_header(src: &[u8], row_count: usize) -> Result<DictRleHeader, FormatError> {
    if src.len() < 6 {
        return Err(FormatError::Corrupt {
            reason: "truncated dict Rle header",
        });
    }
    let num_runs = u32::from_le_bytes([src[1], src[2], src[3], src[4]]) as usize;
    if num_runs == 0 || num_runs > row_count {
        return Err(FormatError::Corrupt {
            reason: "invalid dict Rle num_runs",
        });
    }
    let re_bw = src[5];
    if re_bw > 32 {
        return Err(FormatError::Corrupt {
            reason: "invalid u32 bit_width",
        });
    }
    let re_bytes = packed_bytes_len(num_runs, re_bw)?;
    let pos_after_re = 6usize
        .checked_add(re_bytes)
        .ok_or(FormatError::BoundsExceeded {
            reason: "dict Rle run_ends size overflow",
        })?;
    let values_start = pos_after_re
        .checked_add(5)
        .ok_or(FormatError::BoundsExceeded {
            reason: "dict Rle values header overflow",
        })?;
    if src.len() < values_start {
        return Err(FormatError::Corrupt {
            reason: "truncated dict Rle values header",
        });
    }
    let rv_base = u32::from_le_bytes([
        src[pos_after_re],
        src[pos_after_re + 1],
        src[pos_after_re + 2],
        src[pos_after_re + 3],
    ]);
    let rv_bw = src[pos_after_re + 4];
    if rv_bw > 32 {
        return Err(FormatError::Corrupt {
            reason: "invalid u32 bit_width",
        });
    }
    let rv_bytes = packed_bytes_len(num_runs, rv_bw)?;
    let expected_total = values_start
        .checked_add(rv_bytes)
        .ok_or(FormatError::BoundsExceeded {
            reason: "dict Rle total length overflow",
        })?;
    if src.len() != expected_total {
        return Err(FormatError::Corrupt {
            reason: "dict Rle length mismatch",
        });
    }
    Ok(DictRleHeader {
        num_runs,
        re_bw,
        pos_after_re,
        rv_base,
        rv_bw,
    })
}

fn validate_dict_codes_header(src: &[u8], row_count: usize) -> Result<(), FormatError> {
    let Some(&sub_enc) = src.first() else {
        return Err(FormatError::Corrupt {
            reason: "truncated dict sub_enc byte",
        });
    };
    match sub_enc {
        0 => {
            if src.len() < 6 {
                return Err(FormatError::Corrupt {
                    reason: "truncated dict ForBitpack header",
                });
            }
            let bw = src[5];
            if bw > 32 {
                return Err(FormatError::Corrupt {
                    reason: "invalid u32 bit_width",
                });
            }
            let needed = packed_bytes_len(row_count, bw)?;
            let expected_total = 6usize
                .checked_add(needed)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "dict ForBitpack length overflow",
                })?;
            if src.len() != expected_total {
                return Err(FormatError::Corrupt {
                    reason: "dict ForBitpack length mismatch",
                });
            }
            Ok(())
        }
        1 => {
            let _ = parse_dict_rle_run_ends(src, row_count)?;
            Ok(())
        }
        _ => Err(FormatError::Corrupt {
            reason: "unknown dict sub_enc",
        }),
    }
}

struct ParsedDictRle {
    run_ends: Vec<u32>,
    rv_base: u32,
    rv_deltas: Vec<u32>,
}

fn parse_dict_rle_run_ends(
    src: &[u8],
    row_count: usize,
) -> Result<(DictRleHeader, Vec<u32>), FormatError> {
    let hdr = validate_dict_rle_header(src, row_count)?;

    let mut run_ends = Vec::with_capacity(hdr.num_runs);
    unpack_u32(
        &src[6..hdr.pos_after_re],
        hdr.num_runs,
        hdr.re_bw,
        &mut run_ends,
    )?;
    let mut prev = 0u32;
    for &end in &run_ends {
        if end <= prev || (end as usize) > row_count {
            return Err(FormatError::Corrupt {
                reason: "invalid dict Rle run_ends",
            });
        }
        prev = end;
    }
    if prev as usize != row_count {
        return Err(FormatError::Corrupt {
            reason: "dict Rle run_ends do not cover row_count",
        });
    }

    Ok((hdr, run_ends))
}

fn parse_dict_rle_body(src: &[u8], row_count: usize) -> Result<ParsedDictRle, FormatError> {
    let (hdr, run_ends) = parse_dict_rle_run_ends(src, row_count)?;

    let mut rv_deltas = Vec::with_capacity(hdr.num_runs);
    unpack_u32(
        &src[hdr.pos_after_re + 5..],
        hdr.num_runs,
        hdr.rv_bw,
        &mut rv_deltas,
    )?;

    Ok(ParsedDictRle {
        run_ends,
        rv_base: hdr.rv_base,
        rv_deltas,
    })
}

/// Decodes `u32` dictionary codes (without leading row null bitmap) for `row_count` rows.
pub fn decode_dict_codes_body(
    src: &[u8],
    row_count: usize,
    dict_len: usize,
    nulls: Option<&Bitmap>,
) -> Result<Vec<u32>, FormatError> {
    if row_count
        .checked_mul(size_of::<u32>())
        .is_none_or(|bytes| bytes > MAX_BLOCK_RAW_BYTES)
    {
        return Err(FormatError::BoundsExceeded {
            reason: "dict decode row_count exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    if row_count == 0 {
        if !src.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in empty dict block",
            });
        }
        return Ok(Vec::new());
    }
    let Some(&sub_enc) = src.first() else {
        return Err(FormatError::Corrupt {
            reason: "truncated dict sub_enc byte",
        });
    };

    let codes = match sub_enc {
        0 => {
            if src.len() < 6 {
                return Err(FormatError::Corrupt {
                    reason: "truncated dict ForBitpack header",
                });
            }
            let base = u32::from_le_bytes([src[1], src[2], src[3], src[4]]);
            let bw = src[5];
            if bw > 32 {
                return Err(FormatError::Corrupt {
                    reason: "invalid u32 bit_width",
                });
            }
            let needed = packed_bytes_len(row_count, bw)?;
            if src.len() != 6 + needed {
                return Err(FormatError::Corrupt {
                    reason: "dict ForBitpack length mismatch",
                });
            }
            let mut deltas = Vec::with_capacity(row_count);
            unpack_u32(&src[6..], row_count, bw, &mut deltas)?;
            let mut out = Vec::with_capacity(row_count);
            for d in deltas {
                out.push(base.checked_add(d).ok_or(FormatError::Corrupt {
                    reason: "dict code overflow",
                })?);
            }
            out
        }
        1 => {
            let parsed = parse_dict_rle_body(src, row_count)?;
            let mut out = Vec::with_capacity(row_count);
            let mut cur_start = 0usize;
            for (&end, &d) in parsed.run_ends.iter().zip(&parsed.rv_deltas) {
                let code = parsed.rv_base.checked_add(d).ok_or(FormatError::Corrupt {
                    reason: "dict Rle code overflow",
                })?;
                let end_usize = end as usize;
                out.resize(out.len() + (end_usize - cur_start), code);
                cur_start = end_usize;
            }
            out
        }
        _ => {
            return Err(FormatError::Corrupt {
                reason: "unknown dict sub_enc",
            });
        }
    };

    for (row, &code) in codes.iter().enumerate() {
        if nulls.is_none_or(|bm| bm.get(row)) && (code as usize) >= dict_len {
            return Err(FormatError::Corrupt {
                reason: "dict code out of bounds",
            });
        }
    }

    Ok(codes)
}

/// Computes an accurate logical materialized byte estimate for a dictionary column,
/// returning `Err(BoundsExceeded)` if it exceeds `limit`.
pub(crate) fn dict_logical_materialized_bytes(
    dict_values: &DecodedFlatColumn,
    codes: &[u32],
    nulls: Option<&Bitmap>,
    limit: usize,
) -> Result<usize, FormatError> {
    let nulls_bytes = if nulls.is_some() {
        codes.len().div_ceil(8)
    } else {
        0
    };
    let data_bytes = match dict_values.data() {
        DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) => {
            let (offs, _) =
                dict_values
                    .data()
                    .as_utf8_raw_parts()
                    .ok_or(FormatError::SchemaMismatch {
                        reason: "unsupported dictionary value data type",
                    })?;
            let offsets_bytes = codes
                .len()
                .checked_add(1)
                .and_then(|n| n.checked_mul(4))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "materialized dict offsets overflow",
                })?;
            let payload = sum_varlen_take_bytes(offs, codes, nulls, limit)?;
            offsets_bytes
                .checked_add(payload)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "materialized dict byte length overflow",
                })?
        }
        DecodedFlat::Binary(b) => {
            let offsets_bytes = codes
                .len()
                .checked_add(1)
                .and_then(|n| n.checked_mul(4))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "materialized dict offsets overflow",
                })?;
            let payload = sum_varlen_take_bytes(b.offsets(), codes, nulls, limit)?;
            offsets_bytes
                .checked_add(payload)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "materialized dict byte length overflow",
                })?
        }
        DecodedFlat::FixedSizeBinary(v) => {
            codes
                .len()
                .checked_mul(v.width() as usize)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "materialized FixedSizeBinary dict overflow",
                })?
        }
        _ => {
            return Err(FormatError::SchemaMismatch {
                reason: "unsupported dictionary value data type",
            });
        }
    };
    let total = data_bytes
        .checked_add(nulls_bytes)
        .ok_or(FormatError::BoundsExceeded {
            reason: "materialized dict byte length overflow",
        })?;
    if total > limit {
        return Err(FormatError::BoundsExceeded {
            reason: "materialized dict bytes exceed MAX_BLOCK_RAW_BYTES",
        });
    }
    Ok(total)
}

/// Fast-path O(1) upper-bound check for logical materialized dictionary bytes, falling back to
/// exact [`dict_logical_materialized_bytes`] when the upper bound exceeds `limit` or overflows.
///
/// Assumes `codes` have already been bounds-checked against `dict_values.len()` (as guaranteed
/// by [`decode_dict_codes_body`] and [`decode_dict_selected`]). Returns an **upper bound**
/// `<= limit` rather than the exact byte count; callers that debit a cumulative budget (such as
/// `codec/nested.rs`) must call exact [`dict_logical_materialized_bytes`] instead.
pub(crate) fn dict_logical_materialized_bytes_with_max(
    dict_values: &DecodedFlatColumn,
    max_entry_len: usize,
    codes: &[u32],
    nulls: Option<&Bitmap>,
    limit: usize,
) -> Result<usize, FormatError> {
    match dict_values.data() {
        DecodedFlat::Utf8(_) | DecodedFlat::Utf8Raw(_) | DecodedFlat::Binary(_) => {
            let nulls_bytes = if nulls.is_some() {
                codes.len().div_ceil(8)
            } else {
                0
            };
            let offsets_bytes = codes.len().checked_add(1).and_then(|n| n.checked_mul(4));
            if let Some(upper) = offsets_bytes
                .and_then(|o| {
                    codes
                        .len()
                        .checked_mul(max_entry_len)
                        .and_then(|p| o.checked_add(p))
                })
                .and_then(|v| v.checked_add(nulls_bytes))
                && upper <= limit
            {
                return Ok(upper);
            }
            dict_logical_materialized_bytes(dict_values, codes, nulls, limit)
        }
        _ => dict_logical_materialized_bytes(dict_values, codes, nulls, limit),
    }
}

/// Decodes a `Dict` mini-block body into either `DecodedColumn::Dict` (zero-expansion pass-through
/// when `dict.memory_bytes() <= DICT_PASSTHROUGH_MAX_BYTES`) or a materialized `DecodedColumn::Flat`.
pub fn decode_dict_column(
    src: &[u8],
    row_count: usize,
    nulls: Option<Bitmap>,
    dict: &FileDict,
) -> Result<DecodedColumn, FormatError> {
    let mut codes = decode_dict_codes_body(src, row_count, dict.len(), nulls.as_ref())?;
    if let Some(bm) = &nulls {
        for (i, c) in codes.iter_mut().enumerate() {
            if !bm.get(i) {
                *c = 0;
            }
        }
    }

    if dict.memory_bytes() <= DICT_PASSTHROUGH_MAX_BYTES {
        let _ = dict_logical_materialized_bytes_with_max(
            dict.values(),
            dict.max_entry_len(),
            &codes,
            nulls.as_ref(),
            MAX_BLOCK_RAW_BYTES,
        )?;
        let dc = DecodedDictColumn::try_new(Arc::clone(&dict.values), codes, nulls)?;
        return Ok(DecodedColumn::Dict(dc));
    }

    // Large dictionary (> 256 KiB): materialize directly without cloning the whole dict.
    let flat = materialize_from_dict(dict.values(), &codes, nulls)?;
    Ok(DecodedColumn::Flat(flat))
}

/// Sparsely decodes only `mask`-selected rows of a `Dict` mini-block body without
/// full-block `take` or cloning large dictionaries.
pub fn decode_dict_selected(
    src: &[u8],
    row_count: usize,
    nulls: Option<Bitmap>,
    dict: &FileDict,
    mask: &Bitmap,
) -> Result<DecodedColumn, FormatError> {
    if mask.len() != row_count {
        return Err(FormatError::Corrupt {
            reason: "selection mask length mismatch",
        });
    }
    if nulls.as_ref().is_some_and(|bm| bm.len() != row_count) {
        return Err(FormatError::Corrupt {
            reason: "null bitmap length mismatch",
        });
    }
    if row_count
        .checked_mul(size_of::<u32>())
        .is_none_or(|bytes| bytes > MAX_BLOCK_RAW_BYTES)
    {
        return Err(FormatError::BoundsExceeded {
            reason: "dict decode row_count exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    if row_count == 0 {
        if !src.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in empty dict block",
            });
        }
        return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(
            &dict.values().data_type(),
        )));
    }
    if mask.all_ones() {
        return decode_dict_column(src, row_count, nulls, dict);
    }

    let Some(&sub_enc) = src.first() else {
        return Err(FormatError::Corrupt {
            reason: "truncated dict sub_enc byte",
        });
    };

    let selected_count = mask.count_ones();
    let dict_len = dict.len();

    // Dense small-dict ForBitpack fast path: unpack directly into `codes` and validate/mask
    // in a single cache-sequential pass, avoiding `selected_pairs` allocation and scatter.
    if sub_enc == 0
        && selected_count > 0
        && selected_count.saturating_mul(16) >= row_count
        && dict.memory_bytes() <= DICT_PASSTHROUGH_MAX_BYTES
    {
        if src.len() < 6 {
            return Err(FormatError::Corrupt {
                reason: "truncated dict ForBitpack header",
            });
        }
        let base = u32::from_le_bytes([src[1], src[2], src[3], src[4]]);
        let bw = src[5];
        if bw > 32 {
            return Err(FormatError::Corrupt {
                reason: "invalid u32 bit_width",
            });
        }
        let needed = packed_bytes_len(row_count, bw)?;
        if src.len() != 6 + needed {
            return Err(FormatError::Corrupt {
                reason: "dict ForBitpack length mismatch",
            });
        }
        let mut codes = Vec::with_capacity(row_count);
        unpack_u32(&src[6..], row_count, bw, &mut codes)?;
        let mut out_nulls = Bitmap::new_zeroed(row_count);
        let mut any_valid = false;
        for (row, slot) in codes.iter_mut().enumerate() {
            if mask.get(row) && nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                let code = base.checked_add(*slot).ok_or(FormatError::Corrupt {
                    reason: "dict code overflow",
                })?;
                if (code as usize) >= dict_len {
                    return Err(FormatError::Corrupt {
                        reason: "dict code out of bounds",
                    });
                }
                *slot = code;
                let _ = out_nulls.set(row, true);
                any_valid = true;
            } else {
                *slot = 0;
            }
        }
        if !any_valid {
            return Ok(DecodedColumn::Const {
                value: ScalarValue::Null(dict.values().data_type()),
                len: row_count,
            });
        }
        let nulls_opt = if out_nulls.all_ones() {
            None
        } else {
            Some(out_nulls)
        };
        let _ = dict_logical_materialized_bytes_with_max(
            dict.values(),
            dict.max_entry_len(),
            &codes,
            nulls_opt.as_ref(),
            MAX_BLOCK_RAW_BYTES,
        )?;
        let dc = DecodedDictColumn::try_new(Arc::clone(&dict.values), codes, nulls_opt)?;
        return Ok(DecodedColumn::Dict(dc));
    }

    let mut selected_pairs: Vec<(usize, u32)> = Vec::with_capacity(selected_count);

    match sub_enc {
        0 => {
            if src.len() < 6 {
                return Err(FormatError::Corrupt {
                    reason: "truncated dict ForBitpack header",
                });
            }
            let base = u32::from_le_bytes([src[1], src[2], src[3], src[4]]);
            let bw = src[5];
            if bw > 32 {
                return Err(FormatError::Corrupt {
                    reason: "invalid u32 bit_width",
                });
            }
            let needed = packed_bytes_len(row_count, bw)?;
            if src.len() != 6 + needed {
                return Err(FormatError::Corrupt {
                    reason: "dict ForBitpack length mismatch",
                });
            }
            if selected_count > 0 && selected_count.saturating_mul(16) < row_count {
                let packed = &src[6..];
                for row in mask.iter_ones() {
                    if row >= row_count {
                        break;
                    }
                    if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                        let d = unpack_u32_at(packed, row_count, bw, row)?;
                        let code = base.checked_add(d).ok_or(FormatError::Corrupt {
                            reason: "dict code overflow",
                        })?;
                        if (code as usize) >= dict_len {
                            return Err(FormatError::Corrupt {
                                reason: "dict code out of bounds",
                            });
                        }
                        selected_pairs.push((row, code));
                    }
                }
            } else {
                let mut deltas = Vec::with_capacity(row_count);
                unpack_u32(&src[6..], row_count, bw, &mut deltas)?;
                if selected_count > 0 {
                    for row in mask.iter_ones() {
                        if row >= row_count {
                            break;
                        }
                        if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                            let code =
                                base.checked_add(deltas[row]).ok_or(FormatError::Corrupt {
                                    reason: "dict code overflow",
                                })?;
                            if (code as usize) >= dict_len {
                                return Err(FormatError::Corrupt {
                                    reason: "dict code out of bounds",
                                });
                            }
                            selected_pairs.push((row, code));
                        }
                    }
                } else {
                    for (row, &d) in deltas.iter().enumerate() {
                        if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                            let code = base.checked_add(d).ok_or(FormatError::Corrupt {
                                reason: "dict code overflow",
                            })?;
                            if (code as usize) >= dict_len {
                                return Err(FormatError::Corrupt {
                                    reason: "dict code out of bounds",
                                });
                            }
                        }
                    }
                }
            }
        }
        1 => {
            let parsed = parse_dict_rle_body(src, row_count)?;
            if selected_count > 0 {
                let mut run_idx = 0usize;
                for row in mask.iter_ones() {
                    if row >= row_count {
                        break;
                    }
                    while (parsed.run_ends[run_idx] as usize) <= row {
                        run_idx += 1;
                    }
                    if nulls.as_ref().is_none_or(|bm| bm.get(row)) {
                        let code = parsed
                            .rv_base
                            .checked_add(parsed.rv_deltas[run_idx])
                            .ok_or(FormatError::Corrupt {
                                reason: "dict Rle code overflow",
                            })?;
                        if (code as usize) >= dict_len {
                            return Err(FormatError::Corrupt {
                                reason: "dict code out of bounds",
                            });
                        }
                        selected_pairs.push((row, code));
                    }
                }
            } else {
                let mut run_start = 0usize;
                for (&end, &d) in parsed.run_ends.iter().zip(&parsed.rv_deltas) {
                    let code = parsed.rv_base.checked_add(d).ok_or(FormatError::Corrupt {
                        reason: "dict Rle code overflow",
                    })?;
                    let run_end = end as usize;
                    if (code as usize) >= dict_len
                        && nulls
                            .as_ref()
                            .is_none_or(|bm| (run_start..run_end).any(|r| bm.get(r)))
                    {
                        return Err(FormatError::Corrupt {
                            reason: "dict code out of bounds",
                        });
                    }
                    run_start = run_end;
                }
            }
        }
        _ => {
            return Err(FormatError::Corrupt {
                reason: "unknown dict sub_enc",
            });
        }
    }

    if selected_pairs.is_empty() {
        return Ok(DecodedColumn::Const {
            value: ScalarValue::Null(dict.values().data_type()),
            len: row_count,
        });
    }

    if dict.memory_bytes() <= DICT_PASSTHROUGH_MAX_BYTES
        && selected_count.saturating_mul(16) >= row_count
    {
        let mut codes = vec![0u32; row_count];
        let mut out_nulls = Bitmap::new_zeroed(row_count);
        for &(row, code) in &selected_pairs {
            codes[row] = code;
            let _ = out_nulls.set(row, true);
        }
        let nulls_opt = if out_nulls.all_ones() {
            None
        } else {
            Some(out_nulls)
        };
        let _ = dict_logical_materialized_bytes_with_max(
            dict.values(),
            dict.max_entry_len(),
            &codes,
            nulls_opt.as_ref(),
            MAX_BLOCK_RAW_BYTES,
        )?;
        let dc = DecodedDictColumn::try_new(Arc::clone(&dict.values), codes, nulls_opt)?;
        return Ok(DecodedColumn::Dict(dc));
    }

    let flat = materialize_selected_from_dict(dict.values(), row_count, &selected_pairs)?;
    Ok(DecodedColumn::Flat(flat))
}

#[inline]
fn null_bytes_is_valid(null_bytes: Option<&[u8]>, row: usize) -> bool {
    null_bytes.is_none_or(|nb| ((nb[row / 8] >> (row % 8)) & 1) != 0)
}

/// Decodes only `indices` of a `Dict` mini-block body into a compact `indices.len()`-row
/// [`DecodedColumn`] without allocating `row_count`-sized outputs or cloning the dictionary.
pub(crate) fn decode_dict_take(
    after_nulls: &[u8],
    row_count: usize,
    null_bytes: Option<&[u8]>,
    dict: &FileDict,
    indices: &[usize],
) -> Result<DecodedColumn, FormatError> {
    if null_bytes.is_some_and(|nb| nb.len() != row_count.div_ceil(8)) {
        return Err(FormatError::Corrupt {
            reason: "null bitmap length mismatch",
        });
    }
    if row_count
        .checked_mul(size_of::<u32>())
        .is_none_or(|bytes| bytes > MAX_BLOCK_RAW_BYTES)
    {
        return Err(FormatError::BoundsExceeded {
            reason: "dict decode row_count exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    if indices
        .len()
        .checked_mul(size_of::<u32>())
        .is_none_or(|bytes| bytes > MAX_BLOCK_RAW_BYTES)
    {
        return Err(FormatError::BoundsExceeded {
            reason: "dict take indices exceed MAX_BLOCK_RAW_BYTES",
        });
    }
    for &row in indices {
        if row >= row_count {
            return Err(FormatError::Corrupt {
                reason: "dict take index out of bounds",
            });
        }
    }
    if row_count == 0 {
        if !after_nulls.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in empty dict block",
            });
        }
        return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(
            &dict.values().data_type(),
        )));
    }

    if indices.is_empty() {
        validate_dict_codes_header(after_nulls, row_count)?;
        return Ok(DecodedColumn::Flat(DecodedFlatColumn::empty(
            &dict.values().data_type(),
        )));
    }

    let (all_null, any_null) = if let Some(nb) = null_bytes {
        let mut saw_valid = false;
        let mut saw_null = false;
        for &row in indices {
            if ((nb[row / 8] >> (row % 8)) & 1) != 0 {
                saw_valid = true;
            } else {
                saw_null = true;
            }
            if saw_valid && saw_null {
                break;
            }
        }
        (!saw_valid, saw_null)
    } else {
        (false, false)
    };

    if all_null {
        validate_dict_codes_header(after_nulls, row_count)?;
        return Ok(DecodedColumn::Const {
            value: ScalarValue::Null(dict.values().data_type()),
            len: indices.len(),
        });
    }

    let Some(&sub_enc) = after_nulls.first() else {
        return Err(FormatError::Corrupt {
            reason: "truncated dict sub_enc byte",
        });
    };

    let dict_len = dict.len();
    let mut codes = Vec::with_capacity(indices.len());
    let mut out_nulls = any_null.then(|| Bitmap::new_ones(indices.len()));

    match sub_enc {
        0 => {
            if after_nulls.len() < 6 {
                return Err(FormatError::Corrupt {
                    reason: "truncated dict ForBitpack header",
                });
            }
            let base = u32::from_le_bytes([
                after_nulls[1],
                after_nulls[2],
                after_nulls[3],
                after_nulls[4],
            ]);
            let bw = after_nulls[5];
            if bw > 32 {
                return Err(FormatError::Corrupt {
                    reason: "invalid u32 bit_width",
                });
            }
            let needed = packed_bytes_len(row_count, bw)?;
            if after_nulls.len() != 6 + needed {
                return Err(FormatError::Corrupt {
                    reason: "dict ForBitpack length mismatch",
                });
            }
            let packed = &after_nulls[6..];
            if indices.len().saturating_mul(16) < row_count {
                for (out_pos, &row) in indices.iter().enumerate() {
                    if !any_null || null_bytes_is_valid(null_bytes, row) {
                        let d = unpack_u32_at(packed, row_count, bw, row)?;
                        let code = base.checked_add(d).ok_or(FormatError::Corrupt {
                            reason: "dict code overflow",
                        })?;
                        if (code as usize) >= dict_len {
                            return Err(FormatError::Corrupt {
                                reason: "dict code out of bounds",
                            });
                        }
                        codes.push(code);
                    } else {
                        if let Some(bm) = out_nulls.as_mut() {
                            let _ = bm.set(out_pos, false);
                        }
                        codes.push(0);
                    }
                }
            } else {
                let mut deltas = Vec::with_capacity(row_count);
                unpack_u32(packed, row_count, bw, &mut deltas)?;
                for (out_pos, &row) in indices.iter().enumerate() {
                    if !any_null || null_bytes_is_valid(null_bytes, row) {
                        let code = base.checked_add(deltas[row]).ok_or(FormatError::Corrupt {
                            reason: "dict code overflow",
                        })?;
                        if (code as usize) >= dict_len {
                            return Err(FormatError::Corrupt {
                                reason: "dict code out of bounds",
                            });
                        }
                        codes.push(code);
                    } else {
                        if let Some(bm) = out_nulls.as_mut() {
                            let _ = bm.set(out_pos, false);
                        }
                        codes.push(0);
                    }
                }
            }
        }
        1 => {
            let parsed = parse_dict_rle_body(after_nulls, row_count)?;
            let mut run_idx = 0usize;
            let mut run_start = 0usize;
            for (out_pos, &row) in indices.iter().enumerate() {
                if any_null && !null_bytes_is_valid(null_bytes, row) {
                    if let Some(bm) = out_nulls.as_mut() {
                        let _ = bm.set(out_pos, false);
                    }
                    codes.push(0);
                    continue;
                }
                if row < run_start {
                    run_idx = parsed.run_ends.partition_point(|&e| (e as usize) <= row);
                } else {
                    while (parsed.run_ends[run_idx] as usize) <= row {
                        run_idx += 1;
                    }
                }
                run_start = if run_idx == 0 {
                    0
                } else {
                    parsed.run_ends[run_idx - 1] as usize
                };
                let code = parsed
                    .rv_base
                    .checked_add(parsed.rv_deltas[run_idx])
                    .ok_or(FormatError::Corrupt {
                        reason: "dict Rle code overflow",
                    })?;
                if (code as usize) >= dict_len {
                    return Err(FormatError::Corrupt {
                        reason: "dict code out of bounds",
                    });
                }
                codes.push(code);
            }
        }
        _ => {
            return Err(FormatError::Corrupt {
                reason: "unknown dict sub_enc",
            });
        }
    }

    let flat = materialize_from_dict(dict.values(), &codes, out_nulls)?;
    Ok(DecodedColumn::Flat(flat))
}

fn materialize_selected_from_dict(
    dict_values: &DecodedFlatColumn,
    row_count: usize,
    selected_pairs: &[(usize, u32)],
) -> Result<DecodedFlatColumn, FormatError> {
    let mut out_nulls = Bitmap::new_zeroed(row_count);
    let data = match dict_values.data() {
        DecodedFlat::Utf8(u) => {
            let (offsets, bytes) = materialize_utf8_selected(
                u.offsets(),
                u.bytes(),
                row_count,
                selected_pairs,
                &mut out_nulls,
            )?;
            DecodedFlat::Utf8(Utf8Buffer::from_monotonic_parts(offsets, bytes))
        }
        DecodedFlat::Utf8Raw(u) => {
            let (offsets, bytes) = materialize_varlen_selected(
                u.offsets(),
                u.bytes(),
                row_count,
                selected_pairs,
                &mut out_nulls,
            )?;
            DecodedFlat::Utf8(Utf8Buffer::try_new(offsets, bytes)?)
        }
        DecodedFlat::Binary(b) => {
            let (offsets, bytes) = materialize_varlen_selected(
                b.offsets(),
                b.bytes(),
                row_count,
                selected_pairs,
                &mut out_nulls,
            )?;
            DecodedFlat::Binary(BinaryBuffer::from_monotonic_parts(offsets, bytes))
        }
        DecodedFlat::FixedSizeBinary(v) => {
            let w = v.width() as usize;
            let Some(bytes) = row_count.checked_mul(w) else {
                return Err(FormatError::BoundsExceeded {
                    reason: "materialized FixedSizeBinary dict exceeds MAX_BLOCK_RAW_BYTES",
                });
            };
            if bytes > MAX_BLOCK_RAW_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "materialized FixedSizeBinary dict exceeds MAX_BLOCK_RAW_BYTES",
                });
            }
            let mut out = vec![0u8; bytes];
            if w == 8 {
                let src_chunks = v.bytes().as_chunks::<8>().0;
                let dst_chunks = out.as_chunks_mut::<8>().0;
                for &(row, code) in selected_pairs {
                    let Some(&src) = src_chunks.get(code as usize) else {
                        return Err(FormatError::Corrupt {
                            reason: "dict code out of bounds",
                        });
                    };
                    dst_chunks[row] = src;
                    let _ = out_nulls.set(row, true);
                }
            } else if w == 16 {
                let src_chunks = v.bytes().as_chunks::<16>().0;
                let dst_chunks = out.as_chunks_mut::<16>().0;
                for &(row, code) in selected_pairs {
                    let Some(&src) = src_chunks.get(code as usize) else {
                        return Err(FormatError::Corrupt {
                            reason: "dict code out of bounds",
                        });
                    };
                    dst_chunks[row] = src;
                    let _ = out_nulls.set(row, true);
                }
            } else {
                for &(row, code) in selected_pairs {
                    let entry = v.get(code as usize).ok_or(FormatError::Corrupt {
                        reason: "dict code out of bounds",
                    })?;
                    out[row * w..(row + 1) * w].copy_from_slice(entry);
                    let _ = out_nulls.set(row, true);
                }
            }
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(v.width(), out)?)
        }
        _ => {
            return Err(FormatError::SchemaMismatch {
                reason: "unsupported dictionary value data type",
            });
        }
    };
    let nulls_opt = if out_nulls.all_ones() {
        None
    } else {
        Some(out_nulls)
    };
    DecodedFlatColumn::try_new(data, nulls_opt)
}

fn materialize_utf8_selected(
    dict_offsets: &[u32],
    dict_str: &str,
    row_count: usize,
    selected_pairs: &[(usize, u32)],
    out_nulls: &mut Bitmap,
) -> Result<(Vec<u32>, String), FormatError> {
    let mut total_bytes = 0usize;
    for &(_, code) in selected_pairs {
        let idx = code as usize;
        if idx + 1 >= dict_offsets.len() {
            return Err(FormatError::Corrupt {
                reason: "dict code out of bounds",
            });
        }
        let item_len = (dict_offsets[idx + 1] - dict_offsets[idx]) as usize;
        total_bytes = total_bytes
            .checked_add(item_len)
            .ok_or(FormatError::BoundsExceeded {
                reason: "materialized dict byte length overflow",
            })?;
        if total_bytes > MAX_BLOCK_RAW_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "materialized dict bytes exceed MAX_BLOCK_RAW_BYTES",
            });
        }
    }

    let mut out_offsets = Vec::with_capacity(row_count + 1);
    out_offsets.push(0u32);
    let mut out_bytes = String::with_capacity(total_bytes);
    for &(row, code) in selected_pairs {
        let cur_off = out_bytes.len() as u32;
        if out_offsets.len() <= row {
            out_offsets.resize(row + 1, cur_off);
        }
        let idx = code as usize;
        let start = dict_offsets[idx] as usize;
        let end = dict_offsets[idx + 1] as usize;
        out_bytes.push_str(&dict_str[start..end]);
        let _ = out_nulls.set(row, true);
        out_offsets.push(out_bytes.len() as u32);
    }
    let tail_off = out_bytes.len() as u32;
    if out_offsets.len() < row_count + 1 {
        out_offsets.resize(row_count + 1, tail_off);
    }
    Ok((out_offsets, out_bytes))
}

fn materialize_varlen_selected(
    dict_offsets: &[u32],
    dict_bytes: &[u8],
    row_count: usize,
    selected_pairs: &[(usize, u32)],
    out_nulls: &mut Bitmap,
) -> Result<(Vec<u32>, Vec<u8>), FormatError> {
    let mut total_bytes = 0usize;
    for &(_, code) in selected_pairs {
        let idx = code as usize;
        if idx + 1 >= dict_offsets.len() {
            return Err(FormatError::Corrupt {
                reason: "dict code out of bounds",
            });
        }
        let item_len = (dict_offsets[idx + 1] - dict_offsets[idx]) as usize;
        total_bytes = total_bytes
            .checked_add(item_len)
            .ok_or(FormatError::BoundsExceeded {
                reason: "materialized dict byte length overflow",
            })?;
        if total_bytes > MAX_BLOCK_RAW_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "materialized dict bytes exceed MAX_BLOCK_RAW_BYTES",
            });
        }
    }

    let mut out_offsets = Vec::with_capacity(row_count + 1);
    out_offsets.push(0u32);
    let mut out_bytes = Vec::with_capacity(total_bytes);
    for &(row, code) in selected_pairs {
        let cur_off = out_bytes.len() as u32;
        if out_offsets.len() <= row {
            out_offsets.resize(row + 1, cur_off);
        }
        let idx = code as usize;
        let start = dict_offsets[idx] as usize;
        let end = dict_offsets[idx + 1] as usize;
        out_bytes.extend_from_slice(&dict_bytes[start..end]);
        let _ = out_nulls.set(row, true);
        out_offsets.push(out_bytes.len() as u32);
    }
    let tail_off = out_bytes.len() as u32;
    if out_offsets.len() < row_count + 1 {
        out_offsets.resize(row_count + 1, tail_off);
    }
    Ok((out_offsets, out_bytes))
}

pub(crate) fn sum_varlen_take_bytes(
    offsets: &[u32],
    codes: &[u32],
    nulls: Option<&Bitmap>,
    limit: usize,
) -> Result<usize, FormatError> {
    let mut total_bytes: usize = 0;
    for (i, &c) in codes.iter().enumerate() {
        if nulls.is_none_or(|bm| bm.get(i)) {
            let idx = c as usize;
            if idx + 1 >= offsets.len() {
                return Err(FormatError::Corrupt {
                    reason: "dict code out of bounds",
                });
            }
            let item_len = (offsets[idx + 1] - offsets[idx]) as usize;
            total_bytes = total_bytes
                .checked_add(item_len)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "materialized dict byte length overflow",
                })?;
            if total_bytes > limit {
                return Err(FormatError::BoundsExceeded {
                    reason: "materialized dict bytes exceed MAX_BLOCK_RAW_BYTES",
                });
            }
        }
    }
    Ok(total_bytes)
}

pub(crate) fn check_varlen_take_bytes(
    offsets: &[u32],
    codes: &[u32],
    nulls: Option<&Bitmap>,
) -> Result<(), FormatError> {
    let _ = sum_varlen_take_bytes(offsets, codes, nulls, MAX_BLOCK_RAW_BYTES)?;
    Ok(())
}

pub(crate) fn materialize_from_dict(
    dict_values: &DecodedFlatColumn,
    codes: &[u32],
    nulls: Option<Bitmap>,
) -> Result<DecodedFlatColumn, FormatError> {
    let data = match dict_values.data() {
        DecodedFlat::Utf8(u) => {
            check_varlen_take_bytes(u.offsets(), codes, nulls.as_ref())?;
            DecodedFlat::Utf8(u.take(codes, nulls.as_ref())?)
        }
        DecodedFlat::Utf8Raw(u) => {
            check_varlen_take_bytes(u.offsets(), codes, nulls.as_ref())?;
            DecodedFlat::Utf8Raw(u.take(codes, nulls.as_ref())?)
        }
        DecodedFlat::Binary(b) => {
            check_varlen_take_bytes(b.offsets(), codes, nulls.as_ref())?;
            DecodedFlat::Binary(b.take(codes, nulls.as_ref())?)
        }
        DecodedFlat::FixedSizeBinary(v) => {
            let w = v.width() as usize;
            let Some(total_bytes) = codes.len().checked_mul(w) else {
                return Err(FormatError::BoundsExceeded {
                    reason: "materialized FixedSizeBinary dict exceeds MAX_BLOCK_RAW_BYTES",
                });
            };
            if total_bytes > MAX_BLOCK_RAW_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "materialized FixedSizeBinary dict exceeds MAX_BLOCK_RAW_BYTES",
                });
            }
            let mut out = Vec::with_capacity(total_bytes);
            for (i, &c) in codes.iter().enumerate() {
                if nulls.as_ref().is_some_and(|bm| !bm.get(i)) {
                    out.resize(out.len() + w, 0);
                } else {
                    let entry = v.get(c as usize).ok_or(FormatError::Corrupt {
                        reason: "dict code out of bounds",
                    })?;
                    out.extend_from_slice(entry);
                }
            }
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(v.width(), out)?)
        }
        _ => {
            return Err(FormatError::SchemaMismatch {
                reason: "unsupported dictionary value data type",
            });
        }
    };
    DecodedFlatColumn::try_new(data, nulls)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_dict_selected_parity(
        body: &[u8],
        row_count: usize,
        nulls: Option<&Bitmap>,
        dict: &FileDict,
    ) {
        let full = decode_dict_column(body, row_count, nulls.cloned(), dict)
            .unwrap()
            .materialize()
            .unwrap();

        let empty_mask = Bitmap::new_zeroed(row_count);
        let mut one_mask = Bitmap::new_zeroed(row_count);
        let _ = one_mask.set(row_count / 3, true);
        let mut scattered_mask = Bitmap::new_zeroed(row_count);
        for idx in [0usize, 1, 7, 19, 63, row_count - 1] {
            if idx < row_count {
                let _ = scattered_mask.set(idx, true);
            }
        }
        let all_mask = Bitmap::new_ones(row_count);

        for (name, mask) in [
            ("empty", &empty_mask),
            ("one_row", &one_mask),
            ("scattered", &scattered_mask),
            ("all_selected", &all_mask),
        ] {
            let sel = decode_dict_selected(body, row_count, nulls.cloned(), dict, mask)
                .unwrap()
                .materialize()
                .unwrap();
            assert_eq!(sel.len(), row_count, "{name}");
            for r in 0..row_count {
                if mask.get(r) {
                    assert_eq!(sel.is_null(r), full.is_null(r), "{name} row {r}");
                    if !full.is_null(r) {
                        assert_eq!(
                            sel.get_scalar(r).unwrap(),
                            full.get_scalar(r).unwrap(),
                            "{name} row {r}"
                        );
                    }
                } else {
                    assert!(sel.is_null(r), "{name} unselected row {r} must be null");
                }
            }
        }
    }

    #[cfg(feature = "write")]
    #[test]
    fn decode_dict_selected_parity_small_large_forbitpack_rle_and_all_null() {
        let row_count = 128usize;
        let mut valid_bits = Vec::with_capacity(row_count);
        for i in 0..row_count {
            valid_bits.push(i % 6 != 0);
        }
        let nulls = Bitmap::from_bools(&valid_bits);
        let all_nulls = Bitmap::new_zeroed(row_count);

        // 1. Small Utf8 FileDict with ForBitpack (non-repeating codes) and Rle (repeating runs).
        let small_dict_vals: Vec<String> = (0..16).map(|k| format!("small-entry-{k:02}")).collect();
        let small_dict = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(
                    Utf8Buffer::try_from_slices(small_dict_vals.iter().map(String::as_str))
                        .unwrap(),
                ),
                None,
            )
            .unwrap(),
            true,
        )
        .unwrap();
        let non_rle_codes: Vec<u32> = (0..row_count).map(|i| (i % 16) as u32).collect();
        let body_fb = encode_dict_codes_body(&non_rle_codes, Some(&nulls)).unwrap();
        assert_eq!(body_fb[0], 0);
        assert_dict_selected_parity(&body_fb, row_count, Some(&nulls), &small_dict);
        assert_dict_selected_parity(&body_fb, row_count, None, &small_dict);
        assert_dict_selected_parity(&body_fb, row_count, Some(&all_nulls), &small_dict);

        let rle_codes: Vec<u32> = (0..row_count).map(|i| ((i / 32) % 16) as u32).collect();
        let body_rle = encode_dict_codes_body(&rle_codes, None).unwrap();
        assert_eq!(body_rle[0], 1);
        assert_dict_selected_parity(&body_rle, row_count, Some(&nulls), &small_dict);
        assert_dict_selected_parity(&body_rle, row_count, None, &small_dict);

        // 2. Large Utf8 FileDict (> 256 KiB passthrough threshold) exercising zero-take materialization.
        let big_pad = "x".repeat(4096);
        let big_dict_vals: Vec<String> = (0..80).map(|k| format!("big-{k:03}-{big_pad}")).collect();
        let big_dict = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(
                    Utf8Buffer::try_from_slices(big_dict_vals.iter().map(String::as_str)).unwrap(),
                ),
                None,
            )
            .unwrap(),
            true,
        )
        .unwrap();
        assert!(big_dict.memory_bytes() > DICT_PASSTHROUGH_MAX_BYTES);
        let big_codes: Vec<u32> = (0..row_count).map(|i| (i % 80) as u32).collect();
        let big_body = encode_dict_codes_body(&big_codes, Some(&nulls)).unwrap();
        assert_dict_selected_parity(&big_body, row_count, Some(&nulls), &big_dict);

        // 3. Binary & FixedBytes16 FileDicts.
        let bin_vals: Vec<Vec<u8>> = (0..8)
            .map(|k| vec![k as u8, 0xFF, 0x00, (k * 3) as u8])
            .collect();
        let bin_dict = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Binary(
                    BinaryBuffer::try_from_slices(bin_vals.iter().map(Vec::as_slice)).unwrap(),
                ),
                None,
            )
            .unwrap(),
            false,
        )
        .unwrap();
        let bin_codes: Vec<u32> = (0..row_count).map(|i| (i % 8) as u32).collect();
        let bin_body = encode_dict_codes_body(&bin_codes, None).unwrap();
        assert_dict_selected_parity(&bin_body, row_count, None, &bin_dict);

        let f16_bytes: Vec<u8> = (0..8).flat_map(|k| [k as u8; 16]).collect();
        let f16_dict = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(16, f16_bytes).unwrap()),
                None,
            )
            .unwrap(),
            false,
        )
        .unwrap();
        assert_dict_selected_parity(&bin_body, row_count, Some(&nulls), &f16_dict);

        let f32_bytes: Vec<u8> = (0..8).flat_map(|k| [k as u8; 32]).collect();
        let f32_dict = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(32, f32_bytes).unwrap()),
                None,
            )
            .unwrap(),
            true,
        )
        .unwrap();
        let f32_dec = FileDict::decode(&f32_dict.encode(Codec::None, 0).unwrap(), true).unwrap();
        assert_eq!(f32_dec.value_kind(), DictValueKind::FixedN(32));
        assert_dict_selected_parity(&bin_body, row_count, Some(&nulls), &f32_dec);
    }

    #[cfg(feature = "write")]
    #[test]
    fn decode_dict_selected_empty_mask_rejects_out_of_bounds_codes() {
        let dict = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["a", "b"]).unwrap()),
                None,
            )
            .unwrap(),
            true,
        )
        .unwrap();
        let row_count = 16usize;
        let empty_mask = Bitmap::new_zeroed(row_count);

        // 1. ForBitpack sub_enc with out-of-bounds code (99 >= 2).
        let fb_bad = encode_dict_codes_body(&vec![99u32; row_count], None).unwrap();
        assert!(matches!(
            decode_dict_selected(&fb_bad, row_count, None, &dict, &empty_mask),
            Err(FormatError::Corrupt {
                reason: "dict code out of bounds",
            })
        ));

        // 2. Rle sub_enc with out-of-bounds code in a run (50 >= 2).
        let mut rle_codes = vec![0u32; 8];
        rle_codes.extend_from_slice(&[50u32; 8]);
        let rle_bad = encode_dict_codes_body(&rle_codes, None).unwrap();
        assert_eq!(rle_bad[0], 1);
        assert!(matches!(
            decode_dict_selected(&rle_bad, row_count, None, &dict, &empty_mask),
            Err(FormatError::Corrupt {
                reason: "dict code out of bounds",
            })
        ));
    }

    #[test]
    fn file_dict_rejects_unsorted_and_duplicate_entries_in_from_flat_and_decode() {
        // 1. Unsorted when sorted == true -> Corrupt.
        let unsorted_flat = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["zebra", "apple"]).unwrap()),
            None,
        )
        .unwrap();
        assert!(matches!(
            FileDict::from_flat(unsorted_flat.clone(), true),
            Err(FormatError::Corrupt {
                reason: "sorted dictionary entries are not strictly ascending",
            })
        ));
        // Valid unsorted dict encoded to DT01 bytes, then decoded with sorted == true -> Corrupt.
        let unsorted_dict = FileDict::from_flat(unsorted_flat, false).unwrap();
        let encoded_unsorted = unsorted_dict.encode(Codec::None, 0).unwrap();
        assert!(matches!(
            FileDict::decode(&encoded_unsorted, true),
            Err(FormatError::Corrupt {
                reason: "sorted dictionary entries are not strictly ascending",
            })
        ));

        // 2. Duplicate entries rejected for both sorted == true and sorted == false.
        let dup_flat = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["a", "b", "b"]).unwrap()),
            None,
        )
        .unwrap();
        assert!(matches!(
            FileDict::from_flat(dup_flat.clone(), true),
            Err(FormatError::Corrupt {
                reason: "sorted dictionary entries are not strictly ascending",
            })
        ));
        assert!(matches!(
            FileDict::from_flat(dup_flat, false),
            Err(FormatError::Corrupt {
                reason: "dictionary contains duplicate entries",
            })
        ));

        // 3. Hand-crafted DT01 with duplicate entries rejected by FileDict::decode(..., false).
        let mut raw_body = Vec::new();
        for off in [0u32, 1, 2] {
            raw_body.extend_from_slice(&off.to_le_bytes());
        }
        raw_body.extend_from_slice(b"aa");
        let crc = crc32c::crc32c(&raw_body);
        let mut dt01 = Vec::new();
        dt01.extend_from_slice(&DICT_MAGIC);
        dt01.extend_from_slice(&2u32.to_le_bytes());
        dt01.push(Codec::None as u8);
        dt01.push(DictValueKind::Utf8.wire_tag());
        dt01.extend_from_slice(&0u16.to_le_bytes());
        dt01.extend_from_slice(&(raw_body.len() as u32).to_le_bytes());
        dt01.extend_from_slice(&crc.to_le_bytes());
        dt01.extend_from_slice(&raw_body);
        assert!(matches!(
            FileDict::decode(&dt01, false),
            Err(FormatError::Corrupt {
                reason: "dictionary contains duplicate entries",
            })
        ));

        // 4. Invalid bit_width (> 32) rejected early in ForBitpack and Rle dict code bodies.
        let bad_fb_bw = [0u8, 0, 0, 0, 0, 33];
        assert!(matches!(
            decode_dict_codes_body(&bad_fb_bw, 4, 2, None),
            Err(FormatError::Corrupt {
                reason: "invalid u32 bit_width",
            })
        ));

        // 5. M2 regression: corrupt Dict RLE run_ends must be rejected by decode_dict_take
        // even when `indices` is empty or all selected rows are null.
        let dict_flat = DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["alpha", "beta"]).unwrap()),
            None,
        )
        .unwrap();
        let dict = FileDict::from_flat(dict_flat, true).unwrap();

        let build_dict_rle_block = |run_ends: &[u32]| -> Vec<u8> {
            let mut body = Vec::new();
            // Null bitmap for 4 all-null rows (1 byte = 0x00).
            body.push(0x00);
            // sub_enc = 1 (Rle)
            body.push(1);
            body.extend_from_slice(&(run_ends.len() as u32).to_le_bytes());
            // re_bw = 32 (raw little-endian u32s)
            body.push(32);
            for &end in run_ends {
                body.extend_from_slice(&end.to_le_bytes());
            }
            // rv_base = 0, rv_bw = 0 (all deltas 0 -> code 0)
            body.extend_from_slice(&0u32.to_le_bytes());
            body.push(0);
            body
        };

        let non_mono = build_dict_rle_block(&[2, 2]);
        let short_cov = build_dict_rle_block(&[1, 2]);
        let oob_end = build_dict_rle_block(&[5]);

        for (raw, expected_reason) in [
            (&non_mono, "invalid dict Rle run_ends"),
            (&short_cov, "dict Rle run_ends do not cover row_count"),
            (&oob_end, "invalid dict Rle run_ends"),
        ] {
            for indices in [&[][..], &[0usize, 3][..]] {
                let err =
                    decode_dict_take(&raw[1..], 4, Some(&raw[..1]), &dict, indices).unwrap_err();
                assert!(
                    matches!(err, FormatError::Corrupt { reason } if reason == expected_reason),
                    "expected {expected_reason:?} for indices={indices:?}, got {err:?}"
                );
            }
        }
        let bad_rle_bw = [1u8, 1, 0, 0, 0, 33];
        assert!(matches!(
            decode_dict_codes_body(&bad_rle_bw, 4, 2, None),
            Err(FormatError::Corrupt {
                reason: "invalid u32 bit_width",
            })
        ));
    }

    #[cfg(feature = "write")]
    #[test]
    fn pass16c_decode_dict_selected_dense_small_dict_fast_path_parity_and_corrupt_oob() {
        let row_count = 256usize;
        let dict_vals: Vec<String> = (0..12).map(|k| format!("dense-dict-{k:02}")).collect();
        let dict = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(
                    Utf8Buffer::try_from_slices(dict_vals.iter().map(String::as_str)).unwrap(),
                ),
                None,
            )
            .unwrap(),
            true,
        )
        .unwrap();
        assert!(dict.memory_bytes() <= DICT_PASSTHROUGH_MAX_BYTES);

        let codes: Vec<u32> = (0..row_count).map(|i| (i % 12) as u32).collect();
        let valid_bits: Vec<bool> = (0..row_count).map(|i| i % 5 != 0).collect();
        let nulls = Bitmap::from_bools(&valid_bits);
        let all_nulls = Bitmap::new_zeroed(row_count);
        let body = encode_dict_codes_body(&codes, Some(&nulls)).unwrap();
        assert_eq!(body[0], 0); // ForBitpack

        // Dense non-all-ones mask: 50% selected (`128 * 16 >= 256`, `!mask.all_ones()`).
        let dense_mask =
            Bitmap::from_bools(&(0..row_count).map(|i| i % 2 == 0).collect::<Vec<_>>());
        assert!(!dense_mask.all_ones());
        assert!(dense_mask.count_ones() * 16 >= row_count);

        for row_nulls in [None, Some(&nulls), Some(&all_nulls)] {
            let full = decode_dict_column(&body, row_count, row_nulls.cloned(), &dict)
                .unwrap()
                .materialize()
                .unwrap();
            let sel_col =
                decode_dict_selected(&body, row_count, row_nulls.cloned(), &dict, &dense_mask)
                    .unwrap();
            if row_nulls == Some(&all_nulls) {
                assert!(matches!(sel_col, DecodedColumn::Const { .. }));
            } else {
                assert!(matches!(sel_col, DecodedColumn::Dict(_)));
            }
            let sel = sel_col.materialize().unwrap();
            for r in 0..row_count {
                if dense_mask.get(r) {
                    assert_eq!(sel.is_null(r), full.is_null(r), "row {r}");
                    if !full.is_null(r) {
                        assert_eq!(sel.get_scalar(r).unwrap(), full.get_scalar(r).unwrap());
                    }
                } else {
                    assert!(sel.is_null(r), "unselected row {r} must be null");
                }
            }
        }

        // Corrupt out-of-bounds code on a selected row must be rejected by the dense fast path.
        let mut oob_codes = codes;
        oob_codes[42] = 99; // row 42 is selected (even) and valid (42 % 5 != 0)
        let oob_body = encode_dict_codes_body(&oob_codes, Some(&nulls)).unwrap();
        assert_eq!(oob_body[0], 0);
        assert!(matches!(
            decode_dict_selected(&oob_body, row_count, Some(nulls), &dict, &dense_mask),
            Err(FormatError::Corrupt {
                reason: "dict code out of bounds",
            })
        ));
    }

    #[cfg(feature = "write")]
    #[test]
    fn pass22_dict_max_entry_len_fast_path_and_exact_fallback() {
        // 1. Empty dicts -> max_entry_len == 0 across all 4 DictValueKinds.
        let empty_utf8 = FileDict::from_flat(
            DecodedFlatColumn::try_new(DecodedFlat::Utf8(Utf8Buffer::empty()), None).unwrap(),
            true,
        )
        .unwrap();
        assert_eq!(empty_utf8.max_entry_len(), 0);

        let empty_bin = FileDict::from_flat(
            DecodedFlatColumn::try_new(DecodedFlat::Binary(BinaryBuffer::empty()), None).unwrap(),
            false,
        )
        .unwrap();
        assert_eq!(empty_bin.max_entry_len(), 0);

        let empty_f8 = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_empty(8).unwrap()),
                None,
            )
            .unwrap(),
            true,
        )
        .unwrap();
        assert_eq!(empty_f8.max_entry_len(), 0);

        let empty_f16 = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_empty(16).unwrap()),
                None,
            )
            .unwrap(),
            false,
        )
        .unwrap();
        assert_eq!(empty_f16.max_entry_len(), 0);

        let empty_f32 = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_empty(32).unwrap()),
                None,
            )
            .unwrap(),
            true,
        )
        .unwrap();
        assert_eq!(empty_f32.max_entry_len(), 0);
        let empty_f32_dec =
            FileDict::decode(&empty_f32.encode(Codec::None, 0).unwrap(), true).unwrap();
        assert_eq!(empty_f32_dec.value_kind(), DictValueKind::FixedN(32));
        assert!(empty_f32_dec.is_empty());

        // 2. 1-entry large string (1 MiB, guarding B4!): must compute max_entry_len == 1 MiB
        //    and reject 8,192 repetitions (8 GiB logical) with BoundsExceeded.
        let one_mib = "A".repeat(1024 * 1024);
        let single_huge_dict = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices([one_mib.as_str()]).unwrap()),
                None,
            )
            .unwrap(),
            true,
        )
        .unwrap();
        assert_eq!(single_huge_dict.max_entry_len(), 1024 * 1024);

        let codes_8k = vec![0u32; 8_192];
        assert!(matches!(
            dict_logical_materialized_bytes_with_max(
                single_huge_dict.values(),
                single_huge_dict.max_entry_len(),
                &codes_8k,
                None,
                MAX_BLOCK_RAW_BYTES,
            ),
            Err(FormatError::BoundsExceeded { .. })
        ));
        let body_8k = encode_dict_codes_body(&codes_8k, None).unwrap();
        assert!(matches!(
            decode_dict_column(&body_8k, 8_192, None, &single_huge_dict),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 3. Multi-entry Utf8/Binary and Fixed8/Fixed16 max_entry_len values.
        let multi_utf8 = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(
                    Utf8Buffer::try_from_slices(["a", "medium", "longest-entry"]).unwrap(),
                ),
                None,
            )
            .unwrap(),
            false,
        )
        .unwrap();
        assert_eq!(multi_utf8.max_entry_len(), "longest-entry".len());

        let multi_bin = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Binary(
                    BinaryBuffer::try_from_slices([&b"x"[..], &b"0123456789"[..], &b"yz"[..]])
                        .unwrap(),
                ),
                None,
            )
            .unwrap(),
            false,
        )
        .unwrap();
        assert_eq!(multi_bin.max_entry_len(), 10);

        let f8 = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::FixedSizeBinary(
                    FixedBinaryBuffer::try_new(8, [vec![1u8; 8], vec![2u8; 8]].concat()).unwrap(),
                ),
                None,
            )
            .unwrap(),
            true,
        )
        .unwrap();
        assert_eq!(f8.max_entry_len(), 8);

        let f16 = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::FixedSizeBinary(
                    FixedBinaryBuffer::try_new(16, vec![3u8; 16]).unwrap(),
                ),
                None,
            )
            .unwrap(),
            true,
        )
        .unwrap();
        assert_eq!(f16.max_entry_len(), 16);

        // 4. O(1) fast path when upper <= limit, exact fallback when upper > limit or overflows.
        let huge_entry = "Z".repeat(64 * 1024);
        let mixed_dict = FileDict::from_flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(
                    Utf8Buffer::try_from_slices(["tiny", huge_entry.as_str()]).unwrap(),
                ),
                None,
            )
            .unwrap(),
            false,
        )
        .unwrap();
        assert_eq!(mixed_dict.max_entry_len(), 64 * 1024);
        assert!(mixed_dict.memory_bytes() <= DICT_PASSTHROUGH_MAX_BYTES);

        // Fast path: 2 rows * 64 KiB + offsets <= 256 KiB.
        let fast_codes = vec![0u32, 1u32];
        let fast_est = dict_logical_materialized_bytes_with_max(
            mixed_dict.values(),
            mixed_dict.max_entry_len(),
            &fast_codes,
            None,
            256 * 1024,
        )
        .unwrap();
        assert!(fast_est <= 256 * 1024);

        // Exact fallback: 100 rows referencing only code 0 ("tiny", 4 B each -> ~804 B total),
        // even though upper bound (100 * 64 KiB = 6.4 MiB) exceeds limit (8 KiB).
        let short_codes = vec![0u32; 100];
        let exact_ok = dict_logical_materialized_bytes_with_max(
            mixed_dict.values(),
            mixed_dict.max_entry_len(),
            &short_codes,
            None,
            8 * 1024,
        )
        .unwrap();
        assert_eq!(exact_ok, (100 + 1) * 4 + 100 * 4);

        // Overflow of upper-bound estimate (max_entry_len = usize::MAX) must still fall back
        // cleanly to exact check and accept short rows!
        let overflow_fallback = dict_logical_materialized_bytes_with_max(
            mixed_dict.values(),
            usize::MAX,
            &short_codes,
            None,
            8 * 1024,
        )
        .unwrap();
        assert_eq!(overflow_fallback, exact_ok);

        // Genuine limit exceedance on selected rows is still rejected with BoundsExceeded.
        let mixed_codes_exceed = vec![1u32; 2]; // 128 KiB > 64 KiB limit
        assert!(matches!(
            dict_logical_materialized_bytes_with_max(
                mixed_dict.values(),
                mixed_dict.max_entry_len(),
                &mixed_codes_exceed,
                None,
                64 * 1024,
            ),
            Err(FormatError::BoundsExceeded { .. })
        ));
    }

    #[test]
    fn file_dict_decode_rejects_invalid_utf8() {
        let mut raw_body = Vec::new();
        for off in [0u32, 2] {
            raw_body.extend_from_slice(&off.to_le_bytes());
        }
        raw_body.extend_from_slice(&[0xFF, 0xFE]);
        let crc = crc32c::crc32c(&raw_body);
        let mut dt01 = Vec::new();
        dt01.extend_from_slice(&DICT_MAGIC);
        dt01.extend_from_slice(&1u32.to_le_bytes());
        dt01.push(Codec::None as u8);
        dt01.push(DictValueKind::Utf8.wire_tag());
        dt01.extend_from_slice(&0u16.to_le_bytes());
        dt01.extend_from_slice(&(raw_body.len() as u32).to_le_bytes());
        dt01.extend_from_slice(&crc.to_le_bytes());
        dt01.extend_from_slice(&raw_body);
        assert!(matches!(
            FileDict::decode(&dt01, false),
            Err(FormatError::InvalidUtf8)
        ));
    }
}
