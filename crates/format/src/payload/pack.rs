//! Immutable content-addressed `.ctpk` chunk pack builder and reader.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
#[cfg(feature = "write")]
use std::hash::BuildHasherDefault;
#[cfg(feature = "write")]
use std::io::Cursor;
#[cfg(feature = "write")]
use std::io::Write;
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};

use bytes::Bytes;

use crate::FormatError;
#[cfg(feature = "write")]
use crate::format::BLOB_DEDICATED_FRAME_BYTES;
#[cfg(feature = "write")]
use crate::format::BLOB_MAX_CHUNK_BYTES;
#[cfg(feature = "write")]
use crate::format::BLOB_SMALL_FRAME_TARGET_BYTES;
#[cfg(feature = "write")]
use crate::format::FORMAT_VERSION;
#[cfg(feature = "write")]
use crate::format::MAX_PACK_CHUNKS;
#[cfg(feature = "write")]
use crate::format::MAX_PACK_FRAMES;
#[cfg(feature = "write")]
use crate::format::MAX_ROW_PAYLOAD_BYTES;
#[cfg(feature = "write")]
use crate::format::PACK_FRAME_MAGIC;
#[cfg(any(feature = "write", test))]
use crate::format::encode_pack_toc_soa;
#[cfg(feature = "write")]
use crate::format::pack_frame_crc;
use crate::format::{
    ChunkLoc, Codec, ExternalPackHint, FrameEntry, MAX_BATCH_DECODED_BYTES, MAX_BLOCK_RAW_BYTES,
    MAX_BLOOM_BYTES, MAX_EDGE_ENTRY_RAW_BYTES, MAX_FRAME_RAW_BYTES, MAX_HOT_TAIL_BYTES,
    MAX_PACK_DICT_BYTES, MAX_POSTING_BUCKET_STORED_BYTES, MAX_POSTING_BUCKETS,
    MAX_POSTING_INDEX_BYTES, PACK_EDGE_LEN, PACK_FLAG_HAS_DICT, PACK_FLAG_HAS_POSTING,
    PACK_FLAG_HAS_TRIGRAM, PACK_FLAG_TOC_LZ4, PACK_FLAG_TOC_ZSTD, PACK_FRAME_FLAG_USES_DICT,
    PACK_FRAME_HEADER_LEN, PACK_HEADER_LEN, PACK_POSTSCRIPT_LEN, PACK_TRIGRAM_V3_MAGIC,
    PackDecoderDict, PackFrameDecompressor, PackHeader, PackPostscript, STATIC_PACK_FLAGS,
    decode_pack_toc_soa, decompress_checked, decompress_verified_pack_frame_with_decompressor,
    max_edge_table_frames, max_edge_table_stored_bytes, read_framed_pack_frame,
    validate_external_pack_hint, verify_pack_frame_matches_entry,
};
#[cfg(feature = "write")]
use crate::format::{
    FramedWriteInfo, MAX_PACK_HINT_BLOOM_BYTES, MAX_PACK_HINT_INLINE_TOC_BYTES, PackDictCompressor,
    PackEncoderDict, compress_guarded, write_framed_pack_frame,
    write_framed_pack_frame_with_compressor_min_savings, write_framed_pack_frame_with_limit,
};
#[cfg(test)]
use crate::format::{read_framed_pack_frame_with_decompressor, read_framed_pack_frame_with_dict};
use crate::hooks::CancelFlag;
use crate::io::{RangeReader, S3_CACHE_BLOCK_BYTES};
use crate::parallel::{
    MAX_PARALLEL_THREADS, parallel_map_in_order_static_with_ctx, parallel_map_in_order_with_init,
};
#[cfg(feature = "write")]
use crate::payload::posting::FRAME32_CAP_BYTES;
#[cfg(feature = "write")]
use crate::payload::posting::FramePostingInput;
#[cfg(feature = "write")]
use crate::payload::posting::HIGH_DENSITY_FRAME_TRIGRAMS;
#[cfg(feature = "write")]
use crate::payload::posting::PostingBuilder;
#[cfg(feature = "write")]
use crate::payload::posting::PostingFinishOptions;
#[cfg(feature = "write")]
use crate::payload::posting::extract_frame_trigram_keys;
use crate::payload::posting::{PackPostingGranularity, PostingBucket, PostingIndexMeta};
use crate::sans_io::{OpenedPackToc, PackOpenMachine, PackOpenStep};
use crate::simd::trigram::{MAX_TRIGRAM_BLOOM_BYTES, MIN_TRIGRAM_BLOOM_BYTES, TrigramBloom};

/// Maximum head/tail edge bytes stored per chunk in `EdgeTable`.
pub const EDGE_LEN: usize = PACK_EDGE_LEN;

#[cfg(feature = "write")]
const EDGE_HEAD: u8 = 1;
#[cfg(feature = "write")]
const EDGE_TAIL: u8 = 2;

/// `(head_63, tail_63)` edge bytes for one chunk.
pub type ChunkEdge = (Vec<u8>, Vec<u8>);

/// Compact, zero-per-chunk-allocation representation of a pack's `EdgeTable`.
#[derive(Clone)]
pub struct FlatEdgeTable {
    head_data: Vec<u8>,
    head_offs: Vec<u32>,
    tail_data: Vec<u8>,
    tail_offs: Vec<u32>,
    min_middle_chunk_raw_len: u32,
}

impl fmt::Debug for FlatEdgeTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlatEdgeTable")
            .field("chunk_count", &self.len())
            .field("head_bytes", &self.head_data.len())
            .field("tail_bytes", &self.tail_data.len())
            .field("min_middle_chunk_raw_len", &self.min_middle_chunk_raw_len)
            .finish()
    }
}

impl FlatEdgeTable {
    #[inline]
    pub fn len(&self) -> usize {
        self.head_offs.len().saturating_sub(1)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn head(&self, cid: u32) -> &[u8] {
        let idx = cid as usize;
        if idx.checked_add(1).is_none_or(|n| n >= self.head_offs.len()) {
            return &[];
        }
        &self.head_data[self.head_offs[idx] as usize..self.head_offs[idx + 1] as usize]
    }

    #[inline]
    pub fn tail(&self, cid: u32) -> &[u8] {
        let idx = cid as usize;
        if idx.checked_add(1).is_none_or(|n| n >= self.tail_offs.len()) {
            return &[];
        }
        &self.tail_data[self.tail_offs[idx] as usize..self.tail_offs[idx + 1] as usize]
    }

    #[inline]
    pub(crate) fn min_middle_chunk_raw_len(&self) -> u32 {
        self.min_middle_chunk_raw_len
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        size_of::<Self>()
            .saturating_add(self.head_data.capacity())
            .saturating_add(self.tail_data.capacity())
            .saturating_add(self.head_offs.capacity().saturating_mul(size_of::<u32>()))
            .saturating_add(self.tail_offs.capacity().saturating_mul(size_of::<u32>()))
    }
}

/// Fixed 28-byte header size preceding the stored body in `TS03`:
/// `magic(4) + flags(u16) + granularity(u8) + reserved(u8) + edge_bytes(u32) + pack_bloom_bytes(u32) + unit_count(u32) + num_buckets(u16) + reserved2(u16) + uncompressed_body_len(u32)`.
const TS03_HEADER_LEN: usize = 28;
/// `TS03` flag bit: body is Zstd-compressed.
const TS03_FLAG_ZSTD: u16 = 0x0001;
/// `TS03` flag bit: `EB01` boundary-only chunk-level edge posting directory & buckets are present.
const TS03_FLAG_HAS_EDGE_POSTING: u16 = 0x0002;
/// Bitmask of all known `TS03` header flags.
const TS03_KNOWN_FLAGS: u16 = TS03_FLAG_ZSTD | TS03_FLAG_HAS_EDGE_POSTING;
/// Fixed bucket count for `EB01` tail and head boundary posting indexes.
#[cfg(feature = "write")]
const EB01_NUM_BUCKETS: u16 = 16;
/// Minimum compressed frame length required to count a frame toward adaptive prose density (`>= 1`).
#[cfg(feature = "write")]
const MIN_FRAME_FOR_TRIGRAM: usize = 1;
/// Adapted target raw bytes per `.ctpk` frame for unique high-entropy prose streams (16 KiB).
#[cfg(feature = "write")]
const ADAPTIVE_PROSE_FRAME_RAW_BYTES: usize = 16 * 1024;
/// Initial small-pack target raw bytes per `.ctpk` frame in adaptive `16–64 KiB` mode (16 KiB).
#[cfg(feature = "write")]
const ADAPTIVE_SMALL_FRAME_RAW_BYTES: usize = 16 * 1024;
/// Non-bypass raw bytes threshold at which adaptive `16–64 KiB` mode ramps to the large target (8 MiB).
#[cfg(feature = "write")]
const ADAPTIVE_LARGE_PACK_RAW_THRESHOLD: u64 = 8 * 1024 * 1024;
/// Default large-pack target raw bytes per `.ctpk` frame in adaptive `16–64 KiB` mode (64 KiB).
#[cfg(feature = "write")]
const ADAPTIVE_LARGE_FRAME_RAW_BYTES: usize = 64 * 1024;
/// Minimum compression savings required for binary blob frames before falling back to `Codec::None`.
#[cfg(feature = "write")]
const BLOB_MIN_SAVINGS_PCT: u8 = 12;
/// Coalescing mode for remote `.ctpk` byte-range waves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PackCoalesceMode {
    /// Sparse random frame takes (`take_rows`, `CoalesceMode::Point`, `PackFetchMachine`):
    /// tight gap (`32 KiB` unconditional, `64 KiB` waste-guarded) to avoid pulling dead frames.
    Point,
    /// Bulk scan / substring search / `PB02` / `EB01` waves: wider waste-guarded gap.
    Scan,
}

/// Unconditional remote `.ctpk` coalescing gap (`32 KiB`) bridged regardless of waste ratio.
const REMOTE_PACK_UNCONDITIONAL_GAP: u64 = 32 * 1024;
/// Maximum gap (`64 KiB`) between `.ctpk` frames coalesced in [`PackCoalesceMode::Point`].
const REMOTE_PACK_POINT_COALESCE_MAX_GAP: u64 = 64 * 1024;
/// Maximum gap (`192 KiB`) between `.ctpk` frames coalesced in [`PackCoalesceMode::Scan`].
const REMOTE_PACK_SCAN_COALESCE_MAX_GAP: u64 = 192 * 1024;
/// Maximum total span (`4 MiB`) of a single coalesced remote `.ctpk` range read.
const REMOTE_PACK_COALESCE_MAX_SPAN: u64 = 4 * 1024 * 1024;
/// 1 MiB `ReadCache` boundary guard threshold: pad if `< 8 KiB` left in current 1 MiB block.
#[cfg(feature = "write")]
const BOUNDARY_GUARD_THRESHOLD: usize = 8_192;
/// 1 MiB `ReadCache` boundary guard max frame size (`< 32 KiB`).
#[cfg(feature = "write")]
const BOUNDARY_GUARD_MAX_FRAME: usize = 32_768;
/// Default target raw bytes per `.ctpk` frame (256 KiB).
#[cfg(feature = "write")]
pub(crate) const DEFAULT_TARGET_FRAME_RAW_BYTES: usize = 256 * 1024;
/// Minimum unique raw frame bytes buffered before triggering streaming Zstd dict training (2 MiB).
#[cfg(feature = "write")]
const DICT_TRAIN_MIN_RAW: usize = 2 * 1024 * 1024;
/// Target trained Zstd dictionary size (64 KiB).
#[cfg(feature = "write")]
const DICT_TARGET_BYTES: usize = 64 * 1024;
/// Maximum chunk samples fed into Zstd dictionary training.
#[cfg(feature = "write")]
const DICT_MAX_SAMPLES: usize = 1_024;
/// Maximum prefix bytes taken from each sampled chunk during dictionary training.
#[cfg(feature = "write")]
const DICT_MAX_SAMPLE_SLICE: usize = 2_048;
/// Maximum total raw bytes queued in `pending_frames` before flushing a parallel batch (32 MiB).
#[cfg(feature = "write")]
const MAX_PENDING_RAW_BYTES: usize = 32 * 1024 * 1024;
/// Default tail prefetch size for `.ctpk` chunk packs (256 KiB), capturing TOC + dict + edge table + trigram section in 1 GET.
pub(crate) const PACK_DEFAULT_TAIL_HINT: u32 = 256 * 1024;
/// Maximum `.ctpk` file length (`4 MiB`) eligible for the adaptive remote `384 KiB` tail prefetch.
const PACK_REMOTE_ADAPTIVE_TAIL_MAX_FILE_LEN: u64 = 4 * 1024 * 1024;
/// Adaptive tail prefetch size (`384 KiB`) used on remote readers for small `.ctpk` packs (`<= 4 MiB`).
const PACK_REMOTE_SMALL_TAIL_HINT: u32 = 384 * 1024;
/// Minimum requested chunk IDs before [`ChunkPackReader::prepare_frame_chunk_groups`] uses
/// flat frame-indexed buckets instead of a `BTreeMap` (subject to frame-count ratio guard).
const FLAT_FRAME_GROUP_MIN_CHUNKS: usize = 128;

/// Configuration options for [`ChunkPackBuilder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(feature = "write")]
pub struct PackWriteOptions {
    /// Compression codec for pack frames (default: `Codec::Zstd`, or `Codec::Lz4` under Miri).
    pub codec: Codec,
    /// Zstd compression level when `codec == Codec::Zstd` (default: `3`).
    pub zstd_level: i32,
    /// Target uncompressed frame size in bytes (default: `256 KiB`).
    pub target_frame_raw_bytes: usize,
    /// Whether to emit `TS03` + `PB02` trigram posting index and pack bloom (default: `true`).
    pub enable_trigram_skip: bool,
    /// Posting-list unit granularity (`Frame`, `Chunk`, `Block16`, or `Hybrid`).
    pub posting_granularity: PackPostingGranularity,
    /// Optional cap applied to adaptive `effective_target_frame_raw_bytes` (e.g. `64 KiB` for `frame64`).
    pub max_frame_raw_bytes_cap: Option<usize>,
    /// Whether to compress the Pack TOC body (`Zstd` delta-coded or `Lz4`) when smaller (default: `true`).
    pub compress_toc_lz4: bool,
    /// Number of worker threads for parallel frame compression and trigram building (default: `1`).
    pub write_threads: usize,
    /// Whether to emit the compaction-only `ChunkHashTable` (default: `false`).
    pub emit_hash_table: bool,
}

#[cfg(feature = "write")]
impl Default for PackWriteOptions {
    fn default() -> Self {
        let (posting_granularity, max_frame_raw_bytes_cap) =
            PackPostingGranularity::mode_from_env();
        Self {
            codec: default_pack_codec(),
            zstd_level: 3,
            target_frame_raw_bytes: DEFAULT_TARGET_FRAME_RAW_BYTES,
            enable_trigram_skip: true,
            posting_granularity,
            max_frame_raw_bytes_cap,
            compress_toc_lz4: true,
            write_threads: 1,
            emit_hash_table: false,
        }
    }
}

/// Summary statistics emitted by [`ChunkPackBuilder::finish`].
#[derive(Clone, Default, PartialEq, Eq)]
#[cfg(feature = "write")]
pub struct PackWriteStats {
    /// 128-bit pack identifier.
    pub pack_id: [u8; 16],
    /// Total serialized `.ctpk` byte length.
    pub total_bytes: u64,
    /// Number of frames written.
    pub frame_count: u32,
    /// Number of unique chunks stored.
    pub chunk_count: u32,
    /// Number of `intern_chunk` calls satisfied by deduplication.
    pub dedup_hits: u64,
    /// Total uncompressed bytes across unique chunks.
    pub raw_chunk_bytes: u64,
    /// Total stored frame bytes (including `PF` headers, excluding padding).
    pub stored_frame_bytes: u64,
    /// Byte offset of `TrigramSkipSection` (`0` when absent).
    pub trigram_section_off: u64,
    /// Byte length of `TrigramSkipSection`.
    pub trigram_section_bytes: u32,
    /// Byte offset of `DictSection` (`0` when absent).
    pub dict_section_off: u64,
    /// Byte length of `DictSection` (`0` when absent).
    pub dict_section_bytes: u32,
    /// Byte length of `EdgeTable`.
    pub edge_table_bytes: u32,
    /// Stored byte length of Pack TOC + 112-byte Postscript.
    pub toc_stored_bytes: u32,
    /// Compact folded pack trigram bloom filter (`<= 4 KiB`) when `TS03` pack bloom is present.
    pub compact_trigram_bloom: Option<TrigramBloom>,
    /// Inlined `.ctpk` trailer (`toc_stored || postscript`) when `trigram_section_bytes == 0`,
    /// `dict_section_bytes == 0`, and `toc_stored_bytes <= MAX_PACK_HINT_INLINE_TOC_BYTES`.
    pub inline_toc: Option<Bytes>,
}

#[cfg(feature = "write")]
impl fmt::Debug for PackWriteStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackWriteStats")
            .field("pack_id", &self.pack_id)
            .field("total_bytes", &self.total_bytes)
            .field("frame_count", &self.frame_count)
            .field("chunk_count", &self.chunk_count)
            .field("dedup_hits", &self.dedup_hits)
            .field("raw_chunk_bytes", &self.raw_chunk_bytes)
            .field("stored_frame_bytes", &self.stored_frame_bytes)
            .field("trigram_section_off", &self.trigram_section_off)
            .field("trigram_section_bytes", &self.trigram_section_bytes)
            .field("dict_section_off", &self.dict_section_off)
            .field("dict_section_bytes", &self.dict_section_bytes)
            .field("edge_table_bytes", &self.edge_table_bytes)
            .field("toc_stored_bytes", &self.toc_stored_bytes)
            .field(
                "compact_trigram_bloom_bytes",
                &self
                    .compact_trigram_bloom
                    .as_ref()
                    .map(|b| b.as_bytes().len()),
            )
            .field(
                "inline_toc_bytes",
                &self.inline_toc.as_ref().map(Bytes::len),
            )
            .finish()
    }
}

#[derive(Default)]
#[cfg(feature = "write")]
struct Hash16IdentityHasher(u64);

#[cfg(feature = "write")]
impl std::hash::Hasher for Hash16IdentityHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() >= 8 {
            self.0 = u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
        } else {
            let mut acc = 0u64;
            for &b in bytes {
                acc = acc.rotate_left(8) ^ u64::from(b);
            }
            self.0 = acc;
        }
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy)]
#[cfg(feature = "write")]
struct InlineEdge {
    len: u8,
    bytes: [u8; EDGE_LEN],
}

#[cfg(feature = "write")]
impl InlineEdge {
    #[inline]
    fn empty() -> Self {
        Self {
            len: 0,
            bytes: [0u8; EDGE_LEN],
        }
    }

    #[inline]
    fn from_slice(s: &[u8]) -> Self {
        let len = s.len().min(EDGE_LEN);
        let mut bytes = [0u8; EDGE_LEN];
        bytes[..len].copy_from_slice(&s[..len]);
        Self {
            len: len as u8,
            bytes,
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }
}

#[derive(Clone)]
#[cfg(feature = "write")]
struct PendingChunk {
    hash16: [u8; 16],
    offset_in_frame: u32,
    raw_len: u32,
    head: InlineEdge,
    tail: InlineEdge,
}

#[cfg(feature = "write")]
impl fmt::Debug for PendingChunk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingChunk")
            .field("offset_in_frame", &self.offset_in_frame)
            .field("raw_len", &self.raw_len)
            .field("head_len", &self.head.len)
            .field("tail_len", &self.tail.len)
            .finish()
    }
}

/// Streaming builder for an immutable `.ctpk` chunk pack.
#[derive(Clone)]
#[cfg(feature = "write")]
struct PackPrefixEntry {
    head_hash: u64,
    prefix_len: u32,
    prefix_blake3: [u8; 32],
    prefix_refs: Vec<(u16, u32)>,
}

#[inline]
#[cfg(feature = "write")]
fn fast_head_hash_128(bytes: &[u8]) -> u64 {
    let mut h = 0x517c_c1b7_2722_0a95u64;
    for &chunk in bytes[..128].as_chunks::<8>().0 {
        let v = u64::from_le_bytes(chunk);
        h = (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    h ^= h >> 31;
    h
}

#[cfg(feature = "write")]
fn static_pack_header(pack_id: [u8; 16]) -> [u8; PACK_HEADER_LEN] {
    PackHeader {
        format_version: FORMAT_VERSION,
        flags: 0,
        required_features: 0,
        pack_id,
        enc_envelope_offset: 0,
        enc_envelope_len: 0,
        reserved: 0,
    }
    .encode()
}

#[cfg(feature = "write")]
pub struct ChunkPackBuilder<W: Write = Cursor<Vec<u8>>> {
    pack_id: [u8; 16],
    options: PackWriteOptions,
    /// Streaming sink receiving the 48-byte static header, framed data, padding, and tail.
    out: W,
    /// Bytes written to `out` (starts at `PACK_HEADER_LEN`).
    written_len: u64,
    dedup: HashMap<[u8; 16], u32, BuildHasherDefault<Hash16IdentityHasher>>,
    frames: Vec<FrameEntry>,
    chunk_locs: Vec<ChunkLoc>,
    hashes: Vec<[u8; 16]>,
    edges: Vec<(InlineEdge, InlineEdge)>,
    posting_builder: Option<PostingBuilder>,
    unindexed_frames: Vec<u32>,
    cur_raw: Vec<u8>,
    cur_chunks: Vec<PendingChunk>,
    cur_is_bypass: bool,
    cur_min_savings_pct: u8,
    effective_target_frame_raw_bytes: usize,
    adaptive_large_target: Option<usize>,
    adaptive_prose_active: bool,
    frame_size_decided: bool,
    observed_non_bypass_raw: u64,
    observed_non_bypass_chunks: u64,
    observed_trigram_frames: u32,
    observed_high_density_frames: u32,
    enable_dict: bool,
    dict_decided: bool,
    pre_dict_frames: Vec<(Vec<u8>, Vec<PendingChunk>)>,
    pre_dict_raw_bytes: usize,
    pre_dict_chunk_count: usize,
    pending_frames: Vec<(Vec<u8>, Vec<PendingChunk>, bool, u8)>,
    pending_frame_chunks: usize,
    pending_frame_raw_bytes: usize,
    trained_dict: Option<Vec<u8>>,
    encoder_dict: Option<Arc<PackEncoderDict>>,
    dict_compressor: Option<PackDictCompressor>,
    used_dict_in_any_frame: bool,
    dedup_hits: u64,
    raw_chunk_bytes: u64,
    /// Cumulative raw payload bytes written via high-entropy `DedupBypassDetector`
    /// (`append_raw_bypass_with_edge`, distinct from both `append_blob` and GDPR `append_raw_frame`).
    bypass_raw_bytes: u64,
    stored_frame_bytes: u64,
    prefix_cache: Vec<Option<PackPrefixEntry>>,
    track_boundary_chunks: bool,
    has_any_boundary: bool,
    boundary_edges: Vec<u8>,
}

#[cfg(feature = "write")]
impl<W: Write> fmt::Debug for ChunkPackBuilder<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChunkPackBuilder")
            .field("options", &self.options)
            .field("written_len", &self.written_len)
            .field("frame_count", &self.frames.len())
            .field("chunk_count", &self.chunk_locs.len())
            .field("has_posting_builder", &self.posting_builder.is_some())
            .field("unindexed_frames", &self.unindexed_frames.len())
            .field("adaptive_large_target", &self.adaptive_large_target)
            .field("adaptive_prose_active", &self.adaptive_prose_active)
            .field("cur_raw_len", &self.cur_raw.len())
            .field("cur_chunk_count", &self.cur_chunks.len())
            .field("enable_dict", &self.enable_dict)
            .field("dict_decided", &self.dict_decided)
            .field("pre_dict_frames", &self.pre_dict_frames.len())
            .field("pre_dict_raw_bytes", &self.pre_dict_raw_bytes)
            .field("pending_frames", &self.pending_frames.len())
            .field("pending_frame_chunks", &self.pending_frame_chunks)
            .field("pending_frame_raw_bytes", &self.pending_frame_raw_bytes)
            .field("used_dict_in_any_frame", &self.used_dict_in_any_frame)
            .field("dedup_hits", &self.dedup_hits)
            .field("raw_chunk_bytes", &self.raw_chunk_bytes)
            .field("bypass_raw_bytes", &self.bypass_raw_bytes)
            .field("stored_frame_bytes", &self.stored_frame_bytes)
            .field("track_boundary_chunks", &self.track_boundary_chunks)
            .field("has_any_boundary", &self.has_any_boundary)
            .finish()
    }
}

#[cfg(feature = "write")]
impl ChunkPackBuilder<Cursor<Vec<u8>>> {
    /// Creates a new in-memory `.ctpk` pack builder for `pack_id` (Zstd dictionary training disabled by default).
    pub fn new(pack_id: [u8; 16], options: PackWriteOptions) -> Self {
        let mut out = Cursor::new(static_pack_header(pack_id).to_vec());
        out.set_position(PACK_HEADER_LEN as u64);
        Self::new_inner(pack_id, options, false, out)
    }

    /// Creates a new in-memory `.ctpk` pack builder for `pack_id` with opt-in Zstd dictionary training
    /// enabled whenever `options.codec == Codec::Zstd` under non-Miri builds.
    pub fn new_with_dict(pack_id: [u8; 16], options: PackWriteOptions) -> Self {
        let enable_dict = default_dict_enabled(options.codec);
        let mut out = Cursor::new(static_pack_header(pack_id).to_vec());
        out.set_position(PACK_HEADER_LEN as u64);
        Self::new_inner(pack_id, options, enable_dict, out)
    }

    /// Finalizes and writes the complete `.ctpk` file into `out`.
    pub fn finish<Out: Write>(self, mut out: Out) -> Result<PackWriteStats, FormatError> {
        let (cursor, stats) = self.finish_into_inner()?;
        out.write_all(cursor.get_ref())?;
        Ok(stats)
    }
}

#[cfg(feature = "write")]
impl<W: Write> ChunkPackBuilder<W> {
    /// Creates a new streaming `.ctpk` pack builder writing the static 48-byte `PackHeader`
    /// and each finished frame directly to `out` without seeking.
    pub fn new_streaming(
        pack_id: [u8; 16],
        options: PackWriteOptions,
        mut out: W,
    ) -> Result<Self, FormatError> {
        out.write_all(&static_pack_header(pack_id))?;
        Ok(Self::new_inner(pack_id, options, false, out))
    }

    fn new_inner(
        pack_id: [u8; 16],
        mut options: PackWriteOptions,
        enable_dict: bool,
        out: W,
    ) -> Self {
        options.target_frame_raw_bytes =
            options.target_frame_raw_bytes.clamp(1, MAX_FRAME_RAW_BYTES);
        let adaptive_large_target = if options.target_frame_raw_bytes
            == DEFAULT_TARGET_FRAME_RAW_BYTES
            && options.posting_granularity == PackPostingGranularity::Frame
        {
            match options.max_frame_raw_bytes_cap {
                None => Some(ADAPTIVE_LARGE_FRAME_RAW_BYTES),
                Some(cap) if cap == FRAME32_CAP_BYTES => Some(FRAME32_CAP_BYTES),
                Some(_) => None,
            }
        } else {
            None
        };
        let initial_effective = if adaptive_large_target.is_some() {
            ADAPTIVE_SMALL_FRAME_RAW_BYTES
        } else {
            let base = options.target_frame_raw_bytes.max(1);
            options
                .max_frame_raw_bytes_cap
                .map_or(base, |cap| base.min(cap.max(1)))
        };
        let enable_dict = enable_dict
            || (default_dict_enabled(options.codec)
                && (adaptive_large_target.is_some()
                    || options
                        .max_frame_raw_bytes_cap
                        .is_some_and(|c| c <= 32 * 1024)));
        let posting_builder = options
            .enable_trigram_skip
            .then(|| PostingBuilder::new(options.posting_granularity));
        Self {
            pack_id,
            options,
            out,
            written_len: PACK_HEADER_LEN as u64,
            dedup: HashMap::default(),
            frames: Vec::new(),
            chunk_locs: Vec::new(),
            hashes: Vec::new(),
            edges: Vec::new(),
            posting_builder,
            unindexed_frames: Vec::new(),
            cur_raw: Vec::new(),
            cur_chunks: Vec::new(),
            cur_is_bypass: false,
            cur_min_savings_pct: 0,
            effective_target_frame_raw_bytes: initial_effective,
            adaptive_large_target,
            adaptive_prose_active: false,
            frame_size_decided: false,
            observed_non_bypass_raw: 0,
            observed_non_bypass_chunks: 0,
            observed_trigram_frames: 0,
            observed_high_density_frames: 0,
            enable_dict,
            dict_decided: !enable_dict,
            pre_dict_frames: Vec::new(),
            pre_dict_raw_bytes: 0,
            pre_dict_chunk_count: 0,
            pending_frames: Vec::new(),
            pending_frame_chunks: 0,
            pending_frame_raw_bytes: 0,
            trained_dict: None,
            encoder_dict: None,
            dict_compressor: None,
            used_dict_in_any_frame: false,
            dedup_hits: 0,
            raw_chunk_bytes: 0,
            bypass_raw_bytes: 0,
            stored_frame_bytes: 0,
            prefix_cache: Vec::new(),
            track_boundary_chunks: false,
            has_any_boundary: false,
            boundary_edges: Vec::new(),
        }
    }

    /// Returns the total number of unique chunks currently recorded in this pack
    /// (including chunks buffered in the active or pending frames).
    pub fn chunk_count(&self) -> u32 {
        let total = self.chunk_locs.len()
            + self.pre_dict_chunk_count
            + self.pending_frame_chunks
            + self.cur_chunks.len();
        u32::try_from(total).unwrap_or(u32::MAX)
    }

    /// Enables boundary-chunk tracking so single-chunk-only packs omit `EdgeTable`
    /// and mixed packs zero non-boundary chunk edges.
    pub fn enable_boundary_tracking(&mut self) {
        if !self.track_boundary_chunks {
            let existing = self.chunk_locs.len()
                + self.pre_dict_chunk_count
                + self.pending_frame_chunks
                + self.cur_chunks.len();
            if existing > 0 {
                self.has_any_boundary = true;
                self.boundary_edges.fill(EDGE_HEAD | EDGE_TAIL);
                self.boundary_edges.resize(existing, EDGE_HEAD | EDGE_TAIL);
            }
            self.track_boundary_chunks = true;
        }
    }

    /// Marks directional boundary flags for `chunk_ids` belonging to a multi-chunk row (`chunk_ids.len() > 1`).
    pub fn mark_boundary_chunks(&mut self, chunk_ids: &[u32]) {
        if chunk_ids.len() <= 1 {
            return;
        }
        self.has_any_boundary = true;
        for (i, &cid) in chunk_ids.iter().enumerate() {
            let idx = cid as usize;
            if idx >= MAX_PACK_CHUNKS {
                continue;
            }
            if idx >= self.boundary_edges.len() {
                self.boundary_edges.resize(idx + 1, 0);
            }
            if i + 1 < chunk_ids.len() {
                self.boundary_edges[idx] |= EDGE_TAIL;
            }
            if i > 0 {
                self.boundary_edges[idx] |= EDGE_HEAD;
            }
        }
    }

    /// Unconditionally marks a single `chunk_id` as needing both head and tail boundary edges.
    pub fn mark_boundary_chunk(&mut self, chunk_id: u32) {
        self.mark_boundary_chunk_edges(chunk_id, true, true);
    }

    /// Marks directional boundary edge flags (`has_head`, `has_tail`) for `chunk_id`.
    pub fn mark_boundary_chunk_edges(&mut self, chunk_id: u32, has_head: bool, has_tail: bool) {
        if !has_head && !has_tail {
            return;
        }
        self.has_any_boundary = true;
        let idx = chunk_id as usize;
        if idx >= MAX_PACK_CHUNKS {
            return;
        }
        if idx >= self.boundary_edges.len() {
            self.boundary_edges.resize(idx + 1, 0);
        }
        if has_head {
            self.boundary_edges[idx] |= EDGE_HEAD;
        }
        if has_tail {
            self.boundary_edges[idx] |= EDGE_TAIL;
        }
    }

    /// Looks up a previously interned cumulative JSON-array prefix across batches/files.
    pub(crate) fn lookup_prefix(&self, bytes: &[u8]) -> Option<(usize, &[(u16, u32)])> {
        if self.prefix_cache.is_empty() || bytes.len() < 128 {
            return None;
        }
        let head_hash = fast_head_hash_128(bytes);
        let slot = (head_hash as usize) & 4095;
        let entry = self.prefix_cache[slot].as_ref()?;
        let plen = entry.prefix_len as usize;
        if entry.head_hash != head_hash || bytes.len() <= plen + 1 || bytes[plen] != b',' {
            return None;
        }
        let digest = blake3::hash(&bytes[..plen]);
        if *digest.as_bytes() == entry.prefix_blake3 {
            Some((plen, &entry.prefix_refs))
        } else {
            None
        }
    }

    /// Stores a verified cumulative JSON-array prefix in the cross-file cache.
    pub(crate) fn insert_prefix(&mut self, prefix: &[u8], prefix_refs: &[(u16, u32)]) {
        if prefix.len() < 128 {
            return;
        }
        let Ok(prefix_len) = u32::try_from(prefix.len()) else {
            return;
        };
        if self.prefix_cache.is_empty() {
            self.prefix_cache = vec![None; 4096];
        }
        let head_hash = fast_head_hash_128(prefix);
        let slot = (head_hash as usize) & 4095;
        let prefix_blake3 = *blake3::hash(prefix).as_bytes();
        self.prefix_cache[slot] = Some(PackPrefixEntry {
            head_hash,
            prefix_len,
            prefix_blake3,
            prefix_refs: prefix_refs.to_vec(),
        });
    }

    /// Returns the 128-bit pack identifier.
    pub fn pack_id(&self) -> [u8; 16] {
        self.pack_id
    }

    /// Interns `bytes` using BLAKE3-128 content addressing, returning its unique `chunk_id`.
    pub fn intern_chunk(&mut self, bytes: &[u8]) -> Result<u32, FormatError> {
        if bytes.len() > MAX_FRAME_RAW_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "chunk length exceeds MAX_FRAME_RAW_BYTES",
            });
        }
        if (self.cur_is_bypass || self.cur_min_savings_pct != 0) && !self.cur_chunks.is_empty() {
            self.flush_current_frame()?;
        }
        self.cur_is_bypass = false;
        self.cur_min_savings_pct = 0;

        let hash = blake3::hash(bytes);
        let mut hash16 = [0u8; 16];
        hash16.copy_from_slice(&hash.as_bytes()[..16]);

        if let Some(&existing_id) = self.dedup.get(&hash16) {
            if !bytes.is_empty()
                && let Some((head, tail)) = self.edges.get_mut(existing_id as usize)
                && head.len == 0
                && tail.len == 0
            {
                *head = InlineEdge::from_slice(&bytes[..bytes.len().min(EDGE_LEN)]);
                *tail = InlineEdge::from_slice(&bytes[bytes.len().saturating_sub(EDGE_LEN)..]);
            }
            self.dedup_hits = self.dedup_hits.saturating_add(1);
            return Ok(existing_id);
        }

        let total_chunks = self.chunk_locs.len()
            + self.pre_dict_chunk_count
            + self.pending_frame_chunks
            + self.cur_chunks.len();
        if total_chunks >= MAX_PACK_CHUNKS {
            return Err(FormatError::BoundsExceeded {
                reason: "pack chunk count exceeds MAX_PACK_CHUNKS",
            });
        }
        let chunk_id = u32::try_from(total_chunks).map_err(|_| FormatError::BoundsExceeded {
            reason: "chunk_id overflows u32",
        })?;

        let target = self.effective_target_frame_raw_bytes.max(1);
        if !self.cur_raw.is_empty() && self.cur_raw.len().saturating_add(bytes.len()) > target {
            self.flush_current_frame()?;
        }

        let offset_in_frame =
            u32::try_from(self.cur_raw.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "chunk offset_in_frame overflows u32",
            })?;
        let raw_len = u32::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "chunk raw_len overflows u32",
        })?;

        self.cur_raw.extend_from_slice(bytes);
        let head = InlineEdge::from_slice(&bytes[..bytes.len().min(EDGE_LEN)]);
        let tail = InlineEdge::from_slice(&bytes[bytes.len().saturating_sub(EDGE_LEN)..]);

        self.cur_chunks.push(PendingChunk {
            hash16,
            offset_in_frame,
            raw_len,
            head,
            tail,
        });
        self.dedup.insert(hash16, chunk_id);
        self.raw_chunk_bytes = self.raw_chunk_bytes.saturating_add(bytes.len() as u64);

        if self.cur_raw.len() >= target {
            self.flush_current_frame()?;
        }

        Ok(chunk_id)
    }

    /// Appends a normal indexed chunk without BLAKE3 content-addressed deduplication,
    /// guaranteeing sequential `chunk_id` assignment (`0..chunk_count`). Used by offline repackers.
    pub fn append_indexed_chunk_no_dedup(&mut self, bytes: &[u8]) -> Result<u32, FormatError> {
        if bytes.len() > MAX_FRAME_RAW_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "chunk length exceeds MAX_FRAME_RAW_BYTES",
            });
        }
        if (self.cur_is_bypass || self.cur_min_savings_pct != 0) && !self.cur_chunks.is_empty() {
            self.flush_current_frame()?;
        }
        self.cur_is_bypass = false;
        self.cur_min_savings_pct = 0;

        let hash16 = if self.options.emit_hash_table {
            let hash = blake3::hash(bytes);
            let mut h = [0u8; 16];
            h.copy_from_slice(&hash.as_bytes()[..16]);
            h
        } else {
            [0u8; 16]
        };

        let total_chunks = self.chunk_locs.len()
            + self.pre_dict_chunk_count
            + self.pending_frame_chunks
            + self.cur_chunks.len();
        if total_chunks >= MAX_PACK_CHUNKS {
            return Err(FormatError::BoundsExceeded {
                reason: "pack chunk count exceeds MAX_PACK_CHUNKS",
            });
        }
        let chunk_id = u32::try_from(total_chunks).map_err(|_| FormatError::BoundsExceeded {
            reason: "chunk_id overflows u32",
        })?;

        let target = self.effective_target_frame_raw_bytes.max(1);
        if !self.cur_raw.is_empty() && self.cur_raw.len().saturating_add(bytes.len()) > target {
            self.flush_current_frame()?;
        }

        let offset_in_frame =
            u32::try_from(self.cur_raw.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "chunk offset_in_frame overflows u32",
            })?;
        let raw_len = u32::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "chunk raw_len overflows u32",
        })?;

        self.cur_raw.extend_from_slice(bytes);
        let head = InlineEdge::from_slice(&bytes[..bytes.len().min(EDGE_LEN)]);
        let tail = InlineEdge::from_slice(&bytes[bytes.len().saturating_sub(EDGE_LEN)..]);

        self.cur_chunks.push(PendingChunk {
            hash16,
            offset_in_frame,
            raw_len,
            head,
            tail,
        });
        self.raw_chunk_bytes = self.raw_chunk_bytes.saturating_add(bytes.len() as u64);

        if self.cur_raw.len() >= target {
            self.flush_current_frame()?;
        }

        Ok(chunk_id)
    }

    /// Appends a raw chunk directly in `W4` bypass mode: skips CDC chunking,
    /// deduplication map lookup, and trigram bloom extraction, while compressing
    /// frames with `Codec::Zstd` (automatically falling back to `Codec::None` if incompressible).
    pub fn append_raw_bypass(&mut self, bytes: &[u8]) -> Result<u32, FormatError> {
        self.append_raw_bypass_with_edge(bytes, true)
    }

    /// Appends a raw chunk in `W4` bypass mode, optionally recording `EdgeTable` head/tail slices.
    pub fn append_raw_bypass_with_edge(
        &mut self,
        bytes: &[u8],
        record_edge: bool,
    ) -> Result<u32, FormatError> {
        if bytes.len() > MAX_FRAME_RAW_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "chunk length exceeds MAX_FRAME_RAW_BYTES",
            });
        }
        if (!self.cur_is_bypass || self.cur_min_savings_pct != 0) && !self.cur_chunks.is_empty() {
            self.flush_current_frame()?;
        }
        if !self.dict_decided {
            self.dict_decided = true;
        }
        if !self.pre_dict_frames.is_empty() {
            self.flush_pre_dict_without_dict()?;
        }
        self.cur_is_bypass = true;
        self.cur_min_savings_pct = 0;

        let total_chunks = self.chunk_locs.len()
            + self.pre_dict_chunk_count
            + self.pending_frame_chunks
            + self.cur_chunks.len();
        if total_chunks >= MAX_PACK_CHUNKS {
            return Err(FormatError::BoundsExceeded {
                reason: "pack chunk count exceeds MAX_PACK_CHUNKS",
            });
        }
        let chunk_id = u32::try_from(total_chunks).map_err(|_| FormatError::BoundsExceeded {
            reason: "chunk_id overflows u32",
        })?;

        let target = self.options.target_frame_raw_bytes.max(1);
        if !self.cur_raw.is_empty() && self.cur_raw.len().saturating_add(bytes.len()) > target {
            self.flush_current_frame()?;
        }

        let offset_in_frame =
            u32::try_from(self.cur_raw.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "chunk offset_in_frame overflows u32",
            })?;
        let raw_len = u32::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "chunk raw_len overflows u32",
        })?;

        let hash = blake3::hash(bytes);
        let mut hash16 = [0u8; 16];
        hash16.copy_from_slice(&hash.as_bytes()[..16]);

        self.cur_raw.extend_from_slice(bytes);
        let (head, tail) = if record_edge {
            (
                InlineEdge::from_slice(&bytes[..bytes.len().min(EDGE_LEN)]),
                InlineEdge::from_slice(&bytes[bytes.len().saturating_sub(EDGE_LEN)..]),
            )
        } else {
            (InlineEdge::empty(), InlineEdge::empty())
        };

        self.cur_chunks.push(PendingChunk {
            hash16,
            offset_in_frame,
            raw_len,
            head,
            tail,
        });
        self.raw_chunk_bytes = self.raw_chunk_bytes.saturating_add(bytes.len() as u64);
        self.bypass_raw_bytes = self.bypass_raw_bytes.saturating_add(bytes.len() as u64);

        if self.cur_raw.len() >= target {
            self.flush_current_frame()?;
        }

        Ok(chunk_id)
    }

    /// Appends a binary blob using bypass framing (`min_savings_pct = 12`, no CDC/dedup/trigrams/edges).
    ///
    /// Blobs `< BLOB_DEDICATED_FRAME_BYTES` (`32 KiB`) batch into `BLOB_SMALL_FRAME_TARGET_BYTES`
    /// (`64 KiB`) frames. Blobs `>= 32 KiB` are split into slices of at most `BLOB_MAX_CHUNK_BYTES`
    /// (`4 MiB`), each emitted in its own dedicated 1-chunk `PF` frame for single-GET random access.
    pub fn append_blob(&mut self, bytes: &[u8]) -> Result<Vec<u32>, FormatError> {
        if bytes.len() > MAX_ROW_PAYLOAD_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "blob payload exceeds MAX_ROW_PAYLOAD_BYTES",
            });
        }

        if bytes.len() < BLOB_DEDICATED_FRAME_BYTES {
            if (!self.cur_is_bypass || self.cur_min_savings_pct != BLOB_MIN_SAVINGS_PCT)
                && !self.cur_chunks.is_empty()
            {
                self.flush_current_frame()?;
            }
            if !self.dict_decided {
                self.dict_decided = true;
            }
            if !self.pre_dict_frames.is_empty() {
                self.flush_pre_dict_without_dict()?;
            }
            self.cur_is_bypass = true;
            self.cur_min_savings_pct = BLOB_MIN_SAVINGS_PCT;

            let total_chunks = self.chunk_locs.len()
                + self.pre_dict_chunk_count
                + self.pending_frame_chunks
                + self.cur_chunks.len();
            if total_chunks >= MAX_PACK_CHUNKS {
                return Err(FormatError::BoundsExceeded {
                    reason: "pack chunk count exceeds MAX_PACK_CHUNKS",
                });
            }
            let chunk_id =
                u32::try_from(total_chunks).map_err(|_| FormatError::BoundsExceeded {
                    reason: "chunk_id overflows u32",
                })?;

            if !self.cur_raw.is_empty()
                && self.cur_raw.len().saturating_add(bytes.len()) > BLOB_SMALL_FRAME_TARGET_BYTES
            {
                self.flush_current_frame()?;
            }

            let offset_in_frame =
                u32::try_from(self.cur_raw.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "chunk offset_in_frame overflows u32",
                })?;
            let raw_len = u32::try_from(bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "chunk raw_len overflows u32",
            })?;

            let hash = blake3::hash(bytes);
            let mut hash16 = [0u8; 16];
            hash16.copy_from_slice(&hash.as_bytes()[..16]);

            self.cur_raw.extend_from_slice(bytes);
            self.cur_chunks.push(PendingChunk {
                hash16,
                offset_in_frame,
                raw_len,
                head: InlineEdge::empty(),
                tail: InlineEdge::empty(),
            });
            self.raw_chunk_bytes = self.raw_chunk_bytes.saturating_add(bytes.len() as u64);

            if self.cur_raw.len() >= BLOB_SMALL_FRAME_TARGET_BYTES {
                self.flush_current_frame()?;
            }
            return Ok(vec![chunk_id]);
        }

        // Large blob (>= 32 KiB): flush any open frame/pre-dict frames first, then emit
        // one dedicated 1-chunk bypass PF frame per <= 4 MiB slice.
        if !self.cur_chunks.is_empty() {
            self.flush_current_frame()?;
        }
        if !self.dict_decided {
            self.dict_decided = true;
        }
        if !self.pre_dict_frames.is_empty() {
            self.flush_pre_dict_without_dict()?;
        }
        self.cur_is_bypass = true;
        self.cur_min_savings_pct = BLOB_MIN_SAVINGS_PCT;

        let mut cids = Vec::with_capacity(bytes.len().div_ceil(BLOB_MAX_CHUNK_BYTES));
        for slice in bytes.chunks(BLOB_MAX_CHUNK_BYTES) {
            let total_chunks = self.chunk_locs.len()
                + self.pre_dict_chunk_count
                + self.pending_frame_chunks
                + self.cur_chunks.len();
            if total_chunks >= MAX_PACK_CHUNKS {
                return Err(FormatError::BoundsExceeded {
                    reason: "pack chunk count exceeds MAX_PACK_CHUNKS",
                });
            }
            let chunk_id =
                u32::try_from(total_chunks).map_err(|_| FormatError::BoundsExceeded {
                    reason: "chunk_id overflows u32",
                })?;
            let raw_len = u32::try_from(slice.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "chunk raw_len overflows u32",
            })?;

            let hash = blake3::hash(slice);
            let mut hash16 = [0u8; 16];
            hash16.copy_from_slice(&hash.as_bytes()[..16]);

            self.cur_raw.extend_from_slice(slice);
            self.cur_chunks.push(PendingChunk {
                hash16,
                offset_in_frame: 0,
                raw_len,
                head: InlineEdge::empty(),
                tail: InlineEdge::empty(),
            });
            self.raw_chunk_bytes = self.raw_chunk_bytes.saturating_add(slice.len() as u64);
            self.flush_current_frame()?;
            cids.push(chunk_id);
        }
        Ok(cids)
    }

    /// Appends a pre-compressed `PF` frame verbatim without decompressing or recompressing.
    ///
    /// Used by `gdpr_rewrite_day` and `gdpr_rewrite_single_file_streaming` for 100%-live frames.
    /// `chunks` carries `(offset_in_frame, raw_len)` per chunk; `hashes` is required when
    /// `options.emit_hash_table == true` and optional otherwise. Returns the newly assigned
    /// `chunk_id`s in the same order as `chunks`.
    pub fn append_raw_frame(
        &mut self,
        raw_frame_bytes: &[u8],
        entry: FrameEntry,
        chunks: &[(u32, u32)],
        hashes: Option<&[[u8; 16]]>,
        _filter_bytes: &[u8],
        edges: &[(Vec<u8>, Vec<u8>)],
    ) -> Result<Vec<u32>, FormatError> {
        if !self.cur_chunks.is_empty() {
            self.flush_current_frame()?;
        }
        if !self.dict_decided {
            self.dict_decided = true;
        }
        if !self.pre_dict_frames.is_empty() {
            self.flush_pre_dict_without_dict()?;
        }
        if !self.pending_frames.is_empty() {
            self.flush_pending_frames()?;
        }
        self.cur_is_bypass = false;
        self.cur_min_savings_pct = 0;
        if chunks.len() != entry.chunk_count as usize || edges.len() != chunks.len() {
            return Err(FormatError::Corrupt {
                reason: "append_raw_frame chunk count mismatch",
            });
        }
        if self.options.emit_hash_table {
            let Some(hs) = hashes else {
                return Err(FormatError::Corrupt {
                    reason: "append_raw_frame requires hashes when emit_hash_table is enabled",
                });
            };
            if hs.len() != chunks.len() {
                return Err(FormatError::Corrupt {
                    reason: "append_raw_frame hashes length mismatch",
                });
            }
        } else if let Some(hs) = hashes
            && hs.len() != chunks.len()
        {
            return Err(FormatError::Corrupt {
                reason: "append_raw_frame hashes length mismatch",
            });
        }
        if entry.flags & PACK_FRAME_FLAG_USES_DICT != 0 {
            return Err(FormatError::Corrupt {
                reason: "cannot append raw dict-compressed frame without dict",
            });
        }
        if raw_frame_bytes.len() < PACK_FRAME_HEADER_LEN {
            return Err(FormatError::Corrupt {
                reason: "raw frame shorter than PF header",
            });
        }
        if raw_frame_bytes[0..2] != PACK_FRAME_MAGIC {
            return Err(FormatError::Corrupt {
                reason: "invalid PF magic in append_raw_frame",
            });
        }
        let header_codec = Codec::from_u8(raw_frame_bytes[2])?;
        let header_flags = raw_frame_bytes[3];
        let header_raw_len = read_u32_le(raw_frame_bytes, 4);
        let header_stored_len = read_u32_le(raw_frame_bytes, 8);
        let header_crc = read_u32_le(raw_frame_bytes, 12);

        if header_codec != entry.codec
            || header_flags != entry.flags
            || header_raw_len != entry.raw_len
            || header_stored_len != entry.stored_len
            || header_crc != entry.crc32c
        {
            return Err(FormatError::Corrupt {
                reason: "raw frame PF header does not match FrameEntry",
            });
        }
        let expected_total = PACK_FRAME_HEADER_LEN
            .checked_add(entry.stored_len as usize)
            .ok_or(FormatError::BoundsExceeded {
                reason: "raw frame length overflow",
            })?;
        if raw_frame_bytes.len() != expected_total {
            return Err(FormatError::Corrupt {
                reason: "raw frame length does not match FrameEntry stored_len",
            });
        }
        let actual_crc = pack_frame_crc(
            &raw_frame_bytes[0..12],
            &raw_frame_bytes[PACK_FRAME_HEADER_LEN..],
        );
        if actual_crc != entry.crc32c {
            return Err(FormatError::ChecksumMismatch {
                context: "append_raw_frame payload",
            });
        }
        if (entry.raw_len as usize) > MAX_FRAME_RAW_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "raw frame exceeds MAX_FRAME_RAW_BYTES",
            });
        }

        if self.frames.len() >= MAX_PACK_FRAMES {
            return Err(FormatError::BoundsExceeded {
                reason: "pack frame count exceeds MAX_PACK_FRAMES",
            });
        }
        if self.chunk_locs.len().saturating_add(chunks.len()) > MAX_PACK_CHUNKS {
            return Err(FormatError::BoundsExceeded {
                reason: "pack chunk count exceeds MAX_PACK_CHUNKS",
            });
        }

        for (&(off, len), (head, tail)) in chunks.iter().zip(edges.iter()) {
            let end = off.checked_add(len).ok_or(FormatError::BoundsExceeded {
                reason: "chunk span overflows u32",
            })?;
            if end > entry.raw_len {
                return Err(FormatError::Corrupt {
                    reason: "chunk offset + len exceeds frame raw_len",
                });
            }
            if head.len() > EDGE_LEN || tail.len() > EDGE_LEN {
                return Err(FormatError::Corrupt {
                    reason: "edge table entry exceeds EDGE_LEN",
                });
            }
        }

        self.apply_1mib_boundary_guard(raw_frame_bytes.len())?;
        let frame_offset = self.written_len;
        self.out.write_all(raw_frame_bytes)?;
        self.written_len = self
            .written_len
            .saturating_add(raw_frame_bytes.len() as u64);
        self.stored_frame_bytes = self
            .stored_frame_bytes
            .saturating_add(raw_frame_bytes.len() as u64);

        let frame_id =
            u32::try_from(self.frames.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "frame_id overflows u32",
            })?;
        if self.options.enable_trigram_skip {
            self.unindexed_frames.push(frame_id);
        }
        let first_chunk_id =
            u32::try_from(self.chunk_locs.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "first_chunk_id overflows u32",
            })?;

        self.frames.push(FrameEntry {
            offset: frame_offset,
            stored_len: entry.stored_len,
            raw_len: entry.raw_len,
            codec: entry.codec,
            flags: entry.flags,
            dict_id: entry.dict_id,
            first_chunk_id,
            chunk_count: entry.chunk_count,
            filter_off: 0,
            filter_len: 0,
            crc32c: entry.crc32c,
        });

        let mut remapped = Vec::with_capacity(chunks.len());
        for (idx, (&(offset_in_frame, raw_len), (head, tail))) in
            chunks.iter().zip(edges.iter()).enumerate()
        {
            let chunk_id =
                u32::try_from(self.chunk_locs.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "chunk_id overflows u32",
                })?;
            self.chunk_locs.push(ChunkLoc {
                frame_id,
                offset_in_frame,
                raw_len,
            });
            if let Some(hs) = hashes {
                let hash16 = hs[idx];
                if self.options.emit_hash_table {
                    self.hashes.push(hash16);
                }
                if raw_len == 0 || (!head.is_empty() && !tail.is_empty()) {
                    self.dedup.entry(hash16).or_insert(chunk_id);
                }
            }
            self.edges
                .push((InlineEdge::from_slice(head), InlineEdge::from_slice(tail)));
            self.raw_chunk_bytes = self.raw_chunk_bytes.saturating_add(u64::from(raw_len));
            remapped.push(chunk_id);
        }

        Ok(remapped)
    }

    /// Finalizes the `.ctpk` stream, flushes `out`, and returns `(out, PackWriteStats)`.
    pub fn finish_into_inner(mut self) -> Result<(W, PackWriteStats), FormatError> {
        if !self.cur_chunks.is_empty() {
            self.flush_current_frame()?;
        }
        if !self.dict_decided {
            self.dict_decided = true;
        }
        if !self.pre_dict_frames.is_empty() {
            self.flush_pre_dict_without_dict()?;
        }
        if !self.pending_frames.is_empty() {
            self.flush_pending_frames()?;
        }
        self.cur_is_bypass = false;
        self.cur_min_savings_pct = 0;

        let frame_count =
            u32::try_from(self.frames.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "frame_count overflows u32",
            })?;
        let chunk_count =
            u32::try_from(self.chunk_locs.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "chunk_count overflows u32",
            })?;

        let mut cur_off = self.written_len;

        // 1. ChunkHashTable (compaction-only: [[u8; 16]; chunk_count] || crc32c: u32)
        let (hash_table_off, hash_table_bytes) =
            if self.options.emit_hash_table && !self.hashes.is_empty() {
                let off = cur_off;
                let hash_bytes_len = self.hashes.len().saturating_mul(16);
                let mut bytes = Vec::with_capacity(hash_bytes_len.saturating_add(4));
                for h in &self.hashes {
                    bytes.extend_from_slice(h);
                }
                let crc = crc32c::crc32c(&bytes);
                bytes.extend_from_slice(&crc.to_le_bytes());
                cur_off = cur_off.saturating_add(bytes.len() as u64);
                (off, bytes)
            } else {
                (0u64, Vec::new())
            };

        // 2. EdgeTable (one or more back-to-back Zstd-3 compressed `PF` frames, <= 64 MiB raw each)
        let mut edge_framed = Vec::new();
        let emit_edge_table =
            !self.edges.is_empty() && (!self.track_boundary_chunks || self.has_any_boundary);
        let (edge_table_off, edge_table_len) = if emit_edge_table {
            let cap = if self.track_boundary_chunks {
                self.edges.len().saturating_mul(2)
            } else {
                self.edges.len().saturating_mul(16)
            }
            .min(MAX_BLOCK_RAW_BYTES);
            let mut raw_edges = Vec::with_capacity(cap);
            let edge_codec = default_edge_codec();
            for (cid, (head, tail)) in self.edges.iter().enumerate() {
                let flags = self.boundary_edges.get(cid).copied().unwrap_or(0);
                let write_head = !self.track_boundary_chunks || (flags & EDGE_HEAD) != 0;
                let write_tail = !self.track_boundary_chunks || (flags & EDGE_TAIL) != 0;
                let entry_len = 2
                    + if write_head { head.as_slice().len() } else { 0 }
                    + if write_tail { tail.as_slice().len() } else { 0 };
                if !raw_edges.is_empty() && raw_edges.len() + entry_len > MAX_BLOCK_RAW_BYTES {
                    write_framed_pack_frame_with_limit(
                        &raw_edges,
                        edge_codec,
                        0,
                        self.options.zstd_level,
                        MAX_BLOCK_RAW_BYTES,
                        &mut edge_framed,
                    )?;
                    raw_edges.clear();
                }
                if write_head {
                    let hs = head.as_slice();
                    raw_edges.push(hs.len() as u8);
                    raw_edges.extend_from_slice(hs);
                } else {
                    raw_edges.push(0);
                }
                if write_tail {
                    let ts = tail.as_slice();
                    raw_edges.push(ts.len() as u8);
                    raw_edges.extend_from_slice(ts);
                } else {
                    raw_edges.push(0);
                }
            }
            if !raw_edges.is_empty() {
                write_framed_pack_frame_with_limit(
                    &raw_edges,
                    edge_codec,
                    0,
                    self.options.zstd_level,
                    MAX_BLOCK_RAW_BYTES,
                    &mut edge_framed,
                )?;
            }
            let len =
                u32::try_from(edge_framed.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "edge table exceeds u32",
                })?;
            let off = cur_off;
            cur_off = cur_off.saturating_add(u64::from(len));
            (off, len)
        } else {
            (0u64, 0u32)
        };

        // 3. PostingIndex (`PB02` buckets) + TrigramSkipSection (`TS03`: 28 B header + optional Zstd body + 4 B CRC32C)
        let unit_count = match self.options.posting_granularity {
            PackPostingGranularity::Frame => frame_count,
            PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid => chunk_count,
            PackPostingGranularity::Block16 => chunk_count.div_ceil(16),
        };
        // High-entropy / bypass-dominated pack: omit TS03/PB02/EB01 cleanly using existing
        // PACK_FLAG_HAS_TRIGRAM == 0 && PACK_FLAG_HAS_POSTING == 0 so readers stream frames
        // in 1 parallel wave instead of running 3 useless index RTTs.
        // Gated strictly on byte majority so mixed packs with tiny bypass payloads retain TS03.
        let omit_high_entropy_index = self.bypass_raw_bytes > 0
            && self.bypass_raw_bytes.saturating_mul(2) >= self.raw_chunk_bytes;
        if omit_high_entropy_index {
            self.posting_builder = None;
        }
        let mut posting_bytes = Vec::new();
        let mut trigram_section = Vec::new();
        let (trigram_off, trigram_len, posting_len, compact_trigram_bloom) = if let Some(builder) =
            self.posting_builder.take()
        {
            let chunk_to_frame: Vec<u32> =
                if self.options.posting_granularity == PackPostingGranularity::Hybrid {
                    self.chunk_locs.iter().map(|c| c.frame_id).collect()
                } else {
                    Vec::new()
                };
            let pack_bloom_bytes = if !self.unindexed_frames.is_empty() {
                0
            } else if self.stored_frame_bytes >= 2 * 1024 * 1024 {
                32_768
            } else if self.stored_frame_bytes >= 512 * 1024 {
                16_384
            } else if self.stored_frame_bytes >= 64 * 1024 {
                4_096
            } else {
                1_024
            };
            let (mut p_bytes, posting_meta, pack_bloom) = builder.finish(
                unit_count,
                frame_count,
                &chunk_to_frame,
                pack_bloom_bytes,
                self.options.write_threads,
            )?;
            if p_bytes.is_empty() || p_bytes.len() > MAX_POSTING_INDEX_BYTES {
                (0u64, 0u32, 0u32, None)
            } else {
                let edge_bytes: usize = if self.track_boundary_chunks && !self.has_any_boundary {
                    0
                } else if self.stored_frame_bytes >= 2 * 1024 * 1024 {
                    8_192
                } else {
                    4_096
                };
                let actual_pack_bloom_bytes = pack_bloom.as_ref().map_or(0, |b| b.as_bytes().len());
                let offsets_bytes = posting_meta.bucket_offsets.len().saturating_mul(4);
                let unindexed_bytes =
                    4usize.saturating_add(self.unindexed_frames.len().saturating_mul(4));
                let raw_body_cap = edge_bytes
                    .saturating_mul(2)
                    .saturating_add(actual_pack_bloom_bytes)
                    .saturating_add(offsets_bytes)
                    .saturating_add(unindexed_bytes);
                struct BuiltEdgePosting {
                    min_middle_chunk_raw_len: u32,
                    tail_p_bytes: Vec<u8>,
                    tail_meta: PostingIndexMeta,
                    head_p_bytes: Vec<u8>,
                    head_meta: PostingIndexMeta,
                }
                let mut raw_body = Vec::with_capacity(raw_body_cap);
                let mut eb01_built: Option<BuiltEdgePosting> = None;
                if edge_bytes > 0 {
                    let mut edge_tail_bloom = TrigramBloom::new(edge_bytes);
                    let mut edge_head_bloom = TrigramBloom::new(edge_bytes);
                    let mut tail_pb = PostingBuilder::new(PackPostingGranularity::Chunk);
                    let mut head_pb = PostingBuilder::new(PackPostingGranularity::Chunk);
                    let mut min_middle_chunk_raw_len = u32::MAX;
                    let mut boundary_tail_count = 0usize;
                    let mut boundary_head_count = 0usize;
                    for (cid, (head, tail)) in self.edges.iter().enumerate() {
                        let flags = self.boundary_edges.get(cid).copied().unwrap_or(0);
                        let is_tail = !self.track_boundary_chunks || (flags & EDGE_TAIL) != 0;
                        let is_head = !self.track_boundary_chunks || (flags & EDGE_HEAD) != 0;
                        if is_tail {
                            boundary_tail_count += 1;
                            edge_tail_bloom.insert_bytes_ilike_folded(tail.as_slice());
                            tail_pb.push_bytes_ilike_folded(cid as u32, tail.as_slice());
                        }
                        if is_head {
                            boundary_head_count += 1;
                            edge_head_bloom.insert_bytes_ilike_folded(head.as_slice());
                            head_pb.push_bytes_ilike_folded(cid as u32, head.as_slice());
                        }
                        if is_tail && is_head {
                            min_middle_chunk_raw_len =
                                min_middle_chunk_raw_len.min(self.chunk_locs[cid].raw_len);
                        }
                    }
                    raw_body.extend_from_slice(edge_tail_bloom.as_bytes());
                    raw_body.extend_from_slice(edge_head_bloom.as_bytes());

                    let eb01_opts = |boundary_count: usize| -> PostingFinishOptions {
                        let dense = (boundary_count * 35 / 100).max(16).min(boundary_count);
                        let allow_bitset = boundary_count.saturating_mul(4) >= chunk_count as usize;
                        PostingFinishOptions {
                            forced_buckets: Some(EB01_NUM_BUCKETS),
                            dense_threshold_override: Some(dense),
                            allow_unit_bitset: allow_bitset,
                        }
                    };
                    let (tail_p_bytes, tail_meta, _) = tail_pb.finish_with_options(
                        chunk_count,
                        frame_count,
                        &chunk_to_frame,
                        0,
                        self.options.write_threads,
                        eb01_opts(boundary_tail_count),
                    )?;
                    let (head_p_bytes, head_meta, _) = head_pb.finish_with_options(
                        chunk_count,
                        frame_count,
                        &chunk_to_frame,
                        0,
                        self.options.write_threads,
                        eb01_opts(boundary_head_count),
                    )?;
                    eb01_built = Some(BuiltEdgePosting {
                        min_middle_chunk_raw_len,
                        tail_p_bytes,
                        tail_meta,
                        head_p_bytes,
                        head_meta,
                    });
                }
                if let Some(ref bloom) = pack_bloom {
                    raw_body.extend_from_slice(bloom.as_bytes());
                }
                for &off in &posting_meta.bucket_offsets {
                    raw_body.extend_from_slice(&off.to_le_bytes());
                }
                let unindexed_count = u32::try_from(self.unindexed_frames.len()).map_err(|_| {
                    FormatError::BoundsExceeded {
                        reason: "TS03 unindexed_count overflows u32",
                    }
                })?;
                raw_body.extend_from_slice(&unindexed_count.to_le_bytes());
                for &fid in &self.unindexed_frames {
                    raw_body.extend_from_slice(&fid.to_le_bytes());
                }

                let mut has_edge_posting = false;
                if let Some(BuiltEdgePosting {
                    min_middle_chunk_raw_len,
                    tail_p_bytes,
                    tail_meta,
                    head_p_bytes,
                    head_meta,
                }) = eb01_built
                {
                    let eb01_dir_len = 16 + (usize::from(EB01_NUM_BUCKETS) + 1) * 8;
                    if tail_meta.num_buckets == EB01_NUM_BUCKETS
                        && head_meta.num_buckets == EB01_NUM_BUCKETS
                        && p_bytes
                            .len()
                            .saturating_add(tail_p_bytes.len())
                            .saturating_add(head_p_bytes.len())
                            <= MAX_POSTING_INDEX_BYTES
                        && raw_body.len().saturating_add(eb01_dir_len) <= MAX_BLOOM_BYTES
                    {
                        let edge_tail_base_rel = p_bytes.len() as u32;
                        p_bytes.extend_from_slice(&tail_p_bytes);
                        let edge_head_base_rel = p_bytes.len() as u32;
                        p_bytes.extend_from_slice(&head_p_bytes);
                        raw_body.extend_from_slice(&min_middle_chunk_raw_len.to_le_bytes());
                        raw_body.extend_from_slice(&edge_tail_base_rel.to_le_bytes());
                        raw_body.extend_from_slice(&tail_meta.num_buckets.to_le_bytes());
                        raw_body.extend_from_slice(&head_meta.num_buckets.to_le_bytes());
                        raw_body.extend_from_slice(&edge_head_base_rel.to_le_bytes());
                        for &off in &tail_meta.bucket_offsets {
                            raw_body.extend_from_slice(&off.to_le_bytes());
                        }
                        for &off in &head_meta.bucket_offsets {
                            raw_body.extend_from_slice(&off.to_le_bytes());
                        }
                        has_edge_posting = true;
                    }
                }

                if raw_body.len() > MAX_BLOOM_BYTES {
                    (0u64, 0u32, 0u32, None)
                } else {
                    let uncompressed_body_len =
                        u32::try_from(raw_body.len()).map_err(|_| FormatError::BoundsExceeded {
                            reason: "TS03 uncompressed body length overflows u32",
                        })?;
                    let eb01_flag = if has_edge_posting {
                        TS03_FLAG_HAS_EDGE_POSTING
                    } else {
                        0u16
                    };
                    #[cfg(not(miri))]
                    let (ts_flags, stored_body) = {
                        let (c, s) =
                            compress_guarded(&raw_body, Codec::Zstd, self.options.zstd_level)?;
                        if c == Codec::Zstd {
                            (TS03_FLAG_ZSTD | eb01_flag, s)
                        } else {
                            (eb01_flag, raw_body)
                        }
                    };
                    #[cfg(miri)]
                    let (ts_flags, stored_body) = (eb01_flag, raw_body);

                    let total_len = TS03_HEADER_LEN
                        .checked_add(stored_body.len())
                        .and_then(|n| n.checked_add(4))
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "TS03 trigram section size overflow",
                        })?;
                    if total_len > MAX_BLOOM_BYTES {
                        (0u64, 0u32, 0u32, None)
                    } else {
                        let tri_len =
                            u32::try_from(total_len).map_err(|_| FormatError::BoundsExceeded {
                                reason: "TS03 trigram section exceeds u32",
                            })?;
                        let post_len = u32::try_from(p_bytes.len()).map_err(|_| {
                            FormatError::BoundsExceeded {
                                reason: "PB02 posting index exceeds u32",
                            }
                        })?;
                        let compact_bloom = if let Some(ref bloom) = pack_bloom {
                            Some(bloom.fold_to(MAX_PACK_HINT_BLOOM_BYTES)?)
                        } else {
                            None
                        };
                        trigram_section.reserve(total_len);
                        trigram_section.extend_from_slice(&PACK_TRIGRAM_V3_MAGIC);
                        trigram_section.extend_from_slice(&ts_flags.to_le_bytes());
                        trigram_section.push(posting_meta.granularity as u8);
                        trigram_section.push(0u8); // reserved
                        trigram_section.extend_from_slice(&(edge_bytes as u32).to_le_bytes());
                        trigram_section
                            .extend_from_slice(&(actual_pack_bloom_bytes as u32).to_le_bytes());
                        trigram_section.extend_from_slice(&posting_meta.unit_count.to_le_bytes());
                        trigram_section.extend_from_slice(&posting_meta.num_buckets.to_le_bytes());
                        trigram_section.extend_from_slice(&0u16.to_le_bytes()); // reserved2
                        trigram_section.extend_from_slice(&uncompressed_body_len.to_le_bytes());
                        trigram_section.extend_from_slice(&stored_body);
                        let ts_crc = crc32c::crc32c(&trigram_section);
                        trigram_section.extend_from_slice(&ts_crc.to_le_bytes());

                        posting_bytes = p_bytes;
                        cur_off = cur_off.saturating_add(u64::from(post_len));
                        let tri_off = cur_off;
                        cur_off = cur_off.saturating_add(u64::from(tri_len));
                        (tri_off, tri_len, post_len, compact_bloom)
                    }
                }
            }
        } else {
            (0u64, 0u32, 0u32, None)
        };

        // 4. DictSection (optional `PF`-framed Zstd dictionary)
        let mut dict_framed = Vec::new();
        let (dict_off, dict_len) = if self.used_dict_in_any_frame
            && let Some(ref dict_bytes) = self.trained_dict
        {
            write_framed_pack_frame(
                dict_bytes,
                Codec::Zstd,
                0,
                self.options.zstd_level,
                &mut dict_framed,
            )?;
            let len =
                u32::try_from(dict_framed.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "dict section exceeds u32",
                })?;
            let off = cur_off;
            cur_off = cur_off.saturating_add(u64::from(len));
            (off, len)
        } else {
            (0u64, 0u32)
        };

        // 5. Pack TOC Body (SoA delta/varint encoded)
        let toc_raw = encode_pack_toc_soa(&self.frames, &self.chunk_locs)?;
        if toc_raw.len() > MAX_HOT_TAIL_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "pack TOC raw size exceeds MAX_HOT_TAIL_BYTES",
            });
        }
        let toc_raw_len =
            u32::try_from(toc_raw.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "toc_raw_len overflows u32",
            })?;

        let (toc_flag, toc_stored) = if self.options.compress_toc_lz4 {
            #[cfg(not(miri))]
            let try_zstd = self.options.codec == Codec::Zstd;
            #[cfg(miri)]
            let try_zstd = false;

            if try_zstd {
                let (c, s) = compress_guarded(&toc_raw, Codec::Zstd, self.options.zstd_level)?;
                if c == Codec::Zstd {
                    (PACK_FLAG_TOC_ZSTD, s)
                } else {
                    (0, toc_raw)
                }
            } else {
                let (c, s) = compress_guarded(&toc_raw, Codec::Lz4, 0)?;
                let flag = if c == Codec::Lz4 {
                    PACK_FLAG_TOC_LZ4
                } else {
                    0
                };
                (flag, s)
            }
        } else {
            (0, toc_raw)
        };
        let toc_stored_len = toc_stored
            .len()
            .checked_add(PACK_POSTSCRIPT_LEN)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(FormatError::BoundsExceeded {
                reason: "toc_stored_len overflows u32",
            })?;
        if (toc_stored_len as usize) > MAX_HOT_TAIL_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "pack TOC stored size exceeds MAX_HOT_TAIL_BYTES",
            });
        }
        let toc_crc32c = crc32c::crc32c(&toc_stored);

        let mut flags = toc_flag;
        if trigram_len > 0 {
            flags |= PACK_FLAG_HAS_TRIGRAM;
        }
        if posting_len > 0 {
            flags |= PACK_FLAG_HAS_POSTING;
        }
        if dict_len > 0 {
            flags |= PACK_FLAG_HAS_DICT;
        }

        let postscript = PackPostscript {
            toc_stored_len,
            toc_raw_len,
            format_version: FORMAT_VERSION,
            flags,
            required_features: 0,
            pack_id: self.pack_id,
            frame_count,
            chunk_count,
            hash_table_off,
            trigram_off,
            trigram_len,
            edge_table_len,
            edge_table_off,
            dict_off,
            dict_len,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
            posting_len,
            toc_crc32c,
        };
        let ps_bytes = postscript.encode();

        if !hash_table_bytes.is_empty() {
            self.out.write_all(&hash_table_bytes)?;
        }
        if !edge_framed.is_empty() {
            self.out.write_all(&edge_framed)?;
        }
        if !posting_bytes.is_empty() {
            self.out.write_all(&posting_bytes)?;
        }
        if !trigram_section.is_empty() {
            self.out.write_all(&trigram_section)?;
        }
        if !dict_framed.is_empty() {
            self.out.write_all(&dict_framed)?;
        }
        self.out.write_all(&toc_stored)?;
        self.out.write_all(&ps_bytes)?;

        let inline_toc = if trigram_len == 0
            && dict_len == 0
            && (toc_stored_len as usize) <= MAX_PACK_HINT_INLINE_TOC_BYTES
        {
            let mut buf = bytes::BytesMut::with_capacity(toc_stored_len as usize);
            buf.extend_from_slice(&toc_stored);
            buf.extend_from_slice(&ps_bytes);
            Some(buf.freeze())
        } else {
            None
        };

        let total_bytes = cur_off.saturating_add(u64::from(toc_stored_len));
        self.out.flush()?;

        Ok((
            self.out,
            PackWriteStats {
                pack_id: self.pack_id,
                total_bytes,
                frame_count,
                chunk_count,
                dedup_hits: self.dedup_hits,
                raw_chunk_bytes: self.raw_chunk_bytes,
                stored_frame_bytes: self.stored_frame_bytes,
                trigram_section_off: trigram_off,
                trigram_section_bytes: trigram_len,
                dict_section_off: dict_off,
                dict_section_bytes: dict_len,
                edge_table_bytes: edge_table_len,
                toc_stored_bytes: toc_stored_len,
                compact_trigram_bloom,
                inline_toc,
            },
        ))
    }

    fn apply_1mib_boundary_guard(&mut self, total_frame_len: usize) -> Result<(), FormatError> {
        let mib = S3_CACHE_BLOCK_BYTES;
        let cur_off = self.written_len;
        let pos_in_block = cur_off % mib;
        let remaining_in_block = (mib - pos_in_block) as usize;
        if remaining_in_block < BOUNDARY_GUARD_THRESHOLD
            && total_frame_len < BOUNDARY_GUARD_MAX_FRAME
            && (pos_in_block as usize) + total_frame_len > mib as usize
        {
            const ZEROS: [u8; 4096] = [0u8; 4096];
            let mut left = remaining_in_block;
            while left > 0 {
                let n = left.min(ZEROS.len());
                self.out.write_all(&ZEROS[..n])?;
                left -= n;
            }
            self.written_len = self.written_len.saturating_add(remaining_in_block as u64);
        }
        Ok(())
    }

    fn flush_current_frame(&mut self) -> Result<(), FormatError> {
        if self.cur_chunks.is_empty() {
            return Ok(());
        }
        if self.frames.len() + self.pre_dict_frames.len() + self.pending_frames.len()
            >= MAX_PACK_FRAMES
        {
            return Err(FormatError::BoundsExceeded {
                reason: "pack frame count exceeds MAX_PACK_FRAMES",
            });
        }

        let is_bypass = self.cur_is_bypass;
        let min_savings_pct = self.cur_min_savings_pct;
        if !is_bypass {
            self.observed_non_bypass_raw = self
                .observed_non_bypass_raw
                .saturating_add(self.cur_raw.len() as u64);
            self.observed_non_bypass_chunks = self
                .observed_non_bypass_chunks
                .saturating_add(self.cur_chunks.len() as u64);
        }

        if !is_bypass && self.enable_dict && !self.dict_decided {
            let raw = std::mem::take(&mut self.cur_raw);
            let chunks = std::mem::take(&mut self.cur_chunks);
            self.pre_dict_raw_bytes = self.pre_dict_raw_bytes.saturating_add(raw.len());
            self.pre_dict_chunk_count = self.pre_dict_chunk_count.saturating_add(chunks.len());
            self.pre_dict_frames.push((raw, chunks));

            let train_min_raw = if self.adaptive_prose_active {
                512 * 1024
            } else {
                DICT_TRAIN_MIN_RAW
            };
            if self.pre_dict_raw_bytes >= train_min_raw {
                self.train_and_flush_pre_dict_frames()?;
                self.maybe_decide_adaptive_frame_size()?;
            }
            return Ok(());
        }

        let raw = std::mem::take(&mut self.cur_raw);
        let chunks = std::mem::take(&mut self.cur_chunks);
        if self.options.write_threads > 1 {
            let per_thread_frames = if self.adaptive_prose_active { 8 } else { 4 };
            let batch_cap = self
                .options
                .write_threads
                .clamp(1, MAX_PARALLEL_THREADS)
                .saturating_mul(per_thread_frames);
            if !self.pending_frames.is_empty()
                && (self.pending_frames.len() >= batch_cap
                    || self.pending_frame_raw_bytes.saturating_add(raw.len())
                        > MAX_PENDING_RAW_BYTES)
            {
                self.flush_pending_frames()?;
            }
            self.pending_frame_chunks = self.pending_frame_chunks.saturating_add(chunks.len());
            self.pending_frame_raw_bytes = self.pending_frame_raw_bytes.saturating_add(raw.len());
            self.pending_frames
                .push((raw, chunks, is_bypass, min_savings_pct));
            if self.pending_frames.len() >= batch_cap
                || self.pending_frame_raw_bytes >= MAX_PENDING_RAW_BYTES
            {
                self.flush_pending_frames()?;
            }
        } else {
            self.encode_and_push_frame(&raw, chunks, is_bypass, min_savings_pct)?;
        }

        if !is_bypass {
            self.maybe_decide_adaptive_frame_size()?;
        }
        Ok(())
    }

    /// Deterministically adapts `effective_target_frame_raw_bytes` at most once per pack:
    /// - In opt-in `Frame`-granularity adaptive `16–64 KiB` (`adaptive`) or `16–32 KiB`
    ///   (`adaptive32` / `frame32` cap) mode (`adaptive_large_target.is_some()`), starts at `16 KiB`
    ///   (`ADAPTIVE_SMALL_FRAME_RAW_BYTES`) and ramps once after `ADAPTIVE_LARGE_PACK_RAW_THRESHOLD`
    ///   (`8 MiB`) of non-bypass frames to `64 KiB` (`ADAPTIVE_LARGE_FRAME_RAW_BYTES`) or `32 KiB`
    ///   (`FRAME32_CAP_BYTES`). The default `frame16` mode keeps a `16 KiB` cap throughout.
    /// - Otherwise (legacy `2 MiB` heuristic when `target_frame_raw_bytes == DEFAULT_TARGET_FRAME_RAW_BYTES`),
    ///   decides once after `DICT_TRAIN_MIN_RAW` (`2 MiB`) of non-bypass frames whether to adapt
    ///   `effective_target_frame_raw_bytes` from `256 KiB` to:
    ///   - `16 KiB` (+ auto-dict) for unique high-entropy prose streams (FineWeb),
    ///   - `512 KiB` for high-dedup streams (`2 * dedup_hits >= unique_chunks`, `>= 33%` dedup ratio, e.g. `W1_agents`),
    ///   - `128 KiB` for low-dedup non-prose streams (e.g. `W2` / `JSONBench`).
    ///
    /// Flushes `pending_frames` synchronously at this exact boundary so `1T` and `8T` inspect
    /// the identical committed frame set.
    fn maybe_decide_adaptive_frame_size(&mut self) -> Result<(), FormatError> {
        if let Some(large_target) = self.adaptive_large_target {
            if self.frame_size_decided
                || self.observed_non_bypass_raw < ADAPTIVE_LARGE_PACK_RAW_THRESHOLD
            {
                return Ok(());
            }
            if !self.pending_frames.is_empty() {
                self.flush_pending_frames()?;
            }
            self.frame_size_decided = true;
            self.effective_target_frame_raw_bytes = large_target;
            return Ok(());
        }
        if self.frame_size_decided
            || self.options.target_frame_raw_bytes != DEFAULT_TARGET_FRAME_RAW_BYTES
            || self.observed_non_bypass_raw < DICT_TRAIN_MIN_RAW as u64
        {
            return Ok(());
        }
        if !self.pending_frames.is_empty() {
            self.flush_pending_frames()?;
        }
        self.frame_size_decided = true;
        if self.observed_non_bypass_chunks == 0 {
            return Ok(());
        }
        let low_dedup = self.dedup_hits.saturating_mul(20) < self.observed_non_bypass_chunks;
        let mean_chunk_ok =
            (self.observed_non_bypass_raw / self.observed_non_bypass_chunks) >= 1_024;
        let high_density = self.observed_trigram_frames > 0
            && self.observed_high_density_frames.saturating_mul(2) >= self.observed_trigram_frames;
        if low_dedup && mean_chunk_ok && high_density {
            self.effective_target_frame_raw_bytes = ADAPTIVE_PROSE_FRAME_RAW_BYTES;
            self.adaptive_prose_active = true;
            if default_dict_enabled(self.options.codec)
                && !self.cur_is_bypass
                && self.trained_dict.is_none()
                && !self.enable_dict
            {
                self.enable_dict = true;
                self.dict_decided = false;
            }
        } else if self.dedup_hits.saturating_mul(2) >= self.observed_non_bypass_chunks {
            self.effective_target_frame_raw_bytes = 512 * 1024;
        } else if low_dedup {
            self.effective_target_frame_raw_bytes = 128 * 1024;
        }
        if let Some(cap) = self.options.max_frame_raw_bytes_cap {
            self.effective_target_frame_raw_bytes =
                self.effective_target_frame_raw_bytes.min(cap.max(1));
        }
        Ok(())
    }

    fn train_and_flush_pre_dict_frames(&mut self) -> Result<(), FormatError> {
        let total_chunks = self.pre_dict_chunk_count;
        #[cfg(not(miri))]
        if total_chunks >= 16 {
            let mut sample_buf =
                Vec::with_capacity(DICT_MAX_SAMPLES.min(total_chunks) * DICT_MAX_SAMPLE_SLICE);
            let mut sample_sizes = Vec::with_capacity(DICT_MAX_SAMPLES.min(total_chunks));
            let mut next_k = 0usize;
            let mut global_idx = 0usize;

            'collect: for (raw, chunks) in &self.pre_dict_frames {
                for c in chunks {
                    let target_idx = if total_chunks <= DICT_MAX_SAMPLES {
                        next_k
                    } else {
                        (next_k * total_chunks) / DICT_MAX_SAMPLES
                    };
                    if global_idx == target_idx {
                        let start = c.offset_in_frame as usize;
                        let slice_len = (c.raw_len as usize).min(DICT_MAX_SAMPLE_SLICE);
                        if slice_len > 0
                            && let Some(slice) = raw.get(start..start + slice_len)
                        {
                            sample_buf.extend_from_slice(slice);
                            sample_sizes.push(slice_len);
                        }
                        next_k += 1;
                        if sample_sizes.len() >= DICT_MAX_SAMPLES || next_k >= total_chunks {
                            break 'collect;
                        }
                    }
                    global_idx += 1;
                }
            }

            if sample_sizes.len() >= 16
                && sample_buf.len() >= 64 * 1024
                && let Ok(dict_bytes) =
                    zstd::dict::from_continuous(&sample_buf, &sample_sizes, DICT_TARGET_BYTES)
                && !dict_bytes.is_empty()
                && dict_bytes.len() <= MAX_PACK_DICT_BYTES
                && let Ok(enc_dict) = PackEncoderDict::new(self.options.zstd_level, &dict_bytes)
            {
                let enc_dict = Arc::new(enc_dict);
                if let Ok(comp) = PackDictCompressor::from_prepared(&enc_dict) {
                    self.trained_dict = Some(dict_bytes);
                    self.encoder_dict = Some(enc_dict);
                    self.dict_compressor = Some(comp);
                }
            }
        }
        #[cfg(miri)]
        let _ = total_chunks;

        self.dict_decided = true;
        let pending = std::mem::take(&mut self.pre_dict_frames);
        self.pre_dict_raw_bytes = 0;
        self.pre_dict_chunk_count = 0;
        self.flush_pre_dict_batch(pending)
    }

    fn flush_pre_dict_without_dict(&mut self) -> Result<(), FormatError> {
        self.dict_decided = true;
        let pending = std::mem::take(&mut self.pre_dict_frames);
        self.pre_dict_raw_bytes = 0;
        self.pre_dict_chunk_count = 0;
        self.flush_pre_dict_batch(pending)
    }

    fn flush_pre_dict_batch(
        &mut self,
        pending: Vec<(Vec<u8>, Vec<PendingChunk>)>,
    ) -> Result<(), FormatError> {
        if self.options.write_threads > 1 {
            for (raw, chunks) in pending {
                self.pending_frame_chunks = self.pending_frame_chunks.saturating_add(chunks.len());
                self.pending_frame_raw_bytes =
                    self.pending_frame_raw_bytes.saturating_add(raw.len());
                self.pending_frames.push((raw, chunks, false, 0));
            }
            if !self.pending_frames.is_empty() {
                self.flush_pending_frames()?;
            }
        } else {
            for (raw, chunks) in pending {
                self.encode_and_push_frame(&raw, chunks, false, 0)?;
            }
        }
        Ok(())
    }

    fn flush_pending_frames(&mut self) -> Result<(), FormatError> {
        let batch = std::mem::take(&mut self.pending_frames);
        self.pending_frame_chunks = 0;
        self.pending_frame_raw_bytes = 0;
        if batch.is_empty() {
            return Ok(());
        }

        let options = self.options;
        let encoder_dict = self.encoder_dict.clone();
        // `frame_size_decided` and `options.target_frame_raw_bytes` are fixed across `batch`
        // because `maybe_decide_adaptive_frame_size` flushes `pending_frames` synchronously before
        // setting `frame_size_decided = true`.
        let need_frame_distinct = !self.frame_size_decided
            && self.adaptive_large_target.is_none()
            && self.options.target_frame_raw_bytes == DEFAULT_TARGET_FRAME_RAW_BYTES;
        let encoded = parallel_map_in_order_static_with_ctx(
            (options, encoder_dict, need_frame_distinct),
            batch,
            options.write_threads,
            |(options, encoder_dict, need_frame_distinct), worker| {
                worker.run_with_init(
                    || Ok(None::<PackDictCompressor>),
                    |worker_comp, (raw, chunks, is_bypass, min_savings_pct)| {
                        if chunks.is_empty() {
                            return Ok(None);
                        }
                        if !is_bypass
                            && worker_comp.is_none()
                            && let Some(enc_dict) = encoder_dict.as_ref()
                        {
                            *worker_comp = Some(PackDictCompressor::from_prepared(enc_dict)?);
                        }
                        let mut framed = Vec::new();
                        let frame_codec = if is_bypass {
                            default_bypass_codec()
                        } else {
                            options.codec
                        };
                        let dict_comp = if is_bypass {
                            None
                        } else {
                            worker_comp.as_mut()
                        };
                        let info = write_framed_pack_frame_with_compressor_min_savings(
                            &raw,
                            frame_codec,
                            0,
                            options.zstd_level,
                            min_savings_pct,
                            dict_comp,
                            &mut framed,
                        )?;
                        let frame_flags = framed.get(3).copied().unwrap_or(0);
                        let trigram_evaluated = !is_bypass
                            && chunks.len() > 1
                            && options.enable_trigram_skip
                            && (info.stored_len as usize) >= MIN_FRAME_FOR_TRIGRAM;
                        let (posting_input, high_density) = extract_posting_for_frame(
                            &raw,
                            &chunks,
                            *options,
                            is_bypass,
                            *need_frame_distinct,
                        );
                        drop(raw);
                        Ok(Some((
                            framed,
                            info,
                            frame_flags,
                            posting_input,
                            trigram_evaluated,
                            high_density,
                            chunks,
                        )))
                    },
                )
            },
        )?;

        for item in encoded {
            let Some((
                framed,
                info,
                frame_flags,
                posting_input,
                trigram_evaluated,
                high_density,
                chunks,
            )) = item
            else {
                continue;
            };
            self.commit_encoded_frame(
                &framed,
                info,
                frame_flags,
                posting_input,
                trigram_evaluated,
                high_density,
                chunks,
            )?;
        }
        Ok(())
    }

    fn encode_and_push_frame(
        &mut self,
        raw: &[u8],
        chunks: Vec<PendingChunk>,
        is_bypass: bool,
        min_savings_pct: u8,
    ) -> Result<(), FormatError> {
        if chunks.is_empty() {
            return Ok(());
        }
        if self.frames.len() >= MAX_PACK_FRAMES {
            return Err(FormatError::BoundsExceeded {
                reason: "pack frame count exceeds MAX_PACK_FRAMES",
            });
        }

        let mut framed = Vec::new();
        let (frame_codec, zstd_level) = if is_bypass {
            (default_bypass_codec(), self.options.zstd_level)
        } else {
            (self.options.codec, self.options.zstd_level)
        };
        let dict_comp = if is_bypass {
            None
        } else {
            self.dict_compressor.as_mut()
        };
        let info = write_framed_pack_frame_with_compressor_min_savings(
            raw,
            frame_codec,
            0,
            zstd_level,
            min_savings_pct,
            dict_comp,
            &mut framed,
        )?;
        let frame_flags = framed.get(3).copied().unwrap_or(0);
        let trigram_evaluated = !is_bypass
            && chunks.len() > 1
            && self.options.enable_trigram_skip
            && (info.stored_len as usize) >= MIN_FRAME_FOR_TRIGRAM;
        let (posting_input, high_density) = extract_posting_for_frame(
            raw,
            &chunks,
            self.options,
            is_bypass,
            !self.frame_size_decided
                && self.adaptive_large_target.is_none()
                && self.options.target_frame_raw_bytes == DEFAULT_TARGET_FRAME_RAW_BYTES,
        );
        self.commit_encoded_frame(
            &framed,
            info,
            frame_flags,
            posting_input,
            trigram_evaluated,
            high_density,
            chunks,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_encoded_frame(
        &mut self,
        framed: &[u8],
        info: FramedWriteInfo,
        frame_flags: u8,
        posting_input: Option<FramePostingInput>,
        trigram_evaluated: bool,
        high_density: bool,
        chunks: Vec<PendingChunk>,
    ) -> Result<(), FormatError> {
        if self.frames.len() >= MAX_PACK_FRAMES {
            return Err(FormatError::BoundsExceeded {
                reason: "pack frame count exceeds MAX_PACK_FRAMES",
            });
        }
        if (frame_flags & PACK_FRAME_FLAG_USES_DICT) != 0 {
            self.used_dict_in_any_frame = true;
        }
        if trigram_evaluated {
            self.observed_trigram_frames = self.observed_trigram_frames.saturating_add(1);
            if high_density {
                self.observed_high_density_frames =
                    self.observed_high_density_frames.saturating_add(1);
            }
        }
        self.apply_1mib_boundary_guard(framed.len())?;

        let frame_offset = self.written_len;
        self.out.write_all(framed)?;
        self.written_len = self.written_len.saturating_add(framed.len() as u64);
        self.stored_frame_bytes = self.stored_frame_bytes.saturating_add(framed.len() as u64);

        let frame_id =
            u32::try_from(self.frames.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "frame_id overflows u32",
            })?;
        let first_chunk_id =
            u32::try_from(self.chunk_locs.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "first_chunk_id overflows u32",
            })?;
        let chunk_count = u32::try_from(chunks.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "frame chunk_count overflows u32",
        })?;

        if let Some(input) = posting_input {
            if let Some(builder) = self.posting_builder.as_mut() {
                builder.push_frame(frame_id, first_chunk_id, input);
            }
        } else if self.options.enable_trigram_skip {
            self.unindexed_frames.push(frame_id);
        }

        self.frames.push(FrameEntry {
            offset: frame_offset,
            stored_len: info.stored_len,
            raw_len: info.raw_len,
            codec: info.codec,
            flags: frame_flags,
            dict_id: 0,
            first_chunk_id,
            chunk_count,
            filter_off: 0,
            filter_len: 0,
            crc32c: info.crc32c,
        });

        for pending in chunks {
            self.chunk_locs.push(ChunkLoc {
                frame_id,
                offset_in_frame: pending.offset_in_frame,
                raw_len: pending.raw_len,
            });
            if self.options.emit_hash_table {
                self.hashes.push(pending.hash16);
            }
            self.edges.push((pending.head, pending.tail));
        }
        Ok(())
    }
}

#[cfg(feature = "write")]
fn extract_posting_for_frame(
    raw: &[u8],
    chunks: &[PendingChunk],
    options: PackWriteOptions,
    is_bypass: bool,
    need_frame_distinct: bool,
) -> (Option<FramePostingInput>, bool) {
    if is_bypass || !options.enable_trigram_skip {
        return (None, false);
    }
    let spans: Vec<(u32, u32)> = chunks
        .iter()
        .map(|c| (c.offset_in_frame, c.raw_len))
        .collect();
    let input = extract_frame_trigram_keys(
        raw,
        &spans,
        options.posting_granularity,
        need_frame_distinct,
    );
    let high_density = if need_frame_distinct {
        let distinct_keys = input.frame_distinct_keys();
        let eff_density_thresh = match options.max_frame_raw_bytes_cap {
            Some(cap) if cap < DEFAULT_TARGET_FRAME_RAW_BYTES => {
                ((HIGH_DENSITY_FRAME_TRIGRAMS * cap) / DEFAULT_TARGET_FRAME_RAW_BYTES).max(1_500)
            }
            _ => HIGH_DENSITY_FRAME_TRIGRAMS,
        };
        distinct_keys >= eff_density_thresh
    } else {
        false
    };
    (Some(input), high_density)
}

#[cfg(not(miri))]
#[cfg(feature = "write")]
fn default_dict_enabled(codec: Codec) -> bool {
    codec == Codec::Zstd
}

#[cfg(miri)]
#[cfg(feature = "write")]
fn default_dict_enabled(_codec: Codec) -> bool {
    false
}

#[cfg(not(miri))]
#[cfg(feature = "write")]
fn default_bypass_codec() -> Codec {
    Codec::Zstd
}

#[cfg(miri)]
#[cfg(feature = "write")]
fn default_bypass_codec() -> Codec {
    Codec::Lz4
}

#[cfg(not(miri))]
#[cfg(feature = "write")]
fn default_pack_codec() -> Codec {
    Codec::Zstd
}

#[cfg(miri)]
#[cfg(feature = "write")]
fn default_pack_codec() -> Codec {
    Codec::Lz4
}

#[cfg(not(miri))]
#[cfg(feature = "write")]
fn default_edge_codec() -> Codec {
    Codec::Zstd
}

#[cfg(miri)]
#[cfg(feature = "write")]
fn default_edge_codec() -> Codec {
    Codec::Lz4
}

/// Decoded read-path Table of Contents for a `.ctpk` chunk pack.
pub struct PackToc {
    /// Decoded 112-byte PackPostscript.
    pub postscript: PackPostscript,
    /// Frame directory (`frame_count` entries).
    pub frames: Vec<FrameEntry>,
    /// Chunk location table (`chunk_count` entries).
    pub chunks: Vec<ChunkLoc>,
    /// True iff `frames` partition `0..chunks.len()` contiguously and every `chunks[cid].frame_id`
    /// matches its owning frame index.
    pub(crate) frames_contiguous: bool,
    /// Minimum `raw_len` across all chunks (`u32::MAX` when `chunks.is_empty()`).
    pub(crate) min_chunk_raw_len: u32,
    /// Shared lazily-loaded trigram section across all `ChunkPackReader`s built from this `Arc<PackToc>`.
    pub(crate) trigram_cache: OnceLock<TrigramSectionData>,
    pub(crate) trigram_init: Mutex<()>,
    /// Shared lazily-loaded `PB02` posting buckets across readers sharing this `Arc<PackToc>`.
    pub(crate) posting_buckets: Mutex<HashMap<u16, Arc<PostingBucket>>>,
    /// Shared lazily-loaded `EB01` edge posting buckets `(is_tail, bucket_id)` across readers.
    pub(crate) edge_posting_buckets: Mutex<HashMap<(bool, u16), Arc<PostingBucket>>>,
    /// Shared lazily-loaded Zstd decoder dictionary across readers sharing this `Arc<PackToc>`.
    pub(crate) dict_cache: OnceLock<Arc<PackDecoderDict>>,
    pub(crate) dict_init: Mutex<()>,
    /// Shared lazily-loaded `EdgeTable` across readers sharing this `Arc<PackToc>`.
    pub(crate) edge_table_cache: OnceLock<Arc<FlatEdgeTable>>,
    pub(crate) edge_table_init: Mutex<()>,
}

impl fmt::Debug for PackToc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cached_posting_buckets = self
            .posting_buckets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len();
        let cached_edge_posting_buckets = self
            .edge_posting_buckets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len();
        f.debug_struct("PackToc")
            .field("postscript", &self.postscript)
            .field("frame_count", &self.frames.len())
            .field("chunk_count", &self.chunks.len())
            .field("frames_contiguous", &self.frames_contiguous)
            .field("min_chunk_raw_len", &self.min_chunk_raw_len)
            .field("trigrams_loaded", &self.trigram_cache.get().is_some())
            .field("dict_loaded", &self.dict_cache.get().is_some())
            .field("edge_table_loaded", &self.edge_table_cache.get().is_some())
            .field("cached_posting_buckets", &cached_posting_buckets)
            .field("cached_edge_posting_buckets", &cached_edge_posting_buckets)
            .finish()
    }
}

impl Clone for PackToc {
    fn clone(&self) -> Self {
        let trigram_cache = OnceLock::new();
        if let Some(ts) = self.trigram_cache.get() {
            let _ = trigram_cache.set(ts.clone());
        }
        let dict_cache = OnceLock::new();
        if let Some(dict) = self.dict_cache.get() {
            let _ = dict_cache.set(Arc::clone(dict));
        }
        let edge_table_cache = OnceLock::new();
        if let Some(et) = self.edge_table_cache.get() {
            let _ = edge_table_cache.set(Arc::clone(et));
        }
        Self {
            postscript: self.postscript,
            frames: self.frames.clone(),
            chunks: self.chunks.clone(),
            frames_contiguous: self.frames_contiguous,
            min_chunk_raw_len: self.min_chunk_raw_len,
            trigram_cache,
            trigram_init: Mutex::new(()),
            posting_buckets: Mutex::new(HashMap::new()),
            edge_posting_buckets: Mutex::new(HashMap::new()),
            dict_cache,
            dict_init: Mutex::new(()),
            edge_table_cache,
            edge_table_init: Mutex::new(()),
        }
    }
}

impl PartialEq for PackToc {
    fn eq(&self, other: &Self) -> bool {
        self.postscript == other.postscript
            && self.frames == other.frames
            && self.chunks == other.chunks
            && self.frames_contiguous == other.frames_contiguous
            && self.min_chunk_raw_len == other.min_chunk_raw_len
    }
}

impl Eq for PackToc {}

impl PackToc {
    /// Hydrates a validated [`Arc<PackToc>`] from `hint.inline_toc` without reading the `.ctpk`
    /// file. Returns `Ok(None)` when `hint.inline_toc` is `None`.
    pub fn from_external_hint(
        pack_id: [u8; 16],
        hint: &ExternalPackHint,
    ) -> Result<Option<Arc<Self>>, FormatError> {
        Ok(opened_pack_toc_from_external_hint(pack_id, hint)?.map(|o| o.toc))
    }

    /// Returns `true` iff `frames` partition `0..chunks.len()` contiguously.
    pub fn frames_contiguous(&self) -> bool {
        self.frames_contiguous
    }

    /// Returns the already-loaded trigram section without performing any I/O.
    pub(crate) fn cached_trigram_section(&self) -> Option<&TrigramSectionData> {
        self.trigram_cache.get()
    }
    /// Reads and validates a `.ctpk` [`PackToc`] using an optional catalog-stored TOC size hint
    /// (`Some(0)` is treated as `None`).
    ///
    /// On remote readers, uses [`pack_open_tail_hint`] (fetching the full pack in 1 GET when
    /// `file_len <= 1 MiB`, else expanding the tail fetch ONLY upward from the adaptive remote
    /// default `PACK_REMOTE_SMALL_TAIL_HINT` for packs `<= 4 MiB` / `PACK_DEFAULT_TAIL_HINT`
    /// otherwise, clamped to `MAX_HOT_TAIL_BYTES`), and returns the retained
    /// `(tail_start, tail_bytes)` slice when eligible. On local readers, uses `stored_toc_bytes`
    /// directly (ignoring `Some(0)`, clamped to `MAX_HOT_TAIL_BYTES`).
    #[allow(clippy::type_complexity)]
    pub fn read_from_with_hint(
        reader: &dyn RangeReader,
        stored_toc_bytes: Option<u64>,
    ) -> Result<(Arc<Self>, Option<(u64, Bytes)>), FormatError> {
        let tail_hint = pack_open_tail_hint(
            reader.file_len(),
            reader.is_remote(),
            None,
            stored_toc_bytes,
        );
        let opened = drive_pack_open(reader, tail_hint)?;
        Ok((opened.toc, opened.retained_tail))
    }

    /// Returns a deterministic non-zero heap memory estimate in bytes for external metadata caches.
    pub fn memory_bytes(&self) -> usize {
        let mut bytes = size_of::<Self>()
            .saturating_add(self.frames.len().saturating_mul(size_of::<FrameEntry>()))
            .saturating_add(self.chunks.len().saturating_mul(size_of::<ChunkLoc>()));
        if let Some(ts) = self.trigram_cache.get() {
            bytes = bytes.saturating_add(ts.memory_bytes());
        }
        if let Some(et) = self.edge_table_cache.get() {
            bytes = bytes.saturating_add(et.memory_bytes());
        }
        if self.dict_cache.get().is_some() {
            bytes = bytes.saturating_add(self.postscript.dict_len as usize);
        }
        {
            let buckets = self
                .posting_buckets
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for bucket in buckets.values() {
                bytes = bytes
                    .saturating_add(size_of::<Arc<PostingBucket>>())
                    .saturating_add(bucket.memory_bytes());
            }
        }
        {
            let edge_buckets = self
                .edge_posting_buckets
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for bucket in edge_buckets.values() {
                bytes = bytes
                    .saturating_add(size_of::<Arc<PostingBucket>>())
                    .saturating_add(bucket.memory_bytes());
            }
        }
        bytes
    }
}

/// Computes the optimal suffix read hint for opening a `.ctpk` pack.
///
/// Precedence on remote readers (`is_remote == true`):
/// 1. Small packs (`file_len <= S3_CACHE_BLOCK_BYTES`, 1 MiB): `Some(file_len as u32)` so the
///    entire pack is fetched and cached in 1 GET.
/// 2. Matching [`ExternalPackHint`] (`hint.file_len == file_len`) with a valid hinted tail
///    start (`TOC + Dict + TS03 <= 1 MiB`): exact `Some((file_len - start) as u32)` without
///    upward-clamping to `PACK_DEFAULT_TAIL_HINT`.
/// 3. Fallback: `catalog_toc_size` (ignoring `Some(0)`) upward-clamped against the adaptive
///    remote default (`384 KiB` for `<= 4 MiB`, else `256 KiB`) and capped at `MAX_HOT_TAIL_BYTES`.
///
/// On local readers (`is_remote == false`), returns `catalog_toc_size` (ignoring `Some(0)`)
/// capped at `MAX_HOT_TAIL_BYTES`, or `None` to use `PACK_DEFAULT_TAIL_HINT`.
pub fn pack_open_tail_hint(
    file_len: u64,
    is_remote: bool,
    hint: Option<&ExternalPackHint>,
    catalog_toc_size: Option<u64>,
) -> Option<u32> {
    if is_remote {
        if file_len <= S3_CACHE_BLOCK_BYTES {
            return Some(file_len as u32);
        }
        if let Some(h) = hint
            && h.file_len == file_len
            && let Some(start) = crate::async_io::hinted_pack_tail_start(h)
            && let Ok(len) = u32::try_from(file_len - start)
        {
            return Some(len);
        }
        let default_hint = if file_len <= PACK_REMOTE_ADAPTIVE_TAIL_MAX_FILE_LEN {
            PACK_REMOTE_SMALL_TAIL_HINT
        } else {
            PACK_DEFAULT_TAIL_HINT
        };
        return catalog_toc_size
            .filter(|&h| h > 0)
            .map(|h| {
                h.max(u64::from(default_hint))
                    .min(MAX_HOT_TAIL_BYTES as u64) as u32
            })
            .or(Some(default_hint));
    }
    catalog_toc_size
        .filter(|&h| h > 0)
        .map(|h| h.min(MAX_HOT_TAIL_BYTES as u64) as u32)
}

/// Validates `file_len >= PACK_HEADER_LEN + PACK_POSTSCRIPT_LEN` ("pack file smaller than header +
/// postscript"), computes the default tail hint for `is_remote`, and returns the initial tail range.
pub(crate) fn pack_open_tail_range(
    file_len: u64,
    is_remote: bool,
    tail_hint: Option<u32>,
) -> Result<Range<u64>, FormatError> {
    let min_len = (PACK_HEADER_LEN + PACK_POSTSCRIPT_LEN) as u64;
    if file_len < min_len {
        return Err(FormatError::Corrupt {
            reason: "pack file smaller than header + postscript",
        });
    }

    let default_hint = if is_remote {
        if file_len <= S3_CACHE_BLOCK_BYTES {
            file_len as u32
        } else if file_len <= PACK_REMOTE_ADAPTIVE_TAIL_MAX_FILE_LEN {
            PACK_REMOTE_SMALL_TAIL_HINT
        } else {
            PACK_DEFAULT_TAIL_HINT
        }
    } else {
        PACK_DEFAULT_TAIL_HINT
    };
    let hint = u64::from(tail_hint.unwrap_or(default_hint)).max(PACK_POSTSCRIPT_LEN as u64);
    let tail_start = file_len.saturating_sub(hint);
    Ok(tail_start..file_len)
}

/// Result of the tail step of a `.ctpk` open.
pub(crate) struct PackOpenPrefix {
    pub(crate) ps: PackPostscript,
    pub(crate) data_end: u64,
    /// The `Vec<(u64, u64)>` returned by `validate_trailer_sections(&ps, data_end)`.
    pub(crate) trailer_sections: Vec<(u64, u64)>,
    /// `Some(data_end..tail_start)` iff `tail.len() < ps.toc_stored_len as usize`
    /// (the missing prefix of the stored TOC body not already captured in `tail`).
    pub(crate) body_range: Option<Range<u64>>,
}

/// Runs the tail checks of a `.ctpk` open, in order: "short read on pack tail", "short read on pack
/// postscript", `PackPostscript::decode`, the dict-flag check, the `toc_stored_len` bounds check, the
/// `tail_start == 0` `PackHeader` check, and `validate_trailer_sections`.
pub(crate) fn pack_open_prefix(
    file_len: u64,
    tail_start: u64,
    tail: &[u8],
) -> Result<PackOpenPrefix, FormatError> {
    let expected_tail_len = file_len
        .checked_sub(tail_start)
        .ok_or(FormatError::Corrupt {
            reason: "invalid pack tail_start",
        })?;
    if tail.len() as u64 != expected_tail_len {
        return Err(FormatError::Corrupt {
            reason: "short read on pack tail",
        });
    }
    if tail.len() < PACK_POSTSCRIPT_LEN {
        return Err(FormatError::Corrupt {
            reason: "short read on pack postscript",
        });
    }

    let ps = PackPostscript::decode(&tail[tail.len() - PACK_POSTSCRIPT_LEN..])?;
    if ps.flags & PACK_FLAG_HAS_DICT != 0 && ps.dict_len == 0 {
        return Err(FormatError::Corrupt {
            reason: "pack dict flag set with empty dict_len",
        });
    }
    let toc_stored_u64 = u64::from(ps.toc_stored_len);
    if toc_stored_u64 > file_len - PACK_HEADER_LEN as u64 {
        return Err(FormatError::Corrupt {
            reason: "pack toc_stored_len exceeds file data bounds",
        });
    }
    let data_end = file_len - toc_stored_u64;

    if tail_start == 0 && tail.len() >= PACK_HEADER_LEN {
        let header = PackHeader::decode(&tail[0..PACK_HEADER_LEN])?;
        if header.format_version != ps.format_version
            || header.pack_id != ps.pack_id
            || header.flags != (ps.flags & STATIC_PACK_FLAGS)
        {
            return Err(FormatError::Corrupt {
                reason: "pack header and postscript metadata mismatch",
            });
        }
    }

    let trailer_sections = validate_trailer_sections(&ps, data_end)?;
    let body_range = if tail.len() < ps.toc_stored_len as usize {
        Some(data_end..tail_start)
    } else {
        None
    };
    Ok(PackOpenPrefix {
        ps,
        data_end,
        trailer_sections,
        body_range,
    })
}

/// Selects the TOC body (from `tail`, or by stitching `body` — the missing prefix
/// `[data_end..tail_start)` — with the non-postscript prefix of `tail` when `prefix.body_range` is
/// set), runs the CRC, decompression and directory parse in order, then builds the
/// [`OpenedPackToc`]: the inline sections are zero-copy slices of `tail`, and `tail` is retained
/// iff `is_remote && tail_start < data_end && tail.len() <= MAX_RETAINED_TAIL_BYTES`.
///
/// A `body` that does not match `prefix.body_range` is an open-machine misuse and returns
/// `Corrupt { reason: "open machine misuse" }`.
pub(crate) fn pack_open_finish(
    prefix: &PackOpenPrefix,
    file_len: u64,
    is_remote: bool,
    tail_start: u64,
    tail: Bytes,
    body: Option<&[u8]>,
) -> Result<OpenedPackToc, FormatError> {
    let ps = prefix.ps;
    let data_end = prefix.data_end;
    let toc_body_stored_len = (ps.toc_stored_len as usize) - PACK_POSTSCRIPT_LEN;
    let toc_body: Cow<'_, [u8]> =
        match (&prefix.body_range, body) {
            (None, None) => {
                let start = tail.len().checked_sub(ps.toc_stored_len as usize).ok_or(
                    FormatError::Corrupt {
                        reason: "open machine misuse",
                    },
                )?;
                Cow::Borrowed(&tail[start..start + toc_body_stored_len])
            }
            (Some(body_range), Some(missing_prefix)) => {
                if body_range.start != data_end
                    || body_range.end != tail_start
                    || tail.len() < PACK_POSTSCRIPT_LEN
                {
                    return Err(FormatError::Corrupt {
                        reason: "open machine misuse",
                    });
                }
                let expected_missing = usize::try_from(tail_start.saturating_sub(data_end))
                    .map_err(|_| FormatError::BoundsExceeded {
                        reason: "pack TOC prefix exceeds usize",
                    })?;
                if missing_prefix.len() != expected_missing {
                    return Err(FormatError::Corrupt {
                        reason: "short read on pack TOC body",
                    });
                }
                let tail_body = &tail[..tail.len() - PACK_POSTSCRIPT_LEN];
                if missing_prefix.len().checked_add(tail_body.len()) != Some(toc_body_stored_len) {
                    return Err(FormatError::Corrupt {
                        reason: "open machine misuse",
                    });
                }
                if tail_body.is_empty() {
                    Cow::Borrowed(missing_prefix)
                } else {
                    let mut stitched = Vec::with_capacity(toc_body_stored_len);
                    stitched.extend_from_slice(missing_prefix);
                    stitched.extend_from_slice(tail_body);
                    Cow::Owned(stitched)
                }
            }
            _ => {
                return Err(FormatError::Corrupt {
                    reason: "open machine misuse",
                });
            }
        };

    if crc32c::crc32c(toc_body.as_ref()) != ps.toc_crc32c {
        return Err(FormatError::ChecksumMismatch {
            context: "pack TOC",
        });
    }

    let toc_codec = if (ps.flags & PACK_FLAG_TOC_ZSTD) != 0 {
        Codec::Zstd
    } else if ps.flags & PACK_FLAG_TOC_LZ4 != 0 {
        Codec::Lz4
    } else {
        Codec::None
    };
    let toc_raw = decompress_checked(
        toc_body.as_ref(),
        toc_codec,
        ps.toc_raw_len as usize,
        MAX_HOT_TAIL_BYTES,
    )?;
    drop(toc_body);

    let frame_count = ps.frame_count as usize;
    let chunk_count = ps.chunk_count as usize;
    let (frames, chunks) = decode_pack_toc_soa(&toc_raw, frame_count, chunk_count)?;

    let mut expected_cid = 0u32;
    let mut frames_contiguous = frame_count > 0;
    for entry in &frames {
        validate_frame_entry(entry, &ps, data_end, &prefix.trailer_sections)?;
        if frames_contiguous {
            if entry.first_chunk_id != expected_cid {
                frames_contiguous = false;
            } else if let Some(next) = expected_cid.checked_add(entry.chunk_count) {
                expected_cid = next;
            } else {
                frames_contiguous = false;
            }
        }
    }
    if expected_cid as usize != chunk_count {
        frames_contiguous = false;
    }

    let mut expected_fid = 0usize;
    let mut min_chunk_raw_len = u32::MAX;
    for (idx, loc) in chunks.iter().enumerate() {
        min_chunk_raw_len = min_chunk_raw_len.min(loc.raw_len);
        let frame = frames
            .get(loc.frame_id as usize)
            .ok_or(FormatError::Corrupt {
                reason: "chunk frame_id out of bounds",
            })?;
        let end =
            loc.offset_in_frame
                .checked_add(loc.raw_len)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "chunk offset_in_frame + raw_len overflow",
                })?;
        if end > frame.raw_len {
            return Err(FormatError::Corrupt {
                reason: "chunk span exceeds owning frame raw_len",
            });
        }
        if frames_contiguous {
            while expected_fid < frames.len()
                && (idx as u64)
                    >= u64::from(frames[expected_fid].first_chunk_id)
                        + u64::from(frames[expected_fid].chunk_count)
            {
                expected_fid += 1;
            }
            if expected_fid >= frames.len() || loc.frame_id as usize != expected_fid {
                frames_contiguous = false;
            }
        }
    }

    let toc = Arc::new(PackToc {
        postscript: ps,
        frames,
        chunks,
        frames_contiguous,
        min_chunk_raw_len,
        trigram_cache: OnceLock::new(),
        trigram_init: Mutex::new(()),
        posting_buckets: Mutex::new(HashMap::new()),
        edge_posting_buckets: Mutex::new(HashMap::new()),
        dict_cache: OnceLock::new(),
        dict_init: Mutex::new(()),
        edge_table_cache: OnceLock::new(),
        edge_table_init: Mutex::new(()),
    });
    let retain =
        is_remote && tail_start < data_end && tail.len() <= crate::io::MAX_RETAINED_TAIL_BYTES;

    let slice_inline = |off: u64, len: u32| -> Option<Bytes> {
        if len == 0
            || off < tail_start
            || off
                .checked_add(u64::from(len))
                .is_none_or(|end| end > data_end)
        {
            return None;
        }
        usize::try_from(off - tail_start).ok().and_then(|start| {
            let end = start.checked_add(len as usize)?;
            if end > tail.len() {
                return None;
            }
            Some(tail.slice(start..end))
        })
    };

    let inline_dict_framed = if (ps.flags & PACK_FLAG_HAS_DICT) != 0 {
        slice_inline(ps.dict_off, ps.dict_len)
    } else {
        None
    };
    let inline_posting = ps
        .trigram_off
        .checked_sub(u64::from(ps.posting_len))
        .and_then(|off| slice_inline(off, ps.posting_len));
    let inline_trigram = slice_inline(ps.trigram_off, ps.trigram_len);
    let inline_edge_table = slice_inline(ps.edge_table_off, ps.edge_table_len);

    Ok(OpenedPackToc {
        toc,
        file_len,
        data_end,
        retained_tail: retain.then_some((tail_start, tail)),
        inline_dict_framed,
        inline_posting,
        inline_trigram,
        inline_edge_table,
    })
}

/// Hydrates an [`OpenedPackToc`] directly from `hint.inline_toc` with zero `.ctpk` I/O.
/// Returns `Ok(None)` when `hint.inline_toc` is `None`.
/// Validates `hint`, TOC CRC-32C, frame/chunk bounds, and every postscript cross-field
/// against `pack_id` and `hint`.
pub(crate) fn opened_pack_toc_from_external_hint(
    pack_id: [u8; 16],
    hint: &ExternalPackHint,
) -> Result<Option<OpenedPackToc>, FormatError> {
    let Some(ref inline_toc) = hint.inline_toc else {
        return Ok(None);
    };
    validate_external_pack_hint(hint)?;
    let tail_start = hint.file_len - u64::from(hint.toc_stored_len);
    let prefix = pack_open_prefix(hint.file_len, tail_start, inline_toc)?;
    if prefix.body_range.is_some() {
        return Err(FormatError::Corrupt {
            reason: "inline pack TOC unexpectedly requires extra body range",
        });
    }
    let ps = &prefix.ps;
    if ps.pack_id != pack_id
        || ps.toc_stored_len != hint.toc_stored_len
        || ps.chunk_count != hint.chunk_count
        || ps.trigram_off != hint.ts03_off
        || ps.trigram_len != hint.ts03_len
        || ps.dict_off != hint.dict_off
        || ps.dict_len != hint.dict_len
        || (ps.flags & (PACK_FLAG_HAS_DICT | PACK_FLAG_HAS_TRIGRAM | PACK_FLAG_HAS_POSTING)) != 0
        || (ps.edge_table_len > 0) != hint.has_edges
    {
        return Err(FormatError::Corrupt {
            reason: "inline pack TOC postscript disagrees with ExternalPackHint",
        });
    }
    let opened = pack_open_finish(
        &prefix,
        hint.file_len,
        false,
        tail_start,
        inline_toc.clone(),
        None,
    )?;
    Ok(Some(opened))
}

/// The one sync driver of [`PackOpenMachine`] over a [`RangeReader`].
pub(crate) fn drive_pack_open(
    reader: &dyn RangeReader,
    tail_hint: Option<u32>,
) -> Result<OpenedPackToc, FormatError> {
    let mut machine = PackOpenMachine::new(reader.file_len(), reader.is_remote(), tail_hint)?;
    loop {
        match machine.poll()? {
            PackOpenStep::NeedRange(range) => machine.feed(reader.read_range(range)?)?,
            PackOpenStep::Done(opened) => return Ok(opened),
        }
    }
}

pub(crate) type EdgePostingBuckets = (Vec<Arc<PostingBucket>>, Vec<Arc<PostingBucket>>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EdgePostingMeta {
    /// Minimum raw byte length of any chunk having BOTH `EDGE_HEAD` and `EDGE_TAIL`
    /// (`u32::MAX` if no chunk is a middle chunk). Allows `tiny_middle_sound` checks
    /// on S3 with 0 `FlatEdgeTable` downloads!
    pub(crate) min_middle_chunk_raw_len: u32,
    pub(crate) tail_base_rel: u32,
    pub(crate) tail_meta: PostingIndexMeta,
    pub(crate) head_base_rel: u32,
    pub(crate) head_meta: PostingIndexMeta,
}

#[derive(Clone, Debug)]
pub(crate) struct TrigramSectionData {
    pub(crate) edge_blooms: Option<(TrigramBloom, TrigramBloom)>,
    pub(crate) pack_bloom: Option<TrigramBloom>,
    pub(crate) posting_meta: Option<PostingIndexMeta>,
    pub(crate) unindexed_frames: Vec<u32>,
    pub(crate) edge_posting: Option<EdgePostingMeta>,
}

impl TrigramSectionData {
    fn memory_bytes(&self) -> usize {
        let edge_bytes = self
            .edge_blooms
            .as_ref()
            .map_or(0, |(t, h)| t.as_bytes().len() + h.as_bytes().len());
        let pack_bytes = self.pack_bloom.as_ref().map_or(0, |b| b.as_bytes().len());
        let meta_bytes = self
            .posting_meta
            .as_ref()
            .map_or(0, |m| m.bucket_offsets.capacity() * size_of::<u32>());
        let edge_posting_bytes = self.edge_posting.as_ref().map_or(0, |ep| {
            size_of::<EdgePostingMeta>()
                .saturating_add(ep.tail_meta.bucket_offsets.capacity() * size_of::<u32>())
                .saturating_add(ep.head_meta.bucket_offsets.capacity() * size_of::<u32>())
        });
        edge_bytes
            .saturating_add(pack_bytes)
            .saturating_add(meta_bytes)
            .saturating_add(self.unindexed_frames.capacity() * size_of::<u32>())
            .saturating_add(edge_posting_bytes)
    }
}

pub(crate) type PreparedFrameGroups = (
    Vec<(u32, Vec<u32>)>,
    Vec<Range<u64>>,
    Option<Arc<PackDecoderDict>>,
    bool,
);

pub(crate) type FetchedFrameGroups = (
    Vec<(u32, Vec<u32>)>,
    Vec<Bytes>,
    Option<Arc<PackDecoderDict>>,
);

/// Spans to fetch for one remote coalesced wave, and the input ranges each span serves.
pub(crate) struct PackCoalescedPlan {
    /// Spans in wire order (sorted by start).
    pub(crate) spans: Vec<Range<u64>>,
    /// For each span, the indices into the input `ranges` it serves.
    pub(crate) members: Vec<Vec<usize>>,
}

/// Plans the coalesced spans for `ranges` (the pure part of `read_ranges_remote_coalesced`):
/// rejects inverted ranges, skips empty ones, sorts by `(start, end)`, and merges under the
/// `REMOTE_PACK_UNCONDITIONAL_GAP` / mode-aware max gap / `REMOTE_PACK_COALESCE_MAX_SPAN`
/// rules, never merging across `retained_tail_start`.
pub(crate) fn plan_pack_coalesced_ranges(
    ranges: &[Range<u64>],
    retained_tail_start: Option<u64>,
    mode: PackCoalesceMode,
) -> Result<PackCoalescedPlan, FormatError> {
    let max_gap = match mode {
        PackCoalesceMode::Point => REMOTE_PACK_POINT_COALESCE_MAX_GAP,
        PackCoalesceMode::Scan => REMOTE_PACK_SCAN_COALESCE_MAX_GAP,
    };
    for r in ranges {
        if r.start > r.end {
            return Err(FormatError::Corrupt {
                reason: "inverted pack read range",
            });
        }
    }
    let mut order: Vec<usize> = (0..ranges.len())
        .filter(|&i| ranges[i].start < ranges[i].end)
        .collect();
    order.sort_by_key(|&i| (ranges[i].start, ranges[i].end));

    let mut spans: Vec<(Range<u64>, u64, Vec<usize>)> = Vec::new();
    for idx in order {
        let r = &ranges[idx];
        let can_merge = if let Some((last_span, span_useful, _)) = spans.last() {
            let crosses_tail =
                retained_tail_start.is_some_and(|ts| last_span.end <= ts && r.start >= ts);
            let gap = r.start.saturating_sub(last_span.end);
            let merged_end = last_span.end.max(r.end);
            let new_span_len = merged_end.saturating_sub(last_span.start);
            let added_useful = r.end.saturating_sub(r.start.max(last_span.end));
            let new_useful = span_useful.saturating_add(added_useful);
            let new_wasted = new_span_len.saturating_sub(new_useful);
            let within_span =
                r.end <= last_span.end || new_span_len <= REMOTE_PACK_COALESCE_MAX_SPAN;
            let within_gap = gap <= REMOTE_PACK_UNCONDITIONAL_GAP
                || (gap <= max_gap && added_useful > 0 && new_wasted <= new_useful);
            !crosses_tail && within_span && within_gap
        } else {
            false
        };
        if can_merge {
            if let Some((last_span, span_useful, members)) = spans.last_mut() {
                let added_useful = r.end.saturating_sub(r.start.max(last_span.end));
                last_span.end = last_span.end.max(r.end);
                *span_useful = span_useful.saturating_add(added_useful);
                members.push(idx);
            }
        } else {
            spans.push((r.clone(), r.end - r.start, vec![idx]));
        }
    }

    let mut plan = PackCoalescedPlan {
        spans: Vec::with_capacity(spans.len()),
        members: Vec::with_capacity(spans.len()),
    };
    for (span, _, members) in spans {
        plan.spans.push(span);
        plan.members.push(members);
    }
    Ok(plan)
}

/// Slices the fetched coalesced `spans` back into one `Bytes` per input range, in input order
/// (`Bytes::new()` for empty ranges). `fetched` holds one buffer per `plan.spans` entry.
pub(crate) fn unpack_pack_coalesced_ranges(
    ranges: &[Range<u64>],
    plan: &PackCoalescedPlan,
    fetched: Vec<Bytes>,
) -> Result<Vec<Bytes>, FormatError> {
    if fetched.len() != plan.spans.len() {
        return Err(FormatError::Corrupt {
            reason: "read_ranges returned wrong coalesced span count",
        });
    }

    if plan.spans.len() != plan.members.len() {
        return Err(FormatError::Corrupt {
            reason: "coalesced pack plan span and member counts differ",
        });
    }

    let mut out = vec![Bytes::new(); ranges.len()];
    for ((span, members), span_bytes) in plan.spans.iter().zip(&plan.members).zip(fetched) {
        let expected = span
            .end
            .checked_sub(span.start)
            .ok_or(FormatError::Corrupt {
                reason: "coalesced pack span end precedes start",
            })?;
        if span_bytes.len() as u64 != expected {
            return Err(FormatError::Corrupt {
                reason: "short read on coalesced pack frame span",
            });
        }
        for &idx in members {
            let r = ranges.get(idx).ok_or(FormatError::Corrupt {
                reason: "coalesced pack member index out of range",
            })?;
            let rel_start_u64 = r
                .start
                .checked_sub(span.start)
                .ok_or(FormatError::Corrupt {
                    reason: "coalesced pack range starts before its span",
                })?;
            let rel_end_u64 = r.end.checked_sub(span.start).ok_or(FormatError::Corrupt {
                reason: "coalesced pack range ends before its span",
            })?;
            let rel_start =
                usize::try_from(rel_start_u64).map_err(|_| FormatError::BoundsExceeded {
                    reason: "coalesced pack range start overflows usize",
                })?;
            let rel_end =
                usize::try_from(rel_end_u64).map_err(|_| FormatError::BoundsExceeded {
                    reason: "coalesced pack range end overflows usize",
                })?;
            if rel_start > rel_end || rel_end > span_bytes.len() {
                return Err(FormatError::Corrupt {
                    reason: "coalesced pack slice out of bounds",
                });
            }
            out[idx] = span_bytes.slice(rel_start..rel_end);
        }
    }
    Ok(out)
}

/// One missing `PB02` posting bucket: its id, absolute pack range, and posting-section-relative range.
pub(crate) struct PostingBucketFetch {
    pub(crate) bid: u16,
    /// Absolute pack range `posting_off + b_start .. posting_off + b_end`.
    pub(crate) range: Range<u64>,
    /// Posting-section-relative `b_start .. b_end` (for `inline_posting` slicing; today's `u32` values).
    pub(crate) rel: Range<u32>,
}

/// Output of [`ChunkPackReader::plan_posting_bucket_ranges`].
pub(crate) struct PostingBucketPlan {
    /// The input `bucket_ids`, copied (the installer fills slot `i` from the cache by `bucket_ids[i]`).
    pub(crate) bucket_ids: Vec<u16>,
    /// One slot per input `bucket_ids` entry, in input order; `Some` for cache hits and empty buckets.
    pub(crate) out: Vec<Option<Arc<PostingBucket>>>,
    /// Distinct missing buckets in first-seen order.
    pub(crate) missing: Vec<PostingBucketFetch>,
}

/// One missing `EB01` edge posting bucket: its `(is_tail, bucket id)` key, absolute pack range, and
/// posting-section-relative range.
pub(crate) struct EdgePostingBucketFetch {
    pub(crate) key: (bool, u16),
    pub(crate) range: Range<u64>,
    pub(crate) rel: Range<u32>,
}

/// Output of [`ChunkPackReader::plan_edge_posting_bucket_ranges`].
pub(crate) struct EdgePostingBucketPlan {
    /// The input tail and head id slices, copied (the installer fills slots by `(true, tail_bids[i])` /
    /// `(false, head_bids[i])`).
    pub(crate) tail_bids: Vec<u16>,
    pub(crate) head_bids: Vec<u16>,
    pub(crate) tail_out: Vec<Option<Arc<PostingBucket>>>,
    pub(crate) head_out: Vec<Option<Arc<PostingBucket>>>,
    /// Distinct missing buckets, tail first, then head, in first-seen order.
    pub(crate) missing: Vec<EdgePostingBucketFetch>,
}

/// The empty `TS03` section: no blooms, no posting index, no edge posting index.
fn empty_trigram_section() -> TrigramSectionData {
    TrigramSectionData {
        edge_blooms: None,
        pack_bloom: None,
        posting_meta: None,
        unindexed_frames: Vec::new(),
        edge_posting: None,
    }
}

/// The empty edge table of a pack with `edge_table_len == 0`.
fn empty_flat_edge_table() -> FlatEdgeTable {
    FlatEdgeTable {
        head_data: Vec::new(),
        head_offs: vec![0],
        tail_data: Vec::new(),
        tail_offs: vec![0],
        min_middle_chunk_raw_len: u32::MAX,
    }
}

/// Range-based reader for an immutable `.ctpk` chunk pack.
pub struct ChunkPackReader {
    reader: Arc<dyn RangeReader>,
    toc: Arc<PackToc>,
    data_end: u64,
    retained_tail: Option<(u64, Bytes)>,
    inline_dict_framed: Option<Bytes>,
    inline_posting: Option<Bytes>,
    inline_trigram: Option<Bytes>,
    inline_edge_table: Option<Bytes>,
}

impl fmt::Debug for ChunkPackReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChunkPackReader")
            .field("file_len", &self.reader.file_len())
            .field("frame_count", &self.toc.frames.len())
            .field("chunk_count", &self.toc.chunks.len())
            .finish()
    }
}

/// Validates that reading `chunk_ids` (and their unique owning frames) stays within
/// `MAX_BATCH_DECODED_BYTES`, accumulating into caller-owned running totals.
pub(crate) fn check_chunks_budget_with_toc(
    toc: &PackToc,
    chunk_ids: &[u32],
    total_chunk_bytes: &mut usize,
    total_frame_bytes: &mut usize,
) -> Result<(), FormatError> {
    let mut seen_chunks = BTreeSet::new();
    let mut seen_frames = BTreeSet::new();
    for &cid in chunk_ids {
        let loc = toc.chunks.get(cid as usize).ok_or(FormatError::Corrupt {
            reason: "chunk_id out of bounds",
        })?;
        if seen_chunks.insert(cid) {
            *total_chunk_bytes = total_chunk_bytes.checked_add(loc.raw_len as usize).ok_or(
                FormatError::BoundsExceeded {
                    reason: "pack chunk decoded bytes overflow",
                },
            )?;
            if *total_chunk_bytes > MAX_BATCH_DECODED_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "requested pack chunk bytes exceed MAX_BATCH_DECODED_BYTES",
                });
            }
        }
        if seen_frames.insert(loc.frame_id) {
            let entry = toc
                .frames
                .get(loc.frame_id as usize)
                .ok_or(FormatError::Corrupt {
                    reason: "frame_id out of bounds",
                })?;
            *total_frame_bytes = total_frame_bytes
                .checked_add(entry.raw_len as usize)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "pack frame decoded bytes overflow",
                })?;
            if *total_frame_bytes > MAX_BATCH_DECODED_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "requested pack frame bytes exceed MAX_BATCH_DECODED_BYTES",
                });
            }
        }
    }
    Ok(())
}

/// Validated absolute range of the trained Zstd dictionary section, `Ok(None)` when the pack has none.
pub(crate) fn validated_dict_range_for_toc(
    toc: &PackToc,
    data_end: u64,
    file_len: u64,
) -> Result<Option<Range<u64>>, FormatError> {
    let ps = &toc.postscript;
    if (ps.flags & PACK_FLAG_HAS_DICT) == 0 || ps.dict_len == 0 {
        return Ok(None);
    }
    let start = ps.dict_off;
    let end = start
        .checked_add(u64::from(ps.dict_len))
        .ok_or(FormatError::BoundsExceeded {
            reason: "pack dict range overflow",
        })?;
    let file_bound = data_end.min(file_len);
    if start < PACK_HEADER_LEN as u64 || end > file_bound {
        return Err(FormatError::Corrupt {
            reason: "pack dict section out of bounds",
        });
    }
    Ok(Some(start..end))
}

/// Decodes the framed dictionary section under `dict_init` (`_guard`) and caches it on `toc`.
pub(crate) fn install_decoder_dict_locked_for_toc(
    toc: &PackToc,
    _guard: &std::sync::MutexGuard<'_, ()>,
    framed: &[u8],
) -> Result<Arc<PackDecoderDict>, FormatError> {
    let ps = &toc.postscript;
    if framed.len() != ps.dict_len as usize {
        return Err(FormatError::Corrupt {
            reason: "short read on pack dict section",
        });
    }
    if let Some(cached) = toc.dict_cache.get() {
        return Ok(Arc::clone(cached));
    }
    let (_, flags, dict_bytes) = read_framed_pack_frame(framed, MAX_PACK_DICT_BYTES)?;
    if flags != 0 {
        return Err(FormatError::Corrupt {
            reason: "pack dict section frame has unexpected flags",
        });
    }
    let decoder_dict = Arc::new(PackDecoderDict::new(&dict_bytes)?);
    let _ = toc.dict_cache.set(Arc::clone(&decoder_dict));
    Ok(decoder_dict)
}

/// Decodes a framed dictionary section fetched outside the lock, taking `dict_init` only for the install.
pub(crate) fn install_decoder_dict_from_framed_for_toc(
    toc: &PackToc,
    framed: &[u8],
) -> Result<Arc<PackDecoderDict>, FormatError> {
    let ps = &toc.postscript;
    if framed.len() != ps.dict_len as usize {
        return Err(FormatError::Corrupt {
            reason: "short read on pack dict section",
        });
    }
    if let Some(cached) = toc.dict_cache.get() {
        return Ok(Arc::clone(cached));
    }
    let guard = toc.dict_init.lock().unwrap_or_else(|p| p.into_inner());
    install_decoder_dict_locked_for_toc(toc, &guard, framed)
}

/// Resolves the dictionary a frame wave needs: the cached one, one decoded from `inline_dict_framed`,
/// or a trailing dictionary range appended to `ranges` (`has_trailing_dict = true`).
pub(crate) fn resolve_or_append_dict_range_for_toc(
    toc: &PackToc,
    data_end: u64,
    file_len: u64,
    inline_dict_framed: Option<&[u8]>,
    needs_dict: bool,
    ranges: &mut Vec<Range<u64>>,
) -> Result<(Option<Arc<PackDecoderDict>>, bool), FormatError> {
    let ps = &toc.postscript;
    if !needs_dict || (ps.flags & PACK_FLAG_HAS_DICT) == 0 || ps.dict_len == 0 {
        return Ok((None, false));
    }
    if let Some(cached) = toc.dict_cache.get() {
        return Ok((Some(Arc::clone(cached)), false));
    }
    if let Some(inline) = inline_dict_framed {
        let guard = toc.dict_init.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(cached) = toc.dict_cache.get() {
            return Ok((Some(Arc::clone(cached)), false));
        }
        return Ok((
            Some(install_decoder_dict_locked_for_toc(toc, &guard, inline)?),
            false,
        ));
    }
    if let Some(dict_range) = validated_dict_range_for_toc(toc, data_end, file_len)? {
        ranges.push(dict_range);
        Ok((None, true))
    } else {
        Ok((None, false))
    }
}

/// Plans the frame groups, the frame (and trailing dictionary) ranges for `chunk_ids`.
pub(crate) fn prepare_frame_chunk_groups_for_toc(
    toc: &PackToc,
    data_end: u64,
    file_len: u64,
    inline_dict_framed: Option<&[u8]>,
    chunk_ids: &[u32],
) -> Result<PreparedFrameGroups, FormatError> {
    let use_flat = !toc.frames.is_empty()
        && chunk_ids.len() >= FLAT_FRAME_GROUP_MIN_CHUNKS
        && toc.frames.len() <= chunk_ids.len().saturating_mul(4);

    let mut frame_groups = Vec::new();
    let mut ranges = Vec::new();
    let mut needs_dict = false;

    if use_flat {
        let mut buckets: Vec<Vec<u32>> = vec![Vec::new(); toc.frames.len()];
        let mut needs_sort: Vec<bool> = vec![false; toc.frames.len()];
        let mut non_empty_frames = 0usize;
        for &cid in chunk_ids {
            let loc = toc.chunks.get(cid as usize).ok_or(FormatError::Corrupt {
                reason: "chunk_id out of bounds",
            })?;
            let fid = loc.frame_id as usize;
            let bucket = buckets.get_mut(fid).ok_or(FormatError::Corrupt {
                reason: "frame_id out of bounds",
            })?;
            if bucket.is_empty() {
                non_empty_frames += 1;
            } else if cid <= bucket[bucket.len() - 1] {
                needs_sort[fid] = true;
            }
            bucket.push(cid);
        }

        frame_groups.reserve(non_empty_frames);
        ranges.reserve(non_empty_frames + 1);
        for (fid, cids) in buckets.into_iter().enumerate() {
            if !cids.is_empty() {
                ChunkPackReader::push_prepared_frame_group(
                    toc,
                    fid as u32,
                    cids,
                    needs_sort[fid],
                    &mut frame_groups,
                    &mut ranges,
                    &mut needs_dict,
                )?;
            }
        }
    } else {
        let mut by_frame: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for &cid in chunk_ids {
            let loc = toc.chunks.get(cid as usize).ok_or(FormatError::Corrupt {
                reason: "chunk_id out of bounds",
            })?;
            by_frame.entry(loc.frame_id).or_default().push(cid);
        }

        frame_groups.reserve(by_frame.len());
        ranges.reserve(by_frame.len() + 1);
        for (fid, cids) in by_frame {
            ChunkPackReader::push_prepared_frame_group(
                toc,
                fid,
                cids,
                true,
                &mut frame_groups,
                &mut ranges,
                &mut needs_dict,
            )?;
        }
    }

    let (dict, has_trailing_dict) = resolve_or_append_dict_range_for_toc(
        toc,
        data_end,
        file_len,
        inline_dict_framed,
        needs_dict,
        &mut ranges,
    )?;

    Ok((frame_groups, ranges, dict, has_trailing_dict))
}

/// Steps 1–4 of `read_trigram_section_uncached`: `Ok(None)` when `trigram_len == 0`, then the
/// length, overflow and bounds checks, returning the section's absolute range.
fn trigram_section_bounds_for_toc(
    toc: &PackToc,
    data_end: u64,
    file_len: u64,
) -> Result<Option<Range<u64>>, FormatError> {
    let ps = &toc.postscript;
    if ps.trigram_len == 0 {
        return Ok(None);
    }
    if (ps.trigram_len as usize) > MAX_BLOOM_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "pack trigram_len exceeds MAX_BLOOM_BYTES",
        });
    }

    let start = ps.trigram_off;
    let end = start
        .checked_add(u64::from(ps.trigram_len))
        .ok_or(FormatError::BoundsExceeded {
            reason: "trigram section range overflow",
        })?;
    let file_bound = data_end.min(file_len);
    if start < PACK_HEADER_LEN as u64 || end > file_bound {
        return Err(FormatError::Corrupt {
            reason: "trigram section out of pack bounds",
        });
    }
    Ok(Some(start..end))
}

/// Plans the `TS03` read: `Ok(None)` when the trigram section is cached, empty (`trigram_len == 0`),
/// or inline; otherwise its range. Bounds errors surface before the inline bytes are used.
pub(crate) fn plan_trigram_range_for_toc(
    toc: &PackToc,
    data_end: u64,
    file_len: u64,
    inline_trigram: Option<&[u8]>,
) -> Result<Option<Range<u64>>, FormatError> {
    if toc.trigram_cache.get().is_some() {
        return Ok(None);
    }
    let Some(range) = trigram_section_bounds_for_toc(toc, data_end, file_len)? else {
        return Ok(None);
    };
    if inline_trigram.is_some() {
        return Ok(None);
    }
    Ok(Some(range))
}

/// Installs the `TS03` section under `trigram_init` (`_guard`): returns the cached section if set,
/// otherwise decodes `fetched` (else the inline bytes) and caches it. Callers hold the lock across the read.
pub(crate) fn install_trigram_section_locked_for_toc<'a>(
    toc: &'a PackToc,
    _guard: &std::sync::MutexGuard<'_, ()>,
    inline_trigram: Option<&[u8]>,
    fetched: Option<&[u8]>,
) -> Result<&'a TrigramSectionData, FormatError> {
    if let Some(cached) = toc.trigram_cache.get() {
        return Ok(cached);
    }
    let data = if toc.postscript.trigram_len == 0 {
        empty_trigram_section()
    } else {
        let section = match fetched.or(inline_trigram) {
            Some(bytes) => bytes,
            None => {
                return Err(FormatError::Corrupt {
                    reason: "pack trigram section not fetched",
                });
            }
        };
        ChunkPackReader::decode_trigram_section(toc, section)?
    };
    let _ = toc.trigram_cache.set(data);
    toc.trigram_cache.get().ok_or(FormatError::Corrupt {
        reason: "trigram cache uninitialized",
    })
}

/// Returns the cached `TS03` section, or installs it from `fetched` / the inline bytes. Takes
/// `trigram_init` only during the install, never across a read.
pub(crate) fn install_trigram_section_for_toc<'a>(
    toc: &'a PackToc,
    inline_trigram: Option<&[u8]>,
    fetched: Option<&[u8]>,
) -> Result<&'a TrigramSectionData, FormatError> {
    if let Some(cached) = toc.trigram_cache.get() {
        return Ok(cached);
    }
    let guard = toc.trigram_init.lock().unwrap_or_else(|p| p.into_inner());
    install_trigram_section_locked_for_toc(toc, &guard, inline_trigram, fetched)
}

/// Plans the `PB02` posting-bucket reads for `bucket_ids` (the pure part of `load_posting_buckets`):
/// serves cache hits, inserts empty buckets into the cache, and lists the distinct missing buckets.
pub(crate) fn plan_posting_bucket_ranges_for_toc(
    toc: &PackToc,
    ts: &TrigramSectionData,
    bucket_ids: &[u16],
) -> Result<PostingBucketPlan, FormatError> {
    let Some(ref meta) = ts.posting_meta else {
        return Err(FormatError::Corrupt {
            reason: "posting index missing from pack",
        });
    };
    for &bid in bucket_ids {
        if usize::from(bid) >= usize::from(meta.num_buckets) {
            return Err(FormatError::Corrupt {
                reason: "posting bucket id out of range",
            });
        }
    }
    let ps = &toc.postscript;
    let posting_off = ps
        .trigram_off
        .checked_sub(u64::from(ps.posting_len))
        .ok_or(FormatError::Corrupt {
            reason: "pack posting_off underflows trigram_off",
        })?;

    let mut out: Vec<Option<Arc<PostingBucket>>> = vec![None; bucket_ids.len()];
    let mut missing: Vec<PostingBucketFetch> = Vec::new();
    let mut seen_missing: Vec<u16> = Vec::new();
    {
        let mut cache = toc
            .posting_buckets
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for (i, &bid) in bucket_ids.iter().enumerate() {
            if let Some(cached) = cache.get(&bid) {
                out[i] = Some(Arc::clone(cached));
                continue;
            }
            let b_start = meta.bucket_offsets[usize::from(bid)];
            let b_end = meta.bucket_offsets[usize::from(bid) + 1];
            if b_start == b_end {
                let empty = Arc::new(PostingBucket::empty());
                cache.insert(bid, Arc::clone(&empty));
                out[i] = Some(empty);
                continue;
            }
            if !seen_missing.contains(&bid) {
                seen_missing.push(bid);
                let start = posting_off.checked_add(u64::from(b_start)).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "posting bucket offset overflow",
                    },
                )?;
                let end = posting_off.checked_add(u64::from(b_end)).ok_or(
                    FormatError::BoundsExceeded {
                        reason: "posting bucket end overflow",
                    },
                )?;
                missing.push(PostingBucketFetch {
                    bid,
                    range: start..end,
                    rel: b_start..b_end,
                });
            }
        }
    }

    Ok(PostingBucketPlan {
        bucket_ids: bucket_ids.to_vec(),
        out,
        missing,
    })
}

/// Decodes the `fetched` buffers (one per `plan.missing` entry, in order) into posting buckets, caches
/// them, and returns the buckets in `bucket_ids` order.
pub(crate) fn install_posting_buckets_for_toc(
    toc: &PackToc,
    plan: PostingBucketPlan,
    fetched: Vec<Bytes>,
) -> Result<Vec<Arc<PostingBucket>>, FormatError> {
    let PostingBucketPlan {
        bucket_ids,
        mut out,
        missing,
    } = plan;
    if fetched.len() != missing.len() {
        return Err(FormatError::Corrupt {
            reason: "posting bucket fetch count mismatch",
        });
    }
    if out.len() != bucket_ids.len() {
        return Err(FormatError::Corrupt {
            reason: "posting bucket plan slot count mismatch",
        });
    }
    let mut decoded_missing: Vec<(u16, Arc<PostingBucket>)> = Vec::with_capacity(missing.len());
    for (m, raw) in missing.into_iter().zip(fetched) {
        let expected = m
            .range
            .end
            .checked_sub(m.range.start)
            .ok_or(FormatError::Corrupt {
                reason: "posting bucket range end precedes start",
            })?;
        if raw.len() as u64 != expected {
            return Err(FormatError::Corrupt {
                reason: "short read on pb02 posting bucket",
            });
        }
        decoded_missing.push((m.bid, Arc::new(PostingBucket::decode(&raw)?)));
    }

    {
        let mut cache = toc
            .posting_buckets
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for (bid, bucket) in decoded_missing {
            cache.entry(bid).or_insert(bucket);
        }
        for (i, slot) in out.iter_mut().enumerate() {
            if slot.is_none() {
                let bid = bucket_ids.get(i).ok_or(FormatError::Corrupt {
                    reason: "posting bucket plan slot index out of range",
                })?;
                let cached = cache.get(bid).ok_or(FormatError::Corrupt {
                    reason: "posting bucket cache missing after decode",
                })?;
                *slot = Some(Arc::clone(cached));
            }
        }
    }

    Ok(out.into_iter().flatten().collect())
}

impl ChunkPackReader {
    /// Opens a `.ctpk` pack by reading its tail in 1 GET (`384 KiB` on remote readers for packs
    /// `<= 4 MiB`, else `PACK_DEFAULT_TAIL_HINT` = `256 KiB`).
    pub fn open(reader: Arc<dyn RangeReader>) -> Result<Self, FormatError> {
        Self::open_with_tail_hint(reader, None)
    }

    /// Opens a `.ctpk` pack with a custom tail-read hint.
    pub fn open_with_tail_hint(
        reader: Arc<dyn RangeReader>,
        tail_hint: Option<u32>,
    ) -> Result<Self, FormatError> {
        let opened = drive_pack_open(reader.as_ref(), tail_hint)?;
        Self::from_opened_with_reader(reader, opened)
    }

    /// Builds a [`ChunkPackReader`] from an opened TOC over `reader`.
    ///
    /// On a retained tail the reader is wrapped in a [`crate::io::TailCachedReader`] and the
    /// inline sections keep pointing into the tail; otherwise they are copied, so the whole
    /// tail is never pinned.
    pub(crate) fn from_opened_with_reader(
        reader: Arc<dyn RangeReader>,
        opened: OpenedPackToc,
    ) -> Result<Self, FormatError> {
        if reader.file_len() != opened.file_len {
            return Err(FormatError::Corrupt {
                reason: "pack reader file_len mismatch",
            });
        }
        let OpenedPackToc {
            toc,
            file_len: _,
            data_end,
            retained_tail,
            inline_dict_framed,
            inline_posting,
            inline_trigram,
            inline_edge_table,
        } = opened;
        let retained_tail_kept = retained_tail.clone();
        let (reader, copy_inline): (Arc<dyn RangeReader>, bool) = match retained_tail {
            Some((tail_start, tail)) => (
                Arc::new(crate::io::TailCachedReader::new(reader, tail_start, tail)?),
                false,
            ),
            None => (reader, true),
        };
        let own = |b: Option<Bytes>| {
            if copy_inline {
                b.map(|b| Bytes::copy_from_slice(&b))
            } else {
                b
            }
        };
        Ok(Self {
            reader,
            toc,
            data_end,
            retained_tail: retained_tail_kept,
            inline_dict_framed: own(inline_dict_framed),
            inline_posting: own(inline_posting),
            inline_trigram: own(inline_trigram),
            inline_edge_table: own(inline_edge_table),
        })
    }

    /// Zero-I/O constructor from an externally cached [`Arc<PackToc>`].
    pub fn open_with_toc(
        reader: Arc<dyn RangeReader>,
        toc: Arc<PackToc>,
    ) -> Result<Self, FormatError> {
        let file_len = reader.file_len();
        let min_len = (PACK_HEADER_LEN + PACK_POSTSCRIPT_LEN) as u64;
        if file_len < min_len {
            return Err(FormatError::Corrupt {
                reason: "pack file smaller than header + postscript",
            });
        }
        let ps = &toc.postscript;
        let toc_stored_u64 = u64::from(ps.toc_stored_len);
        if toc_stored_u64 > file_len - PACK_HEADER_LEN as u64 {
            return Err(FormatError::Corrupt {
                reason: "pack toc_stored_len exceeds file data bounds",
            });
        }
        let data_end = file_len - toc_stored_u64;
        let _ = validate_trailer_sections(ps, data_end)?;

        Ok(Self {
            reader,
            toc,
            data_end,
            retained_tail: None,
            inline_dict_framed: None,
            inline_posting: None,
            inline_trigram: None,
            inline_edge_table: None,
        })
    }

    pub(crate) fn validated_dict_range(&self) -> Result<Option<Range<u64>>, FormatError> {
        validated_dict_range_for_toc(&self.toc, self.data_end, self.reader.file_len())
    }

    fn install_decoder_dict_locked(
        &self,
        guard: &std::sync::MutexGuard<'_, ()>,
        framed: &[u8],
    ) -> Result<Arc<PackDecoderDict>, FormatError> {
        install_decoder_dict_locked_for_toc(&self.toc, guard, framed)
    }

    pub(crate) fn install_decoder_dict_from_framed(
        &self,
        framed: &[u8],
    ) -> Result<Arc<PackDecoderDict>, FormatError> {
        install_decoder_dict_from_framed_for_toc(&self.toc, framed)
    }

    fn read_ranges_remote_coalesced(
        &self,
        ranges: &[Range<u64>],
        mode: PackCoalesceMode,
    ) -> Result<Vec<Bytes>, FormatError> {
        let plan = plan_pack_coalesced_ranges(ranges, self.retained_tail_start(), mode)?;
        if plan.spans.is_empty() {
            return Ok(vec![Bytes::new(); ranges.len()]);
        }
        let fetched = self.reader.read_ranges(&plan.spans)?;
        unpack_pack_coalesced_ranges(ranges, &plan, fetched)
    }

    fn fetch_frames_and_dict(
        &self,
        ranges: &[Range<u64>],
        expected_frames: usize,
        dict: Option<Arc<PackDecoderDict>>,
        has_trailing_dict: bool,
        mode: PackCoalesceMode,
    ) -> Result<(Vec<Bytes>, Option<Arc<PackDecoderDict>>), FormatError> {
        let expected_total = expected_frames + usize::from(has_trailing_dict);
        if ranges.len() != expected_total {
            return Err(FormatError::Corrupt {
                reason: "read_ranges input range count mismatch",
            });
        }
        let mut fetched = if !self.reader.is_remote() || ranges.len() <= 1 {
            let parts = self.reader.read_ranges(ranges)?;
            if parts.len() != expected_total {
                return Err(FormatError::Corrupt {
                    reason: "read_ranges returned wrong frame count",
                });
            }
            parts
        } else {
            self.read_ranges_remote_coalesced(ranges, mode)?
        };
        let dict = if has_trailing_dict {
            let Some(dict_framed) = fetched.pop() else {
                return Err(FormatError::Corrupt {
                    reason: "read_ranges missing trailing pack dict range",
                });
            };
            Some(self.install_decoder_dict_from_framed(&dict_framed)?)
        } else {
            dict
        };
        Ok((fetched, dict))
    }

    fn load_decoder_dict(&self) -> Result<Option<Arc<PackDecoderDict>>, FormatError> {
        let ps = &self.toc.postscript;
        if (ps.flags & PACK_FLAG_HAS_DICT) == 0 || ps.dict_len == 0 {
            return Ok(None);
        }
        if let Some(cached) = self.toc.dict_cache.get() {
            return Ok(Some(Arc::clone(cached)));
        }
        let guard = self.toc.dict_init.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(cached) = self.toc.dict_cache.get() {
            return Ok(Some(Arc::clone(cached)));
        }
        if let Some(ref inline) = self.inline_dict_framed {
            return Ok(Some(self.install_decoder_dict_locked(&guard, inline)?));
        }
        let Some(range) = self.validated_dict_range()? else {
            return Ok(None);
        };
        let bytes = self.reader.read_range(range)?;
        Ok(Some(self.install_decoder_dict_locked(&guard, &bytes)?))
    }

    /// Returns the decoded [`PackToc`].
    pub fn toc(&self) -> &PackToc {
        &self.toc
    }

    /// Returns the 128-bit pack identifier.
    pub fn pack_id(&self) -> [u8; 16] {
        self.toc.postscript.pack_id
    }

    /// Returns the pack's [`PackPostscript`].
    pub fn postscript(&self) -> &PackPostscript {
        &self.toc.postscript
    }

    /// Reads and CRC-verifies the raw `PF` frame bytes (without decompressing).
    pub fn read_frame_raw(&self, frame_id: u32) -> Result<Bytes, FormatError> {
        let entry = self
            .toc
            .frames
            .get(frame_id as usize)
            .ok_or(FormatError::Corrupt {
                reason: "frame_id out of bounds",
            })?;
        let range = frame_byte_range(entry)?;
        let raw = self.reader.read_range(range)?;
        let _ = verify_pack_frame_matches_entry(&raw, entry)?;
        Ok(raw)
    }

    /// Reads, CRC-verifies, and decompresses frame `frame_id`.
    pub fn read_frame_decompressed(&self, frame_id: u32) -> Result<Vec<u8>, FormatError> {
        let entry = self
            .toc
            .frames
            .get(frame_id as usize)
            .ok_or(FormatError::Corrupt {
                reason: "frame_id out of bounds",
            })?;
        let dict = if (entry.flags & PACK_FRAME_FLAG_USES_DICT) != 0 {
            self.load_decoder_dict()?
        } else {
            None
        };
        let raw = self.reader.read_range(frame_byte_range(entry)?)?;
        let vf = verify_pack_frame_matches_entry(&raw, entry)?;
        let mut dict_decomp = PackFrameDecompressor::new();
        let decoded = decompress_verified_pack_frame_with_decompressor(
            vf,
            MAX_FRAME_RAW_BYTES,
            dict.as_deref(),
            &mut dict_decomp,
        )?;
        if decoded.len() != entry.raw_len as usize {
            return Err(FormatError::Corrupt {
                reason: "decompressed frame length does not match FrameEntry",
            });
        }
        Ok(decoded)
    }

    /// Validates that reading the unique `chunk_ids` (and their unique owning frames)
    /// stays within `MAX_BATCH_DECODED_BYTES`, accumulating into caller-owned running totals.
    pub(crate) fn check_chunks_budget(
        &self,
        chunk_ids: &[u32],
        total_chunk_bytes: &mut usize,
        total_frame_bytes: &mut usize,
    ) -> Result<(), FormatError> {
        check_chunks_budget_with_toc(&self.toc, chunk_ids, total_chunk_bytes, total_frame_bytes)
    }

    /// Reads all requested `chunk_ids`, coalescing frame reads into a single `read_ranges` wave.
    pub fn read_chunks(&self, chunk_ids: &[u32]) -> Result<HashMap<u32, Vec<u8>>, FormatError> {
        Ok(self
            .read_chunks_as_bytes(chunk_ids)?
            .into_iter()
            .map(|(cid, bytes)| (cid, bytes.to_vec()))
            .collect())
    }

    /// Like [`Self::read_chunks`], but returns zero-copy [`Bytes`] slices of the decoded frames.
    /// An empty `chunk_ids` returns an empty map without any read.
    pub(crate) fn read_chunks_as_bytes(
        &self,
        chunk_ids: &[u32],
    ) -> Result<HashMap<u32, Bytes>, FormatError> {
        self.read_chunks_as_bytes_with_mode(chunk_ids, PackCoalesceMode::Point)
    }

    /// Like [`Self::read_chunks_as_bytes`], using the given [`PackCoalesceMode`] for remote
    /// range coalescing.
    pub(crate) fn read_chunks_as_bytes_with_mode(
        &self,
        chunk_ids: &[u32],
        mode: PackCoalesceMode,
    ) -> Result<HashMap<u32, Bytes>, FormatError> {
        if chunk_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let mut total_chunk_bytes = 0usize;
        let mut total_frame_bytes = 0usize;
        self.check_chunks_budget(chunk_ids, &mut total_chunk_bytes, &mut total_frame_bytes)?;
        let (frame_groups, ranges, dict, has_trailing_dict) =
            self.prepare_frame_chunk_groups(chunk_ids)?;
        let (frame_bytes_list, dict) =
            self.fetch_frames_and_dict(&ranges, frame_groups.len(), dict, has_trailing_dict, mode)?;
        decompress_fetched_frame_groups_as_bytes_with_toc(
            &self.toc,
            &frame_groups,
            &frame_bytes_list,
            dict.as_deref(),
        )
    }

    pub(crate) fn prepare_frame_chunk_groups(
        &self,
        chunk_ids: &[u32],
    ) -> Result<PreparedFrameGroups, FormatError> {
        prepare_frame_chunk_groups_for_toc(
            &self.toc,
            self.data_end,
            self.reader.file_len(),
            self.inline_dict_framed.as_deref(),
            chunk_ids,
        )
    }

    fn push_prepared_frame_group(
        toc: &PackToc,
        fid: u32,
        mut cids: Vec<u32>,
        sort_dedup: bool,
        frame_groups: &mut Vec<(u32, Vec<u32>)>,
        ranges: &mut Vec<Range<u64>>,
        needs_dict: &mut bool,
    ) -> Result<(), FormatError> {
        if sort_dedup {
            cids.sort_unstable();
            cids.dedup();
        }
        let entry = toc.frames.get(fid as usize).ok_or(FormatError::Corrupt {
            reason: "frame_id out of bounds",
        })?;
        if (entry.flags & PACK_FRAME_FLAG_USES_DICT) != 0 {
            *needs_dict = true;
        }
        ranges.push(frame_byte_range(entry)?);
        frame_groups.push((fid, cids));
        Ok(())
    }

    /// Fetches all frames (and any needed dictionary) required for `chunk_ids` in one coalesced wave.
    pub(crate) fn prepare_and_fetch_frames(
        &self,
        chunk_ids: &[u32],
    ) -> Result<FetchedFrameGroups, FormatError> {
        self.prepare_and_fetch_frames_with_mode(chunk_ids, PackCoalesceMode::Scan)
    }

    /// Like [`Self::prepare_and_fetch_frames`], using the specified remote coalescing mode.
    pub(crate) fn prepare_and_fetch_frames_with_mode(
        &self,
        chunk_ids: &[u32],
        mode: PackCoalesceMode,
    ) -> Result<FetchedFrameGroups, FormatError> {
        self.fetch_frame_chunk_groups(chunk_ids, mode)
    }

    fn fetch_frame_chunk_groups(
        &self,
        chunk_ids: &[u32],
        mode: PackCoalesceMode,
    ) -> Result<FetchedFrameGroups, FormatError> {
        let (frame_groups, ranges, dict, has_trailing_dict) =
            self.prepare_frame_chunk_groups(chunk_ids)?;
        let (frame_bytes_list, dict) =
            self.fetch_frames_and_dict(&ranges, frame_groups.len(), dict, has_trailing_dict, mode)?;
        Ok((frame_groups, frame_bytes_list, dict))
    }

    /// Verifies and decompresses a single `PF` frame, returning requested chunk slices as
    /// zero-copy [`Bytes`] slices when requested bytes cover at least half of the frame (or
    /// waste `<= 16 KiB`), and tightly copied [`Bytes`] otherwise so unused frame memory is freed.
    pub(crate) fn decompress_frame_chunks_as_bytes<'a>(
        &self,
        fid: u32,
        raw: &Bytes,
        cids: &[u32],
        dict: Option<&'a PackDecoderDict>,
        dict_decomp: &mut PackFrameDecompressor<'a>,
    ) -> Result<Vec<(u32, Bytes)>, FormatError> {
        decompress_frame_chunks_as_bytes_with_toc(&self.toc, fid, raw, cids, dict, dict_decomp)
    }

    /// Fetches and decompresses all requested unique `chunk_ids` as guarded zero-copy [`Bytes`],
    /// reusing a per-worker [`PackFrameDecompressor`] and sizing worker threads from compressed work.
    pub(crate) fn scan_chunks_as_bytes_parallel(
        &self,
        chunk_ids: &[u32],
        read_threads: usize,
        mode: PackCoalesceMode,
    ) -> Result<Vec<(u32, Bytes)>, FormatError> {
        if chunk_ids.is_empty() {
            return Ok(Vec::new());
        }

        let (frame_groups, frame_bytes_list, dict) =
            self.fetch_frame_chunk_groups(chunk_ids, mode)?;
        let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);
        let mut compressed_frames = 0usize;
        let mut compressed_raw_bytes = 0usize;
        for &(fid, _) in &frame_groups {
            let entry = &self.toc.frames[fid as usize];
            if entry.codec != Codec::None {
                compressed_frames += 1;
                compressed_raw_bytes = compressed_raw_bytes.saturating_add(entry.raw_len as usize);
            }
        }

        if threads <= 1
            || frame_groups.len() <= 1
            || (compressed_frames < 2 && compressed_raw_bytes < 128 * 1024)
        {
            let mut dict_decomp = PackFrameDecompressor::new();
            let mut out = Vec::with_capacity(chunk_ids.len());
            for ((fid, cids), raw) in frame_groups.iter().zip(frame_bytes_list.iter()) {
                let mut pairs = self.decompress_frame_chunks_as_bytes(
                    *fid,
                    raw,
                    cids,
                    dict.as_deref(),
                    &mut dict_decomp,
                )?;
                out.append(&mut pairs);
            }
            return Ok(out);
        }

        let workers = compressed_frames
            .max(compressed_raw_bytes / (128 * 1024))
            .clamp(1, threads)
            .min(frame_groups.len());

        let mut frame_tasks: Vec<(u32, Bytes, Vec<u32>)> = frame_groups
            .into_iter()
            .zip(frame_bytes_list)
            .map(|((fid, cids), raw)| (fid, raw, cids))
            .collect();
        // LPT scheduling: start the largest compressed frames first so skewed packs finish sooner
        // (`Codec::None` frames need no decompression and carry `work_len = 0`).
        frame_tasks.sort_unstable_by_key(|(fid, _, _)| {
            let entry = &self.toc.frames[*fid as usize];
            let work_len = if entry.codec == Codec::None {
                0
            } else {
                entry.raw_len
            };
            std::cmp::Reverse(work_len)
        });

        let per_frame = parallel_map_in_order_static_with_ctx(
            (Arc::clone(&self.toc), dict),
            frame_tasks,
            workers,
            |(toc, dict), worker| {
                worker.run_with_init(
                    || Ok(PackFrameDecompressor::new()),
                    |dict_decomp, (fid, raw, cids)| {
                        decompress_frame_chunks_as_bytes_with_toc(
                            toc,
                            fid,
                            &raw,
                            &cids,
                            dict.as_deref(),
                            dict_decomp,
                        )
                    },
                )
            },
        )?;

        let total: usize = per_frame.iter().map(Vec::len).sum();
        let mut out = Vec::with_capacity(total);
        for mut items in per_frame {
            out.append(&mut items);
        }
        Ok(out)
    }

    /// Returns the shared decoded [`PackToc`] for external metadata caching.
    pub fn toc_arc(&self) -> &Arc<PackToc> {
        &self.toc
    }

    #[inline]
    pub(crate) fn supports_parallel_local_reads(&self) -> bool {
        self.reader.supports_parallel_local_reads()
    }

    /// Whether the backing reader is a high-latency remote store (`RangeReader::is_remote`).
    pub(crate) fn is_remote(&self) -> bool {
        self.reader.is_remote()
    }

    /// Start of the retained pack tail, when the pack keeps one (`None` otherwise).
    pub(crate) fn retained_tail_start(&self) -> Option<u64> {
        self.retained_tail.as_ref().map(|(start, _)| *start)
    }

    /// Reconstructs an [`OpenedPackToc`] view (O(1) `Arc`/`Bytes` clones) for Sans-I/O sync drivers.
    pub(crate) fn opened_pack_toc(&self) -> OpenedPackToc {
        OpenedPackToc {
            toc: Arc::clone(&self.toc),
            file_len: self.reader.file_len(),
            data_end: self.data_end,
            retained_tail: self.retained_tail.clone(),
            inline_dict_framed: self.inline_dict_framed.clone(),
            inline_posting: self.inline_posting.clone(),
            inline_trigram: self.inline_trigram.clone(),
            inline_edge_table: self.inline_edge_table.clone(),
        }
    }

    /// The inline `PB02` posting section, when the pack carries one in its tail.
    pub(crate) fn inline_posting(&self) -> Option<&Bytes> {
        self.inline_posting.as_ref()
    }

    /// Reads `ranges` as given, one wave, without any coalescing (the caller has already planned it).
    pub(crate) fn read_pack_ranges_raw(
        &self,
        ranges: &[Range<u64>],
    ) -> Result<Vec<Bytes>, FormatError> {
        self.reader.read_ranges(ranges)
    }

    /// Stepper form of [`Self::trigram_section_cached`]'s install: fast-paths the cache, otherwise decodes
    /// `fetched` (else the inline bytes) under `trigram_init`, which is held only during the install.
    pub(crate) fn install_trigram_section(
        &self,
        fetched: Option<&[u8]>,
    ) -> Result<&TrigramSectionData, FormatError> {
        install_trigram_section_for_toc(&self.toc, self.inline_trigram.as_deref(), fetched)
    }

    /// Stepper form of [`Self::read_edge_table_flat`]'s install: fast-paths `edge_table_cache`, otherwise
    /// decodes `fetched` (else the inline bytes) under `edge_table_init`, held only during the install.
    pub(crate) fn install_edge_table(
        &self,
        fetched: Option<Bytes>,
    ) -> Result<Arc<FlatEdgeTable>, FormatError> {
        if let Some(cached) = self.toc.edge_table_cache.get() {
            return Ok(Arc::clone(cached));
        }
        let guard = self
            .toc
            .edge_table_init
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.install_edge_table_locked(&guard, fetched)
    }

    fn decompress_and_visit_frame<'a, F>(
        &self,
        fid: u32,
        raw: &[u8],
        cids: &[u32],
        dict: Option<&'a PackDecoderDict>,
        dict_decomp: &mut PackFrameDecompressor<'a>,
        visit: F,
    ) -> Result<(), FormatError>
    where
        F: FnMut(u32, &[u8]),
    {
        decompress_and_visit_frame_with_toc(&self.toc, fid, raw, cids, dict, dict_decomp, visit)
    }

    /// Scans all requested unique `chunk_ids` in a single `read_ranges` wave, passing each
    /// chunk slice directly from the decompressed frame buffer with zero per-chunk clones.
    pub fn scan_chunks_in_frames<F>(&self, chunk_ids: &[u32], visit: F) -> Result<(), FormatError>
    where
        F: FnMut(u32, &[u8]),
    {
        self.scan_chunks_in_frames_cancellable(chunk_ids, None, visit)
    }

    pub(crate) fn scan_chunks_in_frames_cancellable<F>(
        &self,
        chunk_ids: &[u32],
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut visit: F,
    ) -> Result<(), FormatError>
    where
        F: FnMut(u32, &[u8]),
    {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        if chunk_ids.is_empty() {
            return Ok(());
        }

        let (frame_groups, frame_bytes_list, dict) =
            self.fetch_frame_chunk_groups(chunk_ids, PackCoalesceMode::Scan)?;
        let mut dict_decomp = PackFrameDecompressor::new();

        for ((fid, cids), raw) in frame_groups.iter().zip(frame_bytes_list.iter()) {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            self.decompress_and_visit_frame(
                *fid,
                raw,
                cids,
                dict.as_deref(),
                &mut dict_decomp,
                &mut visit,
            )?;
        }

        Ok(())
    }

    /// Parallel variant of [`Self::scan_chunks_in_frames`], fetching all needed frames in one
    /// coalesced `read_ranges` wave and decompressing/visiting frames across up to `read_threads`
    /// workers (falling back to sequential execution when `read_threads <= 1` or `<= 1` frame).
    pub fn scan_chunks_in_frames_parallel<S, T, Init, F>(
        &self,
        chunk_ids: &[u32],
        read_threads: usize,
        init: Init,
        f: F,
    ) -> Result<Vec<T>, FormatError>
    where
        T: Send,
        Init: Fn() -> Result<S, FormatError> + Sync,
        F: Fn(&mut S, u32, &[u8]) -> Option<T> + Sync,
    {
        self.scan_chunks_in_frames_parallel_cancellable(chunk_ids, read_threads, None, init, f)
    }

    pub(crate) fn scan_chunks_in_frames_parallel_cancellable<S, T, Init, F>(
        &self,
        chunk_ids: &[u32],
        read_threads: usize,
        cancel: Option<&Arc<dyn CancelFlag>>,
        init: Init,
        f: F,
    ) -> Result<Vec<T>, FormatError>
    where
        T: Send,
        Init: Fn() -> Result<S, FormatError> + Sync,
        F: Fn(&mut S, u32, &[u8]) -> Option<T> + Sync,
    {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        if chunk_ids.is_empty() {
            return Ok(Vec::new());
        }

        let (frame_groups, frame_bytes_list, dict) =
            self.fetch_frame_chunk_groups(chunk_ids, PackCoalesceMode::Scan)?;

        let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);
        let mut compressed_frames = 0usize;
        let mut total_raw_bytes = 0usize;
        for &(fid, _) in &frame_groups {
            let entry = &self.toc.frames[fid as usize];
            if entry.codec != Codec::None {
                compressed_frames += 1;
            }
            total_raw_bytes = total_raw_bytes.saturating_add(entry.raw_len as usize);
        }
        if threads <= 1
            || frame_groups.len() <= 1
            || (compressed_frames < 4 && total_raw_bytes < 2 * 1024 * 1024)
        {
            let mut state = init()?;
            let mut dict_decomp = PackFrameDecompressor::new();
            let mut out = Vec::new();
            for ((fid, cids), raw) in frame_groups.iter().zip(frame_bytes_list.iter()) {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                self.decompress_and_visit_frame(
                    *fid,
                    raw,
                    cids,
                    dict.as_deref(),
                    &mut dict_decomp,
                    |cid, slice| {
                        if let Some(item) = f(&mut state, cid, slice) {
                            out.push(item);
                        }
                    },
                )?;
            }
            return Ok(out);
        }

        let workers = threads.min(frame_groups.len());

        let frame_tasks: Vec<(u32, Bytes, Vec<u32>)> = frame_groups
            .into_iter()
            .zip(frame_bytes_list)
            .map(|((fid, cids), raw)| (fid, raw, cids))
            .collect();

        let per_frame = parallel_map_in_order_with_init(
            frame_tasks,
            workers,
            || Ok((init()?, PackFrameDecompressor::new())),
            |(state, dict_decomp), (fid, raw, cids)| {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                let mut frame_out = Vec::new();
                self.decompress_and_visit_frame(
                    fid,
                    &raw,
                    &cids,
                    dict.as_deref(),
                    dict_decomp,
                    |cid, slice| {
                        if let Some(item) = f(state, cid, slice) {
                            frame_out.push(item);
                        }
                    },
                )?;
                Ok(frame_out)
            },
        )?;

        let total: usize = per_frame.iter().map(Vec::len).sum();
        let mut out = Vec::with_capacity(total);
        for mut items in per_frame {
            out.append(&mut items);
        }
        Ok(out)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn decompress_and_run_frame<'a, S, T, F>(
        &self,
        fid: u32,
        raw: &[u8],
        cids: &[u32],
        dict: Option<&'a PackDecoderDict>,
        dict_decomp: &mut PackFrameDecompressor<'a>,
        state: &mut S,
        f: &F,
    ) -> Result<Option<T>, FormatError>
    where
        F: Fn(&mut S, u32, &[u8], &[u32]) -> Result<Option<T>, FormatError>,
    {
        decompress_and_run_frame_with_toc(&self.toc, fid, raw, cids, dict, dict_decomp, state, f)
    }

    /// Frame-level variant of [`Self::scan_chunks_in_frames_parallel`] that passes the full
    /// decompressed frame buffer and its requested `chunk_ids` to `f`, enabling callers (e.g.
    /// Phase-1 substring search) to retain matched rows' chunks (including same-frame siblings)
    /// without re-reading the frame in Phase 2.
    #[cfg(test)]
    pub(crate) fn scan_frames_parallel<S, T, Init, F>(
        &self,
        chunk_ids: &[u32],
        read_threads: usize,
        init: Init,
        f: F,
    ) -> Result<Vec<T>, FormatError>
    where
        T: Send,
        Init: Fn() -> Result<S, FormatError> + Sync,
        F: Fn(&mut S, u32, &[u8], &[u32]) -> Result<Option<T>, FormatError> + Sync,
    {
        self.scan_frames_parallel_cancellable(chunk_ids, read_threads, None, init, f)
    }

    #[cfg(test)]
    pub(crate) fn scan_frames_parallel_cancellable<S, T, Init, F>(
        &self,
        chunk_ids: &[u32],
        read_threads: usize,
        cancel: Option<&Arc<dyn CancelFlag>>,
        init: Init,
        f: F,
    ) -> Result<Vec<T>, FormatError>
    where
        T: Send,
        Init: Fn() -> Result<S, FormatError> + Sync,
        F: Fn(&mut S, u32, &[u8], &[u32]) -> Result<Option<T>, FormatError> + Sync,
    {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        if chunk_ids.is_empty() {
            return Ok(Vec::new());
        }

        let (frame_groups, frame_bytes_list, dict) =
            self.fetch_frame_chunk_groups(chunk_ids, PackCoalesceMode::Scan)?;

        let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);
        let mut compressed_frames = 0usize;
        let mut total_raw_bytes = 0usize;
        for &(fid, _) in &frame_groups {
            let entry = &self.toc.frames[fid as usize];
            if entry.codec != Codec::None {
                compressed_frames += 1;
            }
            total_raw_bytes = total_raw_bytes.saturating_add(entry.raw_len as usize);
        }

        if threads <= 1
            || frame_groups.len() <= 1
            || (compressed_frames < 4 && total_raw_bytes < 2 * 1024 * 1024)
        {
            let mut state = init()?;
            let mut dict_decomp = PackFrameDecompressor::new();
            let mut out = Vec::new();
            for ((fid, cids), raw) in frame_groups.iter().zip(frame_bytes_list.iter()) {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                if let Some(item) = self.decompress_and_run_frame(
                    *fid,
                    raw,
                    cids,
                    dict.as_deref(),
                    &mut dict_decomp,
                    &mut state,
                    &f,
                )? {
                    out.push(item);
                }
            }
            return Ok(out);
        }

        let workers = threads.min(frame_groups.len());

        let frame_tasks: Vec<(u32, Bytes, Vec<u32>)> = frame_groups
            .into_iter()
            .zip(frame_bytes_list)
            .map(|((fid, cids), raw)| (fid, raw, cids))
            .collect();

        let per_frame = parallel_map_in_order_with_init(
            frame_tasks,
            workers,
            || Ok((init()?, PackFrameDecompressor::new())),
            |(state, dict_decomp), (fid, raw, cids)| {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                self.decompress_and_run_frame(
                    fid,
                    &raw,
                    &cids,
                    dict.as_deref(),
                    dict_decomp,
                    state,
                    &f,
                )
            },
        )?;

        Ok(per_frame.into_iter().flatten().collect())
    }

    fn parallel_frame_scan_workers(
        &self,
        frame_groups: &[(u32, Vec<u32>)],
        read_threads: usize,
    ) -> Option<usize> {
        let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);
        let mut compressed_frames = 0usize;
        let mut total_raw_bytes = 0usize;
        for &(fid, _) in frame_groups {
            let entry = &self.toc.frames[fid as usize];
            if entry.codec != Codec::None {
                compressed_frames += 1;
            }
            total_raw_bytes = total_raw_bytes.saturating_add(entry.raw_len as usize);
        }
        let run_parallel = threads > 1
            && !crate::parallel::in_parallel_scope()
            && frame_groups.len() > 1
            && !(compressed_frames < 4 && total_raw_bytes < 2 * 1024 * 1024);
        run_parallel.then(|| threads.min(frame_groups.len()))
    }

    pub(crate) fn scan_chunks_in_frames_parallel_static_cancellable<S, T, Init, F>(
        &self,
        chunk_ids: &[u32],
        read_threads: usize,
        cancel: Option<&Arc<dyn CancelFlag>>,
        init: Init,
        f: F,
    ) -> Result<Vec<T>, FormatError>
    where
        T: Send + 'static,
        Init: Fn() -> Result<S, FormatError> + Send + Sync + 'static,
        F: Fn(&mut S, u32, &[u8]) -> Option<T> + Send + Sync + 'static,
    {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        if chunk_ids.is_empty() {
            return Ok(Vec::new());
        }

        let (frame_groups, ranges, dict, has_trailing_dict) =
            self.prepare_frame_chunk_groups(chunk_ids)?;
        let workers_opt = self.parallel_frame_scan_workers(&frame_groups, read_threads);

        let per_frame = if let Some(workers) = workers_opt
            && self.reader.supports_parallel_local_reads()
        {
            let dict = if has_trailing_dict {
                self.load_decoder_dict()?
            } else {
                dict
            };
            parallel_map_in_order_static_with_ctx(
                (
                    Arc::clone(&self.reader),
                    Arc::clone(&self.toc),
                    dict,
                    cancel.map(Arc::clone),
                    init,
                    f,
                ),
                frame_groups,
                workers,
                |(reader, toc, dict, cancel_opt, init, f), worker| {
                    worker.run_with_init(
                        || Ok((init()?, PackFrameDecompressor::new())),
                        |(state, dict_decomp), (fid, cids)| {
                            if cancel_opt.as_ref().is_some_and(|c| c.is_cancelled()) {
                                return Err(FormatError::Cancelled);
                            }
                            let range = frame_byte_range(&toc.frames[fid as usize])?;
                            let raw = reader.read_range(range)?;
                            let mut frame_out = Vec::new();
                            decompress_and_visit_frame_with_toc(
                                toc,
                                fid,
                                &raw,
                                &cids,
                                dict.as_deref(),
                                dict_decomp,
                                |cid, slice| {
                                    if let Some(item) = f(state, cid, slice) {
                                        frame_out.push(item);
                                    }
                                },
                            )?;
                            Ok(frame_out)
                        },
                    )
                },
            )?
        } else {
            let (frame_bytes_list, dict) = self.fetch_frames_and_dict(
                &ranges,
                frame_groups.len(),
                dict,
                has_trailing_dict,
                PackCoalesceMode::Scan,
            )?;
            let Some(workers) = workers_opt else {
                let mut state = init()?;
                let mut dict_decomp = PackFrameDecompressor::new();
                let mut out = Vec::new();
                for ((fid, cids), raw) in frame_groups.iter().zip(frame_bytes_list.iter()) {
                    if cancel.is_some_and(|c| c.is_cancelled()) {
                        return Err(FormatError::Cancelled);
                    }
                    decompress_and_visit_frame_with_toc(
                        &self.toc,
                        *fid,
                        raw,
                        cids,
                        dict.as_deref(),
                        &mut dict_decomp,
                        |cid, slice| {
                            if let Some(item) = f(&mut state, cid, slice) {
                                out.push(item);
                            }
                        },
                    )?;
                }
                return Ok(out);
            };
            let frame_tasks: Vec<(u32, Bytes, Vec<u32>)> = frame_groups
                .into_iter()
                .zip(frame_bytes_list)
                .map(|((fid, cids), raw)| (fid, raw, cids))
                .collect();

            parallel_map_in_order_static_with_ctx(
                (Arc::clone(&self.toc), dict, cancel.map(Arc::clone), init, f),
                frame_tasks,
                workers,
                |(toc, dict, cancel_opt, init, f), worker| {
                    worker.run_with_init(
                        || Ok((init()?, PackFrameDecompressor::new())),
                        |(state, dict_decomp), (fid, raw, cids)| {
                            if cancel_opt.as_ref().is_some_and(|c| c.is_cancelled()) {
                                return Err(FormatError::Cancelled);
                            }
                            let mut frame_out = Vec::new();
                            decompress_and_visit_frame_with_toc(
                                toc,
                                fid,
                                &raw,
                                &cids,
                                dict.as_deref(),
                                dict_decomp,
                                |cid, slice| {
                                    if let Some(item) = f(state, cid, slice) {
                                        frame_out.push(item);
                                    }
                                },
                            )?;
                            Ok(frame_out)
                        },
                    )
                },
            )?
        };

        let total: usize = per_frame.iter().map(Vec::len).sum();
        let mut out = Vec::with_capacity(total);
        for mut items in per_frame {
            out.append(&mut items);
        }
        Ok(out)
    }

    pub(crate) fn scan_frames_parallel_static_cancellable<S, T, Init, F>(
        &self,
        chunk_ids: &[u32],
        read_threads: usize,
        cancel: Option<&Arc<dyn CancelFlag>>,
        init: Init,
        f: F,
    ) -> Result<Vec<T>, FormatError>
    where
        T: Send + 'static,
        Init: Fn() -> Result<S, FormatError> + Send + Sync + 'static,
        F: Fn(&mut S, u32, &[u8], &[u32]) -> Result<Option<T>, FormatError> + Send + Sync + 'static,
    {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        if chunk_ids.is_empty() {
            return Ok(Vec::new());
        }

        let (frame_groups, ranges, dict, has_trailing_dict) =
            self.prepare_frame_chunk_groups(chunk_ids)?;
        let workers_opt = self.parallel_frame_scan_workers(&frame_groups, read_threads);

        let per_frame = if let Some(workers) = workers_opt
            && self.reader.supports_parallel_local_reads()
        {
            let dict = if has_trailing_dict {
                self.load_decoder_dict()?
            } else {
                dict
            };
            parallel_map_in_order_static_with_ctx(
                (
                    Arc::clone(&self.reader),
                    Arc::clone(&self.toc),
                    dict,
                    cancel.map(Arc::clone),
                    init,
                    f,
                ),
                frame_groups,
                workers,
                |(reader, toc, dict, cancel_opt, init, f), worker| {
                    worker.run_with_init(
                        || Ok((init()?, PackFrameDecompressor::new())),
                        |(state, dict_decomp), (fid, cids)| {
                            if cancel_opt.as_ref().is_some_and(|c| c.is_cancelled()) {
                                return Err(FormatError::Cancelled);
                            }
                            let range = frame_byte_range(&toc.frames[fid as usize])?;
                            let raw = reader.read_range(range)?;
                            decompress_and_run_frame_with_toc(
                                toc,
                                fid,
                                &raw,
                                &cids,
                                dict.as_deref(),
                                dict_decomp,
                                state,
                                f,
                            )
                        },
                    )
                },
            )?
        } else {
            let (frame_bytes_list, dict) = self.fetch_frames_and_dict(
                &ranges,
                frame_groups.len(),
                dict,
                has_trailing_dict,
                PackCoalesceMode::Scan,
            )?;
            return self.scan_fetched_frames_parallel_static_cancellable(
                frame_groups,
                frame_bytes_list,
                dict,
                read_threads,
                cancel,
                init,
                f,
            );
        };

        Ok(per_frame.into_iter().flatten().collect())
    }

    /// Post-fetch half of [`Self::scan_frames_parallel_static_cancellable`]: runs `init` and `f`
    /// over frames that are already fetched (`fetched_frames[i]` belongs to `frame_groups[i]`),
    /// sequentially or with ordered parallel decompression. Performs no I/O. Like the old fused
    /// function, it does not check `cancel` before `init`: callers check it before their fetch, and
    /// the per-frame checks below run after `init`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn scan_fetched_frames_parallel_static_cancellable<S, T, Init, F>(
        &self,
        frame_groups: Vec<(u32, Vec<u32>)>,
        fetched_frames: Vec<Bytes>,
        dict: Option<Arc<PackDecoderDict>>,
        read_threads: usize,
        cancel: Option<&Arc<dyn CancelFlag>>,
        init: Init,
        f: F,
    ) -> Result<Vec<T>, FormatError>
    where
        T: Send + 'static,
        Init: Fn() -> Result<S, FormatError> + Send + Sync + 'static,
        F: Fn(&mut S, u32, &[u8], &[u32]) -> Result<Option<T>, FormatError> + Send + Sync + 'static,
    {
        if fetched_frames.len() != frame_groups.len() {
            return Err(FormatError::Corrupt {
                reason: "fetched frame count mismatch",
            });
        }
        if frame_groups.is_empty() {
            return Ok(Vec::new());
        }

        let Some(workers) = self.parallel_frame_scan_workers(&frame_groups, read_threads) else {
            let mut state = init()?;
            let mut dict_decomp = PackFrameDecompressor::new();
            let mut out = Vec::new();
            for ((fid, cids), raw) in frame_groups.iter().zip(fetched_frames.iter()) {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                if let Some(item) = decompress_and_run_frame_with_toc(
                    &self.toc,
                    *fid,
                    raw,
                    cids,
                    dict.as_deref(),
                    &mut dict_decomp,
                    &mut state,
                    &f,
                )? {
                    out.push(item);
                }
            }
            return Ok(out);
        };
        let frame_tasks: Vec<(u32, Bytes, Vec<u32>)> = frame_groups
            .into_iter()
            .zip(fetched_frames)
            .map(|((fid, cids), raw)| (fid, raw, cids))
            .collect();

        let per_frame = parallel_map_in_order_static_with_ctx(
            (Arc::clone(&self.toc), dict, cancel.map(Arc::clone), init, f),
            frame_tasks,
            workers,
            |(toc, dict, cancel_opt, init, f), worker| {
                worker.run_with_init(
                    || Ok((init()?, PackFrameDecompressor::new())),
                    |(state, dict_decomp), (fid, raw, cids)| {
                        if cancel_opt.as_ref().is_some_and(|c| c.is_cancelled()) {
                            return Err(FormatError::Cancelled);
                        }
                        decompress_and_run_frame_with_toc(
                            toc,
                            fid,
                            &raw,
                            &cids,
                            dict.as_deref(),
                            dict_decomp,
                            state,
                            f,
                        )
                    },
                )
            },
        )?;

        Ok(per_frame.into_iter().flatten().collect())
    }

    /// Reads and validates the `TS03` pack-level trigram bloom, cached per reader.
    pub fn read_pack_trigram_bloom(&self) -> Result<Option<TrigramBloom>, FormatError> {
        Ok(self.trigram_section_cached()?.pack_bloom.clone())
    }

    /// Reads and validates the `TS03` unindexed frame IDs (e.g. `W4` bypass frames), cached per reader.
    pub fn unindexed_frame_ids(&self) -> Result<Vec<u32>, FormatError> {
        Ok(self.trigram_section_cached()?.unindexed_frames.clone())
    }

    /// Reads and validates the `TS03` `PB02` posting index metadata, cached per reader.
    #[cfg(feature = "write")]
    pub(crate) fn read_posting_meta(&self) -> Result<Option<PostingIndexMeta>, FormatError> {
        Ok(self.trigram_section_cached()?.posting_meta.clone())
    }

    /// Reads and validates the `TS03` boundary edge trigram blooms `(edge_tail_bloom, edge_head_bloom)`,
    /// returning `None` if absent.
    pub fn read_edge_trigram_blooms(
        &self,
    ) -> Result<Option<(TrigramBloom, TrigramBloom)>, FormatError> {
        Ok(self.trigram_section_cached()?.edge_blooms.clone())
    }

    /// Steps 3–5 of `load_posting_buckets` given the loaded trigram section `ts`: validates the bucket ids
    /// and `posting_off`, serves cache hits, inserts empty buckets into the cache, and lists the distinct
    /// missing buckets with their absolute ranges.
    pub(crate) fn plan_posting_bucket_ranges(
        &self,
        ts: &TrigramSectionData,
        bucket_ids: &[u16],
    ) -> Result<PostingBucketPlan, FormatError> {
        plan_posting_bucket_ranges_for_toc(&self.toc, ts, bucket_ids)
    }

    /// Decodes the `fetched` buffers (one per `plan.missing` entry, in order) into posting buckets, caches
    /// them, and returns the buckets in `bucket_ids` order.
    pub(crate) fn install_posting_buckets(
        &self,
        plan: PostingBucketPlan,
        fetched: Vec<Bytes>,
    ) -> Result<Vec<Arc<PostingBucket>>, FormatError> {
        install_posting_buckets_for_toc(&self.toc, plan, fetched)
    }

    /// Loads and caches the requested `PB02` posting buckets in a single coalesced remote wave.
    pub(crate) fn load_posting_buckets(
        &self,
        bucket_ids: &[u16],
    ) -> Result<Vec<Arc<PostingBucket>>, FormatError> {
        if bucket_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ts = self.trigram_section_cached()?;
        let plan = self.plan_posting_bucket_ranges(ts, bucket_ids)?;
        if plan.missing.is_empty() {
            return Ok(plan.out.into_iter().flatten().collect());
        }
        let fetched = if let Some(ref inline) = self.inline_posting {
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
            slices
        } else if self.reader.is_remote() && plan.missing.len() > 1 {
            let ranges: Vec<Range<u64>> = plan.missing.iter().map(|m| m.range.clone()).collect();
            self.read_ranges_remote_coalesced(&ranges, PackCoalesceMode::Scan)?
        } else {
            let mut raws = Vec::with_capacity(plan.missing.len());
            for m in &plan.missing {
                raws.push(self.reader.read_range(m.range.clone())?);
            }
            raws
        };
        self.install_posting_buckets(plan, fetched)
    }

    /// Returns `true` if `FlatEdgeTable` is already decoded and cached on `PackToc`.
    pub(crate) fn edge_table_is_cached(&self) -> bool {
        self.toc.edge_table_cache.get().is_some()
    }

    /// Steps 2–4 of `load_edge_posting_buckets_both` given the loaded trigram section `ts`: validates the
    /// tail then head bucket ids, serves cache hits, inserts empty buckets, and lists the distinct missing
    /// buckets (tail first, then head) with their absolute and relative ranges.
    pub(crate) fn plan_edge_posting_bucket_ranges(
        &self,
        ts: &TrigramSectionData,
        tail_bids: &[u16],
        head_bids: &[u16],
    ) -> Result<EdgePostingBucketPlan, FormatError> {
        let Some(ref ep) = ts.edge_posting else {
            return Err(FormatError::Corrupt {
                reason: "EB01 edge posting index missing from pack",
            });
        };
        for &bid in tail_bids {
            if usize::from(bid) >= usize::from(ep.tail_meta.num_buckets) {
                return Err(FormatError::Corrupt {
                    reason: "EB01 tail posting bucket id out of range",
                });
            }
        }
        for &bid in head_bids {
            if usize::from(bid) >= usize::from(ep.head_meta.num_buckets) {
                return Err(FormatError::Corrupt {
                    reason: "EB01 head posting bucket id out of range",
                });
            }
        }
        let ps = &self.toc.postscript;
        let posting_off = ps
            .trigram_off
            .checked_sub(u64::from(ps.posting_len))
            .ok_or(FormatError::Corrupt {
                reason: "pack posting_off underflows trigram_off",
            })?;

        let mut tail_out: Vec<Option<Arc<PostingBucket>>> = vec![None; tail_bids.len()];
        let mut head_out: Vec<Option<Arc<PostingBucket>>> = vec![None; head_bids.len()];
        let mut missing: Vec<EdgePostingBucketFetch> = Vec::new();
        let mut seen_missing: Vec<(bool, u16)> = Vec::new();
        {
            let mut cache = self
                .toc
                .edge_posting_buckets
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut plan_side = |is_tail: bool,
                                 bids: &[u16],
                                 base_rel: u32,
                                 meta: &PostingIndexMeta,
                                 out: &mut [Option<Arc<PostingBucket>>]|
             -> Result<(), FormatError> {
                for (i, &bid) in bids.iter().enumerate() {
                    let key = (is_tail, bid);
                    if let Some(cached) = cache.get(&key) {
                        out[i] = Some(Arc::clone(cached));
                        continue;
                    }
                    let b_start = meta.bucket_offsets[usize::from(bid)];
                    let b_end = meta.bucket_offsets[usize::from(bid) + 1];
                    if b_start == b_end {
                        let empty = Arc::new(PostingBucket::empty());
                        cache.insert(key, Arc::clone(&empty));
                        out[i] = Some(empty);
                        continue;
                    }
                    if !seen_missing.contains(&key) {
                        seen_missing.push(key);
                        let rel_start =
                            base_rel
                                .checked_add(b_start)
                                .ok_or(FormatError::BoundsExceeded {
                                    reason: "EB01 posting bucket start offset overflow",
                                })?;
                        let rel_end =
                            base_rel
                                .checked_add(b_end)
                                .ok_or(FormatError::BoundsExceeded {
                                    reason: "EB01 posting bucket end offset overflow",
                                })?;
                        let start = posting_off.checked_add(u64::from(rel_start)).ok_or(
                            FormatError::BoundsExceeded {
                                reason: "EB01 posting bucket file start overflow",
                            },
                        )?;
                        let end = posting_off.checked_add(u64::from(rel_end)).ok_or(
                            FormatError::BoundsExceeded {
                                reason: "EB01 posting bucket file end overflow",
                            },
                        )?;
                        missing.push(EdgePostingBucketFetch {
                            key,
                            range: start..end,
                            rel: rel_start..rel_end,
                        });
                    }
                }
                Ok(())
            };
            plan_side(
                true,
                tail_bids,
                ep.tail_base_rel,
                &ep.tail_meta,
                &mut tail_out,
            )?;
            plan_side(
                false,
                head_bids,
                ep.head_base_rel,
                &ep.head_meta,
                &mut head_out,
            )?;
        }

        Ok(EdgePostingBucketPlan {
            tail_bids: tail_bids.to_vec(),
            head_bids: head_bids.to_vec(),
            tail_out,
            head_out,
            missing,
        })
    }

    /// Decodes the `fetched` buffers (one per `plan.missing` entry, in order; an empty buffer is an empty
    /// bucket), caches them, and fills the tail and head slots of the plan.
    pub(crate) fn install_edge_posting_buckets(
        &self,
        plan: EdgePostingBucketPlan,
        fetched: Vec<Bytes>,
    ) -> Result<EdgePostingBuckets, FormatError> {
        let EdgePostingBucketPlan {
            tail_bids,
            head_bids,
            mut tail_out,
            mut head_out,
            missing,
        } = plan;
        if fetched.len() != missing.len() {
            return Err(FormatError::Corrupt {
                reason: "read_ranges returned wrong EB01 posting bucket count",
            });
        }
        if tail_out.len() != tail_bids.len() || head_out.len() != head_bids.len() {
            return Err(FormatError::Corrupt {
                reason: "EB01 posting bucket plan slot count mismatch",
            });
        }
        let mut decoded_missing: Vec<((bool, u16), Arc<PostingBucket>)> =
            Vec::with_capacity(missing.len());
        for (m, raw) in missing.into_iter().zip(fetched) {
            let expected = m
                .range
                .end
                .checked_sub(m.range.start)
                .ok_or(FormatError::Corrupt {
                    reason: "EB01 posting bucket range end precedes start",
                })?;
            if raw.len() as u64 != expected {
                return Err(FormatError::Corrupt {
                    reason: "short read on EB01 posting bucket",
                });
            }
            let bucket = if raw.is_empty() {
                PostingBucket::empty()
            } else {
                PostingBucket::decode(&raw)?
            };
            decoded_missing.push((m.key, Arc::new(bucket)));
        }

        let mut cache = self
            .toc
            .edge_posting_buckets
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for (key, bucket) in decoded_missing {
            cache.entry(key).or_insert(bucket);
        }
        for (i, slot) in tail_out.iter_mut().enumerate() {
            if slot.is_none() {
                let bid = tail_bids.get(i).ok_or(FormatError::Corrupt {
                    reason: "EB01 tail posting bucket plan slot index out of range",
                })?;
                let cached = cache.get(&(true, *bid)).ok_or(FormatError::Corrupt {
                    reason: "EB01 tail posting bucket cache missing after decode",
                })?;
                *slot = Some(Arc::clone(cached));
            }
        }
        for (i, slot) in head_out.iter_mut().enumerate() {
            if slot.is_none() {
                let bid = head_bids.get(i).ok_or(FormatError::Corrupt {
                    reason: "EB01 head posting bucket plan slot index out of range",
                })?;
                let cached = cache.get(&(false, *bid)).ok_or(FormatError::Corrupt {
                    reason: "EB01 head posting bucket cache missing after decode",
                })?;
                *slot = Some(Arc::clone(cached));
            }
        }

        Ok((
            tail_out.into_iter().flatten().collect(),
            head_out.into_iter().flatten().collect(),
        ))
    }

    /// Loads and caches the requested `EB01` tail and head `PB02` edge posting buckets
    /// in a single coalesced range-read wave.
    pub(crate) fn load_edge_posting_buckets_both(
        &self,
        tail_bids: &[u16],
        head_bids: &[u16],
    ) -> Result<EdgePostingBuckets, FormatError> {
        if tail_bids.is_empty() && head_bids.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let ts = self.trigram_section_cached()?;
        let plan = self.plan_edge_posting_bucket_ranges(ts, tail_bids, head_bids)?;
        if plan.missing.is_empty() {
            return Ok((
                plan.tail_out.into_iter().flatten().collect(),
                plan.head_out.into_iter().flatten().collect(),
            ));
        }
        let fetched = if let Some(ref inline) = self.inline_posting {
            let mut slices = Vec::with_capacity(plan.missing.len());
            for m in &plan.missing {
                let (s, e) = (m.rel.start as usize, m.rel.end as usize);
                if inline.get(s..e).is_none() {
                    return Err(FormatError::Corrupt {
                        reason: "inline EB01 posting bucket out of bounds",
                    });
                }
                slices.push(inline.slice(s..e));
            }
            slices
        } else {
            let ranges: Vec<Range<u64>> = plan.missing.iter().map(|m| m.range.clone()).collect();
            if self.reader.is_remote() && plan.missing.len() > 1 {
                self.read_ranges_remote_coalesced(&ranges, PackCoalesceMode::Scan)?
            } else {
                self.reader.read_ranges(&ranges)?
            }
        };
        self.install_edge_posting_buckets(plan, fetched)
    }

    /// Step 6 of `read_trigram_section_uncached`: decodes a `TS03` section (`section` is exactly
    /// the `trigram_len` bytes at `trigram_off`, read or inline) into [`TrigramSectionData`].
    /// Reads only `toc`, so the `*_for_toc` installers call it without a reader.
    fn decode_trigram_section(
        toc: &PackToc,
        section: &[u8],
    ) -> Result<TrigramSectionData, FormatError> {
        let ps = &toc.postscript;
        let frame_count = toc.frames.len();
        if section.len() != ps.trigram_len as usize {
            return Err(FormatError::Corrupt {
                reason: "short read on pack trigram section",
            });
        }

        if section.len() < TS03_HEADER_LEN + 4 || section[0..4] != PACK_TRIGRAM_V3_MAGIC {
            return Err(FormatError::Corrupt {
                reason: "invalid trigram section magic or truncated TS03 header",
            });
        }
        let crc_off = section.len() - 4;
        let expected_crc = read_u32_le(section, crc_off);
        let actual_crc = crc32c::crc32c(&section[..crc_off]);
        if actual_crc != expected_crc {
            return Err(FormatError::ChecksumMismatch {
                context: "pack trigram section",
            });
        }

        let flags = read_u16_le(section, 4);
        if (flags & !TS03_KNOWN_FLAGS) != 0 {
            return Err(FormatError::Corrupt {
                reason: "unknown TS03 trigram section flags",
            });
        }
        let has_edge_posting = (flags & TS03_FLAG_HAS_EDGE_POSTING) != 0;
        let granularity =
            PackPostingGranularity::from_u8(section[6]).ok_or(FormatError::Corrupt {
                reason: "unknown TS03 posting granularity",
            })?;
        if section[7] != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero reserved field in TS03 header",
            });
        }
        let edge_bytes = read_u32_le(section, 8) as usize;
        let pack_bloom_bytes = read_u32_le(section, 12) as usize;
        let unit_count = read_u32_le(section, 16);
        let num_buckets = read_u16_le(section, 20);
        let reserved2 = read_u16_le(section, 22);
        let uncompressed_body_len = read_u32_le(section, 24) as usize;

        if reserved2 != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero reserved2 field in TS03 header",
            });
        }
        if uncompressed_body_len > MAX_BLOOM_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "TS03 uncompressed_body_len exceeds MAX_BLOOM_BYTES",
            });
        }
        if edge_bytes != 0
            && (!(MIN_TRIGRAM_BLOOM_BYTES..=MAX_TRIGRAM_BLOOM_BYTES).contains(&edge_bytes)
                || !edge_bytes.is_power_of_two())
        {
            return Err(FormatError::Corrupt {
                reason: "invalid TS03 edge bloom length",
            });
        }
        if pack_bloom_bytes != 0
            && (!(MIN_TRIGRAM_BLOOM_BYTES..=MAX_TRIGRAM_BLOOM_BYTES).contains(&pack_bloom_bytes)
                || !pack_bloom_bytes.is_power_of_two())
        {
            return Err(FormatError::Corrupt {
                reason: "invalid TS03 pack bloom length",
            });
        }
        let expected_unit_count = match granularity {
            PackPostingGranularity::Frame => ps.frame_count,
            PackPostingGranularity::Chunk | PackPostingGranularity::Hybrid => ps.chunk_count,
            PackPostingGranularity::Block16 => ps.chunk_count.div_ceil(16),
        };
        if unit_count != expected_unit_count {
            return Err(FormatError::Corrupt {
                reason: "TS03 unit_count does not match pack frame/chunk count",
            });
        }
        if !(1..=MAX_POSTING_BUCKETS).contains(&num_buckets) || !num_buckets.is_power_of_two() {
            return Err(FormatError::Corrupt {
                reason: "invalid TS03 num_buckets",
            });
        }

        let stored_body = &section[TS03_HEADER_LEN..crc_off];
        let body_codec = if (flags & TS03_FLAG_ZSTD) != 0 {
            Codec::Zstd
        } else {
            Codec::None
        };
        let body = decompress_checked(
            stored_body,
            body_codec,
            uncompressed_body_len,
            MAX_BLOOM_BYTES,
        )?;

        let edge_total = edge_bytes
            .checked_mul(2)
            .ok_or(FormatError::BoundsExceeded {
                reason: "TS03 edge bloom total overflow",
            })?;
        let offsets_count = usize::from(num_buckets) + 1;
        let offsets_bytes = offsets_count * 4;
        let fixed_len = edge_total
            .checked_add(pack_bloom_bytes)
            .and_then(|n| n.checked_add(offsets_bytes))
            .and_then(|n| n.checked_add(4))
            .ok_or(FormatError::BoundsExceeded {
                reason: "TS03 fixed body length overflow",
            })?;
        if body.len() < fixed_len {
            return Err(FormatError::Corrupt {
                reason: "truncated TS03 body",
            });
        }

        let mut pos = 0usize;
        let edge_blooms = if edge_bytes > 0 {
            let tail_bloom = TrigramBloom::from_bytes(body[0..edge_bytes].to_vec())?;
            let head_bloom = TrigramBloom::from_bytes(body[edge_bytes..edge_total].to_vec())?;
            pos = edge_total;
            Some((tail_bloom, head_bloom))
        } else {
            None
        };

        let pack_bloom = if pack_bloom_bytes > 0 {
            let pb = TrigramBloom::from_bytes(body[pos..pos + pack_bloom_bytes].to_vec())?;
            pos += pack_bloom_bytes;
            Some(pb)
        } else {
            None
        };

        if has_edge_posting && edge_bytes == 0 {
            return Err(FormatError::Corrupt {
                reason: "TS03 EB01 flag set with zero edge_bytes",
            });
        }

        let parse_pb02_offsets =
            |body: &[u8], pos: &mut usize, count: usize| -> Result<Vec<u32>, FormatError> {
                let mut offs = Vec::with_capacity(count);
                for _ in 0..count {
                    offs.push(read_u32_le(body, *pos));
                    *pos += 4;
                }
                if offs[0] != 0 {
                    return Err(FormatError::Corrupt {
                        reason: "TS03 initial bucket_offset must be zero",
                    });
                }
                for w in offs.windows(2) {
                    if w[1] < w[0] {
                        return Err(FormatError::Corrupt {
                            reason: "TS03 bucket_offsets are not monotonic",
                        });
                    }
                    if ((w[1] - w[0]) as usize) > MAX_POSTING_BUCKET_STORED_BYTES {
                        return Err(FormatError::BoundsExceeded {
                            reason: "TS03 posting bucket exceeds MAX_POSTING_BUCKET_STORED_BYTES",
                        });
                    }
                }
                Ok(offs)
            };

        let bucket_offsets = parse_pb02_offsets(&body, &mut pos, offsets_count)?;
        let main_end = *bucket_offsets.last().unwrap_or(&0);
        if !has_edge_posting && main_end != ps.posting_len {
            return Err(FormatError::Corrupt {
                reason: "TS03 final bucket_offset does not match posting_len",
            });
        }

        let unindexed_count = read_u32_le(&body, pos) as usize;
        pos += 4;
        if unindexed_count > frame_count {
            return Err(FormatError::Corrupt {
                reason: "TS03 unindexed_count exceeds pack frame_count",
            });
        }
        let expected_base_total = unindexed_count
            .checked_mul(4)
            .and_then(|n| fixed_len.checked_add(n))
            .ok_or(FormatError::BoundsExceeded {
                reason: "TS03 body length overflow",
            })?;
        if has_edge_posting {
            let min_eb01_len =
                expected_base_total
                    .checked_add(16)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "TS03 EB01 body length overflow",
                    })?;
            if body.len() < min_eb01_len {
                return Err(FormatError::Corrupt {
                    reason: "truncated TS03 EB01 directory",
                });
            }
        } else if body.len() != expected_base_total {
            return Err(FormatError::Corrupt {
                reason: "TS03 body length mismatch",
            });
        }

        let mut unindexed_frames = Vec::with_capacity(unindexed_count);
        let mut prev_fid = 0u32;
        for i in 0..unindexed_count {
            let fid = read_u32_le(&body, pos);
            pos += 4;
            if fid >= ps.frame_count {
                return Err(FormatError::Corrupt {
                    reason: "TS03 unindexed frame id out of bounds",
                });
            }
            if i > 0 && fid <= prev_fid {
                return Err(FormatError::Corrupt {
                    reason: "TS03 unindexed_frames are not strictly ascending",
                });
            }
            prev_fid = fid;
            unindexed_frames.push(fid);
        }

        let edge_posting = if has_edge_posting {
            let min_middle_chunk_raw_len = read_u32_le(&body, pos);
            pos += 4;
            let tail_base_rel = read_u32_le(&body, pos);
            pos += 4;
            let tail_nb = read_u16_le(&body, pos);
            pos += 2;
            let head_nb = read_u16_le(&body, pos);
            pos += 2;
            let head_base_rel = read_u32_le(&body, pos);
            pos += 4;

            if !(1..=MAX_POSTING_BUCKETS).contains(&tail_nb)
                || !tail_nb.is_power_of_two()
                || !(1..=MAX_POSTING_BUCKETS).contains(&head_nb)
                || !head_nb.is_power_of_two()
            {
                return Err(FormatError::Corrupt {
                    reason: "invalid TS03 EB01 num_buckets",
                });
            }
            let tail_offsets_count = usize::from(tail_nb) + 1;
            let head_offsets_count = usize::from(head_nb) + 1;
            let expected_total = tail_offsets_count
                .checked_add(head_offsets_count)
                .and_then(|n| n.checked_mul(4))
                .and_then(|n| expected_base_total.checked_add(16 + n))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "TS03 EB01 body length overflow",
                })?;
            if body.len() != expected_total {
                return Err(FormatError::Corrupt {
                    reason: "TS03 EB01 body length mismatch",
                });
            }

            let tail_offsets = parse_pb02_offsets(&body, &mut pos, tail_offsets_count)?;
            let head_offsets = parse_pb02_offsets(&body, &mut pos, head_offsets_count)?;
            let tail_end = *tail_offsets.last().unwrap_or(&0);
            let head_end = *head_offsets.last().unwrap_or(&0);

            if tail_base_rel != main_end
                || tail_base_rel.checked_add(tail_end) != Some(head_base_rel)
                || head_base_rel.checked_add(head_end) != Some(ps.posting_len)
            {
                return Err(FormatError::Corrupt {
                    reason: "TS03 EB01 base_rel or final offset mismatch with posting_len",
                });
            }

            Some(EdgePostingMeta {
                min_middle_chunk_raw_len,
                tail_base_rel,
                tail_meta: PostingIndexMeta {
                    granularity: PackPostingGranularity::Chunk,
                    unit_count: ps.chunk_count,
                    num_buckets: tail_nb,
                    bucket_offsets: tail_offsets,
                },
                head_base_rel,
                head_meta: PostingIndexMeta {
                    granularity: PackPostingGranularity::Chunk,
                    unit_count: ps.chunk_count,
                    num_buckets: head_nb,
                    bucket_offsets: head_offsets,
                },
            })
        } else {
            None
        };

        Ok(TrigramSectionData {
            edge_blooms,
            pack_bloom,
            posting_meta: Some(PostingIndexMeta {
                granularity,
                unit_count,
                num_buckets,
                bucket_offsets,
            }),
            unindexed_frames,
            edge_posting,
        })
    }

    /// Plans the `TS03` read: `Ok(None)` when the trigram section is cached, empty (`trigram_len == 0`),
    /// or inline; otherwise its range. Bounds errors surface before the inline bytes are used.
    pub(crate) fn plan_trigram_range(&self) -> Result<Option<Range<u64>>, FormatError> {
        plan_trigram_range_for_toc(
            &self.toc,
            self.data_end,
            self.reader.file_len(),
            self.inline_trigram.as_deref(),
        )
    }

    /// Installs the `TS03` section under `trigram_init` (`_guard`): returns the cached section if set,
    /// otherwise decodes `fetched` (else the inline bytes) and caches it. Callers hold the lock across the read.
    pub(crate) fn install_trigram_section_locked(
        &self,
        guard: &std::sync::MutexGuard<'_, ()>,
        fetched: Option<&[u8]>,
    ) -> Result<&TrigramSectionData, FormatError> {
        install_trigram_section_locked_for_toc(
            &self.toc,
            guard,
            self.inline_trigram.as_deref(),
            fetched,
        )
    }

    fn read_trigram_section_uncached(
        &self,
        bypass_inline: bool,
    ) -> Result<TrigramSectionData, FormatError> {
        let Some(range) =
            trigram_section_bounds_for_toc(&self.toc, self.data_end, self.reader.file_len())?
        else {
            return Ok(empty_trigram_section());
        };
        let section = if !bypass_inline && let Some(ref inline) = self.inline_trigram {
            inline.clone()
        } else {
            self.reader.read_range(range)?
        };
        Self::decode_trigram_section(&self.toc, &section)
    }

    pub(crate) fn trigram_section_cached(&self) -> Result<&TrigramSectionData, FormatError> {
        if let Some(cached) = self.toc.trigram_cache.get() {
            return Ok(cached);
        }
        let guard = self
            .toc
            .trigram_init
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let fetched = self
            .plan_trigram_range()?
            .map(|range| self.reader.read_range(range))
            .transpose()?;
        self.install_trigram_section_locked(&guard, fetched.as_deref())
    }

    /// Reads and decodes the `EdgeTable` into a compact [`FlatEdgeTable`], cached on [`PackToc`].
    pub fn read_edge_table_flat(&self) -> Result<Arc<FlatEdgeTable>, FormatError> {
        if let Some(cached) = self.toc.edge_table_cache.get() {
            return Ok(Arc::clone(cached));
        }
        let guard = self
            .toc
            .edge_table_init
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let fetched = self
            .plan_edge_table_range()?
            .map(|range| self.reader.read_range(range))
            .transpose()?;
        self.install_edge_table_locked(&guard, fetched)
    }

    /// `edge_table_bounds` steps 1–5 of `read_edge_table_flat_uncached`: `Ok(None)` when
    /// `edge_table_len == 0`, then the chunk-count, maximum-length, overflow and bounds checks.
    fn edge_table_bounds(&self) -> Result<Option<Range<u64>>, FormatError> {
        let ps = &self.toc.postscript;
        if ps.edge_table_len == 0 {
            return Ok(None);
        }
        if ps.chunk_count == 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero edge_table_len when chunk_count is 0",
            });
        }
        let chunk_count = ps.chunk_count as usize;
        if (ps.edge_table_len as usize) > max_edge_table_stored_bytes(chunk_count) {
            return Err(FormatError::BoundsExceeded {
                reason: "pack edge_table_len exceeds maximum for chunk_count",
            });
        }

        let start = ps.edge_table_off;
        let end =
            start
                .checked_add(u64::from(ps.edge_table_len))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "edge table range overflow",
                })?;
        let file_bound = self.data_end.min(self.reader.file_len());
        if start < PACK_HEADER_LEN as u64 || end > file_bound {
            return Err(FormatError::Corrupt {
                reason: "edge table out of pack bounds",
            });
        }
        Ok(Some(start..end))
    }

    /// Steps 7–8 of `read_edge_table_flat_uncached`: decodes the framed edge table (`framed` is exactly
    /// `edge_table_len` bytes, read or inline) into a [`FlatEdgeTable`].
    fn decode_edge_table_flat(&self, framed: &[u8]) -> Result<FlatEdgeTable, FormatError> {
        let ps = &self.toc.postscript;
        let chunk_count = ps.chunk_count as usize;
        if framed.len() != ps.edge_table_len as usize {
            return Err(FormatError::Corrupt {
                reason: "short read on pack edge table",
            });
        }

        let max_frames = max_edge_table_frames(chunk_count);
        let max_total_raw = chunk_count.saturating_mul(MAX_EDGE_ENTRY_RAW_BYTES);
        let mut head_data = Vec::new();
        let mut tail_data = Vec::new();
        let mut head_offs = Vec::new();
        let mut tail_offs = Vec::new();

        let mut frame_pos = 0usize;
        let mut frames_seen = 0usize;
        let mut total_raw = 0usize;
        let mut decoded_chunks = 0usize;
        let mut min_middle_chunk_raw_len = u32::MAX;

        while frame_pos < framed.len() {
            frames_seen += 1;
            if frames_seen > max_frames {
                return Err(FormatError::BoundsExceeded {
                    reason: "edge table frame count exceeds maximum for chunk_count",
                });
            }
            if framed.len() - frame_pos < PACK_FRAME_HEADER_LEN {
                return Err(FormatError::Corrupt {
                    reason: "truncated edge table frame header",
                });
            }
            let stored_len = read_u32_le(framed, frame_pos + 8) as usize;
            let frame_total = PACK_FRAME_HEADER_LEN.checked_add(stored_len).ok_or(
                FormatError::BoundsExceeded {
                    reason: "edge table frame total length overflow",
                },
            )?;
            let frame_end =
                frame_pos
                    .checked_add(frame_total)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "edge table frame end offset overflow",
                    })?;
            if frame_end > framed.len() {
                return Err(FormatError::Corrupt {
                    reason: "truncated edge table frame payload",
                });
            }

            let remaining_raw = max_total_raw.saturating_sub(total_raw);
            let frame_max_raw = MAX_BLOCK_RAW_BYTES.min(remaining_raw);
            let (_, flags, raw) =
                read_framed_pack_frame(&framed[frame_pos..frame_end], frame_max_raw)?;
            if flags != 0 {
                return Err(FormatError::Corrupt {
                    reason: "edge table frame has unexpected flags",
                });
            }
            if raw.is_empty() {
                return Err(FormatError::Corrupt {
                    reason: "empty edge table frame",
                });
            }
            total_raw = total_raw
                .checked_add(raw.len())
                .ok_or(FormatError::BoundsExceeded {
                    reason: "edge table total raw byte count overflow",
                })?;
            if total_raw > max_total_raw {
                return Err(FormatError::BoundsExceeded {
                    reason: "edge table total raw bytes exceeds maximum for chunk_count",
                });
            }

            if frames_seen == 1 {
                head_offs.reserve_exact(chunk_count.saturating_add(1));
                tail_offs.reserve_exact(chunk_count.saturating_add(1));
                head_offs.push(0);
                tail_offs.push(0);
                if frame_end == framed.len() {
                    let est = raw.len().saturating_sub(chunk_count.saturating_mul(2)) / 2;
                    head_data.reserve(est);
                    tail_data.reserve(est);
                } else {
                    head_data.reserve(raw.len() / 2);
                    tail_data.reserve(raw.len() / 2);
                }
            } else {
                head_data.reserve(raw.len() / 2);
                tail_data.reserve(raw.len() / 2);
            }

            let mut pos = 0usize;
            while pos < raw.len() {
                if decoded_chunks >= chunk_count {
                    return Err(FormatError::Corrupt {
                        reason: "edge table contains more chunks than chunk_count",
                    });
                }
                let head_len = *raw.get(pos).ok_or(FormatError::Corrupt {
                    reason: "unexpected end of edge table head_len",
                })? as usize;
                pos += 1;
                if head_len > EDGE_LEN {
                    return Err(FormatError::Corrupt {
                        reason: "edge table head_len exceeds 63",
                    });
                }
                let head_end = pos.checked_add(head_len).ok_or(FormatError::Corrupt {
                    reason: "edge table head slice overflow",
                })?;
                let head_slice = raw.get(pos..head_end).ok_or(FormatError::Corrupt {
                    reason: "truncated edge table head bytes",
                })?;

                let tail_len = *raw.get(head_end).ok_or(FormatError::Corrupt {
                    reason: "unexpected end of edge table tail_len",
                })? as usize;
                let tail_start = head_end + 1;
                if tail_len > EDGE_LEN {
                    return Err(FormatError::Corrupt {
                        reason: "edge table tail_len exceeds 63",
                    });
                }
                let tail_end = tail_start
                    .checked_add(tail_len)
                    .ok_or(FormatError::Corrupt {
                        reason: "edge table tail slice overflow",
                    })?;
                let tail_slice = raw.get(tail_start..tail_end).ok_or(FormatError::Corrupt {
                    reason: "truncated edge table tail bytes",
                })?;

                head_data.extend_from_slice(head_slice);
                let head_off =
                    u32::try_from(head_data.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "edge table head_data exceeds u32",
                    })?;
                head_offs.push(head_off);

                tail_data.extend_from_slice(tail_slice);
                let tail_off =
                    u32::try_from(tail_data.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "edge table tail_data exceeds u32",
                    })?;
                tail_offs.push(tail_off);

                if (head_len > 0 && tail_len > 0) || self.toc.chunks[decoded_chunks].raw_len == 0 {
                    min_middle_chunk_raw_len =
                        min_middle_chunk_raw_len.min(self.toc.chunks[decoded_chunks].raw_len);
                }

                pos = tail_end;
                decoded_chunks += 1;
            }

            frame_pos = frame_end;
        }

        if decoded_chunks != chunk_count {
            return Err(FormatError::Corrupt {
                reason: "edge table chunk count mismatch",
            });
        }

        Ok(FlatEdgeTable {
            head_data,
            head_offs,
            tail_data,
            tail_offs,
            min_middle_chunk_raw_len,
        })
    }

    /// Plans the edge table read: `Ok(None)` when cached, empty, or inline; otherwise its range.
    pub(crate) fn plan_edge_table_range(&self) -> Result<Option<Range<u64>>, FormatError> {
        if self.toc.edge_table_cache.get().is_some() {
            return Ok(None);
        }
        let Some(range) = self.edge_table_bounds()? else {
            return Ok(None);
        };
        if self.inline_edge_table.is_some() {
            return Ok(None);
        }
        Ok(Some(range))
    }

    /// Installs the edge table under `edge_table_init` (`_guard`): returns the cached table if set, otherwise
    /// decodes `fetched` (else the inline bytes; an empty table when `edge_table_len == 0`) and caches it.
    pub(crate) fn install_edge_table_locked(
        &self,
        _guard: &std::sync::MutexGuard<'_, ()>,
        fetched: Option<Bytes>,
    ) -> Result<Arc<FlatEdgeTable>, FormatError> {
        if let Some(cached) = self.toc.edge_table_cache.get() {
            return Ok(Arc::clone(cached));
        }
        let table = if self.toc.postscript.edge_table_len == 0 {
            empty_flat_edge_table()
        } else {
            let framed = match fetched {
                Some(bytes) => bytes,
                None => match self.inline_edge_table.clone() {
                    Some(bytes) => bytes,
                    None => {
                        return Err(FormatError::Corrupt {
                            reason: "pack edge table not fetched",
                        });
                    }
                },
            };
            self.decode_edge_table_flat(&framed)?
        };
        let table = Arc::new(table);
        let _ = self.toc.edge_table_cache.set(Arc::clone(&table));
        Ok(self.toc.edge_table_cache.get().map_or(table, Arc::clone))
    }

    fn read_edge_table_flat_uncached(
        &self,
        bypass_inline: bool,
    ) -> Result<FlatEdgeTable, FormatError> {
        let Some(range) = self.edge_table_bounds()? else {
            return Ok(empty_flat_edge_table());
        };
        let framed = if !bypass_inline && let Some(ref inline) = self.inline_edge_table {
            inline.clone()
        } else {
            self.reader.read_range(range)?
        };
        self.decode_edge_table_flat(&framed)
    }

    /// Reads and decodes the `EdgeTable` returning `(head_63, tail_63)` per unique chunk, cached per reader.
    pub fn read_edge_table(&self) -> Result<Vec<ChunkEdge>, FormatError> {
        let flat = self.read_edge_table_flat()?;
        if flat.is_empty() {
            return Ok(vec![
                (Vec::new(), Vec::new());
                self.toc.postscript.chunk_count as usize
            ]);
        }
        let mut edges = Vec::with_capacity(flat.len());
        for cid in 0..flat.len() as u32 {
            edges.push((flat.head(cid).to_vec(), flat.tail(cid).to_vec()));
        }
        Ok(edges)
    }

    /// Reads the compaction-only BLAKE3-128 `ChunkHashTable`.
    pub fn read_hash_table(&self) -> Result<Vec<[u8; 16]>, FormatError> {
        let ps = &self.toc.postscript;
        let chunk_count = ps.chunk_count as usize;
        if chunk_count == 0 || ps.hash_table_off == 0 {
            return Ok(Vec::new());
        }
        let table_bytes = chunk_count
            .checked_mul(16)
            .ok_or(FormatError::BoundsExceeded {
                reason: "hash table byte size overflow",
            })?;
        let total_bytes = table_bytes
            .checked_add(4)
            .ok_or(FormatError::BoundsExceeded {
                reason: "hash table total size overflow",
            })?;
        let end = ps.hash_table_off.checked_add(total_bytes as u64).ok_or(
            FormatError::BoundsExceeded {
                reason: "hash table end offset overflow",
            },
        )?;
        if ps.hash_table_off < PACK_HEADER_LEN as u64 || end > self.data_end {
            return Err(FormatError::Corrupt {
                reason: "hash table out of pack data bounds",
            });
        }

        let bytes = self.reader.read_range(ps.hash_table_off..end)?;
        if bytes.len() != total_bytes {
            return Err(FormatError::Corrupt {
                reason: "short read on pack hash table",
            });
        }
        let expected_crc = read_u32_le(&bytes, table_bytes);
        let actual_crc = crc32c::crc32c(&bytes[..table_bytes]);
        if actual_crc != expected_crc {
            return Err(FormatError::ChecksumMismatch {
                context: "pack hash table",
            });
        }

        let (chunks, _) = bytes[..table_bytes].as_chunks::<16>();
        Ok(chunks.to_vec())
    }

    /// Performs full `.ctpk` integrity verification: validates `PackHeader` at offset 0,
    /// verifies CRCs and structure of every present optional trailer section (`ChunkHashTable`,
    /// `TrigramSkipSection`, `EdgeTable`, `DictSection`), and decompresses and verifies CRC +
    /// chunk bounds of every frame.
    pub fn verify_full(&self, expected_pack_id: [u8; 16]) -> Result<(), FormatError> {
        let ps = &self.toc.postscript;
        if ps.pack_id != expected_pack_id {
            return Err(FormatError::Corrupt {
                reason: "pack postscript pack_id mismatch during verify_full",
            });
        }

        // 1. Explicitly read and verify PackHeader at 0..PACK_HEADER_LEN.
        let hdr_bytes = self.reader.read_range(0..PACK_HEADER_LEN as u64)?;
        if hdr_bytes.len() != PACK_HEADER_LEN {
            return Err(FormatError::Corrupt {
                reason: "short read on pack header during verify_full",
            });
        }
        let hdr = PackHeader::decode(&hdr_bytes)?;
        if hdr.pack_id != expected_pack_id
            || hdr.flags != (ps.flags & STATIC_PACK_FLAGS)
            || hdr.format_version != ps.format_version
        {
            return Err(FormatError::Corrupt {
                reason: "pack header metadata mismatch during verify_full",
            });
        }

        // 2. Verify every present optional trailer section directly from `self.reader`.
        if ps.chunk_count > 0 && ps.hash_table_off != 0 {
            let hashes = self.read_hash_table()?;
            if hashes.len() != ps.chunk_count as usize {
                return Err(FormatError::Corrupt {
                    reason: "pack hash table length mismatch during verify_full",
                });
            }
        }
        if ps.trigram_len > 0 {
            let ts = self.read_trigram_section_uncached(true)?;
            let posting_off = ps
                .trigram_off
                .checked_sub(u64::from(ps.posting_len))
                .ok_or(FormatError::Corrupt {
                    reason: "pack posting_off underflows trigram_off during verify_full",
                })?;
            let verify_buckets = |base_rel: u32,
                                  meta: &PostingIndexMeta|
             -> Result<(), FormatError> {
                for b in 0..usize::from(meta.num_buckets) {
                    let b_start = meta.bucket_offsets[b];
                    let b_end = meta.bucket_offsets[b + 1];
                    if b_start == b_end {
                        continue;
                    }
                    let rel_start =
                        base_rel
                            .checked_add(b_start)
                            .ok_or(FormatError::BoundsExceeded {
                                reason: "posting bucket start offset overflow during verify_full",
                            })?;
                    let rel_end =
                        base_rel
                            .checked_add(b_end)
                            .ok_or(FormatError::BoundsExceeded {
                                reason: "posting bucket end offset overflow during verify_full",
                            })?;
                    let start = posting_off.checked_add(u64::from(rel_start)).ok_or(
                        FormatError::BoundsExceeded {
                            reason: "posting bucket start overflow during verify_full",
                        },
                    )?;
                    let end = posting_off.checked_add(u64::from(rel_end)).ok_or(
                        FormatError::BoundsExceeded {
                            reason: "posting bucket end overflow during verify_full",
                        },
                    )?;
                    let raw = self.reader.read_range(start..end)?;
                    if raw.len() != (b_end - b_start) as usize {
                        return Err(FormatError::Corrupt {
                            reason: "short read on pb02 posting bucket during verify_full",
                        });
                    }
                    let bucket = PostingBucket::decode(&raw)?;
                    bucket.verify_all_entries(meta.unit_count, ps.frame_count, meta.granularity)?;
                }
                Ok(())
            };
            if let Some(ref meta) = ts.posting_meta {
                verify_buckets(0, meta)?;
            }
            if let Some(ref ep) = ts.edge_posting {
                verify_buckets(ep.tail_base_rel, &ep.tail_meta)?;
                verify_buckets(ep.head_base_rel, &ep.head_meta)?;
            }
        }
        if ps.edge_table_len > 0 {
            let _ = self.read_edge_table_flat_uncached(true)?;
        }
        let dict = if (ps.flags & PACK_FLAG_HAS_DICT) != 0 || ps.dict_len > 0 {
            let range = self.validated_dict_range()?.ok_or(FormatError::Corrupt {
                reason: "invalid pack dict range during verify_full",
            })?;
            let framed = self.reader.read_range(range)?;
            if framed.len() != ps.dict_len as usize {
                return Err(FormatError::Corrupt {
                    reason: "short read on pack dict section during verify_full",
                });
            }
            let (_, flags, dict_bytes) = read_framed_pack_frame(&framed, MAX_PACK_DICT_BYTES)?;
            if flags != 0 {
                return Err(FormatError::Corrupt {
                    reason: "pack dict section frame has unexpected flags",
                });
            }
            Some(PackDecoderDict::new(&dict_bytes)?)
        } else {
            None
        };

        // 3. Decompress and verify CRC + decoded length of every frame.
        let mut dict_decomp = PackFrameDecompressor::new();
        for entry in &self.toc.frames {
            let raw = self.reader.read_range(frame_byte_range(entry)?)?;
            let vf = verify_pack_frame_matches_entry(&raw, entry)?;
            let frame_dict = if (entry.flags & PACK_FRAME_FLAG_USES_DICT) != 0 {
                Some(dict.as_ref().ok_or(FormatError::Corrupt {
                    reason: "frame requires dict on pack without dict section",
                })?)
            } else {
                None
            };
            let decoded = dict_decomp.decompress_verified_frame_into_scratch(
                vf,
                MAX_FRAME_RAW_BYTES,
                frame_dict,
            )?;
            if decoded.len() != entry.raw_len as usize {
                return Err(FormatError::Corrupt {
                    reason: "decompressed frame length mismatch during verify_full",
                });
            }
        }

        // 4. Verify every chunk location lies within its owning frame's raw_len.
        for loc in &self.toc.chunks {
            let frame = self
                .toc
                .frames
                .get(loc.frame_id as usize)
                .ok_or(FormatError::Corrupt {
                    reason: "chunk frame_id out of bounds during verify_full",
                })?;
            let end = loc.offset_in_frame.checked_add(loc.raw_len).ok_or(
                FormatError::BoundsExceeded {
                    reason: "chunk span overflow during verify_full",
                },
            )?;
            if end > frame.raw_len {
                return Err(FormatError::Corrupt {
                    reason: "chunk span exceeds owning frame raw_len during verify_full",
                });
            }
        }

        Ok(())
    }
}

fn validate_trailer_sections(
    ps: &PackPostscript,
    data_end: u64,
) -> Result<Vec<(u64, u64)>, FormatError> {
    let min_off = PACK_HEADER_LEN as u64;
    let mut sections: Vec<(u64, u64)> = Vec::with_capacity(4);
    if ps.chunk_count > 0 && ps.hash_table_off != 0 {
        let hash_bytes = (ps.chunk_count as u64)
            .checked_mul(16)
            .and_then(|n| n.checked_add(4))
            .ok_or(FormatError::BoundsExceeded {
                reason: "hash table size overflow",
            })?;
        let end = check_pack_range(ps.hash_table_off, hash_bytes, min_off, data_end)?;
        sections.push((ps.hash_table_off, end));
    }
    if (ps.posting_len > 0) != (ps.trigram_len > 0) {
        return Err(FormatError::Corrupt {
            reason: "pack trigram_len and posting_len must both be zero or both non-zero",
        });
    }
    if ps.trigram_len > 0 {
        if (ps.trigram_len as usize) > MAX_BLOOM_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "pack trigram_len exceeds MAX_BLOOM_BYTES",
            });
        }
        if (ps.posting_len as usize) > MAX_POSTING_INDEX_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "pack posting_len exceeds MAX_POSTING_INDEX_BYTES",
            });
        }
        let posting_off = ps
            .trigram_off
            .checked_sub(u64::from(ps.posting_len))
            .ok_or(FormatError::Corrupt {
                reason: "pack posting_off underflows trigram_off",
            })?;
        let posting_end =
            check_pack_range(posting_off, u64::from(ps.posting_len), min_off, data_end)?;
        sections.push((posting_off, posting_end));
        let end = check_pack_range(ps.trigram_off, u64::from(ps.trigram_len), min_off, data_end)?;
        sections.push((ps.trigram_off, end));
    }
    if ps.edge_table_len > 0 {
        if ps.chunk_count == 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero edge_table_len when chunk_count is 0",
            });
        }
        if (ps.edge_table_len as usize) > max_edge_table_stored_bytes(ps.chunk_count as usize) {
            return Err(FormatError::BoundsExceeded {
                reason: "pack edge_table_len exceeds maximum for chunk_count",
            });
        }
        let end = check_pack_range(
            ps.edge_table_off,
            u64::from(ps.edge_table_len),
            min_off,
            data_end,
        )?;
        sections.push((ps.edge_table_off, end));
    }
    if (ps.flags & PACK_FLAG_HAS_DICT) != 0 {
        if ps.dict_len == 0 {
            return Err(FormatError::Corrupt {
                reason: "pack dict flag set with empty dict_len",
            });
        }
        if (ps.dict_len as usize) > MAX_PACK_DICT_BYTES + 1024 {
            return Err(FormatError::BoundsExceeded {
                reason: "pack dict_len exceeds MAX_PACK_DICT_BYTES + 1024",
            });
        }
        let end = check_pack_range(ps.dict_off, u64::from(ps.dict_len), min_off, data_end)?;
        sections.push((ps.dict_off, end));
    } else if ps.dict_len != 0 {
        return Err(FormatError::Corrupt {
            reason: "non-zero dict_len without PACK_FLAG_HAS_DICT",
        });
    }

    sections.sort_unstable_by_key(|&(start, _)| start);
    for w in sections.windows(2) {
        if w[0].1 > w[1].0 {
            return Err(FormatError::Corrupt {
                reason: "pack trailer sections overlap",
            });
        }
    }

    Ok(sections)
}

fn check_pack_range(off: u64, len: u64, min_off: u64, max_end: u64) -> Result<u64, FormatError> {
    let end = off.checked_add(len).ok_or(FormatError::BoundsExceeded {
        reason: "pack section range overflow",
    })?;
    if off < min_off || end > max_end {
        return Err(FormatError::Corrupt {
            reason: "pack section out of bounds",
        });
    }
    Ok(end)
}

fn validate_frame_entry(
    entry: &FrameEntry,
    ps: &PackPostscript,
    data_end: u64,
    trailer_sections: &[(u64, u64)],
) -> Result<(), FormatError> {
    if (entry.stored_len as usize) > MAX_FRAME_RAW_BYTES + 1024 {
        return Err(FormatError::BoundsExceeded {
            reason: "pack frame stored_len exceeds MAX_FRAME_RAW_BYTES + 1024",
        });
    }
    if entry.flags & !PACK_FRAME_FLAG_USES_DICT != 0 {
        return Err(FormatError::Corrupt {
            reason: "unknown pack frame flags",
        });
    }
    if entry.dict_id != 0 {
        return Err(FormatError::Corrupt {
            reason: "unsupported non-zero pack frame dict_id",
        });
    }
    if (entry.flags & PACK_FRAME_FLAG_USES_DICT) != 0 {
        if (ps.flags & PACK_FLAG_HAS_DICT) == 0 || ps.dict_len == 0 {
            return Err(FormatError::Corrupt {
                reason: "frame uses dict on pack without dict section",
            });
        }
        if entry.codec != Codec::Zstd {
            return Err(FormatError::Corrupt {
                reason: "pack frame dict flag requires zstd codec",
            });
        }
    }
    let total_len = (PACK_FRAME_HEADER_LEN as u64)
        .checked_add(u64::from(entry.stored_len))
        .ok_or(FormatError::BoundsExceeded {
            reason: "frame stored length overflow",
        })?;
    let frame_end = check_pack_range(entry.offset, total_len, PACK_HEADER_LEN as u64, data_end)?;
    for &(sec_start, sec_end) in trailer_sections {
        if entry.offset < sec_end && sec_start < frame_end {
            return Err(FormatError::Corrupt {
                reason: "pack frame overlaps trailer section",
            });
        }
    }

    let chunk_end =
        entry
            .first_chunk_id
            .checked_add(entry.chunk_count)
            .ok_or(FormatError::BoundsExceeded {
                reason: "frame chunk range overflow",
            })?;
    if chunk_end > ps.chunk_count {
        return Err(FormatError::Corrupt {
            reason: "frame chunk range exceeds pack chunk_count",
        });
    }

    if entry.filter_off != 0 || entry.filter_len != 0 {
        return Err(FormatError::Corrupt {
            reason: "FrameEntry filter_off and filter_len must be zero in TS03",
        });
    }
    Ok(())
}

fn frame_byte_range(entry: &FrameEntry) -> Result<Range<u64>, FormatError> {
    let total = (PACK_FRAME_HEADER_LEN as u64)
        .checked_add(u64::from(entry.stored_len))
        .ok_or(FormatError::BoundsExceeded {
            reason: "frame byte range length overflow",
        })?;
    let end = entry
        .offset
        .checked_add(total)
        .ok_or(FormatError::BoundsExceeded {
            reason: "frame byte range end overflow",
        })?;
    Ok(entry.offset..end)
}

fn decompress_and_visit_frame_with_toc<'a, F>(
    toc: &PackToc,
    fid: u32,
    raw: &[u8],
    cids: &[u32],
    dict: Option<&'a PackDecoderDict>,
    dict_decomp: &mut PackFrameDecompressor<'a>,
    mut visit: F,
) -> Result<(), FormatError>
where
    F: FnMut(u32, &[u8]),
{
    let entry = &toc.frames[fid as usize];
    let vf = verify_pack_frame_matches_entry(raw, entry)?;
    let decoded =
        dict_decomp.decompress_verified_frame_into_scratch(vf, MAX_FRAME_RAW_BYTES, dict)?;
    if decoded.len() != entry.raw_len as usize {
        return Err(FormatError::Corrupt {
            reason: "decompressed frame length mismatch",
        });
    }
    for &cid in cids {
        let loc = &toc.chunks[cid as usize];
        let start = loc.offset_in_frame as usize;
        let end = start + loc.raw_len as usize;
        let slice = decoded.get(start..end).ok_or(FormatError::Corrupt {
            reason: "chunk slice out of decoded frame bounds",
        })?;
        visit(cid, slice);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn decompress_and_run_frame_with_toc<'a, S, T, F>(
    toc: &PackToc,
    fid: u32,
    raw: &[u8],
    cids: &[u32],
    dict: Option<&'a PackDecoderDict>,
    dict_decomp: &mut PackFrameDecompressor<'a>,
    state: &mut S,
    f: &F,
) -> Result<Option<T>, FormatError>
where
    F: Fn(&mut S, u32, &[u8], &[u32]) -> Result<Option<T>, FormatError>,
{
    let entry = &toc.frames[fid as usize];
    let vf = verify_pack_frame_matches_entry(raw, entry)?;
    let decoded =
        dict_decomp.decompress_verified_frame_into_scratch(vf, MAX_FRAME_RAW_BYTES, dict)?;
    if decoded.len() != entry.raw_len as usize {
        return Err(FormatError::Corrupt {
            reason: "decompressed frame length mismatch",
        });
    }
    f(state, fid, decoded, cids)
}

/// Pure post-fetch decompressor: turns already-fetched frames (one `Bytes` per `frame_groups`
/// entry, in order) into the requested chunks. Performs no I/O.
pub(crate) fn decompress_fetched_frame_groups_as_bytes_with_toc(
    toc: &PackToc,
    frame_groups: &[(u32, Vec<u32>)],
    fetched_frames: &[Bytes],
    dict: Option<&PackDecoderDict>,
) -> Result<HashMap<u32, Bytes>, FormatError> {
    if fetched_frames.len() != frame_groups.len() {
        return Err(FormatError::Corrupt {
            reason: "pack fetch frame count mismatch",
        });
    }
    let mut dict_decomp = PackFrameDecompressor::new();
    let mut out = HashMap::new();
    for ((fid, cids), raw) in frame_groups.iter().zip(fetched_frames) {
        for (cid, bytes) in
            decompress_frame_chunks_as_bytes_with_toc(toc, *fid, raw, cids, dict, &mut dict_decomp)?
        {
            out.insert(cid, bytes);
        }
    }
    Ok(out)
}

pub(crate) fn decompress_frame_chunks_as_bytes_with_toc<'a>(
    toc: &PackToc,
    fid: u32,
    raw: &Bytes,
    cids: &[u32],
    dict: Option<&'a PackDecoderDict>,
    dict_decomp: &mut PackFrameDecompressor<'a>,
) -> Result<Vec<(u32, Bytes)>, FormatError> {
    let entry = &toc.frames[fid as usize];
    let vf = verify_pack_frame_matches_entry(raw, entry)?;
    let expected_raw_len = vf.raw_len();
    let mut used_bytes = 0usize;
    for &cid in cids {
        let loc = toc.chunks.get(cid as usize).ok_or(FormatError::Corrupt {
            reason: "chunk_id out of bounds",
        })?;
        let start = loc.offset_in_frame as usize;
        let end = start
            .checked_add(loc.raw_len as usize)
            .ok_or(FormatError::Corrupt {
                reason: "chunk slice offset overflow",
            })?;
        if end > expected_raw_len {
            return Err(FormatError::Corrupt {
                reason: "chunk slice out of decoded frame bounds",
            });
        }
        used_bytes = used_bytes.saturating_add(loc.raw_len as usize);
    }

    let mut out = Vec::with_capacity(cids.len());
    let dense = used_bytes.saturating_mul(2) >= expected_raw_len
        || expected_raw_len.saturating_sub(used_bytes) <= 16 * 1024;
    // Fast path for uncompressed `Codec::None` frames (e.g., high-entropy binary blobs):
    // `verify_pack_frame_matches_entry` above already validated magic, codec, flags, lengths,
    // and CRC-32C in one pass, so slice directly (dense) or copy exact chunks (sparse) without
    // re-hashing CRC-32C or copying the whole frame into scratch.
    if vf.codec() == Codec::None {
        for &cid in cids {
            let loc = &toc.chunks[cid as usize];
            let start = PACK_FRAME_HEADER_LEN + loc.offset_in_frame as usize;
            let end = start + loc.raw_len as usize;
            let chunk = if dense {
                raw.slice(start..end)
            } else {
                Bytes::copy_from_slice(&raw[start..end])
            };
            out.push((cid, chunk));
        }
        return Ok(out);
    }
    if dense {
        let decoded = decompress_verified_pack_frame_with_decompressor(
            vf,
            MAX_FRAME_RAW_BYTES,
            dict,
            dict_decomp,
        )?;
        if decoded.len() != expected_raw_len {
            return Err(FormatError::Corrupt {
                reason: "decompressed frame length mismatch",
            });
        }
        let frame_bytes = Bytes::from(decoded);
        for &cid in cids {
            let loc = &toc.chunks[cid as usize];
            let start = loc.offset_in_frame as usize;
            let end = start + loc.raw_len as usize;
            out.push((cid, frame_bytes.slice(start..end)));
        }
    } else {
        let decoded =
            dict_decomp.decompress_verified_frame_into_scratch(vf, MAX_FRAME_RAW_BYTES, dict)?;
        if decoded.len() != expected_raw_len {
            return Err(FormatError::Corrupt {
                reason: "decompressed frame length mismatch",
            });
        }
        for &cid in cids {
            let loc = &toc.chunks[cid as usize];
            let start = loc.offset_in_frame as usize;
            let end = start + loc.raw_len as usize;
            out.push((cid, Bytes::copy_from_slice(&decoded[start..end])));
        }
    }
    Ok(out)
}

#[inline]
fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::io::{SimulatedS3Config, SimulatedS3Reader, SliceReader};

    #[test]
    fn pack_open_prefix_rejects_tail_start_past_file_len() {
        assert!(matches!(
            pack_open_prefix(10, 11, &[]),
            Err(FormatError::Corrupt {
                reason: "invalid pack tail_start"
            })
        ));
    }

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

    #[test]
    fn pack_builder_and_reader_roundtrip_1mib_boundary_guard_and_dedup() {
        let pack_id = [0xA5u8; 16];
        let opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 3,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            posting_granularity: PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            compress_toc_lz4: true,
            write_threads: 1,
            emit_hash_table: true,
        };
        let mut builder = ChunkPackBuilder::new(pack_id, opts);

        // Emit enough distinct chunks so we cross a 1 MiB boundary and verify the guard.
        // Each chunk is 20 KiB of pseudo-random incompressible data so frames stay ~20 KiB
        // (< BOUNDARY_GUARD_MAX_FRAME = 32 KiB), guaranteeing frames cross/hit the last 8 KiB of 1 MiB!
        let mut chunk_ids = Vec::new();
        let mut expected_chunks: Vec<Vec<u8>> = Vec::new();
        let mut state: u64 = 0x1234_5678_9abc_def0;

        for i in 0..64u32 {
            // Every 5th chunk duplicates chunk 0 to verify BLAKE3-128 dedup.
            if i > 0 && i % 5 == 0 {
                let dup_id = builder.intern_chunk(&expected_chunks[0]).unwrap();
                assert_eq!(dup_id, chunk_ids[0]);
                chunk_ids.push(dup_id);
                continue;
            }
            let mut data = vec![0u8; 20 * 1024];
            for b in &mut data {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *b = (state >> 24) as u8;
            }
            let cid = builder.intern_chunk(&data).unwrap();
            expected_chunks.push(data);
            chunk_ids.push(cid);
        }

        let mut bytes = Vec::new();
        let stats = builder.finish(&mut bytes).unwrap();
        assert_eq!(stats.pack_id, pack_id);
        assert_eq!(stats.chunk_count as usize, expected_chunks.len());
        assert_eq!(stats.dedup_hits, 12);

        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(bytes.clone()))).unwrap();
        assert_eq!(reader.pack_id(), pack_id);
        assert_eq!(reader.toc().chunks.len(), expected_chunks.len());

        // Verify 1 MiB boundary guard: no frame < BOUNDARY_GUARD_MAX_FRAME crosses a 1 MiB boundary
        // from within the last BOUNDARY_GUARD_THRESHOLD bytes of a 1 MiB block.
        let mib = S3_CACHE_BLOCK_BYTES;
        for f in &reader.toc().frames {
            let total = PACK_FRAME_HEADER_LEN as u64 + u64::from(f.stored_len);
            if total < BOUNDARY_GUARD_MAX_FRAME as u64 {
                let pos_in_block = f.offset % mib;
                let remaining = mib - pos_in_block;
                if remaining < BOUNDARY_GUARD_THRESHOLD as u64 {
                    let start_block = f.offset / mib;
                    let end_block = (f.offset + total - 1) / mib;
                    assert_eq!(
                        start_block, end_block,
                        "small frame at {} (len {total}, remaining {remaining}) crossed 1 MiB boundary!",
                        f.offset
                    );
                }
            }
        }

        // Verify coalesced read_chunks on SimulatedS3Reader (1 wave!).
        let s3 = Arc::new(SimulatedS3Reader::from_bytes(
            bytes.clone(),
            SimulatedS3Config::default(),
        ));
        let s3_reader = ChunkPackReader::open(s3.clone()).unwrap();
        s3.reset_counters();

        let query_ids: Vec<u32> = (0..expected_chunks.len() as u32).step_by(3).collect();
        let got = s3_reader.read_chunks(&query_ids).unwrap();
        assert_eq!(s3.counters().waves, 1);
        for cid in query_ids {
            assert_eq!(got.get(&cid).unwrap(), &expected_chunks[cid as usize]);
        }

        // Verify hash table matches BLAKE3-128 of every unique chunk.
        let hashes = reader.read_hash_table().unwrap();
        assert_eq!(hashes.len(), expected_chunks.len());
        for (i, data) in expected_chunks.iter().enumerate() {
            let h = blake3::hash(data);
            assert_eq!(&hashes[i], &h.as_bytes()[..16]);
        }

        // Verify edge table entries match head_63 and tail_63.
        let edges = reader.read_edge_table().unwrap();
        assert_eq!(edges.len(), expected_chunks.len());
        for (i, data) in expected_chunks.iter().enumerate() {
            assert_eq!(edges[i].0.as_slice(), &data[..EDGE_LEN]);
            assert_eq!(edges[i].1.as_slice(), &data[data.len() - EDGE_LEN..]);
        }
    }

    #[test]
    fn pack_append_raw_frame_preserves_bytes_and_remaps_chunk_ids() {
        let opts = PackWriteOptions {
            codec: test_codec(),
            target_frame_raw_bytes: 16 * 1024,
            emit_hash_table: true,
            ..PackWriteOptions::default()
        };
        let mut b1 = ChunkPackBuilder::new([1u8; 16], opts);
        let c0 = b"{\"role\":\"user\",\"text\":\"alpha\"}".repeat(400);
        let c1 = b"{\"role\":\"assistant\",\"text\":\"beta\"}".repeat(400);
        let c2 = b"{\"role\":\"user\",\"text\":\"gamma\"}".repeat(400);
        let id0 = b1.intern_chunk(&c0).unwrap();
        let id1 = b1.intern_chunk(&c1).unwrap();
        let id2 = b1.intern_chunk(&c2).unwrap();
        assert_eq!((id0, id1, id2), (0, 1, 2));

        let mut pack1_bytes = Vec::new();
        b1.finish(&mut pack1_bytes).unwrap();
        let r1 = ChunkPackReader::open(Arc::new(SliceReader::new(pack1_bytes))).unwrap();
        let hashes1 = r1.read_hash_table().unwrap();
        let edges1 = r1.read_edge_table().unwrap();

        // Copy frame 1 verbatim into pack 2 after writing a fresh chunk first.
        let mut b2 = ChunkPackBuilder::new([2u8; 16], opts);
        let fresh = b"fresh_chunk_in_pack2".repeat(50);
        let fresh_id = b2.intern_chunk(&fresh).unwrap();
        assert_eq!(fresh_id, 0);

        let f_entry = r1.toc().frames[1];
        let raw_f1 = r1.read_frame_raw(1).unwrap();
        let first_cid = f_entry.first_chunk_id as usize;
        let cnt = f_entry.chunk_count as usize;
        let chunk_meta: Vec<(u32, u32)> = (first_cid..first_cid + cnt)
            .map(|cid| {
                let loc = r1.toc().chunks[cid];
                (loc.offset_in_frame, loc.raw_len)
            })
            .collect();
        let edge_slice = &edges1[first_cid..first_cid + cnt];

        let remapped = b2
            .append_raw_frame(
                &raw_f1,
                f_entry,
                &chunk_meta,
                Some(&hashes1[first_cid..first_cid + cnt]),
                &[],
                edge_slice,
            )
            .unwrap();
        assert_eq!(remapped, vec![1]);

        let mut pack2_bytes = Vec::new();
        b2.finish(&mut pack2_bytes).unwrap();
        let r2 = ChunkPackReader::open(Arc::new(SliceReader::new(pack2_bytes))).unwrap();
        assert_eq!(r2.unindexed_frame_ids().unwrap(), vec![1]);
        let raw_f1_in_p2 = r2.read_frame_raw(1).unwrap();
        assert_eq!(raw_f1_in_p2, raw_f1);

        let got = r2.read_chunks(&[0, 1]).unwrap();
        assert_eq!(got.get(&0).unwrap(), &fresh);
        assert_eq!(got.get(&1).unwrap(), &c1);
    }

    #[test]
    fn pack_reader_rejects_corrupt_and_truncated_packs_without_panic() {
        let opts = PackWriteOptions {
            codec: test_codec(),
            ..PackWriteOptions::default()
        };
        let mut b = ChunkPackBuilder::new([3u8; 16], opts);
        b.intern_chunk(&vec![b'x'; 4096]).unwrap();
        let mut bytes = Vec::new();
        b.finish(&mut bytes).unwrap();

        // Corrupt TOC CRC
        let mut bad_toc = bytes.clone();
        bad_toc[bytes.len() - PACK_POSTSCRIPT_LEN - 1] ^= 0xFF;
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(bad_toc))),
            Err(FormatError::ChecksumMismatch { .. })
        ));

        // Corrupt frame payload CRC
        let r_ok = ChunkPackReader::open(Arc::new(SliceReader::new(bytes.clone()))).unwrap();
        let mut bad_frame = bytes.clone();
        bad_frame[r_ok.toc().frames[0].offset as usize + PACK_FRAME_HEADER_LEN] ^= 0x01;
        let r_bad = ChunkPackReader::open(Arc::new(SliceReader::new(bad_frame))).unwrap();
        assert!(matches!(
            r_bad.read_chunks(&[0]),
            Err(FormatError::ChecksumMismatch { .. })
        ));

        // Too short file
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(vec![0u8; 100]))),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn pack_emits_ts03_pack_bloom_and_pb02_handles_small_tail_hint() {
        let opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 3,
            target_frame_raw_bytes: 128 * 1024,
            enable_trigram_skip: true,
            posting_granularity: PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            compress_toc_lz4: false,
            write_threads: 1,
            emit_hash_table: true,
        };
        let mut b = ChunkPackBuilder::new([4u8; 16], opts);

        let tiny = b"tiny frame payload".repeat(20);
        b.intern_chunk(&tiny).unwrap();

        // Force flush into Frame 1 by adding a 130 KiB random chunk (dense trigrams degrade to PB02_TAG_ALL).
        let mut state: u64 = 0xdead_c0de_cafe_1234;
        let mut saturated = vec![0u8; 130 * 1024];
        for byte in &mut saturated {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = (state >> 24) as u8;
        }
        b.intern_chunk(&saturated).unwrap();

        let mut bytes = Vec::new();
        b.finish(&mut bytes).unwrap();

        // Open with tiny tail hint (128 B) so TOC requires a second read_range.
        let r = ChunkPackReader::open_with_tail_hint(Arc::new(SliceReader::new(bytes)), Some(128))
            .unwrap();
        assert_eq!(r.toc().frames.len(), 2);
        assert_eq!(r.toc().frames[0].filter_len, 0);
        assert_eq!(r.toc().frames[1].filter_len, 0);
        let pack_bloom = r
            .read_pack_trigram_bloom()
            .unwrap()
            .expect("non-bypass pack must emit TS03 pack bloom");
        let mut needle_hashes = Vec::new();
        crate::simd::trigram::extract_trigram_hashes(b"tiny", false, &mut needle_hashes);
        assert!(pack_bloom.may_contain_hashes(&needle_hashes));
        let meta = r.read_posting_meta().unwrap().expect("PB02 meta");
        assert_eq!(meta.unit_count, 2);
        assert_eq!(meta.granularity, PackPostingGranularity::Frame);
    }

    #[test]
    fn pack_clamps_target_frame_bytes_and_rejects_oversized_sections() {
        // target_frame_raw_bytes = 0 is clamped to 1 (flushes each non-empty chunk).
        let opts_zero = PackWriteOptions {
            codec: test_codec(),
            target_frame_raw_bytes: 0,
            ..PackWriteOptions::default()
        };
        let b_zero = ChunkPackBuilder::new([9u8; 16], opts_zero);
        assert_eq!(b_zero.options.target_frame_raw_bytes, 1);

        let opts_huge = PackWriteOptions {
            codec: test_codec(),
            target_frame_raw_bytes: usize::MAX,
            ..PackWriteOptions::default()
        };
        let b_huge = ChunkPackBuilder::new([10u8; 16], opts_huge);
        assert_eq!(b_huge.options.target_frame_raw_bytes, MAX_FRAME_RAW_BYTES);

        // Crafted trailer with trigram_off + trigram_len > file_len rejected on open before read_range.
        let mut b = ChunkPackBuilder::new([11u8; 16], PackWriteOptions::default());
        b.intern_chunk(&vec![b'z'; 512]).unwrap();
        let mut bytes = Vec::new();
        b.finish(&mut bytes).unwrap();

        let ps_start = bytes.len() - PACK_POSTSCRIPT_LEN;
        let mut ps = PackPostscript::decode(&bytes[ps_start..]).unwrap();
        ps.trigram_off = bytes.len() as u64;
        ps.trigram_len = 256;
        bytes[ps_start..].copy_from_slice(&ps.encode());
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(bytes))),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn ts03_trigram_section_uses_8kib_edge_blooms_and_reads_4kib_edge_blooms_dynamically() {
        let mut b = ChunkPackBuilder::new(
            [12u8; 16],
            PackWriteOptions {
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: Some(DEFAULT_TARGET_FRAME_RAW_BYTES),
                ..PackWriteOptions::default()
            },
        );
        assert_eq!(
            b.options.target_frame_raw_bytes,
            DEFAULT_TARGET_FRAME_RAW_BYTES
        );

        for c in 0..120u32 {
            let mut chunk =
                format!("hdr_{c:04}_{:08x}_", c.wrapping_mul(2_654_435_761)).into_bytes();
            for j in 0..32u32 {
                chunk.extend_from_slice(
                    format!("token_{:02}_alpha_beta_gamma_", (c + j) % 25).as_bytes(),
                );
            }
            b.intern_chunk(&chunk).unwrap();
        }
        let mut pack_bytes = Vec::new();
        b.finish(&mut pack_bytes).unwrap();

        let r = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        assert_eq!(r.toc().frames.len(), 1);
        assert_eq!(r.toc().frames[0].filter_off, 0);
        assert_eq!(r.toc().frames[0].filter_len, 0);
        let (tail_b, head_b) = r.read_edge_trigram_blooms().unwrap().unwrap();
        assert_eq!(tail_b.as_bytes().len(), 4_096);
        assert_eq!(head_b.as_bytes().len(), 4_096);

        // Verify TS03 decoder also handles 8 KiB edge blooms dynamically (as emitted for >= 2 MiB packs).
        let fe = r.toc().frames[0];
        let old_pack_bloom = r.read_pack_trigram_bloom().unwrap().unwrap();
        let meta = r.read_posting_meta().unwrap().unwrap();
        let mut ts_body = Vec::new();
        ts_body.extend_from_slice(tail_b.as_bytes());
        ts_body.extend_from_slice(&[0u8; 4096]);
        ts_body.extend_from_slice(head_b.as_bytes());
        ts_body.extend_from_slice(&[0u8; 4096]);
        ts_body.extend_from_slice(old_pack_bloom.as_bytes());
        for off in &meta.bucket_offsets {
            ts_body.extend_from_slice(&off.to_le_bytes());
        }
        ts_body.extend_from_slice(&0u32.to_le_bytes()); // unindexed_count = 0

        let mut ts_8k = Vec::new();
        ts_8k.extend_from_slice(&PACK_TRIGRAM_V3_MAGIC);
        ts_8k.extend_from_slice(&0u16.to_le_bytes()); // flags = uncompressed
        ts_8k.push(meta.granularity as u8);
        ts_8k.push(0u8); // reserved
        ts_8k.extend_from_slice(&8192u32.to_le_bytes()); // edge_bytes = 8 KiB
        ts_8k.extend_from_slice(&(old_pack_bloom.as_bytes().len() as u32).to_le_bytes());
        ts_8k.extend_from_slice(&meta.unit_count.to_le_bytes());
        ts_8k.extend_from_slice(&meta.num_buckets.to_le_bytes());
        ts_8k.extend_from_slice(&0u16.to_le_bytes()); // reserved2
        ts_8k.extend_from_slice(&(ts_body.len() as u32).to_le_bytes());
        ts_8k.extend_from_slice(&ts_body);
        let ts_crc = crc32c::crc32c(&ts_8k);
        ts_8k.extend_from_slice(&ts_crc.to_le_bytes());

        let toc_body = encode_pack_toc_soa(&[fe], &r.toc().chunks).unwrap();
        let mut ps = r.toc().postscript;
        let frame_total = PACK_FRAME_HEADER_LEN + fe.stored_len as usize;
        let frame_off = fe.offset as usize;
        let old_post_off = (ps.trigram_off - u64::from(ps.posting_len)) as usize;
        let main_post_len = *meta.bucket_offsets.last().unwrap_or(&0) as usize;
        let posting_slice = &pack_bytes[old_post_off..old_post_off + main_post_len];
        let post_off = frame_off + frame_total;
        let ts_off = post_off + posting_slice.len();
        let mut crafted = vec![0u8; ts_off + ts_8k.len()];
        ps.flags &= !(PACK_FLAG_TOC_LZ4 | PACK_FLAG_TOC_ZSTD);
        let hdr = PackHeader {
            format_version: FORMAT_VERSION,
            flags: ps.flags & STATIC_PACK_FLAGS,
            required_features: 0,
            pack_id: ps.pack_id,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
            reserved: 0,
        };
        let frame_raw = r.read_frame_raw(0).unwrap();
        crafted[frame_off..frame_off + frame_total].copy_from_slice(&frame_raw);
        crafted[post_off..ts_off].copy_from_slice(posting_slice);
        crafted[ts_off..ts_off + ts_8k.len()].copy_from_slice(&ts_8k);

        ps.hash_table_off = 0;
        ps.posting_len = main_post_len as u32;
        ps.trigram_off = ts_off as u64;
        ps.trigram_len = ts_8k.len() as u32;
        ps.edge_table_off = 0;
        ps.edge_table_len = 0;
        ps.toc_raw_len = toc_body.len() as u32;
        ps.toc_stored_len = (toc_body.len() + PACK_POSTSCRIPT_LEN) as u32;
        ps.toc_crc32c = crc32c::crc32c(&toc_body);
        crafted[..PACK_HEADER_LEN].copy_from_slice(&hdr.encode());
        crafted.extend_from_slice(&toc_body);
        crafted.extend_from_slice(&ps.encode());

        let r_8k = ChunkPackReader::open(Arc::new(SliceReader::new(crafted))).unwrap();
        let (t8, h8) = r_8k.read_edge_trigram_blooms().unwrap().unwrap();
        assert_eq!(t8.as_bytes().len(), 8192);
        assert_eq!(h8.as_bytes().len(), 8192);
    }

    #[cfg(not(miri))]
    #[test]
    fn pack_dict_training_triggers_at_2mib_skips_under_2mib_and_scans_zero_copy() {
        // 1. Under 2 MiB: must NOT emit DictSection or set PACK_FLAG_HAS_DICT.
        let mut small_builder =
            ChunkPackBuilder::new_with_dict([0x21u8; 16], PackWriteOptions::default());
        for i in 0..200u32 {
            let chunk = format!(
                "{{\"role\":\"user\",\"id\":{i:04},\"body\":\"{}\"}}",
                "small_pack_token_".repeat(40)
            );
            small_builder.intern_chunk(chunk.as_bytes()).unwrap();
        }
        let mut small_bytes = Vec::new();
        small_builder.finish(&mut small_bytes).unwrap();
        let small_reader = ChunkPackReader::open(Arc::new(SliceReader::new(small_bytes))).unwrap();
        assert_eq!(small_reader.postscript().flags & PACK_FLAG_HAS_DICT, 0);
        assert_eq!(small_reader.postscript().dict_len, 0);
        assert_eq!(small_reader.postscript().dict_off, 0);

        // 2. >= 2 MiB with `new_with_dict`: trains Zstd dictionary, sets PACK_FLAG_HAS_DICT, preserves chunk_id
        //    monotonicity, supports 0-extra-GET inline dict tail slice, read_chunks, and
        //    zero-copy scan_chunks_in_frames.
        let mut big_builder =
            ChunkPackBuilder::new_with_dict([0x22u8; 16], PackWriteOptions::default());
        let mut expected = Vec::new();
        let mut assigned_ids = Vec::new();
        for i in 0..1_200u32 {
            let chunk = format!(
                "{{\"role\":\"assistant\",\"model\":\"claude-3-7-sonnet\",\"span\":\"{i:06}\",\"payload\":\"alpha beta gamma delta epsilon {}\"}}",
                "structured_observability_json_segment_".repeat(52)
            )
            .into_bytes();
            let cid = big_builder.intern_chunk(&chunk).unwrap();
            assert_eq!(cid as usize, expected.len());
            assigned_ids.push(cid);
            expected.push(chunk);
        }
        // Also append one bypass chunk after dict training to verify mixed-mode chunk_id monotonicity.
        let bypass_chunk = vec![0x7Au8; 1024];
        let bypass_cid = big_builder.append_raw_bypass(&bypass_chunk).unwrap();
        assert_eq!(bypass_cid as usize, expected.len());
        expected.push(bypass_chunk);

        let mut big_bytes = Vec::new();
        big_builder.finish(&mut big_bytes).unwrap();

        let s3 = Arc::new(SimulatedS3Reader::from_bytes(
            big_bytes,
            SimulatedS3Config::default(),
        ));
        let reader = ChunkPackReader::open_with_tail_hint(s3.clone(), Some(512 * 1024)).unwrap();
        let ps = reader.postscript();
        assert_ne!(ps.flags & PACK_FLAG_HAS_DICT, 0);
        assert!(ps.dict_len > 0);
        assert!(ps.dict_off >= PACK_HEADER_LEN as u64);
        assert!(
            reader
                .toc()
                .frames
                .iter()
                .any(|f| (f.flags & PACK_FRAME_FLAG_USES_DICT) != 0)
        );
        assert!(reader.inline_dict_framed.is_some());

        // Because inline_dict_framed was sliced from tail, read_chunks takes strictly 1 wave!
        s3.reset_counters();
        let sample_cids: Vec<u32> = (0..expected.len() as u32).step_by(37).collect();
        let got = reader.read_chunks(&sample_cids).unwrap();
        assert_eq!(s3.counters().waves, 1);
        for &cid in &sample_cids {
            assert_eq!(got.get(&cid).unwrap(), &expected[cid as usize]);
        }

        // Verify scan_chunks_in_frames visits every unique requested chunk with zero clones.
        let mut visited = Vec::new();
        let mut dup_query = sample_cids.clone();
        dup_query.extend_from_slice(&sample_cids);
        reader
            .scan_chunks_in_frames(&dup_query, |cid, bytes| {
                visited.push((cid, bytes.to_vec()));
            })
            .unwrap();
        visited.sort_by_key(|(cid, _)| *cid);
        assert_eq!(visited.len(), sample_cids.len());
        for (cid, bytes) in visited {
            assert_eq!(bytes, expected[cid as usize]);
        }

        // Verify cold open with small tail hint (where dict is NOT in tail) falls back cleanly.
        let cold_reader = ChunkPackReader::open_with_tail_hint(s3, Some(1024)).unwrap();
        assert!(cold_reader.inline_dict_framed.is_none());
        let f0 = cold_reader.read_frame_decompressed(0).unwrap();
        assert!(!f0.is_empty());
    }

    #[test]
    fn pack_reader_rejects_corrupt_dict_trailer_and_frame_entries() {
        let mut b = ChunkPackBuilder::new([0x31u8; 16], PackWriteOptions::default());
        b.intern_chunk(&vec![b'a'; 1024]).unwrap();
        let mut bytes = Vec::new();
        b.finish(&mut bytes).unwrap();

        let ps_start = bytes.len() - PACK_POSTSCRIPT_LEN;
        let base_ps = PackPostscript::decode(&bytes[ps_start..]).unwrap();

        // 1. PACK_FLAG_HAS_DICT with dict_len == 0
        let mut bad1 = bytes.clone();
        let ps1 = PackPostscript {
            flags: base_ps.flags | PACK_FLAG_HAS_DICT,
            dict_len: 0,
            ..base_ps
        };
        bad1[ps_start..].copy_from_slice(&ps1.encode());
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(bad1))),
            Err(FormatError::Corrupt { .. })
        ));

        // 2. Non-zero dict_len without PACK_FLAG_HAS_DICT
        let mut bad2 = bytes.clone();
        let ps2 = PackPostscript {
            flags: base_ps.flags & !PACK_FLAG_HAS_DICT,
            dict_off: PACK_HEADER_LEN as u64,
            dict_len: 64,
            ..base_ps
        };
        bad2[ps_start..].copy_from_slice(&ps2.encode());
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(bad2))),
            Err(FormatError::Corrupt { .. })
        ));

        // 3. dict_len > MAX_PACK_DICT_BYTES + 1024 (use small tail hint so trailer check runs)
        let mut bad3 = bytes.clone();
        let ps3 = PackPostscript {
            flags: base_ps.flags | PACK_FLAG_HAS_DICT,
            dict_off: PACK_HEADER_LEN as u64,
            dict_len: (MAX_PACK_DICT_BYTES + 1025) as u32,
            ..base_ps
        };
        bad3[ps_start..].copy_from_slice(&ps3.encode());
        assert!(matches!(
            ChunkPackReader::open_with_tail_hint(Arc::new(SliceReader::new(bad3)), Some(128)),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 4. Overlapping DictSection and EdgeTable
        let mut bad_overlap = bytes.clone();
        let ps_overlap = PackPostscript {
            flags: base_ps.flags | PACK_FLAG_HAS_DICT,
            dict_off: base_ps.edge_table_off,
            dict_len: 16,
            ..base_ps
        };
        bad_overlap[ps_start..].copy_from_slice(&ps_overlap.encode());
        assert!(matches!(
            ChunkPackReader::open_with_tail_hint(
                Arc::new(SliceReader::new(bad_overlap)),
                Some(128)
            ),
            Err(FormatError::Corrupt { .. })
        ));

        // Helper to rewrite the TOC with a modified FrameEntry (uncompressed TOC).
        let r_ok = ChunkPackReader::open(Arc::new(SliceReader::new(bytes.clone()))).unwrap();
        let base_fe = r_ok.toc().frames[0];
        let base_chunks = r_ok.toc().chunks.clone();
        let data_end = bytes.len() - base_ps.toc_stored_len as usize;
        let rebuild_with_fe = |fe: FrameEntry, extra_flags: u16, dict_off: u64, dict_len: u32| {
            let toc_body = encode_pack_toc_soa(&[fe], &base_chunks).unwrap();
            let mut out = bytes[..data_end].to_vec();
            let mut ps = PackPostscript {
                flags: (base_ps.flags & !(PACK_FLAG_TOC_LZ4 | PACK_FLAG_TOC_ZSTD)) | extra_flags,
                dict_off,
                dict_len,
                toc_raw_len: toc_body.len() as u32,
                toc_stored_len: (toc_body.len() + PACK_POSTSCRIPT_LEN) as u32,
                toc_crc32c: crc32c::crc32c(&toc_body),
                ..base_ps
            };
            if extra_flags == 0 {
                ps.dict_off = 0;
                ps.dict_len = 0;
            }
            let mut hdr = PackHeader::decode(&out[..PACK_HEADER_LEN]).unwrap();
            hdr.flags = ps.flags & STATIC_PACK_FLAGS;
            out[..PACK_HEADER_LEN].copy_from_slice(&hdr.encode());
            out.extend_from_slice(&toc_body);
            out.extend_from_slice(&ps.encode());
            out
        };

        // 5. PACK_FRAME_FLAG_USES_DICT set without PACK_FLAG_HAS_DICT
        let pack_uses_dict_no_section = rebuild_with_fe(
            FrameEntry {
                flags: PACK_FRAME_FLAG_USES_DICT,
                codec: Codec::Zstd,
                ..base_fe
            },
            0,
            0,
            0,
        );
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_uses_dict_no_section))),
            Err(FormatError::Corrupt { .. })
        ));

        // 6. Non-zero dict_id without PACK_FRAME_FLAG_USES_DICT
        let pack_nonzero_dict_id = rebuild_with_fe(
            FrameEntry {
                dict_id: 1,
                ..base_fe
            },
            0,
            0,
            0,
        );
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_nonzero_dict_id))),
            Err(FormatError::Corrupt { .. })
        ));

        // 7. Non-zero dict_id WITH PACK_FRAME_FLAG_USES_DICT (place dummy non-overlapping dict before TOC)
        let mut dict_prefix = bytes[..data_end].to_vec();
        let mut dummy_dict_framed = Vec::new();
        write_framed_pack_frame(&[1, 2, 3, 4], Codec::None, 0, 0, &mut dummy_dict_framed).unwrap();
        let dummy_dict_off = dict_prefix.len() as u64;
        let dummy_dict_len = dummy_dict_framed.len() as u32;
        dict_prefix.extend_from_slice(&dummy_dict_framed);
        let rebuild_with_dict_prefix = |fe: FrameEntry| {
            let toc_body = encode_pack_toc_soa(&[fe], &base_chunks).unwrap();
            let mut out = dict_prefix.clone();
            let ps = PackPostscript {
                flags: (base_ps.flags & !(PACK_FLAG_TOC_LZ4 | PACK_FLAG_TOC_ZSTD))
                    | PACK_FLAG_HAS_DICT,
                dict_off: dummy_dict_off,
                dict_len: dummy_dict_len,
                toc_raw_len: toc_body.len() as u32,
                toc_stored_len: (toc_body.len() + PACK_POSTSCRIPT_LEN) as u32,
                toc_crc32c: crc32c::crc32c(&toc_body),
                ..base_ps
            };
            let mut hdr = PackHeader::decode(&out[..PACK_HEADER_LEN]).unwrap();
            hdr.flags = ps.flags & STATIC_PACK_FLAGS;
            out[..PACK_HEADER_LEN].copy_from_slice(&hdr.encode());
            out.extend_from_slice(&toc_body);
            out.extend_from_slice(&ps.encode());
            out
        };
        let pack_dict_id_with_flag = rebuild_with_dict_prefix(FrameEntry {
            flags: PACK_FRAME_FLAG_USES_DICT,
            codec: Codec::Zstd,
            dict_id: 7,
            ..base_fe
        });
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_dict_id_with_flag))),
            Err(FormatError::Corrupt { .. })
        ));

        // 8. PACK_FRAME_FLAG_USES_DICT with codec != Codec::Zstd
        let pack_dict_bad_codec = rebuild_with_dict_prefix(FrameEntry {
            flags: PACK_FRAME_FLAG_USES_DICT,
            codec: Codec::Lz4,
            ..base_fe
        });
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_dict_bad_codec))),
            Err(FormatError::Corrupt { .. })
        ));

        // 9. FrameEntry vs PF header flags mismatch (without CRC update -> PF decode ChecksumMismatch;
        //    with recomputed PF header CRC -> Corrupt mismatch against FrameEntry).
        let frame_off = base_fe.offset as usize;
        let frame_end = frame_off + PACK_FRAME_HEADER_LEN + base_fe.stored_len as usize;
        let mut bad_pf_flags = bytes.clone();
        bad_pf_flags[frame_off + 3] = PACK_FRAME_FLAG_USES_DICT;
        assert!(matches!(
            read_framed_pack_frame(&bad_pf_flags[frame_off..frame_end], MAX_FRAME_RAW_BYTES),
            Err(FormatError::ChecksumMismatch { .. })
        ));
        let recomputed_flags_crc = pack_frame_crc(
            &bad_pf_flags[frame_off..frame_off + 12],
            &bad_pf_flags[frame_off + PACK_FRAME_HEADER_LEN..frame_end],
        );
        bad_pf_flags[frame_off + 12..frame_off + 16]
            .copy_from_slice(&recomputed_flags_crc.to_le_bytes());
        let r_bad_pf_flags =
            ChunkPackReader::open(Arc::new(SliceReader::new(bad_pf_flags))).unwrap();
        assert!(matches!(
            r_bad_pf_flags.read_chunks(&[0]),
            Err(FormatError::Corrupt { .. })
        ));

        // 10. FrameEntry vs PF header codec mismatch (with recomputed PF header CRC).
        let mut bad_pf_codec = bytes.clone();
        bad_pf_codec[frame_off + 2] = if base_fe.codec == Codec::Lz4 {
            Codec::Zstd as u8
        } else {
            Codec::Lz4 as u8
        };
        let recomputed_codec_crc = pack_frame_crc(
            &bad_pf_codec[frame_off..frame_off + 12],
            &bad_pf_codec[frame_off + PACK_FRAME_HEADER_LEN..frame_end],
        );
        bad_pf_codec[frame_off + 12..frame_off + 16]
            .copy_from_slice(&recomputed_codec_crc.to_le_bytes());
        let r_bad_pf_codec =
            ChunkPackReader::open(Arc::new(SliceReader::new(bad_pf_codec))).unwrap();
        assert!(matches!(
            r_bad_pf_codec.read_chunks(&[0]),
            Err(FormatError::Corrupt { .. })
        ));

        // 11. Unknown PF frame flags rejected by read_framed_pack_frame_with_dict
        let mut framed_unknown = Vec::new();
        write_framed_pack_frame(b"hello", Codec::None, 0, 0, &mut framed_unknown).unwrap();
        framed_unknown[3] = 0x02;
        assert!(matches!(
            read_framed_pack_frame_with_dict(&framed_unknown, MAX_FRAME_RAW_BYTES, None),
            Err(FormatError::Corrupt { .. })
        ));

        // 12. DictSection frame with unexpected flags rejected on load_decoder_dict
        let mut bad_dict_flags = dict_prefix;
        let dict_start = dummy_dict_off as usize;
        let dict_end = dict_start + dummy_dict_len as usize;
        bad_dict_flags[dict_start + 3] = PACK_FRAME_FLAG_USES_DICT;
        let bad_dict_crc = pack_frame_crc(
            &bad_dict_flags[dict_start..dict_start + 12],
            &bad_dict_flags[dict_start + PACK_FRAME_HEADER_LEN..dict_end],
        );
        bad_dict_flags[dict_start + 12..dict_start + 16]
            .copy_from_slice(&bad_dict_crc.to_le_bytes());
        let toc_body = encode_pack_toc_soa(
            &[FrameEntry {
                flags: PACK_FRAME_FLAG_USES_DICT,
                codec: Codec::Zstd,
                ..base_fe
            }],
            &base_chunks,
        )
        .unwrap();
        let ps_bad_dict = PackPostscript {
            flags: (base_ps.flags & !(PACK_FLAG_TOC_LZ4 | PACK_FLAG_TOC_ZSTD)) | PACK_FLAG_HAS_DICT,
            dict_off: dummy_dict_off,
            dict_len: dummy_dict_len,
            toc_raw_len: toc_body.len() as u32,
            toc_stored_len: (toc_body.len() + PACK_POSTSCRIPT_LEN) as u32,
            toc_crc32c: crc32c::crc32c(&toc_body),
            ..base_ps
        };
        let mut hdr_bad_dict = PackHeader::decode(&bad_dict_flags[..PACK_HEADER_LEN]).unwrap();
        hdr_bad_dict.flags = ps_bad_dict.flags & STATIC_PACK_FLAGS;
        bad_dict_flags[..PACK_HEADER_LEN].copy_from_slice(&hdr_bad_dict.encode());
        bad_dict_flags.extend_from_slice(&toc_body);
        bad_dict_flags.extend_from_slice(&ps_bad_dict.encode());
        let r_bad_dict = ChunkPackReader::open(Arc::new(SliceReader::new(bad_dict_flags))).unwrap();
        assert!(matches!(
            r_bad_dict.read_chunks(&[0]),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn pack_multithreaded_is_bit_exact_with_single_threaded() {
        let pack_id = [0xE1u8; 16];

        // 1. Mixed normal frames (with trigram blooms + dedup + 1 MiB guard) + bypass frames.
        #[cfg(miri)]
        let (
            mixed_target,
            mixed_chunks,
            mixed_chunk_len,
            mixed_bypass,
            mixed_bypass_len,
            min_frames,
        ) = (2 * 1024, 12usize, 512usize, 3usize, 512usize, 4usize);
        #[cfg(not(miri))]
        let (
            mixed_target,
            mixed_chunks,
            mixed_chunk_len,
            mixed_bypass,
            mixed_bypass_len,
            min_frames,
        ) = (16 * 1024, 80usize, 4 * 1024, 12usize, 8 * 1024, 10usize);

        let build_mixed = |threads: usize| -> (Vec<u8>, PackWriteStats) {
            let opts = PackWriteOptions {
                codec: test_codec(),
                zstd_level: 3,
                target_frame_raw_bytes: mixed_target,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: true,
                write_threads: threads,
                emit_hash_table: true,
            };
            let mut pb = ChunkPackBuilder::new(pack_id, opts);
            let mut state: u64 = 0x1234_5678_9abc_def0;
            for i in 0..mixed_chunks {
                let mut chunk = Vec::with_capacity(mixed_chunk_len);
                let prefix = format!("{{\"msg\":\"item-{i:04}-payload\",\"body\":\"");
                chunk.extend_from_slice(prefix.as_bytes());
                while chunk.len() < mixed_chunk_len {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    chunk.push(b'a' + ((state >> 24) as u8 % 8));
                }
                let id = pb.intern_chunk(&chunk).unwrap();
                if i % 4 == 0 {
                    let dup_id = pb.intern_chunk(&chunk).unwrap();
                    assert_eq!(dup_id, id);
                }
            }
            for b in 0..mixed_bypass {
                let mut bypass = vec![0u8; mixed_bypass_len];
                for byte in &mut bypass {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    *byte = (state >> 24) as u8;
                }
                bypass[0] = b as u8;
                pb.append_raw_bypass(&bypass).unwrap();
            }
            let mut out = Vec::new();
            let stats = pb.finish(&mut out).unwrap();
            (out, stats)
        };

        let (bytes_0t, stats_0t) = build_mixed(0);
        let (bytes_1t, stats_1t) = build_mixed(1);
        let (bytes_4t, stats_4t) = build_mixed(4);
        assert_eq!(stats_1t, stats_0t);
        assert_eq!(
            bytes_1t, bytes_0t,
            "mixed normal+bypass pack must be bit-exact between 1T and 0T"
        );
        assert_eq!(stats_1t, stats_4t);
        assert_eq!(
            bytes_1t, bytes_4t,
            "mixed normal+bypass pack must be bit-exact between 1T and 4T"
        );
        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(bytes_4t))).unwrap();
        assert!(reader.toc().frames.len() >= min_frames);

        // 1b. Interleaving append_raw_frame while pending_frames is non-empty.
        let hashes_src = reader.read_hash_table().unwrap();
        let edges_src = reader.read_edge_table().unwrap();
        let f0_entry = reader.toc().frames[0];
        let raw_f0 = reader.read_frame_raw(0).unwrap();
        let f0_first = f0_entry.first_chunk_id as usize;
        let f0_cnt = f0_entry.chunk_count as usize;
        let f0_meta: Vec<(u32, u32)> = (f0_first..f0_first + f0_cnt)
            .map(|cid| {
                let loc = reader.toc().chunks[cid];
                (loc.offset_in_frame, loc.raw_len)
            })
            .collect();
        let f0_edges = &edges_src[f0_first..f0_first + f0_cnt];

        let build_interleaved = |threads: usize| -> (Vec<u8>, PackWriteStats) {
            let opts = PackWriteOptions {
                codec: test_codec(),
                zstd_level: 3,
                target_frame_raw_bytes: 16 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: true,
                write_threads: threads,
                emit_hash_table: true,
            };
            let mut pb = ChunkPackBuilder::new(pack_id, opts);
            for i in 0..10usize {
                let c = format!("{{\"pre_append\":{i:04},\"pad\":\"{}\"}}", "P".repeat(4096));
                pb.intern_chunk(c.as_bytes()).unwrap();
            }
            if threads > 1 {
                assert!(!pb.pending_frames.is_empty());
            }
            pb.append_raw_frame(
                &raw_f0,
                f0_entry,
                &f0_meta,
                Some(&hashes_src[f0_first..f0_first + f0_cnt]),
                &[],
                f0_edges,
            )
            .unwrap();
            assert!(pb.pending_frames.is_empty());
            for i in 0..10usize {
                let c = format!(
                    "{{\"post_append\":{i:04},\"pad\":\"{}\"}}",
                    "Q".repeat(4096)
                );
                pb.intern_chunk(c.as_bytes()).unwrap();
            }
            let mut out = Vec::new();
            let stats = pb.finish(&mut out).unwrap();
            (out, stats)
        };
        let (inter_0t, inter_s0) = build_interleaved(0);
        let (inter_1t, inter_s1) = build_interleaved(1);
        let (inter_4t, inter_s4) = build_interleaved(4);
        assert_eq!(inter_s1, inter_s0);
        assert_eq!(inter_1t, inter_0t);
        assert_eq!(inter_s1, inter_s4);
        assert_eq!(
            inter_1t, inter_4t,
            "interleaved append_raw_frame with pending_frames must be bit-exact 1T vs 4T"
        );

        #[cfg(not(miri))]
        {
            // 2. new_with_dict under 2 MiB (flush_pre_dict_without_dict).
            let build_dict_pack = |threads: usize, count: usize| -> (Vec<u8>, PackWriteStats) {
                let opts = PackWriteOptions {
                    codec: test_codec(),
                    zstd_level: 3,
                    target_frame_raw_bytes: 128 * 1024,
                    enable_trigram_skip: true,
                    posting_granularity: PackPostingGranularity::Frame,
                    max_frame_raw_bytes_cap: None,
                    compress_toc_lz4: true,
                    write_threads: threads,
                    emit_hash_table: true,
                };
                let mut pb = ChunkPackBuilder::new_with_dict(pack_id, opts);
                for i in 0..count {
                    let payload = format!(
                        "{{\"idx\":{i:06},\"role\":\"assistant\",\"model\":\"claude-test\",\
                     \"content\":\"Repeated structured JSON payload prefix for dict training \
                     and multi-frame compression verification iteration={i:06} suffix_padding_0123456789\"}}"
                    );
                    let repeated = payload.repeat(12);
                    pb.intern_chunk(repeated.as_bytes()).unwrap();
                }
                let mut out = Vec::new();
                let stats = pb.finish(&mut out).unwrap();
                (out, stats)
            };

            let (small_1t, small_s1) = build_dict_pack(1, 200);
            let (small_4t, small_s4) = build_dict_pack(4, 200);
            assert_eq!(small_s1, small_s4);
            assert_eq!(
                small_1t, small_4t,
                "pre-dict <2MiB pack must be bit-exact between 1T and 4T"
            );

            // 3. new_with_dict over 2 MiB (triggers dict training + multi-worker PackDictCompressor).
            let (dict_1t, dict_s1) = build_dict_pack(1, 2_200);
            let (dict_4t, dict_s4) = build_dict_pack(4, 2_200);
            assert_eq!(dict_s1, dict_s4);
            assert_eq!(
                dict_1t, dict_4t,
                "dict-trained >2MiB pack must be bit-exact between 1T and 4T"
            );
            let dict_reader = ChunkPackReader::open(Arc::new(SliceReader::new(dict_4t))).unwrap();
            assert!(dict_reader.toc().frames.len() >= 16);
            let all_ids: Vec<u32> = (0..dict_reader.toc().chunks.len() as u32).collect();
            let got = dict_reader.read_chunks(&all_ids).unwrap();
            assert_eq!(got.len(), all_ids.len());
        }
    }

    #[test]
    fn flat_edge_table_caches_matches_edges_and_rejects_corruption() {
        let opts = PackWriteOptions {
            codec: test_codec(),
            target_frame_raw_bytes: 16 * 1024,
            ..PackWriteOptions::default()
        };
        let mut pb = ChunkPackBuilder::new([0x41u8; 16], opts);
        let chunks = [
            b"short_chunk".to_vec(),
            b"HEAD_0123456789_middle_content_abcdefghijklmnopqrstuvwxyz_TAIL_9876543210".repeat(4),
            vec![b'M'; 128],
        ];
        for c in &chunks {
            pb.intern_chunk(c).unwrap();
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        let flat1 = reader.read_edge_table_flat().unwrap();
        let flat2 = reader.read_edge_table_flat().unwrap();
        assert!(Arc::ptr_eq(&flat1, &flat2));
        assert_eq!(flat1.len(), chunks.len());
        assert!(!flat1.is_empty());
        assert!(flat1.head(999).is_empty());
        assert!(flat1.tail(999).is_empty());

        let legacy = reader.read_edge_table().unwrap();
        assert_eq!(legacy.len(), chunks.len());
        for (cid, (exp_h, exp_t)) in legacy.iter().enumerate() {
            assert_eq!(flat1.head(cid as u32), exp_h.as_slice());
            assert_eq!(flat1.tail(cid as u32), exp_t.as_slice());
        }

        // Corrupt edge_table_len out of bounds.
        let mut bad_oob = pack_bytes.clone();
        let ps_start = bad_oob.len() - PACK_POSTSCRIPT_LEN;
        let mut ps = PackPostscript::decode(&bad_oob[ps_start..]).unwrap();
        ps.edge_table_off = bad_oob.len() as u64;
        ps.edge_table_len = 64;
        bad_oob[ps_start..].copy_from_slice(&ps.encode());
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(bad_oob))),
            Err(FormatError::Corrupt { .. })
        ));

        // Corrupt EdgeTable PF frame CRC -> read_edge_table_flat returns ChecksumMismatch.
        let mut bad_crc = pack_bytes;
        let ps_ok = reader.postscript();
        bad_crc[ps_ok.edge_table_off as usize + PACK_FRAME_HEADER_LEN] ^= 0xFF;
        let r_bad_crc = ChunkPackReader::open(Arc::new(SliceReader::new(bad_crc))).unwrap();
        assert!(matches!(
            r_bad_crc.read_edge_table_flat(),
            Err(FormatError::ChecksumMismatch { .. })
        ));
    }

    #[test]
    fn boundary_tracking_omits_dead_edge_table_and_zeros_non_boundary_chunks() {
        let opts = PackWriteOptions {
            codec: Codec::None,
            target_frame_raw_bytes: 32 * 1024,
            enable_trigram_skip: true,
            ..PackWriteOptions::default()
        };

        // 1. Single-chunk-only pack with boundary tracking -> edge_table_len == 0.
        let mut single_pb = ChunkPackBuilder::new([0x51u8; 16], opts);
        single_pb.enable_boundary_tracking();
        for i in 0..80u32 {
            let chunk = format!(
                "{{\"single\":{i:04},\"body\":\"{}\"}}",
                "single_chunk_only_text_".repeat(20)
            );
            let cid = single_pb.intern_chunk(chunk.as_bytes()).unwrap();
            single_pb.mark_boundary_chunks(&[cid]);
        }
        let mut single_bytes = Vec::new();
        let single_stats = single_pb.finish(&mut single_bytes).unwrap();
        assert_eq!(single_stats.edge_table_bytes, 0);

        let single_reader = ChunkPackReader::open_with_tail_hint(
            Arc::new(SliceReader::new(single_bytes)),
            Some(256),
        )
        .unwrap();
        assert_eq!(single_reader.postscript().edge_table_len, 0);
        assert_eq!(single_reader.postscript().edge_table_off, 0);
        let flat_empty = single_reader.read_edge_table_flat().unwrap();
        assert!(flat_empty.is_empty());
        assert_eq!(flat_empty.len(), 0);
        assert!(flat_empty.head(0).is_empty());
        assert!(flat_empty.tail(0).is_empty());
        assert!(Arc::ptr_eq(
            &flat_empty,
            &single_reader.read_edge_table_flat().unwrap()
        ));
        assert_eq!(
            single_reader.read_edge_table().unwrap().len(),
            single_stats.chunk_count as usize
        );
        let bloom_may_match = |b: &TrigramBloom, needle: &[u8]| -> bool {
            let mut hashes = Vec::new();
            crate::simd::trigram::extract_trigram_hashes(needle, false, &mut hashes);
            b.may_contain_hashes(&hashes)
        };
        if let Some((tail_b, head_b)) = single_reader.read_edge_trigram_blooms().unwrap() {
            assert!(tail_b.as_bytes().iter().all(|&b| b == 0));
            assert!(head_b.as_bytes().iter().all(|&b| b == 0));
            assert!(!bloom_may_match(&tail_b, b"single_chunk"));
            assert!(!bloom_may_match(&head_b, b"single_chunk"));
        }

        // 2. Mixed single-chunk + multi-chunk pack -> non-boundary edges zeroed, boundary preserved,
        //    and edge trigram blooms exclude non-boundary-only trigrams.
        let mut mixed_pb = ChunkPackBuilder::new([0x52u8; 16], opts);
        mixed_pb.enable_boundary_tracking();
        let mut non_boundary_cids = Vec::new();
        let words = [
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
            "juliet", "kilo", "lima", "mike", "november", "oscar", "papa",
        ];
        for i in 0..80u32 {
            let mut body = String::with_capacity(420);
            for w in 0..50usize {
                body.push_str(words[(i as usize + w * 3) % words.len()]);
                body.push(' ');
            }
            let chunk = format!("NONBND_{i:04}_{body}_ZQX");
            let cid = mixed_pb.intern_chunk(chunk.as_bytes()).unwrap();
            non_boundary_cids.push(cid);
        }
        let b_left = format!("{}BND_TAIL_EDGE", "left_pad_".repeat(20));
        let b_right = format!("BND_HEAD_EDGE{}", "right_pad_".repeat(20));
        let cid_l = mixed_pb.intern_chunk(b_left.as_bytes()).unwrap();
        let cid_r = mixed_pb.intern_chunk(b_right.as_bytes()).unwrap();
        mixed_pb.mark_boundary_chunks(&[cid_l, cid_r]);

        let mut mixed_bytes = Vec::new();
        let mixed_stats = mixed_pb.finish(&mut mixed_bytes).unwrap();
        assert!(mixed_stats.edge_table_bytes > 0);

        let mixed_reader = ChunkPackReader::open(Arc::new(SliceReader::new(mixed_bytes))).unwrap();
        let flat_mixed = mixed_reader.read_edge_table_flat().unwrap();
        assert_eq!(flat_mixed.len(), mixed_stats.chunk_count as usize);
        for &cid in &non_boundary_cids {
            assert!(flat_mixed.head(cid).is_empty());
            assert!(flat_mixed.tail(cid).is_empty());
        }
        assert!(flat_mixed.head(cid_l).is_empty());
        assert_eq!(
            flat_mixed.tail(cid_l),
            &b_left.as_bytes()[b_left.len() - EDGE_LEN..]
        );
        assert_eq!(flat_mixed.head(cid_r), &b_right.as_bytes()[..EDGE_LEN]);
        assert!(flat_mixed.tail(cid_r).is_empty());

        let (tail_b, head_b) = mixed_reader.read_edge_trigram_blooms().unwrap().unwrap();
        assert!(!bloom_may_match(&head_b, b"NONBND"));
        assert!(!bloom_may_match(&tail_b, b"ZQX"));
        assert!(bloom_may_match(&tail_b, b"BND_TAIL_EDGE"));
        assert!(bloom_may_match(&head_b, b"BND_HEAD_EDGE"));
    }

    #[test]
    fn decompress_fetched_frame_groups_and_scan_fetched_frames_validate_counts() {
        let opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 1,
            target_frame_raw_bytes: 4 * 1024,
            ..PackWriteOptions::default()
        };
        let mut pb = ChunkPackBuilder::new([0x5Au8; 16], opts);
        let chunks: Vec<Vec<u8>> = (0..48u32)
            .map(|i| format!("fetched_chunk_{i:03}_{}", "frame_payload_".repeat(40)).into_bytes())
            .collect();
        for chunk in &chunks {
            pb.intern_chunk(chunk).unwrap();
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();

        let wanted: Vec<u32> = vec![0, 1, 5, 9, 17, 23, 40];
        let reference = reader.read_chunks(&wanted).unwrap();
        let as_bytes = reader.read_chunks_as_bytes(&wanted).unwrap();
        assert_eq!(as_bytes.len(), wanted.len());
        for &cid in &wanted {
            assert_eq!(reference[&cid], chunks[cid as usize]);
            assert_eq!(as_bytes[&cid].as_ref(), reference[&cid].as_slice());
        }
        assert!(reader.read_chunks_as_bytes(&[]).unwrap().is_empty());

        // Fetch by hand, then decompress and scan the fetched frames with the pure helpers.
        let (frame_groups, ranges, dict, has_trailing_dict) =
            reader.prepare_frame_chunk_groups(&wanted).unwrap();
        let (fetched, dict) = reader
            .fetch_frames_and_dict(
                &ranges,
                frame_groups.len(),
                dict,
                has_trailing_dict,
                PackCoalesceMode::Scan,
            )
            .unwrap();
        assert!(
            fetched.len() >= 2,
            "the wanted chunks must span several frames"
        );

        let short = fetched[..fetched.len() - 1].to_vec();
        assert!(matches!(
            decompress_fetched_frame_groups_as_bytes_with_toc(
                reader.toc(),
                &frame_groups,
                &short,
                dict.as_deref(),
            ),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(
            decompress_fetched_frame_groups_as_bytes_with_toc(reader.toc(), &[], &[], None)
                .unwrap()
                .is_empty()
        );
        let split = decompress_fetched_frame_groups_as_bytes_with_toc(
            reader.toc(),
            &frame_groups,
            &fetched,
            dict.as_deref(),
        )
        .unwrap();
        assert_eq!(split, as_bytes);

        let scan_split = |groups: Vec<(u32, Vec<u32>)>, frames: Vec<Bytes>, cancel| {
            reader.scan_fetched_frames_parallel_static_cancellable(
                groups,
                frames,
                dict.clone(),
                4,
                cancel,
                || Ok(()),
                |_, fid, decoded, cids| Ok(Some((fid, decoded.len(), cids.to_vec()))),
            )
        };
        assert!(matches!(
            scan_split(frame_groups.clone(), short, None),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(scan_split(Vec::new(), Vec::new(), None).unwrap().is_empty());

        let flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
        flag.cancel();
        let cancel: Arc<dyn CancelFlag> = flag;
        assert!(matches!(
            scan_split(frame_groups.clone(), fetched.clone(), Some(&cancel)),
            Err(FormatError::Cancelled)
        ));

        let via_scan = reader
            .scan_frames_parallel_static_cancellable(
                &wanted,
                1,
                None,
                || Ok(()),
                |_, fid, decoded, cids| Ok(Some((fid, decoded.len(), cids.to_vec()))),
            )
            .unwrap();
        let via_fetched = scan_split(frame_groups, fetched, None).unwrap();
        assert_eq!(via_fetched, via_scan);
    }

    #[test]
    fn emit_hash_table_false_omits_hash_table_and_rejects_corrupt_nonzero_offset() {
        let pack_id = [0x61u8; 16];
        let base_opts = PackWriteOptions {
            codec: test_codec(),
            emit_hash_table: true,
            ..PackWriteOptions::default()
        };
        let no_hash_opts = PackWriteOptions {
            emit_hash_table: false,
            ..base_opts
        };

        let mut pb_with = ChunkPackBuilder::new(pack_id, base_opts);
        let mut pb_without = ChunkPackBuilder::new(pack_id, no_hash_opts);
        for i in 0..32u32 {
            let chunk = format!("hash_opt_chunk_{i:04}_{}", "data_".repeat(40));
            pb_with.intern_chunk(chunk.as_bytes()).unwrap();
            pb_without.intern_chunk(chunk.as_bytes()).unwrap();
        }
        let mut bytes_with = Vec::new();
        let stats_with = pb_with.finish(&mut bytes_with).unwrap();
        let mut bytes_without = Vec::new();
        let stats_without = pb_without.finish(&mut bytes_without).unwrap();

        assert_eq!(
            stats_with.total_bytes - stats_without.total_bytes,
            u64::from(stats_with.chunk_count) * 16 + 4
        );

        let reader = ChunkPackReader::open_with_tail_hint(
            Arc::new(SliceReader::new(bytes_without.clone())),
            Some(128),
        )
        .unwrap();
        assert_eq!(reader.postscript().hash_table_off, 0);
        assert!(reader.read_hash_table().unwrap().is_empty());

        let got = reader.read_chunks(&[0, 15, 31]).unwrap();
        assert_eq!(got.len(), 3);

        // Corrupt non-zero hash_table_off (< PACK_HEADER_LEN or out of bounds) must still be rejected.
        let mut bad_low = bytes_without.clone();
        let ps_start = bad_low.len() - PACK_POSTSCRIPT_LEN;
        let mut ps = PackPostscript::decode(&bad_low[ps_start..]).unwrap();
        ps.hash_table_off = 8;
        bad_low[ps_start..].copy_from_slice(&ps.encode());
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(bad_low))),
            Err(FormatError::Corrupt { .. })
        ));

        let mut bad_high = bytes_without;
        ps.hash_table_off = bad_high.len() as u64;
        bad_high[ps_start..].copy_from_slice(&ps.encode());
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(bad_high))),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn flat_edge_table_debug_is_private_and_midstream_boundary_tracking_preserves_existing_edges() {
        let mut pb = ChunkPackBuilder::new(
            [0x73u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                enable_trigram_skip: true,
                ..PackWriteOptions::default()
            },
        );
        let pre_chunk = format!("SECRET_PRE_HEAD_{}_SECRET_PRE_TAIL", "payload_".repeat(40));
        let cid0 = pb.intern_chunk(pre_chunk.as_bytes()).unwrap();
        // Enable boundary tracking mid-stream after chunks have already been interned.
        pb.enable_boundary_tracking();
        let post_chunk = format!("POST_ONLY_CHUNK_{}", "data_".repeat(40));
        let cid1 = pb.intern_chunk(post_chunk.as_bytes()).unwrap();

        let mut bytes = Vec::new();
        let stats = pb.finish(&mut bytes).unwrap();
        assert!(stats.edge_table_bytes > 0);

        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(bytes))).unwrap();
        let flat = reader.read_edge_table_flat().unwrap();
        assert_eq!(flat.head(cid0), &pre_chunk.as_bytes()[..EDGE_LEN]);
        assert_eq!(
            flat.tail(cid0),
            &pre_chunk.as_bytes()[pre_chunk.len() - EDGE_LEN..]
        );
        assert!(flat.head(cid1).is_empty());
        assert!(flat.tail(cid1).is_empty());
        assert!(flat.head(u32::MAX).is_empty());
        assert!(flat.tail(u32::MAX).is_empty());

        let dbg = format!("{flat:?}");
        assert!(dbg.contains("chunk_count"));
        assert!(dbg.contains("head_bytes"));
        assert!(dbg.contains("tail_bytes"));
        assert!(!dbg.contains("SECRET_PRE_HEAD"));
        assert!(!dbg.contains("SECRET_PRE_TAIL"));
    }

    #[test]
    fn m10_empty_chunk_alone_and_followed_by_append_raw_frame_roundtrips() {
        // 1. intern_chunk(b"") alone.
        let mut pb = ChunkPackBuilder::new(
            [0x10u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                enable_trigram_skip: false,
                ..PackWriteOptions::default()
            },
        );
        let cid0 = pb.intern_chunk(b"").unwrap();
        assert_eq!(cid0, 0);
        let mut pack_bytes = Vec::new();
        let stats = pb.finish(&mut pack_bytes).unwrap();
        assert_eq!(stats.chunk_count, 1);
        assert_eq!(stats.frame_count, 1);
        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
        let got = reader.read_chunks(&[cid0]).unwrap();
        assert_eq!(got[&cid0], Vec::<u8>::new());

        // 2. Build a donor single-chunk pack to supply a raw frame.
        let mut donor = ChunkPackBuilder::new(
            [0x11u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                enable_trigram_skip: false,
                emit_hash_table: true,
                ..PackWriteOptions::default()
            },
        );
        let donor_payload = b"non-empty-raw-frame-payload-bytes".repeat(16);
        let dcid = donor.intern_chunk(&donor_payload).unwrap();
        let mut donor_bytes = Vec::new();
        donor.finish(&mut donor_bytes).unwrap();
        let donor_reader = ChunkPackReader::open(Arc::new(SliceReader::new(donor_bytes))).unwrap();
        let raw_frame = donor_reader.read_frame_raw(0).unwrap();
        let f_entry = donor_reader.toc().frames[0];
        let loc = donor_reader.toc().chunks[dcid as usize];
        let hashes = donor_reader.read_hash_table().unwrap();
        let edges = donor_reader.read_edge_table().unwrap();

        // intern_chunk(b"") followed by append_raw_frame must yield distinct chunk_ids (0 and 1).
        let mut pb2 = ChunkPackBuilder::new(
            [0x12u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                enable_trigram_skip: false,
                emit_hash_table: true,
                ..PackWriteOptions::default()
            },
        );
        let empty_cid = pb2.intern_chunk(b"").unwrap();
        assert_eq!(empty_cid, 0);
        let appended = pb2
            .append_raw_frame(
                &raw_frame,
                f_entry,
                &[(loc.offset_in_frame, loc.raw_len)],
                Some(&[hashes[0]]),
                &[],
                &edges,
            )
            .unwrap();
        assert_eq!(appended, vec![1]);

        let mut bytes2 = Vec::new();
        let stats2 = pb2.finish(&mut bytes2).unwrap();
        assert_eq!(stats2.chunk_count, 2);
        let reader2 = ChunkPackReader::open(Arc::new(SliceReader::new(bytes2))).unwrap();
        let got2 = reader2.read_chunks(&[0, 1]).unwrap();
        assert_eq!(got2[&0], Vec::<u8>::new());
        assert_eq!(got2[&1], donor_payload);
    }

    #[test]
    fn b2_dedup_hit_on_uncommitted_chunk_and_append_raw_frame_empty_edge_guard() {
        let mut pb = ChunkPackBuilder::new(
            [0x22u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                target_frame_raw_bytes: 64 * 1024,
                enable_trigram_skip: false,
                ..PackWriteOptions::default()
            },
        );
        // Dedup hit on uncommitted chunk still in cur_chunks (existing_id >= self.edges.len()).
        let chunk_a = b"uncommitted-chunk-A-payload-content".repeat(8);
        let cid0 = pb.intern_chunk(&chunk_a).unwrap();
        let cid0_dup = pb.intern_chunk(&chunk_a).unwrap();
        assert_eq!(cid0, cid0_dup);

        // Append a raw frame with empty edges for non-empty chunk X; it must NOT poison self.dedup.
        let chunk_x = b"duplicate-chunk-X-for-edge-guard-content".repeat(8);
        let mut donor = ChunkPackBuilder::new(
            [0x23u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                enable_trigram_skip: false,
                emit_hash_table: true,
                ..PackWriteOptions::default()
            },
        );
        donor.append_raw_bypass_with_edge(&chunk_x, false).unwrap();
        let mut donor_bytes = Vec::new();
        donor.finish(&mut donor_bytes).unwrap();
        let dr = ChunkPackReader::open(Arc::new(SliceReader::new(donor_bytes))).unwrap();
        let raw_frame = dr.read_frame_raw(0).unwrap();
        let f_entry = dr.toc().frames[0];
        let loc = dr.toc().chunks[0];
        let hashes = dr.read_hash_table().unwrap();

        let appended = pb
            .append_raw_frame(
                &raw_frame,
                f_entry,
                &[(loc.offset_in_frame, loc.raw_len)],
                Some(&[hashes[0]]),
                &[],
                &[(Vec::new(), Vec::new())],
            )
            .unwrap();
        let x_empty_cid = appended[0];
        let x_interned_cid = pb.intern_chunk(&chunk_x).unwrap();
        assert_ne!(x_empty_cid, x_interned_cid);

        let mut out_bytes = Vec::new();
        pb.finish(&mut out_bytes).unwrap();
        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(out_bytes))).unwrap();
        let edges = reader.read_edge_table().unwrap();
        assert_eq!(edges[x_interned_cid as usize].0, &chunk_x[..EDGE_LEN]);
        assert_eq!(
            edges[x_interned_cid as usize].1,
            &chunk_x[chunk_x.len() - EDGE_LEN..]
        );
    }

    #[test]
    fn b7_pack_read_chunks_rejects_aliased_chunks_before_frame_io() {
        // Build a synthetic .ctpk pack with 1 compressed 4 MiB frame and 65 ChunkLocs aliasing [0..4 MiB] (260 MiB > 256 MiB).
        let pack_id = [0xB7u8; 16];
        let raw_len = 4 * 1024 * 1024usize;
        let frame_raw = vec![b'A'; raw_len];
        let mut framed = Vec::new();
        let info = write_framed_pack_frame(&frame_raw, test_codec(), 0, 3, &mut framed).unwrap();

        let mut buf = Vec::new();
        buf.extend_from_slice(&[0u8; PACK_HEADER_LEN]);
        let frame_off = buf.len() as u64;
        buf.extend_from_slice(&framed);

        let chunk_count = 65u32;
        let f_entry = FrameEntry {
            offset: frame_off,
            stored_len: info.stored_len,
            raw_len: info.raw_len,
            codec: info.codec,
            flags: 0,
            dict_id: 0,
            first_chunk_id: 0,
            chunk_count,
            filter_off: 0,
            filter_len: 0,
            crc32c: info.crc32c,
        };
        let aliased_chunks = vec![
            ChunkLoc {
                frame_id: 0,
                offset_in_frame: 0,
                raw_len: raw_len as u32,
            };
            chunk_count as usize
        ];
        let toc_raw = encode_pack_toc_soa(&[f_entry], &aliased_chunks).unwrap();
        let toc_crc = crc32c::crc32c(&toc_raw);
        let toc_stored_len = (toc_raw.len() + PACK_POSTSCRIPT_LEN) as u32;
        buf.extend_from_slice(&toc_raw);

        let ps = PackPostscript {
            toc_stored_len,
            toc_raw_len: toc_raw.len() as u32,
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            pack_id,
            frame_count: 1,
            chunk_count,
            hash_table_off: 0,
            trigram_off: 0,
            trigram_len: 0,
            edge_table_len: 0,
            edge_table_off: 0,
            dict_off: 0,
            dict_len: 0,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
            posting_len: 0,
            toc_crc32c: toc_crc,
        };
        let header = PackHeader {
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            pack_id,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
            reserved: 0,
        };
        buf[0..PACK_HEADER_LEN].copy_from_slice(&header.encode());
        buf.extend_from_slice(&ps.encode());

        let reader = ChunkPackReader::open(Arc::new(SimulatedS3Reader::from_bytes(
            buf,
            SimulatedS3Config::default(),
        )))
        .unwrap();
        let all_cids: Vec<u32> = (0..chunk_count).collect();
        let err = reader.read_chunks(&all_cids).unwrap_err();
        assert!(matches!(err, FormatError::BoundsExceeded { .. }));
    }

    #[test]
    fn m19_pack_open_rejects_short_fallback_toc_read() {
        let mut pb = ChunkPackBuilder::new(
            [0x19u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                enable_trigram_skip: false,
                compress_toc_lz4: false,
                ..PackWriteOptions::default()
            },
        );
        for i in 0..4u32 {
            pb.intern_chunk(format!("chunk-payload-{i}-data").as_bytes())
                .unwrap();
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        struct TruncatingFallbackReader {
            data: Bytes,
        }
        impl RangeReader for TruncatingFallbackReader {
            fn file_len(&self) -> u64 {
                self.data.len() as u64
            }
            fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
                let s = range.start as usize;
                let e = range.end as usize;
                if e == self.data.len() {
                    Ok(self.data.slice(s..e))
                } else {
                    // Return 1 byte short on the fallback TOC body read.
                    Ok(self.data.slice(s..e.saturating_sub(1)))
                }
            }
        }

        // tail_hint = PACK_POSTSCRIPT_LEN forces fallback TOC body read.
        let r = Arc::new(TruncatingFallbackReader {
            data: Bytes::from(pack_bytes),
        });
        let err =
            ChunkPackReader::open_with_tail_hint(r, Some(PACK_POSTSCRIPT_LEN as u32)).unwrap_err();
        assert!(matches!(
            err,
            FormatError::Corrupt {
                reason: "short read on pack TOC body"
            }
        ));
    }

    #[test]
    fn m2_ts03_and_hash_table_crcs_and_empty_pack_hash_table_off_zero() {
        // 1. Empty pack with emit_hash_table=true must emit hash_table_off == 0.
        let empty_pb = ChunkPackBuilder::new(
            [0x71u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                emit_hash_table: true,
                ..PackWriteOptions::default()
            },
        );
        let mut empty_bytes = Vec::new();
        empty_pb.finish(&mut empty_bytes).unwrap();
        let empty_r = ChunkPackReader::open(Arc::new(SliceReader::new(empty_bytes))).unwrap();
        assert_eq!(empty_r.postscript().chunk_count, 0);
        assert_eq!(empty_r.postscript().hash_table_off, 0);
        assert!(empty_r.read_hash_table().unwrap().is_empty());

        // 2. Non-empty pack with TS03 + ChunkHashTable: single-bit flips trigger ChecksumMismatch.
        let mut pb = ChunkPackBuilder::new(
            [0x72u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                enable_trigram_skip: true,
                emit_hash_table: true,
                ..PackWriteOptions::default()
            },
        );
        for c in 0..180u32 {
            let mut chunk =
                format!("hdr_{c:04}_{:08x}_", c.wrapping_mul(2_654_435_761)).into_bytes();
            for j in 0..32u32 {
                chunk.extend_from_slice(
                    format!("token_{:02}_alpha_beta_gamma_", (c + j) % 25).as_bytes(),
                );
            }
            pb.intern_chunk(&chunk).unwrap();
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        let ok_r = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        let ps = ok_r.postscript();
        assert!(ps.hash_table_off > 0);
        assert!(ps.trigram_len > 0);
        assert_eq!(
            ok_r.read_hash_table().unwrap().len(),
            ps.chunk_count as usize
        );
        assert!(ok_r.read_edge_trigram_blooms().unwrap().is_some());

        // Flip 1 bit in TS03 body -> ChecksumMismatch.
        let mut bad_ts = pack_bytes.clone();
        bad_ts[ps.trigram_off as usize + TS03_HEADER_LEN + 10] ^= 0x01;
        let r_bad_ts = ChunkPackReader::open(Arc::new(SliceReader::new(bad_ts))).unwrap();
        assert!(matches!(
            r_bad_ts.read_pack_trigram_bloom(),
            Err(FormatError::ChecksumMismatch {
                context: "pack trigram section"
            })
        ));

        // Flip 1 bit in ChunkHashTable body -> ChecksumMismatch.
        let mut bad_ht = pack_bytes.clone();
        bad_ht[ps.hash_table_off as usize + 5] ^= 0x01;
        let r_bad_ht = ChunkPackReader::open(Arc::new(SliceReader::new(bad_ht))).unwrap();
        assert!(matches!(
            r_bad_ht.read_hash_table(),
            Err(FormatError::ChecksumMismatch {
                context: "pack hash table"
            })
        ));

        // Flip 1 bit in PF header -> append_raw_frame rejects ChecksumMismatch.
        let fe0 = ok_r.toc().frames[0];
        let mut raw_f0 = ok_r.read_frame_raw(0).unwrap().to_vec();
        let hashes = ok_r.read_hash_table().unwrap();
        let edges = ok_r.read_edge_table().unwrap();
        let frame_chunks: Vec<(u32, u32)> = ok_r.toc().chunks
            [fe0.first_chunk_id as usize..(fe0.first_chunk_id + fe0.chunk_count) as usize]
            .iter()
            .map(|loc| (loc.offset_in_frame, loc.raw_len))
            .collect();
        let frame_hashes =
            &hashes[fe0.first_chunk_id as usize..(fe0.first_chunk_id + fe0.chunk_count) as usize];
        let frame_edges =
            &edges[fe0.first_chunk_id as usize..(fe0.first_chunk_id + fe0.chunk_count) as usize];
        raw_f0[2] = Codec::None as u8;
        let mut fe_mismatched = fe0;
        fe_mismatched.codec = Codec::None;
        let mut dst_pb = ChunkPackBuilder::new([0x73u8; 16], PackWriteOptions::default());
        assert!(matches!(
            dst_pb.append_raw_frame(
                &raw_f0,
                fe_mismatched,
                &frame_chunks,
                Some(frame_hashes),
                &[],
                frame_edges
            ),
            Err(FormatError::ChecksumMismatch { .. })
        ));
    }

    #[test]
    fn upgrade2_adaptive_prose_frame_sizing_1t_eq_4t_and_trigram_pruning() {
        // Generate > 4.5 MiB of unique English-like prose (~1,200 x ~4 KiB chunks from a
        // 1,600-word vocabulary, matching FineWeb's ~3k-5k distinct trigrams per 32 KiB) so
        // 256 KiB initial frames trigger 16 KiB adaptation at 2 MiB with 2-frame (32 KiB) 2 KiB blooms.
        const NUM_CHUNKS: usize = 1_200;
        let alpha = b"abcdefghijklmnoprstuvwy";
        let mut rng_state = 0x1234_5678_9abc_def0u64;
        let mut next_u64 = || {
            rng_state ^= rng_state << 13;
            rng_state ^= rng_state >> 7;
            rng_state ^= rng_state << 17;
            rng_state
        };
        let vocab: Vec<Vec<u8>> = (0..1_600usize)
            .map(|_| {
                let wlen = 5 + (next_u64() as usize % 3);
                (0..wlen)
                    .map(|_| alpha[(next_u64() as usize) % alpha.len()])
                    .collect()
            })
            .collect();

        let mut chunks: Vec<Vec<u8>> = Vec::with_capacity(NUM_CHUNKS);
        for idx in 0..NUM_CHUNKS {
            let mut doc = Vec::with_capacity(4_100);
            doc.extend_from_slice(format!("article_{idx:05}: ").as_bytes());
            while doc.len() < 4_000 {
                doc.extend_from_slice(&vocab[(next_u64() as usize) % vocab.len()]);
                doc.push(b' ');
            }
            if idx == 700 || idx == 1_050 {
                doc.extend_from_slice(b" quantum_flux_calibration_sentinel ");
            }
            chunks.push(doc);
        }

        let build_pack = |threads: usize| -> Vec<u8> {
            let opts = PackWriteOptions {
                codec: test_codec(),
                zstd_level: 1,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: Some(DEFAULT_TARGET_FRAME_RAW_BYTES),
                write_threads: threads,
                ..PackWriteOptions::default()
            };
            let mut pb = ChunkPackBuilder::new([0xA2u8; 16], opts);
            for ch in &chunks {
                pb.intern_chunk(ch).unwrap();
            }
            let mut out = Vec::new();
            pb.finish(&mut out).unwrap();
            out
        };

        let bytes_1t = build_pack(1);
        let bytes_4t = build_pack(4);
        assert_eq!(
            bytes_1t, bytes_4t,
            "1T and 4T adaptive prose packs must be bit-for-bit identical"
        );

        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(bytes_1t))).unwrap();
        let toc = reader.toc();
        assert!(
            toc.frames.len() >= 80,
            "expected adapted 16 KiB frames after 2 MiB, got only {} frames",
            toc.frames.len()
        );
        // First ~8 frames (~2 MiB) stay near 256 KiB; subsequent adapted frames are <= 16 KiB.
        assert!(toc.frames[0].raw_len as usize >= 200 * 1024);
        let adapted_frames = &toc.frames[20..toc.frames.len() - 1];
        assert!(!adapted_frames.is_empty());
        for f in adapted_frames {
            assert!(
                (f.raw_len as usize) <= ADAPTIVE_PROSE_FRAME_RAW_BYTES,
                "adapted frame raw_len {} exceeded 16 KiB",
                f.raw_len
            );
            assert_eq!(f.filter_off, 0);
            assert_eq!(f.filter_len, 0);
        }

        // Non-Miri Zstd adaptive prose automatically trains and uses a Zstd dictionary!
        #[cfg(not(miri))]
        assert_ne!(
            toc.postscript.flags & PACK_FLAG_HAS_DICT,
            0,
            "adaptive prose pack > 4 MiB must automatically train a Zstd dictionary"
        );

        let pack_bloom = reader
            .read_pack_trigram_bloom()
            .unwrap()
            .expect("adaptive prose pack must emit TS03 pack bloom");
        let meta = reader.read_posting_meta().unwrap().expect("PB02 meta");
        assert_eq!(meta.granularity, PackPostingGranularity::Frame);
        assert_eq!(meta.unit_count, toc.frames.len() as u32);
        let needle = b"quantum_flux_calibration_sentinel";
        let absent = b"absent_quartz_zenith_xeno";
        let mut absent_hashes = Vec::new();
        crate::simd::trigram::extract_trigram_hashes(absent, false, &mut absent_hashes);
        assert!(!pack_bloom.may_contain_hashes(&absent_hashes));
        assert!(crate::payload::search::pack_short_circuits_all(&reader, absent, false).unwrap());
        assert!(!crate::payload::search::pack_short_circuits_all(&reader, needle, false).unwrap());

        let hits = crate::payload::search::search_pack_chunks(&reader, needle, false).unwrap();
        assert_eq!(hits, vec![700, 1_050]);
    }

    #[test]
    fn upgrade2_high_dedup_stream_stays_at_512k_frames() {
        let mut unique_chunks: Vec<Vec<u8>> = Vec::with_capacity(700);
        let mut rng_state = 0xfeed_face_cafe_beefu64;
        let alpha = b"abcdefghijklmnopqrstuvwxyz";
        for idx in 0..700usize {
            let mut doc = Vec::with_capacity(4_100);
            doc.extend_from_slice(format!("agent_{idx:04}: ").as_bytes());
            while doc.len() < 4_000 {
                rng_state ^= rng_state << 13;
                rng_state ^= rng_state >> 7;
                rng_state ^= rng_state << 17;
                doc.push(alpha[(rng_state as usize) % alpha.len()]);
            }
            unique_chunks.push(doc);
        }

        let opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 1,
            posting_granularity: PackPostingGranularity::Chunk,
            max_frame_raw_bytes_cap: None,
            ..PackWriteOptions::default()
        };
        let mut pb = ChunkPackBuilder::new([0xA3u8; 16], opts);
        // Emit each unique chunk 3 times -> dedup_hits == 2 * unique -> adapts to 512 KiB frames!
        for ch in &unique_chunks {
            pb.intern_chunk(ch).unwrap();
            pb.intern_chunk(ch).unwrap();
            pb.intern_chunk(ch).unwrap();
        }
        assert_eq!(
            pb.effective_target_frame_raw_bytes,
            512 * 1024,
            "high-dedup stream (2 * dedup_hits >= unique) must adapt to 512 KiB target frame size"
        );
        let mut out = Vec::new();
        pb.finish(&mut out).unwrap();
        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(out))).unwrap();
        // ~2.8 MiB unique chunks (~2 MiB at 256 KiB + ~0.8 MiB at 512 KiB) -> <= 12 frames.
        assert!(
            reader.toc().frames.len() <= 14,
            "expected <= 14 frames after adapting to 512 KiB, got {}",
            reader.toc().frames.len()
        );

        // Also verify low-dedup non-prose structured stream adapts to 128 KiB target frame size.
        let mut pb_low = ChunkPackBuilder::new([0xA5u8; 16], opts);
        let pad = "a".repeat(3_900);
        for idx in 0..700usize {
            let chunk = format!(
                "{{\"kind\":\"event\",\"seq\":{idx:05},\"status\":\"ok\",\"payload\":\"{pad}\"}}"
            );
            pb_low.intern_chunk(chunk.as_bytes()).unwrap();
        }
        assert!(
            !pb_low.adaptive_prose_active,
            "low-entropy structured stream must not trigger adaptive prose mode"
        );
        assert_eq!(
            pb_low.effective_target_frame_raw_bytes,
            128 * 1024,
            "low-dedup non-prose stream must adapt to 128 KiB target frame size"
        );
    }

    #[test]
    fn upgrade2_max_bloom_bytes_writer_guard_prevents_oversized_ts03() {
        let opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 1,
            target_frame_raw_bytes: 8 * 1024,
            enable_trigram_skip: true,
            posting_granularity: PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            ..PackWriteOptions::default()
        };
        let mut pb = ChunkPackBuilder::new([0xA4u8; 16], opts);

        for i in 0..8u32 {
            let chunk = format!("overflow_guard_chunk_{i:02}_").repeat(120);
            pb.intern_chunk(chunk.as_bytes()).unwrap();
        }
        let mut out = Vec::new();
        let stats = pb.finish(&mut out).unwrap();
        assert!(
            (stats.trigram_section_bytes as usize) <= MAX_BLOOM_BYTES,
            "TS03 section {} exceeded MAX_BLOOM_BYTES {}",
            stats.trigram_section_bytes,
            MAX_BLOOM_BYTES
        );
        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(out))).unwrap();
        assert!(reader.read_pack_trigram_bloom().unwrap().is_some());
        assert!(reader.read_posting_meta().unwrap().is_some());
    }

    /// The `pass13a` pack: a posting index, trigram skip section, EB01 and edge table all sit inside the
    /// default tail hint, with boundary tracking so the EB01 section is present.
    pub(crate) fn pass13a_style_pack_bytes() -> Vec<u8> {
        let opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 1,
            target_frame_raw_bytes: 64 * 1024,
            enable_trigram_skip: true,
            posting_granularity: PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            compress_toc_lz4: true,
            write_threads: 1,
            emit_hash_table: true,
        };
        let mut pb = ChunkPackBuilder::new([0xA5u8; 16], opts);
        pb.enable_boundary_tracking();
        let mut cids = Vec::new();
        let words = [
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
            "juliet", "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo",
            "sierra", "tango", "uniform", "victor", "whiskey", "xray", "yankee", "zulu",
        ];
        let mut rng = 0x1234_5678_9abc_def0u64;
        for i in 0..48u32 {
            let mut chunk = format!("doc_{i:04}:");
            for _ in 0..240 {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                chunk.push(' ');
                chunk.push_str(words[((rng >> 56) as usize) % words.len()]);
            }
            cids.push(pb.intern_chunk(chunk.as_bytes()).unwrap());
        }
        pb.mark_boundary_chunks(&cids[0..4]);
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        pack_bytes
    }

    /// A reader over `bytes` with a fresh, empty [`PackToc`] and no inline sections.
    fn fresh_toc_reader(bytes: &[u8]) -> ChunkPackReader {
        let opened = ChunkPackReader::open(Arc::new(SliceReader::new(bytes.to_vec()))).unwrap();
        ChunkPackReader::open_with_toc(
            Arc::new(SliceReader::new(bytes.to_vec())),
            Arc::clone(opened.toc_arc()),
        )
        .unwrap()
    }

    #[test]
    fn plan_pack_coalesced_ranges_matches_pass19_spans() {
        let cap = REMOTE_PACK_COALESCE_MAX_SPAN;
        let mib = 1024 * 1024u64;

        // Case 1: two ranges 16 KiB apart merge (under the unconditional gap); a far range stays alone.
        let r_a = 1_000u64..2_000;
        let r_b = 2_000 + 16 * 1024..2_000 + 16 * 1024 + 1_000;
        let r_c = 10 * mib..10 * mib + 4096;
        let plan = plan_pack_coalesced_ranges(
            &[r_c.clone(), r_a.clone(), r_b.clone()],
            None,
            PackCoalesceMode::Scan,
        )
        .unwrap();
        assert_eq!(plan.spans, vec![r_a.start..r_b.end, r_c]);
        assert_eq!(plan.members, vec![vec![1, 2], vec![0]]);

        // Case 2: ranges totalling more than the span cap split into spans of at most the cap.
        let a = 0..3 * mib;
        let b = 3 * mib..6 * mib;
        let c = 6 * mib..7 * mib;
        let plan = plan_pack_coalesced_ranges(&[a, b, c], None, PackCoalesceMode::Scan).unwrap();
        assert_eq!(plan.spans, vec![0..3 * mib, 3 * mib..7 * mib]);
        assert_eq!(plan.members, vec![vec![0], vec![1, 2]]);
        assert!(plan.spans.iter().all(|s| s.end - s.start <= cap));

        // Case 3: a range larger than the cap followed by a tiny one stays in two spans.
        let huge = 64..(64 + cap + 64 * 1024);
        let tiny = huge.end + 100..huge.end + 200;
        let plan =
            plan_pack_coalesced_ranges(&[tiny.clone(), huge.clone()], None, PackCoalesceMode::Scan)
                .unwrap();
        assert_eq!(plan.spans, vec![huge, tiny]);
        assert_eq!(plan.members, vec![vec![1], vec![0]]);

        // Case 4: a range ending at the retained tail start and one starting in the tail never merge;
        // without a retained tail the same 100-byte gap merges.
        let pre_tail = 1_000u64..2_000;
        let in_tail = 2_100u64..2_200;
        let plan = plan_pack_coalesced_ranges(
            &[pre_tail.clone(), in_tail.clone()],
            Some(2_000),
            PackCoalesceMode::Scan,
        )
        .unwrap();
        assert_eq!(plan.spans, vec![pre_tail.clone(), in_tail.clone()]);
        let plan =
            plan_pack_coalesced_ranges(&[pre_tail.clone(), in_tail], None, PackCoalesceMode::Scan)
                .unwrap();
        assert_eq!(plan.spans, vec![1_000..2_200]);
        assert_eq!(plan.members, vec![vec![0, 1]]);

        // Empty ranges are skipped but keep their input index out of every member list.
        let plan =
            plan_pack_coalesced_ranges(&[5..5, pre_tail.clone()], None, PackCoalesceMode::Scan)
                .unwrap();
        assert_eq!(plan.spans, vec![pre_tail]);
        assert_eq!(plan.members, vec![vec![1]]);

        // Unpacking fetched spans returns each input range in input order, equal to a direct slice.
        let buf: Vec<u8> = (0..400_000u32).map(|i| (i % 251) as u8).collect();
        let ranges = [0u64..100, 300_000..300_100, 50..50, 150..200];
        let plan = plan_pack_coalesced_ranges(&ranges, None, PackCoalesceMode::Scan).unwrap();
        assert_eq!(plan.spans, vec![0..200, 300_000..300_100]);
        let fetched: Vec<Bytes> = plan
            .spans
            .iter()
            .map(|s| Bytes::copy_from_slice(&buf[s.start as usize..s.end as usize]))
            .collect();
        let out = unpack_pack_coalesced_ranges(&ranges, &plan, fetched).unwrap();
        assert_eq!(out.len(), ranges.len());
        for (r, got) in ranges.iter().zip(&out) {
            assert_eq!(&got[..], &buf[r.start as usize..r.end as usize]);
        }
        assert!(out[2].is_empty());

        // Errors: inverted range, one span short, a short span buffer, and empty-only input.
        let inverted = Range {
            start: 5u64,
            end: 4u64,
        };
        assert!(matches!(
            plan_pack_coalesced_ranges(
                std::slice::from_ref(&inverted),
                None,
                PackCoalesceMode::Scan,
            ),
            Err(FormatError::Corrupt {
                reason: "inverted pack read range"
            })
        ));
        assert!(matches!(
            unpack_pack_coalesced_ranges(&ranges, &plan, vec![Bytes::new()]),
            Err(FormatError::Corrupt {
                reason: "read_ranges returned wrong coalesced span count"
            })
        ));
        let short = vec![
            Bytes::copy_from_slice(&buf[0..199]),
            Bytes::copy_from_slice(&buf[300_000..300_100]),
        ];
        assert!(matches!(
            unpack_pack_coalesced_ranges(&ranges, &plan, short),
            Err(FormatError::Corrupt {
                reason: "short read on coalesced pack frame span"
            })
        ));
        let empty_only =
            plan_pack_coalesced_ranges(&[3..3, 7..7], None, PackCoalesceMode::Scan).unwrap();
        assert!(empty_only.spans.is_empty());
        let out = unpack_pack_coalesced_ranges(&[3..3, 7..7], &empty_only, vec![]).unwrap();
        assert_eq!(out, vec![Bytes::new(), Bytes::new()]);

        // Corrupt plans: span and member counts differ, and a member index past `ranges`.
        let refetch = || -> Vec<Bytes> {
            plan.spans
                .iter()
                .map(|s| Bytes::copy_from_slice(&buf[s.start as usize..s.end as usize]))
                .collect()
        };
        let no_members = PackCoalescedPlan {
            spans: plan.spans.clone(),
            members: Vec::new(),
        };
        assert!(matches!(
            unpack_pack_coalesced_ranges(&ranges, &no_members, refetch()),
            Err(FormatError::Corrupt {
                reason: "coalesced pack plan span and member counts differ"
            })
        ));
        let bad_member = PackCoalescedPlan {
            spans: plan.spans.clone(),
            members: vec![vec![0, 99], vec![1]],
        };
        assert!(matches!(
            unpack_pack_coalesced_ranges(&ranges, &bad_member, refetch()),
            Err(FormatError::Corrupt {
                reason: "coalesced pack member index out of range"
            })
        ));
    }

    #[test]
    fn plan_pack_coalesced_ranges_point_vs_scan_gap() {
        let kib = 1024u64;
        // Two 100 KiB frames separated by a 96 KiB gap: <= 192 KiB Scan (and 96K <= 200K useful),
        // but > 64 KiB Point.
        let r0 = 0..(100 * kib);
        let r1 = (196 * kib)..(296 * kib);
        let point_plan =
            plan_pack_coalesced_ranges(&[r0.clone(), r1.clone()], None, PackCoalesceMode::Point)
                .unwrap();
        assert_eq!(point_plan.spans, vec![r0.clone(), r1.clone()]);
        let scan_plan =
            plan_pack_coalesced_ranges(&[r0.clone(), r1.clone()], None, PackCoalesceMode::Scan)
                .unwrap();
        assert_eq!(scan_plan.spans, vec![r0.start..r1.end]);

        // Two 100 KiB frames separated by a 48 KiB gap (<= 64 KiB Point, 48K <= 200K useful):
        // both Point and Scan merge into 1 span.
        let r2 = (148 * kib)..(248 * kib);
        let point_merged =
            plan_pack_coalesced_ranges(&[r0.clone(), r2.clone()], None, PackCoalesceMode::Point)
                .unwrap();
        assert_eq!(point_merged.spans, vec![r0.start..r2.end]);
        let scan_merged =
            plan_pack_coalesced_ranges(&[r0.clone(), r2.clone()], None, PackCoalesceMode::Scan)
                .unwrap();
        assert_eq!(scan_merged.spans, vec![r0.start..r2.end]);
    }

    #[test]
    fn plan_pack_coalesced_ranges_point_respects_waste_ratio() {
        let kib = 1024u64;
        // Two 8 KiB frames separated by a 48 KiB gap (> 32 KiB unconditional, 48K > 16K useful):
        // Point must refuse to merge (2 spans).
        let r0 = 0..(8 * kib);
        let r1 = (56 * kib)..(64 * kib);
        let plan =
            plan_pack_coalesced_ranges(&[r0.clone(), r1.clone()], None, PackCoalesceMode::Point)
                .unwrap();
        assert_eq!(plan.spans, vec![r0, r1]);
    }

    #[test]
    fn pack_range_planners_skip_inline_cached_and_empty_sections() {
        let bytes = pass13a_style_pack_bytes();
        let a = ChunkPackReader::open(Arc::new(SliceReader::new(bytes.clone()))).unwrap();
        let toc = Arc::clone(a.toc_arc());
        let ps = *a.postscript();
        let posting_off = ps.trigram_off - u64::from(ps.posting_len);

        // Step 1–2: reader B shares A's caches and has no inline slices, so every section is planned.
        let b = ChunkPackReader::open_with_toc(
            Arc::new(SliceReader::new(bytes.clone())),
            Arc::clone(&toc),
        )
        .unwrap();
        assert!(b.inline_trigram.is_none());
        assert!(b.inline_edge_table.is_none());
        assert_eq!(
            b.plan_trigram_range().unwrap(),
            Some(ps.trigram_off..ps.trigram_off + u64::from(ps.trigram_len))
        );
        assert_eq!(
            b.plan_edge_table_range().unwrap(),
            Some(ps.edge_table_off..ps.edge_table_off + u64::from(ps.edge_table_len))
        );

        // Step 3: the planned PB02 and EB01 tail ranges match the bucket offsets.
        let ts = b.trigram_section_cached().unwrap();
        let posting = ts.posting_meta.as_ref().unwrap();
        let bucket_bounds =
            |offs: &[u32], bid: u16| (offs[usize::from(bid)], offs[usize::from(bid) + 1]);
        let bid = (0..posting.num_buckets)
            .find(|&i| {
                let (s, e) = bucket_bounds(&posting.bucket_offsets, i);
                s != e
            })
            .unwrap();
        let (s, e) = bucket_bounds(&posting.bucket_offsets, bid);
        let plan = b.plan_posting_bucket_ranges(ts, &[bid]).unwrap();
        assert_eq!(
            plan.missing[0].range,
            posting_off + u64::from(s)..posting_off + u64::from(e)
        );
        let ep = ts.edge_posting.as_ref().unwrap();
        let tbid = (0..ep.tail_meta.num_buckets)
            .find(|&i| {
                let (s, e) = bucket_bounds(&ep.tail_meta.bucket_offsets, i);
                s != e
            })
            .unwrap();
        let (s, e) = bucket_bounds(&ep.tail_meta.bucket_offsets, tbid);
        let eplan = b.plan_edge_posting_bucket_ranges(ts, &[tbid], &[]).unwrap();
        assert_eq!(
            eplan.missing[0].range,
            posting_off + u64::from(ep.tail_base_rel + s)
                ..posting_off + u64::from(ep.tail_base_rel + e)
        );

        // Step 4: once loaded, both sections are cached and nothing is planned any more.
        b.load_posting_buckets(&[bid]).unwrap();
        b.read_edge_table_flat().unwrap();
        assert_eq!(b.plan_trigram_range().unwrap(), None);
        assert_eq!(b.plan_edge_table_range().unwrap(), None);
        assert!(
            b.plan_posting_bucket_ranges(ts, &[bid])
                .unwrap()
                .missing
                .is_empty()
        );

        // Step 5: a reader with inline sections plans nothing and reads nothing more.
        let s3 = Arc::new(SimulatedS3Reader::from_bytes(
            bytes,
            SimulatedS3Config {
                cache_capacity_blocks: 0,
                ..SimulatedS3Config::default()
            },
        ));
        let c = ChunkPackReader::open(s3.clone()).unwrap();
        assert_eq!(c.plan_trigram_range().unwrap(), None);
        assert_eq!(c.plan_edge_table_range().unwrap(), None);
        c.load_posting_buckets(&[bid]).unwrap();
        c.read_edge_table_flat().unwrap();
        assert_eq!(s3.counters().gets, 1);

        // Step 6: a pack without a trigram section installs an empty section and reads nothing.
        let no_skip = {
            let mut pb = ChunkPackBuilder::new(
                [0x6Bu8; 16],
                PackWriteOptions {
                    codec: Codec::None,
                    enable_trigram_skip: false,
                    ..PackWriteOptions::default()
                },
            );
            pb.intern_chunk(b"no trigram skip section sentinel payload")
                .unwrap();
            let mut out = Vec::new();
            pb.finish(&mut out).unwrap();
            out
        };
        let d = fresh_toc_reader(&no_skip);
        assert_eq!(d.postscript().trigram_len, 0);
        assert_eq!(d.plan_trigram_range().unwrap(), None);
        let guard = d.toc_arc().trigram_init.lock().unwrap();
        let section = d.install_trigram_section_locked(&guard, None).unwrap();
        assert!(section.edge_blooms.is_none());
        assert!(section.pack_bloom.is_none());
        assert!(section.posting_meta.is_none());
        assert!(section.edge_posting.is_none());
        assert!(section.unindexed_frames.is_empty());
    }

    #[test]
    fn pack_installers_reject_wrong_counts_and_short_buffers() {
        let bytes = pass13a_style_pack_bytes();
        let b = fresh_toc_reader(&bytes);
        let ts = b.trigram_section_cached().unwrap();
        let posting = ts.posting_meta.as_ref().unwrap();
        let bid = (0..posting.num_buckets)
            .find(|&i| {
                posting.bucket_offsets[usize::from(i)] != posting.bucket_offsets[usize::from(i) + 1]
            })
            .unwrap();
        let ep = ts.edge_posting.as_ref().unwrap();
        let tbid = (0..ep.tail_meta.num_buckets)
            .find(|&i| {
                ep.tail_meta.bucket_offsets[usize::from(i)]
                    != ep.tail_meta.bucket_offsets[usize::from(i) + 1]
            })
            .unwrap();

        // PB02: a missing buffer count, then a buffer one byte short of the planned range.
        let pb_range = b.plan_posting_bucket_ranges(ts, &[bid]).unwrap().missing[0]
            .range
            .clone();
        let pb_len = (pb_range.end - pb_range.start) as usize;
        assert!(matches!(
            b.install_posting_buckets(b.plan_posting_bucket_ranges(ts, &[bid]).unwrap(), vec![]),
            Err(FormatError::Corrupt {
                reason: "posting bucket fetch count mismatch"
            })
        ));
        assert!(matches!(
            b.install_posting_buckets(
                b.plan_posting_bucket_ranges(ts, &[bid]).unwrap(),
                vec![Bytes::from(vec![0u8; pb_len - 1])]
            ),
            Err(FormatError::Corrupt {
                reason: "short read on pb02 posting bucket"
            })
        ));

        // EB01 tail: the same two checks.
        let eb_range = b
            .plan_edge_posting_bucket_ranges(ts, &[tbid], &[])
            .unwrap()
            .missing[0]
            .range
            .clone();
        let eb_len = (eb_range.end - eb_range.start) as usize;
        assert!(matches!(
            b.install_edge_posting_buckets(
                b.plan_edge_posting_bucket_ranges(ts, &[tbid], &[]).unwrap(),
                vec![]
            ),
            Err(FormatError::Corrupt {
                reason: "read_ranges returned wrong EB01 posting bucket count"
            })
        ));
        assert!(matches!(
            b.install_edge_posting_buckets(
                b.plan_edge_posting_bucket_ranges(ts, &[tbid], &[]).unwrap(),
                vec![Bytes::from(vec![0u8; eb_len - 1])]
            ),
            Err(FormatError::Corrupt {
                reason: "short read on EB01 posting bucket"
            })
        ));

        // Uncached, non-inline sections with no fetched bytes cannot be installed.
        let trigram_only = fresh_toc_reader(&bytes);
        let guard = trigram_only.toc_arc().trigram_init.lock().unwrap();
        assert!(matches!(
            trigram_only.install_trigram_section_locked(&guard, None),
            Err(FormatError::Corrupt {
                reason: "pack trigram section not fetched"
            })
        ));
        drop(guard);
        let edge_only = fresh_toc_reader(&bytes);
        let guard = edge_only.toc_arc().edge_table_init.lock().unwrap();
        assert!(matches!(
            edge_only.install_edge_table_locked(&guard, None),
            Err(FormatError::Corrupt {
                reason: "pack edge table not fetched"
            })
        ));
    }

    #[test]
    fn pass13a_inline_trigram_and_edge_table_slicing_zero_extra_reads() {
        // Build a pack with PostingIndex, TrigramSkipSection, and EdgeTable sitting right before the TOC
        // inside the default 256 KiB tail prefetch window.
        let opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 1,
            target_frame_raw_bytes: 64 * 1024,
            enable_trigram_skip: true,
            posting_granularity: PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            compress_toc_lz4: true,
            write_threads: 1,
            emit_hash_table: true,
        };
        let mut pb = ChunkPackBuilder::new([0xA5u8; 16], opts);
        pb.enable_boundary_tracking();
        let mut cids = Vec::new();
        let words = [
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
            "juliet", "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo",
            "sierra", "tango", "uniform", "victor", "whiskey", "xray", "yankee", "zulu",
        ];
        let mut rng = 0x1234_5678_9abc_def0u64;
        for i in 0..48u32 {
            let mut chunk = format!("doc_{i:04}:");
            for _ in 0..240 {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                chunk.push(' ');
                chunk.push_str(words[((rng >> 56) as usize) % words.len()]);
            }
            cids.push(pb.intern_chunk(chunk.as_bytes()).unwrap());
        }
        pb.mark_boundary_chunks(&cids[0..4]);

        let mut pack_bytes = Vec::new();
        let stats = pb.finish(&mut pack_bytes).unwrap();
        assert!(stats.trigram_section_bytes > 0);
        assert!(stats.edge_table_bytes > 0);
        assert!(
            (stats.trigram_section_bytes + stats.edge_table_bytes + stats.toc_stored_bytes)
                < PACK_DEFAULT_TAIL_HINT,
            "pack trailers must fit inside 256 KiB default tail hint"
        );

        // Disable S3 block cache so any extra read_range would immediately show up in waves & gets.
        let s3 = Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes.clone(),
            SimulatedS3Config {
                cache_capacity_blocks: 0,
                ..SimulatedS3Config::default()
            },
        ));
        let reader = ChunkPackReader::open(s3.clone()).unwrap();
        assert_eq!(s3.counters().waves, 1);
        assert_eq!(s3.counters().gets, 1);
        assert!(reader.inline_trigram.is_some());
        assert!(reader.inline_edge_table.is_some());

        // Reading trigram blooms AND edge table must issue 0 extra range reads!
        assert!(reader.read_pack_trigram_bloom().unwrap().is_some());
        let meta = reader.read_posting_meta().unwrap().unwrap();
        assert_eq!(meta.unit_count, reader.toc().frames.len() as u32);
        let edge_blooms = reader.read_edge_trigram_blooms().unwrap();
        assert!(edge_blooms.is_some());
        let edges = reader.read_edge_table_flat().unwrap();
        assert_eq!(edges.len(), cids.len());
        assert_eq!(
            s3.counters().waves,
            1,
            "inline trigram + edge table must incur 0 extra waves"
        );
        assert_eq!(
            s3.counters().gets,
            1,
            "inline trigram + edge table must incur 0 extra GETs"
        );

        // Custom small tail hint must still work identically by fetching on demand.
        let s3_small = Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes,
            SimulatedS3Config {
                cache_capacity_blocks: 0,
                ..SimulatedS3Config::default()
            },
        ));
        let cold = ChunkPackReader::open_with_tail_hint(s3_small, Some(256)).unwrap();
        assert!(cold.read_pack_trigram_bloom().unwrap().is_some());
        assert_eq!(
            cold.read_posting_meta().unwrap().unwrap().unit_count,
            meta.unit_count
        );
        assert_eq!(cold.read_edge_table_flat().unwrap().len(), edges.len());
    }

    #[cfg(not(miri))]
    #[test]
    fn pass14c_cold_zstd_dict_and_frames_coalesced_into_single_wave() {
        let mut pb = ChunkPackBuilder::new_with_dict(
            [0xC4u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: 128 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: true,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        let mut expected = Vec::new();
        let mut cids = Vec::new();
        for i in 0..1_200u32 {
            let chunk = format!(
                "{{\"role\":\"assistant\",\"model\":\"claude-3-7-sonnet\",\"span\":\"{i:06}\",\"payload\":\"alpha beta gamma delta epsilon {}\"}}",
                "structured_observability_json_segment_".repeat(52)
            )
            .into_bytes();
            let cid = pb.intern_chunk(&chunk).unwrap();
            cids.push(cid);
            expected.push(chunk);
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let probe_reader =
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        assert_ne!(probe_reader.postscript().flags & PACK_FLAG_HAS_DICT, 0);
        assert!(probe_reader.postscript().dict_len > 0);
        assert!(
            probe_reader
                .toc()
                .frames
                .iter()
                .any(|f| (f.flags & PACK_FRAME_FLAG_USES_DICT) != 0),
            "expected at least one Zstd dict-compressed frame"
        );

        let dict_cids: Vec<u32> = probe_reader
            .toc()
            .frames
            .iter()
            .filter(|f| (f.flags & PACK_FRAME_FLAG_USES_DICT) != 0)
            .take(3)
            .map(|f| f.first_chunk_id)
            .collect();
        assert!(!dict_cids.is_empty());

        let open_cold = || {
            let s3 = Arc::new(SimulatedS3Reader::from_bytes(
                pack_bytes.clone(),
                SimulatedS3Config {
                    cache_capacity_blocks: 0,
                    ..SimulatedS3Config::default()
                },
            ));
            // Small tail hint forces Zstd dict to sit OUTSIDE the inline tail window.
            let reader = ChunkPackReader::open_with_tail_hint(s3.clone(), Some(256)).unwrap();
            assert!(
                reader.inline_dict_framed.is_none(),
                "Zstd dict must NOT be inline under 256 B tail hint"
            );
            assert!(reader.toc().dict_cache.get().is_none());
            (s3, reader)
        };

        // 1. scan_chunks_in_frames: 1 wave for cold dict + data frames.
        {
            let (s3, reader) = open_cold();
            let waves_before = s3.counters().waves;
            let mut got = HashMap::new();
            reader
                .scan_chunks_in_frames(&dict_cids, |cid, slice| {
                    got.insert(cid, slice.to_vec());
                })
                .unwrap();
            assert_eq!(
                s3.counters().waves - waves_before,
                1,
                "cold scan_chunks_in_frames must fetch Zstd dict + frames in 1 wave"
            );
            assert!(reader.toc().dict_cache.get().is_some());
            for &cid in &dict_cids {
                assert_eq!(got.get(&cid).unwrap(), &expected[cid as usize]);
            }
        }

        // 2. scan_chunks_in_frames_parallel: 1 wave for cold dict + data frames.
        {
            let (s3, reader) = open_cold();
            let waves_before = s3.counters().waves;
            let items = reader
                .scan_chunks_in_frames_parallel(
                    &dict_cids,
                    2,
                    || Ok(()),
                    |_, cid, slice| Some((cid, slice.to_vec())),
                )
                .unwrap();
            assert_eq!(
                s3.counters().waves - waves_before,
                1,
                "cold scan_chunks_in_frames_parallel must fetch Zstd dict + frames in 1 wave"
            );
            assert!(reader.toc().dict_cache.get().is_some());
            let got: HashMap<u32, Vec<u8>> = items.into_iter().collect();
            for &cid in &dict_cids {
                assert_eq!(got.get(&cid).unwrap(), &expected[cid as usize]);
            }
        }

        // 3. scan_frames_parallel: 1 wave for cold dict + data frames.
        {
            let (s3, reader) = open_cold();
            let waves_before = s3.counters().waves;
            let per_frame = reader
                .scan_frames_parallel(
                    &dict_cids,
                    2,
                    || Ok(()),
                    |_, _fid, decoded, frame_cids| {
                        let mut out = Vec::with_capacity(frame_cids.len());
                        for &cid in frame_cids {
                            let loc = &reader.toc().chunks[cid as usize];
                            let s = loc.offset_in_frame as usize;
                            let e = s + loc.raw_len as usize;
                            out.push((cid, decoded[s..e].to_vec()));
                        }
                        Ok(Some(out))
                    },
                )
                .unwrap();
            assert_eq!(
                s3.counters().waves - waves_before,
                1,
                "cold scan_frames_parallel must fetch Zstd dict + frames in 1 wave"
            );
            assert!(reader.toc().dict_cache.get().is_some());
            let got: HashMap<u32, Vec<u8>> = per_frame.into_iter().flatten().collect();
            for &cid in &dict_cids {
                assert_eq!(got.get(&cid).unwrap(), &expected[cid as usize]);
            }
        }

        // 4. read_chunks: 1 wave for cold dict + data frames.
        {
            let (s3, reader) = open_cold();
            let waves_before = s3.counters().waves;
            let got = reader.read_chunks(&dict_cids).unwrap();
            assert_eq!(
                s3.counters().waves - waves_before,
                1,
                "cold read_chunks must fetch Zstd dict + frames in 1 wave"
            );
            assert!(reader.toc().dict_cache.get().is_some());
            for &cid in &dict_cids {
                assert_eq!(got.get(&cid).unwrap(), &expected[cid as usize]);
            }
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn pass19_remote_frame_coalescing_gap_cap_tail_boundary_dict_short_read_and_local_passthrough()
    {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct RecordingPackReader {
            data: Bytes,
            remote: bool,
            short_next: AtomicBool,
            calls: Mutex<Vec<Vec<Range<u64>>>>,
        }
        impl RecordingPackReader {
            fn new(data: Vec<u8>, remote: bool) -> Self {
                Self {
                    data: Bytes::from(data),
                    remote,
                    short_next: AtomicBool::new(false),
                    calls: Mutex::new(Vec::new()),
                }
            }
            fn take_calls(&self) -> Vec<Vec<Range<u64>>> {
                std::mem::take(&mut *self.calls.lock().unwrap())
            }
        }
        impl RangeReader for RecordingPackReader {
            fn file_len(&self) -> u64 {
                self.data.len() as u64
            }
            fn is_remote(&self) -> bool {
                self.remote
            }
            fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
                self.calls.lock().unwrap().push(vec![range.clone()]);
                Ok(self.data.slice(range.start as usize..range.end as usize))
            }
            fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
                self.calls.lock().unwrap().push(ranges.to_vec());
                let short = self.short_next.swap(false, Ordering::SeqCst);
                Ok(ranges
                    .iter()
                    .enumerate()
                    .map(|(i, r)| {
                        let end = if short && i == 0 && r.end > r.start {
                            r.end - 1
                        } else {
                            r.end
                        };
                        self.data.slice(r.start as usize..end as usize)
                    })
                    .collect())
            }
        }

        // Build a ~5.2 MiB uncompressed `.ctpk` so we can exercise exact 192 KiB gap, 4 MiB cap,
        // > 4 MiB single frame, tail-boundary guard, short-read error, and non-remote passthrough.
        let mut pb = ChunkPackBuilder::new(
            [0x19u8; 16],
            PackWriteOptions {
                codec: Codec::None,
                zstd_level: 1,
                target_frame_raw_bytes: 256 * 1024,
                enable_trigram_skip: false,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: false,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        for i in 0..21u32 {
            let mut chunk = vec![((i * 37) & 0xFF) as u8; 256 * 1024];
            chunk[0..4].copy_from_slice(&i.to_le_bytes());
            pb.intern_chunk(&chunk).unwrap();
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        assert!(pack_bytes.len() > 5 * 1024 * 1024);

        // Open remote with 256 KiB tail hint so `retained_tail_start = Some(file_len - 256 KiB)`.
        let rec_remote = Arc::new(RecordingPackReader::new(pack_bytes.clone(), true));
        let remote_pack =
            ChunkPackReader::open_with_tail_hint(rec_remote.clone(), Some(256 * 1024)).unwrap();
        let tail_start = remote_pack
            .retained_tail_start()
            .expect("remote pack must retain tail_start");
        rec_remote.take_calls();

        // 1. Gap <= 32 KiB merges unconditionally; gap in (32 KiB..=192 KiB] merges iff
        //    `new_wasted <= new_useful`; gap > 192 KiB splits.
        let gap = REMOTE_PACK_SCAN_COALESCE_MAX_GAP;
        let r_a = 1_000..101_000u64; // 100 KiB useful
        let r_b = (r_a.end + gap)..(r_a.end + gap + 100_000); // exact 192 KiB gap, 200 KiB useful -> merges with r_a!
        let r_c = (r_b.end + gap + 1)..(r_b.end + gap + 1 + 100_000); // 192 KiB + 1 -> splits
        let out = remote_pack
            .read_ranges_remote_coalesced(
                &[r_c.clone(), r_a.clone(), r_b.clone()],
                PackCoalesceMode::Scan,
            )
            .unwrap();
        assert_eq!(
            out[0].as_ref(),
            &pack_bytes[r_c.start as usize..r_c.end as usize]
        );
        assert_eq!(
            out[1].as_ref(),
            &pack_bytes[r_a.start as usize..r_a.end as usize]
        );
        assert_eq!(
            out[2].as_ref(),
            &pack_bytes[r_b.start as usize..r_b.end as usize]
        );
        assert_eq!(
            rec_remote.take_calls(),
            vec![vec![r_a.start..r_b.end, r_c]],
            "gap <= 192 KiB with waste <= useful must merge and gap > 192 KiB must split"
        );

        // 2. 4 MiB max span cap splits consecutive small ranges once merged span exceeds 4 MiB.
        let mut cap_ranges = Vec::new();
        let mut off = 1_000u64;
        for _ in 0..30 {
            cap_ranges.push(off..(off + 32 * 1024));
            off += 32 * 1024 + 128 * 1024; // 160 KiB stride (128 KiB gap <= 192 KiB), 30 * 160 KiB > 4 MiB
        }
        let cap_out = remote_pack
            .read_ranges_remote_coalesced(&cap_ranges, PackCoalesceMode::Scan)
            .unwrap();
        for (r, got) in cap_ranges.iter().zip(cap_out.iter()) {
            assert_eq!(got.as_ref(), &pack_bytes[r.start as usize..r.end as usize]);
        }
        let cap_calls = rec_remote.take_calls();
        assert_eq!(cap_calls.len(), 1);
        assert!(
            cap_calls[0].len() >= 2,
            "expected > 4 MiB total span to split across multiple coalesced spans"
        );
        for span in &cap_calls[0] {
            assert!(
                span.end - span.start <= REMOTE_PACK_COALESCE_MAX_SPAN,
                "coalesced span {} exceeded 4 MiB cap",
                span.end - span.start
            );
        }

        // 3. Single frame > 4 MiB passes through cleanly as its own span (not dropped/truncated).
        let huge = 64..(64 + REMOTE_PACK_COALESCE_MAX_SPAN + 64 * 1024);
        let tiny = (huge.end + 1024)..(huge.end + 2048);
        let huge_out = remote_pack
            .read_ranges_remote_coalesced(&[huge.clone(), tiny.clone()], PackCoalesceMode::Scan)
            .unwrap();
        assert_eq!(huge_out[0].len() as u64, huge.end - huge.start);
        assert_eq!(
            huge_out[1].as_ref(),
            &pack_bytes[tiny.start as usize..tiny.end as usize]
        );
        assert_eq!(
            rec_remote.take_calls(),
            vec![vec![huge, tiny]],
            "> 4 MiB single frame must pass through as its own span"
        );

        // 4. Tail-boundary guard: pre-tail range within 192 KiB of an in-tail range MUST NOT merge
        //    across `retained_tail_start`, so the in-tail range stays a 0-I/O TailCachedReader hit!
        let pre_tail = (tail_start - 16 * 1024)..(tail_start - 8 * 1024);
        let in_tail = (tail_start + 1024)..(tail_start + 5 * 1024);
        assert!(in_tail.start - pre_tail.end <= REMOTE_PACK_SCAN_COALESCE_MAX_GAP);
        let tail_out = remote_pack
            .read_ranges_remote_coalesced(
                &[pre_tail.clone(), in_tail.clone()],
                PackCoalesceMode::Scan,
            )
            .unwrap();
        assert_eq!(
            tail_out[0].as_ref(),
            &pack_bytes[pre_tail.start as usize..pre_tail.end as usize]
        );
        assert_eq!(
            tail_out[1].as_ref(),
            &pack_bytes[in_tail.start as usize..in_tail.end as usize]
        );
        assert_eq!(
            rec_remote.take_calls(),
            vec![vec![pre_tail]],
            "tail-boundary guard must NOT merge pre-tail + in-tail ranges; in-tail must stay 0-GET hit"
        );

        // 5. Short-read on coalesced span returns Err(FormatError::Corrupt).
        rec_remote.short_next.store(true, Ordering::SeqCst);
        assert!(matches!(
            remote_pack
                .read_ranges_remote_coalesced(&[r_a.clone(), r_b.clone()], PackCoalesceMode::Scan,),
            Err(FormatError::Corrupt {
                reason: "short read on coalesced pack frame span"
            })
        ));
        rec_remote.take_calls();

        // 6. Non-remote (!is_remote()) passes ranges straight through unmodified (0 coalescing).
        let rec_local = Arc::new(RecordingPackReader::new(pack_bytes.clone(), false));
        let local_pack =
            ChunkPackReader::open_with_tail_hint(rec_local.clone(), Some(256 * 1024)).unwrap();
        assert!(local_pack.retained_tail_start().is_none());
        rec_local.take_calls();
        let (local_out, _) = local_pack
            .fetch_frames_and_dict(
                &[r_a.clone(), r_b.clone()],
                2,
                None,
                false,
                PackCoalesceMode::Scan,
            )
            .unwrap();
        assert_eq!(local_out.len(), 2);
        assert_eq!(
            rec_local.take_calls(),
            vec![vec![r_a, r_b]],
            "non-remote pack reader must pass ranges through unmodified"
        );

        // 7. Trailing `dict_range` scattering on a real Zstd-dict pack under remote coalescing.
        let mut dict_pb = ChunkPackBuilder::new_with_dict(
            [0xD9u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: 64 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: true,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        let mut dict_expected = Vec::new();
        for i in 0..1_200u32 {
            let chunk = format!(
                "{{\"role\":\"assistant\",\"model\":\"gpt-4o\",\"idx\":\"{i:05}\",\"body\":\"{}\"}}",
                "remote_coalesced_dict_test_payload_segment_".repeat(52)
            )
            .into_bytes();
            let cid = dict_pb.intern_chunk(&chunk).unwrap();
            assert_eq!(cid, i);
            dict_expected.push(chunk);
        }
        let mut dict_pack_bytes = Vec::new();
        dict_pb.finish(&mut dict_pack_bytes).unwrap();

        let rec_dict = Arc::new(RecordingPackReader::new(dict_pack_bytes, true));
        // Small tail hint forces Zstd dict to sit outside inline tail so `has_trailing_dict == true`.
        let dict_pack = ChunkPackReader::open_with_tail_hint(rec_dict.clone(), Some(256)).unwrap();
        assert!(dict_pack.inline_dict_framed.is_none());
        let dict_cids: Vec<u32> = dict_pack
            .toc()
            .frames
            .iter()
            .filter(|f| (f.flags & PACK_FRAME_FLAG_USES_DICT) != 0)
            .take(3)
            .map(|f| f.first_chunk_id)
            .collect();
        assert!(dict_cids.len() >= 2);
        rec_dict.take_calls();
        let got_dict_chunks = dict_pack.read_chunks(&dict_cids).unwrap();
        assert!(dict_pack.toc().dict_cache.get().is_some());
        for &cid in &dict_cids {
            assert_eq!(
                got_dict_chunks.get(&cid).unwrap().as_slice(),
                dict_expected[cid as usize].as_slice()
            );
        }
        let dict_calls = rec_dict.take_calls();
        assert_eq!(
            dict_calls.len(),
            1,
            "cold remote dict + frames must execute in 1 coalesced wave"
        );
        assert!(
            dict_calls[0].len() < dict_cids.len() + 1,
            "nearby remote frames + trailing dict should coalesce into fewer spans: got {} spans for {} ranges",
            dict_calls[0].len(),
            dict_cids.len() + 1
        );
    }

    #[test]
    fn pass20_adaptive_remote_tail_hint_4mib_threshold() {
        struct TailRecorder {
            data: Bytes,
            remote: bool,
            calls: Mutex<Vec<Range<u64>>>,
        }
        impl TailRecorder {
            fn new(data: Vec<u8>, remote: bool) -> Self {
                Self {
                    data: Bytes::from(data),
                    remote,
                    calls: Mutex::new(Vec::new()),
                }
            }
            fn take_calls(&self) -> Vec<Range<u64>> {
                std::mem::take(&mut *self.calls.lock().unwrap())
            }
        }
        impl RangeReader for TailRecorder {
            fn file_len(&self) -> u64 {
                self.data.len() as u64
            }
            fn is_remote(&self) -> bool {
                self.remote
            }
            fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
                self.calls.lock().unwrap().push(range.clone());
                Ok(self.data.slice(range.start as usize..range.end as usize))
            }
        }

        let build_uncompressed_pack = |chunks: u32, chunk_len: usize| -> Vec<u8> {
            let mut pb = ChunkPackBuilder::new(
                [0x20u8; 16],
                PackWriteOptions {
                    codec: Codec::None,
                    zstd_level: 1,
                    target_frame_raw_bytes: 256 * 1024,
                    enable_trigram_skip: false,
                    posting_granularity: PackPostingGranularity::Frame,
                    max_frame_raw_bytes_cap: None,
                    compress_toc_lz4: false,
                    write_threads: 1,
                    emit_hash_table: false,
                },
            );
            for i in 0..chunks {
                let mut chunk = vec![((i * 29) & 0xFF) as u8; chunk_len];
                chunk[0..4].copy_from_slice(&i.to_le_bytes());
                pb.intern_chunk(&chunk).unwrap();
            }
            let mut out = Vec::new();
            pb.finish(&mut out).unwrap();
            out
        };

        // Small pack (~1.0 MiB, strictly > 384 KiB and <= 4 MiB).
        let small_pack = build_uncompressed_pack(4, 256 * 1024);
        let small_len = small_pack.len() as u64;
        assert!(small_len > u64::from(PACK_REMOTE_SMALL_TAIL_HINT));
        assert!(small_len <= PACK_REMOTE_ADAPTIVE_TAIL_MAX_FILE_LEN);

        // 1. Remote + tail_hint=None + file_len <= 4 MiB -> uses adaptive 384 KiB tail hint!
        let rec_rem_small = Arc::new(TailRecorder::new(small_pack.clone(), true));
        let p_rem_small = ChunkPackReader::open(rec_rem_small.clone()).unwrap();
        let expected_384 = (small_len - u64::from(PACK_REMOTE_SMALL_TAIL_HINT))..small_len;
        assert_eq!(rec_rem_small.take_calls(), vec![expected_384.clone()]);
        assert_eq!(p_rem_small.retained_tail_start(), Some(expected_384.start));

        // 2. Non-remote + tail_hint=None + file_len <= 4 MiB -> keeps 256 KiB default hint!
        let rec_loc_small = Arc::new(TailRecorder::new(small_pack.clone(), false));
        let p_loc_small = ChunkPackReader::open(rec_loc_small.clone()).unwrap();
        let expected_256_small = (small_len - u64::from(PACK_DEFAULT_TAIL_HINT))..small_len;
        assert_eq!(rec_loc_small.take_calls(), vec![expected_256_small]);
        assert_eq!(p_loc_small.retained_tail_start(), None);

        // 3. Remote + explicit Some(128 KiB) + file_len <= 4 MiB -> honors explicit 128 KiB hint!
        let rec_rem_explicit = Arc::new(TailRecorder::new(small_pack, true));
        let p_rem_explicit =
            ChunkPackReader::open_with_tail_hint(rec_rem_explicit.clone(), Some(128 * 1024))
                .unwrap();
        let expected_128 = (small_len - 128 * 1024)..small_len;
        assert_eq!(rec_rem_explicit.take_calls(), vec![expected_128.clone()]);
        assert_eq!(
            p_rem_explicit.retained_tail_start(),
            Some(expected_128.start)
        );

        // 4. Remote + tail_hint=None + file_len > 4 MiB -> keeps 256 KiB default hint!
        let large_pack = build_uncompressed_pack(17, 256 * 1024);
        let large_len = large_pack.len() as u64;
        assert!(large_len > PACK_REMOTE_ADAPTIVE_TAIL_MAX_FILE_LEN);
        let rec_rem_large = Arc::new(TailRecorder::new(large_pack, true));
        let p_rem_large = ChunkPackReader::open(rec_rem_large.clone()).unwrap();
        let expected_256_large = (large_len - u64::from(PACK_DEFAULT_TAIL_HINT))..large_len;
        assert_eq!(rec_rem_large.take_calls(), vec![expected_256_large.clone()]);
        assert_eq!(
            p_rem_large.retained_tail_start(),
            Some(expected_256_large.start)
        );
    }

    #[test]
    fn pass22_reusable_dict_decompressor_and_zero_copy_chunks() {
        // 1. PackFrameDecompressor: switch between TWO distinct PackDecoderDicts + plain Zstd + None,
        //    and verify rejection of corrupt CRC32C / missing dict / wrong dict.
        #[cfg(not(miri))]
        {
            let mut samples_a = Vec::new();
            let mut samples_b = Vec::new();
            for i in 0..256usize {
                samples_a.push(
                    format!(
                        "{{\"service\":\"alpha-gateway\",\"trace\":\"{i:06}\",\"payload\":\"alpha_dict_corpus_entry_{i:04}\"}}"
                    )
                    .into_bytes(),
                );
                samples_b.push(
                    format!(
                        "{{\"service\":\"beta-worker\",\"span\":\"{i:06}\",\"payload\":\"beta_dict_corpus_entry_{i:04}\"}}"
                    )
                    .into_bytes(),
                );
            }
            let dict_bytes_a = zstd::dict::from_samples(&samples_a, 8 * 1024).unwrap();
            let dict_bytes_b = zstd::dict::from_samples(&samples_b, 8 * 1024).unwrap();
            let mut comp_a = PackDictCompressor::new(3, &dict_bytes_a).unwrap();
            let mut comp_b = PackDictCompressor::new(3, &dict_bytes_b).unwrap();
            let dec_a = PackDecoderDict::new(&dict_bytes_a).unwrap();
            let dec_b = PackDecoderDict::new(&dict_bytes_b).unwrap();

            let raw_a1 = samples_a[0..16].concat();
            let raw_a2 = samples_a[16..32].concat();
            let raw_b1 = samples_b[0..16].concat();
            let raw_b2 = samples_b[16..32].concat();
            let raw_plain = b"plain-zstd-frame-content-repeated-".repeat(64);
            let raw_none = b"uncompressed-frame-bytes-0123456789".to_vec();

            let mut f_a1 = Vec::new();
            let info_a1 = write_framed_pack_frame_with_compressor_min_savings(
                &raw_a1,
                Codec::Zstd,
                0,
                3,
                0,
                Some(&mut comp_a),
                &mut f_a1,
            )
            .unwrap();
            assert_eq!(info_a1.codec, Codec::Zstd);
            assert_ne!(f_a1[3] & PACK_FRAME_FLAG_USES_DICT, 0);

            let mut f_a2 = Vec::new();
            write_framed_pack_frame_with_compressor_min_savings(
                &raw_a2,
                Codec::Zstd,
                0,
                3,
                0,
                Some(&mut comp_a),
                &mut f_a2,
            )
            .unwrap();
            assert_ne!(f_a2[3] & PACK_FRAME_FLAG_USES_DICT, 0);

            let mut f_b1 = Vec::new();
            write_framed_pack_frame_with_compressor_min_savings(
                &raw_b1,
                Codec::Zstd,
                0,
                3,
                0,
                Some(&mut comp_b),
                &mut f_b1,
            )
            .unwrap();
            assert_ne!(f_b1[3] & PACK_FRAME_FLAG_USES_DICT, 0);

            let mut f_b2 = Vec::new();
            write_framed_pack_frame_with_compressor_min_savings(
                &raw_b2,
                Codec::Zstd,
                0,
                3,
                0,
                Some(&mut comp_b),
                &mut f_b2,
            )
            .unwrap();
            assert_ne!(f_b2[3] & PACK_FRAME_FLAG_USES_DICT, 0);

            let mut f_plain = Vec::new();
            write_framed_pack_frame(&raw_plain, Codec::Zstd, 0, 3, &mut f_plain).unwrap();
            assert_eq!(f_plain[3] & PACK_FRAME_FLAG_USES_DICT, 0);

            let mut f_none = Vec::new();
            write_framed_pack_frame(&raw_none, Codec::None, 0, 0, &mut f_none).unwrap();

            // Interleave dict A -> dict B -> plain -> dict A -> none -> dict B on ONE decompressor.
            let mut decomp = PackFrameDecompressor::new();
            assert_eq!(
                read_framed_pack_frame_with_decompressor(
                    &f_a1,
                    MAX_FRAME_RAW_BYTES,
                    Some(&dec_a),
                    &mut decomp,
                )
                .unwrap()
                .2,
                raw_a1
            );
            assert_eq!(
                read_framed_pack_frame_with_decompressor(
                    &f_b1,
                    MAX_FRAME_RAW_BYTES,
                    Some(&dec_b),
                    &mut decomp,
                )
                .unwrap()
                .2,
                raw_b1
            );
            assert_eq!(
                read_framed_pack_frame_with_decompressor(
                    &f_plain,
                    MAX_FRAME_RAW_BYTES,
                    None,
                    &mut decomp,
                )
                .unwrap()
                .2,
                raw_plain
            );
            assert_eq!(
                read_framed_pack_frame_with_decompressor(
                    &f_a2,
                    MAX_FRAME_RAW_BYTES,
                    Some(&dec_a),
                    &mut decomp,
                )
                .unwrap()
                .2,
                raw_a2
            );
            assert_eq!(
                read_framed_pack_frame_with_decompressor(
                    &f_none,
                    MAX_FRAME_RAW_BYTES,
                    Some(&dec_a),
                    &mut decomp,
                )
                .unwrap()
                .2,
                raw_none
            );
            assert_eq!(
                read_framed_pack_frame_with_decompressor(
                    &f_b2,
                    MAX_FRAME_RAW_BYTES,
                    Some(&dec_b),
                    &mut decomp,
                )
                .unwrap()
                .2,
                raw_b2
            );

            // Corrupt CRC32C rejected.
            let mut bad_crc = f_a1.clone();
            bad_crc[PACK_FRAME_HEADER_LEN] ^= 0xFF;
            assert!(matches!(
                read_framed_pack_frame_with_decompressor(
                    &bad_crc,
                    MAX_FRAME_RAW_BYTES,
                    Some(&dec_a),
                    &mut decomp,
                ),
                Err(FormatError::ChecksumMismatch { .. })
            ));
            // Missing dict rejected.
            assert!(matches!(
                read_framed_pack_frame_with_decompressor(
                    &f_a1,
                    MAX_FRAME_RAW_BYTES,
                    None,
                    &mut decomp,
                ),
                Err(FormatError::Corrupt { .. })
            ));
            // Wrong dict rejected.
            assert!(matches!(
                read_framed_pack_frame_with_decompressor(
                    &f_a1,
                    MAX_FRAME_RAW_BYTES,
                    Some(&dec_b),
                    &mut decomp,
                ),
                Err(FormatError::Corrupt { .. })
            ));
        }

        // 2. Dense (zero-copy Bytes::slice) vs sparse (< 50% copy-out) parity across 1T and 8T.
        let mut pb = ChunkPackBuilder::new(
            [0x22u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                zstd_level: 1,
                target_frame_raw_bytes: 64 * 1024,
                enable_trigram_skip: false,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: true,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        let mut expected = Vec::new();
        // Create 8 frames of ~64 KiB each (16 chunks of 4 KiB per frame -> 128 chunks).
        for i in 0..128u32 {
            let pattern = format!("chunk-{i:04}-payload-");
            let mut data = Vec::with_capacity(4096);
            while data.len() < 4096 {
                data.extend_from_slice(pattern.as_bytes());
            }
            data.truncate(4096);
            let cid = pb.intern_chunk(&data).unwrap();
            assert_eq!(cid, i);
            expected.push(data);
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
        assert!(reader.toc().frames.len() >= 8);

        let all_cids: Vec<u32> = (0..128u32).collect();
        let sparse_cids: Vec<u32> = (0..128u32).step_by(16).collect(); // 1 chunk (4 KiB) per 64 KiB frame (< 50% & > 16 KiB unused)

        let ref_all = reader.read_chunks(&all_cids).unwrap();
        let ref_sparse = reader.read_chunks(&sparse_cids).unwrap();

        for threads in [1usize, 8] {
            let dense_got: HashMap<u32, Bytes> = reader
                .scan_chunks_as_bytes_parallel(&all_cids, threads, PackCoalesceMode::Scan)
                .unwrap()
                .into_iter()
                .collect();
            assert_eq!(dense_got.len(), all_cids.len());
            for &cid in &all_cids {
                assert_eq!(dense_got[&cid].as_ref(), ref_all[&cid].as_slice());
            }

            let sparse_got: HashMap<u32, Bytes> = reader
                .scan_chunks_as_bytes_parallel(&sparse_cids, threads, PackCoalesceMode::Scan)
                .unwrap()
                .into_iter()
                .collect();
            assert_eq!(sparse_got.len(), sparse_cids.len());
            for &cid in &sparse_cids {
                assert_eq!(sparse_got[&cid].as_ref(), ref_sparse[&cid].as_slice());
            }
        }

        // 3. `scan_frames_parallel` on `Codec::None` frames >= 2 MiB still runs in parallel (> 1 worker).
        let mut pb_none = ChunkPackBuilder::new(
            [0x23u8; 16],
            PackWriteOptions {
                codec: Codec::None,
                zstd_level: 0,
                target_frame_raw_bytes: 512 * 1024,
                enable_trigram_skip: false,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: false,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        let mut none_cids = Vec::new();
        for i in 0..6u32 {
            let mut chunk = vec![(i as u8).wrapping_add(1); 512 * 1024];
            chunk[0..4].copy_from_slice(&i.to_le_bytes());
            none_cids.push(pb_none.intern_chunk(&chunk).unwrap());
        }
        let mut none_bytes = Vec::new();
        pb_none.finish(&mut none_bytes).unwrap();
        let none_reader = ChunkPackReader::open(Arc::new(SliceReader::new(none_bytes))).unwrap();
        assert_eq!(none_reader.toc().frames.len(), 6);
        assert!(
            none_reader
                .toc()
                .frames
                .iter()
                .all(|f| f.codec == Codec::None)
        );

        let barrier = std::sync::Barrier::new(2);
        let first_two = std::sync::atomic::AtomicUsize::new(0);
        let tids = none_reader
            .scan_frames_parallel(
                &none_cids,
                4,
                || Ok(()),
                |(), fid, buf, _cids| {
                    assert_eq!(buf.len(), 512 * 1024);
                    if first_two.fetch_add(1, std::sync::atomic::Ordering::AcqRel) < 2 {
                        barrier.wait();
                    }
                    Ok(Some((fid, std::thread::current().id())))
                },
            )
            .unwrap();
        assert_eq!(tids.len(), 6);
        let unique_tids: std::collections::HashSet<_> = tids.iter().map(|&(_, tid)| tid).collect();
        assert!(
            unique_tids.len() >= 2,
            "expected >= 2 worker threads on >= 2 MiB Codec::None frames, got {}",
            unique_tids.len()
        );
    }

    #[test]
    fn pass26_ts03_auto_dict_validation_coalescing_and_small_pack_tail() {
        // 1. Default PackWriteOptions has emit_hash_table == false and 256 KiB target frame.
        let def_opts = PackWriteOptions::default();
        assert!(!def_opts.emit_hash_table);
        assert_eq!(def_opts.target_frame_raw_bytes, 256 * 1024);

        // 2. Adaptive prose (>= 2 MiB of diverse English-like prose) triggers 16 KiB prose frames,
        //    auto-dict activation (non-Miri), TS03 pack bloom, PB02 posting index, and zero-FN pruning.
        let mut rng = 0x2626_cafe_babe_1234u64;
        let alpha = b"abcdefghijklmnoprstuvwy"; // 23 letters (excludes q, x, z so test needles are disjoint)
        let vocab: Vec<String> = (0..2_500)
            .map(|_| {
                let mut w = String::with_capacity(6);
                for _ in 0..6 {
                    rng = rng
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    w.push(alpha[((rng >> 48) as usize) % alpha.len()] as char);
                }
                w
            })
            .collect();
        let mut next_word = || -> &str {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            &vocab[((rng >> 48) as usize) % vocab.len()]
        };

        let mut pb = ChunkPackBuilder::new(
            [0x26u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                zstd_level: 1,
                target_frame_raw_bytes: DEFAULT_TARGET_FRAME_RAW_BYTES,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: true,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        let mut needle_cid = 0u32;
        let mut expected_chunks = Vec::new();
        for i in 0..950u32 {
            let mut doc = String::with_capacity(3_400);
            for _ in 0..460 {
                doc.push_str(next_word());
                doc.push(' ');
            }
            if i == 750 {
                doc.push_str("PASS26_SUPERFRAME_NEEDLE_ZXQ");
                needle_cid = i;
            }
            let cid = pb.intern_chunk(doc.as_bytes()).unwrap();
            assert_eq!(cid, i);
            expected_chunks.push(doc.into_bytes());
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        assert_eq!(reader.postscript().hash_table_off, 0);
        assert_ne!(reader.postscript().flags & PACK_FLAG_HAS_POSTING, 0);
        assert!(reader.postscript().posting_len > 0);
        assert!(
            reader
                .toc()
                .frames
                .iter()
                .all(|f| f.filter_off == 0 && f.filter_len == 0),
            "TS03 frames must zero out FrameEntry.filter_off and filter_len"
        );
        #[cfg(not(miri))]
        assert_ne!(
            reader.postscript().flags & PACK_FLAG_HAS_DICT,
            0,
            "adaptive 16 KiB prose switch must auto-enable Zstd dictionary training"
        );

        let meta = reader.read_posting_meta().unwrap().expect("PB02 meta");
        assert_eq!(meta.granularity, PackPostingGranularity::Frame);
        assert_eq!(meta.unit_count, reader.toc().frames.len() as u32);
        assert!(reader.read_pack_trigram_bloom().unwrap().is_some());
        assert!(
            crate::payload::search::pack_short_circuits_all(
                &reader,
                b"PASS26_ABSENT_QQQ_ZZZ_999",
                false
            )
            .unwrap()
        );
        assert!(
            !crate::payload::search::pack_short_circuits_all(
                &reader,
                b"PASS26_SUPERFRAME_NEEDLE_ZXQ",
                false
            )
            .unwrap()
        );
        let hits = crate::payload::search::search_pack_chunks(
            &reader,
            b"PASS26_SUPERFRAME_NEEDLE_ZXQ",
            false,
        )
        .unwrap();
        assert_eq!(hits, vec![needle_cid]);
        let got = reader.read_chunks(&[0, needle_cid, 899]).unwrap();
        assert_eq!(got[&0], expected_chunks[0]);
        assert_eq!(got[&needle_cid], expected_chunks[needle_cid as usize]);
        assert_eq!(got[&899], expected_chunks[899]);

        // 3. Strict untrusted TS03 validation: bad CRC, unknown flags, unknown granularity,
        //    non-zero reserved, bad unit_count, bad num_buckets, non-zero FrameEntry.filter_len.
        let ps = reader.postscript();
        let ts_off = ps.trigram_off as usize;
        let ts_len = ps.trigram_len as usize;
        assert!(ts_len >= TS03_HEADER_LEN + 4);
        let orig_ts = &pack_bytes[ts_off..ts_off + ts_len];
        let mutate_ts =
            |mutator: &dyn Fn(&mut Vec<u8>)| -> Result<TrigramSectionData, FormatError> {
                let mut copy = pack_bytes.clone();
                let mut sec = orig_ts.to_vec();
                mutator(&mut sec);
                let new_crc = crc32c::crc32c(&sec[..sec.len() - 4]);
                let n = sec.len();
                sec[n - 4..].copy_from_slice(&new_crc.to_le_bytes());
                copy[ts_off..ts_off + ts_len].copy_from_slice(&sec);
                let r = ChunkPackReader::open(Arc::new(SliceReader::new(copy)))?;
                r.read_trigram_section_uncached(true)
            };

        // 3a. Bad CRC (flip a byte without fixing CRC).
        {
            let mut copy = pack_bytes.clone();
            copy[ts_off + TS03_HEADER_LEN] ^= 0xFF;
            let r = ChunkPackReader::open(Arc::new(SliceReader::new(copy))).unwrap();
            assert!(matches!(
                r.read_trigram_section_uncached(true),
                Err(FormatError::ChecksumMismatch { .. })
            ));
        }
        // 3b. Unknown flags bit.
        assert!(matches!(
            mutate_ts(&|sec| {
                sec[4..6].copy_from_slice(&0x0004u16.to_le_bytes());
            }),
            Err(FormatError::Corrupt { .. })
        ));
        // 3c. Unknown granularity & non-zero reserved / reserved2.
        assert!(matches!(
            mutate_ts(&|sec| {
                sec[6] = 99;
            }),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            mutate_ts(&|sec| {
                sec[7] = 1;
            }),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            mutate_ts(&|sec| {
                sec[22..24].copy_from_slice(&1u16.to_le_bytes());
            }),
            Err(FormatError::Corrupt { .. })
        ));
        // 3d. Mismatched unit_count & invalid num_buckets (0 or non-pow2).
        assert!(matches!(
            mutate_ts(&|sec| {
                sec[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
            }),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            mutate_ts(&|sec| {
                sec[20..22].copy_from_slice(&0u16.to_le_bytes());
            }),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            mutate_ts(&|sec| {
                sec[20..22].copy_from_slice(&3u16.to_le_bytes());
            }),
            Err(FormatError::Corrupt { .. })
        ));
        // 3e. Non-monotonic bucket_offsets & invalid unindexed_frames in uncompressed TS03 rejected.
        {
            let mut pb1 = ChunkPackBuilder::new(
                [0x27u8; 16],
                PackWriteOptions {
                    codec: Codec::None,
                    zstd_level: 0,
                    target_frame_raw_bytes: 64 * 1024,
                    enable_trigram_skip: true,
                    posting_granularity: PackPostingGranularity::Frame,
                    max_frame_raw_bytes_cap: None,
                    compress_toc_lz4: false,
                    write_threads: 1,
                    emit_hash_table: false,
                },
            );
            pb1.intern_chunk(&b"sample_trigram_frame_text_for_ts03_validation_".repeat(200))
                .unwrap();
            let mut p1_bytes = Vec::new();
            pb1.finish(&mut p1_bytes).unwrap();
            let r1 = ChunkPackReader::open(Arc::new(SliceReader::new(p1_bytes.clone()))).unwrap();
            let ps1 = *r1.postscript();
            let meta1 = r1.read_posting_meta().unwrap().unwrap();

            let build_ts03 = |bucket_offsets: &[u32], unindexed: &[u32]| -> Vec<u8> {
                let mut raw_body = Vec::new();
                for &off in bucket_offsets {
                    raw_body.extend_from_slice(&off.to_le_bytes());
                }
                raw_body.extend_from_slice(&(unindexed.len() as u32).to_le_bytes());
                for &fid in unindexed {
                    raw_body.extend_from_slice(&fid.to_le_bytes());
                }
                let mut sec = Vec::new();
                sec.extend_from_slice(&PACK_TRIGRAM_V3_MAGIC);
                sec.extend_from_slice(&0u16.to_le_bytes()); // uncompressed
                sec.push(PackPostingGranularity::Frame as u8);
                sec.push(0u8);
                sec.extend_from_slice(&0u32.to_le_bytes()); // edge_bytes = 0
                sec.extend_from_slice(&0u32.to_le_bytes()); // pack_bloom_bytes = 0
                sec.extend_from_slice(&1u32.to_le_bytes()); // unit_count = 1
                sec.extend_from_slice(&meta1.num_buckets.to_le_bytes());
                sec.extend_from_slice(&0u16.to_le_bytes());
                sec.extend_from_slice(&(raw_body.len() as u32).to_le_bytes());
                sec.extend_from_slice(&raw_body);
                let crc = crc32c::crc32c(&sec);
                sec.extend_from_slice(&crc.to_le_bytes());
                sec
            };
            let splice_ts03 = |sec: &[u8]| -> ChunkPackReader {
                let old_off = ps1.trigram_off as usize;
                let old_end = old_off + ps1.trigram_len as usize;
                let toc_body_end = p1_bytes.len() - PACK_POSTSCRIPT_LEN;
                let mut patched = p1_bytes[..old_off].to_vec();
                let new_off = patched.len() as u64;
                patched.extend_from_slice(sec);
                let delta = (sec.len() as i64) - (ps1.trigram_len as i64);
                patched.extend_from_slice(&p1_bytes[old_end..toc_body_end]);
                let mut ps_bad = ps1;
                ps_bad.posting_len = *meta1.bucket_offsets.last().unwrap_or(&0);
                ps_bad.trigram_off = new_off;
                ps_bad.trigram_len = sec.len() as u32;
                if ps_bad.edge_table_len > 0 && ps_bad.edge_table_off >= old_end as u64 {
                    ps_bad.edge_table_off = (ps_bad.edge_table_off as i64 + delta) as u64;
                }
                if ps_bad.dict_len > 0 && ps_bad.dict_off >= old_end as u64 {
                    ps_bad.dict_off = (ps_bad.dict_off as i64 + delta) as u64;
                }
                patched.extend_from_slice(&ps_bad.encode());
                ChunkPackReader::open(Arc::new(SliceReader::new(patched))).unwrap()
            };

            let mut bad_offs = meta1.bucket_offsets.clone();
            bad_offs[0] = 1; // non-zero initial offset
            assert!(matches!(
                splice_ts03(&build_ts03(&bad_offs, &[])).read_trigram_section_uncached(true),
                Err(FormatError::Corrupt { .. })
            ));
            let mut bad_unindexed = vec![1]; // >= frame_count
            assert!(matches!(
                splice_ts03(&build_ts03(&meta1.bucket_offsets, &bad_unindexed))
                    .read_trigram_section_uncached(true),
                Err(FormatError::Corrupt { .. })
            ));
            bad_unindexed = vec![0, 0]; // > frame_count
            assert!(matches!(
                splice_ts03(&build_ts03(&meta1.bucket_offsets, &bad_unindexed))
                    .read_trigram_section_uncached(true),
                Err(FormatError::Corrupt { .. })
            ));
        }
        // 3f. Non-zero FrameEntry.filter_len rejected by validate_frame_entry.
        {
            let mut bad_fe = reader.toc().frames[0];
            bad_fe.filter_len = 64;
            assert!(matches!(
                validate_frame_entry(&bad_fe, ps, pack_bytes.len() as u64, &[]),
                Err(FormatError::Corrupt { .. })
            ));
        }

        // 4. Small-pack (<= 1 MiB) remote tail hint fetches entire pack in 1 GET, while
        //    1 MiB < file_len <= 4 MiB keeps 384 KiB hint.
        struct TinyTailRecorder {
            data: Bytes,
            calls: Mutex<Vec<Range<u64>>>,
        }
        impl RangeReader for TinyTailRecorder {
            fn file_len(&self) -> u64 {
                self.data.len() as u64
            }
            fn is_remote(&self) -> bool {
                true
            }
            fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
                self.calls.lock().unwrap().push(range.clone());
                Ok(self.data.slice(range.start as usize..range.end as usize))
            }
        }
        let mut pb_small = ChunkPackBuilder::new(
            [0x28u8; 16],
            PackWriteOptions {
                codec: Codec::None,
                zstd_level: 0,
                target_frame_raw_bytes: 128 * 1024,
                enable_trigram_skip: false,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: false,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        for i in 0..4u32 {
            let mut c = vec![(i as u8).wrapping_add(3); 128 * 1024];
            c[0..4].copy_from_slice(&i.to_le_bytes());
            pb_small.intern_chunk(&c).unwrap();
        }
        let mut small_bytes = Vec::new();
        pb_small.finish(&mut small_bytes).unwrap();
        let slen = small_bytes.len() as u64;
        assert!(slen > u64::from(PACK_REMOTE_SMALL_TAIL_HINT));
        assert!(slen <= S3_CACHE_BLOCK_BYTES);

        let rec_small = Arc::new(TinyTailRecorder {
            data: Bytes::from(small_bytes.clone()),
            calls: Mutex::new(Vec::new()),
        });
        let p_small = ChunkPackReader::open(rec_small.clone()).unwrap();
        assert_eq!(*rec_small.calls.lock().unwrap(), vec![0..slen]);
        assert_eq!(p_small.retained_tail_start(), Some(0));
        let _ = p_small.read_chunks(&[0, 3]).unwrap();
        assert_eq!(rec_small.calls.lock().unwrap().len(), 1);

        // 5. Waste-guarded `.ctpk` remote coalescing.
        let rec_coal = Arc::new(TinyTailRecorder {
            data: Bytes::from(small_bytes),
            calls: Mutex::new(Vec::new()),
        });
        let p_coal = ChunkPackReader::open_with_tail_hint(rec_coal.clone(), Some(4096)).unwrap();
        rec_coal.calls.lock().unwrap().clear();

        let coal_small_gap = p_coal
            .read_ranges_remote_coalesced(
                &[0..8_192, (8_192 + 24_576)..(16_384 + 24_576)],
                PackCoalesceMode::Scan,
            )
            .unwrap();
        assert_eq!(coal_small_gap.len(), 2);
        assert_eq!(
            rec_coal.calls.lock().unwrap().len(),
            1,
            "gap <= 32 KiB must coalesce unconditionally"
        );
        rec_coal.calls.lock().unwrap().clear();

        let coal_big_waste = p_coal
            .read_ranges_remote_coalesced(
                &[0..8_192, (8_192 + 65_536)..(16_384 + 65_536)],
                PackCoalesceMode::Scan,
            )
            .unwrap();
        assert_eq!(coal_big_waste.len(), 2);
        assert_eq!(
            rec_coal.calls.lock().unwrap().len(),
            2,
            "gap > 32 KiB with waste (64 KiB) > useful (16 KiB) must NOT coalesce"
        );
    }

    #[test]
    fn pass26_ts03_unindexed_frames_and_budget_guard() {
        let mut src_pb = ChunkPackBuilder::new(
            [0x2Au8; 16],
            PackWriteOptions {
                codec: Codec::None,
                zstd_level: 0,
                target_frame_raw_bytes: 64 * 1024,
                enable_trigram_skip: false,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: false,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        src_pb.intern_chunk(b"tiny_frame_chunk_payload").unwrap();
        let mut src_bytes = Vec::new();
        src_pb.finish(&mut src_bytes).unwrap();
        let src_r = ChunkPackReader::open(Arc::new(SliceReader::new(src_bytes))).unwrap();
        let fe0 = src_r.toc().frames[0];
        let raw_f0 = src_r.read_frame_raw(0).unwrap().to_vec();
        let loc0 = src_r.toc().chunks[0];
        let chunks = [(loc0.offset_in_frame, loc0.raw_len)];
        let edges = src_r.read_edge_table().unwrap();

        let mut big_pb = ChunkPackBuilder::new(
            [0x2Bu8; 16],
            PackWriteOptions {
                codec: Codec::None,
                zstd_level: 0,
                target_frame_raw_bytes: 64 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: false,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        big_pb
            .intern_chunk(b"indexed_frame_chunk_payload_for_ts03")
            .unwrap();
        for _ in 0..8 {
            big_pb
                .append_raw_frame(&raw_f0, fe0, &chunks, None, &[], &edges)
                .unwrap();
        }
        let mut out_pack = Vec::new();
        big_pb.finish(&mut out_pack).unwrap();

        let big_r = ChunkPackReader::open(Arc::new(SliceReader::new(out_pack))).unwrap();
        assert_eq!(big_r.toc().frames.len(), 9);
        assert!(big_r.postscript().trigram_len as usize <= MAX_BLOOM_BYTES);
        assert_eq!(
            big_r.unindexed_frame_ids().unwrap(),
            vec![1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert!(big_r.read_pack_trigram_bloom().unwrap().is_none());
    }

    #[test]
    fn pass27e_adaptive_prose_16k_frames_and_ts03_pruning() {
        const NUM_CHUNKS: usize = 1_200;
        let alpha = b"abcdefghijklmnoprstuvwy";
        let mut rng_state = 0x27e2_cafe_babe_9876u64;
        let mut next_u64 = || {
            rng_state ^= rng_state << 13;
            rng_state ^= rng_state >> 7;
            rng_state ^= rng_state << 17;
            rng_state
        };
        let vocab: Vec<Vec<u8>> = (0..1_800usize)
            .map(|_| {
                let wlen = 5 + (next_u64() as usize % 3);
                (0..wlen)
                    .map(|_| alpha[(next_u64() as usize) % alpha.len()])
                    .collect()
            })
            .collect();

        let present_needle = b"quantum_flux_calibration_sentinel";
        let absent_needle = b"absent_quartz_zenith_xeno_probe";
        let mut chunks: Vec<Vec<u8>> = Vec::with_capacity(NUM_CHUNKS);
        for idx in 0..NUM_CHUNKS {
            let mut doc = Vec::with_capacity(4_100);
            doc.extend_from_slice(format!("prose_{idx:05}: ").as_bytes());
            while doc.len() < 4_000 {
                doc.extend_from_slice(&vocab[(next_u64() as usize) % vocab.len()]);
                doc.push(b' ');
            }
            if idx == 700 || idx == 1_050 {
                doc.push(b' ');
                doc.extend_from_slice(present_needle);
                doc.push(b' ');
            }
            chunks.push(doc);
        }

        let build_pack = |threads: usize| -> Vec<u8> {
            let opts = PackWriteOptions {
                codec: test_codec(),
                zstd_level: 1,
                write_threads: threads,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: Some(DEFAULT_TARGET_FRAME_RAW_BYTES),
                ..PackWriteOptions::default()
            };
            let mut pb = ChunkPackBuilder::new([0x27u8; 16], opts);
            for ch in &chunks {
                pb.intern_chunk(ch).unwrap();
            }
            let mut out = Vec::new();
            pb.finish(&mut out).unwrap();
            out
        };

        let bytes_1t = build_pack(1);
        let bytes_4t = build_pack(4);
        assert_eq!(
            bytes_1t, bytes_4t,
            "1T and 4T adaptive 16 KiB prose packs must be bit-for-bit identical"
        );

        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(bytes_1t))).unwrap();
        let toc = reader.toc();
        assert!(
            toc.frames.len() >= 140,
            "expected adapted 16 KiB frames after 2 MiB, got only {} frames",
            toc.frames.len()
        );
        assert!(toc.frames[0].raw_len as usize >= 200 * 1024);
        let adapted_start = 16usize;
        let adapted_frames = &toc.frames[adapted_start..];
        assert!(!adapted_frames.is_empty());
        for f in adapted_frames {
            assert!(
                (f.raw_len as usize) <= ADAPTIVE_PROSE_FRAME_RAW_BYTES,
                "adapted frame raw_len {} exceeded 16 KiB",
                f.raw_len
            );
            assert_eq!(f.filter_off, 0);
            assert_eq!(f.filter_len, 0);
        }

        #[cfg(not(miri))]
        assert_ne!(
            toc.postscript.flags & PACK_FLAG_HAS_DICT,
            0,
            "adaptive 16 KiB prose pack > 4 MiB must automatically train a Zstd dictionary"
        );

        let meta = reader.read_posting_meta().unwrap().expect("PB02 meta");
        assert_eq!(meta.granularity, PackPostingGranularity::Frame);
        let pack_bloom = reader
            .read_pack_trigram_bloom()
            .unwrap()
            .expect("adaptive prose pack must emit TS03 pack bloom");
        let mut absent_hashes = Vec::new();
        crate::simd::trigram::extract_trigram_hashes(absent_needle, false, &mut absent_hashes);
        assert!(!pack_bloom.may_contain_hashes(&absent_hashes));
        assert!(
            crate::payload::search::pack_short_circuits_all(&reader, absent_needle, false).unwrap(),
            "absent q/x/z needle must short-circuit the entire pack"
        );

        assert!(
            !crate::payload::search::pack_short_circuits_all(&reader, present_needle, false)
                .unwrap(),
            "present sentinel needle must never be falsely pruned"
        );
        let hits =
            crate::payload::search::search_pack_chunks(&reader, present_needle, false).unwrap();
        assert_eq!(hits, vec![700, 1_050]);

        let sample_ids = [0u32, 350, 700, 1_050, (NUM_CHUNKS - 1) as u32];
        let got = reader.read_chunks(&sample_ids).unwrap();
        assert_eq!(got.len(), sample_ids.len());
        for &cid in &sample_ids {
            assert_eq!(got[&cid], chunks[cid as usize]);
        }
    }

    #[test]
    fn prepare_frame_chunk_groups_flat_and_btree_parity() {
        let mut builder = ChunkPackBuilder::new(
            [0xF4u8; 16],
            PackWriteOptions {
                codec: Codec::None,
                target_frame_raw_bytes: 512,
                enable_trigram_skip: false,
                compress_toc_lz4: false,
                ..PackWriteOptions::default()
            },
        );
        // Create 600 frames (>= 1 chunk per frame) so `frames > 4 * 128` can be tested.
        let mut all_cids = Vec::with_capacity(600);
        for i in 0..600u32 {
            let mut chunk = format!("frame_chunk_{i:04}_").into_bytes();
            chunk.resize(512, b'a' + (i % 26) as u8);
            all_cids.push(builder.intern_chunk(&chunk).unwrap());
        }
        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
        assert!(reader.toc().frames.len() >= 600);

        let btree_reference = |chunk_ids: &[u32]| {
            let mut by_frame: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
            for &cid in chunk_ids {
                let fid = reader.toc().chunks[cid as usize].frame_id;
                by_frame.entry(fid).or_default().push(cid);
            }
            let mut expected_groups = Vec::with_capacity(by_frame.len());
            let mut expected_ranges = Vec::with_capacity(by_frame.len());
            for (fid, mut cids) in by_frame {
                cids.sort_unstable();
                cids.dedup();
                expected_ranges.push(frame_byte_range(&reader.toc().frames[fid as usize]).unwrap());
                expected_groups.push((fid, cids));
            }
            (expected_groups, expected_ranges)
        };

        // 1. `< 128` chunks (BTreeMap path).
        let small_unsorted: Vec<u32> = (0..64u32).rev().chain(0..16u32).collect();
        let (fg1, r1, d1, td1) = reader.prepare_frame_chunk_groups(&small_unsorted).unwrap();
        let (eg1, er1) = btree_reference(&small_unsorted);
        assert_eq!(fg1, eg1);
        assert_eq!(r1, er1);
        assert!(d1.is_none() && !td1);

        // Build a second reader with fewer frames (<= 32 frames, >= 256 chunks) to exercise flat path.
        let mut flat_builder = ChunkPackBuilder::new(
            [0xF5u8; 16],
            PackWriteOptions {
                codec: Codec::None,
                target_frame_raw_bytes: 4096,
                enable_trigram_skip: false,
                compress_toc_lz4: false,
                ..PackWriteOptions::default()
            },
        );
        let mut dense_cids = Vec::with_capacity(300);
        for i in 0..300u32 {
            let mut chunk = format!("dense_{i:04}_").into_bytes();
            chunk.resize(300, b'k' + (i % 10) as u8);
            dense_cids.push(flat_builder.intern_chunk(&chunk).unwrap());
        }
        let mut flat_bytes = Vec::new();
        flat_builder.finish(&mut flat_bytes).unwrap();
        let flat_reader = ChunkPackReader::open(Arc::new(SliceReader::new(flat_bytes))).unwrap();
        assert!(flat_reader.toc().frames.len() <= 128 * 4);

        let flat_btree_ref = |chunk_ids: &[u32]| {
            let mut by_frame: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
            for &cid in chunk_ids {
                let fid = flat_reader.toc().chunks[cid as usize].frame_id;
                by_frame.entry(fid).or_default().push(cid);
            }
            let mut expected_groups = Vec::with_capacity(by_frame.len());
            let mut expected_ranges = Vec::with_capacity(by_frame.len());
            for (fid, mut cids) in by_frame {
                cids.sort_unstable();
                cids.dedup();
                expected_ranges
                    .push(frame_byte_range(&flat_reader.toc().frames[fid as usize]).unwrap());
                expected_groups.push((fid, cids));
            }
            (expected_groups, expected_ranges)
        };

        // 2. `>= 128` sorted unique chunks (flat path, no sort/dedup needed).
        let sorted_unique: Vec<u32> = dense_cids[..200].to_vec();
        let (fg2, r2, d2, td2) = flat_reader
            .prepare_frame_chunk_groups(&sorted_unique)
            .unwrap();
        let (eg2, er2) = flat_btree_ref(&sorted_unique);
        assert_eq!(fg2, eg2);
        assert_eq!(r2, er2);
        assert!(d2.is_none() && !td2);

        // 3. `>= 128` unsorted + duplicate chunks (flat path, `needs_sort` triggered).
        let mut unsorted_dup: Vec<u32> = dense_cids.iter().copied().rev().collect();
        unsorted_dup.extend_from_slice(&dense_cids[..80]);
        let (fg3, r3, d3, td3) = flat_reader
            .prepare_frame_chunk_groups(&unsorted_dup)
            .unwrap();
        let (eg3, er3) = flat_btree_ref(&unsorted_dup);
        assert_eq!(fg3, eg3);
        assert_eq!(r3, er3);
        assert!(d3.is_none() && !td3);

        // 4. Sparse `>= 128` chunks on many-frame pack (`frames > 4 * chunks`, BTreeMap path).
        let sparse_many: Vec<u32> = all_cids.iter().copied().step_by(4).take(128).collect();
        assert!(reader.toc().frames.len() > sparse_many.len() * 4);
        let (fg4, r4, d4, td4) = reader.prepare_frame_chunk_groups(&sparse_many).unwrap();
        let (eg4, er4) = btree_reference(&sparse_many);
        assert_eq!(fg4, eg4);
        assert_eq!(r4, er4);
        assert!(d4.is_none() && !td4);
    }

    #[cfg(not(miri))]
    fn make_edge_test_chunk(i: usize) -> [u8; EDGE_LEN] {
        let mut buf = [b'_'; EDGE_LEN];
        let head_tag = format!("H{i:06x}");
        buf[..7].copy_from_slice(head_tag.as_bytes());
        let tail_tag = format!("T{i:06x}");
        buf[EDGE_LEN - 7..].copy_from_slice(tail_tag.as_bytes());
        if i == 524_287 {
            buf[EDGE_LEN - 18..].copy_from_slice(b"CROSS_LEFT_T524287");
        } else if i == 524_288 {
            buf[..18].copy_from_slice(b"H524288CROSS_RIGHT");
        }
        buf
    }

    #[cfg(not(miri))]
    #[test]
    fn local_parallel_frame_scan_reads_ranges_per_worker_and_preserves_s3_batching() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct RecordingModeReader {
            data: Bytes,
            remote: bool,
            parallel_local: bool,
            range_calls: Mutex<Vec<Range<u64>>>,
            ranges_calls: Mutex<Vec<Vec<Range<u64>>>>,
            cancel_on_range: Option<(Arc<AtomicBool>, Arc<crate::hooks::AtomicCancelFlag>)>,
        }

        impl RecordingModeReader {
            fn new(data: Vec<u8>, remote: bool, parallel_local: bool) -> Self {
                Self {
                    data: Bytes::from(data),
                    remote,
                    parallel_local,
                    range_calls: Mutex::new(Vec::new()),
                    ranges_calls: Mutex::new(Vec::new()),
                    cancel_on_range: None,
                }
            }

            fn with_cancel_on_range(
                data: Vec<u8>,
                armed: Arc<AtomicBool>,
                cancel: Arc<crate::hooks::AtomicCancelFlag>,
            ) -> Self {
                Self {
                    data: Bytes::from(data),
                    remote: false,
                    parallel_local: true,
                    range_calls: Mutex::new(Vec::new()),
                    ranges_calls: Mutex::new(Vec::new()),
                    cancel_on_range: Some((armed, cancel)),
                }
            }

            fn take_range_calls(&self) -> Vec<Range<u64>> {
                std::mem::take(&mut *self.range_calls.lock().unwrap())
            }

            fn take_ranges_calls(&self) -> Vec<Vec<Range<u64>>> {
                std::mem::take(&mut *self.ranges_calls.lock().unwrap())
            }
        }

        impl RangeReader for RecordingModeReader {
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
                if let Some((armed, cancel)) = &self.cancel_on_range
                    && armed.load(Ordering::Acquire)
                {
                    cancel.cancel();
                }
                self.range_calls.lock().unwrap().push(range.clone());
                Ok(self.data.slice(range.start as usize..range.end as usize))
            }

            fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
                self.ranges_calls.lock().unwrap().push(ranges.to_vec());
                Ok(ranges
                    .iter()
                    .map(|r| self.data.slice(r.start as usize..r.end as usize))
                    .collect())
            }
        }

        let mut pb = ChunkPackBuilder::new_with_dict(
            [0xA3u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: 128 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: true,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        let mut cids = Vec::with_capacity(1_200);
        for i in 0..1_200u32 {
            let chunk = format!(
                "{{\"role\":\"assistant\",\"model\":\"claude-3-7-sonnet\",\"span\":\"{i:06}\",\"payload\":\"parallel local read test {}\"}}",
                "structured_observability_json_segment_".repeat(52)
            )
            .into_bytes();
            cids.push(pb.intern_chunk(&chunk).unwrap());
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let probe = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        let frame_count = probe.toc().frames.len();
        assert!(frame_count >= 6, "expected >= 6 frames, got {frame_count}");
        assert_ne!(probe.postscript().flags & PACK_FLAG_HAS_DICT, 0);
        assert!(
            probe
                .toc()
                .frames
                .iter()
                .filter(|f| f.codec == Codec::Zstd)
                .count()
                >= 6
        );
        assert!(
            probe
                .toc()
                .frames
                .iter()
                .any(|f| (f.flags & PACK_FRAME_FLAG_USES_DICT) != 0)
        );
        let expected_frame_ranges: Vec<Range<u64>> = probe
            .toc()
            .frames
            .iter()
            .map(|f| frame_byte_range(f).unwrap())
            .collect();

        // 1. Local reader (`supports_parallel_local_reads() == true`): issues per-frame `read_range`
        //    under `read_threads = 4` and matches `read_threads = 1` bit-for-bit.
        let rec_local = Arc::new(RecordingModeReader::new(pack_bytes.clone(), false, true));
        let pack_local = ChunkPackReader::open(rec_local.clone()).unwrap();
        rec_local.take_range_calls();
        rec_local.take_ranges_calls();

        let seq_chunks = pack_local
            .scan_chunks_in_frames_parallel_static_cancellable(
                &cids,
                1,
                None,
                || Ok(()),
                |_, cid, slice| Some((cid, slice.to_vec())),
            )
            .unwrap();
        assert_eq!(rec_local.take_ranges_calls().len(), 1);
        assert!(rec_local.take_range_calls().is_empty());

        let par_chunks = pack_local
            .scan_chunks_in_frames_parallel_static_cancellable(
                &cids,
                4,
                None,
                || Ok(()),
                |_, cid, slice| Some((cid, slice.to_vec())),
            )
            .unwrap();
        assert_eq!(par_chunks, seq_chunks);
        assert!(
            rec_local.take_ranges_calls().is_empty(),
            "parallel local chunk scan must not issue batched read_ranges"
        );
        let mut got_chunk_ranges = rec_local.take_range_calls();
        got_chunk_ranges.sort_by_key(|r| r.start);
        assert_eq!(got_chunk_ranges, expected_frame_ranges);

        let seq_frames = pack_local
            .scan_frames_parallel_static_cancellable(
                &cids,
                1,
                None,
                || Ok(()),
                |_, fid, decoded, fcids| Ok(Some((fid, decoded.to_vec(), fcids.to_vec()))),
            )
            .unwrap();
        assert_eq!(rec_local.take_ranges_calls().len(), 1);
        assert!(rec_local.take_range_calls().is_empty());

        let par_frames = pack_local
            .scan_frames_parallel_static_cancellable(
                &cids,
                4,
                None,
                || Ok(()),
                |_, fid, decoded, fcids| Ok(Some((fid, decoded.to_vec(), fcids.to_vec()))),
            )
            .unwrap();
        assert_eq!(par_frames, seq_frames);
        assert!(
            rec_local.take_ranges_calls().is_empty(),
            "parallel local frame scan must not issue batched read_ranges"
        );
        let mut got_frame_ranges = rec_local.take_range_calls();
        got_frame_ranges.sort_by_key(|r| r.start);
        assert_eq!(got_frame_ranges, expected_frame_ranges);

        // 1b. Preloaded TOC (`open_with_toc`, so `inline_dict_framed.is_none()`): exercises
        //     `has_trailing_dict == true` -> `self.load_decoder_dict()?` on the local parallel
        //     fast path under `read_threads = 4`.
        let rec_toc = Arc::new(RecordingModeReader::new(pack_bytes.clone(), false, true));
        let pack_toc = Arc::clone(&probe.toc);
        let reader_toc =
            ChunkPackReader::open_with_toc(Arc::clone(&rec_toc) as Arc<dyn RangeReader>, pack_toc)
                .unwrap();
        assert!(reader_toc.inline_dict_framed.is_none());
        let expected_dict_range = reader_toc.validated_dict_range().unwrap().unwrap();
        let mut expected_ranges_with_dict = expected_frame_ranges.clone();
        expected_ranges_with_dict.push(expected_dict_range);
        expected_ranges_with_dict.sort_by_key(|r| r.start);

        let toc_chunks = reader_toc
            .scan_chunks_in_frames_parallel_static_cancellable(
                &cids,
                4,
                None,
                || Ok(()),
                |_, cid, slice| Some((cid, slice.to_vec())),
            )
            .unwrap();
        assert_eq!(toc_chunks, seq_chunks);
        assert!(rec_toc.take_ranges_calls().is_empty());
        let mut got_toc_chunk_ranges = rec_toc.take_range_calls();
        got_toc_chunk_ranges.sort_by_key(|r| r.start);
        assert_eq!(got_toc_chunk_ranges, expected_ranges_with_dict);

        let toc_frames = reader_toc
            .scan_frames_parallel_static_cancellable(
                &cids,
                4,
                None,
                || Ok(()),
                |_, fid, decoded, fcids| Ok(Some((fid, decoded.to_vec(), fcids.to_vec()))),
            )
            .unwrap();
        assert_eq!(toc_frames, seq_frames);
        assert!(rec_toc.take_ranges_calls().is_empty());
        let mut got_toc_frame_ranges = rec_toc.take_range_calls();
        got_toc_frame_ranges.sort_by_key(|r| r.start);
        assert_eq!(got_toc_frame_ranges, expected_frame_ranges);

        // 2. `SimulatedS3Reader::from_bytes` (`is_remote() == false`, `supports_parallel_local_reads() == false`):
        //    identical S3 waves/GETs/bytes under `read_threads = 4` and `read_threads = 1`.
        let open_sim_s3 = || {
            let s3 = Arc::new(SimulatedS3Reader::from_bytes(
                pack_bytes.clone(),
                SimulatedS3Config::default(),
            ));
            assert!(!s3.is_remote());
            assert!(!s3.supports_parallel_local_reads());
            let reader = ChunkPackReader::open(s3.clone()).unwrap();
            s3.reset_counters();
            s3.evict_all();
            (s3, reader)
        };
        let (s3_c1, p_c1) = open_sim_s3();
        let out_c1 = p_c1
            .scan_chunks_in_frames_parallel_static_cancellable(
                &cids,
                1,
                None,
                || Ok(()),
                |_, cid, slice| Some((cid, slice.to_vec())),
            )
            .unwrap();
        let (s3_c4, p_c4) = open_sim_s3();
        let out_c4 = p_c4
            .scan_chunks_in_frames_parallel_static_cancellable(
                &cids,
                4,
                None,
                || Ok(()),
                |_, cid, slice| Some((cid, slice.to_vec())),
            )
            .unwrap();
        assert_eq!(out_c4, seq_chunks);
        assert_eq!(out_c4, out_c1);
        assert_eq!(s3_c4.counters(), s3_c1.counters());
        assert_eq!(s3_c4.counters().waves, 1);

        let (s3_f1, p_f1) = open_sim_s3();
        let out_f1 = p_f1
            .scan_frames_parallel_static_cancellable(
                &cids,
                1,
                None,
                || Ok(()),
                |_, fid, decoded, fcids| Ok(Some((fid, decoded.to_vec(), fcids.to_vec()))),
            )
            .unwrap();
        let (s3_f4, p_f4) = open_sim_s3();
        let out_f4 = p_f4
            .scan_frames_parallel_static_cancellable(
                &cids,
                4,
                None,
                || Ok(()),
                |_, fid, decoded, fcids| Ok(Some((fid, decoded.to_vec(), fcids.to_vec()))),
            )
            .unwrap();
        assert_eq!(out_f4, seq_frames);
        assert_eq!(out_f4, out_f1);
        assert_eq!(s3_f4.counters(), s3_f1.counters());
        assert_eq!(s3_f4.counters().waves, 1);

        // 3. Remote reader (`is_remote() == true`, `supports_parallel_local_reads() == false`):
        //    issues a single coalesced `read_ranges` wave and zero `read_range` calls.
        let rec_remote = Arc::new(RecordingModeReader::new(pack_bytes.clone(), true, false));
        let pack_remote =
            ChunkPackReader::open_with_tail_hint(rec_remote.clone(), Some(256)).unwrap();
        rec_remote.take_range_calls();
        rec_remote.take_ranges_calls();

        let remote_chunks = pack_remote
            .scan_chunks_in_frames_parallel_static_cancellable(
                &cids,
                4,
                None,
                || Ok(()),
                |_, cid, slice| Some((cid, slice.to_vec())),
            )
            .unwrap();
        assert_eq!(remote_chunks, seq_chunks);
        assert!(rec_remote.take_range_calls().is_empty());
        let remote_chunk_waves = rec_remote.take_ranges_calls();
        assert_eq!(remote_chunk_waves.len(), 1);
        assert!(remote_chunk_waves[0].len() < frame_count);

        let remote_frames = pack_remote
            .scan_frames_parallel_static_cancellable(
                &cids,
                4,
                None,
                || Ok(()),
                |_, fid, decoded, fcids| Ok(Some((fid, decoded.to_vec(), fcids.to_vec()))),
            )
            .unwrap();
        assert_eq!(remote_frames, seq_frames);
        assert!(rec_remote.take_range_calls().is_empty());
        let remote_frame_waves = rec_remote.take_ranges_calls();
        assert_eq!(remote_frame_waves.len(), 1);
        assert!(remote_frame_waves[0].len() < frame_count);

        // 4. Mid-scan cancellation (deterministic, race-free): arm after `open` so every
        //    `read_range` inside workers calls `cancel.cancel()`. With `>= 6` frames and
        //    `4` workers, at least one frame runs after an earlier `read_range` returns.
        let armed1 = Arc::new(AtomicBool::new(false));
        let cancel1_flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
        let cancel1: Arc<dyn CancelFlag> = Arc::clone(&cancel1_flag) as Arc<dyn CancelFlag>;
        let rec_cancel1 = Arc::new(RecordingModeReader::with_cancel_on_range(
            pack_bytes.clone(),
            Arc::clone(&armed1),
            cancel1_flag,
        ));
        let pack_cancel1 = ChunkPackReader::open(rec_cancel1).unwrap();
        assert!(pack_cancel1.inline_dict_framed.is_some());
        armed1.store(true, Ordering::Release);
        let err1 = pack_cancel1
            .scan_chunks_in_frames_parallel_static_cancellable(
                &cids,
                4,
                Some(&cancel1),
                || Ok(()),
                |_, cid, _| Some(cid),
            )
            .unwrap_err();
        assert!(matches!(err1, FormatError::Cancelled));

        let armed2 = Arc::new(AtomicBool::new(false));
        let cancel2_flag = Arc::new(crate::hooks::AtomicCancelFlag::new());
        let cancel2: Arc<dyn CancelFlag> = Arc::clone(&cancel2_flag) as Arc<dyn CancelFlag>;
        let rec_cancel2 = Arc::new(RecordingModeReader::with_cancel_on_range(
            pack_bytes,
            Arc::clone(&armed2),
            cancel2_flag,
        ));
        let pack_cancel2 = ChunkPackReader::open(rec_cancel2).unwrap();
        assert!(pack_cancel2.inline_dict_framed.is_some());
        armed2.store(true, Ordering::Release);
        let err2 = pack_cancel2
            .scan_frames_parallel_static_cancellable(
                &cids,
                4,
                Some(&cancel2),
                || Ok(()),
                |_, fid, _, _| Ok(Some(fid)),
            )
            .unwrap_err();
        assert!(matches!(err2, FormatError::Cancelled));
    }

    #[test]
    fn frame64_caps_chat_frames_and_preserves_16kib_adaptive_prose() {
        // 1. Parsing `frame64` sets `Frame` granularity + `Some(64 * 1024)` cap.
        let (gran, cap, _label) = PackPostingGranularity::parse_mode("frame64");
        assert_eq!(gran, PackPostingGranularity::Frame);
        assert_eq!(cap, Some(64 * 1024));

        // 2. High-entropy chat-like 3 KiB chunks (density < MAX_TRIGRAM_DENSITY_DEFAULT):
        //    under `frame64` (start target 256 KiB, capped to 64 KiB), frames stay <= 64 KiB
        //    while `posting_granularity == Frame`.
        let mut rng_state = 0xf64a_1234_5678_9abcu64;
        let mut next_u64 = || {
            rng_state ^= rng_state << 13;
            rng_state ^= rng_state >> 7;
            rng_state ^= rng_state << 17;
            rng_state
        };
        let chat_vocab: Vec<Vec<u8>> = (0..180usize)
            .map(|i| format!("tok{i:03}_").into_bytes())
            .collect();
        let mut chat_opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 1,
            target_frame_raw_bytes: 256 * 1024,
            enable_trigram_skip: true,
            posting_granularity: gran,
            max_frame_raw_bytes_cap: cap,
            write_threads: 1,
            ..PackWriteOptions::default()
        };
        let mut chat_pb = ChunkPackBuilder::new([0xF6u8; 16], chat_opts);
        for i in 0..80u32 {
            let mut msg = format!("chat_turn_{i:04}: ").into_bytes();
            while msg.len() < 3_072 {
                msg.extend_from_slice(&chat_vocab[(next_u64() as usize) % chat_vocab.len()]);
            }
            chat_pb.intern_chunk(&msg).unwrap();
        }
        let mut chat_bytes = Vec::new();
        chat_pb.finish(&mut chat_bytes).unwrap();
        let chat_r = ChunkPackReader::open(Arc::new(SliceReader::new(chat_bytes))).unwrap();
        let chat_meta = chat_r.read_posting_meta().unwrap().unwrap();
        assert_eq!(chat_meta.granularity, PackPostingGranularity::Frame);
        assert!(chat_r.toc().frames.len() >= 4);
        for fe in &chat_r.toc().frames {
            assert!(
                fe.raw_len <= 64 * 1024 + 4096,
                "frame64 expected chat frame <= ~64 KiB, got {}",
                fe.raw_len
            );
        }

        // 3. Adaptive prose (>2 MiB of low-density high-trigram-count English-like prose):
        //    even under `frame64`, adaptive prose shrinks frames down to ~16 KiB!
        let prose_vocab: Vec<Vec<u8>> = (0..1_800usize)
            .map(|_| {
                let alpha = b"abcdefghijklmnoprstuvwy";
                let wlen = 5 + (next_u64() as usize % 3);
                (0..wlen)
                    .map(|_| alpha[(next_u64() as usize) % alpha.len()])
                    .collect()
            })
            .collect();
        chat_opts.target_frame_raw_bytes = 256 * 1024;
        let mut prose_pb = ChunkPackBuilder::new([0xF7u8; 16], chat_opts);
        for idx in 0..900usize {
            let mut doc = format!("prose_{idx:04}: ").into_bytes();
            while doc.len() < 4_000 {
                doc.extend_from_slice(&prose_vocab[(next_u64() as usize) % prose_vocab.len()]);
                doc.push(b' ');
            }
            prose_pb.intern_chunk(&doc).unwrap();
        }
        let mut prose_bytes = Vec::new();
        prose_pb.finish(&mut prose_bytes).unwrap();
        let prose_r = ChunkPackReader::open(Arc::new(SliceReader::new(prose_bytes))).unwrap();
        let tail_frames = &prose_r.toc().frames[prose_r.toc().frames.len() / 2..];
        let avg_tail_raw: usize = tail_frames
            .iter()
            .map(|f| f.raw_len as usize)
            .sum::<usize>()
            / tail_frames.len();
        assert!(
            avg_tail_raw <= 24 * 1024,
            "adaptive prose under frame64 must still shrink to ~16 KiB, got avg {avg_tail_raw}"
        );
    }

    #[test]
    fn append_indexed_chunk_no_dedup_repack_roundtrip_all_modes() {
        // Source pack has sequential chunks including two identical chunks and multi-chunk boundaries.
        let mut src_pb = ChunkPackBuilder::new(
            [0xA1u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                target_frame_raw_bytes: 256,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Frame,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        src_pb.enable_boundary_tracking();
        let payloads: Vec<Vec<u8>> = vec![
            b"first_chunk_alpha_beta_prefix_".to_vec(),
            b"boundary_right_tail_gamma_0001".to_vec(),
            b"duplicate_literal_payload_value_shared_across_cids".to_vec(),
            b"bypass_like_unindexed_raw_marker_99".to_vec(),
            b"duplicate_literal_payload_value_shared_across_cids".to_vec(),
            b"final_indexed_chunk_sigma_omega".to_vec(),
        ];
        // Build via append_indexed_chunk_no_dedup + mark_boundary_chunk + append_raw_bypass_with_edge.
        let cid0 = src_pb.append_indexed_chunk_no_dedup(&payloads[0]).unwrap();
        src_pb.mark_boundary_chunk(cid0);
        let cid1 = src_pb.append_indexed_chunk_no_dedup(&payloads[1]).unwrap();
        src_pb.mark_boundary_chunk(cid1);
        let cid2 = src_pb.append_indexed_chunk_no_dedup(&payloads[2]).unwrap();
        let cid3 = src_pb
            .append_raw_bypass_with_edge(&payloads[3], false)
            .unwrap();
        let cid4 = src_pb.append_indexed_chunk_no_dedup(&payloads[4]).unwrap();
        let cid5 = src_pb.append_indexed_chunk_no_dedup(&payloads[5]).unwrap();
        assert_eq!([cid0, cid1, cid2, cid3, cid4, cid5], [0, 1, 2, 3, 4, 5]);
        let mut src_bytes = Vec::new();
        src_pb.finish(&mut src_bytes).unwrap();
        let src_r = ChunkPackReader::open(Arc::new(SliceReader::new(src_bytes))).unwrap();
        assert_eq!(src_r.toc().chunks.len(), 6);
        assert!(src_r.toc().frames_contiguous());
        let src_edges = src_r.read_edge_table().unwrap();
        let src_unindexed: std::collections::HashSet<u32> =
            src_r.unindexed_frame_ids().unwrap().into_iter().collect();
        let is_edge = |(h, t): &(Vec<u8>, Vec<u8>)| !h.is_empty() || !t.is_empty();

        for (label, mode) in [
            ("frame", PackPostingGranularity::Frame),
            ("frame64", PackPostingGranularity::Frame),
            ("block16", PackPostingGranularity::Block16),
            ("hybrid", PackPostingGranularity::Hybrid),
            ("chunk", PackPostingGranularity::Chunk),
        ] {
            let cap = (label == "frame64").then_some(64 * 1024);
            let mut pb = ChunkPackBuilder::new(
                [0xA2u8; 16],
                PackWriteOptions {
                    codec: test_codec(),
                    zstd_level: 1,
                    target_frame_raw_bytes: 64,
                    enable_trigram_skip: true,
                    posting_granularity: mode,
                    max_frame_raw_bytes_cap: cap,
                    write_threads: 1,
                    ..PackWriteOptions::default()
                },
            );
            pb.enable_boundary_tracking();
            for cid in 0..6u32 {
                let bytes = src_r.read_chunks(&[cid]).unwrap().remove(&cid).unwrap();
                let is_bypass = src_unindexed.contains(&src_r.toc().chunks[cid as usize].frame_id);
                let has_edge = is_edge(&src_edges[cid as usize]);
                let new_cid = if is_bypass {
                    pb.append_raw_bypass_with_edge(&bytes, has_edge).unwrap()
                } else {
                    let c = pb.append_indexed_chunk_no_dedup(&bytes).unwrap();
                    if has_edge {
                        pb.mark_boundary_chunk(c);
                    }
                    c
                };
                assert_eq!(new_cid, cid, "{label}: chunk_id must be preserved 1:1");
            }
            let mut out = Vec::new();
            pb.finish(&mut out).unwrap();
            let r = ChunkPackReader::open(Arc::new(SliceReader::new(out))).unwrap();
            assert!(r.toc().frames_contiguous(), "{label}: frames_contiguous");
            assert_eq!(r.toc().chunks.len(), 6);
            assert_ne!(
                cid2, cid4,
                "{label}: identical chunks must NOT be deduplicated"
            );
            for (cid, expected) in payloads.iter().enumerate() {
                let cid_u32 = cid as u32;
                assert_eq!(
                    r.read_chunks(&[cid_u32]).unwrap()[&cid_u32].as_slice(),
                    expected.as_slice()
                );
            }
            let edges = r.read_edge_table().unwrap();
            assert!(is_edge(&edges[0]));
            assert!(is_edge(&edges[1]));
            assert!(!is_edge(&edges[2]));
            assert!(!is_edge(&edges[3]));
            let meta = r.read_posting_meta().unwrap().unwrap();
            assert_eq!(meta.granularity, mode);
            assert!(
                !r.unindexed_frame_ids().unwrap().is_empty(),
                "{label}: bypass frame must stay unindexed"
            );
        }
    }

    #[test]
    fn pb02_oversized_bucket_rejected_before_io() {
        // Build a pack, then splice an >MAX_POSTING_BUCKET_STORED_BYTES dummy posting section
        // and TS03 bucket_offsets window, wrapped in a range-recording reader. Reading trigram
        // meta or posting buckets must fail with BoundsExceeded BEFORE issuing any read inside
        // `[posting_off .. posting_off + posting_len)`.
        let mut pb = ChunkPackBuilder::new(
            [0xB1u8; 16],
            PackWriteOptions {
                codec: Codec::None,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Frame,
                compress_toc_lz4: false,
                emit_hash_table: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        pb.enable_boundary_tracking();
        pb.intern_chunk(b"oversized_bucket_rejection_sentinel_payload_0123456789")
            .unwrap();
        let mut base = Vec::new();
        pb.finish(&mut base).unwrap();

        let base_r = ChunkPackReader::open(Arc::new(SliceReader::new(base.clone()))).unwrap();
        let ps = *base_r.postscript();
        assert!(ps.posting_len > 0 && ps.trigram_len > 0);
        let old_posting_off = (ps.trigram_off - u64::from(ps.posting_len)) as usize;
        let old_toc_off = base.len() - ps.toc_stored_len as usize;
        assert_eq!(
            ps.trigram_off as usize + ps.trigram_len as usize,
            old_toc_off
        );
        let meta = base_r.read_posting_meta().unwrap().unwrap();
        let nb = meta.num_buckets;

        let oversized_len = (MAX_POSTING_BUCKET_STORED_BYTES + 1) as u32;
        let mut bad_offsets = vec![0u32; usize::from(nb) + 1];
        for off in bad_offsets.iter_mut().skip(1) {
            *off = oversized_len;
        }
        let mut raw_body = Vec::new();
        for off in &bad_offsets {
            raw_body.extend_from_slice(&off.to_le_bytes());
        }
        raw_body.extend_from_slice(&0u32.to_le_bytes()); // unindexed_count = 0
        let mut sec = Vec::new();
        sec.extend_from_slice(&PACK_TRIGRAM_V3_MAGIC);
        sec.extend_from_slice(&0u16.to_le_bytes());
        sec.push(PackPostingGranularity::Frame as u8);
        sec.push(0u8);
        sec.extend_from_slice(&0u32.to_le_bytes()); // edge_bytes = 0
        sec.extend_from_slice(&0u32.to_le_bytes()); // pack_bloom_bytes = 0
        sec.extend_from_slice(&meta.unit_count.to_le_bytes());
        sec.extend_from_slice(&nb.to_le_bytes());
        sec.extend_from_slice(&0u16.to_le_bytes());
        sec.extend_from_slice(&(raw_body.len() as u32).to_le_bytes());
        sec.extend_from_slice(&raw_body);
        sec.extend_from_slice(&crc32c::crc32c(&sec).to_le_bytes());

        // Reassemble: prefix up to posting_off | oversized posting zeroes | new TS03 | TOC | postscript
        let old_toc = &base[old_toc_off..base.len() - PACK_POSTSCRIPT_LEN];
        let mut patched = base[..old_posting_off].to_vec();
        let new_posting_off = patched.len() as u64;
        patched.resize(patched.len() + oversized_len as usize, 0);
        let new_trigram_off = patched.len() as u64;
        patched.extend_from_slice(&sec);
        patched.extend_from_slice(old_toc);
        let mut new_ps = ps;
        new_ps.posting_len = oversized_len;
        new_ps.trigram_off = new_trigram_off;
        new_ps.trigram_len = sec.len() as u32;
        patched.extend_from_slice(&new_ps.encode());

        struct RecordingReader {
            data: Bytes,
            ranges: Mutex<Vec<Range<u64>>>,
        }
        impl RangeReader for RecordingReader {
            fn file_len(&self) -> u64 {
                self.data.len() as u64
            }
            fn is_remote(&self) -> bool {
                true
            }
            fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
                self.ranges.lock().unwrap().push(range.clone());
                Ok(self.data.slice(range.start as usize..range.end as usize))
            }
        }
        let rec = Arc::new(RecordingReader {
            data: Bytes::from(patched),
            ranges: Mutex::new(Vec::new()),
        });
        let reader = ChunkPackReader::open_with_tail_hint(rec.clone(), Some(4096)).unwrap();
        rec.ranges.lock().unwrap().clear();

        let err = reader.load_posting_buckets(&[0]).unwrap_err();
        assert!(matches!(err, FormatError::BoundsExceeded { .. }));
        let posting_range = new_posting_off..(new_posting_off + u64::from(oversized_len));
        for r in rec.ranges.lock().unwrap().iter() {
            assert!(
                r.end <= posting_range.start || r.start >= posting_range.end,
                "oversized PB02 bucket must be rejected before issuing posting I/O (saw read {r:?} overlapping {posting_range:?})"
            );
        }
    }

    #[test]
    fn ts03_asymmetric_trigram_posting_len_rejected_at_open() {
        let mut pb = ChunkPackBuilder::new(
            [0xB2u8; 16],
            PackWriteOptions {
                codec: Codec::None,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Frame,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        pb.intern_chunk(b"asymmetric_postscript_validation_payload_0123456789")
            .unwrap();
        let mut base = Vec::new();
        pb.finish(&mut base).unwrap();
        let ps = *ChunkPackReader::open(Arc::new(SliceReader::new(base.clone())))
            .unwrap()
            .postscript();
        assert!(ps.trigram_len > 0 && ps.posting_len > 0);

        let rewrite_ps = |ps_bad: PackPostscript| -> Vec<u8> {
            let mut out = base[..base.len() - PACK_POSTSCRIPT_LEN].to_vec();
            out.extend_from_slice(&ps_bad.encode());
            out
        };

        // 1. trigram_len > 0, posting_len == 0 -> Corrupt at open.
        let mut ps_no_posting = ps;
        ps_no_posting.posting_len = 0;
        ps_no_posting.flags &= !PACK_FLAG_HAS_POSTING;
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(rewrite_ps(ps_no_posting)))),
            Err(FormatError::Corrupt { .. })
        ));

        // 2. trigram_len == 0, posting_len > 0 -> Corrupt at open.
        let mut ps_no_trigram = ps;
        ps_no_trigram.trigram_off = 0;
        ps_no_trigram.trigram_len = 0;
        ps_no_trigram.flags &= !PACK_FLAG_HAS_TRIGRAM;
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(rewrite_ps(ps_no_trigram)))),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn pack_toc_shares_edge_table_and_dict_cache_across_readers() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingReader {
            data: Bytes,
            reads: AtomicUsize,
        }
        impl RangeReader for CountingReader {
            fn file_len(&self) -> u64 {
                self.data.len() as u64
            }
            fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                Ok(self.data.slice(range.start as usize..range.end as usize))
            }
            fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
                self.reads.fetch_add(ranges.len(), Ordering::SeqCst);
                Ok(ranges
                    .iter()
                    .map(|r| self.data.slice(r.start as usize..r.end as usize))
                    .collect())
            }
        }

        let mut pb = ChunkPackBuilder::new_with_dict(
            [0xE7u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: 64 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Chunk,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );
        pb.enable_boundary_tracking();
        let mut min_expected = u32::MAX;
        let mut dict_cids = Vec::new();
        for i in 0..1_200u32 {
            let chunk = format!(
                "{{\"role\":\"assistant\",\"model\":\"gpt-4o\",\"idx\":\"{i:05}\",\"body\":\"{}\"}}",
                "shared_pack_toc_edge_and_dict_cache_segment_".repeat(52 + (i as usize % 5))
            )
            .into_bytes();
            min_expected = min_expected.min(chunk.len() as u32);
            let cid = pb.intern_chunk(&chunk).unwrap();
            dict_cids.push(cid);
        }
        for pair in dict_cids.windows(2) {
            pb.mark_boundary_chunks(pair);
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        let pack_data = Bytes::from(pack_bytes);

        let rr_toc = Arc::new(CountingReader {
            data: pack_data.clone(),
            reads: AtomicUsize::new(0),
        });
        let (toc, _) = PackToc::read_from_with_hint(rr_toc.as_ref(), None).unwrap();
        assert!(toc.postscript.edge_table_len > 0);
        assert_ne!(toc.postscript.flags & PACK_FLAG_HAS_DICT, 0);
        assert_eq!(toc.min_chunk_raw_len, min_expected);
        let mem_before = toc.memory_bytes();

        let rr1 = Arc::new(CountingReader {
            data: pack_data.clone(),
            reads: AtomicUsize::new(0),
        });
        let rr2 = Arc::new(CountingReader {
            data: pack_data,
            reads: AtomicUsize::new(0),
        });
        let r1 = ChunkPackReader::open_with_toc(rr1.clone(), Arc::clone(&toc)).unwrap();
        let r2 = ChunkPackReader::open_with_toc(rr2.clone(), Arc::clone(&toc)).unwrap();

        let et1 = r1.read_edge_table_flat().unwrap();
        assert!(rr1.reads.load(Ordering::SeqCst) > 0);
        assert_eq!(rr2.reads.load(Ordering::SeqCst), 0);

        let et2 = r2.read_edge_table_flat().unwrap();
        assert_eq!(
            rr2.reads.load(Ordering::SeqCst),
            0,
            "second reader must reuse PackToc edge_table_cache with 0 reads"
        );
        assert!(Arc::ptr_eq(&et1, &et2));

        // Also verify Zstd decoder dict cache is shared on PackToc.
        let d1 = r1.load_decoder_dict().unwrap().expect("pack has Zstd dict");
        let reads_before_d2 = rr2.reads.load(Ordering::SeqCst);
        let d2 = r2.load_decoder_dict().unwrap().expect("pack has Zstd dict");
        assert_eq!(
            rr2.reads.load(Ordering::SeqCst),
            reads_before_d2,
            "second reader must reuse PackToc dict_cache with 0 reads"
        );
        assert!(Arc::ptr_eq(&d1, &d2));

        let mem_after = toc.memory_bytes();
        assert!(
            mem_after > mem_before,
            "PackToc::memory_bytes must account for cached edge_table and dict"
        );
        let dbg = format!("{toc:?}");
        assert!(dbg.contains("dict_loaded: true"));
        assert!(dbg.contains("edge_table_loaded: true"));
        assert!(dbg.contains(&format!("min_chunk_raw_len: {min_expected}")));

        let cloned = (*toc).clone();
        assert_eq!(cloned, *toc);
        assert!(cloned.edge_table_cache.get().is_some());
        assert!(cloned.dict_cache.get().is_some());
    }

    #[test]
    fn parse_mode_supports_16k_modes_and_enables_dict() {
        assert_eq!(
            PackPostingGranularity::parse_mode("frame16"),
            (PackPostingGranularity::Frame, Some(16 * 1024), "frame16")
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("block16_16"),
            (
                PackPostingGranularity::Block16,
                Some(16 * 1024),
                "block16_16"
            )
        );
        assert_eq!(
            PackPostingGranularity::parse_mode("chunk16"),
            (PackPostingGranularity::Chunk, Some(16 * 1024), "chunk16")
        );

        let (granularity, cap, label) = PackPostingGranularity::parse_mode("chunk16");
        assert_eq!(label, "chunk16");
        let opts = PackWriteOptions {
            codec: Codec::Zstd,
            zstd_level: 1,
            target_frame_raw_bytes: cap.unwrap_or(256 * 1024),
            max_frame_raw_bytes_cap: cap,
            enable_trigram_skip: true,
            posting_granularity: granularity,
            compress_toc_lz4: false,
            write_threads: 1,
            ..PackWriteOptions::default()
        };
        let mut cursor = Cursor::new(Vec::new());
        let mut pb = ChunkPackBuilder::new_streaming([0xF1u8; 16], opts, &mut cursor).unwrap();
        // Feed > 2 MiB of repetitive JSON chunks so dict training runs and produces a Zstd dict.
        for i in 0..4_500u32 {
            let chunk = format!(
                "{{\"role\":\"assistant\",\"model\":\"gpt-4o\",\"trace\":\"{i:06}\",\"payload\":\"{}\"}}",
                "structured_json_repeated_field_value_segment_".repeat(10)
            );
            pb.intern_chunk(chunk.as_bytes()).unwrap();
        }
        let (_, stats) = pb.finish_into_inner().unwrap();
        let pack_bytes = cursor.into_inner();
        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
        assert_eq!(reader.postscript().chunk_count, stats.chunk_count);
        for frame in &reader.toc().frames {
            assert!(
                frame.raw_len as usize <= 16 * 1024 + 1024,
                "frame raw_len {} unexpectedly large for 16 KiB cap",
                frame.raw_len
            );
        }
        #[cfg(not(miri))]
        assert_ne!(
            reader.postscript().flags & PACK_FLAG_HAS_DICT,
            0,
            "new_streaming with max_frame_raw_bytes_cap <= 32 KiB must train a Zstd dictionary"
        );
    }

    #[test]
    fn eb01_ts03_corrupt_offsets_and_empty_side_handling() {
        // 1. Empty head side (2-byte right boundary chunk) + non-empty tail side roundtrip & verify_full.
        let pack_id = [0xEBu8; 16];
        let opts = PackWriteOptions {
            codec: Codec::None,
            zstd_level: 0,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            posting_granularity: PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: Some(16 * 1024),
            compress_toc_lz4: false,
            write_threads: 1,
            emit_hash_table: false,
        };
        let mut pb = ChunkPackBuilder::new(pack_id, opts);
        pb.enable_boundary_tracking();
        for i in 0..40u32 {
            let s = format!("single_chunk_row_{i:03}_alpha_beta_gamma");
            let _ = pb.intern_chunk(s.as_bytes()).unwrap();
        }
        let cid_tail = pb
            .intern_chunk(format!("{}boundary_tail_token", "p".repeat(80)).as_bytes())
            .unwrap();
        let cid_head = pb.intern_chunk(b"xy").unwrap();
        pb.mark_boundary_chunks(&[cid_tail, cid_head]);
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        reader.verify_full(pack_id).unwrap();
        let ts = reader.trigram_section_cached().unwrap();
        let ep = ts.edge_posting.as_ref().expect("EB01 must be present");
        assert_eq!(ep.tail_meta.num_buckets, EB01_NUM_BUCKETS);
        assert_eq!(ep.head_meta.num_buckets, EB01_NUM_BUCKETS);
        assert_eq!(ep.min_middle_chunk_raw_len, u32::MAX);
        assert!(ep.tail_meta.bucket_offsets.last().copied().unwrap_or(0) > 0);
        assert_eq!(ep.head_meta.bucket_offsets, vec![0u32; 17]);

        let all_bids: Vec<u16> = (0..EB01_NUM_BUCKETS).collect();
        let (tail_b, head_b) = reader
            .load_edge_posting_buckets_both(&all_bids, &all_bids)
            .unwrap();
        assert_eq!(tail_b.len(), usize::from(EB01_NUM_BUCKETS));
        assert_eq!(head_b.len(), usize::from(EB01_NUM_BUCKETS));
        assert!(head_b.iter().all(|b| b.as_ref() == &PostingBucket::empty()));

        // 2. Corrupt EB01 TS03 directories are rejected by parse_trigram_section_v3.
        let ps = *reader.postscript();
        let main_meta = ts.posting_meta.as_ref().unwrap();
        let (edge_t, edge_h) = ts.edge_blooms.as_ref().unwrap();
        let pack_b = ts.pack_bloom.as_ref().unwrap();

        let build_eb01_ts03 = |edge_bytes_hdr: u32,
                               tail_base_rel: u32,
                               tail_nb: u16,
                               head_nb: u16,
                               head_base_rel: u32,
                               tail_offs: &[u32],
                               head_offs: &[u32],
                               extra_truncate: usize|
         -> Vec<u8> {
            let mut body = Vec::new();
            if edge_bytes_hdr > 0 {
                body.extend_from_slice(edge_t.as_bytes());
                body.extend_from_slice(edge_h.as_bytes());
            }
            body.extend_from_slice(pack_b.as_bytes());
            for &o in &main_meta.bucket_offsets {
                body.extend_from_slice(&o.to_le_bytes());
            }
            body.extend_from_slice(&0u32.to_le_bytes()); // unindexed_count
            body.extend_from_slice(&u32::MAX.to_le_bytes());
            body.extend_from_slice(&tail_base_rel.to_le_bytes());
            body.extend_from_slice(&tail_nb.to_le_bytes());
            body.extend_from_slice(&head_nb.to_le_bytes());
            body.extend_from_slice(&head_base_rel.to_le_bytes());
            for &o in tail_offs {
                body.extend_from_slice(&o.to_le_bytes());
            }
            for &o in head_offs {
                body.extend_from_slice(&o.to_le_bytes());
            }
            if extra_truncate > 0 {
                body.truncate(body.len().saturating_sub(extra_truncate));
            }
            let mut sec = Vec::new();
            sec.extend_from_slice(&PACK_TRIGRAM_V3_MAGIC);
            sec.extend_from_slice(&TS03_FLAG_HAS_EDGE_POSTING.to_le_bytes());
            sec.push(main_meta.granularity as u8);
            sec.push(0u8);
            sec.extend_from_slice(&edge_bytes_hdr.to_le_bytes());
            sec.extend_from_slice(&(pack_b.as_bytes().len() as u32).to_le_bytes());
            sec.extend_from_slice(&main_meta.unit_count.to_le_bytes());
            sec.extend_from_slice(&main_meta.num_buckets.to_le_bytes());
            sec.extend_from_slice(&0u16.to_le_bytes());
            sec.extend_from_slice(&(body.len() as u32).to_le_bytes());
            sec.extend_from_slice(&body);
            let crc = crc32c::crc32c(&sec);
            sec.extend_from_slice(&crc.to_le_bytes());
            sec
        };

        let splice_ts = |sec: &[u8]| -> ChunkPackReader {
            let old_off = ps.trigram_off as usize;
            let old_end = old_off + ps.trigram_len as usize;
            let toc_body_end = pack_bytes.len() - PACK_POSTSCRIPT_LEN;
            let mut patched = pack_bytes[..old_off].to_vec();
            patched.extend_from_slice(sec);
            let delta = (sec.len() as i64) - (ps.trigram_len as i64);
            patched.extend_from_slice(&pack_bytes[old_end..toc_body_end]);
            let mut ps_bad = ps;
            ps_bad.trigram_len = sec.len() as u32;
            if ps_bad.edge_table_len > 0 && ps_bad.edge_table_off >= old_end as u64 {
                ps_bad.edge_table_off = (ps_bad.edge_table_off as i64 + delta) as u64;
            }
            if ps_bad.dict_len > 0 && ps_bad.dict_off >= old_end as u64 {
                ps_bad.dict_off = (ps_bad.dict_off as i64 + delta) as u64;
            }
            patched.extend_from_slice(&ps_bad.encode());
            ChunkPackReader::open(Arc::new(SliceReader::new(patched))).unwrap()
        };

        let eb_len = edge_t.as_bytes().len() as u32;
        let t_offs = &ep.tail_meta.bucket_offsets;
        let h_offs = &ep.head_meta.bucket_offsets;

        // (a) TS03_FLAG_HAS_EDGE_POSTING with edge_bytes == 0 rejected.
        assert!(matches!(
            splice_ts(&build_eb01_ts03(
                0,
                ep.tail_base_rel,
                16,
                16,
                ep.head_base_rel,
                t_offs,
                h_offs,
                0
            ))
            .read_trigram_section_uncached(true),
            Err(FormatError::Corrupt { .. })
        ));
        // (b) Truncated EB01 directory rejected.
        assert!(matches!(
            splice_ts(&build_eb01_ts03(
                eb_len,
                ep.tail_base_rel,
                16,
                16,
                ep.head_base_rel,
                t_offs,
                h_offs,
                8
            ))
            .read_trigram_section_uncached(true),
            Err(FormatError::Corrupt { .. })
        ));
        // (c) Non-power-of-two bucket count rejected.
        assert!(matches!(
            splice_ts(&build_eb01_ts03(
                eb_len,
                ep.tail_base_rel,
                3,
                16,
                ep.head_base_rel,
                &[0; 4],
                h_offs,
                0
            ))
            .read_trigram_section_uncached(true),
            Err(FormatError::Corrupt { .. })
        ));
        // (d) Non-monotonic tail_offsets rejected.
        let mut non_mono = t_offs.clone();
        non_mono[1] = non_mono[2] + 1;
        assert!(matches!(
            splice_ts(&build_eb01_ts03(
                eb_len,
                ep.tail_base_rel,
                16,
                16,
                ep.head_base_rel,
                &non_mono,
                h_offs,
                0
            ))
            .read_trigram_section_uncached(true),
            Err(FormatError::Corrupt { .. })
        ));
        // (e) Mismatched tail_base_rel != main_end rejected.
        assert!(matches!(
            splice_ts(&build_eb01_ts03(
                eb_len,
                ep.tail_base_rel.saturating_sub(1),
                16,
                16,
                ep.head_base_rel,
                t_offs,
                h_offs,
                0
            ))
            .read_trigram_section_uncached(true),
            Err(FormatError::Corrupt { .. })
        ));
        // (f) Mismatched head_base_rel != tail_base_rel + tail_end rejected.
        assert!(matches!(
            splice_ts(&build_eb01_ts03(
                eb_len,
                ep.tail_base_rel,
                16,
                16,
                ep.head_base_rel + 1,
                t_offs,
                h_offs,
                0
            ))
            .read_trigram_section_uncached(true),
            Err(FormatError::Corrupt { .. })
        ));
        // (g) Mismatched head_base_rel + head_end != ps.posting_len rejected.
        let mut short_h = h_offs.clone();
        if let Some(last) = short_h.last_mut() {
            *last = 1;
        }
        assert!(matches!(
            splice_ts(&build_eb01_ts03(
                eb_len,
                ep.tail_base_rel,
                16,
                16,
                ep.head_base_rel,
                t_offs,
                &short_h,
                0
            ))
            .read_trigram_section_uncached(true),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[cfg(not(miri))]
    #[test]
    fn edge_table_640k_distinct_63byte_chunks_multi_frame_roundtrip_and_verify() {
        const N: usize = 640_000;
        let pack_id = [0xE7u8; 16];
        let opts = PackWriteOptions {
            codec: Codec::Lz4,
            ..PackWriteOptions::default()
        };
        let mut pb = ChunkPackBuilder::new(pack_id, opts);
        for i in 0..N {
            let chunk = make_edge_test_chunk(i);
            let cid = pb.intern_chunk(&chunk).unwrap();
            assert_eq!(cid, i as u32);
        }

        let mut pack_bytes = Vec::new();
        let stats = pb.finish(&mut pack_bytes).unwrap();
        assert_eq!(stats.chunk_count, N as u32);
        assert!(stats.edge_table_bytes > 0);

        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        let ps = reader.postscript();
        assert!(ps.edge_table_len > 0);

        // Inspect raw PF frame headers inside the EdgeTable section to confirm 2 PF frames.
        let et_start = ps.edge_table_off as usize;
        let et_end = et_start + ps.edge_table_len as usize;
        let et_bytes = &pack_bytes[et_start..et_end];
        let mut frame_pos = 0usize;
        let mut pf_raw_lens = Vec::new();
        while frame_pos < et_bytes.len() {
            assert_eq!(&et_bytes[frame_pos..frame_pos + 2], &PACK_FRAME_MAGIC);
            let raw_len = read_u32_le(et_bytes, frame_pos + 4) as usize;
            let stored_len = read_u32_le(et_bytes, frame_pos + 8) as usize;
            pf_raw_lens.push(raw_len);
            frame_pos += PACK_FRAME_HEADER_LEN + stored_len;
        }
        assert_eq!(frame_pos, et_bytes.len());
        assert_eq!(pf_raw_lens.len(), 2);
        assert_eq!(pf_raw_lens[0], 524_288 * MAX_EDGE_ENTRY_RAW_BYTES);
        assert_eq!(pf_raw_lens[1], (N - 524_288) * MAX_EDGE_ENTRY_RAW_BYTES);

        // Full verification must validate all EdgeTable frames and all data frames.
        reader.verify_full(pack_id).unwrap();

        let flat = reader.read_edge_table_flat().unwrap();
        assert_eq!(flat.len(), N);
        for cid in [0u32, 524_287, 524_288, (N - 1) as u32] {
            let expected = make_edge_test_chunk(cid as usize);
            assert_eq!(flat.head(cid), &expected);
            assert_eq!(flat.tail(cid), &expected);
        }

        // Cross-chunk substring search across the exact 524,287 / 524,288 PF frame split.
        let rows = vec![
            crate::payload::PayloadRefRow::Chunks(vec![(0, 524_286), (0, 524_287)]),
            crate::payload::PayloadRefRow::Chunks(vec![(0, 524_287), (0, 524_288)]),
        ];
        let bm = crate::payload::search::search_pack_rows(
            &reader,
            &rows,
            0,
            b"CROSS_LEFT_T524287H524288CROSS_RIGHT",
            false,
        )
        .unwrap();
        assert_eq!(bm.iter_ones().collect::<Vec<_>>(), vec![1]);
    }

    fn craft_pack_with_edge_table(chunk_count: u32, edge_table_bytes: &[u8]) -> Vec<u8> {
        let pack_id = [0xC0u8; 16];
        let mut data_frame = Vec::new();
        let data_info = write_framed_pack_frame(b"x", Codec::None, 0, 0, &mut data_frame).unwrap();
        let fe = FrameEntry {
            offset: PACK_HEADER_LEN as u64,
            stored_len: data_info.stored_len,
            raw_len: data_info.raw_len,
            codec: data_info.codec,
            flags: 0,
            dict_id: 0,
            first_chunk_id: 0,
            chunk_count,
            filter_off: 0,
            filter_len: 0,
            crc32c: data_info.crc32c,
        };
        let edge_chunks = vec![
            ChunkLoc {
                frame_id: 0,
                offset_in_frame: 0,
                raw_len: 1,
            };
            chunk_count as usize
        ];
        let toc_body = encode_pack_toc_soa(&[fe], &edge_chunks).unwrap();

        let edge_table_off = (PACK_HEADER_LEN + data_frame.len()) as u64;
        let edge_table_len = edge_table_bytes.len() as u32;
        let toc_raw_len = toc_body.len() as u32;
        let toc_stored_len = (toc_body.len() + PACK_POSTSCRIPT_LEN) as u32;
        let hdr = PackHeader {
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            pack_id,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
            reserved: 0,
        };
        let ps = PackPostscript {
            toc_stored_len,
            toc_raw_len,
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            pack_id,
            frame_count: 1,
            chunk_count,
            hash_table_off: 0,
            trigram_off: 0,
            trigram_len: 0,
            edge_table_len,
            edge_table_off,
            dict_off: 0,
            dict_len: 0,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
            posting_len: 0,
            toc_crc32c: crc32c::crc32c(&toc_body),
        };

        let mut out = Vec::with_capacity(
            PACK_HEADER_LEN
                + data_frame.len()
                + edge_table_bytes.len()
                + toc_body.len()
                + PACK_POSTSCRIPT_LEN,
        );
        out.extend_from_slice(&hdr.encode());
        out.extend_from_slice(&data_frame);
        out.extend_from_slice(edge_table_bytes);
        out.extend_from_slice(&toc_body);
        out.extend_from_slice(&ps.encode());
        out
    }

    #[test]
    fn edge_table_corrupt_multi_frame_truncated_extra_chunks_and_zero_byte_frames_rejected() {
        // 1. Small-pack (chunk_count = 4, max_frames = 1) checks:
        //    excessive frames (> max_frames), empty PF frame, non-zero PF flags.
        let mut two_frames_for_4 = Vec::new();
        write_framed_pack_frame_with_limit(
            &[0u8; 4],
            Codec::None,
            0,
            0,
            MAX_BLOCK_RAW_BYTES,
            &mut two_frames_for_4,
        )
        .unwrap();
        write_framed_pack_frame_with_limit(
            &[0u8; 4],
            Codec::None,
            0,
            0,
            MAX_BLOCK_RAW_BYTES,
            &mut two_frames_for_4,
        )
        .unwrap();
        let r_excess = ChunkPackReader::open(Arc::new(SliceReader::new(
            craft_pack_with_edge_table(4, &two_frames_for_4),
        )))
        .unwrap();
        assert!(matches!(
            r_excess.read_edge_table_flat(),
            Err(FormatError::BoundsExceeded { .. })
        ));

        let mut empty_pf = Vec::new();
        write_framed_pack_frame_with_limit(
            &[],
            Codec::None,
            0,
            0,
            MAX_BLOCK_RAW_BYTES,
            &mut empty_pf,
        )
        .unwrap();
        let r_empty = ChunkPackReader::open(Arc::new(SliceReader::new(
            craft_pack_with_edge_table(4, &empty_pf),
        )))
        .unwrap();
        assert!(matches!(
            r_empty.read_edge_table_flat(),
            Err(FormatError::Corrupt { .. })
        ));

        let mut bad_flags_pf = Vec::new();
        write_framed_pack_frame_with_limit(
            &[0u8; 8],
            Codec::None,
            0,
            0,
            MAX_BLOCK_RAW_BYTES,
            &mut bad_flags_pf,
        )
        .unwrap();
        bad_flags_pf[3] = 0x02;
        let bad_flags_crc =
            pack_frame_crc(&bad_flags_pf[0..12], &bad_flags_pf[PACK_FRAME_HEADER_LEN..]);
        bad_flags_pf[12..16].copy_from_slice(&bad_flags_crc.to_le_bytes());
        let r_bad_flags = ChunkPackReader::open(Arc::new(SliceReader::new(
            craft_pack_with_edge_table(4, &bad_flags_pf),
        )))
        .unwrap();
        assert!(matches!(
            r_bad_flags.read_edge_table_flat(),
            Err(FormatError::Corrupt { .. })
        ));

        let mut dict_flag_pf = Vec::new();
        write_framed_pack_frame_with_limit(
            &[0u8; 8],
            test_codec(),
            0,
            0,
            MAX_BLOCK_RAW_BYTES,
            &mut dict_flag_pf,
        )
        .unwrap();
        dict_flag_pf[3] = PACK_FRAME_FLAG_USES_DICT;
        let dict_flag_crc =
            pack_frame_crc(&dict_flag_pf[0..12], &dict_flag_pf[PACK_FRAME_HEADER_LEN..]);
        dict_flag_pf[12..16].copy_from_slice(&dict_flag_crc.to_le_bytes());
        let r_dict_flag = ChunkPackReader::open(Arc::new(SliceReader::new(
            craft_pack_with_edge_table(4, &dict_flag_pf),
        )))
        .unwrap();
        assert!(matches!(
            r_dict_flag.read_edge_table_flat(),
            Err(FormatError::Corrupt { .. })
        ));

        // 1b. Per-frame remaining raw budget (chunk_count = 500, max_total_raw = 64_000,
        //     compressed 1 MiB payload whose stored bytes fit in max_edge_table_stored_bytes(500))
        //     must fail BoundsExceeded before decompression.
        let mut oversized_raw = vec![0u8; 1024 * 1024];
        for (i, b) in oversized_raw[..2048].iter_mut().enumerate() {
            *b = (i.wrapping_mul(73) ^ (i >> 3)) as u8;
        }
        let mut oversized_raw_pf = Vec::new();
        write_framed_pack_frame_with_limit(
            &oversized_raw,
            test_codec(),
            0,
            1,
            MAX_BLOCK_RAW_BYTES,
            &mut oversized_raw_pf,
        )
        .unwrap();
        assert!(oversized_raw_pf.len() <= max_edge_table_stored_bytes(500));
        let r_oversized_raw = ChunkPackReader::open(Arc::new(SliceReader::new(
            craft_pack_with_edge_table(500, &oversized_raw_pf),
        )))
        .unwrap();
        assert!(matches!(
            r_oversized_raw.read_edge_table_flat(),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 2. Multi-frame (chunk_count = 524_288, max_frames = 2) checks:
        //    truncated 2nd frame, entry split across frames, extra chunks, missing chunks,
        //    excessive frames (3 > 2), and trailing empty 2nd frame.
        #[cfg(not(miri))]
        {
            const MULTI_CHUNKS: u32 = 524_288;
            let codec = test_codec();
            let mut f1_524287 = Vec::new();
            write_framed_pack_frame_with_limit(
                &vec![0u8; 524_287 * 2],
                codec,
                0,
                1,
                MAX_BLOCK_RAW_BYTES,
                &mut f1_524287,
            )
            .unwrap();

            // 2a. Truncated 2nd frame (payload truncated and header truncated).
            let mut f2_one_entry = Vec::new();
            write_framed_pack_frame_with_limit(
                &[0u8; 2],
                Codec::None,
                0,
                0,
                MAX_BLOCK_RAW_BYTES,
                &mut f2_one_entry,
            )
            .unwrap();

            let mut trunc_payload = f1_524287.clone();
            trunc_payload.extend_from_slice(&f2_one_entry[..f2_one_entry.len() - 1]);
            let r_trunc_payload = ChunkPackReader::open(Arc::new(SliceReader::new(
                craft_pack_with_edge_table(MULTI_CHUNKS, &trunc_payload),
            )))
            .unwrap();
            assert!(matches!(
                r_trunc_payload.read_edge_table_flat(),
                Err(FormatError::Corrupt { .. })
            ));

            let mut trunc_hdr = f1_524287.clone();
            trunc_hdr.extend_from_slice(&f2_one_entry[..8]);
            let r_trunc_hdr = ChunkPackReader::open(Arc::new(SliceReader::new(
                craft_pack_with_edge_table(MULTI_CHUNKS, &trunc_hdr),
            )))
            .unwrap();
            assert!(matches!(
                r_trunc_hdr.read_edge_table_flat(),
                Err(FormatError::Corrupt { .. })
            ));

            // 2b. Entry split across frame boundary (between head and tail, and mid-head).
            let mut split_head_tail_raw = vec![0u8; 524_287 * 2];
            split_head_tail_raw.extend_from_slice(&[2, b'a', b'b']);
            let mut split_et = Vec::new();
            write_framed_pack_frame_with_limit(
                &split_head_tail_raw,
                codec,
                0,
                1,
                MAX_BLOCK_RAW_BYTES,
                &mut split_et,
            )
            .unwrap();
            write_framed_pack_frame_with_limit(
                &[2, b'c', b'd'],
                Codec::None,
                0,
                0,
                MAX_BLOCK_RAW_BYTES,
                &mut split_et,
            )
            .unwrap();
            let r_split_ht = ChunkPackReader::open(Arc::new(SliceReader::new(
                craft_pack_with_edge_table(MULTI_CHUNKS, &split_et),
            )))
            .unwrap();
            assert!(matches!(
                r_split_ht.read_edge_table_flat(),
                Err(FormatError::Corrupt { .. })
            ));

            let mut split_mid_head_raw = vec![0u8; 524_287 * 2];
            split_mid_head_raw.extend_from_slice(&[3, b'a', b'b']);
            let mut split_mid_et = Vec::new();
            write_framed_pack_frame_with_limit(
                &split_mid_head_raw,
                codec,
                0,
                1,
                MAX_BLOCK_RAW_BYTES,
                &mut split_mid_et,
            )
            .unwrap();
            write_framed_pack_frame_with_limit(
                &[b'c', 0],
                Codec::None,
                0,
                0,
                MAX_BLOCK_RAW_BYTES,
                &mut split_mid_et,
            )
            .unwrap();
            let r_split_mh = ChunkPackReader::open(Arc::new(SliceReader::new(
                craft_pack_with_edge_table(MULTI_CHUNKS, &split_mid_et),
            )))
            .unwrap();
            assert!(matches!(
                r_split_mh.read_edge_table_flat(),
                Err(FormatError::Corrupt { .. })
            ));

            // 2c. Extra chunks beyond chunk_count (524_287 + 2 = 524_289 > 524_288).
            let mut extra_et = f1_524287.clone();
            write_framed_pack_frame_with_limit(
                &[0u8; 4],
                Codec::None,
                0,
                0,
                MAX_BLOCK_RAW_BYTES,
                &mut extra_et,
            )
            .unwrap();
            let r_extra = ChunkPackReader::open(Arc::new(SliceReader::new(
                craft_pack_with_edge_table(MULTI_CHUNKS, &extra_et),
            )))
            .unwrap();
            assert!(matches!(
                r_extra.read_edge_table_flat(),
                Err(FormatError::Corrupt { .. })
            ));

            // 2d. Missing chunks (524_280 + 5 = 524_285 < 524_288).
            let mut missing_et = Vec::new();
            write_framed_pack_frame_with_limit(
                &vec![0u8; 524_280 * 2],
                codec,
                0,
                1,
                MAX_BLOCK_RAW_BYTES,
                &mut missing_et,
            )
            .unwrap();
            write_framed_pack_frame_with_limit(
                &[0u8; 10],
                Codec::None,
                0,
                0,
                MAX_BLOCK_RAW_BYTES,
                &mut missing_et,
            )
            .unwrap();
            let r_missing = ChunkPackReader::open(Arc::new(SliceReader::new(
                craft_pack_with_edge_table(MULTI_CHUNKS, &missing_et),
            )))
            .unwrap();
            assert!(matches!(
                r_missing.read_edge_table_flat(),
                Err(FormatError::Corrupt { .. })
            ));

            // 2e. Excessive frames (3 frames when max_frames == 2).
            let mut three_frames = Vec::new();
            for _ in 0..3 {
                write_framed_pack_frame_with_limit(
                    &[0u8; 2],
                    Codec::None,
                    0,
                    0,
                    MAX_BLOCK_RAW_BYTES,
                    &mut three_frames,
                )
                .unwrap();
            }
            let r_three = ChunkPackReader::open(Arc::new(SliceReader::new(
                craft_pack_with_edge_table(MULTI_CHUNKS, &three_frames),
            )))
            .unwrap();
            assert!(matches!(
                r_three.read_edge_table_flat(),
                Err(FormatError::BoundsExceeded { .. })
            ));

            // 2f. Trailing empty 2nd PF frame after 524_288 valid entries.
            let mut trailing_empty = Vec::new();
            write_framed_pack_frame_with_limit(
                &vec![0u8; 524_288 * 2],
                codec,
                0,
                1,
                MAX_BLOCK_RAW_BYTES,
                &mut trailing_empty,
            )
            .unwrap();
            trailing_empty.extend_from_slice(&empty_pf);
            let r_trailing_empty = ChunkPackReader::open(Arc::new(SliceReader::new(
                craft_pack_with_edge_table(MULTI_CHUNKS, &trailing_empty),
            )))
            .unwrap();
            assert!(matches!(
                r_trailing_empty.read_edge_table_flat(),
                Err(FormatError::Corrupt { .. })
            ));
        }
    }

    #[test]
    fn chunk_pack_builder_streams_to_non_seekable_writer() {
        use crate::format::DYNAMIC_PACK_FLAGS;

        struct WriteOnlySink(Vec<u8>);
        impl Write for WriteOnlySink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let pack_id = [0xABu8; 16];
        let opts = PackWriteOptions {
            codec: Codec::Zstd,
            enable_trigram_skip: true,
            ..Default::default()
        };
        let mut pb =
            ChunkPackBuilder::new_streaming(pack_id, opts, WriteOnlySink(Vec::new())).unwrap();
        let mut expected = Vec::new();
        for i in 0..32u32 {
            let chunk =
                format!("stream-pack-chunk-{i:04}-payload-{}", "z".repeat(120)).into_bytes();
            let cid = pb.intern_chunk(&chunk).unwrap();
            expected.push((cid, chunk));
        }
        let (sink, stats) = pb.finish_into_inner().unwrap();
        assert_eq!(sink.0.len() as u64, stats.total_bytes);

        let hdr = PackHeader::decode(&sink.0[..PACK_HEADER_LEN]).unwrap();
        assert_eq!(hdr.flags, 0);
        assert_eq!(hdr.flags & DYNAMIC_PACK_FLAGS, 0);
        assert_eq!(hdr.pack_id, pack_id);

        let reader = ChunkPackReader::open(Arc::new(SliceReader::new(sink.0))).unwrap();
        reader.verify_full(pack_id).unwrap();
        let ps = reader.postscript();
        assert_eq!(ps.flags & STATIC_PACK_FLAGS, hdr.flags);
        assert_ne!(ps.flags & DYNAMIC_PACK_FLAGS, 0);

        let cids: Vec<u32> = expected.iter().map(|(cid, _)| *cid).collect();
        let got = reader.read_chunks(&cids).unwrap();
        for (cid, exp) in &expected {
            assert_eq!(got[cid].as_slice(), exp.as_slice());
        }
    }

    #[test]
    fn pack_header_rejects_dynamic_flag_bits_and_encrypted_mismatch() {
        use crate::format::{DYNAMIC_PACK_FLAGS, PACK_FLAG_ENCRYPTED};

        let pack_id = [0xCDu8; 16];
        let mut pb = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        pb.intern_chunk(b"pack-header-test-chunk-payload").unwrap();
        let mut valid = Vec::new();
        pb.finish(&mut valid).unwrap();

        // 1. Dynamic flag bit in PackHeader is rejected by PackHeader::decode, open, and verify_full.
        for bit in [
            PACK_FLAG_TOC_LZ4,
            PACK_FLAG_HAS_TRIGRAM,
            PACK_FLAG_HAS_DICT,
            PACK_FLAG_TOC_ZSTD,
            PACK_FLAG_HAS_POSTING,
            DYNAMIC_PACK_FLAGS,
        ] {
            let bad_hdr = PackHeader {
                format_version: FORMAT_VERSION,
                flags: bit,
                required_features: 0,
                pack_id,
                enc_envelope_offset: 0,
                enc_envelope_len: 0,
                reserved: 0,
            }
            .encode();
            assert!(matches!(
                PackHeader::decode(&bad_hdr),
                Err(FormatError::Corrupt { .. })
            ));

            let mut mutated = valid.clone();
            mutated[..PACK_HEADER_LEN].copy_from_slice(&bad_hdr);
            assert!(matches!(
                ChunkPackReader::open(Arc::new(SliceReader::new(mutated))),
                Err(FormatError::Corrupt { .. })
            ));
        }

        // 2. PackHeader with PACK_FLAG_ENCRYPTED is rejected with EncryptionRequired,
        // and open_with_tail_hint rejects PACK_FLAG_ENCRYPTED mismatch via tail hint <= PACK_HEADER_LEN.
        let enc_hdr = PackHeader {
            format_version: FORMAT_VERSION,
            flags: PACK_FLAG_ENCRYPTED,
            required_features: 0,
            pack_id,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
            reserved: 0,
        }
        .encode();
        assert!(matches!(
            PackHeader::decode(&enc_hdr),
            Err(FormatError::EncryptionRequired)
        ));

        let mut mutated_enc = valid.clone();
        mutated_enc[..PACK_HEADER_LEN].copy_from_slice(&enc_hdr);
        assert!(matches!(
            ChunkPackReader::open(Arc::new(SliceReader::new(mutated_enc.clone()))),
            Err(FormatError::EncryptionRequired)
        ));

        // With small tail_hint (only PackPostscript read on open), verify_full still catches header mismatch.
        let reader = ChunkPackReader::open_with_tail_hint(
            Arc::new(SliceReader::new(mutated_enc)),
            Some(PACK_POSTSCRIPT_LEN as u32),
        )
        .unwrap();
        assert!(matches!(
            reader.verify_full(pack_id),
            Err(FormatError::EncryptionRequired)
        ));

        // 3. Static flag mismatch when header has 0 but postscript has PACK_FLAG_ENCRYPTED.
        let ps_start = valid.len() - PACK_POSTSCRIPT_LEN;
        let mut ps = PackPostscript::decode(&valid[ps_start..]).unwrap();
        ps.flags |= PACK_FLAG_ENCRYPTED;
        assert!(matches!(
            PackPostscript::decode(&ps.encode()),
            Err(FormatError::EncryptionRequired)
        ));
    }

    #[test]
    fn pack_open_machine_matches_chunk_pack_reader_with_trained_dict() {
        fn drive_ranges(
            reader: &dyn RangeReader,
            tail_hint: Option<u32>,
        ) -> (Vec<Range<u64>>, OpenedPackToc) {
            let mut machine =
                PackOpenMachine::new(reader.file_len(), reader.is_remote(), tail_hint).unwrap();
            let mut ranges = Vec::new();
            loop {
                match machine.poll().unwrap() {
                    PackOpenStep::NeedRange(range) => {
                        ranges.push(range.clone());
                        machine.feed(reader.read_range(range).unwrap()).unwrap();
                    }
                    PackOpenStep::Done(opened) => return (ranges, opened),
                }
            }
        }

        // >= 2 MiB with a trained dictionary (the 2 MiB half of
        // `pack_dict_training_triggers_at_2mib_skips_under_2mib_and_scans_zero_copy`), with small frames.
        let mut builder = ChunkPackBuilder::new_with_dict(
            [0x23u8; 16],
            PackWriteOptions {
                target_frame_raw_bytes: 16 * 1024,
                ..PackWriteOptions::default()
            },
        );
        let mut expected = Vec::new();
        for i in 0..1_200u32 {
            let chunk = format!(
                "{{\"role\":\"assistant\",\"model\":\"claude-3-7-sonnet\",\"span\":\"{i:06}\",\"payload\":\"alpha beta gamma delta epsilon {}\"}}",
                "structured_observability_json_segment_".repeat(52)
            )
            .into_bytes();
            builder.intern_chunk(&chunk).unwrap();
            expected.push(chunk);
        }
        let mut bytes = Vec::new();
        builder.finish(&mut bytes).unwrap();
        let file_len = bytes.len() as u64;
        let ps = PackPostscript::decode(&bytes[bytes.len() - PACK_POSTSCRIPT_LEN..]).unwrap();
        assert_ne!(ps.flags & PACK_FLAG_HAS_DICT, 0);
        let data_end = file_len - u64::from(ps.toc_stored_len);
        let all_ids: Vec<u32> = (0..expected.len() as u32).collect();

        // Local: the default hint reads the whole tail in one range, nothing is retained.
        let local = SliceReader::new(bytes.clone());
        let (local_ranges, local_default) = drive_ranges(&local, None);
        assert_eq!(
            local_ranges,
            vec![file_len.saturating_sub(u64::from(PACK_DEFAULT_TAIL_HINT))..file_len]
        );
        assert!(local_default.retained_tail.is_none());
        assert_inline_slices_match_file(&local_default, &bytes);

        // Local: a tail hint below the TOC forces a second range for the TOC body.
        let (small_ranges, small_open) = drive_ranges(&local, Some(PACK_POSTSCRIPT_LEN as u32));
        assert_eq!(small_ranges.len(), 2);
        assert_eq!(
            small_ranges[1],
            data_end..data_end + u64::from(ps.toc_stored_len) - PACK_POSTSCRIPT_LEN as u64
        );
        assert_eq!(*small_open.toc, *local_default.toc);

        // Remote: the whole pack fits one S3 block, so the default hint retains the whole file.
        assert!(file_len <= S3_CACHE_BLOCK_BYTES);
        let remote = Arc::new(
            SimulatedS3Reader::from_bytes(bytes.clone(), SimulatedS3Config::default())
                .with_remote_hint(true),
        );
        let (remote_ranges, remote_open) = drive_ranges(remote.as_ref(), None);
        assert_eq!(remote_ranges, vec![0..file_len]);
        let (retained_start, retained) = remote_open.retained_tail.clone().unwrap();
        assert_eq!(retained_start, 0);
        assert_eq!(retained.len() as u64, file_len);
        assert_inline_slices_match_file(&remote_open, &bytes);
        // The inline dictionary keeps pointing into the retained tail on remote.
        let tail_start_addr = retained.as_ptr() as usize;
        let dict_addr = remote_open.inline_dict_framed.as_ref().unwrap().as_ptr() as usize;
        assert!((tail_start_addr..tail_start_addr + retained.len()).contains(&dict_addr));

        // from_opened_with_reader recovers every chunk, remote (retained) and local (copied).
        let remote_pack = ChunkPackReader::from_opened_with_reader(remote, remote_open).unwrap();
        let got = remote_pack.read_chunks(&all_ids).unwrap();
        for (i, exp) in expected.iter().enumerate() {
            assert_eq!(got[&(i as u32)], *exp);
        }
        let local_pack = ChunkPackReader::from_opened_with_reader(
            Arc::new(SliceReader::new(bytes.clone())),
            local_default.clone(),
        )
        .unwrap();
        assert!(local_pack.retained_tail_start().is_none());
        let got = local_pack.read_chunks(&all_ids).unwrap();
        for (i, exp) in expected.iter().enumerate() {
            assert_eq!(got[&(i as u32)], *exp);
        }
        let mismatch = ChunkPackReader::from_opened_with_reader(
            Arc::new(SliceReader::new(vec![0u8; bytes.len() + 1])),
            local_default,
        )
        .unwrap_err();
        assert!(matches!(
            mismatch,
            FormatError::Corrupt {
                reason: "pack reader file_len mismatch"
            }
        ));

        // Out-of-order and wrong-length feeds are rejected.
        let mut m = PackOpenMachine::new(file_len, false, None).unwrap();
        assert!(matches!(
            m.feed(Bytes::new()),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(m.poll(), Err(FormatError::Corrupt { .. })));

        let mut m =
            PackOpenMachine::new(file_len, false, Some(PACK_POSTSCRIPT_LEN as u32)).unwrap();
        let tail_range = match m.poll().unwrap() {
            PackOpenStep::NeedRange(r) => r,
            PackOpenStep::Done(_) => panic!("expected a tail range"),
        };
        m.feed(local.read_range(tail_range).unwrap()).unwrap();
        let body_range = match m.poll().unwrap() {
            PackOpenStep::NeedRange(r) => r,
            PackOpenStep::Done(_) => panic!("expected a TOC body range"),
        };
        let body = local.read_range(body_range).unwrap();
        assert!(matches!(
            m.feed(body.slice(..body.len() - 1)),
            Err(FormatError::Corrupt {
                reason: "short read on pack TOC body"
            })
        ));

        // After Done, poll and feed are rejected.
        let mut m = PackOpenMachine::new(file_len, false, None).unwrap();
        let range = match m.poll().unwrap() {
            PackOpenStep::NeedRange(r) => r,
            PackOpenStep::Done(_) => panic!("expected a range"),
        };
        m.feed(local.read_range(range).unwrap()).unwrap();
        assert!(matches!(m.poll().unwrap(), PackOpenStep::Done(_)));
        assert!(matches!(m.poll(), Err(FormatError::Corrupt { .. })));
        assert!(matches!(
            m.feed(Bytes::new()),
            Err(FormatError::Corrupt { .. })
        ));
    }

    /// Checks that every present inline section is byte-equal to its range in the raw pack file.
    fn assert_inline_slices_match_file(open: &OpenedPackToc, file: &[u8]) {
        let ps = open.toc.postscript;
        assert!(open.inline_dict_framed.is_some());
        let sections = [
            (
                open.inline_dict_framed.as_ref(),
                ps.dict_off,
                u64::from(ps.dict_len),
            ),
            (
                open.inline_posting.as_ref(),
                ps.trigram_off
                    .checked_sub(u64::from(ps.posting_len))
                    .unwrap(),
                u64::from(ps.posting_len),
            ),
            (
                open.inline_trigram.as_ref(),
                ps.trigram_off,
                u64::from(ps.trigram_len),
            ),
            (
                open.inline_edge_table.as_ref(),
                ps.edge_table_off,
                u64::from(ps.edge_table_len),
            ),
        ];
        for (slice, off, len) in sections {
            if let Some(bytes) = slice {
                let start = off as usize;
                let end = start + len as usize;
                assert_eq!(bytes.as_ref(), &file[start..end]);
            }
        }
    }

    #[cfg(feature = "write")]
    #[test]
    fn pack_open_machine_two_get_fetches_only_missing_prefix_without_overlap() {
        let mut pb = ChunkPackBuilder::new(
            [0x31u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                enable_trigram_skip: false,
                compress_toc_lz4: false,
                ..PackWriteOptions::default()
            },
        );
        for i in 0..32u32 {
            pb.intern_chunk(format!("pack-open-two-get-chunk-{i:04}-payload").as_bytes())
                .unwrap();
        }
        let mut bytes = Vec::new();
        pb.finish(&mut bytes).unwrap();
        let file_len = bytes.len() as u64;
        let ps = PackPostscript::decode(&bytes[bytes.len() - PACK_POSTSCRIPT_LEN..]).unwrap();
        assert!(
            ps.toc_stored_len as usize > PACK_POSTSCRIPT_LEN + 64,
            "expected toc_stored_len > PACK_POSTSCRIPT_LEN + 64, got {}",
            ps.toc_stored_len
        );
        let data_end = file_len - u64::from(ps.toc_stored_len);
        let hint = PACK_POSTSCRIPT_LEN as u32 + 32;
        let tail_start = file_len - u64::from(hint);

        let drive = |reader: &dyn RangeReader,
                     tail_hint: Option<u32>|
         -> (Vec<Range<u64>>, OpenedPackToc) {
            let mut m =
                PackOpenMachine::new(reader.file_len(), reader.is_remote(), tail_hint).unwrap();
            let mut ranges = Vec::new();
            loop {
                match m.poll().unwrap() {
                    PackOpenStep::NeedRange(r) => {
                        ranges.push(r.clone());
                        m.feed(reader.read_range(r).unwrap()).unwrap();
                    }
                    PackOpenStep::Done(opened) => return (ranges, opened),
                }
            }
        };

        let reader = SliceReader::new(bytes.clone());
        let (ranges_1get, opened_1get) = drive(&reader, None);
        assert_eq!(ranges_1get.len(), 1);

        let (ranges_2get, opened_2get) = drive(&reader, Some(hint));
        assert_eq!(ranges_2get.len(), 2);
        assert_eq!(ranges_2get[0], tail_start..file_len);
        assert_eq!(ranges_2get[1], data_end..tail_start);
        assert_eq!(ranges_2get[1].end, ranges_2get[0].start);
        let total_read: u64 = ranges_2get.iter().map(|r| r.end - r.start).sum();
        assert_eq!(total_read, u64::from(ps.toc_stored_len));
        assert_eq!(*opened_2get.toc, *opened_1get.toc);

        // Error path: 1 byte short on Wave 2.
        let mut m = PackOpenMachine::new(file_len, false, Some(hint)).unwrap();
        let w1 = match m.poll().unwrap() {
            PackOpenStep::NeedRange(r) => r,
            PackOpenStep::Done(_) => panic!("expected wave 1"),
        };
        m.feed(reader.read_range(w1).unwrap()).unwrap();
        let w2 = match m.poll().unwrap() {
            PackOpenStep::NeedRange(r) => r,
            PackOpenStep::Done(_) => panic!("expected wave 2"),
        };
        let w2_bytes = reader.read_range(w2).unwrap();
        let err = m.feed(w2_bytes.slice(..w2_bytes.len() - 1)).unwrap_err();
        assert!(matches!(
            err,
            FormatError::Corrupt {
                reason: "short read on pack TOC body"
            }
        ));

        // Error path: flipping a byte in the cached TOC suffix triggers ChecksumMismatch on stitched CRC.
        let mut corrupt = bytes;
        corrupt[tail_start as usize + 1] ^= 0xFF;
        let corrupt_reader = SliceReader::new(corrupt);
        let mut m = PackOpenMachine::new(file_len, false, Some(hint)).unwrap();
        let w1 = match m.poll().unwrap() {
            PackOpenStep::NeedRange(r) => r,
            PackOpenStep::Done(_) => panic!("expected wave 1"),
        };
        m.feed(corrupt_reader.read_range(w1).unwrap()).unwrap();
        let w2 = match m.poll().unwrap() {
            PackOpenStep::NeedRange(r) => r,
            PackOpenStep::Done(_) => panic!("expected wave 2"),
        };
        let err = m.feed(corrupt_reader.read_range(w2).unwrap()).unwrap_err();
        assert!(matches!(
            err,
            FormatError::ChecksumMismatch {
                context: "pack TOC"
            }
        ));
    }

    #[cfg(all(feature = "write", not(miri)))]
    #[test]
    fn trailer_order_places_edge_table_before_posting_trigram_dict_and_inlines_ts03_and_dict() {
        let mut pb = ChunkPackBuilder::new_with_dict(
            [0x5Au8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 1,
                target_frame_raw_bytes: 16 * 1024,
                enable_trigram_skip: true,
                posting_granularity: PackPostingGranularity::Chunk,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: true,
                write_threads: 1,
                emit_hash_table: true,
            },
        );
        pb.enable_boundary_tracking();
        let mut cids = Vec::new();
        for i in 0..1_200u32 {
            let chunk = format!(
                "{{\"role\":\"assistant\",\"model\":\"claude-3-7-sonnet\",\"span\":\"{i:06}\",\"payload\":\"alpha beta gamma delta epsilon {}\"}}",
                "structured_observability_json_segment_".repeat(52)
            )
            .into_bytes();
            cids.push(pb.intern_chunk(&chunk).unwrap());
        }
        pb.mark_boundary_chunks(&cids[0..16]);

        let mut bytes = Vec::new();
        let stats = pb.finish(&mut bytes).unwrap();
        let file_len = bytes.len() as u64;
        let ps = PackPostscript::decode(&bytes[bytes.len() - PACK_POSTSCRIPT_LEN..]).unwrap();
        assert!(ps.hash_table_off > 0);
        assert!(ps.edge_table_len > 0);
        assert!(ps.posting_len > 0);
        assert!(ps.trigram_len > 0);
        assert!(ps.dict_len > 0);
        assert!(stats.trigram_section_bytes > 0);
        assert!(stats.edge_table_bytes > 0);

        let posting_off = ps.trigram_off - u64::from(ps.posting_len);
        let toc_off = file_len - u64::from(ps.toc_stored_len);
        assert!(ps.hash_table_off < ps.edge_table_off);
        assert!(ps.edge_table_off < posting_off);
        assert!(posting_off < ps.trigram_off);
        assert!(ps.trigram_off < ps.dict_off);
        assert!(ps.dict_off < toc_off);

        let s3 = Arc::new(
            SimulatedS3Reader::from_bytes(
                bytes,
                SimulatedS3Config {
                    cache_capacity_blocks: 0,
                    ..SimulatedS3Config::default()
                },
            )
            .with_remote_hint(true),
        );
        let mut machine =
            PackOpenMachine::new(file_len, true, Some(PACK_DEFAULT_TAIL_HINT)).unwrap();
        let opened = loop {
            match machine.poll().unwrap() {
                PackOpenStep::NeedRange(range) => {
                    machine.feed(s3.read_range(range).unwrap()).unwrap();
                }
                PackOpenStep::Done(opened) => break opened,
            }
        };
        assert_eq!(s3.counters().gets, 1);
        assert_eq!(s3.counters().waves, 1);
        assert!(opened.inline_dict_framed.is_some());
        assert!(opened.inline_trigram.is_some());

        let reader = ChunkPackReader::from_opened_with_reader(s3, opened).unwrap();
        reader.verify_full([0x5Au8; 16]).unwrap();
    }

    #[cfg(all(feature = "write", not(miri)))]
    #[test]
    fn soa_zstd_pack_toc_shrinks_large_40k_chunk_pack_below_128kib() {
        let mut pb = ChunkPackBuilder::new(
            [0x77u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                zstd_level: 3,
                target_frame_raw_bytes: 64 * 1024,
                enable_trigram_skip: false,
                posting_granularity: PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: true,
                write_threads: 1,
                emit_hash_table: false,
            },
        );
        for i in 0..40_000u32 {
            let chunk = format!("fineweb-doc-{i:06}-payload-content-alpha-beta-gamma-delta");
            pb.intern_chunk(chunk.as_bytes()).unwrap();
        }
        let mut bytes = Vec::new();
        let stats = pb.finish(&mut bytes).unwrap();
        assert_eq!(stats.chunk_count, 40_000);
        assert!(
            stats.toc_stored_bytes < 128 * 1024,
            "expected 40k-chunk SoA Zstd TOC < 128 KiB, got {}",
            stats.toc_stored_bytes
        );

        let s3 = Arc::new(
            SimulatedS3Reader::from_bytes(
                bytes,
                SimulatedS3Config {
                    cache_capacity_blocks: 0,
                    ..SimulatedS3Config::default()
                },
            )
            .with_remote_hint(true),
        );
        let reader = ChunkPackReader::open_with_tail_hint(s3.clone(), Some(128 * 1024)).unwrap();
        assert_eq!(reader.toc().chunks.len(), 40_000);
        assert_eq!(s3.counters().gets, 1);
        assert_eq!(s3.counters().waves, 1);
    }

    #[test]
    fn adaptive_frame_sizing_keeps_16kib_under_8mib_and_ramps_to_64kib_deterministically() {
        let mut rng_state = 0x31a0_face_cafe_1234u64;
        let mut next_u64 = || {
            rng_state ^= rng_state << 13;
            rng_state ^= rng_state >> 7;
            rng_state ^= rng_state << 17;
            rng_state
        };
        let alpha = b"abcdefghijklmnoprstuvwy";
        let vocab: Vec<Vec<u8>> = (0..1_600usize)
            .map(|_| {
                let wlen = 5 + (next_u64() as usize % 3);
                (0..wlen)
                    .map(|_| alpha[(next_u64() as usize) % alpha.len()])
                    .collect()
            })
            .collect();

        let mut make_chunks = |count: usize| -> Vec<Vec<u8>> {
            (0..count)
                .map(|idx| {
                    let mut doc = Vec::with_capacity(2_100);
                    doc.extend_from_slice(format!("prose_{idx:05}: ").as_bytes());
                    while doc.len() < 2_000 {
                        doc.extend_from_slice(&vocab[(next_u64() as usize) % vocab.len()]);
                        doc.push(b' ');
                    }
                    doc
                })
                .collect()
        };

        // 1. Small pack (< 8 MiB, 2 MiB raw): every frame stays <= 16 KiB + max_chunk.
        let small_chunks = make_chunks(1_000);
        let max_small_chunk = small_chunks.iter().map(Vec::len).max().unwrap_or(0);
        let mut small_pb = ChunkPackBuilder::new(
            [0x31u8; 16],
            PackWriteOptions {
                codec: test_codec(),
                zstd_level: 1,
                ..PackWriteOptions::default()
            },
        );
        for ch in &small_chunks {
            small_pb.intern_chunk(ch).unwrap();
        }
        let mut small_bytes = Vec::new();
        small_pb.finish(&mut small_bytes).unwrap();
        let small_reader = ChunkPackReader::open(Arc::new(SliceReader::new(small_bytes))).unwrap();
        assert!(!small_reader.toc().frames.is_empty());
        for fe in &small_reader.toc().frames {
            assert!(
                (fe.raw_len as usize) <= ADAPTIVE_SMALL_FRAME_RAW_BYTES + max_small_chunk,
                "small pack frame raw_len {} exceeded 16 KiB + max_chunk {}",
                fe.raw_len,
                max_small_chunk
            );
        }

        // 2. Large pack (> 8 MiB, ~10 MiB raw of high-density prose): first 8 MiB stays ~16 KiB,
        //    remaining frames ramp to ~64 KiB, and 1T == 4T bit-exactly.
        let large_chunks = make_chunks(5_120);
        let max_large_chunk = large_chunks.iter().map(Vec::len).max().unwrap_or(0);
        let build_adaptive = |cap: Option<usize>, threads: usize| -> Vec<u8> {
            let mut pb = ChunkPackBuilder::new(
                [0x32u8; 16],
                PackWriteOptions {
                    codec: test_codec(),
                    zstd_level: 1,
                    max_frame_raw_bytes_cap: cap,
                    write_threads: threads,
                    ..PackWriteOptions::default()
                },
            );
            for ch in &large_chunks {
                pb.intern_chunk(ch).unwrap();
            }
            let mut out = Vec::new();
            pb.finish(&mut out).unwrap();
            out
        };

        let bytes_1t = build_adaptive(None, 1);
        let bytes_4t = build_adaptive(None, 4);
        assert_eq!(
            bytes_1t, bytes_4t,
            "1T and 4T adaptive 16->64 KiB packs must be byte-for-byte identical across the 8 MiB boundary"
        );

        let reader_64 = ChunkPackReader::open(Arc::new(SliceReader::new(bytes_1t))).unwrap();
        let frames_64 = &reader_64.toc().frames;
        let mut cum_raw = 0u64;
        let mut early_max = 0usize;
        let mut late_frames = Vec::new();
        for fe in frames_64 {
            if cum_raw < ADAPTIVE_LARGE_PACK_RAW_THRESHOLD {
                early_max = early_max.max(fe.raw_len as usize);
            } else {
                late_frames.push(fe.raw_len as usize);
            }
            cum_raw += u64::from(fe.raw_len);
        }
        assert!(
            early_max <= ADAPTIVE_SMALL_FRAME_RAW_BYTES + max_large_chunk,
            "early frame (< 8 MiB) exceeded 16 KiB + max_chunk: {early_max}"
        );
        assert!(late_frames.len() >= 4, "expected >= 4 frames after 8 MiB");
        let late_interior = &late_frames[..late_frames.len() - 1];
        assert!(
            late_interior
                .iter()
                .all(|&len| len >= 48 * 1024 && len <= 64 * 1024 + max_large_chunk),
            "expected post-8 MiB frames to ramp to ~64 KiB, got {late_interior:?}"
        );

        // 3. `adaptive32` / `frame32` ramps from 16 KiB to 32 KiB after 8 MiB even on high-density prose.
        let bytes_32 = build_adaptive(Some(FRAME32_CAP_BYTES), 1);
        let reader_32 = ChunkPackReader::open(Arc::new(SliceReader::new(bytes_32))).unwrap();
        let mut cum_32 = 0u64;
        let mut late_32 = Vec::new();
        for fe in &reader_32.toc().frames {
            if cum_32 >= ADAPTIVE_LARGE_PACK_RAW_THRESHOLD {
                late_32.push(fe.raw_len as usize);
            } else {
                assert!(
                    (fe.raw_len as usize) <= ADAPTIVE_SMALL_FRAME_RAW_BYTES + max_large_chunk,
                    "adaptive32 early frame exceeded 16 KiB: {}",
                    fe.raw_len
                );
            }
            cum_32 += u64::from(fe.raw_len);
        }
        assert!(late_32.len() >= 4);
        let late_32_interior = &late_32[..late_32.len() - 1];
        assert!(
            late_32_interior
                .iter()
                .all(|&len| len >= 24 * 1024 && len <= FRAME32_CAP_BYTES + max_large_chunk),
            "expected adaptive32 post-8 MiB frames to ramp to ~32 KiB, got {late_32_interior:?}"
        );

        // 4. Explicit 16 KiB cap override stays <= 16 KiB + max_chunk throughout all 10 MiB.
        let bytes_16 = build_adaptive(Some(16 * 1024), 1);
        let reader_16 = ChunkPackReader::open(Arc::new(SliceReader::new(bytes_16))).unwrap();
        for fe in &reader_16.toc().frames {
            assert!(
                (fe.raw_len as usize) <= 16 * 1024 + max_large_chunk,
                "explicit 16 KiB cap frame exceeded 16 KiB: {}",
                fe.raw_len
            );
        }

        // 5. `ChunkPackBuilder::new_with_dict` preserves `enable_dict = true` even when
        //    `adaptive_large_target` is disabled by `Some(DEFAULT_TARGET_FRAME_RAW_BYTES)`.
        let pb_dict = ChunkPackBuilder::new_with_dict(
            [0x33u8; 16],
            PackWriteOptions {
                codec: Codec::Zstd,
                max_frame_raw_bytes_cap: Some(DEFAULT_TARGET_FRAME_RAW_BYTES),
                ..PackWriteOptions::default()
            },
        );
        #[cfg(not(miri))]
        assert!(pb_dict.enable_dict);
        #[cfg(miri)]
        assert!(!pb_dict.enable_dict);
    }

    #[test]
    fn eb01_boundary_scaled_threshold_shrinks_posting_and_preserves_search_recall() {
        use crate::payload::posting::{PostingEntryRef, posting_bucket_for_key};
        use crate::payload::search::{PackRowSearchStepper, PackSearchWave, search_pack_rows};
        use crate::simd::trigram::trigram_key_u24;

        let pack_id = [0xEBu8; 16];
        let opts = PackWriteOptions {
            codec: Codec::Zstd,
            zstd_level: 1,
            enable_trigram_skip: true,
            compress_toc_lz4: false,
            write_threads: 1,
            ..PackWriteOptions::default()
        };
        let mut pb = ChunkPackBuilder::new(pack_id, opts);
        pb.enable_boundary_tracking();

        let mut rows = Vec::with_capacity(3_900);
        for i in 0..3_800u32 {
            let chunk = format!("single_row_{i:04}_payload_{}", "z".repeat(48));
            let cid = pb.intern_chunk(chunk.as_bytes()).unwrap();
            rows.push(crate::payload::PayloadRefRow::Chunks(vec![(0, cid)]));
        }

        // 100 multi-chunk boundary pairs (200 chunks = 5% of 4,000 total chunks):
        // every boundary tail/head contains `": \""` (100 > scaled dense_threshold 35).
        let rare_l = pb
            .intern_chunk(format!("{}left_000\": \"RARE_XBOUND_", "a".repeat(70)).as_bytes())
            .unwrap();
        let rare_r = pb
            .intern_chunk(format!("NEEDLE_TOKEN\": \"{}", "b".repeat(70)).as_bytes())
            .unwrap();
        pb.mark_boundary_chunks(&[rare_l, rare_r]);
        rows.push(crate::payload::PayloadRefRow::Chunks(vec![
            (0, rare_l),
            (0, rare_r),
        ]));

        for p in 1..100u32 {
            let l = pb
                .intern_chunk(format!("{}left_{p:03}\": \"", "c".repeat(70)).as_bytes())
                .unwrap();
            let r = pb
                .intern_chunk(format!("val_{p:03}\": \"{}", "d".repeat(70)).as_bytes())
                .unwrap();
            pb.mark_boundary_chunks(&[l, r]);
            rows.push(crate::payload::PayloadRefRow::Chunks(vec![(0, l), (0, r)]));
        }

        let mut pack_bytes = Vec::new();
        let stats = pb.finish(&mut pack_bytes).unwrap();
        assert_eq!(stats.chunk_count, 4_000);

        let local_reader =
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes.clone()))).unwrap();
        local_reader.verify_full(pack_id).unwrap();
        let ts = local_reader.trigram_section_cached().unwrap();
        let ep = ts.edge_posting.as_ref().expect("EB01 must be present");

        let tail_eb01_bytes = ep.tail_meta.bucket_offsets.last().copied().unwrap_or(0) as usize;
        let head_eb01_bytes = ep.head_meta.bucket_offsets.last().copied().unwrap_or(0) as usize;
        assert!(
            tail_eb01_bytes + head_eb01_bytes < 16 * 1024,
            "EB01 posting bytes should stay compact without 500-byte bitsets, got tail={tail_eb01_bytes}, head={head_eb01_bytes}"
        );

        let all_bids: Vec<u16> = (0..EB01_NUM_BUCKETS).collect();
        let (tail_buckets, head_buckets) = local_reader
            .load_edge_posting_buckets_both(&all_bids, &all_bids)
            .unwrap();
        let common_tri = trigram_key_u24(b':', b' ', b'"');
        let common_b = posting_bucket_for_key(common_tri, EB01_NUM_BUCKETS) as usize;
        assert!(matches!(
            tail_buckets[common_b]
                .lookup(common_tri, PackPostingGranularity::Chunk)
                .unwrap()
                .unwrap(),
            PostingEntryRef::All
        ));
        assert!(matches!(
            head_buckets[common_b]
                .lookup(common_tri, PackPostingGranularity::Chunk)
                .unwrap()
                .unwrap(),
            PostingEntryRef::All
        ));

        let mut encoded_refs = Vec::new();
        crate::payload::encode_payload_refs(&rows, &mut encoded_refs).unwrap();
        let flat_refs = Arc::new(
            crate::payload::decode_payload_refs_flat(&encoded_refs, rows.len(), 4 * 1024 * 1024)
                .unwrap(),
        );
        let chunk_rows = Arc::new((0..rows.len()).collect::<Vec<usize>>());

        struct RemoteSliceReader(Bytes);
        impl RangeReader for RemoteSliceReader {
            fn file_len(&self) -> u64 {
                self.0.len() as u64
            }
            fn is_remote(&self) -> bool {
                true
            }
            fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
                Ok(self.0.slice(range.start as usize..range.end as usize))
            }
        }
        let remote_reader =
            ChunkPackReader::open(Arc::new(RemoteSliceReader(Bytes::from(pack_bytes)))).unwrap();

        let expected_common: Vec<usize> = (3_801..3_900).collect();
        let cases: &[(&[u8], &[usize])] = &[
            (b"\": \"val_", &expected_common),
            (b"\": \"val_042", &[3_842]),
            (b"RARE_XBOUND_NEEDLE_TOKEN", &[3_800]),
            (b"NO_SUCH_BOUNDARY_NEEDLE", &[]),
        ];

        for &(needle, expected) in cases {
            let local_bm = search_pack_rows(&local_reader, &rows, 0, needle, false).unwrap();
            let local_hits: Vec<usize> = local_bm.iter_ones().collect();
            assert_eq!(local_hits, expected, "local search mismatch for {needle:?}");

            let mut stepper = PackRowSearchStepper::new(
                vec![flat_refs.clone()],
                vec![chunk_rows.clone()],
                0,
                needle.to_vec(),
                false,
                2,
                remote_reader.is_remote(),
                remote_reader.retained_tail_start(),
            );
            let mut wave = stepper.step(&remote_reader, None, None).unwrap();
            while let PackSearchWave::NeedRanges(ranges) = wave {
                let bufs = remote_reader.read_pack_ranges_raw(&ranges).unwrap();
                stepper.feed(bufs).unwrap();
                wave = stepper.step(&remote_reader, None, None).unwrap();
            }
            let stepper_hits: Vec<usize> = stepper.into_bitmaps()[0].iter_ones().collect();
            assert_eq!(
                stepper_hits, expected,
                "PackRowSearchStepper mismatch for {needle:?}"
            );
        }
    }

    #[test]
    fn bypass_dominated_pack_omits_indexes_and_searches_in_one_frame_wave() {
        use crate::payload::search::{
            Cr01PackPlanStepper, PackRowSearchStepper, PackSearchWave, search_pack_chunks,
            search_pack_rows,
        };
        use crate::sans_io::{PackOpenMachine, PackOpenStep, PackSearchMachine, PackSearchStep};

        let pack_id = [0x4Bu8; 16];
        let mut pb = ChunkPackBuilder::new(
            pack_id,
            PackWriteOptions {
                codec: test_codec(),
                zstd_level: 1,
                enable_trigram_skip: true,
                compress_toc_lz4: false,
                write_threads: 1,
                ..PackWriteOptions::default()
            },
        );

        let short_needle = b"BYPASS_SHORT_HIT";
        let long_needle =
            b"LONG_NEEDLE_0123456789_ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghijklmnopqrstuvwxyz_99";
        let absent_needle = b"ABSENT_SENTINEL_NEVER_PRESENT_IN_PACK";

        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut make_chunk = |idx: usize, marker: Option<&[u8]>| -> Vec<u8> {
            let mut buf = Vec::with_capacity(512);
            buf.extend_from_slice(format!("chunk_{idx:04}_").as_bytes());
            if let Some(m) = marker {
                buf.extend_from_slice(m);
            }
            while buf.len() < 512 {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                buf.push(b'!' + ((rng >> 48) as u8 % 90));
            }
            buf
        };

        let mut rows = Vec::with_capacity(110);
        // 10 normal indexed chunks followed by 100 bypass chunks -> bypass_raw_bytes * 2 >= raw_chunk_bytes.
        for i in 0..10usize {
            let marker = match i {
                3 => Some(short_needle.as_slice()),
                7 => Some(long_needle.as_slice()),
                _ => None,
            };
            let chunk = make_chunk(i, marker);
            let cid = pb.intern_chunk(&chunk).unwrap();
            rows.push(crate::payload::PayloadRefRow::Chunks(vec![(0, cid)]));
        }
        for i in 10..110usize {
            let marker = match i {
                55 => Some(short_needle.as_slice()),
                88 => Some(long_needle.as_slice()),
                _ => None,
            };
            let chunk = make_chunk(i, marker);
            let cid = pb.append_raw_bypass_with_edge(&chunk, true).unwrap();
            rows.push(crate::payload::PayloadRefRow::Chunks(vec![(0, cid)]));
        }

        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        let pack_data = Bytes::from(pack_bytes);

        let local_reader =
            ChunkPackReader::open(Arc::new(SliceReader::new(pack_data.to_vec()))).unwrap();
        let ps = local_reader.postscript();
        assert_eq!(ps.trigram_off, 0);
        assert_eq!(ps.trigram_len, 0);
        assert_eq!(ps.posting_len, 0);
        assert_eq!(
            ps.flags & (PACK_FLAG_HAS_TRIGRAM | PACK_FLAG_HAS_POSTING),
            0
        );
        assert!(local_reader.read_pack_trigram_bloom().unwrap().is_none());
        assert!(local_reader.read_posting_meta().unwrap().is_none());
        assert!(local_reader.unindexed_frame_ids().unwrap().is_empty());

        let frames_end = local_reader
            .toc()
            .frames
            .iter()
            .map(|f| f.offset + PACK_FRAME_HEADER_LEN as u64 + u64::from(f.stored_len))
            .max()
            .unwrap_or(PACK_HEADER_LEN as u64);

        struct InstrumentedRemoteReader {
            data: Bytes,
            ranges: Mutex<Vec<Range<u64>>>,
        }
        impl RangeReader for InstrumentedRemoteReader {
            fn file_len(&self) -> u64 {
                self.data.len() as u64
            }
            fn is_remote(&self) -> bool {
                true
            }
            fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
                self.ranges.lock().unwrap().push(range.clone());
                Ok(self.data.slice(range.start as usize..range.end as usize))
            }
            fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
                let mut guard = self.ranges.lock().unwrap();
                let mut out = Vec::with_capacity(ranges.len());
                for r in ranges {
                    guard.push(r.clone());
                    out.push(self.data.slice(r.start as usize..r.end as usize));
                }
                Ok(out)
            }
        }

        let rec = Arc::new(InstrumentedRemoteReader {
            data: pack_data.clone(),
            ranges: Mutex::new(Vec::new()),
        });
        // Small tail hint so frames sit outside retained_tail and must be fetched in 1 wave.
        let rec_reader = ChunkPackReader::open_with_tail_hint(rec.clone(), Some(256)).unwrap();

        let mut open_m = PackOpenMachine::new(pack_data.len() as u64, true, Some(256)).unwrap();
        let opened = loop {
            match open_m.poll().unwrap() {
                PackOpenStep::NeedRange(r) => {
                    open_m
                        .feed(pack_data.slice(r.start as usize..r.end as usize))
                        .unwrap();
                }
                PackOpenStep::Done(opened) => break opened,
            }
        };

        let mut encoded_refs = Vec::new();
        crate::payload::encode_payload_refs(&rows, &mut encoded_refs).unwrap();
        let flat_refs = Arc::new(
            crate::payload::decode_payload_refs_flat(&encoded_refs, rows.len(), 1024 * 1024)
                .unwrap(),
        );
        let chunk_rows = Arc::new((0..rows.len()).collect::<Vec<usize>>());

        let assert_only_frame_ranges = |ranges: &[Range<u64>], ctx: &str| {
            assert!(!ranges.is_empty(), "{ctx}: expected non-empty frame wave");
            for r in ranges {
                assert!(
                    r.start >= PACK_HEADER_LEN as u64 && r.end <= frames_end,
                    "{ctx}: expected only frame ranges <= {frames_end}, got {r:?}"
                );
            }
        };

        let cases: &[(&[u8], &[u32], &[usize])] = &[
            (short_needle.as_slice(), &[3, 55], &[3, 55]),
            (long_needle.as_slice(), &[7, 88], &[7, 88]),
            (absent_needle.as_slice(), &[], &[]),
        ];

        for &(needle, expected_cids, expected_rows) in cases {
            // 1. PackSearchMachine: enters NeedFrames immediately, 0 TS03/PB02 waves, 1 frame wave.
            let mut machine =
                PackSearchMachine::new(&opened, None, true, needle.to_vec(), false, None, false)
                    .unwrap();
            assert!(
                format!("{machine:?}").contains("NeedFrames"),
                "PackSearchMachine must enter NeedFrames immediately when trigram_len == 0"
            );
            let mut m_waves = 0usize;
            let m_out = loop {
                match machine.poll().unwrap() {
                    PackSearchStep::NeedRanges(ranges) => {
                        m_waves += 1;
                        assert_only_frame_ranges(&ranges, "PackSearchMachine");
                        let bufs = ranges
                            .iter()
                            .map(|r| pack_data.slice(r.start as usize..r.end as usize))
                            .collect();
                        machine.feed(bufs).unwrap();
                    }
                    PackSearchStep::Done(out) => break out,
                }
            };
            assert_eq!(m_waves, 1, "PackSearchMachine must complete in 1 wave");
            assert_eq!(m_out.matching_chunks, expected_cids);

            // 2. search_pack_chunks: 0 index GETs, exact chunk hits.
            rec.ranges.lock().unwrap().clear();
            let chunk_hits = search_pack_chunks(&rec_reader, needle, false).unwrap();
            assert_only_frame_ranges(&rec.ranges.lock().unwrap(), "search_pack_chunks");
            assert_eq!(chunk_hits, expected_cids);

            // 3. search_pack_rows: 0 index GETs, exact row hits.
            rec.ranges.lock().unwrap().clear();
            let row_bm = search_pack_rows(&rec_reader, &rows, 0, needle, false).unwrap();
            assert_only_frame_ranges(&rec.ranges.lock().unwrap(), "search_pack_rows");
            let row_hits: Vec<usize> = row_bm.iter_ones().collect();
            assert_eq!(row_hits, expected_rows);

            // 4. Cr01PackPlanStepper: Done(None) immediately with 0 I/O.
            rec.ranges.lock().unwrap().clear();
            let mut cr01 = Cr01PackPlanStepper::new(
                needle.to_vec(),
                false,
                1,
                true,
                rec_reader.retained_tail_start(),
            );
            let cr01_wave = cr01.step(&rec_reader, None).unwrap();
            assert!(matches!(cr01_wave, PackSearchWave::Done));
            assert!(cr01.into_result().is_none());
            assert!(
                rec.ranges.lock().unwrap().is_empty(),
                "Cr01PackPlanStepper must issue 0 I/O when trigram_len == 0"
            );

            // 5. PackRowSearchStepper: 1 frame wave only, 0 index GETs, exact row hits.
            rec.ranges.lock().unwrap().clear();
            let mut stepper = PackRowSearchStepper::new(
                vec![flat_refs.clone()],
                vec![chunk_rows.clone()],
                0,
                needle.to_vec(),
                false,
                2,
                rec_reader.is_remote(),
                rec_reader.retained_tail_start(),
            );
            let mut s_waves = 0usize;
            let mut wave = stepper.step(&rec_reader, None, None).unwrap();
            while let PackSearchWave::NeedRanges(ranges) = wave {
                s_waves += 1;
                assert_only_frame_ranges(&ranges, "PackRowSearchStepper");
                let bufs = rec_reader.read_pack_ranges_raw(&ranges).unwrap();
                stepper.feed(bufs).unwrap();
                wave = stepper.step(&rec_reader, None, None).unwrap();
            }
            assert_eq!(
                s_waves, 1,
                "PackRowSearchStepper must issue 1 frame wave only"
            );
            let stepper_hits: Vec<usize> = stepper.into_bitmaps()[0].iter_ones().collect();
            assert_eq!(stepper_hits, expected_rows);
        }
    }

    #[cfg(feature = "write")]
    #[test]
    fn pack_toc_from_external_hint_validates_crc_and_cross_fields() {
        let pack_id = [0x44u8; 16];
        let opts = PackWriteOptions {
            codec: test_codec(),
            zstd_level: 3,
            target_frame_raw_bytes: 1024,
            enable_trigram_skip: false,
            posting_granularity: PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            compress_toc_lz4: true,
            write_threads: 1,
            emit_hash_table: false,
        };
        let mut builder = ChunkPackBuilder::new(pack_id, opts);
        for i in 0..8u32 {
            let payload = format!("unindexed-chunk-{i}-{}", "x".repeat(400));
            builder.intern_chunk(payload.as_bytes()).unwrap();
        }
        let mut pack_bytes = Vec::new();
        let pstats = builder.finish(&mut pack_bytes).unwrap();
        assert_eq!(pstats.trigram_section_bytes, 0);
        assert_eq!(pstats.dict_section_bytes, 0);
        assert!(pstats.inline_toc.is_some());

        let hint = ExternalPackHint::from_pack_stats(&pstats);
        let opened_pack = ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap();
        let expected_toc = opened_pack.toc_arc();
        let hydrated = PackToc::from_external_hint(pack_id, &hint)
            .unwrap()
            .expect("inline_toc should hydrate PackToc");

        assert_eq!(hydrated.postscript, expected_toc.postscript);
        assert_eq!(hydrated.frames, expected_toc.frames);
        assert_eq!(hydrated.chunks, expected_toc.chunks);
        assert_eq!(hydrated.frames_contiguous, expected_toc.frames_contiguous);
        assert_eq!(hydrated.min_chunk_raw_len, expected_toc.min_chunk_raw_len);
        assert_eq!(hydrated.as_ref(), expected_toc.as_ref());

        // None inline_toc returns Ok(None).
        let no_inline = ExternalPackHint {
            inline_toc: None,
            ..hint.clone()
        };
        assert!(
            PackToc::from_external_hint(pack_id, &no_inline)
                .unwrap()
                .is_none()
        );

        // 1. Flipped TOC body byte -> ChecksumMismatch.
        let mut bad_crc_bytes = hint.inline_toc.as_ref().unwrap().to_vec();
        bad_crc_bytes[0] ^= 0x01;
        let bad_crc_hint = ExternalPackHint {
            inline_toc: Some(Bytes::from(bad_crc_bytes)),
            ..hint.clone()
        };
        assert!(matches!(
            PackToc::from_external_hint(pack_id, &bad_crc_hint),
            Err(FormatError::ChecksumMismatch { .. })
        ));

        // 2. Wrong pack_id -> Corrupt.
        assert!(matches!(
            PackToc::from_external_hint([0x99u8; 16], &hint),
            Err(FormatError::Corrupt { .. })
        ));

        // 3. Wrong chunk_count -> Corrupt.
        let bad_chunks_hint = ExternalPackHint {
            chunk_count: hint.chunk_count + 1,
            ..hint.clone()
        };
        assert!(matches!(
            PackToc::from_external_hint(pack_id, &bad_chunks_hint),
            Err(FormatError::Corrupt { .. })
        ));

        // 4. Wrong has_edges -> Corrupt.
        let bad_edges_hint = ExternalPackHint {
            has_edges: !hint.has_edges,
            ..hint.clone()
        };
        assert!(matches!(
            PackToc::from_external_hint(pack_id, &bad_edges_hint),
            Err(FormatError::Corrupt { .. })
        ));

        // 5. Forged PACK_FLAG_HAS_TRIGRAM bit in postscript -> Corrupt.
        let mut forged_bytes = hint.inline_toc.as_ref().unwrap().to_vec();
        let mut forged_ps = expected_toc.postscript;
        forged_ps.flags |= PACK_FLAG_HAS_TRIGRAM;
        let ps_off = forged_bytes.len() - PACK_POSTSCRIPT_LEN;
        forged_bytes[ps_off..].copy_from_slice(&forged_ps.encode());
        let forged_hint = ExternalPackHint {
            inline_toc: Some(Bytes::from(forged_bytes)),
            ..hint
        };
        assert!(matches!(
            PackToc::from_external_hint(pack_id, &forged_hint),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[cfg(feature = "write")]
    #[test]
    fn pack_open_tail_hint_precedence_and_zero_filter() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::io::{SimulatedS3Config, SimulatedS3Reader};

        let make_hint = |file_len: u64, tail_bytes: u64| -> ExternalPackHint {
            let toc_stored_len = 16 * 1024u32;
            let dict_len = 8 * 1024u32;
            let ts03_len = (tail_bytes as u32) - toc_stored_len - dict_len;
            ExternalPackHint {
                file_len,
                toc_stored_len,
                chunk_count: 10,
                has_edges: false,
                dict_off: file_len - tail_bytes,
                dict_len,
                ts03_off: file_len - u64::from(toc_stored_len) - u64::from(ts03_len),
                ts03_len,
                compact_trigram_bloom: None,
                inline_toc: None,
            }
        };

        // 1. Remote file_len <= 1 MiB returns Some(file_len as u32) even with hint / catalog_toc_size.
        let small_remote_len = 512 * 1024u64;
        let small_hint = make_hint(small_remote_len, 50 * 1024);
        assert_eq!(
            pack_open_tail_hint(small_remote_len, true, Some(&small_hint), Some(4096)),
            Some(small_remote_len as u32)
        );
        assert_eq!(
            pack_open_tail_hint(
                S3_CACHE_BLOCK_BYTES,
                true,
                Some(&make_hint(S3_CACHE_BLOCK_BYTES, 50 * 1024)),
                Some(4096)
            ),
            Some(S3_CACHE_BLOCK_BYTES as u32)
        );

        // 2. Remote file_len > 1 MiB with matching ExternalPackHint (TOC+Dict+TS03 = 50 KiB < 256 KiB)
        // returns exact Some(50 KiB) without upward clamping.
        let medium_len = 2 * 1024 * 1024u64;
        let matching_hint = make_hint(medium_len, 50 * 1024);
        assert_eq!(
            pack_open_tail_hint(medium_len, true, Some(&matching_hint), Some(4096)),
            Some(50 * 1024)
        );

        // 3. Remote file_len > 1 MiB with mismatched hint.file_len falls back to catalog_toc_size
        // clamped against adaptive default (384 KiB for <= 4 MiB, 256 KiB for > 4 MiB), and Some(0)
        // falls back to adaptive default.
        let mismatched_hint = make_hint(medium_len + 1, 50 * 1024);
        assert_eq!(
            pack_open_tail_hint(medium_len, true, Some(&mismatched_hint), Some(4096)),
            Some(PACK_REMOTE_SMALL_TAIL_HINT)
        );
        assert_eq!(
            pack_open_tail_hint(medium_len, true, Some(&mismatched_hint), Some(512 * 1024)),
            Some(512 * 1024)
        );
        assert_eq!(
            pack_open_tail_hint(medium_len, true, Some(&mismatched_hint), Some(0)),
            Some(PACK_REMOTE_SMALL_TAIL_HINT)
        );
        assert_eq!(
            pack_open_tail_hint(medium_len, true, None, None),
            Some(PACK_REMOTE_SMALL_TAIL_HINT)
        );

        let large_len = 8 * 1024 * 1024u64;
        let large_mismatched = make_hint(large_len - 1, 50 * 1024);
        assert_eq!(
            pack_open_tail_hint(large_len, true, Some(&large_mismatched), Some(4096)),
            Some(PACK_DEFAULT_TAIL_HINT)
        );
        assert_eq!(
            pack_open_tail_hint(large_len, true, Some(&large_mismatched), Some(512 * 1024)),
            Some(512 * 1024)
        );
        assert_eq!(
            pack_open_tail_hint(large_len, true, Some(&large_mismatched), Some(0)),
            Some(PACK_DEFAULT_TAIL_HINT)
        );

        // 4. Local Some(0) -> None, local Some(4096) -> Some(4096).
        assert_eq!(
            pack_open_tail_hint(medium_len, false, Some(&matching_hint), Some(0)),
            None
        );
        assert_eq!(pack_open_tail_hint(medium_len, false, None, None), None);
        assert_eq!(
            pack_open_tail_hint(medium_len, false, Some(&matching_hint), Some(4096)),
            Some(4096)
        );

        // 5. ChunkPackReader::open_with_tail_hint on a <= 1 MiB remote pack caches the full pack
        // and exposes toc_arc(); PackToc::read_from_with_hint with Some(0) on local reads in 1 read.
        let pack_id = [0x55u8; 16];
        let mut builder = ChunkPackBuilder::new(pack_id, PackWriteOptions::default());
        for i in 0..8u32 {
            let payload = format!("pack-tail-hint-chunk-{i}-{}", "z".repeat(400));
            builder.intern_chunk(payload.as_bytes()).unwrap();
        }
        let mut pack_bytes = Vec::new();
        builder.finish(&mut pack_bytes).unwrap();
        assert!(pack_bytes.len() <= S3_CACHE_BLOCK_BYTES as usize);

        struct LocalCountingReader {
            data: Bytes,
            reads: AtomicUsize,
        }
        impl RangeReader for LocalCountingReader {
            fn file_len(&self) -> u64 {
                self.data.len() as u64
            }
            fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                Ok(self.data.slice(range.start as usize..range.end as usize))
            }
        }
        let local_rr = LocalCountingReader {
            data: Bytes::from(pack_bytes.clone()),
            reads: AtomicUsize::new(0),
        };
        let (local_toc, _) = PackToc::read_from_with_hint(&local_rr, Some(0)).unwrap();
        assert_eq!(local_toc.postscript.pack_id, pack_id);
        assert_eq!(local_rr.reads.load(Ordering::SeqCst), 1);

        let no_cache_cfg = SimulatedS3Config {
            cache_capacity_blocks: 0,
            ..SimulatedS3Config::default()
        };
        let remote_rr = Arc::new(
            SimulatedS3Reader::from_bytes(pack_bytes, no_cache_cfg).with_remote_hint(true),
        );
        let hint_bytes =
            pack_open_tail_hint(remote_rr.file_len(), remote_rr.is_remote(), None, Some(0));
        assert_eq!(hint_bytes, Some(remote_rr.file_len() as u32));
        let pack_reader =
            ChunkPackReader::open_with_tail_hint(remote_rr.clone(), hint_bytes).unwrap();
        assert_eq!(remote_rr.counters().gets, 1);
        assert_eq!(pack_reader.toc_arc().postscript.pack_id, pack_id);

        let chunks = pack_reader.read_chunks(&[0, 1]).unwrap();
        assert_eq!(chunks.len(), 2);
        assert_eq!(
            remote_rr.counters().gets,
            1,
            "<= 1 MiB remote pack opened with pack_open_tail_hint must serve chunks with 0 extra GETs"
        );
    }
}
