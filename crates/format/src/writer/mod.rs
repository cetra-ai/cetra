//! Streaming PAX Row-Group writer for `.cetra` files (`L0Fast` & `L1Compact`).

mod concat;
mod l0_payload;
mod rg_encode;
mod spill;
mod tail;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Write;
use std::sync::Arc;

use crate::FormatError;
use crate::bitmap::Bitmap;
use crate::codec::WriteProfile;
use crate::codec::dict::FileDict;
use crate::column::{DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn};
use crate::format::{
    BLOCK_FLAG_NO_INLINE_PAYLOADS, BLOCK_FRAME_HEADER_LEN, BlockEntry, CHECKSUM_ALG_CRC32C,
    COL_FLAG_DICT_SORTED, COL_FLAG_HAS_FILE_DICT, COL_FLAG_IS_PAYLOAD_REFS,
    COL_FLAG_IS_SHREDDED_SUBCOL, COL_FLAG_IS_VARLEN_CHILD, COLUMN_DIR_ENTRY_LEN, Codec,
    ColumnDirEntry, DEFAULT_TAIL_HINT, ExternalPackHint, FILE_HEADER_LEN, FLAG_EMBEDDED_PACK,
    FLAG_HAS_ARROW_SCHEMA, FLAG_HAS_PACK_HINTS, FLAG_HAS_PACK_PATHS, FLAG_HAS_PACK_REFS,
    FLAG_HAS_SHREDDED_MAPS, FLAG_HAS_SHREDDED_STRUCTS, FLAG_HAS_TRIGRAM_INDEX, FLAG_HOT_TAIL_LZ4,
    FLAG_HOT_TAIL_ZSTD, FLAG_L1_COMPACT, FORMAT_VERSION, FileHeader, FileSchemaMeta,
    LAZY_INDEX_ENTRY_LEN, LocalityGroup, MAX_ARROW_SCHEMA_BYTES, MAX_BATCH_DECODED_BYTES,
    MAX_FRAME_RAW_BYTES, MAX_HOT_TAIL_WITH_INLINE_TOC_BYTES, MAX_LOGICAL_COLUMNS,
    MAX_MINI_BLOCK_SIZE, MAX_PACK_REFS, MAX_PHYSICAL_COLUMNS, MAX_ROW_GROUP_SIZE,
    MAX_ROW_PAYLOAD_BYTES, MAX_TOTAL_BLOCKS, MINI_BLOCK_SIZE, PACK_HEADER_LEN, PACK_POSTSCRIPT_LEN,
    POSTSCRIPT_LEN, Postscript, ROW_GROUP_SIZE, RowGroupEntry, ShreddedMapDir, ShreddedStructDir,
    ShreddedStructField, compress_guarded, encode_block_dir_soa, encode_rg_dir_soa, encode_schema,
    validate_relative_pack_path,
};
use crate::payload::chunk_row_index::{
    ChunkRowIndexBuilder, ChunkRowIndexHeader, choose_cr01_num_buckets,
};
use crate::payload::chunker::{DedupBypassDetector, INLINE_PAYLOAD_THRESHOLD};
use crate::payload::pack::{ChunkPackBuilder, PackWriteOptions, PackWriteStats};
use crate::payload::{
    EncodedPayloadRefs, PayloadRefRow, encode_payload_refs_adaptive, encode_payload_refs_l0_direct,
    encode_payload_refs_l0_from_bytes,
};
use crate::simd::bloom::Sbbf;
use crate::types::{FormatField, FormatSchema, PhysicalType};

use crate::column::as_flat_cow;
#[cfg(test)]
pub(crate) use crate::column::{
    concat_column_refs, concat_flat_columns, estimate_column_bytes,
    estimate_column_slice_materialized_bytes,
};
use concat::{
    NestedPayloadTree, StoredProbeScratch, concat_rg_column,
    estimate_column_slice_non_payload_bytes, estimate_column_slice_non_payload_stored_bytes,
    estimate_nested_payload_slice_raw_bytes,
};
pub use l0_payload::L0_LOCAL_PACK_IDX;
#[cfg(test)]
pub(crate) use l0_payload::L0_PAYLOAD_DIR_MAGIC;
use l0_payload::LocalL0PayloadBuilder;
pub use spill::DEFAULT_EMBEDDED_PACK_SPILL_BYTES;
pub(crate) use spill::SpillBuffer;
use tail::{
    HOT_TAIL_HARD_BUDGET_BYTES, assemble_hot_tail_and_lazy, decide_hot_tail_placement,
    encode_narrow_trigram_section,
};

/// Default maximum encoded/stored bytes per PAX Row Group before auto-flushing (64 MiB).
const DEFAULT_MAX_ROW_GROUP_BYTES: usize = 64 * 1024 * 1024;
/// Hard cap on buffered materialized raw non-payload bytes per RG (252 MiB), leaving 4 MiB
/// headroom below `MAX_BATCH_DECODED_BYTES` (256 MiB) for block framing headers even on
/// `Codec::None` fallback.
const MAX_RG_RAW_BUFFER_BYTES: usize = MAX_BATCH_DECODED_BYTES - 4 * 1024 * 1024;
/// Conservative per-column per-mini-block materialized raw byte cap (48 MiB), leaving 16 MiB
/// headroom below `MAX_BLOCK_RAW_BYTES` (64 MiB) for nested headers, validity bitmaps, and
/// dict/FSST decode buffers.
const MAX_COL_MB_RAW_BYTES: usize = 48 * 1024 * 1024;

type PrechunkedRefs<'a> = (
    &'a HashMap<usize, Vec<PayloadRefRow>>,
    Option<&'a mut crate::reader::StreamingL0Payload>,
);
type Rg0DictResult = (FileDict, Vec<u32>, Option<Bitmap>);

/// Generic physical layout, column-tiering, and dictionary/bloom hints for [`CetraWriter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutHints {
    /// Ordered tiers of `Core` column names placed sequentially at the front of each Row Group.
    pub core_col_tiers: Vec<Vec<String>>,
    /// `MapUtf8` column names whose shredded sub-columns are placed after `hot_shredded_after_tier`.
    pub hot_shredded_map_cols: Vec<String>,
    /// Tier index after which `HotShredded` map sub-columns are placed; if `None` or
    /// `>= core_col_tiers.len()`, `HotShredded` is emitted immediately before `OtherShredded` (never dropped).
    pub hot_shredded_after_tier: Option<usize>,
    /// Column names forced into [`LocalityGroup::WideRow`].
    pub wide_cols: Vec<String>,
    /// Column names treated as known low-cardinality dictionary candidates.
    pub dict_hint_cols: Vec<String>,
    /// Column names excluded from dictionary encoding in `WriteProfile::L0Fast`.
    pub l0_dict_exclude_cols: Vec<String>,
    /// High-cardinality column names excluded from RG0 dictionary building.
    pub high_cardinality_cols: Vec<String>,
    /// Columns whose values are unique per row so `build_rg_sbbf` skips sort+dedup in `L1Compact`.
    pub unique_bloom_cols: Vec<String>,
    /// When `true`, promotes large non-dict `Core` `Utf8` columns on RG0 to `LocalityGroup::WideRow`.
    pub auto_promote_wide_utf8: bool,
}

impl Default for LayoutHints {
    fn default() -> Self {
        Self {
            core_col_tiers: Vec::new(),
            hot_shredded_map_cols: Vec::new(),
            hot_shredded_after_tier: None,
            wide_cols: Vec::new(),
            dict_hint_cols: Vec::new(),
            l0_dict_exclude_cols: Vec::new(),
            high_cardinality_cols: Vec::new(),
            unique_bloom_cols: Vec::new(),
            auto_promote_wide_utf8: true,
        }
    }
}

/// Options governing an embedded self-contained `.ctpk` pack inside a `.cetra` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddedPackOptions {
    /// Pack encoding, compression, and trigram index options.
    pub pack_options: PackWriteOptions,
    /// RAM threshold before spilling staged embedded `.ctpk` bytes to a temp file (default 32 MiB).
    pub spill_threshold_bytes: usize,
}

impl Default for EmbeddedPackOptions {
    fn default() -> Self {
        Self {
            pack_options: PackWriteOptions::default(),
            spill_threshold_bytes: DEFAULT_EMBEDDED_PACK_SPILL_BYTES,
        }
    }
}

/// Chunk pack emission mode for [`CetraWriter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackMode {
    /// Local `L0P2` frames inside each RG (default for `WriteProfile::L0Fast`).
    LocalL0,
    /// External sibling `.ctpk` pack passed via `new` / `new_with_owned_pack` (default for `WriteProfile::L1Compact`).
    External,
    /// Self-contained `.ctpk` embedded after Data RGs and before `CR01`/lazy indexes/Hot Tail (`WriteProfile::L1Compact` only).
    Embedded(EmbeddedPackOptions),
}

/// Configuration options for [`CetraWriter`].
#[derive(Clone)]
pub struct WriteOptions {
    /// Encoding and compression profile (`L0Fast` vs `L1Compact`).
    pub profile: WriteProfile,
    /// Chunk pack emission mode (`LocalL0`, `External`, or self-contained `Embedded`).
    pub pack_mode: PackMode,
    /// Optional explicit relative external pack paths parallel to `pack_ids`.
    pub pack_paths: Vec<String>,
    /// Optional opaque Arrow IPC Schema FlatBuffer bytes (`FLAG_HAS_ARROW_SCHEMA`).
    pub arrow_schema_ipc: Option<Vec<u8>>,
    /// Logical column indices forming the sort key.
    pub sort_cols: Vec<u16>,
    /// DecodedColumn names that receive SBBF bloom filters.
    pub bloom_cols: Vec<String>,
    /// Primary bloom column placed directly inside the Hot Tail (default: `None`).
    pub hot_bloom_col: Option<String>,
    /// Heavy `Utf8` or `Binary` column names stored as `ExternalPayload` (`PayloadRefs`).
    pub payload_cols: Vec<String>,
    /// Narrow `Utf8` column names receiving per-block `TrigramBloom` in `L1Compact` when not dict-encoded.
    pub narrow_trigram_cols: Vec<String>,
    /// Generic physical layout, column-tiering, and dictionary/bloom hints.
    pub layout: LayoutHints,
    /// Rows per PAX Row Group (default: `131_072`).
    pub row_group_size: usize,
    /// Maximum encoded/stored bytes per PAX Row Group before flushing (default: `64 MiB`,
    /// valid range: `1..=MAX_BATCH_DECODED_BYTES / 2`).
    pub max_row_group_bytes: usize,
    /// Rows per Mini-Block (default: `8_192`).
    pub mini_block_size: usize,
    /// Zstd compression level (`-5` for `L0Fast`, `3` for `L1Compact`).
    pub zstd_level: i32,
    /// Whether to LZ4-compress the Hot Tail body when smaller (default: `true`).
    pub compress_hot_tail_lz4: bool,
    /// External `.ctpk` pack ID when writing `L1Compact` with a [`ChunkPackBuilder`].
    pub pack_id: Option<[u8; 16]>,
    /// Number of worker threads for parallel Row Group encoding (default: `1`).
    pub write_threads: usize,
    /// Optional pluggable [`crate::TaskExecutor`] used for parallel Row Group encoding instead
    /// of cetra-format's internal fallback worker pool.
    pub executor: Option<Arc<dyn crate::parallel::TaskExecutor>>,
}

impl fmt::Debug for WriteOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteOptions")
            .field("profile", &self.profile)
            .field("pack_mode", &self.pack_mode)
            .field("pack_paths_len", &self.pack_paths.len())
            .field(
                "arrow_schema_ipc_len",
                &self.arrow_schema_ipc.as_ref().map(Vec::len),
            )
            .field("layout", &self.layout)
            .field("sort_cols", &self.sort_cols)
            .field("bloom_cols", &self.bloom_cols)
            .field("hot_bloom_col", &self.hot_bloom_col)
            .field("payload_cols", &self.payload_cols)
            .field("narrow_trigram_cols", &self.narrow_trigram_cols)
            .field("row_group_size", &self.row_group_size)
            .field("max_row_group_bytes", &self.max_row_group_bytes)
            .field("mini_block_size", &self.mini_block_size)
            .field("zstd_level", &self.zstd_level)
            .field("compress_hot_tail_lz4", &self.compress_hot_tail_lz4)
            .field("pack_id", &self.pack_id)
            .field("write_threads", &self.write_threads)
            .field("has_executor", &self.executor.is_some())
            .finish()
    }
}

impl PartialEq for WriteOptions {
    fn eq(&self, other: &Self) -> bool {
        self.profile == other.profile
            && self.pack_mode == other.pack_mode
            && self.pack_paths == other.pack_paths
            && self.arrow_schema_ipc == other.arrow_schema_ipc
            && self.layout == other.layout
            && self.sort_cols == other.sort_cols
            && self.bloom_cols == other.bloom_cols
            && self.hot_bloom_col == other.hot_bloom_col
            && self.payload_cols == other.payload_cols
            && self.narrow_trigram_cols == other.narrow_trigram_cols
            && self.row_group_size == other.row_group_size
            && self.max_row_group_bytes == other.max_row_group_bytes
            && self.mini_block_size == other.mini_block_size
            && self.zstd_level == other.zstd_level
            && self.compress_hot_tail_lz4 == other.compress_hot_tail_lz4
            && self.pack_id == other.pack_id
            && self.write_threads == other.write_threads
    }
}

impl Eq for WriteOptions {}

impl Default for WriteOptions {
    fn default() -> Self {
        Self::new(WriteProfile::L1Compact)
    }
}

impl WriteOptions {
    /// Builds [`WriteOptions`] with generic defaults for `profile`.
    pub fn new(profile: WriteProfile) -> Self {
        let (zstd_level, pack_mode) = match profile {
            WriteProfile::L0Fast => (-5, PackMode::LocalL0),
            WriteProfile::L1Compact => (3, PackMode::External),
        };
        Self {
            profile,
            pack_mode,
            pack_paths: Vec::new(),
            arrow_schema_ipc: None,
            sort_cols: Vec::new(),
            bloom_cols: Vec::new(),
            hot_bloom_col: None,
            payload_cols: Vec::new(),
            narrow_trigram_cols: Vec::new(),
            layout: LayoutHints::default(),
            row_group_size: ROW_GROUP_SIZE,
            max_row_group_bytes: DEFAULT_MAX_ROW_GROUP_BYTES,
            mini_block_size: MINI_BLOCK_SIZE,
            zstd_level,
            compress_hot_tail_lz4: true,
            pack_id: None,
            write_threads: 1,
            executor: None,
        }
    }
}

#[cfg(test)]
fn test_otel_layout_hints() -> LayoutHints {
    let to_owned_vec =
        |items: &[&str]| -> Vec<String> { items.iter().map(|&s| s.to_owned()).collect() };
    LayoutHints {
        core_col_tiers: vec![
            to_owned_vec(&[
                "status",
                "span_kind",
                "model",
                "name",
                "data_type",
                "value_num",
                "value_str",
            ]),
            to_owned_vec(&["start_time", "created_at"]),
            to_owned_vec(&["trace_id"]),
            to_owned_vec(&["cost_total", "total_tokens"]),
            to_owned_vec(&[
                "span_id",
                "score_id",
                "parent_span_id",
                "user_id",
                "session_id",
                "end_time",
                "ingest_time",
            ]),
            to_owned_vec(&[
                "duration_ns",
                "environment",
                "provider",
                "service_name",
                "release",
            ]),
        ],
        hot_shredded_map_cols: vec!["metadata".to_owned()],
        hot_shredded_after_tier: Some(1),
        wide_cols: to_owned_vec(&[
            "input_preview",
            "output_preview",
            "status_message",
            "request_params",
            "attributes",
            "resource_attributes",
            "metadata",
            "events",
            "links",
            "tags",
            "media_refs",
            "truncated",
            "conventions",
            "reason",
        ]),
        dict_hint_cols: to_owned_vec(&[
            "name",
            "kind",
            "status",
            "status_code",
            "target",
            "model",
            "request_model",
            "response_model",
            "provider",
            "operation",
            "finish_reason",
            "service_name",
            "span_kind",
            "environment",
            "release",
            "session_id",
            "user_id",
            "prompt_name",
            "prompt_version",
            "deployment",
            "framework",
            "sdk_name",
            "data_type",
            "source",
            "cost_source",
            "input_format",
            "output_format",
            "scope_name",
            "scope_version",
        ]),
        l0_dict_exclude_cols: to_owned_vec(&["session_id", "user_id"]),
        high_cardinality_cols: to_owned_vec(&["trace_id", "span_id", "parent_span_id", "score_id"]),
        unique_bloom_cols: to_owned_vec(&["span_id", "score_id"]),
        auto_promote_wide_utf8: false,
    }
}

#[cfg(test)]
pub(crate) fn test_spans_write_options(profile: WriteProfile) -> WriteOptions {
    let mut opts = WriteOptions::new(profile);
    opts.layout = test_otel_layout_hints();
    opts.hot_bloom_col = Some("trace_id".to_owned());
    opts.bloom_cols = match profile {
        WriteProfile::L0Fast => vec![
            "trace_id".to_owned(),
            "session_id".to_owned(),
            "user_id".to_owned(),
        ],
        WriteProfile::L1Compact => vec![
            "trace_id".to_owned(),
            "span_id".to_owned(),
            "session_id".to_owned(),
            "user_id".to_owned(),
        ],
    };
    opts.payload_cols = vec![
        "input".to_owned(),
        "output".to_owned(),
        "system_instructions".to_owned(),
        "tool_definitions".to_owned(),
    ];
    if profile == WriteProfile::L1Compact {
        opts.narrow_trigram_cols = vec![
            "name".to_owned(),
            "input".to_owned(),
            "output".to_owned(),
            "system_instructions".to_owned(),
        ];
    }
    opts
}

#[cfg(test)]
pub(crate) fn test_traces_write_options(profile: WriteProfile) -> WriteOptions {
    let mut opts = WriteOptions::new(profile);
    opts.layout = test_otel_layout_hints();
    opts.hot_bloom_col = Some("trace_id".to_owned());
    opts.bloom_cols = vec![
        "trace_id".to_owned(),
        "session_id".to_owned(),
        "user_id".to_owned(),
    ];
    opts
}

#[cfg(test)]
pub(crate) fn test_scores_write_options(profile: WriteProfile) -> WriteOptions {
    let mut opts = WriteOptions::new(profile);
    opts.layout = test_otel_layout_hints();
    opts.hot_bloom_col = Some("trace_id".to_owned());
    opts.bloom_cols = vec!["trace_id".to_owned(), "score_id".to_owned()];
    opts
}

/// Summary statistics returned by [`CetraWriter::finish`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteStats {
    /// Total serialized `.cetra` file length in bytes.
    pub total_bytes: u64,
    /// Total rows written.
    pub row_count: u64,
    /// Number of Row Groups written.
    pub num_row_groups: u32,
    /// Total Mini-Blocks written across all physical columns.
    pub total_blocks: u32,
    /// Stored byte length of the Hot Tail (including the 112 B Postscript).
    pub hot_tail_bytes: u32,
    /// Uncompressed byte length of the Hot Tail body.
    pub hot_tail_raw_bytes: u32,
    /// Total bytes written in `Core` locality group regions.
    pub core_bytes: u64,
    /// Total bytes written in `WideRow` locality group regions.
    pub wide_bytes: u64,
    /// Total bytes written in local `L0Payload` regions.
    pub l0_payload_bytes: u64,
    /// Total bytes written in Lazy Index sections.
    pub lazy_index_bytes: u64,
    /// Number of shredded map sub-columns promoted on RG0.
    pub shredded_subcols: u16,
    /// Number of shredded struct child columns allocated for `Struct`/`List<Struct>` trees.
    pub shredded_struct_cols: u16,
    /// External or embedded `.ctpk` pack IDs referenced by this file.
    pub pack_ids: Vec<[u8; 16]>,
    /// Stored byte length of the embedded `.ctpk` pack (`0` unless `FLAG_EMBEDDED_PACK` is set).
    pub embedded_pack_bytes: u64,
}

enum PackBuilderTarget<'a, PW: Write> {
    Borrowed(&'a mut ChunkPackBuilder<PW>),
    Owned(Box<ChunkPackBuilder<PW>>),
    Embedded(Box<ChunkPackBuilder<SpillBuffer>>),
    PrebuiltEmbedded {
        pack_id: [u8; 16],
        spill: SpillBuffer,
    },
}

impl<PW: Write> PackBuilderTarget<'_, PW> {
    fn enable_boundary_tracking(&mut self) {
        match self {
            Self::Borrowed(pb) => pb.enable_boundary_tracking(),
            Self::Owned(pb) => pb.enable_boundary_tracking(),
            Self::Embedded(pb) => pb.enable_boundary_tracking(),
            Self::PrebuiltEmbedded { .. } => {}
        }
    }

    fn append_blob(&mut self, bytes: &[u8]) -> Result<Vec<u32>, FormatError> {
        match self {
            Self::Borrowed(pb) => pb.append_blob(bytes),
            Self::Owned(pb) => pb.append_blob(bytes),
            Self::Embedded(pb) => pb.append_blob(bytes),
            Self::PrebuiltEmbedded { .. } => Err(FormatError::SchemaMismatch {
                reason: "cannot intern blob into prebuilt embedded pack",
            }),
        }
    }

    fn append_raw_bypass_with_edge(
        &mut self,
        bytes: &[u8],
        emit_edge: bool,
    ) -> Result<u32, FormatError> {
        match self {
            Self::Borrowed(pb) => pb.append_raw_bypass_with_edge(bytes, emit_edge),
            Self::Owned(pb) => pb.append_raw_bypass_with_edge(bytes, emit_edge),
            Self::Embedded(pb) => pb.append_raw_bypass_with_edge(bytes, emit_edge),
            Self::PrebuiltEmbedded { .. } => Err(FormatError::SchemaMismatch {
                reason: "cannot append raw bypass chunk into prebuilt embedded pack",
            }),
        }
    }

    fn intern_chunk(&mut self, bytes: &[u8]) -> Result<u32, FormatError> {
        match self {
            Self::Borrowed(pb) => pb.intern_chunk(bytes),
            Self::Owned(pb) => pb.intern_chunk(bytes),
            Self::Embedded(pb) => pb.intern_chunk(bytes),
            Self::PrebuiltEmbedded { .. } => Err(FormatError::SchemaMismatch {
                reason: "cannot intern chunk into prebuilt embedded pack",
            }),
        }
    }

    fn lookup_prefix(&self, bytes: &[u8]) -> Option<(usize, &[(u16, u32)])> {
        match self {
            Self::Borrowed(pb) => pb.lookup_prefix(bytes),
            Self::Owned(pb) => pb.lookup_prefix(bytes),
            Self::Embedded(pb) => pb.lookup_prefix(bytes),
            Self::PrebuiltEmbedded { .. } => None,
        }
    }

    fn insert_prefix(&mut self, prefix: &[u8], prefix_refs: &[(u16, u32)]) {
        match self {
            Self::Borrowed(pb) => pb.insert_prefix(prefix, prefix_refs),
            Self::Owned(pb) => pb.insert_prefix(prefix, prefix_refs),
            Self::Embedded(pb) => pb.insert_prefix(prefix, prefix_refs),
            Self::PrebuiltEmbedded { .. } => {}
        }
    }

    fn mark_boundary_chunks(&mut self, chunk_ids: &[u32]) {
        match self {
            Self::Borrowed(pb) => pb.mark_boundary_chunks(chunk_ids),
            Self::Owned(pb) => pb.mark_boundary_chunks(chunk_ids),
            Self::Embedded(pb) => pb.mark_boundary_chunks(chunk_ids),
            Self::PrebuiltEmbedded { .. } => {}
        }
    }
}

pub(super) struct PendingPayloadMb {
    pub(super) mb_len: u16,
    pub(super) null_count: u16,
    pub(super) extra_flags: u8,
    pub(super) encoded: EncodedPayloadRefs,
    pub(super) inline_trigram: Option<Vec<u8>>,
    pub(super) pack_mask: u64,
}

/// Streaming bounded-memory PAX writer producing `.cetra` files.
pub struct CetraWriter<'a, W: Write, PW: Write = std::io::Cursor<Vec<u8>>> {
    out: W,
    schema: Arc<FormatSchema>,
    options: WriteOptions,
    pack_builder: Option<PackBuilderTarget<'a, PW>>,
    logical_locality: Vec<LocalityGroup>,
    bloom_col_set: HashSet<usize>,
    hot_bloom_col_idx: Option<usize>,
    narrow_trigram_col_set: HashSet<usize>,
    pack_ids: Vec<[u8; 16]>,
    pack_hints: Vec<ExternalPackHint>,
    uses_external_pack: bool,

    // Bounded 1-RG input buffer (`<= row_group_size` rows).
    rg_buf_cols: Vec<Vec<DecodedColumn>>,
    rg_buf_rows: usize,
    rg_buf_est_non_payload_bytes: usize,
    rg_buf_est_nested_payload_bytes: usize,
    rg_buf_probed_stored_bytes: usize,
    rg_buf_unprobed_raw_bytes: usize,
    rg_buf_unprobed_pieces: Vec<usize>,
    rg_buf_cur_mb_col_raw: Vec<usize>,
    // Zero-copy L0Fast / local ExternalPayload accumulators for the current partial RG.
    pending_l0_local: LocalL0PayloadBuilder,
    pending_l0_mbs: HashMap<usize, Vec<PendingPayloadMb>>,
    pending_l0_partial: HashMap<usize, Vec<PayloadRefRow>>,

    // RG0-initialized file-level schema/dict state.
    rg0_initialized: bool,
    shredded_maps: Vec<ShreddedMapDir>,
    logical_to_shredded: HashMap<usize, usize>,
    shredded_structs: Vec<ShreddedStructDir>,
    logical_to_shredded_struct: HashMap<usize, usize>,
    shredded_struct_leaves: Vec<ShreddedStructLeafMeta>,
    shredded_payload_leaves: HashSet<usize>,
    nested_payload_trees: Vec<Option<NestedPayloadTree>>,
    has_nested_payload_cols: bool,
    shredded_struct_cols: u16,
    phys_col_meta: Vec<PhysColWriteState>,
    phys_col_types: Vec<PhysicalType>,
    phys_blocks: Vec<Vec<BlockEntry>>,

    // Flushed Row Group directory entries (RG data streams directly into `out`).
    rg_entries: Vec<RowGroupEntry>,
    cur_data_offset: u64,
    total_rows: u64,
    core_bytes: u64,
    wide_bytes: u64,
    l0_payload_bytes: u64,

    // Per-column per-RG SBBF bloom accumulators (keyed by logical column index).
    bloom_rgs: HashMap<usize, Vec<Sbbf>>,
    bloom_has_values: HashMap<usize, bool>,
    // Per-column W4 bypass detectors (keyed by logical column index).
    bypass_detectors: HashMap<usize, DedupBypassDetector>,
    // Per-column trigram blooms for narrow_trigram_cols (keyed by logical column index).
    narrow_trigrams: HashMap<usize, Vec<Option<Vec<u8>>>>,
    // Per-column CR01 `(pack_idx, cid, global_row_id)` entries for `L1Compact` ExternalPayload.
    cr01_entries: HashMap<usize, Vec<(u16, u32, u32)>>,
    // Highest chunk_id observed per logical payload col for dedup hit tracking.
    max_chunk_id_seen: HashMap<usize, u32>,
    // Precomputed RG0 FileDict codes + column null bitmaps from `init_rg0` to avoid double-hashing.
    rg0_dict_codes: HashMap<usize, (Vec<u32>, Option<Bitmap>)>,
}

struct PhysColWriteState {
    phys_col_id: u16,
    logical_col_id: u16,
    locality_group: LocalityGroup,
    is_shredded_subcol: bool,
    is_payload_refs: bool,
    is_varlen_child: bool,
    dict: Option<Arc<FileDict>>,
    used_dict_encoding: bool,
    has_non_dict_data_block: bool,
    null_count_total: u32,
}

#[derive(Clone)]
struct ShreddedStructLeafMeta {
    phys_col_id: usize,
    dotted_path: String,
    data_type: PhysicalType,
    locality_group: LocalityGroup,
    is_varlen_child: bool,
}

impl<W: Write, PW: Write> fmt::Debug for CetraWriter<'_, W, PW> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CetraWriter")
            .field("profile", &self.options.profile)
            .field("logical_cols", &self.schema.len())
            .field("phys_cols", &self.phys_col_meta.len())
            .field("total_rows", &self.total_rows)
            .field("rg_buf_rows", &self.rg_buf_rows)
            .field("num_row_groups", &self.rg_entries.len())
            .finish()
    }
}

impl<'a, W: Write> CetraWriter<'a, W, std::io::Cursor<Vec<u8>>> {
    /// Creates a new streaming [`CetraWriter`] writing into `out` for `schema` and `options`.
    ///
    /// Writes the static 32-byte `FileHeader` immediately without requiring `Seek`.
    pub fn new(
        out: W,
        schema: Arc<FormatSchema>,
        options: WriteOptions,
        pack_builder: Option<&'a mut ChunkPackBuilder>,
    ) -> Result<Self, FormatError> {
        Self::new_with_borrowed_pack(out, schema, options, pack_builder)
    }
}

impl<W: Write, PW: Write> CetraWriter<'static, W, PW> {
    /// Creates a `'static` [`CetraWriter`] that owns its optional streaming [`ChunkPackBuilder`].
    ///
    /// When `options.pack_id` is `None` and `pack` is `Some(ref p)`, automatically sets
    /// `options.pack_id = Some(p.pack_id())` so callers never fall back to `[0u8; 16]`.
    pub fn new_with_owned_pack(
        out: W,
        schema: Arc<FormatSchema>,
        options: WriteOptions,
        pack: Option<ChunkPackBuilder<PW>>,
    ) -> Result<Self, FormatError> {
        Self::new_with_owned_pack_scoped(out, schema, options, pack)
    }
}

impl<'a, W: Write, PW: Write> CetraWriter<'a, W, PW> {
    /// Creates a [`CetraWriter`] that takes ownership of its optional [`ChunkPackBuilder`]. The
    /// writer's lifetime `'a` is free, so generic callers need no `PW: 'static` bound.
    ///
    /// Behaves exactly like [`CetraWriter::new_with_owned_pack`], which delegates here.
    pub(crate) fn new_with_owned_pack_scoped(
        out: W,
        schema: Arc<FormatSchema>,
        mut options: WriteOptions,
        pack: Option<ChunkPackBuilder<PW>>,
    ) -> Result<Self, FormatError> {
        if let Some(ref p) = pack {
            match options.pack_id {
                None => options.pack_id = Some(p.pack_id()),
                Some(id) if id != p.pack_id() => {
                    return Err(FormatError::SchemaMismatch {
                        reason: "WriteOptions::pack_id does not match owned ChunkPackBuilder::pack_id",
                    });
                }
                Some(_) => {}
            }
        }
        Self::new_inner(
            out,
            schema,
            options,
            pack.map(|p| PackBuilderTarget::Owned(Box::new(p))),
        )
    }
}

/// Checks the write options that do not need the pack builder's contents: column bounds, sort
/// columns, profile and pack-mode combinations, pack paths and the Arrow schema IPC size.
/// Shared by [`CetraWriter`] and `ArrowCetraWriter`, which calls it eagerly while it samples.
pub(crate) fn validate_write_options(
    schema_len: usize,
    options: &WriteOptions,
    has_pack_builder: bool,
) -> Result<(), FormatError> {
    if schema_len == 0 {
        return Err(FormatError::SchemaMismatch {
            reason: "schema must contain at least one field",
        });
    }
    if schema_len > MAX_LOGICAL_COLUMNS {
        return Err(FormatError::BoundsExceeded {
            reason: "schema column count exceeds MAX_LOGICAL_COLUMNS",
        });
    }
    if options.row_group_size == 0 || options.row_group_size > MAX_ROW_GROUP_SIZE {
        return Err(FormatError::BoundsExceeded {
            reason: "row_group_size must be in 1..=MAX_ROW_GROUP_SIZE",
        });
    }
    if options.max_row_group_bytes == 0 || options.max_row_group_bytes > MAX_BATCH_DECODED_BYTES / 2
    {
        return Err(FormatError::BoundsExceeded {
            reason: "max_row_group_bytes must be in 1..=MAX_BATCH_DECODED_BYTES / 2",
        });
    }
    if options.mini_block_size == 0 || options.mini_block_size > MAX_MINI_BLOCK_SIZE {
        return Err(FormatError::BoundsExceeded {
            reason: "mini_block_size must be in 1..=MAX_MINI_BLOCK_SIZE",
        });
    }
    if options.sort_cols.len() > u8::MAX as usize || options.sort_cols.len() > schema_len {
        return Err(FormatError::SchemaMismatch {
            reason: "invalid sort_cols count",
        });
    }
    let mut seen_sort = HashSet::with_capacity(options.sort_cols.len());
    for &sc in &options.sort_cols {
        if (sc as usize) >= schema_len {
            return Err(FormatError::SchemaMismatch {
                reason: "sort column index out of bounds",
            });
        }
        if !seen_sort.insert(sc) {
            return Err(FormatError::SchemaMismatch {
                reason: "duplicate sort column index",
            });
        }
    }

    if options.profile == WriteProfile::L0Fast && matches!(options.pack_mode, PackMode::Embedded(_))
    {
        return Err(FormatError::SchemaMismatch {
            reason: "PackMode::Embedded requires WriteProfile::L1Compact",
        });
    }
    if options.pack_mode == PackMode::LocalL0 && has_pack_builder {
        return Err(FormatError::SchemaMismatch {
            reason: "PackMode::LocalL0 cannot be combined with a ChunkPackBuilder",
        });
    }
    if matches!(options.pack_mode, PackMode::Embedded(_))
        && (has_pack_builder || !options.pack_paths.is_empty())
    {
        return Err(FormatError::SchemaMismatch {
            reason: "PackMode::Embedded cannot be combined with external pack_builder or pack_paths",
        });
    }
    for path in &options.pack_paths {
        validate_relative_pack_path(path)?;
    }
    if let Some(ref ipc) = options.arrow_schema_ipc {
        if ipc.is_empty() {
            return Err(FormatError::SchemaMismatch {
                reason: "arrow_schema_ipc cannot be empty",
            });
        }
        if ipc.len() > MAX_ARROW_SCHEMA_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "arrow_schema_ipc exceeds MAX_ARROW_SCHEMA_BYTES",
            });
        }
    }
    Ok(())
}

impl<'a, W: Write, PW: Write> CetraWriter<'a, W, PW> {
    /// Creates a [`CetraWriter`] that borrows an external [`ChunkPackBuilder`] for the file's lifetime.
    pub(crate) fn new_with_borrowed_pack(
        out: W,
        schema: Arc<FormatSchema>,
        options: WriteOptions,
        pack_builder: Option<&'a mut ChunkPackBuilder<PW>>,
    ) -> Result<Self, FormatError> {
        Self::new_inner(
            out,
            schema,
            options,
            pack_builder.map(PackBuilderTarget::Borrowed),
        )
    }

    fn new_inner(
        mut out: W,
        schema: Arc<FormatSchema>,
        options: WriteOptions,
        mut pack_builder: Option<PackBuilderTarget<'a, PW>>,
    ) -> Result<Self, FormatError> {
        validate_write_options(schema.len(), &options, pack_builder.is_some())?;
        let fields = schema.fields();

        if let PackMode::Embedded(emb) = options.pack_mode {
            let emb_pack_id = options.pack_id.unwrap_or_else(generate_embedded_pack_id);
            let mut pb = ChunkPackBuilder::new_streaming(
                emb_pack_id,
                emb.pack_options,
                SpillBuffer::new(emb.spill_threshold_bytes),
            )?;
            pb.enable_boundary_tracking();
            pack_builder = Some(PackBuilderTarget::Embedded(Box::new(pb)));
        }

        let payload_names: HashSet<&str> =
            options.payload_cols.iter().map(String::as_str).collect();
        let wide_names: HashSet<&str> = options
            .layout
            .wide_cols
            .iter()
            .map(String::as_str)
            .collect();
        let core_tier_names: HashSet<&str> = options
            .layout
            .core_col_tiers
            .iter()
            .flatten()
            .map(String::as_str)
            .collect();
        let mut logical_locality = Vec::with_capacity(fields.len());
        let mut phys_col_meta = Vec::with_capacity(fields.len());
        let mut phys_col_types = Vec::with_capacity(fields.len());

        for (idx, field) in fields.iter().enumerate() {
            field.data_type.validate(crate::MAX_NESTING_DEPTH)?;
            let lg = classify_locality_group(field, &payload_names, &wide_names, &core_tier_names);
            logical_locality.push(lg);
            phys_col_types.push(field.data_type.clone());
            phys_col_meta.push(PhysColWriteState {
                phys_col_id: idx as u16,
                logical_col_id: idx as u16,
                locality_group: lg,
                is_shredded_subcol: false,
                is_payload_refs: lg == LocalityGroup::ExternalPayload,
                is_varlen_child: false,
                dict: None,
                used_dict_encoding: false,
                has_non_dict_data_block: false,
                null_count_total: 0,
            });
        }

        let mut shredded_structs = Vec::new();
        let mut logical_to_shredded_struct = HashMap::new();
        let mut shredded_struct_leaves = Vec::new();
        for (idx, field) in fields.iter().enumerate() {
            if let Some((list_depth, struct_fields)) = peel_shredded_struct_type(&field.data_type) {
                let parent_lg = logical_locality[idx];
                let under_list = list_depth > 0;
                let children = allocate_shredded_struct_children(
                    idx,
                    parent_lg,
                    &field.name,
                    struct_fields,
                    under_list,
                    &mut phys_col_meta,
                    &mut phys_col_types,
                    &mut shredded_struct_leaves,
                )?;
                let dir_idx = shredded_structs.len();
                shredded_structs.push(ShreddedStructDir {
                    logical_col_idx: idx as u16,
                    list_depth,
                    children,
                });
                logical_to_shredded_struct.insert(idx, dir_idx);
            }
        }
        let shredded_struct_cols = (phys_col_meta.len() - fields.len()) as u16;

        let mut shredded_payload_leaves = HashSet::new();
        for leaf in &mut shredded_struct_leaves {
            if schema.index_of(&leaf.dotted_path).is_none()
                && matches!(leaf.data_type, PhysicalType::Utf8 | PhysicalType::Binary)
                && payload_names.contains(leaf.dotted_path.as_str())
            {
                leaf.locality_group = LocalityGroup::ExternalPayload;
                phys_col_meta[leaf.phys_col_id].locality_group = LocalityGroup::ExternalPayload;
                phys_col_meta[leaf.phys_col_id].is_payload_refs = true;
                shredded_payload_leaves.insert(leaf.phys_col_id);
            }
        }

        let mut nested_payload_trees: Vec<Option<NestedPayloadTree>> = vec![None; fields.len()];
        let mut has_nested_payload_cols = false;
        for dir in &shredded_structs {
            let lidx = dir.logical_col_idx as usize;
            if let Some(tree) =
                build_nested_payload_tree(dir.list_depth, &dir.children, &shredded_payload_leaves)
            {
                nested_payload_trees[lidx] = Some(tree);
                has_nested_payload_cols = true;
            }
        }

        for &sc in &options.sort_cols {
            if logical_locality[sc as usize] == LocalityGroup::ExternalPayload {
                return Err(FormatError::SchemaMismatch {
                    reason: "sort column cannot be an ExternalPayload column",
                });
            }
        }

        let mut bloom_col_set = HashSet::new();
        let mut bloom_rgs = HashMap::new();
        let mut bloom_has_values = HashMap::new();
        for name in &options.bloom_cols {
            if let Some(idx) = schema.index_of(name) {
                if logical_locality[idx] == LocalityGroup::ExternalPayload {
                    return Err(FormatError::SchemaMismatch {
                        reason: "bloom column cannot be an ExternalPayload column",
                    });
                }
                bloom_col_set.insert(idx);
                bloom_rgs.insert(idx, Vec::new());
                bloom_has_values.insert(idx, false);
            }
        }
        let hot_bloom_col_idx = match options
            .hot_bloom_col
            .as_deref()
            .and_then(|name| schema.index_of(name))
        {
            Some(idx) if logical_locality[idx] == LocalityGroup::ExternalPayload => {
                return Err(FormatError::SchemaMismatch {
                    reason: "hot_bloom_col cannot be an ExternalPayload column",
                });
            }
            other => other,
        };
        if let Some(idx) = hot_bloom_col_idx {
            bloom_col_set.insert(idx);
            bloom_rgs.entry(idx).or_default();
            bloom_has_values.entry(idx).or_insert(false);
        }

        let mut narrow_trigram_col_set = HashSet::new();
        let mut narrow_trigrams = HashMap::new();
        if options.profile == WriteProfile::L1Compact {
            for name in &options.narrow_trigram_cols {
                if let Some(idx) = schema.index_of(name) {
                    if fields[idx].data_type == PhysicalType::Utf8 {
                        narrow_trigram_col_set.insert(idx);
                        narrow_trigrams.insert(idx, Vec::new());
                    }
                } else if let Some(leaf) = shredded_struct_leaves
                    .iter()
                    .find(|l| &l.dotted_path == name && l.data_type == PhysicalType::Utf8)
                {
                    narrow_trigram_col_set.insert(leaf.phys_col_id);
                    narrow_trigrams.insert(leaf.phys_col_id, Vec::new());
                }
            }
        }

        if let Some(pb) = pack_builder.as_mut() {
            pb.enable_boundary_tracking();
        }
        let pack_ids = match (&pack_builder, options.pack_id) {
            (Some(PackBuilderTarget::Borrowed(_) | PackBuilderTarget::Owned(_)), Some(id)) => {
                vec![id]
            }
            _ => Vec::new(),
        };

        let mut header_flags = 0u16;
        if options.profile == WriteProfile::L1Compact {
            header_flags |= FLAG_L1_COMPACT;
        }
        let header = FileHeader {
            format_version: FORMAT_VERSION,
            flags: header_flags,
            reserved_kind: 0,
            checksum_alg: CHECKSUM_ALG_CRC32C,
            reserved0: 0,
            required_features: 0,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
        };
        out.write_all(&header.encode())?;

        let num_logical = fields.len();
        let num_phys_init = phys_col_meta.len();
        let pending_l0_local = LocalL0PayloadBuilder::new_with_threads(
            l0_payload_codec(options.profile),
            options.zstd_level,
            options.write_threads,
        );
        Ok(Self {
            out,
            schema,
            options,
            pack_builder,
            logical_locality,
            bloom_col_set,
            hot_bloom_col_idx,
            narrow_trigram_col_set,
            pack_ids,
            pack_hints: Vec::new(),
            uses_external_pack: false,
            rg_buf_cols: vec![Vec::new(); num_logical],
            rg_buf_rows: 0,
            rg_buf_est_non_payload_bytes: 0,
            rg_buf_est_nested_payload_bytes: 0,
            rg_buf_probed_stored_bytes: 0,
            rg_buf_unprobed_raw_bytes: 0,
            rg_buf_unprobed_pieces: Vec::new(),
            rg_buf_cur_mb_col_raw: vec![0; num_logical],
            pending_l0_local,
            pending_l0_mbs: HashMap::new(),
            pending_l0_partial: HashMap::new(),
            rg0_initialized: false,
            shredded_maps: Vec::new(),
            logical_to_shredded: HashMap::new(),
            shredded_structs,
            logical_to_shredded_struct,
            shredded_struct_leaves,
            shredded_payload_leaves,
            nested_payload_trees,
            has_nested_payload_cols,
            shredded_struct_cols,
            phys_col_meta,
            phys_col_types,
            phys_blocks: vec![Vec::new(); num_phys_init],
            rg_entries: Vec::new(),
            cur_data_offset: FILE_HEADER_LEN as u64,
            total_rows: 0,
            core_bytes: 0,
            wide_bytes: 0,
            l0_payload_bytes: 0,
            bloom_rgs,
            bloom_has_values,
            bypass_detectors: HashMap::new(),
            narrow_trigrams,
            cr01_entries: HashMap::new(),
            max_chunk_id_seen: HashMap::new(),
            rg0_dict_codes: HashMap::new(),
        })
    }

    /// Sets or updates the external `.ctpk` `pack_id` recorded in `FileSchemaMeta`.
    pub fn set_pack_id(&mut self, pack_id: [u8; 16]) {
        if self.pack_ids.is_empty() {
            self.pack_ids.push(pack_id);
        } else {
            self.pack_ids[0] = pack_id;
        }
    }

    pub(crate) fn set_pack_ids(&mut self, pack_ids: Vec<[u8; 16]>) {
        self.pack_ids = pack_ids;
    }

    pub(crate) fn set_pack_hints(&mut self, pack_hints: Vec<ExternalPackHint>) {
        self.pack_hints = pack_hints;
    }

    pub(crate) fn phys_col_id_for_path(&self, path: &str) -> Option<usize> {
        if let Some(lidx) = self.schema.index_of(path) {
            return Some(lidx);
        }
        let fields = self.schema.fields();
        for dir in &self.shredded_structs {
            let lidx = dir.logical_col_idx as usize;
            let root_field = &fields[lidx];
            if let Some(rem) = path
                .strip_prefix(&root_field.name)
                .and_then(|r| r.strip_prefix('.'))
                && let Some((_, root_fields)) = peel_shredded_struct_type(&root_field.data_type)
                && let Some(pidx) = find_phys_col_id_in_children(root_fields, &dir.children, rem)
            {
                return Some(pidx);
            }
        }
        None
    }

    pub(crate) fn set_prebuilt_embedded_pack(
        &mut self,
        pack_id: [u8; 16],
        spill: SpillBuffer,
    ) -> Result<(), FormatError> {
        if self.total_rows != 0 || self.rg_buf_rows != 0 {
            return Err(FormatError::SchemaMismatch {
                reason: "set_prebuilt_embedded_pack must be called before writing rows",
            });
        }
        if self.options.profile != WriteProfile::L1Compact {
            return Err(FormatError::SchemaMismatch {
                reason: "set_prebuilt_embedded_pack requires WriteProfile::L1Compact",
            });
        }
        if !self.options.pack_paths.is_empty() {
            return Err(FormatError::SchemaMismatch {
                reason: "set_prebuilt_embedded_pack cannot be combined with pack_paths",
            });
        }
        if spill.len() < (PACK_HEADER_LEN + PACK_POSTSCRIPT_LEN) as u64 {
            return Err(FormatError::Corrupt {
                reason: "prebuilt embedded pack smaller than header + postscript",
            });
        }
        match &self.pack_builder {
            None => {}
            Some(PackBuilderTarget::Embedded(pb)) if pb.chunk_count() == 0 => {}
            _ => {
                return Err(FormatError::SchemaMismatch {
                    reason: "set_prebuilt_embedded_pack cannot replace an active pack builder",
                });
            }
        }
        self.pack_builder = Some(PackBuilderTarget::PrebuiltEmbedded { pack_id, spill });
        self.pack_ids = vec![pack_id];
        Ok(())
    }

    /// Appends a [`DecodedBatch`] to the stream, flushing full Row Groups incrementally.
    pub fn write_batch(&mut self, batch: &DecodedBatch) -> Result<(), FormatError> {
        let _exec_guard = crate::parallel::enter_executor_scope(self.options.executor.as_ref());
        if batch.schema().as_ref() != self.schema.as_ref() {
            return Err(FormatError::SchemaMismatch {
                reason: "batch schema does not match writer schema",
            });
        }
        if batch.is_empty() {
            return Ok(());
        }

        let compacted;
        let active_batch = if batch.selection().is_all(batch.raw_len()) {
            batch
        } else {
            compacted = batch.compact()?;
            &compacted
        };

        let total = active_batch.raw_len();
        let rg_size = self.options.row_group_size;
        let max_rg_bytes = self.options.max_row_group_bytes;
        let half_cap = (max_rg_bytes / 2).max(1);
        let max_rg_raw_bytes = MAX_RG_RAW_BUFFER_BYTES;
        let half_raw_cap = max_rg_raw_bytes / 2;
        let is_l0_fast = self.options.profile == WriteProfile::L0Fast;
        let is_local_payload = is_l0_fast || self.pack_builder.is_none();
        let has_local_payload_cols = (is_local_payload
            && self
                .logical_locality
                .contains(&LocalityGroup::ExternalPayload))
            || self.has_nested_payload_cols;
        let nested_payload_cap = max_rg_bytes.min(max_rg_raw_bytes);
        let is_l1_pack = !is_l0_fast && self.pack_builder.is_some();
        let first_non_payload_col = self
            .logical_locality
            .iter()
            .position(|&lg| lg != LocalityGroup::ExternalPayload);
        let mut offset = 0usize;
        while offset < total {
            if self.rg_buf_rows == 0 && total - offset >= rg_size {
                let nested_payload_est = self.estimate_slice_nested_payload_raw_bytes(
                    active_batch.columns(),
                    offset,
                    rg_size,
                );
                let local_payload_est = if has_local_payload_cols {
                    self.estimate_slice_local_payload_raw_bytes(
                        active_batch.columns(),
                        offset,
                        rg_size,
                        is_local_payload,
                    )
                } else {
                    0
                };
                if nested_payload_est <= nested_payload_cap && local_payload_est <= max_rg_bytes {
                    let np_mat_raw = self.estimate_slice_non_payload_materialized_bytes(
                        active_batch.columns(),
                        offset,
                        rg_size,
                    );
                    if np_mat_raw <= max_rg_raw_bytes
                        && self.slice_fits_mb_raw_cap(
                            active_batch.columns(),
                            offset,
                            rg_size,
                            false,
                        )
                    {
                        let stored_payload_est = if is_local_payload {
                            local_payload_est
                        } else {
                            0
                        };
                        let np_budget = max_rg_bytes.saturating_sub(stored_payload_est);
                        let (_, np_stored, _) = self.estimate_slice_non_payload_stored(
                            active_batch.columns(),
                            offset,
                            rg_size,
                            np_budget,
                        );
                        if np_stored.saturating_add(stored_payload_est) <= max_rg_bytes {
                            self.flush_rg_columns(active_batch.columns(), offset, rg_size, None)?;
                            offset += rg_size;
                            continue;
                        }
                    }
                }
            }
            let space = rg_size - self.rg_buf_rows;
            let mut take = (total - offset).min(space);
            if has_local_payload_cols {
                while take > 1 {
                    let payload_raw = self.estimate_slice_local_payload_raw_bytes(
                        active_batch.columns(),
                        offset,
                        take,
                        is_local_payload,
                    );
                    if payload_raw <= half_cap {
                        break;
                    }
                    take /= 2;
                }
            }
            let raw_limit = if self.rg_buf_rows == 0 {
                max_rg_raw_bytes
            } else {
                half_raw_cap
            };
            let stored_limit = if self.rg_buf_rows == 0 && !has_local_payload_cols {
                max_rg_bytes
            } else {
                half_cap
            };
            let (slice_np_mat_raw, mut slice_np_enc_raw, mut slice_np_stored, mut slice_was_probed) = loop {
                let np_mat_raw = self.estimate_slice_non_payload_materialized_bytes(
                    active_batch.columns(),
                    offset,
                    take,
                );
                let mb_ok = self.slice_fits_mb_raw_cap(active_batch.columns(), offset, take, false);
                let (np_enc_raw, np_stored, np_probed) =
                    if (np_mat_raw <= raw_limit && mb_ok) || take <= 1 {
                        self.estimate_slice_non_payload_stored(
                            active_batch.columns(),
                            offset,
                            take,
                            stored_limit,
                        )
                    } else {
                        (0, usize::MAX, false)
                    };
                if take <= 1 || (np_mat_raw <= raw_limit && mb_ok && np_stored <= stored_limit) {
                    break (np_mat_raw, np_enc_raw, np_stored, np_probed);
                }
                take /= 2;
            };

            let slice_nested_payload_raw =
                self.estimate_slice_nested_payload_raw_bytes(active_batch.columns(), offset, take);

            if self.rg_buf_rows > 0 {
                if self
                    .rg_buf_est_non_payload_bytes
                    .saturating_add(slice_np_mat_raw)
                    > max_rg_raw_bytes
                    || self
                        .rg_buf_est_nested_payload_bytes
                        .saturating_add(slice_nested_payload_raw)
                        > nested_payload_cap
                    || !self.slice_fits_mb_raw_cap(active_batch.columns(), offset, take, true)
                {
                    self.flush_row_group()?;
                    continue;
                }
                let mut cur_est = self.measure_current_rg_stored_bytes(max_rg_bytes)?;
                let next_single_row_payload = if has_local_payload_cols && take == 1 {
                    self.estimate_slice_local_payload_raw_bytes(
                        active_batch.columns(),
                        offset,
                        1,
                        is_local_payload,
                    )
                } else {
                    0
                };
                if cur_est
                    .saturating_add(slice_np_stored)
                    .saturating_add(next_single_row_payload)
                    > max_rg_bytes
                {
                    if !self.rg_buf_unprobed_pieces.is_empty() {
                        self.reprobe_rg_buf_non_payload_stored_bytes();
                        cur_est = self.measure_current_rg_stored_bytes(max_rg_bytes)?;
                    }
                    if !slice_was_probed
                        && cur_est
                            .saturating_add(slice_np_stored)
                            .saturating_add(next_single_row_payload)
                            > max_rg_bytes
                    {
                        let (enc_raw, stored, probed) = self.estimate_slice_non_payload_stored(
                            active_batch.columns(),
                            offset,
                            take,
                            0,
                        );
                        slice_np_enc_raw = enc_raw;
                        slice_np_stored = stored;
                        slice_was_probed = probed;
                    }
                    if cur_est
                        .saturating_add(slice_np_stored)
                        .saturating_add(next_single_row_payload)
                        > max_rg_bytes
                    {
                        self.flush_row_group()?;
                        continue;
                    }
                }
            }

            let piece_idx = first_non_payload_col.map(|c| self.rg_buf_cols[c].len());
            let old_rows = self.rg_buf_rows;
            let new_rows = old_rows + take;
            let mb_size = self.options.mini_block_size;
            let same_mb = old_rows / mb_size == new_rows / mb_size;
            let rem_in_mb = new_rows % mb_size;

            for (col_idx, col) in active_batch.columns().iter().enumerate() {
                if is_local_payload
                    && self.logical_locality[col_idx] == LocalityGroup::ExternalPayload
                {
                    self.append_l0_payload_slice(col_idx, col, offset, take)?;
                } else if is_l1_pack
                    && self.logical_locality[col_idx] == LocalityGroup::ExternalPayload
                {
                    self.append_l1_payload_slice(col_idx, col, offset, take)?;
                } else {
                    let piece = if offset == 0 && take == total {
                        (**col).clone()
                    } else {
                        col.slice(offset, take)?
                    };
                    let np_tree = self.nested_payload_trees[col_idx].as_ref();
                    let piece_mat_bytes = estimate_column_slice_non_payload_bytes(
                        &piece,
                        0,
                        piece.len(),
                        np_tree,
                        true,
                    );
                    self.rg_buf_est_non_payload_bytes = self
                        .rg_buf_est_non_payload_bytes
                        .saturating_add(piece_mat_bytes);
                    if same_mb {
                        self.rg_buf_cur_mb_col_raw[col_idx] =
                            self.rg_buf_cur_mb_col_raw[col_idx].saturating_add(piece_mat_bytes);
                    } else if rem_in_mb == 0 {
                        self.rg_buf_cur_mb_col_raw[col_idx] = 0;
                    } else {
                        self.rg_buf_cur_mb_col_raw[col_idx] =
                            estimate_column_slice_non_payload_bytes(
                                col,
                                offset + take - rem_in_mb,
                                rem_in_mb,
                                np_tree,
                                true,
                            );
                    }
                    self.rg_buf_cols[col_idx].push(piece);
                }
            }
            self.rg_buf_est_nested_payload_bytes = self
                .rg_buf_est_nested_payload_bytes
                .saturating_add(slice_nested_payload_raw);
            if let Some(pidx) = piece_idx {
                if slice_was_probed {
                    self.rg_buf_probed_stored_bytes = self
                        .rg_buf_probed_stored_bytes
                        .saturating_add(slice_np_stored);
                } else if slice_np_enc_raw > 0 {
                    self.rg_buf_unprobed_raw_bytes = self
                        .rg_buf_unprobed_raw_bytes
                        .saturating_add(slice_np_enc_raw);
                    self.rg_buf_unprobed_pieces.push(pidx);
                }
            }
            self.rg_buf_rows = new_rows;
            offset += take;

            if self.rg_buf_rows == rg_size
                || self.rg_buf_est_non_payload_bytes >= max_rg_raw_bytes
                || self.rg_buf_est_nested_payload_bytes >= nested_payload_cap
                || self.measure_current_rg_stored_bytes(max_rg_bytes)? >= max_rg_bytes
            {
                self.flush_row_group()?;
            }
        }

        Ok(())
    }

    fn pending_l0_encoded_bytes(&self) -> usize {
        let mbs_bytes: usize = self
            .pending_l0_mbs
            .values()
            .flat_map(|v| v.iter())
            .map(|mb| mb.encoded.byte_len().saturating_add(BLOCK_FRAME_HEADER_LEN))
            .sum();
        let partial_bytes: usize = self
            .pending_l0_partial
            .values()
            .flat_map(|v| v.iter())
            .map(|row| match row {
                PayloadRefRow::Null => 1,
                PayloadRefRow::Inline(b) => b.len().saturating_add(4),
                PayloadRefRow::Chunks(c) => c.len().saturating_mul(6).saturating_add(4),
            })
            .sum();
        mbs_bytes.saturating_add(partial_bytes)
    }

    fn current_rg_non_payload_stored_est(&self) -> usize {
        self.rg_buf_probed_stored_bytes
            .saturating_add(self.rg_buf_unprobed_raw_bytes)
    }

    fn reprobe_rg_buf_non_payload_stored_bytes(&mut self) {
        if self.rg_buf_unprobed_pieces.is_empty() {
            self.rg_buf_unprobed_raw_bytes = 0;
            return;
        }
        let mut scratch = StoredProbeScratch::default();
        let unprobed = std::mem::take(&mut self.rg_buf_unprobed_pieces);
        let mut added_stored = 0usize;
        for piece_idx in unprobed {
            for (cidx, col_pieces) in self.rg_buf_cols.iter().enumerate() {
                if self.logical_locality[cidx] == LocalityGroup::ExternalPayload {
                    continue;
                }
                if let Some(piece) = col_pieces.get(piece_idx) {
                    added_stored = added_stored.saturating_add(
                        estimate_column_slice_non_payload_stored_bytes(
                            piece,
                            0,
                            piece.len(),
                            self.nested_payload_trees[cidx].as_ref(),
                            &mut scratch,
                        ),
                    );
                }
            }
        }
        self.rg_buf_probed_stored_bytes =
            self.rg_buf_probed_stored_bytes.saturating_add(added_stored);
        self.rg_buf_unprobed_raw_bytes = 0;
    }

    fn measure_current_rg_stored_bytes(
        &mut self,
        max_rg_bytes: usize,
    ) -> Result<usize, FormatError> {
        let local_nested =
            if self.options.profile == WriteProfile::L0Fast || self.pack_builder.is_none() {
                self.rg_buf_est_nested_payload_bytes
            } else {
                0
            };
        let mut base = self
            .current_rg_non_payload_stored_est()
            .saturating_add(self.pending_l0_encoded_bytes())
            .saturating_add(local_nested);
        let mut est = base.saturating_add(self.pending_l0_local.estimated_stored_bytes());
        if est >= max_rg_bytes && !self.rg_buf_unprobed_pieces.is_empty() {
            self.reprobe_rg_buf_non_payload_stored_bytes();
            base = self
                .current_rg_non_payload_stored_est()
                .saturating_add(self.pending_l0_encoded_bytes())
                .saturating_add(local_nested);
            est = base.saturating_add(self.pending_l0_local.estimated_stored_bytes());
        }
        if est >= max_rg_bytes && !self.pending_l0_local.pending_frames.is_empty() {
            self.pending_l0_local.flush_pending()?;
            est = base.saturating_add(self.pending_l0_local.estimated_stored_bytes());
        }
        if est >= max_rg_bytes && !self.pending_l0_local.cur_chunks.is_empty() {
            self.pending_l0_local.flush_frame()?;
            if !self.pending_l0_local.pending_frames.is_empty() {
                self.pending_l0_local.flush_pending()?;
            }
            est = base.saturating_add(self.pending_l0_local.estimated_stored_bytes());
        }
        Ok(est)
    }

    fn estimate_slice_nested_payload_raw_bytes(
        &self,
        cols: &[Arc<DecodedColumn>],
        offset: usize,
        len: usize,
    ) -> usize {
        if !self.has_nested_payload_cols || len == 0 {
            return 0;
        }
        let mut sum = 0usize;
        for (cidx, col) in cols.iter().enumerate() {
            if let Some(tree) = self.nested_payload_trees[cidx].as_ref() {
                sum = sum.saturating_add(estimate_nested_payload_slice_raw_bytes(
                    col, offset, len, tree,
                ));
            }
        }
        sum
    }

    fn estimate_slice_local_payload_raw_bytes(
        &self,
        cols: &[Arc<DecodedColumn>],
        offset: usize,
        len: usize,
        include_top_level: bool,
    ) -> usize {
        if len == 0 {
            return 0;
        }
        let mut sum = self.estimate_slice_nested_payload_raw_bytes(cols, offset, len);
        if !include_top_level {
            return sum;
        }
        for (cidx, col) in cols.iter().enumerate() {
            if self.logical_locality[cidx] != LocalityGroup::ExternalPayload {
                continue;
            }
            let col_bytes = concat::estimate_payload_leaf_slice_raw_bytes(col, offset, len);
            sum = sum.saturating_add(col_bytes);
        }
        sum
    }

    fn estimate_slice_non_payload_bytes(
        &self,
        cols: &[Arc<DecodedColumn>],
        offset: usize,
        len: usize,
    ) -> usize {
        if len == 0 {
            return 0;
        }
        let mut sum = 0usize;
        for (cidx, col) in cols.iter().enumerate() {
            if self.logical_locality[cidx] == LocalityGroup::ExternalPayload {
                continue;
            }
            sum = sum.saturating_add(estimate_column_slice_non_payload_bytes(
                col,
                offset,
                len,
                self.nested_payload_trees[cidx].as_ref(),
                false,
            ));
        }
        sum
    }

    fn estimate_slice_non_payload_materialized_bytes(
        &self,
        cols: &[Arc<DecodedColumn>],
        offset: usize,
        len: usize,
    ) -> usize {
        if len == 0 {
            return 0;
        }
        let mut sum = 0usize;
        for (cidx, col) in cols.iter().enumerate() {
            if self.logical_locality[cidx] == LocalityGroup::ExternalPayload {
                continue;
            }
            sum = sum.saturating_add(estimate_column_slice_non_payload_bytes(
                col,
                offset,
                len,
                self.nested_payload_trees[cidx].as_ref(),
                true,
            ));
        }
        sum
    }

    fn slice_fits_mb_raw_cap(
        &self,
        cols: &[Arc<DecodedColumn>],
        offset: usize,
        len: usize,
        aligned_to_rg_buf: bool,
    ) -> bool {
        if len == 0 {
            return true;
        }
        let mb_size = self.options.mini_block_size;
        let open_mod = if aligned_to_rg_buf {
            self.rg_buf_rows % mb_size
        } else {
            0
        };
        for (cidx, col) in cols.iter().enumerate() {
            if self.logical_locality[cidx] == LocalityGroup::ExternalPayload {
                continue;
            }
            let np_tree = self.nested_payload_trees[cidx].as_ref();
            let col_mat = estimate_column_slice_non_payload_bytes(col, offset, len, np_tree, true);
            let open_raw = if open_mod != 0 {
                self.rg_buf_cur_mb_col_raw[cidx]
            } else {
                0
            };
            if open_raw.saturating_add(col_mat) <= MAX_COL_MB_RAW_BYTES {
                continue;
            }
            let mut pos = 0usize;
            if open_mod != 0 {
                let chunk = (mb_size - open_mod).min(len);
                if open_raw.saturating_add(estimate_column_slice_non_payload_bytes(
                    col, offset, chunk, np_tree, true,
                )) > MAX_COL_MB_RAW_BYTES
                {
                    return false;
                }
                pos += chunk;
            }
            while pos < len {
                let chunk = (len - pos).min(mb_size);
                if estimate_column_slice_non_payload_bytes(col, offset + pos, chunk, np_tree, true)
                    > MAX_COL_MB_RAW_BYTES
                {
                    return false;
                }
                pos += chunk;
            }
        }
        true
    }

    fn estimate_slice_non_payload_stored(
        &self,
        cols: &[Arc<DecodedColumn>],
        offset: usize,
        len: usize,
        probe_threshold: usize,
    ) -> (usize, usize, bool) {
        let enc_raw = self.estimate_slice_non_payload_bytes(cols, offset, len);
        if len == 0 || enc_raw <= probe_threshold {
            return (enc_raw, enc_raw, false);
        }
        let mut scratch = StoredProbeScratch::default();
        let mut stored = 0usize;
        for (cidx, col) in cols.iter().enumerate() {
            if self.logical_locality[cidx] == LocalityGroup::ExternalPayload {
                continue;
            }
            stored = stored.saturating_add(estimate_column_slice_non_payload_stored_bytes(
                col,
                offset,
                len,
                self.nested_payload_trees[cidx].as_ref(),
                &mut scratch,
            ));
        }
        (enc_raw, stored.min(enc_raw), true)
    }

    fn append_l0_payload_slice(
        &mut self,
        cidx: usize,
        col: &DecodedColumn,
        offset: usize,
        take: usize,
    ) -> Result<(), FormatError> {
        if take == 0 {
            return Ok(());
        }
        let mb_size = self.options.mini_block_size;

        if let DecodedColumn::Const { value, .. } = col
            && value.is_null()
        {
            let mut pos = 0usize;
            {
                let partial = self.pending_l0_partial.entry(cidx).or_default();
                if !partial.is_empty() {
                    let fill = (mb_size - partial.len()).min(take);
                    partial.resize(partial.len() + fill, PayloadRefRow::Null);
                    pos += fill;
                    if partial.len() == mb_size {
                        let null_count_usize = partial
                            .iter()
                            .filter(|r| matches!(r, PayloadRefRow::Null))
                            .count();
                        let null_count = u16::try_from(null_count_usize).unwrap_or(u16::MAX);
                        let encoded = if null_count_usize == mb_size {
                            EncodedPayloadRefs::empty()
                        } else {
                            let mut rb = Vec::new();
                            encode_payload_refs_l0_direct(partial, &mut rb)?;
                            EncodedPayloadRefs::Raw(rb)
                        };
                        self.pending_l0_mbs
                            .entry(cidx)
                            .or_default()
                            .push(PendingPayloadMb {
                                mb_len: mb_size as u16,
                                null_count,
                                extra_flags: 0,
                                encoded,
                                inline_trigram: None,
                                pack_mask: 0,
                            });
                        partial.clear();
                    }
                }
            }
            while take - pos >= mb_size {
                let mb_u16 = mb_size as u16;
                self.pending_l0_mbs
                    .entry(cidx)
                    .or_default()
                    .push(PendingPayloadMb {
                        mb_len: mb_u16,
                        null_count: mb_u16,
                        extra_flags: 0,
                        encoded: EncodedPayloadRefs::empty(),
                        inline_trigram: None,
                        pack_mask: 0,
                    });
                pos += mb_size;
            }
            if pos < take {
                let partial = self.pending_l0_partial.entry(cidx).or_default();
                partial.resize(partial.len() + (take - pos), PayloadRefRow::Null);
            }
            return Ok(());
        }

        let fc = as_flat_cow(col)?;
        let (offsets, all_bytes, is_binary): (&[u32], &[u8], bool) = match fc.data() {
            DecodedFlat::Utf8(u) => (u.offsets(), u.bytes().as_bytes(), false),
            DecodedFlat::Utf8Raw(u) => (u.offsets(), u.bytes(), false),
            DecodedFlat::Binary(b) => (b.offsets(), b.bytes(), true),
            _ => {
                return Err(FormatError::SchemaMismatch {
                    reason: "ExternalPayload column must be PhysicalType::Utf8 or PhysicalType::Binary",
                });
            }
        };
        let col_nulls = fc.nulls();
        let mut pos = 0usize;

        let push_row_ref = |r: usize,
                            local: &mut LocalL0PayloadBuilder,
                            dst: &mut Vec<PayloadRefRow>|
         -> Result<(), FormatError> {
            if col_nulls.is_some_and(|bm| !bm.get(r)) {
                dst.push(PayloadRefRow::Null);
                return Ok(());
            }
            let s = offsets[r] as usize;
            let e = offsets[r + 1] as usize;
            let bytes = &all_bytes[s..e];
            if bytes.len() > MAX_ROW_PAYLOAD_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "row payload exceeds MAX_ROW_PAYLOAD_BYTES",
                });
            }
            if bytes.len() <= INLINE_PAYLOAD_THRESHOLD {
                dst.push(PayloadRefRow::Inline(bytes.to_vec()));
            } else if is_binary {
                let cids = local.add_blob(bytes)?;
                let refs = cids
                    .into_iter()
                    .map(|cid| (L0_LOCAL_PACK_IDX, cid))
                    .collect();
                dst.push(PayloadRefRow::Chunks(refs));
            } else {
                let mut refs = Vec::new();
                for slice in bytes.chunks(MAX_FRAME_RAW_BYTES) {
                    let cid = local.add_chunk(slice)?;
                    refs.push((L0_LOCAL_PACK_IDX, cid));
                }
                dst.push(PayloadRefRow::Chunks(refs));
            }
            Ok(())
        };

        let has_partial = self
            .pending_l0_partial
            .get(&cidx)
            .is_some_and(|p| !p.is_empty());
        if has_partial {
            let mut partial = self.pending_l0_partial.remove(&cidx).unwrap_or_default();
            let fill = (mb_size - partial.len()).min(take);
            for r in offset..offset + fill {
                push_row_ref(r, &mut self.pending_l0_local, &mut partial)?;
            }
            pos += fill;
            if partial.len() == mb_size {
                let null_count_usize = partial
                    .iter()
                    .filter(|r| matches!(r, PayloadRefRow::Null))
                    .count();
                let null_count = u16::try_from(null_count_usize).unwrap_or(u16::MAX);
                let encoded = if null_count_usize == mb_size {
                    EncodedPayloadRefs::empty()
                } else {
                    let mut rb = Vec::new();
                    encode_payload_refs_l0_direct(&partial, &mut rb)?;
                    EncodedPayloadRefs::Raw(rb)
                };
                self.pending_l0_mbs
                    .entry(cidx)
                    .or_default()
                    .push(PendingPayloadMb {
                        mb_len: mb_size as u16,
                        null_count,
                        extra_flags: 0,
                        encoded,
                        inline_trigram: None,
                        pack_mask: 0,
                    });
                partial.clear();
            }
            if !partial.is_empty() {
                self.pending_l0_partial.insert(cidx, partial);
            }
        }

        while take - pos >= mb_size {
            let mut raw_body = Vec::new();
            let null_count_u32 = encode_payload_refs_l0_from_bytes(
                offsets,
                all_bytes,
                col_nulls,
                offset + pos,
                mb_size,
                INLINE_PAYLOAD_THRESHOLD,
                L0_LOCAL_PACK_IDX,
                |bytes, cids| {
                    if is_binary {
                        self.pending_l0_local.add_blob_into(bytes, cids)
                    } else {
                        for slice in bytes.chunks(MAX_FRAME_RAW_BYTES) {
                            cids.push(self.pending_l0_local.add_chunk(slice)?);
                        }
                        Ok(())
                    }
                },
                &mut raw_body,
            )?;
            let null_count = u16::try_from(null_count_u32).unwrap_or(u16::MAX);
            self.pending_l0_mbs
                .entry(cidx)
                .or_default()
                .push(PendingPayloadMb {
                    mb_len: mb_size as u16,
                    null_count,
                    extra_flags: 0,
                    encoded: EncodedPayloadRefs::Raw(raw_body),
                    inline_trigram: None,
                    pack_mask: 0,
                });
            pos += mb_size;
        }

        if pos < take {
            let mut partial = self.pending_l0_partial.remove(&cidx).unwrap_or_default();
            for r in offset + pos..offset + take {
                push_row_ref(r, &mut self.pending_l0_local, &mut partial)?;
            }
            self.pending_l0_partial.insert(cidx, partial);
        }

        Ok(())
    }

    fn append_l1_payload_slice(
        &mut self,
        cidx: usize,
        col: &DecodedColumn,
        offset: usize,
        take: usize,
    ) -> Result<(), FormatError> {
        if take == 0 {
            return Ok(());
        }
        let mb_size = self.options.mini_block_size;

        if let DecodedColumn::Const { value, .. } = col
            && value.is_null()
        {
            let mut pos = 0usize;
            {
                let partial = self.pending_l0_partial.entry(cidx).or_default();
                if !partial.is_empty() {
                    let fill = (mb_size - partial.len()).min(take);
                    partial.resize(partial.len() + fill, PayloadRefRow::Null);
                    pos += fill;
                    if partial.len() == mb_size {
                        let null_count_usize = partial
                            .iter()
                            .filter(|r| matches!(r, PayloadRefRow::Null))
                            .count();
                        let null_count = u16::try_from(null_count_usize).unwrap_or(u16::MAX);
                        let (extra_flags, encoded, inline_trigram) = if null_count_usize == mb_size
                        {
                            (0u8, EncodedPayloadRefs::empty(), None)
                        } else {
                            let enc =
                                encode_payload_refs_adaptive(partial, self.options.profile, true)?;
                            let f = if rg_encode::payload_ref_rows_all_external_or_null(partial) {
                                BLOCK_FLAG_NO_INLINE_PAYLOADS
                            } else {
                                0
                            };
                            let tri = if self.narrow_trigram_col_set.contains(&cidx) {
                                rg_encode::build_payload_inline_trigram_for_mb(
                                    partial,
                                    rg_encode::encoded_payload_refs_trigram_len(&enc),
                                )
                            } else {
                                None
                            };
                            (f, enc, tri)
                        };
                        let pack_mask = rg_encode::pack_mask_for_rows(partial);
                        self.pending_l0_mbs
                            .entry(cidx)
                            .or_default()
                            .push(PendingPayloadMb {
                                mb_len: mb_size as u16,
                                null_count,
                                extra_flags,
                                encoded,
                                inline_trigram,
                                pack_mask,
                            });
                        partial.clear();
                    }
                }
            }
            while take - pos >= mb_size {
                let mb_u16 = mb_size as u16;
                self.pending_l0_mbs
                    .entry(cidx)
                    .or_default()
                    .push(PendingPayloadMb {
                        mb_len: mb_u16,
                        null_count: mb_u16,
                        extra_flags: 0,
                        encoded: EncodedPayloadRefs::empty(),
                        inline_trigram: None,
                        pack_mask: 0,
                    });
                pos += mb_size;
            }
            if pos < take {
                let partial = self.pending_l0_partial.entry(cidx).or_default();
                partial.resize(partial.len() + (take - pos), PayloadRefRow::Null);
            }
            return Ok(());
        }

        let fc = as_flat_cow(col)?;
        let mut pos = 0usize;
        let has_partial = self
            .pending_l0_partial
            .get(&cidx)
            .is_some_and(|p| !p.is_empty());
        if has_partial {
            let mut partial = self.pending_l0_partial.remove(&cidx).unwrap_or_default();
            let fill = (mb_size - partial.len()).min(take);
            let mut dummy_l0 = LocalL0PayloadBuilder::new(
                l0_payload_codec(self.options.profile),
                self.options.zstd_level,
            );
            let rows = self.build_payload_ref_rows(cidx, &fc, offset, fill, &mut dummy_l0)?;
            if self.options.profile == WriteProfile::L1Compact {
                let base_global_row =
                    (self.total_rows as u32) + (self.rg_buf_rows as u32) + (pos as u32);
                rg_encode::record_cr01_rows(&mut self.cr01_entries, cidx, base_global_row, &rows);
            }
            partial.extend(rows);
            pos += fill;
            if partial.len() == mb_size {
                let null_count_usize = partial
                    .iter()
                    .filter(|r| matches!(r, PayloadRefRow::Null))
                    .count();
                let null_count = u16::try_from(null_count_usize).unwrap_or(u16::MAX);
                let (extra_flags, encoded, inline_trigram) = if null_count_usize == mb_size {
                    (0u8, EncodedPayloadRefs::empty(), None)
                } else {
                    let enc = encode_payload_refs_adaptive(&partial, self.options.profile, true)?;
                    let f = if rg_encode::payload_ref_rows_all_external_or_null(&partial) {
                        BLOCK_FLAG_NO_INLINE_PAYLOADS
                    } else {
                        0
                    };
                    let tri = if self.narrow_trigram_col_set.contains(&cidx) {
                        rg_encode::build_payload_inline_trigram_for_mb(
                            &partial,
                            rg_encode::encoded_payload_refs_trigram_len(&enc),
                        )
                    } else {
                        None
                    };
                    (f, enc, tri)
                };
                let pack_mask = rg_encode::pack_mask_for_rows(&partial);
                self.pending_l0_mbs
                    .entry(cidx)
                    .or_default()
                    .push(PendingPayloadMb {
                        mb_len: mb_size as u16,
                        null_count,
                        extra_flags,
                        encoded,
                        inline_trigram,
                        pack_mask,
                    });
            } else {
                self.pending_l0_partial.insert(cidx, partial);
            }
        }

        while take - pos >= mb_size {
            let mut dummy_l0 = LocalL0PayloadBuilder::new(
                l0_payload_codec(self.options.profile),
                self.options.zstd_level,
            );
            let refs =
                self.build_payload_ref_rows(cidx, &fc, offset + pos, mb_size, &mut dummy_l0)?;
            if self.options.profile == WriteProfile::L1Compact {
                let base_global_row =
                    (self.total_rows as u32) + (self.rg_buf_rows as u32) + (pos as u32);
                rg_encode::record_cr01_rows(&mut self.cr01_entries, cidx, base_global_row, &refs);
            }
            let null_count_usize = refs
                .iter()
                .filter(|r| matches!(r, PayloadRefRow::Null))
                .count();
            let null_count = u16::try_from(null_count_usize).unwrap_or(u16::MAX);
            let (extra_flags, encoded, inline_trigram) = if null_count_usize == mb_size {
                (0u8, EncodedPayloadRefs::empty(), None)
            } else {
                let enc = encode_payload_refs_adaptive(&refs, self.options.profile, true)?;
                let f = if rg_encode::payload_ref_rows_all_external_or_null(&refs) {
                    BLOCK_FLAG_NO_INLINE_PAYLOADS
                } else {
                    0
                };
                let tri = if self.narrow_trigram_col_set.contains(&cidx) {
                    rg_encode::build_payload_inline_trigram_for_mb(
                        &refs,
                        rg_encode::encoded_payload_refs_trigram_len(&enc),
                    )
                } else {
                    None
                };
                (f, enc, tri)
            };
            let pack_mask = rg_encode::pack_mask_for_rows(&refs);
            self.pending_l0_mbs
                .entry(cidx)
                .or_default()
                .push(PendingPayloadMb {
                    mb_len: mb_size as u16,
                    null_count,
                    extra_flags,
                    encoded,
                    inline_trigram,
                    pack_mask,
                });
            pos += mb_size;
        }

        if pos < take {
            let mut dummy_l0 = LocalL0PayloadBuilder::new(
                l0_payload_codec(self.options.profile),
                self.options.zstd_level,
            );
            let refs =
                self.build_payload_ref_rows(cidx, &fc, offset + pos, take - pos, &mut dummy_l0)?;
            if self.options.profile == WriteProfile::L1Compact {
                let base_global_row =
                    (self.total_rows as u32) + (self.rg_buf_rows as u32) + (pos as u32);
                rg_encode::record_cr01_rows(&mut self.cr01_entries, cidx, base_global_row, &refs);
            }
            let mut partial = self.pending_l0_partial.remove(&cidx).unwrap_or_default();
            partial.extend(refs);
            self.pending_l0_partial.insert(cidx, partial);
        }

        Ok(())
    }

    /// Rewrites pre-encoded `PayloadRefRow` slices for `ExternalPayload` columns (used by GDPR).
    pub(crate) fn write_batch_with_prechunked_refs(
        &mut self,
        batch: &DecodedBatch,
        prechunked: &HashMap<usize, Vec<PayloadRefRow>>,
        mut l0_local_source: Option<&mut crate::reader::StreamingL0Payload>,
    ) -> Result<(), FormatError> {
        if matches!(self.pack_builder, Some(PackBuilderTarget::Embedded(_))) {
            return Err(FormatError::SchemaMismatch {
                reason: "write_batch_with_prechunked_refs cannot be used with an active Embedded pack builder",
            });
        }
        if batch.schema().as_ref() != self.schema.as_ref() {
            return Err(FormatError::SchemaMismatch {
                reason: "batch schema does not match writer schema",
            });
        }
        if batch.is_empty() {
            return Ok(());
        }
        if !batch.selection().is_all(batch.raw_len()) {
            return Err(FormatError::SchemaMismatch {
                reason: "write_batch_with_prechunked_refs requires Selection::All",
            });
        }
        if prechunked.is_empty() {
            return self.write_batch(batch);
        }

        if self.rg_buf_rows > 0 {
            self.flush_row_group()?;
        }

        let n = batch.raw_len();
        let mut varlen_cursors: HashMap<usize, usize> = HashMap::new();
        let has_varlen_prechunked = prechunked.keys().any(|&pidx| {
            self.phys_col_meta
                .get(pidx)
                .is_some_and(|m| m.is_varlen_child)
        });
        let mut offset = 0usize;
        while offset < n {
            let take = (n - offset).min(self.options.row_group_size - self.rg_buf_rows);
            for (col_idx, col) in batch.columns().iter().enumerate() {
                let piece = if offset == 0 && take == n {
                    (**col).clone()
                } else {
                    col.slice(offset, take)?
                };
                self.rg_buf_cols[col_idx].push(piece);
            }
            self.rg_buf_rows += take;
            let sliced_refs: HashMap<usize, Vec<PayloadRefRow>> = if offset == 0 && take == n {
                prechunked.clone()
            } else {
                let mut varlen_counts: HashMap<usize, usize> = HashMap::new();
                if has_varlen_prechunked {
                    for dir in &self.shredded_structs {
                        let lidx = dir.logical_col_idx as usize;
                        let piece = &self.rg_buf_cols[lidx][0];
                        rg_encode::count_shredded_leaf_items(
                            piece,
                            dir.list_depth,
                            &dir.children,
                            &mut varlen_counts,
                        )?;
                    }
                }
                let mut out = HashMap::with_capacity(prechunked.len());
                for (&pidx, rows) in prechunked {
                    if self
                        .phys_col_meta
                        .get(pidx)
                        .is_some_and(|m| m.is_varlen_child)
                    {
                        let start = *varlen_cursors.get(&pidx).unwrap_or(&0);
                        let count = *varlen_counts.get(&pidx).unwrap_or(&0);
                        let end = start
                            .checked_add(count)
                            .ok_or(FormatError::BoundsExceeded {
                                reason: "varlen prechunked ref slice overflow",
                            })?;
                        if end > rows.len() {
                            return Err(FormatError::InvalidBatch {
                                reason: "varlen prechunked refs shorter than list item count",
                            });
                        }
                        varlen_cursors.insert(pidx, end);
                        out.insert(pidx, rows[start..end].to_vec());
                    } else {
                        out.insert(pidx, rows[offset..offset + take].to_vec());
                    }
                }
                out
            };
            offset += take;
            self.flush_row_group_with_refs(Some((&sliced_refs, l0_local_source.as_deref_mut())))?;
        }
        Ok(())
    }

    /// Finishes the `.cetra` file (flushing any partial Row Group, writing Lazy Indexes,
    /// Hot Tail, and 112-byte Postscript).
    pub fn finish(self) -> Result<WriteStats, FormatError> {
        self.finish_inner(false).map(|(_, stats, _, _)| stats)
    }

    /// Finishes the `.cetra` file and returns `(out, stats, owned_pack)`.
    ///
    /// Returns `Some((pack_out, pack_stats))` when constructed via [`Self::new_with_owned_pack`]
    /// and the owned [`ChunkPackBuilder`] received at least one chunk, or `None` otherwise.
    #[allow(clippy::type_complexity)]
    pub fn finish_into_inner(
        self,
    ) -> Result<(W, WriteStats, Option<(PW, PackWriteStats)>), FormatError> {
        self.finish_inner(false)
            .map(|(out, stats, _, pack)| (out, stats, pack))
    }

    /// Finishes the `.cetra` file and returns `(out, stats, file_meta, owned_pack)`.
    ///
    /// `file_meta` is parsed directly from the in-memory Hot Tail just written, so callers can
    /// warm a metadata cache on commit without re-reading the file from disk.
    #[allow(clippy::type_complexity)]
    pub fn finish_with_meta(
        self,
    ) -> Result<
        (
            W,
            WriteStats,
            crate::reader::CetraFileMeta,
            Option<(PW, PackWriteStats)>,
        ),
        FormatError,
    > {
        let (out, stats, meta, pack) = self.finish_inner(true)?;
        let meta = meta.ok_or(FormatError::Corrupt {
            reason: "finish_with_meta missing built CetraFileMeta",
        })?;
        Ok((out, stats, meta, pack))
    }

    #[allow(clippy::type_complexity)]
    fn finish_inner(
        mut self,
        build_meta: bool,
    ) -> Result<
        (
            W,
            WriteStats,
            Option<crate::reader::CetraFileMeta>,
            Option<(PW, PackWriteStats)>,
        ),
        FormatError,
    > {
        let _exec_guard = crate::parallel::enter_executor_scope(self.options.executor.as_ref());
        if self.rg_buf_rows > 0 {
            self.flush_row_group()?;
        }

        let mut embedded_pack: Option<(u64, u64)> = None;
        let mut embedded_pack_bytes = 0u64;
        let mut owned_pack: Option<(PW, PackWriteStats)> = None;
        match self.pack_builder.take() {
            Some(PackBuilderTarget::Embedded(pb)) => {
                if pb.chunk_count() > 0 {
                    let pack_id = pb.pack_id();
                    let (mut spill, _pack_stats) = pb.finish_into_inner()?;
                    let off = self.cur_data_offset;
                    let len = spill.copy_into(&mut self.out)?;
                    self.cur_data_offset = self.cur_data_offset.checked_add(len).ok_or(
                        FormatError::BoundsExceeded {
                            reason: "embedded pack end offset overflows u64",
                        },
                    )?;
                    embedded_pack = Some((off, len));
                    self.pack_ids = vec![pack_id];
                    self.uses_external_pack = true;
                    embedded_pack_bytes = len;
                } else {
                    drop(pb);
                    self.pack_ids.clear();
                    self.uses_external_pack = false;
                }
            }
            Some(PackBuilderTarget::PrebuiltEmbedded { pack_id, mut spill }) => {
                let off = self.cur_data_offset;
                let len = spill.copy_into(&mut self.out)?;
                self.cur_data_offset =
                    self.cur_data_offset
                        .checked_add(len)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "prebuilt embedded pack end offset overflows u64",
                        })?;
                embedded_pack = Some((off, len));
                self.pack_ids = vec![pack_id];
                self.uses_external_pack = true;
                embedded_pack_bytes = len;
            }
            Some(PackBuilderTarget::Owned(pb)) => {
                if pb.chunk_count() > 0 {
                    let (pw, pack_stats) = pb.finish_into_inner()?;
                    self.pack_hints = vec![ExternalPackHint::from_pack_stats(&pack_stats)];
                    owned_pack = Some((pw, pack_stats));
                } else {
                    drop(pb);
                    self.pack_ids.clear();
                    self.options.pack_paths.clear();
                    self.pack_hints.clear();
                    self.uses_external_pack = false;
                }
            }
            Some(PackBuilderTarget::Borrowed(_)) | None => {}
        }

        let zstd_level = self.options.zstd_level;
        let dict_codec = match self.options.profile {
            WriteProfile::L0Fast => Codec::Lz4,
            WriteProfile::L1Compact => default_l1_codec(),
        };

        let num_logical_cols = self.schema.len() as u32;
        let num_phys_cols = self.phys_col_meta.len() as u32;
        let num_row_groups =
            u32::try_from(self.rg_entries.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "num_row_groups exceeds u32::MAX",
            })?;

        let mut total_blocks_usize = 0usize;
        for blocks in &self.phys_blocks {
            total_blocks_usize = total_blocks_usize.checked_add(blocks.len()).ok_or(
                FormatError::BoundsExceeded {
                    reason: "total_blocks overflows usize",
                },
            )?;
        }
        if total_blocks_usize > MAX_TOTAL_BLOCKS {
            return Err(FormatError::BoundsExceeded {
                reason: "total_blocks exceeds MAX_TOTAL_BLOCKS",
            });
        }
        let total_blocks = total_blocks_usize as u32;

        // Build Directory arrays + Schema section first to measure exact Hot Tail budget.
        let mut col_dirs = Vec::with_capacity(self.phys_col_meta.len());
        let mut running_block_idx = 0u32;
        for (pidx, state) in self.phys_col_meta.iter().enumerate() {
            let nblocks = self.phys_blocks[pidx].len() as u32;
            let mut col_flags = 0u8;
            if state.is_shredded_subcol {
                col_flags |= COL_FLAG_IS_SHREDDED_SUBCOL;
            }
            if state.is_payload_refs {
                col_flags |= COL_FLAG_IS_PAYLOAD_REFS;
            }
            if state.is_varlen_child {
                col_flags |= COL_FLAG_IS_VARLEN_CHILD;
            }
            if state.used_dict_encoding
                && let Some(dict) = &state.dict
            {
                col_flags |= COL_FLAG_HAS_FILE_DICT;
                if dict.is_sorted() {
                    col_flags |= COL_FLAG_DICT_SORTED;
                }
            }
            col_dirs.push(ColumnDirEntry {
                phys_col_id: state.phys_col_id,
                logical_col_id: state.logical_col_id,
                locality_group: state.locality_group,
                col_flags,
                reserved: 0,
                num_blocks: nblocks,
                first_block_idx: running_block_idx,
                dict_offset: 0,
                dict_len: 0,
                dict_entry_count: if state.used_dict_encoding {
                    state.dict.as_ref().map_or(0, |d| d.len() as u32)
                } else {
                    0
                },
                bloom_offset: 0,
                bloom_len: 0,
                null_count_total: state.null_count_total,
                trigram_offset: 0,
            });
            running_block_idx = running_block_idx.saturating_add(nblocks);
        }

        let pack_ids = if self.uses_external_pack {
            if self.pack_ids.is_empty() {
                vec![[0u8; 16]]
            } else {
                self.pack_ids.clone()
            }
        } else {
            Vec::new()
        };
        if pack_ids.len() > MAX_PACK_REFS {
            return Err(FormatError::BoundsExceeded {
                reason: "pack_ids exceeds MAX_PACK_REFS",
            });
        }
        let pack_paths = if !pack_ids.is_empty() && !self.options.pack_paths.is_empty() {
            if self.options.pack_paths.len() != pack_ids.len() {
                return Err(FormatError::SchemaMismatch {
                    reason: "pack_paths length must match pack_ids length",
                });
            }
            self.options.pack_paths.clone()
        } else {
            Vec::new()
        };

        let mut candidate_pack_hints = if embedded_pack.is_none()
            && !pack_ids.is_empty()
            && self.pack_hints.len() == pack_ids.len()
        {
            self.pack_hints.clone()
        } else {
            Vec::new()
        };
        let has_inline_toc = candidate_pack_hints.iter().any(|h| h.inline_toc.is_some());
        let baseline_pack_hints = if has_inline_toc {
            candidate_pack_hints
                .iter()
                .map(|h| ExternalPackHint {
                    inline_toc: None,
                    ..h.clone()
                })
                .collect()
        } else {
            std::mem::take(&mut candidate_pack_hints)
        };

        let mut schema_meta = FileSchemaMeta {
            sort_cols: self.options.sort_cols.clone(),
            pack_ids: pack_ids.clone(),
            schema: Arc::clone(&self.schema),
            locality_groups: self.logical_locality.clone(),
            shredded_maps: self.shredded_maps.clone(),
            embedded_pack,
            pack_paths: pack_paths.clone(),
            arrow_schema_ipc: self.options.arrow_schema_ipc.clone(),
            shredded_structs: self.shredded_structs.clone(),
            pack_hints: baseline_pack_hints,
        };
        let schema_bytes = encode_schema(&schema_meta)?;

        let col_dir_bytes_len = col_dirs.len() * COLUMN_DIR_ENTRY_LEN;
        let rg_dir_bytes = encode_rg_dir_soa(&self.rg_entries)?;
        let mut all_blocks = Vec::with_capacity(total_blocks_usize);
        for col_blocks in &self.phys_blocks {
            all_blocks.extend_from_slice(col_blocks);
        }
        let block_dir_bytes = encode_block_dir_soa(&all_blocks)?;

        let hot_tail_codec = if self.options.compress_hot_tail_lz4 {
            match self.options.profile {
                WriteProfile::L1Compact => default_l1_codec(),
                WriteProfile::L0Fast => Codec::Lz4,
            }
        } else {
            Codec::None
        };

        // Measure compressed directory baseline (`schema + col_dir + rg_dir + block_dir`)
        // so normal files fit cleanly in <= 64 KiB (`DEFAULT_TAIL_HINT`) while small dicts/blooms
        // stay hot whenever compressed Hot Tail remains <= 56 KiB (`HOT_TAIL_SOFT_BUDGET_BYTES`),
        // and large files still keep primary bloom hot up to 1 MiB (`HOT_TAIL_HARD_BUDGET_BYTES`).
        let base_dirs_len =
            schema_bytes.len() + col_dir_bytes_len + rg_dir_bytes.len() + block_dir_bytes.len();
        let base_compressed_len = if hot_tail_codec != Codec::None {
            let mut base_raw = Vec::with_capacity(base_dirs_len);
            base_raw.extend_from_slice(&schema_bytes);
            for cd in &col_dirs {
                base_raw.extend_from_slice(&cd.encode());
            }
            base_raw.extend_from_slice(&rg_dir_bytes);
            base_raw.extend_from_slice(&block_dir_bytes);
            compress_guarded(&base_raw, hot_tail_codec, self.options.zstd_level)?
                .1
                .len()
                .min(base_dirs_len)
        } else {
            base_dirs_len
        };

        // Prebuild narrow trigrams, FileDict encodings, secondary blooms, and primary hot bloom
        // without cloning bloom hash vectors.
        let mut trigram_items: Vec<(usize, Vec<u8>)> = Vec::new();
        let mut trigram_indices: Vec<usize> = self.narrow_trigram_col_set.iter().copied().collect();
        trigram_indices.sort_unstable();
        for cidx in trigram_indices {
            if let Some(filters) = self.narrow_trigrams.get(&cidx) {
                debug_assert_eq!(filters.len(), self.phys_blocks[cidx].len());
                if !self.phys_col_meta[cidx].has_non_dict_data_block {
                    continue;
                }
                if let Some(sec_bytes) = encode_narrow_trigram_section(filters)? {
                    trigram_items.push((cidx, sec_bytes));
                }
            }
        }
        let has_any_trigram = !trigram_items.is_empty();

        let mut cr01_items: Vec<(usize, Vec<u8>)> = Vec::new();
        if self.options.profile == WriteProfile::L1Compact && !self.cr01_entries.is_empty() {
            let mut cr01_indices: Vec<usize> = self.cr01_entries.keys().copied().collect();
            cr01_indices.sort_unstable();
            let total_rows_u32 =
                u32::try_from(self.total_rows).map_err(|_| FormatError::BoundsExceeded {
                    reason: "cr01 total_rows overflows u32",
                })?;
            for cidx in cr01_indices {
                if let Some(entries) = self.cr01_entries.remove(&cidx)
                    && !entries.is_empty()
                {
                    let num_buckets = choose_cr01_num_buckets(entries.len());
                    let sec_bytes = ChunkRowIndexBuilder::build(
                        entries,
                        total_rows_u32,
                        num_buckets,
                        self.options.write_threads,
                    )?;
                    cr01_items.push((cidx, sec_bytes));
                }
            }
        }

        let mut dict_items: Vec<(usize, Vec<u8>, bool)> = Vec::new();
        for (pidx, state) in self.phys_col_meta.iter().enumerate() {
            if !state.used_dict_encoding {
                continue;
            }
            let Some(dict) = &state.dict else {
                continue;
            };
            let dict_bytes = dict.encode(dict_codec, zstd_level)?;
            dict_items.push((pidx, dict_bytes, false));
        }

        let mut sec_blooms: Vec<(usize, Vec<u8>, bool)> = Vec::new();
        let mut bloom_indices: Vec<usize> = self.bloom_col_set.iter().copied().collect();
        bloom_indices.sort_unstable();
        for cidx in bloom_indices {
            if Some(cidx) == self.hot_bloom_col_idx {
                continue;
            }
            if let Some(bloom_bytes) = self.take_and_build_bloom_for_col(cidx)? {
                sec_blooms.push((cidx, bloom_bytes, false));
            }
        }
        // Keep smaller secondary blooms hot first; largest blooms spill first under tail budget.
        sec_blooms.sort_unstable_by_key(|(cidx, bytes, _)| (bytes.len(), *cidx));

        let mut hot_cr01_bytes = 0usize;
        for (_, cr01_bytes) in &cr01_items {
            let hdr = ChunkRowIndexHeader::parse(cr01_bytes, cr01_bytes.len())?;
            hot_cr01_bytes = hot_cr01_bytes.saturating_add(hdr.payloads_rel_off);
        }

        let max_lazy_overhead =
            (trigram_items.len() + cr01_items.len() * 2 + dict_items.len() + sec_blooms.len() + 1)
                .saturating_mul(LAZY_INDEX_ENTRY_LEN);
        let fixed_overhead = POSTSCRIPT_LEN
            .saturating_add(base_compressed_len)
            .saturating_add(max_lazy_overhead)
            .saturating_add(hot_cr01_bytes)
            .saturating_add(256);
        let avail_for_primary = HOT_TAIL_HARD_BUDGET_BYTES.saturating_sub(fixed_overhead);

        let mut primary_bloom: Option<(usize, Vec<u8>, bool)> =
            if let Some(hot_idx) = self.hot_bloom_col_idx {
                self.take_and_build_primary_bloom(hot_idx, avail_for_primary)?
                    .map(|(bytes, fits_hot)| (hot_idx, bytes, fits_hot))
            } else {
                None
            };

        // Decide initial Hot Tail placement against both the 56 KiB compressed soft budget
        // and the hard `MAX_HOT_TAIL_BYTES` uncompressed budget (`est_raw_len + POSTSCRIPT_LEN`).
        decide_hot_tail_placement(
            base_compressed_len,
            base_dirs_len,
            trigram_items.len() + cr01_items.len() * 2,
            hot_cr01_bytes,
            &mut primary_bloom,
            &mut dict_items,
            &mut sec_blooms,
        );

        let mut assembled = assemble_hot_tail_and_lazy(
            &col_dirs,
            &schema_bytes,
            &rg_dir_bytes,
            &block_dir_bytes,
            self.cur_data_offset,
            hot_tail_codec,
            self.options.zstd_level,
            primary_bloom.as_ref(),
            &dict_items,
            &sec_blooms,
            &trigram_items,
            &cr01_items,
        )?;

        // Spill secondary blooms, then small hot dicts if compressed Hot Tail exceeds 64 KiB
        // (`DEFAULT_TAIL_HINT`), and spill primary bloom only if it exceeds 1 MiB (`HOT_TAIL_HARD_BUDGET_BYTES`).
        while assembled.hot_tail_len as usize > DEFAULT_TAIL_HINT as usize {
            if let Some(item) = sec_blooms.iter_mut().rev().find(|x| x.2) {
                item.2 = false;
            } else if let Some(item) = dict_items.iter_mut().rev().find(|x| x.2) {
                item.2 = false;
            } else if assembled.hot_tail_len as usize > HOT_TAIL_HARD_BUDGET_BYTES
                && let Some((_, _, ref mut in_hot)) = primary_bloom
                && *in_hot
            {
                *in_hot = false;
            } else {
                break;
            }
            assembled = assemble_hot_tail_and_lazy(
                &col_dirs,
                &schema_bytes,
                &rg_dir_bytes,
                &block_dir_bytes,
                self.cur_data_offset,
                hot_tail_codec,
                self.options.zstd_level,
                primary_bloom.as_ref(),
                &dict_items,
                &sec_blooms,
                &trigram_items,
                &cr01_items,
            )?;
        }

        if has_inline_toc {
            let inline_toc_bytes: usize = candidate_pack_hints
                .iter()
                .filter_map(|h| h.inline_toc.as_ref())
                .map(bytes::Bytes::len)
                .sum();
            let inline_overhead = inline_toc_bytes.saturating_add(
                candidate_pack_hints
                    .iter()
                    .filter(|h| h.inline_toc.is_some())
                    .count()
                    .saturating_mul(4),
            );
            let fits_raw = (assembled.hot_tail_raw_len as usize).saturating_add(inline_overhead)
                <= crate::format::MAX_HOT_TAIL_BYTES;
            let fits_est_compressed = (assembled.hot_tail_len as usize)
                .saturating_add(inline_toc_bytes)
                <= MAX_HOT_TAIL_WITH_INLINE_TOC_BYTES;
            if fits_raw && fits_est_compressed {
                let prev_hints =
                    std::mem::replace(&mut schema_meta.pack_hints, candidate_pack_hints);
                let schema_bytes_inline = encode_schema(&schema_meta)?;
                if let Ok(with_inline) = assemble_hot_tail_and_lazy(
                    &col_dirs,
                    &schema_bytes_inline,
                    &rg_dir_bytes,
                    &block_dir_bytes,
                    self.cur_data_offset,
                    hot_tail_codec,
                    self.options.zstd_level,
                    primary_bloom.as_ref(),
                    &dict_items,
                    &sec_blooms,
                    &trigram_items,
                    &cr01_items,
                ) && (with_inline.hot_tail_len as usize) <= MAX_HOT_TAIL_WITH_INLINE_TOC_BYTES
                {
                    assembled = with_inline;
                } else {
                    schema_meta.pack_hints = prev_hints;
                }
            }
        }

        let hot_tail_raw_len = assembled.hot_tail_raw_len;
        let hot_tail_len = assembled.hot_tail_len;
        let hot_tail_stored = assembled.hot_tail_stored;
        let hot_codec = assembled.hot_codec;
        let lazy_data_buf = assembled.lazy_data_buf;
        let cur_file_off = assembled.cur_file_off;
        let schema_off = 0u32;
        let schema_len = assembled.schema_len;
        let col_dir_off = assembled.col_dir_off;
        let rg_dir_off = assembled.rg_dir_off;
        let block_dir_off = assembled.block_dir_off;
        let hot_bloom_off = assembled.hot_bloom_off;
        let hot_bloom_len = assembled.hot_bloom_len;
        let hot_dict_off = assembled.hot_dict_off;
        let hot_dict_len = assembled.hot_dict_len;
        let lazy_dir_off = assembled.lazy_dir_off;
        let lazy_dir_len = assembled.lazy_dir_len;

        let mut flags = 0u16;
        if self.options.profile == WriteProfile::L1Compact {
            flags |= FLAG_L1_COMPACT;
        }
        if !pack_ids.is_empty() {
            flags |= FLAG_HAS_PACK_REFS;
        }
        if !self.shredded_maps.is_empty() {
            flags |= FLAG_HAS_SHREDDED_MAPS;
        }
        if has_any_trigram {
            flags |= FLAG_HAS_TRIGRAM_INDEX;
        }
        match hot_codec {
            Codec::None => {}
            Codec::Lz4 => flags |= FLAG_HOT_TAIL_LZ4,
            Codec::Zstd => flags |= FLAG_HOT_TAIL_ZSTD,
        }
        if embedded_pack.is_some() {
            flags |= FLAG_EMBEDDED_PACK;
        }
        if !pack_paths.is_empty() {
            flags |= FLAG_HAS_PACK_PATHS;
        }
        if self.options.arrow_schema_ipc.is_some() {
            flags |= FLAG_HAS_ARROW_SCHEMA;
        }
        if !self.shredded_structs.is_empty() {
            flags |= FLAG_HAS_SHREDDED_STRUCTS;
        }
        if !schema_meta.pack_hints.is_empty() {
            flags |= FLAG_HAS_PACK_HINTS;
        }

        let hot_tail_crc32c = crc32c::crc32c(&hot_tail_stored);
        let postscript = Postscript {
            hot_tail_len,
            hot_tail_raw_len,
            format_version: FORMAT_VERSION,
            flags,
            required_features: 0,
            row_count: self.total_rows,
            num_logical_cols,
            num_phys_cols,
            num_row_groups,
            total_blocks,
            schema_off,
            schema_len,
            col_dir_off,
            rg_dir_off,
            block_dir_off,
            hot_bloom_off,
            hot_bloom_len,
            hot_dict_off,
            hot_dict_len,
            lazy_dir_off,
            lazy_dir_len,
            enc_envelope_len: 0,
            enc_envelope_offset: 0,
            hot_tail_crc32c,
            reserved: 0,
        };

        if !lazy_data_buf.is_empty() {
            self.out.write_all(&lazy_data_buf)?;
        }
        self.out.write_all(&hot_tail_stored)?;
        self.out.write_all(&postscript.encode())?;

        let total_bytes = cur_file_off.saturating_add(u64::from(hot_tail_len));
        self.out.flush()?;

        let file_meta = if build_meta {
            Some(crate::reader::CetraFileMeta::from_written_tail(
                total_bytes,
                cur_file_off,
                postscript,
                &hot_tail_stored,
                self.cur_data_offset,
                &lazy_data_buf,
            )?)
        } else {
            None
        };

        let shredded_struct_cols = self.shredded_struct_cols;
        let shredded_subcols =
            (self.phys_col_meta.len() - self.schema.len() - shredded_struct_cols as usize) as u16;

        Ok((
            self.out,
            WriteStats {
                total_bytes,
                row_count: self.total_rows,
                num_row_groups,
                total_blocks,
                hot_tail_bytes: hot_tail_len,
                hot_tail_raw_bytes: hot_tail_raw_len,
                core_bytes: self.core_bytes,
                wide_bytes: self.wide_bytes,
                l0_payload_bytes: self.l0_payload_bytes,
                lazy_index_bytes: lazy_data_buf.len() as u64,
                shredded_subcols,
                shredded_struct_cols,
                pack_ids,
                embedded_pack_bytes,
            },
            file_meta,
            owned_pack,
        ))
    }

    fn flush_row_group(&mut self) -> Result<(), FormatError> {
        self.flush_row_group_with_refs(None)
    }

    fn flush_row_group_with_refs(
        &mut self,
        prechunked: Option<PrechunkedRefs<'_>>,
    ) -> Result<(), FormatError> {
        let rg_rows = self.rg_buf_rows;
        if rg_rows == 0 {
            return Ok(());
        }

        // Concatenate each logical column's buffered slices for this RG.
        let mut rg_cols = Vec::with_capacity(self.schema.len());
        for (cidx, pieces) in self.rg_buf_cols.iter_mut().enumerate() {
            let dt = &self.schema.fields()[cidx].data_type;
            if pieces.is_empty() && self.logical_locality[cidx] == LocalityGroup::ExternalPayload {
                rg_cols.push(Arc::new(DecodedColumn::Flat(DecodedFlatColumn::empty(dt))));
            } else {
                let combined = concat_rg_column(dt, pieces, rg_rows)?;
                pieces.clear();
                rg_cols.push(Arc::new(combined));
            }
        }
        self.rg_buf_rows = 0;
        self.rg_buf_est_non_payload_bytes = 0;
        self.rg_buf_est_nested_payload_bytes = 0;
        self.rg_buf_probed_stored_bytes = 0;
        self.rg_buf_unprobed_raw_bytes = 0;
        self.rg_buf_unprobed_pieces.clear();
        self.rg_buf_cur_mb_col_raw.fill(0);

        self.flush_rg_columns(&rg_cols, 0, rg_rows, prechunked)
    }
}

fn peel_shredded_struct_type(mut dt: &PhysicalType) -> Option<(u8, &[FormatField])> {
    let mut list_depth = 0u8;
    while let PhysicalType::List(inner) = dt {
        list_depth = list_depth.saturating_add(1);
        dt = inner;
    }
    match dt {
        PhysicalType::Struct(fields) => Some((list_depth, fields.as_slice())),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn allocate_shredded_struct_children(
    logical_col_id: usize,
    parent_lg: LocalityGroup,
    parent_path: &str,
    fields: &[FormatField],
    under_list: bool,
    phys_col_meta: &mut Vec<PhysColWriteState>,
    phys_col_types: &mut Vec<PhysicalType>,
    leaves: &mut Vec<ShreddedStructLeafMeta>,
) -> Result<Vec<ShreddedStructField>, FormatError> {
    let mut out = Vec::with_capacity(fields.len());
    for (field_idx, f) in fields.iter().enumerate() {
        let pidx = phys_col_meta.len();
        if pidx >= MAX_PHYSICAL_COLUMNS {
            return Err(FormatError::BoundsExceeded {
                reason: "physical column count with shredded structs exceeds MAX_PHYSICAL_COLUMNS",
            });
        }
        phys_col_types.push(f.data_type.clone());
        phys_col_meta.push(PhysColWriteState {
            phys_col_id: pidx as u16,
            logical_col_id: logical_col_id as u16,
            locality_group: parent_lg,
            is_shredded_subcol: false,
            is_payload_refs: false,
            is_varlen_child: under_list,
            dict: None,
            used_dict_encoding: false,
            has_non_dict_data_block: false,
            null_count_total: 0,
        });
        let dotted_path = format!("{parent_path}.{}", f.name);
        if let Some((child_list_depth, child_fields)) = peel_shredded_struct_type(&f.data_type) {
            let child_under_list = under_list || child_list_depth > 0;
            let children = allocate_shredded_struct_children(
                logical_col_id,
                parent_lg,
                &dotted_path,
                child_fields,
                child_under_list,
                phys_col_meta,
                phys_col_types,
                leaves,
            )?;
            out.push(ShreddedStructField {
                field_idx: field_idx as u16,
                phys_col_id: pidx as u16,
                list_depth: child_list_depth,
                children,
            });
        } else {
            leaves.push(ShreddedStructLeafMeta {
                phys_col_id: pidx,
                dotted_path,
                data_type: f.data_type.clone(),
                locality_group: parent_lg,
                is_varlen_child: under_list,
            });
            out.push(ShreddedStructField {
                field_idx: field_idx as u16,
                phys_col_id: pidx as u16,
                list_depth: 0,
                children: Vec::new(),
            });
        }
    }
    Ok(out)
}

fn find_phys_col_id_in_children(
    fields: &[FormatField],
    children: &[ShreddedStructField],
    rem: &str,
) -> Option<usize> {
    if rem.is_empty() || fields.len() != children.len() {
        return None;
    }
    for (f, sf) in fields.iter().zip(children.iter()) {
        if f.name == rem {
            return Some(sf.phys_col_id as usize);
        }
    }
    for (f, sf) in fields.iter().zip(children.iter()) {
        if let Some(sub_rem) = rem.strip_prefix(&f.name).and_then(|r| r.strip_prefix('.'))
            && let Some((_, inner_fields)) = peel_shredded_struct_type(&f.data_type)
            && let Some(found) = find_phys_col_id_in_children(inner_fields, &sf.children, sub_rem)
        {
            return Some(found);
        }
    }
    None
}

fn build_nested_payload_tree(
    list_depth: u8,
    children: &[ShreddedStructField],
    payload_leaves: &HashSet<usize>,
) -> Option<NestedPayloadTree> {
    let mut out_children = Vec::with_capacity(children.len());
    let mut any = false;
    for sf in children {
        let pidx = sf.phys_col_id as usize;
        let sub = if !sf.children.is_empty() || sf.list_depth > 0 {
            build_nested_payload_tree(sf.list_depth, &sf.children, payload_leaves)
        } else if payload_leaves.contains(&pidx) {
            Some(NestedPayloadTree::LeafPayload)
        } else {
            None
        };
        if sub.is_some() {
            any = true;
        }
        out_children.push(sub);
    }
    any.then_some(NestedPayloadTree::Node {
        list_depth,
        children: out_children,
    })
}

fn classify_locality_group(
    field: &FormatField,
    payload_names: &HashSet<&str>,
    wide_names: &HashSet<&str>,
    core_tier_names: &HashSet<&str>,
) -> LocalityGroup {
    if matches!(field.data_type, PhysicalType::Utf8 | PhysicalType::Binary)
        && payload_names.contains(field.name.as_str())
    {
        return LocalityGroup::ExternalPayload;
    }
    if wide_names.contains(field.name.as_str())
        || matches!(
            field.data_type,
            PhysicalType::Map { .. }
                | PhysicalType::FixedSizeList { .. }
                | PhysicalType::List(_)
                | PhysicalType::Binary
        )
        || (matches!(field.data_type, PhysicalType::Struct(_))
            && !core_tier_names.contains(field.name.as_str()))
    {
        return LocalityGroup::WideRow;
    }
    LocalityGroup::Core
}

#[inline]
fn l0_payload_codec(profile: WriteProfile) -> Codec {
    match profile {
        WriteProfile::L0Fast => Codec::Lz4,
        WriteProfile::L1Compact => default_l1_codec(),
    }
}

#[cfg(not(miri))]
fn default_l1_codec() -> Codec {
    Codec::Zstd
}

#[cfg(miri)]
fn default_l1_codec() -> Codec {
    Codec::Lz4
}

fn generate_embedded_pack_id() -> [u8; 16] {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"cetra-embedded-pack-v1:");
    hasher.update(&seq.to_le_bytes());
    #[cfg(not(miri))]
    {
        hasher.update(&std::process::id().to_le_bytes());
        if let Ok(dur) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            hasher.update(&dur.as_nanos().to_le_bytes());
        }
    }
    let hash = hasher.finalize();
    let mut id = [0u8; 16];
    id.copy_from_slice(&hash.as_bytes()[..16]);
    if id == [0u8; 16] {
        id[0] = 1;
    }
    id
}
