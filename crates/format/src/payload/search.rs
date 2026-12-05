//! Exact substring search (`LIKE` / `ILIKE`) over inline payloads and `.ctpk` chunk packs.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::BuildHasherDefault;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use memchr::memmem;

use crate::FormatError;
use crate::bitmap::Bitmap;
use crate::format::{ChunkLoc, MAX_ROW_PAYLOAD_BYTES, PackDecoderDict, PackPostscript};
use crate::hooks::CancelFlag;
use crate::payload::pack::{
    ChunkPackReader, EdgePostingBucketPlan, EdgePostingBuckets, EdgePostingMeta, FlatEdgeTable,
    PackCoalesceMode, PackCoalescedPlan, PackToc, PostingBucketPlan, TrigramSectionData,
    check_chunks_budget_with_toc, plan_pack_coalesced_ranges, unpack_pack_coalesced_ranges,
};
use crate::payload::posting::{
    BITSET_PROMOTE_MIN_IDS, BLOCK16_SHIFT, DecodedDisjointEntry, MAX_FILTER_BITSET_UNITS,
    PackPostingGranularity, PostingBucket, PostingEntryRef, PostingIndexMeta, PostingIntersection,
    bitset_popcount_bytes, decode_disjoint_entry, ids_to_bitset, intersect_posting_probes,
    posting_bucket_for_key,
};
#[cfg(test)]
use crate::payload::{FLAT_REF_CHUNKS, FLAT_REF_INLINE, FLAT_REF_NULL};
use crate::payload::{FlatPayloadRefs, PayloadRefRow};
use crate::simd::find_masked_pair;
use crate::simd::trigram::{
    TrigramBloom, ascii_lowercase_append, ascii_lowercase_fold_ks_into, ascii_lowercase_into,
    contains_kelvin_or_long_s, trigram_hash_key, trigram_key_u24,
};

/// Maximum needle byte length guaranteed to span at most two adjacent `>= 256 B` chunks
/// and lie completely inside `tail_63(left) || head_63(right)` when crossing a boundary.
pub(crate) const MAX_EDGE_NEEDLE_LEN: usize = 64;
/// Maximum total `.ctpk` chunk bytes retained from Phase-1 substring scans for Phase-2 reuse (`64 MiB`).
pub(crate) const PHASE1_RETAINED_CHUNKS_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Maximum posting probes issued per query on local packs (R2).
pub(crate) const MAX_LOCAL_POSTING_PROBES: usize = 64;
/// Maximum posting probes issued per query on remote/S3 packs (R2: bounded to 1 coalesced wave).
pub(crate) const MAX_REMOTE_POSTING_PROBES: usize = 8;
/// Maximum disjoint pigeonhole probes issued for long needles on local packs.
const MAX_DISJOINT_LOCAL_PROBES: usize = 32;
/// Maximum disjoint pigeonhole probes issued for long needles on remote/S3 packs.
const MAX_DISJOINT_REMOTE_PROBES: usize = 16;

/// Thread-safe, strictly bounded cache of `.ctpk` chunk bytes retained during Phase-1 substring
/// evaluation so Phase-2 materialization can skip re-reading matched chunks from `.ctpk`.
///
/// Peak retained + in-flight reserved bytes across all concurrent frames, mini-blocks, and
/// row-groups sharing this instance can never exceed `max_bytes` (default `64 MiB`).
#[derive(Clone)]
pub(crate) struct RetainedPackChunks {
    inner: Arc<RetainedPackChunksInner>,
}

struct RetainedPackChunksInner {
    #[cfg(test)]
    max_bytes: usize,
    remaining: AtomicUsize,
    chunks: Mutex<HashMap<([u8; 16], u32), Bytes>>,
}

impl Default for RetainedPackChunks {
    fn default() -> Self {
        Self::new(PHASE1_RETAINED_CHUNKS_MAX_BYTES)
    }
}

impl RetainedPackChunks {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(RetainedPackChunksInner {
                #[cfg(test)]
                max_bytes,
                remaining: AtomicUsize::new(max_bytes),
                chunks: Mutex::new(HashMap::new()),
            }),
        }
    }

    #[inline]
    pub(crate) fn remaining_bytes(&self) -> usize {
        self.inner.remaining.load(Ordering::Acquire)
    }

    #[inline]
    #[cfg(test)]
    pub(crate) fn used_bytes(&self) -> usize {
        self.inner.max_bytes.saturating_sub(self.remaining_bytes())
    }

    /// Atomically reserves `len` bytes from the remaining retention budget.
    #[inline]
    pub(crate) fn try_reserve(&self, len: usize) -> bool {
        let mut cur = self.inner.remaining.load(Ordering::Acquire);
        loop {
            let Some(next) = cur.checked_sub(len) else {
                return false;
            };
            match self.inner.remaining.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Releases `len` previously reserved bytes back to the retention budget.
    #[inline]
    pub(crate) fn release(&self, len: usize) {
        self.inner.remaining.fetch_add(len, Ordering::AcqRel);
    }

    /// Inserts `(pack_id, cid) -> data` if `data.len()` fits within the remaining budget.
    ///
    /// If `(pack_id, cid)` is already retained, drops `data` and refunds its reservation.
    pub(crate) fn insert_if_fits(&self, pack_id: [u8; 16], cid: u32, data: Bytes) -> bool {
        let len = data.len();
        if !self.try_reserve(len) {
            return false;
        }
        let mut guard = self.inner.chunks.lock().unwrap_or_else(|p| p.into_inner());
        let key = (pack_id, cid);
        if let std::collections::hash_map::Entry::Vacant(e) = guard.entry(key) {
            e.insert(data);
            true
        } else {
            drop(guard);
            drop(data);
            self.release(len);
            true
        }
    }

    /// Inserts chunks whose byte lengths were already reserved via [`Self::try_reserve`],
    /// refunding the byte budget for any chunk keys that were already retained.
    fn insert_reserved_batch(&self, pack_id: [u8; 16], items: Vec<(u32, Bytes)>) {
        if items.is_empty() {
            return;
        }
        let mut refund = 0usize;
        let mut guard = self.inner.chunks.lock().unwrap_or_else(|p| p.into_inner());
        for (cid, data) in items {
            let len = data.len();
            if let std::collections::hash_map::Entry::Vacant(e) = guard.entry((pack_id, cid)) {
                e.insert(data);
            } else {
                drop(data);
                refund = refund.saturating_add(len);
            }
        }
        drop(guard);
        if refund > 0 {
            self.release(refund);
        }
    }

    pub(crate) fn into_map(self) -> HashMap<([u8; 16], u32), Bytes> {
        match Arc::try_unwrap(self.inner) {
            Ok(inner) => inner.chunks.into_inner().unwrap_or_else(|p| p.into_inner()),
            Err(arc) => std::mem::take(&mut *arc.chunks.lock().unwrap_or_else(|p| p.into_inner())),
        }
    }
}

/// RAII guard for per-frame reserved chunk copies that automatically refunds its atomic
/// budget if the frame callback exits early with an error before committing.
struct ReservedFrameChunks<'a> {
    retained: &'a RetainedPackChunks,
    items: Vec<(u32, Bytes)>,
    reserved_bytes: usize,
}

impl<'a> ReservedFrameChunks<'a> {
    fn new(retained: &'a RetainedPackChunks) -> Self {
        Self {
            retained,
            items: Vec::new(),
            reserved_bytes: 0,
        }
    }

    fn try_push(&mut self, cid: u32, slice: &[u8]) -> bool {
        let len = slice.len();
        if !self.retained.try_reserve(len) {
            return false;
        }
        self.reserved_bytes = self.reserved_bytes.saturating_add(len);
        self.items.push((cid, Bytes::copy_from_slice(slice)));
        true
    }

    fn commit(mut self, pack_id: [u8; 16]) {
        let items = std::mem::take(&mut self.items);
        self.reserved_bytes = 0;
        self.retained.insert_reserved_batch(pack_id, items);
    }
}

impl Drop for ReservedFrameChunks<'_> {
    fn drop(&mut self) {
        if self.reserved_bytes > 0 {
            self.items.clear();
            self.retained.release(self.reserved_bytes);
            self.reserved_bytes = 0;
        }
    }
}

/// Compact O(total_chunk_refs) index of chunks sharing a `(row, frame_id)` group so matched
/// multi-chunk rows can retain their same-frame sibling chunks without O(K^2) expansion.
struct SameFrameSiblings {
    groups: Vec<Vec<u32>>,
    cid_to_groups: HashMap<u32, Vec<usize>>,
}

impl SameFrameSiblings {
    fn empty() -> Self {
        Self {
            groups: Vec::new(),
            cid_to_groups: HashMap::new(),
        }
    }

    fn record_row_groups(
        by_frame: &mut Vec<(u32, u32)>,
        groups: &mut Vec<Vec<u32>>,
        cid_to_groups: &mut HashMap<u32, Vec<usize>>,
    ) {
        if by_frame.len() <= 1 {
            return;
        }
        by_frame.sort_unstable();
        by_frame.dedup();
        let mut i = 0usize;
        while i < by_frame.len() {
            let fid = by_frame[i].0;
            let mut j = i + 1;
            while j < by_frame.len() && by_frame[j].0 == fid {
                j += 1;
            }
            if j - i > 1 {
                let group_idx = groups.len();
                let mut group = Vec::with_capacity(j - i);
                for &(_, cid) in &by_frame[i..j] {
                    group.push(cid);
                    cid_to_groups.entry(cid).or_default().push(group_idx);
                }
                groups.push(group);
            }
            i = j;
        }
    }

    fn build(
        row_refs: &[PayloadRefRow],
        chunk_rows: &[usize],
        pack_idx: u16,
        toc_chunks: &[ChunkLoc],
    ) -> Self {
        let mut groups: Vec<Vec<u32>> = Vec::new();
        let mut cid_to_groups: HashMap<u32, Vec<usize>> = HashMap::new();
        let mut by_frame: Vec<(u32, u32)> = Vec::new();

        for &row_idx in chunk_rows {
            by_frame.clear();
            if let PayloadRefRow::Chunks(refs) = &row_refs[row_idx] {
                for &(p, cid) in refs {
                    if p == pack_idx {
                        by_frame.push((toc_chunks[cid as usize].frame_id, cid));
                    }
                }
            }
            Self::record_row_groups(&mut by_frame, &mut groups, &mut cid_to_groups);
        }

        Self {
            groups,
            cid_to_groups,
        }
    }

    fn build_multi_flat(
        mb_refs: &[Arc<FlatPayloadRefs>],
        mb_chunk_rows: &[Arc<Vec<usize>>],
        slice_has_multi_chunk: &[bool],
        pack_idx: u16,
        toc_chunks: &[ChunkLoc],
    ) -> Self {
        let mut groups: Vec<Vec<u32>> = Vec::new();
        let mut cid_to_groups: HashMap<u32, Vec<usize>> = HashMap::new();
        let mut by_frame: Vec<(u32, u32)> = Vec::new();

        for (m, (refs, chunk_rows)) in mb_refs.iter().zip(mb_chunk_rows.iter()).enumerate() {
            if !slice_has_multi_chunk[m] {
                continue;
            }
            for &row_idx in chunk_rows.iter() {
                if row_idx >= refs.len() {
                    continue;
                }
                by_frame.clear();
                let (ps, cs) = refs.chunk_refs(row_idx);
                for (&p, &cid) in ps.iter().zip(cs.iter()) {
                    if p == pack_idx {
                        by_frame.push((toc_chunks[cid as usize].frame_id, cid));
                    }
                }
                Self::record_row_groups(&mut by_frame, &mut groups, &mut cid_to_groups);
            }
        }

        Self {
            groups,
            cid_to_groups,
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    #[inline]
    fn group_indices(&self, cid: u32) -> Option<&[usize]> {
        self.cid_to_groups.get(&cid).map(Vec::as_slice)
    }

    #[inline]
    fn group(&self, group_idx: usize) -> &[u32] {
        &self.groups[group_idx]
    }
}

/// Folds Greek Final Sigma (`U+03C2` -> `U+03C3`) and Church Slavonic Cyrillic (`U+1C80..=U+1C88`
/// -> lowercase Cyrillic peers) to match `regex (?i)` `CASE_FOLDING_SIMPLE`.
#[inline]
fn fold_ilike_char(c: char) -> char {
    match c {
        '\u{03C2}' => '\u{03C3}',
        '\u{1C80}' => '\u{0432}',
        '\u{1C81}' => '\u{0434}',
        '\u{1C82}' => '\u{043E}',
        '\u{1C83}' => '\u{0441}',
        '\u{1C84}' | '\u{1C85}' => '\u{0442}',
        '\u{1C86}' => '\u{044A}',
        '\u{1C87}' => '\u{0463}',
        '\u{1C88}' => '\u{A64B}',
        _ => c,
    }
}

/// Context-free Unicode lowercasing for `ILIKE` matching.
///
/// Lowers each Unicode scalar independently (`char::to_lowercase`) and applies [`fold_ilike_char`],
/// guaranteeing strict homomorphism `lower(A || B) == lower(A) || lower(B)` across arbitrary UTF-8
/// chunk boundaries while keeping `"ΟΔΥΣΣΕΥΣ" ILIKE '%ς'` and Church Slavonic Cyrillic exact.
pub(crate) fn unicode_lowercase_context_free_into(s: &str, out: &mut String) {
    out.clear();
    out.reserve(s.len());
    for c in s.chars() {
        let fc = fold_ilike_char(c);
        if fc != c {
            out.push(fc);
        } else {
            for lc in c.to_lowercase() {
                out.push(fold_ilike_char(lc));
            }
        }
    }
}

#[inline]
fn ascii_prefix_len(bytes: &[u8]) -> usize {
    const NON_ASCII_MASK: u64 = 0x8080_8080_8080_8080;
    let (chunks, rem) = bytes.as_chunks::<8>();
    for (idx, &chunk) in chunks.iter().enumerate() {
        if (u64::from_ne_bytes(chunk) & NON_ASCII_MASK) != 0 {
            let base = idx * 8;
            for (j, &b) in chunk.iter().enumerate() {
                if b >= 0x80 {
                    return base + j;
                }
            }
        }
    }
    let base = chunks.len() * 8;
    for (j, &b) in rem.iter().enumerate() {
        if b >= 0x80 {
            return base + j;
        }
    }
    bytes.len()
}

/// Returns `true` iff `c` belongs to a proven 100%-caseless Unicode script block where
/// `c.to_lowercase()` == `c`, `c.to_uppercase()` == `c`, and NO other Unicode scalar in
/// `0..=0x10FFFF` lowercases or simple-case-folds to `c` (verified exhaustively against
/// `regex-syntax 0.8.12` `CASE_FOLDING_SIMPLE` / Unicode 16.0 and `rustc 1.99.1` / Unicode 17.0).
///
/// Because `ascii_lowercase_append` preserves all bytes `>= 0x80` verbatim, the UTF-8 byte
/// sequence of every scalar accepted here is strictly invariant in both `.ctpk` trigram blooms
/// and raw payload frames under `ILIKE`.
#[inline]
fn is_caseless_unicode_scalar(c: char) -> bool {
    matches!(
        c,
        '\u{0590}'..='\u{06FF}'      // Hebrew & Arabic
            | '\u{0900}'..='\u{097F}'  // Devanagari
            | '\u{0E00}'..='\u{0E7F}'  // Thai
            | '\u{3000}'..='\u{9FFF}'  // CJK punctuation, Hiragana, Katakana, CJK Unified
            | '\u{AC00}'..='\u{D7AF}'  // Hangul Syllables
            | '\u{F900}'..='\u{FAFF}'  // CJK Compatibility Ideographs
            | '\u{1F300}'..='\u{1FAFF}' // Emoji & Pictographs
            | '\u{20000}'..='\u{2FFFF}' // CJK Extension B..F
    )
}

/// Returns the closed set of 2-byte UTF-8 case variants for `c` under context-free Unicode
/// lowercasing (`char::to_lowercase()` with `'ς' -> 'σ'` and Church Slavonic `U+1C80..=U+1C88`
/// folding), or `None` if `c` has any non-2-byte peer, multi-char expansion, or lies outside the
/// covered Latin/Greek/Cyrillic ranges.
///
/// Assumes index-time `ascii_lowercase_fold_ks_into` folding so 3-byte Church Slavonic scalars
/// (`U+1C80..=U+1C88`) in haystacks are already indexed under their lowercase Cyrillic peers.
fn closed_two_byte_case_variants(c: char) -> Option<([[u8; 2]; 3], u8)> {
    let cp = c as u32;
    let encode_pair = |a: char, b: char| -> [[u8; 2]; 3] {
        let mut out = [[0u8; 2]; 3];
        a.encode_utf8(&mut out[0]);
        b.encode_utf8(&mut out[1]);
        out
    };
    let encode_triple = |a: char, b: char, d: char| -> [[u8; 2]; 3] {
        let mut out = [[0u8; 2]; 3];
        a.encode_utf8(&mut out[0]);
        b.encode_utf8(&mut out[1]);
        d.encode_utf8(&mut out[2]);
        out
    };
    match cp {
        // Latin-1 Supplement (29 pairs + ÿ/Ÿ; excludes Å/å and ß)
        0x00C0..=0x00C4 | 0x00C6..=0x00D6 | 0x00D8..=0x00DE => {
            Some((encode_pair(c, char::from_u32(cp + 0x20)?), 2))
        }
        0x00E0..=0x00E4 | 0x00E6..=0x00F6 | 0x00F8..=0x00FE => {
            Some((encode_pair(c, char::from_u32(cp - 0x20)?), 2))
        }
        0x00FF | 0x0178 => Some((encode_pair('\u{00FF}', '\u{0178}'), 2)),
        // Latin Extended-A (61 clean 2-way 2-byte pairs; excludes İ, ı, ĸ, ŉ, ſ)
        0x0100..=0x012F | 0x0132..=0x0137 | 0x014A..=0x0177 => {
            Some((encode_pair(c, char::from_u32(cp ^ 1)?), 2))
        }
        0x0139..=0x0148 | 0x0179..=0x017E => {
            let peer = if cp & 1 == 1 { cp + 1 } else { cp - 1 };
            Some((encode_pair(c, char::from_u32(peer)?), 2))
        }
        // Greek 2-way pairs (excludes Ω/ω, µ, ΐ, ΰ)
        0x0391..=0x0397 | 0x0399..=0x039F | 0x03A0..=0x03A1 | 0x03A4..=0x03A8 | 0x03AA..=0x03AB => {
            Some((encode_pair(c, char::from_u32(cp + 0x20)?), 2))
        }
        0x03B1..=0x03B7 | 0x03B9..=0x03BF | 0x03C0..=0x03C1 | 0x03C4..=0x03C8 | 0x03CA..=0x03CB => {
            Some((encode_pair(c, char::from_u32(cp - 0x20)?), 2))
        }
        0x0386 | 0x03AC => Some((encode_pair('\u{0386}', '\u{03AC}'), 2)),
        0x0388 | 0x03AD => Some((encode_pair('\u{0388}', '\u{03AD}'), 2)),
        0x0389 | 0x03AE => Some((encode_pair('\u{0389}', '\u{03AE}'), 2)),
        0x038A | 0x03AF => Some((encode_pair('\u{038A}', '\u{03AF}'), 2)),
        0x038C | 0x03CC => Some((encode_pair('\u{038C}', '\u{03CC}'), 2)),
        0x038E | 0x03CD => Some((encode_pair('\u{038E}', '\u{03CD}'), 2)),
        0x038F | 0x03CE => Some((encode_pair('\u{038F}', '\u{03CE}'), 2)),
        // Greek 3-way equivalence classes
        0x0398 | 0x03B8 | 0x03F4 => Some((encode_triple('\u{0398}', '\u{03B8}', '\u{03F4}'), 3)),
        0x03A3 | 0x03C3 | 0x03C2 => Some((encode_triple('\u{03A3}', '\u{03C3}', '\u{03C2}'), 3)),
        // Cyrillic (U+0400..=U+045F)
        0x0400..=0x040F => Some((encode_pair(c, char::from_u32(cp + 0x50)?), 2)),
        0x0450..=0x045F => Some((encode_pair(c, char::from_u32(cp - 0x50)?), 2)),
        0x0410..=0x042F => Some((encode_pair(c, char::from_u32(cp + 0x20)?), 2)),
        0x0430..=0x044F => Some((encode_pair(c, char::from_u32(cp - 0x20)?), 2)),
        _ => None,
    }
}

/// Returns a byte mask of length `full.len()` where `mask[i]` is `true` iff byte `full[i]` is
/// guaranteed to appear at that exact relative byte position (up to ASCII case on `A..=Z`/`a..=z`)
/// in every raw haystack matching `full` under `ILIKE`.
///
/// Excludes `'k'`/`'K'` and `'s'`/`'S'` (via [`is_safe_ilike_ascii_byte`]) and trailing `'i'`/`'I'`
/// (which could precede combining dot above `U+0307`) because `.ctpk` trigram blooms index both
/// raw and `K` -> `k` / `ſ` -> `s` folded chunks, where `K` (3 B) and `ſ` (2 B) can expand/split
/// differently across boundaries relative to ASCII `'k'`/`'s'`.
fn build_safe_ilike_byte_mask(full: &[u8]) -> Vec<bool> {
    let mut mask = vec![false; full.len()];
    for (i, (&b, slot)) in full.iter().zip(&mut mask).enumerate() {
        let trailing_i = matches!(b, b'i' | b'I')
            && (i + 1 == full.len() || full[i + 1..].starts_with(&[0xCC, 0x87]));
        *slot = is_safe_ilike_ascii_byte(b) && !trailing_i;
    }
    mask
}

/// Returns `(targets, masks)` for 2-byte UTF-8 case variants where a single `(b | mask) == target`
/// SIMD check covers all case peers with high selectivity (`mask0` <= 1 bit, `mask1` <= 2 bits).
///
/// Excludes Cyrillic letters whose simple-case-fold peer is a 3-byte Church Slavonic scalar
/// (`U+1C80..=U+1C87`) so raw-chunk SIMD anchors never miss `ᲀ..ᲇ` in haystacks.
fn two_byte_case_simd_mask(c: char) -> Option<([u8; 2], [u8; 2])> {
    if matches!(
        c as u32,
        0x0412
            | 0x0432
            | 0x0414
            | 0x0434
            | 0x041E
            | 0x043E
            | 0x0421
            | 0x0441
            | 0x0422
            | 0x0442
            | 0x042A
            | 0x044A
            | 0x0462
            | 0x0463
    ) {
        return None;
    }
    let (variants, len) = closed_two_byte_case_variants(c)?;
    let mut or0 = 0u8;
    let mut and0 = 0xFFu8;
    let mut or1 = 0u8;
    let mut and1 = 0xFFu8;
    for v in &variants[..usize::from(len)] {
        or0 |= v[0];
        and0 &= v[0];
        or1 |= v[1];
        and1 &= v[1];
    }
    let mask0 = or0 ^ and0;
    let mask1 = or1 ^ and1;
    if mask0.count_ones() <= 1 && mask1.count_ones() <= 2 {
        Some(([or0, or1], [mask0, mask1]))
    } else {
        None
    }
}

#[inline]
fn masked_byte_freq_rank(target: u8, mask: u8) -> u8 {
    if target < 0x80 {
        ASCII_BYTE_FREQ_RANK[target.to_ascii_lowercase() as usize].saturating_add(if mask != 0 {
            5
        } else {
            0
        })
    } else if mask == 0x00 && matches!(target, 0xC3 | 0xC4 | 0xC5 | 0xCE | 0xCF | 0xD0 | 0xD1) {
        50
    } else if mask != 0x00 && matches!(target, 0xC3 | 0xC5 | 0xCF | 0xD1) {
        55
    } else {
        10 + (mask.count_ones() as u8) * 3
    }
}

#[derive(Clone, Copy, Debug)]
struct MaskedPair {
    idx0: usize,
    dist: usize,
    b0: u8,
    mask0: u8,
    b1: u8,
    mask1: u8,
}

pub(crate) struct UnicodeMaskedAnchor {
    targets: Vec<u8>,
    masks: Vec<u8>,
    pair: MaskedPair,
    max_prefix_bytes: usize,
    max_suffix_bytes: usize,
}

fn select_masked_pair(targets: &[u8], masks: &[u8]) -> MaskedPair {
    debug_assert!(targets.len() >= 2 && targets.len() == masks.len());
    let mut p0 = 0usize;
    let mut best_r0 = masked_byte_freq_rank(targets[0], masks[0]);
    for i in 1..targets.len() {
        let r = masked_byte_freq_rank(targets[i], masks[i]);
        if r < best_r0 {
            best_r0 = r;
            p0 = i;
        }
    }

    let mut p1 = if p0 == 0 { 1 } else { 0 };
    let mut best_key = (
        masked_byte_freq_rank(targets[p1], masks[p1]),
        p1.abs_diff(p0) < 2,
    );
    for i in 0..targets.len() {
        if i == p0 {
            continue;
        }
        let key = (
            masked_byte_freq_rank(targets[i], masks[i]),
            i.abs_diff(p0) < 2,
        );
        if key < best_key {
            best_key = key;
            p1 = i;
        }
    }

    let idx0 = p0.min(p1);
    let idx1 = p0.max(p1);
    MaskedPair {
        idx0,
        dist: idx1 - idx0,
        b0: targets[idx0],
        mask0: masks[idx0],
        b1: targets[idx1],
        mask1: masks[idx1],
    }
}

#[inline]
fn raw_matches_masked_anchor(hay: &[u8], targets: &[u8], masks: &[u8]) -> bool {
    let n = targets.len();
    if n == 0 || hay.len() < n {
        return false;
    }
    hay.windows(n).any(|w| {
        w.iter()
            .zip(targets.iter().zip(masks.iter()))
            .all(|(&h, (&t, &m))| (h | m) == t)
    })
}

/// Extracts the longest masked SIMD anchor run (safe ASCII, caseless Unicode, and masked 2-byte
/// cased UTF-8 letters) from a context-free Unicode-lowercased `ILIKE` needle.
fn extract_unicode_ilike_masked_anchor(
    uni_lower: &[u8],
    needle_raw_lower: &[u8],
) -> Option<UnicodeMaskedAnchor> {
    let s = std::str::from_utf8(uni_lower).ok()?;
    let mut best: Option<(usize, usize, Vec<u8>, Vec<u8>)> = None;

    let mut run_start = 0usize;
    let mut targets = Vec::new();
    let mut masks = Vec::new();

    let flush_run = |run_start: usize,
                     run_end: usize,
                     targets: &mut Vec<u8>,
                     masks: &mut Vec<u8>,
                     best: &mut Option<(usize, usize, Vec<u8>, Vec<u8>)>| {
        if targets.len() >= 2
            && best
                .as_ref()
                .is_none_or(|(_, _, bt, _)| targets.len() > bt.len())
            && raw_matches_masked_anchor(needle_raw_lower, targets, masks)
        {
            *best = Some((
                run_start,
                run_end,
                std::mem::take(targets),
                std::mem::take(masks),
            ));
        } else {
            targets.clear();
            masks.clear();
        }
    };

    for (byte_idx, c) in s.char_indices() {
        let char_end = byte_idx + c.len_utf8();
        if c.is_ascii() {
            let b = uni_lower[byte_idx];
            let trailing_i = matches!(b, b'i' | b'I')
                && (byte_idx + 1 == uni_lower.len()
                    || uni_lower[byte_idx + 1..].starts_with(&[0xCC, 0x87]));
            if !matches!(b, b'k' | b'K') && !trailing_i {
                if targets.is_empty() {
                    run_start = byte_idx;
                }
                targets.push(b.to_ascii_lowercase());
                masks.push(if b.is_ascii_alphabetic() { 0x20 } else { 0x00 });
                continue;
            }
        } else if is_caseless_unicode_scalar(c) {
            if targets.is_empty() {
                run_start = byte_idx;
            }
            targets.extend_from_slice(&uni_lower[byte_idx..char_end]);
            masks.extend(std::iter::repeat_n(0x00, c.len_utf8()));
            continue;
        } else if let Some((t, m)) = two_byte_case_simd_mask(c) {
            if targets.is_empty() {
                run_start = byte_idx;
            }
            targets.extend_from_slice(&t);
            masks.extend_from_slice(&m);
            continue;
        }
        flush_run(run_start, byte_idx, &mut targets, &mut masks, &mut best);
    }
    flush_run(
        run_start,
        uni_lower.len(),
        &mut targets,
        &mut masks,
        &mut best,
    );

    let (uni_start, uni_end, targets, masks) = best?;
    let pair = select_masked_pair(&targets, &masks);
    let max_prefix_bytes = max_unicode_haystack_match_bytes(&uni_lower[..uni_start]).max(uni_start);
    let max_suffix_bytes =
        max_unicode_haystack_match_bytes(&uni_lower[uni_end..]).max(uni_lower.len() - uni_end);
    Some(UnicodeMaskedAnchor {
        targets,
        masks,
        pair,
        max_prefix_bytes,
        max_suffix_bytes,
    })
}

/// Expands `[raw_start..raw_end]` inside `buf[c_start..c_end]` by at most 3 bytes on each side
/// across UTF-8 continuation bytes (`0x80..=0xBF`) so valid multi-byte codepoints are never sliced.
#[inline]
fn align_utf8_window(
    buf: &[u8],
    c_start: usize,
    c_end: usize,
    raw_start: usize,
    raw_end: usize,
) -> (usize, usize) {
    let mut w_start = raw_start.clamp(c_start, c_end);
    if w_start < c_end {
        let mut back = 0usize;
        while w_start > c_start && back < 3 && (buf[w_start] & 0xC0) == 0x80 {
            w_start -= 1;
            back += 1;
        }
    }
    let mut w_end = raw_end.clamp(w_start, c_end);
    let mut fwd = 0usize;
    while w_end < c_end && fwd < 3 && (buf[w_end] & 0xC0) == 0x80 {
        w_end += 1;
        fwd += 1;
    }
    (w_start, w_end)
}

/// Fast SIMD-accelerated context-free Unicode lowercasing into a UTF-8 byte buffer.
///
/// Scans contiguous ASCII runs and lowers them directly via SIMD `ascii_lowercase_append`
/// without invoking `char::to_lowercase`, copies caseless 3-byte CJK/Hangul runs directly,
/// and falls back to scalar `char::to_lowercase` (with Greek Final Sigma `'ς'` -> `'σ'` and Church
/// Slavonic `U+1C80..=U+1C88` folding) only on other non-ASCII codepoints.
///
/// Output is bit-exact with [`unicode_lowercase_context_free_into`] for every UTF-8 input.
fn unicode_lowercase_context_free_into_bytes(s: &str, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut enc = [0u8; 4];
    while i < bytes.len() {
        if bytes[i] < 0x80 {
            let ascii_len = ascii_prefix_len(&bytes[i..]);
            ascii_lowercase_append(&bytes[i..i + ascii_len], out);
            i += ascii_len;
            continue;
        }
        let Some(c) = s[i..].chars().next() else {
            break;
        };
        // CJK punctuation/Kana/CJK Unified Ideographs (`U+3000..=U+9FFF`) and Hangul Syllables
        // (`U+AC00..=U+D7AF`) are 100% caseless and 3-byte UTF-8; copy contiguous runs directly.
        if matches!(c, '\u{3000}'..='\u{9FFF}' | '\u{AC00}'..='\u{D7AF}') {
            let run_start = i;
            i += 3;
            while i < bytes.len() {
                let b = bytes[i];
                if (0xE3..=0xE9).contains(&b) || b == 0xEB || b == 0xEC {
                    i += 3;
                } else if b == 0xEA || b == 0xED {
                    if let Some(nc) = s[i..].chars().next()
                        && matches!(nc, '\u{AC00}'..='\u{D7AF}')
                    {
                        i += 3;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
            out.extend_from_slice(&bytes[run_start..i]);
            continue;
        }
        let fc = fold_ilike_char(c);
        if fc != c {
            out.extend_from_slice(fc.encode_utf8(&mut enc).as_bytes());
        } else {
            for lc in c.to_lowercase() {
                let mapped = fold_ilike_char(lc);
                out.extend_from_slice(mapped.encode_utf8(&mut enc).as_bytes());
            }
        }
        i += c.len_utf8();
    }
}

/// Approximate frequency rank for ASCII bytes in English/JSON LLM payloads (lower = rarer).
/// Used only to choose the anchor and secondary check byte for `AsciiIlikeFinder`;
/// never affects match semantics.
const ASCII_BYTE_FREQ_RANK: [u8; 256] = {
    let mut t = [10u8; 256];
    // High-frequency JSON / whitespace / punctuation
    t[b' ' as usize] = 250;
    t[b'"' as usize] = 245;
    t[b',' as usize] = 240;
    t[b':' as usize] = 235;
    t[b'\n' as usize] = 230;
    t[b'{' as usize] = 225;
    t[b'}' as usize] = 224;
    t[b'[' as usize] = 220;
    t[b']' as usize] = 219;
    t[b'.' as usize] = 215;
    t[b'-' as usize] = 210;
    t[b'_' as usize] = 205;
    t[b'/' as usize] = 200;
    t[b'\\' as usize] = 195;
    // English letter frequency order (higher = more common)
    t[b'e' as usize] = 190;
    t[b't' as usize] = 185;
    t[b'a' as usize] = 180;
    t[b'o' as usize] = 175;
    t[b'i' as usize] = 170;
    t[b'n' as usize] = 165;
    t[b's' as usize] = 160;
    t[b'r' as usize] = 155;
    t[b'h' as usize] = 150;
    t[b'l' as usize] = 145;
    t[b'd' as usize] = 140;
    t[b'c' as usize] = 135;
    t[b'u' as usize] = 130;
    t[b'm' as usize] = 125;
    t[b'p' as usize] = 120;
    t[b'f' as usize] = 115;
    t[b'g' as usize] = 110;
    t[b'w' as usize] = 105;
    t[b'y' as usize] = 100;
    t[b'b' as usize] = 95;
    t[b'v' as usize] = 90;
    t[b'k' as usize] = 85;
    t[b'j' as usize] = 75;
    t[b'x' as usize] = 70;
    t[b'q' as usize] = 65;
    t[b'z' as usize] = 60;
    // Digits
    t[b'0' as usize] = 132;
    t[b'1' as usize] = 128;
    t[b'2' as usize] = 122;
    t[b'3' as usize] = 118;
    t[b'4' as usize] = 114;
    t[b'5' as usize] = 112;
    t[b'6' as usize] = 108;
    t[b'7' as usize] = 106;
    t[b'8' as usize] = 104;
    t[b'9' as usize] = 102;
    t
};

#[inline]
fn matches_ascii_icase_byte(hay: u8, needle_lo: u8, is_alpha: bool) -> bool {
    if is_alpha {
        (hay | 0x20) == needle_lo
    } else {
        hay == needle_lo
    }
}

#[derive(Clone, Copy)]
struct PackedPairSpec {
    idx0: usize,
    dist: usize,
    b0: u8,
    mask0: u8,
    b1: u8,
    mask1: u8,
    /// Upper bound on raw haystack bytes before `idx0` (including `K` +2 / `ſ` +1 expansion
    /// when `has_ks` is true; `0` otherwise). Because `lowered[idx0..=idx0 + dist]` contains
    /// no `'k'` or `'s'` under `has_ks`, the byte distance `dist` is strictly invariant.
    max_prefix_bytes: usize,
    /// Upper bound on raw haystack bytes after `idx0 + dist` (including `K` +2 / `ſ` +1
    /// expansion when `has_ks` is true; `0` otherwise).
    max_suffix_bytes: usize,
}

#[inline]
fn ks_extra(b: u8) -> usize {
    match b {
        b'k' => 2,
        b's' => 1,
        _ => 0,
    }
}

/// Selects the rarest two-byte pair `(idx0, idx1)` within a single contiguous run free of
/// `'k'`/`'s'` (when `has_ks`) in strict `O(L)` time, preferring distinct-byte pairs over
/// identical-byte pairs.
fn select_packed_pair(lowered: &[u8], has_ks: bool) -> Option<PackedPairSpec> {
    if lowered.len() < 2 {
        return None;
    }
    let mut best_distinct: Option<(u16, usize, usize)> = None;
    let mut best_any: Option<(u16, usize, usize)> = None;

    let mut run_start = 0usize;
    while run_start < lowered.len() {
        if has_ks && (lowered[run_start] == b'k' || lowered[run_start] == b's') {
            run_start += 1;
            continue;
        }
        let mut run_end = run_start + 1;
        while run_end < lowered.len()
            && (!has_ks || (lowered[run_end] != b'k' && lowered[run_end] != b's'))
        {
            run_end += 1;
        }
        if run_end - run_start >= 2 {
            // Pass 1: find `i1` minimizing `ASCII_BYTE_FREQ_RANK[lowered[i] as usize]`.
            let mut i1 = run_start;
            let mut rank1 = u16::from(ASCII_BYTE_FREQ_RANK[lowered[i1] as usize]);
            for (off, &b) in lowered[run_start + 1..run_end].iter().enumerate() {
                let idx = run_start + 1 + off;
                let r = u16::from(ASCII_BYTE_FREQ_RANK[b as usize]);
                if r < rank1 {
                    rank1 = r;
                    i1 = idx;
                }
            }
            // Pass 2: find `i2_diff` (byte != lowered[i1]) and `i2_any` (any `i != i1`).
            let b_i1 = lowered[i1];
            let mut i2_diff: Option<(u16, usize)> = None;
            let mut i2_any: Option<(u16, usize)> = None;
            for (off, &b) in lowered[run_start..run_end].iter().enumerate() {
                let idx = run_start + off;
                if idx == i1 {
                    continue;
                }
                let r = u16::from(ASCII_BYTE_FREQ_RANK[b as usize]);
                if b != b_i1 && i2_diff.is_none_or(|(best_r, _)| r < best_r) {
                    i2_diff = Some((r, idx));
                }
                if i2_any.is_none_or(|(best_r, _)| r < best_r) {
                    i2_any = Some((r, idx));
                }
            }
            if let Some((r2, j)) = i2_diff {
                let cand = (rank1 + r2, i1.min(j), i1.max(j));
                if best_distinct.is_none_or(|(best_r, _, _)| cand.0 < best_r) {
                    best_distinct = Some(cand);
                }
            }
            if let Some((r2, j)) = i2_any {
                let cand = (rank1 + r2, i1.min(j), i1.max(j));
                if best_any.is_none_or(|(best_r, _, _)| cand.0 < best_r) {
                    best_any = Some(cand);
                }
            }
        }
        run_start = run_end;
    }

    let (_, idx0, idx1) = best_distinct.or(best_any)?;
    let dist = idx1 - idx0;
    let (max_prefix_bytes, max_suffix_bytes) = if has_ks {
        let max_prefix_bytes = lowered[..idx0]
            .iter()
            .fold(idx0, |acc, &b| acc.saturating_add(ks_extra(b)));
        let suffix_len = lowered.len() - 1 - idx1;
        let max_suffix_bytes = lowered[idx1 + 1..]
            .iter()
            .fold(suffix_len, |acc, &b| acc.saturating_add(ks_extra(b)));
        (max_prefix_bytes, max_suffix_bytes)
    } else {
        (0, 0)
    };
    let b0 = lowered[idx0];
    let b1 = lowered[idx1];
    Some(PackedPairSpec {
        idx0,
        dist,
        b0,
        mask0: if b0.is_ascii_lowercase() { 0x20 } else { 0x00 },
        b1,
        mask1: if b1.is_ascii_lowercase() { 0x20 } else { 0x00 },
        max_prefix_bytes,
        max_suffix_bytes,
    })
}

pub(crate) struct AsciiIlikeFinder {
    lowered: Vec<u8>,
    pair: Option<PackedPairSpec>,
    anchor_idx: usize,
    anchor_lo: u8,
    anchor_hi: Option<u8>,
    check_idx: Option<usize>,
    check_lo: u8,
    check_is_alpha: bool,
    has_ks: bool,
    anchor_guards_ks: bool,
    max_prefix_bytes: usize,
    max_suffix_bytes: usize,
}

impl AsciiIlikeFinder {
    fn new(lowered: Vec<u8>, check_ks: bool) -> Self {
        let has_ks = check_ks && lowered.iter().any(|&b| b == b'k' || b == b's');
        if lowered.is_empty() {
            return Self {
                lowered,
                pair: None,
                anchor_idx: 0,
                anchor_lo: 0,
                anchor_hi: None,
                check_idx: None,
                check_lo: 0,
                check_is_alpha: false,
                has_ks: false,
                anchor_guards_ks: false,
                max_prefix_bytes: 0,
                max_suffix_bytes: 0,
            };
        }

        let pair = select_packed_pair(&lowered, has_ks);

        let mut best_non_ks: Option<(usize, u8)> = None;
        if has_ks {
            for (i, &b) in lowered.iter().enumerate() {
                if b != b'k' && b != b's' {
                    let rank = ASCII_BYTE_FREQ_RANK[b as usize];
                    if best_non_ks.is_none_or(|(_, r)| rank < r) {
                        best_non_ks = Some((i, rank));
                    }
                }
            }
        }
        let (anchor_idx, anchor_guards_ks) = if let Some((idx, _)) = best_non_ks {
            (idx, true)
        } else {
            let mut best_idx = 0usize;
            let mut best_rank = ASCII_BYTE_FREQ_RANK[lowered[0] as usize];
            for (i, &b) in lowered.iter().enumerate().skip(1) {
                let rank = ASCII_BYTE_FREQ_RANK[b as usize];
                if rank < best_rank {
                    best_rank = rank;
                    best_idx = i;
                }
            }
            (best_idx, false)
        };

        let anchor_lo = lowered[anchor_idx];
        let anchor_hi = anchor_lo
            .is_ascii_lowercase()
            .then_some(anchor_lo.to_ascii_uppercase());

        let (check_idx, check_lo, check_is_alpha) = if lowered.len() >= 2 {
            let mut best_diff: Option<(usize, u8)> = None;
            let mut best_any: Option<(usize, u8)> = None;
            for (j, &b) in lowered.iter().enumerate() {
                if j == anchor_idx {
                    continue;
                }
                let rank = ASCII_BYTE_FREQ_RANK[b as usize];
                if b != anchor_lo && best_diff.is_none_or(|(_, r)| rank < r) {
                    best_diff = Some((j, rank));
                }
                if best_any.is_none_or(|(_, r)| rank < r) {
                    best_any = Some((j, rank));
                }
            }
            if let Some((j, _)) = best_diff.or(best_any) {
                let lo = lowered[j];
                (Some(j), lo, lo.is_ascii_lowercase())
            } else {
                (None, 0, false)
            }
        } else {
            (None, 0, false)
        };

        let (max_prefix_bytes, max_suffix_bytes) = if anchor_guards_ks {
            let max_prefix_bytes = lowered[..anchor_idx]
                .iter()
                .fold(anchor_idx, |acc, &b| acc.saturating_add(ks_extra(b)));
            let suffix_len = lowered.len() - 1 - anchor_idx;
            let max_suffix_bytes = lowered[anchor_idx + 1..]
                .iter()
                .fold(suffix_len, |acc, &b| acc.saturating_add(ks_extra(b)));
            (max_prefix_bytes, max_suffix_bytes)
        } else {
            (0, 0)
        };

        Self {
            lowered,
            pair,
            anchor_idx,
            anchor_lo,
            anchor_hi,
            check_idx,
            check_lo,
            check_is_alpha,
            has_ks,
            anchor_guards_ks,
            max_prefix_bytes,
            max_suffix_bytes,
        }
    }

    #[inline]
    fn find_anchor(&self, slice: &[u8]) -> Option<usize> {
        match self.anchor_hi {
            Some(hi) => memchr::memchr2(self.anchor_lo, hi, slice),
            None => memchr::memchr(self.anchor_lo, slice),
        }
    }

    /// Finds the next candidate `(p0, p1, idx0)` in `frame[pos..frame_end]`.
    /// - When `self.pair` is `Some(p)`: searches `frame[pos..frame_end]` with `find_masked_pair`,
    ///   returning `(p0, p0 + p.dist, p.idx0)`.
    /// - When `self.pair` is `None`: searches `frame[pos..frame_end]` with `self.find_anchor`,
    ///   returning `(anchor_pos, anchor_pos, self.anchor_idx)`.
    #[inline]
    fn find_next_candidate(
        &self,
        frame: &[u8],
        pos: usize,
        frame_end: usize,
    ) -> Option<(usize, usize, usize)> {
        if pos >= frame_end {
            return None;
        }
        if let Some(p) = self.pair {
            let rel =
                find_masked_pair(&frame[pos..frame_end], p.b0, p.mask0, p.dist, p.b1, p.mask1)?;
            let p0 = pos + rel;
            Some((p0, p0 + p.dist, p.idx0))
        } else {
            let rel = self.find_anchor(&frame[pos..frame_end])?;
            let p0 = pos + rel;
            Some((p0, p0, self.anchor_idx))
        }
    }

    #[inline]
    fn ks_window_bounds(&self) -> (usize, usize) {
        match self.pair {
            Some(p) => (p.max_prefix_bytes, p.max_suffix_bytes),
            None => (self.max_prefix_bytes, self.max_suffix_bytes),
        }
    }

    #[inline]
    fn min_suffix_after_p1(&self) -> usize {
        let n = self.lowered.len();
        match self.pair {
            Some(p) => n - 1 - (p.idx0 + p.dist),
            None => n - 1 - self.anchor_idx,
        }
    }

    #[inline]
    fn check_secondary_at(&self, frame: &[u8], start: usize) -> bool {
        if self.pair.is_some() {
            return true;
        }
        self.check_idx.is_none_or(|cj| {
            matches_ascii_icase_byte(frame[start + cj], self.check_lo, self.check_is_alpha)
        })
    }

    fn matches_ascii_only(&self, haystack: &[u8]) -> bool {
        if self.lowered.is_empty() {
            return true;
        }
        let n = self.lowered.len();
        if haystack.len() < n {
            return false;
        }
        if let Some(p) = self.pair {
            let idx1 = p.idx0 + p.dist;
            let suffix_len = n - 1 - idx1;
            let slice_end = haystack.len() - suffix_len;
            let mut pos = p.idx0;
            while pos + p.dist < slice_end {
                let Some(rel) = find_masked_pair(
                    &haystack[pos..slice_end],
                    p.b0,
                    p.mask0,
                    p.dist,
                    p.b1,
                    p.mask1,
                ) else {
                    break;
                };
                let p0 = pos + rel;
                let start = p0 - p.idx0;
                if haystack[start..start + n].eq_ignore_ascii_case(&self.lowered) {
                    return true;
                }
                pos = p0 + 1;
            }
            return false;
        }
        let suffix_len = n - 1 - self.anchor_idx;
        let search_end = haystack.len() - suffix_len;
        let mut pos = self.anchor_idx;
        while pos < search_end {
            let Some(rel) = self.find_anchor(&haystack[pos..search_end]) else {
                break;
            };
            let anchor_pos = pos + rel;
            let start = anchor_pos - self.anchor_idx;
            if let Some(ci) = self.check_idx
                && !matches_ascii_icase_byte(
                    haystack[start + ci],
                    self.check_lo,
                    self.check_is_alpha,
                )
            {
                pos = anchor_pos + 1;
                continue;
            }
            if haystack[start..start + n].eq_ignore_ascii_case(&self.lowered) {
                return true;
            }
            pos = anchor_pos + 1;
        }
        false
    }

    fn matches(&self, haystack: &[u8], scratch: &mut Vec<u8>) -> bool {
        if !self.has_ks {
            return self.matches_ascii_only(haystack);
        }
        if self.lowered.is_empty() {
            return true;
        }
        let n = self.lowered.len();
        if haystack.len() < n {
            return false;
        }
        if let Some(p) = self.pair {
            let idx1 = p.idx0 + p.dist;
            let suffix_len = n - 1 - idx1;
            let slice_end = haystack.len() - suffix_len;
            let mut pos = p.idx0;
            while pos + p.dist < slice_end {
                let Some(rel) = find_masked_pair(
                    &haystack[pos..slice_end],
                    p.b0,
                    p.mask0,
                    p.dist,
                    p.b1,
                    p.mask1,
                ) else {
                    break;
                };
                let p0 = pos + rel;
                let p1 = p0 + p.dist;
                let start = p0 - p.idx0;
                if haystack[start..start + n].eq_ignore_ascii_case(&self.lowered) {
                    return true;
                }
                let win_start = p0.saturating_sub(p.max_prefix_bytes);
                let win_end = p1
                    .saturating_add(1)
                    .saturating_add(p.max_suffix_bytes)
                    .min(haystack.len());
                let win = &haystack[win_start..win_end];
                if contains_kelvin_or_long_s(win) {
                    ascii_lowercase_fold_ks_into(win, scratch);
                    if memmem::find(scratch, &self.lowered).is_some() {
                        return true;
                    }
                }
                pos = p0 + 1;
            }
            return false;
        }
        if !self.anchor_guards_ks {
            if contains_kelvin_or_long_s(haystack) {
                ascii_lowercase_fold_ks_into(haystack, scratch);
                return memmem::find(scratch, &self.lowered).is_some();
            }
            return self.matches_ascii_only(haystack);
        }
        let suffix_len = n - 1 - self.anchor_idx;
        let search_end = haystack.len() - suffix_len;
        let mut pos = self.anchor_idx;
        while pos < search_end {
            let Some(rel) = self.find_anchor(&haystack[pos..search_end]) else {
                break;
            };
            let anchor_pos = pos + rel;
            let start = anchor_pos - self.anchor_idx;
            let check_ok = self.check_idx.is_none_or(|ci| {
                matches_ascii_icase_byte(haystack[start + ci], self.check_lo, self.check_is_alpha)
            });
            if check_ok && haystack[start..start + n].eq_ignore_ascii_case(&self.lowered) {
                return true;
            }
            let win_start = anchor_pos.saturating_sub(self.max_prefix_bytes);
            let win_end = anchor_pos
                .saturating_add(1)
                .saturating_add(self.max_suffix_bytes)
                .min(haystack.len());
            let win = &haystack[win_start..win_end];
            if contains_kelvin_or_long_s(win) {
                ascii_lowercase_fold_ks_into(win, scratch);
                if memmem::find(scratch, &self.lowered).is_some() {
                    return true;
                }
            }
            pos = anchor_pos + 1;
        }
        false
    }
}

fn matches_unicode_ilike_after_anchor(
    finder: &memmem::Finder<'static>,
    needle_has_non_ascii: bool,
    needle_raw_lower: &[u8],
    scratch: &mut Vec<u8>,
    uni_scratch: &mut Vec<u8>,
    haystack: &[u8],
) -> bool {
    if needle_has_non_ascii && haystack.is_ascii() {
        return false;
    }
    if let Ok(s) = std::str::from_utf8(haystack) {
        unicode_lowercase_context_free_into_bytes(s, uni_scratch);
        finder.find(uni_scratch).is_some()
    } else {
        // Fallback for invalid UTF-8 slices (e.g. clipped boundary edge):
        // try lossy UTF-8 Unicode lowercase AND raw ASCII lowercase.
        let lossy = String::from_utf8_lossy(haystack);
        unicode_lowercase_context_free_into_bytes(&lossy, uni_scratch);
        if finder.find(uni_scratch).is_some() {
            return true;
        }
        ascii_lowercase_into(haystack, scratch);
        memmem::find(scratch, needle_raw_lower).is_some()
    }
}

/// Minimum chunks in a single decompressed frame before using whole-frame contiguous SIMD
/// scanning instead of per-chunk `self.matches(slice)`.
const WHOLE_FRAME_SCAN_MIN_CHUNKS: usize = 4;

fn chunks_monotonic_non_overlapping(chunks: &[(u32, usize, usize)], frame_len: usize) -> bool {
    let mut prev_end = 0usize;
    for &(_, start, end) in chunks {
        if start > end || end > frame_len || start < prev_end {
            return false;
        }
        prev_end = end;
    }
    true
}

pub(crate) enum NeedleMatcher {
    Exact(memmem::Finder<'static>),
    AsciiIlike {
        finder: AsciiIlikeFinder,
        scratch: Vec<u8>,
    },
    UnicodeIlike {
        finder: memmem::Finder<'static>,
        anchor: Option<Box<UnicodeMaskedAnchor>>,
        needle_has_non_ascii: bool,
        needle_raw_lower: Vec<u8>,
        scratch: Vec<u8>,
        uni_scratch: Vec<u8>,
    },
}

impl NeedleMatcher {
    pub(crate) fn new(needle: &[u8], case_insensitive: bool) -> Self {
        if !case_insensitive {
            return Self::Exact(memmem::Finder::new(needle).into_owned());
        }
        if needle.is_ascii() {
            let mut lowered = Vec::new();
            ascii_lowercase_into(needle, &mut lowered);
            return Self::AsciiIlike {
                finder: AsciiIlikeFinder::new(lowered, true),
                scratch: Vec::new(),
            };
        }

        if let Ok(s) = std::str::from_utf8(needle) {
            let all_exact_bytes = s.chars().all(|c| {
                (c.is_ascii() && !c.is_ascii_alphabetic()) || is_caseless_unicode_scalar(c)
            });
            if all_exact_bytes {
                return Self::Exact(memmem::Finder::new(needle).into_owned());
            }
            let mut ascii_lowered = Vec::new();
            ascii_lowercase_into(needle, &mut ascii_lowered);
            let mut uni_lower = Vec::new();
            unicode_lowercase_context_free_into_bytes(s, &mut uni_lower);
            let needle_has_non_ascii = !uni_lower.is_ascii();
            let anchor =
                extract_unicode_ilike_masked_anchor(&uni_lower, &ascii_lowered).map(Box::new);
            Self::UnicodeIlike {
                finder: memmem::Finder::new(&uni_lower).into_owned(),
                anchor,
                needle_has_non_ascii,
                needle_raw_lower: ascii_lowered,
                scratch: Vec::new(),
                uni_scratch: Vec::new(),
            }
        } else {
            let mut ascii_lowered = Vec::new();
            ascii_lowercase_into(needle, &mut ascii_lowered);
            Self::AsciiIlike {
                finder: AsciiIlikeFinder::new(ascii_lowered, false),
                scratch: Vec::new(),
            }
        }
    }

    pub(crate) fn matches(&mut self, haystack: &[u8]) -> bool {
        match self {
            Self::Exact(finder) => finder.find(haystack).is_some(),
            Self::AsciiIlike { finder, scratch } => finder.matches(haystack, scratch),
            Self::UnicodeIlike {
                finder,
                anchor,
                needle_has_non_ascii,
                needle_raw_lower,
                scratch,
                uni_scratch,
            } => {
                if *needle_has_non_ascii && haystack.is_ascii() {
                    return false;
                }
                let Some(anchor) = anchor.as_deref() else {
                    return matches_unicode_ilike_after_anchor(
                        finder,
                        *needle_has_non_ascii,
                        needle_raw_lower,
                        scratch,
                        uni_scratch,
                        haystack,
                    );
                };
                let an = anchor.targets.len();
                if haystack.len() < an {
                    return false;
                }
                let pair = anchor.pair;
                let slice_end = haystack.len() - (an - 1 - (pair.idx0 + pair.dist));
                let mut pos = pair.idx0;
                let mut false_hits: u8 = 0;
                while pos + pair.dist < slice_end {
                    let Some(rel) = find_masked_pair(
                        &haystack[pos..slice_end],
                        pair.b0,
                        pair.mask0,
                        pair.dist,
                        pair.b1,
                        pair.mask1,
                    ) else {
                        break;
                    };
                    let p0 = pos + rel;
                    let start = p0 - pair.idx0;
                    let full_anchor_ok = haystack[start..start + an]
                        .iter()
                        .zip(anchor.targets.iter().zip(anchor.masks.iter()))
                        .all(|(&h, (&t, &m))| (h | m) == t);
                    if !full_anchor_ok {
                        pos = p0 + 1;
                        continue;
                    }
                    let raw_start = start.saturating_sub(anchor.max_prefix_bytes);
                    let raw_end = start
                        .saturating_add(an)
                        .saturating_add(anchor.max_suffix_bytes)
                        .min(haystack.len());
                    let (w_start, w_end) =
                        align_utf8_window(haystack, 0, haystack.len(), raw_start, raw_end);
                    if false_hits >= 4 || (w_end - w_start).saturating_mul(2) >= haystack.len() {
                        return matches_unicode_ilike_after_anchor(
                            finder,
                            *needle_has_non_ascii,
                            needle_raw_lower,
                            scratch,
                            uni_scratch,
                            &haystack[w_start..],
                        );
                    }
                    if matches_unicode_ilike_after_anchor(
                        finder,
                        *needle_has_non_ascii,
                        needle_raw_lower,
                        scratch,
                        uni_scratch,
                        &haystack[w_start..w_end],
                    ) {
                        return true;
                    }
                    false_hits += 1;
                    pos = p0 + 1;
                }
                false
            }
        }
    }

    /// Scans all `(cid, start, end)` chunk spans inside a single decompressed `frame` buffer,
    /// appending every matching `cid` (in input order) to `out_matched_cids`.
    ///
    /// Uses a single uninterrupted SIMD scan across the contiguous frame buffer when
    /// `chunks.len() >= WHOLE_FRAME_SCAN_MIN_CHUNKS` and the chunk spans are strictly
    /// non-overlapping and ascending (`chunks[i].1 >= chunks[i - 1].2`), falling back to
    /// panic-free per-chunk `frame.get(start..end)` + `self.matches` otherwise.
    pub(crate) fn scan_frame_chunks(
        &mut self,
        frame: &[u8],
        chunks: &[(u32, usize, usize)],
        out_matched_cids: &mut Vec<u32>,
    ) {
        if chunks.len() < WHOLE_FRAME_SCAN_MIN_CHUNKS
            || !chunks_monotonic_non_overlapping(chunks, frame.len())
        {
            for &(cid, start, end) in chunks {
                if let Some(slice) = frame.get(start..end)
                    && self.matches(slice)
                {
                    out_matched_cids.push(cid);
                }
            }
            return;
        }

        let frame_start = chunks[0].1;
        let frame_end = chunks[chunks.len() - 1].2;

        match self {
            Self::Exact(finder) => {
                if finder.needle().is_empty() {
                    for &(cid, _, _) in chunks {
                        out_matched_cids.push(cid);
                    }
                    return;
                }
                let n = finder.needle().len();
                let mut ci = 0usize;
                let mut pos = frame_start;
                while ci < chunks.len() && pos <= frame_end && frame_end - pos >= n {
                    let Some(rel) = finder.find(&frame[pos..frame_end]) else {
                        break;
                    };
                    let hit_start = pos + rel;
                    while ci < chunks.len() && chunks[ci].2 <= hit_start {
                        ci += 1;
                    }
                    if ci >= chunks.len() {
                        break;
                    }
                    let (cid, c_start, c_end) = chunks[ci];
                    if hit_start < c_start {
                        pos = c_start;
                        continue;
                    }
                    if hit_start + n <= c_end {
                        out_matched_cids.push(cid);
                    }
                    ci += 1;
                    if ci >= chunks.len() {
                        break;
                    }
                    pos = chunks[ci].1;
                }
            }
            Self::AsciiIlike { finder, scratch } => {
                if finder.lowered.is_empty() {
                    for &(cid, _, _) in chunks {
                        out_matched_cids.push(cid);
                    }
                    return;
                }
                if finder.has_ks && !finder.anchor_guards_ks && finder.pair.is_none() {
                    for &(cid, start, end) in chunks {
                        if let Some(slice) = frame.get(start..end)
                            && finder.matches(slice, scratch)
                        {
                            out_matched_cids.push(cid);
                        }
                    }
                    return;
                }
                let n = finder.lowered.len();
                let (max_prefix, max_suffix) = finder.ks_window_bounds();
                let min_suffix = finder.min_suffix_after_p1();
                let mut ci = 0usize;
                let mut pos = frame_start;
                while ci < chunks.len() && pos < frame_end {
                    let Some((p0, p1, idx0)) = finder.find_next_candidate(frame, pos, frame_end)
                    else {
                        break;
                    };
                    while ci < chunks.len() && chunks[ci].2 <= p0 {
                        ci += 1;
                    }
                    if ci >= chunks.len() {
                        break;
                    }
                    let (cid, c_start, c_end) = chunks[ci];
                    if p0 < c_start {
                        pos = c_start;
                        continue;
                    }
                    if p0 - c_start >= idx0 {
                        let start = p0 - idx0;
                        if c_end - start >= n
                            && finder.check_secondary_at(frame, start)
                            && frame[start..start + n].eq_ignore_ascii_case(&finder.lowered)
                        {
                            out_matched_cids.push(cid);
                            ci += 1;
                            if ci >= chunks.len() {
                                break;
                            }
                            pos = chunks[ci].1;
                            continue;
                        }
                    }
                    if finder.has_ks
                        && p0 - c_start >= idx0
                        && p1 < c_end
                        && c_end - 1 - p1 >= min_suffix
                    {
                        let win_start = p0.saturating_sub(max_prefix).max(c_start);
                        let win_end = p1.saturating_add(1).saturating_add(max_suffix).min(c_end);
                        let win = &frame[win_start..win_end];
                        if contains_kelvin_or_long_s(win) {
                            ascii_lowercase_fold_ks_into(win, scratch);
                            if memmem::find(scratch, &finder.lowered).is_some() {
                                out_matched_cids.push(cid);
                                ci += 1;
                                if ci >= chunks.len() {
                                    break;
                                }
                                pos = chunks[ci].1;
                                continue;
                            }
                        }
                    }
                    pos = p0 + 1;
                }
            }
            Self::UnicodeIlike {
                finder,
                anchor,
                needle_has_non_ascii,
                needle_raw_lower,
                scratch,
                uni_scratch,
            } => {
                if let Some(anchor) = anchor.as_deref() {
                    let an = anchor.targets.len();
                    let pair = anchor.pair;
                    let mut ci = 0usize;
                    let mut pos = frame_start;
                    let mut false_hits_in_chunk: u8 = 0;
                    while ci < chunks.len() && pos < frame_end {
                        let Some(rel) = find_masked_pair(
                            &frame[pos..frame_end],
                            pair.b0,
                            pair.mask0,
                            pair.dist,
                            pair.b1,
                            pair.mask1,
                        ) else {
                            break;
                        };
                        let p0 = pos + rel;
                        while ci < chunks.len() && chunks[ci].2 <= p0 {
                            ci += 1;
                            false_hits_in_chunk = 0;
                        }
                        if ci >= chunks.len() {
                            break;
                        }
                        let (cid, c_start, c_end) = chunks[ci];
                        if p0 < c_start {
                            pos = c_start;
                            continue;
                        }
                        if p0 - c_start >= pair.idx0 {
                            let start = p0 - pair.idx0;
                            if c_end - start >= an {
                                let full_anchor_ok = frame[start..start + an]
                                    .iter()
                                    .zip(anchor.targets.iter().zip(anchor.masks.iter()))
                                    .all(|(&h, (&t, &m))| (h | m) == t);
                                if full_anchor_ok {
                                    let raw_start =
                                        start.saturating_sub(anchor.max_prefix_bytes).max(c_start);
                                    let raw_end = start
                                        .saturating_add(an)
                                        .saturating_add(anchor.max_suffix_bytes)
                                        .min(c_end);
                                    let (w_start, w_end) = align_utf8_window(
                                        frame, c_start, c_end, raw_start, raw_end,
                                    );
                                    if false_hits_in_chunk >= 4
                                        || (w_end - w_start).saturating_mul(2) >= (c_end - c_start)
                                    {
                                        if matches_unicode_ilike_after_anchor(
                                            finder,
                                            *needle_has_non_ascii,
                                            needle_raw_lower,
                                            scratch,
                                            uni_scratch,
                                            &frame[w_start..c_end],
                                        ) {
                                            out_matched_cids.push(cid);
                                        }
                                        ci += 1;
                                        false_hits_in_chunk = 0;
                                        if ci >= chunks.len() {
                                            break;
                                        }
                                        pos = chunks[ci].1;
                                        continue;
                                    }
                                    if matches_unicode_ilike_after_anchor(
                                        finder,
                                        *needle_has_non_ascii,
                                        needle_raw_lower,
                                        scratch,
                                        uni_scratch,
                                        &frame[w_start..w_end],
                                    ) {
                                        out_matched_cids.push(cid);
                                        ci += 1;
                                        false_hits_in_chunk = 0;
                                        if ci >= chunks.len() {
                                            break;
                                        }
                                        pos = chunks[ci].1;
                                        continue;
                                    }
                                    false_hits_in_chunk += 1;
                                }
                            }
                        }
                        pos = p0 + 1;
                    }
                } else {
                    for &(cid, start, end) in chunks {
                        if let Some(slice) = frame.get(start..end)
                            && matches_unicode_ilike_after_anchor(
                                finder,
                                *needle_has_non_ascii,
                                needle_raw_lower,
                                scratch,
                                uni_scratch,
                                slice,
                            )
                        {
                            out_matched_cids.push(cid);
                        }
                    }
                }
            }
        }
    }
}

/// Searches all unique chunks inside `pack` for `needle` (interior chunk matches only).
///
/// Uses the pack's `TrigramSkipSection` for `LIKE` and ASCII trigrams of `ILIKE`
/// whenever `needle` yields at least 1 trigram; otherwise scans all frames.
pub fn search_pack_chunks(
    pack: &ChunkPackReader,
    needle: &[u8],
    case_insensitive: bool,
) -> Result<Vec<u32>, FormatError> {
    let chunk_count = pack.toc().chunks.len();
    if chunk_count == 0 {
        return Ok(Vec::new());
    }
    if needle.is_empty() {
        return Ok((0..chunk_count as u32).collect());
    }

    let all_ids: Vec<u32> = (0..chunk_count as u32).collect();
    let candidate_ids = filter_candidates_by_trigram(pack, &all_ids, needle, case_insensitive)?;
    if candidate_ids.is_empty() {
        return Ok(Vec::new());
    }

    let chunk_map = pack.read_chunks_as_bytes_with_mode(&candidate_ids, PackCoalesceMode::Scan)?;
    let mut matcher = NeedleMatcher::new(needle, case_insensitive);
    let mut matched = Vec::new();
    for cid in candidate_ids {
        let bytes = chunk_map.get(&cid).ok_or(FormatError::Corrupt {
            reason: "missing fetched chunk during pack search",
        })?;
        if matcher.matches(bytes) {
            matched.push(cid);
        }
    }
    Ok(matched)
}

/// Exact row-level substring search (`LIKE` / `ILIKE`) across inline payloads and `.ctpk` chunks.
///
/// Guarantees **zero false negatives** and **zero false positives**:
/// - Empty `needle` matches all non-null rows.
/// - Inline payloads (`<= 256 B`) are scanned directly.
/// - `needle.len() <= 64`: Step A prunes frames via ASCII trigram blooms and scans each
///   surviving unique chunk once; Step B checks every distinct adjacent chunk pair
///   `(left, right)` in surviving rows using `EdgeTable`'s `tail_63(left) || head_63(right)`.
/// - `needle.len() > 64`: deduplicates unique chunk-ref sequences, fetches unique chunks
///   in one wave, reconstructs each unique sequence once, and runs exact search.
pub fn search_pack_rows(
    pack: &ChunkPackReader,
    row_refs: &[PayloadRefRow],
    pack_idx: u16,
    needle: &[u8],
    case_insensitive: bool,
) -> Result<Bitmap, FormatError> {
    search_pack_rows_impl(
        pack,
        row_refs,
        None,
        pack_idx,
        needle,
        case_insensitive,
        1,
        None,
        None,
    )
}

/// Exact row-level substring search restricted to rows active in `active_mask`,
/// using up to `read_threads` workers for `.ctpk` frame decompression and substring scanning.
#[cfg(test)]
pub(crate) fn search_pack_rows_masked_with_threads(
    pack: &ChunkPackReader,
    row_refs: &[PayloadRefRow],
    active_mask: &Bitmap,
    pack_idx: u16,
    needle: &[u8],
    case_insensitive: bool,
    read_threads: usize,
) -> Result<Bitmap, FormatError> {
    search_pack_rows_impl(
        pack,
        row_refs,
        Some(active_mask),
        pack_idx,
        needle,
        case_insensitive,
        read_threads,
        None,
        None,
    )
}

/// Minimum total active rows across slices before parallelizing Pass-1 / Step-0 / Post-Step-A
/// row loops across `read_threads`.
pub(crate) const MULTI_MB_PARALLEL_MIN_ROWS: usize = 16_384;

/// Minimum distinct adjacent chunk pairs before parallelizing Step B `FlatEdgeTable` matching.
const EDGE_PAIR_PARALLEL_MIN_PAIRS: usize = 4_096;

/// Maximum combined memory budget for per-worker `needed_bits` bitsets during parallel Step 0.
const STEP0_BITSET_PARALLEL_BUDGET_BYTES: usize = 4 * 1024 * 1024;

type ScatterResult = (
    Bitmap,
    Vec<usize>,
    HashSet<(u32, u32), BuildHasherDefault<FastPairHasher>>,
);

fn match_edge_pair(
    edges: &FlatEdgeTable,
    left_cid: u32,
    right_cid: u32,
    matcher: &mut NeedleMatcher,
    combined: &mut Vec<u8>,
) -> Result<bool, FormatError> {
    let edge_count = edges.len();
    if (left_cid as usize) >= edge_count {
        return Err(FormatError::Corrupt {
            reason: "left chunk_id missing from edge table",
        });
    }
    if (right_cid as usize) >= edge_count {
        return Err(FormatError::Corrupt {
            reason: "right chunk_id missing from edge table",
        });
    }
    let left_tail = edges.tail(left_cid);
    let right_head = edges.head(right_cid);
    combined.clear();
    if matches!(matcher, NeedleMatcher::UnicodeIlike { .. }) {
        combined.extend_from_slice(trim_leading_utf8_continuations(left_tail));
        combined.extend_from_slice(trim_trailing_incomplete_utf8(right_head));
    } else {
        combined.extend_from_slice(left_tail);
        combined.extend_from_slice(right_head);
    }
    Ok(matcher.matches(combined))
}

pub(crate) fn match_edge_pairs_for_window(
    pack: &ChunkPackReader,
    distinct_pairs: Vec<(u32, u32)>,
    window: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<HashSet<(u32, u32), BuildHasherDefault<FastPairHasher>>, FormatError> {
    if distinct_pairs.is_empty() {
        return Ok(HashSet::default());
    }
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FormatError::Cancelled);
    }

    let edges = pack.read_edge_table_flat()?;
    match_edge_pairs_with_table(
        edges,
        distinct_pairs,
        window,
        case_insensitive,
        read_threads,
        cancel,
    )
}

/// Matches `distinct_pairs` against an edge table that is already loaded. Performs no I/O.
pub(crate) fn match_edge_pairs_with_table(
    edges: Arc<FlatEdgeTable>,
    distinct_pairs: Vec<(u32, u32)>,
    window: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<HashSet<(u32, u32), BuildHasherDefault<FastPairHasher>>, FormatError> {
    if distinct_pairs.is_empty() {
        return Ok(HashSet::default());
    }
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FormatError::Cancelled);
    }

    let threads = read_threads.clamp(1, crate::parallel::MAX_PARALLEL_THREADS);
    let mut matched_pairs: HashSet<(u32, u32), BuildHasherDefault<FastPairHasher>> =
        HashSet::default();

    if threads > 1
        && !crate::parallel::in_parallel_scope()
        && distinct_pairs.len() >= EDGE_PAIR_PARALLEL_MIN_PAIRS
    {
        let chunk_size = distinct_pairs.len().div_ceil(threads * 4).max(256);
        let pair_chunks: Vec<Vec<(u32, u32)>> = distinct_pairs
            .chunks(chunk_size)
            .map(<[(u32, u32)]>::to_vec)
            .collect();
        let needle_arc: Arc<[u8]> = Arc::from(window);
        let cancel_opt = cancel.map(Arc::clone);
        let workers = threads.min(pair_chunks.len());
        let chunk_hits = crate::parallel::parallel_map_in_order_static_with_ctx(
            (edges, needle_arc, case_insensitive, cancel_opt),
            pair_chunks,
            workers,
            |(edges_ctx, needle_ctx, ci, cancel_ctx), worker| {
                worker.run_with_init(
                    || Ok((NeedleMatcher::new(needle_ctx, *ci), Vec::with_capacity(126))),
                    |(m_state, combined), pairs_chunk| {
                        let mut hits = Vec::new();
                        for (left_cid, right_cid) in pairs_chunk {
                            if cancel_ctx.as_ref().is_some_and(|c| c.is_cancelled()) {
                                return Err(FormatError::Cancelled);
                            }
                            if match_edge_pair(edges_ctx, left_cid, right_cid, m_state, combined)? {
                                hits.push((left_cid, right_cid));
                            }
                        }
                        Ok(hits)
                    },
                )
            },
        )?;
        for hits in chunk_hits {
            matched_pairs.extend(hits);
        }
    } else {
        let mut matcher = NeedleMatcher::new(window, case_insensitive);
        let mut combined = Vec::with_capacity(126);
        for (left_cid, right_cid) in distinct_pairs {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            if match_edge_pair(&edges, left_cid, right_cid, &mut matcher, &mut combined)? {
                matched_pairs.insert((left_cid, right_cid));
            }
        }
    }

    Ok(matched_pairs)
}

/// Retention context for a short-needle scan: the pack id, the retained-chunk budget and the
/// same-frame sibling index. `None` when nothing is retained (`retain` absent or exhausted).
fn short_needle_retain_ctx(
    toc_chunks: &[ChunkLoc],
    retain: Option<([u8; 16], &RetainedPackChunks)>,
    build_siblings: impl FnOnce(&[ChunkLoc]) -> SameFrameSiblings,
) -> Option<([u8; 16], RetainedPackChunks, Arc<SameFrameSiblings>)> {
    if let Some((pack_id, retained)) = retain
        && retained.remaining_bytes() > 0
    {
        let same_frame_siblings = Arc::new(build_siblings(toc_chunks));
        Some((pack_id, retained.clone(), same_frame_siblings))
    } else {
        None
    }
}

/// Folds the per-frame matched chunk ids into the chunk bitset and the any-match flag.
fn short_needle_bits(bitset_words: usize, frame_results: Vec<Vec<u32>>) -> (Vec<u64>, bool) {
    let mut matched_bits = vec![0u64; bitset_words];
    let mut any_matched = false;
    for matched_cids in frame_results {
        for cid in matched_cids {
            bitset_set(&mut matched_bits, cid as usize);
            any_matched = true;
        }
    }
    (matched_bits, any_matched)
}

/// Per-frame body of a short-needle scan: finds the matched chunks of one decoded frame and
/// retains their bytes while the retention budget lasts. Performs no I/O.
fn scan_short_needle_frame(
    toc_chunks: &[ChunkLoc],
    m: &mut NeedleMatcher,
    chunk_spans: &mut Vec<(u32, usize, usize)>,
    decoded: &[u8],
    cids: &[u32],
    retain_ctx: Option<&([u8; 16], RetainedPackChunks, Arc<SameFrameSiblings>)>,
) -> Result<Option<Vec<u32>>, FormatError> {
    chunk_spans.clear();
    chunk_spans.reserve(cids.len());
    for &cid in cids {
        let loc = toc_chunks.get(cid as usize).ok_or(FormatError::Corrupt {
            reason: "chunk slice out of decoded frame bounds",
        })?;
        let start = loc.offset_in_frame as usize;
        let end = start
            .checked_add(loc.raw_len as usize)
            .ok_or(FormatError::Corrupt {
                reason: "chunk slice out of decoded frame bounds",
            })?;
        if end > decoded.len() {
            return Err(FormatError::Corrupt {
                reason: "chunk slice out of decoded frame bounds",
            });
        }
        chunk_spans.push((cid, start, end));
    }
    let mut matched_cids = Vec::new();
    m.scan_frame_chunks(decoded, chunk_spans, &mut matched_cids);
    if matched_cids.is_empty() {
        return Ok(None);
    }
    if let Some((pack_id, retained_owned, same_frame_siblings)) = retain_ctx
        && retained_owned.remaining_bytes() > 0
    {
        let mut kept = ReservedFrameChunks::new(retained_owned);
        let mut seen_in_frame: HashSet<u32> = if same_frame_siblings.is_empty() {
            HashSet::new()
        } else {
            HashSet::with_capacity(matched_cids.len())
        };
        let mut visited_groups: HashSet<usize> = HashSet::new();
        'retain: for &cid in &matched_cids {
            if retained_owned.remaining_bytes() == 0 {
                break;
            }
            if same_frame_siblings.is_empty() || seen_in_frame.insert(cid) {
                let loc = &toc_chunks[cid as usize];
                let start = loc.offset_in_frame as usize;
                let end = start
                    .checked_add(loc.raw_len as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "chunk slice out of decoded frame bounds",
                    })?;
                let slice = decoded.get(start..end).ok_or(FormatError::Corrupt {
                    reason: "chunk slice out of decoded frame bounds",
                })?;
                let _ = kept.try_push(cid, slice);
            }
            if let Some(group_idxs) = same_frame_siblings.group_indices(cid) {
                for &gidx in group_idxs {
                    if visited_groups.insert(gidx) {
                        for &sib_cid in same_frame_siblings.group(gidx) {
                            if retained_owned.remaining_bytes() == 0 {
                                break 'retain;
                            }
                            if seen_in_frame.insert(sib_cid) {
                                let loc = &toc_chunks[sib_cid as usize];
                                let start = loc.offset_in_frame as usize;
                                let end = start.checked_add(loc.raw_len as usize).ok_or(
                                    FormatError::Corrupt {
                                        reason: "sibling chunk slice out of decoded frame bounds",
                                    },
                                )?;
                                let slice =
                                    decoded.get(start..end).ok_or(FormatError::Corrupt {
                                        reason: "sibling chunk slice out of decoded frame bounds",
                                    })?;
                                let _ = kept.try_push(sib_cid, slice);
                            }
                        }
                    }
                }
            }
        }
        kept.commit(*pack_id);
    }
    Ok(Some(matched_cids))
}

/// Post-fetch half of [`scan_short_needle_step_a`] over already-fetched frames: runs
/// [`scan_short_needle_frame`] over `frame_groups` and folds the matches into the bitset.
#[allow(clippy::too_many_arguments)]
fn scan_short_needle_fetched_frames(
    pack: &ChunkPackReader,
    frame_groups: Vec<(u32, Vec<u32>)>,
    fetched_frames: Vec<Bytes>,
    dict: Option<Arc<PackDecoderDict>>,
    bitset_words: usize,
    needle: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    retain: Option<([u8; 16], &RetainedPackChunks)>,
    cancel: Option<&Arc<dyn CancelFlag>>,
    build_siblings: impl FnOnce(&[ChunkLoc]) -> SameFrameSiblings,
) -> Result<(Vec<u64>, bool), FormatError> {
    let toc_arc = Arc::clone(pack.toc_arc());
    let retain_ctx = short_needle_retain_ctx(&toc_arc.chunks, retain, build_siblings);
    let needle_owned: Arc<[u8]> = Arc::from(needle);
    let frame_results = pack.scan_fetched_frames_parallel_static_cancellable(
        frame_groups,
        fetched_frames,
        dict,
        read_threads,
        cancel,
        move || {
            Ok((
                NeedleMatcher::new(&needle_owned, case_insensitive),
                Vec::<(u32, usize, usize)>::new(),
            ))
        },
        move |(m, chunk_spans), _fid, decoded, cids| {
            scan_short_needle_frame(
                &toc_arc.chunks,
                m,
                chunk_spans,
                decoded,
                cids,
                retain_ctx.as_ref(),
            )
        },
    )?;
    Ok(short_needle_bits(bitset_words, frame_results))
}

#[allow(clippy::too_many_arguments)]
fn scan_short_needle_step_a(
    pack: &ChunkPackReader,
    surviving_chunks: &[u32],
    bitset_words: usize,
    needle: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    retain: Option<([u8; 16], &RetainedPackChunks)>,
    cancel: Option<&Arc<dyn CancelFlag>>,
    build_siblings: impl FnOnce(&[ChunkLoc]) -> SameFrameSiblings,
) -> Result<(Vec<u64>, bool), FormatError> {
    if surviving_chunks.is_empty() {
        return Ok((vec![0u64; bitset_words], false));
    }

    if !pack.supports_parallel_local_reads() {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        let (frame_groups, fetched_frames, dict) =
            pack.prepare_and_fetch_frames(surviving_chunks)?;
        return scan_short_needle_fetched_frames(
            pack,
            frame_groups,
            fetched_frames,
            dict,
            bitset_words,
            needle,
            case_insensitive,
            read_threads,
            retain,
            cancel,
            build_siblings,
        );
    }

    let toc_arc = Arc::clone(pack.toc_arc());
    let retain_ctx = short_needle_retain_ctx(&toc_arc.chunks, retain, build_siblings);
    let needle_owned: Arc<[u8]> = Arc::from(needle);
    let frame_results = pack.scan_frames_parallel_static_cancellable(
        surviving_chunks,
        read_threads,
        cancel,
        move || {
            Ok((
                NeedleMatcher::new(&needle_owned, case_insensitive),
                Vec::<(u32, usize, usize)>::new(),
            ))
        },
        move |(m, chunk_spans), _fid, decoded, cids| {
            scan_short_needle_frame(
                &toc_arc.chunks,
                m,
                chunk_spans,
                decoded,
                cids,
                retain_ctx.as_ref(),
            )
        },
    )?;
    Ok(short_needle_bits(bitset_words, frame_results))
}

fn fetch_chunks_for_long_needle(
    pack: &ChunkPackReader,
    needed_bits: &[u64],
    read_threads: usize,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<HashMap<u32, Bytes>, FormatError> {
    let all_needed = collect_set_bits(needed_bits);
    let mut total_chunk_bytes = 0usize;
    let mut total_frame_bytes = 0usize;
    pack.check_chunks_budget(&all_needed, &mut total_chunk_bytes, &mut total_frame_bytes)?;
    if !pack.supports_parallel_local_reads() {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        if all_needed.is_empty() {
            return Ok(HashMap::new());
        }
        let (frame_groups, fetched_frames, dict) = pack.prepare_and_fetch_frames(&all_needed)?;
        return extract_fetched_chunks_for_long_needle(
            pack,
            frame_groups,
            fetched_frames,
            dict,
            all_needed.len(),
            read_threads,
            cancel,
        );
    }
    if read_threads.clamp(1, crate::parallel::MAX_PARALLEL_THREADS) > 1
        && !crate::parallel::in_parallel_scope()
    {
        Ok(pack
            .scan_chunks_in_frames_parallel_static_cancellable(
                &all_needed,
                read_threads,
                cancel,
                || Ok(()),
                |(), cid, bytes| Some((cid, Bytes::copy_from_slice(bytes))),
            )?
            .into_iter()
            .collect())
    } else {
        let mut map = HashMap::with_capacity(all_needed.len());
        pack.scan_chunks_in_frames_cancellable(&all_needed, cancel, |cid, bytes| {
            map.insert(cid, Bytes::copy_from_slice(bytes));
        })?;
        Ok(map)
    }
}

/// Post-fetch half of `fetch_chunks_for_long_needle` for readers without parallel local reads:
/// copies each needed chunk out of its fetched, decompressed frame. Performs no I/O.
fn extract_fetched_chunks_for_long_needle(
    pack: &ChunkPackReader,
    frame_groups: Vec<(u32, Vec<u32>)>,
    fetched_frames: Vec<Bytes>,
    dict: Option<Arc<PackDecoderDict>>,
    expected_chunks: usize,
    read_threads: usize,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<HashMap<u32, Bytes>, FormatError> {
    let toc_arc = Arc::clone(pack.toc_arc());
    let per_frame = pack.scan_fetched_frames_parallel_static_cancellable(
        frame_groups,
        fetched_frames,
        dict,
        read_threads,
        cancel,
        || Ok(()),
        move |_state, _fid, decoded, cids| {
            let mut chunks = Vec::with_capacity(cids.len());
            for &cid in cids {
                let loc = toc_arc
                    .chunks
                    .get(cid as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "chunk_id out of bounds during long-needle fetch",
                    })?;
                let start = loc.offset_in_frame as usize;
                let end = start
                    .checked_add(loc.raw_len as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "chunk slice out of decoded frame bounds",
                    })?;
                let slice = decoded.get(start..end).ok_or(FormatError::Corrupt {
                    reason: "chunk slice out of decoded frame bounds",
                })?;
                chunks.push((cid, Bytes::copy_from_slice(slice)));
            }
            Ok(Some(chunks))
        },
    )?;
    let mut map = HashMap::with_capacity(expected_chunks);
    for chunks in per_frame {
        for (cid, bytes) in chunks {
            map.insert(cid, bytes);
        }
    }
    Ok(map)
}

pub(crate) fn match_long_needle_chunk_iter(
    chunks: impl Iterator<Item = (u16, u32)>,
    pack_idx: u16,
    fetched: &HashMap<u32, Bytes>,
    matcher: &mut NeedleMatcher,
    scratch_buf: &mut Vec<u8>,
) -> Result<bool, FormatError> {
    let mut total_row_bytes: usize = 0;
    let mut hit = false;
    scratch_buf.clear();

    for (p, cid) in chunks {
        if hit {
            break;
        }
        if p == pack_idx {
            let chunk = fetched.get(&cid).ok_or(FormatError::Corrupt {
                reason: "missing fetched chunk during long-needle reconstruction",
            })?;
            total_row_bytes =
                total_row_bytes
                    .checked_add(chunk.len())
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "reconstructed row payload overflows usize",
                    })?;
            if total_row_bytes > MAX_ROW_PAYLOAD_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "reconstructed row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                });
            }
            scratch_buf.extend_from_slice(chunk);
        } else if !scratch_buf.is_empty() {
            if matcher.matches(scratch_buf) {
                hit = true;
            }
            scratch_buf.clear();
        }
    }
    if !hit && !scratch_buf.is_empty() {
        hit = matcher.matches(scratch_buf);
    }
    Ok(hit)
}

#[allow(clippy::too_many_arguments)]
fn collect_slice_step0(
    refs: &FlatPayloadRefs,
    chunk_rows: &[usize],
    pack_idx: u16,
    pack_chunk_count: usize,
    is_short_needle: bool,
    no_edges: bool,
    needed_bits: &mut [u64],
    any_pack_row: &mut bool,
) -> Result<bool, FormatError> {
    let mut has_multi = false;
    for &r in chunk_rows {
        if r >= refs.len() {
            continue;
        }
        let (ps, cs) = refs.chunk_refs(r);
        let mut pack_refs = 0usize;
        for (&p, &cid) in ps.iter().zip(cs.iter()) {
            if p == pack_idx {
                let cid_usize = cid as usize;
                if cid_usize >= pack_chunk_count {
                    return Err(FormatError::Corrupt {
                        reason: "payload ref chunk_id out of pack bounds",
                    });
                }
                bitset_set(needed_bits, cid_usize);
                *any_pack_row = true;
                pack_refs += 1;
            }
        }
        if pack_refs > 1 {
            if is_short_needle && no_edges {
                return Err(FormatError::Corrupt {
                    reason: "multi-chunk row references pack without edge table",
                });
            }
            has_multi = true;
        }
    }
    Ok(has_multi)
}

#[allow(clippy::too_many_arguments)]
fn scatter_slice_hits_and_pairs(
    refs: &FlatPayloadRefs,
    chunk_rows: &[usize],
    pack_idx: u16,
    any_matched: bool,
    matched_bits: &[u64],
    need_boundary: bool,
    has_multi: bool,
    boundary_filter: Option<&BoundaryPairFilter>,
    toc_chunks: &[ChunkLoc],
) -> ScatterResult {
    let mut out_bm = Bitmap::new_zeroed(refs.len());
    let mut slice_multi_rem = Vec::new();
    let mut slice_pairs: HashSet<(u32, u32), BuildHasherDefault<FastPairHasher>> =
        HashSet::default();
    if any_matched || (need_boundary && has_multi) {
        for &r in chunk_rows {
            if r >= refs.len() {
                continue;
            }
            let (ps, cs) = refs.chunk_refs(r);
            if any_matched
                && ps
                    .iter()
                    .zip(cs.iter())
                    .any(|(&p, &cid)| p == pack_idx && bitset_get(matched_bits, cid as usize))
            {
                let _ = out_bm.set(r, true);
            } else if need_boundary && has_multi && ps.len() > 1 {
                let mut had_adj_pair = false;
                for i in 0..ps.len() - 1 {
                    if ps[i] == pack_idx
                        && ps[i + 1] == pack_idx
                        && boundary_filter
                            .is_none_or(|bf| bf.pair_may_match(cs[i], cs[i + 1], toc_chunks))
                    {
                        slice_pairs.insert((cs[i], cs[i + 1]));
                        had_adj_pair = true;
                    }
                }
                if had_adj_pair {
                    slice_multi_rem.push(r);
                }
            }
        }
    }
    (out_bm, slice_multi_rem, slice_pairs)
}

/// Direct cross-mini-block exact row-level substring search over pre-filtered chunk rows
/// (`mb_chunk_rows[m]` contains only active `FLAT_REF_CHUNKS` row indices for `mb_refs[m]`)
/// in a single `.ctpk` pack read wave, with zero `locate()` binary searches and parallel
/// pre-scan / scatter / Step B edge matching.
#[allow(clippy::too_many_arguments)]
pub(crate) fn search_pack_rows_flat_multi_chunk_rows_with_threads(
    pack: &ChunkPackReader,
    mb_refs: &[Arc<FlatPayloadRefs>],
    mb_chunk_rows: &[Arc<Vec<usize>>],
    pack_idx: u16,
    needle: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    retain: Option<([u8; 16], &RetainedPackChunks)>,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<Vec<Bitmap>, FormatError> {
    if !pack.supports_parallel_local_reads() {
        return drive_pack_row_search(
            pack,
            mb_refs,
            mb_chunk_rows,
            pack_idx,
            needle,
            case_insensitive,
            read_threads,
            retain,
            cancel,
        );
    }
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FormatError::Cancelled);
    }
    if mb_refs.len() != mb_chunk_rows.len() {
        return Err(FormatError::Corrupt {
            reason: "multi-mb payload search refs/chunk_rows length mismatch",
        });
    }
    if mb_refs.is_empty() {
        return Ok(Vec::new());
    }
    if needle.is_empty() {
        let mut out: Vec<Bitmap> = mb_refs
            .iter()
            .map(|refs| Bitmap::new_zeroed(refs.len()))
            .collect();
        for (m, chunk_rows) in mb_chunk_rows.iter().enumerate() {
            for &r in chunk_rows.iter() {
                if r < mb_refs[m].len() {
                    let _ = out[m].set(r, true);
                }
            }
        }
        return Ok(out);
    }

    let total_chunk_rows: usize = mb_chunk_rows.iter().map(|v| v.len()).sum();
    if total_chunk_rows == 0 {
        return Ok(mb_refs
            .iter()
            .map(|refs| Bitmap::new_zeroed(refs.len()))
            .collect());
    }

    let max_match_bytes = max_haystack_match_bytes(needle, case_insensitive);
    let is_short_needle = max_match_bytes <= MAX_EDGE_NEEDLE_LEN;
    let pack_chunk_count = pack.toc().chunks.len();
    let no_edges = pack.postscript().edge_table_len == 0;
    let threads = read_threads.clamp(1, crate::parallel::MAX_PARALLEL_THREADS);

    // Step 0: bounds validation, `needed_bits`, `any_pack_row`, and `has_multi_chunk` per slice.
    let bitset_words = pack_chunk_count.div_ceil(64);
    let bitset_bytes = bitset_words.saturating_mul(8).max(1);
    let max_step0_workers = (STEP0_BITSET_PARALLEL_BUDGET_BYTES / bitset_bytes)
        .min(threads)
        .min(mb_refs.len());

    let mut needed_bits: Vec<u64>;
    let mut any_pack_row = false;
    let mut slice_has_multi_chunk = vec![false; mb_refs.len()];

    if max_step0_workers > 1
        && !crate::parallel::in_parallel_scope()
        && total_chunk_rows >= MULTI_MB_PARALLEL_MIN_ROWS
    {
        let mut groups: Vec<Vec<usize>> = vec![Vec::new(); max_step0_workers];
        let mut group_loads: Vec<usize> = vec![0usize; max_step0_workers];
        for (m, rows) in mb_chunk_rows.iter().enumerate() {
            if rows.is_empty() {
                continue;
            }
            let min_idx = group_loads
                .iter()
                .enumerate()
                .min_by_key(|&(_, load)| *load)
                .map_or(0, |(idx, _)| idx);
            group_loads[min_idx] = group_loads[min_idx].saturating_add(rows.len());
            groups[min_idx].push(m);
        }
        groups.retain(|g| !g.is_empty());

        let refs_arc: Arc<[Arc<FlatPayloadRefs>]> = Arc::from(mb_refs);
        let rows_arc: Arc<[Arc<Vec<usize>>]> = Arc::from(mb_chunk_rows);
        let cancel_opt = cancel.map(Arc::clone);
        let workers = groups.len();
        let worker_results = crate::parallel::parallel_map_in_order_static_with_ctx(
            (refs_arc, rows_arc, cancel_opt),
            groups,
            workers,
            move |(refs_ctx, rows_ctx, cancel_ctx), worker| {
                worker.run_with_init(
                    || Ok(()),
                    |(), m_group| {
                        if cancel_ctx.as_ref().is_some_and(|c| c.is_cancelled()) {
                            return Err(FormatError::Cancelled);
                        }
                        let mut local_needed = vec![0u64; bitset_words];
                        let mut local_any_pack_row = false;
                        let mut slice_flags = Vec::with_capacity(m_group.len());
                        for m in m_group {
                            if cancel_ctx.as_ref().is_some_and(|c| c.is_cancelled()) {
                                return Err(FormatError::Cancelled);
                            }
                            let has_multi = collect_slice_step0(
                                &refs_ctx[m],
                                &rows_ctx[m],
                                pack_idx,
                                pack_chunk_count,
                                is_short_needle,
                                no_edges,
                                &mut local_needed,
                                &mut local_any_pack_row,
                            )?;
                            slice_flags.push((m, has_multi));
                        }
                        Ok((local_needed, local_any_pack_row, slice_flags))
                    },
                )
            },
        )?;

        let mut needed_bits_opt: Option<Vec<u64>> = None;
        for (local_needed, local_any, slice_flags) in worker_results {
            any_pack_row |= local_any;
            match &mut needed_bits_opt {
                None => {
                    needed_bits_opt = Some(local_needed);
                }
                Some(dst_bits) => {
                    for (dst, src) in dst_bits.iter_mut().zip(local_needed.iter()) {
                        *dst |= *src;
                    }
                }
            }
            for (m, has_multi) in slice_flags {
                slice_has_multi_chunk[m] = has_multi;
            }
        }
        needed_bits = needed_bits_opt.unwrap_or_else(|| vec![0u64; bitset_words]);
    } else {
        needed_bits = vec![0u64; bitset_words];
        for m in 0..mb_refs.len() {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            slice_has_multi_chunk[m] = collect_slice_step0(
                &mb_refs[m],
                &mb_chunk_rows[m],
                pack_idx,
                pack_chunk_count,
                is_short_needle,
                no_edges,
                &mut needed_bits,
                &mut any_pack_row,
            )?;
        }
    }

    if !any_pack_row {
        return Ok(mb_refs
            .iter()
            .map(|refs| Bitmap::new_zeroed(refs.len()))
            .collect());
    }

    let any_multi_chunk = slice_has_multi_chunk.iter().any(|&b| b);
    if pack_short_circuits_all(pack, needle, case_insensitive)? {
        if no_edges && any_multi_chunk {
            return Err(FormatError::Corrupt {
                reason: "multi-chunk row references pack without edge table",
            });
        }
        return Ok(mb_refs
            .iter()
            .map(|refs| Bitmap::new_zeroed(refs.len()))
            .collect());
    }

    if is_short_needle {
        let mut skip_boundary = no_edges
            || (needle.len() >= 5 && pack.toc().postscript.trigram_len > 0 && {
                let ts = pack.trigram_section_cached()?;
                pack_rejects_boundary_pigeonhole(ts.edge_blooms.as_ref(), needle, case_insensitive)
            });

        // Step A: Interior matches via frame-level trigram bloom pruning + flat-bitset chunk scan.
        let surviving_chunks = filter_needed_bits_by_trigram(
            pack,
            &needed_bits,
            pack_chunk_count,
            needle,
            case_insensitive,
        )?;
        let boundary_filter: Option<Arc<BoundaryPairFilter>> = if !skip_boundary && any_multi_chunk
        {
            match build_boundary_pair_filter(pack, needle, case_insensitive)? {
                Some(BoundaryPairFilter::RejectAll) => {
                    skip_boundary = true;
                    None
                }
                other => other.map(Arc::new),
            }
        } else {
            None
        };
        if surviving_chunks.is_empty() && (skip_boundary || !any_multi_chunk) {
            return Ok(mb_refs
                .iter()
                .map(|refs| Bitmap::new_zeroed(refs.len()))
                .collect());
        }

        let (matched_bits, any_matched) = scan_short_needle_step_a(
            pack,
            &surviving_chunks,
            needed_bits.len(),
            needle,
            case_insensitive,
            read_threads,
            retain,
            cancel,
            |toc_chunks| {
                if any_multi_chunk {
                    SameFrameSiblings::build_multi_flat(
                        mb_refs,
                        mb_chunk_rows,
                        &slice_has_multi_chunk,
                        pack_idx,
                        toc_chunks,
                    )
                } else {
                    SameFrameSiblings::empty()
                }
            },
        )?;

        if !any_matched && (skip_boundary || !any_multi_chunk) {
            return Ok(mb_refs
                .iter()
                .map(|refs| Bitmap::new_zeroed(refs.len()))
                .collect());
        }

        // Post-Step-A row scatter & adjacent-pair collection (direct, zero `locate()`).
        let matched_bits = Arc::new(matched_bits);
        let need_boundary = !skip_boundary && any_multi_chunk;

        let scattered: Vec<ScatterResult> = if threads > 1
            && !crate::parallel::in_parallel_scope()
            && mb_refs.len() >= 2
            && total_chunk_rows >= MULTI_MB_PARALLEL_MIN_ROWS
        {
            let tasks: Vec<(Arc<FlatPayloadRefs>, Arc<Vec<usize>>, bool)> = (0..mb_refs.len())
                .map(|m| {
                    (
                        Arc::clone(&mb_refs[m]),
                        Arc::clone(&mb_chunk_rows[m]),
                        slice_has_multi_chunk[m],
                    )
                })
                .collect();
            let cancel_opt = cancel.map(Arc::clone);
            let toc_arc = Arc::clone(pack.toc_arc());
            let workers = threads.min(tasks.len());
            crate::parallel::parallel_map_in_order_static_with_ctx(
                (matched_bits, boundary_filter, toc_arc, cancel_opt),
                tasks,
                workers,
                move |(matched_ctx, bf_ctx, toc_ctx, cancel_ctx), worker| {
                    worker.run_with_init(
                        || Ok(()),
                        |(), (refs, chunk_rows, has_multi)| {
                            if cancel_ctx.as_ref().is_some_and(|c| c.is_cancelled()) {
                                return Err(FormatError::Cancelled);
                            }
                            Ok(scatter_slice_hits_and_pairs(
                                &refs,
                                &chunk_rows,
                                pack_idx,
                                any_matched,
                                matched_ctx,
                                need_boundary,
                                has_multi,
                                bf_ctx.as_deref(),
                                &toc_ctx.chunks,
                            ))
                        },
                    )
                },
            )?
        } else {
            let toc_chunks = &pack.toc().chunks;
            let mut res = Vec::with_capacity(mb_refs.len());
            for m in 0..mb_refs.len() {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                res.push(scatter_slice_hits_and_pairs(
                    &mb_refs[m],
                    &mb_chunk_rows[m],
                    pack_idx,
                    any_matched,
                    &matched_bits,
                    need_boundary,
                    slice_has_multi_chunk[m],
                    boundary_filter.as_deref(),
                    toc_chunks,
                ));
            }
            res
        };

        let mut out = Vec::with_capacity(mb_refs.len());
        let mut slice_multi_remaining = Vec::with_capacity(mb_refs.len());
        let mut merged_pairs: HashSet<(u32, u32), BuildHasherDefault<FastPairHasher>> =
            HashSet::default();
        for (bm, multi_rem, pairs) in scattered {
            out.push(bm);
            slice_multi_remaining.push(multi_rem);
            if merged_pairs.is_empty() {
                merged_pairs = pairs;
            } else {
                merged_pairs.extend(pairs);
            }
        }

        // Step B: Cross-chunk boundary matches using FlatEdgeTable (0 extra data frame reads).
        if !need_boundary || merged_pairs.is_empty() {
            return Ok(out);
        }
        let distinct_pairs: Vec<(u32, u32)> = merged_pairs.into_iter().collect();
        let matched_pairs = match_edge_pairs_for_window(
            pack,
            distinct_pairs,
            needle,
            case_insensitive,
            read_threads,
            cancel,
        )?;

        if !matched_pairs.is_empty() {
            for (m, multi_rem) in slice_multi_remaining.iter().enumerate() {
                for &r in multi_rem {
                    let (ps, cs) = mb_refs[m].chunk_refs(r);
                    if ps.len() > 1
                        && (0..ps.len() - 1).any(|i| {
                            ps[i] == pack_idx
                                && ps[i + 1] == pack_idx
                                && matched_pairs.contains(&(cs[i], cs[i + 1]))
                        })
                    {
                        let _ = out[m].set(r, true);
                    }
                }
            }
        }

        return Ok(out);
    }

    // Long-needle branch:
    // Step L1: Split active rows into single-pack-chunk rows vs. multi-chunk rows.
    let mut out: Vec<Bitmap> = mb_refs
        .iter()
        .map(|refs| Bitmap::new_zeroed(refs.len()))
        .collect();
    let mut single_needed_bits = vec![0u64; bitset_words];
    let mut any_single = false;
    let mut single_rows: Vec<(usize, usize, u32)> = Vec::new();
    let mut multi_rows: Vec<(usize, usize)> = Vec::new();

    for (m, refs) in mb_refs.iter().enumerate() {
        for &r in mb_chunk_rows[m].iter() {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            if r >= refs.len() {
                continue;
            }
            let (ps, cs) = refs.chunk_refs(r);
            if ps.len() == 1 {
                if ps[0] == pack_idx {
                    let cid = cs[0];
                    bitset_set(&mut single_needed_bits, cid as usize);
                    any_single = true;
                    single_rows.push((m, r, cid));
                }
            } else if ps.contains(&pack_idx) {
                multi_rows.push((m, r));
            }
        }
    }

    // Step L2: Metadata-only PB02 posting pruning (at most 1 coalesced bucket wave).
    let (surviving_single_cids, disjoint_probe) = prepare_long_needle_posting_pruning(
        pack,
        any_single,
        &single_needed_bits,
        !multi_rows.is_empty(),
        pack_chunk_count,
        needle,
        case_insensitive,
    )?;

    if let Some(disjoint_probe) = disjoint_probe {
        if multi_rows.len() >= MULTI_MB_PARALLEL_MIN_ROWS
            && threads > 1
            && !crate::parallel::in_parallel_scope()
        {
            let probe_arc = Arc::new(disjoint_probe);
            let toc_arc = Arc::clone(pack.toc_arc());
            let refs_arc: Arc<[Arc<FlatPayloadRefs>]> = Arc::from(mb_refs);
            let rows_arc: Arc<[(usize, usize)]> = Arc::from(multi_rows);
            let cancel_opt = cancel.map(Arc::clone);
            let num_tasks = (threads * 4).min(rows_arc.len()).max(1);
            let chunk_size = rows_arc.len().div_ceil(num_tasks);
            let ranges: Vec<Range<usize>> = (0..rows_arc.len())
                .step_by(chunk_size)
                .map(|start| start..(start + chunk_size).min(rows_arc.len()))
                .collect();
            let workers = threads.min(ranges.len());
            let per_chunk = crate::parallel::parallel_map_in_order_static_with_ctx(
                (probe_arc, toc_arc, refs_arc, rows_arc, cancel_opt),
                ranges,
                workers,
                move |(probe_ctx, toc_ctx, refs_ctx, rows_ctx, cancel_ctx), worker| {
                    worker.run_with_init(
                        || Ok(()),
                        |(), range| {
                            if cancel_ctx.as_ref().is_some_and(|c| c.is_cancelled()) {
                                return Err(FormatError::Cancelled);
                            }
                            let ts =
                                toc_ctx
                                    .cached_trigram_section()
                                    .ok_or(FormatError::Corrupt {
                                        reason:
                                            "trigram section missing during parallel disjoint filter",
                                    })?;
                            let toc_chunks = &toc_ctx.chunks;
                            let mut local_kept = Vec::new();
                            for (local_i, &(m, r)) in rows_ctx[range].iter().enumerate() {
                                if (local_i & 0xFFF) == 0
                                    && cancel_ctx.as_ref().is_some_and(|c| c.is_cancelled())
                                {
                                    return Err(FormatError::Cancelled);
                                }
                                let (ps, cs) = refs_ctx[m].chunk_refs(r);
                                let survive = if ps.iter().all(|&p| p == pack_idx) {
                                    multi_chunk_row_survives_disjoint_postings(
                                        ts,
                                        probe_ctx,
                                        toc_chunks,
                                        cs.iter().copied(),
                                    )?
                                } else {
                                    true
                                };
                                if survive {
                                    local_kept.push((m, r));
                                }
                            }
                            Ok(local_kept)
                        },
                    )
                },
            )?;
            let total_kept: usize = per_chunk.iter().map(Vec::len).sum();
            let mut kept = Vec::with_capacity(total_kept);
            for chunk_kept in per_chunk {
                kept.extend(chunk_kept);
            }
            multi_rows = kept;
        } else {
            let ts = pack.trigram_section_cached()?;
            let toc_chunks = &pack.toc().chunks;
            let mut kept = Vec::with_capacity(multi_rows.len());
            for &(m, r) in &multi_rows {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                let (ps, cs) = mb_refs[m].chunk_refs(r);
                let survive = if ps.iter().all(|&p| p == pack_idx) {
                    multi_chunk_row_survives_disjoint_postings(
                        ts,
                        &disjoint_probe,
                        toc_chunks,
                        cs.iter().copied(),
                    )?
                } else {
                    true
                };
                if survive {
                    kept.push((m, r));
                }
            }
            multi_rows = kept;
        }
    }

    multi_rows = prefilter_long_multi_rows_with_short_window(
        pack,
        multi_rows,
        pack_idx,
        pack_chunk_count,
        bitset_words,
        needle,
        case_insensitive,
        read_threads,
        cancel,
        |(m, r)| {
            let (ps, cs) = mb_refs[m].chunk_refs(r);
            ps.iter().copied().zip(cs.iter().copied())
        },
    )?;

    let mut multi_needed_bits = if multi_rows.is_empty() {
        Vec::new()
    } else {
        vec![0u64; bitset_words]
    };
    let mut any_multi_needed = false;
    for &(m, r) in &multi_rows {
        let (ps, cs) = mb_refs[m].chunk_refs(r);
        for (&p, &cid) in ps.iter().zip(cs.iter()) {
            if p == pack_idx {
                bitset_set(&mut multi_needed_bits, cid as usize);
                any_multi_needed = true;
            }
        }
    }

    // Step L3: Strictly single-wave frame I/O (0 waves if pruned, 1 wave otherwise).
    let wave = scan_long_needle_unified_wave(
        pack,
        &surviving_single_cids,
        &multi_needed_bits,
        any_multi_needed,
        bitset_words,
        needle,
        case_insensitive,
        read_threads,
        retain,
        cancel,
    )?;

    if wave.any_single_matched {
        for (m, r, cid) in single_rows {
            if bitset_get(&wave.matched_single_bits, cid as usize) {
                let _ = out[m].set(r, true);
            }
        }
    }

    if !wave.fetched_multi.is_empty() {
        let fetched = wave.fetched_multi;
        let mut matcher = NeedleMatcher::new(needle, case_insensitive);
        let mut seq_cache: HashMap<(&[u16], &[u32]), bool> = HashMap::new();
        let mut scratch_buf = Vec::new();

        for (m, r) in multi_rows {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            let key = mb_refs[m].chunk_refs(r);
            if let Some(&cached) = seq_cache.get(&key) {
                if cached {
                    let _ = out[m].set(r, true);
                }
                continue;
            }

            let (ps, cs) = key;
            let hit = match_long_needle_chunk_iter(
                ps.iter().copied().zip(cs.iter().copied()),
                pack_idx,
                &fetched,
                &mut matcher,
                &mut scratch_buf,
            )?;
            seq_cache.insert(key, hit);
            if hit {
                let _ = out[m].set(r, true);
                retain_matched_long_needle_chunks(
                    retain,
                    pack_idx,
                    ps.iter().copied().zip(cs.iter().copied()),
                    &fetched,
                );
            }
        }
    }

    Ok(out)
}

fn visit_active_rows(
    row_count: usize,
    active_mask: Option<&Bitmap>,
    mut f: impl FnMut(usize) -> Result<(), FormatError>,
) -> Result<(), FormatError> {
    if let Some(bm) = active_mask {
        for r in bm.iter_ones() {
            if r >= row_count {
                break;
            }
            f(r)?;
        }
    } else {
        for r in 0..row_count {
            f(r)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn search_pack_rows_impl(
    pack: &ChunkPackReader,
    row_refs: &[PayloadRefRow],
    active_mask: Option<&Bitmap>,
    pack_idx: u16,
    needle: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    retain: Option<([u8; 16], &RetainedPackChunks)>,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<Bitmap, FormatError> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FormatError::Cancelled);
    }
    let row_count = row_refs.len();
    let mut results = Bitmap::new_zeroed(row_count);
    if active_mask.is_some_and(Bitmap::all_zeros) {
        return Ok(results);
    }

    if needle.is_empty() {
        visit_active_rows(row_count, active_mask, |idx| {
            if !matches!(row_refs[idx], PayloadRefRow::Null) {
                let _ = results.set(idx, true);
            }
            Ok(())
        })?;
        return Ok(results);
    }

    let mut matcher = NeedleMatcher::new(needle, case_insensitive);
    let pack_chunk_count = pack.toc().chunks.len();
    let no_edges = pack.postscript().edge_table_len == 0;

    if pack_short_circuits_all(pack, needle, case_insensitive)? {
        visit_active_rows(row_count, active_mask, |row_idx| {
            match &row_refs[row_idx] {
                PayloadRefRow::Inline(bytes) => {
                    if matcher.matches(bytes) {
                        let _ = results.set(row_idx, true);
                    }
                }
                PayloadRefRow::Chunks(refs) => {
                    let mut pack_refs = 0usize;
                    for &(p, cid) in refs {
                        if p == pack_idx {
                            if (cid as usize) >= pack_chunk_count {
                                return Err(FormatError::Corrupt {
                                    reason: "payload ref chunk_id out of pack bounds",
                                });
                            }
                            pack_refs += 1;
                            if no_edges && pack_refs > 1 {
                                return Err(FormatError::Corrupt {
                                    reason: "multi-chunk row references pack without edge table",
                                });
                            }
                        }
                    }
                }
                PayloadRefRow::Null => {}
            }
            Ok(())
        })?;
        return Ok(results);
    }

    let mut chunk_rows = Vec::new();
    let mut needed_bits = vec![0u64; pack_chunk_count.div_ceil(64)];

    visit_active_rows(row_count, active_mask, |row_idx| {
        match &row_refs[row_idx] {
            PayloadRefRow::Inline(bytes) => {
                if matcher.matches(bytes) {
                    let _ = results.set(row_idx, true);
                }
            }
            PayloadRefRow::Chunks(refs) => {
                let mut has_pack = false;
                for &(p, cid) in refs {
                    if p == pack_idx {
                        let cid_usize = cid as usize;
                        if cid_usize >= pack_chunk_count {
                            return Err(FormatError::Corrupt {
                                reason: "payload ref chunk_id out of pack bounds",
                            });
                        }
                        bitset_set(&mut needed_bits, cid_usize);
                        has_pack = true;
                    }
                }
                if has_pack {
                    chunk_rows.push(row_idx);
                }
            }
            PayloadRefRow::Null => {}
        }
        Ok(())
    })?;

    if chunk_rows.is_empty() {
        return Ok(results);
    }

    let max_match_bytes = max_haystack_match_bytes(needle, case_insensitive);

    if max_match_bytes <= MAX_EDGE_NEEDLE_LEN {
        search_short_needle_rows(
            pack,
            row_refs,
            pack_idx,
            pack_chunk_count,
            needle,
            case_insensitive,
            read_threads,
            &chunk_rows,
            &needed_bits,
            &mut results,
            retain,
            cancel,
        )?;
    } else {
        search_long_needle_rows(
            pack,
            row_refs,
            pack_idx,
            pack_chunk_count,
            needle,
            case_insensitive,
            read_threads,
            &mut matcher,
            &chunk_rows,
            &mut results,
            retain,
            cancel,
        )?;
    }

    Ok(results)
}

#[allow(clippy::too_many_arguments)]
fn search_short_needle_rows(
    pack: &ChunkPackReader,
    row_refs: &[PayloadRefRow],
    pack_idx: u16,
    pack_chunk_count: usize,
    needle: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    chunk_rows: &[usize],
    needed_bits: &[u64],
    results: &mut Bitmap,
    retain: Option<([u8; 16], &RetainedPackChunks)>,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<(), FormatError> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FormatError::Cancelled);
    }
    let any_multi_chunk = chunk_rows.iter().any(|&row_idx| {
        if let PayloadRefRow::Chunks(refs) = &row_refs[row_idx]
            && refs.len() > 1
        {
            let mut pack_refs = 0usize;
            for &(p, _) in refs {
                if p == pack_idx {
                    pack_refs += 1;
                    if pack_refs > 1 {
                        return true;
                    }
                }
            }
        }
        false
    });
    if pack.postscript().edge_table_len == 0 && any_multi_chunk {
        return Err(FormatError::Corrupt {
            reason: "multi-chunk row references pack without edge table",
        });
    }

    let mut skip_boundary = pack.postscript().edge_table_len == 0
        || (needle.len() >= 5 && pack.toc().postscript.trigram_len > 0 && {
            let ts = pack.trigram_section_cached()?;
            pack_rejects_boundary_pigeonhole(ts.edge_blooms.as_ref(), needle, case_insensitive)
        });

    // Step A: Interior matches via frame-level trigram bloom pruning + flat-bitset chunk scan.
    let surviving_chunks = filter_needed_bits_by_trigram(
        pack,
        needed_bits,
        pack_chunk_count,
        needle,
        case_insensitive,
    )?;

    let boundary_filter = if !skip_boundary && any_multi_chunk {
        match build_boundary_pair_filter(pack, needle, case_insensitive)? {
            Some(BoundaryPairFilter::RejectAll) => {
                skip_boundary = true;
                None
            }
            other => other,
        }
    } else {
        None
    };

    if surviving_chunks.is_empty() && (skip_boundary || !any_multi_chunk) {
        return Ok(());
    }

    let (matched_bits, any_matched) = scan_short_needle_step_a(
        pack,
        &surviving_chunks,
        needed_bits.len(),
        needle,
        case_insensitive,
        read_threads,
        retain,
        cancel,
        |toc_chunks| SameFrameSiblings::build(row_refs, chunk_rows, pack_idx, toc_chunks),
    )?;

    let row_has_matched_chunk = |row_idx: usize| -> bool {
        matches!(&row_refs[row_idx], PayloadRefRow::Chunks(refs)
            if refs.iter().any(|&(p, cid)| p == pack_idx && bitset_get(&matched_bits, cid as usize)))
    };

    if skip_boundary || !any_multi_chunk {
        if any_matched {
            for &row_idx in chunk_rows {
                if row_has_matched_chunk(row_idx) {
                    let _ = results.set(row_idx, true);
                }
            }
        }
        return Ok(());
    }

    let mut remaining_owned = Vec::new();
    let remaining_rows: &[usize] = if any_matched {
        for &row_idx in chunk_rows {
            if row_has_matched_chunk(row_idx) {
                let _ = results.set(row_idx, true);
            } else {
                remaining_owned.push(row_idx);
            }
        }
        &remaining_owned
    } else {
        chunk_rows
    };

    if remaining_rows.is_empty() {
        return Ok(());
    }

    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FormatError::Cancelled);
    }

    // Step B: Cross-chunk boundary matches using FlatEdgeTable (0 extra data frame reads).
    let toc_chunks = &pack.toc().chunks;
    let mut distinct_pairs: HashSet<(u32, u32), BuildHasherDefault<FastPairHasher>> =
        HashSet::default();
    for &row_idx in remaining_rows {
        if let PayloadRefRow::Chunks(refs) = &row_refs[row_idx]
            && refs.len() > 1
        {
            for w in refs.windows(2) {
                if w[0].0 == pack_idx
                    && w[1].0 == pack_idx
                    && boundary_filter
                        .as_ref()
                        .is_none_or(|bf| bf.pair_may_match(w[0].1, w[1].1, toc_chunks))
                {
                    distinct_pairs.insert((w[0].1, w[1].1));
                }
            }
        }
    }

    if distinct_pairs.is_empty() {
        return Ok(());
    }

    let matched_pairs = match_edge_pairs_for_window(
        pack,
        distinct_pairs.into_iter().collect(),
        needle,
        case_insensitive,
        read_threads,
        cancel,
    )?;

    if !matched_pairs.is_empty() {
        for &row_idx in remaining_rows {
            if let PayloadRefRow::Chunks(refs) = &row_refs[row_idx]
                && refs.len() > 1
                && refs.windows(2).any(|w| {
                    w[0].0 == pack_idx
                        && w[1].0 == pack_idx
                        && matched_pairs.contains(&(w[0].1, w[1].1))
                })
            {
                let _ = results.set(row_idx, true);
            }
        }
    }

    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TrigramAlt {
    keys: [u32; 6], // canonical 24-bit trigram keys (`< 1 << 24`), zero-initialized tail
    len: u8,
}

impl fmt::Debug for TrigramAlt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrigramAlt")
            .field("len", &self.len)
            .finish()
    }
}

impl TrigramAlt {
    #[inline]
    pub(crate) fn from_single(key: u32) -> Self {
        Self {
            keys: [key, 0, 0, 0, 0, 0],
            len: 1,
        }
    }

    #[inline]
    pub(crate) fn from_sorted_slice(slice: &[u32]) -> Self {
        let mut keys = [0u32; 6];
        let len = slice.len().min(6);
        keys[..len].copy_from_slice(&slice[..len]);
        Self {
            keys,
            len: len as u8,
        }
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[u32] {
        &self.keys[..usize::from(self.len)]
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct NeedleTrigramProbes {
    pub(crate) exact: Vec<u32>,
    pub(crate) disjunctive: Vec<TrigramAlt>,
}

impl fmt::Debug for NeedleTrigramProbes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NeedleTrigramProbes")
            .field("exact_len", &self.exact.len())
            .field("disjunctive_len", &self.disjunctive.len())
            .finish()
    }
}

impl NeedleTrigramProbes {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.disjunctive.is_empty()
    }

    #[inline]
    pub(crate) fn may_match(&self, bloom: &TrigramBloom) -> bool {
        self.exact
            .iter()
            .all(|&k| bloom.may_contain_hash(trigram_hash_key(k)))
            && self.disjunctive.iter().all(|alt| {
                alt.as_slice()
                    .iter()
                    .any(|&k| bloom.may_contain_hash(trigram_hash_key(k)))
            })
    }

    #[inline]
    pub(crate) fn may_match_slice(&self, slice: &[u8]) -> bool {
        self.exact
            .iter()
            .all(|&k| TrigramBloom::slice_may_contain_hash(slice, trigram_hash_key(k)))
            && self.disjunctive.iter().all(|alt| {
                alt.as_slice()
                    .iter()
                    .any(|&k| TrigramBloom::slice_may_contain_hash(slice, trigram_hash_key(k)))
            })
    }
}

#[derive(Clone, Copy)]
struct SafeRunChar {
    start: usize,
    len: u8,
    n_alts: u8,
    alts: [[u8; 4]; 3],
}

fn classify_safe_ilike_char(full: &[u8], byte_idx: usize, c: char) -> Option<SafeRunChar> {
    if c.is_ascii() {
        let b = full[byte_idx];
        let trailing_i = matches!(b, b'i' | b'I')
            && (byte_idx + 1 == full.len() || full[byte_idx + 1..].starts_with(&[0xCC, 0x87]));
        if is_safe_ilike_ascii_byte(b) && !trailing_i {
            let mut alts = [[0u8; 4]; 3];
            alts[0][0] = b.to_ascii_lowercase();
            return Some(SafeRunChar {
                start: 0,
                len: 1,
                n_alts: 1,
                alts,
            });
        }
        return None;
    }
    if is_caseless_unicode_scalar(c) {
        let mut alts = [[0u8; 4]; 3];
        let len = c.encode_utf8(&mut alts[0]).len() as u8;
        return Some(SafeRunChar {
            start: 0,
            len,
            n_alts: 1,
            alts,
        });
    }
    if let Some((pairs, n_alts)) = closed_two_byte_case_variants(c) {
        let mut alts = [[0u8; 4]; 3];
        for (dst, src) in alts.iter_mut().zip(pairs.iter()).take(usize::from(n_alts)) {
            dst[0] = src[0];
            dst[1] = src[1];
        }
        return Some(SafeRunChar {
            start: 0,
            len: 2,
            n_alts,
            alts,
        });
    }
    None
}

fn emit_safe_run_window_probes(
    run_chars: &[SafeRunChar],
    run_len: usize,
    stride: usize,
    mut on_window: impl FnMut(&[u32]),
) {
    let mut first_c = 0usize;
    let mut off = 0usize;
    while off + 3 <= run_len {
        while first_c < run_chars.len()
            && run_chars[first_c].start + usize::from(run_chars[first_c].len) <= off
        {
            first_c += 1;
        }
        let mut last_c = first_c + 1;
        while last_c < run_chars.len()
            && run_chars[last_c - 1].start + usize::from(run_chars[last_c - 1].len) < off + 3
        {
            last_c += 1;
        }
        let mut buf = [0u32; 9];
        let mut n = 0usize;
        match last_c - first_c {
            1 => {
                let c0 = &run_chars[first_c];
                let o0 = off - c0.start;
                for a0 in 0..usize::from(c0.n_alts) {
                    if n < buf.len() {
                        buf[n] = trigram_key_u24(
                            c0.alts[a0][o0],
                            c0.alts[a0][o0 + 1],
                            c0.alts[a0][o0 + 2],
                        );
                        n += 1;
                    }
                }
            }
            2 => {
                let c0 = &run_chars[first_c];
                let c1 = &run_chars[first_c + 1];
                let o0 = off - c0.start;
                if c1.start == off + 1 {
                    for a0 in 0..usize::from(c0.n_alts) {
                        for a1 in 0..usize::from(c1.n_alts) {
                            if n < buf.len() {
                                buf[n] = trigram_key_u24(
                                    c0.alts[a0][o0],
                                    c1.alts[a1][0],
                                    c1.alts[a1][1],
                                );
                                n += 1;
                            }
                        }
                    }
                } else {
                    for a0 in 0..usize::from(c0.n_alts) {
                        for a1 in 0..usize::from(c1.n_alts) {
                            if n < buf.len() {
                                buf[n] = trigram_key_u24(
                                    c0.alts[a0][o0],
                                    c0.alts[a0][o0 + 1],
                                    c1.alts[a1][0],
                                );
                                n += 1;
                            }
                        }
                    }
                }
            }
            3 => {
                let c0 = &run_chars[first_c];
                let c1 = &run_chars[first_c + 1];
                let c2 = &run_chars[first_c + 2];
                let o0 = off - c0.start;
                for a0 in 0..usize::from(c0.n_alts) {
                    for a1 in 0..usize::from(c1.n_alts) {
                        for a2 in 0..usize::from(c2.n_alts) {
                            if n < buf.len() {
                                buf[n] = trigram_key_u24(
                                    c0.alts[a0][o0],
                                    c1.alts[a1][0],
                                    c2.alts[a2][0],
                                );
                                n += 1;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        buf[..n].sort_unstable();
        let mut unique = 0usize;
        for i in 0..n {
            if unique == 0 || buf[i] != buf[unique - 1] {
                buf[unique] = buf[i];
                unique += 1;
            }
        }
        on_window(&buf[..unique]);
        off += stride;
    }
}

fn walk_unicode_ilike_safe_runs(
    s: &str,
    start: usize,
    end: usize,
    stride: usize,
    mut on_window: impl FnMut(&[u32]),
) {
    let full = s.as_bytes();
    let mut run_chars: Vec<SafeRunChar> = Vec::new();
    let mut run_len = 0usize;
    for (byte_idx, c) in s.char_indices() {
        let c_end = byte_idx + c.len_utf8();
        if byte_idx < start || c_end > end {
            if run_len >= 3 {
                emit_safe_run_window_probes(&run_chars, run_len, stride, &mut on_window);
            }
            run_chars.clear();
            run_len = 0;
            continue;
        }
        if let Some(mut rc) = classify_safe_ilike_char(full, byte_idx, c) {
            rc.start = run_len;
            run_len += usize::from(rc.len);
            run_chars.push(rc);
        } else {
            if run_len >= 3 {
                emit_safe_run_window_probes(&run_chars, run_len, stride, &mut on_window);
            }
            run_chars.clear();
            run_len = 0;
        }
    }
    if run_len >= 3 {
        emit_safe_run_window_probes(&run_chars, run_len, stride, &mut on_window);
    }
}

/// Extracts pairwise-disjoint 3-byte trigram probes (stride `3` within each safe run) so no
/// two extracted trigrams share a byte index.
///
/// Deduplicates alternative keys *within* each `TrigramAlt`, but does NOT deduplicate the
/// returned `Vec<TrigramAlt>`: repeating 3-byte windows occupy distinct disjoint intervals in
/// any matching haystack, and the multi-chunk pigeonhole bound `P - (k - 1)` relies on
/// preserving that multiplicity.
fn extract_disjoint_trigram_probes(needle: &[u8], case_insensitive: bool) -> Vec<TrigramAlt> {
    let mut out = Vec::new();
    let push_run_stride3 = |run: &[u8], out: &mut Vec<TrigramAlt>| {
        for &[b0, b1, b2] in run.as_chunks::<3>().0 {
            out.push(TrigramAlt::from_single(trigram_key_u24(
                b0.to_ascii_lowercase(),
                b1.to_ascii_lowercase(),
                b2.to_ascii_lowercase(),
            )));
        }
    };

    if !case_insensitive {
        push_run_stride3(needle, &mut out);
        return out;
    }

    if needle.is_ascii() {
        let effective = if needle.last().is_some_and(|&b| matches!(b, b'i' | b'I')) {
            &needle[..needle.len() - 1]
        } else {
            needle
        };
        for run in effective.split(|&b| !is_safe_ilike_ascii_byte(b)) {
            if run.len() >= 3 {
                push_run_stride3(run, &mut out);
            }
        }
        return out;
    }

    if let Ok(s) = std::str::from_utf8(needle) {
        walk_unicode_ilike_safe_runs(s, 0, needle.len(), 3, |alts| {
            if (1..=6).contains(&alts.len()) {
                out.push(TrigramAlt::from_sorted_slice(alts));
            }
        });
        return out;
    }

    let safe = build_safe_ilike_byte_mask(needle);
    let mut i = 0usize;
    while i < needle.len() {
        while i < needle.len() && !safe[i] {
            i += 1;
        }
        let run_start = i;
        while i < needle.len() && safe[i] {
            i += 1;
        }
        if i - run_start >= 3 {
            push_run_stride3(&needle[run_start..i], &mut out);
        }
    }
    out
}

struct DisjointPostingProbe {
    granularity: PackPostingGranularity,
    probes: Vec<Vec<DecodedDisjointEntry>>,
}

impl DisjointPostingProbe {
    fn from_trigram_alts(
        meta: &PostingIndexMeta,
        frame_count: u32,
        bucket_ids: &[u16],
        buckets: &[Arc<PostingBucket>],
        alts: &[TrigramAlt],
    ) -> Result<Option<Self>, FormatError> {
        let mut probes = Vec::with_capacity(alts.len());
        for alt in alts {
            let slice = alt.as_slice();
            if slice.is_empty() {
                continue;
            }
            let mut decoded_variants = Vec::with_capacity(slice.len());
            let mut has_all = false;
            for &key in slice {
                let bid = posting_bucket_for_key(key, meta.num_buckets);
                let idx = bucket_ids
                    .binary_search(&bid)
                    .map_err(|_| FormatError::Corrupt {
                        reason: "disjoint posting bucket missing from prefetch batch",
                    })?;
                if let Some(entry) = buckets[idx].lookup(key, meta.granularity)? {
                    let decoded = decode_disjoint_entry(
                        entry,
                        meta.unit_count,
                        frame_count,
                        meta.granularity,
                    )?;
                    if matches!(decoded, DecodedDisjointEntry::All) {
                        has_all = true;
                        break;
                    }
                    decoded_variants.push(decoded);
                }
            }
            if !has_all {
                probes.push(decoded_variants);
            }
        }
        if probes.is_empty() {
            Ok(None)
        } else {
            let frame_scale = (meta.unit_count.div_ceil(frame_count.max(1)) as usize).max(1);
            probes.sort_by_cached_key(|alt| {
                alt.iter().fold(0usize, |acc, e| {
                    acc.saturating_add(e.estimated_hits(frame_scale))
                })
            });
            Ok(Some(Self {
                granularity: meta.granularity,
                probes,
            }))
        }
    }
}

/// Stage 1 output of `prepare_long_needle_posting_pruning`: the single-chunk probe decision.
enum LongNeedleSinglePlan {
    None,
    SkipAll,
    KeepAll,
    Intersect(Vec<u32>, Vec<TrigramAlt>),
}

/// Stage 1 output of `prepare_long_needle_posting_pruning`: the probes to run and the sorted,
/// deduplicated posting buckets to prefetch in one wave.
struct LongNeedlePostingPlan {
    single_plan: LongNeedleSinglePlan,
    disjoint_probes: Vec<TrigramAlt>,
    prefetch_bids: Vec<u16>,
}

/// Pure planning half of `prepare_long_needle_posting_pruning` over the loaded trigram section.
#[allow(clippy::too_many_arguments)]
fn plan_long_needle_posting_pruning(
    ts: &TrigramSectionData,
    meta: &PostingIndexMeta,
    supports_parallel_local_reads: bool,
    any_single: bool,
    has_multi_rows: bool,
    pack_chunk_count: usize,
    needle: &[u8],
    case_insensitive: bool,
) -> LongNeedlePostingPlan {
    let is_local = supports_parallel_local_reads;
    let max_single = if is_local {
        MAX_LOCAL_POSTING_PROBES
    } else {
        MAX_REMOTE_POSTING_PROBES
    };
    let max_disjoint = if is_local {
        MAX_DISJOINT_LOCAL_PROBES
    } else {
        MAX_DISJOINT_REMOTE_PROBES
    };

    let mut prefetch_bids: Vec<u16> = Vec::new();

    let single_plan = if !any_single || pack_chunk_count == 0 {
        LongNeedleSinglePlan::None
    } else {
        let probes = extract_needle_trigram_probes(needle, case_insensitive);
        if probes.is_empty() {
            LongNeedleSinglePlan::KeepAll
        } else if pack_bloom_rejects_probes(ts, &probes) {
            LongNeedleSinglePlan::SkipAll
        } else {
            let (exact, disj) = select_probe_subset(&probes, max_single);
            for &k in &exact {
                prefetch_bids.push(posting_bucket_for_key(k, meta.num_buckets));
            }
            for alt in &disj {
                for &k in alt.as_slice() {
                    prefetch_bids.push(posting_bucket_for_key(k, meta.num_buckets));
                }
            }
            LongNeedleSinglePlan::Intersect(exact, disj)
        }
    };

    let disjoint_probes = if has_multi_rows {
        let mut disjoint = extract_disjoint_trigram_probes(needle, case_insensitive);
        if disjoint.len() > max_disjoint {
            let total = disjoint.len();
            let mut sampled = Vec::with_capacity(max_disjoint);
            for i in 0..max_disjoint {
                sampled.push(disjoint[(i * total) / max_disjoint]);
            }
            disjoint = sampled;
        }
        for alt in &disjoint {
            for &k in alt.as_slice() {
                prefetch_bids.push(posting_bucket_for_key(k, meta.num_buckets));
            }
        }
        disjoint
    } else {
        Vec::new()
    };

    prefetch_bids.sort_unstable();
    prefetch_bids.dedup();

    LongNeedlePostingPlan {
        single_plan,
        disjoint_probes,
        prefetch_bids,
    }
}

/// Post-prefetch half of `prepare_long_needle_posting_pruning`: intersects the prefetched
/// buckets with the single-chunk probes and builds the disjoint-probe check.
#[allow(clippy::too_many_arguments)]
fn finish_long_needle_posting_pruning(
    toc: &PackToc,
    ts: &TrigramSectionData,
    meta: &PostingIndexMeta,
    plan: &LongNeedlePostingPlan,
    prefetched_buckets: &[Arc<PostingBucket>],
    single_needed_bits: &[u64],
    pack_chunk_count: usize,
) -> Result<(Vec<u32>, Option<DisjointPostingProbe>), FormatError> {
    let surviving_single_cids = match &plan.single_plan {
        LongNeedleSinglePlan::None | LongNeedleSinglePlan::SkipAll => Vec::new(),
        LongNeedleSinglePlan::KeepAll => collect_set_bits(single_needed_bits),
        LongNeedleSinglePlan::Intersect(exact, disj) => {
            let intersection = intersect_from_bucket_slice(
                toc,
                meta,
                &plan.prefetch_bids,
                prefetched_buckets,
                exact,
                disj,
            )?;
            filter_needed_bits_with_intersection(
                toc,
                ts,
                meta,
                single_needed_bits,
                pack_chunk_count,
                intersection,
            )?
        }
    };

    let disjoint_probe = if plan.disjoint_probes.is_empty() {
        None
    } else {
        DisjointPostingProbe::from_trigram_alts(
            meta,
            toc.postscript.frame_count,
            &plan.prefetch_bids,
            prefetched_buckets,
            &plan.disjoint_probes,
        )?
    };

    Ok((surviving_single_cids, disjoint_probe))
}

fn prepare_long_needle_posting_pruning(
    pack: &ChunkPackReader,
    any_single: bool,
    single_needed_bits: &[u64],
    has_multi_rows: bool,
    pack_chunk_count: usize,
    needle: &[u8],
    case_insensitive: bool,
) -> Result<(Vec<u32>, Option<DisjointPostingProbe>), FormatError> {
    if pack.toc().postscript.trigram_len == 0 {
        let single_cids = if any_single {
            collect_set_bits(single_needed_bits)
        } else {
            Vec::new()
        };
        return Ok((single_cids, None));
    }

    let ts = pack.trigram_section_cached()?;
    let Some(ref meta) = ts.posting_meta else {
        let single_cids = if any_single {
            collect_set_bits(single_needed_bits)
        } else {
            Vec::new()
        };
        return Ok((single_cids, None));
    };

    let plan = plan_long_needle_posting_pruning(
        ts,
        meta,
        pack.supports_parallel_local_reads(),
        any_single,
        has_multi_rows,
        pack_chunk_count,
        needle,
        case_insensitive,
    );
    let prefetched_buckets = if plan.prefetch_bids.is_empty() {
        Vec::new()
    } else {
        pack.load_posting_buckets(&plan.prefetch_bids)?
    };
    finish_long_needle_posting_pruning(
        pack.toc(),
        ts,
        meta,
        &plan,
        &prefetched_buckets,
        single_needed_bits,
        pack_chunk_count,
    )
}

fn multi_chunk_row_survives_disjoint_postings(
    ts: &TrigramSectionData,
    probe: &DisjointPostingProbe,
    toc_chunks: &[ChunkLoc],
    cids: impl ExactSizeIterator<Item = u32>,
) -> Result<bool, FormatError> {
    // `k` must count total chunk refs (including duplicate `cid`s from chunk dedup), not
    // unique chunks or frame groups, because duplicate `cid`s still have chunk boundaries
    // between them in the reconstructed row payload.
    let k = cids.len();
    if k == 0 {
        return Ok(false);
    }
    let p = probe.probes.len();
    if p == 0 || k > p {
        return Ok(true);
    }

    let granularity = probe.granularity;
    let mut row_unit_ids: Vec<u32> = Vec::with_capacity(k);
    let mut row_frame_ids: Vec<u32> = if granularity == PackPostingGranularity::Hybrid {
        Vec::with_capacity(k)
    } else {
        Vec::new()
    };

    for cid in cids {
        let loc = toc_chunks.get(cid as usize).ok_or(FormatError::Corrupt {
            reason: "chunk_id out of bounds during disjoint posting check",
        })?;
        if !ts.unindexed_frames.is_empty()
            && ts.unindexed_frames.binary_search(&loc.frame_id).is_ok()
        {
            return Ok(true);
        }
        let uid = match granularity {
            PackPostingGranularity::Frame => loc.frame_id,
            PackPostingGranularity::Block16 => cid >> BLOCK16_SHIFT,
            PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid => cid,
        };
        row_unit_ids.push(uid);
        if granularity == PackPostingGranularity::Hybrid {
            row_frame_ids.push(loc.frame_id);
        }
    }
    row_unit_ids.sort_unstable();
    row_unit_ids.dedup();
    if granularity == PackPostingGranularity::Hybrid {
        row_frame_ids.sort_unstable();
        row_frame_ids.dedup();
    }

    let max_misses = k - 1;
    let mut misses = 0usize;
    for alt in &probe.probes {
        let hit = alt
            .iter()
            .any(|entry| entry.contains_any(&row_unit_ids, &row_frame_ids));
        if !hit {
            misses += 1;
            if misses > max_misses {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Stage 1 output of `scan_long_needle_unified_wave` Case 4.
struct LongNeedleUnifiedPlan {
    multi_cids_len: usize,
    surviving_single_bits: Vec<u64>,
    combined_cids: Vec<u32>,
}

/// Per-frame hits of the unified long-needle scan: matched single-chunk ids and extracted
/// multi-chunk slices.
type UnifiedLongNeedleFrameHits = (Vec<u32>, Vec<(u32, Bytes)>);

struct UnifiedLongNeedleWave {
    matched_single_bits: Vec<u64>,
    any_single_matched: bool,
    fetched_multi: HashMap<u32, Bytes>,
}

#[allow(clippy::too_many_arguments)]
fn scan_long_needle_unified_wave(
    pack: &ChunkPackReader,
    surviving_single_cids: &[u32],
    multi_needed_bits: &[u64],
    any_multi_needed: bool,
    bitset_words: usize,
    needle: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    retain: Option<([u8; 16], &RetainedPackChunks)>,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<UnifiedLongNeedleWave, FormatError> {
    if surviving_single_cids.is_empty() && !any_multi_needed {
        return Ok(UnifiedLongNeedleWave {
            matched_single_bits: Vec::new(),
            any_single_matched: false,
            fetched_multi: HashMap::new(),
        });
    }
    if !any_multi_needed {
        let (matched_bits, any_matched) = scan_short_needle_step_a(
            pack,
            surviving_single_cids,
            bitset_words,
            needle,
            case_insensitive,
            read_threads,
            retain,
            cancel,
            |_| SameFrameSiblings::empty(),
        )?;
        return Ok(UnifiedLongNeedleWave {
            matched_single_bits: matched_bits,
            any_single_matched: any_matched,
            fetched_multi: HashMap::new(),
        });
    }
    if surviving_single_cids.is_empty() {
        let fetched = fetch_chunks_for_long_needle(pack, multi_needed_bits, read_threads, cancel)?;
        return Ok(UnifiedLongNeedleWave {
            matched_single_bits: Vec::new(),
            any_single_matched: false,
            fetched_multi: fetched,
        });
    }

    let plan = plan_long_needle_unified_wave_cids(
        pack.toc(),
        surviving_single_cids,
        multi_needed_bits,
        bitset_words,
    )?;

    if !pack.supports_parallel_local_reads() {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        if plan.combined_cids.is_empty() {
            return Ok(collect_unified_long_needle_wave(
                Vec::new(),
                bitset_words,
                plan.multi_cids_len,
            ));
        }
        let (frame_groups, fetched_frames, dict) =
            pack.prepare_and_fetch_frames(&plan.combined_cids)?;
        return scan_long_needle_unified_fetched_frames(
            pack,
            frame_groups,
            fetched_frames,
            dict,
            plan,
            multi_needed_bits,
            bitset_words,
            needle,
            case_insensitive,
            read_threads,
            retain,
            cancel,
        );
    }

    let toc_arc = Arc::clone(pack.toc_arc());
    let retain_ctx = owned_retain_ctx(retain);
    let single_bits_arc: Arc<[u64]> = Arc::from(plan.surviving_single_bits);
    let multi_bits_arc: Arc<[u64]> = Arc::from(multi_needed_bits);
    let needle_owned: Arc<[u8]> = Arc::from(needle);

    let frame_results = pack.scan_frames_parallel_static_cancellable(
        &plan.combined_cids,
        read_threads,
        cancel,
        move || {
            Ok((
                NeedleMatcher::new(&needle_owned, case_insensitive),
                Vec::<(u32, usize, usize)>::new(),
            ))
        },
        move |(m, single_spans), _fid, decoded, cids| {
            scan_long_needle_unified_frame(
                &toc_arc.chunks,
                &single_bits_arc,
                &multi_bits_arc,
                m,
                single_spans,
                decoded,
                cids,
                retain_ctx.as_ref(),
            )
        },
    )?;

    Ok(collect_unified_long_needle_wave(
        frame_results,
        bitset_words,
        plan.multi_cids_len,
    ))
}

/// Stage 1 of `scan_long_needle_unified_wave` Case 4: enforces the budget on the multi-chunk
/// ids only (never on `combined_cids`), then builds the surviving single-chunk bitset and the
/// combined chunk list to scan.
fn plan_long_needle_unified_wave_cids(
    toc: &PackToc,
    surviving_single_cids: &[u32],
    multi_needed_bits: &[u64],
    bitset_words: usize,
) -> Result<LongNeedleUnifiedPlan, FormatError> {
    let multi_cids = collect_set_bits(multi_needed_bits);
    let mut total_chunk_bytes = 0usize;
    let mut total_frame_bytes = 0usize;
    check_chunks_budget_with_toc(
        toc,
        &multi_cids,
        &mut total_chunk_bytes,
        &mut total_frame_bytes,
    )?;

    let mut surviving_single_bits = vec![0u64; bitset_words];
    let mut combined_bits = multi_needed_bits.to_vec();
    for &cid in surviving_single_cids {
        bitset_set(&mut surviving_single_bits, cid as usize);
        bitset_set(&mut combined_bits, cid as usize);
    }
    Ok(LongNeedleUnifiedPlan {
        multi_cids_len: multi_cids.len(),
        surviving_single_bits,
        combined_cids: collect_set_bits(&combined_bits),
    })
}

/// Owned copy of the retained-chunk context for the unified long-needle closures, or `None`
/// when nothing is retained.
fn owned_retain_ctx(
    retain: Option<([u8; 16], &RetainedPackChunks)>,
) -> Option<([u8; 16], RetainedPackChunks)> {
    if let Some((pack_id, retained)) = retain
        && retained.remaining_bytes() > 0
    {
        Some((pack_id, retained.clone()))
    } else {
        None
    }
}

/// Pure per-frame body of `scan_long_needle_unified_wave` Case 4: finds the single-chunk matches
/// in `decoded`, retains matched single chunks while the retain budget lasts, and copies the
/// multi-chunk slices.
#[allow(clippy::too_many_arguments)]
fn scan_long_needle_unified_frame(
    toc_chunks: &[ChunkLoc],
    single_bits: &[u64],
    multi_bits: &[u64],
    m: &mut NeedleMatcher,
    single_spans: &mut Vec<(u32, usize, usize)>,
    decoded: &[u8],
    cids: &[u32],
    retain_ctx: Option<&([u8; 16], RetainedPackChunks)>,
) -> Result<Option<UnifiedLongNeedleFrameHits>, FormatError> {
    single_spans.clear();
    let mut multi_fetched: Vec<(u32, Bytes)> = Vec::new();
    for &cid in cids {
        let loc = toc_chunks.get(cid as usize).ok_or(FormatError::Corrupt {
            reason: "chunk slice out of decoded frame bounds",
        })?;
        let start = loc.offset_in_frame as usize;
        let end = start
            .checked_add(loc.raw_len as usize)
            .ok_or(FormatError::Corrupt {
                reason: "chunk slice out of decoded frame bounds",
            })?;
        if end > decoded.len() {
            return Err(FormatError::Corrupt {
                reason: "chunk slice out of decoded frame bounds",
            });
        }
        if bitset_get(single_bits, cid as usize) {
            single_spans.push((cid, start, end));
        }
        if bitset_get(multi_bits, cid as usize) {
            multi_fetched.push((cid, Bytes::copy_from_slice(&decoded[start..end])));
        }
    }

    let mut matched_single = Vec::new();
    if !single_spans.is_empty() {
        m.scan_frame_chunks(decoded, single_spans, &mut matched_single);
        if !matched_single.is_empty()
            && let Some((pack_id, retained_owned)) = retain_ctx
            && retained_owned.remaining_bytes() > 0
        {
            let mut kept = ReservedFrameChunks::new(retained_owned);
            for &cid in &matched_single {
                if retained_owned.remaining_bytes() == 0 {
                    break;
                }
                let loc = toc_chunks.get(cid as usize).ok_or(FormatError::Corrupt {
                    reason: "chunk_id out of bounds in unified long-needle wave",
                })?;
                let start = loc.offset_in_frame as usize;
                let end = start
                    .checked_add(loc.raw_len as usize)
                    .ok_or(FormatError::Corrupt {
                        reason: "chunk slice out of decoded frame bounds",
                    })?;
                let slice = decoded.get(start..end).ok_or(FormatError::Corrupt {
                    reason: "chunk slice out of decoded frame bounds",
                })?;
                let _ = kept.try_push(cid, slice);
            }
            kept.commit(*pack_id);
        }
    }

    if matched_single.is_empty() && multi_fetched.is_empty() {
        Ok(None)
    } else {
        Ok(Some((matched_single, multi_fetched)))
    }
}

/// Pure post-frame reducer of `scan_long_needle_unified_wave`: merges the per-frame hits into the
/// matched single-chunk bitset and the fetched multi-chunk map.
fn collect_unified_long_needle_wave(
    frame_results: Vec<UnifiedLongNeedleFrameHits>,
    bitset_words: usize,
    multi_cids_len: usize,
) -> UnifiedLongNeedleWave {
    let mut matched_bits = vec![0u64; bitset_words];
    let mut any_matched = false;
    let mut fetched = HashMap::with_capacity(multi_cids_len);
    for (matched_single, multi_fetched) in frame_results {
        for cid in matched_single {
            bitset_set(&mut matched_bits, cid as usize);
            any_matched = true;
        }
        for (cid, bytes) in multi_fetched {
            fetched.insert(cid, bytes);
        }
    }
    UnifiedLongNeedleWave {
        matched_single_bits: matched_bits,
        any_single_matched: any_matched,
        fetched_multi: fetched,
    }
}

/// Post-fetch half of `scan_long_needle_unified_wave` Case 4 over already-fetched frames
/// (`fetched_frames[i]` belongs to `frame_groups[i]`). Performs no I/O.
#[allow(clippy::too_many_arguments)]
fn scan_long_needle_unified_fetched_frames(
    pack: &ChunkPackReader,
    frame_groups: Vec<(u32, Vec<u32>)>,
    fetched_frames: Vec<Bytes>,
    dict: Option<Arc<PackDecoderDict>>,
    plan: LongNeedleUnifiedPlan,
    multi_needed_bits: &[u64],
    bitset_words: usize,
    needle: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    retain: Option<([u8; 16], &RetainedPackChunks)>,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<UnifiedLongNeedleWave, FormatError> {
    let toc_arc = Arc::clone(pack.toc_arc());
    let retain_ctx = owned_retain_ctx(retain);
    let single_bits_arc: Arc<[u64]> = Arc::from(plan.surviving_single_bits);
    let multi_bits_arc: Arc<[u64]> = Arc::from(multi_needed_bits);
    let needle_owned: Arc<[u8]> = Arc::from(needle);

    let frame_results = pack.scan_fetched_frames_parallel_static_cancellable(
        frame_groups,
        fetched_frames,
        dict,
        read_threads,
        cancel,
        move || {
            Ok((
                NeedleMatcher::new(&needle_owned, case_insensitive),
                Vec::<(u32, usize, usize)>::new(),
            ))
        },
        move |(m, single_spans), _fid, decoded, cids| {
            scan_long_needle_unified_frame(
                &toc_arc.chunks,
                &single_bits_arc,
                &multi_bits_arc,
                m,
                single_spans,
                decoded,
                cids,
                retain_ctx.as_ref(),
            )
        },
    )?;

    Ok(collect_unified_long_needle_wave(
        frame_results,
        bitset_words,
        plan.multi_cids_len,
    ))
}

#[inline]
fn retain_matched_long_needle_chunks(
    retain: Option<([u8; 16], &RetainedPackChunks)>,
    pack_idx: u16,
    chunks: impl Iterator<Item = (u16, u32)>,
    fetched: &HashMap<u32, Bytes>,
) {
    if let Some((pack_id, retained)) = retain
        && retained.remaining_bytes() > 0
    {
        for (p, cid) in chunks {
            if p == pack_idx
                && let Some(bytes) = fetched.get(&cid)
            {
                let _ = retained.insert_if_fits(pack_id, cid, bytes.clone());
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn search_long_needle_rows(
    pack: &ChunkPackReader,
    row_refs: &[PayloadRefRow],
    pack_idx: u16,
    pack_chunk_count: usize,
    needle: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    matcher: &mut NeedleMatcher,
    chunk_rows: &[usize],
    results: &mut Bitmap,
    retain: Option<([u8; 16], &RetainedPackChunks)>,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<(), FormatError> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FormatError::Cancelled);
    }

    // Step L1: Split active rows into single-pack-chunk rows vs. multi-chunk rows.
    let bitset_words = pack_chunk_count.div_ceil(64);
    let mut single_needed_bits = vec![0u64; bitset_words];
    let mut any_single = false;
    let mut single_rows: Vec<(usize, u32)> = Vec::new();
    let mut multi_rows: Vec<usize> = Vec::new();

    for &row_idx in chunk_rows {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        let PayloadRefRow::Chunks(refs) = &row_refs[row_idx] else {
            continue;
        };
        if refs.len() == 1 {
            let (p, cid) = refs[0];
            if p == pack_idx {
                bitset_set(&mut single_needed_bits, cid as usize);
                any_single = true;
                single_rows.push((row_idx, cid));
            }
        } else if refs.iter().any(|&(p, _)| p == pack_idx) {
            multi_rows.push(row_idx);
        }
    }

    // Step L2: Metadata-only PB02 posting pruning (at most 1 coalesced bucket wave).
    let (surviving_single_cids, disjoint_probe) = prepare_long_needle_posting_pruning(
        pack,
        any_single,
        &single_needed_bits,
        !multi_rows.is_empty(),
        pack_chunk_count,
        needle,
        case_insensitive,
    )?;

    if let Some(ref disjoint_probe) = disjoint_probe {
        let ts = pack.trigram_section_cached()?;
        let toc_chunks = &pack.toc().chunks;
        let mut kept = Vec::with_capacity(multi_rows.len());
        for &row_idx in &multi_rows {
            let PayloadRefRow::Chunks(refs) = &row_refs[row_idx] else {
                continue;
            };
            let survive = if refs.iter().all(|&(p, _)| p == pack_idx) {
                multi_chunk_row_survives_disjoint_postings(
                    ts,
                    disjoint_probe,
                    toc_chunks,
                    refs.iter().map(|&(_, cid)| cid),
                )?
            } else {
                true
            };
            if survive {
                kept.push(row_idx);
            }
        }
        multi_rows = kept;
    }

    multi_rows = prefilter_long_multi_rows_with_short_window(
        pack,
        multi_rows,
        pack_idx,
        pack_chunk_count,
        bitset_words,
        needle,
        case_insensitive,
        read_threads,
        cancel,
        |row_idx| match &row_refs[row_idx] {
            PayloadRefRow::Chunks(refs) => refs.iter().copied(),
            _ => [].iter().copied(),
        },
    )?;

    let mut multi_needed_bits = if multi_rows.is_empty() {
        Vec::new()
    } else {
        vec![0u64; bitset_words]
    };
    let mut any_multi_needed = false;
    for &row_idx in &multi_rows {
        if let PayloadRefRow::Chunks(refs) = &row_refs[row_idx] {
            for &(p, cid) in refs {
                if p == pack_idx {
                    bitset_set(&mut multi_needed_bits, cid as usize);
                    any_multi_needed = true;
                }
            }
        }
    }

    // Step L3: Strictly single-wave frame I/O (0 waves if pruned, 1 wave otherwise).
    let wave = scan_long_needle_unified_wave(
        pack,
        &surviving_single_cids,
        &multi_needed_bits,
        any_multi_needed,
        bitset_words,
        needle,
        case_insensitive,
        read_threads,
        retain,
        cancel,
    )?;

    if wave.any_single_matched {
        for (row_idx, cid) in single_rows {
            if bitset_get(&wave.matched_single_bits, cid as usize) {
                let _ = results.set(row_idx, true);
            }
        }
    }

    if wave.fetched_multi.is_empty() {
        return Ok(());
    }
    let fetched = wave.fetched_multi;

    let mut seq_cache: HashMap<&[(u16, u32)], bool> = HashMap::new();
    let mut scratch_buf = Vec::new();

    for row_idx in multi_rows {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        let PayloadRefRow::Chunks(refs) = &row_refs[row_idx] else {
            continue;
        };
        let key = refs.as_slice();
        if let Some(&cached) = seq_cache.get(&key) {
            if cached {
                let _ = results.set(row_idx, true);
            }
            continue;
        }

        let hit = match_long_needle_chunk_iter(
            refs.iter().copied(),
            pack_idx,
            &fetched,
            matcher,
            &mut scratch_buf,
        )?;

        seq_cache.insert(key, hit);
        if hit {
            let _ = results.set(row_idx, true);
            retain_matched_long_needle_chunks(retain, pack_idx, refs.iter().copied(), &fetched);
        }
    }

    Ok(())
}

fn trim_leading_utf8_continuations(bytes: &[u8]) -> &[u8] {
    let mut start = 0usize;
    while start < bytes.len() && (bytes[start] & 0xC0) == 0x80 {
        start += 1;
    }
    &bytes[start..]
}

fn trim_trailing_incomplete_utf8(bytes: &[u8]) -> &[u8] {
    let len = bytes.len();
    if len == 0 {
        return bytes;
    }
    let mut cont = 0usize;
    while cont < 3 && cont < len && (bytes[len - 1 - cont] & 0xC0) == 0x80 {
        cont += 1;
    }
    if cont == len {
        return bytes;
    }
    let lead_idx = len - 1 - cont;
    let lead = bytes[lead_idx];
    let expected_len = if lead < 0x80 {
        1
    } else if matches!(lead, 0xC2..=0xDF) {
        2
    } else if matches!(lead, 0xE0..=0xEF) {
        3
    } else if matches!(lead, 0xF0..=0xF4) {
        4
    } else {
        return bytes;
    };
    if cont + 1 < expected_len {
        &bytes[..lead_idx]
    } else {
        bytes
    }
}

/// Extracts ASCII-lowercased canonical 24-bit trigram keys from `bytes`, appending to `out`.
///
/// When `ascii_only` is `true` (used for `ILIKE` query pruning), only trigrams whose three bytes
/// are all `< 128` are emitted so multi-byte UTF-8 case folding never produces false negatives.
fn extract_trigram_keys(bytes: &[u8], ascii_only: bool, out: &mut Vec<u32>) {
    if bytes.len() < 3 {
        return;
    }
    let mut lowered = Vec::new();
    ascii_lowercase_into(bytes, &mut lowered);
    out.reserve(lowered.len() - 2);
    for w in lowered.windows(3) {
        let (b0, b1, b2) = (w[0], w[1], w[2]);
        if !ascii_only || (b0 < 128 && b1 < 128 && b2 < 128) {
            out.push(trigram_key_u24(b0, b1, b2));
        }
    }
}

/// Soundly extracts exact and disjunctive trigram probes for `ILIKE` pruning.
///
/// - If `needle.is_ascii()`, extracts all lowercased trigrams into `exact`.
/// - If `!needle.is_ascii()`, extracts exact trigrams for safe ASCII + caseless Unicode runs and
///   disjunctive 2..=6-way `TrigramAlt` probes for closed 2-byte UTF-8 cased scripts.
pub(crate) fn extract_ilike_trigram_probes(needle: &[u8]) -> NeedleTrigramProbes {
    if needle.is_ascii() {
        let mut exact = Vec::new();
        extract_trigram_keys(needle, true, &mut exact);
        exact.sort_unstable();
        exact.dedup();
        return NeedleTrigramProbes {
            exact,
            disjunctive: Vec::new(),
        };
    }
    extract_unicode_ilike_trigram_probes_in_slice(needle, 0, needle.len())
}

fn extract_unicode_ilike_trigram_probes_in_slice(
    full: &[u8],
    start: usize,
    end: usize,
) -> NeedleTrigramProbes {
    let end = end.min(full.len());
    let start = start.min(end);
    let mut exact = Vec::new();
    let mut disjunctive = Vec::new();

    if let Ok(s) = std::str::from_utf8(full) {
        walk_unicode_ilike_safe_runs(s, start, end, 1, |alts| match alts.len() {
            1 => exact.push(alts[0]),
            2..=6 => disjunctive.push(TrigramAlt::from_sorted_slice(alts)),
            _ => {}
        });
    } else {
        let safe = build_safe_ilike_byte_mask(full);
        let mut i = start;
        while i < end {
            while i < end && !safe[i] {
                i += 1;
            }
            let run_start = i;
            while i < end && safe[i] {
                i += 1;
            }
            if i - run_start >= 3 {
                extract_trigram_keys(&full[run_start..i], false, &mut exact);
            }
        }
    }

    exact.sort_unstable();
    exact.dedup();
    disjunctive.sort_unstable_by_key(|a| (a.len, a.keys));
    disjunctive.dedup();
    NeedleTrigramProbes { exact, disjunctive }
}

#[inline]
fn is_safe_ilike_ascii_byte(b: u8) -> bool {
    b < 0x80 && !matches!(b, b'k' | b'K' | b's' | b'S')
}

#[inline]
pub(crate) fn extract_needle_trigram_probes(
    needle: &[u8],
    case_insensitive: bool,
) -> NeedleTrigramProbes {
    if case_insensitive {
        extract_ilike_trigram_probes(needle)
    } else {
        let mut exact = Vec::new();
        extract_trigram_keys(needle, false, &mut exact);
        exact.sort_unstable();
        exact.dedup();
        NeedleTrigramProbes {
            exact,
            disjunctive: Vec::new(),
        }
    }
}

fn max_unicode_haystack_match_bytes(nl: &[u8]) -> usize {
    let mut total = nl.len();
    for &b in nl {
        if matches!(b, b'k' | b'K') {
            total = total.saturating_add(2);
        } else if (0xC2..=0xDF).contains(&b) {
            total = total.saturating_add(1);
        }
    }
    total
}

/// Conservative upper bound on the UTF-8 byte length of any haystack substring that can match
/// `needle` under `case_insensitive` (`ILIKE` folds `U+212A` `K` -> `k` (+2 B) and `U+017F` `ſ`
/// -> `s` (+1 B) for ASCII needles).
fn max_haystack_match_bytes(needle: &[u8], case_insensitive: bool) -> usize {
    if !case_insensitive {
        return needle.len();
    }
    if needle.is_ascii() {
        let mut extra = 0usize;
        for &b in needle {
            match b {
                b'k' | b'K' => extra = extra.saturating_add(2),
                b's' | b'S' => extra = extra.saturating_add(1),
                _ => {}
            }
        }
        needle.len().saturating_add(extra)
    } else {
        let mut uni_lower = String::new();
        let nl: &[u8] = if let Ok(s) = std::str::from_utf8(needle) {
            unicode_lowercase_context_free_into(s, &mut uni_lower);
            uni_lower.as_bytes()
        } else {
            needle
        };
        max_unicode_haystack_match_bytes(nl)
    }
}

fn is_valid_unicode_split(nl_str: &str, k: usize) -> bool {
    k >= 3
        && k <= nl_str.len().saturating_sub(3)
        && nl_str.is_char_boundary(k)
        && !nl_str.as_bytes()[k..].starts_with(&[0xCC, 0x87])
}

fn snap_unicode_split(nl_str: &str, target: usize) -> Option<usize> {
    let max_k = nl_str.len().checked_sub(3)?;
    if 3 > max_k {
        return None;
    }
    for delta in 0..=nl_str.len() {
        if let Some(hi) = target.checked_add(delta)
            && (3..=max_k).contains(&hi)
            && is_valid_unicode_split(nl_str, hi)
        {
            return Some(hi);
        }
        if delta > 0
            && let Some(lo) = target.checked_sub(delta)
            && (3..=max_k).contains(&lo)
            && is_valid_unicode_split(nl_str, lo)
        {
            return Some(lo);
        }
    }
    None
}

fn pack_rejects_boundary_pigeonhole_byte_splits(
    tail_bloom: &TrigramBloom,
    head_bloom: &TrigramBloom,
    needle: &[u8],
    case_insensitive: bool,
) -> bool {
    if needle.len() < 5 || max_haystack_match_bytes(needle, case_insensitive) > MAX_EDGE_NEEDLE_LEN
    {
        return false;
    }
    let split_rejects = |prefix: &[u8], suffix: &[u8]| -> bool {
        let p = extract_needle_trigram_probes(prefix, case_insensitive);
        let s = extract_needle_trigram_probes(suffix, case_insensitive);
        !p.is_empty() && !s.is_empty() && !p.may_match(tail_bloom) && !s.may_match(head_bloom)
    };
    let n = needle.len();
    if n == 5 {
        if case_insensitive && matches!(needle[2], b'k' | b'K' | b's' | b'S') {
            return false;
        }
        return split_rejects(&needle[..3], &needle[2..]);
    }
    let (splits, len): ([usize; 3], usize) = match n {
        6 => ([3, 0, 0], 1),
        7 => ([3, 4, 0], 2),
        8 => ([4, 3, 5], 3),
        _ => ([n / 2, n / 3, (2 * n) / 3], 3),
    };
    for &k in &splits[..len] {
        if split_rejects(&needle[..k], &needle[k..]) {
            return true;
        }
    }
    false
}

fn pack_rejects_boundary_pigeonhole_pair(
    tail_bloom: &TrigramBloom,
    head_bloom: &TrigramBloom,
    needle: &[u8],
    case_insensitive: bool,
) -> bool {
    if !case_insensitive || needle.is_ascii() {
        return pack_rejects_boundary_pigeonhole_byte_splits(
            tail_bloom,
            head_bloom,
            needle,
            case_insensitive,
        );
    }

    if needle.len() > MAX_EDGE_NEEDLE_LEN {
        return false;
    }
    let Ok(s) = std::str::from_utf8(needle) else {
        return pack_rejects_boundary_pigeonhole_byte_splits(
            tail_bloom,
            head_bloom,
            needle,
            case_insensitive,
        );
    };

    let mut uni_lower = String::new();
    unicode_lowercase_context_free_into(s, &mut uni_lower);
    let nl = uni_lower.as_bytes();
    let nl_str = uni_lower.as_str();
    if nl.len() < 5 || max_unicode_haystack_match_bytes(nl) > MAX_EDGE_NEEDLE_LEN {
        return false;
    }
    let unicode_split_rejects = |prefix_end: usize, suffix_start: usize| -> bool {
        let p = extract_unicode_ilike_trigram_probes_in_slice(nl, 0, prefix_end);
        let s = extract_unicode_ilike_trigram_probes_in_slice(nl, suffix_start, nl.len());
        !p.is_empty() && !s.is_empty() && !p.may_match(tail_bloom) && !s.may_match(head_bloom)
    };
    if nl.len() == 5 {
        return nl[2] < 0x80
            && !matches!(nl[2], b'k' | b'K' | b's' | b'S' | b'i' | b'I')
            && unicode_split_rejects(3, 2);
    }
    let (targets, t_len): ([usize; 3], usize) = if nl.len() >= 9 {
        ([nl.len() / 2, nl.len() / 3, (2 * nl.len()) / 3], 3)
    } else {
        ([nl.len() / 2, 0, 0], 1)
    };
    let mut seen = [0usize; 3];
    let mut seen_len = 0usize;
    for &target in &targets[..t_len] {
        let Some(k) = snap_unicode_split(nl_str, target) else {
            continue;
        };
        if seen[..seen_len].contains(&k) {
            continue;
        }
        seen[seen_len] = k;
        seen_len += 1;
        if unicode_split_rejects(k, k) {
            return true;
        }
    }
    false
}

pub(crate) fn pack_rejects_boundary_pigeonhole(
    edge_blooms: Option<&(TrigramBloom, TrigramBloom)>,
    needle: &[u8],
    case_insensitive: bool,
) -> bool {
    let Some((tail_bloom, head_bloom)) = edge_blooms else {
        return false;
    };
    pack_rejects_boundary_pigeonhole_pair(tail_bloom, head_bloom, needle, case_insensitive)
}

#[inline]
fn byte_expand_cost(b: u8, case_insensitive: bool) -> usize {
    if !case_insensitive {
        1
    } else if matches!(b, b'k' | b'K') {
        3
    } else if matches!(b, b's' | b'S') {
        2
    } else {
        1
    }
}

fn split_short_needle_windows<'a>(needle: &'a [u8], case_insensitive: bool) -> Vec<&'a [u8]> {
    const MAX_WINDOWS: usize = 15;
    if !case_insensitive || needle.is_ascii() {
        let mut out: Vec<&'a [u8]> = Vec::new();
        let mut start = 0usize;
        let mut last_covered_end = 0usize;
        while start < needle.len() && out.len() < MAX_WINDOWS {
            let mut end = start;
            let mut cost = 0usize;
            while end < needle.len() && end - start < MAX_EDGE_NEEDLE_LEN {
                let c = byte_expand_cost(needle[end], case_insensitive);
                if cost + c > MAX_EDGE_NEEDLE_LEN {
                    break;
                }
                cost += c;
                end += 1;
            }
            if end - start >= 5 {
                out.push(&needle[start..end]);
                last_covered_end = end;
            }
            if end == start {
                start += 1;
            } else {
                start = end;
            }
        }
        if last_covered_end < needle.len() {
            let mut tail_start = needle.len();
            let mut cost = 0usize;
            while tail_start > 0 && needle.len() - tail_start < MAX_EDGE_NEEDLE_LEN {
                let c = byte_expand_cost(needle[tail_start - 1], case_insensitive);
                if cost + c > MAX_EDGE_NEEDLE_LEN {
                    break;
                }
                cost += c;
                tail_start -= 1;
            }
            let tail = &needle[tail_start..];
            if tail.len() >= 5 && out.last().copied() != Some(tail) {
                out.push(tail);
            }
        }
        return out;
    }

    let Ok(s) = std::str::from_utf8(needle) else {
        return Vec::new();
    };
    let mut spans: Vec<(usize, usize, usize, bool)> = Vec::new();
    let mut tmp = String::new();
    for (start, ch) in s.char_indices() {
        let end = start + ch.len_utf8();
        unicode_lowercase_context_free_into(&s[start..end], &mut tmp);
        let expand_cost = max_unicode_haystack_match_bytes(tmp.as_bytes()).max(end - start);
        spans.push((start, end, expand_cost, ch == '\u{0307}'));
    }

    let push_window =
        |out: &mut Vec<&'a [u8]>, w_start: usize, mut w_end: usize| -> Option<usize> {
            let mut w = &needle[w_start..w_end];
            if w.is_ascii()
                && matches!(w.last(), Some(b'i' | b'I'))
                && (w_end == needle.len() || needle[w_end..].starts_with(&[0xCC, 0x87]))
            {
                w_end -= 1;
                w = &needle[w_start..w_end];
            }
            while w.len() >= 5 && max_haystack_match_bytes(w, true) > MAX_EDGE_NEEDLE_LEN {
                let Ok(ws) = std::str::from_utf8(w) else {
                    return None;
                };
                let (last_idx, _) = ws.char_indices().next_back()?;
                w_end = w_start + last_idx;
                w = &needle[w_start..w_end];
            }
            if w.len() >= 5 && max_haystack_match_bytes(w, true) <= MAX_EDGE_NEEDLE_LEN {
                if out.last().copied() != Some(w) {
                    out.push(w);
                }
                Some(w_end)
            } else {
                None
            }
        };

    let mut out: Vec<&'a [u8]> = Vec::new();
    let mut start_idx = 0usize;
    let mut last_covered_end = 0usize;
    while start_idx < spans.len() && out.len() < MAX_WINDOWS {
        let mut end_idx = start_idx;
        let mut raw_len = 0usize;
        let mut expand_cost = 0usize;
        while end_idx < spans.len() {
            let (c_start, c_end, c_cost, _) = spans[end_idx];
            let ch_len = c_end - c_start;
            if raw_len + ch_len > MAX_EDGE_NEEDLE_LEN || expand_cost + c_cost > MAX_EDGE_NEEDLE_LEN
            {
                break;
            }
            raw_len += ch_len;
            expand_cost += c_cost;
            end_idx += 1;
        }
        if end_idx == start_idx {
            start_idx += 1;
            continue;
        }
        if end_idx < spans.len() && spans[end_idx].3 && end_idx > start_idx + 1 {
            end_idx -= 1;
        }
        let w_start = spans[start_idx].0;
        let w_end = spans[end_idx - 1].1;
        if let Some(pushed_end) = push_window(&mut out, w_start, w_end) {
            last_covered_end = pushed_end;
        }
        start_idx = end_idx;
    }

    if last_covered_end < needle.len() {
        let mut tail_start_idx = spans.len();
        let mut raw_len = 0usize;
        let mut expand_cost = 0usize;
        while tail_start_idx > 0 {
            let (c_start, c_end, c_cost, _) = spans[tail_start_idx - 1];
            let ch_len = c_end - c_start;
            if raw_len + ch_len > MAX_EDGE_NEEDLE_LEN || expand_cost + c_cost > MAX_EDGE_NEEDLE_LEN
            {
                break;
            }
            raw_len += ch_len;
            expand_cost += c_cost;
            tail_start_idx -= 1;
        }
        if tail_start_idx < spans.len()
            && spans[tail_start_idx].3
            && tail_start_idx > 0
            && tail_start_idx + 1 < spans.len()
            && needle.len() - spans[tail_start_idx + 1].0 >= 5
        {
            tail_start_idx += 1;
        }
        if tail_start_idx < spans.len() {
            let _ = push_window(&mut out, spans[tail_start_idx].0, needle.len());
        }
    }

    out
}

#[inline]
fn window_pair_rank_sum(w: &[u8]) -> u16 {
    let mut min1 = u16::MAX;
    let mut min2 = u16::MAX;
    for &b in w {
        let r = if b < 0x80 {
            u16::from(ASCII_BYTE_FREQ_RANK[b.to_ascii_lowercase() as usize])
        } else {
            u16::from(masked_byte_freq_rank(b, 0))
        };
        if r < min1 {
            min2 = min1;
            min1 = r;
        } else if r < min2 {
            min2 = r;
        }
    }
    min1.saturating_add(min2)
}

fn trigram_top3_rank_u32(probes: &NeedleTrigramProbes) -> u32 {
    let mut ranks: Vec<u16> = probes.exact.iter().map(|&k| key_rank_sum(k)).collect();
    ranks.sort_unstable();
    let mut sum = 0u32;
    for i in 0..3 {
        sum += u32::from(ranks.get(i).copied().unwrap_or(u16::MAX));
    }
    sum
}

fn select_best_short_window<'a>(
    pack: &ChunkPackReader,
    needle: &'a [u8],
    case_insensitive: bool,
) -> Result<Option<&'a [u8]>, FormatError> {
    let has_candidate = split_short_needle_windows(needle, case_insensitive)
        .into_iter()
        .any(|w| {
            w.len() >= 5 && max_haystack_match_bytes(w, case_insensitive) <= MAX_EDGE_NEEDLE_LEN
        });
    if !has_candidate {
        return Ok(None);
    }

    let ts = if pack.toc().postscript.trigram_len > 0 {
        Some(pack.trigram_section_cached()?)
    } else {
        None
    };
    Ok(select_best_short_window_with_trigram(
        ts,
        needle,
        case_insensitive,
    ))
}

/// Picks the best `>= 5 B` window of `needle` given the loaded trigram section (`None` when the
/// pack has no trigram section). Performs no I/O.
fn select_best_short_window_with_trigram<'a>(
    ts: Option<&TrigramSectionData>,
    needle: &'a [u8],
    case_insensitive: bool,
) -> Option<&'a [u8]> {
    let candidates: Vec<&'a [u8]> = split_short_needle_windows(needle, case_insensitive)
        .into_iter()
        .filter(|w| {
            w.len() >= 5 && max_haystack_match_bytes(w, case_insensitive) <= MAX_EDGE_NEEDLE_LEN
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }

    if let Some(ts) = ts {
        let edge_blooms = ts.edge_blooms.as_ref();
        let mut best = None;
        for &w in &candidates {
            let probes = extract_needle_trigram_probes(w, case_insensitive);
            let bloom_rejected = pack_bloom_rejects_probes(ts, &probes);
            let boundary_rejected =
                pack_rejects_boundary_pigeonhole(edge_blooms, w, case_insensitive);
            if bloom_rejected && boundary_rejected {
                return Some(w);
            }
            let key = (
                !bloom_rejected,
                !boundary_rejected,
                probes.is_empty(),
                trigram_top3_rank_u32(&probes),
                window_pair_rank_sum(w),
                usize::MAX - w.len(),
            );
            if best.is_none_or(|(best_key, _)| key < best_key) {
                best = Some((key, w));
            }
        }
        best.map(|(_, w)| w)
    } else {
        candidates.into_iter().min_by_key(|&w| {
            let probes = extract_needle_trigram_probes(w, case_insensitive);
            (
                trigram_top3_rank_u32(&probes),
                window_pair_rank_sum(w),
                usize::MAX - w.len(),
            )
        })
    }
}

fn row_has_tiny_interior_chunk(
    refs: impl Iterator<Item = (u16, u32)>,
    pack_idx: u16,
    toc_chunks: &[ChunkLoc],
    min_len: usize,
) -> bool {
    let mut run_len = 0usize;
    let mut prev_was_tiny = false;
    for (p, cid) in refs {
        if p == pack_idx {
            if run_len >= 2 && prev_was_tiny {
                return true;
            }
            let len = toc_chunks
                .get(cid as usize)
                .map_or(0, |l| l.raw_len as usize);
            prev_was_tiny = run_len >= 1 && len < min_len;
            run_len += 1;
        } else {
            run_len = 0;
            prev_was_tiny = false;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn prefilter_long_multi_rows_with_short_window<R, I>(
    pack: &ChunkPackReader,
    multi_rows: Vec<R>,
    pack_idx: u16,
    pack_chunk_count: usize,
    bitset_words: usize,
    needle: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    cancel: Option<&Arc<dyn CancelFlag>>,
    row_refs_iter: impl Fn(R) -> I,
) -> Result<Vec<R>, FormatError>
where
    R: Copy,
    I: Iterator<Item = (u16, u32)>,
{
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FormatError::Cancelled);
    }
    if !pack.supports_parallel_local_reads()
        || multi_rows.is_empty()
        || pack.postscript().edge_table_len == 0
    {
        return Ok(multi_rows);
    }
    let Some(window) = select_best_short_window(pack, needle, case_insensitive)? else {
        return Ok(multi_rows);
    };

    let toc_chunks = &pack.toc().chunks;
    let window_min_len = max_haystack_match_bytes(window, case_insensitive);
    let mut prefilter_rows = Vec::new();
    let mut bypass_rows = Vec::new();
    for row in multi_rows {
        if row_has_tiny_interior_chunk(row_refs_iter(row), pack_idx, toc_chunks, window_min_len) {
            bypass_rows.push(row);
        } else {
            prefilter_rows.push(row);
        }
    }
    if prefilter_rows.is_empty() {
        return Ok(bypass_rows);
    }

    let skip_w_boundary = pack.toc().postscript.trigram_len > 0 && {
        let ts = pack.trigram_section_cached()?;
        pack_rejects_boundary_pigeonhole(ts.edge_blooms.as_ref(), window, case_insensitive)
    };

    let mut pref_needed_bits = vec![0u64; bitset_words];
    for &row in &prefilter_rows {
        for (p, cid) in row_refs_iter(row) {
            if p == pack_idx {
                bitset_set(&mut pref_needed_bits, cid as usize);
            }
        }
    }
    let pref_cids = filter_needed_bits_by_trigram(
        pack,
        &pref_needed_bits,
        pack_chunk_count,
        window,
        case_insensitive,
    )?;
    let (matched_bits, any_matched) = if pref_cids.is_empty() {
        (Vec::new(), false)
    } else {
        scan_short_needle_step_a(
            pack,
            &pref_cids,
            bitset_words,
            window,
            case_insensitive,
            read_threads,
            None,
            cancel,
            |_| SameFrameSiblings::empty(),
        )?
    };

    let mut surviving_multi = Vec::new();
    let mut rem_pref_rows = Vec::new();
    for row in prefilter_rows {
        if any_matched
            && row_refs_iter(row)
                .any(|(p, cid)| p == pack_idx && bitset_get(&matched_bits, cid as usize))
        {
            surviving_multi.push(row);
        } else if !skip_w_boundary {
            rem_pref_rows.push(row);
        }
    }

    if !skip_w_boundary && !rem_pref_rows.is_empty() {
        let boundary_filter = match build_boundary_pair_filter(pack, window, case_insensitive)? {
            Some(BoundaryPairFilter::RejectAll) => {
                surviving_multi.extend(bypass_rows);
                return Ok(surviving_multi);
            }
            other => other,
        };
        let mut distinct_pairs: HashSet<(u32, u32), BuildHasherDefault<FastPairHasher>> =
            HashSet::default();
        for &row in &rem_pref_rows {
            let mut prev_cid: Option<u32> = None;
            for (p, cid) in row_refs_iter(row) {
                if p == pack_idx {
                    if let Some(left) = prev_cid
                        && boundary_filter
                            .as_ref()
                            .is_none_or(|bf| bf.pair_may_match(left, cid, toc_chunks))
                    {
                        distinct_pairs.insert((left, cid));
                    }
                    prev_cid = Some(cid);
                } else {
                    prev_cid = None;
                }
            }
        }
        if !distinct_pairs.is_empty() {
            let matched_pairs = match_edge_pairs_for_window(
                pack,
                distinct_pairs.into_iter().collect(),
                window,
                case_insensitive,
                read_threads,
                cancel,
            )?;
            if !matched_pairs.is_empty() {
                for row in rem_pref_rows {
                    let mut prev_cid: Option<u32> = None;
                    let mut pair_hit = false;
                    for (p, cid) in row_refs_iter(row) {
                        if p == pack_idx {
                            if let Some(left) = prev_cid
                                && matched_pairs.contains(&(left, cid))
                            {
                                pair_hit = true;
                                break;
                            }
                            prev_cid = Some(cid);
                        } else {
                            prev_cid = None;
                        }
                    }
                    if pair_hit {
                        surviving_multi.push(row);
                    }
                }
            }
        }
    }

    surviving_multi.extend(bypass_rows);
    Ok(surviving_multi)
}

#[inline]
pub(crate) fn postscript_can_short_circuit_needle(
    ps: &PackPostscript,
    needle: &[u8],
    case_insensitive: bool,
) -> bool {
    if ps.trigram_len == 0 {
        return false;
    }
    if needle.len() < 3 {
        return false;
    }
    if ps.edge_table_len > 0 {
        if needle.len() < 5 {
            return false;
        }
        if max_haystack_match_bytes(needle, case_insensitive) > MAX_EDGE_NEEDLE_LEN {
            return split_short_needle_windows(needle, case_insensitive)
                .into_iter()
                .any(|w| !extract_needle_trigram_probes(w, case_insensitive).is_empty());
        }
    }
    true
}

#[inline]
pub(crate) fn pack_bloom_rejects_probes(
    ts: &TrigramSectionData,
    probes: &NeedleTrigramProbes,
) -> bool {
    if !ts.unindexed_frames.is_empty() || probes.is_empty() {
        return false;
    }
    let Some(ref bloom) = ts.pack_bloom else {
        return false;
    };
    !probes.may_match(bloom)
}

fn trigram_section_short_circuits_all_short(
    ps: &PackPostscript,
    ts: &TrigramSectionData,
    needle: &[u8],
    case_insensitive: bool,
) -> bool {
    if !ts.unindexed_frames.is_empty() {
        return false;
    }
    if ps.edge_table_len > 0
        && !pack_rejects_boundary_pigeonhole(ts.edge_blooms.as_ref(), needle, case_insensitive)
    {
        return false;
    }

    let probes = extract_needle_trigram_probes(needle, case_insensitive);
    pack_bloom_rejects_probes(ts, &probes)
}

fn trigram_section_short_circuits_all(
    ps: &PackPostscript,
    ts: &TrigramSectionData,
    needle: &[u8],
    case_insensitive: bool,
) -> bool {
    if ps.edge_table_len == 0
        || max_haystack_match_bytes(needle, case_insensitive) <= MAX_EDGE_NEEDLE_LEN
    {
        return trigram_section_short_circuits_all_short(ps, ts, needle, case_insensitive);
    }

    split_short_needle_windows(needle, case_insensitive)
        .into_iter()
        .any(|w| trigram_section_short_circuits_all_short(ps, ts, w, case_insensitive))
}

fn pack_hint_short_circuits_all_short(
    bloom: &TrigramBloom,
    has_edges: bool,
    needle: &[u8],
    case_insensitive: bool,
) -> bool {
    if has_edges && !pack_rejects_boundary_pigeonhole_pair(bloom, bloom, needle, case_insensitive) {
        return false;
    }
    let probes = extract_needle_trigram_probes(needle, case_insensitive);
    !probes.is_empty() && !probes.may_match(bloom)
}

/// Returns `true` iff the compact pack trigram filter in `hint` mathematically proves that
/// NO chunk (and no cross-chunk boundary when `hint.has_edges`) in the pack can contain
/// `needle`. Zero false negatives.
pub(crate) fn pack_hint_short_circuits_all(
    hint: &crate::format::ExternalPackHint,
    needle: &[u8],
    case_insensitive: bool,
) -> bool {
    if hint.ts03_len == 0 || needle.len() < 3 {
        return false;
    }
    let Some(ref bloom) = hint.compact_trigram_bloom else {
        return false;
    };
    if !hint.has_edges {
        return pack_hint_short_circuits_all_short(bloom, false, needle, case_insensitive);
    }
    if needle.len() < 5 {
        return false;
    }
    if max_haystack_match_bytes(needle, case_insensitive) <= MAX_EDGE_NEEDLE_LEN {
        return pack_hint_short_circuits_all_short(bloom, true, needle, case_insensitive);
    }
    split_short_needle_windows(needle, case_insensitive)
        .into_iter()
        .any(|w| pack_hint_short_circuits_all_short(bloom, true, w, case_insensitive))
}

pub(crate) fn pack_short_circuits_all(
    pack: &ChunkPackReader,
    needle: &[u8],
    case_insensitive: bool,
) -> Result<bool, FormatError> {
    let ps = pack.postscript();
    if !postscript_can_short_circuit_needle(ps, needle, case_insensitive) {
        return Ok(false);
    }

    let ts = pack.trigram_section_cached()?;
    if trigram_section_short_circuits_all(ps, ts, needle, case_insensitive) {
        return Ok(true);
    }

    if pack.supports_parallel_local_reads()
        && ts.unindexed_frames.is_empty()
        && let Some(ref meta) = ts.posting_meta
    {
        let windows: Vec<&[u8]> = if ps.edge_table_len == 0
            || max_haystack_match_bytes(needle, case_insensitive) <= MAX_EDGE_NEEDLE_LEN
        {
            vec![needle]
        } else {
            split_short_needle_windows(needle, case_insensitive)
        };
        let min_chunk_raw_len = pack.toc().min_chunk_raw_len as usize;

        for w in windows {
            let w_max_match = max_haystack_match_bytes(w, case_insensitive);
            let probes = extract_needle_trigram_probes(w, case_insensitive);
            if probes.is_empty() {
                continue;
            }

            let selected_exact = if !probes.exact.is_empty() {
                let mut ranked: Vec<(u16, usize, u32)> = probes
                    .exact
                    .iter()
                    .enumerate()
                    .map(|(idx, &k)| (key_rank_sum(k), idx, k))
                    .collect();
                ranked.sort_unstable_by_key(|&(rank, idx, _)| (rank, idx));
                ranked.into_iter().take(4).map(|(_, _, k)| k).collect()
            } else {
                Vec::new()
            };
            let selected_disj = if !probes.disjunctive.is_empty() {
                let mut ranked: Vec<(u16, usize, TrigramAlt)> = probes
                    .disjunctive
                    .iter()
                    .enumerate()
                    .map(|(idx, &alt)| {
                        let max_r = alt
                            .as_slice()
                            .iter()
                            .map(|&k| key_rank_sum(k))
                            .max()
                            .unwrap_or(u16::MAX);
                        let penalty = u16::from(alt.as_slice().len().saturating_sub(1) as u8)
                            .saturating_mul(10);
                        (max_r.saturating_add(penalty), idx, alt)
                    })
                    .collect();
                ranked.sort_unstable_by_key(|&(rank, idx, _)| (rank, idx));
                ranked.into_iter().take(2).map(|(_, _, alt)| alt).collect()
            } else {
                Vec::new()
            };

            let mut bids: Vec<u16> =
                Vec::with_capacity(selected_exact.len() + selected_disj.len() * 4);
            for &k in &selected_exact {
                bids.push(posting_bucket_for_key(k, meta.num_buckets));
            }
            for alt in &selected_disj {
                for &k in alt.as_slice() {
                    bids.push(posting_bucket_for_key(k, meta.num_buckets));
                }
            }
            bids.sort_unstable();
            bids.dedup();
            if bids.is_empty() {
                continue;
            }
            let buckets = pack.load_posting_buckets(&bids)?;
            let bucket_for = |key: u32| -> Result<&PostingBucket, FormatError> {
                let bid = posting_bucket_for_key(key, meta.num_buckets);
                let idx = bids.binary_search(&bid).map_err(|_| FormatError::Corrupt {
                    reason: "posting bucket id missing from loaded batch",
                })?;
                Ok(&buckets[idx])
            };

            let mut absent = false;
            for &k in &selected_exact {
                if bucket_for(k)?.lookup(k, meta.granularity)?.is_none() {
                    absent = true;
                    break;
                }
            }
            if !absent && !selected_disj.is_empty() {
                for alt in &selected_disj {
                    let slice = alt.as_slice();
                    if slice.is_empty() {
                        continue;
                    }
                    let mut all_none = true;
                    for &k in slice {
                        if bucket_for(k)?.lookup(k, meta.granularity)?.is_some() {
                            all_none = false;
                            break;
                        }
                    }
                    if all_none {
                        absent = true;
                        break;
                    }
                }
            }

            if !absent {
                continue;
            }

            if !tiny_middle_sound_for_window(
                pack,
                ts,
                ps.edge_table_len == 0,
                min_chunk_raw_len,
                w_max_match,
            )? {
                continue;
            }

            if ps.edge_table_len == 0
                || pack_rejects_boundary_pigeonhole(ts.edge_blooms.as_ref(), w, case_insensitive)
                || boundary_pair_rejects_all(pack, ts, meta, w, case_insensitive)?
            {
                return Ok(true);
            }
        }
    }

    Ok(false)
}

/// Zero-I/O variant of [`pack_short_circuits_all`]: evaluates against `toc`'s already-loaded
/// trigram section if present, returning `None` if the trigram section has not been loaded yet.
pub(crate) fn pack_toc_short_circuits_all_if_cached(
    toc: &PackToc,
    needle: &[u8],
    case_insensitive: bool,
) -> Option<bool> {
    if !postscript_can_short_circuit_needle(&toc.postscript, needle, case_insensitive) {
        return Some(false);
    }
    let ts = toc.cached_trigram_section()?;
    Some(trigram_section_short_circuits_all(
        &toc.postscript,
        ts,
        needle,
        case_insensitive,
    ))
}

#[derive(Default)]
pub(crate) struct FastPairHasher(u64);

impl std::hash::Hasher for FastPairHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h = (h ^ u64::from(b)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        self.0 = h;
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0 ^ u64::from(i)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 31)
    }
}

#[inline]
fn bitset_set(bits: &mut [u64], idx: usize) {
    if let Some(word) = bits.get_mut(idx >> 6) {
        *word |= 1u64 << (idx & 63);
    }
}

#[inline]
fn bitset_get(bits: &[u64], idx: usize) -> bool {
    bits.get(idx >> 6)
        .is_some_and(|&word| (word & (1u64 << (idx & 63))) != 0)
}

fn collect_set_bits(bits: &[u64]) -> Vec<u32> {
    let mut out = Vec::new();
    for (w_idx, &word) in bits.iter().enumerate() {
        let mut w = word;
        let base = (w_idx << 6) as u32;
        while w != 0 {
            let tz = w.trailing_zeros();
            out.push(base + tz);
            w &= w - 1;
        }
    }
    out
}

#[inline]
fn key_rank_sum(k: u32) -> u16 {
    let score = |b: u8| -> u16 {
        if b >= 0x80 {
            0u16
        } else {
            u16::from(ASCII_BYTE_FREQ_RANK[b as usize])
        }
    };
    score((k & 0xFF) as u8)
        .saturating_add(score(((k >> 8) & 0xFF) as u8))
        .saturating_add(score(((k >> 16) & 0xFF) as u8))
}

pub(crate) fn select_probe_subset(
    probes: &NeedleTrigramProbes,
    max_probes: usize,
) -> (Vec<u32>, Vec<TrigramAlt>) {
    if probes.exact.len() + probes.disjunctive.len() <= max_probes {
        return (probes.exact.clone(), probes.disjunctive.clone());
    }
    enum ProbeItem {
        Exact(u32),
        Disj(TrigramAlt),
    }
    let mut ranked: Vec<(u16, usize, ProbeItem)> =
        Vec::with_capacity(probes.exact.len() + probes.disjunctive.len());
    for (idx, &k) in probes.exact.iter().enumerate() {
        ranked.push((key_rank_sum(k), idx, ProbeItem::Exact(k)));
    }
    let base = probes.exact.len();
    for (idx, &alt) in probes.disjunctive.iter().enumerate() {
        let max_r = alt
            .as_slice()
            .iter()
            .map(|&k| key_rank_sum(k))
            .max()
            .unwrap_or(u16::MAX);
        let penalty = u16::from(alt.as_slice().len().saturating_sub(1) as u8).saturating_mul(10);
        ranked.push((
            max_r.saturating_add(penalty),
            base + idx,
            ProbeItem::Disj(alt),
        ));
    }
    ranked.sort_unstable_by_key(|&(rank, idx, _)| (rank, idx));
    let mut exact = Vec::new();
    let mut disj = Vec::new();
    for (_, _, item) in ranked.into_iter().take(max_probes) {
        match item {
            ProbeItem::Exact(k) => exact.push(k),
            ProbeItem::Disj(alt) => disj.push(alt),
        }
    }
    (exact, disj)
}

pub(crate) fn intersect_from_bucket_slice(
    toc: &PackToc,
    meta: &PostingIndexMeta,
    bucket_ids: &[u16],
    buckets: &[Arc<PostingBucket>],
    exact: &[u32],
    disjunctive: &[TrigramAlt],
) -> Result<PostingIntersection, FormatError> {
    let bucket_for = |key: u32| -> Result<&PostingBucket, FormatError> {
        let bid = posting_bucket_for_key(key, meta.num_buckets);
        let idx = bucket_ids
            .binary_search(&bid)
            .map_err(|_| FormatError::Corrupt {
                reason: "posting bucket id missing from loaded batch",
            })?;
        Ok(&buckets[idx])
    };
    let mut exact_entries = Vec::with_capacity(exact.len());
    for &k in exact {
        let Some(entry) = bucket_for(k)?.lookup(k, meta.granularity)? else {
            return Ok(PostingIntersection::Empty);
        };
        exact_entries.push(entry);
    }
    let mut disj_entries = Vec::with_capacity(disjunctive.len());
    for alt in disjunctive {
        let slice = alt.as_slice();
        if slice.is_empty() {
            return Ok(PostingIntersection::Empty);
        }
        let mut group = Vec::with_capacity(slice.len());
        for &k in slice {
            if let Some(entry) = bucket_for(k)?.lookup(k, meta.granularity)? {
                group.push(entry);
            }
        }
        if group.is_empty() {
            return Ok(PostingIntersection::Empty);
        }
        if !group.iter().any(|e| matches!(e, PostingEntryRef::All)) {
            disj_entries.push(group);
        }
    }
    intersect_posting_probes(
        &exact_entries,
        &disj_entries,
        meta.unit_count,
        toc.postscript.frame_count,
        meta.granularity,
        |cid| toc.chunks.get(cid as usize).map(|c| c.frame_id),
    )
}

/// Sorted, deduplicated `PB02` bucket ids that the `exact` and `disjunctive` probes land in.
pub(crate) fn posting_bucket_ids_for_probes(
    meta: &PostingIndexMeta,
    exact: &[u32],
    disjunctive: &[TrigramAlt],
) -> Vec<u16> {
    let mut bids: Vec<u16> = Vec::with_capacity(exact.len() + disjunctive.len() * 2);
    for &k in exact {
        bids.push(posting_bucket_for_key(k, meta.num_buckets));
    }
    for alt in disjunctive {
        for &k in alt.as_slice() {
            bids.push(posting_bucket_for_key(k, meta.num_buckets));
        }
    }
    bids.sort_unstable();
    bids.dedup();
    bids
}

fn load_and_intersect_probes(
    pack: &ChunkPackReader,
    meta: &PostingIndexMeta,
    exact: &[u32],
    disjunctive: &[TrigramAlt],
) -> Result<PostingIntersection, FormatError> {
    let bids = posting_bucket_ids_for_probes(meta, exact, disjunctive);
    if bids.is_empty() {
        return Ok(PostingIntersection::All);
    }
    let buckets = pack.load_posting_buckets(&bids)?;
    intersect_from_bucket_slice(pack.toc(), meta, &bids, &buckets, exact, disjunctive)
}

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) enum BoundarySideFilter {
    All,
    Empty,
    UnitIds(Vec<u32>),
    UnitBitset(Vec<u8>),
    FrameIds(Vec<u32>),
    FrameBitset(Vec<u8>),
}

impl BoundarySideFilter {
    fn from_intersection(inter: PostingIntersection, unit_count: u32, frame_count: u32) -> Self {
        match inter {
            PostingIntersection::All => Self::All,
            PostingIntersection::Empty => Self::Empty,
            PostingIntersection::UnitIds(ids) => {
                if ids.len() > BITSET_PROMOTE_MIN_IDS && unit_count <= MAX_FILTER_BITSET_UNITS {
                    Self::UnitBitset(ids_to_bitset(&ids, unit_count))
                } else {
                    Self::UnitIds(ids)
                }
            }
            PostingIntersection::UnitBitset(bits) => Self::UnitBitset(bits),
            PostingIntersection::FrameIds(ids) => {
                if ids.len() > BITSET_PROMOTE_MIN_IDS && frame_count <= MAX_FILTER_BITSET_UNITS {
                    Self::FrameBitset(ids_to_bitset(&ids, frame_count))
                } else {
                    Self::FrameIds(ids)
                }
            }
            PostingIntersection::FrameBitset(bits) => Self::FrameBitset(bits),
        }
    }

    fn estimated_hits(&self, frame_scale: usize) -> usize {
        let scale = frame_scale.max(1);
        match self {
            Self::Empty => 0,
            Self::All => usize::MAX,
            Self::UnitIds(v) => v.len(),
            Self::UnitBitset(b) => bitset_popcount_bytes(b),
            Self::FrameIds(v) => v.len().saturating_mul(scale),
            Self::FrameBitset(b) => bitset_popcount_bytes(b).saturating_mul(scale),
        }
    }

    #[inline]
    fn contains_chunk_indexed(
        &self,
        cid: u32,
        gran: PackPostingGranularity,
        toc_chunks: &[ChunkLoc],
    ) -> bool {
        match self {
            Self::All => true,
            Self::Empty => false,
            Self::UnitIds(ids) => match gran {
                PackPostingGranularity::Frame => toc_chunks
                    .get(cid as usize)
                    .is_some_and(|loc| ids.binary_search(&loc.frame_id).is_ok()),
                PackPostingGranularity::Block16 => {
                    ids.binary_search(&(cid >> BLOCK16_SHIFT)).is_ok()
                }
                PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid => {
                    ids.binary_search(&cid).is_ok()
                }
            },
            Self::UnitBitset(bits) => match gran {
                PackPostingGranularity::Frame => toc_chunks
                    .get(cid as usize)
                    .is_some_and(|loc| bitset_bytes_get(bits, loc.frame_id as usize)),
                PackPostingGranularity::Block16 => {
                    bitset_bytes_get(bits, (cid >> BLOCK16_SHIFT) as usize)
                }
                PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid => {
                    bitset_bytes_get(bits, cid as usize)
                }
            },
            Self::FrameIds(fids) => toc_chunks
                .get(cid as usize)
                .is_some_and(|loc| fids.binary_search(&loc.frame_id).is_ok()),
            Self::FrameBitset(bits) => toc_chunks
                .get(cid as usize)
                .is_some_and(|loc| bitset_bytes_get(bits, loc.frame_id as usize)),
        }
    }
}

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) enum BoundaryPairFilter {
    RejectAll,
    Sides {
        granularity: PackPostingGranularity,
        splits: Vec<(BoundarySideFilter, BoundarySideFilter)>,
        unindexed_frames: Vec<u32>,
    },
}

impl BoundaryPairFilter {
    #[inline]
    pub(crate) fn pair_may_match(
        &self,
        left_cid: u32,
        right_cid: u32,
        toc_chunks: &[ChunkLoc],
    ) -> bool {
        match self {
            Self::RejectAll => false,
            Self::Sides {
                granularity,
                splits,
                unindexed_frames,
            } => {
                if !unindexed_frames.is_empty()
                    && (toc_chunks
                        .get(left_cid as usize)
                        .is_some_and(|loc| unindexed_frames.binary_search(&loc.frame_id).is_ok())
                        || toc_chunks.get(right_cid as usize).is_some_and(|loc| {
                            unindexed_frames.binary_search(&loc.frame_id).is_ok()
                        }))
                {
                    return true;
                }
                splits.iter().all(|(left, right)| {
                    left.contains_chunk_indexed(left_cid, *granularity, toc_chunks)
                        || right.contains_chunk_indexed(right_cid, *granularity, toc_chunks)
                })
            }
        }
    }
}

pub(crate) struct BoundaryProbeSplit {
    left_bytes: Vec<u8>,
    right_bytes: Vec<u8>,
    unicode_folded: bool,
    left_probes: NeedleTrigramProbes,
    right_probes: NeedleTrigramProbes,
}

fn build_boundary_probe_splits(needle: &[u8], case_insensitive: bool) -> Vec<BoundaryProbeSplit> {
    let mut probe_splits: Vec<BoundaryProbeSplit> = Vec::new();
    if needle.len() < 6 {
        return probe_splits;
    }
    if !case_insensitive || needle.is_ascii() {
        let mut ks = if needle.len() >= 9 {
            vec![needle.len() / 3, needle.len() / 2, (needle.len() * 2) / 3]
        } else {
            vec![needle.len() / 2]
        };
        ks.retain(|&k| 3 <= k && k + 3 <= needle.len());
        ks.sort_unstable();
        ks.dedup();
        for k in ks {
            let left_slice = &needle[..k];
            let right_slice = &needle[k..];
            let p = extract_needle_trigram_probes(left_slice, case_insensitive);
            let s = extract_needle_trigram_probes(right_slice, case_insensitive);
            if !p.is_empty() && !s.is_empty() {
                probe_splits.push(BoundaryProbeSplit {
                    left_bytes: left_slice.to_vec(),
                    right_bytes: right_slice.to_vec(),
                    unicode_folded: false,
                    left_probes: p,
                    right_probes: s,
                });
            }
        }
    } else if let Ok(s) = std::str::from_utf8(needle) {
        let mut uni_lower = String::new();
        unicode_lowercase_context_free_into(s, &mut uni_lower);
        let nl = uni_lower.as_bytes();
        if nl.len() < 6 {
            return probe_splits;
        }
        let targets: &[usize] = if nl.len() >= 9 {
            &[nl.len() / 3, nl.len() / 2, (nl.len() * 2) / 3]
        } else {
            &[nl.len() / 2]
        };
        let mut ks: Vec<usize> = targets
            .iter()
            .filter_map(|&t| snap_unicode_split(&uni_lower, t))
            .filter(|&k| 3 <= k && k + 3 <= nl.len() && !nl[k..].starts_with(&[0xCC, 0x87]))
            .collect();
        ks.sort_unstable();
        ks.dedup();
        for k in ks {
            let p = extract_unicode_ilike_trigram_probes_in_slice(nl, 0, k);
            let s = extract_unicode_ilike_trigram_probes_in_slice(nl, k, nl.len());
            if !p.is_empty() && !s.is_empty() {
                probe_splits.push(BoundaryProbeSplit {
                    left_bytes: nl[..k].to_vec(),
                    right_bytes: nl[k..].to_vec(),
                    unicode_folded: true,
                    left_probes: p,
                    right_probes: s,
                });
            }
        }
    }
    probe_splits
}

enum BoundarySidePlan {
    BloomRejected,
    Probes(Vec<u32>, Vec<TrigramAlt>),
}

fn plan_boundary_splits(
    ts: &TrigramSectionData,
    num_buckets: u16,
    probe_splits: &[BoundaryProbeSplit],
) -> (Vec<(BoundarySidePlan, BoundarySidePlan)>, Vec<u16>, bool) {
    let mut all_bids: Vec<u16> = Vec::new();
    let mut split_plans: Vec<(BoundarySidePlan, BoundarySidePlan)> =
        Vec::with_capacity(probe_splits.len());
    for ps in probe_splits {
        let mut plan_side = |probes: &NeedleTrigramProbes| -> BoundarySidePlan {
            if pack_bloom_rejects_probes(ts, probes) {
                BoundarySidePlan::BloomRejected
            } else {
                let (exact, disj) = select_probe_subset(probes, MAX_LOCAL_POSTING_PROBES);
                for &k in &exact {
                    all_bids.push(posting_bucket_for_key(k, num_buckets));
                }
                for alt in &disj {
                    for &k in alt.as_slice() {
                        all_bids.push(posting_bucket_for_key(k, num_buckets));
                    }
                }
                BoundarySidePlan::Probes(exact, disj)
            }
        };
        let lp = plan_side(&ps.left_probes);
        let rp = plan_side(&ps.right_probes);
        if matches!(lp, BoundarySidePlan::BloomRejected)
            && matches!(rp, BoundarySidePlan::BloomRejected)
            && ts.unindexed_frames.is_empty()
        {
            return (Vec::new(), Vec::new(), true);
        }
        split_plans.push((lp, rp));
    }
    all_bids.sort_unstable();
    all_bids.dedup();
    (split_plans, all_bids, false)
}

/// Result of `EB01` lazy boundary-only chunk-level edge posting lookup.
pub(crate) enum EdgePostingBoundary {
    Skip,
    Candidates {
        filter: BoundaryPairFilter,
        aligned_splits: Vec<BoundaryProbeSplit>,
        cand_cids: Option<Vec<u32>>,
    },
    Fallback,
}

/// The edge-table-free part of [`tiny_middle_sound_for_window`]: `Some` when the answer is
/// known from the trigram section alone, `None` when the `FlatEdgeTable` must be loaded.
fn tiny_middle_sound_without_edge_table(
    ts: &TrigramSectionData,
    no_edges: bool,
    min_chunk_raw_len: usize,
    w_max_match: usize,
) -> Option<bool> {
    if no_edges || min_chunk_raw_len >= w_max_match {
        return Some(true);
    }
    ts.edge_posting
        .as_ref()
        .map(|ep| ep.min_middle_chunk_raw_len as usize >= w_max_match)
}

fn tiny_middle_sound_for_window(
    pack: &ChunkPackReader,
    ts: &TrigramSectionData,
    no_edges: bool,
    min_chunk_raw_len: usize,
    w_max_match: usize,
) -> Result<bool, FormatError> {
    if let Some(sound) =
        tiny_middle_sound_without_edge_table(ts, no_edges, min_chunk_raw_len, w_max_match)
    {
        return Ok(sound);
    }
    let min_mid = pack.read_edge_table_flat()?.min_middle_chunk_raw_len() as usize;
    Ok(min_mid >= w_max_match)
}

/// Evaluates pigeonhole boundary splits directly against `TS03`'s `EB01` chunk-level edge
/// posting buckets (1 coalesced `read_ranges` wave, 0 `FlatEdgeTable` downloads on S3).
pub(crate) fn lookup_edge_posting_boundary(
    pack: &ChunkPackReader,
    ts: &TrigramSectionData,
    ep: &EdgePostingMeta,
    needle: &[u8],
    case_insensitive: bool,
    max_out_cids: usize,
) -> Result<EdgePostingBoundary, FormatError> {
    let (probe_splits, split_plans, tail_bids, head_bids) = match plan_edge_posting_boundary(
        pack.postscript(),
        ts,
        ep,
        needle,
        case_insensitive,
        pack.supports_parallel_local_reads(),
    ) {
        EdgePostingBoundaryPlan::Skip => return Ok(EdgePostingBoundary::Skip),
        EdgePostingBoundaryPlan::Fallback => return Ok(EdgePostingBoundary::Fallback),
        EdgePostingBoundaryPlan::NeedBuckets {
            probe_splits,
            split_plans,
            tail_bids,
            head_bids,
        } => (probe_splits, split_plans, tail_bids, head_bids),
    };

    let (tail_buckets, head_buckets) =
        pack.load_edge_posting_buckets_both(&tail_bids, &head_bids)?;
    let (sides, aligned_splits, best_est) = match eval_edge_posting_boundary_buckets(
        pack.toc(),
        ep,
        probe_splits,
        split_plans,
        &tail_bids,
        &head_bids,
        &tail_buckets,
        &head_buckets,
    )? {
        EdgePostingBucketsEval::Skip => return Ok(EdgePostingBoundary::Skip),
        EdgePostingBucketsEval::Fallback => return Ok(EdgePostingBoundary::Fallback),
        EdgePostingBucketsEval::Scored {
            sides,
            aligned_splits,
            best_est,
        } => (sides, aligned_splits, best_est),
    };

    let edge_table = if best_est <= max_out_cids
        && (pack.supports_parallel_local_reads() || pack.edge_table_is_cached())
    {
        Some(pack.read_edge_table_flat()?)
    } else {
        None
    };
    Ok(finish_edge_posting_boundary(
        pack.toc(),
        sides,
        aligned_splits,
        best_est,
        case_insensitive,
        max_out_cids,
        edge_table.as_deref(),
    ))
}

/// Stage 1 output of [`lookup_edge_posting_boundary`]: the bucket ids to load, or the outcome
/// known without any bucket read.
enum EdgePostingBoundaryPlan {
    Skip,
    Fallback,
    NeedBuckets {
        probe_splits: Vec<BoundaryProbeSplit>,
        split_plans: Vec<(BoundarySidePlan, BoundarySidePlan)>,
        tail_bids: Vec<u16>,
        head_bids: Vec<u16>,
    },
}

/// Stage 2 output of [`lookup_edge_posting_boundary`]: the scored splits, best first.
enum EdgePostingBucketsEval {
    Skip,
    Fallback,
    Scored {
        sides: Vec<(BoundarySideFilter, BoundarySideFilter)>,
        aligned_splits: Vec<BoundaryProbeSplit>,
        best_est: usize,
    },
}

/// Stage 1 of [`lookup_edge_posting_boundary`]: decides from the trigram section and the blooms
/// which bucket ids are needed. Performs no I/O.
fn plan_edge_posting_boundary(
    postscript: &PackPostscript,
    ts: &TrigramSectionData,
    ep: &EdgePostingMeta,
    needle: &[u8],
    case_insensitive: bool,
    supports_parallel_local_reads: bool,
) -> EdgePostingBoundaryPlan {
    if needle.len() < 6
        || max_haystack_match_bytes(needle, case_insensitive) > MAX_EDGE_NEEDLE_LEN
        || !ts.unindexed_frames.is_empty()
        || postscript.edge_table_len == 0
    {
        return EdgePostingBoundaryPlan::Fallback;
    }

    let probe_splits = build_boundary_probe_splits(needle, case_insensitive);
    if probe_splits.is_empty() {
        return EdgePostingBoundaryPlan::Fallback;
    }

    let max_probes = if supports_parallel_local_reads {
        MAX_LOCAL_POSTING_PROBES
    } else {
        MAX_REMOTE_POSTING_PROBES
    };
    let mut tail_bids: Vec<u16> = Vec::new();
    let mut head_bids: Vec<u16> = Vec::new();
    let mut split_plans: Vec<(BoundarySidePlan, BoundarySidePlan)> =
        Vec::with_capacity(probe_splits.len());

    for ps in &probe_splits {
        let left_bloom_absent = ts
            .edge_blooms
            .as_ref()
            .is_some_and(|(tail_bloom, _)| !ps.left_probes.may_match(tail_bloom));
        let right_bloom_absent = ts
            .edge_blooms
            .as_ref()
            .is_some_and(|(_, head_bloom)| !ps.right_probes.may_match(head_bloom));
        if left_bloom_absent && right_bloom_absent {
            return EdgePostingBoundaryPlan::Skip;
        }

        let lp = if left_bloom_absent {
            BoundarySidePlan::BloomRejected
        } else {
            let (exact, disj) = select_probe_subset(&ps.left_probes, max_probes);
            for &k in &exact {
                tail_bids.push(posting_bucket_for_key(k, ep.tail_meta.num_buckets));
            }
            for alt in &disj {
                for &k in alt.as_slice() {
                    tail_bids.push(posting_bucket_for_key(k, ep.tail_meta.num_buckets));
                }
            }
            BoundarySidePlan::Probes(exact, disj)
        };
        let rp = if right_bloom_absent {
            BoundarySidePlan::BloomRejected
        } else {
            let (exact, disj) = select_probe_subset(&ps.right_probes, max_probes);
            for &k in &exact {
                head_bids.push(posting_bucket_for_key(k, ep.head_meta.num_buckets));
            }
            for alt in &disj {
                for &k in alt.as_slice() {
                    head_bids.push(posting_bucket_for_key(k, ep.head_meta.num_buckets));
                }
            }
            BoundarySidePlan::Probes(exact, disj)
        };
        split_plans.push((lp, rp));
    }

    tail_bids.sort_unstable();
    tail_bids.dedup();
    head_bids.sort_unstable();
    head_bids.dedup();
    EdgePostingBoundaryPlan::NeedBuckets {
        probe_splits,
        split_plans,
        tail_bids,
        head_bids,
    }
}

/// Stage 2 of [`lookup_edge_posting_boundary`]: scores the splits against the loaded `EB01`
/// buckets. Performs no I/O.
#[allow(clippy::too_many_arguments)]
fn eval_edge_posting_boundary_buckets(
    toc: &PackToc,
    ep: &EdgePostingMeta,
    probe_splits: Vec<BoundaryProbeSplit>,
    split_plans: Vec<(BoundarySidePlan, BoundarySidePlan)>,
    tail_bids: &[u16],
    head_bids: &[u16],
    tail_buckets: &[Arc<PostingBucket>],
    head_buckets: &[Arc<PostingBucket>],
) -> Result<EdgePostingBucketsEval, FormatError> {
    let frame_count = toc.postscript.frame_count;
    let eval_side = |plan: BoundarySidePlan,
                     meta: &PostingIndexMeta,
                     bids: &[u16],
                     buckets: &[Arc<PostingBucket>]|
     -> Result<BoundarySideFilter, FormatError> {
        match plan {
            BoundarySidePlan::BloomRejected => Ok(BoundarySideFilter::Empty),
            BoundarySidePlan::Probes(exact, disj) => {
                let inter = if exact.is_empty() && disj.is_empty() {
                    PostingIntersection::All
                } else {
                    intersect_from_bucket_slice(toc, meta, bids, buckets, &exact, &disj)?
                };
                Ok(BoundarySideFilter::from_intersection(
                    inter,
                    meta.unit_count,
                    frame_count,
                ))
            }
        }
    };

    let mut scored_splits: Vec<(
        usize,
        BoundarySideFilter,
        BoundarySideFilter,
        BoundaryProbeSplit,
    )> = Vec::with_capacity(split_plans.len());
    for ((lp, rp), ps) in split_plans.into_iter().zip(probe_splits) {
        let left = eval_side(lp, &ep.tail_meta, tail_bids, tail_buckets)?;
        let right = eval_side(rp, &ep.head_meta, head_bids, head_buckets)?;
        if matches!(left, BoundarySideFilter::Empty) && matches!(right, BoundarySideFilter::Empty) {
            return Ok(EdgePostingBucketsEval::Skip);
        }
        if matches!(left, BoundarySideFilter::All) || matches!(right, BoundarySideFilter::All) {
            continue;
        }
        let score = left
            .estimated_hits(1)
            .saturating_add(right.estimated_hits(1));
        scored_splits.push((score, left, right, ps));
    }

    if scored_splits.is_empty() {
        return Ok(EdgePostingBucketsEval::Fallback);
    }

    scored_splits.sort_by_key(|(score, _, _, _)| *score);
    let mut sides = Vec::with_capacity(scored_splits.len());
    let mut aligned_splits = Vec::with_capacity(scored_splits.len());
    for (_, left, right, ps) in scored_splits {
        sides.push((left, right));
        aligned_splits.push(ps);
    }

    let Some((best_left, best_right)) = sides.first() else {
        // Unreachable: `scored_splits` is non-empty, so `sides` is too.
        return Ok(EdgePostingBucketsEval::Fallback);
    };
    let best_est = best_left
        .estimated_hits(1)
        .saturating_add(best_right.estimated_hits(1));
    Ok(EdgePostingBucketsEval::Scored {
        sides,
        aligned_splits,
        best_est,
    })
}

/// Stage 3 of [`lookup_edge_posting_boundary`]: when the best split is cheap enough
/// (`best_est <= max_out_cids`), collects its chunk ids, refining them against `edge_table` when
/// it is loaded. Performs no I/O.
#[allow(clippy::too_many_arguments)]
fn finish_edge_posting_boundary(
    toc: &PackToc,
    sides: Vec<(BoundarySideFilter, BoundarySideFilter)>,
    aligned_splits: Vec<BoundaryProbeSplit>,
    best_est: usize,
    case_insensitive: bool,
    max_out_cids: usize,
    edge_table: Option<&FlatEdgeTable>,
) -> EdgePostingBoundary {
    let cand_cids = if best_est <= max_out_cids {
        let (Some((best_left, best_right)), Some(best_ps)) =
            (sides.first(), aligned_splits.first())
        else {
            return EdgePostingBoundary::Fallback;
        };
        let mut out: Vec<u32> = Vec::new();
        let mut fold_buf = String::new();
        let mut collect_side =
            |side: &BoundarySideFilter, side_bytes: &[u8], is_tail: bool| -> bool {
                let mut matcher = edge_table.map(|_| {
                    NeedleMatcher::new(side_bytes, !best_ps.unicode_folded && case_insensitive)
                });
                for_each_boundary_side_cid(
                    side,
                    PackPostingGranularity::Chunk,
                    toc,
                    usize::MAX,
                    &mut |cid| {
                        if let (Some(et), Some(m)) = (edge_table, matcher.as_mut()) {
                            let edge = if is_tail { et.tail(cid) } else { et.head(cid) };
                            if edge_slice_matches_side(
                                edge,
                                is_tail,
                                best_ps.unicode_folded,
                                m,
                                &mut fold_buf,
                            ) {
                                out.push(cid);
                            }
                        } else {
                            out.push(cid);
                        }
                        true
                    },
                )
            };
        if !collect_side(best_left, &best_ps.left_bytes, true)
            || !collect_side(best_right, &best_ps.right_bytes, false)
        {
            return EdgePostingBoundary::Fallback;
        }
        out.sort_unstable();
        out.dedup();
        if out.is_empty() {
            return EdgePostingBoundary::Skip;
        }
        if out.len() > max_out_cids {
            None
        } else {
            Some(out)
        }
    } else {
        None
    };

    EdgePostingBoundary::Candidates {
        filter: BoundaryPairFilter::Sides {
            granularity: PackPostingGranularity::Chunk,
            splits: sides,
            unindexed_frames: Vec::new(),
        },
        aligned_splits,
        cand_cids,
    }
}

/// Lightweight check whether any boundary split rejects all boundary pairs via blooms or `PB02`
/// without promoting bitsets or allocating `BoundaryPairFilter::Sides`.
pub(crate) fn boundary_pair_rejects_all(
    pack: &ChunkPackReader,
    ts: &TrigramSectionData,
    meta: &PostingIndexMeta,
    window: &[u8],
    case_insensitive: bool,
) -> Result<bool, FormatError> {
    if !ts.unindexed_frames.is_empty() || window.len() < 6 {
        return Ok(false);
    }
    if let Some(ref ep) = ts.edge_posting {
        match lookup_edge_posting_boundary(pack, ts, ep, window, case_insensitive, 0)? {
            EdgePostingBoundary::Skip => return Ok(true),
            EdgePostingBoundary::Candidates { .. } => return Ok(false),
            EdgePostingBoundary::Fallback => {}
        }
    }
    if !pack.supports_parallel_local_reads() {
        return Ok(false);
    }
    let probe_splits = build_boundary_probe_splits(window, case_insensitive);
    if probe_splits.is_empty() {
        return Ok(false);
    }
    let (split_plans, all_bids, both_bloom_rejected) =
        plan_boundary_splits(ts, meta.num_buckets, &probe_splits);
    if both_bloom_rejected {
        return Ok(true);
    }
    let buckets = if all_bids.is_empty() {
        Vec::new()
    } else {
        pack.load_posting_buckets(&all_bids)?
    };
    let side_is_empty = |plan: BoundarySidePlan| -> Result<bool, FormatError> {
        match plan {
            BoundarySidePlan::BloomRejected => Ok(true),
            BoundarySidePlan::Probes(exact, disj) => {
                if exact.is_empty() && disj.is_empty() {
                    Ok(false)
                } else {
                    Ok(matches!(
                        intersect_from_bucket_slice(
                            pack.toc(),
                            meta,
                            &all_bids,
                            &buckets,
                            &exact,
                            &disj
                        )?,
                        PostingIntersection::Empty
                    ))
                }
            }
        }
    };
    for (lp, rp) in split_plans {
        if side_is_empty(lp)? && side_is_empty(rp)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Builds a multi-split pigeonhole `PB02` filter from the main `PB02` posting index (after
/// `EB01` edge posting either was absent or returned `EdgePostingBoundary::Fallback`).
fn build_boundary_pair_filter_from_main_pb02(
    pack: &ChunkPackReader,
    ts: &TrigramSectionData,
    needle: &[u8],
    case_insensitive: bool,
) -> Result<Option<(BoundaryPairFilter, Vec<BoundaryProbeSplit>)>, FormatError> {
    match plan_main_pb02_boundary_filter(
        pack.supports_parallel_local_reads(),
        pack.postscript(),
        ts,
        needle,
        case_insensitive,
    ) {
        MainPb02BoundaryPlan::None => Ok(None),
        MainPb02BoundaryPlan::RejectAll => Ok(Some((BoundaryPairFilter::RejectAll, Vec::new()))),
        MainPb02BoundaryPlan::NeedBuckets {
            probe_splits,
            split_plans,
            all_bids,
        } => {
            let buckets = if all_bids.is_empty() {
                Vec::new()
            } else {
                pack.load_posting_buckets(&all_bids)?
            };
            finish_main_pb02_boundary_filter(
                pack.toc(),
                ts,
                probe_splits,
                split_plans,
                &all_bids,
                &buckets,
            )
        }
    }
}

/// Stage 1 output of [`build_boundary_pair_filter_from_main_pb02`].
enum MainPb02BoundaryPlan {
    None,
    RejectAll,
    NeedBuckets {
        probe_splits: Vec<BoundaryProbeSplit>,
        split_plans: Vec<(BoundarySidePlan, BoundarySidePlan)>,
        all_bids: Vec<u16>,
    },
}

/// Stage 1 of [`build_boundary_pair_filter_from_main_pb02`]: decides which `PB02` buckets are
/// needed. Performs no I/O.
fn plan_main_pb02_boundary_filter(
    supports_parallel_local_reads: bool,
    postscript: &PackPostscript,
    ts: &TrigramSectionData,
    needle: &[u8],
    case_insensitive: bool,
) -> MainPb02BoundaryPlan {
    if !supports_parallel_local_reads || postscript.trigram_len == 0 || needle.len() < 6 {
        return MainPb02BoundaryPlan::None;
    }

    let probe_splits = build_boundary_probe_splits(needle, case_insensitive);
    if probe_splits.is_empty() {
        return MainPb02BoundaryPlan::None;
    }

    let Some(meta) = ts.posting_meta.as_ref() else {
        return MainPb02BoundaryPlan::None;
    };

    let (split_plans, all_bids, both_bloom_rejected) =
        plan_boundary_splits(ts, meta.num_buckets, &probe_splits);
    if both_bloom_rejected {
        return MainPb02BoundaryPlan::RejectAll;
    }
    MainPb02BoundaryPlan::NeedBuckets {
        probe_splits,
        split_plans,
        all_bids,
    }
}

/// Stage 2 of [`build_boundary_pair_filter_from_main_pb02`]: scores the splits against the loaded
/// `PB02` buckets and builds the filter. Performs no I/O.
fn finish_main_pb02_boundary_filter(
    toc: &PackToc,
    ts: &TrigramSectionData,
    probe_splits: Vec<BoundaryProbeSplit>,
    split_plans: Vec<(BoundarySidePlan, BoundarySidePlan)>,
    all_bids: &[u16],
    buckets: &[Arc<PostingBucket>],
) -> Result<Option<(BoundaryPairFilter, Vec<BoundaryProbeSplit>)>, FormatError> {
    let Some(meta) = ts.posting_meta.as_ref() else {
        return Ok(None);
    };
    let frame_count = toc.postscript.frame_count;
    let frame_scale = meta.unit_count.div_ceil(toc.frames.len().max(1) as u32) as usize;
    let mut scored_splits: Vec<(
        usize,
        BoundarySideFilter,
        BoundarySideFilter,
        BoundaryProbeSplit,
    )> = Vec::with_capacity(split_plans.len());
    for ((lp, rp), ps) in split_plans.into_iter().zip(probe_splits) {
        let eval_side = |plan: BoundarySidePlan| -> Result<BoundarySideFilter, FormatError> {
            match plan {
                BoundarySidePlan::BloomRejected => Ok(BoundarySideFilter::Empty),
                BoundarySidePlan::Probes(exact, disj) => {
                    let inter = if exact.is_empty() && disj.is_empty() {
                        PostingIntersection::All
                    } else {
                        intersect_from_bucket_slice(toc, meta, all_bids, buckets, &exact, &disj)?
                    };
                    Ok(BoundarySideFilter::from_intersection(
                        inter,
                        meta.unit_count,
                        frame_count,
                    ))
                }
            }
        };
        let left = eval_side(lp)?;
        let right = eval_side(rp)?;
        if matches!(left, BoundarySideFilter::Empty)
            && matches!(right, BoundarySideFilter::Empty)
            && ts.unindexed_frames.is_empty()
        {
            return Ok(Some((BoundaryPairFilter::RejectAll, Vec::new())));
        }
        if matches!(left, BoundarySideFilter::All) || matches!(right, BoundarySideFilter::All) {
            continue;
        }
        let score = left
            .estimated_hits(frame_scale)
            .saturating_add(right.estimated_hits(frame_scale));
        scored_splits.push((score, left, right, ps));
    }

    if scored_splits.is_empty() {
        return Ok(None);
    }

    scored_splits.sort_by_key(|(score, _, _, _)| *score);
    let mut splits = Vec::with_capacity(scored_splits.len());
    let mut aligned_splits = Vec::with_capacity(scored_splits.len());
    for (_, left, right, ps) in scored_splits {
        splits.push((left, right));
        aligned_splits.push(ps);
    }

    Ok(Some((
        BoundaryPairFilter::Sides {
            granularity: meta.granularity,
            splits,
            unindexed_frames: ts.unindexed_frames.clone(),
        },
        aligned_splits,
    )))
}

/// Builds a multi-split pigeonhole `PB02` filter for adjacent `(left_cid, right_cid)` chunk
/// boundary pairs on local packs, returning both the filter and its 1-to-1 aligned splits.
pub(crate) fn build_boundary_pair_filter_with_splits(
    pack: &ChunkPackReader,
    needle: &[u8],
    case_insensitive: bool,
) -> Result<Option<(BoundaryPairFilter, Vec<BoundaryProbeSplit>)>, FormatError> {
    if pack.toc().postscript.trigram_len == 0 || needle.len() < 6 {
        return Ok(None);
    }

    let ts = pack.trigram_section_cached()?;
    if let Some(ref ep) = ts.edge_posting {
        match lookup_edge_posting_boundary(pack, ts, ep, needle, case_insensitive, 0)? {
            EdgePostingBoundary::Skip => {
                return Ok(Some((BoundaryPairFilter::RejectAll, Vec::new())));
            }
            EdgePostingBoundary::Candidates {
                filter,
                aligned_splits,
                ..
            } => return Ok(Some((filter, aligned_splits))),
            EdgePostingBoundary::Fallback => {}
        }
    }
    build_boundary_pair_filter_from_main_pb02(pack, ts, needle, case_insensitive)
}

/// Builds a multi-split pigeonhole `PB02` filter for adjacent `(left_cid, right_cid)` chunk
/// boundary pairs on local packs, checking multiple `(prefix, suffix)` splits conjunctively.
fn build_boundary_pair_filter(
    pack: &ChunkPackReader,
    needle: &[u8],
    case_insensitive: bool,
) -> Result<Option<BoundaryPairFilter>, FormatError> {
    Ok(build_boundary_pair_filter_with_splits(pack, needle, case_insensitive)?.map(|(bf, _)| bf))
}

fn push_frame_ids_capped(fids: &[u32], toc: &PackToc, cap: usize, out: &mut Vec<u32>) -> bool {
    let chunk_count = toc.chunks.len();
    if toc.frames_contiguous() {
        for &fid in fids {
            if let Some(frame) = toc.frames.get(fid as usize)
                && frame.chunk_count > 0
            {
                let start = frame.first_chunk_id as usize;
                let end = start
                    .saturating_add(frame.chunk_count as usize)
                    .min(chunk_count);
                if out.len().saturating_add(end.saturating_sub(start)) > cap {
                    return false;
                }
                for cid in start..end {
                    out.push(cid as u32);
                }
            }
        }
        true
    } else {
        for (cid, loc) in toc.chunks.iter().enumerate() {
            if fids.binary_search(&loc.frame_id).is_ok() {
                if out.len() >= cap {
                    return false;
                }
                out.push(cid as u32);
            }
        }
        true
    }
}

fn push_frame_bitset_capped(fbits: &[u8], toc: &PackToc, cap: usize, out: &mut Vec<u32>) -> bool {
    let chunk_count = toc.chunks.len();
    if toc.frames_contiguous() {
        let mut ok = true;
        let _ = for_each_bitset_byte_id(fbits, |fid| {
            if !ok {
                return Ok(());
            }
            if let Some(frame) = toc.frames.get(fid as usize)
                && frame.chunk_count > 0
            {
                let start = frame.first_chunk_id as usize;
                let end = start
                    .saturating_add(frame.chunk_count as usize)
                    .min(chunk_count);
                if out.len().saturating_add(end.saturating_sub(start)) > cap {
                    ok = false;
                    return Ok(());
                }
                for cid in start..end {
                    out.push(cid as u32);
                }
            }
            Ok(())
        });
        ok
    } else {
        for (cid, loc) in toc.chunks.iter().enumerate() {
            if bitset_bytes_get(fbits, loc.frame_id as usize) {
                if out.len() >= cap {
                    return false;
                }
                out.push(cid as u32);
            }
        }
        true
    }
}

fn push_unit_ids_capped(
    ids: &[u32],
    gran: PackPostingGranularity,
    toc: &PackToc,
    cap: usize,
    out: &mut Vec<u32>,
) -> bool {
    let chunk_count = toc.chunks.len();
    match gran {
        PackPostingGranularity::Frame => push_frame_ids_capped(ids, toc, cap, out),
        PackPostingGranularity::Block16 => {
            for &bid in ids {
                let start = (bid as usize) << BLOCK16_SHIFT;
                if start >= chunk_count {
                    continue;
                }
                let end = ((bid as usize + 1) << BLOCK16_SHIFT).min(chunk_count);
                if out.len().saturating_add(end - start) > cap {
                    return false;
                }
                for cid in start..end {
                    out.push(cid as u32);
                }
            }
            true
        }
        PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid => {
            for &cid in ids {
                if (cid as usize) < chunk_count {
                    if out.len() >= cap {
                        return false;
                    }
                    out.push(cid);
                }
            }
            true
        }
    }
}

fn push_unit_bitset_capped(
    bits: &[u8],
    gran: PackPostingGranularity,
    toc: &PackToc,
    cap: usize,
    out: &mut Vec<u32>,
) -> bool {
    let chunk_count = toc.chunks.len();
    match gran {
        PackPostingGranularity::Frame => push_frame_bitset_capped(bits, toc, cap, out),
        PackPostingGranularity::Block16 => {
            let mut ok = true;
            let _ = for_each_bitset_byte_id(bits, |bid| {
                if !ok {
                    return Ok(());
                }
                let start = (bid as usize) << BLOCK16_SHIFT;
                if start >= chunk_count {
                    return Ok(());
                }
                let end = ((bid as usize + 1) << BLOCK16_SHIFT).min(chunk_count);
                if out.len().saturating_add(end - start) > cap {
                    ok = false;
                    return Ok(());
                }
                for cid in start..end {
                    out.push(cid as u32);
                }
                Ok(())
            });
            ok
        }
        PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid => {
            let mut ok = true;
            let _ = for_each_bitset_byte_id(bits, |cid| {
                if !ok {
                    return Ok(());
                }
                if (cid as usize) < chunk_count {
                    if out.len() >= cap {
                        ok = false;
                        return Ok(());
                    }
                    out.push(cid);
                }
                Ok(())
            });
            ok
        }
    }
}

fn expand_posting_intersection_cids(
    inter: &PostingIntersection,
    gran: PackPostingGranularity,
    toc: &PackToc,
    max_cids: usize,
) -> Option<Vec<u32>> {
    let chunk_count = toc.chunks.len();
    let mut out = Vec::new();
    let ok = match inter {
        PostingIntersection::All => {
            if chunk_count > max_cids {
                return None;
            }
            out.extend(0..chunk_count as u32);
            true
        }
        PostingIntersection::Empty => true,
        PostingIntersection::UnitIds(ids) => {
            push_unit_ids_capped(ids, gran, toc, max_cids, &mut out)
        }
        PostingIntersection::UnitBitset(bits) => {
            push_unit_bitset_capped(bits, gran, toc, max_cids, &mut out)
        }
        PostingIntersection::FrameIds(fids) => push_frame_ids_capped(fids, toc, max_cids, &mut out),
        PostingIntersection::FrameBitset(fbits) => {
            push_frame_bitset_capped(fbits, toc, max_cids, &mut out)
        }
    };
    if ok { Some(out) } else { None }
}

fn for_each_boundary_side_cid(
    side: &BoundarySideFilter,
    gran: PackPostingGranularity,
    toc: &PackToc,
    max_seen: usize,
    f: &mut impl FnMut(u32) -> bool,
) -> bool {
    let chunk_count = toc.chunks.len();
    let mut seen = 0usize;
    let mut emit = |cid: u32| -> bool {
        seen = seen.saturating_add(1);
        seen <= max_seen && f(cid)
    };
    let stream_frames = |fids: &[u32], emit: &mut dyn FnMut(u32) -> bool| -> bool {
        if toc.frames_contiguous() {
            for &fid in fids {
                if let Some(frame) = toc.frames.get(fid as usize)
                    && frame.chunk_count > 0
                {
                    let start = frame.first_chunk_id as usize;
                    let end = start
                        .saturating_add(frame.chunk_count as usize)
                        .min(chunk_count);
                    for cid in start..end {
                        if !emit(cid as u32) {
                            return false;
                        }
                    }
                }
            }
            true
        } else {
            for (cid, loc) in toc.chunks.iter().enumerate() {
                if fids.binary_search(&loc.frame_id).is_ok() && !emit(cid as u32) {
                    return false;
                }
            }
            true
        }
    };
    let stream_frame_bitset = |fbits: &[u8], emit: &mut dyn FnMut(u32) -> bool| -> bool {
        if toc.frames_contiguous() {
            for_each_bitset_byte_id_while(fbits, |fid| {
                if let Some(frame) = toc.frames.get(fid as usize)
                    && frame.chunk_count > 0
                {
                    let start = frame.first_chunk_id as usize;
                    let end = start
                        .saturating_add(frame.chunk_count as usize)
                        .min(chunk_count);
                    for cid in start..end {
                        if !emit(cid as u32) {
                            return false;
                        }
                    }
                }
                true
            })
        } else {
            for (cid, loc) in toc.chunks.iter().enumerate() {
                if bitset_bytes_get(fbits, loc.frame_id as usize) && !emit(cid as u32) {
                    return false;
                }
            }
            true
        }
    };

    match side {
        BoundarySideFilter::All => false,
        BoundarySideFilter::Empty => true,
        BoundarySideFilter::FrameIds(fids) => stream_frames(fids, &mut emit),
        BoundarySideFilter::FrameBitset(fbits) => stream_frame_bitset(fbits, &mut emit),
        BoundarySideFilter::UnitIds(ids) => match gran {
            PackPostingGranularity::Frame => stream_frames(ids, &mut emit),
            PackPostingGranularity::Block16 => {
                for &bid in ids {
                    let start = (bid as usize) << BLOCK16_SHIFT;
                    if start >= chunk_count {
                        continue;
                    }
                    let end = ((bid as usize + 1) << BLOCK16_SHIFT).min(chunk_count);
                    for cid in start..end {
                        if !emit(cid as u32) {
                            return false;
                        }
                    }
                }
                true
            }
            PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid => {
                for &cid in ids {
                    if (cid as usize) < chunk_count && !emit(cid) {
                        return false;
                    }
                }
                true
            }
        },
        BoundarySideFilter::UnitBitset(bits) => match gran {
            PackPostingGranularity::Frame => stream_frame_bitset(bits, &mut emit),
            PackPostingGranularity::Block16 => for_each_bitset_byte_id_while(bits, |bid| {
                let start = (bid as usize) << BLOCK16_SHIFT;
                if start >= chunk_count {
                    return true;
                }
                let end = ((bid as usize + 1) << BLOCK16_SHIFT).min(chunk_count);
                for cid in start..end {
                    if !emit(cid as u32) {
                        return false;
                    }
                }
                true
            }),
            PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid => {
                for_each_bitset_byte_id_while(bits, |cid| {
                    if (cid as usize) < chunk_count {
                        emit(cid)
                    } else {
                        true
                    }
                })
            }
        },
    }
}

fn edge_slice_matches_side(
    edge: &[u8],
    is_tail: bool,
    unicode_folded: bool,
    matcher: &mut NeedleMatcher,
    fold_buf: &mut String,
) -> bool {
    if edge.is_empty() {
        return false;
    }
    if !unicode_folded {
        return matcher.matches(edge);
    }
    let mut start = 0usize;
    if is_tail {
        while start < edge.len() && start < 3 && (edge[start] & 0xC0) == 0x80 {
            start += 1;
        }
    }
    let trimmed = &edge[start..];
    match std::str::from_utf8(trimmed) {
        Ok(s) => {
            unicode_lowercase_context_free_into(s, fold_buf);
            matcher.matches(fold_buf.as_bytes())
        }
        Err(e) if !is_tail && e.error_len().is_none() => {
            if let Ok(s) = std::str::from_utf8(&trimmed[..e.valid_up_to()]) {
                unicode_lowercase_context_free_into(s, fold_buf);
                matcher.matches(fold_buf.as_bytes())
            } else {
                true
            }
        }
        Err(_) => true,
    }
}

/// Outcome of streaming a [`BoundaryPairFilter`] against the pack's 63-byte [`FlatEdgeTable`].
pub(crate) enum SievedBoundary {
    Skip,
    Candidates(Vec<u32>),
    Fallback,
}

/// Streams the lowest-cost split of `bf` against the pack's 63-byte [`FlatEdgeTable`],
/// eliminating single-chunk and non-matching edge candidates without expanding full frames.
pub(crate) fn sieve_boundary_filter_with_edge_table(
    pack: &ChunkPackReader,
    bf: &BoundaryPairFilter,
    aligned_splits: &[BoundaryProbeSplit],
    case_insensitive: bool,
    max_pre_sieve_cids: usize,
    max_out_cids: usize,
) -> Result<SievedBoundary, FormatError> {
    if let Some(sieved) = precheck_sieve_boundary_filter(bf, aligned_splits) {
        return Ok(sieved);
    }
    let edge_table = pack.read_edge_table_flat()?;
    Ok(sieve_boundary_filter_with_loaded_edge_table(
        pack.toc(),
        &edge_table,
        bf,
        aligned_splits,
        case_insensitive,
        max_pre_sieve_cids,
        max_out_cids,
    ))
}

/// Pre-load check of [`sieve_boundary_filter_with_edge_table`]: `Some` when the outcome is
/// already known without the `FlatEdgeTable`, `None` when the table must be loaded.
fn precheck_sieve_boundary_filter(
    bf: &BoundaryPairFilter,
    aligned_splits: &[BoundaryProbeSplit],
) -> Option<SievedBoundary> {
    let BoundaryPairFilter::Sides {
        splits,
        unindexed_frames,
        ..
    } = bf
    else {
        return Some(SievedBoundary::Skip);
    };
    if !unindexed_frames.is_empty() || splits.is_empty() || splits.len() != aligned_splits.len() {
        return Some(SievedBoundary::Fallback);
    }
    None
}

/// Post-load body of [`sieve_boundary_filter_with_edge_table`]. Performs no I/O.
fn sieve_boundary_filter_with_loaded_edge_table(
    toc: &PackToc,
    edge_table: &FlatEdgeTable,
    bf: &BoundaryPairFilter,
    aligned_splits: &[BoundaryProbeSplit],
    case_insensitive: bool,
    max_pre_sieve_cids: usize,
    max_out_cids: usize,
) -> SievedBoundary {
    let BoundaryPairFilter::Sides {
        granularity,
        splits,
        ..
    } = bf
    else {
        return SievedBoundary::Skip;
    };
    // `build_boundary_pair_filter_with_splits` already sorts splits by ascending estimated hits.
    let (Some((left_side, right_side)), Some(ps)) = (splits.first(), aligned_splits.first()) else {
        return SievedBoundary::Fallback;
    };
    let mut out: Vec<u32> = Vec::new();
    let mut fold_buf = String::new();
    let mut left_matcher =
        NeedleMatcher::new(&ps.left_bytes, !ps.unicode_folded && case_insensitive);
    let left_ok = for_each_boundary_side_cid(
        left_side,
        *granularity,
        toc,
        max_pre_sieve_cids,
        &mut |cid| {
            if edge_slice_matches_side(
                edge_table.tail(cid),
                true,
                ps.unicode_folded,
                &mut left_matcher,
                &mut fold_buf,
            ) {
                out.push(cid);
                if out.len() > max_out_cids {
                    return false;
                }
            }
            true
        },
    );
    if !left_ok {
        return SievedBoundary::Fallback;
    }

    let mut right_matcher =
        NeedleMatcher::new(&ps.right_bytes, !ps.unicode_folded && case_insensitive);
    let right_cap = max_out_cids.saturating_mul(2);
    let right_ok = for_each_boundary_side_cid(
        right_side,
        *granularity,
        toc,
        max_pre_sieve_cids,
        &mut |cid| {
            if edge_slice_matches_side(
                edge_table.head(cid),
                false,
                ps.unicode_folded,
                &mut right_matcher,
                &mut fold_buf,
            ) {
                out.push(cid);
                if out.len() > right_cap {
                    return false;
                }
            }
            true
        },
    );
    if !right_ok {
        return SievedBoundary::Fallback;
    }

    out.sort_unstable();
    out.dedup();
    if out.is_empty() {
        SievedBoundary::Skip
    } else if out.len() > max_out_cids {
        SievedBoundary::Fallback
    } else {
        SievedBoundary::Candidates(out)
    }
}

const CR01_MAX_PB02_SURVIVING_CIDS: usize = 16_384;
const CR01_MAX_CANDIDATE_CIDS: usize = 2_048;

fn resolve_cr01_boundary_plan(
    pack: &ChunkPackReader,
    ts: &TrigramSectionData,
    no_edges: bool,
    needle: &[u8],
    case_insensitive: bool,
) -> Result<Option<Cr01BoundaryPlan>, FormatError> {
    let skip_boundary = no_edges
        || (needle.len() >= 5
            && pack_rejects_boundary_pigeonhole(ts.edge_blooms.as_ref(), needle, case_insensitive));
    if skip_boundary {
        return Ok(Some(Cr01BoundaryPlan::Skip));
    }

    if let Some(ref ep) = ts.edge_posting {
        match lookup_edge_posting_boundary(
            pack,
            ts,
            ep,
            needle,
            case_insensitive,
            CR01_MAX_CANDIDATE_CIDS,
        )? {
            EdgePostingBoundary::Skip => return Ok(Some(Cr01BoundaryPlan::Skip)),
            EdgePostingBoundary::Candidates {
                filter,
                cand_cids: Some(cand_cids),
                ..
            } => return Ok(Some(Cr01BoundaryPlan::Candidates { filter, cand_cids })),
            EdgePostingBoundary::Candidates {
                filter,
                aligned_splits,
                cand_cids: None,
            } => {
                if !pack.supports_parallel_local_reads() && !pack.edge_table_is_cached() {
                    return Ok(None);
                }
                return match sieve_boundary_filter_with_edge_table(
                    pack,
                    &filter,
                    &aligned_splits,
                    case_insensitive,
                    65_536,
                    CR01_MAX_CANDIDATE_CIDS,
                )? {
                    SievedBoundary::Skip => Ok(Some(Cr01BoundaryPlan::Skip)),
                    SievedBoundary::Candidates(cand_cids) => {
                        Ok(Some(Cr01BoundaryPlan::Candidates { filter, cand_cids }))
                    }
                    SievedBoundary::Fallback => Ok(None),
                };
            }
            EdgePostingBoundary::Fallback => {}
        }
    }

    match build_boundary_pair_filter_from_main_pb02(pack, ts, needle, case_insensitive)? {
        Some((filter, aligned_splits)) => {
            match sieve_boundary_filter_with_edge_table(
                pack,
                &filter,
                &aligned_splits,
                case_insensitive,
                65_536,
                CR01_MAX_CANDIDATE_CIDS,
            )? {
                SievedBoundary::Skip => Ok(Some(Cr01BoundaryPlan::Skip)),
                SievedBoundary::Candidates(cand_cids) => {
                    Ok(Some(Cr01BoundaryPlan::Candidates { filter, cand_cids }))
                }
                SievedBoundary::Fallback => Ok(None),
            }
        }
        None => Ok(None),
    }
}

/// Boundary-pair plan for `CR01` short-needle evaluation.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) enum Cr01BoundaryPlan {
    Skip,
    Candidates {
        filter: BoundaryPairFilter,
        cand_cids: Vec<u32>,
    },
}

/// Hoisted `.ctpk` search plan evaluated ONCE per `PayloadOrGroup` for `CR01`-equipped columns.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) enum Cr01PackPlan {
    Short {
        matched_cids: Vec<u32>,
        boundary: Cr01BoundaryPlan,
    },
    Long {
        cand_cids: Vec<u32>,
    },
}

/// Computes the `.ctpk` `CR01` candidate chunk plan once per `PayloadOrGroup`, returning `Ok(None)`
/// when the query/pack must fall back to `FlatPayloadRefs`.
pub(crate) fn prepare_cr01_pack_plan(
    pack: &ChunkPackReader,
    needle: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<Option<Cr01PackPlan>, FormatError> {
    if !pack.supports_parallel_local_reads() || read_threads <= 1 {
        let mut stepper = Cr01PackPlanStepper::new(
            needle.to_vec(),
            case_insensitive,
            read_threads,
            pack.is_remote(),
            pack.retained_tail_start(),
        );
        let mut wave = stepper.step(pack, cancel)?;
        while let PackSearchWave::NeedRanges(ranges) = wave {
            let bufs = pack.read_pack_ranges_raw(&ranges)?;
            stepper.feed(bufs)?;
            wave = stepper.step(pack, cancel)?;
        }
        return Ok(stepper.into_result());
    }
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FormatError::Cancelled);
    }
    if needle.is_empty() || pack.toc().postscript.trigram_len == 0 {
        return Ok(None);
    }
    let ts = pack.trigram_section_cached()?;
    let Some(ref meta) = ts.posting_meta else {
        return Ok(None);
    };
    if !ts.unindexed_frames.is_empty() {
        return Ok(None);
    }

    let pack_chunk_count = pack.toc().chunks.len();
    let ps = pack.postscript();
    let no_edges = ps.edge_table_len == 0;
    let max_probes = if pack.supports_parallel_local_reads() {
        MAX_LOCAL_POSTING_PROBES
    } else {
        MAX_REMOTE_POSTING_PROBES
    };
    let max_match = max_haystack_match_bytes(needle, case_insensitive);

    if max_match <= MAX_EDGE_NEEDLE_LEN {
        let probes = extract_needle_trigram_probes(needle, case_insensitive);
        if probes.is_empty() {
            return Ok(None);
        }

        let surviving_cids: Vec<u32> = if pack_bloom_rejects_probes(ts, &probes) {
            Vec::new()
        } else {
            let (exact, disj) = select_probe_subset(&probes, max_probes);
            let intersection = load_and_intersect_probes(pack, meta, &exact, &disj)?;
            let Some(cids) = expand_posting_intersection_cids(
                &intersection,
                meta.granularity,
                pack.toc(),
                CR01_MAX_PB02_SURVIVING_CIDS,
            ) else {
                return Ok(None);
            };
            cids
        };

        let Some(boundary) =
            resolve_cr01_boundary_plan(pack, ts, no_edges, needle, case_insensitive)?
        else {
            return Ok(None);
        };

        let matched_cids = if surviving_cids.is_empty() {
            Vec::new()
        } else {
            let bitset_words = pack_chunk_count.div_ceil(64);
            let (matched_bits, any_matched) = scan_short_needle_step_a(
                pack,
                &surviving_cids,
                bitset_words,
                needle,
                case_insensitive,
                read_threads,
                None,
                cancel,
                |_| SameFrameSiblings::empty(),
            )?;
            if any_matched {
                collect_set_bits(&matched_bits)
            } else {
                Vec::new()
            }
        };

        Ok(Some(Cr01PackPlan::Short {
            matched_cids,
            boundary,
        }))
    } else {
        let Some(window) =
            select_best_short_window_with_trigram(Some(ts), needle, case_insensitive)
        else {
            return Ok(None);
        };
        let w_probes = extract_needle_trigram_probes(window, case_insensitive);
        if w_probes.is_empty() {
            return Ok(None);
        }
        let w_max_match = max_haystack_match_bytes(window, case_insensitive);

        let w_surviving_cids: Vec<u32> = if pack_bloom_rejects_probes(ts, &w_probes) {
            Vec::new()
        } else {
            let (exact, disj) = select_probe_subset(&w_probes, max_probes);
            let intersection = load_and_intersect_probes(pack, meta, &exact, &disj)?;
            let Some(cids) = expand_posting_intersection_cids(
                &intersection,
                meta.granularity,
                pack.toc(),
                CR01_MAX_PB02_SURVIVING_CIDS,
            ) else {
                return Ok(None);
            };
            cids
        };

        if !tiny_middle_sound_for_window(
            pack,
            ts,
            no_edges,
            pack.toc().min_chunk_raw_len as usize,
            w_max_match,
        )? {
            return Ok(None);
        }

        let Some(w_boundary_plan) =
            resolve_cr01_boundary_plan(pack, ts, no_edges, window, case_insensitive)?
        else {
            return Ok(None);
        };
        let w_boundary_cids = match w_boundary_plan {
            Cr01BoundaryPlan::Skip => Vec::new(),
            Cr01BoundaryPlan::Candidates { cand_cids, .. } => cand_cids,
        };

        let w_matched_cids = if w_surviving_cids.is_empty() {
            Vec::new()
        } else {
            let bitset_words = pack_chunk_count.div_ceil(64);
            let (w_matched_bits, w_any_matched) = scan_short_needle_step_a(
                pack,
                &w_surviving_cids,
                bitset_words,
                window,
                case_insensitive,
                read_threads,
                None,
                cancel,
                |_| SameFrameSiblings::empty(),
            )?;
            if w_any_matched {
                collect_set_bits(&w_matched_bits)
            } else {
                Vec::new()
            }
        };
        if w_matched_cids.len() > CR01_MAX_CANDIDATE_CIDS {
            return Ok(None);
        }

        let mut cand_cids = w_matched_cids;
        if !w_boundary_cids.is_empty() {
            cand_cids.extend_from_slice(&w_boundary_cids);
            cand_cids.sort_unstable();
            cand_cids.dedup();
        }
        Ok(Some(Cr01PackPlan::Long { cand_cids }))
    }
}

/// Next pack byte-range wave needed by a pure-sync pack search stepper (`Cr01PackPlanStepper`).
#[derive(Debug)]
pub(crate) enum PackSearchWave {
    /// Fetch these exact pack-relative byte ranges (already coalesced when the stepper coalesces remote
    /// waves) and pass the resulting `Vec<Bytes>` to `feed`.
    NeedRanges(Vec<Range<u64>>),
    /// Finished: call `into_result`.
    Done,
}

/// One pack byte-range wave shared by the pack search steppers. The raw ranges are validated up front;
/// a coalesced remote wave remembers the plan that unpacks its spans; an empty wave resolves without a yield.
struct PendingPackWave {
    ranges: Vec<Range<u64>>,
    coalesced: Option<PackCoalescedPlan>,
    /// The ranges to yield: `plan.spans` when coalesced, else `ranges`.
    spans: Vec<Range<u64>>,
}

enum PackWaveStart {
    Ready(Vec<Bytes>),
    Need(PendingPackWave),
}

impl PendingPackWave {
    fn begin(
        ranges: Vec<Range<u64>>,
        coalesce_remote: bool,
        retained_tail_start: Option<u64>,
    ) -> Result<PackWaveStart, FormatError> {
        if ranges.iter().any(|r| r.start > r.end) {
            return Err(FormatError::Corrupt {
                reason: "inverted pack read range",
            });
        }
        if ranges.is_empty() {
            return Ok(PackWaveStart::Ready(Vec::new()));
        }
        if coalesce_remote && ranges.len() > 1 {
            let plan =
                plan_pack_coalesced_ranges(&ranges, retained_tail_start, PackCoalesceMode::Scan)?;
            if plan.spans.is_empty() {
                let out = unpack_pack_coalesced_ranges(&ranges, &plan, Vec::new())?;
                return Ok(PackWaveStart::Ready(out));
            }
            let spans = plan.spans.clone();
            return Ok(PackWaveStart::Need(PendingPackWave {
                ranges,
                coalesced: Some(plan),
                spans,
            }));
        }
        let spans = ranges.clone();
        Ok(PackWaveStart::Need(PendingPackWave {
            ranges,
            coalesced: None,
            spans,
        }))
    }

    /// Turns the fetched buffers (one per `spans` entry) into one `Bytes` per input range.
    fn finish(self, bufs: Vec<Bytes>) -> Result<Vec<Bytes>, FormatError> {
        match self.coalesced {
            Some(plan) => unpack_pack_coalesced_ranges(&self.ranges, &plan, bufs),
            None => {
                if bufs.len() != self.ranges.len() {
                    return Err(FormatError::Corrupt {
                        reason: "pack wave buffer count mismatch",
                    });
                }
                for (r, buf) in self.ranges.iter().zip(&bufs) {
                    if r.end.checked_sub(r.start) != Some(buf.len() as u64) {
                        return Err(FormatError::Corrupt {
                            reason: "pack wave buffer length mismatch",
                        });
                    }
                }
                Ok(bufs)
            }
        }
    }
}

/// `TS03` posting index of a loaded trigram section, or a `Corrupt` error when a resumed wave finds none.
fn posting_meta_of(ts: &TrigramSectionData) -> Result<&PostingIndexMeta, FormatError> {
    ts.posting_meta.as_ref().ok_or(FormatError::Corrupt {
        reason: "cr01 pack plan stepper lost the posting index",
    })
}

fn take_wave_input(input: Option<Vec<Bytes>>) -> Result<Vec<Bytes>, FormatError> {
    input.ok_or(FormatError::Corrupt {
        reason: "cr01 pack plan stepper resumed without fetched bytes",
    })
}

/// Slices the inline pack section `inline` at each missing bucket's relative range.
fn slice_inline_buckets(
    inline: &Bytes,
    rels: impl Iterator<Item = Range<u32>>,
    reason: &'static str,
) -> Result<Vec<Bytes>, FormatError> {
    let mut out = Vec::new();
    for rel in rels {
        let (start, end) = (rel.start as usize, rel.end as usize);
        if inline.get(start..end).is_none() {
            return Err(FormatError::Corrupt { reason });
        }
        out.push(inline.slice(start..end));
    }
    Ok(out)
}

/// The pigeonhole probe splits of a boundary and their per-side bucket plans.
struct BoundarySplits {
    probe_splits: Vec<BoundaryProbeSplit>,
    split_plans: Vec<(BoundarySidePlan, BoundarySidePlan)>,
}

/// Maximum `FlatEdgeTable` stored size (`256 KiB`) piggybacked onto a remote short-needle
/// `Cr01Stage::Frames` wave when `EB01` produced non-empty boundary candidates.
const CR01_PIGGYBACK_EDGE_TABLE_MAX_BYTES: u64 = 256 * 1024;

/// One `EB01` boundary evaluation: its splits and the sorted, deduplicated tail and head bucket ids.
struct Eb01Bids {
    splits: BoundarySplits,
    tail_bids: Vec<u16>,
    head_bids: Vec<u16>,
}

/// Optional `EB01` bucket fetch fused into the same pack wave as `PB02`.
struct FusedEb01Fetch {
    plan: EdgePostingBucketPlan,
    bids: Eb01Bids,
    /// Number of ranges appended after `PB02`'s `plan.missing.len()` ranges.
    range_count: usize,
}

/// Plans an optional `EB01` bucket fetch to fuse into the same pack wave as `PB02`.
fn plan_fused_eb01_fetch(
    pack: &ChunkPackReader,
    ts: &TrigramSectionData,
    needle: &[u8],
    case_insensitive: bool,
    parallel_local: bool,
    ranges: &mut Vec<Range<u64>>,
) -> Result<Option<FusedEb01Fetch>, FormatError> {
    let Some(ref ep) = ts.edge_posting else {
        return Ok(None);
    };
    let EdgePostingBoundaryPlan::NeedBuckets {
        probe_splits,
        split_plans,
        tail_bids,
        head_bids,
    } = plan_edge_posting_boundary(
        pack.postscript(),
        ts,
        ep,
        needle,
        case_insensitive,
        parallel_local,
    )
    else {
        return Ok(None);
    };
    if tail_bids.is_empty() && head_bids.is_empty() {
        return Ok(None);
    }
    let eb_plan = pack.plan_edge_posting_bucket_ranges(ts, &tail_bids, &head_bids)?;
    if eb_plan.missing.is_empty() {
        return Ok(None);
    }
    let range_count = eb_plan.missing.len();
    ranges.extend(eb_plan.missing.iter().map(|m| m.range.clone()));
    Ok(Some(FusedEb01Fetch {
        plan: eb_plan,
        bids: Eb01Bids {
            splits: BoundarySplits {
                probe_splits,
                split_plans,
            },
            tail_bids,
            head_bids,
        },
        range_count,
    }))
}

/// Splits off and installs the trailing `EB01` bucket bytes from a fused `PB02+EB01` wave.
fn install_fused_eb01_from_wave(
    pack: &ChunkPackReader,
    bufs: &mut Vec<Bytes>,
    eb: FusedEb01Fetch,
) -> Result<(Eb01Bids, EdgePostingBuckets), FormatError> {
    if bufs.len() < eb.range_count {
        return Err(FormatError::Corrupt {
            reason: "fused PB02+EB01 wave short buffer count",
        });
    }
    let eb_bufs = bufs.split_off(bufs.len() - eb.range_count);
    let eb_buckets = pack.install_edge_posting_buckets(eb.plan, eb_bufs)?;
    Ok((eb.bids, eb_buckets))
}

/// `PB02` buckets awaited for the main probes of the short needle or the long window.
struct PostingWait {
    plan: PostingBucketPlan,
    bids: Vec<u16>,
    exact: Vec<u32>,
    disj: Vec<TrigramAlt>,
    fused_eb01: Option<FusedEb01Fetch>,
}

/// `EB01` buckets awaited for a boundary evaluation.
struct Eb01Wait {
    plan: EdgePostingBucketPlan,
    bids: Eb01Bids,
}

/// Scored `EB01` splits awaiting the `FlatEdgeTable` that refines their candidates.
struct Eb01Scored {
    sides: Vec<(BoundarySideFilter, BoundarySideFilter)>,
    aligned_splits: Vec<BoundaryProbeSplit>,
    best_est: usize,
}

/// A boundary filter awaiting the `FlatEdgeTable` that sieves its candidates.
struct SieveWait {
    filter: BoundaryPairFilter,
    aligned_splits: Vec<BoundaryProbeSplit>,
}

/// Main `PB02` buckets awaited for a boundary filter.
struct MainPb02Wait {
    plan: PostingBucketPlan,
    splits: BoundarySplits,
    all_bids: Vec<u16>,
}

/// Frame groups awaiting their frames (and any trailing dictionary or piggybacked edge table).
struct FramesWait {
    frame_groups: Vec<(u32, Vec<u32>)>,
    dict: Option<Arc<PackDecoderDict>>,
    has_trailing_dict: bool,
    has_trailing_edge_table: bool,
}

/// Where the stepper resumes. Waves are awaited from `Working` stages; `Resume` variants consume the
/// bytes of the wave they await. Every variant is boxed where it holds more than one value.
enum Cr01Stage {
    /// Cancel check, empty-needle and `TS03` presence checks, then the `TS03` wave.
    Start,
    /// Resume: install the `TS03` bytes.
    Trigram,
    /// `TS03` is cached: choose the needle or window, check `tiny_middle` on long needles, then plan postings.
    AfterTrigram,
    /// `TS03` and `tiny_middle` passed: plan the main `PB02` (and optional fused `EB01`) wave.
    PlanPostings,
    /// Resume: decode the main `PB02` (and optional fused `EB01`) buckets into the surviving chunk ids.
    Posting(Box<PostingWait>),
    /// Resume: install the `FlatEdgeTable` for the tiny-middle check.
    TinyEdgeTable,
    /// Resolve the boundary plan: `EB01` first, then the main `PB02` filter.
    Boundary,
    /// Resume: decode the `EB01` buckets and evaluate the splits.
    Eb01(Box<Eb01Wait>),
    /// Resume: install the `FlatEdgeTable` that refines the best `EB01` split.
    Eb01Table(Box<Eb01Scored>),
    /// Resume: install the `FlatEdgeTable` that sieves a boundary filter.
    SieveTable(Box<SieveWait>),
    /// Resume: decode the main `PB02` buckets for the boundary filter.
    MainPb02(Box<MainPb02Wait>),
    /// Prepare the frame groups of the surviving chunks, then their frame wave.
    Frames,
    /// Resume: install any trailing dictionary and/or piggybacked `FlatEdgeTable`, scan the frames, and finish the plan.
    FramesResume(Box<FramesWait>),
}

/// Outcome of one stage: the next stage, a wave to await (resuming into a stage), or the final plan.
enum Cr01Flow {
    Next(Cr01Stage),
    Wait(PackWaveStart, Cr01Stage),
    Done(Option<Cr01PackPlan>),
}

struct AwaitingWave {
    wave: PendingPackWave,
    resume: Cr01Stage,
}

enum Cr01State {
    /// The next `step` runs `Cr01Stage` with no fetched bytes.
    Working(Cr01Stage),
    /// The stepper is waiting for `feed` with the bytes of `wave`.
    Awaiting(Box<AwaitingWave>),
    /// The fetched bytes are ready, resumed by the next `step`.
    Fed(Vec<Bytes>, Cr01Stage),
    Done(Option<Cr01PackPlan>),
    /// Sticky after any error or misuse that leaves the stepper unable to continue.
    Failed,
}

/// Owned `'static + Send` wave driver for `prepare_cr01_pack_plan`: the same reads, in the same order,
/// with the same results, as the synchronous path, but yielding each pack wave to the caller.
/// Manual privacy-safe `fmt::Debug`: it never prints the needle.
///
/// `coalesce_remote` and `retained_tail_start` are explicit so that a caller whose pack reader is not
/// itself remote still coalesces the waves of a remote pack.
pub(crate) struct Cr01PackPlanStepper {
    needle: Vec<u8>,
    case_insensitive: bool,
    read_threads: usize,
    coalesce_remote: bool,
    retained_tail_start: Option<u64>,
    /// The needle itself, or the best short window of a needle longer than `MAX_EDGE_NEEDLE_LEN`.
    active: Vec<u8>,
    /// Whether `active` is a window of a long needle (the `Cr01PackPlan::Long` path).
    long: bool,
    /// Chunk ids that survive the main `PB02` probes of `active`.
    surviving: Vec<u32>,
    boundary: Option<Cr01BoundaryPlan>,
    precomputed_eb01: Option<(Eb01Bids, EdgePostingBuckets)>,
    state: Cr01State,
}

impl fmt::Debug for Cr01PackPlanStepper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match &self.state {
            Cr01State::Working(_) => "working",
            Cr01State::Awaiting(_) => "awaiting",
            Cr01State::Fed(..) => "fed",
            Cr01State::Done(_) => "done",
            Cr01State::Failed => "failed",
        };
        f.debug_struct("Cr01PackPlanStepper")
            .field("state", &state)
            .field("needle_len", &self.needle.len())
            .field("case_insensitive", &self.case_insensitive)
            .field("read_threads", &self.read_threads)
            .field("coalesce_remote", &self.coalesce_remote)
            .field("long", &self.long)
            .finish()
    }
}

impl Cr01PackPlanStepper {
    pub(crate) fn new(
        needle: Vec<u8>,
        case_insensitive: bool,
        read_threads: usize,
        coalesce_remote: bool,
        retained_tail_start: Option<u64>,
    ) -> Self {
        Self {
            needle,
            case_insensitive,
            read_threads,
            coalesce_remote,
            retained_tail_start,
            active: Vec::new(),
            long: false,
            surviving: Vec::new(),
            boundary: None,
            precomputed_eb01: None,
            state: Cr01State::Working(Cr01Stage::Start),
        }
    }

    /// Advances to the next pack wave or to `Done`. While a wave is awaiting `feed`, returns the same
    /// wave again without re-running any work. An error leaves the stepper `Failed`.
    pub(crate) fn step(
        &mut self,
        pack: &ChunkPackReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<PackSearchWave, FormatError> {
        match &self.state {
            Cr01State::Awaiting(aw) => {
                return Ok(PackSearchWave::NeedRanges(aw.wave.spans.clone()));
            }
            Cr01State::Done(_) => return Ok(PackSearchWave::Done),
            Cr01State::Failed => {
                return Err(FormatError::Corrupt {
                    reason: "cr01 pack plan stepper already failed",
                });
            }
            Cr01State::Working(_) | Cr01State::Fed(..) => {}
        }
        let (mut stage, mut input) = match std::mem::replace(&mut self.state, Cr01State::Failed) {
            Cr01State::Working(stage) => (stage, None),
            Cr01State::Fed(bufs, stage) => (stage, Some(bufs)),
            other => {
                // Unreachable: the states that are not `Working` or `Fed` returned above.
                self.state = other;
                return Err(FormatError::Corrupt {
                    reason: "cr01 pack plan stepper cannot step in this state",
                });
            }
        };
        loop {
            // Every working-state entry checks `cancel`, so a cancel lands between any two waves.
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            match self.run(pack, cancel, stage, input.take())? {
                Cr01Flow::Next(next) => stage = next,
                Cr01Flow::Wait(PackWaveStart::Ready(bufs), resume) => {
                    stage = resume;
                    input = Some(bufs);
                }
                Cr01Flow::Wait(PackWaveStart::Need(wave), resume) => {
                    let spans = wave.spans.clone();
                    self.state = Cr01State::Awaiting(Box::new(AwaitingWave { wave, resume }));
                    return Ok(PackSearchWave::NeedRanges(spans));
                }
                Cr01Flow::Done(plan) => {
                    self.state = Cr01State::Done(plan);
                    return Ok(PackSearchWave::Done);
                }
            }
        }
    }

    /// Delivers the bytes of the wave last returned by `step`. Feeding when no wave is awaiting restores
    /// the previous state and returns `Corrupt`; wrong buffers make the stepper `Failed`.
    pub(crate) fn feed(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError> {
        match std::mem::replace(&mut self.state, Cr01State::Failed) {
            Cr01State::Awaiting(aw) => {
                let AwaitingWave { wave, resume } = *aw;
                let out = wave.finish(bufs)?;
                self.state = Cr01State::Fed(out, resume);
                Ok(())
            }
            other => {
                self.state = other;
                Err(FormatError::Corrupt {
                    reason: "cr01 pack plan stepper is not awaiting pack ranges",
                })
            }
        }
    }

    /// The plan when `Done`, `None` otherwise (and for `None` plans, which fall back to `FlatPayloadRefs`).
    pub(crate) fn into_result(self) -> Option<Cr01PackPlan> {
        match self.state {
            Cr01State::Done(plan) => plan,
            _ => None,
        }
    }

    fn wait(&self, ranges: Vec<Range<u64>>, resume: Cr01Stage) -> Result<Cr01Flow, FormatError> {
        Ok(Cr01Flow::Wait(
            PendingPackWave::begin(ranges, self.coalesce_remote, self.retained_tail_start)?,
            resume,
        ))
    }

    fn set_boundary(&mut self, boundary: Cr01BoundaryPlan) -> Cr01Flow {
        self.boundary = Some(boundary);
        Cr01Flow::Next(Cr01Stage::Frames)
    }

    fn set_surviving(
        &mut self,
        pack: &ChunkPackReader,
        meta: &PostingIndexMeta,
        inter: &PostingIntersection,
    ) -> Result<Cr01Flow, FormatError> {
        match expand_posting_intersection_cids(
            inter,
            meta.granularity,
            pack.toc(),
            CR01_MAX_PB02_SURVIVING_CIDS,
        ) {
            Some(cids) => {
                self.surviving = cids;
                Ok(Cr01Flow::Next(Cr01Stage::Boundary))
            }
            None => Ok(Cr01Flow::Done(None)),
        }
    }

    fn run(
        &mut self,
        pack: &ChunkPackReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
        stage: Cr01Stage,
        input: Option<Vec<Bytes>>,
    ) -> Result<Cr01Flow, FormatError> {
        let ci = self.case_insensitive;
        match stage {
            Cr01Stage::Start => {
                if self.needle.is_empty() || pack.toc().postscript.trigram_len == 0 {
                    return Ok(Cr01Flow::Done(None));
                }
                if pack.toc().cached_trigram_section().is_some() {
                    return Ok(Cr01Flow::Next(Cr01Stage::AfterTrigram));
                }
                match pack.plan_trigram_range()? {
                    Some(range) => self.wait(vec![range], Cr01Stage::Trigram),
                    None => {
                        pack.install_trigram_section(None)?;
                        Ok(Cr01Flow::Next(Cr01Stage::AfterTrigram))
                    }
                }
            }
            Cr01Stage::Trigram => {
                let bufs = take_wave_input(input)?;
                let first = bufs.first().ok_or(FormatError::Corrupt {
                    reason: "cr01 trigram wave returned no buffer",
                })?;
                pack.install_trigram_section(Some(first.as_ref()))?;
                Ok(Cr01Flow::Next(Cr01Stage::AfterTrigram))
            }
            Cr01Stage::AfterTrigram => {
                let ts = pack.trigram_section_cached()?;
                if ts.posting_meta.is_none() || !ts.unindexed_frames.is_empty() {
                    return Ok(Cr01Flow::Done(None));
                }
                let long = max_haystack_match_bytes(&self.needle, ci) > MAX_EDGE_NEEDLE_LEN;
                let active = if long {
                    match select_best_short_window_with_trigram(Some(ts), &self.needle, ci) {
                        Some(window) => window.to_vec(),
                        None => return Ok(Cr01Flow::Done(None)),
                    }
                } else {
                    self.needle.clone()
                };
                let probes = extract_needle_trigram_probes(&active, ci);
                if probes.is_empty() {
                    return Ok(Cr01Flow::Done(None));
                }
                self.long = long;
                self.active = active;
                if !self.long {
                    return Ok(Cr01Flow::Next(Cr01Stage::PlanPostings));
                }
                let no_edges = pack.postscript().edge_table_len == 0;
                let w_max_match = max_haystack_match_bytes(&self.active, ci);
                match tiny_middle_sound_without_edge_table(
                    ts,
                    no_edges,
                    pack.toc().min_chunk_raw_len as usize,
                    w_max_match,
                ) {
                    Some(true) => Ok(Cr01Flow::Next(Cr01Stage::PlanPostings)),
                    Some(false) => Ok(Cr01Flow::Done(None)),
                    None => match pack.plan_edge_table_range()? {
                        Some(range) => self.wait(vec![range], Cr01Stage::TinyEdgeTable),
                        None => {
                            let et = pack.install_edge_table(None)?;
                            if et.min_middle_chunk_raw_len() as usize >= w_max_match {
                                Ok(Cr01Flow::Next(Cr01Stage::PlanPostings))
                            } else {
                                Ok(Cr01Flow::Done(None))
                            }
                        }
                    },
                }
            }
            Cr01Stage::PlanPostings => {
                let ts = pack.trigram_section_cached()?;
                let meta = posting_meta_of(ts)?;
                let probes = extract_needle_trigram_probes(&self.active, ci);
                if pack_bloom_rejects_probes(ts, &probes) {
                    self.surviving = Vec::new();
                    return Ok(Cr01Flow::Next(Cr01Stage::Boundary));
                }
                let max_probes = if pack.supports_parallel_local_reads() {
                    MAX_LOCAL_POSTING_PROBES
                } else {
                    MAX_REMOTE_POSTING_PROBES
                };
                let (exact, disj) = select_probe_subset(&probes, max_probes);
                let bids = posting_bucket_ids_for_probes(meta, &exact, &disj);
                if bids.is_empty() {
                    return self.set_surviving(pack, meta, &PostingIntersection::All);
                }
                let plan = pack.plan_posting_bucket_ranges(ts, &bids)?;
                if plan.missing.is_empty() {
                    let buckets = pack.install_posting_buckets(plan, Vec::new())?;
                    let inter = intersect_from_bucket_slice(
                        pack.toc(),
                        meta,
                        &bids,
                        &buckets,
                        &exact,
                        &disj,
                    )?;
                    return self.set_surviving(pack, meta, &inter);
                }
                if let Some(inline) = pack.inline_posting() {
                    let fetched = slice_inline_buckets(
                        inline,
                        plan.missing.iter().map(|m| m.rel.clone()),
                        "inline posting bucket out of bounds",
                    )?;
                    let buckets = pack.install_posting_buckets(plan, fetched)?;
                    let inter = intersect_from_bucket_slice(
                        pack.toc(),
                        meta,
                        &bids,
                        &buckets,
                        &exact,
                        &disj,
                    )?;
                    return self.set_surviving(pack, meta, &inter);
                }
                let mut ranges: Vec<Range<u64>> =
                    plan.missing.iter().map(|m| m.range.clone()).collect();
                let no_edges = pack.postscript().edge_table_len == 0;
                let skip_boundary = no_edges
                    || (self.active.len() >= 5
                        && pack_rejects_boundary_pigeonhole(
                            ts.edge_blooms.as_ref(),
                            &self.active,
                            ci,
                        ));
                let fused_eb01 = if skip_boundary {
                    None
                } else {
                    plan_fused_eb01_fetch(
                        pack,
                        ts,
                        &self.active,
                        ci,
                        pack.supports_parallel_local_reads(),
                        &mut ranges,
                    )?
                };
                self.wait(
                    ranges,
                    Cr01Stage::Posting(Box::new(PostingWait {
                        plan,
                        bids,
                        exact,
                        disj,
                        fused_eb01,
                    })),
                )
            }
            Cr01Stage::Posting(w) => {
                let PostingWait {
                    plan,
                    bids,
                    exact,
                    disj,
                    fused_eb01,
                } = *w;
                let mut bufs = take_wave_input(input)?;
                let ts = pack.trigram_section_cached()?;
                let meta = posting_meta_of(ts)?;
                if let Some(eb) = fused_eb01 {
                    // Install and cache EB01 buckets before `set_surviving` so cap bailouts keep them cached.
                    self.precomputed_eb01 =
                        Some(install_fused_eb01_from_wave(pack, &mut bufs, eb)?);
                }
                let buckets = pack.install_posting_buckets(plan, bufs)?;
                let inter =
                    intersect_from_bucket_slice(pack.toc(), meta, &bids, &buckets, &exact, &disj)?;
                self.set_surviving(pack, meta, &inter)
            }
            Cr01Stage::TinyEdgeTable => {
                let bufs = take_wave_input(input)?;
                let et = pack.install_edge_table(bufs.into_iter().next())?;
                let w_max_match = max_haystack_match_bytes(&self.active, ci);
                if et.min_middle_chunk_raw_len() as usize >= w_max_match {
                    Ok(Cr01Flow::Next(Cr01Stage::PlanPostings))
                } else {
                    Ok(Cr01Flow::Done(None))
                }
            }
            Cr01Stage::Boundary => {
                let ts = pack.trigram_section_cached()?;
                if let Some((bids, buckets)) = self.precomputed_eb01.take() {
                    let ep = ts.edge_posting.as_ref().ok_or(FormatError::Corrupt {
                        reason: "cr01 pack plan stepper lost the edge posting index",
                    })?;
                    return self.eb01_eval(pack, ts, ep, bids, buckets);
                }
                let no_edges = pack.postscript().edge_table_len == 0;
                let skip_boundary = no_edges
                    || (self.active.len() >= 5
                        && pack_rejects_boundary_pigeonhole(
                            ts.edge_blooms.as_ref(),
                            &self.active,
                            ci,
                        ));
                if skip_boundary {
                    return Ok(self.set_boundary(Cr01BoundaryPlan::Skip));
                }
                if let Some(ref ep) = ts.edge_posting {
                    match plan_edge_posting_boundary(
                        pack.postscript(),
                        ts,
                        ep,
                        &self.active,
                        ci,
                        pack.supports_parallel_local_reads(),
                    ) {
                        EdgePostingBoundaryPlan::Skip => {
                            return Ok(self.set_boundary(Cr01BoundaryPlan::Skip));
                        }
                        EdgePostingBoundaryPlan::Fallback => {}
                        EdgePostingBoundaryPlan::NeedBuckets {
                            probe_splits,
                            split_plans,
                            tail_bids,
                            head_bids,
                        } => {
                            let bids = Eb01Bids {
                                splits: BoundarySplits {
                                    probe_splits,
                                    split_plans,
                                },
                                tail_bids,
                                head_bids,
                            };
                            return self.eb01_fetch(pack, ts, ep, bids);
                        }
                    }
                }
                self.main_pb02_boundary(pack, ts)
            }
            Cr01Stage::Eb01(w) => {
                let Eb01Wait { plan, bids } = *w;
                let bufs = take_wave_input(input)?;
                let ts = pack.trigram_section_cached()?;
                let ep = ts.edge_posting.as_ref().ok_or(FormatError::Corrupt {
                    reason: "cr01 pack plan stepper lost the edge posting index",
                })?;
                let (tail_buckets, head_buckets) = pack.install_edge_posting_buckets(plan, bufs)?;
                self.eb01_eval(pack, ts, ep, bids, (tail_buckets, head_buckets))
            }
            Cr01Stage::Eb01Table(scored) => {
                let bufs = take_wave_input(input)?;
                let et = pack.install_edge_table(bufs.into_iter().next())?;
                let ts = pack.trigram_section_cached()?;
                self.eb01_finish(pack, ts, *scored, Some(et.as_ref()))
            }
            Cr01Stage::SieveTable(w) => {
                let SieveWait {
                    filter,
                    aligned_splits,
                } = *w;
                let bufs = take_wave_input(input)?;
                let et = pack.install_edge_table(bufs.into_iter().next())?;
                let sieved = sieve_boundary_filter_with_loaded_edge_table(
                    pack.toc(),
                    &et,
                    &filter,
                    &aligned_splits,
                    ci,
                    65_536,
                    CR01_MAX_CANDIDATE_CIDS,
                );
                self.sieve_outcome(sieved, filter)
            }
            Cr01Stage::MainPb02(w) => {
                let MainPb02Wait {
                    plan,
                    splits,
                    all_bids,
                } = *w;
                let bufs = take_wave_input(input)?;
                let ts = pack.trigram_section_cached()?;
                let buckets = pack.install_posting_buckets(plan, bufs)?;
                self.main_pb02_finish(pack, ts, splits, &all_bids, &buckets)
            }
            Cr01Stage::Frames => {
                if self.surviving.is_empty() {
                    return self.finish_plan(Vec::new());
                }
                let (frame_groups, mut ranges, dict, has_trailing_dict) =
                    pack.prepare_frame_chunk_groups(&self.surviving)?;
                let has_boundary_cands = matches!(
                    self.boundary,
                    Some(Cr01BoundaryPlan::Candidates { ref cand_cids, .. }) if !cand_cids.is_empty()
                );
                let mut has_trailing_edge_table = false;
                if self.coalesce_remote
                    && !self.long
                    && has_boundary_cands
                    && u64::from(pack.postscript().edge_table_len)
                        <= CR01_PIGGYBACK_EDGE_TABLE_MAX_BYTES
                    && let Some(et_range) = pack.plan_edge_table_range()?
                {
                    ranges.push(et_range);
                    has_trailing_edge_table = true;
                }
                self.wait(
                    ranges,
                    Cr01Stage::FramesResume(Box::new(FramesWait {
                        frame_groups,
                        dict,
                        has_trailing_dict,
                        has_trailing_edge_table,
                    })),
                )
            }
            Cr01Stage::FramesResume(w) => {
                let FramesWait {
                    frame_groups,
                    dict,
                    has_trailing_dict,
                    has_trailing_edge_table,
                } = *w;
                let mut bufs = take_wave_input(input)?;
                // Reverse push order: edge_table was pushed after dict, so pop edge_table first.
                if has_trailing_edge_table {
                    let et_bytes = bufs.pop().ok_or(FormatError::Corrupt {
                        reason: "read_ranges missing trailing piggybacked edge table",
                    })?;
                    let _ = pack.install_edge_table(Some(et_bytes))?;
                }
                let dict = if has_trailing_dict {
                    let dict_framed = bufs.pop().ok_or(FormatError::Corrupt {
                        reason: "read_ranges missing trailing pack dict range",
                    })?;
                    Some(pack.install_decoder_dict_from_framed(&dict_framed)?)
                } else {
                    dict
                };
                let bitset_words = pack.toc().chunks.len().div_ceil(64);
                let (matched_bits, any_matched) = scan_short_needle_fetched_frames(
                    pack,
                    frame_groups,
                    bufs,
                    dict,
                    bitset_words,
                    &self.active,
                    ci,
                    self.read_threads,
                    None,
                    cancel,
                    |_| SameFrameSiblings::empty(),
                )?;
                let matched = if any_matched {
                    collect_set_bits(&matched_bits)
                } else {
                    Vec::new()
                };
                self.finish_plan(matched)
            }
        }
    }

    /// The final plan once the frames are scanned: the short plan as is, or the long plan with the
    /// window's boundary candidates merged in.
    fn finish_plan(&mut self, matched: Vec<u32>) -> Result<Cr01Flow, FormatError> {
        let boundary = self.boundary.take().ok_or(FormatError::Corrupt {
            reason: "cr01 pack plan stepper reached its result without a boundary plan",
        })?;
        if !self.long {
            return Ok(Cr01Flow::Done(Some(Cr01PackPlan::Short {
                matched_cids: matched,
                boundary,
            })));
        }
        if matched.len() > CR01_MAX_CANDIDATE_CIDS {
            return Ok(Cr01Flow::Done(None));
        }
        let mut cand_cids = matched;
        let w_boundary_cids = match boundary {
            Cr01BoundaryPlan::Skip => Vec::new(),
            Cr01BoundaryPlan::Candidates { cand_cids, .. } => cand_cids,
        };
        if !w_boundary_cids.is_empty() {
            cand_cids.extend_from_slice(&w_boundary_cids);
            cand_cids.sort_unstable();
            cand_cids.dedup();
        }
        Ok(Cr01Flow::Done(Some(Cr01PackPlan::Long { cand_cids })))
    }

    /// `resolve_cr01_boundary_plan` step 3b: the main `PB02` boundary filter, once `EB01` has fallen back.
    fn main_pb02_boundary(
        &mut self,
        pack: &ChunkPackReader,
        ts: &TrigramSectionData,
    ) -> Result<Cr01Flow, FormatError> {
        match plan_main_pb02_boundary_filter(
            pack.supports_parallel_local_reads(),
            pack.postscript(),
            ts,
            &self.active,
            self.case_insensitive,
        ) {
            MainPb02BoundaryPlan::None => Ok(Cr01Flow::Done(None)),
            MainPb02BoundaryPlan::RejectAll => {
                self.sieve(pack, BoundaryPairFilter::RejectAll, Vec::new())
            }
            MainPb02BoundaryPlan::NeedBuckets {
                probe_splits,
                split_plans,
                all_bids,
            } => {
                let splits = BoundarySplits {
                    probe_splits,
                    split_plans,
                };
                if all_bids.is_empty() {
                    return self.main_pb02_finish(pack, ts, splits, &all_bids, &[]);
                }
                let plan = pack.plan_posting_bucket_ranges(ts, &all_bids)?;
                if plan.missing.is_empty() {
                    let buckets = pack.install_posting_buckets(plan, Vec::new())?;
                    return self.main_pb02_finish(pack, ts, splits, &all_bids, &buckets);
                }
                if let Some(inline) = pack.inline_posting() {
                    let fetched = slice_inline_buckets(
                        inline,
                        plan.missing.iter().map(|m| m.rel.clone()),
                        "inline posting bucket out of bounds",
                    )?;
                    let buckets = pack.install_posting_buckets(plan, fetched)?;
                    return self.main_pb02_finish(pack, ts, splits, &all_bids, &buckets);
                }
                let ranges = plan.missing.iter().map(|m| m.range.clone()).collect();
                self.wait(
                    ranges,
                    Cr01Stage::MainPb02(Box::new(MainPb02Wait {
                        plan,
                        splits,
                        all_bids,
                    })),
                )
            }
        }
    }

    /// Scores the main `PB02` splits against the loaded buckets and sieves the resulting filter.
    fn main_pb02_finish(
        &mut self,
        pack: &ChunkPackReader,
        ts: &TrigramSectionData,
        splits: BoundarySplits,
        all_bids: &[u16],
        buckets: &[Arc<PostingBucket>],
    ) -> Result<Cr01Flow, FormatError> {
        let BoundarySplits {
            probe_splits,
            split_plans,
        } = splits;
        match finish_main_pb02_boundary_filter(
            pack.toc(),
            ts,
            probe_splits,
            split_plans,
            all_bids,
            buckets,
        )? {
            None => Ok(Cr01Flow::Done(None)),
            Some((filter, aligned_splits)) => self.sieve(pack, filter, aligned_splits),
        }
    }

    /// Stage 1 and the `EB01` fetch of `resolve_cr01_boundary_plan` step 3a.
    fn eb01_fetch(
        &mut self,
        pack: &ChunkPackReader,
        ts: &TrigramSectionData,
        ep: &EdgePostingMeta,
        bids: Eb01Bids,
    ) -> Result<Cr01Flow, FormatError> {
        if bids.tail_bids.is_empty() && bids.head_bids.is_empty() {
            return self.eb01_eval(pack, ts, ep, bids, (Vec::new(), Vec::new()));
        }
        let plan = pack.plan_edge_posting_bucket_ranges(ts, &bids.tail_bids, &bids.head_bids)?;
        if plan.missing.is_empty() {
            let buckets = pack.install_edge_posting_buckets(plan, Vec::new())?;
            return self.eb01_eval(pack, ts, ep, bids, buckets);
        }
        if let Some(inline) = pack.inline_posting() {
            let fetched = slice_inline_buckets(
                inline,
                plan.missing.iter().map(|m| m.rel.clone()),
                "inline EB01 posting bucket out of bounds",
            )?;
            let buckets = pack.install_edge_posting_buckets(plan, fetched)?;
            return self.eb01_eval(pack, ts, ep, bids, buckets);
        }
        let ranges = plan.missing.iter().map(|m| m.range.clone()).collect();
        self.wait(ranges, Cr01Stage::Eb01(Box::new(Eb01Wait { plan, bids })))
    }

    /// Stage 2 of the `EB01` boundary: scores the splits, then loads the `FlatEdgeTable` when the best
    /// split is cheap enough to refine.
    fn eb01_eval(
        &mut self,
        pack: &ChunkPackReader,
        ts: &TrigramSectionData,
        ep: &EdgePostingMeta,
        bids: Eb01Bids,
        buckets: (Vec<Arc<PostingBucket>>, Vec<Arc<PostingBucket>>),
    ) -> Result<Cr01Flow, FormatError> {
        let Eb01Bids {
            splits:
                BoundarySplits {
                    probe_splits,
                    split_plans,
                },
            tail_bids,
            head_bids,
        } = bids;
        let (tail_buckets, head_buckets) = buckets;
        match eval_edge_posting_boundary_buckets(
            pack.toc(),
            ep,
            probe_splits,
            split_plans,
            &tail_bids,
            &head_bids,
            &tail_buckets,
            &head_buckets,
        )? {
            EdgePostingBucketsEval::Skip => Ok(self.set_boundary(Cr01BoundaryPlan::Skip)),
            EdgePostingBucketsEval::Fallback => self.main_pb02_boundary(pack, ts),
            EdgePostingBucketsEval::Scored {
                sides,
                aligned_splits,
                best_est,
            } => {
                let scored = Eb01Scored {
                    sides,
                    aligned_splits,
                    best_est,
                };
                if best_est <= CR01_MAX_CANDIDATE_CIDS
                    && (pack.supports_parallel_local_reads() || pack.edge_table_is_cached())
                {
                    match pack.plan_edge_table_range()? {
                        Some(range) => {
                            self.wait(vec![range], Cr01Stage::Eb01Table(Box::new(scored)))
                        }
                        None => {
                            let et = pack.install_edge_table(None)?;
                            self.eb01_finish(pack, ts, scored, Some(et.as_ref()))
                        }
                    }
                } else {
                    self.eb01_finish(pack, ts, scored, None)
                }
            }
        }
    }

    /// Stage 3 of the `EB01` boundary, given the optional `FlatEdgeTable`.
    fn eb01_finish(
        &mut self,
        pack: &ChunkPackReader,
        ts: &TrigramSectionData,
        scored: Eb01Scored,
        edge_table: Option<&FlatEdgeTable>,
    ) -> Result<Cr01Flow, FormatError> {
        let Eb01Scored {
            sides,
            aligned_splits,
            best_est,
        } = scored;
        match finish_edge_posting_boundary(
            pack.toc(),
            sides,
            aligned_splits,
            best_est,
            self.case_insensitive,
            CR01_MAX_CANDIDATE_CIDS,
            edge_table,
        ) {
            EdgePostingBoundary::Skip => Ok(self.set_boundary(Cr01BoundaryPlan::Skip)),
            EdgePostingBoundary::Candidates {
                filter,
                cand_cids: Some(cand_cids),
                ..
            } => Ok(self.set_boundary(Cr01BoundaryPlan::Candidates { filter, cand_cids })),
            EdgePostingBoundary::Candidates {
                filter,
                aligned_splits,
                cand_cids: None,
            } => {
                if !pack.supports_parallel_local_reads() && !pack.edge_table_is_cached() {
                    return Ok(Cr01Flow::Done(None));
                }
                self.sieve(pack, filter, aligned_splits)
            }
            EdgePostingBoundary::Fallback => self.main_pb02_boundary(pack, ts),
        }
    }

    /// `sieve_boundary_filter_with_edge_table`: sieves `filter` against the `FlatEdgeTable`, loading it
    /// only when the pre-check does not decide.
    fn sieve(
        &mut self,
        pack: &ChunkPackReader,
        filter: BoundaryPairFilter,
        aligned_splits: Vec<BoundaryProbeSplit>,
    ) -> Result<Cr01Flow, FormatError> {
        if let Some(sieved) = precheck_sieve_boundary_filter(&filter, &aligned_splits) {
            return self.sieve_outcome(sieved, filter);
        }
        match pack.plan_edge_table_range()? {
            Some(range) => self.wait(
                vec![range],
                Cr01Stage::SieveTable(Box::new(SieveWait {
                    filter,
                    aligned_splits,
                })),
            ),
            None => {
                let et = pack.install_edge_table(None)?;
                let sieved = sieve_boundary_filter_with_loaded_edge_table(
                    pack.toc(),
                    &et,
                    &filter,
                    &aligned_splits,
                    self.case_insensitive,
                    65_536,
                    CR01_MAX_CANDIDATE_CIDS,
                );
                self.sieve_outcome(sieved, filter)
            }
        }
    }

    fn sieve_outcome(
        &mut self,
        sieved: SievedBoundary,
        filter: BoundaryPairFilter,
    ) -> Result<Cr01Flow, FormatError> {
        match sieved {
            SievedBoundary::Skip => Ok(self.set_boundary(Cr01BoundaryPlan::Skip)),
            SievedBoundary::Candidates(cand_cids) => {
                Ok(self.set_boundary(Cr01BoundaryPlan::Candidates { filter, cand_cids }))
            }
            SievedBoundary::Fallback => Ok(Cr01Flow::Done(None)),
        }
    }
}

/// One frame wave's continuation: what the stepper computes from the frames it fetched.
enum PrFramesKind {
    /// Short-needle interior scan: the matched chunk bitset feeds the row scatter.
    ShortInterior,
    /// Long needle, single-chunk rows only (`scan_long_needle_unified_wave` Case 2).
    LongSingle,
    /// Long needle, multi-chunk rows only (`fetch_chunks_for_long_needle`, Case 3).
    LongMulti { expected: usize },
    /// Long needle, single and multi-chunk rows in one wave (Case 4).
    LongUnified(Box<LongNeedleUnifiedPlan>),
}

/// A frame wave awaited by a [`PackRowSearchStepper`].
struct PrFramesWait {
    frame_groups: Vec<(u32, Vec<u32>)>,
    dict: Option<Arc<PackDecoderDict>>,
    has_trailing_dict: bool,
    kind: PrFramesKind,
}

/// Long-needle `PB02` prefetch awaited for the single-chunk and disjoint probes.
struct PrLongPostingWait {
    plan: LongNeedlePostingPlan,
    bucket_plan: PostingBucketPlan,
}

/// Step B state awaiting the `FlatEdgeTable` that matches the adjacent chunk pairs.
struct PrEdgeWait {
    out: Vec<Bitmap>,
    slice_multi_remaining: Vec<Vec<usize>>,
    distinct_pairs: Vec<(u32, u32)>,
}

/// Where a [`PackRowSearchStepper`] resumes. Waves are awaited from the working stages; the resume
/// variants consume the bytes of the wave they await. Every payload that holds more than one value is
/// boxed.
enum PrStage {
    /// Validate the input, handle the trivial cases, and run Step 0 (CPU only).
    Start,
    /// `pack_short_circuits_all`: `TS03` (when the postscript allows a short circuit), then its check.
    ShortCircuit,
    /// The `TS03` short circuit check, once the section is loaded.
    ShortCircuitCheck,
    /// Resume: install the `TS03` bytes, then continue with the boxed stage.
    Trigram(Box<PrStage>),
    /// Choose the short branch or the long branch.
    Branch,
    /// Short Wave S1: `TS03` when needed, then the skip-boundary decision and the interior posting plan.
    ShortS1,
    /// Short Wave S1 plan over the loaded `TS03`.
    ShortS1Plan,
    /// Resume: decode the interior `PB02` buckets into the surviving chunk ids.
    ShortPosting(Box<PostingWait>),
    /// Short Wave S2: the `EB01` boundary filter (the main `PB02` filter never runs on remote packs).
    ShortS2,
    /// Resume: decode the `EB01` buckets and evaluate the boundary splits.
    ShortEb01(Box<Eb01Wait>),
    /// Short Wave S3: the frame wave of the surviving chunks.
    ShortS3,
    /// Resume of a frame wave, dispatched by its kind.
    Frames(Box<PrFramesWait>),
    /// Short scatter and the Step B pair matching.
    ShortS4,
    /// Resume: install the `FlatEdgeTable` for the Step B pair matching.
    EdgeTable(Box<PrEdgeWait>),
    /// Long Step L1 posting pruning: `TS03` when needed.
    LongPrune,
    /// Long Step L1 posting pruning over the loaded `TS03`.
    LongPosting,
    /// Resume: install the prefetched long-needle `PB02` buckets.
    LongPostingResume(Box<PrLongPostingWait>),
    /// Long Step L2: the disjoint pruning, the multi-row bitsets, and the unified frame wave.
    LongAfterPrune,
}

/// Outcome of one stage: the next stage, a wave to await (resuming into a stage), or the final bitmaps.
enum PrFlow {
    Next(PrStage),
    Wait(PackWaveStart, PrStage),
    Done(Vec<Bitmap>),
}

struct AwaitingPr {
    wave: PendingPackWave,
    resume: PrStage,
}

enum PrState {
    /// The next `step` runs the stage with no fetched bytes.
    Working(PrStage),
    /// The stepper is waiting for `feed` with the bytes of `wave`.
    Awaiting(Box<AwaitingPr>),
    /// The fetched bytes are ready, resumed by the next `step`.
    Fed(Vec<Bytes>, PrStage),
    Done(Vec<Bitmap>),
    /// Sticky after any error or misuse that leaves the stepper unable to continue.
    Failed,
}

/// Owned `'static + Send` wave driver for the `!supports_parallel_local_reads()` path of
/// `search_pack_rows_flat_multi_chunk_rows_with_threads`: the same reads, in the same order, with the
/// same bitmaps and errors, yielding each pack wave to the caller. A single call covers every multi-MB
/// slice of the row group (single-MB callers pass one-element `Vec`s).
/// Manual privacy-safe `fmt::Debug`: it never prints the needle or any payload.
pub(crate) struct PackRowSearchStepper {
    mb_refs: Vec<Arc<FlatPayloadRefs>>,
    mb_chunk_rows: Vec<Arc<Vec<usize>>>,
    pack_idx: u16,
    needle: Vec<u8>,
    case_insensitive: bool,
    read_threads: usize,
    coalesce_remote: bool,
    retained_tail_start: Option<u64>,
    /// Whether the needle's longest haystack match fits `MAX_EDGE_NEEDLE_LEN` (the short branch).
    is_short: bool,
    no_edges: bool,
    pack_chunk_count: usize,
    bitset_words: usize,
    /// Chunk ids needed by the rows of every slice (Step 0).
    needed_bits: Vec<u64>,
    slice_has_multi_chunk: Vec<bool>,
    any_multi_chunk: bool,
    skip_boundary: bool,
    /// Chunk ids that survive the interior probes (short branch).
    surviving: Vec<u32>,
    boundary_filter: Option<Arc<BoundaryPairFilter>>,
    matched_bits: Vec<u64>,
    any_matched: bool,
    /// Long branch: chunk ids needed by single-chunk rows, the single-chunk rows, and the multi-chunk rows.
    single_needed_bits: Vec<u64>,
    any_single: bool,
    single_rows: Vec<(usize, usize, u32)>,
    multi_rows: Vec<(usize, usize)>,
    surviving_single_cids: Vec<u32>,
    disjoint_probe: Option<DisjointPostingProbe>,
    multi_needed_bits: Vec<u64>,
    any_multi_needed: bool,
    precomputed_eb01: Option<(Eb01Bids, EdgePostingBuckets)>,
    state: PrState,
}

impl fmt::Debug for PackRowSearchStepper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match &self.state {
            PrState::Working(_) => "working",
            PrState::Awaiting(_) => "awaiting",
            PrState::Fed(..) => "fed",
            PrState::Done(_) => "done",
            PrState::Failed => "failed",
        };
        f.debug_struct("PackRowSearchStepper")
            .field("state", &state)
            .field("slices", &self.mb_refs.len())
            .field("needle_len", &self.needle.len())
            .field("case_insensitive", &self.case_insensitive)
            .field("read_threads", &self.read_threads)
            .field("coalesce_remote", &self.coalesce_remote)
            .field("is_short", &self.is_short)
            .finish()
    }
}

impl PackRowSearchStepper {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        mb_refs: Vec<Arc<FlatPayloadRefs>>,
        mb_chunk_rows: Vec<Arc<Vec<usize>>>,
        pack_idx: u16,
        needle: Vec<u8>,
        case_insensitive: bool,
        read_threads: usize,
        coalesce_remote: bool,
        retained_tail_start: Option<u64>,
    ) -> Self {
        Self {
            mb_refs,
            mb_chunk_rows,
            pack_idx,
            needle,
            case_insensitive,
            read_threads,
            coalesce_remote,
            retained_tail_start,
            is_short: false,
            no_edges: false,
            pack_chunk_count: 0,
            bitset_words: 0,
            needed_bits: Vec::new(),
            slice_has_multi_chunk: Vec::new(),
            any_multi_chunk: false,
            skip_boundary: false,
            surviving: Vec::new(),
            boundary_filter: None,
            matched_bits: Vec::new(),
            any_matched: false,
            single_needed_bits: Vec::new(),
            any_single: false,
            single_rows: Vec::new(),
            multi_rows: Vec::new(),
            surviving_single_cids: Vec::new(),
            disjoint_probe: None,
            multi_needed_bits: Vec::new(),
            any_multi_needed: false,
            precomputed_eb01: None,
            state: PrState::Working(PrStage::Start),
        }
    }

    /// Advances to the next pack wave or to `Done`. While a wave is awaiting `feed`, returns the same
    /// wave again without re-running any work. An error leaves the stepper `Failed`.
    pub(crate) fn step(
        &mut self,
        pack: &ChunkPackReader,
        retain: Option<([u8; 16], &RetainedPackChunks)>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<PackSearchWave, FormatError> {
        match &self.state {
            PrState::Awaiting(aw) => {
                return Ok(PackSearchWave::NeedRanges(aw.wave.spans.clone()));
            }
            PrState::Done(_) => return Ok(PackSearchWave::Done),
            PrState::Failed => {
                return Err(FormatError::Corrupt {
                    reason: "pack row search stepper already failed",
                });
            }
            PrState::Working(_) | PrState::Fed(..) => {}
        }
        let (mut stage, mut input) = match std::mem::replace(&mut self.state, PrState::Failed) {
            PrState::Working(stage) => (stage, None),
            PrState::Fed(bufs, stage) => (stage, Some(bufs)),
            other => {
                // Unreachable: the states that are not `Working` or `Fed` returned above.
                self.state = other;
                return Err(FormatError::Corrupt {
                    reason: "pack row search stepper cannot step in this state",
                });
            }
        };
        loop {
            // Every stage entry checks `cancel`, so a cancel lands between any two waves.
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            match self.run(pack, retain, cancel, stage, input.take())? {
                PrFlow::Next(next) => stage = next,
                PrFlow::Wait(PackWaveStart::Ready(bufs), resume) => {
                    stage = resume;
                    input = Some(bufs);
                }
                PrFlow::Wait(PackWaveStart::Need(wave), resume) => {
                    let spans = wave.spans.clone();
                    self.state = PrState::Awaiting(Box::new(AwaitingPr { wave, resume }));
                    return Ok(PackSearchWave::NeedRanges(spans));
                }
                PrFlow::Done(bitmaps) => {
                    self.state = PrState::Done(bitmaps);
                    return Ok(PackSearchWave::Done);
                }
            }
        }
    }

    /// Delivers the bytes of the wave last returned by `step`. Feeding when no wave is awaiting restores
    /// the previous state and returns `Corrupt`; wrong buffers make the stepper `Failed`.
    pub(crate) fn feed(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError> {
        match std::mem::replace(&mut self.state, PrState::Failed) {
            PrState::Awaiting(aw) => {
                let AwaitingPr { wave, resume } = *aw;
                let out = wave.finish(bufs)?;
                self.state = PrState::Fed(out, resume);
                Ok(())
            }
            other => {
                self.state = other;
                Err(FormatError::Corrupt {
                    reason: "pack row search stepper is not awaiting pack ranges",
                })
            }
        }
    }

    /// The result bitmaps when `Done`, or an empty `Vec` otherwise.
    pub(crate) fn into_bitmaps(self) -> Vec<Bitmap> {
        match self.state {
            PrState::Done(bitmaps) => bitmaps,
            _ => Vec::new(),
        }
    }

    fn run(
        &mut self,
        pack: &ChunkPackReader,
        retain: Option<([u8; 16], &RetainedPackChunks)>,
        cancel: Option<&Arc<dyn CancelFlag>>,
        stage: PrStage,
        input: Option<Vec<Bytes>>,
    ) -> Result<PrFlow, FormatError> {
        match stage {
            PrStage::Start => self.start(pack, cancel),
            PrStage::ShortCircuit => {
                if !postscript_can_short_circuit_needle(
                    pack.postscript(),
                    &self.needle,
                    self.case_insensitive,
                ) {
                    return Ok(PrFlow::Next(PrStage::Branch));
                }
                self.ensure_trigram(pack, PrStage::ShortCircuitCheck)
            }
            PrStage::ShortCircuitCheck => {
                let ts = pack.trigram_section_cached()?;
                if trigram_section_short_circuits_all(
                    pack.postscript(),
                    ts,
                    &self.needle,
                    self.case_insensitive,
                ) {
                    if self.no_edges && self.any_multi_chunk {
                        return Err(FormatError::Corrupt {
                            reason: "multi-chunk row references pack without edge table",
                        });
                    }
                    return Ok(PrFlow::Done(self.zero_bitmaps()));
                }
                Ok(PrFlow::Next(PrStage::Branch))
            }
            PrStage::Trigram(then) => {
                let bufs = take_wave_input(input)?;
                let first = bufs.first().ok_or(FormatError::Corrupt {
                    reason: "pack row search trigram wave returned no buffer",
                })?;
                pack.install_trigram_section(Some(first.as_ref()))?;
                Ok(PrFlow::Next(*then))
            }
            PrStage::Branch => {
                if self.is_short {
                    Ok(PrFlow::Next(PrStage::ShortS1))
                } else {
                    self.classify_long_rows(cancel)?;
                    Ok(PrFlow::Next(PrStage::LongPrune))
                }
            }
            PrStage::ShortS1 => {
                let probes = extract_needle_trigram_probes(&self.needle, self.case_insensitive);
                let needs_trigram = pack.postscript().trigram_len > 0
                    && (self.needle.len() >= 5 || !probes.is_empty());
                if needs_trigram {
                    self.ensure_trigram(pack, PrStage::ShortS1Plan)
                } else {
                    Ok(PrFlow::Next(PrStage::ShortS1Plan))
                }
            }
            PrStage::ShortS1Plan => self.short_s1_plan(pack),
            PrStage::ShortPosting(w) => {
                let PostingWait {
                    plan,
                    bids,
                    exact,
                    disj,
                    fused_eb01,
                } = *w;
                let mut bufs = take_wave_input(input)?;
                if let Some(eb) = fused_eb01 {
                    self.precomputed_eb01 =
                        Some(install_fused_eb01_from_wave(pack, &mut bufs, eb)?);
                }
                let buckets = pack.install_posting_buckets(plan, bufs)?;
                self.short_s1_finish(pack, &buckets, &bids, &exact, &disj)
            }
            PrStage::ShortS2 => self.short_s2(pack),
            PrStage::ShortEb01(w) => {
                let Eb01Wait { plan, bids } = *w;
                let bufs = take_wave_input(input)?;
                let ts = pack.trigram_section_cached()?;
                let ep = ts.edge_posting.as_ref().ok_or(FormatError::Corrupt {
                    reason: "pack row search stepper lost the edge posting index",
                })?;
                let buckets = pack.install_edge_posting_buckets(plan, bufs)?;
                self.eb01_eval(pack, ep, bids, buckets)
            }
            PrStage::ShortS3 => {
                if self.surviving.is_empty() {
                    self.matched_bits = vec![0u64; self.bitset_words];
                    self.any_matched = false;
                    return Ok(self.after_short_scan());
                }
                let (frame_groups, ranges, dict, has_trailing_dict) =
                    pack.prepare_frame_chunk_groups(&self.surviving)?;
                self.wait(
                    ranges,
                    PrStage::Frames(Box::new(PrFramesWait {
                        frame_groups,
                        dict,
                        has_trailing_dict,
                        kind: PrFramesKind::ShortInterior,
                    })),
                )
            }
            PrStage::Frames(w) => self.frames(pack, retain, cancel, *w, input),
            PrStage::ShortS4 => self.short_s4(pack, cancel),
            PrStage::EdgeTable(w) => {
                let bufs = take_wave_input(input)?;
                let et = pack.install_edge_table(bufs.into_iter().next())?;
                self.edge_finish(et, *w, cancel)
            }
            PrStage::LongPrune => {
                if pack.postscript().trigram_len == 0 {
                    self.set_long_no_posting();
                    return Ok(PrFlow::Next(PrStage::LongAfterPrune));
                }
                self.ensure_trigram(pack, PrStage::LongPosting)
            }
            PrStage::LongPosting => self.long_posting(pack),
            PrStage::LongPostingResume(w) => {
                let PrLongPostingWait { plan, bucket_plan } = *w;
                let bufs = take_wave_input(input)?;
                let buckets = pack.install_posting_buckets(bucket_plan, bufs)?;
                self.long_posting_finish(pack, &plan, &buckets)
            }
            PrStage::LongAfterPrune => self.long_after_prune(pack, retain, cancel),
        }
    }

    /// Step 0 (CPU only): validates the input, handles the trivial cases, and builds `needed_bits`,
    /// `any_pack_row` and the per-slice multi-chunk flags.
    fn start(
        &mut self,
        pack: &ChunkPackReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<PrFlow, FormatError> {
        if self.mb_refs.len() != self.mb_chunk_rows.len() {
            return Err(FormatError::Corrupt {
                reason: "multi-mb payload search refs/chunk_rows length mismatch",
            });
        }
        if self.mb_refs.is_empty() {
            return Ok(PrFlow::Done(Vec::new()));
        }
        if self.needle.is_empty() {
            let mut out = self.zero_bitmaps();
            for (m, chunk_rows) in self.mb_chunk_rows.iter().enumerate() {
                for &r in chunk_rows.iter() {
                    if r < self.mb_refs[m].len() {
                        let _ = out[m].set(r, true);
                    }
                }
            }
            return Ok(PrFlow::Done(out));
        }
        let total_chunk_rows: usize = self.mb_chunk_rows.iter().map(|v| v.len()).sum();
        if total_chunk_rows == 0 {
            return Ok(PrFlow::Done(self.zero_bitmaps()));
        }

        let max_match_bytes = max_haystack_match_bytes(&self.needle, self.case_insensitive);
        self.is_short = max_match_bytes <= MAX_EDGE_NEEDLE_LEN;
        self.pack_chunk_count = pack.toc().chunks.len();
        self.no_edges = pack.postscript().edge_table_len == 0;
        self.bitset_words = self.pack_chunk_count.div_ceil(64);
        self.needed_bits = vec![0u64; self.bitset_words];
        self.slice_has_multi_chunk = vec![false; self.mb_refs.len()];
        let any_pack_row = self.collect_step0(cancel)?;
        if !any_pack_row {
            return Ok(PrFlow::Done(self.zero_bitmaps()));
        }
        self.any_multi_chunk = self.slice_has_multi_chunk.iter().any(|&b| b);
        Ok(PrFlow::Next(PrStage::ShortCircuit))
    }

    /// Step 0 over every slice, as the reference does: in parallel over slice groups when the thread
    /// budget and the row count allow it, otherwise slice by slice. Returns `any_pack_row`.
    fn collect_step0(&mut self, cancel: Option<&Arc<dyn CancelFlag>>) -> Result<bool, FormatError> {
        let total_chunk_rows: usize = self.mb_chunk_rows.iter().map(|v| v.len()).sum();
        let threads = self
            .read_threads
            .clamp(1, crate::parallel::MAX_PARALLEL_THREADS);
        let bitset_bytes = self.bitset_words.saturating_mul(8).max(1);
        let max_step0_workers = (STEP0_BITSET_PARALLEL_BUDGET_BYTES / bitset_bytes)
            .min(threads)
            .min(self.mb_refs.len());
        let mut any_pack_row = false;
        if max_step0_workers > 1
            && !crate::parallel::in_parallel_scope()
            && total_chunk_rows >= MULTI_MB_PARALLEL_MIN_ROWS
        {
            let mut groups: Vec<Vec<usize>> = vec![Vec::new(); max_step0_workers];
            let mut group_loads: Vec<usize> = vec![0usize; max_step0_workers];
            for (m, rows) in self.mb_chunk_rows.iter().enumerate() {
                if rows.is_empty() {
                    continue;
                }
                let min_idx = group_loads
                    .iter()
                    .enumerate()
                    .min_by_key(|&(_, load)| *load)
                    .map_or(0, |(idx, _)| idx);
                group_loads[min_idx] = group_loads[min_idx].saturating_add(rows.len());
                groups[min_idx].push(m);
            }
            groups.retain(|g| !g.is_empty());

            let refs_arc: Arc<[Arc<FlatPayloadRefs>]> = Arc::from(self.mb_refs.as_slice());
            let rows_arc: Arc<[Arc<Vec<usize>>]> = Arc::from(self.mb_chunk_rows.as_slice());
            let cancel_opt = cancel.map(Arc::clone);
            let workers = groups.len();
            let pack_idx = self.pack_idx;
            let pack_chunk_count = self.pack_chunk_count;
            let is_short = self.is_short;
            let no_edges = self.no_edges;
            let bitset_words = self.bitset_words;
            let worker_results = crate::parallel::parallel_map_in_order_static_with_ctx(
                (refs_arc, rows_arc, cancel_opt),
                groups,
                workers,
                move |(refs_ctx, rows_ctx, cancel_ctx), worker| {
                    worker.run_with_init(
                        || Ok(()),
                        |(), m_group| {
                            if cancel_ctx.as_ref().is_some_and(|c| c.is_cancelled()) {
                                return Err(FormatError::Cancelled);
                            }
                            let mut local_needed = vec![0u64; bitset_words];
                            let mut local_any_pack_row = false;
                            let mut slice_flags = Vec::with_capacity(m_group.len());
                            for m in m_group {
                                if cancel_ctx.as_ref().is_some_and(|c| c.is_cancelled()) {
                                    return Err(FormatError::Cancelled);
                                }
                                let has_multi = collect_slice_step0(
                                    &refs_ctx[m],
                                    &rows_ctx[m],
                                    pack_idx,
                                    pack_chunk_count,
                                    is_short,
                                    no_edges,
                                    &mut local_needed,
                                    &mut local_any_pack_row,
                                )?;
                                slice_flags.push((m, has_multi));
                            }
                            Ok((local_needed, local_any_pack_row, slice_flags))
                        },
                    )
                },
            )?;

            let mut needed_bits_opt: Option<Vec<u64>> = None;
            for (local_needed, local_any, slice_flags) in worker_results {
                any_pack_row |= local_any;
                match &mut needed_bits_opt {
                    None => needed_bits_opt = Some(local_needed),
                    Some(dst_bits) => {
                        for (dst, src) in dst_bits.iter_mut().zip(local_needed.iter()) {
                            *dst |= *src;
                        }
                    }
                }
                for (m, has_multi) in slice_flags {
                    self.slice_has_multi_chunk[m] = has_multi;
                }
            }
            self.needed_bits = needed_bits_opt.unwrap_or_else(|| vec![0u64; bitset_words]);
        } else {
            for m in 0..self.mb_refs.len() {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                self.slice_has_multi_chunk[m] = collect_slice_step0(
                    &self.mb_refs[m],
                    &self.mb_chunk_rows[m],
                    self.pack_idx,
                    self.pack_chunk_count,
                    self.is_short,
                    self.no_edges,
                    &mut self.needed_bits,
                    &mut any_pack_row,
                )?;
            }
        }
        Ok(any_pack_row)
    }

    /// The row scatter of Short Step S4 over every slice, as the reference does: in parallel over the
    /// slices when the thread budget and the row count allow it, otherwise slice by slice. Consumes the
    /// matched bitset and the boundary filter when it runs in parallel (they are not read afterwards).
    fn scatter_all(
        &mut self,
        pack: &ChunkPackReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
        need_boundary: bool,
    ) -> Result<Vec<ScatterResult>, FormatError> {
        let total_chunk_rows: usize = self.mb_chunk_rows.iter().map(|v| v.len()).sum();
        let threads = self
            .read_threads
            .clamp(1, crate::parallel::MAX_PARALLEL_THREADS);
        if threads > 1
            && !crate::parallel::in_parallel_scope()
            && self.mb_refs.len() >= 2
            && total_chunk_rows >= MULTI_MB_PARALLEL_MIN_ROWS
        {
            let tasks: Vec<(Arc<FlatPayloadRefs>, Arc<Vec<usize>>, bool)> = (0..self.mb_refs.len())
                .map(|m| {
                    (
                        Arc::clone(&self.mb_refs[m]),
                        Arc::clone(&self.mb_chunk_rows[m]),
                        self.slice_has_multi_chunk[m],
                    )
                })
                .collect();
            let matched_bits = Arc::new(std::mem::take(&mut self.matched_bits));
            let boundary_filter = self.boundary_filter.take();
            let cancel_opt = cancel.map(Arc::clone);
            let toc_arc = Arc::clone(pack.toc_arc());
            let workers = threads.min(tasks.len());
            let pack_idx = self.pack_idx;
            let any_matched = self.any_matched;
            crate::parallel::parallel_map_in_order_static_with_ctx(
                (matched_bits, boundary_filter, toc_arc, cancel_opt),
                tasks,
                workers,
                move |(matched_ctx, bf_ctx, toc_ctx, cancel_ctx), worker| {
                    worker.run_with_init(
                        || Ok(()),
                        |(), (refs, chunk_rows, has_multi)| {
                            if cancel_ctx.as_ref().is_some_and(|c| c.is_cancelled()) {
                                return Err(FormatError::Cancelled);
                            }
                            Ok(scatter_slice_hits_and_pairs(
                                &refs,
                                &chunk_rows,
                                pack_idx,
                                any_matched,
                                matched_ctx,
                                need_boundary,
                                has_multi,
                                bf_ctx.as_deref(),
                                &toc_ctx.chunks,
                            ))
                        },
                    )
                },
            )
        } else {
            let toc_chunks = &pack.toc().chunks;
            let mut res = Vec::with_capacity(self.mb_refs.len());
            for m in 0..self.mb_refs.len() {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                res.push(scatter_slice_hits_and_pairs(
                    &self.mb_refs[m],
                    &self.mb_chunk_rows[m],
                    self.pack_idx,
                    self.any_matched,
                    &self.matched_bits,
                    need_boundary,
                    self.slice_has_multi_chunk[m],
                    self.boundary_filter.as_deref(),
                    toc_chunks,
                ));
            }
            Ok(res)
        }
    }

    /// Long Step L2 disjoint pruning of the multi-chunk rows, as the reference does: in parallel over
    /// row ranges when the row count and thread budget allow it, otherwise row by row.
    fn disjoint_prune(
        &mut self,
        pack: &ChunkPackReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(), FormatError> {
        let Some(probe) = self.disjoint_probe.take() else {
            return Ok(());
        };
        let threads = self
            .read_threads
            .clamp(1, crate::parallel::MAX_PARALLEL_THREADS);
        let pack_idx = self.pack_idx;
        if self.multi_rows.len() >= MULTI_MB_PARALLEL_MIN_ROWS
            && threads > 1
            && !crate::parallel::in_parallel_scope()
        {
            let probe_arc = Arc::new(probe);
            let toc_arc = Arc::clone(pack.toc_arc());
            let refs_arc: Arc<[Arc<FlatPayloadRefs>]> = Arc::from(self.mb_refs.as_slice());
            let rows_arc: Arc<[(usize, usize)]> = Arc::from(std::mem::take(&mut self.multi_rows));
            let cancel_opt = cancel.map(Arc::clone);
            let num_tasks = (threads * 4).min(rows_arc.len()).max(1);
            let chunk_size = rows_arc.len().div_ceil(num_tasks);
            let ranges: Vec<Range<usize>> = (0..rows_arc.len())
                .step_by(chunk_size)
                .map(|start| start..(start + chunk_size).min(rows_arc.len()))
                .collect();
            let workers = threads.min(ranges.len());
            let per_chunk = crate::parallel::parallel_map_in_order_static_with_ctx(
                (probe_arc, toc_arc, refs_arc, rows_arc, cancel_opt),
                ranges,
                workers,
                move |(probe_ctx, toc_ctx, refs_ctx, rows_ctx, cancel_ctx), worker| {
                    worker.run_with_init(
                        || Ok(()),
                        |(), range| {
                            if cancel_ctx.as_ref().is_some_and(|c| c.is_cancelled()) {
                                return Err(FormatError::Cancelled);
                            }
                            let ts =
                                toc_ctx
                                    .cached_trigram_section()
                                    .ok_or(FormatError::Corrupt {
                                        reason:
                                            "trigram section missing during parallel disjoint filter",
                                    })?;
                            let toc_chunks = &toc_ctx.chunks;
                            let mut local_kept = Vec::new();
                            for (local_i, &(m, r)) in rows_ctx[range].iter().enumerate() {
                                if (local_i & 0xFFF) == 0
                                    && cancel_ctx.as_ref().is_some_and(|c| c.is_cancelled())
                                {
                                    return Err(FormatError::Cancelled);
                                }
                                let (ps, cs) = refs_ctx[m].chunk_refs(r);
                                let survive = if ps.iter().all(|&p| p == pack_idx) {
                                    multi_chunk_row_survives_disjoint_postings(
                                        ts,
                                        probe_ctx,
                                        toc_chunks,
                                        cs.iter().copied(),
                                    )?
                                } else {
                                    true
                                };
                                if survive {
                                    local_kept.push((m, r));
                                }
                            }
                            Ok(local_kept)
                        },
                    )
                },
            )?;
            let total_kept: usize = per_chunk.iter().map(Vec::len).sum();
            let mut kept = Vec::with_capacity(total_kept);
            for chunk_kept in per_chunk {
                kept.extend(chunk_kept);
            }
            self.multi_rows = kept;
        } else {
            let ts = pack.trigram_section_cached()?;
            let toc_chunks = &pack.toc().chunks;
            let mut kept = Vec::with_capacity(self.multi_rows.len());
            for &(m, r) in &self.multi_rows {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                let (ps, cs) = self.mb_refs[m].chunk_refs(r);
                let survive = if ps.iter().all(|&p| p == pack_idx) {
                    multi_chunk_row_survives_disjoint_postings(
                        ts,
                        &probe,
                        toc_chunks,
                        cs.iter().copied(),
                    )?
                } else {
                    true
                };
                if survive {
                    kept.push((m, r));
                }
            }
            self.multi_rows = kept;
        }
        Ok(())
    }

    /// Short Wave S1 plan: the skip-boundary decision, then the surviving chunks from the interior
    /// `PB02` probes (one wave at most).
    fn short_s1_plan(&mut self, pack: &ChunkPackReader) -> Result<PrFlow, FormatError> {
        let ps = pack.postscript();
        let ci = self.case_insensitive;
        let skip_boundary = self.no_edges
            || (self.needle.len() >= 5 && ps.trigram_len > 0 && {
                let ts = pack.trigram_section_cached()?;
                pack_rejects_boundary_pigeonhole(ts.edge_blooms.as_ref(), &self.needle, ci)
            });
        self.skip_boundary = skip_boundary;

        let probes = extract_needle_trigram_probes(&self.needle, ci);
        if self.pack_chunk_count == 0 {
            self.surviving = Vec::new();
            return Ok(PrFlow::Next(PrStage::ShortS2));
        }
        if ps.trigram_len == 0 || probes.is_empty() {
            self.surviving = collect_set_bits(&self.needed_bits);
            return Ok(PrFlow::Next(PrStage::ShortS2));
        }
        let ts = pack.trigram_section_cached()?;
        match plan_needed_bits_trigram_postings(ts, &probes, false) {
            NeededBitsTrigramPlan::SkipAll => {
                self.surviving = Vec::new();
                Ok(PrFlow::Next(PrStage::ShortS2))
            }
            NeededBitsTrigramPlan::KeepAll => {
                self.surviving = collect_set_bits(&self.needed_bits);
                Ok(PrFlow::Next(PrStage::ShortS2))
            }
            NeededBitsTrigramPlan::NeedBuckets {
                exact,
                disjunctive,
                bucket_ids,
            } => {
                let plan = pack.plan_posting_bucket_ranges(ts, &bucket_ids)?;
                if plan.missing.is_empty() {
                    let buckets = pack.install_posting_buckets(plan, Vec::new())?;
                    return self.short_s1_finish(pack, &buckets, &bucket_ids, &exact, &disjunctive);
                }
                if let Some(inline) = pack.inline_posting() {
                    let fetched = slice_inline_buckets(
                        inline,
                        plan.missing.iter().map(|m| m.rel.clone()),
                        "inline posting bucket out of bounds",
                    )?;
                    let buckets = pack.install_posting_buckets(plan, fetched)?;
                    return self.short_s1_finish(pack, &buckets, &bucket_ids, &exact, &disjunctive);
                }
                let mut ranges: Vec<Range<u64>> =
                    plan.missing.iter().map(|m| m.range.clone()).collect();
                let fused_eb01 = if !self.skip_boundary
                    && self.any_multi_chunk
                    && ps.trigram_len > 0
                    && self.needle.len() >= 6
                {
                    plan_fused_eb01_fetch(pack, ts, &self.needle, ci, false, &mut ranges)?
                } else {
                    None
                };
                self.wait(
                    ranges,
                    PrStage::ShortPosting(Box::new(PostingWait {
                        plan,
                        bids: bucket_ids,
                        exact,
                        disj: disjunctive,
                        fused_eb01,
                    })),
                )
            }
        }
    }

    /// Post-load half of Short Wave S1: intersects the loaded buckets with the probes.
    fn short_s1_finish(
        &mut self,
        pack: &ChunkPackReader,
        buckets: &[Arc<PostingBucket>],
        bids: &[u16],
        exact: &[u32],
        disj: &[TrigramAlt],
    ) -> Result<PrFlow, FormatError> {
        let ts = pack.trigram_section_cached()?;
        let meta = posting_meta_of(ts)?;
        self.surviving = finish_needed_bits_trigram_postings(
            pack.toc(),
            ts,
            meta,
            &self.needed_bits,
            self.pack_chunk_count,
            bids,
            buckets,
            exact,
            disj,
        )?;
        Ok(PrFlow::Next(PrStage::ShortS2))
    }

    /// Short Wave S2: the `EB01` boundary filter. A boundary is built only when the branch needs it, and
    /// the main `PB02` boundary filter is never built on a remote pack (its planner returns `None`).
    fn short_s2(&mut self, pack: &ChunkPackReader) -> Result<PrFlow, FormatError> {
        self.boundary_filter = None;
        if let Some((bids, buckets)) = self.precomputed_eb01.take() {
            let ts = pack.trigram_section_cached()?;
            let ep = ts.edge_posting.as_ref().ok_or(FormatError::Corrupt {
                reason: "pack row search stepper lost the edge posting index",
            })?;
            return self.eb01_eval(pack, ep, bids, buckets);
        }
        let ps = pack.postscript();
        if self.skip_boundary
            || !self.any_multi_chunk
            || ps.trigram_len == 0
            || self.needle.len() < 6
        {
            return self.after_boundary();
        }
        // `TS03` is loaded by Wave S1: a 6-byte needle has `trigram_len > 0` and `needle.len() >= 5`.
        let ts = pack.trigram_section_cached()?;
        let Some(ep) = ts.edge_posting.as_ref() else {
            return self.after_boundary();
        };
        match plan_edge_posting_boundary(ps, ts, ep, &self.needle, self.case_insensitive, false) {
            EdgePostingBoundaryPlan::Skip => {
                self.skip_boundary = true;
                self.after_boundary()
            }
            EdgePostingBoundaryPlan::Fallback => self.after_boundary(),
            EdgePostingBoundaryPlan::NeedBuckets {
                probe_splits,
                split_plans,
                tail_bids,
                head_bids,
            } => {
                let bids = Eb01Bids {
                    splits: BoundarySplits {
                        probe_splits,
                        split_plans,
                    },
                    tail_bids,
                    head_bids,
                };
                self.eb01_fetch(pack, ts, ep, bids)
            }
        }
    }

    /// The `EB01` bucket fetch of Short Wave S2, or its evaluation when no bucket is missing.
    fn eb01_fetch(
        &mut self,
        pack: &ChunkPackReader,
        ts: &TrigramSectionData,
        ep: &EdgePostingMeta,
        bids: Eb01Bids,
    ) -> Result<PrFlow, FormatError> {
        if bids.tail_bids.is_empty() && bids.head_bids.is_empty() {
            return self.eb01_eval(pack, ep, bids, (Vec::new(), Vec::new()));
        }
        let plan = pack.plan_edge_posting_bucket_ranges(ts, &bids.tail_bids, &bids.head_bids)?;
        if plan.missing.is_empty() {
            let buckets = pack.install_edge_posting_buckets(plan, Vec::new())?;
            return self.eb01_eval(pack, ep, bids, buckets);
        }
        if let Some(inline) = pack.inline_posting() {
            let fetched = slice_inline_buckets(
                inline,
                plan.missing.iter().map(|m| m.rel.clone()),
                "inline EB01 posting bucket out of bounds",
            )?;
            let buckets = pack.install_edge_posting_buckets(plan, fetched)?;
            return self.eb01_eval(pack, ep, bids, buckets);
        }
        let ranges = plan.missing.iter().map(|m| m.range.clone()).collect();
        self.wait(
            ranges,
            PrStage::ShortEb01(Box::new(Eb01Wait { plan, bids })),
        )
    }

    /// Scores the `EB01` splits over the loaded buckets. With `max_out_cids = 0` the best split is never
    /// refined by the `FlatEdgeTable`, so no table is read here.
    fn eb01_eval(
        &mut self,
        pack: &ChunkPackReader,
        ep: &EdgePostingMeta,
        bids: Eb01Bids,
        buckets: (Vec<Arc<PostingBucket>>, Vec<Arc<PostingBucket>>),
    ) -> Result<PrFlow, FormatError> {
        let Eb01Bids {
            splits:
                BoundarySplits {
                    probe_splits,
                    split_plans,
                },
            tail_bids,
            head_bids,
        } = bids;
        let (tail_buckets, head_buckets) = buckets;
        match eval_edge_posting_boundary_buckets(
            pack.toc(),
            ep,
            probe_splits,
            split_plans,
            &tail_bids,
            &head_bids,
            &tail_buckets,
            &head_buckets,
        )? {
            EdgePostingBucketsEval::Skip => self.skip_boundary = true,
            EdgePostingBucketsEval::Fallback => {}
            EdgePostingBucketsEval::Scored {
                sides,
                aligned_splits,
                best_est,
            } => match finish_edge_posting_boundary(
                pack.toc(),
                sides,
                aligned_splits,
                best_est,
                self.case_insensitive,
                0,
                None,
            ) {
                EdgePostingBoundary::Skip => self.skip_boundary = true,
                EdgePostingBoundary::Candidates { filter, .. } => {
                    self.boundary_filter = Some(Arc::new(filter));
                }
                EdgePostingBoundary::Fallback => {}
            },
        }
        self.after_boundary()
    }

    /// Stops with zero bitmaps when no chunk survives and no boundary can add a match; otherwise goes on
    /// to the interior scan.
    fn after_boundary(&mut self) -> Result<PrFlow, FormatError> {
        if self.surviving.is_empty() && (self.skip_boundary || !self.any_multi_chunk) {
            return Ok(PrFlow::Done(self.zero_bitmaps()));
        }
        Ok(PrFlow::Next(PrStage::ShortS3))
    }

    /// Stops with zero bitmaps when the interior scan matched nothing and no boundary can add a match.
    fn after_short_scan(&mut self) -> PrFlow {
        if !self.any_matched && (self.skip_boundary || !self.any_multi_chunk) {
            return PrFlow::Done(self.zero_bitmaps());
        }
        PrFlow::Next(PrStage::ShortS4)
    }

    /// Resume of a frame wave: installs any trailing dictionary, then computes the wave's result.
    fn frames(
        &mut self,
        pack: &ChunkPackReader,
        retain: Option<([u8; 16], &RetainedPackChunks)>,
        cancel: Option<&Arc<dyn CancelFlag>>,
        wait: PrFramesWait,
        input: Option<Vec<Bytes>>,
    ) -> Result<PrFlow, FormatError> {
        let PrFramesWait {
            frame_groups,
            dict,
            has_trailing_dict,
            kind,
        } = wait;
        let mut bufs = take_wave_input(input)?;
        let dict = if has_trailing_dict {
            let dict_framed = bufs.pop().ok_or(FormatError::Corrupt {
                reason: "read_ranges missing trailing pack dict range",
            })?;
            Some(pack.install_decoder_dict_from_framed(&dict_framed)?)
        } else {
            dict
        };
        let ci = self.case_insensitive;
        match kind {
            PrFramesKind::ShortInterior => {
                let (matched, any) = scan_short_needle_fetched_frames(
                    pack,
                    frame_groups,
                    bufs,
                    dict,
                    self.bitset_words,
                    &self.needle,
                    ci,
                    self.read_threads,
                    retain,
                    cancel,
                    |toc_chunks| {
                        if self.any_multi_chunk {
                            SameFrameSiblings::build_multi_flat(
                                &self.mb_refs,
                                &self.mb_chunk_rows,
                                &self.slice_has_multi_chunk,
                                self.pack_idx,
                                toc_chunks,
                            )
                        } else {
                            SameFrameSiblings::empty()
                        }
                    },
                )?;
                self.matched_bits = matched;
                self.any_matched = any;
                Ok(self.after_short_scan())
            }
            PrFramesKind::LongSingle => {
                let (matched, any) = scan_short_needle_fetched_frames(
                    pack,
                    frame_groups,
                    bufs,
                    dict,
                    self.bitset_words,
                    &self.needle,
                    ci,
                    self.read_threads,
                    retain,
                    cancel,
                    |_| SameFrameSiblings::empty(),
                )?;
                let wave = UnifiedLongNeedleWave {
                    matched_single_bits: matched,
                    any_single_matched: any,
                    fetched_multi: HashMap::new(),
                };
                self.long_finish(wave, retain, cancel)
            }
            PrFramesKind::LongMulti { expected } => {
                let fetched = extract_fetched_chunks_for_long_needle(
                    pack,
                    frame_groups,
                    bufs,
                    dict,
                    expected,
                    self.read_threads,
                    cancel,
                )?;
                let wave = UnifiedLongNeedleWave {
                    matched_single_bits: Vec::new(),
                    any_single_matched: false,
                    fetched_multi: fetched,
                };
                self.long_finish(wave, retain, cancel)
            }
            PrFramesKind::LongUnified(plan) => {
                let wave = scan_long_needle_unified_fetched_frames(
                    pack,
                    frame_groups,
                    bufs,
                    dict,
                    *plan,
                    &self.multi_needed_bits,
                    self.bitset_words,
                    &self.needle,
                    ci,
                    self.read_threads,
                    retain,
                    cancel,
                )?;
                self.long_finish(wave, retain, cancel)
            }
        }
    }

    /// Step B (CPU scatter, then the pair match): the scatter collects the adjacent chunk pairs of the
    /// rows that still need a boundary check, then the `FlatEdgeTable` decides them.
    fn short_s4(
        &mut self,
        pack: &ChunkPackReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<PrFlow, FormatError> {
        let need_boundary = !self.skip_boundary && self.any_multi_chunk;
        let mut out = Vec::with_capacity(self.mb_refs.len());
        let mut slice_multi_remaining = Vec::with_capacity(self.mb_refs.len());
        let mut merged_pairs: HashSet<(u32, u32), BuildHasherDefault<FastPairHasher>> =
            HashSet::default();
        for (bm, multi_rem, pairs) in self.scatter_all(pack, cancel, need_boundary)? {
            out.push(bm);
            slice_multi_remaining.push(multi_rem);
            merged_pairs.extend(pairs);
        }
        if !need_boundary || merged_pairs.is_empty() {
            return Ok(PrFlow::Done(out));
        }
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        let wait = PrEdgeWait {
            out,
            slice_multi_remaining,
            distinct_pairs: merged_pairs.into_iter().collect(),
        };
        match pack.plan_edge_table_range()? {
            Some(range) => self.wait(vec![range], PrStage::EdgeTable(Box::new(wait))),
            None => {
                let et = pack.install_edge_table(None)?;
                self.edge_finish(et, wait, cancel)
            }
        }
    }

    /// Matches the distinct pairs against the loaded `FlatEdgeTable` and marks the rows they complete.
    fn edge_finish(
        &self,
        et: Arc<FlatEdgeTable>,
        wait: PrEdgeWait,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<PrFlow, FormatError> {
        let PrEdgeWait {
            mut out,
            slice_multi_remaining,
            distinct_pairs,
        } = wait;
        let matched = match_edge_pairs_with_table(
            et,
            distinct_pairs,
            &self.needle,
            self.case_insensitive,
            self.read_threads,
            cancel,
        )?;
        if !matched.is_empty() {
            for (m, multi_rem) in slice_multi_remaining.iter().enumerate() {
                for &r in multi_rem {
                    let (ps, cs) = self.mb_refs[m].chunk_refs(r);
                    if ps.len() > 1
                        && (0..ps.len() - 1).any(|i| {
                            ps[i] == self.pack_idx
                                && ps[i + 1] == self.pack_idx
                                && matched.contains(&(cs[i], cs[i + 1]))
                        })
                    {
                        let _ = out[m].set(r, true);
                    }
                }
            }
        }
        Ok(PrFlow::Done(out))
    }

    /// Long Step L1 (CPU): splits the rows of every slice into single-chunk and multi-chunk rows.
    fn classify_long_rows(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(), FormatError> {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        self.single_needed_bits = vec![0u64; self.bitset_words];
        self.any_single = false;
        self.single_rows = Vec::new();
        self.multi_rows = Vec::new();
        for (m, refs) in self.mb_refs.iter().enumerate() {
            for &r in self.mb_chunk_rows[m].iter() {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                if r >= refs.len() {
                    continue;
                }
                let (ps, cs) = refs.chunk_refs(r);
                if ps.len() == 1 {
                    if ps[0] == self.pack_idx {
                        let cid = cs[0];
                        bitset_set(&mut self.single_needed_bits, cid as usize);
                        self.any_single = true;
                        self.single_rows.push((m, r, cid));
                    }
                } else if ps.contains(&self.pack_idx) {
                    self.multi_rows.push((m, r));
                }
            }
        }
        Ok(())
    }

    /// The long-needle posting pruning when the pack has no posting index: every single-chunk row's chunk
    /// survives, and no disjoint probe applies.
    fn set_long_no_posting(&mut self) {
        self.surviving_single_cids = if self.any_single {
            collect_set_bits(&self.single_needed_bits)
        } else {
            Vec::new()
        };
        self.disjoint_probe = None;
    }

    /// Long Step L1 posting plan over the loaded `TS03`: one `PB02` wave at most.
    fn long_posting(&mut self, pack: &ChunkPackReader) -> Result<PrFlow, FormatError> {
        let ts = pack.trigram_section_cached()?;
        let Some(meta) = ts.posting_meta.as_ref() else {
            self.set_long_no_posting();
            return Ok(PrFlow::Next(PrStage::LongAfterPrune));
        };
        let plan = plan_long_needle_posting_pruning(
            ts,
            meta,
            false,
            self.any_single,
            !self.multi_rows.is_empty(),
            self.pack_chunk_count,
            &self.needle,
            self.case_insensitive,
        );
        if plan.prefetch_bids.is_empty() {
            return self.long_posting_finish(pack, &plan, &[]);
        }
        let bucket_plan = pack.plan_posting_bucket_ranges(ts, &plan.prefetch_bids)?;
        if bucket_plan.missing.is_empty() {
            let buckets = pack.install_posting_buckets(bucket_plan, Vec::new())?;
            return self.long_posting_finish(pack, &plan, &buckets);
        }
        if let Some(inline) = pack.inline_posting() {
            let fetched = slice_inline_buckets(
                inline,
                bucket_plan.missing.iter().map(|m| m.rel.clone()),
                "inline posting bucket out of bounds",
            )?;
            let buckets = pack.install_posting_buckets(bucket_plan, fetched)?;
            return self.long_posting_finish(pack, &plan, &buckets);
        }
        let ranges = bucket_plan
            .missing
            .iter()
            .map(|m| m.range.clone())
            .collect();
        self.wait(
            ranges,
            PrStage::LongPostingResume(Box::new(PrLongPostingWait { plan, bucket_plan })),
        )
    }

    /// Post-load half of the long posting pruning: the surviving single-chunk ids and the disjoint probe.
    fn long_posting_finish(
        &mut self,
        pack: &ChunkPackReader,
        plan: &LongNeedlePostingPlan,
        buckets: &[Arc<PostingBucket>],
    ) -> Result<PrFlow, FormatError> {
        let ts = pack.trigram_section_cached()?;
        let meta = posting_meta_of(ts)?;
        let (surviving, disjoint) = finish_long_needle_posting_pruning(
            pack.toc(),
            ts,
            meta,
            plan,
            buckets,
            &self.single_needed_bits,
            self.pack_chunk_count,
        )?;
        self.surviving_single_cids = surviving;
        self.disjoint_probe = disjoint;
        Ok(PrFlow::Next(PrStage::LongAfterPrune))
    }

    /// Long Step L2: the disjoint pruning of the multi-chunk rows, then the one frame wave the surviving
    /// chunks need (or none), chosen by the same four cases as `scan_long_needle_unified_wave`.
    fn long_after_prune(
        &mut self,
        pack: &ChunkPackReader,
        retain: Option<([u8; 16], &RetainedPackChunks)>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<PrFlow, FormatError> {
        self.disjoint_prune(pack, cancel)?;

        // The short-window prefilter of the reference runs only on local-parallel readers, so on this
        // path it is its cancel check and nothing else.
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }

        self.multi_needed_bits = if self.multi_rows.is_empty() {
            Vec::new()
        } else {
            vec![0u64; self.bitset_words]
        };
        self.any_multi_needed = false;
        for &(m, r) in &self.multi_rows {
            let (ps, cs) = self.mb_refs[m].chunk_refs(r);
            for (&p, &cid) in ps.iter().zip(cs.iter()) {
                if p == self.pack_idx {
                    bitset_set(&mut self.multi_needed_bits, cid as usize);
                    self.any_multi_needed = true;
                }
            }
        }

        if self.surviving_single_cids.is_empty() && !self.any_multi_needed {
            // Case 1: nothing to read.
            let wave = UnifiedLongNeedleWave {
                matched_single_bits: Vec::new(),
                any_single_matched: false,
                fetched_multi: HashMap::new(),
            };
            return self.long_finish(wave, retain, cancel);
        }
        if !self.any_multi_needed {
            // Case 2: single-chunk rows only.
            let (frame_groups, ranges, dict, has_trailing_dict) =
                pack.prepare_frame_chunk_groups(&self.surviving_single_cids)?;
            return self.wait(
                ranges,
                PrStage::Frames(Box::new(PrFramesWait {
                    frame_groups,
                    dict,
                    has_trailing_dict,
                    kind: PrFramesKind::LongSingle,
                })),
            );
        }
        if self.surviving_single_cids.is_empty() {
            // Case 3: multi-chunk rows only. The budget is checked before the cancel check.
            let all_needed = collect_set_bits(&self.multi_needed_bits);
            let mut total_chunk_bytes = 0usize;
            let mut total_frame_bytes = 0usize;
            pack.check_chunks_budget(&all_needed, &mut total_chunk_bytes, &mut total_frame_bytes)?;
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            if all_needed.is_empty() {
                let wave = UnifiedLongNeedleWave {
                    matched_single_bits: Vec::new(),
                    any_single_matched: false,
                    fetched_multi: HashMap::new(),
                };
                return self.long_finish(wave, retain, cancel);
            }
            let expected = all_needed.len();
            let (frame_groups, ranges, dict, has_trailing_dict) =
                pack.prepare_frame_chunk_groups(&all_needed)?;
            return self.wait(
                ranges,
                PrStage::Frames(Box::new(PrFramesWait {
                    frame_groups,
                    dict,
                    has_trailing_dict,
                    kind: PrFramesKind::LongMulti { expected },
                })),
            );
        }
        // Case 4: single-chunk and multi-chunk rows in one frame wave. The budget covers the
        // multi-chunk ids only, and is checked before the cancel check.
        let plan = plan_long_needle_unified_wave_cids(
            pack.toc(),
            &self.surviving_single_cids,
            &self.multi_needed_bits,
            self.bitset_words,
        )?;
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        if plan.combined_cids.is_empty() {
            let wave = collect_unified_long_needle_wave(
                Vec::new(),
                self.bitset_words,
                plan.multi_cids_len,
            );
            return self.long_finish(wave, retain, cancel);
        }
        let (frame_groups, ranges, dict, has_trailing_dict) =
            pack.prepare_frame_chunk_groups(&plan.combined_cids)?;
        self.wait(
            ranges,
            PrStage::Frames(Box::new(PrFramesWait {
                frame_groups,
                dict,
                has_trailing_dict,
                kind: PrFramesKind::LongUnified(Box::new(plan)),
            })),
        )
    }

    /// Long scatter: marks the single-chunk rows that matched, then checks each multi-chunk row's
    /// reconstructed payload against the needle, retaining matched chunks while the budget lasts.
    fn long_finish(
        &self,
        wave: UnifiedLongNeedleWave,
        retain: Option<([u8; 16], &RetainedPackChunks)>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<PrFlow, FormatError> {
        let mut out = self.zero_bitmaps();
        let UnifiedLongNeedleWave {
            matched_single_bits,
            any_single_matched,
            fetched_multi,
        } = wave;
        if any_single_matched {
            for &(m, r, cid) in &self.single_rows {
                if bitset_get(&matched_single_bits, cid as usize) {
                    let _ = out[m].set(r, true);
                }
            }
        }
        if !fetched_multi.is_empty() {
            let mut matcher = NeedleMatcher::new(&self.needle, self.case_insensitive);
            let mut seq_cache: HashMap<(&[u16], &[u32]), bool> = HashMap::new();
            let mut scratch_buf = Vec::new();
            for &(m, r) in &self.multi_rows {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                let key = self.mb_refs[m].chunk_refs(r);
                if let Some(&cached) = seq_cache.get(&key) {
                    if cached {
                        let _ = out[m].set(r, true);
                    }
                    continue;
                }
                let (ps, cs) = key;
                let hit = match_long_needle_chunk_iter(
                    ps.iter().copied().zip(cs.iter().copied()),
                    self.pack_idx,
                    &fetched_multi,
                    &mut matcher,
                    &mut scratch_buf,
                )?;
                seq_cache.insert(key, hit);
                if hit {
                    let _ = out[m].set(r, true);
                    retain_matched_long_needle_chunks(
                        retain,
                        self.pack_idx,
                        ps.iter().copied().zip(cs.iter().copied()),
                        &fetched_multi,
                    );
                }
            }
        }
        Ok(PrFlow::Done(out))
    }

    /// Makes `then` run after `TS03` is installed: a wave when the section is not loaded yet, a direct
    /// install from the inline section, or nothing at all when the postscript has no trigram section.
    fn ensure_trigram(&self, pack: &ChunkPackReader, then: PrStage) -> Result<PrFlow, FormatError> {
        if pack.postscript().trigram_len == 0 || pack.toc().cached_trigram_section().is_some() {
            return Ok(PrFlow::Next(then));
        }
        match pack.plan_trigram_range()? {
            Some(range) => self.wait(vec![range], PrStage::Trigram(Box::new(then))),
            None => {
                pack.install_trigram_section(None)?;
                Ok(PrFlow::Next(then))
            }
        }
    }

    fn wait(&self, ranges: Vec<Range<u64>>, resume: PrStage) -> Result<PrFlow, FormatError> {
        Ok(PrFlow::Wait(
            PendingPackWave::begin(ranges, self.coalesce_remote, self.retained_tail_start)?,
            resume,
        ))
    }

    /// One empty `Vec<Bitmap>` per slice, sized to its rows.
    fn zero_bitmaps(&self) -> Vec<Bitmap> {
        self.mb_refs
            .iter()
            .map(|refs| Bitmap::new_zeroed(refs.len()))
            .collect()
    }
}

/// Drives a [`PackRowSearchStepper`] to completion over `pack` on the `!supports_parallel_local_reads()`
/// path of `search_pack_rows_flat_multi_chunk_rows_with_threads`: each wave is read as the stepper
/// planned it.
#[allow(clippy::too_many_arguments)]
fn drive_pack_row_search(
    pack: &ChunkPackReader,
    mb_refs: &[Arc<FlatPayloadRefs>],
    mb_chunk_rows: &[Arc<Vec<usize>>],
    pack_idx: u16,
    needle: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    retain: Option<([u8; 16], &RetainedPackChunks)>,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<Vec<Bitmap>, FormatError> {
    let mut stepper = PackRowSearchStepper::new(
        mb_refs.to_vec(),
        mb_chunk_rows.to_vec(),
        pack_idx,
        needle.to_vec(),
        case_insensitive,
        read_threads,
        pack.is_remote(),
        pack.retained_tail_start(),
    );
    loop {
        match stepper.step(pack, retain, cancel)? {
            PackSearchWave::NeedRanges(ranges) => {
                let bufs = pack.read_pack_ranges_raw(&ranges)?;
                stepper.feed(bufs)?;
            }
            PackSearchWave::Done => return Ok(stepper.into_bitmaps()),
        }
    }
}

#[inline]
fn bitset_bytes_get(bits: &[u8], idx: usize) -> bool {
    bits.get(idx >> 3)
        .is_some_and(|&b| (b & (1u8 << (idx & 7))) != 0)
}

#[inline]
fn bitset_bytes_word_u64(bits: &[u8], word_idx: usize) -> u64 {
    let byte_off = word_idx << 3;
    if byte_off >= bits.len() {
        return 0;
    }
    let avail = bits.len() - byte_off;
    if avail >= 8 {
        u64::from_le_bytes([
            bits[byte_off],
            bits[byte_off + 1],
            bits[byte_off + 2],
            bits[byte_off + 3],
            bits[byte_off + 4],
            bits[byte_off + 5],
            bits[byte_off + 6],
            bits[byte_off + 7],
        ])
    } else {
        let mut buf = [0u8; 8];
        buf[..avail].copy_from_slice(&bits[byte_off..]);
        u64::from_le_bytes(buf)
    }
}

fn for_each_bitset_byte_id_while(bits: &[u8], mut f: impl FnMut(u32) -> bool) -> bool {
    let mut byte_idx = 0usize;
    while byte_idx + 8 <= bits.len() {
        let mut word = u64::from_le_bytes([
            bits[byte_idx],
            bits[byte_idx + 1],
            bits[byte_idx + 2],
            bits[byte_idx + 3],
            bits[byte_idx + 4],
            bits[byte_idx + 5],
            bits[byte_idx + 6],
            bits[byte_idx + 7],
        ]);
        let base = (byte_idx as u32) * 8;
        while word != 0 {
            let bit = word.trailing_zeros();
            word &= word - 1;
            if !f(base + bit) {
                return false;
            }
        }
        byte_idx += 8;
    }
    while byte_idx < bits.len() {
        let mut byte = bits[byte_idx];
        let base = (byte_idx as u32) * 8;
        while byte != 0 {
            let bit = byte.trailing_zeros();
            byte &= byte - 1;
            if !f(base + bit) {
                return false;
            }
        }
        byte_idx += 1;
    }
    true
}

fn for_each_bitset_byte_id(
    bits: &[u8],
    mut f: impl FnMut(u32) -> Result<(), FormatError>,
) -> Result<(), FormatError> {
    let mut byte_idx = 0usize;
    while byte_idx + 8 <= bits.len() {
        let mut word = u64::from_le_bytes([
            bits[byte_idx],
            bits[byte_idx + 1],
            bits[byte_idx + 2],
            bits[byte_idx + 3],
            bits[byte_idx + 4],
            bits[byte_idx + 5],
            bits[byte_idx + 6],
            bits[byte_idx + 7],
        ]);
        let base = (byte_idx as u32) * 8;
        while word != 0 {
            let bit = word.trailing_zeros();
            word &= word - 1;
            f(base + bit)?;
        }
        byte_idx += 8;
    }
    while byte_idx < bits.len() {
        let mut byte = bits[byte_idx];
        let base = (byte_idx as u32) * 8;
        while byte != 0 {
            let bit = byte.trailing_zeros();
            byte &= byte - 1;
            f(base + bit)?;
        }
        byte_idx += 1;
    }
    Ok(())
}

#[inline]
fn collect_needed_bits_range(needed_bits: &[u64], start: usize, end: usize, out: &mut Vec<u32>) {
    if start >= end || needed_bits.is_empty() {
        return;
    }
    let max_bits = needed_bits.len() << 6;
    let end = end.min(max_bits);
    if start >= end {
        return;
    }
    let first_word = start >> 6;
    let last_word = (end - 1) >> 6;
    for (w_idx, &word) in needed_bits
        .iter()
        .enumerate()
        .take(last_word + 1)
        .skip(first_word)
    {
        let mut w = word;
        if w_idx == first_word {
            w &= !0u64 << (start & 63);
        }
        if w_idx == last_word {
            let rem = end & 63;
            if rem != 0 {
                w &= (1u64 << rem) - 1;
            }
        }
        let base = (w_idx << 6) as u32;
        while w != 0 {
            let tz = w.trailing_zeros();
            out.push(base + tz);
            w &= w - 1;
        }
    }
}

fn append_unindexed_needed_bits(
    toc: &PackToc,
    needed_bits: &[u64],
    unindexed_frames: &[u32],
    surviving: &mut Vec<u32>,
) -> Result<(), FormatError> {
    if unindexed_frames.is_empty() {
        return Ok(());
    }
    if toc.frames_contiguous {
        let frames = &toc.frames;
        for &fid in unindexed_frames {
            let Some(frame) = frames.get(fid as usize) else {
                continue;
            };
            if frame.chunk_count == 0 {
                continue;
            }
            let start = frame.first_chunk_id as usize;
            let end = start + frame.chunk_count as usize;
            collect_needed_bits_range(needed_bits, start, end, surviving);
        }
    } else {
        for (w_idx, &word) in needed_bits.iter().enumerate() {
            let mut w = word;
            let base = (w_idx << 6) as u32;
            while w != 0 {
                let tz = w.trailing_zeros();
                let cid = base + tz;
                let loc = toc.chunks.get(cid as usize).ok_or(FormatError::Corrupt {
                    reason: "chunk_id out of bounds during unindexed frame filter",
                })?;
                if unindexed_frames.binary_search(&loc.frame_id).is_ok() {
                    surviving.push(cid);
                }
                w &= w - 1;
            }
        }
    }
    Ok(())
}

fn filter_needed_bits_with_intersection(
    toc: &PackToc,
    ts: &TrigramSectionData,
    meta: &PostingIndexMeta,
    needed_bits: &[u64],
    pack_chunk_count: usize,
    intersection: PostingIntersection,
) -> Result<Vec<u32>, FormatError> {
    if matches!(intersection, PostingIntersection::All) {
        return Ok(collect_set_bits(needed_bits));
    }
    if matches!(intersection, PostingIntersection::Empty) && ts.unindexed_frames.is_empty() {
        return Ok(Vec::new());
    }

    let frames = &toc.frames;
    let mut surviving = Vec::new();
    match (meta.granularity, intersection) {
        (_, PostingIntersection::All) => unreachable!(),
        (_, PostingIntersection::Empty) => {}
        (PackPostingGranularity::Frame, PostingIntersection::UnitIds(fids))
        | (PackPostingGranularity::Hybrid, PostingIntersection::FrameIds(fids)) => {
            if toc.frames_contiguous {
                for fid in fids {
                    if let Some(frame) = frames.get(fid as usize)
                        && frame.chunk_count > 0
                    {
                        let start = frame.first_chunk_id as usize;
                        let end = start + frame.chunk_count as usize;
                        collect_needed_bits_range(needed_bits, start, end, &mut surviving);
                    }
                }
            } else {
                for (w_idx, &word) in needed_bits.iter().enumerate() {
                    let mut w = word;
                    let base = (w_idx << 6) as u32;
                    while w != 0 {
                        let tz = w.trailing_zeros();
                        let cid = base + tz;
                        let loc = toc.chunks.get(cid as usize).ok_or(FormatError::Corrupt {
                            reason: "chunk_id out of bounds during trigram filter",
                        })?;
                        if fids.binary_search(&loc.frame_id).is_ok() {
                            surviving.push(cid);
                        }
                        w &= w - 1;
                    }
                }
            }
        }
        (PackPostingGranularity::Frame, PostingIntersection::UnitBitset(fbits))
        | (PackPostingGranularity::Hybrid, PostingIntersection::FrameBitset(fbits)) => {
            if toc.frames_contiguous {
                for_each_bitset_byte_id(&fbits, |fid| {
                    if let Some(frame) = frames.get(fid as usize)
                        && frame.chunk_count > 0
                    {
                        let start = frame.first_chunk_id as usize;
                        let end = start + frame.chunk_count as usize;
                        collect_needed_bits_range(needed_bits, start, end, &mut surviving);
                    }
                    Ok(())
                })?;
            } else {
                for (w_idx, &word) in needed_bits.iter().enumerate() {
                    let mut w = word;
                    let base = (w_idx << 6) as u32;
                    while w != 0 {
                        let tz = w.trailing_zeros();
                        let cid = base + tz;
                        let loc = toc.chunks.get(cid as usize).ok_or(FormatError::Corrupt {
                            reason: "chunk_id out of bounds during trigram filter",
                        })?;
                        if bitset_bytes_get(&fbits, loc.frame_id as usize) {
                            surviving.push(cid);
                        }
                        w &= w - 1;
                    }
                }
            }
        }
        (PackPostingGranularity::Block16, PostingIntersection::UnitIds(bids)) => {
            for b in bids {
                let start = (b as usize) << BLOCK16_SHIFT;
                let end = ((b as usize + 1) << BLOCK16_SHIFT).min(pack_chunk_count);
                collect_needed_bits_range(needed_bits, start, end, &mut surviving);
            }
        }
        (PackPostingGranularity::Block16, PostingIntersection::UnitBitset(bbits)) => {
            for_each_bitset_byte_id(&bbits, |b| {
                let start = (b as usize) << BLOCK16_SHIFT;
                let end = ((b as usize + 1) << BLOCK16_SHIFT).min(pack_chunk_count);
                collect_needed_bits_range(needed_bits, start, end, &mut surviving);
                Ok(())
            })?;
        }
        (
            PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid,
            PostingIntersection::UnitIds(cids),
        ) => {
            for cid in cids {
                if (cid as usize) < pack_chunk_count && bitset_get(needed_bits, cid as usize) {
                    surviving.push(cid);
                }
            }
        }
        (
            PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid,
            PostingIntersection::UnitBitset(cbits),
        ) => {
            for (w_idx, &n_word) in needed_bits.iter().enumerate() {
                let mut w = n_word & bitset_bytes_word_u64(&cbits, w_idx);
                let base = (w_idx << 6) as u32;
                while w != 0 {
                    let tz = w.trailing_zeros();
                    let cid = base + tz;
                    if (cid as usize) < pack_chunk_count {
                        surviving.push(cid);
                    }
                    w &= w - 1;
                }
            }
        }
        _ => {
            return Err(FormatError::Corrupt {
                reason: "unexpected posting intersection variant for granularity",
            });
        }
    }

    if !ts.unindexed_frames.is_empty() {
        append_unindexed_needed_bits(toc, needed_bits, &ts.unindexed_frames, &mut surviving)?;
        surviving.sort_unstable();
        surviving.dedup();
    }
    Ok(surviving)
}

/// Stage 1 output of `filter_needed_bits_by_trigram`: the decisions that need no I/O, and the
/// posting buckets to load in the `NeedBuckets` case.
enum NeededBitsTrigramPlan {
    SkipAll,
    KeepAll,
    NeedBuckets {
        exact: Vec<u32>,
        disjunctive: Vec<TrigramAlt>,
        bucket_ids: Vec<u16>,
    },
}

/// Pure planning half of `filter_needed_bits_by_trigram` over the loaded trigram section `ts`:
/// `SkipAll` on a pack bloom reject, `KeepAll` when there is no posting index or no bucket to
/// probe, otherwise `NeedBuckets` with the probe subset and its sorted bucket ids.
fn plan_needed_bits_trigram_postings(
    ts: &TrigramSectionData,
    probes: &NeedleTrigramProbes,
    supports_parallel_local_reads: bool,
) -> NeededBitsTrigramPlan {
    if pack_bloom_rejects_probes(ts, probes) {
        return NeededBitsTrigramPlan::SkipAll;
    }
    let Some(ref meta) = ts.posting_meta else {
        return NeededBitsTrigramPlan::KeepAll;
    };
    let max_probes = if supports_parallel_local_reads {
        MAX_LOCAL_POSTING_PROBES
    } else {
        MAX_REMOTE_POSTING_PROBES
    };
    let (exact, disjunctive) = select_probe_subset(probes, max_probes);
    let bucket_ids = posting_bucket_ids_for_probes(meta, &exact, &disjunctive);
    if bucket_ids.is_empty() {
        return NeededBitsTrigramPlan::KeepAll;
    }
    NeededBitsTrigramPlan::NeedBuckets {
        exact,
        disjunctive,
        bucket_ids,
    }
}

/// Post-load half of `filter_needed_bits_by_trigram`: intersects the loaded `buckets` (in
/// `bucket_ids` order) with the probes and keeps the needed chunks the intersection allows.
#[allow(clippy::too_many_arguments)]
fn finish_needed_bits_trigram_postings(
    toc: &PackToc,
    ts: &TrigramSectionData,
    meta: &PostingIndexMeta,
    needed_bits: &[u64],
    pack_chunk_count: usize,
    bucket_ids: &[u16],
    buckets: &[Arc<PostingBucket>],
    exact: &[u32],
    disjunctive: &[TrigramAlt],
) -> Result<Vec<u32>, FormatError> {
    let intersection =
        intersect_from_bucket_slice(toc, meta, bucket_ids, buckets, exact, disjunctive)?;
    filter_needed_bits_with_intersection(toc, ts, meta, needed_bits, pack_chunk_count, intersection)
}

fn filter_needed_bits_by_trigram(
    pack: &ChunkPackReader,
    needed_bits: &[u64],
    pack_chunk_count: usize,
    needle: &[u8],
    case_insensitive: bool,
) -> Result<Vec<u32>, FormatError> {
    if pack_chunk_count == 0 {
        return Ok(Vec::new());
    }
    if pack.toc().postscript.trigram_len == 0 {
        return Ok(collect_set_bits(needed_bits));
    }

    let probes = extract_needle_trigram_probes(needle, case_insensitive);
    if probes.is_empty() {
        return Ok(collect_set_bits(needed_bits));
    }

    let ts = pack.trigram_section_cached()?;
    match plan_needed_bits_trigram_postings(ts, &probes, pack.supports_parallel_local_reads()) {
        NeededBitsTrigramPlan::SkipAll => Ok(Vec::new()),
        NeededBitsTrigramPlan::KeepAll => Ok(collect_set_bits(needed_bits)),
        NeededBitsTrigramPlan::NeedBuckets {
            exact,
            disjunctive,
            bucket_ids,
        } => {
            let Some(ref meta) = ts.posting_meta else {
                return Ok(collect_set_bits(needed_bits));
            };
            let buckets = pack.load_posting_buckets(&bucket_ids)?;
            finish_needed_bits_trigram_postings(
                pack.toc(),
                ts,
                meta,
                needed_bits,
                pack_chunk_count,
                &bucket_ids,
                &buckets,
                &exact,
                &disjunctive,
            )
        }
    }
}

fn filter_candidates_by_trigram(
    pack: &ChunkPackReader,
    chunk_ids: &[u32],
    needle: &[u8],
    case_insensitive: bool,
) -> Result<Vec<u32>, FormatError> {
    if chunk_ids.is_empty() {
        return Ok(Vec::new());
    }
    if pack.toc().postscript.trigram_len == 0 {
        return Ok(chunk_ids.to_vec());
    }

    let probes = extract_needle_trigram_probes(needle, case_insensitive);
    if probes.is_empty() {
        return Ok(chunk_ids.to_vec());
    }

    let ts = pack.trigram_section_cached()?;
    if pack_bloom_rejects_probes(ts, &probes) {
        return Ok(Vec::new());
    }
    let Some(ref meta) = ts.posting_meta else {
        return Ok(chunk_ids.to_vec());
    };
    let max_probes = if pack.supports_parallel_local_reads() {
        MAX_LOCAL_POSTING_PROBES
    } else {
        MAX_REMOTE_POSTING_PROBES
    };
    let (exact, disj) = select_probe_subset(&probes, max_probes);
    let intersection = load_and_intersect_probes(pack, meta, &exact, &disj)?;
    if matches!(intersection, PostingIntersection::All) {
        return Ok(chunk_ids.to_vec());
    }
    if matches!(intersection, PostingIntersection::Empty) && ts.unindexed_frames.is_empty() {
        return Ok(Vec::new());
    }
    filter_chunk_ids_with_intersection(pack.toc(), ts, meta, chunk_ids, &intersection)
}

/// Keeps the `chunk_ids` that the posting `intersection` does not rule out (unindexed frames always
/// survive). Output keeps the input order.
pub(crate) fn filter_chunk_ids_with_intersection(
    toc: &PackToc,
    ts: &TrigramSectionData,
    meta: &PostingIndexMeta,
    chunk_ids: &[u32],
    intersection: &PostingIntersection,
) -> Result<Vec<u32>, FormatError> {
    let mut surviving = Vec::with_capacity(chunk_ids.len());
    for &cid in chunk_ids {
        let loc = toc.chunks.get(cid as usize).ok_or(FormatError::Corrupt {
            reason: "chunk_id out of bounds during trigram filter",
        })?;
        if !ts.unindexed_frames.is_empty()
            && ts.unindexed_frames.binary_search(&loc.frame_id).is_ok()
        {
            surviving.push(cid);
            continue;
        }
        let matched = match (meta.granularity, intersection) {
            (_, PostingIntersection::All) => true,
            (_, PostingIntersection::Empty) => false,
            (PackPostingGranularity::Frame, PostingIntersection::UnitIds(fids))
            | (PackPostingGranularity::Hybrid, PostingIntersection::FrameIds(fids)) => {
                fids.binary_search(&loc.frame_id).is_ok()
            }
            (PackPostingGranularity::Frame, PostingIntersection::UnitBitset(fbits))
            | (PackPostingGranularity::Hybrid, PostingIntersection::FrameBitset(fbits)) => {
                bitset_bytes_get(fbits, loc.frame_id as usize)
            }
            (PackPostingGranularity::Block16, PostingIntersection::UnitIds(bids)) => {
                bids.binary_search(&(cid >> BLOCK16_SHIFT)).is_ok()
            }
            (PackPostingGranularity::Block16, PostingIntersection::UnitBitset(bbits)) => {
                bitset_bytes_get(bbits, (cid >> BLOCK16_SHIFT) as usize)
            }
            (
                PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid,
                PostingIntersection::UnitIds(cids),
            ) => cids.binary_search(&cid).is_ok(),
            (
                PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid,
                PostingIntersection::UnitBitset(cbits),
            ) => bitset_bytes_get(cbits, cid as usize),
            _ => {
                return Err(FormatError::Corrupt {
                    reason: "unexpected posting intersection variant for granularity",
                });
            }
        };
        if matched {
            surviving.push(cid);
        }
    }
    Ok(surviving)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::format::Codec;
    use crate::io::{SimulatedS3Config, SimulatedS3Reader, SliceReader};
    use crate::payload::chunker::chunk_payload;
    use crate::payload::pack::{ChunkPackBuilder, PackWriteOptions};

    fn test_codec() -> Codec {
        #[cfg(miri)]
        {
            Codec::Lz4
        }
        #[cfg(not(miri))]
        {
            Codec::Zstd
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn search_flat_masked_for_test(
        pack: &ChunkPackReader,
        row_refs: &FlatPayloadRefs,
        active_mask: &Bitmap,
        pack_idx: u16,
        needle: &[u8],
        case_insensitive: bool,
        read_threads: usize,
        retain: Option<([u8; 16], &RetainedPackChunks)>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Bitmap, FormatError> {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        let mut out = Bitmap::new_zeroed(row_refs.len());
        if active_mask.all_zeros() {
            return Ok(out);
        }
        if needle.is_empty() {
            for r in active_mask.iter_ones() {
                if r < row_refs.len() && row_refs.row_kind(r) != FLAT_REF_NULL {
                    let _ = out.set(r, true);
                }
            }
            return Ok(out);
        }
        let mut matcher = NeedleMatcher::new(needle, case_insensitive);
        let mut chunk_rows = Vec::new();
        for r in active_mask.iter_ones() {
            if r >= row_refs.len() {
                break;
            }
            match row_refs.row_kind(r) {
                FLAT_REF_INLINE => {
                    if matcher.matches(row_refs.inline_bytes(r)) {
                        let _ = out.set(r, true);
                    }
                }
                FLAT_REF_CHUNKS => {
                    chunk_rows.push(r);
                }
                _ => {}
            }
        }
        let refs_arc = Arc::new(row_refs.clone());
        let rows_arc = Arc::new(chunk_rows);
        let mut bms = search_pack_rows_flat_multi_chunk_rows_with_threads(
            pack,
            &[refs_arc],
            &[rows_arc],
            pack_idx,
            needle,
            case_insensitive,
            read_threads,
            retain,
            cancel,
        )?;
        if let Some(chunk_bm) = bms.pop() {
            for r in chunk_bm.iter_ones() {
                let _ = out.set(r, true);
            }
        }
        Ok(out)
    }

    #[test]
    fn substring_search_exact_interior_boundary_absent_long_and_unicode_ilike() {
        let opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 3,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            compress_toc_lz4: true,
            write_threads: 1,
            ..PackWriteOptions::default()
        };
        let mut builder = ChunkPackBuilder::new([0x55u8; 16], opts);

        // Row 0: Null
        // Row 1: Inline <= 256 B with exact match
        // Row 2: Chunked payload with interior match ("TOKEN_INTERIOR_99") + Unicode ("Café_ÜBER_Secret")
        // Row 3: Chunked payload where needle ("CROSS_BOUNDARY_NEEDLE_42") spans chunk boundary!
        // Row 4: Chunked payload with long (> 64 B) needle spanning chunk boundary!
        // Row 5: Unrelated large chunks (> 2560 B compressed) to exercise trigram frame pruning.

        let pad_a = "a".repeat(300);
        let pad_b = "b".repeat(300);

        // Construct Row 2 (>= 512 B JSON array -> multiple chunks)
        let row2_bytes = format!(
            "[{{\"role\":\"user\",\"content\":\"{pad_a} TOKEN_INTERIOR_99 {pad_a}\"}},{{\"role\":\"assistant\",\"content\":\"{pad_b} Café_ÜBER_Secret {pad_b}\"}}]"
        );

        // Construct Row 3 with a forced chunk boundary right in the middle of "CROSS_BOUNDARY_NEEDLE_42"
        let r3_left = format!("{{\"k\":\"{}\"CROSS_BOUNDARY_", "p".repeat(280));
        let r3_right = format!("NEEDLE_42\"{}\"}}", "q".repeat(280));
        assert!(r3_left.len() >= 256);
        assert!(r3_right.len() >= 256);

        // Construct Row 4 with a > 64 B needle spanning two chunks
        let long_needle =
            "LONG_SPANNING_NEEDLE_0123456789_ABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789_END";
        assert!(long_needle.len() > 64);
        let r4_left = format!(
            "{{\"m\":\"{}LONG_SPANNING_NEEDLE_0123456789_",
            "r".repeat(280)
        );
        let r4_right = format!(
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789_END{}\"}}",
            "s".repeat(280)
        );
        assert!(r4_left.len() >= 256);
        assert!(r4_right.len() >= 256);

        // Row 5: large incompressible chunk in a separate frame so trigram bloom is emitted
        let mut noise = Vec::with_capacity(8192);
        let mut state: u64 = 0xfeed_face_cafe_beef;
        for _ in 0..8192 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // Keep bytes in '0'..='9' + 'g'..='z' so no accidental match on test needles,
            // yet high enough entropy that stored_len >= 2560!
            let b = b'g' + ((state >> 24) as u8 % 16);
            noise.push(b);
        }
        // Make sure frame 1+ gets >= 2560 B stored by adding a few noise chunks
        let mut r2_slices = Vec::new();
        chunk_payload(row2_bytes.as_bytes(), &mut r2_slices);
        let mut r2_refs = Vec::new();
        for s in r2_slices {
            r2_refs.push((0u16, builder.intern_chunk(s).unwrap()));
        }

        let r3_c0 = builder.intern_chunk(r3_left.as_bytes()).unwrap();
        let r3_c1 = builder.intern_chunk(r3_right.as_bytes()).unwrap();
        let r4_c0 = builder.intern_chunk(r4_left.as_bytes()).unwrap();
        let r4_c1 = builder.intern_chunk(r4_right.as_bytes()).unwrap();

        let mut r5_refs = Vec::new();
        for n in 0..4u8 {
            let mut chunk = noise.clone();
            chunk[0] = b'0' + n;
            r5_refs.push((0u16, builder.intern_chunk(&chunk).unwrap()));
        }

        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();

        let row_refs = vec![
            PayloadRefRow::Null,
            PayloadRefRow::Inline(b"inline TOKEN_INTERIOR_99 ok".to_vec()),
            PayloadRefRow::Chunks(r2_refs),
            PayloadRefRow::Chunks(vec![(0, r3_c0), (0, r3_c1)]),
            PayloadRefRow::Chunks(vec![(0, r4_c0), (0, r4_c1)]),
            PayloadRefRow::Chunks(r5_refs),
        ];

        let s3 = Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes,
            SimulatedS3Config::default(),
        ));
        let pack = ChunkPackReader::open(s3).unwrap();

        // 1. Exact interior + inline match
        let bm = search_pack_rows(&pack, &row_refs, 0, b"TOKEN_INTERIOR_99", false).unwrap();
        assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![1, 2]);

        // 2. Boundary match (needle <= 64 B spanning r3_c0 || r3_c1)
        let bm = search_pack_rows(&pack, &row_refs, 0, b"CROSS_BOUNDARY_NEEDLE_42", false).unwrap();
        assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![3]);

        // Also test case-insensitive boundary match
        let bm = search_pack_rows(&pack, &row_refs, 0, b"cross_boundary_needle_42", true).unwrap();
        assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![3]);

        // 3. Absent needle
        let bm = search_pack_rows(&pack, &row_refs, 0, b"DEFINITELY_NOT_PRESENT", false).unwrap();
        assert_eq!(bm.count_ones(), 0);

        // 4. Long needle (> 64 B) spanning r4_c0 || r4_c1
        let bm = search_pack_rows(&pack, &row_refs, 0, long_needle.as_bytes(), false).unwrap();
        assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![4]);

        // 5. Unicode ILIKE (non-ASCII UTF-8 'é' and 'Ü' folded to lowercase)
        let bm =
            search_pack_rows(&pack, &row_refs, 0, "cafÉ_über_secret".as_bytes(), true).unwrap();
        assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![2]);

        // Exact case-sensitive mismatch for wrong Unicode case
        let bm =
            search_pack_rows(&pack, &row_refs, 0, "cafÉ_über_secret".as_bytes(), false).unwrap();
        assert_eq!(bm.count_ones(), 0);

        // 6. Short needle (< 3 bytes, 0 trigrams) still finds exact matches without bloom pruning
        let bm = search_pack_rows(&pack, &row_refs, 0, b"42", false).unwrap();
        assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![3]);

        // 7. Empty needle matches all non-null rows (1..=5, excluding 0=Null)
        let bm = search_pack_rows(&pack, &row_refs, 0, b"", false).unwrap();
        assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![1, 2, 3, 4, 5]);

        // 8. Chunk-level search API check
        let reader_slice =
            ChunkPackReader::open(Arc::new(SliceReader::new(Vec::new()))).unwrap_err();
        assert!(matches!(reader_slice, FormatError::Corrupt { .. }));
        let chunk_hits = search_pack_chunks(&pack, b"TOKEN_INTERIOR_99", false).unwrap();
        assert_eq!(chunk_hits, vec![0]);
    }

    #[test]
    fn substring_search_boundary_succeeds_when_both_frames_pruned_by_trigram_bloom() {
        let opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 3,
            target_frame_raw_bytes: 12 * 1024,
            enable_trigram_skip: true,
            compress_toc_lz4: true,
            write_threads: 1,
            ..PackWriteOptions::default()
        };
        let mut builder = ChunkPackBuilder::new([0x77u8; 16], opts);

        // Two separate frames (each >= 2560 B stored and low bit density so trigram blooms ARE emitted).
        // Left chunk uses only 'a'..'d' + ends with "SPLIT_"; right chunk uses only 'e'..'h' + starts with "HERE!".
        // Needle "SPLIT_HERE!" has trigrams ("lit", "it_", "t_h", "_he", "her") NOT present in either chunk individually!
        let mut state: u64 = 0x9988_7766_5544_3322;
        let mut left = Vec::with_capacity(13 * 1024);
        for _ in 0..(13 * 1024 - 6) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            left.push(b'a' + ((state >> 24) as u8 % 4));
        }
        left.extend_from_slice(b"SPLIT_");

        let mut right = Vec::with_capacity(13 * 1024);
        right.extend_from_slice(b"HERE!");
        for _ in 0..(13 * 1024 - 5) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            right.push(b'm' + ((state >> 24) as u8 % 4));
        }

        let cid_l = builder.intern_chunk(&left).unwrap();
        let cid_r = builder.intern_chunk(&right).unwrap();

        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();

        let s3 = Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes,
            SimulatedS3Config::default(),
        ));
        let pack = ChunkPackReader::open(s3).unwrap();
        assert_eq!(pack.toc().frames.len(), 2);
        let pack_bloom = pack.read_pack_trigram_bloom().unwrap().unwrap();
        assert!(!pack_bloom.may_contain_hash(trigram_hash_key(trigram_key_u24(b't', b'_', b'h'))));

        // Even though BOTH frames are pruned by Step A, Step B's EdgeTable finds the exact match!
        let rows = vec![PayloadRefRow::Chunks(vec![(0, cid_l), (0, cid_r)])];
        let bm = search_pack_rows(&pack, &rows, 0, b"SPLIT_HERE!", false).unwrap();
        assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![0]);
    }

    #[test]
    fn unicode_ilike_skips_bloom_for_non_ascii_and_clipped_edge_avoids_fffd_false_positive() {
        let opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 3,
            target_frame_raw_bytes: 10 * 1024,
            enable_trigram_skip: true,
            compress_toc_lz4: true,
            write_threads: 1,
            ..PackWriteOptions::default()
        };
        let mut builder = ChunkPackBuilder::new([0x88u8; 16], opts);

        // Build >= 2560 B compressed frame with low trigram density so bloom IS emitted:
        // Chunk 0 contains "i\u{0307}" (lowercase decomposition of 'İ') and "kelvin_k" (lowercase 'K')
        // inside a high-entropy ASCII alphabet that omits many trigrams.
        let mut state: u64 = 0x1357_2468_9abc_def1;
        let mut c0 = Vec::with_capacity(11 * 1024);
        for _ in 0..10_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            c0.push(b'a' + ((state >> 24) as u8 % 4));
        }
        c0.extend_from_slice("prefix_i\u{0307}_mid_k_suffix".as_bytes());
        let cid0 = builder.intern_chunk(&c0).unwrap();

        // Chunk 1 & Chunk 2: boundary test where a 4-byte emoji '🚀' is clipped right across the
        // 63-byte edge of left_tail AND another '🚀' is clipped at the 63-byte edge of right_head!
        // Left chunk: 200 'x' + '🚀' (4 bytes) + 61 'y' => total 265 B.
        // Last 63 bytes of left_chunk start at byte 202 = 2nd continuation byte of '🚀' ([0x9A, 0x80] || 61*'y')!
        let mut left_clipped = vec![b'x'; 200];
        left_clipped.extend_from_slice("🚀".as_bytes());
        left_clipped.extend_from_slice(&[b'y'; 61]);
        assert!(std::str::from_utf8(&left_clipped).is_ok());

        // Right chunk: 61 'z' + '🚀' (4 bytes) + 200 'w' => total 265 B.
        // First 63 bytes of right_chunk end at byte 63 = 61*'z' || [0xF0, 0x9F] (incomplete trailing '🚀')!
        let mut right_clipped = vec![b'z'; 61];
        right_clipped.extend_from_slice("🚀".as_bytes());
        right_clipped.extend_from_slice(&[b'w'; 200]);
        assert!(std::str::from_utf8(&right_clipped).is_ok());

        // Also a pair that ACTUALLY contains a real U+FFFD at the boundary!
        let mut left_real_fffd = vec![b'p'; 250];
        left_real_fffd.extend_from_slice("\u{FFFD}".as_bytes());
        let right_real_fffd = vec![b'q'; 260];

        let cid_l = builder.intern_chunk(&left_clipped).unwrap();
        let cid_r = builder.intern_chunk(&right_clipped).unwrap();
        let cid_fl = builder.intern_chunk(&left_real_fffd).unwrap();
        let cid_fr = builder.intern_chunk(&right_real_fffd).unwrap();

        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
        assert!(
            pack.read_pack_trigram_bloom().unwrap().is_some(),
            "frame 0 must emit TS03 pack bloom"
        );

        let rows = vec![
            PayloadRefRow::Chunks(vec![(0, cid0)]),
            PayloadRefRow::Chunks(vec![(0, cid_l), (0, cid_r)]),
            PayloadRefRow::Chunks(vec![(0, cid_fl), (0, cid_fr)]),
        ];

        // Unicode ILIKE with 'İ' (U+0130) -> to_lowercase() == "i\u{0307}" MUST match row 0!
        let bm_i_dot = search_pack_rows(&pack, &rows, 0, "prefix_İ_mid".as_bytes(), true).unwrap();
        assert_eq!(bm_i_dot.iter_ones().collect::<Vec<_>>(), vec![0]);

        // Unicode ILIKE with 'K' (U+212A Kelvin sign) -> to_lowercase() == "k" MUST match row 0!
        let bm_kelvin = search_pack_rows(&pack, &rows, 0, "mid_K_suffix".as_bytes(), true).unwrap();
        assert_eq!(bm_kelvin.iter_ones().collect::<Vec<_>>(), vec![0]);

        // Searching ILIKE for U+FFFD MUST NOT false-positive on row 1's clipped '🚀' edges,
        // while still matching row 2's genuine U+FFFD!
        let bm_fffd = search_pack_rows(&pack, &rows, 0, "\u{FFFD}".as_bytes(), true).unwrap();
        assert_eq!(bm_fffd.iter_ones().collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn pigeonhole_boundary_bloom_zero_false_negatives_for_all_splits_5_to_64() {
        // Construct a pack with TS03 header (`edge_tail_bloom` + `edge_head_bloom`) and
        // test EVERY boundary split `1..needle.len()` for needles of length `5..=64`,
        // both case-sensitive (`LIKE`) and ASCII case-insensitive (`ILIKE`), ensuring
        // Pigeonhole boundary bloom NEVER causes a false negative AND skips EdgeTable when absent.
        let opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 3,
            target_frame_raw_bytes: 128 * 1024,
            enable_trigram_skip: true,
            compress_toc_lz4: true,
            write_threads: 1,
            ..PackWriteOptions::default()
        };
        let mut builder = ChunkPackBuilder::new([0x42u8; 16], opts);

        // Emit one low-density frame >= 1024 B compressed so TS03 header is always written.
        let mut state: u64 = 0x55aa_1122_3344_5566;
        let mut filler = Vec::with_capacity(12 * 1024);
        for _ in 0..(12 * 1024) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            filler.push(b'a' + ((state >> 24) as u8 % 4));
        }
        let filler_cid = builder.intern_chunk(&filler).unwrap();

        // Master 64-byte needle mixing uppercase, lowercase, digits, and symbols ('E'..'Z', '0'..'9', '_').
        let full_needle: Vec<u8> = (0..64)
            .map(|i| match i % 3 {
                0 => b'E' + (i as u8 % 12),
                1 => b'0' + (i as u8 % 10),
                _ => b'_',
            })
            .collect();

        // Build one representative split pair for every (len in 5..=64, split in 1..len).
        // Under Miri, sample representative lengths so the exhaustive loop finishes in seconds.
        #[cfg(miri)]
        let lens: &[usize] = &[5, 6, 7, 8, 16, 32, 64];
        #[cfg(not(miri))]
        let lens_vec: Vec<usize> = (5..=64).collect();
        #[cfg(not(miri))]
        let lens: &[usize] = &lens_vec;

        let mut cases = Vec::new();
        for &len in lens {
            let needle = &full_needle[..len];
            #[cfg(miri)]
            let splits: Vec<usize> = vec![1, len / 2, len - 1];
            #[cfg(not(miri))]
            let splits: Vec<usize> = (1..len).collect();
            for split in splits {
                let mut left = vec![b'a'; 260];
                // Encode unique marker in `'a'..'d'` so chunks don't dedup into identical IDs.
                let tag = ((len * 64 + split) as u32).to_le_bytes();
                for (j, b) in tag.iter().enumerate() {
                    left[j * 2] = b'a' + (b & 3);
                    left[j * 2 + 1] = b'a' + ((b >> 2) & 3);
                }
                left.extend_from_slice(&needle[..split]);

                let mut right = needle[split..].to_vec();
                right.extend_from_slice(&vec![b'b'; 260]);
                for (j, b) in tag.iter().enumerate() {
                    let pos = right.len() - 16 + j * 2;
                    right[pos] = b'a' + ((b >> 4) & 3);
                    right[pos + 1] = b'a' + ((b >> 6) & 3);
                }

                let lc = builder.intern_chunk(&left).unwrap();
                let rc = builder.intern_chunk(&right).unwrap();
                cases.push((len, split, lc, rc));
            }
        }

        // Also insert chunks whose edge blooms contain single-trigram collisions (`nev`, `zqx` in tail;
        // `987`, `dle` in head) to verify half-needle pigeonhole still rejects full absent needles.
        let mut edge_coll1 = vec![b'a'; 256];
        edge_coll1[..3].copy_from_slice(b"dle");
        edge_coll1[253..256].copy_from_slice(b"nev");
        builder.intern_chunk(&edge_coll1).unwrap();
        let mut edge_coll2 = vec![b'b'; 256];
        edge_coll2[..3].copy_from_slice(b"987");
        edge_coll2[253..256].copy_from_slice(b"zqx");
        builder.intern_chunk(&edge_coll2).unwrap();

        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();

        let s3 = Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes,
            SimulatedS3Config::default(),
        ));
        let pack = ChunkPackReader::open(s3.clone()).unwrap();
        let edge_blooms = pack.read_edge_trigram_blooms().unwrap();
        assert!(edge_blooms.is_some(), "TS03 edge blooms must be present");

        // Verify every single (len in 5..=64, split in 1..len) is NOT rejected by Pigeonhole
        // and matches via `search_pack_rows` for both LIKE and ASCII-lowercased ILIKE!
        for &(len, _split, lc, rc) in &cases {
            let needle = &full_needle[..len];
            assert!(
                !pack_rejects_boundary_pigeonhole(edge_blooms.as_ref(), needle, false),
                "false negative on LIKE pigeonhole check for len={len}"
            );
            let lower_needle: Vec<u8> = needle.iter().map(u8::to_ascii_lowercase).collect();
            assert!(
                !pack_rejects_boundary_pigeonhole(edge_blooms.as_ref(), &lower_needle, true),
                "false negative on ILIKE pigeonhole check for len={len}"
            );

            let rows = vec![
                PayloadRefRow::Chunks(vec![(0, filler_cid)]),
                PayloadRefRow::Chunks(vec![(0, lc), (0, rc)]),
            ];
            let bm_like = search_pack_rows(&pack, &rows, 0, needle, false).unwrap();
            assert_eq!(bm_like.iter_ones().collect::<Vec<_>>(), vec![1]);

            let bm_ilike = search_pack_rows(&pack, &rows, 0, &lower_needle, true).unwrap();
            assert_eq!(bm_ilike.iter_ones().collect::<Vec<_>>(), vec![1]);
        }

        // Verify absent needles are rejected even when single edge trigrams (`nev`, `dle`, `987`, `zqx`) collide!
        let fresh_pack = ChunkPackReader::open(s3.clone()).unwrap();
        s3.reset_counters();
        let absent = b"XYZ_NEVER_IN_EDGES_999";
        let ts = fresh_pack.trigram_section_cached().unwrap();
        assert!(pack_rejects_boundary_pigeonhole(
            ts.edge_blooms.as_ref(),
            absent,
            false
        ));
        assert!(pack_rejects_boundary_pigeonhole(
            ts.edge_blooms.as_ref(),
            b"never_present_xyz987",
            false
        ));
        assert!(pack_rejects_boundary_pigeonhole(
            ts.edge_blooms.as_ref(),
            b"zqxj_rare_needle",
            false
        ));
        let rows = vec![PayloadRefRow::Chunks(vec![
            (0, cases[0].2),
            (0, cases[0].3),
        ])];
        let bm_abs = search_pack_rows(&fresh_pack, &rows, 0, absent, false).unwrap();
        assert_eq!(bm_abs.count_ones(), 0);
        // Only the TS03 trigram section was read (never EdgeTable or data frames)!
        let counters_after = s3.counters();
        assert!(counters_after.bytes_requested <= fresh_pack.postscript().trigram_len as u64);
    }

    #[test]
    fn parallel_pack_frame_search_matches_single_threaded() {
        let opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 3,
            target_frame_raw_bytes: 512,
            enable_trigram_skip: true,
            compress_toc_lz4: true,
            write_threads: 1,
            ..PackWriteOptions::default()
        };
        let mut builder = ChunkPackBuilder::new([0x77u8; 16], opts);
        let mut rows = Vec::new();
        for i in 0..40u32 {
            let chunk = if i % 7 == 0 {
                format!("chunk-{i}-TARGET_NEEDLE_ABC-{}", "X".repeat(300))
            } else {
                format!("chunk-{i}-ordinary-payload-{}", "Y".repeat(300))
            };
            let cid = builder.intern_chunk(chunk.as_bytes()).unwrap();
            rows.push(PayloadRefRow::Chunks(vec![(0, cid)]));
        }
        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        let pack = ChunkPackReader::open(Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes,
            SimulatedS3Config::default(),
        )))
        .unwrap();
        assert!(pack.toc().frames.len() >= 4);

        let all_mask = Bitmap::new_ones(rows.len());
        let seq = search_pack_rows_masked_with_threads(
            &pack,
            &rows,
            &all_mask,
            0,
            b"target_needle_abc",
            true,
            1,
        )
        .unwrap();
        let par = search_pack_rows_masked_with_threads(
            &pack,
            &rows,
            &all_mask,
            0,
            b"target_needle_abc",
            true,
            4,
        )
        .unwrap();
        assert_eq!(seq, par);
        assert_eq!(
            par.iter_ones().collect::<Vec<_>>(),
            vec![0, 7, 14, 21, 28, 35]
        );
    }

    #[test]
    fn non_contiguous_chunk_loc_frame_id_sets_flag_false_and_avoids_false_negatives() {
        use crate::format::{PACK_POSTSCRIPT_LEN, encode_pack_toc_soa};

        let opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 3,
            target_frame_raw_bytes: 12 * 1024,
            enable_trigram_skip: true,
            compress_toc_lz4: false,
            write_threads: 1,
            ..PackWriteOptions::default()
        };
        let mut builder = ChunkPackBuilder::new([0x88u8; 16], opts);

        // Frame 0: pseudo-random 'a'..'d' (no "ALPHA_NEEDLE_99", stored_len >= 1024 so bloom emits).
        let mut state: u64 = 0x1122_3344_5566_7788;
        let mut frame0_chunk = Vec::with_capacity(13 * 1024);
        for _ in 0..(13 * 1024) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            frame0_chunk.push(b'a' + ((state >> 24) as u8 % 4));
        }

        // Frame 1: pseudo-random 'm'..'p' containing "ALPHA_NEEDLE_99".
        let mut frame1_chunk = Vec::with_capacity(13 * 1024);
        frame1_chunk.extend_from_slice(b"ALPHA_NEEDLE_99");
        for _ in 0..(13 * 1024 - 15) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            frame1_chunk.push(b'm' + ((state >> 24) as u8 % 4));
        }

        let cid0 = builder.intern_chunk(&frame0_chunk).unwrap();
        let cid1 = builder.intern_chunk(&frame1_chunk).unwrap();
        assert_eq!((cid0, cid1), (0, 1));

        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();

        let orig_pack =
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        assert!(orig_pack.toc().frames_contiguous);
        assert_eq!(orig_pack.toc().frames.len(), 2);
        assert!(
            orig_pack.read_pack_trigram_bloom().unwrap().is_some(),
            "expected TS03 pack bloom"
        );

        // Craft a pack with the exact same frames/data/blooms, except swap ChunkLoc[0] and ChunkLoc[1]
        // while keeping frames[0] = 0..1 and frames[1] = 1..1 (`chunks[0].frame_id == 1`).
        let ps_orig = *orig_pack.postscript();
        let toc_start = pack_bytes.len() - ps_orig.toc_stored_len as usize;
        let mut crafted = pack_bytes[..toc_start].to_vec();
        let new_toc = encode_pack_toc_soa(
            &orig_pack.toc().frames,
            &[orig_pack.toc().chunks[1], orig_pack.toc().chunks[0]],
        )
        .unwrap();
        let new_crc = crc32c::crc32c(&new_toc);
        crafted.extend_from_slice(&new_toc);

        let mut new_ps = ps_orig;
        new_ps.toc_raw_len = new_toc.len() as u32;
        new_ps.toc_stored_len = (new_toc.len() + PACK_POSTSCRIPT_LEN) as u32;
        new_ps.toc_crc32c = new_crc;
        crafted.extend_from_slice(&new_ps.encode());

        let crafted_pack = ChunkPackReader::open(Arc::new(SliceReader::new(crafted))).unwrap();
        assert!(
            !crafted_pack.toc().frames_contiguous,
            "mismatched ChunkLoc.frame_id must set frames_contiguous = false"
        );

        let rows = vec![PayloadRefRow::Chunks(vec![(0, 0)])];
        let bm = search_pack_rows(&crafted_pack, &rows, 0, b"ALPHA_NEEDLE_99", false).unwrap();
        assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![0]);
    }

    #[test]
    fn exhaustive_unicode_ilike_ascii_run_soundness() {
        // Mathematically prove across ALL Unicode scalar values 0..=0x10FFFF that NO non-ASCII
        // scalar has `c.to_lowercase()` producing any byte allowed inside an extracted ASCII run
        // (excluding 'k'/'K'/'s'/'S' and trailing 'i'/'I' before U+0307/EOF).
        for cp in 0u32..=0x10_FFFF {
            let Some(c) = char::from_u32(cp) else {
                continue;
            };
            if c.is_ascii() {
                continue;
            }
            for lc in c.to_lowercase() {
                if lc.is_ascii() {
                    let b = lc as u8;
                    let is_allowed_mid = is_safe_ilike_ascii_byte(b);
                    let is_i_with_combining_dot =
                        b == b'i' && c.to_lowercase().collect::<String>() == "i\u{0307}";
                    assert!(
                        !is_allowed_mid || is_i_with_combining_dot,
                        "non-ASCII U+{cp:04X} ({c}) lowercases to unsafe ASCII byte 0x{b:02X}"
                    );
                }
            }
        }
    }

    #[test]
    fn unicode_ilike_trigram_pruning_alienacion_and_flat_search_parity() {
        let mut builder = ChunkPackBuilder::new(
            [0xA1u8; 16],
            PackWriteOptions {
                target_frame_raw_bytes: 8 * 1024,
                codec: Codec::None,
                zstd_level: 1,
                enable_trigram_skip: true,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        builder.enable_boundary_tracking();

        // Build >= 2560 B frame 0 with low trigram density containing "Alienación" and "ALIENACIÓN",
        // followed by a separate frame 1 without "alienac" so trigram pruning skips frame 1.
        let mut frame0_match = Vec::with_capacity(4096);
        let mut state = 0x1234_5678_9abc_def0u64;
        for _ in 0..4000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            frame0_match.push(b'q' + ((state >> 24) as u8 % 4));
        }
        frame0_match.extend_from_slice(" ... Alienación en progreso ... ".as_bytes());
        let cid0 = builder.intern_chunk(&frame0_match).unwrap();

        let mut frame0_upper = frame0_match.clone();
        let len_u = frame0_upper.len();
        frame0_upper.truncate(len_u - " ... Alienación en progreso ... ".len());
        frame0_upper.extend_from_slice(" ... ALIENACIÓN TOTAL ... ".as_bytes());
        let cid1 = builder.intern_chunk(&frame0_upper).unwrap();

        let mut frame1_absent = Vec::with_capacity(4096);
        for _ in 0..4096 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            frame1_absent.push(b'm' + ((state >> 24) as u8 % 4));
        }
        let cid2 = builder.intern_chunk(&frame1_absent).unwrap();
        assert_eq!((cid0, cid1, cid2), (0, 1, 2));

        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        let s3 = Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes,
            SimulatedS3Config::default(),
        ));
        let pack = ChunkPackReader::open(s3.clone()).unwrap();
        assert_eq!(pack.postscript().edge_table_len, 0);

        let probes = extract_ilike_trigram_probes("Alienación".as_bytes());
        assert!(!probes.is_empty());

        let rows = vec![
            PayloadRefRow::Chunks(vec![(0, 0)]),
            PayloadRefRow::Chunks(vec![(0, 1)]),
            PayloadRefRow::Chunks(vec![(0, 2)]),
            PayloadRefRow::Inline("Sin Alienación aquí".as_bytes().to_vec()),
            PayloadRefRow::Null,
        ];
        let mut encoded = Vec::new();
        crate::payload::encode_payload_refs(&rows, &mut encoded).unwrap();
        let flat =
            crate::payload::decode_payload_refs_flat(&encoded, rows.len(), 64 * 1024).unwrap();
        let mask = Bitmap::new_ones(rows.len());

        for needle in ["Alienación".as_bytes(), "ALIENACIÓN".as_bytes()] {
            let bm_rows = search_pack_rows(&pack, &rows, 0, needle, true).unwrap();
            let bm_flat =
                search_flat_masked_for_test(&pack, &flat, &mask, 0, needle, true, 1, None, None)
                    .unwrap();
            assert_eq!(bm_rows.iter_ones().collect::<Vec<_>>(), vec![0, 1, 3]);
            assert_eq!(bm_flat.iter_ones().collect::<Vec<_>>(), vec![0, 1, 3]);
        }

        // Verify absent Unicode ILIKE needle short-circuits completely when edge_table_len == 0.
        let before = s3.counters();
        let bm_absent = search_flat_masked_for_test(
            &pack,
            &flat,
            &mask,
            0,
            "Desaparición".as_bytes(),
            true,
            1,
            None,
            None,
        )
        .unwrap();
        let after = s3.counters();
        assert!(bm_absent.all_zeros());
        assert_eq!(
            after.gets - before.gets,
            0,
            "absent Unicode ILIKE with cached trigram section must read 0 extra frames/EdgeTable"
        );
    }

    #[test]
    fn unicode_ilike_boundary_pigeonhole_repros_and_expansion_gt_64() {
        let build_pack_and_search =
            |left_suffix: &[u8], right_prefix: &[u8], needle: &[u8]| -> Vec<usize> {
                let mut builder = ChunkPackBuilder::new(
                    [0xB2u8; 16],
                    PackWriteOptions {
                        target_frame_raw_bytes: 16 * 1024,
                        codec: Codec::None,
                        zstd_level: 1,
                        enable_trigram_skip: true,
                        compress_toc_lz4: false,
                        write_threads: 1,
                        ..PackWriteOptions::default()
                    },
                );
                let mut left = vec![b'q'; 2048];
                left.extend_from_slice(left_suffix);
                let mut right = right_prefix.to_vec();
                right.extend_from_slice(&vec![b'm'; 2048]);

                let lc = builder.intern_chunk(&left).unwrap();
                let rc = builder.intern_chunk(&right).unwrap();
                let mut pack_bytes = Vec::new();
                builder.finish(&mut pack_bytes).unwrap();

                let pack = ChunkPackReader::open(Arc::new(SimulatedS3Reader::from_bytes(
                    pack_bytes,
                    SimulatedS3Config::default(),
                )))
                .unwrap();
                let edge_blooms = pack.read_edge_trigram_blooms().unwrap();
                assert!(
                    !pack_rejects_boundary_pigeonhole(edge_blooms.as_ref(), needle, true),
                    "pigeonhole must not reject boundary match for needle {:?}",
                    String::from_utf8_lossy(needle)
                );

                let rows = vec![PayloadRefRow::Chunks(vec![(0, lc), (0, rc)])];
                let bm = search_pack_rows(&pack, &rows, 0, needle, true).unwrap();
                bm.iter_ones().collect()
            };

        // Repro A: needle = "abkdfédef" vs boundary "...abKdfÉd" || "ef..."
        assert_eq!(
            build_pack_and_search(
                "ab\u{212A}df\u{00C9}d".as_bytes(),
                b"ef",
                "abkdfédef".as_bytes(),
            ),
            vec![0]
        );

        // Repro B: needle = "xabcİdef" vs boundary "...xabcİd" || "ef..."
        assert_eq!(
            build_pack_and_search(
                "xabc\u{0130}d".as_bytes(),
                b"ef",
                "xabc\u{0130}def".as_bytes(),
            ),
            vec![0]
        );

        // Repro C: needle = "abcİdef" vs boundary "...abcİd" || "ef..."
        assert_eq!(
            build_pack_and_search(
                "abc\u{0130}d".as_bytes(),
                b"ef",
                "abc\u{0130}def".as_bytes(),
            ),
            vec![0]
        );

        // Repro #5: needle = "kkkkkkkkkkkkkkkkkkkkkké" (24 B) vs "K".repeat(22) + "é" (68 B, split 65/3)
        let haystack = format!("{}\u{00E9}", "\u{212A}".repeat(22));
        let hb = haystack.as_bytes();
        assert_eq!(hb.len(), 68);
        let needle_k = format!("{}é", "k".repeat(22));
        assert_eq!(needle_k.len(), 24);
        assert_eq!(
            build_pack_and_search(&hb[..65], &hb[65..], needle_k.as_bytes()),
            vec![0]
        );
    }

    #[test]
    fn multi_chunk_row_rejects_pack_without_edge_table() {
        let mut builder = ChunkPackBuilder::new(
            [0xC3u8; 16],
            PackWriteOptions {
                target_frame_raw_bytes: 8 * 1024,
                codec: Codec::None,
                zstd_level: 1,
                enable_trigram_skip: true,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        builder.enable_boundary_tracking();

        let mut chunk0 = Vec::with_capacity(4096);
        let mut state = 0x9876_5432_10fe_dcba_u64;
        for _ in 0..4096 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            chunk0.push(b'a' + ((state >> 24) as u8 % 4));
        }
        let mut chunk1 = chunk0.clone();
        chunk1[0] = b'z';
        let cid0 = builder.intern_chunk(&chunk0).unwrap();
        let cid1 = builder.intern_chunk(&chunk1).unwrap();

        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        let pack = ChunkPackReader::open(Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes,
            SimulatedS3Config::default(),
        )))
        .unwrap();
        assert_eq!(pack.postscript().edge_table_len, 0);

        let rows = vec![PayloadRefRow::Chunks(vec![(0, cid0), (0, cid1)])];

        // Short-circuit path (absent needle, trigram bloom rejects frame).
        let err_short = search_pack_rows(&pack, &rows, 0, b"XYZ_ABSENT_999", false).unwrap_err();
        assert!(matches!(
            err_short,
            FormatError::Corrupt {
                reason: "multi-chunk row references pack without edge table",
            }
        ));

        // Non-short-circuit path (`needle.len() < 5`, enters `search_short_needle_rows`).
        let err_non_sc = search_pack_rows(&pack, &rows, 0, b"ab", false).unwrap_err();
        assert!(matches!(
            err_non_sc,
            FormatError::Corrupt {
                reason: "multi-chunk row references pack without edge table",
            }
        ));
    }

    #[test]
    fn m11_unicode_ilike_greek_final_sigma_across_chunk_boundaries() {
        let mut builder = ChunkPackBuilder::new(
            [0x91u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                target_frame_raw_bytes: 16 * 1024,
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );
        // Row 0: "...αΣ" || "a..."
        let c0_left = format!("{}αΣ", "x".repeat(300));
        let c0_right = format!("a{}", "y".repeat(300));
        let cid0_l = builder.intern_chunk(c0_left.as_bytes()).unwrap();
        let cid0_r = builder.intern_chunk(c0_right.as_bytes()).unwrap();

        // Row 1: "...αΣ" || ("." * 63 + "a")
        let c1_right = format!("{}a{}", ".".repeat(63), "z".repeat(250));
        let cid1_r = builder.intern_chunk(c1_right.as_bytes()).unwrap();

        // Row 2: "ΟΔΥΣΣΕΥΣ" chunked across two chunks.
        let c2_left = format!("{}ΟΔΥΣ", "m".repeat(300));
        let c2_right = format!("ΣΕΥΣ{}", "n".repeat(300));
        let cid2_l = builder.intern_chunk(c2_left.as_bytes()).unwrap();
        let cid2_r = builder.intern_chunk(c2_right.as_bytes()).unwrap();

        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();

        let chunked_rows = vec![
            PayloadRefRow::Chunks(vec![(0, cid0_l), (0, cid0_r)]),
            PayloadRefRow::Chunks(vec![(0, cid0_l), (0, cid1_r)]),
            PayloadRefRow::Chunks(vec![(0, cid2_l), (0, cid2_r)]),
        ];
        let inline_rows = vec![
            PayloadRefRow::Inline(format!("{c0_left}{c0_right}").into_bytes()),
            PayloadRefRow::Inline(format!("{c0_left}{c1_right}").into_bytes()),
            PayloadRefRow::Inline(format!("{c2_left}{c2_right}").into_bytes()),
        ];

        for needle in [
            "ασa".as_bytes(),
            "αΣa".as_bytes(),
            "ας".as_bytes(),
            format!("ασ{}a", ".".repeat(63)).as_bytes(),
            "οδυσσευς".as_bytes(),
            "ς".as_bytes(),
        ] {
            let chunked_hits = search_pack_rows(&pack, &chunked_rows, 0, needle, true).unwrap();
            let inline_hits = search_pack_rows(&pack, &inline_rows, 0, needle, true).unwrap();
            assert_eq!(
                chunked_hits.iter_ones().collect::<Vec<_>>(),
                inline_hits.iter_ones().collect::<Vec<_>>(),
                "mismatch for needle {:?}",
                std::str::from_utf8(needle)
            );
        }

        // Verify `"ΟΔΥΣΣΕΥΣ" ILIKE '%ς'` hits row 2 (and `"ασa"` hits row 0).
        let hit_final_sigma = search_pack_rows(&pack, &chunked_rows, 0, "ς".as_bytes(), true)
            .unwrap()
            .iter_ones()
            .collect::<Vec<_>>();
        assert!(hit_final_sigma.contains(&2));
        let hit_split = search_pack_rows(&pack, &chunked_rows, 0, "ασa".as_bytes(), true)
            .unwrap()
            .iter_ones()
            .collect::<Vec<_>>();
        assert_eq!(hit_split, vec![0]);
    }

    #[test]
    fn search_retaining_unicode_ilike_mid_codepoint_split_matches_lossy() {
        // B1 regression: when a multi-chunk UTF-8 payload splits a codepoint across CDC chunks,
        // individual chunk slices fail `std::str::from_utf8`. Both short-needle and long-needle
        // retaining searches must match Unicode ILIKE identically to non-retaining search.
        let pack_id = [0xB1; 16];
        let mut builder = ChunkPackBuilder::new(
            pack_id,
            PackWriteOptions {
                codec: Codec::None,
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );

        // Chunk 0 ends with the first byte (0xC3) of 'é' (0xC3 0xA9), making chunk 0 invalid UTF-8
        // on its own while containing uppercase "CAFÉ" in its interior.
        let mut c0 = Vec::new();
        c0.extend_from_slice(&b"a".repeat(260));
        c0.extend_from_slice("CAFÉ ".as_bytes());
        c0.extend_from_slice(&b"b".repeat(80));
        c0.push(0xC3); // incomplete leading byte of 'é'

        // Chunk 1 starts with continuation byte 0xA9 of 'é', also invalid standalone UTF-8,
        // and contains a >64 B uppercase Unicode needle segment.
        let long_tail_upper =
            "LONG_UNICODE_NEEDLE_CAFÉ_EXCEEDING_SIXTY_FOUR_BYTES_ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let long_tail_lower =
            "long_unicode_needle_café_exceeding_sixty_four_bytes_abcdefghijklmnopqrstuvwxyz";
        assert!(long_tail_lower.len() > MAX_EDGE_NEEDLE_LEN);
        let mut c1 = Vec::new();
        c1.push(0xA9); // trailing continuation byte of 'é'
        c1.extend_from_slice(&b"c".repeat(120));
        c1.extend_from_slice(long_tail_upper.as_bytes());
        c1.extend_from_slice(&b"d".repeat(120));

        // Chunk 2 has no match.
        let c2 = b"zzzzzzzzzzzzzzzz".repeat(20);

        // Verify chunks 0 and 1 are genuinely invalid standalone UTF-8, while c0 || c1 is valid UTF-8.
        assert!(std::str::from_utf8(&c0).is_err());
        assert!(std::str::from_utf8(&c1).is_err());
        let mut joined = c0.clone();
        joined.extend_from_slice(&c1);
        assert!(std::str::from_utf8(&joined).is_ok());

        let cid0 = builder.intern_chunk(&c0).unwrap();
        let cid1 = builder.intern_chunk(&c1).unwrap();
        let cid2 = builder.intern_chunk(&c2).unwrap();

        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();

        let rows = vec![
            PayloadRefRow::Chunks(vec![(0, cid0), (0, cid1)]),
            PayloadRefRow::Chunks(vec![(0, cid2)]),
        ];
        let mut encoded = Vec::new();
        crate::payload::encode_payload_refs(&rows, &mut encoded).unwrap();
        let flat =
            crate::payload::decode_payload_refs_flat(&encoded, rows.len(), 64 * 1024).unwrap();
        let mask = Bitmap::new_ones(rows.len());

        for needle in ["café".as_bytes(), long_tail_lower.as_bytes()] {
            for threads in [1usize, 2] {
                let bm_no_retain = search_flat_masked_for_test(
                    &pack, &flat, &mask, 0, needle, true, threads, None, None,
                )
                .unwrap();
                let retained = RetainedPackChunks::default();
                let bm_retain = search_flat_masked_for_test(
                    &pack,
                    &flat,
                    &mask,
                    0,
                    needle,
                    true,
                    threads,
                    Some((pack_id, &retained)),
                    None,
                )
                .unwrap();
                assert_eq!(bm_no_retain.iter_ones().collect::<Vec<_>>(), vec![0]);
                assert_eq!(bm_retain.iter_ones().collect::<Vec<_>>(), vec![0]);
                let map = retained.into_map();
                assert!(map.contains_key(&(pack_id, cid0)));
                assert!(map.contains_key(&(pack_id, cid1)));
            }
        }
    }

    #[test]
    fn retained_pack_chunks_enforces_strict_cap_across_parallel_frames() {
        // B2 regression: even across many concurrent frames matching a broad needle,
        // retained bytes never exceed the configured atomic budget.
        let pack_id = [0xB2; 16];
        let mut builder = ChunkPackBuilder::new(
            pack_id,
            PackWriteOptions {
                codec: Codec::None,
                target_frame_raw_bytes: 32 * 1024,
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );
        let mut rows = Vec::new();
        for i in 0..40u32 {
            let mut payload = format!("BROAD_HIT_{i:04}_").into_bytes();
            payload.resize(16 * 1024, b'x');
            let cid = builder.intern_chunk(&payload).unwrap();
            rows.push(PayloadRefRow::Chunks(vec![(0, cid)]));
        }
        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
        assert!(pack.toc().frames.len() >= 10);

        let mut encoded = Vec::new();
        crate::payload::encode_payload_refs(&rows, &mut encoded).unwrap();
        let flat = crate::payload::decode_payload_refs_flat(&encoded, rows.len(), 2 * 1024 * 1024)
            .unwrap();
        let mask = Bitmap::new_ones(rows.len());

        let cap = 64 * 1024usize;
        for threads in [1usize, 4] {
            let retained = RetainedPackChunks::new(cap);
            let bm = search_flat_masked_for_test(
                &pack,
                &flat,
                &mask,
                0,
                b"BROAD_HIT_",
                false,
                threads,
                Some((pack_id, &retained)),
                None,
            )
            .unwrap();
            assert_eq!(bm.count_ones(), rows.len());
            assert!(
                retained.used_bytes() <= cap,
                "used_bytes {} exceeded cap {} (threads={threads})",
                retained.used_bytes(),
                cap
            );
            let map = retained.into_map();
            let total_retained: usize = map.values().map(Bytes::len).sum();
            assert!(total_retained <= cap);
            assert!(total_retained > 0);
        }
    }

    #[test]
    fn same_frame_siblings_high_density_row_is_linear() {
        // B3 regression: a row placing K=2_000 distinct 256 B chunks into a single frame must
        // build and query same-frame siblings in O(K) time and memory without O(K^3) blowup.
        let pack_id = [0xB3; 16];
        let mut builder = ChunkPackBuilder::new(
            pack_id,
            PackWriteOptions {
                codec: Codec::None,
                target_frame_raw_bytes: 1024 * 1024,
                max_frame_raw_bytes_cap: None,
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );
        let k = 2_000usize;
        let mut row_refs_cids = Vec::with_capacity(k);
        for i in 0..k {
            let mut chunk = format!("SIB_HIT_{i:05}_").into_bytes();
            chunk.resize(256, b'q');
            let cid = builder.intern_chunk(&chunk).unwrap();
            row_refs_cids.push((0u16, cid));
        }
        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
        assert_eq!(pack.toc().frames.len(), 1);

        let rows = vec![PayloadRefRow::Chunks(row_refs_cids)];
        let mut encoded = Vec::new();
        crate::payload::encode_payload_refs(&rows, &mut encoded).unwrap();
        let flat =
            crate::payload::decode_payload_refs_flat(&encoded, rows.len(), 1024 * 1024).unwrap();
        let mask = Bitmap::new_ones(rows.len());

        let cap = 32 * 1024usize;
        let retained = RetainedPackChunks::new(cap);
        let bm = search_flat_masked_for_test(
            &pack,
            &flat,
            &mask,
            0,
            b"SIB_HIT_",
            false,
            1,
            Some((pack_id, &retained)),
            None,
        )
        .unwrap();
        assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![0]);
        assert_eq!(retained.used_bytes(), cap);
        let map = retained.into_map();
        assert_eq!(map.values().map(Bytes::len).sum::<usize>(), cap);
    }

    #[test]
    fn pass14a_unicode_lowercase_bytes_matches_scalar_edge_cases() {
        let long_ascii = "The Quick Brown Fox Jumps Over 12345 Lazy Dogs! ".repeat(4);
        assert!(long_ascii.len() > 128);
        let mixed_long = format!(
            "{}ΟΔΥΣΣΕΥΣς {}İSTANBUL {}Kelvin {}ſhort {}日本語🚀🔥 {}",
            "A".repeat(75),
            "B".repeat(67),
            "C".repeat(65),
            "D".repeat(33),
            "E".repeat(19),
            "Z".repeat(80),
        );
        let cases = [
            "",
            "a",
            "Z",
            "Hello, World! 0123456789 _-[]{}",
            long_ascii.as_str(),
            "ς",
            "Σ",
            "ΟΔΥΣΣΕΥΣ",
            "ΟΔΥΣΣΕΥς",
            "İ",
            "İSTANBUL",
            "K",
            "KELVIN",
            "ſ",
            "ſhort",
            "Alienación",
            "ALIENACIÓN",
            "日本語テキスト",
            "🚀🎉🔥",
            mixed_long.as_str(),
        ];

        let mut scalar = String::new();
        let mut fast = Vec::new();
        for s in cases {
            unicode_lowercase_context_free_into(s, &mut scalar);
            unicode_lowercase_context_free_into_bytes(s, &mut fast);
            assert_eq!(
                fast.as_slice(),
                scalar.as_bytes(),
                "mismatch for input {s:?}"
            );
        }
    }

    #[test]
    fn pass14a_needle_matcher_unicode_ilike_special_foldings_and_ascii_fast_reject() {
        // Kelvin sign U+212A lowercases to ASCII 'k' -> needle_has_non_ascii == false!
        let mut kelvin = NeedleMatcher::new("\u{212A}".as_bytes(), true);
        assert!(kelvin.matches(b"k"));
        assert!(kelvin.matches(b"K"));
        assert!(kelvin.matches("300 \u{212A}".as_bytes()));
        assert!(!kelvin.matches(b"hello world"));

        // Long s U+017F is already lowercase under `char::to_lowercase()` (only `to_uppercase()` is 'S'),
        // so `unicode_lowercase_context_free_into_bytes("ſ") == "ſ"` (non-ASCII): matches "ſong" and
        // agrees with `unicode_lowercase_context_free_into` by NOT matching ASCII "s"/"S".
        let mut long_s = NeedleMatcher::new("\u{017F}".as_bytes(), true);
        assert!(long_s.matches("\u{017F}ong".as_bytes()));
        assert!(!long_s.matches(b"s"));
        assert!(!long_s.matches(b"S"));
        assert!(!long_s.matches(b"hello world"));

        // Turkish dotted I (U+0130 -> "i\u{0307}") matches decomposed lowercase and uppercase, rejects ASCII.
        let mut dotted_i = NeedleMatcher::new("\u{0130}".as_bytes(), true);
        assert!(dotted_i.matches("i\u{0307}stanbul".as_bytes()));
        assert!(dotted_i.matches("\u{0130}STANBUL".as_bytes()));
        assert!(!dotted_i.matches(b"istanbul"));

        // Greek final sigma folds to sigma.
        let mut sigma = NeedleMatcher::new("ς".as_bytes(), true);
        assert!(sigma.matches("ΟΔΥΣΣΕΥΣ".as_bytes()));
        assert!(!sigma.matches(b"pure ascii text without greek"));

        // Non-ASCII lowercase needle fast-rejects pure-ASCII haystacks, matches Unicode.
        let mut alien = NeedleMatcher::new("Alienación".as_bytes(), true);
        assert!(!alien.matches(b"Alienacion without accent"));
        assert!(!alien.matches("PURE ASCII ".repeat(20).as_bytes()));
        assert!(alien.matches("la ALIENACIÓN moderna".as_bytes()));
        assert!(alien.matches("alienación".as_bytes()));
    }

    #[test]
    fn pass15a_exhaustive_unicode_tolower_ascii_and_caseless_cjk_invariants() {
        // 1. Exhaustive proof over all non-ASCII Unicode scalars (`0x80..=0x10_FFFF`):
        //    the ONLY scalars whose `char::to_lowercase()` emits any ASCII byte are
        //    U+0130 ('İ' -> "i\u{0307}", 'i' immediately followed by non-ASCII 0xCC)
        //    and U+212A ('K' -> "k").
        // 2. Every scalar in U+3000..=U+9FFF | U+AC00..=U+D7AF is caseless (`to_lowercase == [c]`)
        //    and 3-byte UTF-8 (`len_utf8() == 3`).
        for cp in 0x80u32..=0x10_FFFF {
            let Some(c) = char::from_u32(cp) else {
                continue;
            };
            let lowered: Vec<char> = c.to_lowercase().collect();
            if lowered.iter().any(char::is_ascii) {
                assert!(
                    c == '\u{0130}' || c == '\u{212A}',
                    "unexpected non-ASCII scalar U+{cp:04X} ({c:?}) lowercasing to ASCII: {lowered:?}"
                );
                if c == '\u{0130}' {
                    assert_eq!(lowered, vec!['i', '\u{0307}']);
                    let utf8: String = lowered.iter().collect();
                    assert_eq!(utf8.as_bytes(), &[b'i', 0xCC, 0x87]);
                } else {
                    assert_eq!(lowered, vec!['k']);
                }
            }
            if matches!(c, '\u{3000}'..='\u{9FFF}' | '\u{AC00}'..='\u{D7AF}') {
                assert_eq!(
                    lowered,
                    vec![c],
                    "expected caseless CJK/Hangul U+{cp:04X}, got {lowered:?}"
                );
                assert_eq!(c.len_utf8(), 3, "expected 3-byte UTF-8 for U+{cp:04X}");
            }
        }

        // Verify CJK/Hangul fast-copy matches scalar reference across all range boundaries
        // (including adjacent non-CJK scalars such as U+2FFF, U+A640 Cyrillic uppercase, U+D7B0).
        let boundary_str = "ABC\u{2FFF}\u{3000}日本語テスト\u{9FFF}\u{A000}\u{A640}\u{ABFF}\u{AC00}한국어테스트\u{D7AF}\u{D7B0}XYZ";
        let mut scalar = String::new();
        let mut fast = Vec::new();
        unicode_lowercase_context_free_into(boundary_str, &mut scalar);
        unicode_lowercase_context_free_into_bytes(boundary_str, &mut fast);
        assert_eq!(fast.as_slice(), scalar.as_bytes());

        // Verify anchor extraction directly on representative needles.
        let anchor_for = |needle: &str| -> Option<UnicodeMaskedAnchor> {
            let mut raw_lower = Vec::new();
            ascii_lowercase_into(needle.as_bytes(), &mut raw_lower);
            let mut uni_lower = Vec::new();
            unicode_lowercase_context_free_into_bytes(needle, &mut uni_lower);
            extract_unicode_ilike_masked_anchor(&uni_lower, &raw_lower)
        };
        let matches_anchor = |a: &UnicodeMaskedAnchor, hay: &[u8]| {
            a.targets.len() == hay.len()
                && hay
                    .iter()
                    .zip(a.targets.iter().zip(a.masks.iter()))
                    .all(|(&h, (&t, &m))| (h | m) == t)
        };
        let a_alien = anchor_for("Alienación").expect("Alienación anchor");
        assert_eq!(a_alien.targets.len(), "alienación".len());
        assert!(matches_anchor(&a_alien, "alienación".as_bytes()));
        assert!(matches_anchor(&a_alien, "ALIENACIÓN".as_bytes()));

        let a_abci = anchor_for("abci\u{0307}ef").expect("abci\\u{0307}ef anchor");
        assert_eq!(a_abci.targets, b"abc");

        let a_eabci = anchor_for("éabci").expect("éabci anchor");
        assert_eq!(a_eabci.targets.len(), "éabc".len());
        assert!(matches_anchor(&a_eabci, "éabc".as_bytes()));
        assert!(matches_anchor(&a_eabci, "ÉABC".as_bytes()));

        let a_cafe = anchor_for("café").expect("café anchor");
        assert_eq!(a_cafe.targets.len(), "café".len());
        assert!(matches_anchor(&a_cafe, "café".as_bytes()));
        assert!(matches_anchor(&a_cafe, "CAFÉ".as_bytes()));

        let a_istanbul = anchor_for("İSTANBUL").expect("İSTANBUL anchor");
        assert_eq!(a_istanbul.targets, b"stanbul");

        let a_kelvin = anchor_for("Kelvin").expect("Kelvin anchor");
        assert_eq!(a_kelvin.targets, b"elvin");

        let a_odysseus = anchor_for("ΟΔΥΣΣΕΥΣ").expect("ΟΔΥΣΣΕΥΣ anchor");
        assert_eq!(a_odysseus.targets.len(), "ΟΔΥΣΣΕΥΣ".len());
        assert!(matches_anchor(&a_odysseus, "ΟΔΥΣΣΕΥΣ".as_bytes()));
        assert!(matches_anchor(&a_odysseus, "οδυσσευς".as_bytes()));

        let a_sigma = anchor_for("ς").expect("ς anchor");
        assert_eq!(a_sigma.targets, vec![0xCF, 0xA3]);
        assert_eq!(a_sigma.masks, vec![0x01, 0x21]);

        assert!(anchor_for("i\u{0307}").is_none());
        assert!(anchor_for("aKb").is_none());

        // 3. Zero false negatives on NeedleMatcher across special foldings, CJK, and invalid UTF-8.
        let mut alien = NeedleMatcher::new("Alienación".as_bytes(), true);
        assert!(alien.matches("la ALIENACIÓN moderna".as_bytes()));
        assert!(alien.matches("alienación".as_bytes()));
        assert!(!alien.matches("la ALIENACION moderna".as_bytes()));
        assert!(!alien.matches("日本語テキスト zonder match".as_bytes()));

        let mut cafe = NeedleMatcher::new("café".as_bytes(), true);
        assert!(cafe.matches("CAFÉ au lait".as_bytes()));
        assert!(cafe.matches("le café".as_bytes()));
        assert!(!cafe.matches("日本語コーヒー".as_bytes()));

        let mut istanbul = NeedleMatcher::new("İSTANBUL".as_bytes(), true);
        assert!(istanbul.matches("i\u{0307}stanbul".as_bytes()));
        assert!(istanbul.matches("visit İSTANBUL today".as_bytes()));
        assert!(!istanbul.matches("visit istanbul today".as_bytes()));

        let mut istanbul_decomp = NeedleMatcher::new("i\u{0307}stanbul".as_bytes(), true);
        assert!(istanbul_decomp.matches("İSTANBUL".as_bytes()));
        assert!(istanbul_decomp.matches("I\u{0307}STANBUL".as_bytes()));

        let mut kelvin = NeedleMatcher::new("Kelvin".as_bytes(), true);
        assert!(kelvin.matches("kelvin".as_bytes()));
        assert!(kelvin.matches("KELVIN".as_bytes()));
        assert!(kelvin.matches("300 KELVIN".as_bytes()));
        assert!(!kelvin.matches("celsius".as_bytes()));

        let mut sigma = NeedleMatcher::new("ς".as_bytes(), true);
        assert!(sigma.matches("ΟΔΥΣΣΕΥΣ".as_bytes()));
        assert!(!sigma.matches(b"odysseus"));

        // Invalid UTF-8 slices with both valid Unicode match inside lossy text AND raw-ASCII match.
        let mut invalid_lossy = vec![0xFF, 0xFE];
        invalid_lossy.extend_from_slice("prefix ALIENACIÓN suffix".as_bytes());
        invalid_lossy.push(0xC3);
        assert!(std::str::from_utf8(&invalid_lossy).is_err());
        assert!(alien.matches(&invalid_lossy));

        let mut invalid_cafe = vec![0x80];
        invalid_cafe.extend_from_slice("CAFÉ".as_bytes());
        invalid_cafe.push(0xC3);
        assert!(cafe.matches(&invalid_cafe));

        let mut invalid_raw_only = vec![0xFF];
        invalid_raw_only.extend_from_slice("ALIENACI\u{00F3}N".as_bytes());
        invalid_raw_only.push(0x80);
        assert!(alien.matches(&invalid_raw_only));

        // Trailing 'i' before U+0307 vs U+0130 in haystack: needle "abci\u{0307}" must match "ABCİ".
        let mut trailing_i = NeedleMatcher::new("abci\u{0307}".as_bytes(), true);
        assert!(trailing_i.matches("xxABC\u{0130}yy".as_bytes()));
        assert!(trailing_i.matches("xxabci\u{0307}yy".as_bytes()));
    }

    #[test]
    fn pass16c_needle_matcher_invalid_utf8_scratch_reuse_does_not_poison() {
        // UnicodeIlike WITH ascii_anchor: valid match -> invalid non-match hitting anchor ->
        // valid non-match -> valid match.
        let mut alien = NeedleMatcher::new("Alienación".as_bytes(), true);
        assert!(alien.matches("prefix ALIENACIÓN suffix".as_bytes()));
        let invalid_non_match = b"\xFF\xFEalienac\x80\xC3no-accent";
        assert!(!alien.matches(invalid_non_match));
        assert!(!alien.matches("alienacion without accent".as_bytes()));
        assert!(alien.matches("un ALIENACIÓN nuevo".as_bytes()));

        // UnicodeIlike WITHOUT ascii_anchor: valid match -> invalid non-match ->
        // invalid match -> valid non-match -> valid match.
        let mut sigma = NeedleMatcher::new("ς".as_bytes(), true);
        assert!(sigma.matches("ΟΔΥΣΣΕΥΣ".as_bytes()));
        let invalid_no_sigma = b"\xFF\xFEhello\x80world\xC3";
        assert!(!sigma.matches(invalid_no_sigma));
        let mut invalid_with_sigma = vec![0xFF, 0xFE];
        invalid_with_sigma.extend_from_slice("ΟΔΥΣΣΕΥΣ".as_bytes());
        invalid_with_sigma.push(0x80);
        assert!(sigma.matches(&invalid_with_sigma));
        assert!(!sigma.matches("αβγδε".as_bytes()));
        assert!(sigma.matches("οδυσσευς".as_bytes()));

        // AsciiIlike: valid match -> invalid UTF-8 non-match -> invalid UTF-8 match -> valid non-match.
        let mut ascii = NeedleMatcher::new(b"Needle", true);
        assert!(ascii.matches(b"haystack NEEDLE here"));
        assert!(!ascii.matches(b"\xFF\xFEnot_here\x80"));
        assert!(ascii.matches(b"\xFF\xFEhas_NeEdLe\x80"));
        assert!(!ascii.matches(b"clean ascii without match"));
        assert!(ascii.matches(b"needle"));
    }

    #[test]
    fn m35_b1_ascii_ilike_expansion_past_64b_never_short_circuits() {
        // ASCII ILIKE needle of length 22 (`"k" * 22`) expands to 66 UTF-8 bytes when matching
        // `U+212A` (`K`, 3 bytes each) — strictly exceeding `MAX_EDGE_NEEDLE_LEN` (64).
        // `pack_short_circuits_all` must return `false`, and `search_pack_rows` must find the hit
        // even when `K` characters span a chunk boundary!
        let pack_id = [0xB1; 16];
        let mut builder = ChunkPackBuilder::new(
            pack_id,
            PackWriteOptions {
                codec: Codec::None,
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );
        // Split 22 `K` characters across two >= 256 B chunks (11 `K` = 33 B at tail of left,
        // 11 `K` = 33 B at head of right), padded with filler that shares no `kkk` trigrams.
        let mut left = b"0123456789".repeat(30);
        for _ in 0..11 {
            left.extend_from_slice("\u{212A}".as_bytes());
        }
        let mut right = Vec::new();
        for _ in 0..11 {
            right.extend_from_slice("\u{212A}".as_bytes());
        }
        right.extend_from_slice(&b"9876543210".repeat(30));

        let c_left = builder.intern_chunk(&left).unwrap();
        let c_right = builder.intern_chunk(&right).unwrap();
        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();

        // Also test `s` expansion past 64 B: 33 `'s'` -> 66 bytes of `U+017F` (`ſ`, 2 B each).
        let needle_k = vec![b'k'; 22];
        assert!(needle_k.len() <= MAX_EDGE_NEEDLE_LEN);
        assert!(max_haystack_match_bytes(&needle_k, true) > MAX_EDGE_NEEDLE_LEN);
        assert!(
            !pack_short_circuits_all(&pack, &needle_k, true).unwrap(),
            "B1: ASCII ILIKE needle expanding > 64 B must not short-circuit"
        );

        let rows = vec![PayloadRefRow::Chunks(vec![(0, c_left), (0, c_right)])];
        let bm = search_pack_rows(&pack, &rows, 0, &needle_k, true).unwrap();
        assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![0]);

        // Repeat with 33 `ſ` split across a chunk boundary (needle `"s" * 33`, 66 matched bytes).
        let mut builder_s = ChunkPackBuilder::new(
            [0xB2; 16],
            PackWriteOptions {
                codec: Codec::None,
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );
        let mut left_s = b"0123456789".repeat(30);
        for _ in 0..17 {
            left_s.extend_from_slice("\u{017F}".as_bytes());
        }
        let mut right_s = Vec::new();
        for _ in 0..16 {
            right_s.extend_from_slice("\u{017F}".as_bytes());
        }
        right_s.extend_from_slice(&b"9876543210".repeat(30));
        let cs_l = builder_s.intern_chunk(&left_s).unwrap();
        let cs_r = builder_s.intern_chunk(&right_s).unwrap();
        let mut pack_s_bytes = Vec::new();
        builder_s.finish(&mut pack_s_bytes).unwrap();
        let pack_s = ChunkPackReader::open(Arc::new(SliceReader::new(pack_s_bytes))).unwrap();
        let needle_s = vec![b's'; 33];
        assert!(needle_s.len() <= MAX_EDGE_NEEDLE_LEN);
        assert!(max_haystack_match_bytes(&needle_s, true) > MAX_EDGE_NEEDLE_LEN);
        assert!(!pack_short_circuits_all(&pack_s, &needle_s, true).unwrap());
        let rows_s = vec![PayloadRefRow::Chunks(vec![(0, cs_l), (0, cs_r)])];
        let bm_s = search_pack_rows(&pack_s, &rows_s, 0, &needle_s, true).unwrap();
        assert_eq!(bm_s.iter_ones().collect::<Vec<_>>(), vec![0]);
    }

    #[test]
    fn m35_b2_odd_length_ascii_ilike_center_ks_split_across_chunk_boundary() {
        // Odd-length ASCII ILIKE needles whose center byte is `k`/`s` matching `K` (`[0xE2, 0x84, 0xAA]`)
        // or `ſ` (`[0xC5, 0xBF]`) when FastCDC cuts RIGHT INSIDE the multi-byte UTF-8 sequence.
        let cases: &[(&[u8], &[u8], &[u8])] = &[
            // "abkcd" (len 5, center 'k') cut after 1 byte of K: "ab\xE2" | "\x84\xAAcd"
            (b"abkcd", b"ab\xE2", b"\x84\xAAcd"),
            // "abkcd" (len 5, center 'k') cut after 2 bytes of K: "ab\xE2\x84" | "\xAAcd"
            (b"abkcd", b"ab\xE2\x84", b"\xAAcd"),
            // "abscd" (len 5, center 's') cut mid-ſ: "ab\xC5" | "\xBFcd"
            (b"abscd", b"ab\xC5", b"\xBFcd"),
            // "abckdef" (len 7, center 'k') cut mid-K: "abc\xE2" | "\x84\xAAdef"
            (b"abckdef", b"abc\xE2", b"\x84\xAAdef"),
            // "abcsdef" (len 7, center 's') cut mid-ſ: "abc\xC5" | "\xBFdef"
            (b"abcsdef", b"abc\xC5", b"\xBFdef"),
        ];

        for (case_idx, &(needle, left_suffix, right_prefix)) in cases.iter().enumerate() {
            let mut builder = ChunkPackBuilder::new(
                [0xC0 + case_idx as u8; 16],
                PackWriteOptions {
                    codec: Codec::None,
                    enable_trigram_skip: true,
                    ..PackWriteOptions::default()
                },
            );
            let mut left = b"0123456789".repeat(30);
            left.extend_from_slice(left_suffix);
            let mut right = right_prefix.to_vec();
            right.extend_from_slice(&b"9876543210".repeat(30));

            let c_left = builder.intern_chunk(&left).unwrap();
            let c_right = builder.intern_chunk(&right).unwrap();
            let mut pack_bytes = Vec::new();
            builder.finish(&mut pack_bytes).unwrap();
            let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();

            assert!(
                !pack_short_circuits_all(&pack, needle, true).unwrap(),
                "B2 case {case_idx} must not short-circuit"
            );
            let rows = vec![PayloadRefRow::Chunks(vec![(0, c_left), (0, c_right)])];
            let bm = search_pack_rows(&pack, &rows, 0, needle, true).unwrap();
            assert_eq!(
                bm.iter_ones().collect::<Vec<_>>(),
                vec![0],
                "B2 case {case_idx} missed mid-char split across chunk boundary"
            );
        }
    }

    proptest::proptest! {
        #[test]
        fn pass14a_proptest_unicode_lowercase_bytes_parity(
            s in "([A-Za-z0-9 _\\-]{0,96}|[\\u{00C0}-\\u{04FF}\\u{212A}\\u{017F}\\u{03C2}\\u{0130}日本語🚀]{1,8}){0,8}"
        ) {
            let mut scalar = String::new();
            let mut fast = Vec::new();
            unicode_lowercase_context_free_into(&s, &mut scalar);
            unicode_lowercase_context_free_into_bytes(&s, &mut fast);
            proptest::prop_assert_eq!(fast.as_slice(), scalar.as_bytes());
        }
    }

    #[test]
    fn multi_mb_pack_search_parallel_parity_short_boundary_and_long_needles() {
        let pack_id = [0xD1u8; 16];
        let mut builder = ChunkPackBuilder::new(
            pack_id,
            PackWriteOptions {
                codec: Codec::Lz4,
                target_frame_raw_bytes: 32 * 1024,
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );

        let pad_a = "a".repeat(260);
        let pad_b = "b".repeat(260);
        let mut left_cids = Vec::with_capacity(80);
        for i in 0..80usize {
            let tail = match i {
                0 | 20 | 40 | 60 => "BOUND_SHORT_",
                1 => "BOUND_\u{0130}D",
                2 => "BOUND_\u{212A}EL",
                3 => "BOUND_\u{017F}IG",
                4 => "BOUND_αΣ",
                5 => "LONG_BOUNDARY_PREFIX_0123456789_ABCDEFGHIJ_",
                _ => "MISS_TAIL_",
            };
            let chunk = format!("L{i:03}_{pad_a}{tail}").into_bytes();
            left_cids.push(builder.intern_chunk(&chunk).unwrap());
        }

        let mut right_cids = Vec::with_capacity(80);
        for j in 0..80usize {
            let head = match j {
                0 | 20 | 40 | 60 => "NEEDLE_HIT",
                1 => "EF_UNI",
                2 => "KLMNOPQRSTUVWXYZ_0123456789_LONG_BOUNDARY_SUFFIX",
                _ => "MISS_HEAD_",
            };
            let chunk = format!("{head}_R{j:03}_{pad_b}").into_bytes();
            right_cids.push(builder.intern_chunk(&chunk).unwrap());
        }

        let interior_hit_cid = builder
            .intern_chunk(format!("{pad_a}INTERIOR_SHORT_HIT{pad_b}").as_bytes())
            .unwrap();
        let interior_miss_cid = builder.intern_chunk(&vec![b'z'; 300]).unwrap();

        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();

        // Build 12 slices x 2,000 rows = 24,000 rows (>= MULTI_MB_PARALLEL_MIN_ROWS),
        // covering all 80 x 80 = 6,400 distinct boundary pairs (>= EDGE_PAIR_PARALLEL_MIN_PAIRS).
        let num_slices = 12usize;
        let rows_per_slice = 2_000usize;
        let mut mb_refs = Vec::with_capacity(num_slices);
        let mut mb_chunk_rows = Vec::with_capacity(num_slices);

        for s in 0..num_slices {
            let mut rows = Vec::with_capacity(rows_per_slice);
            for local in 0..rows_per_slice {
                let global = s * rows_per_slice + local;
                let row = if global < 6_400 {
                    let i = global / 80;
                    let j = global % 80;
                    PayloadRefRow::Chunks(vec![(0, left_cids[i]), (0, right_cids[j])])
                } else if global.is_multiple_of(5) {
                    PayloadRefRow::Chunks(vec![(0, interior_hit_cid)])
                } else {
                    PayloadRefRow::Chunks(vec![(0, interior_miss_cid)])
                };
                rows.push(row);
            }
            let mut encoded = Vec::new();
            crate::payload::encode_payload_refs(&rows, &mut encoded).unwrap();
            let flat =
                crate::payload::decode_payload_refs_flat(&encoded, rows.len(), 4 * 1024 * 1024)
                    .unwrap();
            mb_refs.push(Arc::new(flat));
            mb_chunk_rows.push(Arc::new((0..rows_per_slice).collect()));
        }

        let long_needle =
            b"LONG_BOUNDARY_PREFIX_0123456789_ABCDEFGHIJ_KLMNOPQRSTUVWXYZ_0123456789_LONG_BOUNDARY_SUFFIX";
        assert!(long_needle.len() > MAX_EDGE_NEEDLE_LEN);

        let cases: &[(&[u8], bool, usize)] = &[
            (b"INTERIOR_SHORT_HIT", false, (24_000 - 6_400) / 5),
            (b"BOUND_SHORT_NEEDLE_HIT", false, 16),
            ("bound_İdef_uni".as_bytes(), true, 1),
            ("bound_kelef_uni".as_bytes(), true, 1),
            ("bound_sigef_uni".as_bytes(), true, 1),
            ("bound_αςef_uni".as_bytes(), true, 1),
            (long_needle, false, 1),
            (b"TOTALLY_ABSENT_NEEDLE_XYZ", false, 0),
        ];

        for &(needle, ci, expected_hits) in cases {
            let bms_t1 = search_pack_rows_flat_multi_chunk_rows_with_threads(
                &pack,
                &mb_refs,
                &mb_chunk_rows,
                0,
                needle,
                ci,
                1,
                None,
                None,
            )
            .unwrap();
            let bms_t4 = search_pack_rows_flat_multi_chunk_rows_with_threads(
                &pack,
                &mb_refs,
                &mb_chunk_rows,
                0,
                needle,
                ci,
                4,
                None,
                None,
            )
            .unwrap();
            assert_eq!(
                bms_t1,
                bms_t4,
                "t1 vs t4 mismatch (retain=None) for needle {:?}",
                String::from_utf8_lossy(needle)
            );
            let total_hits: usize = bms_t4.iter().map(Bitmap::count_ones).sum();
            assert_eq!(
                total_hits,
                expected_hits,
                "unexpected hit count for needle {:?}",
                String::from_utf8_lossy(needle)
            );

            let ret_t1 = RetainedPackChunks::default();
            let ret_t4 = RetainedPackChunks::default();
            let bms_ret_t1 = search_pack_rows_flat_multi_chunk_rows_with_threads(
                &pack,
                &mb_refs,
                &mb_chunk_rows,
                0,
                needle,
                ci,
                1,
                Some((pack_id, &ret_t1)),
                None,
            )
            .unwrap();
            let bms_ret_t4 = search_pack_rows_flat_multi_chunk_rows_with_threads(
                &pack,
                &mb_refs,
                &mb_chunk_rows,
                0,
                needle,
                ci,
                4,
                Some((pack_id, &ret_t4)),
                None,
            )
            .unwrap();
            assert_eq!(bms_ret_t1, bms_t1);
            assert_eq!(bms_ret_t4, bms_t1);
            if needle == b"INTERIOR_SHORT_HIT" || needle == long_needle {
                assert!(ret_t1.used_bytes() > 0);
                assert!(ret_t4.used_bytes() > 0);
            }
        }
    }

    #[test]
    fn multi_mb_pack_search_rejects_corrupt_edges_oob_and_cancel() {
        // Pack without EdgeTable (`enable_boundary_tracking` triggers zero-edge optimization when
        // boundary tracking has no multi-chunk edges).
        let mut no_edge_builder = ChunkPackBuilder::new(
            [0xD2u8; 16],
            PackWriteOptions {
                codec: Codec::None,
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );
        no_edge_builder.enable_boundary_tracking();
        let mut c0 = Vec::with_capacity(1024);
        let mut state = 0x1234_5678_9abc_def0_u64;
        for _ in 0..1024 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            c0.push(b'a' + ((state >> 24) as u8 % 4));
        }
        let mut c1 = c0.clone();
        c1[0] = b'z';
        let cid0 = no_edge_builder.intern_chunk(&c0).unwrap();
        let cid1 = no_edge_builder.intern_chunk(&c1).unwrap();
        let mut pack_bytes = Vec::new();
        no_edge_builder.finish(&mut pack_bytes).unwrap();
        let no_edge_pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
        assert_eq!(no_edge_pack.postscript().edge_table_len, 0);

        let build_slices = |row: PayloadRefRow, num_slices: usize, rows_per_slice: usize| {
            let rows = vec![row; rows_per_slice];
            let mut encoded = Vec::new();
            crate::payload::encode_payload_refs(&rows, &mut encoded).unwrap();
            let flat = Arc::new(
                crate::payload::decode_payload_refs_flat(&encoded, rows.len(), 4 * 1024 * 1024)
                    .unwrap(),
            );
            let idxs = Arc::new((0..rows_per_slice).collect::<Vec<_>>());
            let mb_refs = vec![flat; num_slices];
            let mb_chunk_rows = vec![idxs; num_slices];
            (mb_refs, mb_chunk_rows)
        };

        // 4 slices x 4,500 rows = 18,000 active chunk rows (>= MULTI_MB_PARALLEL_MIN_ROWS).
        let (ok_refs, ok_rows) = build_slices(PayloadRefRow::Chunks(vec![(0, cid0)]), 4, 4_500);
        let (oob_refs, oob_rows) = build_slices(PayloadRefRow::Chunks(vec![(0, 999)]), 4, 4_500);
        let (multi_refs, multi_rows) =
            build_slices(PayloadRefRow::Chunks(vec![(0, cid0), (0, cid1)]), 4, 4_500);

        // Length mismatch.
        let err_len = search_pack_rows_flat_multi_chunk_rows_with_threads(
            &no_edge_pack,
            &ok_refs,
            &ok_rows[..3],
            0,
            b"ab",
            false,
            1,
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(
            err_len,
            FormatError::Corrupt {
                reason: "multi-mb payload search refs/chunk_rows length mismatch",
            }
        ));

        let cancelled_flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
        cancelled_flag.cancel();
        let cancelled: Arc<dyn CancelFlag> = cancelled_flag;

        for threads in [1usize, 4usize] {
            let err_oob = search_pack_rows_flat_multi_chunk_rows_with_threads(
                &no_edge_pack,
                &oob_refs,
                &oob_rows,
                0,
                b"ab",
                false,
                threads,
                None,
                None,
            )
            .unwrap_err();
            assert!(matches!(
                err_oob,
                FormatError::Corrupt {
                    reason: "payload ref chunk_id out of pack bounds",
                }
            ));

            let err_no_edge = search_pack_rows_flat_multi_chunk_rows_with_threads(
                &no_edge_pack,
                &multi_refs,
                &multi_rows,
                0,
                b"ab",
                false,
                threads,
                None,
                None,
            )
            .unwrap_err();
            assert!(matches!(
                err_no_edge,
                FormatError::Corrupt {
                    reason: "multi-chunk row references pack without edge table",
                }
            ));

            let err_cancel = search_pack_rows_flat_multi_chunk_rows_with_threads(
                &no_edge_pack,
                &ok_refs,
                &ok_rows,
                0,
                b"ab",
                false,
                threads,
                None,
                Some(&cancelled),
            )
            .unwrap_err();
            assert!(matches!(err_cancel, FormatError::Cancelled));
        }
    }

    #[test]
    fn ascii_ilike_finder_edge_cases_and_ks_local_window() {
        // Empty needle matches any haystack (including empty and invalid UTF-8).
        let mut empty = NeedleMatcher::new(b"", true);
        assert!(empty.matches(b""));
        assert!(empty.matches(b"anything"));
        assert!(empty.matches(b"\xFF\xFE"));

        // Needle longer than haystack.
        let mut long_needle = NeedleMatcher::new(b"abcdefgh", true);
        assert!(!long_needle.matches(b""));
        assert!(!long_needle.matches(b"abcdefg"));
        assert!(long_needle.matches(b"AbCdEfGh"));

        // 1-byte alpha and non-alpha needles.
        let mut one_alpha = NeedleMatcher::new(b"Z", true);
        assert!(one_alpha.matches(b"z"));
        assert!(one_alpha.matches(b"abcZdef"));
        assert!(!one_alpha.matches(b"abcdef"));
        assert!(!one_alpha.matches(b""));

        let mut one_non_alpha = NeedleMatcher::new(b"!", true);
        assert!(one_non_alpha.matches(b"hello!"));
        assert!(!one_non_alpha.matches(b"hello?"));
        assert!(!one_non_alpha.matches(b""));

        // Needle with 'k'/'s' + rare non-k/s byte.
        let mut photo = NeedleMatcher::new(b"photosynthesis", true);
        assert!(photo.matches("photo\u{017F}ynthe\u{017F}is".as_bytes()));
        assert!(photo.matches(b"PHOTOSYNTHESIS"));
        assert!(photo.matches("Photo\u{017F}ynthe\u{017F}is".as_bytes()));
        assert!(!photo.matches("photo\u{017F}ynthe\u{017F}i".as_bytes()));
        assert!(!photo.matches("photo\u{017F}ynthe\u{017F}i!".as_bytes()));

        // Deterministic Kelvin sign (+2 bytes) and long-s (+1 byte) on both sides of anchor.
        let mut skaks = NeedleMatcher::new(b"skaks", true);
        assert!(skaks.matches("\u{017F}\u{212A}A\u{212A}\u{017F}".as_bytes()));
        assert!(skaks.matches("prefix \u{017F}\u{212A}a\u{212A}\u{017F} suffix".as_bytes()));
        assert!(!skaks.matches("\u{017F}\u{212A}A\u{212A}".as_bytes()));
        assert!(!skaks.matches("\u{212A}A\u{212A}\u{017F}".as_bytes()));

        // All-k/s needles with Kelvin sign and long-s.
        let mut sk = NeedleMatcher::new(b"sk", true);
        assert!(sk.matches("\u{017F}\u{212A}".as_bytes()));
        assert!(sk.matches("S\u{212A}".as_bytes()));
        assert!(sk.matches("\u{017F}K".as_bytes()));
        assert!(!sk.matches("\u{212A}\u{017F}".as_bytes()));

        let mut kk = NeedleMatcher::new(b"kk", true);
        assert!(kk.matches("\u{212A}\u{212A}".as_bytes()));
        assert!(kk.matches("k\u{212A}".as_bytes()));
        assert!(!kk.matches("\u{212A}x\u{212A}".as_bytes()));

        let mut single_s = NeedleMatcher::new(b"s", true);
        assert!(single_s.matches("\u{017F}".as_bytes()));
        assert!(single_s.matches("abcSdef".as_bytes()));
        assert!(!single_s.matches("abcdef".as_bytes()));

        // Invalid UTF-8 bytes adjacent to Kelvin/long-s matches.
        let mut adjacent_invalid = Vec::new();
        adjacent_invalid.extend_from_slice(b"\xFF\xFE\xC5");
        adjacent_invalid.extend_from_slice("\u{017F}\u{212A}A\u{212A}\u{017F}".as_bytes());
        adjacent_invalid.extend_from_slice(b"\xE2\x84\x80");
        assert!(skaks.matches(&adjacent_invalid));

        let mut split_kelvin = Vec::new();
        split_kelvin.extend_from_slice(b"\xE2\x84");
        split_kelvin.extend_from_slice("a\u{212A}\u{017F}".as_bytes());
        assert!(!skaks.matches(&split_kelvin));

        // Invalid UTF-8 needles (check_ks = false).
        let mut invalid_needle = NeedleMatcher::new(b"Ab\xFFcD", true);
        assert!(invalid_needle.matches(b"xxaB\xFFCd"));
        assert!(!invalid_needle.matches(b"xxaB\xFEcd"));

        let mut invalid_k_needle = NeedleMatcher::new(b"k\xFF", true);
        assert!(!invalid_k_needle.matches(b"\xE2\x84\xAA\xFF"));
        assert!(invalid_k_needle.matches(b"K\xFF"));

        // UnicodeIlike with invalid UTF-8 haystack + ascii_anchor.
        let mut uni_anchored = NeedleMatcher::new("Alienación".as_bytes(), true);
        assert!(!uni_anchored.matches(b"\xFFno_anchor_here\x80"));
        assert!(!uni_anchored.matches(b"\xFFalienac\x80\xC3no-accent"));
        let mut valid_in_invalid = vec![0xFF, 0xFE];
        valid_in_invalid.extend_from_slice("prefix ALIENACIÓN suffix".as_bytes());
        valid_in_invalid.push(0x80);
        assert!(uni_anchored.matches(&valid_in_invalid));
        // Clean valid ASCII match still rejected because needle has non-ASCII.
        assert!(!uni_anchored.matches(b"alienacion"));
    }

    #[test]
    fn ascii_ilike_packed_pair_selection_and_ks_bounds() {
        // "photosynthesis" has 's' at 5, 11, 13 -> picks non-k/s pair inside "ynthe" (or "photo").
        let photo = AsciiIlikeFinder::new(b"photosynthesis".to_vec(), true);
        let Some(p) = photo.pair else {
            panic!("expected pair for photosynthesis");
        };
        assert_ne!(p.b0, b'k');
        assert_ne!(p.b0, b's');
        assert_ne!(p.b1, b'k');
        assert_ne!(p.b1, b's');
        assert!(
            (p.idx0..=p.idx0 + p.dist)
                .all(|i| photo.lowered[i] != b'k' && photo.lowered[i] != b's')
        );
        let mut scratch = Vec::new();
        assert!(photo.matches(
            "prefix PHOTO\u{017F}YNTHE\u{017F}IS suffix".as_bytes(),
            &mut scratch
        ));
        assert!(!photo.matches(
            "prefix PHOTO\u{017F}YNTHE\u{017F}I! suffix".as_bytes(),
            &mut scratch
        ));

        // "never_present_xyz987" picks pair inside "xyz987".
        let np = AsciiIlikeFinder::new(b"never_present_xyz987".to_vec(), true);
        let Some(p) = np.pair else {
            panic!("expected pair for never_present_xyz987");
        };
        assert!(p.idx0 >= 14 && p.idx0 + p.dist < 20);
        assert!(np.matches(b"aaa NEVER_PRESENT_XYZ987 bbb", &mut scratch));
        assert!(!np.matches(b"aaa NEVER_PRESENT_XYZ986 bbb", &mut scratch));

        // "zqxj_rare_needle" picks ('z', 'q').
        let zqxj = AsciiIlikeFinder::new(b"zqxj_rare_needle".to_vec(), true);
        let Some(p) = zqxj.pair else {
            panic!("expected pair for zqxj_rare_needle");
        };
        assert_eq!((p.idx0, p.dist, p.b0, p.b1), (0, 1, b'z', b'q'));
        assert!(zqxj.matches(
            b"01234567890123456789012345678901ZqXj_Rare_Needle",
            &mut scratch
        ));
        assert!(!zqxj.matches(
            b"01234567890123456789012345678901ZqXj_Rare_Needl!",
            &mut scratch
        ));

        // "z_kk_xy_kk" pins p.max_prefix_bytes / p.max_suffix_bytes distinct from anchor_idx = 0!
        let zkk = AsciiIlikeFinder::new(b"z_kk_xy_kk".to_vec(), true);
        assert_eq!(zkk.anchor_idx, 0);
        let Some(p) = zkk.pair else {
            panic!("expected pair for z_kk_xy_kk");
        };
        assert_ne!(p.idx0, 0);
        assert_eq!((p.idx0, p.dist, p.b0, p.b1), (5, 1, b'x', b'y'));
        // Prefix "z_kk_" -> 5 + 2*2 = 9; suffix "_kk" -> 3 + 2*2 = 7.
        assert_eq!(p.max_prefix_bytes, 9);
        assert_eq!(p.max_suffix_bytes, 7);
        assert!(zkk.matches("z_\u{212A}\u{212A}_xy_kk".as_bytes(), &mut scratch));
        assert!(
            zkk.matches(
                "01234567890123456789012345678901 z_\u{212A}\u{212A}_XY_\u{212A}\u{212A} tail"
                    .as_bytes(),
                &mut scratch
            )
        );
        assert!(!zkk.matches(
            "01234567890123456789012345678901 z_\u{212A}_XY_\u{212A}\u{212A} tail".as_bytes(),
            &mut scratch
        ));
        assert!(!zkk.matches(
            "01234567890123456789012345678901 z_\u{212A}\u{212A}_XY_\u{212A} tail".as_bytes(),
            &mut scratch
        ));

        // "skaks" has no length-2 non-k/s run -> pair == None, falls back to 1-byte 'a' anchor.
        let skaks = AsciiIlikeFinder::new(b"skaks".to_vec(), true);
        assert!(skaks.pair.is_none());
        assert_eq!(skaks.anchor_lo, b'a');
        assert!(skaks.matches("\u{017F}\u{212A}A\u{212A}\u{017F}".as_bytes(), &mut scratch));
        assert!(!skaks.matches("\u{017F}\u{212A}A\u{212A}".as_bytes(), &mut scratch));

        // "aaa" picks identical-byte pair.
        let aaa = AsciiIlikeFinder::new(b"aaa".to_vec(), true);
        let Some(p) = aaa.pair else {
            panic!("expected pair for aaa");
        };
        assert_eq!((p.b0, p.b1, p.dist), (b'a', b'a', 1));
        assert!(aaa.matches(b"01234567890123456789012345678901aAa", &mut scratch));
        assert!(!aaa.matches(b"01234567890123456789012345678901aa", &mut scratch));
    }

    use proptest::prelude::Strategy as _;

    proptest::proptest! {
        #[test]
        fn proptest_ascii_ilike_finder_matches_reference_fold_ks(
            needle in proptest::prop_oneof![
                proptest::collection::vec(0x00u8..=0x7Fu8, 0..=24),
                proptest::collection::vec(
                    proptest::sample::select(vec![
                        b'k', b'K', b's', b'S', b'a', b'Z', b'!', b'0', b'"', b' '
                    ]),
                    0..=24,
                ),
                proptest::collection::vec(
                    proptest::sample::select(vec![b'k', b'K', b's', b'S']),
                    0..=16,
                ),
            ],
            hay_tokens in proptest::collection::vec(
                proptest::prop_oneof![
                    4 => (0x00u8..=0x7Fu8).prop_map(|b| vec![b]),
                    2 => proptest::sample::select(vec![
                        vec![b'k'],
                        vec![b'K'],
                        vec![b's'],
                        vec![b'S'],
                        vec![b'a'],
                        vec![b'A'],
                        vec![0xE2, 0x84, 0xAA],
                        vec![0xC5, 0xBF],
                    ]),
                    1 => (0x80u8..=0xFFu8).prop_map(|b| vec![b]),
                ],
                0..=64,
            ),
            hay_tokens_2 in proptest::collection::vec(
                proptest::prop_oneof![
                    3 => (0x00u8..=0x7Fu8).prop_map(|b| vec![b]),
                    1 => proptest::sample::select(vec![
                        vec![0xE2, 0x84, 0xAA],
                        vec![0xC5, 0xBF],
                        vec![0xFF],
                    ]),
                ],
                0..=32,
            ),
            subst_flags in proptest::collection::vec(0u8..=3u8, 24),
            miss_idx in 0usize..=24,
        ) {
            let haystack: Vec<u8> = hay_tokens.into_iter().flatten().collect();
            let haystack2: Vec<u8> = hay_tokens_2.into_iter().flatten().collect();

            let mut embedded_match = haystack.clone();
            for (idx, &b) in needle.iter().enumerate() {
                let flag = subst_flags[idx % subst_flags.len()];
                if (b == b'k' || b == b'K') && flag == 3 {
                    embedded_match.extend_from_slice("\u{212A}".as_bytes());
                } else if (b == b's' || b == b'S') && flag == 3 {
                    embedded_match.extend_from_slice("\u{017F}".as_bytes());
                } else if flag & 1 != 0 {
                    embedded_match.push(b.to_ascii_uppercase());
                } else {
                    embedded_match.push(b.to_ascii_lowercase());
                }
            }
            embedded_match.extend_from_slice(&haystack2);

            let mut near_miss = haystack.clone();
            if !needle.is_empty() {
                let pos = miss_idx % needle.len();
                for (idx, &b) in needle.iter().enumerate() {
                    if idx == pos {
                        let lo = b.to_ascii_lowercase();
                        near_miss.push(if lo == b'#' { b'~' } else { b'#' });
                    } else {
                        near_miss.push(b);
                    }
                }
            }
            near_miss.extend_from_slice(&haystack2);

            let mut ref_needle = Vec::new();
            ascii_lowercase_into(&needle, &mut ref_needle);

            let mut matcher = NeedleMatcher::new(&needle, true);
            for hay in [&haystack, &haystack2, &embedded_match, &near_miss] {
                let mut ref_hay = Vec::new();
                ascii_lowercase_fold_ks_into(hay, &mut ref_hay);
                let expected = memmem::find(&ref_hay, &ref_needle).is_some();
                proptest::prop_assert_eq!(matcher.matches(hay), expected);
            }
        }
    }

    fn assert_scan_frame_parity(
        matcher: &mut NeedleMatcher,
        frame: &[u8],
        chunks: &[(u32, usize, usize)],
    ) -> Vec<u32> {
        let mut expected = Vec::new();
        for &(cid, start, end) in chunks {
            if let Some(slice) = frame.get(start..end)
                && matcher.matches(slice)
            {
                expected.push(cid);
            }
        }
        let mut got = Vec::new();
        matcher.scan_frame_chunks(frame, chunks, &mut got);
        assert_eq!(got, expected);
        got
    }

    #[test]
    fn scan_frame_chunks_matches_per_chunk_exact_ilike_unicode_and_cross_boundary() {
        // 16 chunks laid out inside one contiguous frame buffer, with unrequested gaps
        // containing decoy needles in between several chunks.
        let chunk_payloads: [&[u8]; 16] = [
            // 0: prefix of cross-boundary "needle"
            b"padding_before_need",
            // 1: suffix of cross-boundary "needle"
            b"le_after_boundary",
            // 2: real exact + ASCII ILIKE match for "needle"
            b"01234567890123456789012345678901__NeEdLe__ok",
            // 3: prefix of cross-boundary "z_kk_xy_kk" (p0='x', p1='y' inside chunk 3, suffix split)
            b"prefix_z_\xE2\x84\xAA\xE2\x84\xAA_xy",
            // 4: suffix of cross-boundary "z_kk_xy_kk"
            b"_kk_split_tail",
            // 5: prefix of cross-boundary "z_kk_xy_kk" (prefix split before xy)
            b"split_z_\xE2\x84\xAA",
            // 6: remainder of cross-boundary "z_kk_xy_kk"
            b"\xE2\x84\xAA_xy_kk_tail",
            // 7: real inside-chunk Kelvin match for "z_kk_xy_kk"
            b"01234567890123456789012345678901 z_\xE2\x84\xAA\xE2\x84\xAA_XY_kk end",
            // 8: real inside-chunk Kelvin+long-s match for "skaks" (pair == None)
            b"aaa \xC5\xBF\xE2\x84\xAAa\xE2\x84\xAA\xC5\xBF bbb",
            // 9: prefix of cross-boundary "skaks" (and "sk")
            b"end_with_\xC5\xBF",
            // 10: suffix of cross-boundary "skaks" (and "sk")
            b"\xE2\x84\xAAa\xE2\x84\xAA\xC5\xBF_start",
            // 11: UnicodeIlike "Alienación" with false-positive pair hits earlier in the SAME chunk
            // (e.g. "al" / "li" / "ac" / "alienaci" near start) followed by real "ALIENACIÓN"!
            "al_ac_li_false_alienaci_not_accented padding ALIENACIÓN tail".as_bytes(),
            // 12: UnicodeIlike ASCII-only decoy (must NOT match "Alienación")
            b"alienacion without accent",
            // 13: UnicodeIlike cross-boundary "Alienaci" | "ón"
            "cross_boundary_alienaci".as_bytes(),
            // 14: suffix of cross-boundary "Alienaci" | "ón" + real Sigma "Σ" & dotted-I "İ"
            "ón_tail sigma=\u{03A3} dotted=\u{0130}".as_bytes(),
            // 15: all-k/s inside-chunk match for "sk" + plain noise
            b"tail_\xC5\xBF\xE2\x84\xAA_done",
        ];

        let mut frame = Vec::new();
        let mut chunks = Vec::with_capacity(16);
        for (i, payload) in chunk_payloads.iter().enumerate() {
            if i % 3 == 1 {
                // Unrequested gap containing every needle — MUST NEVER be reported.
                frame.extend_from_slice(
                    "GAP_needle_z_\u{212A}\u{212A}_xy_kk_\u{017F}\u{212A}A\u{212A}\u{017F}_ALIENACIÓN_\u{03A3}_\u{0130}_GAP"
                        .as_bytes(),
                );
            }
            let start = frame.len();
            frame.extend_from_slice(payload);
            let end = frame.len();
            chunks.push((i as u32 * 2 + 10, start, end));
        }

        // Exact needle (must NOT match boundary 0|1 or gap).
        let mut exact_needle = NeedleMatcher::new(b"needle", false);
        assert!(assert_scan_frame_parity(&mut exact_needle, &frame, &chunks).is_empty());

        let mut exact_ne_edle = NeedleMatcher::new(b"NeEdLe", false);
        assert_eq!(
            assert_scan_frame_parity(&mut exact_ne_edle, &frame, &chunks),
            vec![chunks[2].0]
        );

        // ASCII ILIKE with PackedPair + Kelvin/long-s.
        let mut ilike_needle = NeedleMatcher::new(b"needle", true);
        assert_eq!(
            assert_scan_frame_parity(&mut ilike_needle, &frame, &chunks),
            vec![chunks[2].0]
        );

        let mut zkk = NeedleMatcher::new(b"z_kk_xy_kk", true);
        assert_eq!(
            assert_scan_frame_parity(&mut zkk, &frame, &chunks),
            vec![chunks[7].0]
        );

        // ASCII ILIKE with pair == None ("skaks") and all-k/s ("sk").
        let mut skaks = NeedleMatcher::new(b"skaks", true);
        assert_eq!(
            assert_scan_frame_parity(&mut skaks, &frame, &chunks),
            vec![chunks[8].0]
        );

        let mut sk = NeedleMatcher::new(b"sk", true);
        assert_eq!(
            assert_scan_frame_parity(&mut sk, &frame, &chunks),
            vec![chunks[8].0, chunks[15].0]
        );

        // UnicodeIlike with ASCII anchor + earlier false-positive pair in same chunk.
        let mut uni_anchored = NeedleMatcher::new("Alienación".as_bytes(), true);
        assert_eq!(
            assert_scan_frame_parity(&mut uni_anchored, &frame, &chunks),
            vec![chunks[11].0]
        );

        // UnicodeIlike without ASCII anchor (Greek final/upper sigma and Turkish dotted I).
        let mut uni_sigma = NeedleMatcher::new("\u{03C2}".as_bytes(), true);
        assert_eq!(
            assert_scan_frame_parity(&mut uni_sigma, &frame, &chunks),
            vec![chunks[14].0]
        );
        let mut uni_dotted = NeedleMatcher::new("\u{0130}".as_bytes(), true);
        assert_eq!(
            assert_scan_frame_parity(&mut uni_dotted, &frame, &chunks),
            vec![chunks[14].0]
        );

        // Empty needle matches every chunk in both exact and ILIKE modes.
        let all_cids: Vec<u32> = chunks.iter().map(|&(cid, _, _)| cid).collect();
        let mut empty_exact = NeedleMatcher::new(b"", false);
        assert_eq!(
            assert_scan_frame_parity(&mut empty_exact, &frame, &chunks),
            all_cids
        );
        let mut empty_ilike = NeedleMatcher::new(b"", true);
        assert_eq!(
            assert_scan_frame_parity(&mut empty_ilike, &frame, &chunks),
            all_cids
        );

        // Fallback cases: < 4 chunks, unsorted, overlapping, out-of-bounds.
        assert_scan_frame_parity(&mut ilike_needle, &frame, &chunks[..3]);

        let unsorted = vec![chunks[2], chunks[1], chunks[0], chunks[7]];
        assert_scan_frame_parity(&mut ilike_needle, &frame, &unsorted);
        assert_scan_frame_parity(&mut zkk, &frame, &unsorted);
        assert_scan_frame_parity(
            &mut uni_anchored,
            &frame,
            &[chunks[11], chunks[2], chunks[0], chunks[1]],
        );

        let overlapping = vec![
            (100, chunks[2].1, chunks[2].2),
            (101, chunks[2].1 + 4, chunks[2].2 + 4),
            chunks[7],
            chunks[11],
        ];
        assert_scan_frame_parity(&mut ilike_needle, &frame, &overlapping);
        assert_scan_frame_parity(&mut zkk, &frame, &overlapping);

        let oob = vec![
            chunks[2],
            chunks[7],
            chunks[11],
            (999, frame.len().saturating_sub(2), frame.len() + 10),
        ];
        assert_scan_frame_parity(&mut ilike_needle, &frame, &oob);
        assert_scan_frame_parity(&mut uni_anchored, &frame, &oob);
    }

    proptest::proptest! {
        #[test]
        fn proptest_scan_frame_chunks_matches_per_chunk(
            needle_kind in 0u8..=4u8,
            raw_ascii_needle in proptest::collection::vec(0x20u8..=0x7Eu8, 0..=14),
            ks_needle in proptest::collection::vec(
                proptest::sample::select(vec![b'k', b'K', b's', b'S', b'a', b'z', b'_']),
                1..=10,
            ),
            all_ks_needle in proptest::collection::vec(
                proptest::sample::select(vec![b'k', b'K', b's', b'S']),
                1..=6,
            ),
            chunk_specs in proptest::collection::vec(
                (
                    proptest::collection::vec(
                        proptest::prop_oneof![
                            4 => (0x20u8..=0x7Eu8).prop_map(|b| vec![b]),
                            1 => proptest::sample::select(vec![
                                vec![0xE2, 0x84, 0xAA],
                                vec![0xC5, 0xBF],
                                vec![0xC3, 0xB3], // ó
                                vec![0xC3, 0x93], // Ó
                                vec![0xC4, 0xB0], // İ
                                vec![0xCE, 0xA3], // Σ
                                vec![0xCF, 0x82], // ς
                                vec![0xFF],
                            ]),
                        ],
                        0..=48,
                    ),
                    0usize..=24usize,
                    0u8..=5u8,
                ),
                4..=24,
            ),
        ) {
            let (needle, case_insensitive): (Vec<u8>, bool) = match needle_kind {
                0 => (raw_ascii_needle, false),
                1 => (raw_ascii_needle, true),
                2 => (ks_needle, true),
                3 => (all_ks_needle, true),
                _ => {
                    let choices: [&[u8]; 3] = [
                        "Alienación".as_bytes(),
                        "\u{0130}".as_bytes(),
                        "\u{03C2}".as_bytes(),
                    ];
                    let idx = raw_ascii_needle.first().copied().unwrap_or(0) as usize % choices.len();
                    (choices[idx].to_vec(), true)
                }
            };

            let mut frame = Vec::new();
            let mut chunks = Vec::with_capacity(chunk_specs.len());
            for (i, (tokens, gap_len, inject_mode)) in chunk_specs.into_iter().enumerate() {
                // Optional gap before chunk; sometimes inject a decoy copy of `needle`.
                if gap_len > 0 {
                    if inject_mode == 4 && !needle.is_empty() {
                        frame.extend_from_slice(&needle);
                    }
                    frame.resize(frame.len() + gap_len, b'.');
                }
                let start = frame.len();
                let body: Vec<u8> = tokens.into_iter().flatten().collect();
                frame.extend_from_slice(&body);
                if inject_mode == 1 && !needle.is_empty() {
                    if case_insensitive {
                        for &b in &needle {
                            if b == b'k' || b == b'K' {
                                frame.extend_from_slice("\u{212A}".as_bytes());
                            } else if b == b's' || b == b'S' {
                                frame.extend_from_slice("\u{017F}".as_bytes());
                            } else {
                                frame.push(b.to_ascii_uppercase());
                            }
                        }
                    } else {
                        frame.extend_from_slice(&needle);
                    }
                } else if inject_mode == 2 && needle.len() >= 2 {
                    // Split needle across end of this chunk into the gap/next chunk.
                    frame.extend_from_slice(&needle[..needle.len() / 2]);
                }
                let end = frame.len();
                chunks.push((i as u32 * 3, start, end));
                if inject_mode == 2 && needle.len() >= 2 {
                    frame.extend_from_slice(&needle[needle.len() / 2..]);
                }
            }

            let mut matcher = NeedleMatcher::new(&needle, case_insensitive);
            let mut expected = Vec::new();
            for &(cid, start, end) in &chunks {
                if let Some(slice) = frame.get(start..end)
                    && matcher.matches(slice)
                {
                    expected.push(cid);
                }
            }
            let mut got = Vec::new();
            matcher.scan_frame_chunks(&frame, &chunks, &mut got);
            proptest::prop_assert_eq!(got, expected);
        }
    }

    #[test]
    fn caseless_unicode_ranges_have_zero_lowercase_or_uppercase_collisions() {
        for cp in 0u32..=0x10_FFFF {
            let Some(c) = char::from_u32(cp) else {
                continue;
            };
            if is_caseless_unicode_scalar(c) {
                assert_ne!(c, '\u{03C2}');
                let lo: Vec<char> = c.to_lowercase().collect();
                let up: Vec<char> = c.to_uppercase().collect();
                assert_eq!(
                    lo,
                    vec![c],
                    "caseless scalar U+{cp:04X} ({c:?}) changed under to_lowercase: {lo:?}"
                );
                assert_eq!(
                    up,
                    vec![c],
                    "caseless scalar U+{cp:04X} ({c:?}) changed under to_uppercase: {up:?}"
                );
            }
            for y in c.to_lowercase() {
                if is_caseless_unicode_scalar(y) {
                    assert_eq!(
                        y, c,
                        "scalar U+{cp:04X} ({c:?}) lowercases to caseless scalar {y:?}"
                    );
                }
            }
            for y in c.to_uppercase() {
                if is_caseless_unicode_scalar(y) {
                    assert_eq!(
                        y, c,
                        "scalar U+{cp:04X} ({c:?}) uppercases to caseless scalar {y:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn cjk_arabic_thai_emoji_ilike_extracts_trigrams_prunes_packs_and_matches_exact() {
        // 1. Trigram extraction counts and NeedleMatcher fast paths.
        let cjk = "人工智能";
        assert_eq!(extract_ilike_trigram_probes(cjk.as_bytes()).exact.len(), 10);
        assert!(matches!(
            NeedleMatcher::new(cjk.as_bytes(), true),
            NeedleMatcher::Exact(_)
        ));

        let absent_cjk = "不存在的测试查询词九七";
        assert_eq!(absent_cjk.len(), 33);
        assert_eq!(
            extract_ilike_trigram_probes(absent_cjk.as_bytes())
                .exact
                .len(),
            31
        );
        assert!(matches!(
            NeedleMatcher::new(absent_cjk.as_bytes(), true),
            NeedleMatcher::Exact(_)
        ));

        for pure in ["مرحبا", "สวัสดี", "🚀2026"] {
            let probes = extract_ilike_trigram_probes(pure.as_bytes());
            let mut expected = Vec::new();
            extract_trigram_keys(pure.as_bytes(), false, &mut expected);
            expected.sort_unstable();
            expected.dedup();
            assert_eq!(probes.exact, expected);
            assert!(probes.disjunctive.is_empty());
            assert!(matches!(
                NeedleMatcher::new(pure.as_bytes(), true),
                NeedleMatcher::Exact(_)
            ));
        }

        let mixed = "GPT 人工智能";
        assert!(!extract_ilike_trigram_probes(mixed.as_bytes()).is_empty());
        assert!(matches!(
            NeedleMatcher::new(mixed.as_bytes(), true),
            NeedleMatcher::UnicodeIlike {
                anchor: Some(_),
                ..
            }
        ));

        let anchor_for = |needle: &str| -> Option<UnicodeMaskedAnchor> {
            let mut raw_lower = Vec::new();
            ascii_lowercase_into(needle.as_bytes(), &mut raw_lower);
            let mut uni_lower = Vec::new();
            unicode_lowercase_context_free_into_bytes(needle, &mut uni_lower);
            extract_unicode_ilike_masked_anchor(&uni_lower, &raw_lower)
        };
        assert_eq!(
            anchor_for(mixed).as_ref().map(|a| a.targets.as_slice()),
            Some("gpt 人工智能".as_bytes())
        );
        let a_spanish = anchor_for("spanish_é").expect("spanish_é anchor");
        assert_eq!(a_spanish.targets.len(), "spanish_é".len());
        assert!(
            "SPANISH_É"
                .as_bytes()
                .iter()
                .zip(a_spanish.targets.iter().zip(a_spanish.masks.iter()))
                .all(|(&h, (&t, &m))| (h | m) == t)
        );

        // 2. Pack trigram bloom pruning + 0-frame-read short-circuit + exact parity across
        //    single-chunk, multi-chunk boundary seam (including mid-codepoint split), and invalid UTF-8.
        let mut builder = ChunkPackBuilder::new(
            [0xD4u8; 16],
            PackWriteOptions {
                target_frame_raw_bytes: 8 * 1024,
                codec: Codec::None,
                zstd_level: 1,
                enable_trigram_skip: true,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );

        let mut filler_q = Vec::with_capacity(3072);
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..3072 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            filler_q.push(b'q' + ((state >> 24) as u8 % 4));
        }
        let mut filler_m = Vec::with_capacity(3072);
        for _ in 0..3072 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            filler_m.push(b'm' + ((state >> 24) as u8 % 4));
        }

        // Single-chunk match row (valid UTF-8).
        let mut single_valid = filler_q.clone();
        single_valid.extend_from_slice(
            " | 人工智能 | مرحبا | สวัสดี | 🚀2026 | gpt 人工智能 | SPANISH_É | ".as_bytes(),
        );
        let cid_single_valid = builder.intern_chunk(&single_valid).unwrap();

        // Single-chunk match row (invalid UTF-8 wrapping valid slices).
        let mut single_invalid = filler_q[..2048].to_vec();
        single_invalid.extend_from_slice(&[0xFF, 0xFE]);
        single_invalid.extend_from_slice("人工智能".as_bytes());
        single_invalid.push(0x80);
        single_invalid.extend_from_slice("gpt 人工智能".as_bytes());
        single_invalid.push(0xC3);
        let cid_single_invalid = builder.intern_chunk(&single_invalid).unwrap();

        // Multi-chunk mid-codepoint boundary split for "人工智能" (12 B, split at byte 4).
        let cjk_bytes = cjk.as_bytes();
        let mut left_cjk = filler_m[..2048].to_vec();
        left_cjk.extend_from_slice(&cjk_bytes[..4]);
        let mut right_cjk = cjk_bytes[4..].to_vec();
        right_cjk.extend_from_slice(&filler_m[..2048]);
        let cid_cjk_l = builder.intern_chunk(&left_cjk).unwrap();
        let cid_cjk_r = builder.intern_chunk(&right_cjk).unwrap();

        // Multi-chunk boundary split for "GPT 人工智能", "مرحبا", "สวัสดี", "🚀2026".
        let mut left_mixed = filler_m[..2048].to_vec();
        left_mixed.extend_from_slice("gpt 人".as_bytes());
        let mut right_mixed = "工智能".as_bytes().to_vec();
        right_mixed.extend_from_slice(" مرح".as_bytes());
        let mut tail_all = "با ".as_bytes().to_vec();
        tail_all.extend_from_slice(&"สวัสดี".as_bytes()[..5]);
        let mut tail_end = "สวัสดี".as_bytes()[5..].to_vec();
        tail_end.extend_from_slice(&"🚀2026".as_bytes()[..2]);
        let mut tail_fin = "🚀2026".as_bytes()[2..].to_vec();
        tail_fin.extend_from_slice(&filler_m[..2048]);
        let cid_m0 = builder.intern_chunk(&left_mixed).unwrap();
        let cid_m1 = builder.intern_chunk(&right_mixed).unwrap();
        let cid_m2 = builder.intern_chunk(&tail_all).unwrap();
        let cid_m3 = builder.intern_chunk(&tail_end).unwrap();
        let cid_m4 = builder.intern_chunk(&tail_fin).unwrap();

        // Unrelated chunk in a separate frame.
        let cid_miss = builder.intern_chunk(&filler_m).unwrap();

        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        let s3 = Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes,
            SimulatedS3Config::default(),
        ));
        let pack = ChunkPackReader::open(s3.clone()).unwrap();
        assert!(pack.postscript().trigram_len > 0);
        let _ = pack.trigram_section_cached().unwrap();
        assert!(pack_short_circuits_all(&pack, absent_cjk.as_bytes(), true).unwrap());

        let payloads: Vec<Vec<u8>> = vec![
            single_valid.clone(),
            single_invalid.clone(),
            [left_cjk.as_slice(), right_cjk.as_slice()].concat(),
            [
                left_mixed.as_slice(),
                right_mixed.as_slice(),
                tail_all.as_slice(),
                tail_end.as_slice(),
                tail_fin.as_slice(),
            ]
            .concat(),
            filler_m.clone(),
            "inline 🚀2026 spanish_É".as_bytes().to_vec(),
            [
                b"\xFF".as_slice(),
                "人工智能".as_bytes(),
                b"\x80".as_slice(),
            ]
            .concat(),
            Vec::new(),
        ];
        let rows = vec![
            PayloadRefRow::Chunks(vec![(0, cid_single_valid)]),
            PayloadRefRow::Chunks(vec![(0, cid_single_invalid)]),
            PayloadRefRow::Chunks(vec![(0, cid_cjk_l), (0, cid_cjk_r)]),
            PayloadRefRow::Chunks(vec![
                (0, cid_m0),
                (0, cid_m1),
                (0, cid_m2),
                (0, cid_m3),
                (0, cid_m4),
            ]),
            PayloadRefRow::Chunks(vec![(0, cid_miss)]),
            PayloadRefRow::Inline(payloads[5].clone()),
            PayloadRefRow::Inline(payloads[6].clone()),
            PayloadRefRow::Null,
        ];
        let mut encoded = Vec::new();
        crate::payload::encode_payload_refs(&rows, &mut encoded).unwrap();
        let flat =
            crate::payload::decode_payload_refs_flat(&encoded, rows.len(), 64 * 1024).unwrap();
        let mask = Bitmap::new_ones(rows.len());

        // Absent 31-trigram CJK needle must short-circuit with 0 frame reads.
        let before = s3.counters();
        let bm_absent_flat = search_flat_masked_for_test(
            &pack,
            &flat,
            &mask,
            0,
            absent_cjk.as_bytes(),
            true,
            1,
            None,
            None,
        )
        .unwrap();
        let bm_absent_rows =
            search_pack_rows(&pack, &rows, 0, absent_cjk.as_bytes(), true).unwrap();
        let after = s3.counters();
        assert!(bm_absent_flat.all_zeros());
        assert!(bm_absent_rows.all_zeros());
        assert_eq!(
            after.gets - before.gets,
            0,
            "absent caseless CJK needle must short-circuit with 0 frame reads"
        );

        let naive_ilike_match = |haystack: &[u8], needle_bytes: &[u8]| -> bool {
            let needle_str = std::str::from_utf8(needle_bytes).unwrap();
            let mut uni_needle = String::new();
            unicode_lowercase_context_free_into(needle_str, &mut uni_needle);
            let mut raw_needle = Vec::new();
            ascii_lowercase_into(needle_bytes, &mut raw_needle);
            if let Ok(s) = std::str::from_utf8(haystack) {
                let mut uni_hay = String::new();
                unicode_lowercase_context_free_into(s, &mut uni_hay);
                uni_hay.contains(&uni_needle)
            } else {
                let lossy = String::from_utf8_lossy(haystack);
                let mut uni_hay = String::new();
                unicode_lowercase_context_free_into(&lossy, &mut uni_hay);
                if uni_hay.contains(&uni_needle) {
                    return true;
                }
                let mut raw_hay = Vec::new();
                ascii_lowercase_into(haystack, &mut raw_hay);
                memmem::find(&raw_hay, &raw_needle).is_some()
            }
        };

        for needle in [cjk, "مرحبا", "สวัสดี", "🚀2026", mixed, "spanish_é"] {
            let nb = needle.as_bytes();
            let expected: Vec<usize> = payloads
                .iter()
                .enumerate()
                .filter_map(|(idx, p)| {
                    if idx == 7 {
                        return None;
                    }
                    naive_ilike_match(p, nb).then_some(idx)
                })
                .collect();
            let bm_rows = search_pack_rows(&pack, &rows, 0, nb, true).unwrap();
            let bm_flat =
                search_flat_masked_for_test(&pack, &flat, &mask, 0, nb, true, 1, None, None)
                    .unwrap();
            assert_eq!(
                bm_rows.iter_ones().collect::<Vec<_>>(),
                expected,
                "search_pack_rows mismatch for {needle:?}"
            );
            assert_eq!(
                bm_flat.iter_ones().collect::<Vec<_>>(),
                expected,
                "search_flat mismatch for {needle:?}"
            );
        }
    }

    #[test]
    fn extract_disjoint_trigram_probes_and_pigeonhole_edge_cases() {
        // Repeating trigrams must NOT be deduplicated because `P - (k - 1)` relies on multiplicity.
        let rep = b"aaaaaaaaa"; // 9 bytes -> 3 disjoint "aaa" trigrams
        let h_rep = extract_disjoint_trigram_probes(rep, false);
        assert_eq!(h_rep.len(), 3);
        assert_eq!(h_rep[0].as_slice(), &[trigram_key_u24(b'a', b'a', b'a')]);
        assert_eq!(h_rep[0], h_rep[1]);
        assert_eq!(h_rep[1], h_rep[2]);

        // Case-insensitive ASCII excludes `k`, `s`, and trailing `i`, keeping stride-3 runs.
        let ci_ascii = b"abcdefksghijklmni";
        // Runs: "abcdef" (2), 'k','s' split, "ghi" (1), 'k' split, "lmn" (1), trailing 'i' dropped -> 4.
        let h_ci = extract_disjoint_trigram_probes(ci_ascii, true);
        assert_eq!(h_ci.len(), 4);

        // Pigeonhole boundary check with duplicate `cid`s and unindexed frames.
        let mut pb = crate::payload::posting::PostingBuilder::new(PackPostingGranularity::Frame);
        pb.push_frame(
            0,
            0,
            crate::payload::posting::extract_frame_trigram_keys(
                b"abcdefghi",
                &[(0, 9)],
                PackPostingGranularity::Frame,
                true,
            ),
        );
        pb.push_frame(
            1,
            1,
            crate::payload::posting::extract_frame_trigram_keys(
                b"zzz",
                &[(0, 3)],
                PackPostingGranularity::Frame,
                true,
            ),
        );
        let (p_bytes, meta, _) = pb.finish(3, 3, &[], 0, 1).unwrap();
        let ts = TrigramSectionData {
            edge_blooms: None,
            pack_bloom: None,
            posting_meta: Some(meta.clone()),
            unindexed_frames: vec![2],
            edge_posting: None,
        };
        let toc_chunks = vec![
            ChunkLoc {
                frame_id: 0,
                offset_in_frame: 0,
                raw_len: 100,
            },
            ChunkLoc {
                frame_id: 1,
                offset_in_frame: 0,
                raw_len: 100,
            },
            ChunkLoc {
                frame_id: 2,
                offset_in_frame: 0,
                raw_len: 100,
            },
        ];
        let decode_probe = |probes: Vec<TrigramAlt>| -> DisjointPostingProbe {
            let mut bids: Vec<u16> = probes
                .iter()
                .flat_map(|a| a.as_slice().iter().copied())
                .map(|k| posting_bucket_for_key(k, meta.num_buckets))
                .collect();
            bids.sort_unstable();
            bids.dedup();
            let buckets: Vec<Arc<PostingBucket>> = bids
                .iter()
                .map(|&b| {
                    let s = meta.bucket_offsets[usize::from(b)] as usize;
                    let e = meta.bucket_offsets[usize::from(b) + 1] as usize;
                    Arc::new(PostingBucket::decode(&p_bytes[s..e]).unwrap())
                })
                .collect();
            DisjointPostingProbe::from_trigram_alts(&meta, 3, &bids, &buckets, &probes)
                .unwrap()
                .unwrap()
        };

        // Needle has 3 disjoint trigrams ("abc", "def", "mno"): "abc"+"def" in frame 0, "mno" misses (1 miss).
        // With duplicate cid `[0, 0]` (`k = 2`, `max_misses = 1`), it survives (boundary between 0 and 0).
        let disjoint = extract_disjoint_trigram_probes(b"abcdefmno", false);
        assert_eq!(disjoint.len(), 3);
        let probe_1miss = decode_probe(disjoint);
        assert!(
            multi_chunk_row_survives_disjoint_postings(
                &ts,
                &probe_1miss,
                &toc_chunks,
                [0u32, 0u32].into_iter(),
            )
            .unwrap()
        );
        // With 2 misses ("abc" in frame 0, "mno" + "pqr" absent) and `k = 2`, `misses = 2 > 1` -> pruned!
        let disjoint_miss2 = extract_disjoint_trigram_probes(b"abcmnopqr", false);
        let probe_2miss = decode_probe(disjoint_miss2);
        assert!(
            !multi_chunk_row_survives_disjoint_postings(
                &ts,
                &probe_2miss,
                &toc_chunks,
                [0u32, 1u32].into_iter(),
            )
            .unwrap()
        );
        // With `k = 3` (`max_misses = 2`) and 2 misses -> survives (`2 <= 2`).
        assert!(
            multi_chunk_row_survives_disjoint_postings(
                &ts,
                &probe_2miss,
                &toc_chunks,
                [0u32, 1u32, 1u32].into_iter(),
            )
            .unwrap()
        );
        // With an unindexed frame (cid 2 -> frame 2 in `unindexed_frames`), conservatively survives.
        assert!(
            multi_chunk_row_survives_disjoint_postings(
                &ts,
                &probe_2miss,
                &toc_chunks,
                [1u32, 2u32].into_iter(),
            )
            .unwrap()
        );

        // If every trigram in the needle hits `All` (`PB02_TAG_ALL`), `from_trigram_alts` returns `None`.
        let mut pb_all =
            crate::payload::posting::PostingBuilder::new(PackPostingGranularity::Frame);
        for fid in 0..10u32 {
            pb_all.push_frame(
                fid,
                fid,
                crate::payload::posting::extract_frame_trigram_keys(
                    if fid == 0 { b"abcdefghi" } else { b"abcdef" },
                    &[(0, if fid == 0 { 9 } else { 6 })],
                    PackPostingGranularity::Frame,
                    true,
                ),
            );
        }
        let (all_bytes, all_meta, _) = pb_all.finish(10, 10, &[], 0, 1).unwrap();
        let all_alts = extract_disjoint_trigram_probes(b"abcdefmno", false);
        let mut all_bids: Vec<u16> = all_alts
            .iter()
            .flat_map(|a| a.as_slice().iter().copied())
            .map(|k| posting_bucket_for_key(k, all_meta.num_buckets))
            .collect();
        all_bids.sort_unstable();
        all_bids.dedup();
        let all_buckets: Vec<Arc<PostingBucket>> = all_bids
            .iter()
            .map(|&b| {
                let s = all_meta.bucket_offsets[usize::from(b)] as usize;
                let e = all_meta.bucket_offsets[usize::from(b) + 1] as usize;
                Arc::new(PostingBucket::decode(&all_bytes[s..e]).unwrap())
            })
            .collect();
        // "abc" and "def" are in 10/10 frames (`All`), so they are skipped; only missing "mno" remains.
        let pruned_probe = DisjointPostingProbe::from_trigram_alts(
            &all_meta,
            10,
            &all_bids,
            &all_buckets,
            &all_alts,
        )
        .unwrap()
        .unwrap();
        assert_eq!(pruned_probe.probes.len(), 1);
        assert!(pruned_probe.probes[0].is_empty());

        let only_all_alts = extract_disjoint_trigram_probes(b"abcdef", false);
        assert!(
            DisjointPostingProbe::from_trigram_alts(
                &all_meta,
                10,
                &all_bids,
                &all_buckets,
                &only_all_alts,
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn long_needle_bloom_prunes_single_and_multi_chunk_rows_with_exact_parity() {
        let ascii_75 =
            b"alpha_bravo_charlie_delta_echo_foxtrot_golf_hotel_india_juliet_kilo_75bytes";
        assert_eq!(ascii_75.len(), 75);
        let absent_75 =
            b"zebra_xylophone_quasar_nebula_vortex_matrix_photon_quantum_cosmos_75_absent";
        assert_eq!(absent_75.len(), 75);

        let cjk_90 = "MIXED_人工智能_自然语言处理_深度学习_大模型推理_TRACE_OBSERVABILITY_90!";
        assert_eq!(cjk_90.len(), 90);
        let absent_cjk_90 = "ABSENT_不存在的测试查询词_全新的长文本内容_没有任何匹配_NO_MATCH_90";
        assert_eq!(absent_cjk_90.len(), 90);

        let mut ascii_75_ks = Vec::new();
        for &b in ascii_75 {
            match b {
                b'k' | b'K' => ascii_75_ks.extend_from_slice("\u{212A}".as_bytes()),
                b's' | b'S' => ascii_75_ks.extend_from_slice("\u{017F}".as_bytes()),
                _ => ascii_75_ks.push(b.to_ascii_uppercase()),
            }
        }

        let mut builder = ChunkPackBuilder::new(
            [0xE5u8; 16],
            PackWriteOptions {
                target_frame_raw_bytes: 2048,
                codec: Codec::None,
                zstd_level: 1,
                enable_trigram_skip: true,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );

        let make_filler = |base: u8, len: usize, seed: u64| -> Vec<u8> {
            let mut out = Vec::with_capacity(len);
            let mut state = seed;
            for _ in 0..len {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                out.push(base + ((state >> 24) as u8 % 4));
            }
            out
        };
        let filler_a = make_filler(b'q', 2048, 0x1111_2222_3333_4444);
        let filler_b = make_filler(b'm', 2048, 0x5555_6666_7777_8888);

        // Single-chunk payloads (> 256 B each).
        let mut s_ascii = filler_a[..512].to_vec();
        s_ascii.extend_from_slice(ascii_75);
        s_ascii.extend_from_slice(&filler_b[..512]);
        let cid_s_ascii = builder.intern_chunk(&s_ascii).unwrap();

        let mut s_ascii_ks = filler_a[..512].to_vec();
        s_ascii_ks.extend_from_slice(&ascii_75_ks);
        s_ascii_ks.extend_from_slice(&filler_b[..512]);
        let cid_s_ascii_ks = builder.intern_chunk(&s_ascii_ks).unwrap();

        let mut s_cjk_lower = filler_a[..512].to_vec();
        s_cjk_lower.extend_from_slice(cjk_90.to_lowercase().as_bytes());
        s_cjk_lower.extend_from_slice(&filler_b[..512]);
        let cid_s_cjk_lower = builder.intern_chunk(&s_cjk_lower).unwrap();

        let cid_s_miss = builder.intern_chunk(&filler_a).unwrap();

        // 2-chunk ASCII boundary match.
        let mut m2_a_l = filler_a[..1024].to_vec();
        m2_a_l.extend_from_slice(&ascii_75[..40]);
        let mut m2_a_r = ascii_75[40..].to_vec();
        m2_a_r.extend_from_slice(&filler_b[..1024]);
        let cid_m2_a_l = builder.intern_chunk(&m2_a_l).unwrap();
        let cid_m2_a_r = builder.intern_chunk(&m2_a_r).unwrap();

        // 2-chunk ASCII ILIKE with K/ſ split across boundary.
        let ks_split = ascii_75_ks.len() / 2;
        let mut m2_ks_l = filler_a[..1024].to_vec();
        m2_ks_l.extend_from_slice(&ascii_75_ks[..ks_split]);
        let mut m2_ks_r = ascii_75_ks[ks_split..].to_vec();
        m2_ks_r.extend_from_slice(&filler_b[..1024]);
        let cid_m2_ks_l = builder.intern_chunk(&m2_ks_l).unwrap();
        let cid_m2_ks_r = builder.intern_chunk(&m2_ks_r).unwrap();

        // 3-chunk ASCII boundary match with tiny 16 B middle chunk.
        let mut m3_a_0 = filler_a[..1024].to_vec();
        m3_a_0.extend_from_slice(&ascii_75[..30]);
        let m3_a_1 = ascii_75[30..46].to_vec();
        assert_eq!(m3_a_1.len(), 16);
        let mut m3_a_2 = ascii_75[46..].to_vec();
        m3_a_2.extend_from_slice(&filler_b[..1024]);
        let cid_m3_a_0 = builder.intern_chunk(&m3_a_0).unwrap();
        let cid_m3_a_1 = builder.intern_chunk(&m3_a_1).unwrap();
        let cid_m3_a_2 = builder.intern_chunk(&m3_a_2).unwrap();

        // 3-chunk CJK/mixed boundary match with tiny 16 B middle chunk (mid-codepoint cuts).
        let cjk_b = cjk_90.as_bytes();
        let mut m3_c_0 = filler_a[..1024].to_vec();
        m3_c_0.extend_from_slice(&cjk_b[..37]);
        let m3_c_1 = cjk_b[37..53].to_vec();
        assert_eq!(m3_c_1.len(), 16);
        let mut m3_c_2 = cjk_b[53..].to_vec();
        m3_c_2.extend_from_slice(&filler_b[..1024]);
        let cid_m3_c_0 = builder.intern_chunk(&m3_c_0).unwrap();
        let cid_m3_c_1 = builder.intern_chunk(&m3_c_1).unwrap();
        let cid_m3_c_2 = builder.intern_chunk(&m3_c_2).unwrap();

        // 4-chunk CJK/mixed boundary match.
        let mut m4_c_0 = filler_a[..1024].to_vec();
        m4_c_0.extend_from_slice(&cjk_b[..20]);
        let m4_c_1 = cjk_b[20..45].to_vec();
        let m4_c_2 = cjk_b[45..70].to_vec();
        let mut m4_c_3 = cjk_b[70..].to_vec();
        m4_c_3.extend_from_slice(&filler_b[..1024]);
        let cid_m4_c_0 = builder.intern_chunk(&m4_c_0).unwrap();
        let cid_m4_c_1 = builder.intern_chunk(&m4_c_1).unwrap();
        let cid_m4_c_2 = builder.intern_chunk(&m4_c_2).unwrap();
        let cid_m4_c_3 = builder.intern_chunk(&m4_c_3).unwrap();

        // Duplicate `cid` 2-chunk row where `dup || dup` creates the match across `dup | dup`.
        let mut dup_chunk = ascii_75[35..].to_vec();
        dup_chunk.extend_from_slice(&filler_a[..1024]);
        dup_chunk.extend_from_slice(&ascii_75[..35]);
        let cid_dup = builder.intern_chunk(&dup_chunk).unwrap();

        // Extra miss chunks in separate frames.
        let miss_1 = make_filler(b'w', 2048, 0x9999_AAAA_BBBB_CCCC);
        let miss_2 = make_filler(b'x', 2048, 0xDDDD_EEEE_FFFF_0000);
        let cid_miss_0 = builder.intern_chunk(&filler_b).unwrap();
        let cid_miss_1 = builder.intern_chunk(&miss_1).unwrap();
        let cid_miss_2 = builder.intern_chunk(&miss_2).unwrap();

        let pack_id = [0xE5u8; 16];
        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        let s3 = Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes,
            SimulatedS3Config::default(),
        ));
        let pack = ChunkPackReader::open(s3.clone()).unwrap();
        assert!(pack.toc().frames.len() >= 4);
        assert!(pack.postscript().trigram_len > 0);
        assert!(pack.postscript().edge_table_len > 0);
        let _ = pack.trigram_section_cached().unwrap();

        let rows = vec![
            PayloadRefRow::Chunks(vec![(0, cid_s_ascii)]), // 0: single exact+ilike
            PayloadRefRow::Chunks(vec![(0, cid_s_ascii_ks)]), // 1: single K/ſ ilike
            PayloadRefRow::Chunks(vec![(0, cid_s_cjk_lower)]), // 2: single mixed CJK ilike
            PayloadRefRow::Chunks(vec![(0, cid_s_miss)]),  // 3: single miss
            PayloadRefRow::Chunks(vec![(0, cid_m2_a_l), (0, cid_m2_a_r)]), // 4: 2-chunk ASCII
            PayloadRefRow::Chunks(vec![(0, cid_m2_ks_l), (0, cid_m2_ks_r)]), // 5: 2-chunk K/ſ
            PayloadRefRow::Chunks(vec![(0, cid_m3_a_0), (0, cid_m3_a_1), (0, cid_m3_a_2)]), // 6: 3-chunk 16B mid
            PayloadRefRow::Chunks(vec![(0, cid_m3_c_0), (0, cid_m3_c_1), (0, cid_m3_c_2)]), // 7: 3-chunk CJK 16B mid
            PayloadRefRow::Chunks(vec![
                (0, cid_m4_c_0),
                (0, cid_m4_c_1),
                (0, cid_m4_c_2),
                (0, cid_m4_c_3),
            ]), // 8: 4-chunk CJK
            PayloadRefRow::Chunks(vec![(0, cid_dup), (0, cid_dup)]), // 9: duplicate cid
            PayloadRefRow::Chunks(vec![(0, cid_miss_0), (0, cid_miss_1), (0, cid_miss_2)]), // 10: 3-chunk miss
            PayloadRefRow::Chunks(vec![(1, 0), (1, 1)]), // 11: 0 refs in pack 0
            PayloadRefRow::Inline(ascii_75.to_vec()),    // 12: inline ASCII hit
            PayloadRefRow::Null,                         // 13: null
        ];

        let chunk_bytes_by_cid: HashMap<u32, &[u8]> = [
            (cid_s_ascii, s_ascii.as_slice()),
            (cid_s_ascii_ks, s_ascii_ks.as_slice()),
            (cid_s_cjk_lower, s_cjk_lower.as_slice()),
            (cid_s_miss, filler_a.as_slice()),
            (cid_m2_a_l, m2_a_l.as_slice()),
            (cid_m2_a_r, m2_a_r.as_slice()),
            (cid_m2_ks_l, m2_ks_l.as_slice()),
            (cid_m2_ks_r, m2_ks_r.as_slice()),
            (cid_m3_a_0, m3_a_0.as_slice()),
            (cid_m3_a_1, m3_a_1.as_slice()),
            (cid_m3_a_2, m3_a_2.as_slice()),
            (cid_m3_c_0, m3_c_0.as_slice()),
            (cid_m3_c_1, m3_c_1.as_slice()),
            (cid_m3_c_2, m3_c_2.as_slice()),
            (cid_m4_c_0, m4_c_0.as_slice()),
            (cid_m4_c_1, m4_c_1.as_slice()),
            (cid_m4_c_2, m4_c_2.as_slice()),
            (cid_m4_c_3, m4_c_3.as_slice()),
            (cid_dup, dup_chunk.as_slice()),
            (cid_miss_0, filler_b.as_slice()),
            (cid_miss_1, miss_1.as_slice()),
            (cid_miss_2, miss_2.as_slice()),
        ]
        .into_iter()
        .collect();

        let mut encoded = Vec::new();
        crate::payload::encode_payload_refs(&rows, &mut encoded).unwrap();
        let flat =
            crate::payload::decode_payload_refs_flat(&encoded, rows.len(), 64 * 1024).unwrap();
        let mask = Bitmap::new_ones(rows.len());

        // 1. Absent 75-byte ASCII and 90-byte CJK/mixed needles must decompress 0 frames!
        for &ci in &[false, true] {
            for absent in [absent_75.as_slice(), absent_cjk_90.as_bytes()] {
                let before = s3.counters();
                let bm_rows = search_pack_rows(&pack, &rows, 0, absent, ci).unwrap();
                let bm_flat =
                    search_flat_masked_for_test(&pack, &flat, &mask, 0, absent, ci, 1, None, None)
                        .unwrap();
                let after = s3.counters();
                assert!(bm_rows.all_zeros());
                assert!(bm_flat.all_zeros());
                assert_eq!(
                    after.gets - before.gets,
                    0,
                    "absent long needle (len={}, ci={ci}) must decompress 0 frames",
                    absent.len()
                );
            }
        }

        // 2. Exact parity against naive concatenated search across all rows, needles, and threads.
        let naive_row_matches = |row: &PayloadRefRow, needle: &[u8], ci: bool| -> bool {
            let mut m = NeedleMatcher::new(needle, ci);
            match row {
                PayloadRefRow::Null => false,
                PayloadRefRow::Inline(bytes) => m.matches(bytes),
                PayloadRefRow::Chunks(refs) => {
                    let mut buf = Vec::new();
                    for &(p, cid) in refs {
                        if p == 0 {
                            if let Some(bytes) = chunk_bytes_by_cid.get(&cid) {
                                buf.extend_from_slice(bytes);
                            }
                        } else if !buf.is_empty() {
                            if m.matches(&buf) {
                                return true;
                            }
                            buf.clear();
                        }
                    }
                    !buf.is_empty() && m.matches(&buf)
                }
            }
        };

        for &ci in &[false, true] {
            for needle in [ascii_75.as_slice(), cjk_90.as_bytes()] {
                let expected: Vec<usize> = rows
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, row)| naive_row_matches(row, needle, ci).then_some(idx))
                    .collect();
                assert!(!expected.is_empty());

                let ret_rows = RetainedPackChunks::new(1024 * 1024);
                let bm_rows = search_pack_rows_impl(
                    &pack,
                    &rows,
                    None,
                    0,
                    needle,
                    ci,
                    2,
                    Some((pack_id, &ret_rows)),
                    None,
                )
                .unwrap();

                let ret_flat = RetainedPackChunks::new(1024 * 1024);
                let bm_flat = search_flat_masked_for_test(
                    &pack,
                    &flat,
                    &mask,
                    0,
                    needle,
                    ci,
                    2,
                    Some((pack_id, &ret_flat)),
                    None,
                )
                .unwrap();

                assert_eq!(
                    bm_rows.iter_ones().collect::<Vec<_>>(),
                    expected,
                    "search_pack_rows mismatch (len={}, ci={ci})",
                    needle.len()
                );
                assert_eq!(
                    bm_flat.iter_ones().collect::<Vec<_>>(),
                    expected,
                    "search_flat mismatch (len={}, ci={ci})",
                    needle.len()
                );
                assert!(ret_rows.used_bytes() > 0);
                assert!(ret_flat.used_bytes() > 0);
            }
        }

        // 3. Single-chunk-only rows subcase so `!any_multi_needed && !surviving_single_cids.is_empty()`
        // in `scan_long_needle_unified_wave` is directly exercised.
        let single_only_rows = vec![
            rows[0].clone(),
            rows[1].clone(),
            rows[2].clone(),
            rows[3].clone(),
            rows[12].clone(),
            rows[13].clone(),
        ];
        let mut single_encoded = Vec::new();
        crate::payload::encode_payload_refs(&single_only_rows, &mut single_encoded).unwrap();
        let single_flat = crate::payload::decode_payload_refs_flat(
            &single_encoded,
            single_only_rows.len(),
            64 * 1024,
        )
        .unwrap();
        let single_mask = Bitmap::new_ones(single_only_rows.len());
        for &ci in &[false, true] {
            for needle in [ascii_75.as_slice(), cjk_90.as_bytes()] {
                let expected: Vec<usize> = single_only_rows
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, row)| naive_row_matches(row, needle, ci).then_some(idx))
                    .collect();
                if needle == ascii_75.as_slice() || ci {
                    assert!(!expected.is_empty());
                }

                let bm_rows = search_pack_rows_impl(
                    &pack,
                    &single_only_rows,
                    None,
                    0,
                    needle,
                    ci,
                    2,
                    None,
                    None,
                )
                .unwrap();
                let bm_flat = search_flat_masked_for_test(
                    &pack,
                    &single_flat,
                    &single_mask,
                    0,
                    needle,
                    ci,
                    2,
                    None,
                    None,
                )
                .unwrap();
                assert_eq!(
                    bm_rows.iter_ones().collect::<Vec<_>>(),
                    expected,
                    "single-only search_pack_rows mismatch (len={}, ci={ci})",
                    needle.len()
                );
                assert_eq!(
                    bm_flat.iter_ones().collect::<Vec<_>>(),
                    expected,
                    "single-only search_flat mismatch (len={}, ci={ci})",
                    needle.len()
                );
            }
        }

        // 4. Multi-pack PayloadRefRow is kept conservatively in `search_pack_rows`.
        let multi_pack_rows = vec![
            PayloadRefRow::Chunks(vec![(0, cid_s_ascii), (1, 0)]),
            PayloadRefRow::Chunks(vec![(0, cid_m2_a_l), (1, 0), (0, cid_m2_a_r)]),
        ];
        let bm_mp = search_pack_rows(&pack, &multi_pack_rows, 0, ascii_75, false).unwrap();
        assert_eq!(bm_mp.iter_ones().collect::<Vec<_>>(), vec![0]);
    }

    #[test]
    fn long_needle_windowed_pack_short_circuits_absent_and_preserves_boundary_hits() {
        let absent_84 =
            b"NullPointerException: cannot dereference widget_factory_v7 at line 48291 in shard_09";
        assert_eq!(absent_84.len(), 84);

        let absent_cjk_90 = "ABSENT_不存在的测试查询词_全新的长文本内容_没有任何匹配_NO_MATCH_90";
        assert_eq!(absent_cjk_90.len(), 90);

        let prefix_present_suffix_absent =
            b"alpha_bravo_charlie_delta_echo_foxtrot_golf_hotel_india_juliet__MISSING_SUFFIX_26_BYTES!!!";
        assert_eq!(prefix_present_suffix_absent.len(), 90);

        let filler_left = b"xzjq".repeat(80); // 320 B >= MIN_CHUNK
        let filler_right = b"vqbw".repeat(80); // 320 B >= MIN_CHUNK

        // 1, 2, 3: Pack with first 64 B of `prefix_present_suffix_absent` present, but absent 84 B ASCII,
        // absent 90 B CJK+mixed Unicode, and absent 26 B suffix.
        let mut builder_absent = ChunkPackBuilder::new(
            [0xF1u8; 16],
            PackWriteOptions {
                codec: Codec::None,
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );
        let mut prefix_chunk = filler_left.clone();
        prefix_chunk.extend_from_slice(&prefix_present_suffix_absent[..64]);
        prefix_chunk.extend_from_slice(&filler_right);
        let _ = builder_absent.intern_chunk(&prefix_chunk).unwrap();
        let _ = builder_absent.intern_chunk(&filler_left).unwrap();
        let mut pack_absent_bytes = Vec::new();
        builder_absent.finish(&mut pack_absent_bytes).unwrap();
        let pack_absent =
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_absent_bytes))).unwrap();
        assert!(pack_absent.postscript().trigram_len > 0);
        assert!(pack_absent.postscript().edge_table_len > 0);

        // 1. Absent 84 B ASCII error message (both LIKE and ILIKE, plus cached TOC variant).
        for &ci in &[false, true] {
            assert!(
                pack_short_circuits_all(&pack_absent, absent_84, ci).unwrap(),
                "84 B absent ASCII must short-circuit (ci={ci})"
            );
            assert_eq!(
                pack_toc_short_circuits_all_if_cached(pack_absent.toc(), absent_84, ci),
                Some(true),
                "cached TOC must short-circuit 84 B absent ASCII (ci={ci})"
            );
        }

        // 2. Absent 90 B CJK + mixed Unicode ILIKE needle.
        assert!(
            pack_short_circuits_all(&pack_absent, absent_cjk_90.as_bytes(), true).unwrap(),
            "90 B absent CJK+mixed Unicode must short-circuit under ILIKE"
        );
        assert_eq!(
            pack_toc_short_circuits_all_if_cached(
                pack_absent.toc(),
                absent_cjk_90.as_bytes(),
                true
            ),
            Some(true)
        );

        // 3. Prefix-present (first 64 B) / suffix-absent (last 26 B) 90 B needle short-circuits via window 2.
        for &ci in &[false, true] {
            assert!(
                pack_short_circuits_all(&pack_absent, prefix_present_suffix_absent, ci).unwrap(),
                "prefix-present/suffix-absent 90 B needle must short-circuit (ci={ci})"
            );
        }

        // 4. Pack containing ONLY a 2-chunk (>= 256 B each) boundary hit for an 84 B ASCII needle
        // and a 90 B CJK needle (no single-chunk hit).
        let cjk_90 = "MIXED_人工智能_自然语言处理_深度学习_大模型推理_TRACE_OBSERVABILITY_90!";
        assert_eq!(cjk_90.len(), 90);
        let mut builder_2c = ChunkPackBuilder::new(
            [0xF2u8; 16],
            PackWriteOptions {
                codec: Codec::None,
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );
        let mut a2_left = filler_left.clone();
        a2_left.extend_from_slice(&absent_84[..42]);
        let mut a2_right = absent_84[42..].to_vec();
        a2_right.extend_from_slice(&filler_right);
        assert!(a2_left.len() >= 256 && a2_right.len() >= 256);
        let cid_a2_l = builder_2c.intern_chunk(&a2_left).unwrap();
        let cid_a2_r = builder_2c.intern_chunk(&a2_right).unwrap();

        let cjk_bytes = cjk_90.as_bytes();
        let mut c2_left = filler_left.clone();
        c2_left.extend_from_slice(&cjk_bytes[..44]); // mid-codepoint split
        let mut c2_right = cjk_bytes[44..].to_vec();
        c2_right.extend_from_slice(&filler_right);
        assert!(c2_left.len() >= 256 && c2_right.len() >= 256);
        let cid_c2_l = builder_2c.intern_chunk(&c2_left).unwrap();
        let cid_c2_r = builder_2c.intern_chunk(&c2_right).unwrap();

        let mut pack_2c_bytes = Vec::new();
        builder_2c.finish(&mut pack_2c_bytes).unwrap();
        let pack_2c = ChunkPackReader::open(Arc::new(SliceReader::new(pack_2c_bytes))).unwrap();
        assert!(pack_2c.postscript().edge_table_len > 0);

        let rows_2c = vec![
            PayloadRefRow::Chunks(vec![(0, cid_a2_l), (0, cid_a2_r)]),
            PayloadRefRow::Chunks(vec![(0, cid_c2_l), (0, cid_c2_r)]),
        ];
        for &ci in &[false, true] {
            assert!(
                !pack_short_circuits_all(&pack_2c, absent_84, ci).unwrap(),
                "2-chunk 84 B ASCII boundary hit must not short-circuit (ci={ci})"
            );
            let bm_a = search_pack_rows(&pack_2c, &rows_2c, 0, absent_84, ci).unwrap();
            assert_eq!(bm_a.iter_ones().collect::<Vec<_>>(), vec![0]);

            assert!(
                !pack_short_circuits_all(&pack_2c, cjk_bytes, ci).unwrap(),
                "2-chunk 90 B CJK boundary hit must not short-circuit (ci={ci})"
            );
            let bm_c = search_pack_rows(&pack_2c, &rows_2c, 0, cjk_bytes, ci).unwrap();
            assert_eq!(bm_c.iter_ones().collect::<Vec<_>>(), vec![1]);
        }

        // 5. Pack containing ONLY a 3-chunk (>= 256 B each, middle chunk >= 256 B) boundary hit
        // for a 300 B needle.
        let needle_300: Vec<u8> = (0..300).map(|i| b'A' + ((i * 7 + 3) % 26) as u8).collect();
        assert_eq!(needle_300.len(), 300);

        let mut builder_3c = ChunkPackBuilder::new(
            [0xF3u8; 16],
            PackWriteOptions {
                codec: Codec::None,
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );
        let mut n3_0 = filler_left.clone();
        n3_0.extend_from_slice(&needle_300[..20]);
        let n3_1 = needle_300[20..280].to_vec(); // 260 B >= 256 B
        let mut n3_2 = needle_300[280..].to_vec();
        n3_2.extend_from_slice(&filler_right);
        assert!(n3_0.len() >= 256 && n3_1.len() >= 256 && n3_2.len() >= 256);

        let cid_n3_0 = builder_3c.intern_chunk(&n3_0).unwrap();
        let cid_n3_1 = builder_3c.intern_chunk(&n3_1).unwrap();
        let cid_n3_2 = builder_3c.intern_chunk(&n3_2).unwrap();
        let mut pack_3c_bytes = Vec::new();
        builder_3c.finish(&mut pack_3c_bytes).unwrap();
        let pack_3c = ChunkPackReader::open(Arc::new(SliceReader::new(pack_3c_bytes))).unwrap();
        assert!(pack_3c.postscript().edge_table_len > 0);

        let rows_3c = vec![PayloadRefRow::Chunks(vec![
            (0, cid_n3_0),
            (0, cid_n3_1),
            (0, cid_n3_2),
        ])];
        for &ci in &[false, true] {
            assert!(
                !pack_short_circuits_all(&pack_3c, &needle_300, ci).unwrap(),
                "3-chunk 300 B boundary hit must not short-circuit (ci={ci})"
            );
            let bm_3 = search_pack_rows(&pack_3c, &rows_3c, 0, &needle_300, ci).unwrap();
            assert_eq!(bm_3.iter_ones().collect::<Vec<_>>(), vec![0]);
        }

        // 6. Invalid UTF-8 > 64 B needle under `case_insensitive = true`:
        // `split_short_needle_windows` returns empty and `pack_short_circuits_all` returns `false`.
        let mut invalid_utf8_long = vec![0xFF; 10];
        invalid_utf8_long.extend_from_slice(absent_84);
        assert!(invalid_utf8_long.len() > MAX_EDGE_NEEDLE_LEN);
        assert!(split_short_needle_windows(&invalid_utf8_long, true).is_empty());
        assert!(!pack_short_circuits_all(&pack_absent, &invalid_utf8_long, true).unwrap());
    }

    #[test]
    fn closed_two_byte_case_variants_exhaustive_unicode_check() {
        let norm_chars = |c: char| -> Vec<char> {
            let fc = fold_ilike_char(c);
            if fc != c {
                vec![fc]
            } else {
                c.to_lowercase().map(fold_ilike_char).collect()
            }
        };

        let mut by_norm: HashMap<Vec<char>, Vec<char>> = HashMap::new();
        for cp in 0u32..=0x10_FFFF {
            if let Some(c) = char::from_u32(cp) {
                by_norm.entry(norm_chars(c)).or_default().push(c);
            }
        }

        for ex in ['Å', 'Ω', 'ß', 'İ', 'ı', 'ĸ', 'ŉ', 'ſ'] {
            assert!(
                closed_two_byte_case_variants(ex).is_none(),
                "excluded char {ex:?} (U+{:04X}) must return None",
                ex as u32
            );
        }

        for cp in 0u32..=0x10_FFFF {
            let Some(c) = char::from_u32(cp) else {
                continue;
            };
            if let Some((bytes, len)) = closed_two_byte_case_variants(c) {
                assert!(
                    len == 2 || len == 3,
                    "unexpected variant count {len} for U+{cp:04X}"
                );
                assert_eq!(c.len_utf8(), 2, "U+{cp:04X} must be 2-byte UTF-8");
                let mut got: Vec<char> = (0..usize::from(len))
                    .map(|i| {
                        let s = std::str::from_utf8(&bytes[i]).expect("valid 2-byte UTF-8");
                        let mut chars = s.chars();
                        let ch = chars.next().expect("non-empty");
                        assert!(chars.next().is_none());
                        ch
                    })
                    .collect();
                got.sort_unstable();
                got.dedup();
                assert_eq!(
                    got.len(),
                    usize::from(len),
                    "duplicate peers for U+{cp:04X}"
                );
                assert!(got.contains(&c), "self missing for U+{cp:04X}");

                // Index-time `ascii_lowercase_fold_ks_into` folds 3-byte `U+1C80..=U+1C87` -> `в..ѣ`,
                // so `closed_two_byte_case_variants` intentionally holds only the 2-byte Cyrillic peers.
                let mut expected: Vec<char> = by_norm[&norm_chars(c)]
                    .iter()
                    .copied()
                    .filter(|ch| !('\u{1C80}'..='\u{1C87}').contains(ch))
                    .collect();
                expected.sort_unstable();
                assert_eq!(
                    got, expected,
                    "peer mismatch for U+{cp:04X} ({c:?}): got={got:?} expected={expected:?}"
                );

                for &peer in &got {
                    assert_eq!(
                        peer.len_utf8(),
                        2,
                        "peer U+{:04X} of U+{cp:04X} must be 2-byte UTF-8",
                        peer as u32
                    );
                    let (p_bytes, p_len) =
                        closed_two_byte_case_variants(peer).expect("closure requires peer");
                    let mut p_got: Vec<char> = (0..usize::from(p_len))
                        .map(|i| {
                            std::str::from_utf8(&p_bytes[i])
                                .unwrap()
                                .chars()
                                .next()
                                .unwrap()
                        })
                        .collect();
                    p_got.sort_unstable();
                    assert_eq!(p_got, got, "non-closed equivalence class for U+{cp:04X}");
                }
            }
        }
    }

    #[test]
    fn disjunctive_trigram_probes_prune_cyrillic_greek_latin1_with_zero_false_negatives() {
        use crate::codec::WriteProfile;
        use crate::column::{
            DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer,
        };
        use crate::io::RangeReader;
        use crate::reader::{CetraReader, ScanRequest, SubstringQuery};
        use crate::types::{FormatField, FormatSchema, PhysicalType};
        use crate::writer::{CetraWriter, WriteOptions};

        let needles = [
            "при",
            "привет",
            "ПРИВЕТ",
            "programación",
            "PROGRAMACIÓN",
            "ΟΔΥΣΣΕΥΣ",
            "οδυσσεύς",
            "café",
            "CAFÉ",
            "český",
            "Łódź",
            "Ёжик",
        ];
        for n in needles {
            let p = extract_ilike_trigram_probes(n.as_bytes());
            assert!(
                !p.is_empty(),
                "expected non-empty disjunctive probes for {n:?}"
            );
        }
        let absent_cyrillic = "яфцщыъэю";
        let absent_probes = extract_ilike_trigram_probes(absent_cyrillic.as_bytes());
        assert!(!absent_probes.disjunctive.is_empty());

        // 1. `.ctpk` pack with multiple frames + mid-codepoint boundary split + zero frame reads on absent Cyrillic.
        let mut builder = ChunkPackBuilder::new(
            [0xC7u8; 16],
            PackWriteOptions {
                target_frame_raw_bytes: 8 * 1024,
                codec: Codec::None,
                zstd_level: 1,
                enable_trigram_skip: true,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        builder.enable_boundary_tracking();

        let make_pad = |seed: u64, byte_base: u8| -> Vec<u8> {
            let mut v = Vec::with_capacity(3072);
            let mut s = seed;
            for _ in 0..3072 {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                v.push(byte_base + ((s >> 24) as u8 % 4));
            }
            v
        };

        let mut c0 = make_pad(0x1111_2222_3333_4444, b'q');
        c0.extend_from_slice(
            "Привет мир! programación ΟΔΥΣΣΕΥΣ ΟΔΥΣΣΕΎΣ café český Łódź Ёжик".as_bytes(),
        );
        let mut c1 = make_pad(0x5555_6666_7777_8888, b'q');
        c1.extend_from_slice(
            "ПРИВЕТ ВСЕМ! PROGRAMACIÓN οδυσσευς οδυσσεύς CAFÉ ČESKÝ ŁÓDŹ ЁЖИК".as_bytes(),
        );

        // Mid-codepoint split inside "привет" and "ΟΔΥΣΣΕΥΣ" across two chunks (>= 256 B each).
        let split_src = "привет и ΟΔΥΣΣΕΥΣ и café";
        let split_b = split_src.as_bytes();
        // Inside 'р' (2nd char of "привет", byte 3 is mid-codepoint).
        let mut c_split_l = make_pad(0x2222_3333_4444_5555, b'q');
        c_split_l.extend_from_slice(&split_b[..3]);
        let mut c_split_r = split_b[3..].to_vec();
        c_split_r.extend_from_slice(&make_pad(0x3333_4444_5555_6666, b'q'));

        // Unrelated frame 1 filler (no matching scripts).
        let c_absent = make_pad(0x9999_AAAA_BBBB_CCCC, b'm');

        let cid0 = builder.intern_chunk(&c0).unwrap();
        let cid1 = builder.intern_chunk(&c1).unwrap();
        let cid_sl = builder.intern_chunk(&c_split_l).unwrap();
        let cid_sr = builder.intern_chunk(&c_split_r).unwrap();
        builder.mark_boundary_chunks(&[cid_sl, cid_sr]);
        let cid_abs = builder.intern_chunk(&c_absent).unwrap();

        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        let s3 = Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes,
            SimulatedS3Config::default(),
        ));
        let pack = ChunkPackReader::open(s3.clone()).unwrap();
        assert!(pack.postscript().trigram_len > 0);
        assert!(pack.postscript().edge_table_len > 0);

        let rows = vec![
            PayloadRefRow::Chunks(vec![(0, cid0)]),
            PayloadRefRow::Chunks(vec![(0, cid1)]),
            PayloadRefRow::Chunks(vec![(0, cid_sl), (0, cid_sr)]),
            PayloadRefRow::Chunks(vec![(0, cid_abs)]),
            PayloadRefRow::Inline("В чащах жил бы Ёжик и программист".as_bytes().to_vec()),
            PayloadRefRow::Null,
        ];
        let mut encoded = Vec::new();
        crate::payload::encode_payload_refs(&rows, &mut encoded).unwrap();
        let flat =
            crate::payload::decode_payload_refs_flat(&encoded, rows.len(), 64 * 1024).unwrap();
        let mask = Bitmap::new_ones(rows.len());

        let row_payloads: Vec<Vec<u8>> = vec![
            c0.clone(),
            c1.clone(),
            [c_split_l, c_split_r].concat(),
            c_absent,
            "В чащах жил бы Ёжик и программист".as_bytes().to_vec(),
            Vec::new(),
        ];

        for needle in needles {
            let nb = needle.as_bytes();
            let mut uni_needle = String::new();
            unicode_lowercase_context_free_into(needle, &mut uni_needle);
            let expected: Vec<usize> = row_payloads
                .iter()
                .enumerate()
                .filter_map(|(idx, p)| {
                    if idx == 5 {
                        return None;
                    }
                    let s = std::str::from_utf8(p).unwrap();
                    let mut uni_hay = String::new();
                    unicode_lowercase_context_free_into(s, &mut uni_hay);
                    uni_hay.contains(&uni_needle).then_some(idx)
                })
                .collect();
            assert!(!expected.is_empty(), "test needle {needle:?} should match");
            let bm_rows = search_pack_rows(&pack, &rows, 0, nb, true).unwrap();
            let bm_flat =
                search_flat_masked_for_test(&pack, &flat, &mask, 0, nb, true, 1, None, None)
                    .unwrap();
            assert_eq!(
                bm_rows.iter_ones().collect::<Vec<_>>(),
                expected,
                "pack_rows mismatch for {needle:?}"
            );
            assert_eq!(
                bm_flat.iter_ones().collect::<Vec<_>>(),
                expected,
                "pack_flat mismatch for {needle:?}"
            );
        }

        // Absent Cyrillic must short-circuit with 0 frame reads on `.ctpk`.
        let before_pack = s3.counters();
        assert!(pack_short_circuits_all(&pack, absent_cyrillic.as_bytes(), true).unwrap());
        let bm_absent_pack = search_flat_masked_for_test(
            &pack,
            &flat,
            &mask,
            0,
            absent_cyrillic.as_bytes(),
            true,
            1,
            None,
            None,
        )
        .unwrap();
        let after_pack = s3.counters();
        assert!(bm_absent_pack.all_zeros());
        assert_eq!(
            after_pack.gets - before_pack.gets,
            0,
            "absent Cyrillic ILIKE must read 0 frames on .ctpk"
        );

        // 2. `.stbl` narrow_trigrams: 0 block reads on absent Cyrillic + zero false negatives on matches.
        let schema = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("ts", PhysicalType::timestamp_utc(), false),
                FormatField::new("title", PhysicalType::Utf8, false),
            ])
            .unwrap(),
        );
        let total = 1536usize;
        let mut ts_vals = Vec::with_capacity(total);
        let mut titles = Vec::with_capacity(total);
        for i in 0..total {
            ts_vals.push(1_700_000_000_000_000_000i64 + i as i64 * 1_000_000);
            if i == 100 {
                titles
                    .push("Привет! programación ΟΔΥΣΣΕΥΣ ΟΔΥΣΣΕΎΣ café český Łódź Ёжик".to_owned());
            } else if i == 900 {
                titles
                    .push("ПРИВЕТ! PROGRAMACIÓN οδυσσευς οδυσσεύς CAFÉ ČESKÝ ŁÓDŹ ЁЖИК".to_owned());
            } else {
                titles.push(format!("qqq mmm qqq mmm row {i:04}"));
            }
        }
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Timestamp {
                            values: ts_vals,
                            unit: crate::types::TimeUnit::Nanosecond,
                            tz: Some("UTC".to_owned()),
                        },
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(titles.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            total,
        )
        .unwrap();

        let opts = WriteOptions {
            profile: WriteProfile::L1Compact,
            mini_block_size: 256,
            row_group_size: total,
            narrow_trigram_cols: vec!["title".to_owned()],
            ..WriteOptions::default()
        };
        let mut stbl_bytes = Vec::new();
        let mut writer = CetraWriter::new(
            std::io::Cursor::new(&mut stbl_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        writer.finish().unwrap();

        let stbl_s3 = Arc::new(SimulatedS3Reader::from_bytes(
            stbl_bytes,
            SimulatedS3Config::default(),
        ));
        let reader = CetraReader::open(stbl_s3.clone() as Arc<dyn RangeReader>, None).unwrap();

        // Warm narrow_trigrams once, then verify absent Cyrillic reads 0 blocks on `.stbl`.
        let warm_req = ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![SubstringQuery::ilike("title", "привет".as_bytes())]],
            ..ScanRequest::default()
        };
        let warm_batches = reader.scan(&warm_req).unwrap();
        let warm_rows: usize = warm_batches.iter().map(|b| b.num_rows()).sum();
        assert_eq!(warm_rows, 2);

        let before_stbl = stbl_s3.counters();
        let absent_req = ScanRequest {
            projection: Some(vec![0, 1]),
            substrings: vec![vec![SubstringQuery::ilike(
                "title",
                absent_cyrillic.as_bytes(),
            )]],
            ..ScanRequest::default()
        };
        let absent_batches = reader.scan(&absent_req).unwrap();
        let after_stbl = stbl_s3.counters();
        assert_eq!(
            absent_batches.iter().map(|b| b.num_rows()).sum::<usize>(),
            0
        );
        assert_eq!(
            after_stbl.gets - before_stbl.gets,
            0,
            "absent Cyrillic ILIKE must issue 0 block reads on .stbl with warm narrow_trigrams"
        );

        for needle in needles {
            let req = ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![SubstringQuery::ilike("title", needle.as_bytes())]],
                ..ScanRequest::default()
            };
            let scanned = reader.scan(&req).unwrap();
            let got_rows: usize = scanned.iter().map(|b| b.num_rows()).sum();
            assert_eq!(
                got_rows, 2,
                ".stbl narrow_trigrams false negative for {needle:?}"
            );
        }
    }

    #[test]
    fn two_byte_case_simd_mask_exhaustive_soundness() {
        let mut accepted = 0usize;
        for cp in 0u32..=0x10_FFFF {
            let Some(c) = char::from_u32(cp) else {
                continue;
            };
            let variants = closed_two_byte_case_variants(c);
            let simd = two_byte_case_simd_mask(c);
            if let Some((target, mask)) = simd {
                let (vars, len) = variants.expect("simd mask requires closed variants");
                assert_eq!(target[0] & mask[0], mask[0]);
                assert_eq!(target[1] & mask[1], mask[1]);
                assert!(mask[0].count_ones() <= 1, "U+{cp:04X} mask0={:#x}", mask[0]);
                assert!(mask[1].count_ones() <= 2, "U+{cp:04X} mask1={:#x}", mask[1]);
                for v in &vars[..usize::from(len)] {
                    assert_eq!(v[0] | mask[0], target[0], "U+{cp:04X} byte0 failed mask");
                    assert_eq!(v[1] | mask[1], target[1], "U+{cp:04X} byte1 failed mask");
                }
                accepted += 1;
            }
        }
        assert!(accepted > 100);
        // ÿ / Ÿ differ in 2 bits of byte 0 (0xC3 vs 0xC5), so mask0.count_ones() == 2 -> None.
        assert!(two_byte_case_simd_mask('ÿ').is_none());
        assert!(two_byte_case_simd_mask('Ÿ').is_none());
    }

    #[test]
    fn unicode_ilike_masked_anchor_and_local_window_parity_and_utf8_alignment() {
        let ref_matches = |needle: &[u8], hay: &[u8]| -> bool {
            let needle_s = std::str::from_utf8(needle).unwrap();
            let mut uni_needle = String::new();
            unicode_lowercase_context_free_into(needle_s, &mut uni_needle);
            if let Ok(hs) = std::str::from_utf8(hay) {
                let mut uni_hay = String::new();
                unicode_lowercase_context_free_into(hs, &mut uni_hay);
                uni_hay.contains(&uni_needle)
            } else {
                let lossy = String::from_utf8_lossy(hay);
                let mut uni_hay = String::new();
                unicode_lowercase_context_free_into(&lossy, &mut uni_hay);
                if uni_hay.contains(&uni_needle) {
                    return true;
                }
                let mut raw_n = Vec::new();
                let mut raw_h = Vec::new();
                ascii_lowercase_into(needle, &mut raw_n);
                ascii_lowercase_into(hay, &mut raw_h);
                memmem::find(&raw_h, &raw_n).is_some()
            }
        };

        // 1. Cyrillic, Greek, Spanish anchors must be populated on NeedleMatcher::UnicodeIlike.
        for needle in [
            "Привет",
            "ПРИВЕТ",
            "программист",
            "ΟΔΥΣΣΕΥΣ",
            "οδυσσεύς",
            "ς",
            "Alienación",
            "programación",
            "café",
            "español",
        ] {
            assert!(
                matches!(
                    NeedleMatcher::new(needle.as_bytes(), true),
                    NeedleMatcher::UnicodeIlike {
                        anchor: Some(_),
                        ..
                    }
                ),
                "expected masked anchor for {needle:?}"
            );
        }

        // 2. Multi-hit chunk where 1st anchor hit is false and later hit is true, plus >4 false hits
        //    triggering the O(N) fallback, tested on both `matches` and `scan_frame_chunks`.
        let needles_and_cases: &[(&str, Vec<Vec<u8>>)] = &[
            (
                "привет-мир",
                vec![
                    format!(
                        "{}ПРИВЕТ-нет {} привет-МИР{}",
                        "x".repeat(64),
                        "y".repeat(64),
                        "z".repeat(64)
                    )
                    .into_bytes(),
                    format!("{}{}", "ПРИВЕТ-нет ".repeat(6), "z".repeat(256)).into_bytes(),
                    format!(
                        "{}{}{}",
                        "ПРИВЕТ-нет ".repeat(6),
                        "Привет-Мир ",
                        "z".repeat(256)
                    )
                    .into_bytes(),
                    format!("{}🚀ПРИВЕТ-МИР🚀{}", "a".repeat(128), "b".repeat(128)).into_bytes(),
                ],
            ),
            (
                "KcaféK",
                vec![
                    // `max_prefix_bytes = 3`, `max_suffix_bytes = 3`: multi-byte UTF-8 right on raw window boundaries.
                    format!("{}🚀CAFÉ🚀{}", "a".repeat(128), "b".repeat(128)).into_bytes(),
                    format!("{}🚀KCAFÉK🚀{}", "a".repeat(128), "b".repeat(128)).into_bytes(),
                    format!(
                        "{}中CAFÉ中{}kCAFÉk{}",
                        "a".repeat(128),
                        "b".repeat(128),
                        "c".repeat(128)
                    )
                    .into_bytes(),
                    format!("{}éCAFÉé{}", "a".repeat(128), "b".repeat(128)).into_bytes(),
                    format!(
                        "{}{}KcaféK{}",
                        "kCAFÉx ".repeat(6),
                        "p".repeat(128),
                        "q".repeat(128)
                    )
                    .into_bytes(),
                ],
            ),
            (
                "café\u{FFFD}",
                vec![
                    // Valid UTF-8 with 4-byte 🚀 right at raw_end: align_utf8_window must NOT slice 🚀 into fake \u{FFFD}!
                    format!("{}CAFÉ🚀{}", "a".repeat(128), "b".repeat(128)).into_bytes(),
                    format!("{}CAFÉ中{}", "a".repeat(128), "b".repeat(128)).into_bytes(),
                    // Real literal U+FFFD and invalid UTF-8 byte at boundary MUST still match.
                    format!("{}CAFÉ\u{FFFD}{}", "a".repeat(128), "b".repeat(128)).into_bytes(),
                    [
                        &b"a".repeat(128)[..],
                        "CAFÉ".as_bytes(),
                        &[0xFF],
                        &b"b".repeat(128)[..],
                    ]
                    .concat(),
                ],
            ),
            (
                "\u{FFFD}café",
                vec![
                    format!("{}🚀CAFÉ{}", "a".repeat(128), "b".repeat(128)).into_bytes(),
                    format!("{}\u{FFFD}CAFÉ{}", "a".repeat(128), "b".repeat(128)).into_bytes(),
                    [
                        &b"a".repeat(128)[..],
                        &[0x80],
                        "CAFÉ".as_bytes(),
                        &b"b".repeat(128)[..],
                    ]
                    .concat(),
                ],
            ),
            (
                "ΟΔΥΣΣΕΥΣ-τέλος",
                vec![
                    format!(
                        "{}οδυσσευσ-αρχή {} ΟΔΥΣΣΕΥΣ-ΤΈΛΟΣ{}",
                        "p".repeat(100),
                        "q".repeat(100),
                        "r".repeat(100)
                    )
                    .into_bytes(),
                    format!("{}{}", "οδυσσεύς-nope ".repeat(6), "r".repeat(128)).into_bytes(),
                ],
            ),
        ];

        for &(needle, ref cases) in needles_and_cases {
            let nb = needle.as_bytes();
            let mut matcher = NeedleMatcher::new(nb, true);
            assert!(
                matches!(
                    matcher,
                    NeedleMatcher::UnicodeIlike {
                        anchor: Some(_),
                        ..
                    }
                ),
                "expected anchor for {needle:?}"
            );

            // Check `matches` directly.
            for (idx, hay) in cases.iter().enumerate() {
                let expected = ref_matches(nb, hay);
                assert_eq!(
                    matcher.matches(hay),
                    expected,
                    "matches() parity failed for needle={needle:?} case={idx}"
                );
            }

            // Check `scan_frame_chunks` across >= 4 chunks in one contiguous frame.
            let mut frame = Vec::new();
            let mut spans = Vec::new();
            let mut expected_cids = Vec::new();
            for (cid, hay) in cases.iter().enumerate() {
                let start = frame.len();
                frame.extend_from_slice(hay);
                let end = frame.len();
                frame.extend_from_slice(b"||gap||");
                spans.push((cid as u32, start, end));
                if ref_matches(nb, hay) {
                    expected_cids.push(cid as u32);
                }
            }
            // Pad to at least 4 chunks if fewer.
            while spans.len() < 4 {
                let cid = spans.len() as u32;
                let start = frame.len();
                frame.extend_from_slice(b"unrelated ascii filler chunk");
                let end = frame.len();
                spans.push((cid, start, end));
            }
            let mut got_cids = Vec::new();
            matcher.scan_frame_chunks(&frame, &spans, &mut got_cids);
            assert_eq!(
                got_cids, expected_cids,
                "scan_frame_chunks() parity failed for needle={needle:?}"
            );
        }
    }

    #[test]
    fn multi_split_boundary_pigeonhole_rejects_midpoint_fp_and_preserves_all_cuts() {
        let edge_bloom_for_cut = |left: &[u8], right: &[u8]| -> (TrigramBloom, TrigramBloom) {
            let mut tail_bloom = TrigramBloom::new(8192);
            let mut head_bloom = TrigramBloom::new(8192);
            let tail_slice = &left[left.len().saturating_sub(MAX_EDGE_NEEDLE_LEN)..];
            let head_slice = &right[..right.len().min(MAX_EDGE_NEEDLE_LEN)];
            tail_bloom.insert_bytes_ilike_folded(tail_slice);
            head_bloom.insert_bytes_ilike_folded(head_slice);
            (tail_bloom, head_bloom)
        };

        // 1. Midpoint false-positive rejected via `(2*n)/3` split (and `n/3` symmetrically)
        //    for both ASCII LIKE/ILIKE and non-ASCII Unicode ILIKE.
        let ascii_needle = b"aaaa_bbbb_cccc_dddd_eeee"; // len = 24 -> splits [12, 8, 16]
        {
            let mut tail_fp = TrigramBloom::new(8192);
            tail_fp.insert_bytes(&ascii_needle[..ascii_needle.len() / 2]);
            let head_empty = TrigramBloom::new(8192);
            assert!(
                pack_rejects_boundary_pigeonhole(
                    Some(&(tail_fp.clone(), head_empty.clone())),
                    ascii_needle,
                    false
                ),
                "LIKE midpoint FP on tail must still be rejected by (2*n)/3 split"
            );
            assert!(
                pack_rejects_boundary_pigeonhole(Some(&(tail_fp, head_empty)), ascii_needle, true),
                "ILIKE midpoint FP on tail must still be rejected by (2*n)/3 split"
            );

            let tail_empty = TrigramBloom::new(8192);
            let mut head_fp = TrigramBloom::new(8192);
            head_fp.insert_bytes(&ascii_needle[ascii_needle.len() / 2..]);
            assert!(
                pack_rejects_boundary_pigeonhole(Some(&(tail_empty, head_fp)), ascii_needle, false),
                "LIKE midpoint FP on head must still be rejected by n/3 split"
            );
        }

        // Non-ASCII Unicode ILIKE midpoint FP rejected via `(2*n)/3` and `n/3`.
        let uni_needle = "programación_alpha_beta_gamma".as_bytes();
        {
            let mut uni_lower = String::new();
            unicode_lowercase_context_free_into(
                std::str::from_utf8(uni_needle).unwrap(),
                &mut uni_lower,
            );
            let mid = snap_unicode_split(&uni_lower, uni_lower.len() / 2).unwrap();
            let mut tail_fp = TrigramBloom::new(8192);
            tail_fp.insert_bytes(&uni_lower.as_bytes()[..mid]);
            let head_empty = TrigramBloom::new(8192);
            assert!(
                pack_rejects_boundary_pigeonhole(Some(&(tail_fp, head_empty)), uni_needle, true),
                "Unicode ILIKE midpoint FP on tail must be rejected by (2*n)/3 split"
            );

            let tail_empty = TrigramBloom::new(8192);
            let mut head_fp = TrigramBloom::new(8192);
            head_fp.insert_bytes(&uni_lower.as_bytes()[mid..]);
            assert!(
                pack_rejects_boundary_pigeonhole(Some(&(tail_empty, head_fp)), uni_needle, true),
                "Unicode ILIKE midpoint FP on head must be rejected by n/3 split"
            );
        }

        // 2. Exhaustive 0-FN check across ALL cuts `1..haystack.len()` for ASCII `5..=64` (LIKE & ILIKE).
        let master: Vec<u8> = (0..64)
            .map(|i| match i % 4 {
                0 => b'A' + (i as u8 % 20),
                1 => b'0' + (i as u8 % 10),
                2 => b'a' + (i as u8 % 20),
                _ => b'_',
            })
            .collect();
        #[cfg(miri)]
        let lens: &[usize] = &[5, 6, 7, 8, 9, 15, 32, 64];
        #[cfg(not(miri))]
        let lens_vec: Vec<usize> = (5..=64).collect();
        #[cfg(not(miri))]
        let lens: &[usize] = &lens_vec;

        for &len in lens {
            let needle = &master[..len];
            let lower_needle: Vec<u8> = needle.iter().map(u8::to_ascii_lowercase).collect();
            let mut haystack = Vec::with_capacity(64 + len + 64);
            haystack.extend_from_slice(&[b'x'; 64]);
            let match_start = haystack.len();
            haystack.extend_from_slice(needle);
            let match_end = haystack.len();
            haystack.extend_from_slice(&[b'y'; 64]);

            for cut in (match_start + 1)..match_end {
                let blooms = edge_bloom_for_cut(&haystack[..cut], &haystack[cut..]);
                assert!(
                    !pack_rejects_boundary_pigeonhole(Some(&blooms), needle, false),
                    "false negative on ASCII LIKE len={len} cut={cut}"
                );
                assert!(
                    !pack_rejects_boundary_pigeonhole(Some(&blooms), &lower_needle, true),
                    "false negative on ASCII ILIKE len={len} cut={cut}"
                );
            }
        }

        // 3. Exhaustive 0-FN check across ALL cuts (including mid-codepoint cuts) for `K`/`ſ` expansion.
        let ks_cases: &[(&[u8], &str)] = &[
            (b"abkde", "ab\u{212A}de"),
            (b"absde", "ab\u{017F}de"),
            (b"abkdef", "ab\u{212A}def"),
            (b"abksde", "ab\u{212A}\u{017F}de"),
            (b"abskdef", "ab\u{017F}\u{212A}def"),
            (b"abckdefg", "abc\u{212A}defg"),
            (b"abcdskfgh", "abcd\u{017F}\u{212A}fgh"),
            (
                b"k_mid_s_tail_k_end",
                "\u{212A}_mid_\u{017F}_tail_\u{212A}_end",
            ),
            (
                b"s_k_s_k_12345",
                "\u{017F}_\u{212A}_\u{017F}_\u{212A}_12345",
            ),
        ];
        for &(needle, hay_match) in ks_cases {
            let mut haystack = vec![b'p'; 64];
            let match_start = haystack.len();
            haystack.extend_from_slice(hay_match.as_bytes());
            let match_end = haystack.len();
            haystack.extend_from_slice(&[b'q'; 64]);

            for cut in (match_start + 1)..match_end {
                let blooms = edge_bloom_for_cut(&haystack[..cut], &haystack[cut..]);
                assert!(
                    !pack_rejects_boundary_pigeonhole(Some(&blooms), needle, true),
                    "false negative on k/s mid-codepoint cut={cut} needle={:?}",
                    String::from_utf8_lossy(needle)
                );
            }
        }

        // 4. Exhaustive 0-FN check across ALL cuts (including mid-codepoint cuts) for Unicode ILIKE.
        assert_eq!(snap_unicode_split("при", 3), None);
        let unicode_cases: &[(&str, &str)] = &[
            ("abc\u{0130}def", "abc\u{0130}def"),
            ("abc\u{0130}def", "ABCI\u{0307}DEF"),
            ("\u{0130}abcdef", "\u{0130}ABCDEF"),
            ("abci\u{0307}def", "abc\u{0130}def"),
            ("éaé", "ÉaÉ"),
            ("é\u{0130}é", "É\u{0130}É"),
            ("programación", "PROGRAMACIÓN"),
            ("PROGRAMACIÓN", "programación"),
            ("привет", "ПРИВЕТ"),
            ("ПРИВЕТ", "привет"),
            ("при", "ПРИ"),
            ("人工智能", "人工智能"),
            ("abkdfédef", "ab\u{212A}df\u{00C9}dEf"),
        ];
        for &(needle, hay_match) in unicode_cases {
            let mut haystack = vec![b'z'; 64];
            let match_start = haystack.len();
            haystack.extend_from_slice(hay_match.as_bytes());
            let match_end = haystack.len();
            haystack.extend_from_slice(&[b'w'; 64]);

            for cut in (match_start + 1)..match_end {
                let blooms = edge_bloom_for_cut(&haystack[..cut], &haystack[cut..]);
                assert!(
                    !pack_rejects_boundary_pigeonhole(Some(&blooms), needle.as_bytes(), true),
                    "false negative on Unicode ILIKE cut={cut} needle={needle:?} hay={hay_match:?}"
                );
            }
        }
    }

    #[test]
    fn long_needle_short_window_prefilter_selects_rare_window_and_preserves_exact_parity() {
        use crate::io::RangeReader;
        let common_prefix = b"common_prefix_in_every_frame_0123456789_0123456789_0123456789_01";
        assert_eq!(common_prefix.len(), 64);
        let rare_suffix = b"RARE_ZQXJ_9";
        assert_eq!(rare_suffix.len(), 11);
        let mut needle_75 = Vec::with_capacity(75);
        needle_75.extend_from_slice(common_prefix);
        needle_75.extend_from_slice(rare_suffix);
        assert_eq!(needle_75.len(), 75);

        let pack_id = [0xF4u8; 16];
        let mut builder = ChunkPackBuilder::new(
            pack_id,
            PackWriteOptions {
                target_frame_raw_bytes: 1024,
                codec: Codec::None,
                enable_trigram_skip: true,
                compress_toc_lz4: false,
                ..PackWriteOptions::default()
            },
        );

        let pad_frame = |tag: &str| -> Vec<u8> {
            let mut v = Vec::with_capacity(900);
            v.extend_from_slice(common_prefix);
            v.extend_from_slice(tag.as_bytes());
            while v.len() < 900 {
                v.push(b'_');
                v.extend_from_slice(common_prefix);
            }
            v
        };

        // Frame 0: single-chunk full hit + filler so it occupies its own frame group.
        let mut c_single_hit = pad_frame("SINGLE_HIT_");
        c_single_hit.extend_from_slice(&needle_75);
        c_single_hit.extend_from_slice(b"_END");
        let cid_single_hit = builder.intern_chunk(&c_single_hit).unwrap();

        // Frame 1: single-chunk false positive (has rare_suffix, lacks full common_prefix).
        let mut c_single_fp = pad_frame("SINGLE_FP_");
        c_single_fp.extend_from_slice(b"different_prefix_");
        c_single_fp.extend_from_slice(rare_suffix);
        let cid_single_fp = builder.intern_chunk(&c_single_fp).unwrap();

        // Frame 2..3: 2-chunk boundary hit (split inside needle_75 across chunks).
        let mut c_m2_l = pad_frame("M2_HIT_L_");
        c_m2_l.extend_from_slice(&needle_75[..68]); // crosses prefix + start of rare_suffix
        let mut c_m2_r = needle_75[68..].to_vec();
        c_m2_r.extend_from_slice(&pad_frame("M2_HIT_R_"));
        let cid_m2_l = builder.intern_chunk(&c_m2_l).unwrap();
        let cid_m2_r = builder.intern_chunk(&c_m2_r).unwrap();

        // Frame 4..5: 2-chunk false positive (rare_suffix across boundary, missing common_prefix).
        let mut c_fp2_l = pad_frame("FP2_L_");
        c_fp2_l.extend_from_slice(b"other_prefix_");
        c_fp2_l.extend_from_slice(&rare_suffix[..5]);
        let mut c_fp2_r = rare_suffix[5..].to_vec();
        c_fp2_r.extend_from_slice(&pad_frame("FP2_R_"));
        let cid_fp2_l = builder.intern_chunk(&c_fp2_l).unwrap();
        let cid_fp2_r = builder.intern_chunk(&c_fp2_r).unwrap();

        // 3-chunk hit with normal (>= 64 B) middle chunk.
        let mut c_m3_norm_0 = pad_frame("M3_NORM_0_");
        c_m3_norm_0.extend_from_slice(&needle_75[..5]);
        let c_m3_norm_1 = needle_75[5..70].to_vec(); // 65 B >= 64 B
        let mut c_m3_norm_2 = needle_75[70..].to_vec();
        c_m3_norm_2.extend_from_slice(&pad_frame("M3_NORM_2_"));
        let cid_m3_norm_0 = builder.intern_chunk(&c_m3_norm_0).unwrap();
        let cid_m3_norm_1 = builder.intern_chunk(&c_m3_norm_1).unwrap();
        let cid_m3_norm_2 = builder.intern_chunk(&c_m3_norm_2).unwrap();

        // 3-chunk hit with tiny 16 B middle chunk spanning across rare_suffix (`row_has_tiny_interior_chunk`).
        let mut c_m3_tiny_0 = pad_frame("M3_TINY_0_");
        c_m3_tiny_0.extend_from_slice(&needle_75[..56]);
        let c_m3_tiny_1 = needle_75[56..72].to_vec(); // 16 B tiny middle chunk!
        assert_eq!(c_m3_tiny_1.len(), 16);
        let mut c_m3_tiny_2 = needle_75[72..].to_vec();
        c_m3_tiny_2.extend_from_slice(&pad_frame("M3_TINY_2_"));
        let cid_m3_tiny_0 = builder.intern_chunk(&c_m3_tiny_0).unwrap();
        let cid_m3_tiny_1 = builder.intern_chunk(&c_m3_tiny_1).unwrap();
        let cid_m3_tiny_2 = builder.intern_chunk(&c_m3_tiny_2).unwrap();

        // Multi-frame miss chunks (contain common_prefix, no rare_suffix).
        let cid_miss_a = builder.intern_chunk(&pad_frame("MISS_A_")).unwrap();
        let cid_miss_b = builder.intern_chunk(&pad_frame("MISS_B_")).unwrap();
        let cid_miss_c = builder.intern_chunk(&pad_frame("MISS_C_")).unwrap();

        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();

        let local_reader = Arc::new(SliceReader::new(pack_bytes.clone()));
        assert!(local_reader.supports_parallel_local_reads());
        let local_pack = ChunkPackReader::open(local_reader).unwrap();
        assert!(local_pack.supports_parallel_local_reads());
        assert!(local_pack.toc().frames.len() >= 6);

        let s3_reader = Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes,
            SimulatedS3Config::default(),
        ));
        assert!(!s3_reader.supports_parallel_local_reads());
        let s3_pack = ChunkPackReader::open(s3_reader).unwrap();
        assert!(!s3_pack.supports_parallel_local_reads());

        // Verify rare suffix window is selected over common prefix window!
        let selected = select_best_short_window(&local_pack, &needle_75, false)
            .unwrap()
            .expect("must select a short window");
        assert!(
            selected
                .windows(rare_suffix.len())
                .any(|w| w == rare_suffix),
            "expected rare suffix window to be selected, got {:?}",
            String::from_utf8_lossy(selected)
        );

        let rows = vec![
            PayloadRefRow::Chunks(vec![(0, cid_single_hit)]), // 0: hit
            PayloadRefRow::Chunks(vec![(0, cid_single_fp)]),  // 1: FP (suffix only)
            PayloadRefRow::Chunks(vec![(0, cid_m2_l), (0, cid_m2_r)]), // 2: 2-chunk hit
            PayloadRefRow::Chunks(vec![(0, cid_fp2_l), (0, cid_fp2_r)]), // 3: 2-chunk FP
            PayloadRefRow::Chunks(vec![
                (0, cid_m3_norm_0),
                (0, cid_m3_norm_1),
                (0, cid_m3_norm_2),
            ]), // 4: 3-chunk hit
            PayloadRefRow::Chunks(vec![
                (0, cid_m3_tiny_0),
                (0, cid_m3_tiny_1),
                (0, cid_m3_tiny_2),
            ]), // 5: 3-chunk tiny-mid hit
            PayloadRefRow::Chunks(vec![(0, cid_single_hit), (0, cid_miss_a)]), // 6: 2-chunk interior hit
            PayloadRefRow::Chunks(vec![(0, cid_single_fp), (0, cid_miss_a)]), // 7: 2-chunk interior FP
            PayloadRefRow::Chunks(vec![(0, cid_miss_a), (0, cid_miss_b), (0, cid_miss_c)]), // 8: 3-chunk miss
            PayloadRefRow::Chunks(vec![(1, 0), (1, 1)]), // 9: other pack (0 refs in pack 0)
        ];
        let expected_hits = vec![0usize, 2, 4, 5, 6];
        let expected_retained_cids: HashSet<u32> = [
            cid_single_hit,
            cid_m2_l,
            cid_m2_r,
            cid_m3_norm_0,
            cid_m3_norm_1,
            cid_m3_norm_2,
            cid_m3_tiny_0,
            cid_m3_tiny_1,
            cid_m3_tiny_2,
            cid_miss_a,
        ]
        .into_iter()
        .collect();

        let mut encoded = Vec::new();
        crate::payload::encode_payload_refs(&rows, &mut encoded).unwrap();
        let flat = Arc::new(
            crate::payload::decode_payload_refs_flat(&encoded, rows.len(), 1024 * 1024).unwrap(),
        );
        let active_rows = Arc::new((0..rows.len()).collect::<Vec<_>>());
        let mb_refs = vec![Arc::clone(&flat)];
        let mb_chunk_rows = vec![Arc::clone(&active_rows)];

        for &ci in &[false, true] {
            for threads in [1usize, 4] {
                let bm_s3 = search_pack_rows_impl(
                    &s3_pack, &rows, None, 0, &needle_75, ci, threads, None, None,
                )
                .unwrap();
                assert_eq!(bm_s3.iter_ones().collect::<Vec<_>>(), expected_hits);

                let ret_rows = RetainedPackChunks::new(1024 * 1024);
                let bm_local_rows = search_pack_rows_impl(
                    &local_pack,
                    &rows,
                    None,
                    0,
                    &needle_75,
                    ci,
                    threads,
                    Some((pack_id, &ret_rows)),
                    None,
                )
                .unwrap();
                assert_eq!(bm_local_rows.iter_ones().collect::<Vec<_>>(), expected_hits);
                let retained_row_cids: HashSet<u32> = ret_rows
                    .into_map()
                    .into_keys()
                    .map(|(_, cid)| cid)
                    .collect();
                assert_eq!(
                    retained_row_cids, expected_retained_cids,
                    "RetainedPackChunks must retain ONLY verified full hits (rows, ci={ci}, threads={threads})"
                );

                let ret_flat = RetainedPackChunks::new(1024 * 1024);
                let bms_local_flat = search_pack_rows_flat_multi_chunk_rows_with_threads(
                    &local_pack,
                    &mb_refs,
                    &mb_chunk_rows,
                    0,
                    &needle_75,
                    ci,
                    threads,
                    Some((pack_id, &ret_flat)),
                    None,
                )
                .unwrap();
                assert_eq!(
                    bms_local_flat[0].iter_ones().collect::<Vec<_>>(),
                    expected_hits
                );
                let retained_flat_cids: HashSet<u32> = ret_flat
                    .into_map()
                    .into_keys()
                    .map(|(_, cid)| cid)
                    .collect();
                assert_eq!(
                    retained_flat_cids, expected_retained_cids,
                    "RetainedPackChunks must retain ONLY verified full hits (flat, ci={ci}, threads={threads})"
                );
            }
        }

        // Soundness regression: `"é" + "x".repeat(70) + "i"` (73 B) must match `"É" + "X".repeat(70) + "İ"`,
        // and `split_short_needle_windows` must trim trailing `'i'` on pure-ASCII sub-windows.
        let i_dot_needle = format!("é{}i", "x".repeat(70));
        assert!(i_dot_needle.len() > MAX_EDGE_NEEDLE_LEN);
        for w in split_short_needle_windows(i_dot_needle.as_bytes(), true) {
            if w.is_ascii() {
                assert!(
                    !matches!(w.last(), Some(b'i' | b'I')),
                    "pure-ASCII sub-window {:?} must not end in 'i'/'I'",
                    String::from_utf8_lossy(w)
                );
            }
        }

        let i_dot_hay = format!("É{}İ", "X".repeat(70));
        let mut b2 = ChunkPackBuilder::new(
            [0xF5u8; 16],
            PackWriteOptions {
                codec: Codec::None,
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );
        let mut single_idot = vec![b'p'; 260];
        single_idot.extend_from_slice(i_dot_hay.as_bytes());
        single_idot.extend_from_slice(&[b'q'; 260]);
        let cid_idot_single = b2.intern_chunk(&single_idot).unwrap();

        let split_at = i_dot_hay.len() / 2;
        let mut m2_idot_l = vec![b'p'; 260];
        m2_idot_l.extend_from_slice(&i_dot_hay.as_bytes()[..split_at]);
        let mut m2_idot_r = i_dot_hay.as_bytes()[split_at..].to_vec();
        m2_idot_r.extend_from_slice(&[b'q'; 260]);
        let cid_idot_m2_l = b2.intern_chunk(&m2_idot_l).unwrap();
        let cid_idot_m2_r = b2.intern_chunk(&m2_idot_r).unwrap();

        let mut miss_idot = vec![b'p'; 260];
        miss_idot.extend_from_slice(format!("é{}y", "x".repeat(70)).as_bytes());
        let cid_idot_miss = b2.intern_chunk(&miss_idot).unwrap();

        let mut b2_bytes = Vec::new();
        b2.finish(&mut b2_bytes).unwrap();
        let pack_idot = ChunkPackReader::open(Arc::new(SliceReader::new(b2_bytes))).unwrap();
        assert!(pack_idot.supports_parallel_local_reads());

        let rows_idot = vec![
            PayloadRefRow::Chunks(vec![(0, cid_idot_single)]),
            PayloadRefRow::Chunks(vec![(0, cid_idot_m2_l), (0, cid_idot_m2_r)]),
            PayloadRefRow::Chunks(vec![(0, cid_idot_miss)]),
        ];
        let mut enc2 = Vec::new();
        crate::payload::encode_payload_refs(&rows_idot, &mut enc2).unwrap();
        let flat2 = Arc::new(
            crate::payload::decode_payload_refs_flat(&enc2, rows_idot.len(), 1024 * 1024).unwrap(),
        );
        let active2 = Arc::new((0..rows_idot.len()).collect::<Vec<_>>());

        for threads in [1usize, 4] {
            let bm_rows = search_pack_rows_impl(
                &pack_idot,
                &rows_idot,
                None,
                0,
                i_dot_needle.as_bytes(),
                true,
                threads,
                None,
                None,
            )
            .unwrap();
            assert_eq!(bm_rows.iter_ones().collect::<Vec<_>>(), vec![0, 1]);

            let bms_flat = search_pack_rows_flat_multi_chunk_rows_with_threads(
                &pack_idot,
                &[Arc::clone(&flat2)],
                &[Arc::clone(&active2)],
                0,
                i_dot_needle.as_bytes(),
                true,
                threads,
                None,
                None,
            )
            .unwrap();
            assert_eq!(bms_flat[0].iter_ones().collect::<Vec<_>>(), vec![0, 1]);
        }
    }

    #[test]
    fn needle_trigram_probes_store_canonical_24bit_keys() {
        const KEY_MASK: u32 = 1 << 24;

        // 1. ASCII (exact & case-insensitive) stores canonical 24-bit keys, not hashes.
        let ascii_exact = extract_needle_trigram_probes(b"AbCd", false);
        assert_eq!(
            ascii_exact.exact,
            vec![
                trigram_key_u24(b'a', b'b', b'c'),
                trigram_key_u24(b'b', b'c', b'd'),
            ]
        );
        assert!(ascii_exact.disjunctive.is_empty());

        let ascii_ci = extract_needle_trigram_probes(b"AbCd", true);
        assert_eq!(ascii_ci, ascii_exact);

        // Privacy-safe Debug hides raw 24-bit keys on both TrigramAlt and NeedleTrigramProbes.
        let dbg_probes = format!("{ascii_exact:?}");
        assert!(dbg_probes.contains("exact_len: 2"));
        assert!(dbg_probes.contains("disjunctive_len: 0"));
        let abc_key = trigram_key_u24(b'a', b'b', b'c');
        assert!(!dbg_probes.contains(&abc_key.to_string()));
        let alt_single = TrigramAlt::from_single(abc_key);
        let dbg_alt = format!("{alt_single:?}");
        assert!(dbg_alt.contains("len: 1"));
        assert!(!dbg_alt.contains(&abc_key.to_string()));

        // 2. CJK, accented Spanish, Cyrillic, and Greek (`Σ`/`σ`/`ς`) all produce keys `< 1 << 24`.
        for &(needle, expect_disjunctive) in &[
            ("AbCdef", false),
            ("人工智能", false),
            ("programación", true),
            ("привет", true),
            ("Σοφία", true),
            ("σοφία", true),
            ("ςοφία", true),
            ("Σσς", true),
        ] {
            let probes = extract_ilike_trigram_probes(needle.as_bytes());
            assert!(
                !probes.is_empty(),
                "expected non-empty probes for {needle:?}"
            );
            if expect_disjunctive {
                assert!(
                    !probes.disjunctive.is_empty(),
                    "expected disjunctive probes for {needle:?}"
                );
            } else {
                assert!(
                    probes.disjunctive.is_empty(),
                    "expected only exact probes for {needle:?}"
                );
            }
            for &k in &probes.exact {
                assert!(k < KEY_MASK, "exact key {k:#x} >= 2^24 for {needle:?}");
            }
            for alt in &probes.disjunctive {
                assert!(!alt.as_slice().is_empty());
                for &k in alt.as_slice() {
                    assert!(
                        k < KEY_MASK,
                        "disjunctive key {k:#x} >= 2^24 for {needle:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn all_five_modes_exact_search_parity() {
        let mut payloads: Vec<Vec<u8>> = Vec::new();
        for i in 0..48usize {
            payloads.push(
                format!("indexed_filler_row_{i:03}_alpha_beta_gamma_0123456789").into_bytes(),
            );
        }
        let idx_ascii = payloads.len();
        payloads.push(b"prefix ascii_MixedCase_Needle_XYZ suffix".to_vec());
        let idx_cjk = payloads.len();
        payloads.push("前导 人工智能大模型评测 后缀".as_bytes().to_vec());
        let idx_es = payloads.len();
        payloads.push("texto de PROGRAMACIÓN en español".as_bytes().to_vec());
        let idx_ru = payloads.len();
        payloads.push("фраза ПРИВЕТ мир и тесты".as_bytes().to_vec());
        let idx_el = payloads.len();
        payloads.push(
            "ελληνικά Σοφία και σοφία και ςοφία τέλος"
                .as_bytes()
                .to_vec(),
        );
        let long_needle_hit =
            b"LONG_NEEDLE_68_BYTES_0123456789_ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghij";
        let idx_long = payloads.len();
        let mut long_chunk = b"head_marker_".to_vec();
        long_chunk.extend_from_slice(long_needle_hit);
        long_chunk.extend_from_slice(b"_tail_marker");
        payloads.push(long_chunk);
        // Multi-chunk boundary split for duplicate cid (`row = [dup, dup]`):
        let idx_dup = payloads.len();
        payloads.push(b"RIGHT_OK!_unique_middle_payload_chunk_padding_BND_LEFT_".to_vec());
        // Cross-boundary Greek sigma:
        let idx_el_l = payloads.len();
        payloads.push("boundary_greek_Σ".as_bytes().to_vec());
        let idx_el_r = payloads.len();
        payloads.push("οφία_boundary_end".as_bytes().to_vec());
        // Unindexed bypass chunk:
        let bypass_payload =
            b"BYPASS_ONLY_TOKEN_777 and bypass ascii_MixedCase_Needle_XYZ marker".to_vec();

        let long_needle_lower = long_needle_hit.to_ascii_lowercase();
        let queries: Vec<(&[u8], bool)> = vec![
            (b"ascii_MixedCase_Needle_XYZ", false),
            (b"ascii_mixedcase_needle_xyz", true),
            ("人工智能".as_bytes(), false),
            ("人工智能".as_bytes(), true),
            ("programación".as_bytes(), true),
            ("PROGRAMACIÓN".as_bytes(), false),
            ("привет".as_bytes(), true),
            ("Σοφία".as_bytes(), true),
            ("σοφία".as_bytes(), true),
            ("ςοφία".as_bytes(), true),
            (long_needle_hit, false),
            (&long_needle_lower, true),
            (b"BND_LEFT_RIGHT_OK!", false),
            (b"BYPASS_ONLY_TOKEN_777", false),
            (b"TOTALLY_ABSENT_SHORT_99", false),
            ("不存在的词组".as_bytes(), true),
            (
                b"TOTALLY_ABSENT_LONG_NEEDLE_OVER_64_BYTES_0123456789_ABCDEFGHIJKLMNOPQR",
                true,
            ),
        ];

        for (label, granularity, cap) in [
            ("frame", PackPostingGranularity::Frame, None),
            ("frame64", PackPostingGranularity::Frame, Some(64 * 1024)),
            ("block16", PackPostingGranularity::Block16, None),
            ("hybrid", PackPostingGranularity::Hybrid, None),
            ("chunk", PackPostingGranularity::Chunk, None),
        ] {
            let mut pb = ChunkPackBuilder::new(
                [0xC1u8; 16],
                PackWriteOptions {
                    codec: test_codec(),
                    zstd_level: 1,
                    target_frame_raw_bytes: 96,
                    enable_trigram_skip: true,
                    posting_granularity: granularity,
                    max_frame_raw_bytes_cap: cap,
                    write_threads: 1,
                    ..PackWriteOptions::default()
                },
            );
            let mut cids = Vec::with_capacity(payloads.len());
            for p in &payloads {
                cids.push(pb.intern_chunk(p).unwrap());
            }
            let bypass_cid = pb.append_raw_bypass(&bypass_payload).unwrap();

            let mut rows_meta: Vec<(Vec<u32>, Vec<u8>)> = Vec::new();
            for (i, p) in payloads.iter().enumerate() {
                rows_meta.push((vec![cids[i]], p.clone()));
            }
            rows_meta.push((vec![bypass_cid], bypass_payload.clone()));
            // Duplicate-cid multi-chunk row (tests B2 `k = cids.len() == 2`):
            let mut dup_buf = payloads[idx_dup].clone();
            dup_buf.extend_from_slice(&payloads[idx_dup]);
            rows_meta.push((vec![cids[idx_dup], cids[idx_dup]], dup_buf));
            // Boundary Greek cross-chunk row:
            let mut el_buf = payloads[idx_el_l].clone();
            el_buf.extend_from_slice(&payloads[idx_el_r]);
            rows_meta.push((vec![cids[idx_el_l], cids[idx_el_r]], el_buf));
            let _ = (idx_ascii, idx_cjk, idx_es, idx_ru, idx_el, idx_long);

            let rows: Vec<PayloadRefRow> = rows_meta
                .iter()
                .map(|(rc, _)| PayloadRefRow::Chunks(rc.iter().map(|&cid| (0u16, cid)).collect()))
                .collect();

            let mut pack_bytes = Vec::new();
            pb.finish(&mut pack_bytes).unwrap();

            let local_pack =
                ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
            let s3 = Arc::new(
                SimulatedS3Reader::from_bytes(pack_bytes, SimulatedS3Config::default())
                    .with_remote_hint(true),
            );
            let remote_pack = ChunkPackReader::open(s3).unwrap();

            assert_eq!(
                local_pack.read_posting_meta().unwrap().unwrap().granularity,
                granularity,
                "{label}: granularity mismatch"
            );

            for &(needle, ilike) in &queries {
                let mut matcher = NeedleMatcher::new(needle, ilike);
                let mut expected = Vec::new();
                for (ri, (_, full)) in rows_meta.iter().enumerate() {
                    if matcher.matches(full) {
                        expected.push(ri);
                    }
                }
                for (io_kind, pack) in [("local", &local_pack), ("remote", &remote_pack)] {
                    let got = search_pack_rows(pack, &rows, 0, needle, ilike)
                        .unwrap()
                        .iter_ones()
                        .collect::<Vec<_>>();
                    assert_eq!(
                        got,
                        expected,
                        "{label}/{io_kind}: mismatch for needle={:?} ilike={ilike}",
                        String::from_utf8_lossy(needle)
                    );
                }
            }
        }
    }

    #[test]
    fn s3_cold_miss_zero_extra_gets_and_long_needle_max_two_waves() {
        let long_needle = b"UNIQUE_S3_WAVE_CHECK_LONG_NEEDLE_72_BYTES_0123456789_ALPHA_BETA_GAMMA";
        let mut pb = ChunkPackBuilder::new(
            [0x53u8; 16],
            PackWriteOptions {
                codec: Codec::None,
                zstd_level: 0,
                target_frame_raw_bytes: 16 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Chunk,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        let mut cids = Vec::new();
        for i in 0..64u32 {
            let mut doc = format!("doc_{i:04}_prefix_alpha_beta_gamma_").into_bytes();
            while doc.len() < 8_192 {
                doc.extend_from_slice(
                    format!("w{:04}_{:04}_", i.wrapping_mul(17) % 1000, doc.len() % 97).as_bytes(),
                );
            }
            if i == 29 {
                doc.extend_from_slice(long_needle);
            }
            cids.push(pb.intern_chunk(&doc).unwrap());
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let ref_pack =
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        let ps = *ref_pack.postscript();
        // Tight tail hint covers TOC + EdgeTable + TS03 + Postscript, leaving PB02 & frames cold.
        let tight_tail_hint = ps.toc_stored_len + ps.edge_table_len + ps.trigram_len + 128;

        let rows: Vec<PayloadRefRow> = cids
            .iter()
            .map(|&cid| PayloadRefRow::Chunks(vec![(0u16, cid)]))
            .collect();

        let direct_cfg = SimulatedS3Config::default().with_direct_mode(0);
        let s3 =
            Arc::new(SimulatedS3Reader::from_bytes(pack_bytes, direct_cfg).with_remote_hint(true));
        let pack = ChunkPackReader::open_with_tail_hint(s3.clone(), Some(tight_tail_hint)).unwrap();

        // 1. Cold miss on absent short & absent long needles: pack_bloom rejects -> 0 bucket GETs, 0 frame GETs.
        s3.reset_counters();
        let miss_short =
            search_pack_rows(&pack, &rows, 0, b"ZXQ_COLD_MISS_SENTINEL_991", false).unwrap();
        assert_eq!(miss_short.count_ones(), 0);
        let miss_long = search_pack_rows(
            &pack,
            &rows,
            0,
            b"ZXQ_COLD_MISS_LONG_NEEDLE_72_BYTES_0123456789_NEVER_PRESENT_IN_ANY_CHUNK",
            true,
        )
        .unwrap();
        assert_eq!(miss_long.count_ones(), 0);
        let miss_counters = s3.counters();
        assert_eq!(
            miss_counters.gets, 0,
            "cold miss rejected by pack_bloom must issue 0 S3 GETs (saw {miss_counters:?})"
        );
        assert_eq!(miss_counters.waves, 0);

        // 2. Long needle (> 64 B) single-chunk hit on fresh reader: <= 2 S3 waves.
        let pack_hit =
            ChunkPackReader::open_with_tail_hint(s3.clone(), Some(tight_tail_hint)).unwrap();
        s3.reset_counters();
        let hit = search_pack_rows(&pack_hit, &rows, 0, long_needle, false).unwrap();
        assert_eq!(hit.iter_ones().collect::<Vec<_>>(), vec![29]);
        let hit_counters = s3.counters();
        assert!(
            hit_counters.waves <= 2 && hit_counters.gets >= 1,
            "long needle hit must finish in 1..=2 S3 waves, got {} ({hit_counters:?})",
            hit_counters.waves
        );
    }

    #[test]
    fn block16_mixed_indexed_and_unindexed_no_duplicate_cids_and_empty_intersection_soundness() {
        let mut pb = ChunkPackBuilder::new(
            [0xB6u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                zstd_level: 1,
                target_frame_raw_bytes: 128,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Block16,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );

        let mut cids = Vec::new();
        for i in 0..12u32 {
            cids.push(
                pb.intern_chunk(
                    format!("blk0_idx_{i:02}_common_probe_alpha_beta_gamma_tail").as_bytes(),
                )
                .unwrap(),
            );
        }
        for i in 0..4u32 {
            cids.push(
                pb.append_raw_bypass(
                    format!("blk0_bypass_{i:02}_common_probe_alpha_BYPASS_ONLY_B16").as_bytes(),
                )
                .unwrap(),
            );
        }
        for i in 0..3u32 {
            cids.push(
                pb.intern_chunk(
                    format!("blk1_idx_{i:02}_common_probe_alpha_beta_gamma_tail").as_bytes(),
                )
                .unwrap(),
            );
        }
        cids.push(
            pb.append_raw_bypass(b"blk1_bypass_final_BYPASS_ONLY_B16_marker")
                .unwrap(),
        );

        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
        assert_eq!(
            pack.read_posting_meta().unwrap().unwrap().granularity,
            PackPostingGranularity::Block16
        );
        assert!(!pack.unindexed_frame_ids().unwrap().is_empty());

        let mut all_cids_sorted = cids.clone();
        all_cids_sorted.sort_unstable();
        let cand_common =
            filter_candidates_by_trigram(&pack, &all_cids_sorted, b"common_probe_alpha", false)
                .unwrap();
        for w in cand_common.windows(2) {
            assert!(
                w[0] < w[1],
                "filter_candidates_by_trigram produced unsorted or duplicate cid: {cand_common:?}"
            );
        }
        for cid in 12..16u32 {
            assert_eq!(cand_common.iter().filter(|&&c| c == cid).count(), 1);
        }

        // Absent in all indexed chunks -> PostingIntersection::Empty, yet unindexed cids 12..16, 19 survive.
        let cand_bypass =
            filter_candidates_by_trigram(&pack, &all_cids_sorted, b"BYPASS_ONLY_B16", false)
                .unwrap();
        for w in cand_bypass.windows(2) {
            assert!(w[0] < w[1]);
        }
        for cid in [12u32, 13, 14, 15, 19] {
            assert!(
                cand_bypass.contains(&cid),
                "Empty intersection must still preserve unindexed cid {cid}"
            );
        }

        let rows: Vec<PayloadRefRow> = cids
            .iter()
            .map(|&cid| PayloadRefRow::Chunks(vec![(0u16, cid)]))
            .collect();
        let hit_bypass = search_pack_rows(&pack, &rows, 0, b"BYPASS_ONLY_B16", false)
            .unwrap()
            .iter_ones()
            .collect::<Vec<_>>();
        assert_eq!(hit_bypass, vec![12, 13, 14, 15, 19]);
    }

    #[test]
    fn church_slavonic_ilike_fold_parity_with_pb02_and_simd_anchor() {
        let pairs: [(char, char, char); 9] = [
            ('\u{1C80}', '\u{0432}', '\u{0412}'), // ᲀ -> в / В
            ('\u{1C81}', '\u{0434}', '\u{0414}'), // ᲁ -> д / Д
            ('\u{1C82}', '\u{043E}', '\u{041E}'), // ᲂ -> о / О
            ('\u{1C83}', '\u{0441}', '\u{0421}'), // ᲃ -> с / С
            ('\u{1C84}', '\u{0442}', '\u{0422}'), // ᲄ -> т / Т
            ('\u{1C85}', '\u{0442}', '\u{0422}'), // ᲅ -> т / Т
            ('\u{1C86}', '\u{044A}', '\u{042A}'), // ᲆ -> ъ / Ъ
            ('\u{1C87}', '\u{0463}', '\u{0462}'), // ᲇ -> ѣ / Ѣ
            ('\u{1C88}', '\u{A64B}', '\u{A64A}'), // ᲈ -> ꙋ / Ꙋ
        ];

        assert!(!contains_kelvin_or_long_s(b"pure ascii payload"));
        let mut folded = Vec::new();
        for &(archaic, lower, upper) in &pairs {
            let mut s = String::new();
            s.push(archaic);
            assert!(contains_kelvin_or_long_s(s.as_bytes()));
            ascii_lowercase_fold_ks_into(s.as_bytes(), &mut folded);
            assert_eq!(
                folded,
                lower.to_string().as_bytes(),
                "folded mismatch for U+{:04X}",
                archaic as u32
            );
            assert_eq!(fold_ilike_char(archaic), lower);

            // SIMD 2-byte mask must return None for all 14 2-byte Cyrillic targets so SIMD
            // never misses 3-byte U+1C80..=U+1C87 in haystacks.
            assert!(two_byte_case_simd_mask(lower).is_none());
            assert!(two_byte_case_simd_mask(upper).is_none());
        }

        // Verify PB02 + SIMD anchor + search_pack_rows + multi-mb flat search on U+1C80..=U+1C88.
        let make_pad = |seed: u64| -> Vec<u8> {
            let mut v = Vec::with_capacity(2048);
            let mut x = seed;
            for _ in 0..2048 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                v.push(b'q' + ((x >> 24) as u8 % 4));
            }
            v
        };

        let payloads: Vec<Vec<u8>> = vec![
            [make_pad(1), "при\u{1C80}е\u{1C84} мир".as_bytes().to_vec()].concat(),
            [make_pad(2), "ПРИВЕТ ВСЕМ".as_bytes().to_vec()].concat(),
            [
                make_pad(3),
                "а\u{1C81}\u{1C82}\u{1C83}\u{1C85}\u{1C86}\u{1C87}\u{1C88}я"
                    .as_bytes()
                    .to_vec(),
            ]
            .concat(),
            [make_pad(4), "АД О С Т Ъ Ѣ ꙊЯ".as_bytes().to_vec()].concat(),
            [make_pad(5), "ад о с т ъ ѣ ꙋя".as_bytes().to_vec()].concat(),
            make_pad(6),
        ];

        for &gran in &[PackPostingGranularity::Chunk, PackPostingGranularity::Frame] {
            let mut builder = ChunkPackBuilder::new(
                [0xA5u8; 16],
                PackWriteOptions {
                    target_frame_raw_bytes: 4096,
                    codec: Codec::None,
                    zstd_level: 1,
                    enable_trigram_skip: true,
                    posting_granularity: gran,
                    compress_toc_lz4: false,
                    write_threads: 1,
                    ..PackWriteOptions::default()
                },
            );
            builder.enable_boundary_tracking();
            let cids: Vec<u32> = payloads
                .iter()
                .map(|p| builder.intern_chunk(p).unwrap())
                .collect();
            let mut pack_bytes = Vec::new();
            builder.finish(&mut pack_bytes).unwrap();
            let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();

            let rows: Vec<PayloadRefRow> = cids
                .iter()
                .map(|&c| PayloadRefRow::Chunks(vec![(0, c)]))
                .collect();
            let mut enc = Vec::new();
            crate::payload::encode_payload_refs(&rows, &mut enc).unwrap();
            let flat = Arc::new(
                crate::payload::decode_payload_refs_flat(&enc, rows.len(), 64 * 1024).unwrap(),
            );
            let active = Arc::new((0..rows.len()).collect::<Vec<_>>());

            let needles: Vec<String> = [
                "привет".to_owned(),
                "ПРИВЕТ".to_owned(),
                "при\u{1C80}е\u{1C84}".to_owned(),
                "\u{1C80}е\u{1C84}".to_owned(),
                "вет".to_owned(),
                "ВЕТ".to_owned(),
            ]
            .into_iter()
            .chain(
                pairs
                    .iter()
                    .flat_map(|&(a, l, u)| [a.to_string(), l.to_string(), u.to_string()]),
            )
            .collect();

            for needle in &needles {
                let mut uni_n = String::new();
                unicode_lowercase_context_free_into(needle, &mut uni_n);
                let expected: Vec<usize> = payloads
                    .iter()
                    .enumerate()
                    .filter_map(|(i, hay)| {
                        let s = std::str::from_utf8(hay).unwrap();
                        let mut uni_h = String::new();
                        unicode_lowercase_context_free_into(s, &mut uni_h);
                        uni_h.contains(&uni_n).then_some(i)
                    })
                    .collect();
                assert!(
                    !expected.is_empty(),
                    "expected non-empty hit for {needle:?}"
                );

                let bm_rows = search_pack_rows(&pack, &rows, 0, needle.as_bytes(), true).unwrap();
                let bm_flat = search_pack_rows_flat_multi_chunk_rows_with_threads(
                    &pack,
                    std::slice::from_ref(&flat),
                    std::slice::from_ref(&active),
                    0,
                    needle.as_bytes(),
                    true,
                    2,
                    None,
                    None,
                )
                .unwrap();
                assert_eq!(
                    bm_rows.iter_ones().collect::<Vec<_>>(),
                    expected,
                    "gran={gran:?} rows mismatch for {needle:?}"
                );
                assert_eq!(
                    bm_flat[0].iter_ones().collect::<Vec<_>>(),
                    expected,
                    "gran={gran:?} flat mismatch for {needle:?}"
                );
            }
        }
    }

    #[test]
    fn boundary_pair_filter_prunes_non_matching_pairs_and_preserves_all_hits_all_modes() {
        let make_pad = |seed: u64, base: u8, len: usize| -> Vec<u8> {
            let mut v = Vec::with_capacity(len);
            let mut x = seed;
            for _ in 0..len {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                v.push(base + ((x >> 24) as u8 % 4));
            }
            v
        };

        // Long distractor padding so chunks are >= 256 B and span many frames/blocks.
        let mut chunks_data: Vec<Vec<u8>> = Vec::new();
        let mut add_pair = |left_tail: &[u8], right_head: &[u8], seed: u64| -> (usize, usize) {
            let mut l = make_pad(seed, b'a', 512);
            l.extend_from_slice(left_tail);
            let mut r = right_head.to_vec();
            r.extend_from_slice(&make_pad(seed ^ 0x9E37, b'f', 512));
            let li = chunks_data.len();
            chunks_data.push(l);
            let ri = chunks_data.len();
            chunks_data.push(r);
            (li, ri)
        };

        // 0: ASCII boundary hit ("BoundaryNeedleXY")
        let p_ascii = add_pair(b"Boundary", b"NeedleXY", 10);
        // 1: CJK boundary hit ("人工智能边界词")
        let p_cjk = add_pair("人工智能".as_bytes(), "边界词".as_bytes(), 20);
        // 2: Spanish accented boundary hit ("programación_exacta")
        let p_es = add_pair("programac".as_bytes(), "ión_exacta".as_bytes(), 30);
        // 3: Cyrillic + Church Slavonic boundary hit ("при" | "ᲀеᲄ")
        let p_cyr_archaic = add_pair("при".as_bytes(), "\u{1C80}е\u{1C84}".as_bytes(), 40);
        // 4: Cyrillic standard boundary hit ("пр" | "ивет")
        let p_cyr_mid = add_pair("пр".as_bytes(), "ивет".as_bytes(), 50);
        // 5: Long needle (> 64 B) boundary hit to exercise prefilter_long_multi_rows_with_short_window
        let long_left = "LONG_PREFILTER_BOUNDARY_PREFIX_0123456789_".as_bytes();
        let long_right = "SUFFIX_9876543210_LONG_PREFILTER_BOUNDARY_TAIL".as_bytes();
        let p_long = add_pair(long_left, long_right, 60);

        // Many distractor pairs (disjoint bytes 'm'..'p' and 'u'..'x') that MUST be pruned by PB02.
        let mut distractors = Vec::new();
        for d in 0..40u64 {
            distractors.push(add_pair(
                &make_pad(1000 + d, b'm', 16),
                &make_pad(2000 + d, b'u', 16),
                3000 + d,
            ));
        }

        // Unindexed small pair (< 256 B chunks? No, put tiny chunks into a dedicated unindexed frame
        // by exceeding target_frame_raw_bytes and using tiny chunks or checking unindexed_frames).
        // Also add a mid-pack unindexed-style check via normal multi-frame layout.
        let unindexed_left = b"UNIDX_Boundary".to_vec(); // < 256 B -> valid chunk, tiny frame
        let unindexed_right = b"NeedleXY_END".to_vec();
        let u_li = chunks_data.len();
        chunks_data.push(unindexed_left);
        let u_ri = chunks_data.len();
        chunks_data.push(unindexed_right);

        for &gran in &[
            PackPostingGranularity::Frame,
            PackPostingGranularity::Block16,
            PackPostingGranularity::Hybrid,
            PackPostingGranularity::Chunk,
        ] {
            let mut builder = ChunkPackBuilder::new(
                [0xB7u8; 16],
                PackWriteOptions {
                    target_frame_raw_bytes: 2048,
                    codec: Codec::None,
                    zstd_level: 1,
                    enable_trigram_skip: true,
                    posting_granularity: gran,
                    compress_toc_lz4: false,
                    write_threads: 1,
                    ..PackWriteOptions::default()
                },
            );
            builder.enable_boundary_tracking();

            let mut cids = Vec::with_capacity(chunks_data.len());
            for chunk in &chunks_data {
                cids.push(builder.intern_chunk(chunk).unwrap());
            }
            for &(li, ri) in &[
                p_ascii,
                p_cjk,
                p_es,
                p_cyr_archaic,
                p_cyr_mid,
                p_long,
                (u_li, u_ri),
            ] {
                builder.mark_boundary_chunks(&[cids[li], cids[ri]]);
            }
            for &(li, ri) in &distractors {
                builder.mark_boundary_chunks(&[cids[li], cids[ri]]);
            }

            let mut pack_bytes = Vec::new();
            builder.finish(&mut pack_bytes).unwrap();
            let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
            let toc_chunks = &pack.toc().chunks;

            let mut rows = vec![
                PayloadRefRow::Chunks(vec![(0, cids[p_ascii.0]), (0, cids[p_ascii.1])]),
                PayloadRefRow::Chunks(vec![(0, cids[p_cjk.0]), (0, cids[p_cjk.1])]),
                PayloadRefRow::Chunks(vec![(0, cids[p_es.0]), (0, cids[p_es.1])]),
                PayloadRefRow::Chunks(vec![(0, cids[p_cyr_archaic.0]), (0, cids[p_cyr_archaic.1])]),
                PayloadRefRow::Chunks(vec![(0, cids[p_cyr_mid.0]), (0, cids[p_cyr_mid.1])]),
                PayloadRefRow::Chunks(vec![(0, cids[p_long.0]), (0, cids[p_long.1])]),
                PayloadRefRow::Chunks(vec![(0, cids[u_li]), (0, cids[u_ri])]),
            ];
            for &(li, ri) in &distractors {
                rows.push(PayloadRefRow::Chunks(vec![(0, cids[li]), (0, cids[ri])]));
            }
            let mut enc = Vec::new();
            crate::payload::encode_payload_refs(&rows, &mut enc).unwrap();
            let flat = Arc::new(
                crate::payload::decode_payload_refs_flat(&enc, rows.len(), 64 * 1024).unwrap(),
            );
            let active = Arc::new((0..rows.len()).collect::<Vec<_>>());

            let long_needle = [long_left, long_right].concat();
            let queries: Vec<(&[u8], bool, Vec<usize>)> = vec![
                (b"BoundaryNeedleXY", false, vec![0, 6]),
                (b"boundaryneedlexy", true, vec![0, 6]),
                ("人工智能边界词".as_bytes(), true, vec![1]),
                ("PROGRAMACIÓN_EXACTA".as_bytes(), true, vec![2]),
                ("привет".as_bytes(), true, vec![3, 4]),
                ("ПРИВЕТ".as_bytes(), true, vec![3, 4]),
                ("при\u{1C80}е\u{1C84}".as_bytes(), true, vec![3, 4]),
                (&long_needle, false, vec![5]),
                (&long_needle, true, vec![5]),
                (b"ABSENT_PAIR_NEEDLE_XYZ", false, vec![]),
            ];

            for (needle, ci, expected) in queries {
                let bm_rows = search_pack_rows(&pack, &rows, 0, needle, ci).unwrap();
                let bm_flat_1 = search_pack_rows_flat_multi_chunk_rows_with_threads(
                    &pack,
                    std::slice::from_ref(&flat),
                    std::slice::from_ref(&active),
                    0,
                    needle,
                    ci,
                    1,
                    None,
                    None,
                )
                .unwrap();
                let bm_flat_4 = search_pack_rows_flat_multi_chunk_rows_with_threads(
                    &pack,
                    std::slice::from_ref(&flat),
                    std::slice::from_ref(&active),
                    0,
                    needle,
                    ci,
                    4,
                    None,
                    None,
                )
                .unwrap();
                assert_eq!(
                    bm_rows.iter_ones().collect::<Vec<_>>(),
                    expected,
                    "gran={gran:?} rows mismatch for ci={ci}"
                );
                assert_eq!(
                    bm_flat_1[0].iter_ones().collect::<Vec<_>>(),
                    expected,
                    "gran={gran:?} flat-1 mismatch for ci={ci}"
                );
                assert_eq!(
                    bm_flat_4[0].iter_ones().collect::<Vec<_>>(),
                    expected,
                    "gran={gran:?} flat-4 mismatch for ci={ci}"
                );
            }

            // Directly verify BoundaryPairFilter prunes distractor pairs and rejects absent needles.
            let bf_ascii = build_boundary_pair_filter(&pack, b"BoundaryNeedleXY", false)
                .unwrap()
                .expect("ASCII 16 B needle must produce boundary filter");
            assert!(bf_ascii.pair_may_match(cids[p_ascii.0], cids[p_ascii.1], toc_chunks));
            let pruned_count = distractors
                .iter()
                .filter(|&&(li, ri)| !bf_ascii.pair_may_match(cids[li], cids[ri], toc_chunks))
                .count();
            assert!(
                pruned_count > distractors.len() / 2,
                "expected most distractor pairs pruned in {gran:?}, pruned {pruned_count}/{}",
                distractors.len()
            );

            let bf_absent = build_boundary_pair_filter(&pack, b"ABSENT_PAIR_NEEDLE_XYZ", false)
                .unwrap()
                .expect("absent 22 B needle must produce boundary filter");
            assert!(matches!(bf_absent, BoundaryPairFilter::RejectAll));
        }

        // Exercise build_boundary_pair_filter on a real pack with non-empty ts.unindexed_frames.
        let mut pb_unidx = ChunkPackBuilder::new(
            [0xC9u8; 16],
            PackWriteOptions {
                target_frame_raw_bytes: 2048,
                codec: Codec::None,
                zstd_level: 1,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Chunk,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        pb_unidx.enable_boundary_tracking();
        let mut d_cids = Vec::new();
        for d in 0..16u64 {
            let l = pb_unidx
                .intern_chunk(&make_pad(4000 + d, b'm', 300))
                .unwrap();
            let r = pb_unidx
                .intern_chunk(&make_pad(5000 + d, b'u', 300))
                .unwrap();
            pb_unidx.mark_boundary_chunks(&[l, r]);
            d_cids.push((l, r));
        }
        let u_l_cid = pb_unidx
            .append_raw_bypass_with_edge(b"ABSENT_PAIR_", true)
            .unwrap();
        let u_r_cid = pb_unidx
            .append_raw_bypass_with_edge(b"NEEDLE_XYZ", true)
            .unwrap();
        pb_unidx.mark_boundary_chunks(&[u_l_cid, u_r_cid]);
        let mut pb_bytes = Vec::new();
        pb_unidx.finish(&mut pb_bytes).unwrap();
        let pack_u = ChunkPackReader::open(Arc::new(SliceReader::new(pb_bytes))).unwrap();
        let ts_u = pack_u.trigram_section_cached().unwrap();
        let u_fid = pack_u.toc().chunks[u_l_cid as usize].frame_id;
        assert!(
            ts_u.unindexed_frames.contains(&u_fid),
            "bypass frame must appear in ts.unindexed_frames"
        );

        let bf_mixed = build_boundary_pair_filter(&pack_u, b"ABSENT_PAIR_NEEDLE_XYZ", false)
            .unwrap()
            .expect("pack with non-empty unindexed_frames must return Sides filter");
        assert!(matches!(
            bf_mixed,
            BoundaryPairFilter::Sides {
                ref unindexed_frames,
                ..
            } if unindexed_frames.contains(&u_fid)
        ));
        assert!(bf_mixed.pair_may_match(u_l_cid, u_r_cid, &pack_u.toc().chunks));
        for &(other_l, other_r) in &d_cids {
            assert!(!bf_mixed.pair_may_match(other_l, other_r, &pack_u.toc().chunks));
        }

        let mut rows_u: Vec<PayloadRefRow> = d_cids
            .iter()
            .map(|&(l, r)| PayloadRefRow::Chunks(vec![(0, l), (0, r)]))
            .collect();
        let unidx_row_idx = rows_u.len();
        rows_u.push(PayloadRefRow::Chunks(vec![(0, u_l_cid), (0, u_r_cid)]));
        let bm_u = search_pack_rows(&pack_u, &rows_u, 0, b"ABSENT_PAIR_NEEDLE_XYZ", false).unwrap();
        assert_eq!(bm_u.iter_ones().collect::<Vec<_>>(), vec![unidx_row_idx]);
    }

    #[test]
    fn boundary_pair_filter_ilike_trailing_i_and_slavonic_zero_false_negatives() {
        let make_pad = |seed: u64, base: u8, len: usize| -> Vec<u8> {
            let mut v = Vec::with_capacity(len);
            let mut x = seed;
            for _ in 0..len {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                v.push(base + ((x >> 24) as u8 % 4));
            }
            v
        };

        let mut chunks_data: Vec<Vec<u8>> = Vec::new();
        let mut add_pair = |left_tail: &[u8], right_head: &[u8], seed: u64| -> (usize, usize) {
            let mut l = make_pad(seed, b'a', 320);
            l.extend_from_slice(left_tail);
            let mut r = right_head.to_vec();
            r.extend_from_slice(&make_pad(seed ^ 0x9E37, b'f', 320));
            let li = chunks_data.len();
            chunks_data.push(l);
            let ri = chunks_data.len();
            chunks_data.push(r);
            (li, ri)
        };

        // 0: padded 2-chunk row `"..éx" | "yab_\u{0130}.."`
        let p_padded = add_pair("éx".as_bytes(), "yab_\u{0130}".as_bytes(), 11);
        // 1: Cyrillic + Church Slavonic boundary hit `"при" | "\u{1C80}е\u{1C84}"`
        let p_cyr_archaic = add_pair("при".as_bytes(), "\u{1C80}е\u{1C84}".as_bytes(), 22);
        // 2: Cyrillic standard boundary hit `"пр" | "ивет"`
        let p_cyr_mid = add_pair("пр".as_bytes(), "ивет".as_bytes(), 33);

        let mut distractors = Vec::new();
        for d in 0..32u64 {
            distractors.push(add_pair(
                &make_pad(100 + d, b'm', 16),
                &make_pad(200 + d, b'u', 16),
                300 + d,
            ));
        }

        // 3: bare 2-chunk row `"éx" | "yab_\u{0130}"` (no padding)
        let bare_l = chunks_data.len();
        chunks_data.push("éx".as_bytes().to_vec());
        let bare_r = chunks_data.len();
        chunks_data.push("yab_\u{0130}".as_bytes().to_vec());
        let p_bare = (bare_l, bare_r);

        for &gran in &[
            PackPostingGranularity::Frame,
            PackPostingGranularity::Block16,
            PackPostingGranularity::Hybrid,
            PackPostingGranularity::Chunk,
        ] {
            let mut builder = ChunkPackBuilder::new(
                [0xD3u8; 16],
                PackWriteOptions {
                    target_frame_raw_bytes: 2048,
                    codec: Codec::None,
                    zstd_level: 1,
                    enable_trigram_skip: true,
                    posting_granularity: gran,
                    compress_toc_lz4: false,
                    write_threads: 1,
                    ..PackWriteOptions::default()
                },
            );
            builder.enable_boundary_tracking();

            let mut cids = Vec::with_capacity(chunks_data.len());
            for chunk in &chunks_data {
                cids.push(builder.intern_chunk(chunk).unwrap());
            }
            for &(li, ri) in &[p_bare, p_padded, p_cyr_archaic, p_cyr_mid] {
                builder.mark_boundary_chunks(&[cids[li], cids[ri]]);
            }
            for &(li, ri) in &distractors {
                builder.mark_boundary_chunks(&[cids[li], cids[ri]]);
            }

            let mut pack_bytes = Vec::new();
            builder.finish(&mut pack_bytes).unwrap();
            let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
            let toc_chunks = &pack.toc().chunks;

            let mut rows = vec![
                PayloadRefRow::Chunks(vec![(0, cids[p_bare.0]), (0, cids[p_bare.1])]),
                PayloadRefRow::Chunks(vec![(0, cids[p_padded.0]), (0, cids[p_padded.1])]),
                PayloadRefRow::Chunks(vec![(0, cids[p_cyr_archaic.0]), (0, cids[p_cyr_archaic.1])]),
                PayloadRefRow::Chunks(vec![(0, cids[p_cyr_mid.0]), (0, cids[p_cyr_mid.1])]),
            ];
            for &(li, ri) in &distractors {
                rows.push(PayloadRefRow::Chunks(vec![(0, cids[li]), (0, cids[ri])]));
            }
            let mut enc = Vec::new();
            crate::payload::encode_payload_refs(&rows, &mut enc).unwrap();
            let flat = Arc::new(
                crate::payload::decode_payload_refs_flat(&enc, rows.len(), 64 * 1024).unwrap(),
            );
            let active = Arc::new((0..rows.len()).collect::<Vec<_>>());

            struct QueryCase<'a> {
                needle: &'a [u8],
                expected: [usize; 2],
                pairs: [(usize, usize); 2],
            }
            let queries = [
                QueryCase {
                    needle: "éxyab_i".as_bytes(),
                    expected: [0, 1],
                    pairs: [p_bare, p_padded],
                },
                QueryCase {
                    needle: "ÉXYAB_I".as_bytes(),
                    expected: [0, 1],
                    pairs: [p_bare, p_padded],
                },
                QueryCase {
                    needle: "при\u{1C80}е\u{1C84}".as_bytes(),
                    expected: [2, 3],
                    pairs: [p_cyr_archaic, p_cyr_mid],
                },
            ];

            for QueryCase {
                needle,
                expected,
                pairs: expected_pairs,
            } in queries
            {
                let bf = build_boundary_pair_filter(&pack, needle, true)
                    .unwrap()
                    .expect("non-ASCII ILIKE needle must build BoundaryPairFilter");
                assert!(
                    !matches!(bf, BoundaryPairFilter::RejectAll),
                    "gran={gran:?} unexpectedly rejected needle"
                );
                for (li, ri) in expected_pairs {
                    assert!(
                        bf.pair_may_match(cids[li], cids[ri], toc_chunks),
                        "gran={gran:?} false negative in BoundaryPairFilter"
                    );
                }
                let pruned = distractors
                    .iter()
                    .filter(|&&(li, ri)| !bf.pair_may_match(cids[li], cids[ri], toc_chunks))
                    .count();
                assert!(
                    pruned > distractors.len() / 2,
                    "gran={gran:?} expected distractors pruned, got {pruned}/{}",
                    distractors.len()
                );

                let bm_rows = search_pack_rows(&pack, &rows, 0, needle, true).unwrap();
                let bm_flat_1 = search_pack_rows_flat_multi_chunk_rows_with_threads(
                    &pack,
                    std::slice::from_ref(&flat),
                    std::slice::from_ref(&active),
                    0,
                    needle,
                    true,
                    1,
                    None,
                    None,
                )
                .unwrap();
                let bm_flat_4 = search_pack_rows_flat_multi_chunk_rows_with_threads(
                    &pack,
                    std::slice::from_ref(&flat),
                    std::slice::from_ref(&active),
                    0,
                    needle,
                    true,
                    4,
                    None,
                    None,
                )
                .unwrap();
                assert_eq!(
                    bm_rows.iter_ones().collect::<Vec<_>>(),
                    expected,
                    "gran={gran:?} rows mismatch"
                );
                assert_eq!(
                    bm_flat_1[0].iter_ones().collect::<Vec<_>>(),
                    expected,
                    "gran={gran:?} flat-1 mismatch"
                );
                assert_eq!(
                    bm_flat_4[0].iter_ones().collect::<Vec<_>>(),
                    expected,
                    "gran={gran:?} flat-4 mismatch"
                );
            }
        }
    }

    #[test]
    fn boundary_pair_filter_multi_split_prunes_common_half_distractor_and_preserves_all_hits() {
        let make_pad = |seed: u64, base: u8, len: usize| -> Vec<u8> {
            let mut v = Vec::with_capacity(len);
            let mut x = seed;
            for _ in 0..len {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                v.push(base + ((x >> 24) as u8 % 4));
            }
            v
        };

        let mut chunks_data: Vec<Vec<u8>> = Vec::new();
        let add_pair = |chunks: &mut Vec<Vec<u8>>,
                        left_tail: &[u8],
                        right_head: &[u8],
                        seed: u64|
         -> (usize, usize) {
            let mut l = make_pad(seed, b'a', 260);
            l.extend_from_slice(left_tail);
            let mut r = right_head.to_vec();
            r.extend_from_slice(&make_pad(seed ^ 0x9E37, b'f', 260));
            let li = chunks.len();
            chunks.push(l);
            let ri = chunks.len();
            chunks.push(r);
            (li, ri)
        };

        // True boundary splits for "programación" (13 B):
        // Splits picked by multi-split: k=4 ("prog" | "ramación"), k=6 ("progra" | "mación"),
        // k=8 ("programa" | "ción"). Also test asymmetric splits like "p"|"rogramación", "pro"|"gramación", "programaci"|"ón".
        let true_prog = [
            add_pair(
                &mut chunks_data,
                "p".as_bytes(),
                "rogramación".as_bytes(),
                10,
            ),
            add_pair(
                &mut chunks_data,
                "pro".as_bytes(),
                "gramación".as_bytes(),
                11,
            ),
            add_pair(
                &mut chunks_data,
                "prog".as_bytes(),
                "ramación".as_bytes(),
                12,
            ),
            add_pair(
                &mut chunks_data,
                "progra".as_bytes(),
                "mación".as_bytes(),
                13,
            ),
            add_pair(
                &mut chunks_data,
                "programa".as_bytes(),
                "ción".as_bytes(),
                14,
            ),
            add_pair(
                &mut chunks_data,
                "programaci".as_bytes(),
                "ón".as_bytes(),
                15,
            ),
        ];

        // True boundary splits for "photosynthesis" (14 B):
        // Splits picked: k=4 ("phot" | "osynthesis"), k=7 ("photosy" | "nthesis"), k=9 ("photosynt" | "hesis").
        let true_photo = [
            add_pair(
                &mut chunks_data,
                "ph".as_bytes(),
                "otosynthesis".as_bytes(),
                20,
            ),
            add_pair(
                &mut chunks_data,
                "phot".as_bytes(),
                "osynthesis".as_bytes(),
                21,
            ),
            add_pair(
                &mut chunks_data,
                "photosy".as_bytes(),
                "nthesis".as_bytes(),
                22,
            ),
            add_pair(
                &mut chunks_data,
                "photosynt".as_bytes(),
                "hesis".as_bytes(),
                23,
            ),
            add_pair(
                &mut chunks_data,
                "photosynthes".as_bytes(),
                "is".as_bytes(),
                24,
            ),
        ];

        // Common-half distractors that share >50% prefix or suffix with the needle,
        // so a single midpoint split cannot prune them, while multi-split conjunction CAN!
        // Also emit 20 copies (> BITSET_PROMOTE_MIN_IDS = 16) and align groups to 16-chunk
        // boundaries so Block16 units don't mix true hits with distractors or left/right halves.
        let pad_to_block16 = |chunks: &mut Vec<Vec<u8>>| {
            let mut idx = 0usize;
            while !chunks.len().is_multiple_of(16) {
                chunks.push(make_pad(9000 + chunks.len() as u64 + idx as u64, b'z', 260));
                idx += 1;
            }
        };
        pad_to_block16(&mut chunks_data);
        let mut prog_distractors = Vec::new();
        for d in 0..20u64 {
            prog_distractors.push(add_pair(
                &mut chunks_data,
                format!("programming_module_{d:02}").as_bytes(),
                format!("hello world {d:02}").as_bytes(),
                100 + d,
            ));
        }
        pad_to_block16(&mut chunks_data);
        for d in 0..20u64 {
            prog_distractors.push(add_pair(
                &mut chunks_data,
                format!("hello world {d:02}").as_bytes(),
                format!("información_general_{d:02}").as_bytes(),
                200 + d,
            ));
        }
        pad_to_block16(&mut chunks_data);
        let mut photo_distractors = Vec::new();
        for d in 0..20u64 {
            photo_distractors.push(add_pair(
                &mut chunks_data,
                format!("photosyn_lab_{d:02}").as_bytes(),
                format!("hello world {d:02}").as_bytes(),
                300 + d,
            ));
        }
        pad_to_block16(&mut chunks_data);
        for d in 0..20u64 {
            photo_distractors.push(add_pair(
                &mut chunks_data,
                format!("hello world {d:02}").as_bytes(),
                format!("parenthesis_note_{d:02}").as_bytes(),
                400 + d,
            ));
        }

        for &gran in &[
            PackPostingGranularity::Frame,
            PackPostingGranularity::Block16,
            PackPostingGranularity::Hybrid,
            PackPostingGranularity::Chunk,
        ] {
            let mut builder = ChunkPackBuilder::new(
                [0xE2u8; 16],
                PackWriteOptions {
                    target_frame_raw_bytes: 512,
                    codec: Codec::None,
                    zstd_level: 1,
                    enable_trigram_skip: true,
                    posting_granularity: gran,
                    compress_toc_lz4: false,
                    write_threads: 1,
                    ..PackWriteOptions::default()
                },
            );
            builder.enable_boundary_tracking();

            let mut cids = Vec::with_capacity(chunks_data.len());
            for chunk in &chunks_data {
                cids.push(builder.intern_chunk(chunk).unwrap());
            }
            for &(li, ri) in true_prog
                .iter()
                .chain(true_photo.iter())
                .chain(prog_distractors.iter())
                .chain(photo_distractors.iter())
            {
                builder.mark_boundary_chunks(&[cids[li], cids[ri]]);
            }

            let mut pack_bytes = Vec::new();
            builder.finish(&mut pack_bytes).unwrap();
            let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
            let toc_chunks = &pack.toc().chunks;

            for &ci in &[false, true] {
                let bf_prog = build_boundary_pair_filter(&pack, "programación".as_bytes(), ci)
                    .unwrap()
                    .expect("programación must build BoundaryPairFilter");
                assert!(
                    !matches!(bf_prog, BoundaryPairFilter::RejectAll),
                    "gran={gran:?} ci={ci} unexpectedly rejected programación"
                );
                if gran != PackPostingGranularity::Block16 {
                    let has_bitset = match &bf_prog {
                        BoundaryPairFilter::Sides { splits, .. } => splits.iter().any(|(l, r)| {
                            matches!(
                                l,
                                BoundarySideFilter::UnitBitset(_)
                                    | BoundarySideFilter::FrameBitset(_)
                            ) || matches!(
                                r,
                                BoundarySideFilter::UnitBitset(_)
                                    | BoundarySideFilter::FrameBitset(_)
                            )
                        }),
                        BoundaryPairFilter::RejectAll => false,
                    };
                    assert!(
                        has_bitset,
                        "gran={gran:?} ci={ci} expected >16 matching units to promote BoundarySideFilter to bitset"
                    );
                }
                for &(li, ri) in &true_prog {
                    assert!(
                        bf_prog.pair_may_match(cids[li], cids[ri], toc_chunks),
                        "gran={gran:?} ci={ci} false negative on true_prog ({li}, {ri})"
                    );
                }
                for &(li, ri) in &prog_distractors {
                    assert!(
                        !bf_prog.pair_may_match(cids[li], cids[ri], toc_chunks),
                        "gran={gran:?} ci={ci} failed to prune common-half distractor ({li}, {ri}) for programación"
                    );
                }

                let bf_photo = build_boundary_pair_filter(&pack, b"photosynthesis", ci)
                    .unwrap()
                    .expect("photosynthesis must build BoundaryPairFilter");
                for &(li, ri) in &true_photo {
                    assert!(
                        bf_photo.pair_may_match(cids[li], cids[ri], toc_chunks),
                        "gran={gran:?} ci={ci} false negative on true_photo ({li}, {ri})"
                    );
                }
                for &(li, ri) in &photo_distractors {
                    assert!(
                        !bf_photo.pair_may_match(cids[li], cids[ri], toc_chunks),
                        "gran={gran:?} ci={ci} failed to prune common-half distractor ({li}, {ri}) for photosynthesis"
                    );
                }
            }

            // Verify end-to-end search_pack_rows returns exact true rows for both needles.
            let mut rows = Vec::new();
            for &(li, ri) in true_prog
                .iter()
                .chain(prog_distractors.iter())
                .chain(true_photo.iter())
                .chain(photo_distractors.iter())
            {
                rows.push(PayloadRefRow::Chunks(vec![(0, cids[li]), (0, cids[ri])]));
            }
            let expected_prog: Vec<usize> = (0..true_prog.len()).collect();
            let photo_base = true_prog.len() + prog_distractors.len();
            let expected_photo: Vec<usize> = (photo_base..photo_base + true_photo.len()).collect();
            for &ci in &[false, true] {
                let bm_prog =
                    search_pack_rows(&pack, &rows, 0, "programación".as_bytes(), ci).unwrap();
                assert_eq!(bm_prog.iter_ones().collect::<Vec<_>>(), expected_prog);
                let bm_photo = search_pack_rows(&pack, &rows, 0, b"photosynthesis", ci).unwrap();
                assert_eq!(bm_photo.iter_ones().collect::<Vec<_>>(), expected_photo);
            }
        }
    }

    #[test]
    fn disjoint_posting_probe_promotes_to_bitset_and_sorts_rarest_first() {
        let mut pb = crate::payload::posting::PostingBuilder::new(PackPostingGranularity::Chunk);
        // 30 chunks (unit_count = 30):
        // - "warm_tri" appears in 22 chunks (> 16 -> promoted to UnitBitset)
        // - "rare_tri" appears in 2 chunks (<= 16 -> stays UnitIds)
        // - "all_tri" appears in all 30 chunks (PB02_TAG_ALL -> dropped)
        // - "absent_tri" appears in 0 chunks (0 hits -> sorted very first!)
        for cid in 0..30u32 {
            let mut text = String::from("all ");
            if cid < 22 {
                text.push_str("wrm ");
            }
            if cid == 5 || cid == 19 {
                text.push_str("rar ");
            }
            pb.push_frame(
                cid,
                cid,
                crate::payload::posting::extract_frame_trigram_keys(
                    text.as_bytes(),
                    &[(0, text.len() as u32)],
                    PackPostingGranularity::Chunk,
                    true,
                ),
            );
        }
        let (p_bytes, meta, _) = pb.finish(30, 30, &[], 0, 1).unwrap();
        let k_all = trigram_key_u24(b'a', b'l', b'l');
        let k_warm = trigram_key_u24(b'w', b'r', b'm');
        let k_rare = trigram_key_u24(b'r', b'a', b'r');
        let k_absent = trigram_key_u24(b'x', b'y', b'z');

        let alts = vec![
            TrigramAlt::from_sorted_slice(&[k_all]),
            TrigramAlt::from_sorted_slice(&[k_warm]),
            TrigramAlt::from_sorted_slice(&[k_rare]),
            TrigramAlt::from_sorted_slice(&[k_absent]),
        ];
        let mut bids: Vec<u16> = alts
            .iter()
            .flat_map(|a| a.as_slice().iter().copied())
            .map(|k| posting_bucket_for_key(k, meta.num_buckets))
            .collect();
        bids.sort_unstable();
        bids.dedup();
        let buckets: Vec<Arc<PostingBucket>> = bids
            .iter()
            .map(|&b| {
                let s = meta.bucket_offsets[usize::from(b)] as usize;
                let e = meta.bucket_offsets[usize::from(b) + 1] as usize;
                Arc::new(PostingBucket::decode(&p_bytes[s..e]).unwrap())
            })
            .collect();

        let probe = DisjointPostingProbe::from_trigram_alts(&meta, 30, &bids, &buckets, &alts)
            .unwrap()
            .expect("probe must not be None");
        // "all_tri" was dropped, leaving 3 probes sorted by ascending hit count:
        // [absent (0), rare (2), warm (22, UnitBitset)].
        assert_eq!(probe.probes.len(), 3);
        assert!(probe.probes[0].is_empty(), "absent alt must sort first");
        assert_eq!(probe.probes[1].len(), 1);
        assert_eq!(probe.probes[1][0].estimated_hits(1), 2);
        assert!(matches!(
            probe.probes[1][0],
            DecodedDisjointEntry::UnitIds(_)
        ));
        assert_eq!(probe.probes[2].len(), 1);
        assert_eq!(probe.probes[2][0].estimated_hits(1), 22);
        assert!(matches!(
            probe.probes[2][0],
            DecodedDisjointEntry::UnitBitset(_)
        ));
    }

    #[test]
    fn pack_short_circuits_all_uses_pb02_on_saturated_pack_bloom_and_respects_tiny_chunks() {
        // Part A: Saturate the 1 KiB pack_bloom (< 64 KiB stored_frame_bytes) with many distinct
        // trigrams from `[a..=p, 0..=9]` (never emitting 'q', 'x', 'z'), so `pack_bloom` has
        // false-positive collisions on an absent 84 B needle containing 'q'/'x'/'z' while PB02
        // proves 0 interior hits + boundary rejection -> `pack_short_circuits_all` returns `true`!
        let mut pb = ChunkPackBuilder::new(
            [0xE4u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: 16 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Chunk,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        pb.enable_boundary_tracking();

        let alphabet = b"abcdefghijklmnop0123456789";
        let mut lfsr = 0xCAFE_BABE_1234_5678u64;
        let mut prev_cid = None;
        for _ in 0..450 {
            let mut chunk = vec![0u8; 100];
            for b in &mut chunk {
                lfsr ^= lfsr << 13;
                lfsr ^= lfsr >> 7;
                lfsr ^= lfsr << 17;
                *b = alphabet[(lfsr as usize) % alphabet.len()];
            }
            let cid = pb.intern_chunk(&chunk).unwrap();
            if let Some(p) = prev_cid {
                pb.mark_boundary_chunks(&[p, cid]);
            }
            prev_cid = Some(cid);
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
        assert!(pack.postscript().edge_table_len > 0);
        assert!(pack.toc().min_chunk_raw_len >= MAX_EDGE_NEEDLE_LEN as u32);

        // Pick a saturated 84 B needle using 'q', 'x', 'z' whose trigrams are guaranteed absent
        // from PB02, and verify `pack_bloom` actually collides (so bloom-only fast path is false).
        let ts = pack.trigram_section_cached().unwrap();
        let pack_bloom = ts.pack_bloom.as_ref().expect("pack has pack_bloom");
        let absent_84 =
            b"qxzwqxzw_absent_84_byte_needle_qxzwqxzw_0123456789_qxzwqxzw_abcdefghijklmnopqrstuvwx";
        assert_eq!(absent_84.len(), 84);
        assert!(
            !trigram_section_short_circuits_all(pack.postscript(), ts, absent_84, false),
            "saturated 1 KiB pack_bloom ({} B) should collide on absent_84",
            pack_bloom.as_bytes().len()
        );
        for &ci in &[false, true] {
            assert!(
                pack_short_circuits_all(&pack, absent_84, ci).unwrap(),
                "PB02 short-circuit must prune absent 84 B needle despite saturated pack_bloom (ci={ci})"
            );
        }

        // Part B: 3-chunk boundary hit with a tiny (< 64 B) middle chunk in a saturated-bloom pack.
        // `trigram_section_short_circuits_all` returns `false` due to bloom collisions, and
        // `PB02` has missing cross-boundary trigrams, so `min_chunk_raw_len < w_max_match` is
        // what prevents `pack_short_circuits_all` from falsely short-circuiting!
        let tiny_needle =
            b"qxzw_TINY_MIDDLE_CHUNK_BOUNDARY_NEEDLE_SPANNING_THREE_CHUNKS_0123456789ABCDEFGH";
        assert_eq!(tiny_needle.len(), 79);

        let mut pb_tiny = ChunkPackBuilder::new(
            [0xE5u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: 16 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Chunk,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        pb_tiny.enable_boundary_tracking();
        let mut lfsr_tiny = 0x1234_5678_9ABC_DEF0u64;
        let mut prev_tiny = None;
        for _ in 0..450 {
            let mut chunk = vec![0u8; 100];
            for b in &mut chunk {
                lfsr_tiny ^= lfsr_tiny << 13;
                lfsr_tiny ^= lfsr_tiny >> 7;
                lfsr_tiny ^= lfsr_tiny << 17;
                *b = alphabet[(lfsr_tiny as usize) % alphabet.len()];
            }
            let cid = pb_tiny.intern_chunk(&chunk).unwrap();
            if let Some(p) = prev_tiny {
                pb_tiny.mark_boundary_chunks(&[p, cid]);
            }
            prev_tiny = Some(cid);
        }
        // Split tiny_needle across 3 chunks where middle chunk is 24 B (< 64 B),
        // so the 64 B first window `&tiny_needle[..64]` spans all 3 chunks [30..54] -> 24 B middle!
        let mut c0 = vec![b'~'; 80];
        c0.extend_from_slice(&tiny_needle[..30]);
        let c1 = tiny_needle[30..54].to_vec(); // 24 B < 64 B!
        let mut c2 = tiny_needle[54..].to_vec();
        c2.extend_from_slice(&[b'!'; 80]);
        let cid0 = pb_tiny.intern_chunk(&c0).unwrap();
        let cid1 = pb_tiny.intern_chunk(&c1).unwrap();
        let cid2 = pb_tiny.intern_chunk(&c2).unwrap();
        pb_tiny.mark_boundary_chunks(&[cid0, cid1, cid2]);

        let mut tiny_bytes = Vec::new();
        pb_tiny.finish(&mut tiny_bytes).unwrap();
        let pack_tiny = ChunkPackReader::open(Arc::new(SliceReader::new(tiny_bytes))).unwrap();
        assert_eq!(pack_tiny.toc().min_chunk_raw_len, 24);
        assert!(pack_tiny.postscript().edge_table_len > 0);
        let ts_tiny = pack_tiny.trigram_section_cached().unwrap();
        assert!(!trigram_section_short_circuits_all(
            pack_tiny.postscript(),
            ts_tiny,
            tiny_needle,
            false
        ));

        let rows_tiny = vec![PayloadRefRow::Chunks(vec![(0, cid0), (0, cid1), (0, cid2)])];
        for &ci in &[false, true] {
            assert!(
                !pack_short_circuits_all(&pack_tiny, tiny_needle, ci).unwrap(),
                "3-tiny-chunk boundary hit with middle chunk < 64 B must NOT short-circuit (ci={ci})"
            );
            let bm = search_pack_rows(&pack_tiny, &rows_tiny, 0, tiny_needle, ci).unwrap();
            assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![0]);
        }
    }

    #[test]
    fn pack_short_circuits_all_succeeds_with_trailing_tiny_chunks_and_rejects_middle_tiny_chunk() {
        let alphabet = b"abcdefghijklmnop0123456789";
        let make_base_chunks = |pb: &mut ChunkPackBuilder<std::io::Cursor<Vec<u8>>>, seed: u64| {
            let mut lfsr = seed;
            let mut cids = Vec::with_capacity(320);
            for _ in 0..320 {
                let mut chunk = vec![0u8; 256];
                for b in &mut chunk {
                    lfsr ^= lfsr << 13;
                    lfsr ^= lfsr >> 7;
                    lfsr ^= lfsr << 17;
                    *b = alphabet[(lfsr as usize) % alphabet.len()];
                }
                cids.push(pb.intern_chunk(&chunk).unwrap());
            }
            cids
        };

        let opts = PackWriteOptions {
            codec: Codec::Zstd,
            zstd_level: 1,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            posting_granularity: PackPostingGranularity::Chunk,
            compress_toc_lz4: false,
            write_threads: 1,
            ..PackWriteOptions::default()
        };

        // 1. Pack with 300+ chunks and a 2-chunk row `[c_big, c_4b]` where `c_4b` is a 4 B trailing
        //    chunk -> gets `EDGE_HEAD` only (`head > 0, tail == 0`).
        let mut pb_trailing = ChunkPackBuilder::new([0xE6u8; 16], opts);
        pb_trailing.enable_boundary_tracking();
        let _base_cids = make_base_chunks(&mut pb_trailing, 0xCAFE_BABE_1234_5678);
        let c_big = pb_trailing.intern_chunk(&vec![b'a'; 256]).unwrap();
        let c_4b = pb_trailing.intern_chunk(b"tiny").unwrap();
        pb_trailing.mark_boundary_chunks(&[c_big, c_4b]);
        let mut pack_bytes = Vec::new();
        pb_trailing.finish(&mut pack_bytes).unwrap();

        let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
        assert_eq!(pack.toc().min_chunk_raw_len, 4);
        let edge_table = pack.read_edge_table_flat().unwrap();
        assert!(edge_table.head(c_4b).len() == 4);
        assert!(edge_table.tail(c_4b).is_empty());
        assert!(edge_table.min_middle_chunk_raw_len() >= 256);

        let absent_84 =
            b"qxzwqxzw_absent_84_byte_needle_qxzwqxzw_0123456789_qxzwqxzw_abcdefghijklmnopqrstuvwx";
        assert_eq!(absent_84.len(), 84);
        for &ci in &[false, true] {
            assert!(
                pack_short_circuits_all(&pack, absent_84, ci).unwrap(),
                "trailing 4 B chunk has no tail edge, so absent 84 B needle must short-circuit (ci={ci})"
            );
        }

        // 2. Pack with a 3-chunk row `[c_a, c_16b_mid, c_b]` where `c_16b_mid` is 16 B in the
        //    middle -> gets `EDGE_HEAD | EDGE_TAIL` -> `min_middle_chunk_raw_len() == 16`!
        let tiny_needle =
            b"qxzw_TINY_16B_MID_CHUNK_NEEDLE_SPANNING_THREE_CHUNKS_0123456789_ABCDEFGHIJKLMNOPQRST";
        assert_eq!(tiny_needle.len(), 84);
        let mut pb_mid = ChunkPackBuilder::new([0xE7u8; 16], opts);
        pb_mid.enable_boundary_tracking();
        let _base_mid = make_base_chunks(&mut pb_mid, 0x1234_5678_9ABC_DEF0);
        let mut c_a = vec![b'~'; 80];
        c_a.extend_from_slice(&tiny_needle[..30]);
        let c_16b_mid = tiny_needle[30..46].to_vec(); // 16 B middle chunk
        let mut c_b = tiny_needle[46..].to_vec();
        c_b.extend_from_slice(&[b'!'; 80]);
        let cid_a = pb_mid.intern_chunk(&c_a).unwrap();
        let cid_mid = pb_mid.intern_chunk(&c_16b_mid).unwrap();
        let cid_b = pb_mid.intern_chunk(&c_b).unwrap();
        pb_mid.mark_boundary_chunks(&[cid_a, cid_mid, cid_b]);
        let mut mid_bytes = Vec::new();
        pb_mid.finish(&mut mid_bytes).unwrap();

        let pack_mid = ChunkPackReader::open(Arc::new(SliceReader::new(mid_bytes))).unwrap();
        let mid_et = pack_mid.read_edge_table_flat().unwrap();
        assert_eq!(mid_et.min_middle_chunk_raw_len(), 16);
        assert!(!mid_et.head(cid_mid).is_empty());
        assert!(!mid_et.tail(cid_mid).is_empty());

        let rows_mid = vec![PayloadRefRow::Chunks(vec![
            (0, cid_a),
            (0, cid_mid),
            (0, cid_b),
        ])];
        for &ci in &[false, true] {
            assert!(
                !pack_short_circuits_all(&pack_mid, tiny_needle, ci).unwrap(),
                "16 B middle chunk must prevent false short-circuit (ci={ci})"
            );
            let bm = search_pack_rows(&pack_mid, &rows_mid, 0, tiny_needle, ci).unwrap();
            assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![0]);
        }
    }

    #[test]
    fn empty_middle_chunk_sets_min_middle_raw_len_zero_and_prevents_false_negative() {
        let alphabet = b"abcdefghijklmnop0123456789";
        let mut lfsr = 0xDEAD_BEEF_CAFE_1234u64;
        let opts = PackWriteOptions {
            codec: Codec::Zstd,
            zstd_level: 1,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            posting_granularity: PackPostingGranularity::Chunk,
            compress_toc_lz4: false,
            write_threads: 1,
            ..PackWriteOptions::default()
        };
        let mut pb = ChunkPackBuilder::new([0xE9u8; 16], opts);
        pb.enable_boundary_tracking();
        for _ in 0..320 {
            let mut chunk = vec![0u8; 256];
            for b in &mut chunk {
                lfsr ^= lfsr << 13;
                lfsr ^= lfsr >> 7;
                lfsr ^= lfsr << 17;
                *b = alphabet[(lfsr as usize) % alphabet.len()];
            }
            pb.intern_chunk(&chunk).unwrap();
        }

        let needle =
            b"qxzw_EMPTY_MID_CHUNK_NEEDLE_SPANNING_LEFT_AND_RIGHT_CHUNKS_0123456789_ABCDEFGHIJKLMN";
        assert_eq!(needle.len(), 84);
        let mut chunk_l = vec![b'~'; 80];
        chunk_l.extend_from_slice(&needle[..42]);
        let mut chunk_r = needle[42..].to_vec();
        chunk_r.extend_from_slice(&[b'!'; 80]);

        let cid_l = pb.intern_chunk(&chunk_l).unwrap();
        let cid_empty = pb.intern_chunk(b"").unwrap();
        let cid_r = pb.intern_chunk(&chunk_r).unwrap();
        pb.mark_boundary_chunks(&[cid_l, cid_empty, cid_r]);

        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
        let ts = pack.trigram_section_cached().unwrap();
        let ep = ts.edge_posting.as_ref().expect("TS03 must emit EB01");
        assert_eq!(ep.min_middle_chunk_raw_len, 0);

        let edge_table = pack.read_edge_table_flat().unwrap();
        assert_eq!(edge_table.min_middle_chunk_raw_len(), 0);

        let rows = vec![PayloadRefRow::Chunks(vec![
            (0, cid_l),
            (0, cid_empty),
            (0, cid_r),
        ])];
        for &ci in &[false, true] {
            let w_max = max_haystack_match_bytes(needle, ci);
            assert!(
                !tiny_middle_sound_for_window(
                    &pack,
                    ts,
                    false,
                    pack.toc().min_chunk_raw_len as usize,
                    w_max,
                )
                .unwrap(),
                "0 B middle chunk must make tiny_middle_sound_for_window return false (ci={ci})"
            );
            assert!(
                !pack_short_circuits_all(&pack, needle, ci).unwrap(),
                "0 B middle chunk must prevent false short-circuit (ci={ci})"
            );
            let bm = search_pack_rows(&pack, &rows, 0, needle, ci).unwrap();
            assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![0]);
        }
    }

    #[test]
    fn parallel_multi_rows_disjoint_filter_matches_sequential_and_respects_cancel() {
        let mut pb = ChunkPackBuilder::new(
            [0xE8u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: 16 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Chunk,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        pb.enable_boundary_tracking();

        let long_needle =
            b"LONG_PARITY_NEEDLE_ALPHA_0123456789_BRAVO_0123456789_CHARLIE_0123456789_DELTA_END";
        assert!(long_needle.len() > MAX_EDGE_NEEDLE_LEN);

        let mut hit_l = b"pad_left_".repeat(30);
        hit_l.extend_from_slice(&long_needle[..40]);
        let mut hit_r = long_needle[40..].to_vec();
        hit_r.extend_from_slice(&b"_pad_right".repeat(30));

        let miss_l = b"unrelated_chunk_left_padding_without_target_trigrams_".repeat(6);
        let miss_r = b"unrelated_chunk_right_padding_without_target_trigrams_".repeat(6);

        let cid_hit_l = pb.intern_chunk(&hit_l).unwrap();
        let cid_hit_r = pb.intern_chunk(&hit_r).unwrap();
        let cid_miss_l = pb.intern_chunk(&miss_l).unwrap();
        let cid_miss_r = pb.intern_chunk(&miss_r).unwrap();
        pb.mark_boundary_chunks(&[cid_hit_l, cid_hit_r]);
        pb.mark_boundary_chunks(&[cid_miss_l, cid_miss_r]);

        // Add enough filler chunks so PB02 has rich entries and bloom doesn't saturate.
        for i in 0..80u32 {
            let filler = format!("filler_chunk_{i:04}_{}", "xy_noise_".repeat(30));
            let c0 = pb.intern_chunk(filler.as_bytes()).unwrap();
            pb.mark_boundary_chunks(&[c0, cid_miss_r]);
        }

        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();

        // Build 4 slices x 4,500 rows = 18,000 multi-chunk rows (>= MULTI_MB_PARALLEL_MIN_ROWS).
        let rows_per_slice = 4_500usize;
        let mut mb_refs = Vec::with_capacity(4);
        let mut mb_chunk_rows = Vec::with_capacity(4);
        let mut expected_hits: Vec<Vec<usize>> = vec![Vec::new(); 4];
        for (s, hits) in expected_hits.iter_mut().enumerate() {
            let mut rows = Vec::with_capacity(rows_per_slice);
            for r in 0..rows_per_slice {
                if (s * rows_per_slice + r) % 751 == 17 {
                    rows.push(PayloadRefRow::Chunks(vec![(0, cid_hit_l), (0, cid_hit_r)]));
                    hits.push(r);
                } else {
                    rows.push(PayloadRefRow::Chunks(vec![
                        (0, cid_miss_l),
                        (0, cid_miss_r),
                    ]));
                }
            }
            let mut enc = Vec::new();
            crate::payload::encode_payload_refs(&rows, &mut enc).unwrap();
            let flat = Arc::new(
                crate::payload::decode_payload_refs_flat(&enc, rows.len(), usize::MAX).unwrap(),
            );
            mb_refs.push(flat);
            mb_chunk_rows.push(Arc::new((0..rows_per_slice).collect::<Vec<usize>>()));
        }

        for &ci in &[false, true] {
            let bms_seq = search_pack_rows_flat_multi_chunk_rows_with_threads(
                &pack,
                &mb_refs,
                &mb_chunk_rows,
                0,
                long_needle,
                ci,
                1,
                None,
                None,
            )
            .unwrap();
            let bms_par = search_pack_rows_flat_multi_chunk_rows_with_threads(
                &pack,
                &mb_refs,
                &mb_chunk_rows,
                0,
                long_needle,
                ci,
                4,
                None,
                None,
            )
            .unwrap();
            assert_eq!(bms_seq.len(), 4);
            assert_eq!(bms_par.len(), 4);
            for s in 0..4usize {
                let got_seq: Vec<usize> = bms_seq[s].iter_ones().collect();
                let got_par: Vec<usize> = bms_par[s].iter_ones().collect();
                assert_eq!(got_seq, expected_hits[s]);
                assert_eq!(got_par, got_seq);
            }
        }

        let cancel_flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
        cancel_flag.cancel();
        let cancel: Arc<dyn CancelFlag> = cancel_flag;
        let err = search_pack_rows_flat_multi_chunk_rows_with_threads(
            &pack,
            &mb_refs,
            &mb_chunk_rows,
            0,
            long_needle,
            false,
            4,
            None,
            Some(&cancel),
        )
        .unwrap_err();
        assert!(matches!(err, FormatError::Cancelled));
    }

    #[test]
    fn multi_mb_search_plan_finish_splits_preserve_behavior() {
        let needle = b"qxzw_MULTI_MB_SPLIT_NEEDLE_0123456789_ABCDEFGHIJKLMNOP_QRSTUVWXYZ";
        let alphabet = b"abcdefghijklmnop0123456789";
        let mut pb = ChunkPackBuilder::new(
            [0x5Bu8; 16],
            PackWriteOptions {
                codec: Codec::None,
                zstd_level: 0,
                target_frame_raw_bytes: 16 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Chunk,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        let mut lfsr = 0x1234_5678_9ABC_DEF1u64;
        for i in 0..200u32 {
            let mut chunk = vec![0u8; 32];
            for b in &mut chunk {
                lfsr ^= lfsr << 13;
                lfsr ^= lfsr >> 7;
                lfsr ^= lfsr << 17;
                *b = alphabet[(lfsr as usize) % alphabet.len()];
            }
            if i == 117 {
                chunk.extend_from_slice(needle);
            }
            pb.intern_chunk(&chunk).unwrap();
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let local = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        let remote = ChunkPackReader::open(Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes,
            SimulatedS3Config::default(),
        )))
        .unwrap();
        assert!(local.supports_parallel_local_reads());
        assert!(!remote.supports_parallel_local_reads());

        let nchunks = local.toc().chunks.len();
        let words = nchunks.div_ceil(64);
        let bits_for = |cids: &[usize]| -> Vec<u64> {
            let mut bits = vec![0u64; words];
            for &cid in cids {
                bitset_set(&mut bits, cid);
            }
            bits
        };
        let every_third: Vec<usize> = (0..nchunks).step_by(3).collect();
        let needed = bits_for(&every_third);
        let present_cid = 117u32;

        // Trigram filter: NeedBuckets keeps the chunk that holds the needle (no false negatives).
        let probes = extract_needle_trigram_probes(needle, false);
        let ts = local.trigram_section_cached().unwrap();
        let plan_nb = plan_needed_bits_trigram_postings(ts, &probes, true);
        let NeededBitsTrigramPlan::NeedBuckets {
            exact,
            disjunctive,
            bucket_ids,
        } = plan_nb
        else {
            panic!("expected NeedBuckets for a present needle");
        };
        let buckets = local.load_posting_buckets(&bucket_ids).unwrap();
        let meta = ts.posting_meta.as_ref().expect("TS03 must emit PB02");
        let finished = finish_needed_bits_trigram_postings(
            local.toc(),
            ts,
            meta,
            &needed,
            nchunks,
            &bucket_ids,
            &buckets,
            &exact,
            &disjunctive,
        )
        .unwrap();
        assert!(finished.contains(&present_cid));
        assert_eq!(
            filter_needed_bits_by_trigram(&local, &needed, nchunks, needle, false).unwrap(),
            finished
        );

        // KeepAll: no posting index keeps every needed chunk.
        let mut ts_no_posting = ts.clone();
        ts_no_posting.posting_meta = None;
        assert!(matches!(
            plan_needed_bits_trigram_postings(&ts_no_posting, &probes, true),
            NeededBitsTrigramPlan::KeepAll
        ));
        // SkipAll: a needle with trigrams outside the pack's alphabet is rejected by the bloom.
        let absent = b"ZXQ_ABSENT_FROM_PACK_QQ";
        let absent_probes = extract_needle_trigram_probes(absent, false);
        assert!(matches!(
            plan_needed_bits_trigram_postings(ts, &absent_probes, true),
            NeededBitsTrigramPlan::SkipAll
        ));
        assert!(
            filter_needed_bits_by_trigram(&local, &needed, nchunks, absent, false)
                .unwrap()
                .is_empty()
        );

        // Long-needle pruning: prefetch ids are sorted and unique, zero-chunk and no-multi cases
        // plan no single probes and no disjoint probes; the wrapper equals plan -> load -> finish.
        let plan =
            plan_long_needle_posting_pruning(ts, meta, true, true, true, nchunks, needle, false);
        assert!(plan.prefetch_bids.windows(2).all(|w| w[0] < w[1]));
        assert!(plan.disjoint_probes.len() <= MAX_DISJOINT_LOCAL_PROBES);
        assert!(matches!(
            plan.single_plan,
            LongNeedleSinglePlan::Intersect(..)
        ));
        let zero_chunks =
            plan_long_needle_posting_pruning(ts, meta, true, true, false, 0, needle, false);
        assert!(matches!(
            zero_chunks.single_plan,
            LongNeedleSinglePlan::None
        ));
        let no_single =
            plan_long_needle_posting_pruning(ts, meta, true, false, false, nchunks, needle, false);
        assert!(matches!(no_single.single_plan, LongNeedleSinglePlan::None));
        assert!(no_single.prefetch_bids.is_empty() && no_single.disjoint_probes.is_empty());
        let prefetched = local.load_posting_buckets(&plan.prefetch_bids).unwrap();
        let (single_manual, disj_manual) = finish_long_needle_posting_pruning(
            local.toc(),
            ts,
            meta,
            &plan,
            &prefetched,
            &needed,
            nchunks,
        )
        .unwrap();
        let (single_wrap, disj_wrap) = prepare_long_needle_posting_pruning(
            &local, true, &needed, true, nchunks, needle, false,
        )
        .unwrap();
        assert_eq!(single_manual, single_wrap);
        assert_eq!(disj_manual.is_some(), disj_wrap.is_some());

        // Unified Case 4 planning: combined = surviving singles union multi chunks.
        let multi_bits = bits_for(&[9, 12]);
        let unified =
            plan_long_needle_unified_wave_cids(local.toc(), &[3, 6], &multi_bits, words).unwrap();
        assert_eq!(unified.multi_cids_len, 2);
        assert_eq!(unified.combined_cids, vec![3, 6, 9, 12]);
        assert_eq!(collect_set_bits(&unified.surviving_single_bits), vec![3, 6]);

        // The unified plan budgets the multi chunks only. A surviving single chunk whose `raw_len`
        // alone exceeds the budget does not fail the plan; an oversized multi chunk fails it with the
        // same `BoundsExceeded` as the pre-split `check_chunks_budget` call (`f073ea6`).
        let over_budget = u32::try_from(crate::format::MAX_BATCH_DECODED_BYTES + 1).unwrap();
        let mut single_over = local.toc().clone();
        single_over.chunks[3].raw_len = over_budget;
        assert!(
            plan_long_needle_unified_wave_cids(&single_over, &[3, 6], &multi_bits, words).is_ok()
        );
        let mut multi_over = local.toc().clone();
        multi_over.chunks[9].raw_len = over_budget;
        assert!(matches!(
            plan_long_needle_unified_wave_cids(&multi_over, &[3, 6], &multi_bits, words),
            Err(FormatError::BoundsExceeded {
                reason: "requested pack chunk bytes exceed MAX_BATCH_DECODED_BYTES",
            })
        ));

        // Chunk fetch: local (parallel and sequential) and non-local readers return the same bytes,
        // and the non-local path goes through `extract_fetched_chunks_for_long_needle`.
        let local_seq = fetch_chunks_for_long_needle(&local, &needed, 1, None).unwrap();
        let local_par = fetch_chunks_for_long_needle(&local, &needed, 4, None).unwrap();
        let remote_seq = fetch_chunks_for_long_needle(&remote, &needed, 1, None).unwrap();
        let remote_par = fetch_chunks_for_long_needle(&remote, &needed, 4, None).unwrap();
        assert_eq!(local_seq.len(), every_third.len());
        assert_eq!(local_seq, local_par);
        assert_eq!(local_seq, remote_seq);
        assert_eq!(local_seq, remote_par);
        let want: Vec<u32> = every_third.iter().map(|&c| c as u32).collect();
        let (fg, ff, dict) = remote.prepare_and_fetch_frames(&want).unwrap();
        let extracted =
            extract_fetched_chunks_for_long_needle(&remote, fg, ff, dict, want.len(), 1, None)
                .unwrap();
        assert_eq!(extracted, local_seq);

        let cancelled = Arc::new(crate::hooks::AtomicCancelFlag::new());
        cancelled.cancel();
        let cancel: Arc<dyn CancelFlag> = cancelled;
        assert!(matches!(
            fetch_chunks_for_long_needle(&remote, &needed, 1, Some(&cancel)),
            Err(FormatError::Cancelled)
        ));

        // Unified wave: the non-local path (fetched frames) matches the local parallel scan.
        let multi_cids: Vec<usize> = (0..nchunks).step_by(7).collect();
        let multi_wave_bits = bits_for(&multi_cids);
        let local_wave = scan_long_needle_unified_wave(
            &local,
            &[present_cid],
            &multi_wave_bits,
            true,
            words,
            needle,
            false,
            4,
            None,
            None,
        )
        .unwrap();
        let remote_wave = scan_long_needle_unified_wave(
            &remote,
            &[present_cid],
            &multi_wave_bits,
            true,
            words,
            needle,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(local_wave.any_single_matched);
        assert_eq!(
            local_wave.matched_single_bits,
            remote_wave.matched_single_bits
        );
        assert_eq!(
            local_wave.any_single_matched,
            remote_wave.any_single_matched
        );
        assert_eq!(local_wave.fetched_multi, remote_wave.fetched_multi);

        // Retained-chunk parity: with `retain` set, the non-local branches of step A and of the
        // unified wave return the same matches, retain the same chunk ids and keep the same bytes as
        // the local parallel branches.
        let retain_pack_id = [0x5Bu8; 16];
        let retain_cap = 1024 * 1024usize;
        let surviving: Vec<u32> = (100..130).collect();
        let step_a = |pack: &ChunkPackReader, threads: usize| {
            let retained = RetainedPackChunks::new(retain_cap);
            let (bits, any) = scan_short_needle_step_a(
                pack,
                &surviving,
                words,
                needle,
                false,
                threads,
                Some((retain_pack_id, &retained)),
                None,
                |_| SameFrameSiblings::empty(),
            )
            .unwrap();
            (bits, any, retained.into_map())
        };
        let (local_bits, local_any, local_retained) = step_a(&local, 4);
        let (remote_bits, remote_any, remote_retained) = step_a(&remote, 1);
        assert!(local_any && !local_retained.is_empty());
        assert_eq!(local_bits, remote_bits);
        assert_eq!(local_any, remote_any);
        let mut local_ids: Vec<_> = local_retained.keys().copied().collect();
        let mut remote_ids: Vec<_> = remote_retained.keys().copied().collect();
        local_ids.sort_unstable();
        remote_ids.sort_unstable();
        assert_eq!(local_ids, remote_ids);
        assert_eq!(local_retained, remote_retained);

        let unified = |pack: &ChunkPackReader, threads: usize| {
            let retained = RetainedPackChunks::new(retain_cap);
            let wave = scan_long_needle_unified_wave(
                pack,
                &[present_cid],
                &multi_wave_bits,
                true,
                words,
                needle,
                false,
                threads,
                Some((retain_pack_id, &retained)),
                None,
            )
            .unwrap();
            (
                wave.matched_single_bits,
                wave.any_single_matched,
                wave.fetched_multi,
                retained.into_map(),
            )
        };
        let (l_bits, l_any, l_multi, l_retained) = unified(&local, 4);
        let (r_bits, r_any, r_multi, r_retained) = unified(&remote, 1);
        assert!(l_any && !l_retained.is_empty());
        assert_eq!(l_bits, r_bits);
        assert_eq!(l_any, r_any);
        assert_eq!(l_multi, r_multi);
        assert_eq!(l_retained, r_retained);
    }

    #[test]
    fn cr01_boundary_and_window_plan_finish_splits_preserve_behavior() {
        let alphabet = b"abcdefghijklmnop0123456789";
        let needle =
            b"qxzw_EMPTY_MID_CHUNK_NEEDLE_SPANNING_LEFT_AND_RIGHT_CHUNKS_0123456789_ABCDEFGHIJKLMN";
        let mut chunk_l = vec![b'~'; 80];
        chunk_l.extend_from_slice(&needle[..42]);
        let mut chunk_r = needle[42..].to_vec();
        chunk_r.extend_from_slice(&[b'!'; 80]);
        let make_pack = |track: bool| -> (ChunkPackReader, [u32; 3]) {
            let opts = PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: 16 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Chunk,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            };
            let mut pb = ChunkPackBuilder::new([0xE9u8; 16], opts);
            if track {
                pb.enable_boundary_tracking();
            }
            let mut lfsr = 0xDEAD_BEEF_CAFE_1234u64;
            for _ in 0..320 {
                let mut chunk = vec![0u8; 256];
                for b in &mut chunk {
                    lfsr ^= lfsr << 13;
                    lfsr ^= lfsr >> 7;
                    lfsr ^= lfsr << 17;
                    *b = alphabet[(lfsr as usize) % alphabet.len()];
                }
                pb.intern_chunk(&chunk).unwrap();
            }
            let cid_l = pb.intern_chunk(&chunk_l).unwrap();
            let cid_empty = pb.intern_chunk(b"").unwrap();
            let cid_r = pb.intern_chunk(&chunk_r).unwrap();
            if track {
                pb.mark_boundary_chunks(&[cid_l, cid_empty, cid_r]);
            }
            let mut pack_bytes = Vec::new();
            pb.finish(&mut pack_bytes).unwrap();
            let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
            (pack, [cid_l, cid_empty, cid_r])
        };

        let (pack, [cid_l, cid_empty, cid_r]) = make_pack(true);
        let ts = pack.trigram_section_cached().unwrap();
        let ep = ts.edge_posting.as_ref().expect("TS03 must emit EB01");
        let ps = pack.postscript();

        // Window selection: the loaded-section helper matches the wrapper; no `>= 5 B` window -> None.
        let window = &needle[12..72];
        assert_eq!(
            select_best_short_window_with_trigram(Some(ts), window, false),
            select_best_short_window(&pack, window, false).unwrap()
        );
        assert_eq!(
            select_best_short_window_with_trigram(None, b"abc", false),
            None
        );
        assert_eq!(
            select_best_short_window(&pack, b"abc", false).unwrap(),
            None
        );

        // tiny_middle_sound_without_edge_table: `Some(true)`, `Some(false)` from EB01, `None` without EB01.
        assert_eq!(
            tiny_middle_sound_without_edge_table(ts, true, 0, 16),
            Some(true)
        );
        assert_eq!(
            tiny_middle_sound_without_edge_table(ts, false, 16, 16),
            Some(true)
        );
        assert_eq!(
            tiny_middle_sound_without_edge_table(ts, false, 0, 16),
            Some(false)
        );
        assert!(!tiny_middle_sound_for_window(&pack, ts, false, 0, 16).unwrap());
        // Without EB01 the answer needs the edge table: `None`, unless `no_edges` or `min >= w`.
        let mut ts_without_eb01 = ts.clone();
        ts_without_eb01.edge_posting = None;
        assert_eq!(
            tiny_middle_sound_without_edge_table(&ts_without_eb01, false, 0, 16),
            None
        );
        assert_eq!(
            tiny_middle_sound_without_edge_table(&ts_without_eb01, true, 0, 16),
            Some(true)
        );

        // lookup_edge_posting_boundary (wrapper) equals the staged plan -> eval -> finish run.
        fn kind(b: &EdgePostingBoundary) -> (u8, Option<Vec<u32>>) {
            match b {
                EdgePostingBoundary::Skip => (0, None),
                EdgePostingBoundary::Fallback => (1, None),
                EdgePostingBoundary::Candidates { cand_cids, .. } => (2, cand_cids.clone()),
            }
        }
        let staged = |ci: bool, max_out_cids: usize, with_table: bool| -> EdgePostingBoundary {
            let (probe_splits, split_plans, tail_bids, head_bids) = match plan_edge_posting_boundary(
                ps,
                ts,
                ep,
                window,
                ci,
                pack.supports_parallel_local_reads(),
            ) {
                EdgePostingBoundaryPlan::NeedBuckets {
                    probe_splits,
                    split_plans,
                    tail_bids,
                    head_bids,
                } => (probe_splits, split_plans, tail_bids, head_bids),
                EdgePostingBoundaryPlan::Skip => return EdgePostingBoundary::Skip,
                EdgePostingBoundaryPlan::Fallback => return EdgePostingBoundary::Fallback,
            };
            let (tail_buckets, head_buckets) = pack
                .load_edge_posting_buckets_both(&tail_bids, &head_bids)
                .unwrap();
            let (sides, aligned_splits, best_est) = match eval_edge_posting_boundary_buckets(
                pack.toc(),
                ep,
                probe_splits,
                split_plans,
                &tail_bids,
                &head_bids,
                &tail_buckets,
                &head_buckets,
            )
            .unwrap()
            {
                EdgePostingBucketsEval::Scored {
                    sides,
                    aligned_splits,
                    best_est,
                } => (sides, aligned_splits, best_est),
                EdgePostingBucketsEval::Skip => return EdgePostingBoundary::Skip,
                EdgePostingBucketsEval::Fallback => return EdgePostingBoundary::Fallback,
            };
            let table = with_table.then(|| pack.read_edge_table_flat().unwrap());
            finish_edge_posting_boundary(
                pack.toc(),
                sides,
                aligned_splits,
                best_est,
                ci,
                max_out_cids,
                table.as_deref(),
            )
        };
        for &ci in &[false, true] {
            // `max_out_cids == 0`: a best split costs at least 1 chunk, so nothing is collected.
            let zero = staged(ci, 0, true);
            if let EdgePostingBoundary::Candidates { cand_cids, .. } = &zero {
                assert!(cand_cids.is_none());
            }
            assert_eq!(
                kind(&lookup_edge_posting_boundary(&pack, ts, ep, window, ci, 0).unwrap()),
                kind(&zero)
            );

            // `max_out_cids > 0`: refining against the edge table only narrows the candidates.
            let refined = kind(&staged(ci, 2_048, true));
            let unrefined = kind(&staged(ci, 2_048, false));
            assert_eq!(
                kind(&lookup_edge_posting_boundary(&pack, ts, ep, window, ci, 2_048).unwrap()),
                refined
            );
            if let (Some(r), Some(u)) = (&refined.1, &unrefined.1) {
                assert!(r.iter().all(|c| u.contains(c)));
            }
        }

        // plan_main_pb02_boundary_filter: disabled or too-short inputs plan None; otherwise the
        // finish helper matches the wrapper.
        assert!(matches!(
            plan_main_pb02_boundary_filter(false, ps, ts, window, false),
            MainPb02BoundaryPlan::None
        ));
        assert!(matches!(
            plan_main_pb02_boundary_filter(true, ps, ts, b"abc", false),
            MainPb02BoundaryPlan::None
        ));
        let via_wrapper = build_boundary_pair_filter_from_main_pb02(&pack, ts, window, false)
            .unwrap()
            .map(|(filter, _)| matches!(filter, BoundaryPairFilter::RejectAll));
        match plan_main_pb02_boundary_filter(true, ps, ts, window, false) {
            MainPb02BoundaryPlan::None => panic!("a window with trigram probes must not plan None"),
            MainPb02BoundaryPlan::RejectAll => assert_eq!(via_wrapper, Some(true)),
            MainPb02BoundaryPlan::NeedBuckets {
                probe_splits,
                split_plans,
                all_bids,
            } => {
                let buckets = if all_bids.is_empty() {
                    Vec::new()
                } else {
                    pack.load_posting_buckets(&all_bids).unwrap()
                };
                let via_finish = finish_main_pb02_boundary_filter(
                    pack.toc(),
                    ts,
                    probe_splits,
                    split_plans,
                    &all_bids,
                    &buckets,
                )
                .unwrap()
                .map(|(filter, _)| matches!(filter, BoundaryPairFilter::RejectAll));
                assert_eq!(via_finish, via_wrapper);
            }
        }

        // precheck_sieve_boundary_filter: the pre-load answers.
        assert!(matches!(
            precheck_sieve_boundary_filter(&BoundaryPairFilter::RejectAll, &[]),
            Some(SievedBoundary::Skip)
        ));
        let no_splits = BoundaryPairFilter::Sides {
            granularity: PackPostingGranularity::Chunk,
            splits: Vec::new(),
            unindexed_frames: Vec::new(),
        };
        assert!(matches!(
            precheck_sieve_boundary_filter(&no_splits, &[]),
            Some(SievedBoundary::Fallback)
        ));
        let mut aligned = build_boundary_probe_splits(window, false);
        assert!(
            !aligned.is_empty(),
            "the window must yield boundary probe splits"
        );
        aligned.truncate(1);
        let one_split = BoundaryPairFilter::Sides {
            granularity: PackPostingGranularity::Chunk,
            splits: vec![(BoundarySideFilter::All, BoundarySideFilter::All)],
            unindexed_frames: Vec::new(),
        };
        assert!(precheck_sieve_boundary_filter(&one_split, &aligned).is_none());
        assert!(matches!(
            precheck_sieve_boundary_filter(&one_split, &[]),
            Some(SievedBoundary::Fallback)
        ));
        let unindexed = BoundaryPairFilter::Sides {
            granularity: PackPostingGranularity::Chunk,
            splits: vec![(BoundarySideFilter::All, BoundarySideFilter::All)],
            unindexed_frames: vec![0],
        };
        assert!(matches!(
            precheck_sieve_boundary_filter(&unindexed, &aligned),
            Some(SievedBoundary::Fallback)
        ));

        // match_edge_pairs_with_table equals the wrapper; empty and cancelled calls return early.
        let pairs = vec![(cid_l, cid_r), (cid_l, cid_empty), (cid_empty, cid_r)];
        for &ci in &[false, true] {
            let via_wrapper =
                match_edge_pairs_for_window(&pack, pairs.clone(), window, ci, 1, None).unwrap();
            let via_table = match_edge_pairs_with_table(
                pack.read_edge_table_flat().unwrap(),
                pairs.clone(),
                window,
                ci,
                1,
                None,
            )
            .unwrap();
            assert_eq!(via_table, via_wrapper);
            assert!(
                match_edge_pairs_with_table(
                    pack.read_edge_table_flat().unwrap(),
                    Vec::new(),
                    window,
                    ci,
                    1,
                    None,
                )
                .unwrap()
                .is_empty()
            );
        }
        let flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
        flag.cancel();
        let cancel: Arc<dyn CancelFlag> = flag;
        assert!(matches!(
            match_edge_pairs_with_table(
                pack.read_edge_table_flat().unwrap(),
                pairs,
                window,
                false,
                1,
                Some(&cancel),
            ),
            Err(FormatError::Cancelled)
        ));
    }

    #[test]
    fn sieve_boundary_filter_eliminates_single_chunk_noise_and_preserves_true_boundary_matches() {
        for gran in [
            PackPostingGranularity::Chunk,
            PackPostingGranularity::Block16,
            PackPostingGranularity::Frame,
        ] {
            let mut pb = ChunkPackBuilder::new(
                [0xE9u8; 16],
                PackWriteOptions {
                    codec: Codec::Zstd,
                    zstd_level: 1,
                    target_frame_raw_bytes: 8 * 1024,
                    enable_trigram_skip: true,
                    posting_granularity: gran,
                    compress_toc_lz4: false,
                    write_threads: 1,
                    ..PackWriteOptions::default()
                },
            );
            pb.enable_boundary_tracking();

            // 1. Hundreds of single-chunk chunks carrying boundary halves for "photosynthesis"
            //    and "programación" (single chunks have empty EdgeTable head/tail).
            //    Keep left-half chunks, right-half chunks, and neutral filler chunks in separate
            //    frames so Frame-granularity postings do not drop all trigrams as ubiquitous.
            for i in 0..160u32 {
                let s1 = format!("single_left_{i:04}_photosyn_programac_{}", "x".repeat(120));
                let _ = pb.intern_chunk(s1.as_bytes()).unwrap();
            }
            for i in 0..160u32 {
                let s2 = format!("single_right_{i:04}_ynthesis_amación_{}", "y".repeat(120));
                let _ = pb.intern_chunk(s2.as_bytes()).unwrap();
            }
            for i in 0..160u32 {
                let neutral = format!("neutral_filler_{i:04}_{}", "n".repeat(140));
                let _ = pb.intern_chunk(neutral.as_bytes()).unwrap();
            }

            // Also add multi-chunk noise pairs whose *interior* (not tail/head!) holds halves of
            // "noiseleft_noiseright" so EdgeBloom allows them, proving EdgeTable sieve skips them.
            let nl = format!(
                "mid_noiseleft_{}_end_pad_{}",
                "a".repeat(80),
                "z".repeat(80)
            );
            let nr = format!(
                "start_pad_{}_mid_noiseright_{}",
                "b".repeat(80),
                "w".repeat(80)
            );
            let cid_nl = pb.intern_chunk(nl.as_bytes()).unwrap();
            let cid_nr = pb.intern_chunk(nr.as_bytes()).unwrap();
            pb.mark_boundary_chunks(&[cid_nl, cid_nr]);

            // 2. True boundary matches:
            //    (a) ASCII "photosynthesis"
            let ascii_l = format!("{}photosyn", "p".repeat(80));
            let ascii_r = format!("thesis{}", "q".repeat(80));
            let cid_asc_l = pb.intern_chunk(ascii_l.as_bytes()).unwrap();
            let cid_asc_r = pb.intern_chunk(ascii_r.as_bytes()).unwrap();
            pb.mark_boundary_chunks(&[cid_asc_l, cid_asc_r]);

            //    (b) Unicode ILIKE: Spanish "programación", Cyrillic "привет", CJK "人工智能"
            let es_l = format!("{}PROGRAMA", "m".repeat(80));
            let es_r = format!("CIÓN{}", "n".repeat(80));
            let cid_es_l = pb.intern_chunk(es_l.as_bytes()).unwrap();
            let cid_es_r = pb.intern_chunk(es_r.as_bytes()).unwrap();
            pb.mark_boundary_chunks(&[cid_es_l, cid_es_r]);

            let ru_l = format!("{}ПРИ", "r".repeat(80));
            let ru_r = format!("ВЕТ{}", "t".repeat(80));
            let cid_ru_l = pb.intern_chunk(ru_l.as_bytes()).unwrap();
            let cid_ru_r = pb.intern_chunk(ru_r.as_bytes()).unwrap();
            pb.mark_boundary_chunks(&[cid_ru_l, cid_ru_r]);

            let zh_l = format!("{}人工", "u".repeat(80));
            let zh_r = format!("智能{}", "v".repeat(80));
            let cid_zh_l = pb.intern_chunk(zh_l.as_bytes()).unwrap();
            let cid_zh_r = pb.intern_chunk(zh_r.as_bytes()).unwrap();
            pb.mark_boundary_chunks(&[cid_zh_l, cid_zh_r]);

            //    (c) 63-byte UTF-8 boundary cut right before the matched left/right Unicode edge:
            //        Put 4-byte '🚀' straddling byte -63 of tail(left) and byte +63 of head(right)!
            //        Ensure 'PROGRA' is at the very end and '🚀' straddles the 63-byte tail start,
            //        and "MACIÓN" (7 bytes) + 54*'c' (61 bytes) puts '🚀' across byte 63 of head(right).
            let cut_l_str = format!("{}🚀{}PROGRA", "a".repeat(80), "b".repeat(55));
            let cut_r_str = format!("MACIÓN{}🚀{}", "c".repeat(54), "d".repeat(80));
            let cid_cut_l = pb.intern_chunk(cut_l_str.as_bytes()).unwrap();
            let cid_cut_r = pb.intern_chunk(cut_r_str.as_bytes()).unwrap();
            pb.mark_boundary_chunks(&[cid_cut_l, cid_cut_r]);

            let mut pack_bytes = Vec::new();
            pb.finish(&mut pack_bytes).unwrap();
            let pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();

            // Noise-only query must sieve down to Skip!
            let (bf_noise, splits_noise) =
                build_boundary_pair_filter_with_splits(&pack, b"noiseleft_noiseright", false)
                    .unwrap()
                    .expect("noise filter");
            let sieved_noise = sieve_boundary_filter_with_edge_table(
                &pack,
                &bf_noise,
                &splits_noise,
                false,
                65_536,
                2_048,
            )
            .unwrap();
            assert!(
                matches!(sieved_noise, SievedBoundary::Skip),
                "gran={gran:?} expected SievedBoundary::Skip for single-chunk / interior-only noise"
            );

            // True boundary matches must survive!
            let cases: &[(&[u8], bool, u32, u32, &str)] = &[
                (b"photosynthesis", false, cid_asc_l, cid_asc_r, "ascii"),
                (
                    "programación".as_bytes(),
                    true,
                    cid_es_l,
                    cid_es_r,
                    "es ilike",
                ),
                ("привет".as_bytes(), true, cid_ru_l, cid_ru_r, "ru ilike"),
                ("人工智能".as_bytes(), true, cid_zh_l, cid_zh_r, "zh ilike"),
                (
                    "programación".as_bytes(),
                    true,
                    cid_cut_l,
                    cid_cut_r,
                    "63B utf8 cut",
                ),
            ];
            for &(needle, ci, exp_l, exp_r, label) in cases {
                let (bf, splits) = build_boundary_pair_filter_with_splits(&pack, needle, ci)
                    .unwrap()
                    .expect("true boundary filter");
                let sieved =
                    sieve_boundary_filter_with_edge_table(&pack, &bf, &splits, ci, 65_536, 2_048)
                        .unwrap();
                let SievedBoundary::Candidates(cids) = sieved else {
                    panic!("gran={gran:?} {label}: expected SievedBoundary::Candidates");
                };
                assert!(
                    cids.contains(&exp_l) || cids.contains(&exp_r),
                    "gran={gran:?} {label}: missing boundary pair ({exp_l}, {exp_r}) in {cids:?}"
                );
            }
        }
    }

    /// Counting reader for the `CR01` stepper tests. `gets` counts ranges, `waves` counts read calls
    /// (`read_range` or `read_ranges`), and `edge_reads` counts ranges that overlap the edge table.
    struct Cr01CountingReader {
        data: Bytes,
        remote: bool,
        parallel_local: bool,
        edge_range: Range<u64>,
        gets: AtomicUsize,
        waves: AtomicUsize,
        edge_reads: AtomicUsize,
    }

    impl Cr01CountingReader {
        fn new(data: Bytes, remote: bool, parallel_local: bool, edge_range: Range<u64>) -> Self {
            Self {
                data,
                remote,
                parallel_local,
                edge_range,
                gets: AtomicUsize::new(0),
                waves: AtomicUsize::new(0),
                edge_reads: AtomicUsize::new(0),
            }
        }

        fn reset(&self) {
            self.gets.store(0, Ordering::SeqCst);
            self.waves.store(0, Ordering::SeqCst);
            self.edge_reads.store(0, Ordering::SeqCst);
        }

        /// `(gets, waves, edge_reads)` since the last `reset`.
        fn counts(&self) -> (usize, usize, usize) {
            (
                self.gets.load(Ordering::SeqCst),
                self.waves.load(Ordering::SeqCst),
                self.edge_reads.load(Ordering::SeqCst),
            )
        }

        fn slice(&self, range: &Range<u64>) -> Bytes {
            self.gets.fetch_add(1, Ordering::SeqCst);
            if range.start < self.edge_range.end && range.end > self.edge_range.start {
                self.edge_reads.fetch_add(1, Ordering::SeqCst);
            }
            self.data.slice(range.start as usize..range.end as usize)
        }
    }

    impl crate::io::RangeReader for Cr01CountingReader {
        fn file_len(&self) -> u64 {
            self.data.len() as u64
        }
        fn is_remote(&self) -> bool {
            self.remote
        }
        fn supports_parallel_local_reads(&self) -> bool {
            self.parallel_local
        }
        fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
            self.waves.fetch_add(1, Ordering::SeqCst);
            Ok(self.slice(&range))
        }
        fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
            self.waves.fetch_add(1, Ordering::SeqCst);
            Ok(ranges.iter().map(|r| self.slice(r)).collect())
        }
    }

    /// Drives a `Cr01PackPlanStepper` to completion over `pack`, as `prepare_cr01_pack_plan` does.
    fn drive_cr01_stepper(
        pack: &ChunkPackReader,
        needle: &[u8],
        case_insensitive: bool,
        read_threads: usize,
    ) -> Result<Option<Cr01PackPlan>, FormatError> {
        let mut stepper = Cr01PackPlanStepper::new(
            needle.to_vec(),
            case_insensitive,
            read_threads,
            pack.is_remote(),
            pack.retained_tail_start(),
        );
        let mut wave = stepper.step(pack, None)?;
        while let PackSearchWave::NeedRanges(ranges) = wave {
            let bufs = pack.read_pack_ranges_raw(&ranges)?;
            stepper.feed(bufs)?;
            wave = stepper.step(pack, None)?;
        }
        Ok(stepper.into_result())
    }

    /// Compile-time check: the stepper is `Send + 'static` (no borrows, no lock held across a yield).
    #[cfg(all(test, not(target_arch = "wasm32")))]
    const _: fn() = || {
        fn assert_send_static<T: Send + 'static>() {}
        assert_send_static::<Cr01PackPlanStepper>();
    };

    /// A copy of `base`'s TOC whose `TS03` has no `EB01` edge posting index, so the boundary skips the
    /// edge posting (3a) and reaches the main `PB02` filter (3b) or the Wave 2.5 edge table check.
    /// Test-only seam: `PackToc::clone` carries over a loaded `trigram_cache`, so the cache is set on
    /// a fresh clone that has none, before any reader uses it.
    fn toc_without_edge_posting(ts_source: &ChunkPackReader, pristine: &PackToc) -> PackToc {
        let mut ts = ts_source.trigram_section_cached().unwrap().clone();
        ts.edge_posting = None;
        let toc = pristine.clone();
        assert!(
            toc.trigram_cache.get().is_none(),
            "pristine TOC must have no loaded trigram section"
        );
        assert!(toc.trigram_cache.set(ts).is_ok());
        toc
    }

    /// Runs `needle` over `toc` through the 4-thread local legacy reference and through the stepper on a
    /// cold remote reader (4 threads) and a local single-threaded reader. Returns the reference plan and
    /// counts, then `(plan, counts)` for remote and for local single-threaded.
    #[allow(clippy::type_complexity)]
    fn run_cr01_modes(
        data: &Bytes,
        toc: &PackToc,
        edge: &Range<u64>,
        needle: &[u8],
        case_insensitive: bool,
    ) -> (
        Option<Cr01PackPlan>,
        (usize, usize, usize),
        (Option<Cr01PackPlan>, (usize, usize, usize)),
        (Option<Cr01PackPlan>, (usize, usize, usize)),
    ) {
        let ref_reader = Arc::new(Cr01CountingReader::new(
            data.clone(),
            false,
            true,
            edge.clone(),
        ));
        let ref_pack =
            ChunkPackReader::open_with_toc(ref_reader.clone(), Arc::new(toc.clone())).unwrap();
        let reference =
            prepare_cr01_pack_plan(&ref_pack, needle, case_insensitive, 4, None).unwrap();
        let ref_counts = ref_reader.counts();
        let mut out = Vec::new();
        for (remote, parallel, threads) in [(true, false, 4usize), (false, true, 1usize)] {
            let reader = Arc::new(Cr01CountingReader::new(
                data.clone(),
                remote,
                parallel,
                edge.clone(),
            ));
            let pack =
                ChunkPackReader::open_with_toc(reader.clone(), Arc::new(toc.clone())).unwrap();
            reader.reset();
            let plan = drive_cr01_stepper(&pack, needle, case_insensitive, threads).unwrap();
            out.push((plan, reader.counts()));
        }
        let local = out.pop().unwrap();
        let remote = out.pop().unwrap();
        (reference, ref_counts, remote, local)
    }

    #[test]
    fn cr01_pack_plan_stepper_parity_and_exact_wave_counts() {
        let pack_id = [0xC1u8; 16];
        let (gran, cap, _) = PackPostingGranularity::parse_mode("frame16");
        let opts = PackWriteOptions {
            codec: Codec::Zstd,
            zstd_level: 1,
            target_frame_raw_bytes: cap.unwrap_or(16 * 1024),
            max_frame_raw_bytes_cap: cap,
            enable_trigram_skip: true,
            posting_granularity: gran,
            compress_toc_lz4: false,
            write_threads: 1,
            ..PackWriteOptions::default()
        };
        let mut pb = ChunkPackBuilder::new(pack_id, opts);
        pb.enable_boundary_tracking();
        for i in 0..160u32 {
            let s1 = format!("single_left_{i:04}_photosyn_programac_{}", "x".repeat(120));
            pb.intern_chunk(s1.as_bytes()).unwrap();
        }
        for i in 0..160u32 {
            let s2 = format!("single_right_{i:04}_ynthesis_amación_{}", "y".repeat(120));
            pb.intern_chunk(s2.as_bytes()).unwrap();
        }
        for i in 0..40u32 {
            let neutral = format!("neutral_filler_{i:04}_{}", "n".repeat(140));
            pb.intern_chunk(neutral.as_bytes()).unwrap();
        }
        pb.intern_chunk(b"ab").unwrap();
        let cid_nl = pb
            .intern_chunk(
                format!(
                    "mid_noiseleft_{}_end_pad_{}",
                    "a".repeat(80),
                    "z".repeat(80)
                )
                .as_bytes(),
            )
            .unwrap();
        let cid_nr = pb
            .intern_chunk(
                format!(
                    "start_pad_{}_mid_noiseright_{}",
                    "b".repeat(80),
                    "w".repeat(80)
                )
                .as_bytes(),
            )
            .unwrap();
        pb.mark_boundary_chunks(&[cid_nl, cid_nr]);
        for (left, right) in [
            (
                format!("{}photosyn", "p".repeat(80)),
                format!("thesis{}", "q".repeat(80)),
            ),
            (
                format!("{}PROGRAMA", "m".repeat(80)),
                format!("CIÓN{}", "n".repeat(80)),
            ),
            (
                format!("{}KELV", "u".repeat(80)),
                format!("INſTR{}", "v".repeat(80)),
            ),
        ] {
            let l = pb.intern_chunk(left.as_bytes()).unwrap();
            let r = pb.intern_chunk(right.as_bytes()).unwrap();
            pb.mark_boundary_chunks(&[l, r]);
        }
        let mut eb_bytes = Vec::new();
        pb.finish(&mut eb_bytes).unwrap();
        let eb_data = Bytes::from(eb_bytes);
        let eb_base = ChunkPackReader::open(Arc::new(SliceReader::new(eb_data.to_vec()))).unwrap();
        let eb_ps = *eb_base.postscript();
        assert!(eb_ps.edge_table_len > 0, "fixture must carry an edge table");
        let eb_edge = eb_ps.edge_table_off..eb_ps.edge_table_off + u64::from(eb_ps.edge_table_len);
        let eb_toc = eb_base.toc().clone();

        // Dictionary-compressed pack: its frames use a pack dictionary.
        let dict_opts = PackWriteOptions {
            codec: Codec::Zstd,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            ..PackWriteOptions::default()
        };
        let mut dict_builder = ChunkPackBuilder::new_with_dict([0xC2u8; 16], dict_opts);
        for i in 0..2600u32 {
            let body = format!(
                "{{\"row\":{i},\"model\":\"gpt-trace\",\"text\":\"{}NEEDLE_{i:05}_TOKEN{}\"}}",
                "lorem ipsum dolor sit amet consectetur ".repeat(24),
                "y".repeat((i % 7) as usize)
            );
            dict_builder.intern_chunk(body.as_bytes()).unwrap();
        }
        let mut dict_bytes = Vec::new();
        dict_builder.finish(&mut dict_bytes).unwrap();
        let dict_data = Bytes::from(dict_bytes);
        let dict_base =
            ChunkPackReader::open(Arc::new(SliceReader::new(dict_data.to_vec()))).unwrap();
        assert!(
            dict_base
                .toc()
                .frames
                .iter()
                .any(|f| f.flags & crate::format::PACK_FRAME_FLAG_USES_DICT != 0),
            "dictionary fixture must have frames that use the dictionary"
        );
        let dict_toc = dict_base.toc().clone();

        // Plain pack: default posting granularity (chunk-level), with its own edge table.
        let mut plain_builder = ChunkPackBuilder::new(
            [0xC3u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                target_frame_raw_bytes: 16 * 1024,
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );
        for i in 0..320u32 {
            let row = format!("plain_row_{i:04}_photosyn_thesis_{}", "r".repeat(140));
            plain_builder.intern_chunk(row.as_bytes()).unwrap();
        }
        let mut plain_bytes = Vec::new();
        plain_builder.finish(&mut plain_bytes).unwrap();
        let plain_data = Bytes::from(plain_bytes);
        let plain_base =
            ChunkPackReader::open(Arc::new(SliceReader::new(plain_data.to_vec()))).unwrap();
        let plain_ps = *plain_base.postscript();
        assert!(
            plain_ps.edge_table_len > 0,
            "plain fixture must carry an edge table"
        );
        let plain_edge =
            plain_ps.edge_table_off..plain_ps.edge_table_off + u64::from(plain_ps.edge_table_len);
        let plain_toc = plain_base.toc().clone();

        let long_absent = format!("{}absent_long_boundary{}", "j".repeat(60), "k".repeat(60));
        let long_hit = format!("{}photosynthesis{}", "p".repeat(70), "q".repeat(70));
        let long_absent_bytes = long_absent.into_bytes();
        let long_hit_bytes = long_hit.into_bytes();
        let eb_needles: Vec<(Vec<u8>, bool)> = vec![
            (b"photosynthesis".to_vec(), false),
            ("programación".as_bytes().to_vec(), true),
            (b"kelvinstr".to_vec(), true),
            (b"zzz_absent_needle_qq".to_vec(), false),
            (b"phot".to_vec(), false),
            (long_absent_bytes.clone(), false),
            (long_hit_bytes.clone(), false),
        ];
        let plain_needles: Vec<(Vec<u8>, bool)> = vec![
            (b"photosynthesis".to_vec(), false),
            (b"plain_row_0042".to_vec(), false),
        ];
        let dict_needles: Vec<(Vec<u8>, bool)> = vec![
            (b"NEEDLE_00042_TOKEN".to_vec(), false),
            (b"needle_00042_token".to_vec(), true),
        ];

        // Records (label, plan, gets, waves, edge_reads) so counts are inspectable on failure.
        type Record = (String, Option<Cr01PackPlan>, (usize, usize, usize));
        let mut records: Vec<Record> = Vec::new();

        for (label, data, toc, edge, needles) in [
            ("eb", &eb_data, &eb_toc, eb_edge.clone(), &eb_needles),
            ("plain", &plain_data, &plain_toc, plain_edge, &plain_needles),
            ("dict", &dict_data, &dict_toc, 0..0, &dict_needles),
        ] {
            for (needle, ci) in needles.iter().map(|(n, c)| (n.as_slice(), *c)) {
                let tag = format!("{label}:{}", String::from_utf8_lossy(needle));
                // Legacy reference: local parallel `prepare_cr01_pack_plan` with 4 threads.
                let ref_reader = Arc::new(Cr01CountingReader::new(
                    data.clone(),
                    false,
                    true,
                    edge.clone(),
                ));
                let ref_pack =
                    ChunkPackReader::open_with_toc(ref_reader.clone(), Arc::new(toc.clone()))
                        .unwrap();
                let reference = prepare_cr01_pack_plan(&ref_pack, needle, ci, 4, None).unwrap();
                let legacy_counts = ref_reader.counts();

                // Stepper over a cold remote reader (4 threads) and a local single-threaded reader.
                for (mode, remote, parallel, threads, warm) in [
                    ("remote-cold", true, false, 4usize, false),
                    ("remote-warm", true, false, 4usize, true),
                    ("local-t1", false, true, 1usize, false),
                ] {
                    let reader = Arc::new(Cr01CountingReader::new(
                        data.clone(),
                        remote,
                        parallel,
                        edge.clone(),
                    ));
                    let pack =
                        ChunkPackReader::open_with_toc(reader.clone(), Arc::new(toc.clone()))
                            .unwrap();
                    if warm {
                        // Warm: the `FlatEdgeTable` is already cached before the measured run.
                        pack.read_edge_table_flat().unwrap();
                    }
                    reader.reset();
                    let plan = drive_cr01_stepper(&pack, needle, ci, threads).unwrap();
                    assert_eq!(
                        plan, reference,
                        "{tag} {mode}: stepper plan must match legacy"
                    );
                    let counts = reader.counts();
                    if mode == "local-t1" {
                        // Local single-threaded stepper: never more waves than the legacy local path,
                        // and the same `FlatEdgeTable` reads.
                        assert!(
                            counts.1 <= legacy_counts.1,
                            "{tag} {mode}: waves {counts:?} vs legacy {legacy_counts:?}"
                        );
                        assert_eq!(counts.2, legacy_counts.2, "{tag} {mode}: edge reads");
                    }
                    records.push((format!("{tag} {mode}"), plan, counts));
                }
            }
        }

        // Exact `(gets, waves, edge_reads)` per run, in the order of `records`.
        let expected: [(usize, usize, usize); 33] = [
            (3, 3, 1),
            (3, 3, 0),
            (20, 4, 1), // eb: photosynthesis
            (3, 3, 1),
            (3, 3, 0),
            (22, 4, 1), // eb: programación (ILIKE)
            (2, 2, 0),
            (2, 2, 0),
            (6, 3, 1), // eb: kelvinstr (ILIKE k/s folding)
            (1, 1, 0),
            (1, 1, 0),
            (1, 1, 0), // eb: absent short needle
            (2, 2, 0),
            (2, 2, 0),
            (3, 2, 0), // eb: 4-byte needle (no plan)
            (1, 1, 0),
            (1, 1, 0),
            (1, 1, 0), // eb: absent long needle
            (3, 3, 0),
            (3, 3, 0),
            (16, 4, 1), // eb: long needle with a window hit
            (1, 1, 0),
            (1, 1, 0),
            (1, 1, 0), // plain: photosynthesis
            (3, 3, 1),
            (3, 3, 0),
            (20, 4, 1), // plain: row needle
            (5, 3, 0),
            (4, 3, 0),
            (22, 4, 0), // dict: NEEDLE_00042_TOKEN
            (5, 3, 0),
            (4, 3, 0),
            (22, 4, 0), // dict: ILIKE needle_00042_token
        ];
        assert_eq!(records.len(), expected.len());
        for ((label, _, counts), want) in records.iter().zip(expected) {
            assert_eq!(*counts, want, "{label}: (gets, waves, edge_reads)");
        }

        // Uniform stepper contract, on a fresh cold remote pack and the `photosynthesis` needle.
        let needle = b"photosynthesis";
        let fresh = || {
            let reader = Arc::new(Cr01CountingReader::new(
                eb_data.clone(),
                true,
                false,
                eb_edge.clone(),
            ));
            let pack =
                ChunkPackReader::open_with_toc(reader.clone(), Arc::new(eb_toc.clone())).unwrap();
            (reader, pack)
        };
        let new_stepper = |pack: &ChunkPackReader| {
            Cr01PackPlanStepper::new(
                needle.to_vec(),
                false,
                4,
                pack.is_remote(),
                pack.retained_tail_start(),
            )
        };
        let wave_ranges = |w: PackSearchWave| match w {
            PackSearchWave::NeedRanges(r) => r,
            PackSearchWave::Done => panic!("expected a pack wave"),
        };

        // feed before any wave is awaiting: `Corrupt`, state restored, the stepper still runs.
        {
            let (_reader, pack) = fresh();
            let mut st = new_stepper(&pack);
            assert!(matches!(
                st.feed(Vec::new()),
                Err(FormatError::Corrupt { .. })
            ));
            let first = wave_ranges(st.step(&pack, None).unwrap());
            assert_eq!(first.len(), 1, "the first wave is the TS03 range");

            // step while awaiting: the same wave again, with no reads issued.
            let before = _reader.counts();
            assert_eq!(wave_ranges(st.step(&pack, None).unwrap()), first);
            assert_eq!(_reader.counts(), before);

            // Wrong buffer count: `Corrupt`, and the stepper is sticky `Failed`.
            assert!(matches!(
                st.feed(vec![Bytes::new(), Bytes::new()]),
                Err(FormatError::Corrupt { .. })
            ));
            assert!(matches!(
                st.step(&pack, None),
                Err(FormatError::Corrupt { .. })
            ));

            // Debug logs only the state and counts, never the needle bytes.
            let dbg = format!("{st:?}");
            assert!(!dbg.contains("photosynthesis"), "{dbg}");
            assert!(dbg.contains("needle_len"), "{dbg}");
        }

        // Wrong buffer length: `Corrupt`, sticky `Failed`.
        {
            let (_reader, pack) = fresh();
            let mut st = new_stepper(&pack);
            let first = wave_ranges(st.step(&pack, None).unwrap());
            let len = (first[0].end - first[0].start) as usize + 1;
            assert!(matches!(
                st.feed(vec![Bytes::from(vec![0u8; len])]),
                Err(FormatError::Corrupt { .. })
            ));
            assert!(matches!(
                st.step(&pack, None),
                Err(FormatError::Corrupt { .. })
            ));
        }

        // Cancel between two waves: the next working entry fails with `Cancelled`, then sticky `Failed`.
        {
            let (_reader, pack) = fresh();
            let flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
            let cancel: Arc<dyn CancelFlag> = flag.clone();
            let mut st = new_stepper(&pack);
            let first = wave_ranges(st.step(&pack, Some(&cancel)).unwrap());
            let bufs = pack.read_pack_ranges_raw(&first).unwrap();
            flag.cancel();
            // While awaiting, `step` returns the wave before it checks `cancel`.
            assert_eq!(wave_ranges(st.step(&pack, Some(&cancel)).unwrap()), first);
            st.feed(bufs).unwrap();
            assert!(matches!(
                st.step(&pack, Some(&cancel)),
                Err(FormatError::Cancelled)
            ));
            assert!(matches!(
                st.step(&pack, Some(&cancel)),
                Err(FormatError::Corrupt { .. })
            ));
        }

        // Case 3b: no `EB01` posting index, so the boundary is the main `PB02` filter.
        let eb_no_edge_toc = toc_without_edge_posting(&eb_base, &eb_toc);
        let (rp, rc, (sp, sc), (lp, lc)) = run_cr01_modes(
            &eb_data,
            &eb_no_edge_toc,
            &eb_edge,
            b"photosynthesis",
            false,
        );
        assert!(
            rp.is_some(),
            "reference: the main PB02 filter accepts the boundary"
        );
        // Remote: the main PB02 filter needs local reads, so the boundary is `Ok(None)`. The only read
        // is the surviving-chunk PB02 bucket, which comes before the boundary.
        assert_eq!(sp, None, "remote >= 6 B without EB01 is Ok(None)");
        assert_eq!(sc, (1, 1, 0), "remote 3b: no boundary GETs");
        // Local single-threaded: falls through to the main PB02 filter and the FlatEdgeTable sieve.
        assert_eq!(lp, rp, "local 3b: same result as the 4-thread reference");
        assert_eq!(lc, (11, 3, 1), "local 3b: (gets, waves, edge_reads)");
        assert!(
            lc.1 <= rc.1,
            "local 3b: waves are not merged beyond the reference"
        );
        assert_eq!(rc, (11, 10, 1));

        // RejectAll: both boundary sides are rejected by blooms and PB02 without any read.
        let needle_reject = b"zzzqqq_absent_nowhere";
        let (rp, rc, (sp, sc), (lp, lc)) =
            run_cr01_modes(&eb_data, &eb_no_edge_toc, &eb_edge, needle_reject, false);
        let ts = eb_no_edge_toc.trigram_cache.get().unwrap();
        assert!(matches!(
            plan_main_pb02_boundary_filter(true, eb_base.postscript(), ts, needle_reject, false),
            MainPb02BoundaryPlan::RejectAll
        ));
        let skip_plan = Some(Cr01PackPlan::Short {
            matched_cids: Vec::new(),
            boundary: Cr01BoundaryPlan::Skip,
        });
        assert_eq!(rp, skip_plan, "reference: RejectAll is Skip");
        assert_eq!(sp, skip_plan, "remote RejectAll is Skip");
        assert_eq!(lp, skip_plan, "local RejectAll is Skip");
        assert_eq!(
            (rc, sc, lc),
            ((0, 0, 0), (0, 0, 0), (0, 0, 0)),
            "RejectAll: no FlatEdgeTable or PB02 GETs"
        );

        // Case 4 sound: `min_middle` is `u32::MAX` on the EB01 fixture, so the tiny-middle check loads the
        // edge table and accepts the window. Remote stays `Ok(None)` at the boundary, as in case 3b.
        let (rp, rc, (sp, sc), (lp, lc)) = run_cr01_modes(
            &eb_data,
            &eb_no_edge_toc,
            &eb_edge,
            &long_absent_bytes,
            false,
        );
        assert!(rp.is_some());
        assert_eq!((rc, sc, lc), ((1, 1, 1), (1, 1, 1), (1, 1, 1)));
        assert_eq!(sp, rp, "sound long absent: remote parity");
        assert_eq!(lp, rp, "sound long absent: local parity");

        let (rp, rc, (sp, sc), (lp, lc)) =
            run_cr01_modes(&eb_data, &eb_no_edge_toc, &eb_edge, &long_hit_bytes, false);
        assert!(rp.is_some());
        assert_eq!(rc, (14, 14, 1));
        assert_eq!(lp, rp, "sound long hit: local parity");
        assert_eq!(lc, (14, 3, 1));
        assert!(lc.1 <= rc.1);
        assert_eq!(sp, None, "remote long hit: boundary Ok(None)");
        assert_eq!(sc, (2, 2, 1));

        // Case 4 unsound: a 4-byte chunk marked head and tail gives `min_middle == 4`, shorter than the
        // window, so the tiny-middle check rejects the pack in every mode after one edge-table read.
        let mut mid_builder = ChunkPackBuilder::new(
            [0xC4u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                target_frame_raw_bytes: 16 * 1024,
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );
        mid_builder.enable_boundary_tracking();
        for i in 0..200u32 {
            let row = format!("mid_row_{i:04}_photosyn_thesis_{}", "r".repeat(140));
            mid_builder.intern_chunk(row.as_bytes()).unwrap();
        }
        let mid_tiny = mid_builder.intern_chunk(b"abcd").unwrap();
        mid_builder.mark_boundary_chunk_edges(mid_tiny, true, true);
        let mut mid_bytes = Vec::new();
        mid_builder.finish(&mut mid_bytes).unwrap();
        let mid_data = Bytes::from(mid_bytes);
        let mid_base =
            ChunkPackReader::open(Arc::new(SliceReader::new(mid_data.to_vec()))).unwrap();
        let mid_ps = *mid_base.postscript();
        assert!(
            mid_ps.edge_table_len > 0,
            "mid fixture must carry an edge table"
        );
        let mid_edge =
            mid_ps.edge_table_off..mid_ps.edge_table_off + u64::from(mid_ps.edge_table_len);
        let mid_toc = mid_base.toc().clone();
        let mid_no_edge_toc = toc_without_edge_posting(&mid_base, &mid_toc);
        assert_eq!(
            mid_base
                .read_edge_table_flat()
                .unwrap()
                .min_middle_chunk_raw_len(),
            4
        );
        let (rp, rc, (sp, sc), (lp, lc)) = run_cr01_modes(
            &mid_data,
            &mid_no_edge_toc,
            &mid_edge,
            &long_hit_bytes,
            false,
        );
        assert_eq!(rp, None, "unsound tiny middle: reference is Ok(None)");
        assert_eq!(rc, (1, 1, 1));
        assert_eq!(
            (sp, lp),
            (None, None),
            "unsound tiny middle: parity in every mode"
        );
        assert_eq!((sc, lc), ((1, 1, 1), (1, 1, 1)));

        // Case 5: a cold dictionary cache makes the frame wave carry the trailing dictionary range.
        {
            let reader = Arc::new(Cr01CountingReader::new(dict_data, true, false, 0..0));
            let pack = ChunkPackReader::open_with_toc(reader.clone(), Arc::new(dict_toc)).unwrap();
            assert!(
                pack.toc().dict_cache.get().is_none(),
                "dictionary cache starts cold"
            );
            let all_cids: Vec<u32> = (0..pack.toc().chunks.len() as u32).collect();
            let (_, _, _, has_trailing) = pack.prepare_frame_chunk_groups(&all_cids).unwrap();
            assert!(
                has_trailing,
                "cold dictionary cache: the frame wave carries the dictionary range"
            );
            reader.reset();
            let plan = drive_cr01_stepper(&pack, b"NEEDLE_00042_TOKEN", false, 4).unwrap();
            assert!(plan.is_some());
            assert!(
                pack.toc().dict_cache.get().is_some(),
                "the trailing dictionary was installed"
            );
            assert_eq!(reader.counts(), (5, 3, 0));
        }
    }

    #[test]
    fn eb01_boundary_posting_roundtrip_frame16_chunk_precision_and_zero_edge_table_read() {
        use std::ops::Range;

        struct EdgeCountingReader {
            data: Bytes,
            remote: bool,
            parallel_local: bool,
            edge_range: Range<u64>,
            edge_reads: AtomicUsize,
        }
        impl crate::io::RangeReader for EdgeCountingReader {
            fn file_len(&self) -> u64 {
                self.data.len() as u64
            }
            fn is_remote(&self) -> bool {
                self.remote
            }
            fn supports_parallel_local_reads(&self) -> bool {
                self.parallel_local
            }
            fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
                if range.start < self.edge_range.end && range.end > self.edge_range.start {
                    self.edge_reads.fetch_add(1, Ordering::SeqCst);
                }
                Ok(self.data.slice(range.start as usize..range.end as usize))
            }
            fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
                ranges.iter().map(|r| self.read_range(r.clone())).collect()
            }
        }

        let pack_id = [0xEBu8; 16];
        let (gran, cap, _) = PackPostingGranularity::parse_mode("frame16");
        let opts = PackWriteOptions {
            codec: Codec::Zstd,
            zstd_level: 1,
            target_frame_raw_bytes: cap.unwrap_or(16 * 1024),
            max_frame_raw_bytes_cap: cap,
            enable_trigram_skip: true,
            posting_granularity: gran,
            compress_toc_lz4: false,
            write_threads: 1,
            ..PackWriteOptions::default()
        };
        let mut pb = ChunkPackBuilder::new(pack_id, opts);
        pb.enable_boundary_tracking();

        // 300+ single-chunk rows (including half-needle noise and 1 short < 3 B chunk).
        for i in 0..160u32 {
            let s1 = format!("single_left_{i:04}_photosyn_programac_{}", "x".repeat(120));
            let _ = pb.intern_chunk(s1.as_bytes()).unwrap();
        }
        for i in 0..160u32 {
            let s2 = format!("single_right_{i:04}_ynthesis_amación_{}", "y".repeat(120));
            let _ = pb.intern_chunk(s2.as_bytes()).unwrap();
        }
        for i in 0..40u32 {
            let neutral = format!("neutral_filler_{i:04}_{}", "n".repeat(140));
            let _ = pb.intern_chunk(neutral.as_bytes()).unwrap();
        }
        let _cid_tiny = pb.intern_chunk(b"ab").unwrap();

        // Multi-chunk interior-only noise (never in tail/head).
        let cid_nl = pb
            .intern_chunk(
                format!(
                    "mid_noiseleft_{}_end_pad_{}",
                    "a".repeat(80),
                    "z".repeat(80)
                )
                .as_bytes(),
            )
            .unwrap();
        let cid_nr = pb
            .intern_chunk(
                format!(
                    "start_pad_{}_mid_noiseright_{}",
                    "b".repeat(80),
                    "w".repeat(80)
                )
                .as_bytes(),
            )
            .unwrap();
        pb.mark_boundary_chunks(&[cid_nl, cid_nr]);

        // True boundary pairs: ASCII, Unicode accented UTF-8, and 'k'/'K' + 's'/'ſ' ILIKE folding.
        let cid_asc_l = pb
            .intern_chunk(format!("{}photosyn", "p".repeat(80)).as_bytes())
            .unwrap();
        let cid_asc_r = pb
            .intern_chunk(format!("thesis{}", "q".repeat(80)).as_bytes())
            .unwrap();
        pb.mark_boundary_chunks(&[cid_asc_l, cid_asc_r]);

        let cid_es_l = pb
            .intern_chunk(format!("{}PROGRAMA", "m".repeat(80)).as_bytes())
            .unwrap();
        let cid_es_r = pb
            .intern_chunk(format!("CIÓN{}", "n".repeat(80)).as_bytes())
            .unwrap();
        pb.mark_boundary_chunks(&[cid_es_l, cid_es_r]);

        let cid_ks_l = pb
            .intern_chunk(format!("{}KELV", "u".repeat(80)).as_bytes())
            .unwrap();
        let cid_ks_r = pb
            .intern_chunk(format!("INſTR{}", "v".repeat(80)).as_bytes())
            .unwrap();
        pb.mark_boundary_chunks(&[cid_ks_l, cid_ks_r]);

        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        let pack_data = Bytes::from(pack_bytes);

        // (a) verify_full passes.
        let base_pack =
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_data.to_vec()))).unwrap();
        base_pack.verify_full(pack_id).unwrap();
        let ps = *base_pack.postscript();
        assert!(ps.edge_table_len > 0);
        assert!(base_pack.toc().min_chunk_raw_len < 3);
        let edge_range = ps.edge_table_off..ps.edge_table_off + u64::from(ps.edge_table_len);
        let base_toc = base_pack.toc().clone();

        for (is_remote, parallel_local, label) in [(false, true, "local"), (true, false, "remote")]
        {
            let rr = Arc::new(EdgeCountingReader {
                data: pack_data.clone(),
                remote: is_remote,
                parallel_local,
                edge_range: edge_range.clone(),
                edge_reads: AtomicUsize::new(0),
            });
            let pack =
                ChunkPackReader::open_with_toc(rr.clone(), Arc::new(base_toc.clone())).unwrap();
            let ts = pack.trigram_section_cached().unwrap();
            let ep = ts.edge_posting.as_ref().expect("frame16 must emit EB01");
            assert_eq!(ep.min_middle_chunk_raw_len, u32::MAX);

            // (b) & (c) Absent and single-chunk/interior noise queries skip with 0 EdgeTable reads.
            for noise in [
                b"absent_zzz_boundary".as_slice(),
                b"noiseleft_noiseright".as_slice(),
            ] {
                let res = lookup_edge_posting_boundary(
                    &pack,
                    ts,
                    ep,
                    noise,
                    false,
                    CR01_MAX_CANDIDATE_CIDS,
                )
                .unwrap();
                assert!(
                    matches!(res, EdgePostingBoundary::Skip),
                    "{label}: expected Skip for {noise:?}"
                );
                assert!(
                    boundary_pair_rejects_all(
                        &pack,
                        ts,
                        ts.posting_meta.as_ref().unwrap(),
                        noise,
                        false
                    )
                    .unwrap()
                );
                assert!(matches!(
                    build_boundary_pair_filter_with_splits(&pack, noise, false).unwrap(),
                    Some((BoundaryPairFilter::RejectAll, _))
                ));
            }
            assert_eq!(rr.edge_reads.load(Ordering::SeqCst), 0);
            assert!(!pack.edge_table_is_cached());

            // (e) Needles < 6 B or > 64 B return EdgePostingBoundary::Fallback.
            assert!(matches!(
                lookup_edge_posting_boundary(&pack, ts, ep, b"abcde", false, 2_048).unwrap(),
                EdgePostingBoundary::Fallback
            ));
            let long_65 = vec![b'x'; 65];
            assert!(matches!(
                lookup_edge_posting_boundary(&pack, ts, ep, &long_65, false, 2_048).unwrap(),
                EdgePostingBoundary::Fallback
            ));

            // (f) Long needle (> 64 B) checks TS03 min_middle_chunk_raw_len with 0 EdgeTable reads.
            let long_absent = format!("{}absent_long_boundary{}", "j".repeat(60), "k".repeat(60));
            assert!(pack_short_circuits_all(&pack, long_absent.as_bytes(), false).unwrap());
            let plan_long =
                prepare_cr01_pack_plan(&pack, long_absent.as_bytes(), false, 1, None).unwrap();
            assert!(matches!(
                plan_long,
                Some(Cr01PackPlan::Long { ref cand_cids }) if cand_cids.is_empty()
            ));
            assert_eq!(
                rr.edge_reads.load(Ordering::SeqCst),
                0,
                "{label}: long needle must not download FlatEdgeTable"
            );
            assert!(!pack.edge_table_is_cached());

            // (d) True ASCII + Unicode ILIKE ('k'/'K', 's'/'ſ', accented UTF-8) boundary parity.
            let matches_cases: &[(&[u8], bool, u32, u32, &str)] = &[
                (b"photosynthesis", false, cid_asc_l, cid_asc_r, "ascii"),
                (
                    "programación".as_bytes(),
                    true,
                    cid_es_l,
                    cid_es_r,
                    "es ilike",
                ),
                (b"kelvinstr", true, cid_ks_l, cid_ks_r, "k/s folding ilike"),
            ];
            for &(needle, ci, exp_l, exp_r, case_name) in matches_cases {
                let res = lookup_edge_posting_boundary(
                    &pack,
                    ts,
                    ep,
                    needle,
                    ci,
                    CR01_MAX_CANDIDATE_CIDS,
                )
                .unwrap();
                let EdgePostingBoundary::Candidates {
                    filter,
                    cand_cids: Some(cids),
                    ..
                } = res
                else {
                    panic!("{label} {case_name}: expected Candidates with Some(cand_cids)");
                };
                assert!(filter.pair_may_match(exp_l, exp_r, &pack.toc().chunks));
                assert!(
                    cids.contains(&exp_l) || cids.contains(&exp_r),
                    "{label} {case_name}: missing ({exp_l}, {exp_r}) in {cids:?}"
                );
                if is_remote {
                    assert_eq!(
                        rr.edge_reads.load(Ordering::SeqCst),
                        0,
                        "remote {case_name} must perform 0 EdgeTable reads"
                    );
                }
            }
        }
    }

    // ---- PackRowSearchStepper parity, wave-count and misuse tests (Phase 2b-c.2) ----

    /// Compile-time check: the row stepper is `Send + 'static` (no borrows, no lock held across a yield).
    #[cfg(all(test, not(target_arch = "wasm32")))]
    const _: fn() = || {
        fn assert_send_static<T: Send + 'static>() {}
        assert_send_static::<PackRowSearchStepper>();
    };

    fn row_flat(rows: &[PayloadRefRow]) -> Arc<FlatPayloadRefs> {
        let mut encoded = Vec::new();
        crate::payload::encode_payload_refs(rows, &mut encoded).unwrap();
        Arc::new(
            crate::payload::decode_payload_refs_flat(&encoded, rows.len(), 4 * 1024 * 1024)
                .unwrap(),
        )
    }

    /// The set bits of each bitmap, for comparing results.
    fn row_ones(bms: &[Bitmap]) -> Vec<Vec<usize>> {
        bms.iter().map(|bm| bm.iter_ones().collect()).collect()
    }

    /// Drives a `PackRowSearchStepper` to completion over `pack`, reading each wave as planned.
    fn drive_row_stepper(
        pack: &ChunkPackReader,
        slices: &[Arc<FlatPayloadRefs>],
        chunk_rows: &[Arc<Vec<usize>>],
        needle: &[u8],
        case_insensitive: bool,
        read_threads: usize,
        retain: Option<([u8; 16], &RetainedPackChunks)>,
    ) -> Result<Vec<Bitmap>, FormatError> {
        let mut stepper = PackRowSearchStepper::new(
            slices.to_vec(),
            chunk_rows.to_vec(),
            0,
            needle.to_vec(),
            case_insensitive,
            read_threads,
            pack.is_remote(),
            pack.retained_tail_start(),
        );
        let mut wave = stepper.step(pack, retain, None)?;
        while let PackSearchWave::NeedRanges(ranges) = wave {
            let bufs = pack.read_pack_ranges_raw(&ranges)?;
            stepper.feed(bufs)?;
            wave = stepper.step(pack, retain, None)?;
        }
        Ok(stepper.into_bitmaps())
    }

    /// The local-parallel reference: `search_pack_rows_flat_multi_chunk_rows_with_threads` over a local
    /// reader that reports `supports_parallel_local_reads = true`.
    #[allow(clippy::too_many_arguments)]
    fn row_reference(
        data: &Bytes,
        toc: &PackToc,
        slices: &[Arc<FlatPayloadRefs>],
        chunk_rows: &[Arc<Vec<usize>>],
        needle: &[u8],
        case_insensitive: bool,
        read_threads: usize,
        retain: Option<([u8; 16], &RetainedPackChunks)>,
    ) -> Vec<Bitmap> {
        row_reference_result(
            data,
            toc,
            slices,
            chunk_rows,
            needle,
            case_insensitive,
            read_threads,
            retain,
        )
        .unwrap()
    }

    /// [`row_reference`] without the unwrap, for the error paths.
    #[allow(clippy::too_many_arguments)]
    fn row_reference_result(
        data: &Bytes,
        toc: &PackToc,
        slices: &[Arc<FlatPayloadRefs>],
        chunk_rows: &[Arc<Vec<usize>>],
        needle: &[u8],
        case_insensitive: bool,
        read_threads: usize,
        retain: Option<([u8; 16], &RetainedPackChunks)>,
    ) -> Result<Vec<Bitmap>, FormatError> {
        let reader = Arc::new(Cr01CountingReader::new(data.clone(), false, true, 0..0));
        let pack = ChunkPackReader::open_with_toc(reader, Arc::new(toc.clone())).unwrap();
        search_pack_rows_flat_multi_chunk_rows_with_threads(
            &pack,
            slices,
            chunk_rows,
            0,
            needle,
            case_insensitive,
            read_threads,
            retain,
            None,
        )
    }

    /// A cold remote reader over `data` with `toc`, with its read counters reset after the open.
    fn remote_row_pack(
        data: &Bytes,
        toc: &PackToc,
        edge: &Range<u64>,
    ) -> (ChunkPackReader, Arc<Cr01CountingReader>) {
        let reader = Arc::new(Cr01CountingReader::new(
            data.clone(),
            true,
            false,
            edge.clone(),
        ));
        let pack = ChunkPackReader::open_with_toc(reader.clone(), Arc::new(toc.clone())).unwrap();
        reader.reset();
        (pack, reader)
    }

    /// Chunk ids of the short-needle fixture (`row_fixture`).
    struct RowIds {
        hit: u32,
        miss: [u32; 3],
        left: u32,
        right: u32,
        decoy_photo: u32,
        decoy_thesis: u32,
    }

    /// A pack with an edge table when `boundary`: an interior hit chunk, misses, a boundary pair
    /// (`photosyn` | `thesis`) and decoys whose text puts the `XX` boundary needles' trigrams in the pack.
    fn row_fixture(boundary: bool) -> (Bytes, PackToc, Range<u64>, RowIds) {
        let mut builder = ChunkPackBuilder::new(
            [0xE1u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: 2 * 1024,
                enable_trigram_skip: true,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        // Boundary tracking without any marked boundary chunk gives a pack with no edge table.
        builder.enable_boundary_tracking();
        let hit = builder
            .intern_chunk(
                format!("{}INTERIOR_SHORT_HIT{}", "a".repeat(200), "b".repeat(200)).as_bytes(),
            )
            .unwrap();
        let mut miss = [0u32; 3];
        for (i, slot) in miss.iter_mut().enumerate() {
            *slot = builder
                .intern_chunk(format!("miss_{i}_{}", "z".repeat(240)).as_bytes())
                .unwrap();
        }
        let decoy_thesis = builder
            .intern_chunk(format!("XXthesis_{}", "d".repeat(200)).as_bytes())
            .unwrap();
        let decoy_photo = builder
            .intern_chunk(format!("{}photosynXX", "c".repeat(200)).as_bytes())
            .unwrap();
        let left = builder
            .intern_chunk(format!("{}photosyn", "p".repeat(200)).as_bytes())
            .unwrap();
        let right = builder
            .intern_chunk(format!("thesis{}", "q".repeat(200)).as_bytes())
            .unwrap();
        if boundary {
            builder.mark_boundary_chunks(&[left, right]);
        }
        let mut data = Vec::new();
        builder.finish(&mut data).unwrap();
        let data = Bytes::from(data);
        let base = ChunkPackReader::open(Arc::new(SliceReader::new(data.to_vec()))).unwrap();
        let ps = *base.postscript();
        let edge = ps.edge_table_off..ps.edge_table_off + u64::from(ps.edge_table_len);
        let toc = base.toc().clone();
        (
            data,
            toc,
            edge,
            RowIds {
                hit,
                miss,
                left,
                right,
                decoy_photo,
                decoy_thesis,
            },
        )
    }

    /// The short-needle slice: interior hit, misses, a boundary pair, decoys, an inline row and a NULL row.
    fn row_fixture_slices(ids: &RowIds) -> (Vec<Arc<FlatPayloadRefs>>, Vec<Arc<Vec<usize>>>) {
        let rows = vec![
            PayloadRefRow::Chunks(vec![(0, ids.hit)]),
            PayloadRefRow::Chunks(vec![(0, ids.miss[0])]),
            PayloadRefRow::Chunks(vec![(0, ids.left), (0, ids.right)]),
            PayloadRefRow::Chunks(vec![(0, ids.miss[1]), (0, ids.miss[2])]),
            PayloadRefRow::Chunks(vec![(0, ids.decoy_photo)]),
            PayloadRefRow::Chunks(vec![(0, ids.decoy_thesis)]),
            PayloadRefRow::Chunks(vec![(0, ids.decoy_photo), (0, ids.decoy_thesis)]),
            PayloadRefRow::Inline(b"inline TOKEN_INTERIOR ok".to_vec()),
            PayloadRefRow::Null,
        ];
        // The caller passes only the chunk rows (rows 0..=6 of the slice above).
        (vec![row_flat(&rows)], vec![Arc::new((0..7).collect())])
    }

    /// The same slice without the decoy pair row: the photosyn | thesis boundary is the only adjacent pair.
    fn row_fixture_pair_only_slices(
        ids: &RowIds,
    ) -> (Vec<Arc<FlatPayloadRefs>>, Vec<Arc<Vec<usize>>>) {
        let rows = vec![
            PayloadRefRow::Chunks(vec![(0, ids.hit)]),
            PayloadRefRow::Chunks(vec![(0, ids.left), (0, ids.right)]),
            PayloadRefRow::Chunks(vec![(0, ids.decoy_thesis)]),
            PayloadRefRow::Chunks(vec![(0, ids.decoy_photo)]),
            PayloadRefRow::Chunks(vec![(0, ids.miss[0])]),
        ];
        (vec![row_flat(&rows)], vec![Arc::new((0..5).collect())])
    }

    fn sh(s: &[u8]) -> String {
        String::from_utf8_lossy(s).into_owned()
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn pack_row_search_stepper_short_needle_parity_and_wave_counts() {
        let (data, toc, edge, ids) = row_fixture(true);
        let (slices, chunk_rows) = row_fixture_slices(&ids);

        // (needle, case_insensitive, expected hit rows, expected (gets, waves, edge_reads) on a cold remote
        // reader). The waves: TS03 (`trigram` 1 wave), posting buckets, boundary metadata, frames, and the
        // Step B edge table, as each case reaches them.
        let cases: &[(&[u8], bool, &[usize], (usize, usize, usize))] = &[
            // Interior hit: TS03, one interior PB02 bucket wave, one frame wave; the boundary is skipped.
            (b"INTERIOR_SHORT_HIT", false, &[0], (3, 3, 0)),
            // Cold miss: TS03 alone, the bloom rejects every probe.
            (b"NOT_IN_THIS_PACK", false, &[], (1, 1, 0)),
            // Cross-chunk hit: no interior survivor, so Step B reads the edge table once.
            (b"photosynthesis", false, &[2], (3, 3, 1)),
            (b"photosynXXthesis", false, &[], (4, 4, 1)),
            // Under 3 bytes: no TS03 read; the frame wave and the Step B edge table.
            (b"ph", false, &[2, 4, 6], (2, 2, 1)),
            // 3..=4 bytes: TS03 is read in Wave S1.
            (b"INT", false, &[0], (4, 4, 1)),
            (b"interior_short_hit", true, &[0], (3, 3, 0)),
        ];
        for &(needle, ci, expected_hits, expected_counts) in cases {
            let (remote, reader) = remote_row_pack(&data, &toc, &edge);
            let stepped =
                drive_row_stepper(&remote, &slices, &chunk_rows, needle, ci, 4, None).unwrap();
            let counts = reader.counts();
            let reference = row_reference(&data, &toc, &slices, &chunk_rows, needle, ci, 4, None);
            assert_eq!(
                row_ones(&stepped),
                row_ones(&reference),
                "parity for {:?}",
                sh(needle)
            );
            assert_eq!(
                row_ones(&reference)[0],
                expected_hits.to_vec(),
                "hits for {:?}",
                sh(needle)
            );
            assert_eq!(
                counts,
                expected_counts,
                "(gets, waves, edge) for {:?}",
                sh(needle)
            );
        }
    }

    #[test]
    fn pack_row_search_stepper_boundary_pair_edge_table_cold_and_cached() {
        let (data, toc, edge, ids) = row_fixture(true);
        let (slices, chunk_rows) = row_fixture_pair_only_slices(&ids);
        let needle: &[u8] = b"XXthesis";
        let reference = row_reference(&data, &toc, &slices, &chunk_rows, needle, false, 4, None);
        assert_eq!(
            row_ones(&reference)[0],
            vec![2],
            "reference hits for XXthesis"
        );

        // Cold: the boundary pair (photosyn | thesis) reads the FlatEdgeTable once (Step B).
        let (remote, reader) = remote_row_pack(&data, &toc, &edge);
        let stepped =
            drive_row_stepper(&remote, &slices, &chunk_rows, needle, false, 4, None).unwrap();
        assert_eq!(row_ones(&stepped), row_ones(&reference));
        assert_eq!(
            reader.counts(),
            (4, 4, 1),
            "cold counts (gets, waves, edge)"
        );

        // Pre-cached edge table: the same result with no edge-table read.
        let (remote, reader) = remote_row_pack(&data, &toc, &edge);
        remote.read_edge_table_flat().unwrap();
        reader.reset();
        let stepped =
            drive_row_stepper(&remote, &slices, &chunk_rows, needle, false, 4, None).unwrap();
        assert_eq!(row_ones(&stepped), row_ones(&reference));
        assert_eq!(
            reader.counts(),
            (3, 3, 0),
            "pre-cached counts (gets, waves, edge)"
        );
    }

    #[test]
    fn pack_row_search_stepper_small_needle_without_trigram_or_edge_table_reads_no_ts03() {
        // An edge-table-free pack: `< 3 B` needles skip the TS03 read, and single-chunk rows never
        // need the edge table.
        let (data, toc, edge, ids) = row_fixture(false);
        let rows = vec![
            PayloadRefRow::Chunks(vec![(0, ids.hit)]),
            PayloadRefRow::Chunks(vec![(0, ids.miss[0])]),
            PayloadRefRow::Chunks(vec![(0, ids.decoy_photo)]),
            PayloadRefRow::Inline(b"inline TOKEN_INTERIOR ok".to_vec()),
            PayloadRefRow::Null,
        ];
        let slices = vec![row_flat(&rows)];
        // Rows 0..=2 are chunk rows; the inline and NULL rows are not searched here.
        let chunk_rows = vec![Arc::new((0..3usize).collect::<Vec<usize>>())];
        assert_eq!(
            edge.start, edge.end,
            "no-edge fixture has an empty edge table"
        );
        for (needle, expected_hits) in [(&b"ph"[..], vec![2usize]), (&b"IN"[..], vec![0])] {
            let (remote, reader) = remote_row_pack(&data, &toc, &edge);
            let stepped =
                drive_row_stepper(&remote, &slices, &chunk_rows, needle, false, 4, None).unwrap();
            let reference =
                row_reference(&data, &toc, &slices, &chunk_rows, needle, false, 4, None);
            assert_eq!(
                row_ones(&stepped),
                row_ones(&reference),
                "parity for {:?}",
                sh(needle)
            );
            assert_eq!(
                row_ones(&reference)[0],
                expected_hits,
                "hits for {:?}",
                sh(needle)
            );
            assert_eq!(
                reader.counts(),
                (1, 1, 0),
                "no TS03 read for {:?}",
                sh(needle)
            );
        }
    }

    /// The long-needle fixture: a single-chunk hit, a two-chunk hit (`split_a` | `split_b`), and misses.
    const ROW_LONG_NEEDLE: &[u8] = b"LONG_BOUNDARY_PREFIX_0123456789_ABCDEFGHIJ_KLMNOPQRSTUVWXYZ_0123456789_LONG_BOUNDARY_SUFFIX";

    struct LongIds {
        single_hit: u32,
        split_a: u32,
        split_b: u32,
        miss: [u32; 3],
    }

    fn long_fixture() -> (Bytes, PackToc, Range<u64>, LongIds) {
        long_fixture_with(true)
    }

    /// The long-needle pack; `mark` marks the split pair as boundary chunks (an edge table), otherwise the
    /// pack has no edge table. Without an edge table the local reference skips its short-window prefilter,
    /// which would otherwise scan the inflated chunks before the budget check.
    fn long_fixture_with(mark: bool) -> (Bytes, PackToc, Range<u64>, LongIds) {
        let mut builder = ChunkPackBuilder::new(
            [0xE2u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: 2 * 1024,
                enable_trigram_skip: true,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        builder.enable_boundary_tracking();
        let single_hit = builder
            .intern_chunk(
                format!(
                    "{}{}{}",
                    "s".repeat(120),
                    sh(ROW_LONG_NEEDLE),
                    "t".repeat(120)
                )
                .as_bytes(),
            )
            .unwrap();
        let split_a = builder
            .intern_chunk(
                format!(
                    "{}LONG_BOUNDARY_PREFIX_0123456789_ABCDEFGHIJ_",
                    "u".repeat(150)
                )
                .as_bytes(),
            )
            .unwrap();
        let split_b = builder
            .intern_chunk(
                format!(
                    "KLMNOPQRSTUVWXYZ_0123456789_LONG_BOUNDARY_SUFFIX{}",
                    "v".repeat(150)
                )
                .as_bytes(),
            )
            .unwrap();
        let mut miss = [0u32; 3];
        for (i, slot) in miss.iter_mut().enumerate() {
            *slot = builder
                .intern_chunk(format!("miss_long_{i}_{}", "m".repeat(260)).as_bytes())
                .unwrap();
        }
        if mark {
            builder.mark_boundary_chunks(&[split_a, split_b]);
        }
        let mut data = Vec::new();
        builder.finish(&mut data).unwrap();
        let data = Bytes::from(data);
        let base = ChunkPackReader::open(Arc::new(SliceReader::new(data.to_vec()))).unwrap();
        let ps = *base.postscript();
        let edge = ps.edge_table_off..ps.edge_table_off + u64::from(ps.edge_table_len);
        let toc = base.toc().clone();
        (
            data,
            toc,
            edge,
            LongIds {
                single_hit,
                split_a,
                split_b,
                miss,
            },
        )
    }

    /// Slices for the long-needle fixture: the mixed slice (single and multi rows in one wave), the
    /// single-chunk-only slice, and the multi-chunk-only slice.
    #[allow(clippy::type_complexity)]
    fn long_slices(ids: &LongIds) -> [(Vec<Arc<FlatPayloadRefs>>, Vec<Arc<Vec<usize>>>); 3] {
        let mixed = vec![
            PayloadRefRow::Chunks(vec![(0, ids.single_hit)]),
            PayloadRefRow::Chunks(vec![(0, ids.miss[0])]),
            PayloadRefRow::Chunks(vec![(0, ids.split_a), (0, ids.split_b)]),
            PayloadRefRow::Chunks(vec![(0, ids.miss[1]), (0, ids.miss[2])]),
        ];
        let single = vec![
            PayloadRefRow::Chunks(vec![(0, ids.single_hit)]),
            PayloadRefRow::Chunks(vec![(0, ids.miss[0])]),
        ];
        let multi = vec![
            PayloadRefRow::Chunks(vec![(0, ids.split_a), (0, ids.split_b)]),
            PayloadRefRow::Chunks(vec![(0, ids.miss[1]), (0, ids.miss[2])]),
        ];
        let slice = |rows: Vec<PayloadRefRow>| {
            let n = rows.len();
            (
                vec![row_flat(&rows)],
                vec![Arc::new((0..n).collect::<Vec<usize>>())],
            )
        };
        [slice(mixed), slice(single), slice(multi)]
    }

    #[test]
    fn pack_row_search_stepper_long_needle_parity_and_wave_counts() {
        let (data, toc, edge, ids) = long_fixture();
        let slices = long_slices(&ids);
        let absent = b"LONG_NOT_IN_THIS_PACK_0123456789_ABCDEFGHIJ_KLMNOPQRSTUVWXYZ_0123456789_LONG_NOT_IN_THIS_PACK_SUFFIX";
        assert!(ROW_LONG_NEEDLE.len() > MAX_EDGE_NEEDLE_LEN && absent.len() > MAX_EDGE_NEEDLE_LEN);

        // Retention of the mixed slice: the matched single-chunk row and the matched multi-chunk row's
        // chunks are all retained (`RetainedPackChunks` populated for both kinds of row).
        {
            let (slice_refs, slice_rows) = &slices[0];
            let pack_id = [0xE2u8; 16];
            let ref_retained = RetainedPackChunks::new(usize::MAX / 4);
            let reference = row_reference(
                &data,
                &toc,
                slice_refs,
                slice_rows,
                ROW_LONG_NEEDLE,
                false,
                4,
                Some((pack_id, &ref_retained)),
            );
            let ref_keys: std::collections::BTreeSet<u32> = ref_retained
                .into_map()
                .keys()
                .map(|&(_, cid)| cid)
                .collect();
            let (remote, _reader) = remote_row_pack(&data, &toc, &edge);
            let retained = RetainedPackChunks::new(usize::MAX / 4);
            let stepped = drive_row_stepper(
                &remote,
                slice_refs,
                slice_rows,
                ROW_LONG_NEEDLE,
                false,
                4,
                Some((pack_id, &retained)),
            )
            .unwrap();
            let keys: std::collections::BTreeSet<u32> =
                retained.into_map().keys().map(|&(_, cid)| cid).collect();
            assert_eq!(
                row_ones(&stepped),
                row_ones(&reference),
                "mixed retention parity"
            );
            assert_eq!(keys, ref_keys, "mixed retention keys match the reference");
            for cid in [ids.single_hit, ids.split_a, ids.split_b] {
                assert!(keys.contains(&cid), "chunk {cid} retained");
            }
        }

        // (slice index, needle, expected hit rows)
        let cases: &[(usize, &[u8], &[usize])] = &[
            (0, ROW_LONG_NEEDLE, &[0, 2]),
            (1, ROW_LONG_NEEDLE, &[0]),
            (2, ROW_LONG_NEEDLE, &[0]),
            (0, absent, &[]),
        ];
        // Expected (gets, waves) for a cold remote reader: TS03, the long posting prefetch, one frame
        // wave for the mixed (Case 4) and single-only (Case 2) and multi-only (Case 3) slices; the absent
        // needle reads TS03 only.
        let expected_counts = [(3usize, 3usize, 0usize), (3, 3, 0), (3, 3, 0), (1, 1, 0)];
        for (case_index, &(which, needle, expected_hits)) in cases.iter().enumerate() {
            let (slice_refs, slice_rows) = &slices[which];
            let (remote, reader) = remote_row_pack(&data, &toc, &edge);
            let stepped =
                drive_row_stepper(&remote, slice_refs, slice_rows, needle, false, 4, None).unwrap();
            let counts = reader.counts();
            let reference =
                row_reference(&data, &toc, slice_refs, slice_rows, needle, false, 4, None);
            assert_eq!(
                row_ones(&stepped),
                row_ones(&reference),
                "parity slice {which}"
            );
            assert_eq!(
                row_ones(&reference)[0],
                expected_hits.to_vec(),
                "hits slice {which}"
            );
            assert_eq!(
                counts, expected_counts[case_index],
                "(gets, waves, edge) for case {case_index}"
            );
        }
    }

    #[test]
    fn pack_row_search_stepper_dictionary_pack_long_needle_parity() {
        // Dictionary-compressed frames: the stepper must install the trailing dictionary (when the
        // reader does not have it cached) before scanning them.
        let dict_opts = PackWriteOptions {
            codec: Codec::Zstd,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            ..PackWriteOptions::default()
        };
        let mut dict_builder = ChunkPackBuilder::new_with_dict([0xC4u8; 16], dict_opts);
        let mut rows = Vec::new();
        for i in 0..2_600u32 {
            let needle_text = if i % 97 == 0 {
                sh(ROW_LONG_NEEDLE)
            } else {
                String::new()
            };
            let body = format!(
                "{{\"row\":{i},\"model\":\"gpt-trace\",\"text\":\"{}{needle_text}{}\"}}",
                "lorem ipsum dolor sit amet consectetur ".repeat(24),
                "y".repeat((i % 7) as usize)
            );
            let cid = dict_builder.intern_chunk(body.as_bytes()).unwrap();
            rows.push((i, cid));
        }
        let mut dict_bytes = Vec::new();
        dict_builder.finish(&mut dict_bytes).unwrap();
        let data = Bytes::from(dict_bytes);
        let base = ChunkPackReader::open(Arc::new(SliceReader::new(data.to_vec()))).unwrap();
        assert!(
            base.toc()
                .frames
                .iter()
                .any(|f| f.flags & crate::format::PACK_FRAME_FLAG_USES_DICT != 0),
            "dictionary fixture must have frames that use the dictionary"
        );
        let ps = *base.postscript();
        let edge = ps.edge_table_off..ps.edge_table_off + u64::from(ps.edge_table_len);
        let toc = base.toc().clone();
        let row_list: Vec<PayloadRefRow> = rows
            .iter()
            .map(|&(_, cid)| PayloadRefRow::Chunks(vec![(0, cid)]))
            .collect();
        let slices = vec![row_flat(&row_list)];
        let chunk_rows = vec![Arc::new((0..row_list.len()).collect::<Vec<usize>>())];

        let (remote, reader) = remote_row_pack(&data, &toc, &edge);
        let stepped = drive_row_stepper(
            &remote,
            &slices,
            &chunk_rows,
            ROW_LONG_NEEDLE,
            false,
            4,
            None,
        )
        .unwrap();
        let counts = reader.counts();
        let reference = row_reference(
            &data,
            &toc,
            &slices,
            &chunk_rows,
            ROW_LONG_NEEDLE,
            false,
            4,
            None,
        );
        assert_eq!(
            row_ones(&stepped),
            row_ones(&reference),
            "dictionary parity"
        );
        let expected: Vec<usize> = (0..2_600usize).filter(|i| i % 97 == 0).collect();
        assert_eq!(row_ones(&reference)[0], expected, "dictionary hit rows");
        // TS03, one PB02 bucket, and one frame wave carrying the frame and its trailing dictionary.
        assert_eq!(
            counts,
            (4, 3, 0),
            "(gets, waves, edge) of the dictionary pack"
        );
    }

    #[test]
    fn pack_row_search_stepper_no_eb01_toc_parity_and_no_boundary_pb02_reads() {
        // The TOC of `row_fixture(true)` without its EB01 edge posting index: on a remote pack the
        // main PB02 boundary filter is never built, so the boundary decision adds no bucket reads.
        let (data, toc, edge, ids) = row_fixture(true);
        let (slices, chunk_rows) = row_fixture_pair_only_slices(&ids);
        let base = ChunkPackReader::open(Arc::new(SliceReader::new(data.to_vec()))).unwrap();
        let toc_no_eb = toc_without_edge_posting(&base, &toc);
        for needle in [&b"photosynthesis"[..], &b"XXthesis"[..]] {
            let reference = row_reference(
                &data,
                &toc_no_eb,
                &slices,
                &chunk_rows,
                needle,
                false,
                4,
                None,
            );
            let (remote, reader) = remote_row_pack(&data, &toc_no_eb, &edge);
            let stepped =
                drive_row_stepper(&remote, &slices, &chunk_rows, needle, false, 4, None).unwrap();
            assert_eq!(
                row_ones(&stepped),
                row_ones(&reference),
                "no-EB01 parity for {:?}",
                sh(needle)
            );
            let expected = if needle == b"photosynthesis" {
                (1, 1, 1)
            } else {
                (3, 3, 1)
            };
            assert_eq!(
                reader.counts(),
                expected,
                "no-EB01 (gets, waves, edge) for {:?}",
                sh(needle)
            );
        }
    }

    #[test]
    fn pack_row_search_stepper_retained_chunks_match_reference_and_exact_used_bytes() {
        let (data, toc, edge, ids) = row_fixture(true);
        let (slices, chunk_rows) = row_fixture_slices(&ids);
        let needle: &[u8] = b"INTERIOR_SHORT_HIT";
        let pack_id = [0xE1u8; 16];
        for cap in [usize::MAX / 4, 418usize, 300usize] {
            let ref_retained = RetainedPackChunks::new(cap);
            let reference = row_reference(
                &data,
                &toc,
                &slices,
                &chunk_rows,
                needle,
                false,
                1,
                Some((pack_id, &ref_retained)),
            );
            let ref_used = ref_retained.used_bytes();
            let ref_map = ref_retained.into_map();

            let (remote, reader) = remote_row_pack(&data, &toc, &edge);
            let retained = RetainedPackChunks::new(cap);
            let stepped = drive_row_stepper(
                &remote,
                &slices,
                &chunk_rows,
                needle,
                false,
                1,
                Some((pack_id, &retained)),
            )
            .unwrap();
            let used = retained.used_bytes();
            let map = retained.into_map();

            assert_eq!(
                row_ones(&stepped),
                row_ones(&reference),
                "retained parity cap={cap}"
            );
            assert!(used <= cap, "used {used} over cap {cap}");
            let total: usize = map.values().map(Bytes::len).sum();
            assert_eq!(
                used, total,
                "used_bytes equals the retained bytes (cap={cap})"
            );
            let mut keys: Vec<_> = map.keys().copied().collect();
            let mut ref_keys: Vec<_> = ref_map.keys().copied().collect();
            keys.sort_unstable();
            ref_keys.sort_unstable();
            assert_eq!(
                keys, ref_keys,
                "retained chunk ids match the reference (cap={cap})"
            );
            assert_eq!(used, ref_used, "used_bytes match the reference (cap={cap})");
            let expected_used = match cap {
                418 => 418,
                300 => 0,
                _ => 418,
            };
            assert_eq!(used, expected_used, "used_bytes for cap {cap}");
            assert_eq!(
                keys.len(),
                usize::from(used > 0),
                "retained chunks for cap {cap}"
            );
            assert_eq!(
                reader.counts(),
                (3, 3, 0),
                "(gets, waves, edge) for cap {cap}"
            );
        }
    }

    #[test]
    fn pack_row_search_stepper_rejects_bad_input_and_misuse_without_payload_in_errors() {
        let (data, toc, edge, ids) = row_fixture(true);
        let (slices, chunk_rows) = row_fixture_slices(&ids);
        let needle: &[u8] = b"INTERIOR_SHORT_HIT";

        // 1. refs and chunk-row lists of different lengths: Corrupt, then sticky Failed.
        let (remote, _reader) = remote_row_pack(&data, &toc, &edge);
        let mut bad = PackRowSearchStepper::new(
            slices.clone(),
            Vec::new(),
            0,
            needle.to_vec(),
            false,
            1,
            true,
            None,
        );
        assert!(matches!(
            bad.step(&remote, None, None),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            bad.step(&remote, None, None),
            Err(FormatError::Corrupt { .. })
        ));

        // 2. out-of-bounds chunk id on a non-empty needle.
        let oob = vec![row_flat(&[PayloadRefRow::Chunks(vec![(0, 9_999)])])];
        let oob_rows = vec![Arc::new(vec![0usize])];
        let (remote, _reader) = remote_row_pack(&data, &toc, &edge);
        assert!(matches!(
            drive_row_stepper(&remote, &oob, &oob_rows, needle, false, 1, None),
            Err(FormatError::Corrupt { .. })
        ));

        // 3. the empty needle skips chunk-id validation, as the reference does.
        let (remote, reader) = remote_row_pack(&data, &toc, &edge);
        let empty = drive_row_stepper(&remote, &oob, &oob_rows, b"", false, 1, None).unwrap();
        let reference = row_reference(&data, &toc, &oob, &oob_rows, b"", false, 1, None);
        assert_eq!(row_ones(&empty), row_ones(&reference));
        assert_eq!(reader.counts(), (0, 0, 0), "the empty needle reads nothing");

        // 4. a multi-chunk row on a pack without an edge table, for a short needle.
        let (no_edge_data, no_edge_toc, no_edge_edge, no_edge_ids) = row_fixture(false);
        let multi = vec![row_flat(&[PayloadRefRow::Chunks(vec![
            (0, no_edge_ids.decoy_photo),
            (0, no_edge_ids.decoy_thesis),
        ])])];
        let multi_rows = vec![Arc::new(vec![0usize])];
        let (remote, _reader) = remote_row_pack(&no_edge_data, &no_edge_toc, &no_edge_edge);
        assert!(matches!(
            drive_row_stepper(&remote, &multi, &multi_rows, needle, false, 1, None),
            Err(FormatError::Corrupt { .. })
        ));

        // 5. a cancel between waves: the next step is Cancelled, and the stepper stays Failed.
        let (remote, _reader) = remote_row_pack(&data, &toc, &edge);
        let flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
        let flag_dyn: Arc<dyn CancelFlag> = flag.clone();
        let mut stepper = PackRowSearchStepper::new(
            slices.clone(),
            chunk_rows.clone(),
            0,
            needle.to_vec(),
            false,
            1,
            true,
            None,
        );
        let PackSearchWave::NeedRanges(first_ranges) =
            stepper.step(&remote, None, Some(&flag_dyn)).unwrap()
        else {
            panic!("expected a pack wave");
        };
        // 6. step() while awaiting returns the same wave without reading again.
        let again = stepper.step(&remote, None, Some(&flag_dyn)).unwrap();
        assert!(matches!(&again, PackSearchWave::NeedRanges(r) if *r == first_ranges));
        let bufs = remote.read_pack_ranges_raw(&first_ranges).unwrap();
        stepper.feed(bufs).unwrap();
        // Feeding again while the bytes are ready is misuse: it is Corrupt and leaves the stepper usable.
        assert!(matches!(
            stepper.feed(Vec::new()),
            Err(FormatError::Corrupt { .. })
        ));
        flag.cancel();
        assert!(matches!(
            stepper.step(&remote, None, Some(&flag_dyn)),
            Err(FormatError::Cancelled)
        ));
        assert!(matches!(
            stepper.step(&remote, None, None),
            Err(FormatError::Corrupt { .. })
        ));

        // 8. feeding before any wave is awaited is Corrupt, and the stepper keeps working.
        let mut fresh = PackRowSearchStepper::new(
            slices.clone(),
            chunk_rows.clone(),
            0,
            needle.to_vec(),
            false,
            1,
            true,
            None,
        );
        assert!(matches!(
            fresh.feed(Vec::new()),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            fresh.step(&remote, None, None),
            Ok(PackSearchWave::NeedRanges(_))
        ));

        // 9. wrong buffer count makes the stepper Failed (sticky).
        assert!(matches!(
            fresh.feed(Vec::new()),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            fresh.step(&remote, None, None),
            Err(FormatError::Corrupt { .. })
        ));

        // 10. wrong buffer length makes the stepper Failed (sticky).
        let mut short_len = PackRowSearchStepper::new(
            slices.clone(),
            chunk_rows.clone(),
            0,
            needle.to_vec(),
            false,
            1,
            true,
            None,
        );
        let PackSearchWave::NeedRanges(ranges) = short_len.step(&remote, None, None).unwrap()
        else {
            panic!("expected a pack wave");
        };
        let wrong: Vec<Bytes> = ranges.iter().map(|_| Bytes::from_static(b"x")).collect();
        assert!(matches!(
            short_len.feed(wrong),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            short_len.step(&remote, None, None),
            Err(FormatError::Corrupt { .. })
        ));

        // 11. Debug never prints the needle or payload bytes.
        let secret = PackRowSearchStepper::new(
            slices.clone(),
            chunk_rows.clone(),
            0,
            b"SECRET_NEEDLE_TOKEN".to_vec(),
            false,
            1,
            true,
            None,
        );
        let dbg = format!("{secret:?}");
        assert!(dbg.contains("PackRowSearchStepper"));
        assert!(
            !dbg.contains("SECRET"),
            "debug output leaked the needle: {dbg}"
        );

        // 12. a cancel flag already set when the stepper starts: Cancelled before any read.
        let (remote, reader) = remote_row_pack(&data, &toc, &edge);
        let mut early = PackRowSearchStepper::new(
            slices.clone(),
            chunk_rows.clone(),
            0,
            needle.to_vec(),
            false,
            1,
            true,
            None,
        );
        let cancelled = crate::hooks::AtomicCancelFlag::new();
        cancelled.cancel();
        let cancelled: Arc<dyn CancelFlag> = Arc::new(cancelled);
        assert!(matches!(
            early.step(&remote, None, Some(&cancelled)),
            Err(FormatError::Cancelled)
        ));
        assert_eq!(reader.counts().1, 0, "no wave read after an early cancel");

        // 13. Done is sticky and carries the bitmaps.
        let (remote, _reader) = remote_row_pack(&data, &toc, &edge);
        let bms = drive_row_stepper(&remote, &slices, &chunk_rows, b"", false, 1, None).unwrap();
        assert_eq!(bms.len(), 1);
    }

    /// Short S4: with the boundary pair's `FlatEdgeTable` still unread, a cancel raised after the frame waves
    /// returns `Cancelled` before the edge-table wave is requested. Cold, the same query reads 4 ranges with 1
    /// edge-table read (`pack_row_search_stepper_boundary_pair_edge_table_cold_and_cached`), so the first 3 ranges
    /// are fed and the cancel then lands before the 4th.
    #[test]
    fn pack_row_search_stepper_cancel_before_edge_table_reads_nothing() {
        let (data, toc, edge, ids) = row_fixture(true);
        let (slices, chunk_rows) = row_fixture_pair_only_slices(&ids);
        let needle: &[u8] = b"XXthesis";
        let (remote, reader) = remote_row_pack(&data, &toc, &edge);
        let flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
        let flag_dyn: Arc<dyn CancelFlag> = flag.clone();
        let mut stepper = PackRowSearchStepper::new(
            slices,
            chunk_rows,
            0,
            needle.to_vec(),
            false,
            4,
            remote.is_remote(),
            remote.retained_tail_start(),
        );
        for wave in 1..=3 {
            let PackSearchWave::NeedRanges(ranges) =
                stepper.step(&remote, None, Some(&flag_dyn)).unwrap()
            else {
                panic!("wave {wave} before the edge table is a pack wave");
            };
            assert!(
                ranges
                    .iter()
                    .all(|r| r.start >= edge.end || r.end <= edge.start),
                "wave {wave} reads no edge-table range"
            );
            let bufs = remote.read_pack_ranges_raw(&ranges).unwrap();
            stepper.feed(bufs).unwrap();
        }
        assert_eq!(reader.counts(), (3, 3, 0), "three non-edge waves so far");
        flag.cancel();
        assert!(
            matches!(
                stepper.step(&remote, None, Some(&flag_dyn)),
                Err(FormatError::Cancelled)
            ),
            "a cancel before the edge-table wave is Cancelled"
        );
        assert_eq!(
            reader.counts(),
            (3, 3, 0),
            "no edge-table read after the cancel"
        );
    }

    /// Long branch: a cancel flag already set when a long needle starts is `Cancelled` before any read, as for
    /// the short needle (test 12 of `pack_row_search_stepper_rejects_bad_input_and_misuse_without_payload_in_errors`).
    #[test]
    fn pack_row_search_stepper_long_needle_cancelled_before_classify_reads_nothing() {
        let (data, toc, edge, ids) = long_fixture();
        let slices = long_slices(&ids);
        let (slice_refs, slice_rows) = &slices[0];
        let (remote, reader) = remote_row_pack(&data, &toc, &edge);
        let mut stepper = PackRowSearchStepper::new(
            slice_refs.clone(),
            slice_rows.clone(),
            0,
            ROW_LONG_NEEDLE.to_vec(),
            false,
            4,
            remote.is_remote(),
            remote.retained_tail_start(),
        );
        let cancelled = crate::hooks::AtomicCancelFlag::new();
        cancelled.cancel();
        let cancelled: Arc<dyn CancelFlag> = Arc::new(cancelled);
        assert!(matches!(
            stepper.step(&remote, None, Some(&cancelled)),
            Err(FormatError::Cancelled)
        ));
        assert_eq!(reader.counts(), (0, 0, 0), "no read after an early cancel");
    }

    /// EB01 reject fixture: the needle `mnopqr` is in an interior chunk, its left probe `mno` is in the
    /// tail of a boundary chunk `X` (not of the adjacent pair), and its right probe `pqr` is in the head
    /// of the pair's right chunk `R`. The pair `(L, R)` therefore fails the EB01 left side.
    struct EbIds {
        hit: u32,
        left: u32,
        right: u32,
        tail_x: u32,
        head_y: u32,
    }

    fn eb01_reject_fixture() -> (Bytes, PackToc, Range<u64>, EbIds) {
        let mut builder = ChunkPackBuilder::new(
            [0xE3u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: 2 * 1024,
                enable_trigram_skip: true,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        builder.enable_boundary_tracking();
        let hit = builder
            .intern_chunk(
                format!("{}aaaa mnopqr bbbb{}", "a".repeat(200), "b".repeat(200)).as_bytes(),
            )
            .unwrap();
        let tail_x = builder
            .intern_chunk(format!("{}mno", "c".repeat(200)).as_bytes())
            .unwrap();
        let left = builder
            .intern_chunk(format!("{}xyz", "d".repeat(200)).as_bytes())
            .unwrap();
        let right = builder
            .intern_chunk(format!("eee{}", "e".repeat(200)).as_bytes())
            .unwrap();
        let head_y = builder
            .intern_chunk(format!("pqr{}", "f".repeat(200)).as_bytes())
            .unwrap();
        builder.mark_boundary_chunks(&[tail_x, left, right, head_y]);
        let mut data = Vec::new();
        builder.finish(&mut data).unwrap();
        let data = Bytes::from(data);
        let base = ChunkPackReader::open(Arc::new(SliceReader::new(data.to_vec()))).unwrap();
        let ps = *base.postscript();
        let edge = ps.edge_table_off..ps.edge_table_off + u64::from(ps.edge_table_len);
        let toc = base.toc().clone();
        (
            data,
            toc,
            edge,
            EbIds {
                hit,
                left,
                right,
                tail_x,
                head_y,
            },
        )
    }

    #[test]
    fn pack_row_search_stepper_eb01_reject_reads_no_edge_table_cold_or_cached() {
        let (data, toc, edge, ids) = eb01_reject_fixture();
        let rows = vec![
            PayloadRefRow::Chunks(vec![(0, ids.hit)]),
            PayloadRefRow::Chunks(vec![(0, ids.left), (0, ids.right)]),
            PayloadRefRow::Chunks(vec![(0, ids.tail_x)]),
            PayloadRefRow::Chunks(vec![(0, ids.head_y)]),
        ];
        let slices = vec![row_flat(&rows)];
        let chunk_rows = vec![Arc::new(vec![0usize, 1, 2, 3])];
        for ci in [false, true] {
            let needle: &[u8] = b"mnopqr";
            let reference = row_reference(&data, &toc, &slices, &chunk_rows, needle, ci, 4, None);
            assert_eq!(row_ones(&reference)[0], vec![0], "reference hits (ci={ci})");

            // Cold: EB01 rejects the (left, right) pair on both of its sides, so no edge-table read.
            let (remote, reader) = remote_row_pack(&data, &toc, &edge);
            let stepped =
                drive_row_stepper(&remote, &slices, &chunk_rows, needle, ci, 4, None).unwrap();
            assert_eq!(
                row_ones(&stepped),
                row_ones(&reference),
                "cold parity (ci={ci})"
            );
            assert_eq!(
                reader.counts(),
                (3, 3, 0),
                "cold (gets, waves, edge) (ci={ci})"
            );

            // Pre-cached edge table: the same reads, and still no edge-table refinement.
            let (remote, reader) = remote_row_pack(&data, &toc, &edge);
            remote.read_edge_table_flat().unwrap();
            reader.reset();
            let stepped =
                drive_row_stepper(&remote, &slices, &chunk_rows, needle, ci, 4, None).unwrap();
            assert_eq!(
                row_ones(&stepped),
                row_ones(&reference),
                "cached parity (ci={ci})"
            );
            assert_eq!(
                reader.counts(),
                (3, 3, 0),
                "pre-cached (gets, waves, edge) (ci={ci})"
            );
        }
    }

    #[test]
    fn pack_row_search_stepper_budget_rejections_match_reference_before_frame_reads() {
        // `check_chunks_budget` reads the decoded sizes from the TOC: the TOC clone's `raw_len` is inflated
        // past `MAX_BATCH_DECODED_BYTES`, so the rejection is reached before any frame is read.
        let (data, toc, edge, ids) = long_fixture_with(false);
        let slices = long_slices(&ids);
        let inflated = |cids: &[u32]| {
            let mut t = toc.clone();
            for &cid in cids {
                t.chunks[cid as usize].raw_len =
                    u32::try_from(crate::format::MAX_BATCH_DECODED_BYTES + 1).unwrap();
            }
            t
        };
        let outcome = |r: &Result<Vec<Bitmap>, FormatError>| match r {
            Ok(v) => format!("ok {:?}", row_ones(v)),
            Err(e) => format!("err {e:?}"),
        };

        // Case 3: multi-chunk rows only. TS03 and the PB02 prefetch are read; no frame wave.
        let (slice_refs, slice_rows) = &slices[2];
        let multi_toc = inflated(&[ids.split_a]);
        let reference = row_reference_result(
            &data,
            &multi_toc,
            slice_refs,
            slice_rows,
            ROW_LONG_NEEDLE,
            false,
            4,
            None,
        );
        let (remote, reader) = remote_row_pack(&data, &multi_toc, &edge);
        let stepped = drive_row_stepper(
            &remote,
            slice_refs,
            slice_rows,
            ROW_LONG_NEEDLE,
            false,
            4,
            None,
        );
        assert!(
            matches!(stepped, Err(FormatError::BoundsExceeded { .. })),
            "Case 3 rejects on the budget"
        );
        assert_eq!(outcome(&stepped), outcome(&reference), "Case 3 parity");
        assert_eq!(
            reader.counts().1,
            2,
            "Case 3: TS03 and the PB02 prefetch only, no frame wave"
        );

        // Case 4: single and multi rows in one wave. An inflated multi chunk rejects before the frame wave.
        let (slice_refs, slice_rows) = &slices[0];
        let multi_toc = inflated(&[ids.split_b]);
        let reference = row_reference_result(
            &data,
            &multi_toc,
            slice_refs,
            slice_rows,
            ROW_LONG_NEEDLE,
            false,
            4,
            None,
        );
        let (remote, reader) = remote_row_pack(&data, &multi_toc, &edge);
        let stepped = drive_row_stepper(
            &remote,
            slice_refs,
            slice_rows,
            ROW_LONG_NEEDLE,
            false,
            4,
            None,
        );
        assert!(
            matches!(stepped, Err(FormatError::BoundsExceeded { .. })),
            "Case 4 multi rejects on the budget"
        );
        assert_eq!(
            outcome(&stepped),
            outcome(&reference),
            "Case 4 multi parity"
        );
        assert_eq!(
            reader.counts().1,
            2,
            "Case 4 multi: no frame wave before the rejection"
        );

        // Case 4 with only a single-row chunk inflated: the budget counts the multi-chunk ids only, so the
        // stepper does not reject on the budget, and it matches the reference outcome.
        let single_toc = inflated(&[ids.single_hit]);
        let reference = row_reference_result(
            &data,
            &single_toc,
            slice_refs,
            slice_rows,
            ROW_LONG_NEEDLE,
            false,
            4,
            None,
        );
        let (remote, _reader) = remote_row_pack(&data, &single_toc, &edge);
        let stepped = drive_row_stepper(
            &remote,
            slice_refs,
            slice_rows,
            ROW_LONG_NEEDLE,
            false,
            4,
            None,
        );
        assert!(
            !matches!(stepped, Err(FormatError::BoundsExceeded { .. })),
            "single chunks are not budgeted"
        );
        assert_eq!(
            outcome(&stepped),
            outcome(&reference),
            "single-only inflation parity"
        );
    }

    #[test]
    fn pack_row_search_stepper_same_frame_sibling_is_retained_with_parity() {
        // The hit shares its frame with `miss[0]`, and both sit in one multi-chunk row: a matched hit
        // retains its same-frame sibling as well.
        let (data, toc, edge, ids) = row_fixture(true);
        let rows = vec![
            PayloadRefRow::Chunks(vec![(0, ids.hit), (0, ids.miss[0])]),
            PayloadRefRow::Chunks(vec![(0, ids.miss[1])]),
        ];
        let slices = vec![row_flat(&rows)];
        let chunk_rows = vec![Arc::new(vec![0usize, 1])];
        assert_eq!(
            toc.chunks[ids.hit as usize].frame_id,
            toc.chunks[ids.miss[0] as usize].frame_id
        );
        let pack_id = [0xE1u8; 16];

        let ref_retained = RetainedPackChunks::new(usize::MAX / 4);
        let reference = row_reference(
            &data,
            &toc,
            &slices,
            &chunk_rows,
            b"INTERIOR_SHORT_HIT",
            false,
            1,
            Some((pack_id, &ref_retained)),
        );
        let ref_keys: std::collections::BTreeSet<u32> = ref_retained
            .into_map()
            .keys()
            .map(|&(_, cid)| cid)
            .collect();

        let (remote, _reader) = remote_row_pack(&data, &toc, &edge);
        let retained = RetainedPackChunks::new(usize::MAX / 4);
        let stepped = drive_row_stepper(
            &remote,
            &slices,
            &chunk_rows,
            b"INTERIOR_SHORT_HIT",
            false,
            1,
            Some((pack_id, &retained)),
        )
        .unwrap();
        let keys: std::collections::BTreeSet<u32> =
            retained.into_map().keys().map(|&(_, cid)| cid).collect();

        assert_eq!(row_ones(&stepped), row_ones(&reference), "sibling parity");
        assert_eq!(keys, ref_keys, "retained key set matches the reference");
        assert!(
            keys.contains(&ids.hit) && keys.contains(&ids.miss[0]),
            "hit and same-frame sibling retained: {keys:?}"
        );
    }

    #[test]
    fn pack_row_search_stepper_large_slices_drive_parallel_cpu_branches_with_parity() {
        // 12 slices x 2,000 rows = 24,000 rows (>= MULTI_MB_PARALLEL_MIN_ROWS): Step 0 and the scatter run
        // in parallel, and the all-multi-chunk long-needle slices run the disjoint pruning in parallel.
        let (data, toc, edge, ids) = row_fixture(true);
        let mut short_slices = Vec::new();
        let mut short_rows = Vec::new();
        let mut long_slices = Vec::new();
        let mut long_rows = Vec::new();
        for s in 0..12usize {
            let mut mixed = Vec::with_capacity(2_000);
            let mut all_multi = Vec::with_capacity(2_000);
            for local in 0..2_000usize {
                let g = s * 2_000 + local;
                mixed.push(match g % 3 {
                    0 => PayloadRefRow::Chunks(vec![(0, ids.hit)]),
                    1 => PayloadRefRow::Chunks(vec![(0, ids.left), (0, ids.right)]),
                    _ => PayloadRefRow::Chunks(vec![(0, ids.miss[0])]),
                });
                all_multi.push(PayloadRefRow::Chunks(vec![(0, ids.left), (0, ids.right)]));
            }
            short_slices.push(row_flat(&mixed));
            short_rows.push(Arc::new((0..2_000usize).collect::<Vec<usize>>()));
            long_slices.push(row_flat(&all_multi));
            long_rows.push(Arc::new((0..2_000usize).collect::<Vec<usize>>()));
        }
        for (needle, slices, rows) in [
            (&b"INTERIOR_SHORT_HIT"[..], &short_slices, &short_rows),
            (&b"photosynthesis"[..], &short_slices, &short_rows),
            (ROW_LONG_NEEDLE, &long_slices, &long_rows),
        ] {
            let reference = row_reference(&data, &toc, slices, rows, needle, false, 4, None);
            let (remote, _reader) = remote_row_pack(&data, &toc, &edge);
            let stepped = drive_row_stepper(&remote, slices, rows, needle, false, 4, None).unwrap();
            assert_eq!(
                row_ones(&stepped),
                row_ones(&reference),
                "large parity for {:?}",
                sh(needle)
            );
        }
    }

    #[test]
    fn cr01_stepper_fuses_pb02_and_eb01_into_single_wave() {
        let pack_id = [0xD1u8; 16];
        let (gran, cap, _) = PackPostingGranularity::parse_mode("frame16");
        let mut pb = ChunkPackBuilder::new(
            pack_id,
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: cap.unwrap_or(16 * 1024),
                max_frame_raw_bytes_cap: cap,
                enable_trigram_skip: true,
                posting_granularity: gran,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        pb.enable_boundary_tracking();
        for i in 0..120u32 {
            pb.intern_chunk(
                format!("interior_{i:04}_photosynthesis_{}", "x".repeat(120)).as_bytes(),
            )
            .unwrap();
        }
        let l = pb
            .intern_chunk(format!("{}photosyn", "p".repeat(80)).as_bytes())
            .unwrap();
        let r = pb
            .intern_chunk(format!("thesis{}", "q".repeat(80)).as_bytes())
            .unwrap();
        pb.mark_boundary_chunks(&[l, r]);
        let mut bytes = Vec::new();
        pb.finish(&mut bytes).unwrap();
        let data = Bytes::from(bytes);

        let base = ChunkPackReader::open(Arc::new(SliceReader::new(data.to_vec()))).unwrap();
        let ps = *base.postscript();
        let edge = ps.edge_table_off..ps.edge_table_off + u64::from(ps.edge_table_len);
        let toc = base.toc().clone();

        let ref_reader = Arc::new(Cr01CountingReader::new(
            data.clone(),
            false,
            true,
            edge.clone(),
        ));
        let ref_pack = ChunkPackReader::open_with_toc(ref_reader, Arc::new(toc.clone())).unwrap();
        let reference =
            prepare_cr01_pack_plan(&ref_pack, b"photosynthesis", false, 4, None).unwrap();

        let reader = Arc::new(Cr01CountingReader::new(data, true, false, edge));
        let pack = ChunkPackReader::open_with_toc(reader.clone(), Arc::new(toc)).unwrap();
        let mut stepper = Cr01PackPlanStepper::new(
            b"photosynthesis".to_vec(),
            false,
            4,
            true,
            pack.retained_tail_start(),
        );

        // Wave 1: TS03
        let PackSearchWave::NeedRanges(w1) = stepper.step(&pack, None).unwrap() else {
            panic!("expected TS03 wave");
        };
        stepper
            .feed(pack.read_pack_ranges_raw(&w1).unwrap())
            .unwrap();

        // Wave 2: fused PB02 + EB01
        let PackSearchWave::NeedRanges(w2) = stepper.step(&pack, None).unwrap() else {
            panic!("expected fused PB02+EB01 wave");
        };
        stepper
            .feed(pack.read_pack_ranges_raw(&w2).unwrap())
            .unwrap();

        // Next step evaluates both PB02 and EB01 without emitting a separate EB01 wave, advancing to Frames.
        let PackSearchWave::NeedRanges(w3) = stepper.step(&pack, None).unwrap() else {
            panic!("expected Frames wave immediately after fused PB02+EB01");
        };
        assert!(
            !pack.toc().edge_posting_buckets.lock().unwrap().is_empty(),
            "EB01 buckets must be installed from the single fused wave"
        );
        assert_eq!(
            reader.counts().1,
            2,
            "TS03 + fused PB02/EB01 = 2 waves before Frames"
        );
        stepper
            .feed(pack.read_pack_ranges_raw(&w3).unwrap())
            .unwrap();

        assert!(matches!(
            stepper.step(&pack, None).unwrap(),
            PackSearchWave::Done
        ));
        assert_eq!(stepper.into_result(), reference);
        assert_eq!(reader.counts(), (3, 3, 1));
    }

    #[test]
    fn cr01_stepper_piggybacks_small_edge_table_on_remote_short_frames_only() {
        let pack_id = [0xD2u8; 16];
        let (gran, cap, _) = PackPostingGranularity::parse_mode("frame16");
        let build_pack = |extra_boundary_chunks: usize| {
            let mut pb = ChunkPackBuilder::new(
                pack_id,
                PackWriteOptions {
                    codec: Codec::Zstd,
                    zstd_level: 1,
                    target_frame_raw_bytes: cap.unwrap_or(16 * 1024),
                    max_frame_raw_bytes_cap: cap,
                    enable_trigram_skip: true,
                    posting_granularity: gran,
                    compress_toc_lz4: false,
                    write_threads: 1,
                    ..PackWriteOptions::default()
                },
            );
            pb.enable_boundary_tracking();
            for i in 0..80u32 {
                pb.intern_chunk(
                    format!("hit_{i:04}_photosynthesis_{}", "x".repeat(120)).as_bytes(),
                )
                .unwrap();
            }
            for i in 0..extra_boundary_chunks {
                let mut buf = Vec::with_capacity(140);
                let mut x = (i as u64)
                    .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                    .wrapping_add(1);
                for _ in 0..70 {
                    x ^= x >> 30;
                    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    x ^= x >> 27;
                    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
                    x ^= x >> 31;
                    let b = (x & 0xFF) as u8;
                    const HEX: &[u8; 16] = b"0123456789abcdef";
                    buf.push(HEX[(b >> 4) as usize]);
                    buf.push(HEX[(b & 0x0F) as usize]);
                }
                let c = pb.intern_chunk(&buf).unwrap();
                pb.mark_boundary_chunk(c);
            }
            let l = pb
                .intern_chunk(format!("{}photosyn", "p".repeat(80)).as_bytes())
                .unwrap();
            let r = pb
                .intern_chunk(format!("thesis{}", "q".repeat(80)).as_bytes())
                .unwrap();
            pb.mark_boundary_chunks(&[l, r]);
            let mut bytes = Vec::new();
            pb.finish(&mut bytes).unwrap();
            let data = Bytes::from(bytes);
            let base = ChunkPackReader::open(Arc::new(SliceReader::new(data.to_vec()))).unwrap();
            let ps = *base.postscript();
            let edge = ps.edge_table_off..ps.edge_table_off + u64::from(ps.edge_table_len);
            let toc = base.toc().clone();
            (data, ps, edge, toc)
        };

        let (small_data, small_ps, small_edge, small_toc) = build_pack(0);
        assert!(u64::from(small_ps.edge_table_len) <= CR01_PIGGYBACK_EDGE_TABLE_MAX_BYTES);

        // (a) Remote short needle with boundary candidates and surviving interior chunks piggybacks FlatEdgeTable.
        {
            let reader = Arc::new(Cr01CountingReader::new(
                small_data.clone(),
                true,
                false,
                small_edge.clone(),
            ));
            let pack = ChunkPackReader::open_with_toc(reader.clone(), Arc::new(small_toc.clone()))
                .unwrap();
            let mut stepper = Cr01PackPlanStepper::new(
                b"photosynthesis".to_vec(),
                false,
                4,
                true,
                pack.retained_tail_start(),
            );
            for _ in 0..2 {
                let PackSearchWave::NeedRanges(r) = stepper.step(&pack, None).unwrap() else {
                    panic!("expected wave before Frames");
                };
                stepper
                    .feed(pack.read_pack_ranges_raw(&r).unwrap())
                    .unwrap();
            }
            let PackSearchWave::NeedRanges(frames_r) = stepper.step(&pack, None).unwrap() else {
                panic!("expected Frames wave");
            };
            assert!(!pack.edge_table_is_cached());
            assert_eq!(reader.counts().2, 0);
            stepper
                .feed(pack.read_pack_ranges_raw(&frames_r).unwrap())
                .unwrap();
            assert!(matches!(
                stepper.step(&pack, None).unwrap(),
                PackSearchWave::Done
            ));
            assert!(
                pack.edge_table_is_cached(),
                "small FlatEdgeTable must be cached immediately after remote short Frames wave"
            );
            assert_eq!(reader.counts().2, 1);
        }

        // (b) coalesce_remote = false (local 1T): FlatEdgeTable is NOT piggybacked on Frames.
        {
            let reader = Arc::new(Cr01CountingReader::new(
                small_data.clone(),
                true,
                false,
                small_edge.clone(),
            ));
            let pack = ChunkPackReader::open_with_toc(reader.clone(), Arc::new(small_toc.clone()))
                .unwrap();
            let mut stepper = Cr01PackPlanStepper::new(
                b"photosynthesis".to_vec(),
                false,
                1,
                false,
                pack.retained_tail_start(),
            );
            let mut wave = stepper.step(&pack, None).unwrap();
            while let PackSearchWave::NeedRanges(r) = wave {
                stepper
                    .feed(pack.read_pack_ranges_raw(&r).unwrap())
                    .unwrap();
                wave = stepper.step(&pack, None).unwrap();
            }
            assert!(!pack.edge_table_is_cached());
            assert_eq!(reader.counts().2, 0);
        }

        // (c) long == true: FlatEdgeTable is NOT piggybacked on Frames.
        {
            let long_needle = format!("{}photosynthesis{}", "p".repeat(70), "q".repeat(70));
            let reader = Arc::new(Cr01CountingReader::new(small_data, true, false, small_edge));
            let pack = ChunkPackReader::open_with_toc(reader.clone(), Arc::new(small_toc)).unwrap();
            let plan = drive_cr01_stepper(&pack, long_needle.as_bytes(), false, 4).unwrap();
            assert!(plan.is_some());
            assert!(!pack.edge_table_is_cached());
            assert_eq!(reader.counts().2, 0);
        }

        // (d) edge_table_len > 256 KiB: FlatEdgeTable is NOT piggybacked on Frames.
        {
            let (big_data, big_ps, big_edge, big_toc) = build_pack(6_000);
            assert!(
                u64::from(big_ps.edge_table_len) > CR01_PIGGYBACK_EDGE_TABLE_MAX_BYTES,
                "fixture edge_table_len={} must exceed 256 KiB",
                big_ps.edge_table_len
            );
            let reader = Arc::new(Cr01CountingReader::new(big_data, true, false, big_edge));
            let pack = ChunkPackReader::open_with_toc(reader.clone(), Arc::new(big_toc)).unwrap();
            let plan = drive_cr01_stepper(&pack, b"photosynthesis", false, 4).unwrap();
            assert!(plan.is_some());
            assert!(!pack.edge_table_is_cached());
            assert_eq!(reader.counts().2, 0);
        }
    }

    #[test]
    fn cr01_stepper_long_needle_checks_tiny_middle_before_posting_wave() {
        let mut pb = ChunkPackBuilder::new(
            [0xD3u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: 16 * 1024,
                enable_trigram_skip: true,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        pb.enable_boundary_tracking();
        for i in 0..200u32 {
            pb.intern_chunk(format!("row_{i:04}_photosynthesis_{}", "r".repeat(140)).as_bytes())
                .unwrap();
        }
        let tiny = pb.intern_chunk(b"abcd").unwrap();
        pb.mark_boundary_chunk_edges(tiny, true, true);
        let mut bytes = Vec::new();
        pb.finish(&mut bytes).unwrap();
        let data = Bytes::from(bytes);

        let base = ChunkPackReader::open(Arc::new(SliceReader::new(data.to_vec()))).unwrap();
        let ps = *base.postscript();
        let edge = ps.edge_table_off..ps.edge_table_off + u64::from(ps.edge_table_len);
        let toc = base.toc().clone();

        let reader = Arc::new(Cr01CountingReader::new(data, true, false, edge));
        let pack = ChunkPackReader::open_with_toc(reader.clone(), Arc::new(toc)).unwrap();
        let long_needle = format!("{}photosynthesis{}", "p".repeat(70), "q".repeat(70));
        let plan = drive_cr01_stepper(&pack, long_needle.as_bytes(), false, 4).unwrap();
        assert_eq!(plan, None);
        assert_eq!(
            reader.counts(),
            (1, 1, 0),
            "only TS03 is read; tiny_middle bailout emits 0 PB02/EB01 waves"
        );
    }

    #[test]
    fn cr01_stepper_fused_eb01_stays_cached_on_surviving_cap_bailout() {
        let mut pb = ChunkPackBuilder::new(
            [0xD4u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: 32 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Chunk,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        pb.enable_boundary_tracking();
        for i in 0..=CR01_MAX_PB02_SURVIVING_CIDS {
            pb.intern_chunk(format!("cap_{i:05}_photosynthesis_{}", "x".repeat(40)).as_bytes())
                .unwrap();
        }
        // Keep `photosynthesis` below Chunk-mode's 35% `dense_threshold` so PB02 stays selective
        // rather than promoting to `All`, while still exceeding `CR01_MAX_PB02_SURVIVING_CIDS`.
        for i in 0..32_000u32 {
            pb.intern_chunk(format!("neutral_pad_{i:05}_{}", "z".repeat(40)).as_bytes())
                .unwrap();
        }
        let left = pb
            .intern_chunk(format!("{}photosyn", "p".repeat(80)).as_bytes())
            .unwrap();
        let right = pb
            .intern_chunk(format!("thesis{}", "q".repeat(80)).as_bytes())
            .unwrap();
        pb.mark_boundary_chunks(&[left, right]);
        let mut bytes = Vec::new();
        pb.finish(&mut bytes).unwrap();
        let data = Bytes::from(bytes);

        let base = ChunkPackReader::open(Arc::new(SliceReader::new(data.to_vec()))).unwrap();
        let ps = *base.postscript();
        let edge = ps.edge_table_off..ps.edge_table_off + u64::from(ps.edge_table_len);
        let toc = base.toc().clone();

        let reader = Arc::new(Cr01CountingReader::new(data.clone(), true, false, edge));
        let pack = ChunkPackReader::open_with_toc(reader.clone(), Arc::new(toc.clone())).unwrap();
        let plan = drive_cr01_stepper(&pack, b"photosynthesis", false, 4).unwrap();
        assert_eq!(
            plan, None,
            "surviving > CR01_MAX_PB02_SURVIVING_CIDS bails out"
        );
        assert!(
            !pack.toc().edge_posting_buckets.lock().unwrap().is_empty(),
            "fused EB01 buckets must stay cached in pack.toc() after CR01 cap bailout"
        );

        // A fallback PackRowSearchStepper on the same pack needs 0 EB01/PB02/TS03 GETs.
        reader.reset();
        let rows = vec![PayloadRefRow::Chunks(vec![(0, left), (0, right)])];
        let slices = vec![row_flat(&rows)];
        let chunk_rows = vec![Arc::new(vec![0usize])];
        let reference = row_reference(
            &data,
            &toc,
            &slices,
            &chunk_rows,
            b"photosynthesis",
            false,
            4,
            None,
        );
        let mut row_stepper = PackRowSearchStepper::new(
            slices,
            chunk_rows,
            0,
            b"photosynthesis".to_vec(),
            false,
            4,
            pack.is_remote(),
            pack.retained_tail_start(),
        );
        let mut wave_ranges_log = Vec::new();
        let mut row_wave = row_stepper.step(&pack, None, None).unwrap();
        while let PackSearchWave::NeedRanges(ranges) = row_wave {
            wave_ranges_log.push(ranges.clone());
            let bufs = pack.read_pack_ranges_raw(&ranges).unwrap();
            row_stepper.feed(bufs).unwrap();
            row_wave = row_stepper.step(&pack, None, None).unwrap();
        }
        let stepped = row_stepper.into_bitmaps();
        assert_eq!(row_ones(&stepped), row_ones(&reference));
        assert_eq!(row_ones(&stepped)[0], vec![0]);
        assert_eq!(
            reader.counts(),
            (1, 1, 1),
            "only FlatEdgeTable is read; TS03, PB02, and EB01 are all cached: {wave_ranges_log:?}"
        );
    }

    #[test]
    fn pack_row_search_stepper_fuses_pb02_and_eb01_into_single_wave() {
        let (data, toc, edge, ids) = row_fixture(true);
        let (slices, chunk_rows) = row_fixture_pair_only_slices(&ids);
        let needle: &[u8] = b"XXthesis";
        let reference = row_reference(&data, &toc, &slices, &chunk_rows, needle, false, 4, None);
        assert_eq!(row_ones(&reference)[0], vec![2]);

        let (remote, reader) = remote_row_pack(&data, &toc, &edge);
        let mut stepper = PackRowSearchStepper::new(
            slices,
            chunk_rows,
            0,
            needle.to_vec(),
            false,
            4,
            remote.is_remote(),
            remote.retained_tail_start(),
        );

        // Wave 1: TS03
        let PackSearchWave::NeedRanges(w1) = stepper.step(&remote, None, None).unwrap() else {
            panic!("expected TS03 wave");
        };
        stepper
            .feed(remote.read_pack_ranges_raw(&w1).unwrap())
            .unwrap();

        // Wave 2: fused PB02 + EB01
        let PackSearchWave::NeedRanges(w2) = stepper.step(&remote, None, None).unwrap() else {
            panic!("expected fused PB02+EB01 wave");
        };
        stepper
            .feed(remote.read_pack_ranges_raw(&w2).unwrap())
            .unwrap();

        // Next step consumes both PB02 and EB01 without emitting an extra EB01 wave, advancing to Frames.
        let PackSearchWave::NeedRanges(w3) = stepper.step(&remote, None, None).unwrap() else {
            panic!("expected Frames wave immediately after fused PB02+EB01");
        };
        assert!(
            !remote.toc().edge_posting_buckets.lock().unwrap().is_empty(),
            "EB01 buckets must be installed from the single fused wave"
        );
        assert_eq!(
            reader.counts().1,
            2,
            "TS03 + fused PB02/EB01 = 2 waves before Frames"
        );
        stepper
            .feed(remote.read_pack_ranges_raw(&w3).unwrap())
            .unwrap();

        // Wave 4: FlatEdgeTable
        let PackSearchWave::NeedRanges(w4) = stepper.step(&remote, None, None).unwrap() else {
            panic!("expected FlatEdgeTable wave");
        };
        stepper
            .feed(remote.read_pack_ranges_raw(&w4).unwrap())
            .unwrap();

        assert!(matches!(
            stepper.step(&remote, None, None).unwrap(),
            PackSearchWave::Done
        ));
        assert_eq!(row_ones(&stepper.into_bitmaps()), row_ones(&reference));
        assert_eq!(reader.counts(), (4, 4, 1));
    }
}
