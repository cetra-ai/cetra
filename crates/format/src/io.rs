//! Byte-range reader abstraction, local/slice readers, and exact 1 MiB S3 simulator.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
use std::ops::Range;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{Bytes, BytesMut};

use crate::FormatError;
use crate::format::FLAG_HAS_PACK_PATHS;
#[cfg(not(target_arch = "wasm32"))]
use crate::format::validate_relative_pack_path;
#[cfg(not(target_arch = "wasm32"))]
use crate::payload::pack::{ChunkPackReader, PackToc};
use crate::reader::CetraFileMeta;
#[cfg(not(target_arch = "wasm32"))]
use crate::reader::PackResolver;
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;

/// Exact `ReadCache` alignment unit (1 MiB, matching `crates/storage/src/read_cache.rs`).
pub const S3_CACHE_BLOCK_BYTES: u64 = 1 << 20;

/// Maximum prefetched tail buffer size retained by [`TailCachedReader`] (`1 MiB`).
pub(crate) const MAX_RETAINED_TAIL_BYTES: usize = 1024 * 1024;

/// Abstract synchronous byte-range reader for `.cetra` and `.ctpk` files.
pub trait RangeReader: Send + Sync {
    /// Total length of the underlying file/object in bytes.
    fn file_len(&self) -> u64;

    /// Reads an exact byte range `[range.start .. range.end)`.
    fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError>;

    /// Reads a batch of byte ranges in order.
    fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
        let mut out = Vec::with_capacity(ranges.len());
        for range in ranges {
            out.push(self.read_range(range.clone())?);
        }
        Ok(out)
    }

    /// Returns `true` when backed by a high-latency remote store (e.g. S3) where
    /// eliminating sequential round-trip waves outweighs small speculative reads
    /// or lightweight concurrency overlap.
    ///
    /// Implementations returning `true` MUST support concurrent `read_range` /
    /// `read_ranges` calls from scoped OS threads (e.g. async bridges must use a
    /// multi-threaded or background reactor, never `tokio::runtime::current_thread`).
    /// Local slice/file readers return `false`.
    fn is_remote(&self) -> bool {
        false
    }

    /// Returns `true` when individual per-frame [`Self::read_range`] calls from concurrent
    /// worker threads are cheap and lock-free (e.g. in-memory slices or local `pread64` files),
    /// allowing parallel frame scans to overlap I/O with decompression instead of pre-fetching
    /// all frames up front via [`Self::read_ranges`].
    ///
    /// Defaults to `false` so remote, simulated-S3, and batched object-store readers always
    /// keep single-wave coalesced `read_ranges` I/O.
    fn supports_parallel_local_reads(&self) -> bool {
        false
    }
}

/// Views a sub-range `[base .. base + len)` of an inner [`RangeReader`] as offset `0..len`.
pub struct SubRangeReader {
    inner: Arc<dyn RangeReader>,
    base: u64,
    len: u64,
}

impl fmt::Debug for SubRangeReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubRangeReader")
            .field("base", &self.base)
            .field("len", &self.len)
            .finish()
    }
}

impl SubRangeReader {
    /// Rejects `base + len` overflow or `base + len > inner.file_len()` with [`FormatError::Corrupt`].
    pub fn new(inner: Arc<dyn RangeReader>, base: u64, len: u64) -> Result<Self, FormatError> {
        let end = base.checked_add(len).ok_or(FormatError::Corrupt {
            reason: "sub-range end overflows u64",
        })?;
        if end > inner.file_len() {
            return Err(FormatError::Corrupt {
                reason: "sub-range exceeds inner file_len",
            });
        }
        Ok(Self { inner, base, len })
    }
}

impl RangeReader for SubRangeReader {
    fn file_len(&self) -> u64 {
        self.len
    }

    fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
        validate_range(&range, self.len)?;
        self.inner
            .read_range((self.base + range.start)..(self.base + range.end))
    }

    fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
        let mut translated = Vec::with_capacity(ranges.len());
        for r in ranges {
            validate_range(r, self.len)?;
            translated.push((self.base + r.start)..(self.base + r.end));
        }
        self.inner.read_ranges(&translated)
    }

    fn is_remote(&self) -> bool {
        self.inner.is_remote()
    }

    fn supports_parallel_local_reads(&self) -> bool {
        self.inner.supports_parallel_local_reads()
    }
}

/// Wraps a remote [`RangeReader`] with the already-fetched tail buffer `[tail_start..tail_end)`,
/// serving full hits with zero I/O and trimming straddling ranges to only their uncached prefix.
pub(crate) struct TailCachedReader {
    inner: Arc<dyn RangeReader>,
    tail_start: u64,
    tail_end: u64,
    tail: Bytes,
}

impl fmt::Debug for TailCachedReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TailCachedReader")
            .field("file_len", &self.inner.file_len())
            .field("tail_start", &self.tail_start)
            .field("tail_end", &self.tail_end)
            .field("tail_len", &self.tail.len())
            .finish()
    }
}

impl TailCachedReader {
    /// Constructs a [`TailCachedReader`] covering `[tail_start .. tail_start + tail.len())`.
    pub(crate) fn new(
        inner: Arc<dyn RangeReader>,
        tail_start: u64,
        tail: Bytes,
    ) -> Result<Self, FormatError> {
        let tail_end =
            tail_start
                .checked_add(tail.len() as u64)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "tail cache end overflows u64",
                })?;
        if tail_end > inner.file_len() {
            return Err(FormatError::Corrupt {
                reason: "tail cache extends past file_len",
            });
        }
        Ok(Self {
            inner,
            tail_start,
            tail_end,
            tail,
        })
    }

    fn slice_tail(&self, start: u64, end: u64) -> Result<Bytes, FormatError> {
        let rel_s =
            usize::try_from(start - self.tail_start).map_err(|_| FormatError::BoundsExceeded {
                reason: "tail slice start overflows usize",
            })?;
        let rel_e =
            usize::try_from(end - self.tail_start).map_err(|_| FormatError::BoundsExceeded {
                reason: "tail slice end overflows usize",
            })?;
        if rel_s > rel_e || rel_e > self.tail.len() {
            return Err(FormatError::Corrupt {
                reason: "tail slice out of bounds",
            });
        }
        Ok(self.tail.slice(rel_s..rel_e))
    }
}

impl RangeReader for TailCachedReader {
    fn file_len(&self) -> u64 {
        self.inner.file_len()
    }

    fn is_remote(&self) -> bool {
        self.inner.is_remote()
    }

    fn supports_parallel_local_reads(&self) -> bool {
        self.inner.supports_parallel_local_reads()
    }

    fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
        validate_range(&range, self.inner.file_len())?;
        if range.start == range.end {
            return Ok(Bytes::new());
        }
        if range.start >= self.tail_start && range.end <= self.tail_end {
            return self.slice_tail(range.start, range.end);
        }
        if range.start < self.tail_start
            && range.end > self.tail_start
            && range.end <= self.tail_end
        {
            let expected_prefix = self.tail_start - range.start;
            let prefix = self.inner.read_range(range.start..self.tail_start)?;
            if prefix.len() as u64 != expected_prefix {
                return Err(FormatError::Corrupt {
                    reason: "short read on straddling tail prefix",
                });
            }
            let suffix = self.slice_tail(self.tail_start, range.end)?;
            let total_len = usize::try_from(range.end - range.start).map_err(|_| {
                FormatError::BoundsExceeded {
                    reason: "straddling range exceeds usize",
                }
            })?;
            let mut buf = BytesMut::with_capacity(total_len);
            buf.extend_from_slice(&prefix);
            buf.extend_from_slice(&suffix);
            return Ok(buf.freeze());
        }
        self.inner.read_range(range)
    }

    fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
        let file_len = self.inner.file_len();
        for r in ranges {
            validate_range(r, file_len)?;
        }
        if ranges.is_empty() {
            return Ok(Vec::new());
        }

        enum SlotPlan {
            Ready(Bytes),
            FullMiss(usize),
            Straddle {
                miss_idx: usize,
                expected_prefix: u64,
                suffix: Bytes,
            },
        }

        let mut plans = Vec::with_capacity(ranges.len());
        let mut misses: Vec<Range<u64>> = Vec::new();
        for r in ranges {
            if r.start == r.end {
                plans.push(SlotPlan::Ready(Bytes::new()));
            } else if r.start >= self.tail_start && r.end <= self.tail_end {
                plans.push(SlotPlan::Ready(self.slice_tail(r.start, r.end)?));
            } else if r.start < self.tail_start && r.end > self.tail_start && r.end <= self.tail_end
            {
                let suffix = self.slice_tail(self.tail_start, r.end)?;
                let miss_idx = misses.len();
                let expected_prefix = self.tail_start - r.start;
                misses.push(r.start..self.tail_start);
                plans.push(SlotPlan::Straddle {
                    miss_idx,
                    expected_prefix,
                    suffix,
                });
            } else {
                let miss_idx = misses.len();
                misses.push(r.clone());
                plans.push(SlotPlan::FullMiss(miss_idx));
            }
        }

        let mut fetched_slots: Vec<Option<Bytes>> = if misses.is_empty() {
            Vec::new()
        } else {
            let fetched = self.inner.read_ranges(&misses)?;
            if fetched.len() != misses.len() {
                return Err(FormatError::Corrupt {
                    reason: "inner read_ranges returned wrong range count",
                });
            }
            fetched.into_iter().map(Some).collect()
        };

        let mut out = Vec::with_capacity(plans.len());
        for plan in plans {
            match plan {
                SlotPlan::Ready(bytes) => out.push(bytes),
                SlotPlan::FullMiss(miss_idx) => {
                    let bytes = fetched_slots[miss_idx].take().ok_or(FormatError::Corrupt {
                        reason: "missing fetched range from inner reader",
                    })?;
                    out.push(bytes);
                }
                SlotPlan::Straddle {
                    miss_idx,
                    expected_prefix,
                    suffix,
                } => {
                    let prefix = fetched_slots[miss_idx].take().ok_or(FormatError::Corrupt {
                        reason: "missing straddling prefix from inner reader",
                    })?;
                    if prefix.len() as u64 != expected_prefix {
                        return Err(FormatError::Corrupt {
                            reason: "short read on straddling tail prefix",
                        });
                    }
                    let total_len = prefix.len().checked_add(suffix.len()).ok_or(
                        FormatError::BoundsExceeded {
                            reason: "straddling range exceeds usize",
                        },
                    )?;
                    let mut buf = BytesMut::with_capacity(total_len);
                    buf.extend_from_slice(&prefix);
                    buf.extend_from_slice(&suffix);
                    out.push(buf.freeze());
                }
            }
        }
        Ok(out)
    }
}

/// In-memory [`RangeReader`] serving exact pre-staged byte ranges and an optional immutable
/// `retained_tail`, failing with `FormatError::Corrupt { reason: "unstaged byte range" }` on any
/// un-staged read. Always reports `supports_parallel_local_reads() == false`.
///
/// Manual privacy-safe `fmt::Debug` logs `file_len`, `is_remote`, `retained_tail_len` and
/// `staged_count` only, never the byte contents.
pub(crate) struct StagedRangeReader {
    file_len: u64,
    is_remote: bool,
    retained_tail: Option<(u64, Bytes)>,
    staged: Mutex<Vec<(Range<u64>, Bytes)>>,
}

impl fmt::Debug for StagedRangeReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let staged_count = self.staged.lock().unwrap_or_else(|p| p.into_inner()).len();
        f.debug_struct("StagedRangeReader")
            .field("file_len", &self.file_len)
            .field("is_remote", &self.is_remote)
            .field(
                "retained_tail_len",
                &self.retained_tail.as_ref().map(|(_, t)| t.len()),
            )
            .field("staged_count", &staged_count)
            .finish()
    }
}

/// Sorts `intervals` by start and merges overlapping or adjacent ones.
fn merge_intervals(mut intervals: Vec<Range<u64>>) -> Vec<Range<u64>> {
    intervals.sort_by_key(|r| r.start);
    let mut merged: Vec<Range<u64>> = Vec::with_capacity(intervals.len());
    for r in intervals {
        match merged.last_mut() {
            Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
            _ => merged.push(r),
        }
    }
    merged
}

impl StagedRangeReader {
    /// Validates that `retained_tail` (if `Some((tail_start, tail))`) does not overflow `u64`
    /// (`BoundsExceeded`) and satisfies `tail_start + tail.len() <= file_len` (`Corrupt`, matching
    /// `TailCachedReader::new`). Normalizes an empty `tail` to `None` so `retained_tail_start()`
    /// never returns `Some` for 0 bytes.
    pub(crate) fn new(
        file_len: u64,
        is_remote: bool,
        retained_tail: Option<(u64, Bytes)>,
    ) -> Result<Self, FormatError> {
        let retained_tail = match retained_tail {
            Some((tail_start, tail)) => {
                let tail_end = tail_start.checked_add(tail.len() as u64).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "staged tail end overflows u64",
                    },
                )?;
                if tail_end > file_len {
                    return Err(FormatError::Corrupt {
                        reason: "staged tail extends past file_len",
                    });
                }
                if tail.is_empty() {
                    None
                } else {
                    Some((tail_start, tail))
                }
            }
            None => None,
        };
        Ok(Self {
            file_len,
            is_remote,
            retained_tail,
            staged: Mutex::new(Vec::new()),
        })
    }

    /// Start of the retained tail, when one is held (never `Some` for an empty tail).
    pub(crate) fn retained_tail_start(&self) -> Option<u64> {
        self.retained_tail.as_ref().map(|(start, _)| *start)
    }

    /// Returns the clipped overlap of the retained tail with `range` as `(overlap_start, slice)`.
    /// Uses the exact `tail_start..tail_start + tail.len()` extent, never assuming the tail ends
    /// at `file_len`. Returns `None` when there is no tail or the overlap is empty.
    pub(crate) fn retained_tail_slice(&self, range: &Range<u64>) -> Option<(u64, Bytes)> {
        let (tail_start, tail) = self.retained_tail.as_ref()?;
        // `tail_start + tail.len()` was checked in `new`, so this cannot overflow.
        let tail_end = *tail_start + tail.len() as u64;
        let ov_start = range.start.max(*tail_start);
        let ov_end = range.end.min(tail_end);
        if ov_start >= ov_end {
            return None;
        }
        let rel_start = usize::try_from(ov_start - *tail_start).ok()?;
        let rel_end = usize::try_from(ov_end - *tail_start).ok()?;
        Some((ov_start, tail.slice(rel_start..rel_end)))
    }

    /// Sorted, merged intervals covered by the retained tail and every staged range.
    fn covered_intervals(&self, staged: &[(Range<u64>, Bytes)]) -> Vec<Range<u64>> {
        let mut covered: Vec<Range<u64>> = Vec::with_capacity(staged.len() + 1);
        if let Some((tail_start, tail)) = &self.retained_tail {
            covered.push(*tail_start..*tail_start + tail.len() as u64);
        }
        covered.extend(staged.iter().map(|(r, _)| r.clone()));
        merge_intervals(covered)
    }

    /// Validates every range against `0..=file_len` and returns the sorted, non-overlapping
    /// sub-ranges not covered by `covered`. Missing sub-ranges that overlap or touch are merged,
    /// and uncovered gaps are never bridged.
    fn missing_subranges_against_covered(
        &self,
        covered: &[Range<u64>],
        ranges: &[Range<u64>],
    ) -> Result<Vec<Range<u64>>, FormatError> {
        let mut missing: Vec<Range<u64>> = Vec::new();
        for r in ranges {
            validate_range(r, self.file_len)?;
            if r.start == r.end {
                continue;
            }
            let mut cursor = r.start;
            let first = covered.partition_point(|c| c.end <= r.start);
            for c in &covered[first..] {
                if c.start >= r.end || cursor >= r.end {
                    break;
                }
                if c.start > cursor {
                    missing.push(cursor..c.start);
                }
                cursor = cursor.max(c.end);
            }
            if cursor < r.end {
                missing.push(cursor..r.end);
            }
        }
        Ok(merge_intervals(missing))
    }

    /// Validates every range against `0..=file_len` and returns the sorted, non-overlapping
    /// sub-ranges not covered by the retained tail or any staged range. Missing sub-ranges that
    /// overlap or touch are merged, and uncovered gaps are never bridged.
    pub(crate) fn missing_subranges(
        &self,
        ranges: &[Range<u64>],
    ) -> Result<Vec<Range<u64>>, FormatError> {
        let covered = {
            let staged = self.staged.lock().unwrap_or_else(|p| p.into_inner());
            self.covered_intervals(&staged)
        };
        self.missing_subranges_against_covered(&covered, ranges)
    }

    /// Validates every range against `0..=file_len` and returns the sorted, non-overlapping
    /// sub-ranges not covered by `retained_tail` alone (ignoring transient staged ranges).
    /// Used by `ScanMachine::peek_next_wave_ranges` to predict Wave `N+1`'s exact wire ranges
    /// after `clear_staged()` runs between waves.
    pub(crate) fn missing_subranges_against_tail_only(
        &self,
        ranges: &[Range<u64>],
    ) -> Result<Vec<Range<u64>>, FormatError> {
        let covered = self.covered_intervals(&[]);
        self.missing_subranges_against_covered(&covered, ranges)
    }

    /// Validates `ranges.len() == bufs.len()`, every range against `0..=file_len`, and
    /// `buf.len() == range.len()` (`Corrupt` on mismatch) without mutating staged ranges.
    pub(crate) fn validate_ranges(
        &self,
        ranges: &[Range<u64>],
        bufs: &[Bytes],
    ) -> Result<(), FormatError> {
        if ranges.len() != bufs.len() {
            return Err(FormatError::Corrupt {
                reason: "staged range and buffer counts differ",
            });
        }
        for (r, buf) in ranges.iter().zip(bufs) {
            validate_range(r, self.file_len)?;
            if buf.len() as u64 != r.end - r.start {
                return Err(FormatError::Corrupt {
                    reason: "staged buffer length does not match its range",
                });
            }
        }
        Ok(())
    }

    /// Atomically validates and appends each non-empty `(range, buf)`.
    pub(crate) fn insert_ranges(
        &self,
        ranges: &[Range<u64>],
        bufs: Vec<Bytes>,
    ) -> Result<(), FormatError> {
        self.validate_ranges(ranges, &bufs)?;
        let mut staged = self.staged.lock().unwrap_or_else(|p| p.into_inner());
        for (r, buf) in ranges.iter().zip(bufs) {
            if r.start < r.end {
                staged.push((r.clone(), buf));
            }
        }
        Ok(())
    }

    /// Drops all transient staged ranges while preserving the retained tail.
    pub(crate) fn clear_staged(&self) {
        self.staged
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }
}

impl RangeReader for StagedRangeReader {
    fn file_len(&self) -> u64 {
        self.file_len
    }

    fn is_remote(&self) -> bool {
        self.is_remote
    }

    fn supports_parallel_local_reads(&self) -> bool {
        false
    }

    fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
        validate_range(&range, self.file_len)?;
        if range.start == range.end {
            return Ok(Bytes::new());
        }
        let len =
            usize::try_from(range.end - range.start).map_err(|_| FormatError::BoundsExceeded {
                reason: "staged range length overflows usize",
            })?;
        // Zero-copy hit inside the retained tail.
        if let Some((tail_start, tail)) = &self.retained_tail {
            let tail_end = *tail_start + tail.len() as u64;
            if range.start >= *tail_start && range.end <= tail_end {
                let rel_start = usize::try_from(range.start - *tail_start).map_err(|_| {
                    FormatError::BoundsExceeded {
                        reason: "tail slice start overflows usize",
                    }
                })?;
                return Ok(tail.slice(rel_start..rel_start + len));
            }
        }
        let staged = self.staged.lock().unwrap_or_else(|p| p.into_inner());
        // Zero-copy hit inside one staged buffer.
        for (r, buf) in staged.iter() {
            if range.start >= r.start && range.end <= r.end {
                let rel_start = usize::try_from(range.start - r.start).map_err(|_| {
                    FormatError::BoundsExceeded {
                        reason: "staged slice start overflows usize",
                    }
                })?;
                if rel_start + len > buf.len() {
                    return Err(FormatError::Corrupt {
                        reason: "unstaged byte range",
                    });
                }
                return Ok(buf.slice(rel_start..rel_start + len));
            }
        }
        // Straddling or adjacent pieces: walk the sorted pieces and assemble the bytes.
        let mut pieces: Vec<(u64, &Bytes)> = Vec::with_capacity(staged.len() + 1);
        if let Some((tail_start, tail)) = &self.retained_tail {
            pieces.push((*tail_start, tail));
        }
        pieces.extend(staged.iter().map(|(r, buf)| (r.start, buf)));
        pieces.sort_by_key(|(start, _)| *start);
        // Verify full coverage without allocating, so an un-staged huge range fails before a
        // `len`-sized buffer is reserved.
        let mut covered = range.start;
        for (piece_start, piece) in &pieces {
            if covered >= range.end || *piece_start > covered {
                break;
            }
            let piece_end = *piece_start + piece.len() as u64;
            if piece_end <= covered {
                continue;
            }
            covered = piece_end.min(range.end);
        }
        if covered < range.end {
            return Err(FormatError::Corrupt {
                reason: "unstaged byte range",
            });
        }
        let mut buf = BytesMut::with_capacity(len);
        let mut cursor = range.start;
        for (piece_start, piece) in pieces {
            if cursor >= range.end || piece_start > cursor {
                break;
            }
            let piece_end = piece_start + piece.len() as u64;
            if piece_end <= cursor {
                continue;
            }
            let take_end = piece_end.min(range.end);
            let rel_start =
                usize::try_from(cursor - piece_start).map_err(|_| FormatError::BoundsExceeded {
                    reason: "staged piece offset overflows usize",
                })?;
            let rel_end = usize::try_from(take_end - piece_start).map_err(|_| {
                FormatError::BoundsExceeded {
                    reason: "staged piece offset overflows usize",
                }
            })?;
            let bytes = piece.get(rel_start..rel_end).ok_or(FormatError::Corrupt {
                reason: "unstaged byte range",
            })?;
            buf.extend_from_slice(bytes);
            cursor = take_end;
        }
        if cursor < range.end {
            return Err(FormatError::Corrupt {
                reason: "unstaged byte range",
            });
        }
        Ok(buf.freeze())
    }
}

/// Zero-copy in-memory [`RangeReader`] backed by [`Bytes`].
#[derive(Clone)]
pub struct SliceReader {
    data: Bytes,
}

impl fmt::Debug for SliceReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SliceReader")
            .field("len", &self.data.len())
            .finish()
    }
}

impl SliceReader {
    /// Creates a [`SliceReader`] over `data`.
    pub fn new(data: impl Into<Bytes>) -> Self {
        Self { data: data.into() }
    }

    /// Returns the underlying byte buffer.
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }
}

impl RangeReader for SliceReader {
    fn file_len(&self) -> u64 {
        self.data.len() as u64
    }

    fn supports_parallel_local_reads(&self) -> bool {
        true
    }

    fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
        validate_range(&range, self.file_len())?;
        let start = usize::try_from(range.start).map_err(|_| FormatError::BoundsExceeded {
            reason: "range start overflows usize",
        })?;
        let end = usize::try_from(range.end).map_err(|_| FormatError::BoundsExceeded {
            reason: "range end overflows usize",
        })?;
        Ok(self.data.slice(start..end))
    }
}

/// Local file [`RangeReader`] using positional `pread` (`read_exact_at`) on Unix.
#[derive(Debug)]
#[cfg(not(target_arch = "wasm32"))]
pub struct FileReader {
    #[cfg(unix)]
    file: File,
    #[cfg(not(unix))]
    file: Mutex<File>,
    len: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl FileReader {
    /// Opens a file at `path` for range reads.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, FormatError> {
        let file = File::open(path)?;
        Self::from_file(file)
    }

    /// Wraps an already-opened [`File`], querying its byte length via `metadata()`.
    pub fn from_file(file: File) -> Result<Self, FormatError> {
        let len = file.metadata()?.len();
        Ok(Self {
            #[cfg(unix)]
            file,
            #[cfg(not(unix))]
            file: Mutex::new(file),
            len,
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl RangeReader for FileReader {
    fn file_len(&self) -> u64 {
        self.len
    }

    fn supports_parallel_local_reads(&self) -> bool {
        true
    }

    fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
        validate_range(&range, self.len)?;
        let len_u64 = range.end - range.start;
        if len_u64 == 0 {
            return Ok(Bytes::new());
        }
        let len = usize::try_from(len_u64).map_err(|_| FormatError::BoundsExceeded {
            reason: "read range length overflows usize",
        })?;
        let mut buf = vec![0u8; len];
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_exact_at(&mut buf, range.start)?;
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek, SeekFrom};
            let mut guard = self.file.lock().unwrap_or_else(|p| p.into_inner());
            guard.seek(SeekFrom::Start(range.start))?;
            guard.read_exact(&mut buf)?;
        }
        Ok(Bytes::from(buf))
    }
}

/// Caching and coalescing mode for [`SimulatedS3Reader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimulatedS3Mode {
    /// 1 MiB aligned LRU block cache + consecutive-run coalescing (Cetra ReadCache).
    ReadCache1MiB,
    /// Uncached exact HTTP Range GETs coalesced within `coalesce_gap_bytes` (Direct S3).
    Direct { coalesce_gap_bytes: u64 },
}

/// Configuration for [`SimulatedS3Reader`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SimulatedS3Config {
    /// Caching and coalescing mode (default: [`SimulatedS3Mode::ReadCache1MiB`]).
    pub mode: SimulatedS3Mode,
    /// Maximum number of 1 MiB blocks retained in the LRU cache (`0` disables caching).
    pub cache_capacity_blocks: usize,
    /// Simulated per-GET round-trip latency in milliseconds (default: `25.0`).
    pub rtt_ms: f64,
    /// Simulated aggregate S3 transfer bandwidth in bytes/second (default: `100 MiB/s`).
    pub bandwidth_bytes_per_sec: f64,
    /// Maximum concurrent in-flight HTTP range GETs per wave (default: `16`).
    pub max_concurrent_gets: usize,
    /// Simulated per-stream transfer bandwidth in bytes/second (default: `40 MiB/s`).
    pub per_stream_bandwidth_bytes_per_sec: f64,
    /// Initial per-slot HTTP/TLS/server dispatch stagger in milliseconds for concurrent GETs in a
    /// wave (default: `0.0`; `7.0` in [`SimulatedS3Config::wan_garage`]).
    pub per_get_overhead_ms: f64,
}

impl Default for SimulatedS3Config {
    fn default() -> Self {
        Self {
            mode: SimulatedS3Mode::ReadCache1MiB,
            cache_capacity_blocks: 256,
            rtt_ms: 25.0,
            bandwidth_bytes_per_sec: 100.0 * 1024.0 * 1024.0,
            max_concurrent_gets: 16,
            per_stream_bandwidth_bytes_per_sec: 40.0 * 1024.0 * 1024.0,
            per_get_overhead_ms: 0.0,
        }
    }
}

impl SimulatedS3Config {
    /// Calibrated WAN S3 profile matching live Garage S3 measurements
    /// (`59.0 ms` RTT, `80 MiB/s` aggregate, `55 MiB/s` per-stream, `7.0 ms` initial per-slot
    /// dispatch stagger, `16` concurrent GETs).
    pub fn wan_garage() -> Self {
        Self {
            mode: SimulatedS3Mode::ReadCache1MiB,
            cache_capacity_blocks: 256,
            rtt_ms: 59.0,
            bandwidth_bytes_per_sec: 80.0 * 1024.0 * 1024.0,
            max_concurrent_gets: 16,
            per_stream_bandwidth_bytes_per_sec: 55.0 * 1024.0 * 1024.0,
            per_get_overhead_ms: 7.0,
        }
    }

    /// Switches this configuration into [`SimulatedS3Mode::Direct`] with `coalesce_gap_bytes`.
    pub fn with_direct_mode(mut self, coalesce_gap_bytes: u64) -> Self {
        self.mode = SimulatedS3Mode::Direct { coalesce_gap_bytes };
        self
    }
}

#[inline]
fn transfer_ms(bytes: f64, bw: f64) -> f64 {
    if !bw.is_finite() || bw <= 0.0 || bytes <= 0.0 {
        0.0
    } else {
        (bytes / bw) * 1000.0
    }
}

#[inline]
fn ms_to_duration(ms: f64) -> Duration {
    if ms.is_nan() || ms <= 0.0 {
        Duration::ZERO
    } else if !ms.is_finite() {
        Duration::MAX
    } else {
        Duration::try_from_secs_f64(ms / 1000.0).unwrap_or(Duration::MAX)
    }
}

/// Models the wall-clock latency (ms) of one parallel HTTP GET wave with `get_lens` byte sizes
/// dispatched in order across up to `config.max_concurrent_gets` concurrent streams (with initial
/// per-slot dispatch stagger `idx * per_get_overhead_ms` for the first `c` slots), bounded below
/// by the aggregate WAN bandwidth floor.
pub fn simulate_wave_latency_ms(get_lens: &[u64], config: &SimulatedS3Config) -> f64 {
    if get_lens.is_empty() {
        return 0.0;
    }
    if config.rtt_ms.is_nan() || config.per_get_overhead_ms.is_nan() {
        return f64::NAN;
    }
    if config.rtt_ms.is_infinite() {
        return if config.rtt_ms.is_sign_positive() {
            f64::INFINITY
        } else {
            0.0
        };
    }
    let c = config.max_concurrent_gets.max(1).min(get_lens.len());
    let overhead = if config.per_get_overhead_ms.is_infinite() {
        if config.per_get_overhead_ms.is_sign_positive() && c > 1 {
            return f64::INFINITY;
        }
        0.0
    } else {
        config.per_get_overhead_ms.max(0.0)
    };
    let rtt = config.rtt_ms.max(0.0);
    let stream_bw = if config.per_stream_bandwidth_bytes_per_sec.is_finite()
        && config.per_stream_bandwidth_bytes_per_sec > 0.0
    {
        config.per_stream_bandwidth_bytes_per_sec
    } else {
        config.bandwidth_bytes_per_sec
    };
    let mut slots = vec![0.0f64; c];
    let mut total_bytes = 0.0f64;

    for (idx, &len) in get_lens.iter().enumerate() {
        let len_f = len as f64;
        total_bytes += len_f;
        let get_ms = rtt + transfer_ms(len_f, stream_bw);
        if idx < c {
            slots[idx] = (idx as f64) * overhead + get_ms;
        } else {
            let mut best_idx = 0usize;
            let mut best_val = slots[0];
            for (s, &val) in slots.iter().enumerate().skip(1) {
                if val < best_val {
                    best_val = val;
                    best_idx = s;
                }
            }
            slots[best_idx] += get_ms;
        }
    }

    let parallel_ms = slots.into_iter().fold(0.0f64, f64::max);
    let agg_floor_ms = rtt + transfer_ms(total_bytes, config.bandwidth_bytes_per_sec);
    parallel_ms.max(agg_floor_ms)
}

/// I/O telemetry counters recorded by [`SimulatedS3Reader`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct IoCounters {
    /// Number of coalesced S3 GET requests issued on cache misses (or Direct ranges).
    pub gets: u64,
    /// Total raw bytes fetched from the backing S3 store.
    pub bytes_from_s3: u64,
    /// Total logical bytes requested by callers via `read_range` / `read_ranges`.
    pub bytes_requested: u64,
    /// Number of 1 MiB block lookups served from the LRU cache.
    pub cache_hits: u64,
    /// Number of 1 MiB blocks missed in the LRU cache and fetched from S3.
    pub cache_misses: u64,
    /// Number of `read_range` / `read_ranges` invocations (read waves).
    pub waves: u64,
    /// Accumulated per-wave simulated latency in milliseconds recorded by [`SimulatedS3Reader`].
    pub wave_latency_ms: f64,
}

impl IoCounters {
    /// Returns simulated latency in milliseconds.
    ///
    /// When `self.wave_latency_ms` was recorded by [`SimulatedS3Reader`] (`> 0.0` or `NaN`),
    /// returns that exact accumulated wave latency (use
    /// [`SimulatedS3Reader::simulated_latency_ms_for`] to re-evaluate recorded waves under a
    /// different [`SimulatedS3Config`]). Otherwise, computes a stateless O(1) wave-aware fallback
    /// `(ceil(gets / c) * rtt_ms) + ((min(gets, c).saturating_sub(1)) * per_get_overhead_ms)
    /// + transfer_ms(bytes_from_s3, bandwidth)`.
    pub fn simulated_latency_ms(&self, config: &SimulatedS3Config) -> f64 {
        if self.wave_latency_ms > 0.0 || self.wave_latency_ms.is_nan() {
            return self.wave_latency_ms;
        }
        if self.gets == 0 && self.bytes_from_s3 == 0 {
            return 0.0;
        }
        if config.rtt_ms.is_nan() || config.per_get_overhead_ms.is_nan() {
            return f64::NAN;
        }
        if config.rtt_ms.is_infinite() {
            return if config.rtt_ms.is_sign_positive() {
                f64::INFINITY
            } else {
                0.0
            };
        }
        let rtt = config.rtt_ms.max(0.0);
        let c = config.max_concurrent_gets.max(1) as u64;
        let stagger_slots = self.gets.min(c).saturating_sub(1);
        let stagger_ms = if config.per_get_overhead_ms.is_infinite() {
            if config.per_get_overhead_ms.is_sign_positive() && stagger_slots > 0 {
                return f64::INFINITY;
            }
            0.0
        } else {
            (stagger_slots as f64) * config.per_get_overhead_ms.max(0.0)
        };
        let rounds = self.gets.div_ceil(c);
        (rounds as f64) * rtt
            + stagger_ms
            + transfer_ms(self.bytes_from_s3 as f64, config.bandwidth_bytes_per_sec)
    }

    /// Computes simulated latency as a [`Duration`].
    pub fn simulated_latency(&self, config: &SimulatedS3Config) -> Duration {
        ms_to_duration(self.simulated_latency_ms(config))
    }
}

#[derive(Default)]
struct LruBlockCache {
    capacity: usize,
    seq: u64,
    entries: HashMap<u64, (Bytes, u64)>,
    order: BTreeMap<u64, u64>,
}

impl LruBlockCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            seq: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    fn get(&mut self, block_idx: u64) -> Option<Bytes> {
        let (bytes, old_seq) = self.entries.get_mut(&block_idx)?;
        self.order.remove(old_seq);
        self.seq = self.seq.wrapping_add(1);
        *old_seq = self.seq;
        self.order.insert(self.seq, block_idx);
        Some(bytes.clone())
    }

    fn insert(&mut self, block_idx: u64, bytes: Bytes) {
        if self.capacity == 0 {
            return;
        }
        if let Some((existing, old_seq)) = self.entries.get_mut(&block_idx) {
            self.order.remove(old_seq);
            self.seq = self.seq.wrapping_add(1);
            *old_seq = self.seq;
            *existing = bytes;
            self.order.insert(self.seq, block_idx);
            return;
        }
        while self.entries.len() >= self.capacity {
            if let Some((_, oldest_block)) = self.order.pop_first() {
                self.entries.remove(&oldest_block);
            } else {
                break;
            }
        }
        self.seq = self.seq.wrapping_add(1);
        self.entries.insert(block_idx, (bytes, self.seq));
        self.order.insert(self.seq, block_idx);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.seq = 0;
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

struct S3State {
    cache: LruBlockCache,
    counters: IoCounters,
    wave_get_lens: Vec<Vec<u64>>,
}

/// [`RangeReader`] simulator modelling Cetra's 1 MiB `ReadCache` block rounding + consecutive-run
/// coalescing or Direct HTTP Range GET coalescing, with wave-aware concurrent latency accounting.
pub struct SimulatedS3Reader {
    backing: Arc<dyn RangeReader>,
    config: SimulatedS3Config,
    remote_hint: bool,
    state: Mutex<S3State>,
}

impl fmt::Debug for SimulatedS3Reader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        f.debug_struct("SimulatedS3Reader")
            .field("file_len", &self.backing.file_len())
            .field("config", &self.config)
            .field("remote_hint", &self.remote_hint)
            .field("cached_blocks", &guard.cache.len())
            .field("counters", &guard.counters)
            .finish()
    }
}

impl SimulatedS3Reader {
    /// Wraps `backing` with the configured S3 cache/coalescing mode and telemetry.
    pub fn new(backing: Arc<dyn RangeReader>, config: SimulatedS3Config) -> Self {
        let cache_cap = match config.mode {
            SimulatedS3Mode::ReadCache1MiB => config.cache_capacity_blocks,
            SimulatedS3Mode::Direct { .. } => 0,
        };
        Self {
            backing,
            config,
            remote_hint: false,
            state: Mutex::new(S3State {
                cache: LruBlockCache::new(cache_cap),
                counters: IoCounters::default(),
                wave_get_lens: Vec::new(),
            }),
        }
    }

    /// Sets the value returned by [`RangeReader::is_remote`] (defaults to `false`).
    pub fn with_remote_hint(mut self, is_remote: bool) -> Self {
        self.remote_hint = is_remote;
        self
    }

    /// Convenience constructor over an in-memory byte buffer.
    pub fn from_bytes(data: impl Into<Bytes>, config: SimulatedS3Config) -> Self {
        Self::new(Arc::new(SliceReader::new(data)), config)
    }

    /// Returns a snapshot of the accumulated [`IoCounters`].
    pub fn counters(&self) -> IoCounters {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .counters
    }

    /// Resets all [`IoCounters`] and recorded waves to zero without clearing the block cache.
    pub fn reset_counters(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.counters = IoCounters::default();
        guard.wave_get_lens.clear();
    }

    /// Evicts every cached 1 MiB block (no-op in [`SimulatedS3Mode::Direct`]).
    pub fn evict_all(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.cache.clear();
    }

    /// Number of 1 MiB blocks currently resident in the LRU cache (`0` in Direct mode).
    pub fn cached_blocks(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .cache
            .len()
    }

    /// Returns the accumulated wave-aware simulated latency (ms) under this reader's config.
    pub fn simulated_latency_ms(&self) -> f64 {
        self.counters().wave_latency_ms
    }

    /// Re-evaluates every recorded wave under `config`, returning total simulated latency (ms).
    pub fn simulated_latency_ms_for(&self, config: &SimulatedS3Config) -> f64 {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .wave_get_lens
            .iter()
            .map(|w| simulate_wave_latency_ms(w, config))
            .sum()
    }

    /// Returns the accumulated wave-aware simulated latency as a [`Duration`].
    pub fn simulated_latency(&self) -> Duration {
        ms_to_duration(self.simulated_latency_ms())
    }

    /// Returns the reader's [`SimulatedS3Config`].
    pub fn config(&self) -> &SimulatedS3Config {
        &self.config
    }

    /// Executes `ranges` in ONE concurrent simulated wave without gap-coalescing in
    /// [`SimulatedS3Mode::Direct`] (modeling concurrent async single-range GETs from Vortex/Lance),
    /// or delegates to [`RangeReader::read_ranges`] in [`SimulatedS3Mode::ReadCache1MiB`]
    /// (modeling single-flight block coalescing across concurrent misses).
    pub fn read_ranges_uncoalesced(
        &self,
        ranges: &[Range<u64>],
    ) -> Result<Vec<Bytes>, FormatError> {
        match self.config.mode {
            SimulatedS3Mode::ReadCache1MiB => self.read_ranges(ranges),
            SimulatedS3Mode::Direct { .. } => {
                let size = self.backing.file_len();
                let mut requested_bytes: u64 = 0;
                for range in ranges {
                    validate_range(range, size)?;
                    requested_bytes = requested_bytes.saturating_add(range.end - range.start);
                }
                if ranges.is_empty() {
                    return Ok(Vec::new());
                }

                let mut non_empty_indices = Vec::with_capacity(ranges.len());
                let mut non_empty_ranges = Vec::with_capacity(ranges.len());
                for (i, r) in ranges.iter().enumerate() {
                    if r.start < r.end {
                        non_empty_indices.push(i);
                        non_empty_ranges.push(r.clone());
                    }
                }

                if non_empty_ranges.is_empty() {
                    let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    guard.counters.waves = guard.counters.waves.saturating_add(1);
                    return Ok(vec![Bytes::new(); ranges.len()]);
                }

                let parts = self.backing.read_ranges(&non_empty_ranges)?;
                if parts.len() != non_empty_ranges.len() {
                    return Err(FormatError::Corrupt {
                        reason: "backing reader returned wrong range count",
                    });
                }

                let mut out = vec![Bytes::new(); ranges.len()];
                let mut get_lens = Vec::with_capacity(non_empty_ranges.len());
                let mut fetched_bytes: u64 = 0;
                for ((orig_idx, r), part) in non_empty_indices
                    .into_iter()
                    .zip(non_empty_ranges.iter())
                    .zip(parts)
                {
                    let expected = r.end - r.start;
                    if part.len() as u64 != expected {
                        return Err(FormatError::Corrupt {
                            reason: "short read from backing store",
                        });
                    }
                    get_lens.push(expected);
                    fetched_bytes = fetched_bytes.saturating_add(expected);
                    out[orig_idx] = part;
                }

                let wave_ms = simulate_wave_latency_ms(&get_lens, &self.config);
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                guard.counters.waves = guard.counters.waves.saturating_add(1);
                guard.counters.bytes_requested = guard
                    .counters
                    .bytes_requested
                    .saturating_add(requested_bytes);
                guard.counters.gets = guard.counters.gets.saturating_add(get_lens.len() as u64);
                guard.counters.bytes_from_s3 =
                    guard.counters.bytes_from_s3.saturating_add(fetched_bytes);
                guard.counters.wave_latency_ms += wave_ms;
                guard.wave_get_lens.push(get_lens);

                Ok(out)
            }
        }
    }

    fn read_ranges_direct(
        &self,
        ranges: &[Range<u64>],
        coalesce_gap_bytes: u64,
        requested_bytes: u64,
    ) -> Result<Vec<Bytes>, FormatError> {
        let mut order: Vec<usize> = (0..ranges.len())
            .filter(|&i| ranges[i].start < ranges[i].end)
            .collect();
        if order.is_empty() {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.counters.waves = guard.counters.waves.saturating_add(1);
            return Ok(vec![Bytes::new(); ranges.len()]);
        }

        order.sort_by_key(|&i| (ranges[i].start, ranges[i].end));

        let mut spans: Vec<(Range<u64>, Vec<usize>)> = Vec::new();
        for idx in order {
            let r = &ranges[idx];
            if let Some((last_span, members)) = spans.last_mut()
                && r.start <= last_span.end.saturating_add(coalesce_gap_bytes)
            {
                last_span.end = last_span.end.max(r.end);
                members.push(idx);
            } else {
                spans.push((r.clone(), vec![idx]));
            }
        }

        let span_ranges: Vec<Range<u64>> = spans.iter().map(|(s, _)| s.clone()).collect();
        let parts = self.backing.read_ranges(&span_ranges)?;
        if parts.len() != spans.len() {
            return Err(FormatError::Corrupt {
                reason: "backing reader returned wrong range count",
            });
        }

        let mut out = vec![Bytes::new(); ranges.len()];
        let mut get_lens = Vec::with_capacity(spans.len());
        let mut fetched_bytes: u64 = 0;

        for ((span, members), part) in spans.into_iter().zip(parts) {
            let expected = span.end - span.start;
            if part.len() as u64 != expected {
                return Err(FormatError::Corrupt {
                    reason: "short read from backing store",
                });
            }
            get_lens.push(expected);
            fetched_bytes = fetched_bytes.saturating_add(expected);
            for idx in members {
                let r = &ranges[idx];
                let rel_start = usize::try_from(r.start - span.start).map_err(|_| {
                    FormatError::BoundsExceeded {
                        reason: "direct range slice start overflows usize",
                    }
                })?;
                let rel_end = usize::try_from(r.end - span.start).map_err(|_| {
                    FormatError::BoundsExceeded {
                        reason: "direct range slice end overflows usize",
                    }
                })?;
                if rel_start > rel_end || rel_end > part.len() {
                    return Err(FormatError::Corrupt {
                        reason: "direct range slice out of bounds",
                    });
                }
                out[idx] = part.slice(rel_start..rel_end);
            }
        }

        let wave_ms = simulate_wave_latency_ms(&get_lens, &self.config);
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.counters.waves = guard.counters.waves.saturating_add(1);
        guard.counters.bytes_requested = guard
            .counters
            .bytes_requested
            .saturating_add(requested_bytes);
        guard.counters.gets = guard.counters.gets.saturating_add(get_lens.len() as u64);
        guard.counters.bytes_from_s3 = guard.counters.bytes_from_s3.saturating_add(fetched_bytes);
        guard.counters.wave_latency_ms += wave_ms;
        guard.wave_get_lens.push(get_lens);

        Ok(out)
    }
}

impl RangeReader for SimulatedS3Reader {
    fn file_len(&self) -> u64 {
        self.backing.file_len()
    }

    fn is_remote(&self) -> bool {
        self.remote_hint
    }

    fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
        let mut results = self.read_ranges(&[range])?;
        results.pop().ok_or(FormatError::Corrupt {
            reason: "missing single range result",
        })
    }

    fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
        let size = self.backing.file_len();
        let mut requested_bytes: u64 = 0;
        for range in ranges {
            validate_range(range, size)?;
            requested_bytes = requested_bytes.saturating_add(range.end - range.start);
        }

        if ranges.is_empty() {
            return Ok(Vec::new());
        }

        if let SimulatedS3Mode::Direct { coalesce_gap_bytes } = self.config.mode {
            return self.read_ranges_direct(ranges, coalesce_gap_bytes, requested_bytes);
        }

        let mut indexes: Vec<u64> = ranges
            .iter()
            .filter(|r| r.start < r.end)
            .flat_map(|r| (r.start / S3_CACHE_BLOCK_BYTES)..=((r.end - 1) / S3_CACHE_BLOCK_BYTES))
            .collect();
        indexes.sort_unstable();
        indexes.dedup();

        let mut blocks: BTreeMap<u64, Bytes> = BTreeMap::new();
        let mut missing: Vec<u64> = Vec::new();
        let mut hits: u64 = 0;

        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.counters.waves = guard.counters.waves.saturating_add(1);
            guard.counters.bytes_requested = guard
                .counters
                .bytes_requested
                .saturating_add(requested_bytes);

            for &idx in &indexes {
                if let Some(block) = guard.cache.get(idx) {
                    blocks.insert(idx, block);
                    hits = hits.saturating_add(1);
                } else {
                    missing.push(idx);
                }
            }
            guard.counters.cache_hits = guard.counters.cache_hits.saturating_add(hits);
        }

        if !missing.is_empty() {
            let runs = coalesce_runs(&missing);
            let mut byte_ranges: Vec<Range<u64>> = Vec::with_capacity(runs.len());
            for &(first, last) in &runs {
                let start =
                    first
                        .checked_mul(S3_CACHE_BLOCK_BYTES)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "read cache run start overflows u64",
                        })?;
                let end = last
                    .checked_add(1)
                    .and_then(|n| n.checked_mul(S3_CACHE_BLOCK_BYTES))
                    .map_or(size, |v| v.min(size));
                byte_ranges.push(start..end);
            }

            let parts = self.backing.read_ranges(&byte_ranges)?;
            if parts.len() != runs.len() {
                return Err(FormatError::Corrupt {
                    reason: "backing reader returned wrong range count",
                });
            }

            let mut fetched: Vec<(u64, Bytes)> = Vec::with_capacity(missing.len());
            let mut fetched_bytes: u64 = 0;
            let mut run_lens: Vec<u64> = Vec::with_capacity(runs.len());

            for (&(first, last), part) in runs.iter().zip(parts.iter()) {
                let part_len = part.len() as u64;
                fetched_bytes = fetched_bytes.saturating_add(part_len);
                run_lens.push(part_len);
                for index in first..=last {
                    let expected = block_len(size, index).ok_or(FormatError::Corrupt {
                        reason: "read cache block lies past file end",
                    })?;
                    let run_off = index
                        .checked_sub(first)
                        .and_then(|d| d.checked_mul(S3_CACHE_BLOCK_BYTES))
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "read cache run offset overflows u64",
                        })?;
                    let data = slice_block_from_run(part, run_off, expected)?;
                    fetched.push((index, data));
                }
            }

            let wave_ms = simulate_wave_latency_ms(&run_lens, &self.config);
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.counters.cache_misses = guard
                .counters
                .cache_misses
                .saturating_add(missing.len() as u64);
            guard.counters.gets = guard.counters.gets.saturating_add(runs.len() as u64);
            guard.counters.bytes_from_s3 =
                guard.counters.bytes_from_s3.saturating_add(fetched_bytes);
            guard.counters.wave_latency_ms += wave_ms;
            guard.wave_get_lens.push(run_lens);
            for (idx, data) in fetched {
                guard.cache.insert(idx, data.clone());
                blocks.insert(idx, data);
            }
        }

        let mut out = Vec::with_capacity(ranges.len());
        for range in ranges {
            if range.start == range.end {
                out.push(Bytes::new());
            } else {
                out.push(assemble_range(range, &blocks)?);
            }
        }
        Ok(out)
    }
}

/// Groups sorted block indexes into inclusive `(first, last)` consecutive runs.
pub fn coalesce_runs(sorted: &[u64]) -> Vec<(u64, u64)> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for &index in sorted {
        match runs.last_mut() {
            Some((_, last)) if last.checked_add(1) == Some(index) => *last = index,
            _ => runs.push((index, index)),
        }
    }
    runs
}

pub(crate) fn validate_range(range: &Range<u64>, file_len: u64) -> Result<(), FormatError> {
    if range.start > range.end || range.end > file_len {
        return Err(FormatError::Corrupt {
            reason: "byte range out of file bounds",
        });
    }
    Ok(())
}

fn block_len(size: u64, index: u64) -> Option<u64> {
    let start = index.checked_mul(S3_CACHE_BLOCK_BYTES)?;
    if start >= size {
        return None;
    }
    Some((size - start).min(S3_CACHE_BLOCK_BYTES))
}

fn slice_block_from_run(part: &Bytes, offset: u64, expected: u64) -> Result<Bytes, FormatError> {
    let start = usize::try_from(offset).map_err(|_| FormatError::BoundsExceeded {
        reason: "run offset overflows usize",
    })?;
    let end = offset
        .checked_add(expected)
        .and_then(|v| usize::try_from(v).ok())
        .ok_or(FormatError::BoundsExceeded {
            reason: "run slice end overflows usize",
        })?;
    if end > part.len() {
        return Err(FormatError::Corrupt {
            reason: "short read from backing store",
        });
    }
    Ok(part.slice(start..end))
}

fn assemble_range(range: &Range<u64>, blocks: &BTreeMap<u64, Bytes>) -> Result<Bytes, FormatError> {
    let first = range.start / S3_CACHE_BLOCK_BYTES;
    let last = (range.end - 1) / S3_CACHE_BLOCK_BYTES;
    if first == last {
        let block = blocks.get(&first).ok_or(FormatError::Corrupt {
            reason: "missing cached block during assembly",
        })?;
        let base = first
            .checked_mul(S3_CACHE_BLOCK_BYTES)
            .ok_or(FormatError::BoundsExceeded {
                reason: "block base offset overflows u64",
            })?;
        return slice_block_from_run(block, range.start - base, range.end - range.start);
    }
    let capacity =
        usize::try_from(range.end - range.start).map_err(|_| FormatError::BoundsExceeded {
            reason: "assembled range exceeds usize",
        })?;
    let mut out = BytesMut::with_capacity(capacity);
    for index in first..=last {
        let block = blocks.get(&index).ok_or(FormatError::Corrupt {
            reason: "missing cached block during multi-block assembly",
        })?;
        let base = index
            .checked_mul(S3_CACHE_BLOCK_BYTES)
            .ok_or(FormatError::BoundsExceeded {
                reason: "block base offset overflows u64",
            })?;
        let from = range.start.max(base) - base;
        let to = range
            .end
            .min(base.saturating_add(block.len() as u64))
            .saturating_sub(base);
        if from > to {
            return Err(FormatError::Corrupt {
                reason: "short cached block during multi-block assembly",
            });
        }
        let part = slice_block_from_run(block, from, to - from)?;
        out.extend_from_slice(&part);
    }
    if out.len() != capacity {
        return Err(FormatError::Corrupt {
            reason: "assembled range length mismatch",
        });
    }
    Ok(out.freeze())
}

/// Formats a 128-bit pack ID as a lowercase hyphenated UUID (groups 8-4-4-4-12, bytes in index order).
///
/// Identical to `uuid::Uuid::from_bytes(pack_id).to_string()`, which storage uses for `{pack_id}.ctpk`.
pub fn format_pack_uuid(pack_id: [u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(36);
    for (i, b) in pack_id.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}

/// Resolved location of a `.ctpk` chunk pack referenced by a `.cetra` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackLocation {
    Embedded { offset: u64, len: u64 },
    RelativePath(String),
}

/// Resolves `pack_id` against `meta` without panicking.
///
/// An unknown id is `MissingPack`. An embedded pack resolves to its span in the `.cetra` file.
/// With `FLAG_HAS_PACK_PATHS` the explicit path at the pack's index is used. Otherwise the
/// deterministic name `<uuid>.ctpk` is used.
pub fn resolve_pack_location(
    meta: &CetraFileMeta,
    pack_id: [u8; 16],
) -> Result<PackLocation, FormatError> {
    let pack_idx = meta
        .schema_meta
        .pack_ids
        .iter()
        .position(|id| *id == pack_id)
        .ok_or(FormatError::MissingPack { pack_id })?;
    if let Some((offset, len)) = meta.schema_meta.embedded_pack {
        return Ok(PackLocation::Embedded { offset, len });
    }
    if (meta.postscript.flags & FLAG_HAS_PACK_PATHS) != 0 {
        let path = meta
            .schema_meta
            .pack_paths
            .get(pack_idx)
            .ok_or(FormatError::Corrupt {
                reason: "pack_paths missing entry for pack_idx",
            })?;
        return Ok(PackLocation::RelativePath(path.clone()));
    }
    Ok(PackLocation::RelativePath(format!(
        "{}.ctpk",
        format_pack_uuid(pack_id)
    )))
}

/// Local-directory [`PackResolver`]: resolves `<parent_dir>/<explicit path or <uuid>.ctpk>` through
/// a [`FileReader`], caching opened packs by id.
///
/// `Debug` logs the counts only, never filesystem paths.
#[cfg(not(target_arch = "wasm32"))]
pub struct DirPackResolver {
    parent_dir: PathBuf,
    explicit_paths: HashMap<[u8; 16], String>,
    cache: Mutex<HashMap<[u8; 16], Arc<ChunkPackReader>>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl fmt::Debug for DirPackResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cached_packs_len = self.cache.lock().unwrap_or_else(|p| p.into_inner()).len();
        f.debug_struct("DirPackResolver")
            .field("explicit_paths_len", &self.explicit_paths.len())
            .field("cached_packs_len", &cached_packs_len)
            .finish()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl DirPackResolver {
    /// Creates a resolver where every pack resolves to `<parent_dir>/<uuid>.ctpk`.
    pub fn new(parent_dir: impl Into<PathBuf>) -> Self {
        Self {
            parent_dir: parent_dir.into(),
            explicit_paths: HashMap::new(),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Creates a resolver for the packs of `meta`, read from the directory that holds `cetra_path`.
    ///
    /// The parent directory is `cetra_path.parent()`, or `"."` when that is `None` or empty.
    /// With `FLAG_HAS_PACK_PATHS`, every `RelativePath` pack location is recorded as an explicit
    /// path. Embedded packs are skipped: they are read through the `.cetra` file itself.
    pub fn for_cetra_file(
        cetra_path: impl AsRef<Path>,
        meta: &CetraFileMeta,
    ) -> Result<Self, FormatError> {
        let parent_dir = match cetra_path.as_ref().parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let mut explicit_paths = HashMap::new();
        if (meta.postscript.flags & FLAG_HAS_PACK_PATHS) != 0 {
            for &pack_id in &meta.schema_meta.pack_ids {
                if let PackLocation::RelativePath(path) = resolve_pack_location(meta, pack_id)? {
                    validate_relative_pack_path(&path)?;
                    explicit_paths.insert(pack_id, path);
                }
            }
        }
        Ok(Self {
            parent_dir,
            explicit_paths,
            cache: Mutex::new(HashMap::new()),
        })
    }

    fn resolve_inner(
        &self,
        pack_id: [u8; 16],
        hint: Option<&crate::format::ExternalPackHint>,
    ) -> Result<Arc<ChunkPackReader>, FormatError> {
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&pack_id)
            .cloned();
        if let Some(pack) = cached {
            return Ok(pack);
        }

        let rel = self
            .explicit_paths
            .get(&pack_id)
            .cloned()
            .unwrap_or_else(|| format!("{}.ctpk", format_pack_uuid(pack_id)));
        let file = match FileReader::open(self.parent_dir.join(rel)) {
            Ok(file) => file,
            Err(FormatError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(FormatError::MissingPack { pack_id });
            }
            Err(e) => return Err(e),
        };
        let pack = if let Some(h) = hint
            && file.file_len() == h.file_len
            && let Some(toc) = PackToc::from_external_hint(pack_id, h)?
        {
            ChunkPackReader::open_with_toc(Arc::new(file), toc)?
        } else {
            let pack = ChunkPackReader::open(Arc::new(file))?;
            if pack.postscript().pack_id != pack_id {
                return Err(FormatError::Corrupt {
                    reason: "pack_id header mismatch",
                });
            }
            pack
        };

        // Keep the first cached `Arc` when two callers race to open the same pack.
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        let entry = cache.entry(pack_id).or_insert_with(|| Arc::new(pack));
        Ok(Arc::clone(entry))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl PackResolver for DirPackResolver {
    fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
        self.resolve_inner(pack_id, None)
    }

    fn resolve_with_hint(
        &self,
        pack_id: [u8; 16],
        hint: Option<&crate::format::ExternalPackHint>,
    ) -> Result<Arc<ChunkPackReader>, FormatError> {
        self.resolve_inner(pack_id, hint)
    }

    fn cached_toc(&self, pack_id: [u8; 16]) -> Option<Arc<PackToc>> {
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        cache.get(&pack_id).map(|p| Arc::clone(p.toc_arc()))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn make_pattern_bytes(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            out.push(((i * 31 + (i >> 8) * 17) & 0xFF) as u8);
        }
        out
    }

    #[test]
    #[allow(
        clippy::single_range_in_vec_init,
        reason = "the staged reader takes slices of ranges; single-range calls are the point"
    )]
    fn staged_range_reader_serves_tail_staged_straddling_missing_and_rejects_unstaged() {
        let data: Vec<u8> = (0..100u8).collect();
        let whole = |r: Range<u64>| Bytes::copy_from_slice(&data[r.start as usize..r.end as usize]);

        // Bounds validation: tail past file_len, and u64 overflow.
        let past_end = StagedRangeReader::new(100, false, Some((95, Bytes::from(vec![0u8; 10]))));
        assert!(matches!(past_end, Err(FormatError::Corrupt { .. })));
        let overflow =
            StagedRangeReader::new(100, false, Some((u64::MAX, Bytes::from_static(b"ab"))));
        assert!(matches!(overflow, Err(FormatError::BoundsExceeded { .. })));

        // An empty tail normalizes to None, even when it sits at file_len.
        let empty = StagedRangeReader::new(100, false, Some((100, Bytes::new()))).unwrap();
        assert_eq!(empty.retained_tail_start(), None);

        // Tail covering 60..100 (ends at file_len).
        let r = StagedRangeReader::new(100, true, Some((60, whole(60..100)))).unwrap();
        assert_eq!(r.file_len(), 100);
        assert!(r.is_remote());
        assert!(!r.supports_parallel_local_reads());
        assert_eq!(r.retained_tail_start(), Some(60));
        // Zero-copy tail hit, and empty range without any staging.
        assert_eq!(r.read_range(62..70).unwrap(), whole(62..70));
        assert_eq!(r.read_range(5..5).unwrap(), Bytes::new());

        // Tail slice clipping uses the exact tail extent.
        assert_eq!(r.retained_tail_slice(&(50..70)), Some((60, whole(60..70))));
        assert_eq!(r.retained_tail_slice(&(0..60)), None);
        assert_eq!(
            r.retained_tail_slice(&(90..200)),
            Some((90, whole(90..100)))
        );

        // A tail that ends before file_len is clipped at its own end, not at file_len.
        let short_tail = StagedRangeReader::new(100, false, Some((20, whole(20..30)))).unwrap();
        assert_eq!(
            short_tail.retained_tail_slice(&(25..40)),
            Some((25, whole(25..30)))
        );

        // Missing sub-ranges: the tail covers 60..100 and nothing else is staged.
        assert_eq!(
            r.missing_subranges(&[0..10, 55..65, 70..80]).unwrap(),
            vec![0..10, 55..60]
        );
        assert!(matches!(
            r.missing_subranges(&[90..101]),
            Err(FormatError::Corrupt { .. })
        ));

        // Atomic insert: a bad buffer length leaves the staged set unchanged.
        r.insert_ranges(&[10..20], vec![whole(10..20)]).unwrap();
        let bad = r.insert_ranges(
            &[30..35, 40..45],
            vec![whole(30..35), Bytes::from_static(b"ab")],
        );
        assert!(matches!(bad, Err(FormatError::Corrupt { .. })));
        assert_eq!(r.missing_subranges(&[30..35]).unwrap(), vec![30..35]);
        assert!(matches!(
            r.insert_ranges(&[10..20, 30..35], vec![whole(10..20)]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            r.insert_ranges(&[90..120], vec![Bytes::new()]),
            Err(FormatError::Corrupt { .. })
        ));

        // Staged pieces 40..55 and 55..60 plus the tail 60..100 serve a straddling read.
        r.insert_ranges(&[40..55, 55..60], vec![whole(40..55), whole(55..60)])
            .unwrap();
        assert_eq!(r.read_range(50..70).unwrap(), whole(50..70));
        assert_eq!(r.read_range(41..45).unwrap(), whole(41..45));
        // Covered: staged 10..20, staged 40..60 (two pieces) and the tail 60..100.
        assert_eq!(r.missing_subranges(&[0..100]).unwrap(), vec![0..10, 20..40]);
        // `missing_subranges_against_tail_only` ignores transient staged ranges and checks only
        // `retained_tail` (60..100).
        assert_eq!(
            r.missing_subranges_against_tail_only(&[0..100]).unwrap(),
            vec![0..60]
        );
        assert_eq!(
            r.missing_subranges_against_tail_only(&[55..70]).unwrap(),
            vec![55..60]
        );
        assert!(matches!(
            r.missing_subranges_against_tail_only(&[90..101]),
            Err(FormatError::Corrupt { .. })
        ));
        // Gaps are never bridged: two separate missing sub-ranges stay separate.
        assert_eq!(
            r.missing_subranges(&[0..10, 20..30]).unwrap(),
            vec![0..10, 20..30]
        );

        // An uncovered byte inside the request is rejected, never zero-filled.
        assert!(matches!(
            r.read_range(35..45),
            Err(FormatError::Corrupt {
                reason: "unstaged byte range"
            })
        ));
        assert!(matches!(
            r.read_range(0..10),
            Err(FormatError::Corrupt {
                reason: "unstaged byte range"
            })
        ));
        assert!(matches!(
            r.read_range(90..101),
            Err(FormatError::Corrupt { .. })
        ));

        // Debug logs counts only, never the bytes.
        let debug = format!("{r:?}");
        assert!(debug.contains("staged_count: 3"));
        assert!(debug.contains("retained_tail_len: Some(40)"));

        // clear_staged drops transient bytes and keeps the retained tail.
        r.clear_staged();
        assert_eq!(r.retained_tail_start(), Some(60));
        assert_eq!(r.read_range(62..70).unwrap(), whole(62..70));
        assert!(matches!(
            r.read_range(45..50),
            Err(FormatError::Corrupt {
                reason: "unstaged byte range"
            })
        ));
        assert_eq!(r.missing_subranges(&[40..60]).unwrap(), vec![40..60]);
    }

    #[test]
    fn staged_reader_rejects_uncovered_huge_straddle_before_allocating() {
        // A huge range with nothing staged must fail on the coverage check, not on a
        // `len`-sized buffer reservation.
        let empty = StagedRangeReader::new(1 << 40, false, None).unwrap();
        assert!(matches!(
            empty.read_range(0..u64::from(u32::MAX)),
            Err(FormatError::Corrupt {
                reason: "unstaged byte range"
            })
        ));

        // Two pieces with a gap in the middle of a huge range also fail before allocation.
        let gapped = StagedRangeReader::new(1 << 40, false, None).unwrap();
        gapped
            .insert_ranges(
                &[0..16, (1 << 30)..(1 << 30) + 16],
                vec![Bytes::from(vec![1u8; 16]), Bytes::from(vec![2u8; 16])],
            )
            .unwrap();
        assert!(matches!(
            gapped.read_range(0..(1 << 30) + 16),
            Err(FormatError::Corrupt {
                reason: "unstaged byte range"
            })
        ));
    }

    #[test]
    fn simulated_s3_reader_exact_1mib_block_rounding_and_coalescing() {
        // 3.5 MiB object -> 4 blocks (0, 1, 2 full 1 MiB; 3 is 0.5 MiB).
        let mib = S3_CACHE_BLOCK_BYTES as usize;
        let total_len = 3 * mib + mib / 2;
        let data = make_pattern_bytes(total_len);

        let cfg = SimulatedS3Config {
            cache_capacity_blocks: 3,
            rtt_ms: 25.0,
            bandwidth_bytes_per_sec: 100.0 * 1024.0 * 1024.0,
            ..SimulatedS3Config::default()
        };
        let s3 = SimulatedS3Reader::from_bytes(data.clone(), cfg);
        assert_eq!(s3.file_len(), total_len as u64);

        // Read spanning end of block 0 and start of block 1 -> coalesced into 1 GET of 2 MiB!
        let r0 = (mib as u64 - 16)..(mib as u64 + 32);
        let got0 = s3.read_range(r0.clone()).unwrap();
        assert_eq!(got0.as_ref(), &data[r0.start as usize..r0.end as usize]);
        let c = s3.counters();
        assert_eq!(c.waves, 1);
        assert_eq!(c.gets, 1);
        assert_eq!(c.cache_hits, 0);
        assert_eq!(c.cache_misses, 2);
        assert_eq!(c.bytes_from_s3, 2 * S3_CACHE_BLOCK_BYTES);
        assert_eq!(c.bytes_requested, 48);
        assert!(s3.simulated_latency_ms() > 25.0);

        // Re-read inside block 1 -> 100% cache hit, 0 GETs!
        let r1 = (mib as u64 + 100)..(mib as u64 + 200);
        let got1 = s3.read_range(r1.clone()).unwrap();
        assert_eq!(got1.as_ref(), &data[r1.start as usize..r1.end as usize]);
        let c = s3.counters();
        assert_eq!(c.waves, 2);
        assert_eq!(c.gets, 1);
        assert_eq!(c.cache_hits, 1);
        assert_eq!(c.bytes_from_s3, 2 * S3_CACHE_BLOCK_BYTES);

        // Non-adjacent multi-range read: block 0 (cached) + block 3 (missing, partial 0.5 MiB) -> 1 GET of 0.5 MiB.
        let r_b0 = 10..20;
        let r_b3 = (3 * mib as u64 + 5)..(total_len as u64 - 10);
        let parts = s3.read_ranges(&[r_b0, r_b3]).unwrap();
        assert_eq!(parts[0].as_ref(), &data[10..20]);
        assert_eq!(parts[1].as_ref(), &data[(3 * mib + 5)..(total_len - 10)]);
        let c = s3.counters();
        assert_eq!(c.waves, 3);
        assert_eq!(c.gets, 2);
        assert_eq!(c.cache_hits, 2);
        assert_eq!(c.cache_misses, 3);
        assert_eq!(c.bytes_from_s3, 2 * S3_CACHE_BLOCK_BYTES + (mib as u64 / 2));

        // Now cache has blocks [0, 1, 3] (capacity = 3). Reading block 2 evicts LRU block 1.
        let r_b2 = (2 * mib as u64 + 7)..(2 * mib as u64 + 19);
        let got2 = s3.read_range(r_b2.clone()).unwrap();
        assert_eq!(got2.as_ref(), &data[r_b2.start as usize..r_b2.end as usize]);
        assert_eq!(s3.cached_blocks(), 3);

        // Block 1 was evicted, so reading it again misses and triggers 1 GET.
        let before_gets = s3.counters().gets;
        let _ = s3.read_range(r1).unwrap();
        assert_eq!(s3.counters().gets, before_gets + 1);

        // Evict all clears cache.
        s3.evict_all();
        assert_eq!(s3.cached_blocks(), 0);
        s3.reset_counters();
        assert_eq!(s3.counters(), IoCounters::default());
    }

    #[test]
    fn simulated_s3_coalesces_disjoint_runs_correctly() {
        // 5 MiB file; request block 0, block 1, and block 3, 4 in one wave -> 2 GETs.
        let mib = S3_CACHE_BLOCK_BYTES as usize;
        let data = make_pattern_bytes(5 * mib);
        let s3 = SimulatedS3Reader::from_bytes(data.clone(), SimulatedS3Config::default());

        let ranges = [
            0..10u64,
            (mib as u64)..(mib as u64 + 10),
            (3 * mib as u64)..(3 * mib as u64 + 10),
            (4 * mib as u64)..(4 * mib as u64 + 10),
        ];
        let parts = s3.read_ranges(&ranges).unwrap();
        for (r, p) in ranges.iter().zip(parts.iter()) {
            assert_eq!(p.as_ref(), &data[r.start as usize..r.end as usize]);
        }
        let c = s3.counters();
        assert_eq!(c.waves, 1);
        assert_eq!(c.gets, 2);
        assert_eq!(c.bytes_from_s3, 4 * S3_CACHE_BLOCK_BYTES);
    }

    #[test]
    fn slice_and_file_readers_validate_bounds_and_empty_ranges() {
        let data = b"hello-statam-world".to_vec();
        let slice_reader = SliceReader::new(data.clone());
        assert!(slice_reader.supports_parallel_local_reads());
        assert_eq!(slice_reader.read_range(5..5).unwrap().len(), 0);
        assert_eq!(slice_reader.read_range(6..12).unwrap().as_ref(), b"statam");
        let reversed_range = Range { start: 10, end: 5 };
        assert!(slice_reader.read_range(reversed_range).is_err());
        assert!(slice_reader.read_range(0..100).is_err());

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&data).unwrap();
        tmp.flush().unwrap();
        let file_reader = FileReader::open(tmp.path()).unwrap();
        assert!(file_reader.supports_parallel_local_reads());
        assert_eq!(file_reader.file_len(), data.len() as u64);
        assert_eq!(file_reader.read_range(0..0).unwrap().len(), 0);
        assert_eq!(file_reader.read_range(6..12).unwrap().as_ref(), b"statam");
        assert!(file_reader.read_range(0..100).is_err());
    }

    #[test]
    fn m4_coalesce_runs_overflow_latency_clamp_short_assemble_and_failed_miss_accounting() {
        // coalesce_runs handles u64::MAX without overflow panic.
        assert_eq!(
            coalesce_runs(&[u64::MAX - 1, u64::MAX]),
            vec![(u64::MAX - 1, u64::MAX)]
        );
        assert_eq!(
            coalesce_runs(&[u64::MAX, u64::MAX]),
            vec![(u64::MAX, u64::MAX), (u64::MAX, u64::MAX)]
        );

        // Huge finite and +Inf f64 latencies clamp to Duration::MAX without panicking.
        let huge_counters = IoCounters {
            gets: 1,
            ..IoCounters::default()
        };
        let huge_finite_cfg = SimulatedS3Config {
            rtt_ms: 1e30,
            ..SimulatedS3Config::default()
        };
        assert_eq!(
            huge_counters.simulated_latency(&huge_finite_cfg),
            Duration::MAX
        );
        let inf_cfg = SimulatedS3Config {
            rtt_ms: 1e308,
            ..SimulatedS3Config::default()
        };
        assert_eq!(
            IoCounters {
                gets: u64::MAX,
                ..IoCounters::default()
            }
            .simulated_latency(&inf_cfg),
            Duration::MAX
        );

        // assemble_range rejects short first block (from > to) and short middle block (out.len() != capacity).
        let mib = S3_CACHE_BLOCK_BYTES;
        let mut blocks_short_first = BTreeMap::new();
        blocks_short_first.insert(0, Bytes::from_static(&[0u8; 10]));
        blocks_short_first.insert(1, Bytes::from(vec![0u8; mib as usize]));
        assert!(matches!(
            assemble_range(&((mib - 100)..(mib + 10)), &blocks_short_first),
            Err(FormatError::Corrupt { .. })
        ));

        let mut blocks_short_mid = BTreeMap::new();
        blocks_short_mid.insert(0, Bytes::from(vec![0u8; mib as usize]));
        blocks_short_mid.insert(1, Bytes::from_static(&[0u8; 16]));
        blocks_short_mid.insert(2, Bytes::from(vec![0u8; mib as usize]));
        assert!(matches!(
            assemble_range(&(0..(2 * mib + 16)), &blocks_short_mid),
            Err(FormatError::Corrupt { .. })
        ));

        // Failing backing RangeReader must not increment cache_misses.
        struct FailingReader;
        impl RangeReader for FailingReader {
            fn file_len(&self) -> u64 {
                2 * S3_CACHE_BLOCK_BYTES
            }
            fn read_range(&self, _range: Range<u64>) -> Result<Bytes, FormatError> {
                Err(FormatError::Corrupt {
                    reason: "injected backing failure",
                })
            }
        }
        let s3 = SimulatedS3Reader::new(Arc::new(FailingReader), SimulatedS3Config::default());
        assert!(s3.read_range(0..64).is_err());
        assert_eq!(s3.counters().cache_misses, 0);
        assert_eq!(s3.counters().gets, 0);
    }

    #[test]
    fn pass18_tail_cached_reader_hit_miss_straddle_short_read_empty_bounds() {
        struct RecordingReader {
            data: Bytes,
            remote: bool,
            calls: Mutex<Vec<Vec<Range<u64>>>>,
        }
        impl RecordingReader {
            fn new(data: Vec<u8>, remote: bool) -> Self {
                Self {
                    data: Bytes::from(data),
                    remote,
                    calls: Mutex::new(Vec::new()),
                }
            }
            fn take_calls(&self) -> Vec<Vec<Range<u64>>> {
                std::mem::take(&mut *self.calls.lock().unwrap())
            }
        }
        impl RangeReader for RecordingReader {
            fn file_len(&self) -> u64 {
                self.data.len() as u64
            }
            fn is_remote(&self) -> bool {
                self.remote
            }
            fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
                validate_range(&range, self.file_len())?;
                self.calls.lock().unwrap().push(vec![range.clone()]);
                Ok(self.data.slice(range.start as usize..range.end as usize))
            }
            fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
                for r in ranges {
                    validate_range(r, self.file_len())?;
                }
                self.calls.lock().unwrap().push(ranges.to_vec());
                Ok(ranges
                    .iter()
                    .map(|r| self.data.slice(r.start as usize..r.end as usize))
                    .collect())
            }
        }

        // Default is_remote() on SliceReader and SimulatedS3Reader is false; with_remote_hint toggles it.
        let data = make_pattern_bytes(1024);
        assert!(!SliceReader::new(data.clone()).is_remote());
        assert!(SliceReader::new(data.clone()).supports_parallel_local_reads());
        let sim_default = SimulatedS3Reader::from_bytes(data.clone(), SimulatedS3Config::default());
        assert!(!sim_default.is_remote());
        assert!(!sim_default.supports_parallel_local_reads());
        let sim_remote = SimulatedS3Reader::from_bytes(data.clone(), SimulatedS3Config::default())
            .with_remote_hint(true);
        assert!(sim_remote.is_remote());
        assert!(!sim_remote.supports_parallel_local_reads());

        let inner = Arc::new(RecordingReader::new(data.clone(), true));
        // Tail covers [600..1024).
        let tail_start = 600u64;
        let tail = Bytes::copy_from_slice(&data[tail_start as usize..]);

        // Constructor rejects tail extending past file_len.
        assert!(matches!(
            TailCachedReader::new(inner.clone(), 800, tail.clone()),
            Err(FormatError::Corrupt { .. })
        ));

        let cached = TailCachedReader::new(inner.clone(), tail_start, tail.clone()).unwrap();
        assert_eq!(cached.file_len(), 1024);
        assert!(cached.is_remote());
        assert!(!cached.supports_parallel_local_reads());
        let local_cached = TailCachedReader::new(
            Arc::new(SliceReader::new(data.clone())),
            tail_start,
            tail.clone(),
        )
        .unwrap();
        assert!(local_cached.supports_parallel_local_reads());

        // 1. Empty range -> 0 inner calls.
        assert!(cached.read_range(100..100).unwrap().is_empty());
        assert!(cached.read_range(700..700).unwrap().is_empty());
        assert!(cached.read_ranges(&[]).unwrap().is_empty());
        assert!(inner.take_calls().is_empty());

        // 2. Bounds errors -> rejected without hitting inner.
        let reversed = Range { start: 50, end: 40 };
        assert!(matches!(
            cached.read_range(reversed.clone()),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            cached.read_range(0..1025),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            cached.read_ranges(&[10..20, reversed]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            cached.read_ranges(&[10..20, 1000..1025]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(inner.take_calls().is_empty());

        // 3. Full hit -> 0 inner calls.
        let hit = cached.read_range(600..750).unwrap();
        assert_eq!(hit.as_ref(), &data[600..750]);
        let hit_end = cached.read_range(900..1024).unwrap();
        assert_eq!(hit_end.as_ref(), &data[900..1024]);
        let all_hits = cached
            .read_ranges(&[600..650, 700..700, 950..1024])
            .unwrap();
        assert_eq!(all_hits[0].as_ref(), &data[600..650]);
        assert!(all_hits[1].is_empty());
        assert_eq!(all_hits[2].as_ref(), &data[950..1024]);
        assert!(inner.take_calls().is_empty());

        // 4. Out-of-tail miss -> exact range forwarded to inner.
        let miss = cached.read_range(100..250).unwrap();
        assert_eq!(miss.as_ref(), &data[100..250]);
        assert_eq!(inner.take_calls(), vec![vec![100..250]]);

        // 5. Straddling range in read_range -> trims to [r.start..tail_start) and splices cleanly!
        let straddle = cached.read_range(500..720).unwrap();
        assert_eq!(straddle.as_ref(), &data[500..720]);
        assert_eq!(inner.take_calls(), vec![vec![500..600]]);

        // 6. Mixed hit + miss + straddle + empty batch in read_ranges -> ONE inner call with
        // ONLY the miss and trimmed straddle prefix, scattered back in original order!
        let batch_ranges = [
            10..10u64, // empty
            610..660,  // full hit
            50..120,   // full miss
            550..680,  // straddle -> trimmed to 550..600
            900..1024, // full hit
            580..620,  // second straddle -> trimmed to 580..600
        ];
        let batch_out = cached.read_ranges(&batch_ranges).unwrap();
        assert_eq!(batch_out.len(), batch_ranges.len());
        for (r, got) in batch_ranges.iter().zip(batch_out.iter()) {
            assert_eq!(got.as_ref(), &data[r.start as usize..r.end as usize]);
        }
        assert_eq!(inner.take_calls(), vec![vec![50..120, 550..600, 580..600]]);

        // 7. Short-read check on straddling prefix (both read_range and read_ranges).
        struct ShortPrefixReader {
            file_len: u64,
        }
        impl RangeReader for ShortPrefixReader {
            fn file_len(&self) -> u64 {
                self.file_len
            }
            fn is_remote(&self) -> bool {
                true
            }
            fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
                let len = (range.end - range.start).saturating_sub(1) as usize;
                Ok(Bytes::from(vec![0u8; len]))
            }
        }
        let short_cached =
            TailCachedReader::new(Arc::new(ShortPrefixReader { file_len: 1024 }), 600, tail)
                .unwrap();
        assert!(matches!(
            short_cached.read_range(500..700),
            Err(FormatError::Corrupt {
                reason: "short read on straddling tail prefix"
            })
        ));
        assert!(matches!(
            short_cached.read_ranges(&[610..620, 500..700]),
            Err(FormatError::Corrupt {
                reason: "short read on straddling tail prefix"
            })
        ));
    }

    #[test]
    fn pass19_wave_aware_simulator_direct_mode_uncoalesced_and_clamping() {
        let mib = S3_CACHE_BLOCK_BYTES;

        // 1. Calibrated wan_garage() spot-checks + with_direct_mode().
        let garage = SimulatedS3Config::wan_garage();
        assert_eq!(garage.mode, SimulatedS3Mode::ReadCache1MiB);
        assert_eq!(garage.cache_capacity_blocks, 256);
        assert_eq!(garage.rtt_ms, 59.0);
        assert_eq!(garage.bandwidth_bytes_per_sec, 80.0 * 1024.0 * 1024.0);
        assert_eq!(garage.max_concurrent_gets, 16);
        assert_eq!(
            garage.per_stream_bandwidth_bytes_per_sec,
            55.0 * 1024.0 * 1024.0
        );
        assert_eq!(garage.per_get_overhead_ms, 7.0);
        let garage_direct = garage.with_direct_mode(64 * 1024);
        assert_eq!(
            garage_direct.mode,
            SimulatedS3Mode::Direct {
                coalesce_gap_bytes: 64 * 1024
            }
        );

        // 2. 10x 1 MiB parallel GETs in 1 wave MUST be faster than 1x 11 MiB single-stream GET!
        let ten_1mib = vec![mib; 10];
        let one_11mib = [11 * mib];
        let par_ms = simulate_wave_latency_ms(&ten_1mib, &garage);
        let single_ms = simulate_wave_latency_ms(&one_11mib, &garage);
        // 10x 1 MiB: parallel slot[9] = 9*7 + 59 + 1/55*1000 = 140.18 ms, agg floor = 59 + 10/80*1000 = 184.0 ms
        // 1x 11 MiB: single stream = 59 + 11/55*1000 = 259.0 ms
        assert!(
            par_ms < single_ms,
            "expected 10x1MiB parallel ({par_ms:.2} ms) < 1x11MiB single-stream ({single_ms:.2} ms)"
        );
        assert!((par_ms - (59.0 + (10.0 / 80.0) * 1000.0)).abs() < 1e-6);
        assert!((single_ms - (59.0 + (11.0 / 55.0) * 1000.0)).abs() < 1e-6);

        // 3. > max_concurrent_gets multi-round batching (20x 64 KiB across 16 slots):
        //    with zero stagger (`default()`), exactly 2 rounds; with `wan_garage()` 7.0 ms stagger,
        //    slot[15] finishes at 15*7 + one_small_ms > slot[3] at 3*7 + 2*one_small_ms.
        let twenty_small = vec![64 * 1024u64; 20];
        let zero_stagger = SimulatedS3Config {
            per_get_overhead_ms: 0.0,
            ..garage
        };
        let two_round_zero_ms = simulate_wave_latency_ms(&twenty_small, &zero_stagger);
        let one_small_ms = simulate_wave_latency_ms(&[64 * 1024u64], &garage);
        assert!(
            (two_round_zero_ms - 2.0 * one_small_ms).abs() < 1e-6,
            "20 equal GETs across 16 slots (0 stagger) must take exactly 2 rounds: got {two_round_zero_ms} vs {}",
            2.0 * one_small_ms
        );
        let twenty_stagger_ms = simulate_wave_latency_ms(&twenty_small, &garage);
        assert!(
            (twenty_stagger_ms - (15.0 * 7.0 + one_small_ms)).abs() < 1e-6,
            "20x64KiB under wan_garage() should be dominated by slot[15]: got {twenty_stagger_ms}"
        );
        assert_eq!(simulate_wave_latency_ms(&[], &garage), 0.0);

        // 4. Direct { coalesce_gap_bytes } mode: exact ranges, gap <= 64 KiB merges, > 64 KiB splits,
        //    overlapping/duplicate ranges, evict_all/cached_blocks=0, and simulated_latency_ms_for().
        let data = make_pattern_bytes(512 * 1024);
        let direct_s3 = SimulatedS3Reader::from_bytes(data.clone(), garage_direct);
        let ranges = [
            10_000..12_000u64,   // merges with next (gap 20 KiB <= 64 KiB)
            32_000..40_000u64,   // merges with overlap below
            35_000..42_000u64,   // overlaps previous -> span [10_000..42_000) = 32 KiB
            200_000..204_000u64, // gap 158 KiB > 64 KiB -> separate 4 KiB GET
            50_000..50_000u64,   // empty -> 0 GETs
        ];
        let got = direct_s3.read_ranges(&ranges).unwrap();
        assert_eq!(got.len(), ranges.len());
        for (r, p) in ranges.iter().zip(got.iter()) {
            assert_eq!(p.as_ref(), &data[r.start as usize..r.end as usize]);
        }
        let c = direct_s3.counters();
        assert_eq!(c.waves, 1);
        assert_eq!(c.gets, 2);
        assert_eq!(c.bytes_from_s3, 32_000 + 4_000);
        assert_eq!(c.bytes_requested, 2_000 + 8_000 + 7_000 + 4_000);
        assert_eq!(direct_s3.cached_blocks(), 0);
        direct_s3.evict_all();
        assert_eq!(direct_s3.cached_blocks(), 0);
        let expected_direct_ms = simulate_wave_latency_ms(&[32_000, 4_000], &garage_direct);
        assert!((direct_s3.simulated_latency_ms() - expected_direct_ms).abs() < 1e-9);

        // Re-evaluate recorded wave under default config (25 ms RTT, 100 MiB/s agg, 40 MiB/s stream).
        let default_cfg = SimulatedS3Config::default();
        let reeval_ms = direct_s3.simulated_latency_ms_for(&default_cfg);
        let expected_reeval = simulate_wave_latency_ms(&[32_000, 4_000], &default_cfg);
        assert!((reeval_ms - expected_reeval).abs() < 1e-9);
        assert!(reeval_ms < expected_direct_ms);

        // 5. read_ranges_uncoalesced(): Direct mode does NOT gap-coalesce (3 non-empty ranges within
        //    1 KiB -> 3 GETs in 1 wave); ReadCache1MiB delegates to read_ranges (1 GET for same block).
        direct_s3.reset_counters();
        assert_eq!(direct_s3.simulated_latency_ms_for(&default_cfg), 0.0);
        let nearby = [100..200u64, 300..500u64, 600..900u64, 1000..1000u64];
        let uncoalesced = direct_s3.read_ranges_uncoalesced(&nearby).unwrap();
        for (r, p) in nearby.iter().zip(uncoalesced.iter()) {
            assert_eq!(p.as_ref(), &data[r.start as usize..r.end as usize]);
        }
        let cu = direct_s3.counters();
        assert_eq!(cu.waves, 1);
        assert_eq!(cu.gets, 3);
        assert_eq!(cu.bytes_from_s3, 100 + 200 + 300);

        let rc_s3 = SimulatedS3Reader::from_bytes(data.clone(), garage);
        let rc_out = rc_s3.read_ranges_uncoalesced(&nearby).unwrap();
        for (r, p) in nearby.iter().zip(rc_out.iter()) {
            assert_eq!(p.as_ref(), &data[r.start as usize..r.end as usize]);
        }
        assert_eq!(rc_s3.counters().waves, 1);
        assert_eq!(rc_s3.counters().gets, 1);

        // 6. NaN / -1.0 / +Inf / -Inf / u64::MAX clamping & O(1) IoCounters fallback.
        let nan_cfg = SimulatedS3Config {
            rtt_ms: f64::NAN,
            ..default_cfg
        };
        assert!(simulate_wave_latency_ms(&[1024], &nan_cfg).is_nan());
        let neg_rtt_cfg = SimulatedS3Config {
            rtt_ms: -1.0,
            bandwidth_bytes_per_sec: f64::INFINITY,
            per_stream_bandwidth_bytes_per_sec: f64::NAN,
            max_concurrent_gets: 0,
            ..default_cfg
        };
        assert_eq!(simulate_wave_latency_ms(&[1024, 2048], &neg_rtt_cfg), 0.0);
        let pos_inf_cfg = SimulatedS3Config {
            rtt_ms: f64::INFINITY,
            ..default_cfg
        };
        assert_eq!(
            simulate_wave_latency_ms(&[1024], &pos_inf_cfg),
            f64::INFINITY
        );
        let neg_inf_cfg = SimulatedS3Config {
            rtt_ms: f64::NEG_INFINITY,
            ..default_cfg
        };
        assert_eq!(simulate_wave_latency_ms(&[1024], &neg_inf_cfg), 0.0);

        // Stateless O(1) fallback on manually constructed IoCounters with u64::MAX GETs & extreme RTT.
        let manual = IoCounters {
            gets: 33,
            bytes_from_s3: 100 * 1024 * 1024,
            ..IoCounters::default()
        };
        // 33 GETs across 16 concurrent slots -> ceil(33/16) = 3 rounds -> 3*25 + 1000 = 1075 ms
        assert!((manual.simulated_latency_ms(&default_cfg) - 1075.0).abs() < 1e-9);
        assert!(manual.simulated_latency_ms(&nan_cfg).is_nan());
        assert_eq!(manual.simulated_latency(&nan_cfg), Duration::ZERO);
        assert_eq!(manual.simulated_latency(&pos_inf_cfg), Duration::MAX);
        assert_eq!(manual.simulated_latency(&neg_inf_cfg), Duration::ZERO);
        assert_eq!(manual.simulated_latency(&neg_rtt_cfg), Duration::ZERO);

        let max_gets = IoCounters {
            gets: u64::MAX,
            bytes_from_s3: u64::MAX,
            ..IoCounters::default()
        };
        assert_eq!(
            max_gets.simulated_latency(&SimulatedS3Config {
                rtt_ms: 1e308,
                ..default_cfg
            }),
            Duration::MAX
        );
        assert!(max_gets.simulated_latency_ms(&default_cfg).is_finite());
    }

    #[test]
    fn pass20_per_slot_dispatch_stagger_and_clamping() {
        let garage = SimulatedS3Config::wan_garage();
        let default_cfg = SimulatedS3Config::default();
        assert_eq!(default_cfg.per_get_overhead_ms, 0.0);
        assert_eq!(garage.per_get_overhead_ms, 7.0);

        // 1. Exact per-slot dispatch stagger math for 1, 13, 16, and 32 GETs of 64 KiB under wan_garage().
        let sz = 64 * 1024u64;
        let single_get_ms = 59.0 + (sz as f64 / (55.0 * 1024.0 * 1024.0)) * 1000.0;

        let ms_1 = simulate_wave_latency_ms(&[sz; 1], &garage);
        assert!((ms_1 - single_get_ms).abs() < 1e-9);

        let ms_13 = simulate_wave_latency_ms(&[sz; 13], &garage);
        assert!((ms_13 - (12.0 * 7.0 + single_get_ms)).abs() < 1e-9);

        let ms_16 = simulate_wave_latency_ms(&[sz; 16], &garage);
        assert!((ms_16 - (15.0 * 7.0 + single_get_ms)).abs() < 1e-9);

        // For 32 equal 64 KiB GETs across 16 slots with 7 ms stagger:
        // slots 0..9 run 2nd GET, then early slots 0..3 finish 2*single_get_ms (~120.27 ms) before
        // slots 9..15 finish their 1st GET (~123.14..165.14 ms), so slot 3 finishes 3rd GET at
        // 3*7 + 3*single_get_ms = 21 + 3*single_get_ms (~201.41 ms), strictly below linear 31*7 + single_get_ms!
        let ms_32 = simulate_wave_latency_ms(&[sz; 32], &garage);
        let expected_32 = 21.0 + 3.0 * single_get_ms;
        assert!(
            (ms_32 - expected_32).abs() < 1e-9,
            "32x64KiB stagger schedule mismatch: got {ms_32} vs {expected_32}"
        );
        assert!(ms_32 < 31.0 * 7.0 + single_get_ms);

        // 2. Exact O(1) IoCounters::simulated_latency_ms fallback for 1, 13, 16, 32 GETs.
        let agg_bw = 80.0 * 1024.0 * 1024.0;
        for (gets, expected_rounds, expected_stagger_slots) in
            [(1u64, 1u64, 0u64), (13, 1, 12), (16, 1, 15), (32, 2, 15)]
        {
            let bytes = gets * sz;
            let c = IoCounters {
                gets,
                bytes_from_s3: bytes,
                ..IoCounters::default()
            };
            let expected = (expected_rounds as f64) * 59.0
                + (expected_stagger_slots as f64) * 7.0
                + (bytes as f64 / agg_bw) * 1000.0;
            let got = c.simulated_latency_ms(&garage);
            assert!(
                (got - expected).abs() < 1e-9,
                "O(1) fallback mismatch for gets={gets}: got {got} vs {expected}"
            );
        }

        // 3. NaN / +Inf / -Inf / -1.0 / u64::MAX clamping on per_get_overhead_ms.
        let nan_oh = SimulatedS3Config {
            per_get_overhead_ms: f64::NAN,
            ..garage
        };
        assert!(simulate_wave_latency_ms(&[sz], &nan_oh).is_nan());
        assert!(simulate_wave_latency_ms(&[sz, sz], &nan_oh).is_nan());
        let two_gets = IoCounters {
            gets: 2,
            bytes_from_s3: 2 * sz,
            ..IoCounters::default()
        };
        assert!(two_gets.simulated_latency_ms(&nan_oh).is_nan());
        assert_eq!(two_gets.simulated_latency(&nan_oh), Duration::ZERO);

        let pos_inf_oh = SimulatedS3Config {
            per_get_overhead_ms: f64::INFINITY,
            ..garage
        };
        // 1 GET (0 stagger slots) must stay finite (never 0.0 * inf = NaN)!
        assert!((simulate_wave_latency_ms(&[sz], &pos_inf_oh) - single_get_ms).abs() < 1e-9);
        assert_eq!(
            simulate_wave_latency_ms(&[sz, sz], &pos_inf_oh),
            f64::INFINITY
        );
        // Single-slot concurrency (max_concurrent_gets=1) has 0 stagger slots -> finite, never NaN.
        let single_slot_inf = SimulatedS3Config {
            max_concurrent_gets: 1,
            ..pos_inf_oh
        };
        assert!(
            (simulate_wave_latency_ms(&[sz, sz], &single_slot_inf) - 2.0 * single_get_ms).abs()
                < 1e-9
        );
        let one_get = IoCounters {
            gets: 1,
            bytes_from_s3: sz,
            ..IoCounters::default()
        };
        assert!(one_get.simulated_latency_ms(&pos_inf_oh).is_finite());
        assert_eq!(two_gets.simulated_latency_ms(&pos_inf_oh), f64::INFINITY);
        assert_eq!(two_gets.simulated_latency(&pos_inf_oh), Duration::MAX);
        let zero_gets_nonzero_bytes = IoCounters {
            gets: 0,
            bytes_from_s3: sz,
            ..IoCounters::default()
        };
        assert!(
            zero_gets_nonzero_bytes
                .simulated_latency_ms(&pos_inf_oh)
                .is_finite()
        );

        let neg_oh = SimulatedS3Config {
            per_get_overhead_ms: -1.0,
            ..garage
        };
        let neg_inf_oh = SimulatedS3Config {
            per_get_overhead_ms: f64::NEG_INFINITY,
            ..garage
        };
        let zero_oh = SimulatedS3Config {
            per_get_overhead_ms: 0.0,
            ..garage
        };
        assert_eq!(
            simulate_wave_latency_ms(&[sz; 16], &neg_oh),
            simulate_wave_latency_ms(&[sz; 16], &zero_oh)
        );
        assert_eq!(
            simulate_wave_latency_ms(&[sz; 16], &neg_inf_oh),
            simulate_wave_latency_ms(&[sz; 16], &zero_oh)
        );
        assert_eq!(
            two_gets.simulated_latency_ms(&neg_oh),
            two_gets.simulated_latency_ms(&zero_oh)
        );
        assert_eq!(
            two_gets.simulated_latency_ms(&neg_inf_oh),
            two_gets.simulated_latency_ms(&zero_oh)
        );

        let max_gets = IoCounters {
            gets: u64::MAX,
            bytes_from_s3: u64::MAX,
            ..IoCounters::default()
        };
        assert!(max_gets.simulated_latency_ms(&garage).is_finite());
        assert_eq!(max_gets.simulated_latency(&pos_inf_oh), Duration::MAX);
    }

    #[test]
    fn sub_range_reader_bounds_and_batch_translation() {
        let data = make_pattern_bytes(4096);
        let slice = Arc::new(SliceReader::new(data.clone()));

        assert!(matches!(
            SubRangeReader::new(
                Arc::clone(&slice) as Arc<dyn RangeReader>,
                u64::MAX - 10,
                20
            ),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            SubRangeReader::new(Arc::clone(&slice) as Arc<dyn RangeReader>, 4000, 100),
            Err(FormatError::Corrupt { .. })
        ));

        let s3 = Arc::new(
            SimulatedS3Reader::new(
                Arc::clone(&slice) as Arc<dyn RangeReader>,
                SimulatedS3Config::default().with_direct_mode(0),
            )
            .with_remote_hint(true),
        );
        let sub = SubRangeReader::new(Arc::clone(&s3) as Arc<dyn RangeReader>, 1000, 500).unwrap();
        assert_eq!(sub.file_len(), 500);
        assert!(sub.is_remote());
        assert!(!sub.supports_parallel_local_reads());
        let dbg = format!("{sub:?}");
        assert!(dbg.contains("1000") && dbg.contains("500"));

        let local_sub = SubRangeReader::new(slice as Arc<dyn RangeReader>, 1000, 500).unwrap();
        assert!(!local_sub.is_remote());
        assert!(local_sub.supports_parallel_local_reads());

        assert_eq!(sub.read_range(10..50).unwrap().as_ref(), &data[1010..1050]);
        assert!(sub.read_range(0..0).unwrap().is_empty());
        assert!(matches!(
            sub.read_range(Range { start: 20, end: 10 }),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            sub.read_range(450..501),
            Err(FormatError::Corrupt { .. })
        ));

        s3.reset_counters();
        let parts = sub.read_ranges(&[0..16, 400..500, 50..50]).unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].as_ref(), &data[1000..1016]);
        assert_eq!(parts[1].as_ref(), &data[1400..1500]);
        assert!(parts[2].is_empty());
        assert_eq!(s3.counters().waves, 1);

        assert!(matches!(
            sub.read_ranges(&[0..10, 499..501]),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn format_pack_uuid_matches_uuid_display() {
        let mut ascending = [0u8; 16];
        for (i, b) in ascending.iter_mut().enumerate() {
            *b = (i + 1) as u8;
        }
        assert_eq!(
            format_pack_uuid(ascending),
            "01020304-0506-0708-090a-0b0c0d0e0f10"
        );
        assert_eq!(
            format_pack_uuid([0u8; 16]),
            "00000000-0000-0000-0000-000000000000"
        );
        assert_eq!(
            format_pack_uuid([0xffu8; 16]),
            "ffffffff-ffff-ffff-ffff-ffffffffffff"
        );
    }

    #[cfg(feature = "write")]
    #[test]
    fn resolve_pack_location_cases() {
        let mut meta = CetraFileMeta::read_from(
            &SliceReader::new(crate::sans_io::tests::small_cetra_bytes()),
            None,
        )
        .unwrap();
        let id = [0x41u8; 16];
        meta.schema_meta.pack_ids = vec![id];
        meta.schema_meta.embedded_pack = None;
        meta.schema_meta.pack_paths = Vec::new();
        meta.postscript.flags &= !FLAG_HAS_PACK_PATHS;

        assert!(matches!(
            resolve_pack_location(&meta, [0u8; 16]),
            Err(FormatError::MissingPack { .. })
        ));
        assert_eq!(
            resolve_pack_location(&meta, id).unwrap(),
            PackLocation::RelativePath(format!("{}.ctpk", format_pack_uuid(id)))
        );

        meta.schema_meta.embedded_pack = Some((1000, 2000));
        assert_eq!(
            resolve_pack_location(&meta, id).unwrap(),
            PackLocation::Embedded {
                offset: 1000,
                len: 2000
            }
        );
        meta.schema_meta.embedded_pack = None;

        meta.postscript.flags |= FLAG_HAS_PACK_PATHS;
        assert!(matches!(
            resolve_pack_location(&meta, id),
            Err(FormatError::Corrupt {
                reason: "pack_paths missing entry for pack_idx"
            })
        ));
        meta.schema_meta.pack_paths = vec!["packs/p.ctpk".to_string()];
        assert_eq!(
            resolve_pack_location(&meta, id).unwrap(),
            PackLocation::RelativePath("packs/p.ctpk".to_string())
        );
    }

    #[cfg(all(feature = "write", not(target_arch = "wasm32")))]
    fn write_test_pack(pack_id: [u8; 16], path: &Path) {
        let mut builder = crate::payload::pack::ChunkPackBuilder::new(
            pack_id,
            crate::payload::pack::PackWriteOptions::default(),
        );
        for i in 0..4u8 {
            builder.intern_chunk(&[i; 64]).unwrap();
        }
        let mut bytes = Vec::new();
        builder.finish(&mut bytes).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[cfg(all(feature = "write", not(target_arch = "wasm32")))]
    #[test]
    fn dir_pack_resolver_resolves_uuids_explicit_paths_and_missing_packs() {
        let dir = tempfile::tempdir().unwrap();
        let id = [0x31u8; 16];
        let other = [0x32u8; 16];
        write_test_pack(
            id,
            &dir.path().join(format!("{}.ctpk", format_pack_uuid(id))),
        );

        let resolver = DirPackResolver::new(dir.path());
        let first = resolver.resolve(id).unwrap();
        let second = resolver.resolve(id).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(resolver.cached_toc(id).is_some());
        assert!(resolver.cached_toc(other).is_none());
        assert!(matches!(
            resolver.resolve([0x99u8; 16]),
            Err(FormatError::MissingPack { .. })
        ));

        // The same pack under another id's file name is rejected by its header.
        std::fs::copy(
            dir.path().join(format!("{}.ctpk", format_pack_uuid(id))),
            dir.path().join(format!("{}.ctpk", format_pack_uuid(other))),
        )
        .unwrap();
        assert!(matches!(
            resolver.resolve(other),
            Err(FormatError::Corrupt {
                reason: "pack_id header mismatch"
            })
        ));

        // An explicit relative path is used instead of `<uuid>.ctpk`.
        let explicit = [0x33u8; 16];
        std::fs::create_dir(dir.path().join("packs")).unwrap();
        write_test_pack(explicit, &dir.path().join("packs").join("p.ctpk"));
        let mut explicit_resolver = DirPackResolver::new(dir.path());
        explicit_resolver
            .explicit_paths
            .insert(explicit, "packs/p.ctpk".to_string());
        assert!(explicit_resolver.resolve(explicit).is_ok());
    }

    #[cfg(all(feature = "write", not(target_arch = "wasm32")))]
    #[test]
    fn dir_pack_resolver_for_cetra_file_uses_parent_dir() {
        let meta = CetraFileMeta::read_from(
            &SliceReader::new(crate::sans_io::tests::small_cetra_bytes()),
            None,
        )
        .unwrap();
        let bare = DirPackResolver::for_cetra_file("x.cetra", &meta).unwrap();
        assert_eq!(bare.parent_dir, Path::new("."));
        assert!(bare.explicit_paths.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let nested = DirPackResolver::for_cetra_file(dir.path().join("a/b.cetra"), &meta).unwrap();
        assert_eq!(nested.parent_dir, dir.path().join("a"));
        assert!(nested.explicit_paths.is_empty());
    }

    #[cfg(all(feature = "write", not(target_arch = "wasm32")))]
    #[test]
    fn dir_pack_resolver_for_cetra_file_rejects_unsafe_pack_paths() {
        let mut meta = CetraFileMeta::read_from(
            &SliceReader::new(crate::sans_io::tests::small_cetra_bytes()),
            None,
        )
        .unwrap();
        meta.schema_meta.pack_ids = vec![[0x42u8; 16]];
        meta.schema_meta.embedded_pack = None;
        meta.postscript.flags |= FLAG_HAS_PACK_PATHS;
        for bad in ["../escape.ctpk", "/abs/p.ctpk"] {
            meta.schema_meta.pack_paths = vec![bad.to_string()];
            assert!(matches!(
                DirPackResolver::for_cetra_file("x.cetra", &meta),
                Err(FormatError::Corrupt { .. })
            ));
        }
        meta.schema_meta.pack_paths = vec!["packs/ok.ctpk".to_string()];
        assert!(DirPackResolver::for_cetra_file("x.cetra", &meta).is_ok());
    }

    #[cfg(all(feature = "write", not(target_arch = "wasm32")))]
    #[test]
    fn dir_pack_resolver_resolve_with_hint_hydrates_inline_toc_and_handles_missing_and_mismatch() {
        use crate::codec::WriteProfile;
        use crate::column::{
            DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer,
        };
        use crate::payload::pack::{ChunkPackBuilder, PackWriteOptions};
        use crate::reader::{CetraReader, InMemoryPackResolver};
        use crate::types::{FormatField, FormatSchema, PhysicalType};
        use crate::writer::{CetraWriter, PackMode, WriteOptions};

        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Utf8, false),
            FormatField::new("body", PhysicalType::Utf8, true),
        ])
        .unwrap();
        let ids: Vec<String> = (0..6).map(|i| format!("id-{i:04}")).collect();
        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let pad = "x".repeat(400);
        let bodies: Vec<String> = (0..6).map(|i| format!("row-{i:04}-{pad}")).collect();
        let body_refs: Vec<&str> = bodies.iter().map(String::as_str).collect();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(id_refs).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(body_refs).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            6,
        )
        .unwrap();

        let pack_id = [0x61u8; 16];
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.pack_mode = PackMode::External;
        opts.payload_cols = vec!["body".to_owned()];
        let pack_opts = PackWriteOptions {
            enable_trigram_skip: false,
            target_frame_raw_bytes: 512,
            ..PackWriteOptions::default()
        };
        let pb =
            ChunkPackBuilder::new_streaming(pack_id, pack_opts, std::io::Cursor::new(Vec::new()))
                .unwrap();
        let mut writer = CetraWriter::new_with_owned_pack(
            std::io::Cursor::new(Vec::new()),
            Arc::clone(&schema),
            opts,
            Some(pb),
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        let (cetra_cur, _wstats, meta, pack_opt) = writer.finish_with_meta().unwrap();
        let (pack_cur, _pstats) = pack_opt.unwrap();
        let cetra_bytes = cetra_cur.into_inner();
        let pack_bytes = pack_cur.into_inner();

        let hint = meta
            .pack_hint(pack_id)
            .expect("owned pack must emit hint")
            .clone();
        assert!(hint.inline_toc.is_some());

        let dir = tempfile::tempdir().unwrap();
        let cetra_path = dir.path().join("data.cetra");
        let pack_path = dir
            .path()
            .join(format!("{}.ctpk", format_pack_uuid(pack_id)));
        std::fs::write(&cetra_path, &cetra_bytes).unwrap();
        std::fs::write(&pack_path, &pack_bytes).unwrap();

        // 1. Hydrates cleanly from inline_toc and reads every chunk with parity.
        let resolver = DirPackResolver::for_cetra_file(&cetra_path, &meta).unwrap();
        let hydrated = resolver.resolve_with_hint(pack_id, Some(&hint)).unwrap();
        let baseline =
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        assert_eq!(hydrated.toc_arc().postscript, baseline.toc_arc().postscript);
        assert_eq!(hydrated.toc_arc().frames, baseline.toc_arc().frames);
        assert_eq!(hydrated.toc_arc().chunks, baseline.toc_arc().chunks);
        let all_cids: Vec<u32> = (0..baseline.toc_arc().chunks.len() as u32).collect();
        assert_eq!(
            hydrated.read_chunks(&all_cids).unwrap(),
            baseline.read_chunks(&all_cids).unwrap()
        );

        // End-to-end CetraReader::take_rows parity with DirPackResolver.
        let mut mem_res = InMemoryPackResolver::new();
        mem_res.insert_bytes(pack_id, pack_bytes).unwrap();
        let mem_reader = CetraReader::open(
            Arc::new(SliceReader::new(cetra_bytes)),
            Some(Arc::new(mem_res)),
        )
        .unwrap();
        let dir_resolver = DirPackResolver::for_cetra_file(&cetra_path, &meta).unwrap();
        let dir_reader = CetraReader::open(
            Arc::new(FileReader::open(&cetra_path).unwrap()),
            Some(Arc::new(dir_resolver)),
        )
        .unwrap();
        assert_eq!(
            dir_reader.take_rows(&[0, 3, 5], None, 1).unwrap(),
            mem_reader.take_rows(&[0, 3, 5], None, 1).unwrap()
        );

        // 2. Missing .ctpk returns FormatError::MissingPack even with inline_toc.
        let empty_dir = tempfile::tempdir().unwrap();
        let missing_resolver = DirPackResolver::new(empty_dir.path());
        assert!(matches!(
            missing_resolver.resolve_with_hint(pack_id, Some(&hint)),
            Err(FormatError::MissingPack { pack_id: p }) if p == pack_id
        ));

        // 3. Mismatched hint.file_len falls back cleanly to ChunkPackReader::open.
        let mismatch_resolver = DirPackResolver::new(dir.path());
        let mut bad_hint = hint;
        bad_hint.file_len = bad_hint.file_len.saturating_add(1);
        let fallback = mismatch_resolver
            .resolve_with_hint(pack_id, Some(&bad_hint))
            .unwrap();
        assert_eq!(fallback.toc_arc().chunks, baseline.toc_arc().chunks);
        assert_eq!(
            fallback.read_chunks(&[0]).unwrap(),
            baseline.read_chunks(&[0]).unwrap()
        );
    }
}
