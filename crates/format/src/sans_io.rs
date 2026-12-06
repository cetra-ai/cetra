//! Pure-sync Sans-I/O state machines for opening `.cetra` files and `.ctpk` packs.
//!
//! A machine never performs I/O. [`OpenMachine::poll`] / [`PackOpenMachine::poll`] report the byte
//! range the caller must read next (`NeedRange`), and the caller feeds the bytes back with `feed`.
//! [`PackFetchMachine`] and [`PackSearchMachine`] do the same for chunk fetches and substring
//! searches over a `.ctpk` pack.
//! The parsing and validation live in the prefix/finish steps of `reader::meta` and
//! `payload::pack`; the machines only sequence them, so blocking, `Send` async and `wasm32`
//! callers share one implementation.

mod scan;
#[cfg(all(test, feature = "write"))]
mod scan_tests;
mod take;

pub use scan::{ScanMachine, drive_scan_sync};
pub use take::{
    IoTarget, PackOpenRequest, ScanStep, TakeRowsMachine, TargetRangeRequest, drive_take_sync,
};

use std::collections::HashMap;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use bytes::{Bytes, BytesMut};

use crate::FormatError;
use crate::format::{PackDecoderDict, PackFrameDecompressor};
use crate::payload::pack::{
    PackCoalesceMode, PackCoalescedPlan, PackOpenPrefix, PackToc, PostingBucketPlan,
    TrigramSectionData, check_chunks_budget_with_toc, decompress_and_run_frame_with_toc,
    decompress_fetched_frame_groups_as_bytes_with_toc, decompress_frame_chunks_as_bytes_with_toc,
    install_decoder_dict_from_framed_for_toc, install_posting_buckets_for_toc,
    install_trigram_section_for_toc, pack_open_finish, pack_open_prefix, pack_open_tail_range,
    plan_pack_coalesced_ranges, plan_posting_bucket_ranges_for_toc, plan_trigram_range_for_toc,
    prepare_frame_chunk_groups_for_toc, unpack_pack_coalesced_ranges,
};
use crate::payload::posting::{PostingIndexMeta, PostingIntersection};
use crate::payload::search::{
    MAX_LOCAL_POSTING_PROBES, MAX_REMOTE_POSTING_PROBES, NeedleMatcher, NeedleTrigramProbes,
    TrigramAlt, extract_needle_trigram_probes, filter_chunk_ids_with_intersection,
    intersect_from_bucket_slice, pack_bloom_rejects_probes, posting_bucket_ids_for_probes,
    select_probe_subset,
};
use crate::reader::{
    CetraFileMeta, CetraOpenPrefix, cetra_open_finish, cetra_open_prefix, cetra_open_tail_range,
};

/// Output of a completed [`OpenMachine`].
///
/// Manual `Debug` logs the metadata summary, `tail_start` and `tail.len()` only, never the tail bytes.
#[derive(Clone)]
pub struct OpenedCetraMeta {
    pub meta: CetraFileMeta,
    /// Start offset of the initial tail prefetch (`tail_start..file_len`).
    pub tail_start: u64,
    /// Raw bytes of the initial tail prefetch.
    pub tail: Bytes,
}

impl fmt::Debug for OpenedCetraMeta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenedCetraMeta")
            .field("meta", &self.meta)
            .field("tail_start", &self.tail_start)
            .field("tail_len", &self.tail.len())
            .finish()
    }
}

/// One step of an [`OpenMachine`].
#[derive(Debug)]
pub enum OpenStep {
    NeedRange(Range<u64>),
    Done(Box<OpenedCetraMeta>),
}

enum OpenState {
    NeedTail {
        range: Range<u64>,
    },
    NeedBody {
        prefix: CetraOpenPrefix,
        tail: Bytes,
        range: Range<u64>,
    },
    Ready(Box<OpenedCetraMeta>),
    Finished,
    Failed,
}

impl OpenState {
    fn name(&self) -> &'static str {
        match self {
            Self::NeedTail { .. } => "NeedTail",
            Self::NeedBody { .. } => "NeedBody",
            Self::Ready(_) => "Ready",
            Self::Finished => "Finished",
            Self::Failed => "Failed",
        }
    }
}

/// Pure-sync `.cetra` open: the hot tail read (1 GET, or 2 when the tail hint is too small).
pub struct OpenMachine {
    file_len: u64,
    tail_hint: Option<u32>,
    state: OpenState,
}

impl fmt::Debug for OpenMachine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenMachine")
            .field("file_len", &self.file_len)
            .field("tail_hint", &self.tail_hint)
            .field("state", &self.state.name())
            .finish()
    }
}

impl OpenMachine {
    /// Validates `file_len` and computes the initial tail range.
    pub fn new(file_len: u64, tail_hint: Option<u32>) -> Result<Self, FormatError> {
        let range = cetra_open_tail_range(file_len, tail_hint)?;
        Ok(Self {
            file_len,
            tail_hint,
            state: OpenState::NeedTail { range },
        })
    }

    /// Returns the range the caller must read next, or the finished result.
    pub fn poll(&mut self) -> Result<OpenStep, FormatError> {
        match &self.state {
            OpenState::NeedTail { range } | OpenState::NeedBody { range, .. } => {
                Ok(OpenStep::NeedRange(range.clone()))
            }
            OpenState::Ready(_) => {
                match std::mem::replace(&mut self.state, OpenState::Finished) {
                    OpenState::Ready(opened) => Ok(OpenStep::Done(opened)),
                    // Unreachable: the match above only enters this arm in `Ready`.
                    _ => Err(FormatError::Corrupt {
                        reason: "open machine polled after completion",
                    }),
                }
            }
            OpenState::Finished | OpenState::Failed => Err(FormatError::Corrupt {
                reason: "open machine polled after completion",
            }),
        }
    }

    /// Feeds the bytes of the range last returned by [`poll`](Self::poll).
    pub fn feed(&mut self, bytes: Bytes) -> Result<(), FormatError> {
        match std::mem::replace(&mut self.state, OpenState::Failed) {
            OpenState::NeedTail { range } => {
                let prefix = cetra_open_prefix(self.file_len, range.start, &bytes)?;
                match prefix.body_range.clone() {
                    None => {
                        let meta = cetra_open_finish(&prefix, self.file_len, &bytes, None)?;
                        self.state = OpenState::Ready(Box::new(OpenedCetraMeta {
                            meta,
                            tail_start: prefix.tail_start,
                            tail: bytes,
                        }));
                    }
                    Some(body_range) => {
                        self.state = OpenState::NeedBody {
                            prefix,
                            tail: bytes,
                            range: body_range,
                        };
                    }
                }
                Ok(())
            }
            OpenState::NeedBody {
                prefix,
                tail,
                range: _,
            } => {
                let meta = cetra_open_finish(&prefix, self.file_len, &tail, Some(&bytes))?;
                self.state = OpenState::Ready(Box::new(OpenedCetraMeta {
                    meta,
                    tail_start: prefix.tail_start,
                    tail,
                }));
                Ok(())
            }
            other => {
                let reason = "open machine fed when not awaiting input";
                self.state = other;
                Err(FormatError::Corrupt { reason })
            }
        }
    }
}

/// Output of a completed [`PackOpenMachine`] (built by `pack_open_finish`).
///
/// Manual `Debug` logs sizes and counts only, never the inline or retained bytes.
#[derive(Clone)]
pub struct OpenedPackToc {
    pub toc: Arc<PackToc>,
    pub file_len: u64,
    pub data_end: u64,
    /// Present iff `is_remote && tail_start < data_end && tail.len() <= MAX_RETAINED_TAIL_BYTES`.
    pub retained_tail: Option<(u64, Bytes)>,
    pub(crate) inline_dict_framed: Option<Bytes>,
    pub(crate) inline_posting: Option<Bytes>,
    pub(crate) inline_trigram: Option<Bytes>,
    pub(crate) inline_edge_table: Option<Bytes>,
}

impl fmt::Debug for OpenedPackToc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenedPackToc")
            .field("file_len", &self.file_len)
            .field("data_end", &self.data_end)
            .field(
                "retained_tail_len",
                &self.retained_tail.as_ref().map(|(_, t)| t.len()),
            )
            .field(
                "inline_dict_framed_len",
                &self.inline_dict_framed.as_ref().map(Bytes::len),
            )
            .field(
                "inline_posting_len",
                &self.inline_posting.as_ref().map(Bytes::len),
            )
            .field(
                "inline_trigram_len",
                &self.inline_trigram.as_ref().map(Bytes::len),
            )
            .field(
                "inline_edge_table_len",
                &self.inline_edge_table.as_ref().map(Bytes::len),
            )
            .field("frame_count", &self.toc.frames.len())
            .field("chunk_count", &self.toc.chunks.len())
            .finish()
    }
}

/// One step of a [`PackOpenMachine`].
#[derive(Debug)]
pub enum PackOpenStep {
    NeedRange(Range<u64>),
    Done(OpenedPackToc),
}

enum PackOpenState {
    NeedTail {
        range: Range<u64>,
    },
    NeedBody {
        prefix: PackOpenPrefix,
        tail_start: u64,
        tail: Bytes,
        range: Range<u64>,
    },
    Ready(OpenedPackToc),
    Finished,
    Failed,
}

impl PackOpenState {
    fn name(&self) -> &'static str {
        match self {
            Self::NeedTail { .. } => "NeedTail",
            Self::NeedBody { .. } => "NeedBody",
            Self::Ready(_) => "Ready",
            Self::Finished => "Finished",
            Self::Failed => "Failed",
        }
    }
}

/// Pure-sync `.ctpk` open: the tail read (1 GET, or 2 when the tail hint is too small).
pub struct PackOpenMachine {
    file_len: u64,
    is_remote: bool,
    tail_hint: Option<u32>,
    state: PackOpenState,
}

impl fmt::Debug for PackOpenMachine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackOpenMachine")
            .field("file_len", &self.file_len)
            .field("is_remote", &self.is_remote)
            .field("tail_hint", &self.tail_hint)
            .field("state", &self.state.name())
            .finish()
    }
}

impl PackOpenMachine {
    /// Validates `file_len` and computes the initial tail range.
    pub fn new(
        file_len: u64,
        is_remote: bool,
        tail_hint: Option<u32>,
    ) -> Result<Self, FormatError> {
        let range = pack_open_tail_range(file_len, is_remote, tail_hint)?;
        Ok(Self {
            file_len,
            is_remote,
            tail_hint,
            state: PackOpenState::NeedTail { range },
        })
    }

    /// Returns the range the caller must read next, or the finished result.
    pub fn poll(&mut self) -> Result<PackOpenStep, FormatError> {
        match &self.state {
            PackOpenState::NeedTail { range } | PackOpenState::NeedBody { range, .. } => {
                Ok(PackOpenStep::NeedRange(range.clone()))
            }
            PackOpenState::Ready(_) => {
                match std::mem::replace(&mut self.state, PackOpenState::Finished) {
                    PackOpenState::Ready(opened) => Ok(PackOpenStep::Done(opened)),
                    // Unreachable: the match above only enters this arm in `Ready`.
                    _ => Err(FormatError::Corrupt {
                        reason: "open machine polled after completion",
                    }),
                }
            }
            PackOpenState::Finished | PackOpenState::Failed => Err(FormatError::Corrupt {
                reason: "open machine polled after completion",
            }),
        }
    }

    /// Feeds the bytes of the range last returned by [`poll`](Self::poll).
    pub fn feed(&mut self, bytes: Bytes) -> Result<(), FormatError> {
        match std::mem::replace(&mut self.state, PackOpenState::Failed) {
            PackOpenState::NeedTail { range } => {
                let prefix = pack_open_prefix(self.file_len, range.start, &bytes)?;
                match prefix.body_range.clone() {
                    None => {
                        let opened = pack_open_finish(
                            &prefix,
                            self.file_len,
                            self.is_remote,
                            range.start,
                            bytes,
                            None,
                        )?;
                        self.state = PackOpenState::Ready(opened);
                    }
                    Some(body_range) => {
                        self.state = PackOpenState::NeedBody {
                            prefix,
                            tail_start: range.start,
                            tail: bytes,
                            range: body_range,
                        };
                    }
                }
                Ok(())
            }
            PackOpenState::NeedBody {
                prefix,
                tail_start,
                tail,
                range: _,
            } => {
                let opened = pack_open_finish(
                    &prefix,
                    self.file_len,
                    self.is_remote,
                    tail_start,
                    tail,
                    Some(&bytes),
                )?;
                self.state = PackOpenState::Ready(opened);
                Ok(())
            }
            other => {
                let reason = "open machine fed when not awaiting input";
                self.state = other;
                Err(FormatError::Corrupt { reason })
            }
        }
    }
}

/// One range of a wave after the retained tail is applied.
enum SpanSource {
    /// Served from the retained tail (fully covered) or empty; no wire read.
    Ready(Bytes),
    /// Read `range` from the wire. `suffix` is the retained-tail part of a straddling range; the
    /// wire bytes are its prefix.
    Wire {
        range: Range<u64>,
        suffix: Option<Bytes>,
    },
}

/// One wave of pack reads with the retained tail applied (`TailCachedReader::read_ranges` semantics).
///
/// `wire` lists the ranges to fetch in order. [`complete`](Self::complete) takes their buffers and
/// returns one `Bytes` per input range, in input order.
struct TailResolvedWave {
    ranges: Vec<Range<u64>>,
    plan: Option<PackCoalescedPlan>,
    spans: Vec<SpanSource>,
    wire: Vec<Range<u64>>,
}

impl TailResolvedWave {
    fn new(
        ranges: Vec<Range<u64>>,
        is_remote: bool,
        file_len: u64,
        retained_tail: Option<&(u64, Bytes)>,
        mode: PackCoalesceMode,
    ) -> Result<Self, FormatError> {
        for r in &ranges {
            if r.start > r.end || r.end > file_len {
                return Err(FormatError::Corrupt {
                    reason: "pack read range outside the file",
                });
            }
        }
        let tail = match retained_tail {
            Some((tail_start, tail)) => {
                let tail_end = tail_start
                    .checked_add(tail.len() as u64)
                    .filter(|end| *end <= file_len)
                    .ok_or(FormatError::Corrupt {
                        reason: "retained pack tail outside the file",
                    })?;
                Some((*tail_start, tail_end, tail))
            }
            None => None,
        };
        let (span_list, plan) = if is_remote && ranges.len() > 1 {
            let plan = plan_pack_coalesced_ranges(&ranges, retained_tail.map(|(s, _)| *s), mode)?;
            (plan.spans.clone(), Some(plan))
        } else {
            (ranges.clone(), None)
        };

        let mut spans = Vec::with_capacity(span_list.len());
        let mut wire = Vec::new();
        for r in span_list {
            let source = if r.start == r.end {
                SpanSource::Ready(Bytes::new())
            } else {
                match tail {
                    Some((ts, te, tail)) if r.start >= ts && r.end <= te => {
                        // `ts <= r.start` and `r.end <= te = ts + tail.len()`, so both offsets fit in `tail`.
                        SpanSource::Ready(
                            tail.slice((r.start - ts) as usize..(r.end - ts) as usize),
                        )
                    }
                    Some((ts, te, tail)) if r.start < ts && r.end > ts && r.end <= te => {
                        SpanSource::Wire {
                            range: r.start..ts,
                            suffix: Some(tail.slice(..(r.end - ts) as usize)),
                        }
                    }
                    _ => SpanSource::Wire {
                        range: r,
                        suffix: None,
                    },
                }
            };
            if let SpanSource::Wire { range, .. } = &source {
                wire.push(range.clone());
            }
            spans.push(source);
        }
        Ok(Self {
            ranges,
            plan,
            spans,
            wire,
        })
    }

    /// Takes the buffers of `wire` (in order) and returns the input ranges' bytes (in input order).
    fn complete(self, fetched: Vec<Bytes>) -> Result<Vec<Bytes>, FormatError> {
        if fetched.len() != self.wire.len() {
            return Err(FormatError::Corrupt {
                reason: "pack fetch returned wrong range count",
            });
        }
        let mut fetched = fetched.into_iter();
        let mut span_bytes = Vec::with_capacity(self.spans.len());
        for source in self.spans {
            match source {
                SpanSource::Ready(bytes) => span_bytes.push(bytes),
                SpanSource::Wire { range, suffix } => {
                    let Some(buf) = fetched.next() else {
                        return Err(FormatError::Corrupt {
                            reason: "pack fetch returned wrong range count",
                        });
                    };
                    let expected =
                        range
                            .end
                            .checked_sub(range.start)
                            .ok_or(FormatError::Corrupt {
                                reason: "inverted pack read range",
                            })?;
                    if buf.len() as u64 != expected {
                        return Err(FormatError::Corrupt {
                            reason: "short read on pack range",
                        });
                    }
                    span_bytes.push(match suffix {
                        None => buf,
                        Some(suffix) => {
                            let total = buf
                                .len()
                                .checked_add(suffix.len())
                                .filter(|&n| n <= isize::MAX as usize)
                                .ok_or(FormatError::BoundsExceeded {
                                    reason: "straddling range exceeds usize",
                                })?;
                            let mut joined = BytesMut::with_capacity(total);
                            joined.extend_from_slice(&buf);
                            joined.extend_from_slice(&suffix);
                            joined.freeze()
                        }
                    });
                }
            }
        }
        match self.plan {
            Some(plan) => unpack_pack_coalesced_ranges(&self.ranges, &plan, span_bytes),
            None => Ok(span_bytes),
        }
    }
}

/// Splits the trailing dictionary off `fetched` (when the wave fetched one) and installs it into
/// `decoded_dict`. Returns the frame buffers.
fn split_trailing_dict(
    toc: &PackToc,
    mut fetched: Vec<Bytes>,
    has_trailing_dict: bool,
    decoded_dict: &mut Option<Arc<PackDecoderDict>>,
) -> Result<Vec<Bytes>, FormatError> {
    if has_trailing_dict {
        let Some(dict_framed) = fetched.pop() else {
            return Err(FormatError::Corrupt {
                reason: "pack fetch missing trailing dictionary range",
            });
        };
        *decoded_dict = Some(install_decoder_dict_from_framed_for_toc(toc, &dict_framed)?);
    }
    Ok(fetched)
}

/// `(cid, start, end)` of each chunk inside its decoded frame of `decoded_len` bytes, for
/// [`NeedleMatcher::scan_frame_chunks`].
fn frame_chunk_spans(
    toc: &PackToc,
    cids: &[u32],
    decoded_len: usize,
) -> Result<Vec<(u32, usize, usize)>, FormatError> {
    cids.iter()
        .map(|&cid| {
            let loc = toc.chunks.get(cid as usize).ok_or(FormatError::Corrupt {
                reason: "chunk_id out of bounds",
            })?;
            let start = loc.offset_in_frame as usize;
            let end = start
                .checked_add(loc.raw_len as usize)
                .ok_or(FormatError::Corrupt {
                    reason: "chunk slice offset overflow",
                })?;
            if end > decoded_len {
                return Err(FormatError::Corrupt {
                    reason: "chunk slice out of decoded frame bounds",
                });
            }
            Ok((cid, start, end))
        })
        .collect()
}

/// Step yielded by [`PackFetchMachine::poll`].
///
/// Manual `Debug` logs range and chunk counts and byte totals only, never the payload bytes.
pub enum PackFetchStep {
    NeedRanges(Vec<Range<u64>>),
    Done(HashMap<u32, Bytes>),
}

impl fmt::Debug for PackFetchStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NeedRanges(ranges) => f
                .debug_struct("NeedRanges")
                .field("range_count", &ranges.len())
                .field(
                    "total_len",
                    &ranges
                        .iter()
                        .map(|r| r.end.saturating_sub(r.start))
                        .sum::<u64>(),
                )
                .finish(),
            Self::Done(chunks) => f
                .debug_struct("Done")
                .field("chunk_count", &chunks.len())
                .field("total_len", &chunks.values().map(Bytes::len).sum::<usize>())
                .finish(),
        }
    }
}

enum PackFetchState {
    NeedRanges {
        wave: TailResolvedWave,
        frame_groups: Vec<(u32, Vec<u32>)>,
        has_trailing_dict: bool,
    },
    Ready(HashMap<u32, Bytes>),
    Finished,
    Failed,
}

impl PackFetchState {
    fn name(&self) -> &'static str {
        match self {
            Self::NeedRanges { .. } => "NeedRanges",
            Self::Ready(_) => "Ready",
            Self::Finished => "Finished",
            Self::Failed => "Failed",
        }
    }
}

/// Pure-sync 0-or-1-wave machine that fetches the `.ctpk` frames (and the trained Zstd dictionary,
/// when needed) for `chunk_ids` and decompresses them.
///
/// Manual `Debug` logs the state name, `is_remote`, the chunk count and whether a dictionary is
/// held, never the payload bytes.
pub struct PackFetchMachine {
    opened: OpenedPackToc,
    is_remote: bool,
    chunk_count: usize,
    decoded_dict: Option<Arc<PackDecoderDict>>,
    state: PackFetchState,
}

impl fmt::Debug for PackFetchMachine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackFetchMachine")
            .field("state", &self.state.name())
            .field("is_remote", &self.is_remote)
            .field("chunk_count", &self.chunk_count)
            .field("has_dict", &self.decoded_dict.is_some())
            .finish()
    }
}

impl PackFetchMachine {
    /// Plans the read of `chunk_ids`. `cached_dict` is a dictionary the caller already decoded; it is
    /// used in place of fetching or decoding the pack's dictionary.
    pub fn new(
        opened: &OpenedPackToc,
        cached_dict: Option<Arc<PackDecoderDict>>,
        is_remote: bool,
        chunk_ids: &[u32],
    ) -> Result<Self, FormatError> {
        let decoded_dict = cached_dict.or_else(|| opened.toc.dict_cache.get().cloned());
        let mut machine = Self {
            opened: opened.clone(),
            is_remote,
            chunk_count: chunk_ids.len(),
            decoded_dict,
            state: PackFetchState::Finished,
        };
        check_chunks_budget_with_toc(&machine.opened.toc, chunk_ids, &mut 0, &mut 0)?;
        if chunk_ids.is_empty() {
            machine.state = PackFetchState::Ready(HashMap::new());
            return Ok(machine);
        }

        let inline_dict = if machine.decoded_dict.is_some() {
            None
        } else {
            opened.inline_dict_framed.as_deref()
        };
        let (frame_groups, mut ranges, prepared_dict, mut has_trailing_dict) =
            prepare_frame_chunk_groups_for_toc(
                &machine.opened.toc,
                opened.data_end,
                opened.file_len,
                inline_dict,
                chunk_ids,
            )?;
        if machine.decoded_dict.is_some() {
            // The caller's dictionary wins: a trailing dictionary range is not fetched.
            if has_trailing_dict {
                ranges.pop();
                has_trailing_dict = false;
            }
        } else {
            machine.decoded_dict = prepared_dict;
        }

        let wave = TailResolvedWave::new(
            ranges,
            is_remote,
            opened.file_len,
            opened.retained_tail.as_ref(),
            PackCoalesceMode::Point,
        )?;
        if wave.wire.is_empty() {
            let fetched = wave.complete(Vec::new())?;
            let chunks = machine.finish(&frame_groups, has_trailing_dict, fetched)?;
            machine.state = PackFetchState::Ready(chunks);
        } else {
            machine.state = PackFetchState::NeedRanges {
                wave,
                frame_groups,
                has_trailing_dict,
            };
        }
        Ok(machine)
    }

    /// Returns the next step: the wire ranges to read, or the decompressed chunks.
    pub fn poll(&mut self) -> Result<PackFetchStep, FormatError> {
        match &self.state {
            PackFetchState::NeedRanges { wave, .. } => {
                Ok(PackFetchStep::NeedRanges(wave.wire.clone()))
            }
            PackFetchState::Ready(_) => {
                match std::mem::replace(&mut self.state, PackFetchState::Finished) {
                    PackFetchState::Ready(chunks) => Ok(PackFetchStep::Done(chunks)),
                    // Unreachable: the match above only enters this arm in `Ready`.
                    _ => Err(FormatError::Corrupt {
                        reason: "fetch machine polled after completion",
                    }),
                }
            }
            PackFetchState::Finished | PackFetchState::Failed => Err(FormatError::Corrupt {
                reason: "fetch machine polled after completion",
            }),
        }
    }

    /// Feeds the buffers of the ranges last returned by [`poll`](Self::poll), in the same order.
    pub fn feed(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError> {
        match std::mem::replace(&mut self.state, PackFetchState::Failed) {
            PackFetchState::NeedRanges {
                wave,
                frame_groups,
                has_trailing_dict,
            } => {
                let fetched = wave.complete(bufs)?;
                let chunks = self.finish(&frame_groups, has_trailing_dict, fetched)?;
                self.state = PackFetchState::Ready(chunks);
                Ok(())
            }
            other => {
                let reason = "fetch machine fed when not awaiting input";
                self.state = other;
                Err(FormatError::Corrupt { reason })
            }
        }
    }

    /// Returns the decoded Zstd dictionary (pre-cached or newly decoded), so callers can reuse it.
    pub fn decoded_dict(&self) -> Option<Arc<PackDecoderDict>> {
        self.decoded_dict.clone()
    }

    /// Decodes the frame buffers of a completed wave into the requested chunks.
    fn finish(
        &mut self,
        frame_groups: &[(u32, Vec<u32>)],
        has_trailing_dict: bool,
        fetched: Vec<Bytes>,
    ) -> Result<HashMap<u32, Bytes>, FormatError> {
        let frames = split_trailing_dict(
            &self.opened.toc,
            fetched,
            has_trailing_dict,
            &mut self.decoded_dict,
        )?;
        decompress_fetched_frame_groups_as_bytes_with_toc(
            &self.opened.toc,
            frame_groups,
            &frames,
            self.decoded_dict.as_deref(),
        )
    }
}

/// Output of a completed [`PackSearchMachine`].
///
/// Manual `Debug` logs counts and byte totals only, never the retained chunk bytes.
pub struct PackSearchOutput {
    /// Matching chunk ids, strictly ascending.
    pub matching_chunks: Vec<u32>,
    /// Bytes of the matching chunks, when the search was asked to retain them.
    pub retained_chunks: HashMap<u32, Bytes>,
    /// The Zstd dictionary the search decoded or was given, for reuse across scans.
    pub decoded_dict: Option<Arc<PackDecoderDict>>,
}

impl fmt::Debug for PackSearchOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackSearchOutput")
            .field("matching_chunks_len", &self.matching_chunks.len())
            .field("retained_chunks_len", &self.retained_chunks.len())
            .field(
                "retained_bytes",
                &self.retained_chunks.values().map(Bytes::len).sum::<usize>(),
            )
            .field("has_dict", &self.decoded_dict.is_some())
            .finish()
    }
}

/// Step yielded by [`PackSearchMachine::poll`].
#[derive(Debug)]
pub enum PackSearchStep {
    NeedRanges(Vec<Range<u64>>),
    Done(PackSearchOutput),
}

enum PackSearchState {
    /// Waiting for the `TS03` trigram section.
    NeedTrigram {
        wave: TailResolvedWave,
    },
    /// Waiting for the `PB02` posting buckets named by `bucket_ids`.
    NeedPostings {
        wave: TailResolvedWave,
        plan: PostingBucketPlan,
        bucket_ids: Vec<u16>,
        exact: Vec<u32>,
        disjunctive: Vec<TrigramAlt>,
    },
    /// Waiting for the frames (and trailing dictionary) of the surviving candidates.
    NeedFrames {
        wave: TailResolvedWave,
        frame_groups: Vec<(u32, Vec<u32>)>,
        has_trailing_dict: bool,
    },
    Ready(PackSearchOutput),
    Finished,
    Failed,
}

impl PackSearchState {
    fn name(&self) -> &'static str {
        match self {
            Self::NeedTrigram { .. } => "NeedTrigram",
            Self::NeedPostings { .. } => "NeedPostings",
            Self::NeedFrames { .. } => "NeedFrames",
            Self::Ready(_) => "Ready",
            Self::Finished => "Finished",
            Self::Failed => "Failed",
        }
    }
}

/// Pure-sync 0-to-3-wave substring search over a standalone `.ctpk` pack, matching
/// [`search_pack_chunks`](crate::payload::search::search_pack_chunks): the `TS03` trigram section,
/// then the `PB02` posting buckets, then the frames of the surviving candidates.
///
/// Manual `Debug` logs the state name, `is_remote`, the needle length, `case_insensitive` and
/// `retain_matching_chunks`, never the needle or payload bytes.
pub struct PackSearchMachine {
    opened: OpenedPackToc,
    is_remote: bool,
    needle: Vec<u8>,
    case_insensitive: bool,
    retain_matching_chunks: bool,
    candidates: Vec<u32>,
    probes: NeedleTrigramProbes,
    decoded_dict: Option<Arc<PackDecoderDict>>,
    state: PackSearchState,
}

impl fmt::Debug for PackSearchMachine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackSearchMachine")
            .field("state", &self.state.name())
            .field("is_remote", &self.is_remote)
            .field("needle_len", &self.needle.len())
            .field("case_insensitive", &self.case_insensitive)
            .field("retain_matching_chunks", &self.retain_matching_chunks)
            .finish()
    }
}

impl PackSearchMachine {
    /// Plans the search of `needle` over the candidate chunks (`candidate_chunk_filter`, or every chunk
    /// when `None`). `cached_dict` is a dictionary the caller already decoded.
    pub fn new(
        opened: &OpenedPackToc,
        cached_dict: Option<Arc<PackDecoderDict>>,
        is_remote: bool,
        needle: Vec<u8>,
        case_insensitive: bool,
        candidate_chunk_filter: Option<Vec<u32>>,
        retain_matching_chunks: bool,
    ) -> Result<Self, FormatError> {
        let chunk_count = opened.toc.chunks.len();
        let candidates = match candidate_chunk_filter {
            Some(mut ids) => {
                if ids.iter().any(|&cid| cid as usize >= chunk_count) {
                    return Err(FormatError::Corrupt {
                        reason: "chunk_id out of bounds",
                    });
                }
                ids.sort_unstable();
                ids.dedup();
                ids
            }
            None => (0..chunk_count as u32).collect(),
        };
        let probes = extract_needle_trigram_probes(&needle, case_insensitive);
        let decoded_dict = cached_dict.or_else(|| opened.toc.dict_cache.get().cloned());
        let mut machine = Self {
            opened: opened.clone(),
            is_remote,
            needle,
            case_insensitive,
            retain_matching_chunks,
            candidates,
            probes,
            decoded_dict,
            state: PackSearchState::Failed,
        };
        machine.start()?;
        Ok(machine)
    }

    /// Returns the next step: the wire ranges to read, or the search output.
    pub fn poll(&mut self) -> Result<PackSearchStep, FormatError> {
        match &self.state {
            PackSearchState::NeedTrigram { wave }
            | PackSearchState::NeedPostings { wave, .. }
            | PackSearchState::NeedFrames { wave, .. } => {
                Ok(PackSearchStep::NeedRanges(wave.wire.clone()))
            }
            PackSearchState::Ready(_) => {
                match std::mem::replace(&mut self.state, PackSearchState::Finished) {
                    PackSearchState::Ready(output) => Ok(PackSearchStep::Done(output)),
                    // Unreachable: the match above only enters this arm in `Ready`.
                    _ => Err(FormatError::Corrupt {
                        reason: "search machine polled after completion",
                    }),
                }
            }
            PackSearchState::Finished | PackSearchState::Failed => Err(FormatError::Corrupt {
                reason: "search machine polled after completion",
            }),
        }
    }

    /// Feeds the buffers of the ranges last returned by [`poll`](Self::poll), in the same order.
    pub fn feed(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError> {
        match std::mem::replace(&mut self.state, PackSearchState::Failed) {
            PackSearchState::NeedTrigram { wave } => {
                let section =
                    wave.complete(bufs)?
                        .into_iter()
                        .next()
                        .ok_or(FormatError::Corrupt {
                            reason: "pack fetch returned wrong range count",
                        })?;
                self.install_trigram_then_continue(&section)
            }
            PackSearchState::NeedPostings {
                wave,
                plan,
                bucket_ids,
                exact,
                disjunctive,
            } => {
                let fetched = wave.complete(bufs)?;
                self.finish_posting(plan, &bucket_ids, &exact, &disjunctive, fetched)
            }
            PackSearchState::NeedFrames {
                wave,
                frame_groups,
                has_trailing_dict,
            } => {
                let fetched = wave.complete(bufs)?;
                self.finish_frames(&frame_groups, has_trailing_dict, fetched)
            }
            other => {
                let reason = "search machine fed when not awaiting input";
                self.state = other;
                Err(FormatError::Corrupt { reason })
            }
        }
    }

    /// Chooses the first wave: none when the answer is known, else the trigram section.
    fn start(&mut self) -> Result<(), FormatError> {
        if self.candidates.is_empty() {
            return self.finish_empty();
        }
        if self.needle.is_empty() {
            if self.retain_matching_chunks {
                return self.enter_frames();
            }
            let matching = std::mem::take(&mut self.candidates);
            return self.finish_with(matching, HashMap::new());
        }
        if self.probes.is_empty() || self.opened.toc.postscript.trigram_len == 0 {
            return self.enter_frames();
        }
        self.enter_trigram()
    }

    fn enter_trigram(&mut self) -> Result<(), FormatError> {
        let Some(range) = plan_trigram_range_for_toc(
            &self.opened.toc,
            self.opened.data_end,
            self.opened.file_len,
            self.opened.inline_trigram.as_deref(),
        )?
        else {
            install_trigram_section_for_toc(
                &self.opened.toc,
                self.opened.inline_trigram.as_deref(),
                None,
            )?;
            return self.after_trigram();
        };
        let wave = TailResolvedWave::new(
            vec![range],
            self.is_remote,
            self.opened.file_len,
            self.opened.retained_tail.as_ref(),
            PackCoalesceMode::Scan,
        )?;
        if wave.wire.is_empty() {
            let section =
                wave.complete(Vec::new())?
                    .into_iter()
                    .next()
                    .ok_or(FormatError::Corrupt {
                        reason: "pack trigram range missing",
                    })?;
            return self.install_trigram_then_continue(&section);
        }
        self.state = PackSearchState::NeedTrigram { wave };
        Ok(())
    }

    fn install_trigram_then_continue(&mut self, section: &[u8]) -> Result<(), FormatError> {
        install_trigram_section_for_toc(
            &self.opened.toc,
            self.opened.inline_trigram.as_deref(),
            Some(section),
        )?;
        self.after_trigram()
    }

    /// Applies the `TS03` bloom and picks the `PB02` buckets for the probes.
    fn after_trigram(&mut self) -> Result<(), FormatError> {
        let toc = Arc::clone(&self.opened.toc);
        let ts = toc.trigram_cache.get().ok_or(FormatError::Corrupt {
            reason: "pack trigram section not installed",
        })?;
        if pack_bloom_rejects_probes(ts, &self.probes) {
            return self.finish_empty();
        }
        let Some(meta) = ts.posting_meta.as_ref() else {
            return self.enter_frames();
        };
        let max_probes = if self.is_remote {
            MAX_REMOTE_POSTING_PROBES
        } else {
            MAX_LOCAL_POSTING_PROBES
        };
        let (exact, disjunctive) = select_probe_subset(&self.probes, max_probes);
        let bucket_ids = posting_bucket_ids_for_probes(meta, &exact, &disjunctive);
        if bucket_ids.is_empty() {
            return self.apply_intersection(ts, meta, &PostingIntersection::All);
        }
        let plan = plan_posting_bucket_ranges_for_toc(&toc, ts, &bucket_ids)?;
        if plan.missing.is_empty() {
            return self.finish_posting(plan, &bucket_ids, &exact, &disjunctive, Vec::new());
        }
        if let Some(inline) = self.opened.inline_posting.as_ref() {
            let mut slices = Vec::with_capacity(plan.missing.len());
            for m in &plan.missing {
                let (s, e) = (m.rel.start as usize, m.rel.end as usize);
                if inline.get(s..e).is_none() {
                    return Err(FormatError::Corrupt {
                        reason: "inline posting bucket out of bounds",
                    });
                }
                slices.push(inline.slice(s..e));
            }
            return self.finish_posting(plan, &bucket_ids, &exact, &disjunctive, slices);
        }
        let ranges: Vec<Range<u64>> = plan.missing.iter().map(|m| m.range.clone()).collect();
        let wave = TailResolvedWave::new(
            ranges,
            self.is_remote,
            self.opened.file_len,
            self.opened.retained_tail.as_ref(),
            PackCoalesceMode::Scan,
        )?;
        if wave.wire.is_empty() {
            let fetched = wave.complete(Vec::new())?;
            return self.finish_posting(plan, &bucket_ids, &exact, &disjunctive, fetched);
        }
        self.state = PackSearchState::NeedPostings {
            wave,
            plan,
            bucket_ids,
            exact,
            disjunctive,
        };
        Ok(())
    }

    /// Installs the fetched buckets, intersects the probes and filters the candidates.
    fn finish_posting(
        &mut self,
        plan: PostingBucketPlan,
        bucket_ids: &[u16],
        exact: &[u32],
        disjunctive: &[TrigramAlt],
        fetched: Vec<Bytes>,
    ) -> Result<(), FormatError> {
        let toc = Arc::clone(&self.opened.toc);
        let ts = toc.trigram_cache.get().ok_or(FormatError::Corrupt {
            reason: "pack trigram section not installed",
        })?;
        let Some(meta) = ts.posting_meta.as_ref() else {
            return Err(FormatError::Corrupt {
                reason: "posting index missing from pack",
            });
        };
        let buckets = install_posting_buckets_for_toc(&toc, plan, fetched)?;
        let intersection =
            intersect_from_bucket_slice(&toc, meta, bucket_ids, &buckets, exact, disjunctive)?;
        self.apply_intersection(ts, meta, &intersection)
    }

    fn apply_intersection(
        &mut self,
        ts: &TrigramSectionData,
        meta: &PostingIndexMeta,
        intersection: &PostingIntersection,
    ) -> Result<(), FormatError> {
        if matches!(intersection, PostingIntersection::All) {
            return self.enter_frames();
        }
        if matches!(intersection, PostingIntersection::Empty) && ts.unindexed_frames.is_empty() {
            return self.finish_empty();
        }
        self.candidates = filter_chunk_ids_with_intersection(
            &self.opened.toc,
            ts,
            meta,
            &self.candidates,
            intersection,
        )?;
        if self.candidates.is_empty() {
            return self.finish_empty();
        }
        self.enter_frames()
    }

    /// Plans the frames (and dictionary) of the surviving candidates.
    fn enter_frames(&mut self) -> Result<(), FormatError> {
        if self.candidates.is_empty() {
            return self.finish_empty();
        }
        let toc = Arc::clone(&self.opened.toc);
        if self.retain_matching_chunks {
            check_chunks_budget_with_toc(&toc, &self.candidates, &mut 0, &mut 0)?;
        }
        let inline_dict = if self.decoded_dict.is_some() {
            None
        } else {
            self.opened.inline_dict_framed.as_deref()
        };
        let (frame_groups, mut ranges, prepared_dict, mut has_trailing_dict) =
            prepare_frame_chunk_groups_for_toc(
                &toc,
                self.opened.data_end,
                self.opened.file_len,
                inline_dict,
                &self.candidates,
            )?;
        if self.decoded_dict.is_some() {
            if has_trailing_dict {
                ranges.pop();
                has_trailing_dict = false;
            }
        } else {
            self.decoded_dict = prepared_dict;
        }
        let wave = TailResolvedWave::new(
            ranges,
            self.is_remote,
            self.opened.file_len,
            self.opened.retained_tail.as_ref(),
            PackCoalesceMode::Scan,
        )?;
        if wave.wire.is_empty() {
            let fetched = wave.complete(Vec::new())?;
            return self.finish_frames(&frame_groups, has_trailing_dict, fetched);
        }
        self.state = PackSearchState::NeedFrames {
            wave,
            frame_groups,
            has_trailing_dict,
        };
        Ok(())
    }

    /// Scans the frames of the surviving candidates, keeping the matches (and their bytes when retained).
    fn finish_frames(
        &mut self,
        frame_groups: &[(u32, Vec<u32>)],
        has_trailing_dict: bool,
        fetched: Vec<Bytes>,
    ) -> Result<(), FormatError> {
        let toc = Arc::clone(&self.opened.toc);
        let frames = split_trailing_dict(&toc, fetched, has_trailing_dict, &mut self.decoded_dict)?;
        if frames.len() != frame_groups.len() {
            return Err(FormatError::Corrupt {
                reason: "pack search frame count mismatch",
            });
        }
        let mut dict_decomp = PackFrameDecompressor::new();
        let mut matching = Vec::new();
        let mut retained = HashMap::new();
        if self.retain_matching_chunks {
            let mut matcher = NeedleMatcher::new(&self.needle, self.case_insensitive);
            for ((fid, cids), raw) in frame_groups.iter().zip(&frames) {
                for (cid, bytes) in decompress_frame_chunks_as_bytes_with_toc(
                    &toc,
                    *fid,
                    raw,
                    cids,
                    self.decoded_dict.as_deref(),
                    &mut dict_decomp,
                )? {
                    if matcher.matches(&bytes) {
                        matching.push(cid);
                        retained.insert(cid, bytes);
                    }
                }
            }
        } else {
            let mut scan = (
                NeedleMatcher::new(&self.needle, self.case_insensitive),
                Vec::new(),
            );
            let scan_frame = |state: &mut (NeedleMatcher, Vec<u32>),
                              _fid: u32,
                              decoded: &[u8],
                              cids: &[u32]|
             -> Result<Option<()>, FormatError> {
                let chunks = frame_chunk_spans(&toc, cids, decoded.len())?;
                state.0.scan_frame_chunks(decoded, &chunks, &mut state.1);
                Ok(None)
            };
            for ((fid, cids), raw) in frame_groups.iter().zip(&frames) {
                decompress_and_run_frame_with_toc(
                    &toc,
                    *fid,
                    raw,
                    cids,
                    self.decoded_dict.as_deref(),
                    &mut dict_decomp,
                    &mut scan,
                    &scan_frame,
                )?;
            }
            matching = scan.1;
        }
        matching.sort_unstable();
        self.finish_with(matching, retained)
    }

    fn finish_with(
        &mut self,
        matching_chunks: Vec<u32>,
        retained_chunks: HashMap<u32, Bytes>,
    ) -> Result<(), FormatError> {
        self.state = PackSearchState::Ready(PackSearchOutput {
            matching_chunks,
            retained_chunks,
            decoded_dict: self.decoded_dict.clone(),
        });
        Ok(())
    }

    fn finish_empty(&mut self) -> Result<(), FormatError> {
        self.finish_with(Vec::new(), HashMap::new())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<OpenedCetraMeta>();
    assert_send::<OpenStep>();
    assert_send::<OpenMachine>();
    assert_send::<OpenedPackToc>();
    assert_send::<PackOpenStep>();
    assert_send::<PackOpenMachine>();
    assert_send::<PackFetchStep>();
    assert_send::<PackFetchMachine>();
    assert_send::<PackSearchOutput>();
    assert_send::<PackSearchStep>();
    assert_send::<PackSearchMachine>();
};

#[cfg(test)]
pub(crate) mod tests {
    #[cfg(feature = "write")]
    use std::io::Cursor;
    #[cfg(feature = "write")]
    use std::ops::Range;
    #[cfg(feature = "write")]
    use std::sync::Arc;

    #[cfg(feature = "write")]
    use bytes::Bytes;

    #[cfg(feature = "write")]
    use super::{OpenMachine, OpenStep, OpenedCetraMeta, PackCoalesceMode};
    #[cfg(feature = "write")]
    use crate::FormatError;
    #[cfg(feature = "write")]
    use crate::column::{DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer};
    #[cfg(feature = "write")]
    use crate::format::{DEFAULT_TAIL_HINT, POSTSCRIPT_LEN};
    #[cfg(feature = "write")]
    use crate::io::{RangeReader, SliceReader};
    #[cfg(feature = "write")]
    use crate::reader::CetraFileMeta;
    #[cfg(feature = "write")]
    use crate::types::{FormatField, FormatSchema, PhysicalType};

    /// Writes a small `.cetra` file with no packs (rows of `id` and a padded `input`).
    #[cfg(feature = "write")]
    pub(crate) fn small_cetra_bytes() -> Vec<u8> {
        let schema = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new("input", PhysicalType::Utf8, true),
            ])
            .unwrap(),
        );
        let n = 4usize;
        let pad = "x".repeat(350);
        let inputs: Vec<String> = (0..n).map(|i| format!("{pad}_{i}")).collect();
        let refs: Vec<&str> = inputs.iter().map(String::as_str).collect();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                        .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(refs).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n,
        )
        .unwrap();
        let opts = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        let mut bytes = Vec::new();
        let mut w = crate::writer::CetraWriter::new(
            Cursor::new(&mut bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
        bytes
    }

    /// Drives an [`OpenMachine`] over `reader`, returning every range it asked for and the result.
    #[cfg(feature = "write")]
    fn drive(reader: &SliceReader, tail_hint: Option<u32>) -> (Vec<Range<u64>>, OpenedCetraMeta) {
        let mut machine = OpenMachine::new(reader.file_len(), tail_hint).unwrap();
        let mut ranges = Vec::new();
        loop {
            match machine.poll().unwrap() {
                OpenStep::NeedRange(range) => {
                    ranges.push(range.clone());
                    machine.feed(reader.read_range(range).unwrap()).unwrap();
                }
                OpenStep::Done(opened) => return (ranges, *opened),
            }
        }
    }

    #[cfg(feature = "write")]
    fn assert_same_meta(a: &CetraFileMeta, b: &CetraFileMeta) {
        assert_eq!(a.file_len, b.file_len);
        assert_eq!(a.postscript, b.postscript);
        assert_eq!(a.schema_meta, b.schema_meta);
        assert_eq!(format!("{:?}", a.col_dir), format!("{:?}", b.col_dir));
        assert_eq!(format!("{:?}", a.rg_dir), format!("{:?}", b.rg_dir));
        assert_eq!(format!("{:?}", a.block_dir), format!("{:?}", b.block_dir));
        assert_eq!(a.hot_bloom_bytes, b.hot_bloom_bytes);
        assert_eq!(a.hot_dict_bytes, b.hot_dict_bytes);
        assert_eq!(format!("{:?}", a.lazy_dir), format!("{:?}", b.lazy_dir));
        assert_eq!(a.hot_tail_start, b.hot_tail_start);
        assert_eq!(a.phys_col_types, b.phys_col_types);
    }

    #[cfg(feature = "write")]
    #[test]
    fn open_machine_1_get_and_2_get_fallback_match_cetra_reader() {
        let bytes = small_cetra_bytes();
        let file_len = bytes.len() as u64;
        let reader = SliceReader::new(bytes);

        // Default hint: one range, the whole small file.
        let (ranges, default_open) = drive(&reader, None);
        assert_eq!(ranges.len(), 1);
        assert_eq!(
            ranges[0],
            file_len.saturating_sub(u64::from(DEFAULT_TAIL_HINT))..file_len
        );

        // Hint smaller than the hot tail: a second range fetches the body.
        let (small_ranges, small_open) = drive(&reader, Some(POSTSCRIPT_LEN as u32));
        assert_eq!(small_ranges.len(), 2);
        let hot_tail_start = default_open.meta.hot_tail_start;
        assert_eq!(
            small_ranges[1],
            hot_tail_start..file_len - POSTSCRIPT_LEN as u64
        );
        assert_same_meta(&default_open.meta, &small_open.meta);
        assert_eq!(
            default_open.tail_start,
            file_len.saturating_sub(u64::from(DEFAULT_TAIL_HINT))
        );

        // The public `read_from` (driver over the same machine) agrees with both.
        let direct = CetraFileMeta::read_from(&reader, None).unwrap();
        assert_same_meta(&default_open.meta, &direct);
    }

    #[cfg(feature = "write")]
    #[test]
    fn open_machine_two_get_fetches_only_missing_prefix_without_overlap() {
        let bytes = small_cetra_bytes();
        let file_len = bytes.len() as u64;
        let reader = SliceReader::new(bytes.clone());

        let (ranges_1get, open_1get) = drive(&reader, None);
        assert_eq!(ranges_1get.len(), 1);
        let hot_tail_len = open_1get.meta.postscript.hot_tail_len;
        let hot_tail_start = open_1get.meta.hot_tail_start;
        assert!(
            hot_tail_len as usize > POSTSCRIPT_LEN + 64,
            "expected hot_tail_len > POSTSCRIPT_LEN + 64, got {hot_tail_len}"
        );

        let hint = POSTSCRIPT_LEN as u32 + 32;
        let tail_start = file_len - u64::from(hint);
        let (ranges_2get, open_2get) = drive(&reader, Some(hint));
        assert_eq!(ranges_2get.len(), 2);
        assert_eq!(ranges_2get[0], tail_start..file_len);
        assert_eq!(ranges_2get[1], hot_tail_start..tail_start);
        assert_eq!(ranges_2get[1].end, ranges_2get[0].start);
        let total_read: u64 = ranges_2get.iter().map(|r| r.end - r.start).sum();
        assert_eq!(total_read, u64::from(hot_tail_len));
        assert_same_meta(&open_1get.meta, &open_2get.meta);

        // Error path: 1 byte short on Wave 2.
        let mut m = OpenMachine::new(file_len, Some(hint)).unwrap();
        let w1 = match m.poll().unwrap() {
            OpenStep::NeedRange(r) => r,
            OpenStep::Done(_) => panic!("expected wave 1"),
        };
        m.feed(reader.read_range(w1).unwrap()).unwrap();
        let w2 = match m.poll().unwrap() {
            OpenStep::NeedRange(r) => r,
            OpenStep::Done(_) => panic!("expected wave 2"),
        };
        let w2_bytes = reader.read_range(w2).unwrap();
        let err = m.feed(w2_bytes.slice(..w2_bytes.len() - 1)).unwrap_err();
        assert!(matches!(
            err,
            FormatError::Corrupt {
                reason: "short follow-up read on hot tail body"
            }
        ));

        // Error path: flipping a byte in the cached Hot Tail suffix triggers ChecksumMismatch.
        let mut corrupt = bytes;
        corrupt[tail_start as usize + 1] ^= 0xFF;
        let corrupt_reader = SliceReader::new(corrupt);
        let mut m = OpenMachine::new(file_len, Some(hint)).unwrap();
        let w1 = match m.poll().unwrap() {
            OpenStep::NeedRange(r) => r,
            OpenStep::Done(_) => panic!("expected wave 1"),
        };
        m.feed(corrupt_reader.read_range(w1).unwrap()).unwrap();
        let w2 = match m.poll().unwrap() {
            OpenStep::NeedRange(r) => r,
            OpenStep::Done(_) => panic!("expected wave 2"),
        };
        let err = m.feed(corrupt_reader.read_range(w2).unwrap()).unwrap_err();
        assert!(matches!(
            err,
            FormatError::ChecksumMismatch {
                context: "hot tail"
            }
        ));
    }

    #[cfg(feature = "write")]
    #[test]
    fn open_machine_errors_and_state_transitions() {
        let bytes = small_cetra_bytes();
        let file_len = bytes.len() as u64;
        let reader = SliceReader::new(bytes.clone());

        // poll is idempotent while a range is pending.
        let mut m = OpenMachine::new(file_len, None).unwrap();
        let first = match m.poll().unwrap() {
            OpenStep::NeedRange(r) => r,
            OpenStep::Done(_) => panic!("expected a range"),
        };
        match m.poll().unwrap() {
            OpenStep::NeedRange(r) => assert_eq!(r, first),
            OpenStep::Done(_) => panic!("expected the same range"),
        }

        // A short tail is rejected with today's reason.
        let mut m = OpenMachine::new(file_len, None).unwrap();
        let short_tail = reader.read_range(first).unwrap();
        let err = m
            .feed(short_tail.slice(..short_tail.len() - 1))
            .unwrap_err();
        assert!(matches!(
            err,
            FormatError::Corrupt {
                reason: "short read on cetra postscript"
            }
        ));
        // A failed feed leaves the machine failed: poll and feed both return Corrupt.
        assert!(matches!(m.poll(), Err(FormatError::Corrupt { .. })));
        assert!(matches!(
            m.feed(Bytes::new()),
            Err(FormatError::Corrupt { .. })
        ));

        // A short body is rejected with today's reason.
        let mut m = OpenMachine::new(file_len, Some(POSTSCRIPT_LEN as u32)).unwrap();
        let tail = reader
            .read_range(match m.poll().unwrap() {
                OpenStep::NeedRange(r) => r,
                OpenStep::Done(_) => panic!("expected a range"),
            })
            .unwrap();
        m.feed(tail).unwrap();
        let body_range = match m.poll().unwrap() {
            OpenStep::NeedRange(r) => r,
            OpenStep::Done(_) => panic!("expected a body range"),
        };
        let body = reader.read_range(body_range).unwrap();
        let err = m.feed(body.slice(..body.len() - 1)).unwrap_err();
        assert!(matches!(
            err,
            FormatError::Corrupt {
                reason: "short follow-up read on hot tail body"
            }
        ));

        // A flipped hot-tail byte is a checksum mismatch.
        let meta = CetraFileMeta::read_from(&reader, None).unwrap();
        let mut corrupt = bytes;
        let flip = (meta.hot_tail_start + 1) as usize;
        corrupt[flip] ^= 0xFF;
        let corrupt_reader = SliceReader::new(corrupt);
        let mut m = OpenMachine::new(file_len, None).unwrap();
        let range = match m.poll().unwrap() {
            OpenStep::NeedRange(r) => r,
            OpenStep::Done(_) => panic!("expected a range"),
        };
        let err = m
            .feed(corrupt_reader.read_range(range).unwrap())
            .unwrap_err();
        assert!(matches!(err, FormatError::ChecksumMismatch { .. }));

        // poll and feed after completion return Corrupt.
        let mut m = OpenMachine::new(file_len, None).unwrap();
        let range = match m.poll().unwrap() {
            OpenStep::NeedRange(r) => r,
            OpenStep::Done(_) => panic!("expected a range"),
        };
        m.feed(reader.read_range(range).unwrap()).unwrap();
        assert!(matches!(
            m.feed(Bytes::new()),
            Err(FormatError::Corrupt { .. })
        ));
        let OpenStep::Done(_) = m.poll().unwrap() else {
            panic!("expected Done");
        };
        assert!(matches!(m.poll(), Err(FormatError::Corrupt { .. })));
        assert!(matches!(
            m.feed(Bytes::new()),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[cfg(feature = "write")]
    use std::collections::HashMap;

    #[cfg(feature = "write")]
    use super::{
        OpenedPackToc, PackFetchMachine, PackFetchStep, PackOpenMachine, PackOpenStep,
        PackSearchMachine, PackSearchOutput, PackSearchStep, TailResolvedWave,
    };
    #[cfg(feature = "write")]
    use crate::format::{PACK_FLAG_HAS_DICT, PACK_FRAME_HEADER_LEN};
    #[cfg(feature = "write")]
    use crate::io::{SimulatedS3Config, SimulatedS3Reader};
    #[cfg(feature = "write")]
    use crate::payload::pack::check_chunks_budget_with_toc;
    #[cfg(feature = "write")]
    use crate::payload::pack::{ChunkPackBuilder, ChunkPackReader, PackWriteOptions};
    #[cfg(feature = "write")]
    use crate::payload::search::search_pack_chunks;

    /// Builds a `.ctpk` pack of 40 distinct chunks (`payloads[cid]` is each chunk's bytes).
    #[cfg(feature = "write")]
    fn pack_fixture() -> (Vec<u8>, Vec<Vec<u8>>) {
        let opts = PackWriteOptions {
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            ..PackWriteOptions::default()
        };
        let mut builder = ChunkPackBuilder::new([0x5au8; 16], opts);
        let mut payloads: Vec<Vec<u8>> = Vec::new();
        for i in 0..40u32 {
            let body = format!(
                "{{\"row\":{i},\"text\":\"{}NEEDLE_{i:03}_TOKEN{}\"}}",
                "lorem ipsum dolor sit amet ".repeat(30),
                "x".repeat(i as usize)
            );
            let cid = builder.intern_chunk(body.as_bytes()).unwrap();
            assert_eq!(cid as usize, payloads.len());
            payloads.push(body.into_bytes());
        }
        let mut bytes = Vec::new();
        builder.finish(&mut bytes).unwrap();
        (bytes, payloads)
    }

    /// Builds a Zstd pack large enough (over 2 MiB of chunk data) to train a decoder dictionary.
    #[cfg(feature = "write")]
    fn pack_fixture_with_dict() -> (Vec<u8>, Vec<Vec<u8>>) {
        let opts = PackWriteOptions {
            codec: crate::format::Codec::Zstd,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            ..PackWriteOptions::default()
        };
        let mut builder = ChunkPackBuilder::new_with_dict([0x6bu8; 16], opts);
        let mut payloads: Vec<Vec<u8>> = Vec::new();
        for i in 0..2600u32 {
            let body = format!(
                "{{\"row\":{i},\"model\":\"gpt-trace\",\"text\":\"{}NEEDLE_{i:05}_TOKEN{}\"}}",
                "lorem ipsum dolor sit amet consectetur ".repeat(24),
                "y".repeat((i % 7) as usize)
            );
            let cid = builder.intern_chunk(body.as_bytes()).unwrap();
            assert_eq!(cid as usize, payloads.len());
            payloads.push(body.into_bytes());
        }
        let mut bytes = Vec::new();
        builder.finish(&mut bytes).unwrap();
        (bytes, payloads)
    }

    /// Opens `reader` with [`PackOpenMachine`] and the given tail hint, feeding every range it asks for.
    #[cfg(feature = "write")]
    fn drive_open_hint(
        reader: &dyn RangeReader,
        is_remote: bool,
        hint: Option<u32>,
    ) -> OpenedPackToc {
        let mut m = PackOpenMachine::new(reader.file_len(), is_remote, hint).unwrap();
        loop {
            match m.poll().unwrap() {
                PackOpenStep::NeedRange(range) => {
                    m.feed(reader.read_range(range).unwrap()).unwrap();
                }
                PackOpenStep::Done(opened) => return opened,
            }
        }
    }

    #[cfg(feature = "write")]
    fn drive_open(reader: &dyn RangeReader, is_remote: bool) -> OpenedPackToc {
        drive_open_hint(reader, is_remote, None)
    }

    /// Tail hint that makes the retained tail start at `tail_start`.
    #[cfg(feature = "write")]
    fn hint_from(file_len: u64, tail_start: u64) -> Option<u32> {
        Some((file_len - tail_start) as u32)
    }

    /// Simulated remote reader over `bytes` (its `is_remote()` is `true`).
    #[cfg(feature = "write")]
    fn remote_reader(bytes: &[u8]) -> SimulatedS3Reader {
        SimulatedS3Reader::new(
            Arc::new(SliceReader::new(bytes.to_vec())),
            SimulatedS3Config::default(),
        )
        .with_remote_hint(true)
    }

    /// End offset of a frame's `PF` bytes.
    #[cfg(feature = "write")]
    fn frame_end(f: &crate::format::FrameEntry) -> u64 {
        f.offset + PACK_FRAME_HEADER_LEN as u64 + u64::from(f.stored_len)
    }

    /// Runs a [`PackFetchMachine`] to completion over `reader`, returning the chunks and each wave's wire ranges.
    #[cfg(feature = "write")]
    fn drive_fetch(
        opened: &OpenedPackToc,
        reader: &dyn RangeReader,
        is_remote: bool,
        chunk_ids: &[u32],
    ) -> (HashMap<u32, Bytes>, Vec<Vec<Range<u64>>>) {
        let mut m = PackFetchMachine::new(opened, None, is_remote, chunk_ids).unwrap();
        let mut waves = Vec::new();
        loop {
            match m.poll().unwrap() {
                PackFetchStep::NeedRanges(ranges) => {
                    assert!(
                        matches!(m.poll(), Ok(PackFetchStep::NeedRanges(r)) if r == ranges),
                        "poll must be idempotent while awaiting feed"
                    );
                    let bufs = ranges
                        .iter()
                        .map(|r| reader.read_range(r.clone()).unwrap())
                        .collect();
                    waves.push(ranges);
                    m.feed(bufs).unwrap();
                }
                PackFetchStep::Done(chunks) => {
                    assert!(matches!(m.poll(), Err(FormatError::Corrupt { .. })));
                    return (chunks, waves);
                }
            }
        }
    }

    /// Runs a [`PackSearchMachine`] to completion over `reader`, returning the output and each wave's wire ranges.
    #[cfg(feature = "write")]
    fn drive_search(
        mut m: PackSearchMachine,
        reader: &dyn RangeReader,
    ) -> (PackSearchOutput, Vec<Vec<Range<u64>>>) {
        let mut waves = Vec::new();
        loop {
            match m.poll().unwrap() {
                PackSearchStep::NeedRanges(ranges) => {
                    assert!(
                        matches!(m.poll(), Ok(PackSearchStep::NeedRanges(r)) if r == ranges),
                        "poll must be idempotent while awaiting feed"
                    );
                    let bufs = ranges
                        .iter()
                        .map(|r| reader.read_range(r.clone()).unwrap())
                        .collect();
                    waves.push(ranges);
                    m.feed(bufs).unwrap();
                }
                PackSearchStep::Done(output) => return (output, waves),
            }
        }
    }

    #[cfg(feature = "write")]
    #[test]
    fn pack_fetch_machine_matches_chunk_pack_reader_local_remote_and_tail_straddle() {
        let (bytes, payloads) = pack_fixture();
        let file_len = bytes.len() as u64;
        let all_ids: Vec<u32> = (0..payloads.len() as u32).collect();
        let reference = ChunkPackReader::open(Arc::new(SliceReader::new(bytes.clone()))).unwrap();
        let check = |got: &HashMap<u32, Bytes>, ids: &[u32]| {
            let expected = reference.read_chunks(ids).unwrap();
            assert_eq!(got.len(), expected.len());
            for cid in ids {
                assert_eq!(got[cid].as_ref(), expected[cid].as_slice());
                assert_eq!(got[cid].as_ref(), payloads[*cid as usize].as_slice());
            }
        };

        // Local: every frame is read in one wave.
        let local = SliceReader::new(bytes.clone());
        let opened_local = drive_open(&local, false);
        assert!(opened_local.retained_tail.is_none());
        let reversed: Vec<u32> = all_ids.iter().rev().copied().collect();
        for ids in [
            Vec::new(),
            vec![5],
            vec![0, 17, 39],
            all_ids.clone(),
            reversed,
        ] {
            let (got, waves) = drive_fetch(&opened_local, &local, false, &ids);
            assert!(waves.len() <= 1, "local fetch used {} waves", waves.len());
            check(&got, &ids);
        }

        // Remote, whole pack in the retained tail: no wire wave at all.
        let remote = remote_reader(&bytes);
        let opened_remote = drive_open(&remote, true);
        assert!(opened_remote.retained_tail.is_some());
        let (got, waves) = drive_fetch(&opened_remote, &remote, true, &all_ids);
        assert!(waves.is_empty());
        check(&got, &all_ids);

        // Case 1: frames lie outside the retained tail (tail starts at the end of the last frame).
        let last_frame_end = opened_local.toc.frames.iter().map(frame_end).max().unwrap();
        let opened_out = drive_open_hint(&remote, true, hint_from(file_len, last_frame_end));
        assert_eq!(
            opened_out.retained_tail.as_ref().map(|(s, _)| *s),
            Some(last_frame_end)
        );
        let (got, waves) = drive_fetch(&opened_out, &remote, true, &all_ids);
        assert_eq!(
            waves.len(),
            1,
            "frames outside the tail take exactly one wave"
        );
        assert!(waves[0].iter().all(|r| r.end <= last_frame_end));
        check(&got, &all_ids);

        // Case 2: the tail starts inside frame 1, and the coalesced span of frames 1..=2 straddles it.
        let frames = &opened_local.toc.frames;
        let (f1, f2) = (&frames[1], &frames[2]);
        let tail_start = f1.offset + 100;
        assert!(tail_start < frame_end(f1));
        let opened_straddle = drive_open_hint(&remote, true, hint_from(file_len, tail_start));
        let ids_12: Vec<u32> = opened_local
            .toc
            .chunks
            .iter()
            .enumerate()
            .filter(|(_, c)| c.frame_id == 1 || c.frame_id == 2)
            .map(|(cid, _)| cid as u32)
            .collect();
        let (got, waves) = drive_fetch(&opened_straddle, &remote, true, &ids_12);
        assert_eq!(waves, vec![vec![f1.offset..tail_start]]);
        check(&got, &ids_12);
        assert!(frame_end(f2) > tail_start);

        // Misuse: poll is idempotent while awaiting input.
        let mut m = PackFetchMachine::new(&opened_out, None, true, &all_ids).unwrap();
        let first = match m.poll().unwrap() {
            PackFetchStep::NeedRanges(r) => r,
            PackFetchStep::Done(_) => panic!("expected a wire wave"),
        };
        let again = match m.poll().unwrap() {
            PackFetchStep::NeedRanges(r) => r,
            PackFetchStep::Done(_) => panic!("expected a wire wave"),
        };
        assert_eq!(first, again);

        // Misuse: a wrong buffer count is Corrupt, and the machine stays Failed.
        let mut m = PackFetchMachine::new(&opened_out, None, true, &all_ids).unwrap();
        assert!(matches!(m.poll().unwrap(), PackFetchStep::NeedRanges(_)));
        assert!(matches!(
            m.feed(Vec::new()),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(m.poll(), Err(FormatError::Corrupt { .. })));

        // Misuse: a wrong buffer length is Corrupt, and the machine stays Failed.
        let mut m = PackFetchMachine::new(&opened_out, None, true, &all_ids).unwrap();
        assert!(matches!(m.poll().unwrap(), PackFetchStep::NeedRanges(_)));
        assert!(matches!(
            m.feed(vec![Bytes::from_static(b"short")]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(m.poll(), Err(FormatError::Corrupt { .. })));

        // Misuse: feeding a machine that is not awaiting input is Corrupt, and does not disturb it.
        let mut m = PackFetchMachine::new(&opened_remote, None, true, &all_ids).unwrap();
        assert!(matches!(
            m.feed(Vec::new()),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(m.poll().unwrap(), PackFetchStep::Done(_)));

        // Budget: a chunk whose decoded length exceeds MAX_BATCH_DECODED_BYTES is rejected before any I/O.
        let mut toc = (*opened_local.toc).clone();
        toc.chunks[0].raw_len = u32::MAX;
        let mut huge = opened_local.clone();
        huge.toc = Arc::new(toc);
        assert!(matches!(
            PackFetchMachine::new(&huge, None, false, &[0]),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // Privacy: Debug never shows payload bytes.
        let machine = PackFetchMachine::new(&opened_remote, None, true, &all_ids).unwrap();
        assert!(!format!("{machine:?}").contains("lorem"));
        let step = PackFetchStep::Done(HashMap::from([(0, Bytes::from_static(b"lorem"))]));
        assert!(!format!("{step:?}").contains("lorem"));
        // Unknown chunk ids are rejected before any I/O.
        assert!(PackFetchMachine::new(&opened_local, None, false, &[999]).is_err());

        // Straddling tail: a range that starts before the retained tail is read as its prefix only,
        // and the stitched bytes equal the file's bytes.
        let file: Vec<u8> = (0..200u8).collect();
        let retained = (100u64, Bytes::from(file[100..200].to_vec()));
        #[allow(clippy::single_range_in_vec_init)]
        let wave = TailResolvedWave::new(
            vec![90..150],
            true,
            200,
            Some(&retained),
            PackCoalesceMode::Scan,
        )
        .unwrap();
        assert_eq!(wave.wire, vec![90..100]);
        let out = wave
            .complete(vec![Bytes::from(file[90..100].to_vec())])
            .unwrap();
        assert_eq!(out[0].as_ref(), &file[90..150]);
        #[allow(clippy::single_range_in_vec_init)]
        let wave = TailResolvedWave::new(
            vec![120..180],
            true,
            200,
            Some(&retained),
            PackCoalesceMode::Scan,
        )
        .unwrap();
        assert!(wave.wire.is_empty());
        assert_eq!(
            wave.complete(Vec::new()).unwrap()[0].as_ref(),
            &file[120..180]
        );
    }

    #[cfg(feature = "write")]
    #[test]
    fn pack_fetch_machine_trained_dict_and_empty_chunk_ids() {
        let (bytes, payloads) = pack_fixture_with_dict();
        let file_len = bytes.len() as u64;
        let all_ids: Vec<u32> = (0..payloads.len() as u32).collect();
        let local = SliceReader::new(bytes.clone());
        let opened_local = drive_open(&local, false);
        let ps = &opened_local.toc.postscript;
        assert!(
            ps.flags & PACK_FLAG_HAS_DICT != 0,
            "fixture has no dictionary"
        );
        assert!(ps.dict_len > 0, "fixture dictionary is empty");
        let dict_range = ps.dict_off..ps.dict_off + u64::from(ps.dict_len);
        assert!(
            opened_local
                .toc
                .frames
                .iter()
                .any(|f| f.flags & crate::format::PACK_FRAME_FLAG_USES_DICT != 0),
            "no frame uses the dictionary"
        );
        let data_end = opened_local.data_end;
        assert!(
            dict_range.end <= data_end,
            "dictionary lies inside the data region"
        );
        let remote = remote_reader(&bytes);

        // (b) Dictionary in the retained tail: decoded from the tail, no wire wave.
        let opened_tail = drive_open(&remote, true);
        assert!(opened_tail.retained_tail.is_some());
        assert!(opened_tail.inline_dict_framed.is_some());
        let mut m = PackFetchMachine::new(&opened_tail, None, true, &all_ids).unwrap();
        let PackFetchStep::Done(chunks) = m.poll().unwrap() else {
            panic!("dictionary in the tail needs no wire wave");
        };
        for cid in &all_ids {
            assert_eq!(chunks[cid].as_ref(), payloads[*cid as usize].as_slice());
        }
        assert!(
            m.decoded_dict().is_some(),
            "dictionary not reported after the tail decode"
        );

        // (b2) A fresh open with no inline dictionary: the trailing range lies in the retained tail,
        // so `has_trailing_dict` is served with no wire wave.
        let mut opened_b2 = drive_open(&remote, true);
        opened_b2.inline_dict_framed = None;
        assert!(opened_b2.retained_tail.is_some());
        assert!(opened_b2.toc.dict_cache.get().is_none());
        let mut m = PackFetchMachine::new(&opened_b2, None, true, &all_ids).unwrap();
        let PackFetchStep::Done(chunks) = m.poll().unwrap() else {
            panic!("trailing dictionary in the tail needs no wire wave");
        };
        for cid in &all_ids {
            assert_eq!(chunks[cid].as_ref(), payloads[*cid as usize].as_slice());
        }
        assert!(
            m.decoded_dict().is_some(),
            "trailing dictionary not decoded from the tail"
        );

        // (a) Uncached trailing dictionary on the wire: the tail starts at the end of the data
        // region, so the dictionary is outside it and is fetched as a trailing range.
        let opened_a = drive_open_hint(&remote, true, hint_from(file_len, data_end));
        assert!(opened_a.inline_dict_framed.is_none());
        assert!(opened_a.retained_tail.is_none());
        let mut m = PackFetchMachine::new(&opened_a, None, true, &all_ids).unwrap();
        let mut waves = Vec::new();
        let chunks = loop {
            match m.poll().unwrap() {
                PackFetchStep::NeedRanges(ranges) => {
                    assert!(
                        matches!(m.poll(), Ok(PackFetchStep::NeedRanges(r)) if r == ranges),
                        "poll must be idempotent while awaiting feed"
                    );
                    let bufs = ranges
                        .iter()
                        .map(|r| remote.read_range(r.clone()).unwrap())
                        .collect();
                    waves.push(ranges);
                    m.feed(bufs).unwrap();
                }
                PackFetchStep::Done(chunks) => break chunks,
            }
        };
        assert!(
            waves
                .iter()
                .flatten()
                .any(|r| r.start <= dict_range.start && dict_range.end <= r.end),
            "trailing dictionary range was not read: {waves:?}"
        );
        for cid in &all_ids {
            assert_eq!(chunks[cid].as_ref(), payloads[*cid as usize].as_slice());
        }
        let d = m
            .decoded_dict()
            .expect("dictionary decoded from the trailing range");

        // (c) A cached dictionary is reused: no wire range overlaps the dictionary section.
        let opened_c = drive_open_hint(&remote, true, hint_from(file_len, data_end));
        let mut m = PackFetchMachine::new(&opened_c, Some(Arc::clone(&d)), true, &all_ids).unwrap();
        loop {
            match m.poll().unwrap() {
                PackFetchStep::NeedRanges(ranges) => {
                    for r in &ranges {
                        assert!(
                            r.end <= dict_range.start || r.start >= dict_range.end,
                            "wire range {r:?} overlaps the dictionary {dict_range:?}"
                        );
                    }
                    let bufs = ranges
                        .iter()
                        .map(|r| remote.read_range(r.clone()).unwrap())
                        .collect();
                    m.feed(bufs).unwrap();
                }
                PackFetchStep::Done(chunks) => {
                    for cid in &all_ids {
                        assert_eq!(chunks[cid].as_ref(), payloads[*cid as usize].as_slice());
                    }
                    break;
                }
            }
        }
        assert!(Arc::ptr_eq(&m.decoded_dict().unwrap(), &d));

        // Empty chunk ids with a cached dictionary: the dictionary is still reported, no wave.
        let opened_empty = drive_open_hint(&remote, true, hint_from(file_len, data_end));
        let mut m = PackFetchMachine::new(&opened_empty, Some(Arc::clone(&d)), true, &[]).unwrap();
        assert!(matches!(m.poll().unwrap(), PackFetchStep::Done(chunks) if chunks.is_empty()));
        assert!(Arc::ptr_eq(&m.decoded_dict().unwrap(), &d));
    }

    #[cfg(feature = "write")]
    #[test]
    fn pack_search_machine_matches_search_pack_chunks_all_modes() {
        let (bytes, payloads) = pack_fixture();
        let file_len = bytes.len() as u64;
        let reference = ChunkPackReader::open(Arc::new(SliceReader::new(bytes.clone()))).unwrap();
        let local = SliceReader::new(bytes.clone());
        let remote = remote_reader(&bytes);
        let opened_local = drive_open(&local, false);
        let opened_remote = drive_open(&remote, true);
        let ts_off = opened_local.toc.postscript.trigram_off;
        let posting_off = ts_off - u64::from(opened_local.toc.postscript.posting_len);
        let data_end = opened_local.data_end;
        // The tail starts at the trigram section: TS03 is inline, PB02 and frames are remote.
        let opened_pb_remote = drive_open_hint(&remote, true, hint_from(file_len, ts_off));
        assert!(opened_pb_remote.inline_trigram.is_some());
        assert!(opened_pb_remote.inline_posting.is_none());

        let needles: [(&[u8], bool); 7] = [
            (b"", false),
            (b"N", false),
            (b"EE", false),
            (b"NEEDLE_017", false),
            (b"needle_017", true),
            (b"TOKEN", false),
            (b"zzzz_absent", false),
        ];
        for (needle, case_insensitive) in needles {
            let expected = search_pack_chunks(&reference, needle, case_insensitive).unwrap();
            for retain in [false, true] {
                for (opened, reader, is_remote) in [
                    (&opened_local, &local as &dyn RangeReader, false),
                    (&opened_remote, &remote as &dyn RangeReader, true),
                    (&opened_pb_remote, &remote as &dyn RangeReader, true),
                ] {
                    let machine = PackSearchMachine::new(
                        opened,
                        None,
                        is_remote,
                        needle.to_vec(),
                        case_insensitive,
                        None,
                        retain,
                    )
                    .unwrap();
                    let (output, waves) = drive_search(machine, reader);
                    assert!(waves.len() <= 3, "search used {} waves", waves.len());
                    assert_eq!(output.matching_chunks, expected, "needle {needle:?}");
                    if retain {
                        assert_eq!(output.retained_chunks.len(), expected.len());
                        for cid in &expected {
                            assert_eq!(
                                output.retained_chunks[cid].as_ref(),
                                payloads[*cid as usize].as_slice()
                            );
                        }
                    } else {
                        assert!(output.retained_chunks.is_empty());
                    }
                }
            }
            // A candidate filter limits the answer to the filtered ids.
            let evens: Vec<u32> = (0..payloads.len() as u32).filter(|c| c % 2 == 0).collect();
            let filtered: Vec<u32> = expected.iter().copied().filter(|c| c % 2 == 0).collect();
            let machine = PackSearchMachine::new(
                &opened_local,
                None,
                false,
                needle.to_vec(),
                case_insensitive,
                Some(evens.iter().rev().copied().collect()),
                false,
            )
            .unwrap();
            let (output, _) = drive_search(machine, &local);
            assert_eq!(
                output.matching_chunks, filtered,
                "filtered needle {needle:?}"
            );
        }

        // Case 7: a needle under 3 bytes and the empty needle (retain=false) need no trigram wave;
        // with the whole pack in the retained tail they need no wire wave at all.
        for needle in [&b"N"[..], &b"EE"[..], &b""[..]] {
            let machine = PackSearchMachine::new(
                &opened_remote,
                None,
                true,
                needle.to_vec(),
                false,
                None,
                false,
            )
            .unwrap();
            let (_, waves) = drive_search(machine, &remote);
            assert!(waves.is_empty(), "needle {needle:?} used waves");
        }

        // Case 7b: on a fresh open with TS03 and PB02 on the wire, a needle under 3 bytes reads neither
        // section and leaves the trigram cache empty.
        for needle in [&b"N"[..], &b"EE"[..]] {
            let opened = drive_open_hint(&remote, true, hint_from(file_len, data_end));
            assert!(opened.inline_trigram.is_none() && opened.inline_posting.is_none());
            let machine =
                PackSearchMachine::new(&opened, None, true, needle.to_vec(), false, None, false)
                    .unwrap();
            let (output, waves) = drive_search(machine, &remote);
            assert!(
                waves
                    .iter()
                    .flatten()
                    .all(|r| r.end <= ts_off || r.start >= data_end),
                "needle {needle:?} read the trigram or posting section: {waves:?}"
            );
            assert!(opened.toc.trigram_cache.get().is_none());
            assert_eq!(
                output.matching_chunks,
                search_pack_chunks(&reference, needle, false).unwrap()
            );
        }

        // Case 7c: the empty needle without retention needs no wave, even on a non-tail open.
        let machine =
            PackSearchMachine::new(&opened_local, None, false, Vec::new(), false, None, false)
                .unwrap();
        let (output, waves) = drive_search(machine, &local);
        assert!(waves.is_empty(), "empty needle used waves {waves:?}");
        assert_eq!(
            output.matching_chunks,
            search_pack_chunks(&reference, b"", false).unwrap()
        );

        // Case 9c: a fresh open with TS03 and PB02 on the wire: a hit takes three waves, TS03 then
        // PB02 then the frames.
        let opened_cold = drive_open_hint(&remote, true, hint_from(file_len, data_end));
        assert!(opened_cold.inline_trigram.is_none() && opened_cold.inline_posting.is_none());
        let machine = PackSearchMachine::new(
            &opened_cold,
            None,
            true,
            b"NEEDLE_017".to_vec(),
            false,
            None,
            false,
        )
        .unwrap();
        let (output, waves) = drive_search(machine, &remote);
        assert_eq!(waves.len(), 3, "cold hit waves: {waves:?}");
        assert!(
            waves[0]
                .iter()
                .all(|r| r.start >= ts_off && r.end <= data_end)
        );
        assert!(
            waves[1]
                .iter()
                .all(|r| r.start >= posting_off && r.end <= ts_off)
        );
        assert!(waves[2].iter().all(|r| r.end <= posting_off));
        assert_eq!(
            output.matching_chunks,
            search_pack_chunks(&reference, b"NEEDLE_017", false).unwrap()
        );

        // Straddling retained tail: the tail starts inside PB02, so the buckets come partly from the
        // wire and partly from the tail, and the frames lie outside the tail.
        let opened_straddle = drive_open_hint(&remote, true, hint_from(file_len, posting_off + 1));
        assert_eq!(
            opened_straddle.retained_tail.as_ref().map(|(s, _)| *s),
            Some(posting_off + 1)
        );
        for needle in [&b"NEEDLE_017"[..], &b"TOKEN"[..]] {
            for retain in [false, true] {
                let machine = PackSearchMachine::new(
                    &opened_straddle,
                    None,
                    true,
                    needle.to_vec(),
                    false,
                    None,
                    retain,
                )
                .unwrap();
                let (output, _) = drive_search(machine, &remote);
                assert_eq!(
                    output.matching_chunks,
                    search_pack_chunks(&reference, needle, false).unwrap(),
                    "straddle needle {needle:?}"
                );
            }
        }

        // The tail starts at PB02 and the inline copy is cleared: PB02 is served from the retained
        // tail, so no wave reaches the posting section (0-wire-range `after_trigram` path).
        let mut opened_pb_tail = drive_open_hint(&remote, true, hint_from(file_len, posting_off));
        opened_pb_tail.inline_posting = None;
        let machine = PackSearchMachine::new(
            &opened_pb_tail,
            None,
            true,
            b"NEEDLE_017".to_vec(),
            false,
            None,
            false,
        )
        .unwrap();
        let (output, waves) = drive_search(machine, &remote);
        assert!(
            waves.iter().flatten().all(|r| r.end <= posting_off),
            "posting bucket read from the wire: {waves:?}"
        );
        assert_eq!(
            output.matching_chunks,
            search_pack_chunks(&reference, b"NEEDLE_017", false).unwrap()
        );

        // Case 8: an absent needle is rejected by the trigram bloom: no frame or posting range is read.
        let machine = PackSearchMachine::new(
            &drive_open_hint(&remote, true, hint_from(file_len, ts_off)),
            None,
            true,
            b"QQQQ_ABSENT_9".to_vec(),
            false,
            None,
            true,
        )
        .unwrap();
        let (output, waves) = drive_search(machine, &remote);
        assert!(output.matching_chunks.is_empty());
        assert!(waves.is_empty(), "bloom-rejected needle read {waves:?}");

        // Case 9a: PB02 and the frames outside the tail: exactly the PB02 wave, then the frame wave.
        let machine = PackSearchMachine::new(
            &drive_open_hint(&remote, true, hint_from(file_len, ts_off)),
            None,
            true,
            b"NEEDLE_017".to_vec(),
            false,
            None,
            false,
        )
        .unwrap();
        let (output, waves) = drive_search(machine, &remote);
        assert_eq!(waves.len(), 2, "PB02 case waves: {waves:?}");
        assert!(
            waves[0]
                .iter()
                .all(|r| r.start >= posting_off && r.end <= ts_off)
        );
        assert_eq!(
            output.matching_chunks,
            search_pack_chunks(&reference, b"NEEDLE_017", false).unwrap()
        );

        // Case 9b: TS03 and PB02 inline (local pack): no wire range reaches the trigram or posting sections.
        let machine = PackSearchMachine::new(
            &opened_local,
            None,
            false,
            b"NEEDLE_017".to_vec(),
            false,
            None,
            false,
        )
        .unwrap();
        let (_, waves) = drive_search(machine, &local);
        assert!(
            waves.iter().flatten().all(|r| r.end <= posting_off),
            "local search read {waves:?}"
        );

        // Dictionary-compressed pack: (a) the dictionary is in the retained tail, (b) it is a trailing
        // wire range, (c) a cached dictionary is reused with no wire read of it, and (d) it is kept on
        // a bloom-rejected early exit.
        let (dbytes, dpayloads) = pack_fixture_with_dict();
        let dfile_len = dbytes.len() as u64;
        let dref = ChunkPackReader::open(Arc::new(SliceReader::new(dbytes.clone()))).unwrap();
        let dlocal = SliceReader::new(dbytes.clone());
        let dremote = remote_reader(&dbytes);
        let dopened_local = drive_open(&dlocal, false);
        let dps = &dopened_local.toc.postscript;
        let dict_range = dps.dict_off..dps.dict_off + u64::from(dps.dict_len);
        let dts_off = dps.trigram_off;
        let ddata_end = dopened_local.data_end;
        let dneedle: &[u8] = b"NEEDLE_01234";
        let dexpected = search_pack_chunks(&dref, dneedle, false).unwrap();

        let dfull = drive_open(&dremote, true);
        assert!(dfull.inline_dict_framed.is_some());
        let machine =
            PackSearchMachine::new(&dfull, None, true, dneedle.to_vec(), false, None, true)
                .unwrap();
        let (out_a, _) = drive_search(machine, &dremote);
        assert_eq!(out_a.matching_chunks, dexpected);
        for cid in &dexpected {
            assert_eq!(
                out_a.retained_chunks[cid].as_ref(),
                dpayloads[*cid as usize].as_slice()
            );
        }
        assert!(out_a.decoded_dict.is_some());

        let dcold = drive_open_hint(&dremote, true, hint_from(dfile_len, ddata_end));
        assert!(dcold.inline_dict_framed.is_none());
        let machine =
            PackSearchMachine::new(&dcold, None, true, dneedle.to_vec(), false, None, true)
                .unwrap();
        let (out_b, waves_b) = drive_search(machine, &dremote);
        assert_eq!(out_b.matching_chunks, dexpected);
        assert!(
            waves_b
                .iter()
                .flatten()
                .any(|r| r.start <= dict_range.start && dict_range.end <= r.end),
            "trailing dictionary range was not read: {waves_b:?}"
        );
        let d = out_b
            .decoded_dict
            .expect("dictionary decoded from the trailing range");

        let dcached = drive_open_hint(&dremote, true, hint_from(dfile_len, ddata_end));
        let machine = PackSearchMachine::new(
            &dcached,
            Some(Arc::clone(&d)),
            true,
            dneedle.to_vec(),
            false,
            None,
            false,
        )
        .unwrap();
        let (out_c, waves_c) = drive_search(machine, &dremote);
        assert_eq!(out_c.matching_chunks, dexpected);
        assert!(
            waves_c
                .iter()
                .flatten()
                .all(|r| r.end <= dict_range.start || r.start >= dict_range.end),
            "cached dictionary was read from the wire: {waves_c:?}"
        );
        assert!(Arc::ptr_eq(out_c.decoded_dict.as_ref().unwrap(), &d));

        let dtrigram = drive_open_hint(&dremote, true, hint_from(dfile_len, dts_off));
        let machine = PackSearchMachine::new(
            &dtrigram,
            Some(Arc::clone(&d)),
            true,
            b"QQQQ_ABSENT_9".to_vec(),
            false,
            None,
            false,
        )
        .unwrap();
        let (out_d, waves_d) = drive_search(machine, &dremote);
        assert!(out_d.matching_chunks.is_empty());
        assert!(waves_d.is_empty(), "bloom-rejected needle read {waves_d:?}");
        assert!(Arc::ptr_eq(out_d.decoded_dict.as_ref().unwrap(), &d));

        // Non-contiguous frames: the frame table order differs from the file order, so the planner must
        // not assume contiguity and the matches stay strictly ascending with exact retained bytes.
        let mut nc_toc = (*opened_local.toc).clone();
        assert!(nc_toc.frames.len() >= 2);
        nc_toc.frames.swap(0, 1);
        for loc in &mut nc_toc.chunks {
            loc.frame_id = match loc.frame_id {
                0 => 1,
                1 => 0,
                other => other,
            };
        }
        nc_toc.frames_contiguous = false;
        nc_toc.postscript.trigram_len = 0;
        let mut opened_nc = opened_local.clone();
        opened_nc.toc = Arc::new(nc_toc);
        for needle in [&b"NEEDLE_017"[..], &b"TOKEN"[..], &b""[..]] {
            let expected = search_pack_chunks(&reference, needle, false).unwrap();
            for retain in [false, true] {
                let machine = PackSearchMachine::new(
                    &opened_nc,
                    None,
                    false,
                    needle.to_vec(),
                    false,
                    None,
                    retain,
                )
                .unwrap();
                let (output, _) = drive_search(machine, &local);
                assert!(output.matching_chunks.windows(2).all(|w| w[0] < w[1]));
                assert_eq!(
                    output.matching_chunks, expected,
                    "non-contiguous {needle:?}"
                );
                if retain {
                    for cid in &expected {
                        assert_eq!(
                            output.retained_chunks[cid].as_ref(),
                            payloads[*cid as usize].as_slice()
                        );
                    }
                }
            }
        }

        // Case 11: search misuse is sticky Failed, and feeding a machine not awaiting input is Corrupt.
        let mut m = PackSearchMachine::new(
            &drive_open_hint(&remote, true, hint_from(file_len, ts_off)),
            None,
            true,
            b"NEEDLE_017".to_vec(),
            false,
            None,
            false,
        )
        .unwrap();
        assert!(matches!(m.poll().unwrap(), PackSearchStep::NeedRanges(_)));
        assert!(matches!(
            m.feed(Vec::new()),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(m.poll(), Err(FormatError::Corrupt { .. })));
        let mut m = PackSearchMachine::new(
            &drive_open_hint(&remote, true, hint_from(file_len, ts_off)),
            None,
            true,
            b"NEEDLE_017".to_vec(),
            false,
            None,
            false,
        )
        .unwrap();
        assert!(matches!(m.poll().unwrap(), PackSearchStep::NeedRanges(_)));
        assert!(matches!(
            m.feed(vec![Bytes::from_static(b"x")]),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(m.poll(), Err(FormatError::Corrupt { .. })));
        let mut m = PackSearchMachine::new(
            &opened_remote,
            None,
            true,
            b"TOKEN".to_vec(),
            false,
            None,
            false,
        )
        .unwrap();
        assert!(matches!(m.poll().unwrap(), PackSearchStep::Done(_)));
        assert!(matches!(
            m.feed(Vec::new()),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(m.poll(), Err(FormatError::Corrupt { .. })));

        // Out-of-bounds candidate ids are corrupt even for an empty needle.
        let err = PackSearchMachine::new(
            &opened_local,
            None,
            false,
            Vec::new(),
            false,
            Some(vec![u32::MAX]),
            false,
        );
        assert!(matches!(err, Err(FormatError::Corrupt { .. })));

        // Debug never shows the needle or the payload bytes.
        let machine = PackSearchMachine::new(
            &opened_local,
            None,
            false,
            b"NEEDLE_017".to_vec(),
            false,
            None,
            true,
        )
        .unwrap();
        assert!(!format!("{machine:?}").contains("NEEDLE"));
        let (output, _) = drive_search(machine, &local);
        let debug = format!("{output:?}");
        assert!(!debug.contains("lorem"));
        assert!(!debug.contains("NEEDLE"));
    }

    #[cfg(feature = "write")]
    #[test]
    fn pack_machines_reject_corrupt_toc_frame_and_chunk_bounds() {
        let (bytes, _payloads) = pack_fixture();
        let local = SliceReader::new(bytes);
        let opened = drive_open(&local, false);

        // A chunk slice that runs past its decoded frame is Corrupt, not a panic.
        let mut toc = (*opened.toc).clone();
        toc.chunks[0].offset_in_frame = 10;
        toc.chunks[0].raw_len = 100;
        assert!(matches!(
            super::frame_chunk_spans(&toc, &[0u32], 109),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(super::frame_chunk_spans(&toc, &[0u32], 110).is_ok());

        // An out-of-bounds frame id is Corrupt in the budget check, without indexing the frame table.
        let mut toc = (*opened.toc).clone();
        toc.chunks[0].frame_id = u32::MAX;
        assert!(matches!(
            check_chunks_budget_with_toc(&toc, &[0u32], &mut 0, &mut 0),
            Err(FormatError::Corrupt { .. })
        ));
    }
}
