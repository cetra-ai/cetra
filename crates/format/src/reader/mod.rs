//! Range-based `.cetra` reader with 1-GET cold open, SBBF/zone-map pruning,
//! two-phase late materialization, `map_keys` shredded projection, and exact substring search.

pub(crate) mod eval;
pub(crate) mod materialize;
pub(crate) mod meta;
pub(crate) use meta::{
    CetraOpenPrefix, cetra_open_finish, cetra_open_prefix, cetra_open_tail_range,
};
pub(crate) mod payload;
pub(crate) mod plan;
mod stream;
#[cfg(test)]
mod tests;
pub(crate) mod top_k;
mod verify;

pub use top_k::TopKSpec;

#[cfg(feature = "write")]
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};

#[cfg(feature = "write")]
use crate::column::DecodedFlatColumn;
use crate::column::{DecodedBatch, DecodedColumn, Selection};
#[cfg(feature = "write")]
use crate::types::ScalarValue;
use crate::types::{FormatSchema, PhysicalType};
use bytes::Bytes;

use crate::FormatError;
use crate::bitmap::Bitmap;
use crate::codec::ZonePred;
#[cfg(feature = "write")]
use crate::codec::decode_mini_block;
use crate::codec::dict::FileDict;
#[cfg(feature = "write")]
use crate::codec::nested::ShreddedSubCol;
#[cfg(feature = "write")]
use crate::codec::nested::decode_shredded_residual_block;
#[cfg(feature = "write")]
use crate::codec::nested::decode_shredded_subcol;
#[cfg(feature = "write")]
use crate::codec::nested::unshred_map;
use crate::column::{concat_column_refs, estimate_column_bytes};
use crate::format::{
    BLOCK_FLAG_ALL_NULL, BLOCK_FLAG_NO_INLINE_PAYLOADS, BLOCK_FRAME_HEADER_LEN, BlockEntry,
    CHECKSUM_ALG_CRC32C, COL_FLAG_HAS_FILE_DICT, COL_FLAG_HAS_TRIGRAM_INDEX,
    COL_FLAG_IS_SHREDDED_SUBCOL, Encoding, FILE_HEADER_LEN, FileHeader, LazyIndexKind,
    LocalityGroup, MAX_BLOCK_RAW_BYTES, RowGroupEntry, STATIC_FILE_FLAGS,
    read_framed_block_checked_cow,
};
use crate::hooks::{CancelFlag, MemoryBudget};
use crate::io::{RangeReader, SubRangeReader};
use crate::parallel::{
    MAX_PARALLEL_THREADS, TaskExecutor, enter_executor_scope, in_parallel_scope,
};
use crate::payload::pack::{ChunkPackReader, PackCoalesceMode, PackToc};
use crate::payload::search::{
    NeedleMatcher, RetainedPackChunks, pack_hint_short_circuits_all, pack_short_circuits_all,
    pack_toc_short_circuits_all_if_cached,
};
use crate::simd::bloom::{BloomIndex, cetra_bloom_hash};
use crate::simd::trigram::TrigramBloom;

#[cfg(test)]
use eval::{eval_utf8_block_substring_raw, eval_utf8_substring};
use eval::{is_always_false_pred, is_supported_id_lookup_type};
use materialize::mask_from_indices;
pub use meta::CetraFileMeta;
use meta::ProjectedStructNode;
#[cfg(test)]
use payload::PayloadWavePlan;
#[cfg(feature = "write")]
pub(crate) use payload::StreamingL0Payload;
use payload::{
    L0FrameCache, L0PayloadDir, L0PayloadSource, PHASE2_PAYLOAD_WAVE_TARGET_BYTES, ParsedL0Payload,
    ResolvedChunks, clone_decoded_p1_for_wave,
};
use plan::{
    ActiveMiniBlock, BlockCacheReader, DecodedPhase1, ResolvedFilterExpr, ResolvedSubTarget,
    RgIoPlan, TouchedMbRows, build_point_block_reader_and_l0, plan_point_rg, resolve_time_column,
};
pub use stream::CetraScanIter;

/// Maximum gap (64 KiB) between blocks coalesced unconditionally into a single `Scan` range read.
const SCAN_COALESCE_MAX_GAP: u64 = 64 * 1024;
/// Maximum gap (192 KiB) between blocks coalesced on remote readers when wasted gap bytes do not
/// exceed useful payload bytes (`new_wasted <= new_useful`).
const REMOTE_SCAN_COALESCE_MAX_GAP: u64 = 192 * 1024;
/// Maximum total span (4 MiB) of a single coalesced `Scan` range read.
const SCAN_COALESCE_MAX_SPAN: u64 = 4 * 1024 * 1024;
/// Maximum gap (64 KiB) between blocks coalesced in `CoalesceMode::Point` on local readers.
const POINT_COALESCE_MAX_GAP: u64 = 64 * 1024;
/// Maximum gap (256 KiB) between blocks coalesced unconditionally in `CoalesceMode::Point` on
/// remote readers. Merges nearby projected columns in the same locality group into 1 GET while
/// refusing to slurp multi-megabyte gaps of unprojected wide columns.
const REMOTE_POINT_COALESCE_MAX_GAP: u64 = 256 * 1024;
/// Maximum cumulative `.cetra` byte range volume fetched in a single cross-RG I/O wave (`64 MiB`).
pub(crate) const IO_WAVE_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum cumulative uncompressed Phase-1 block bytes decoded in a single filtered wave (`128 MiB`).
pub(crate) const P1_WAVE_MAX_RAW_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum candidate Phase-2 `.cetra` bytes (blocks + L0 payload + uncached non-inline lazy
/// dicts) folded into Wave 1 on remote readers (when `!has_payload_sub`) to eliminate the
/// Phase-2 round-trip (`1.5 MiB`).
pub(crate) const REMOTE_SINGLE_WAVE_P2_MAX_BYTES: u64 = 1536 * 1024;
/// Minimum total estimated decode work bytes required before spawning reader worker threads
/// (48 KiB), avoiding OS thread-spawn overhead on sub-millisecond narrow queries.
#[cfg(not(target_arch = "wasm32"))]
const MIN_PARALLEL_WORK_BYTES: usize = 48 * 1024;

/// Computes the bounded worker count for reader parallel scopes based on `work_bytes`.
#[cfg(not(target_arch = "wasm32"))]
#[inline]
pub(super) fn effective_read_threads(work_bytes: usize, max_threads: usize) -> usize {
    let cap = max_threads.clamp(1, MAX_PARALLEL_THREADS);
    if cap <= 1 || work_bytes < MIN_PARALLEL_WORK_BYTES {
        return 1;
    }
    cap
}

/// `wasm32` has no OS threads: every reader scope runs on the caller.
#[cfg(target_arch = "wasm32")]
#[inline]
pub(super) fn effective_read_threads(_work_bytes: usize, _max_threads: usize) -> usize {
    1
}

/// Resolves external `.ctpk` pack IDs to opened [`ChunkPackReader`] instances.
pub trait PackResolver: Send + Sync {
    /// Returns the opened [`ChunkPackReader`] for `pack_id`, or `FormatError::MissingPack`.
    fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError>;

    /// Resolves the pack with an optional [`crate::format::ExternalPackHint`] from the `.cetra`
    /// schema metadata (allowing zero-I/O TOC hydration when `inline_toc` is present).
    fn resolve_with_hint(
        &self,
        pack_id: [u8; 16],
        _hint: Option<&crate::format::ExternalPackHint>,
    ) -> Result<Arc<ChunkPackReader>, FormatError> {
        self.resolve(pack_id)
    }

    /// Returns a previously cached [`PackToc`] in memory without performing any I/O.
    /// Default returns `None`.
    fn cached_toc(&self, _pack_id: [u8; 16]) -> Option<Arc<PackToc>> {
        None
    }
}

/// Simple in-memory [`PackResolver`] backed by a map of `pack_id -> Arc<ChunkPackReader>`.
#[derive(Debug, Default, Clone)]
pub struct InMemoryPackResolver {
    packs: HashMap<[u8; 16], Arc<ChunkPackReader>>,
}

impl InMemoryPackResolver {
    /// Creates an empty [`InMemoryPackResolver`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an already-opened [`ChunkPackReader`].
    pub fn insert(&mut self, pack_id: [u8; 16], pack: Arc<ChunkPackReader>) {
        self.packs.insert(pack_id, pack);
    }

    /// Opens an in-memory `.ctpk` byte buffer via [`crate::SliceReader`] and registers it.
    pub fn insert_bytes(
        &mut self,
        pack_id: [u8; 16],
        bytes: impl Into<Bytes>,
    ) -> Result<Arc<ChunkPackReader>, FormatError> {
        let reader = Arc::new(crate::SliceReader::new(bytes));
        let pack = Arc::new(ChunkPackReader::open(reader)?);
        self.packs.insert(pack_id, Arc::clone(&pack));
        Ok(pack)
    }

    /// Looks up a pack if registered.
    pub fn get(&self, pack_id: &[u8; 16]) -> Option<&Arc<ChunkPackReader>> {
        self.packs.get(pack_id)
    }
}

impl PackResolver for InMemoryPackResolver {
    fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
        self.packs
            .get(&pack_id)
            .cloned()
            .ok_or(FormatError::MissingPack { pack_id })
    }
}

/// I/O coalescing strategy for [`CetraReader::scan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CoalesceMode {
    /// Automatically uses `Point` when `id_lookups` is non-empty on remote readers (`is_remote()`), else `Scan`.
    #[default]
    Auto,
    /// Single contiguous RG slice read (`core..wide` + optional `l0_payload`) for <= 2-GET point lookups.
    Point,
    /// Two-phase late materialization (Phase 1 filters coalesced <= 64 KiB / 4 MiB, Phase 2 surviving blocks).
    Scan,
}

/// Inclusive nanosecond timestamp range filter targeting a named `TimestampNs` column.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TimeRange {
    /// Logical `TimestampNs` column name (`None` when unbounded).
    pub column: Option<String>,
    /// Minimum timestamp (UTC ns, inclusive).
    pub min_ns: Option<i64>,
    /// Maximum timestamp (UTC ns, inclusive).
    pub max_ns: Option<i64>,
}

impl TimeRange {
    /// Unbounded timestamp range matching all rows.
    pub fn unbounded() -> Self {
        Self::default()
    }

    /// Creates an inclusive `[min_ns, max_ns]` range on `column`.
    pub fn new(column: impl Into<String>, min_ns: Option<i64>, max_ns: Option<i64>) -> Self {
        Self {
            column: Some(column.into()),
            min_ns,
            max_ns,
        }
    }

    /// True when `min_ns > max_ns` (matches zero rows).
    #[inline]
    pub fn is_empty(&self) -> bool {
        matches!((self.min_ns, self.max_ns), (Some(lo), Some(hi)) if lo > hi)
    }

    /// True when both `min_ns` and `max_ns` are `None`.
    #[inline]
    pub fn is_all(&self) -> bool {
        self.min_ns.is_none() && self.max_ns.is_none()
    }

    /// Lower bound in nanoseconds, or `i64::MIN` if unbounded.
    #[inline]
    pub fn min_ns_or_min(&self) -> i64 {
        self.min_ns.unwrap_or(i64::MIN)
    }

    /// Upper bound in nanoseconds, or `i64::MAX` if unbounded.
    #[inline]
    pub fn max_ns_or_max(&self) -> i64 {
        self.max_ns.unwrap_or(i64::MAX)
    }

    /// Returns `(min_ns_or_min(), max_ns_or_max())`.
    #[inline]
    pub fn bounds_ns(&self) -> (i64, i64) {
        (self.min_ns_or_min(), self.max_ns_or_max())
    }
}

/// Exact ID equality / `IN (...)` lookup evaluated against SBBF blooms, zone maps, and rows.
#[derive(Clone, PartialEq, Eq)]
pub struct IdLookup {
    /// Logical column name (`"trace_id"`, `"span_id"`, `"session_id"`, `"user_id"`, `"score_id"`, etc.).
    pub column: String,
    /// Candidate raw ID byte representations (`16 B` for `FixedSizeBinary(16)`, `8 B` for `FixedSizeBinary(8)`, UTF-8 for `Utf8`, etc.).
    pub values: Vec<Vec<u8>>,
}

impl fmt::Debug for IdLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IdLookup")
            .field("column", &self.column)
            .field("value_count", &self.values.len())
            .finish()
    }
}

impl IdLookup {
    /// Single-ID equality lookup (`col = val`).
    pub fn eq(column: impl Into<String>, value: impl AsRef<[u8]>) -> Self {
        Self {
            column: column.into(),
            values: vec![value.as_ref().to_vec()],
        }
    }

    /// Multi-ID `IN (...)` lookup.
    pub fn in_list(column: impl Into<String>, values: Vec<Vec<u8>>) -> Self {
        Self {
            column: column.into(),
            values,
        }
    }
}

/// DecodedColumn or shredded-map-key predicate pushed down into pruning and SIMD evaluation.
#[derive(Debug, Clone, PartialEq)]
pub struct Predicate {
    /// Logical column name.
    pub column: String,
    /// Optional map key when filtering `col['key']` on a `MapUtf8` column.
    pub map_key: Option<String>,
    /// Predicate operation and literal.
    pub pred: ZonePred,
}

impl Predicate {
    /// Builds a predicate on a regular logical column.
    pub fn new(column: impl Into<String>, pred: ZonePred) -> Self {
        Self {
            column: column.into(),
            map_key: None,
            pred,
        }
    }

    /// Builds a predicate on `column['key']` for a `MapUtf8` column.
    pub fn map_key(column: impl Into<String>, key: impl Into<String>, pred: ZonePred) -> Self {
        Self {
            column: column.into(),
            map_key: Some(key.into()),
            pred,
        }
    }
}

/// Exact substring search query (`LIKE '%needle%'` / `ILIKE '%needle%'`).
#[derive(Clone, PartialEq, Eq)]
pub struct SubstringQuery {
    /// Logical `Utf8` column name.
    pub column: String,
    /// Literal substring bytes to search for.
    pub needle: Vec<u8>,
    /// Case-insensitive `ILIKE` if `true`, exact `LIKE` if `false`.
    pub case_insensitive: bool,
}

impl fmt::Debug for SubstringQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubstringQuery")
            .field("column", &self.column)
            .field("needle_len", &self.needle.len())
            .field("case_insensitive", &self.case_insensitive)
            .finish()
    }
}

impl SubstringQuery {
    /// Case-sensitive substring match (`LIKE '%needle%'`).
    pub fn like(column: impl Into<String>, needle: impl AsRef<[u8]>) -> Self {
        Self {
            column: column.into(),
            needle: needle.as_ref().to_vec(),
            case_insensitive: false,
        }
    }

    /// Case-insensitive substring match (`ILIKE '%needle%'`).
    pub fn ilike(column: impl Into<String>, needle: impl AsRef<[u8]>) -> Self {
        Self {
            column: column.into(),
            needle: needle.as_ref().to_vec(),
            case_insensitive: true,
        }
    }
}

/// Boolean filter expression tree evaluated in exact SQL 3-valued logic (3VL).
#[derive(Debug, Clone, PartialEq)]
pub enum FilterExpr {
    /// Atomic column or map-key predicate.
    Pred(Predicate),
    /// Logical conjunction (`AND` of children; empty `And` is `TRUE`).
    And(Vec<FilterExpr>),
    /// Logical disjunction (`OR` of children; empty `Or` is `FALSE`).
    Or(Vec<FilterExpr>),
    /// Logical negation (`NOT child`; `NOT NULL` stays `NULL`).
    Not(Box<FilterExpr>),
}

/// Read projection mode for a `MapUtf8` column.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MapReadMode {
    /// Decode all keys and values (full map).
    #[default]
    Full,
    /// Decode only key presence/names with empty `""` placeholder values, preserving
    /// `NULL` map vs `{}` empty map row validity.
    KeysOnly,
    /// Decode only the specified keys and their values.
    Keys(Vec<String>),
}

/// Scan specification passed to [`CetraReader::scan`] and [`CetraReader::scan_iter`].
#[derive(Clone, Default)]
pub struct ScanRequest {
    /// Logical column indices to project (`None` = all columns, `Some(vec![])` = 0-col row count batches).
    pub projection: Option<Vec<usize>>,
    /// Per-column projection mode for `MapUtf8` columns (keyed by logical column name).
    pub map_projections: HashMap<String, MapReadMode>,
    /// Optional nested field-path projection for shredded `Struct` / `List<...<Struct>>` columns.
    /// Keyed by top-level logical column name; each entry is a dotted field path relative to that
    /// column (e.g., `"messages" => vec!["role".into(), "content".into()]`, or
    /// `"messages" => vec!["tool_calls.arguments".into()]`).
    ///
    /// Validation rules (returning `FormatError::SchemaMismatch` on violation):
    /// - Every key must exist in the file schema (keys not present in `req.projection` are ignored after validation).
    /// - Target column must be a shredded `Struct` or `List<...<Struct>>` (not a scalar, Map, or inline Struct inside Map/FixedSizeList).
    /// - Path list must be non-empty; every dotted path must resolve to a valid descendant field (no empty segments).
    /// - Duplicate / overlapping paths are deduplicated/unioned (an ancestor path like `"tool_calls"` subsumes `"tool_calls.arguments"`).
    /// - Projected child fields are returned in original schema field order; unreferenced sibling physical columns
    ///   are pruned completely from Phase-1/Phase-2 I/O and `.ctpk` opening.
    pub field_paths: HashMap<String, Vec<String>>,
    /// Inclusive timestamp filter.
    pub time_range: TimeRange,
    /// Exact ID lookups (checked against Hot/Lazy SBBF blooms + zone maps).
    pub id_lookups: Vec<IdLookup>,
    /// DecodedColumn & map-key filter predicates (AND-combined).
    pub predicates: Vec<Predicate>,
    /// Boolean filter expression trees evaluated in exact SQL 3-valued logic (AND-combined).
    pub filter_exprs: Vec<FilterExpr>,
    /// Exact `LIKE` / `ILIKE` substring filters in CNF (outer AND of inner OR disjuncts).
    pub substrings: Vec<Vec<SubstringQuery>>,
    /// When `true` and `limit` is `Some`, iterates Row Groups in reverse order (`start_time DESC LIMIT k`).
    pub sort_desc_hint: bool,
    /// Maximum active rows to return.
    pub limit: Option<usize>,
    /// Optional native late-materialized Top-K pushdown (`ORDER BY col DESC|ASC LIMIT k`, `NULLS LAST`).
    pub top_k: Option<TopKSpec>,
    /// I/O coalescing mode (`Auto`, `Point`, or `Scan`).
    pub coalesce_mode: CoalesceMode,
    /// Number of worker threads for parallel `.ctpk` frame scanning and Phase-2 column decoding
    /// (`0` or `1` = sequential, clamped to `1..=32`).
    pub read_threads: usize,
    /// Optional subset of Row Group indices to scan (`None` = all Row Groups).
    pub rg_indices: Option<Vec<usize>>,
    /// Optional pluggable [`TaskExecutor`] for parallel read tasks instead of Statam's global pool.
    pub executor: Option<Arc<dyn TaskExecutor>>,
}

impl fmt::Debug for ScanRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScanRequest")
            .field("projection", &self.projection)
            .field("map_projections", &self.map_projections)
            .field("field_paths", &self.field_paths)
            .field("time_range", &self.time_range)
            .field("id_lookups", &self.id_lookups)
            .field("predicates", &self.predicates)
            .field("filter_exprs", &self.filter_exprs)
            .field("substrings", &self.substrings)
            .field("sort_desc_hint", &self.sort_desc_hint)
            .field("limit", &self.limit)
            .field("top_k", &self.top_k)
            .field("coalesce_mode", &self.coalesce_mode)
            .field("read_threads", &self.read_threads)
            .field("rg_indices", &self.rg_indices)
            .field("has_executor", &self.executor.is_some())
            .finish()
    }
}

impl PartialEq for ScanRequest {
    fn eq(&self, other: &Self) -> bool {
        self.projection == other.projection
            && self.map_projections == other.map_projections
            && self.field_paths == other.field_paths
            && self.time_range == other.time_range
            && self.id_lookups == other.id_lookups
            && self.predicates == other.predicates
            && self.filter_exprs == other.filter_exprs
            && self.substrings == other.substrings
            && self.sort_desc_hint == other.sort_desc_hint
            && self.limit == other.limit
            && self.top_k == other.top_k
            && self.coalesce_mode == other.coalesce_mode
            && self.read_threads == other.read_threads
            && self.rg_indices == other.rg_indices
    }
}

impl ScanRequest {
    /// Appends a single [`SubstringQuery`] as a 1-disjunct CNF clause.
    pub fn with_substring(mut self, q: SubstringQuery) -> Self {
        self.substrings.push(vec![q]);
        self
    }

    /// Sets selective key projection (`MapReadMode::Keys`) for `col`.
    pub fn with_map_keys(mut self, col: impl Into<String>, keys: Vec<String>) -> Self {
        self.map_projections
            .insert(col.into(), MapReadMode::Keys(keys));
        self
    }

    /// Sets the [`MapReadMode`] for `col`.
    pub fn with_map_mode(mut self, col: impl Into<String>, mode: MapReadMode) -> Self {
        self.map_projections.insert(col.into(), mode);
        self
    }
}

#[derive(Default)]
pub(crate) struct ReaderCaches {
    pub(crate) blooms: HashMap<usize, Arc<BloomIndex>>,
    pub(crate) dicts: HashMap<usize, Arc<FileDict>>,
    pub(crate) narrow_trigrams: HashMap<usize, Vec<Option<TrigramBloom>>>,
    pub(crate) packs: HashMap<[u8; 16], Arc<ChunkPackReader>>,
    pub(crate) l0_dirs: HashMap<usize, Arc<L0PayloadDir>>,
    pub(crate) l0_frames: L0FrameCache,
}

pub(crate) struct P2CandidateFetch {
    pub(crate) ranges: Vec<(u64, u64)>,
    pub(crate) bytes: u64,
    pub(crate) dict_cols: Vec<usize>,
    pub(crate) l0_needed: bool,
}

/// Range-based reader for `.cetra` files.
pub struct CetraReader {
    reader: Arc<dyn RangeReader>,
    meta: Arc<CetraFileMeta>,
    packs: Option<Arc<dyn PackResolver>>,
    executor: Option<Arc<dyn TaskExecutor>>,
    retained_tail_start: Option<u64>,
    /// When `true`, `.cetra` block, lazy, CR01 and L0 reads fetch exactly the ranges they planned (no
    /// gap-coalescing) and pre-Wave-1 pack opens are suppressed. Always `false` from the public `open*`.
    staged_exact_reads: bool,
    pub(crate) caches: Mutex<ReaderCaches>,
    pack_init_lock: Mutex<()>,
    #[cfg(test)]
    pack_prefetch_spawns: std::sync::atomic::AtomicUsize,
}

impl fmt::Debug for CetraReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CetraReader")
            .field("meta", &self.meta)
            .field("has_pack_resolver", &self.packs.is_some())
            .field("has_executor", &self.executor.is_some())
            .finish()
    }
}

impl CetraReader {
    /// Opens a `.cetra` file by fetching its Hot Tail in 1 GET.
    pub fn open(
        reader: Arc<dyn RangeReader>,
        packs: Option<Arc<dyn PackResolver>>,
    ) -> Result<Self, FormatError> {
        let (meta, tail_start, tail) = CetraFileMeta::read_from_with_tail(reader.as_ref(), None)?;
        Self::open_with_shared_meta_and_tail(
            reader,
            Arc::new(meta),
            packs,
            Some((tail_start, tail)),
        )
    }

    /// Opens a `.cetra` file using pre-read [`CetraFileMeta`] (0 extra GETs).
    pub fn open_with_meta(
        reader: Arc<dyn RangeReader>,
        meta: CetraFileMeta,
        packs: Option<Arc<dyn PackResolver>>,
    ) -> Result<Self, FormatError> {
        Self::open_with_shared_meta(reader, Arc::new(meta), packs)
    }

    /// Opens a `.cetra` file reusing an externally cached [`Arc<CetraFileMeta>`] (0 extra GETs).
    pub fn open_with_shared_meta(
        reader: Arc<dyn RangeReader>,
        meta: Arc<CetraFileMeta>,
        packs: Option<Arc<dyn PackResolver>>,
    ) -> Result<Self, FormatError> {
        Self::open_with_shared_meta_staged(reader, meta, packs, None, false)
    }

    /// Opens a [`CetraReader`] with externally cached [`CetraFileMeta`] and an optional cold-open
    /// tail suffix `(tail_start, tail)`.
    ///
    /// Validates `meta.file_len == reader.file_len()` and, when `tail` is `Some`, validates that
    /// `tail_start + tail.len() == meta.file_len` on both local and remote readers. On remote
    /// readers, wraps `reader` in an in-memory tail cache (`TailCachedReader`) when
    /// `tail_start < meta.hot_tail_start` and `tail.len() <= MAX_RETAINED_TAIL_BYTES` (1 MiB).
    pub fn open_with_shared_meta_and_tail(
        reader: Arc<dyn RangeReader>,
        meta: Arc<CetraFileMeta>,
        packs: Option<Arc<dyn PackResolver>>,
        tail: Option<(u64, Bytes)>,
    ) -> Result<Self, FormatError> {
        if meta.file_len != reader.file_len() {
            return Err(FormatError::Corrupt {
                reason: "shared metadata file_len disagrees with reader length",
            });
        }
        let mut retained_tail_start = None;
        let reader: Arc<dyn RangeReader> = if let Some((tail_start, tail_bytes)) = tail {
            if tail_start.checked_add(tail_bytes.len() as u64) != Some(meta.file_len) {
                return Err(FormatError::Corrupt {
                    reason: "retained tail does not end at meta.file_len",
                });
            }
            if reader.is_remote()
                && tail_start < meta.hot_tail_start
                && tail_bytes.len() <= crate::io::MAX_RETAINED_TAIL_BYTES
            {
                retained_tail_start = Some(tail_start);
                Arc::new(crate::io::TailCachedReader::new(
                    reader, tail_start, tail_bytes,
                )?)
            } else {
                reader
            }
        } else {
            reader
        };
        Self::open_with_shared_meta_staged(reader, meta, packs, retained_tail_start, false)
    }

    /// The one constructor body: pre-seeds `caches.blooms` / `caches.dicts` from the hot sections, then stores
    /// the given `retained_tail_start` and `staged_exact_reads`.
    pub(crate) fn open_with_shared_meta_staged(
        reader: Arc<dyn RangeReader>,
        meta: Arc<CetraFileMeta>,
        packs: Option<Arc<dyn PackResolver>>,
        retained_tail_start: Option<u64>,
        staged_exact_reads: bool,
    ) -> Result<Self, FormatError> {
        let mut caches = ReaderCaches::default();
        for pidx in 0..meta.col_dir.len() {
            if let Some(bloom) = meta.hot_bloom(pidx)? {
                caches.blooms.insert(pidx, bloom);
            }
            if let Some(dict) = meta.hot_dict(pidx)? {
                caches.dicts.insert(pidx, Arc::new(dict));
            }
        }
        Ok(Self {
            reader,
            meta,
            packs,
            executor: None,
            retained_tail_start,
            staged_exact_reads,
            caches: Mutex::new(caches),
            pack_init_lock: Mutex::new(()),
            #[cfg(test)]
            pack_prefetch_spawns: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    pub(crate) fn load_l0_dir(&self, rg_idx: usize) -> Result<Arc<L0PayloadDir>, FormatError> {
        {
            let caches = self.caches.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(dir) = caches.l0_dirs.get(&rg_idx) {
                return Ok(Arc::clone(dir));
            }
        }
        let rg = &self.meta.rg_dir[rg_idx];
        let region_len = u64::from(rg.l0_payload_len);
        if region_len < 16 {
            return Err(FormatError::Corrupt {
                reason: "truncated L0 payload header",
            });
        }
        let _ =
            rg.l0_payload_offset
                .checked_add(region_len)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 payload region end overflow",
                })?;
        let init_len = u64::from(rg.l0_dir_len);
        if init_len < 16 || init_len > region_len {
            return Err(FormatError::Corrupt {
                reason: "invalid l0_dir_len for L0 payload",
            });
        }
        let init_end =
            rg.l0_payload_offset
                .checked_add(init_len)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "L0 dir init range overflow",
                })?;
        let init = self.reader.read_range(rg.l0_payload_offset..init_end)?;
        if init.len() as u64 != init_len {
            return Err(FormatError::Corrupt {
                reason: "short read on L0 payload directory",
            });
        }
        let info = L0PayloadDir::parse_header(&init, region_len)?;
        if info.frame_blooms_off != init.len() {
            return Err(FormatError::Corrupt {
                reason: "L0 payload directory length mismatch",
            });
        }
        let dir = L0PayloadDir::parse_tables(&init, &info, region_len)?;
        let dir = Arc::new(dir);
        let mut caches = self.caches.lock().unwrap_or_else(|p| p.into_inner());
        let entry = caches
            .l0_dirs
            .entry(rg_idx)
            .or_insert_with(|| Arc::clone(&dir));
        Ok(Arc::clone(entry))
    }

    /// Attaches a default [`TaskExecutor`] used by [`Self::scan`], [`Self::scan_iter`],
    /// and [`Self::take_rows_with_limits`] unless overridden on [`ScanRequest::executor`].
    pub fn with_executor(mut self, executor: Arc<dyn TaskExecutor>) -> Self {
        self.executor = Some(executor);
        self
    }

    #[cfg(test)]
    pub(super) fn pack_prefetch_spawns(&self) -> usize {
        self.pack_prefetch_spawns
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn has_pack_source(&self) -> bool {
        self.packs.is_some() || self.meta.has_embedded_pack()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn has_uncached_packs(&self) -> bool {
        let guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());
        self.meta
            .schema_meta
            .pack_ids
            .iter()
            .any(|id| !guard.packs.contains_key(id))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn should_prefetch_packs(&self, eligible_query: bool) -> bool {
        eligible_query
            && !self.staged_exact_reads
            && self.reader.is_remote()
            && self.has_pack_source()
            && !self.meta.schema_meta.pack_ids.is_empty()
            && self.meta.schema_meta.pack_ids.len() <= 4
            && self.has_uncached_packs()
    }

    fn external_clause_active_disjuncts<'a>(
        &self,
        rg_idx: usize,
        surviving_mbs: &[usize],
        clause: &'a [ResolvedSubTarget],
    ) -> Option<Vec<&'a SubstringQuery>> {
        let mut active_disjuncts: Vec<&'a SubstringQuery> = Vec::new();
        for target in clause {
            let cidx = target.phys_col;
            if self.meta.col_dir[cidx].locality_group != LocalityGroup::ExternalPayload {
                return None;
            }
            let blks = self.meta.rg_blocks(cidx, rg_idx);
            let mut has_non_null = false;
            for &mb_idx in surviving_mbs {
                let blk = &blks[mb_idx];
                if blk.encoding == Encoding::ConstNull
                    || (blk.block_flags & BLOCK_FLAG_ALL_NULL) != 0
                {
                    continue;
                }
                if blk.encoding != Encoding::PayloadRefs
                    || (blk.block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS) == 0
                {
                    return None;
                }
                has_non_null = true;
            }
            if has_non_null {
                active_disjuncts.push(&target.query);
            }
        }
        Some(active_disjuncts)
    }

    /// Returns `Ok(true)` if Row Group `rg_idx` is guaranteed to have zero matches for at least
    /// one CNF substring clause using ONLY external `.ctpk` trigram filters, allowing the caller
    /// to skip Wave 1 `.cetra` data fetches (`0` `.cetra` data GETs).
    ///
    /// Soundness invariants:
    /// 1. `rg.l0_payload_len == 0` (no local L0 chunks exist in this RG).
    /// 2. `!self.meta.schema_meta.pack_ids.is_empty()` and `self.has_pack_source()` (or 1:1 hints).
    /// 3. Some non-empty CNF clause in `subs` contains ONLY `ExternalPayload` disjuncts whose
    ///    surviving mini-blocks are all either `Encoding::ConstNull` or
    ///    `(Encoding::PayloadRefs && (block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS) != 0)`.
    /// 4. Zero-I/O hint pre-pass: if 1:1 `ExternalPackHint`s are present and every active
    ///    disjunct's needle (`len >= 3`) short-circuits all masked packs via
    ///    `pack_hint_short_circuits_all`, returns `Ok(true)` in 0 pack opens (even when
    ///    `!allow_open_packs` or `!has_pack_source()`).
    /// 5. Otherwise, for every disjunct in that clause with at least one non-`ConstNull` surviving
    ///    MB, every pack referenced by the RG's `pack_mask` (`rg.may_ref_pack(idx)`) resolves and
    ///    `pack_short_circuits_all(&pack, &sq.needle, sq.case_insensitive)?` returns `true`.
    /// 6. When `!allow_open_packs` (narrow filters are also present and might prune the RG
    ///    without opening `.ctpk`), only already-cached packs are consulted.
    /// 7. If `resolve_pack` returns `Err(FormatError::MissingPack { .. })`, fall through to normal
    ///    Wave 1 instead of failing early.
    pub(crate) fn rg_pruned_by_external_packs(
        &self,
        rg_idx: usize,
        surviving_mbs: &[usize],
        subs: &[Vec<ResolvedSubTarget>],
        allow_open_packs: bool,
    ) -> Result<bool, FormatError> {
        let allow_open_packs = allow_open_packs && !self.staged_exact_reads;
        if subs.is_empty()
            || surviving_mbs.is_empty()
            || self.meta.schema_meta.pack_ids.is_empty()
            || self.meta.rg_dir[rg_idx].l0_payload_len != 0
        {
            return Ok(false);
        }

        if !self.meta.schema_meta.pack_hints.is_empty()
            && self.meta.schema_meta.pack_hints.len() == self.meta.schema_meta.pack_ids.len()
        {
            for clause in subs {
                if clause.is_empty() {
                    continue;
                }
                let Some(active_disjuncts) =
                    self.external_clause_active_disjuncts(rg_idx, surviving_mbs, clause)
                else {
                    continue;
                };
                if active_disjuncts.is_empty() {
                    return Ok(true);
                }
                if active_disjuncts.iter().any(|sq| sq.needle.len() < 3) {
                    continue;
                }
                if active_disjuncts.iter().all(|sq| {
                    rg_pack_hints_short_circuit_query(
                        &self.meta,
                        rg_idx,
                        &sq.needle,
                        sq.case_insensitive,
                    )
                }) {
                    return Ok(true);
                }
            }
        }

        if !self.has_pack_source() {
            return Ok(false);
        }

        let rg = &self.meta.rg_dir[rg_idx];
        let mut resolved_packs: Option<Vec<Arc<ChunkPackReader>>> = None;
        let mut cached_tocs: Option<Option<Vec<Arc<PackToc>>>> = None;

        for clause in subs {
            if clause.is_empty() {
                continue;
            }
            let Some(active_disjuncts) =
                self.external_clause_active_disjuncts(rg_idx, surviving_mbs, clause)
            else {
                continue;
            };
            if active_disjuncts.is_empty() {
                return Ok(true);
            }
            if active_disjuncts.iter().any(|sq| sq.needle.len() < 3) {
                continue;
            }
            if allow_open_packs && rg_any_hint_lacks_trigram(&self.meta, rg_idx) {
                continue;
            }

            let clause_pruned = if allow_open_packs {
                let packs: &[Arc<ChunkPackReader>] = match resolved_packs {
                    Some(ref p) => p.as_slice(),
                    None => {
                        let mut loaded = Vec::with_capacity(self.meta.schema_meta.pack_ids.len());
                        for (idx, &pack_id) in self.meta.schema_meta.pack_ids.iter().enumerate() {
                            if !rg.may_ref_pack(idx) {
                                continue;
                            }
                            match self.resolve_pack(pack_id) {
                                Ok(pack) => loaded.push(pack),
                                Err(FormatError::MissingPack { .. }) => return Ok(false),
                                Err(e) => return Err(e),
                            }
                        }
                        resolved_packs.insert(loaded).as_slice()
                    }
                };
                let mut ok = true;
                for sq in active_disjuncts {
                    for pack in packs {
                        if !pack_short_circuits_all(pack, &sq.needle, sq.case_insensitive)? {
                            ok = false;
                            break;
                        }
                    }
                    if !ok {
                        break;
                    }
                }
                ok
            } else {
                let tocs: Option<&[Arc<PackToc>]> = match cached_tocs {
                    Some(ref opt) => opt.as_deref(),
                    None => {
                        let mut toc_slots: Vec<Option<Arc<PackToc>>> = {
                            let guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());
                            self.meta
                                .schema_meta
                                .pack_ids
                                .iter()
                                .enumerate()
                                .filter(|&(idx, _)| rg.may_ref_pack(idx))
                                .map(|(_, pack_id)| {
                                    guard.packs.get(pack_id).map(|p| Arc::clone(p.toc_arc()))
                                })
                                .collect()
                        };
                        let mut loaded = Vec::with_capacity(toc_slots.len());
                        let mut missing = false;
                        for (&pack_id, slot) in self
                            .meta
                            .schema_meta
                            .pack_ids
                            .iter()
                            .enumerate()
                            .filter(|&(idx, _)| rg.may_ref_pack(idx))
                            .map(|(_, pack_id)| pack_id)
                            .zip(toc_slots.drain(..))
                        {
                            let toc = slot.or_else(|| {
                                if !self.meta.has_embedded_pack() {
                                    self.packs.as_ref().and_then(|r| r.cached_toc(pack_id))
                                } else {
                                    None
                                }
                            });
                            if let Some(t) = toc {
                                loaded.push(t);
                            } else {
                                missing = true;
                                break;
                            }
                        }
                        cached_tocs.insert((!missing).then_some(loaded)).as_deref()
                    }
                };
                if let Some(tocs) = tocs {
                    let mut ok = true;
                    for sq in active_disjuncts {
                        for toc in tocs {
                            if pack_toc_short_circuits_all_if_cached(
                                toc,
                                &sq.needle,
                                sq.case_insensitive,
                            ) != Some(true)
                            {
                                ok = false;
                                break;
                            }
                        }
                        if !ok {
                            break;
                        }
                    }
                    ok
                } else {
                    false
                }
            };
            if clause_pruned {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

pub(crate) fn rg_pack_hints_short_circuit_query(
    meta: &CetraFileMeta,
    rg_idx: usize,
    needle: &[u8],
    case_insensitive: bool,
) -> bool {
    if meta.schema_meta.pack_hints.is_empty()
        || meta.schema_meta.pack_hints.len() != meta.schema_meta.pack_ids.len()
    {
        return false;
    }
    let rg = &meta.rg_dir[rg_idx];
    meta.schema_meta
        .pack_hints
        .iter()
        .enumerate()
        .all(|(idx, hint)| {
            !rg.may_ref_pack(idx) || pack_hint_short_circuits_all(hint, needle, case_insensitive)
        })
}

/// Returns `true` when `meta` carries 1:1 `ExternalPackHint`s for every pack and at least one
/// pack referenced by `rg_idx` declares `ts03_len == 0` (so pack-level trigram short-circuiting
/// can never prune the row group).
pub(crate) fn rg_any_hint_lacks_trigram(meta: &CetraFileMeta, rg_idx: usize) -> bool {
    if meta.schema_meta.pack_hints.is_empty()
        || meta.schema_meta.pack_hints.len() != meta.schema_meta.pack_ids.len()
    {
        return false;
    }
    let rg = &meta.rg_dir[rg_idx];
    meta.schema_meta
        .pack_hints
        .iter()
        .enumerate()
        .any(|(idx, hint)| rg.may_ref_pack(idx) && hint.ts03_len == 0)
}

pub(crate) fn rg_has_hint_pruned_external_sub_clause(
    meta: &CetraFileMeta,
    rg_idx: usize,
    surviving_mbs: &[usize],
    subs: &[Vec<ResolvedSubTarget>],
) -> bool {
    if meta.schema_meta.pack_hints.is_empty()
        || meta.schema_meta.pack_hints.len() != meta.schema_meta.pack_ids.len()
        || meta.rg_dir[rg_idx].l0_payload_len != 0
    {
        return false;
    }
    subs.iter().any(|clause| {
        let mut has_active_external = false;
        for t in clause {
            if meta.col_dir[t.phys_col].locality_group != LocalityGroup::ExternalPayload {
                continue;
            }
            let blks = meta.rg_blocks(t.phys_col, rg_idx);
            let active = surviving_mbs
                .iter()
                .any(|&mb| blks[mb].encoding != Encoding::ConstNull);
            if !active {
                continue;
            }
            has_active_external = true;
            if !rg_pack_hints_short_circuit_query(
                meta,
                rg_idx,
                &t.query.needle,
                t.query.case_insensitive,
            ) {
                return false;
            }
        }
        has_active_external
    })
}

fn filter_expr_refs_col(expr: &ResolvedFilterExpr, pidx: usize) -> bool {
    match expr {
        ResolvedFilterExpr::Pred { cidx, .. } => *cidx == pidx,
        ResolvedFilterExpr::And(cs) | ResolvedFilterExpr::Or(cs) => {
            cs.iter().any(|c| filter_expr_refs_col(c, pidx))
        }
        ResolvedFilterExpr::Not(inner) => filter_expr_refs_col(inner, pidx),
    }
}

impl CetraReader {
    /// Returns `true` when Wave 1 can safely defer fetching `pidx`'s `PayloadRefs` blocks
    /// because `eval_phase1_mbs_batched_payload` can resolve `pidx` lazily via `CR01`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn can_defer_payload_p1_via_cr01(
        &self,
        rg_idx: usize,
        surviving_mbs: &[usize],
        pidx: usize,
        proj_payload_cols: &[usize],
        limit_remaining: Option<usize>,
        has_payload_sub: bool,
        lookups: &[(usize, &IdLookup)],
        preds: &[(usize, &Predicate)],
        filter_exprs: &[ResolvedFilterExpr],
    ) -> bool {
        has_payload_sub
            && self.meta.col_dir[pidx].locality_group == LocalityGroup::ExternalPayload
            && surviving_mbs.len() >= 2
            && limit_remaining.is_none()
            && self.meta.rg_dir[rg_idx].l0_payload_len == 0
            && self.meta.schema_meta.pack_ids.len() == 1
            && !self
                .meta
                .schema_meta
                .pack_hints
                .first()
                .is_some_and(|h| h.ts03_len == 0)
            && !proj_payload_cols.contains(&pidx)
            && self.meta.has_chunk_row_index(pidx)
            && !lookups.iter().any(|&(c, _)| c == pidx)
            && !preds.iter().any(|&(c, _)| c == pidx)
            && !filter_exprs.iter().any(|e| filter_expr_refs_col(e, pidx))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn collect_deferred_p1_cols(
        &self,
        rg_idx: usize,
        surviving_mbs: &[usize],
        plan: &RgIoPlan,
        proj_payload_cols: &[usize],
        has_payload_sub: bool,
        lookups: &[(usize, &IdLookup)],
        preds: &[(usize, &Predicate)],
        filter_exprs: &[ResolvedFilterExpr],
        subs: &[Vec<ResolvedSubTarget>],
    ) -> HashSet<usize> {
        let mut deferred = HashSet::new();
        for &pidx in &plan.phase1_phys_cols {
            if self.can_defer_payload_p1_via_cr01(
                rg_idx,
                surviving_mbs,
                pidx,
                proj_payload_cols,
                None,
                has_payload_sub,
                lookups,
                preds,
                filter_exprs,
            ) {
                deferred.insert(pidx);
            }
        }
        if deferred.is_empty() {
            return deferred;
        }
        for &pidx in &plan.phase1_phys_cols {
            if self.meta.col_dir[pidx].locality_group == LocalityGroup::ExternalPayload {
                continue;
            }
            let is_struct_header =
                (self.meta.col_dir[pidx].col_flags & COL_FLAG_IS_SHREDDED_SUBCOL) != 0
                    || self.meta.shredded_node_list_depth(pidx).is_some();
            if !is_struct_header
                || lookups.iter().any(|&(c, _)| c == pidx)
                || preds.iter().any(|&(c, _)| c == pidx)
                || filter_exprs.iter().any(|e| filter_expr_refs_col(e, pidx))
            {
                continue;
            }
            let mut any_ref = false;
            let mut all_deferred = true;
            for clause in subs {
                for t in clause {
                    if t.phys_col == pidx || t.ancestor_headers.contains(&pidx) {
                        any_ref = true;
                        if !deferred.contains(&t.phys_col) {
                            all_deferred = false;
                            break;
                        }
                    }
                }
                if !all_deferred {
                    break;
                }
            }
            if any_ref && all_deferred {
                deferred.insert(pidx);
            }
        }
        deferred
    }

    /// Speculatively opens uncached `.ctpk` packs (`ChunkPackReader::open` ONLY — never
    /// loading Zstd dicts or trigram sections, preserving single-wave dict+frames coalescing).
    /// Errors are ignored so 0-match queries never fail on missing packs.
    #[cfg(not(target_arch = "wasm32"))]
    fn prefetch_packs(&self) {
        for &pack_id in &self.meta.schema_meta.pack_ids {
            let _ = self.resolve_pack(pack_id);
        }
    }

    fn fetch_blocks_and_lazy_maybe_prefetch_packs(
        &self,
        block_ranges: &[(u64, u64)],
        bloom_cols: &[usize],
        trigram_cols: &[usize],
        dict_cols: &[usize],
        eligible_for_pack_prefetch: bool,
    ) -> Result<HashMap<(u64, u64), Bytes>, FormatError> {
        #[cfg(target_arch = "wasm32")]
        {
            // `wasm32` has no OS threads and never speculatively opens packs.
            let _ = eligible_for_pack_prefetch;
            self.fetch_blocks_and_lazy(block_ranges, bloom_cols, trigram_cols, dict_cols)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if !self.should_prefetch_packs(eligible_for_pack_prefetch)
                || (block_ranges.is_empty()
                    && bloom_cols.is_empty()
                    && trigram_cols.is_empty()
                    && dict_cols.is_empty())
            {
                return self.fetch_blocks_and_lazy(
                    block_ranges,
                    bloom_cols,
                    trigram_cols,
                    dict_cols,
                );
            }
            #[cfg(test)]
            self.pack_prefetch_spawns
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::thread::scope(|s| {
                s.spawn(|| self.prefetch_packs());
                self.fetch_blocks_and_lazy(block_ranges, bloom_cols, trigram_cols, dict_cols)
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn collect_p2_candidate_ranges_and_dicts(
        &self,
        rg_idx: usize,
        mbs: &[usize],
        plan: &RgIoPlan,
        deferred_p1_cols: &HashSet<usize>,
        p1_l0_needed: bool,
        l0_end: u64,
        has_payload_proj: bool,
    ) -> Result<P2CandidateFetch, FormatError> {
        let rg = &self.meta.rg_dir[rg_idx];
        let deferred_p2_cols: Vec<usize> = if deferred_p1_cols.is_empty() {
            Vec::new()
        } else {
            plan.phase1_phys_cols
                .iter()
                .copied()
                .filter(|pidx| {
                    deferred_p1_cols.contains(pidx) && plan.phase2_phys_cols.contains(pidx)
                })
                .collect()
        };
        let dict_cols: Vec<usize> = plan
            .phase2_only_phys_cols
            .iter()
            .chain(deferred_p2_cols.iter())
            .copied()
            .filter(|&pidx| {
                (self.meta.col_dir[pidx].col_flags & COL_FLAG_HAS_FILE_DICT) != 0
                    && mbs
                        .iter()
                        .any(|&mb| self.meta.rg_blocks(pidx, rg_idx)[mb].encoding == Encoding::Dict)
            })
            .collect();

        let mut ranges = Vec::new();
        let mut bytes = 0u64;
        let l0_needed = rg.l0_payload_len > 0 && !p1_l0_needed && has_payload_proj;
        for &mb_idx in mbs {
            for &pidx in plan
                .phase2_only_phys_cols
                .iter()
                .chain(deferred_p2_cols.iter())
            {
                if plan.phase2_skip_subcols.contains(&(mb_idx, pidx)) {
                    continue;
                }
                if self
                    .meta
                    .schema_meta
                    .schema
                    .fields()
                    .get(pidx)
                    .is_some_and(|f| f.data_type.is_map_utf8())
                    && plan.phase2_map_fast_path.contains(&(mb_idx, pidx))
                {
                    continue;
                }
                let blk = &self.meta.rg_blocks(pidx, rg_idx)[mb_idx];
                if blk.stored_len > 0 {
                    let total = (BLOCK_FRAME_HEADER_LEN as u64)
                        .checked_add(u64::from(blk.stored_len))
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "Phase 2 block length overflow",
                        })?;
                    let end = blk
                        .offset
                        .checked_add(total)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "Phase 2 block end overflow",
                        })?;
                    ranges.push((blk.offset, end));
                    bytes = bytes.saturating_add(total);
                }
            }
        }
        if l0_needed {
            ranges.push((rg.l0_payload_offset, l0_end));
            bytes = bytes.saturating_add(u64::from(rg.l0_payload_len));
        }
        Ok(P2CandidateFetch {
            ranges,
            bytes,
            dict_cols,
            l0_needed,
        })
    }

    /// Returns the file's [`CetraFileMeta`].
    pub fn meta(&self) -> &CetraFileMeta {
        &self.meta
    }

    /// Performs full integrity verification: reads & checks `FileHeader`, every data block CRC,
    /// every `L0Payload` frame CRC, and every Lazy Index CRC.
    pub fn verify_full(&self) -> Result<(), FormatError> {
        let hdr_bytes = self.reader.read_range(0..FILE_HEADER_LEN as u64)?;
        if hdr_bytes.len() != FILE_HEADER_LEN {
            return Err(FormatError::Corrupt {
                reason: "short read on file header",
            });
        }
        let hdr = FileHeader::decode(&hdr_bytes)?;
        if hdr.format_version != self.meta.postscript.format_version
            || hdr.flags != (self.meta.postscript.flags & STATIC_FILE_FLAGS)
            || hdr.checksum_alg != CHECKSUM_ALG_CRC32C
        {
            return Err(FormatError::Corrupt {
                reason: "file header metadata mismatch during verify_full",
            });
        }

        for blk in &self.meta.block_dir {
            if blk.stored_len == 0 {
                continue;
            }
            let total = (BLOCK_FRAME_HEADER_LEN as u64)
                .checked_add(u64::from(blk.stored_len))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "block length overflow",
                })?;
            let end = blk
                .offset
                .checked_add(total)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "block end overflow",
                })?;
            let frame = self.reader.read_range(blk.offset..end)?;
            if frame.len() as u64 != total {
                return Err(FormatError::Corrupt {
                    reason: "short read on data block during verify_full",
                });
            }
            let _ = read_framed_block_checked_cow(&frame, blk, MAX_BLOCK_RAW_BYTES)?;
        }

        for rg in &self.meta.rg_dir {
            if rg.l0_payload_len > 0 {
                let end = rg
                    .l0_payload_offset
                    .checked_add(u64::from(rg.l0_payload_len))
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "L0 payload end overflow",
                    })?;
                let bytes = self.reader.read_range(rg.l0_payload_offset..end)?;
                if bytes.len() != rg.l0_payload_len as usize {
                    return Err(FormatError::Corrupt {
                        reason: "short read on L0 payload during verify_full",
                    });
                }
                let l0 = ParsedL0Payload::parse(bytes)?;
                l0.verify_all_frames()?;
            }
        }

        for (idx, lazy) in self.meta.lazy_dir.iter().enumerate() {
            if lazy.kind == LazyIndexKind::ChunkRowHeader {
                if let Some(inline) = self.meta.inline_lazy.get(&idx) {
                    if inline.len() != lazy.len as usize {
                        return Err(FormatError::Corrupt {
                            reason: "cr01 inline header length mismatch",
                        });
                    }
                    if crc32c::crc32c(inline) != lazy.crc32c {
                        return Err(FormatError::ChecksumMismatch {
                            context: "inline cr01 header",
                        });
                    }
                }
                continue;
            }
            let end = lazy.offset.checked_add(u64::from(lazy.len)).ok_or(
                FormatError::BoundsExceeded {
                    reason: "lazy index end overflow",
                },
            )?;
            let bytes = self.reader.read_range(lazy.offset..end)?;
            if bytes.len() != lazy.len as usize {
                return Err(FormatError::Corrupt {
                    reason: "short read on lazy index during verify_full",
                });
            }
            if crc32c::crc32c(&bytes) != lazy.crc32c {
                return Err(FormatError::ChecksumMismatch {
                    context: "lazy index section",
                });
            }
        }

        if let Some((off, len)) = self.meta.embedded_pack() {
            let sub: Arc<dyn RangeReader> =
                Arc::new(SubRangeReader::new(Arc::clone(&self.reader), off, len)?);
            let pack_reader = ChunkPackReader::open(sub)?;
            pack_reader.verify_full(self.meta.schema_meta.pack_ids[0])?;
            self.verify_payload_refs_against_pack(Some(pack_reader.toc().chunks.len()))?;
        }

        Ok(())
    }

    /// Scans the file according to `req`, applying bloom pruning, zone-map/sort-key pruning,
    /// query-aware I/O coalescing (`Point` vs `Scan`), two-phase late materialization,
    /// `map_projections` selective / keys-only projection, 3VL `filter_exprs`, and exact CNF
    /// substring search.
    pub fn scan(&self, req: &ScanRequest) -> Result<Vec<DecodedBatch>, FormatError> {
        let _exec_guard = enter_executor_scope(req.executor.as_ref().or(self.executor.as_ref()));
        let schema = &self.meta.schema_meta.schema;
        let num_logical = schema.len();

        let mut proj_has_dups = false;
        let proj_indices: Vec<usize> = match &req.projection {
            Some(v) => {
                let mut seen_mask = 0u64;
                for &idx in v {
                    if idx >= num_logical {
                        return Err(FormatError::SchemaMismatch {
                            reason: "projection column index out of bounds",
                        });
                    }
                    if idx < 64 {
                        let bit = 1u64 << idx;
                        if (seen_mask & bit) != 0 {
                            proj_has_dups = true;
                        }
                        seen_mask |= bit;
                    } else {
                        proj_has_dups = true;
                    }
                }
                v.clone()
            }
            None => (0..num_logical).collect(),
        };
        // When `field_paths` is empty and every projected column index is distinct,
        // `resolve_field_paths_and_proj_schema` is infallible (the file schema is already
        // validated on open), so defer its schema/struct-map allocations until after
        // `early_empty`, RG pruning, and bloom pruning.
        let mut resolved_proj = if !req.field_paths.is_empty() || proj_has_dups {
            let (ps, pstructs) = self
                .meta
                .resolve_field_paths_and_proj_schema(&proj_indices, &req.field_paths)?;
            Some((Arc::new(ps), Arc::new(pstructs)))
        } else {
            None
        };

        // Resolve & validate all query columns BEFORE any empty-file or empty-result early exit.
        let time_col_idx = resolve_time_column(schema, &req.time_range)?;

        let mut early_empty = req.time_range.is_empty()
            || self.meta.postscript.row_count == 0
            || req.limit == Some(0);
        if let Some(spec) = req.top_k {
            self.validate_top_k_spec(spec)?;
            if spec.limit == 0 {
                early_empty = true;
            }
        }

        let mut resolved_lookups = Vec::with_capacity(req.id_lookups.len());
        for lk in &req.id_lookups {
            let cidx = schema
                .index_of(&lk.column)
                .ok_or(FormatError::SchemaMismatch {
                    reason: "id_lookup column not found in schema",
                })?;
            if !is_supported_id_lookup_type(&schema.fields()[cidx].data_type)
                || self.meta.col_dir[cidx].locality_group == LocalityGroup::ExternalPayload
            {
                return Err(FormatError::SchemaMismatch {
                    reason: "id_lookup on unsupported column data type or ExternalPayload column",
                });
            }
            if lk.values.is_empty() {
                early_empty = true;
            }
            resolved_lookups.push((cidx, lk));
        }

        let mut resolved_preds = Vec::with_capacity(req.predicates.len());
        for pred in &req.predicates {
            let cidx = schema
                .index_of(&pred.column)
                .ok_or(FormatError::SchemaMismatch {
                    reason: "predicate column not found in schema",
                })?;
            if pred.map_key.is_some() && !schema.fields()[cidx].data_type.is_map_utf8() {
                return Err(FormatError::SchemaMismatch {
                    reason: "map_key predicate on non-Map<Utf8, Utf8, nullable> column",
                });
            }
            if self.meta.col_dir[cidx].locality_group == LocalityGroup::ExternalPayload
                && !matches!(pred.pred, ZonePred::IsNull | ZonePred::IsNotNull)
            {
                return Err(FormatError::SchemaMismatch {
                    reason: "value predicate not supported on ExternalPayload column",
                });
            }
            if is_always_false_pred(&pred.pred) {
                early_empty = true;
            }
            resolved_preds.push((cidx, pred));
        }

        let mut resolved_filter_exprs = Vec::with_capacity(req.filter_exprs.len());
        for expr in &req.filter_exprs {
            resolved_filter_exprs.push(self.resolve_filter_expr(expr)?);
        }

        let mut resolved_subs: Vec<Vec<ResolvedSubTarget>> =
            Vec::with_capacity(req.substrings.len());
        for clause in &req.substrings {
            if clause.is_empty() {
                early_empty = true;
            }
            let mut resolved_clause = Vec::with_capacity(clause.len());
            for sq in clause {
                let rfp = self.meta.resolve_field_path(&sq.column)?.ok_or(
                    FormatError::SchemaMismatch {
                        reason: "substring query column not found in schema",
                    },
                )?;
                if rfp.leaf_type != PhysicalType::Utf8 {
                    return Err(FormatError::SchemaMismatch {
                        reason: "substring query on non-Utf8 column",
                    });
                }
                resolved_clause.push(ResolvedSubTarget {
                    phys_col: rfp.phys_col_id,
                    query: sq.clone(),
                    ancestor_headers: rfp.ancestor_headers,
                    is_varlen_child: rfp.is_varlen_child,
                });
            }
            resolved_subs.push(resolved_clause);
        }

        let mut map_proj_by_col: HashMap<usize, MapReadMode> = HashMap::new();
        for (col_name, mode) in &req.map_projections {
            let cidx = schema
                .index_of(col_name)
                .ok_or(FormatError::SchemaMismatch {
                    reason: "map_projections column not found in schema",
                })?;
            if !schema.fields()[cidx].data_type.is_map_utf8() {
                return Err(FormatError::SchemaMismatch {
                    reason: "map_projections specified for non-Map<Utf8, Utf8, nullable> column",
                });
            }
            match mode {
                MapReadMode::Full => {}
                MapReadMode::KeysOnly => {
                    map_proj_by_col.insert(cidx, MapReadMode::KeysOnly);
                }
                MapReadMode::Keys(keys) => {
                    let mut deduped = keys.clone();
                    deduped.sort_unstable();
                    deduped.dedup();
                    map_proj_by_col.insert(cidx, MapReadMode::Keys(deduped));
                }
            }
        }
        let map_proj_by_col = Arc::new(map_proj_by_col);

        if early_empty {
            return Ok(Vec::new());
        }

        // Step 1: Precompute lookup hashes, RG order, and coalescing mode.
        let lookup_hashes: Vec<(usize, Vec<u64>)> = resolved_lookups
            .iter()
            .map(|&(cidx, lk)| {
                let hashes = lk
                    .values
                    .iter()
                    .map(|v| cetra_bloom_hash(v))
                    .collect::<Vec<_>>();
                (cidx, hashes)
            })
            .collect();

        // Step 2: Determine RG iteration order & prune via sort key + zone maps + `rg_indices`.
        let num_rgs = self.meta.rg_dir.len();
        let mut rg_order: Vec<usize> = self.candidate_rg_range(
            time_col_idx,
            &req.time_range,
            &resolved_preds,
            &resolved_filter_exprs,
        );
        if let Some(ref allowed_rgs) = req.rg_indices {
            let allowed: HashSet<usize> = allowed_rgs.iter().copied().collect();
            rg_order.retain(|rg_idx| allowed.contains(rg_idx));
        }
        let can_reverse_early_stop =
            req.sort_desc_hint && req.limit.is_some() && self.is_sort_col0_mb_monotonic();
        let desc_limit = can_reverse_early_stop;
        let effective_limit = if req.sort_desc_hint && !can_reverse_early_stop {
            None
        } else {
            req.limit
        };
        if desc_limit {
            rg_order.reverse();
        }
        if rg_order.is_empty() && num_rgs > 0 {
            return Ok(Vec::new());
        }

        let mode = match req.coalesce_mode {
            CoalesceMode::Auto => {
                if !req.id_lookups.is_empty() && self.reader.is_remote() {
                    CoalesceMode::Point
                } else {
                    CoalesceMode::Scan
                }
            }
            other => other,
        };

        let bloom_cols: Vec<usize> = lookup_hashes.iter().map(|&(cidx, _)| cidx).collect();
        let mut sub_cols_with_trigram: Vec<usize> = resolved_subs
            .iter()
            .flat_map(|cl| cl.iter())
            .filter_map(|target| {
                ((self.meta.col_dir[target.phys_col].col_flags & COL_FLAG_HAS_TRIGRAM_INDEX) != 0)
                    .then_some(target.phys_col)
            })
            .collect();
        sub_cols_with_trigram.sort_unstable();
        sub_cols_with_trigram.dedup();

        let mut preload_dict_cols = Vec::new();
        if let Some(tc) = time_col_idx {
            preload_dict_cols.push(tc);
        }
        for &(cidx, _) in &resolved_lookups {
            preload_dict_cols.push(cidx);
        }
        for &(cidx, pred) in &resolved_preds {
            preload_dict_cols.push(cidx);
            if let Some(key) = &pred.map_key
                && let Some((sub_pidx, _)) = self.find_shredded_subcol(cidx, key)
            {
                preload_dict_cols.push(sub_pidx);
            }
        }
        for expr in &resolved_filter_exprs {
            self.collect_filter_expr_dict_cols(expr, &mut preload_dict_cols);
        }
        for clause in &resolved_subs {
            for target in clause {
                preload_dict_cols.push(target.phys_col);
            }
        }

        // Combine pre-scan blooms + narrow trigrams + Phase-1 dicts into ONE wave when
        // bloom/narrow-trigram predicates exist; otherwise consume `inline_lazy` (0 I/O)
        // and piggyback any remaining lazy Phase-1 dicts onto Wave 1 alongside Phase-1 blocks.
        if !bloom_cols.is_empty() || !sub_cols_with_trigram.is_empty() {
            self.ensure_lazy_indexes_loaded(
                &bloom_cols,
                &sub_cols_with_trigram,
                &preload_dict_cols,
            )?;
            if !lookup_hashes.is_empty() && !self.blooms_may_match(&lookup_hashes) {
                return Ok(Vec::new());
            }
        } else if !preload_dict_cols.is_empty() {
            self.load_inline_lazy_indexes(&[], &[], &preload_dict_cols)?;
        }

        // Precompute matching-code Bitmap for any already-cached dict-encoded substring query.
        let mut dict_sub_bitmaps = self.build_dict_sub_bitmaps(&resolved_subs);

        let (proj_schema, projected_structs) = match resolved_proj.take() {
            Some(pair) => pair,
            None => {
                let (ps, pstructs) = self
                    .meta
                    .resolve_field_paths_and_proj_schema(&proj_indices, &req.field_paths)?;
                (Arc::new(ps), Arc::new(pstructs))
            }
        };

        if let Some(spec) = req.top_k {
            let effective_k = top_k::effective_top_k_limit(req, spec);
            let (batches, _) = self.scan_top_k_with_limits(
                spec,
                effective_k,
                &rg_order,
                &proj_indices,
                &proj_schema,
                &req.field_paths,
                &map_proj_by_col,
                time_col_idx,
                &req.time_range,
                &resolved_lookups,
                &lookup_hashes,
                &resolved_preds,
                &resolved_filter_exprs,
                &resolved_subs,
                &mut dict_sub_bitmaps,
                req.read_threads,
                None,
                None,
            )?;
            return Ok(batches);
        }

        let has_filters = time_col_idx.is_some()
            || !resolved_lookups.is_empty()
            || !resolved_preds.is_empty()
            || !resolved_filter_exprs.is_empty()
            || !resolved_subs.is_empty();

        // Cross-RG batched I/O path for unbounded Scan/Auto queries (collapses multi-RG RTTs).
        if effective_limit.is_none() && matches!(mode, CoalesceMode::Scan | CoalesceMode::Auto) {
            let mut surviving_rgs: Vec<(usize, Vec<usize>)> = Vec::new();
            for rg_idx in rg_order {
                if !lookup_hashes.is_empty() && !self.rg_blooms_may_match(rg_idx, &lookup_hashes) {
                    continue;
                }
                let mb_count = self.meta.rg_blocks(0, rg_idx).len();
                if mb_count == 0 {
                    continue;
                }
                let surviving_mbs = self.prune_rg_mini_blocks(
                    rg_idx,
                    mb_count,
                    time_col_idx,
                    &req.time_range,
                    &resolved_lookups,
                    &resolved_preds,
                    &resolved_filter_exprs,
                    &resolved_subs,
                    &dict_sub_bitmaps,
                )?;
                if !surviving_mbs.is_empty() {
                    surviving_rgs.push((rg_idx, surviving_mbs));
                }
            }
            if surviving_rgs.is_empty() {
                return Ok(Vec::new());
            }
            return if !has_filters {
                self.scan_rgs_unfiltered_batched(
                    surviving_rgs,
                    &proj_indices,
                    &proj_schema,
                    &map_proj_by_col,
                    &projected_structs,
                    req.read_threads,
                )
            } else {
                self.scan_rgs_filtered_batched(
                    surviving_rgs,
                    &proj_indices,
                    &proj_schema,
                    &map_proj_by_col,
                    &projected_structs,
                    time_col_idx,
                    &req.time_range,
                    &resolved_lookups,
                    &resolved_preds,
                    &resolved_filter_exprs,
                    &resolved_subs,
                    &mut dict_sub_bitmaps,
                    req.read_threads,
                )
            };
        }

        let mut out_batches = Vec::new();
        let mut emitted_rows = 0usize;

        for rg_idx in rg_order {
            if let Some(lim) = effective_limit
                && emitted_rows >= lim
            {
                break;
            }

            if !lookup_hashes.is_empty() && !self.rg_blooms_may_match(rg_idx, &lookup_hashes) {
                continue;
            }

            let rg = &self.meta.rg_dir[rg_idx];
            let mb_count = self.meta.rg_blocks(0, rg_idx).len();
            if mb_count == 0 {
                continue;
            }

            // Metadata pruning across mini-blocks of RG `rg_idx`.
            let mut surviving_mbs = self.prune_rg_mini_blocks(
                rg_idx,
                mb_count,
                time_col_idx,
                &req.time_range,
                &resolved_lookups,
                &resolved_preds,
                &resolved_filter_exprs,
                &resolved_subs,
                &dict_sub_bitmaps,
            )?;
            if surviving_mbs.is_empty() {
                continue;
            }
            let allow_pre_wave1_pack_open = resolved_preds.is_empty()
                && resolved_filter_exprs.is_empty()
                && time_col_idx.is_none()
                && resolved_lookups.is_empty();
            if self.rg_pruned_by_external_packs(
                rg_idx,
                &surviving_mbs,
                &resolved_subs,
                allow_pre_wave1_pack_open,
            )? {
                continue;
            }

            if desc_limit {
                surviving_mbs.reverse();
            }
            if let Some(lim) = effective_limit
                && !has_filters
            {
                let remaining = lim.saturating_sub(emitted_rows);
                let mut covered = 0usize;
                let mut keep_cnt = 0usize;
                let blks0 = self.meta.rg_blocks(0, rg_idx);
                for &mb in &surviving_mbs {
                    keep_cnt += 1;
                    covered += blks0[mb].row_count as usize;
                    if covered >= remaining {
                        break;
                    }
                }
                surviving_mbs.truncate(keep_cnt);
            }

            let rg_limit_remaining = effective_limit.map(|lim| lim.saturating_sub(emitted_rows));
            let rg_batches = match mode {
                CoalesceMode::Point => self.scan_rg_point(
                    rg_idx,
                    &surviving_mbs,
                    &proj_indices,
                    &proj_schema,
                    &map_proj_by_col,
                    &projected_structs,
                    time_col_idx,
                    &req.time_range,
                    &resolved_lookups,
                    &resolved_preds,
                    &resolved_filter_exprs,
                    &resolved_subs,
                    &mut dict_sub_bitmaps,
                    rg_limit_remaining,
                    desc_limit,
                    req.read_threads,
                )?,
                CoalesceMode::Scan | CoalesceMode::Auto => self.scan_rg_late_mat(
                    rg_idx,
                    rg,
                    &surviving_mbs,
                    &proj_indices,
                    &proj_schema,
                    &map_proj_by_col,
                    &projected_structs,
                    time_col_idx,
                    &req.time_range,
                    &resolved_lookups,
                    &resolved_preds,
                    &resolved_filter_exprs,
                    &resolved_subs,
                    &mut dict_sub_bitmaps,
                    rg_limit_remaining,
                    desc_limit,
                    req.read_threads,
                )?,
            };

            for batch in rg_batches {
                if batch.is_empty() {
                    continue;
                }
                if let Some(lim) = effective_limit {
                    let remaining = lim.saturating_sub(emitted_rows);
                    if remaining == 0 {
                        break;
                    }
                    if batch.num_rows() > remaining {
                        let truncated = if desc_limit {
                            truncate_batch_selection_tail(&batch, remaining)?
                        } else {
                            truncate_batch_selection(&batch, remaining)?
                        };
                        emitted_rows += truncated.num_rows();
                        out_batches.push(truncated);
                        break;
                    }
                }
                emitted_rows += batch.num_rows();
                out_batches.push(batch);
            }
        }

        Ok(out_batches)
    }

    /// Materializes the requested global `row_indices` (0-based across the file) with optional
    /// column projection, using coalesced range reads and sparse decoding per touched mini-block.
    ///
    /// Out-of-bounds indices (`>= row_count`) are ignored; valid indices are deduplicated and
    /// returned in ascending file order, coalesced into compact [`DecodedBatch`]es bounded by both
    /// `<= 65_536` rows and `<= 64 MiB` estimated bytes per batch (or one 0-column [`DecodedBatch`]
    /// when `projection` is `Some(&[])`).
    pub fn take_rows(
        &self,
        row_indices: &[u64],
        projection: Option<&[usize]>,
        read_threads: usize,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        self.take_rows_with_limits(row_indices, projection, read_threads, None, None)
    }

    /// Cooperative-cancel & memory-reservation-aware variant of [`Self::take_rows`].
    ///
    /// Checks `cancel` before I/O waves, per RG, and per payload sub-wave (`Err(FormatError::Cancelled)`).
    /// Enforces exact `MemoryBudget` accounting: on `Ok(batches)`,
    /// `res.size() == before + sum(b.memory_bytes())`; on any `Err(_)`, `res.size() == before`.
    pub fn take_rows_with_limits(
        &self,
        row_indices: &[u64],
        projection: Option<&[usize]>,
        read_threads: usize,
        cancel: Option<&Arc<dyn CancelFlag>>,
        res: Option<&mut dyn MemoryBudget>,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        self.take_rows_with_limits_and_map_proj(
            row_indices,
            projection,
            &Arc::new(HashMap::new()),
            &HashMap::new(),
            read_threads,
            cancel,
            res,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn take_rows_with_limits_and_map_proj<'b>(
        &self,
        row_indices: &[u64],
        projection: Option<&[usize]>,
        map_proj_by_col: &Arc<HashMap<usize, MapReadMode>>,
        field_paths: &HashMap<String, Vec<String>>,
        read_threads: usize,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut res: Option<&mut (dyn MemoryBudget + 'b)>,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        let _exec_guard = enter_executor_scope(self.executor.as_ref());
        let res_before = res.as_ref().map(|r| r.size());
        let outcome = self.take_rows_inner(
            row_indices,
            projection,
            map_proj_by_col,
            field_paths,
            read_threads,
            cancel,
            res.as_deref_mut(),
            res_before,
        );
        if outcome.is_err()
            && let (Some(r), Some(before)) = (res, res_before)
            && r.size() > before
        {
            r.shrink(r.size() - before);
        }
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn take_rows_inner<'b>(
        &self,
        row_indices: &[u64],
        projection: Option<&[usize]>,
        empty_map_proj: &Arc<HashMap<usize, MapReadMode>>,
        field_paths: &HashMap<String, Vec<String>>,
        read_threads: usize,
        cancel: Option<&Arc<dyn CancelFlag>>,
        mut res: Option<&mut (dyn MemoryBudget + 'b)>,
        res_before: Option<usize>,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        let schema = &self.meta.schema_meta.schema;
        let num_logical = schema.len();

        let proj_indices: Vec<usize> = match projection {
            Some(v) => {
                for &idx in v {
                    if idx >= num_logical {
                        return Err(FormatError::SchemaMismatch {
                            reason: "projection column index out of bounds",
                        });
                    }
                }
                v.to_vec()
            }
            None => (0..num_logical).collect(),
        };
        let (proj_schema, projected_structs) = self
            .meta
            .resolve_field_paths_and_proj_schema(&proj_indices, field_paths)?;
        let proj_schema = Arc::new(proj_schema);
        let projected_structs = Arc::new(projected_structs);

        let total_rows = self.meta.postscript.row_count;
        if row_indices.is_empty()
            || total_rows == 0
            || self.meta.col_dir.is_empty()
            || self.meta.rg_dir.is_empty()
        {
            return Ok(Vec::new());
        }

        let mut sorted_rows: Vec<u64> = row_indices
            .iter()
            .copied()
            .filter(|&r| r < total_rows)
            .collect();
        if sorted_rows.is_empty() {
            return Ok(Vec::new());
        }
        sorted_rows.sort_unstable();
        sorted_rows.dedup();

        // Map each sorted global row index -> (rg_idx, mb_idx, local_row) via binary search.
        let mut touched_rgs: Vec<(usize, Vec<TouchedMbRows>)> = Vec::new();
        for row_idx in sorted_rows {
            let rg_idx = self
                .meta
                .rg_dir
                .partition_point(|rg| u64::from(rg.first_row) <= row_idx)
                .saturating_sub(1);
            let mb_blks = self.meta.rg_blocks(0, rg_idx);
            let mb_idx = mb_blks
                .partition_point(|b| u64::from(b.first_row) <= row_idx)
                .saturating_sub(1);
            let mb_blk = mb_blks.get(mb_idx).ok_or(FormatError::Corrupt {
                reason: "mini-block index out of bounds during take_rows",
            })?;
            let local_row = row_idx
                .checked_sub(u64::from(mb_blk.first_row))
                .and_then(|v| usize::try_from(v).ok())
                .ok_or(FormatError::Corrupt {
                    reason: "row index precedes mini-block first_row",
                })?;
            if local_row >= mb_blk.row_count as usize {
                return Err(FormatError::Corrupt {
                    reason: "row index exceeds mini-block row_count",
                });
            }

            let mb_list = if touched_rgs.last().is_some_and(|(r, _)| *r == rg_idx) {
                &mut touched_rgs
                    .last_mut()
                    .ok_or(FormatError::Corrupt {
                        reason: "missing touched row group entry",
                    })?
                    .1
            } else {
                touched_rgs.push((rg_idx, Vec::new()));
                &mut touched_rgs
                    .last_mut()
                    .ok_or(FormatError::Corrupt {
                        reason: "missing touched row group entry",
                    })?
                    .1
            };
            let local_indices = if mb_list.last().is_some_and(|(m, _)| *m == mb_idx) {
                &mut mb_list
                    .last_mut()
                    .ok_or(FormatError::Corrupt {
                        reason: "missing touched mini-block entry",
                    })?
                    .1
            } else {
                mb_list.push((mb_idx, Vec::new()));
                &mut mb_list
                    .last_mut()
                    .ok_or(FormatError::Corrupt {
                        reason: "missing touched mini-block entry",
                    })?
                    .1
            };
            local_indices.push(local_row);
        }

        struct TouchedRgPlan {
            rg_idx: usize,
            mb_rows: Vec<(usize, Vec<usize>)>,
            plan: Arc<RgIoPlan>,
            ranges: Vec<(u64, u64)>,
            rg_bytes: u64,
            need_l0_payload: bool,
            dict_cols: Vec<usize>,
        }

        let mut touched_with_plans: Vec<TouchedRgPlan> = Vec::with_capacity(touched_rgs.len());
        for (rg_idx, mb_rows) in touched_rgs {
            let surviving_mbs: Vec<usize> = mb_rows.iter().map(|(mb, _)| *mb).collect();
            let plan = Arc::new(self.build_rg_io_plan(
                rg_idx,
                &surviving_mbs,
                &proj_indices,
                &projected_structs,
                empty_map_proj,
                None,
                &TimeRange::unbounded(),
                &[],
                &[],
                &[],
                &[],
            ));
            let mut dict_cols = Vec::new();
            for &pidx in plan.all_phys_cols() {
                if (self.meta.col_dir[pidx].col_flags & COL_FLAG_HAS_FILE_DICT) != 0 {
                    let blks = self.meta.rg_blocks(pidx, rg_idx);
                    if surviving_mbs
                        .iter()
                        .any(|&mb| blks[mb].encoding == Encoding::Dict)
                    {
                        dict_cols.push(pidx);
                    }
                }
            }

            let rg = &self.meta.rg_dir[rg_idx];
            let mut ranges = Vec::new();
            let mut rg_bytes = 0u64;
            let mut need_l0_payload = false;
            for &mb_idx in &surviving_mbs {
                for &pidx in plan.all_phys_cols() {
                    let blk = &self.meta.rg_blocks(pidx, rg_idx)[mb_idx];
                    if blk.stored_len > 0 {
                        let total = (BLOCK_FRAME_HEADER_LEN as u64)
                            .checked_add(u64::from(blk.stored_len))
                            .ok_or(FormatError::BoundsExceeded {
                                reason: "take_rows block length overflow",
                            })?;
                        let end =
                            blk.offset
                                .checked_add(total)
                                .ok_or(FormatError::BoundsExceeded {
                                    reason: "take_rows block end overflow",
                                })?;
                        ranges.push((blk.offset, end));
                        rg_bytes = rg_bytes.saturating_add(total);
                    }
                    if self.meta.col_dir[pidx].locality_group == LocalityGroup::ExternalPayload
                        && rg.l0_payload_len > 0
                    {
                        need_l0_payload = true;
                    }
                }
            }
            let _ = rg
                .l0_payload_offset
                .checked_add(u64::from(rg.l0_payload_len))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "take_rows L0 payload end overflow",
                })?;

            touched_with_plans.push(TouchedRgPlan {
                rg_idx,
                mb_rows,
                plan,
                ranges,
                rg_bytes,
                need_l0_payload,
                dict_cols,
            });
        }

        let proj_payload_cols = self
            .meta
            .collect_proj_payload_cols(&proj_indices, &projected_structs);
        let has_payload_proj = !proj_payload_cols.is_empty();

        // Partition touched RGs into <= 64 MiB `.cetra` I/O waves.
        let mut io_waves: Vec<Vec<TouchedRgPlan>> = Vec::new();
        let mut cur_wave: Vec<TouchedRgPlan> = Vec::new();
        let mut cur_wave_bytes = 0u64;
        for item in touched_with_plans {
            if !cur_wave.is_empty()
                && cur_wave_bytes.saturating_add(item.rg_bytes) > IO_WAVE_MAX_BYTES
            {
                io_waves.push(std::mem::take(&mut cur_wave));
                cur_wave_bytes = 0;
            }
            cur_wave_bytes = cur_wave_bytes.saturating_add(item.rg_bytes);
            cur_wave.push(item);
        }
        if !cur_wave.is_empty() {
            io_waves.push(cur_wave);
        }

        fn reserve_batches<B: MemoryBudget + ?Sized>(
            batches: &[DecodedBatch],
            res: Option<&mut B>,
        ) -> Result<(), FormatError> {
            if let Some(r) = res {
                let bytes: usize = batches
                    .iter()
                    .map(DecodedBatch::memory_bytes)
                    .fold(0usize, usize::saturating_add);
                if bytes > 0 {
                    r.try_grow(bytes).map_err(|_| FormatError::MemoryExceeded)?;
                }
            }
            Ok(())
        }

        let mut out_batches = Vec::new();
        for wave in io_waves {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            let total_ranges: usize = wave.iter().map(|w| w.ranges.len()).sum();
            let mut wave_ranges = Vec::with_capacity(total_ranges);
            let mut wave_dict_cols = Vec::new();
            for item in &wave {
                wave_ranges.extend_from_slice(&item.ranges);
                wave_dict_cols.extend_from_slice(&item.dict_cols);
            }

            // Fetch ALL missing lazy dicts + ALL touched mini-blocks across
            // all RGs in this wave in ONE `reader.read_ranges(...)` call (overlapping `.ctpk`
            // open-only prefetch on remote readers when a non-ConstNull ExternalPayload is projected).
            let eligible_for_pack_prefetch = has_payload_proj
                && wave.iter().any(|item| {
                    proj_payload_cols.iter().any(|&cidx| {
                        let blks = self.meta.rg_blocks(cidx, item.rg_idx);
                        item.mb_rows
                            .iter()
                            .any(|(mb_idx, _)| blks[*mb_idx].encoding != Encoding::ConstNull)
                    })
                });
            let block_cache = Arc::new(self.fetch_blocks_and_lazy_maybe_prefetch_packs(
                &wave_ranges,
                &[],
                &[],
                &wave_dict_cols,
                eligible_for_pack_prefetch,
            )?);
            let block_reader = BlockCacheReader::Map {
                primary: Arc::clone(&block_cache),
                fallback: None,
                missing_reason: "missing take_rows fetched block",
                overflow_reason: "take_rows block key overflow",
            };

            if !has_payload_proj {
                let empty_chunks = ResolvedChunks::empty();
                for item in wave {
                    if cancel.is_some_and(|c| c.is_cancelled()) {
                        return Err(FormatError::Cancelled);
                    }
                    let take_mbs = item
                        .mb_rows
                        .into_iter()
                        .map(|(mb_idx, local_indices)| {
                            (mb_idx, local_indices, None, HashMap::new())
                        })
                        .collect();
                    let mut rg_batches = self.materialize_take_mbs(
                        item.rg_idx,
                        take_mbs,
                        &item.plan,
                        &proj_indices,
                        &proj_schema,
                        empty_map_proj,
                        &projected_structs,
                        &empty_chunks,
                        &block_reader,
                        read_threads,
                    )?;
                    reserve_batches(&rg_batches, res.as_deref_mut())?;
                    out_batches.append(&mut rg_batches);
                }
                continue;
            }

            // Stage all touched RGs and decode PayloadRefs (0 I/O: all blocks are already in `block_cache`).
            struct StagedTakeRg {
                rg_idx: usize,
                mb_rows: Vec<(usize, Vec<usize>)>,
                plan: Arc<RgIoPlan>,
                need_l0_payload: bool,
                active_mbs: Vec<ActiveMiniBlock>,
            }

            let mut stage: Vec<StagedTakeRg> = Vec::with_capacity(wave.len());
            for item in wave {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                let mut active_mbs: Vec<ActiveMiniBlock> = Vec::with_capacity(item.mb_rows.len());
                for (mb_idx, local_indices) in &item.mb_rows {
                    let mb_row_count =
                        self.meta.rg_blocks(0, item.rg_idx)[*mb_idx].row_count as usize;
                    let mask = mask_from_indices(mb_row_count, local_indices);
                    active_mbs.push((*mb_idx, mask, HashMap::new()));
                }
                self.ensure_rg_payload_refs_decoded(
                    item.rg_idx,
                    &mut active_mbs,
                    &proj_payload_cols,
                    &block_reader,
                    read_threads,
                )?;
                stage.push(StagedTakeRg {
                    rg_idx: item.rg_idx,
                    mb_rows: item.mb_rows,
                    plan: item.plan,
                    need_l0_payload: item.need_l0_payload,
                    active_mbs,
                });
            }

            struct PreparedTakeRg {
                rg_idx: usize,
                mb_rows: Vec<(usize, Vec<usize>)>,
                plan: Arc<RgIoPlan>,
                l0_dir: Option<Arc<L0PayloadDir>>,
                active_mbs: Vec<ActiveMiniBlock>,
                ext_by_pack: BTreeMap<u16, BTreeSet<u32>>,
                l0_cids: BTreeSet<u32>,
                l0_chunk_bytes: usize,
                l0_frame_bytes: usize,
                max_mb_col_decoded_bytes: usize,
            }

            let mut prepared: Vec<PreparedTakeRg> = Vec::with_capacity(stage.len());
            let mut merged_ext_by_pack: BTreeMap<u16, BTreeSet<u32>> = BTreeMap::new();
            let mut total_l0_chunk_bytes = 0usize;
            let mut total_l0_frame_bytes = 0usize;
            let mut max_wave_col_decoded_bytes = 0usize;
            for item in stage {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                let rg = &self.meta.rg_dir[item.rg_idx];
                let (ext_by_pack, l0_cids) = self.collect_chunk_refs_for_mbs(
                    item.rg_idx,
                    &item.active_mbs,
                    &proj_payload_cols,
                    &block_reader,
                )?;
                for (&pidx, cids) in &ext_by_pack {
                    merged_ext_by_pack.entry(pidx).or_default().extend(cids);
                }
                let l0_dir = if item.need_l0_payload && !l0_cids.is_empty() {
                    Some(self.load_l0_dir(item.rg_idx)?)
                } else {
                    None
                };
                let l0_src = l0_dir.as_deref().map(|dir| L0PayloadSource::DirOnly {
                    dir,
                    rg_idx: item.rg_idx,
                    l0_offset: rg.l0_payload_offset,
                });
                let (l0_chunk_bytes, l0_frame_bytes) = if l0_cids.is_empty() {
                    (0, 0)
                } else {
                    let l0 = l0_src.ok_or(FormatError::Corrupt {
                        reason: "missing L0 local payload region",
                    })?;
                    l0.measure_chunks_bytes(&l0_cids)?
                };
                let max_mb_col_decoded_bytes = self.max_mb_col_decoded_bytes(
                    item.rg_idx,
                    &item.active_mbs,
                    &proj_payload_cols,
                    l0_src,
                    &block_reader,
                )?;
                total_l0_chunk_bytes = total_l0_chunk_bytes.saturating_add(l0_chunk_bytes);
                total_l0_frame_bytes = total_l0_frame_bytes.saturating_add(l0_frame_bytes);
                max_wave_col_decoded_bytes =
                    max_wave_col_decoded_bytes.max(max_mb_col_decoded_bytes);
                prepared.push(PreparedTakeRg {
                    rg_idx: item.rg_idx,
                    mb_rows: item.mb_rows,
                    plan: item.plan,
                    l0_dir,
                    active_mbs: item.active_mbs,
                    ext_by_pack,
                    l0_cids,
                    l0_chunk_bytes,
                    l0_frame_bytes,
                    max_mb_col_decoded_bytes,
                });
            }

            let materialize_prepared_rg = |prep: PreparedTakeRg,
                                           ext_chunks: &mut ResolvedChunks,
                                           ext_chunk_bytes: usize,
                                           ext_frame_bytes: usize|
             -> Result<Vec<DecodedBatch>, FormatError> {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(FormatError::Cancelled);
                }
                ext_chunks.clear_l0();
                let take_mbs = prep
                    .mb_rows
                    .into_iter()
                    .zip(prep.active_mbs)
                    .map(|((mb_idx, local_indices), (_, mask, p1))| {
                        (mb_idx, local_indices, Some(mask), p1)
                    })
                    .collect();
                if !prep.l0_cids.is_empty() {
                    let l0 = prep.l0_dir.as_deref().ok_or(FormatError::Corrupt {
                        reason: "missing L0 local payload region",
                    })?;
                    let rg = &self.meta.rg_dir[prep.rg_idx];
                    let l0_vec: Vec<u32> = prep.l0_cids.into_iter().collect();
                    let mut combined_chunk_bytes = ext_chunk_bytes;
                    let mut combined_frame_bytes = ext_frame_bytes;
                    l0.check_chunks_budget(
                        &l0_vec,
                        &mut combined_chunk_bytes,
                        &mut combined_frame_bytes,
                    )?;
                    let l0_entries = l0.read_chunks_from_reader(
                        self.reader.as_ref(),
                        &self.caches,
                        prep.rg_idx,
                        rg.l0_payload_offset,
                        self.retained_tail_start,
                        &l0_vec,
                        !self.staged_exact_reads,
                    )?;
                    ext_chunks.set_l0(l0_entries);
                }
                let res_batches = self.materialize_take_mbs(
                    prep.rg_idx,
                    take_mbs,
                    &prep.plan,
                    &proj_indices,
                    &proj_schema,
                    empty_map_proj,
                    &projected_structs,
                    ext_chunks,
                    &block_reader,
                    read_threads,
                );
                ext_chunks.clear_l0();
                res_batches
            };

            // Fast path: all external `.ctpk` + L0 local chunks across every RG in this wave fit
            // in <= 128 MiB -> resolve ALL external packs in ONE coalesced wave per pack!
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FormatError::Cancelled);
            }
            let (total_ext_chunk_bytes, total_ext_frame_bytes) =
                self.measure_external_pack_bytes(&merged_ext_by_pack)?;
            let total_chunk_bytes = total_ext_chunk_bytes.saturating_add(total_l0_chunk_bytes);
            let total_frame_bytes = total_ext_frame_bytes.saturating_add(total_l0_frame_bytes);
            if total_chunk_bytes <= PHASE2_PAYLOAD_WAVE_TARGET_BYTES
                && total_frame_bytes <= PHASE2_PAYLOAD_WAVE_TARGET_BYTES
                && max_wave_col_decoded_bytes <= PHASE2_PAYLOAD_WAVE_TARGET_BYTES
            {
                let threads = read_threads.clamp(1, MAX_PARALLEL_THREADS);
                if threads > 1
                    && !in_parallel_scope()
                    && prepared.len() == 1
                    && prepared[0].l0_cids.is_empty()
                    && !merged_ext_by_pack.is_empty()
                    && !proj_indices.is_empty()
                    && empty_map_proj.is_empty()
                {
                    let prep = prepared.pop().ok_or(FormatError::Corrupt {
                        reason: "missing single prepared take RG",
                    })?;
                    let mut rg_batches = self.resolve_and_materialize_take_rg_fused(
                        prep.rg_idx,
                        prep.mb_rows,
                        prep.active_mbs,
                        &prep.plan,
                        &proj_indices,
                        &proj_schema,
                        empty_map_proj,
                        &projected_structs,
                        merged_ext_by_pack,
                        &block_reader,
                        threads,
                    )?;
                    reserve_batches(&rg_batches, res.as_deref_mut())?;
                    out_batches.append(&mut rg_batches);
                } else {
                    let mut wave_ext_chunks = self.resolve_external_pack_chunks(
                        merged_ext_by_pack,
                        read_threads,
                        PackCoalesceMode::Point,
                    )?;
                    for prep in prepared {
                        let mut rg_batches = materialize_prepared_rg(
                            prep,
                            &mut wave_ext_chunks,
                            total_ext_chunk_bytes,
                            total_ext_frame_bytes,
                        )?;
                        reserve_batches(&rg_batches, res.as_deref_mut())?;
                        out_batches.append(&mut rg_batches);
                    }
                }
            } else {
                // Wave-bounded fallback (> 128 MiB of external and/or L0 blobs): partition RGs
                // into <= 128 MiB payload sub-waves, splitting any > 128 MiB single RG via
                // `split_payload_waves_multi`.
                let empty_pre = HashMap::new();
                let mut sub_rgs: Vec<PreparedTakeRg> = Vec::new();
                let mut sub_ext: BTreeMap<u16, BTreeSet<u32>> = BTreeMap::new();
                let mut sub_l0_c = 0usize;
                let mut sub_l0_f = 0usize;

                let flush_sub_rgs = |rgs: &mut Vec<PreparedTakeRg>,
                                     ext: &mut BTreeMap<u16, BTreeSet<u32>>,
                                     l0_c: &mut usize,
                                     l0_f: &mut usize,
                                     out: &mut Vec<DecodedBatch>,
                                     mut res: Option<&mut (dyn MemoryBudget + 'b)>|
                 -> Result<(), FormatError> {
                    if rgs.is_empty() {
                        return Ok(());
                    }
                    if cancel.is_some_and(|c| c.is_cancelled()) {
                        return Err(FormatError::Cancelled);
                    }
                    let taken_ext = std::mem::take(ext);
                    let (ext_c, ext_f) = self.measure_external_pack_bytes(&taken_ext)?;
                    let mut ext_chunks = self.resolve_external_pack_chunks(
                        taken_ext,
                        read_threads,
                        PackCoalesceMode::Point,
                    )?;
                    *l0_c = 0;
                    *l0_f = 0;
                    for prep in rgs.drain(..) {
                        let mut rg_batches =
                            materialize_prepared_rg(prep, &mut ext_chunks, ext_c, ext_f)?;
                        reserve_batches(&rg_batches, res.as_deref_mut())?;
                        out.append(&mut rg_batches);
                    }
                    Ok(())
                };

                for prep in prepared {
                    if cancel.is_some_and(|c| c.is_cancelled()) {
                        return Err(FormatError::Cancelled);
                    }
                    let (rg_ext_c, rg_ext_f) =
                        self.measure_external_pack_bytes(&prep.ext_by_pack)?;
                    let rg_total_c = rg_ext_c.saturating_add(prep.l0_chunk_bytes);
                    let rg_total_f = rg_ext_f.saturating_add(prep.l0_frame_bytes);
                    if rg_total_c > PHASE2_PAYLOAD_WAVE_TARGET_BYTES
                        || rg_total_f > PHASE2_PAYLOAD_WAVE_TARGET_BYTES
                        || prep.max_mb_col_decoded_bytes > PHASE2_PAYLOAD_WAVE_TARGET_BYTES
                    {
                        flush_sub_rgs(
                            &mut sub_rgs,
                            &mut sub_ext,
                            &mut sub_l0_c,
                            &mut sub_l0_f,
                            &mut out_batches,
                            res.as_deref_mut(),
                        )?;
                        let rg = &self.meta.rg_dir[prep.rg_idx];
                        let l0_src = prep.l0_dir.as_deref().map(|dir| L0PayloadSource::DirOnly {
                            dir,
                            rg_idx: prep.rg_idx,
                            l0_offset: rg.l0_payload_offset,
                        });
                        let pwaves = self.split_payload_waves_multi(
                            prep.rg_idx,
                            &prep.active_mbs,
                            &proj_payload_cols,
                            l0_src,
                            &block_reader,
                        )?;
                        let mut slots: Vec<Option<ActiveMiniBlock>> =
                            prep.active_mbs.into_iter().map(Some).collect();
                        let mut last_wave = vec![0usize; slots.len()];
                        for (wi, pw) in pwaves.iter().enumerate() {
                            for &(pos, _) in pw {
                                last_wave[pos] = wi;
                            }
                        }
                        for (wi, pw) in pwaves.into_iter().enumerate() {
                            if cancel.is_some_and(|c| c.is_cancelled()) {
                                return Err(FormatError::Cancelled);
                            }
                            let mut wave_mbs = Vec::with_capacity(pw.len());
                            for (pos, sub_mask) in pw {
                                if last_wave[pos] == wi {
                                    if let Some((mb_idx, _, p1)) = slots[pos].take() {
                                        wave_mbs.push((mb_idx, sub_mask, p1));
                                    }
                                } else if let Some((mb_idx, _, p1)) = slots[pos].as_ref() {
                                    wave_mbs.push((
                                        *mb_idx,
                                        sub_mask,
                                        clone_decoded_p1_for_wave(p1),
                                    ));
                                }
                            }
                            let chunks = self.resolve_rg_payload_chunks(
                                prep.rg_idx,
                                &mut wave_mbs,
                                &proj_payload_cols,
                                l0_src,
                                &empty_pre,
                                &block_reader,
                                read_threads,
                                PackCoalesceMode::Point,
                            )?;
                            let take_mbs = wave_mbs
                                .into_iter()
                                .map(|(mb_idx, sub_mask, p1)| {
                                    let idxs: Vec<usize> = sub_mask.iter_ones().collect();
                                    (mb_idx, idxs, Some(sub_mask), p1)
                                })
                                .collect();
                            let mut rg_batches = self.materialize_take_mbs(
                                prep.rg_idx,
                                take_mbs,
                                &prep.plan,
                                &proj_indices,
                                &proj_schema,
                                empty_map_proj,
                                &projected_structs,
                                &chunks,
                                &block_reader,
                                read_threads,
                            )?;
                            reserve_batches(&rg_batches, res.as_deref_mut())?;
                            out_batches.append(&mut rg_batches);
                        }
                        continue;
                    }

                    if !sub_rgs.is_empty() {
                        let mut trial = sub_ext.clone();
                        for (&pidx, cids) in &prep.ext_by_pack {
                            trial.entry(pidx).or_default().extend(cids);
                        }
                        let (tc, tf) = self.measure_external_pack_bytes(&trial)?;
                        let trial_c = tc
                            .saturating_add(sub_l0_c)
                            .saturating_add(prep.l0_chunk_bytes);
                        let trial_f = tf
                            .saturating_add(sub_l0_f)
                            .saturating_add(prep.l0_frame_bytes);
                        if trial_c > PHASE2_PAYLOAD_WAVE_TARGET_BYTES
                            || trial_f > PHASE2_PAYLOAD_WAVE_TARGET_BYTES
                        {
                            flush_sub_rgs(
                                &mut sub_rgs,
                                &mut sub_ext,
                                &mut sub_l0_c,
                                &mut sub_l0_f,
                                &mut out_batches,
                                res.as_deref_mut(),
                            )?;
                        }
                    }
                    for (&pidx, cids) in &prep.ext_by_pack {
                        sub_ext.entry(pidx).or_default().extend(cids);
                    }
                    sub_l0_c = sub_l0_c.saturating_add(prep.l0_chunk_bytes);
                    sub_l0_f = sub_l0_f.saturating_add(prep.l0_frame_bytes);
                    sub_rgs.push(prep);
                }
                flush_sub_rgs(
                    &mut sub_rgs,
                    &mut sub_ext,
                    &mut sub_l0_c,
                    &mut sub_l0_f,
                    &mut out_batches,
                    res.as_deref_mut(),
                )?;
            }
        }

        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }

        if out_batches.len() > 1 {
            if proj_indices.is_empty() {
                let total_rows: usize = out_batches.iter().map(DecodedBatch::num_rows).sum();
                out_batches = vec![DecodedBatch::try_new(
                    Arc::clone(&proj_schema),
                    Vec::new(),
                    total_rows,
                    Selection::All,
                )?];
            } else {
                out_batches = coalesce_take_batches(&proj_schema, out_batches)?;
            }
        }

        // Reconcile `Reservation` to exact final `sum(b.memory_bytes())`.
        if let (Some(r), Some(before)) = (res, res_before) {
            let final_bytes: usize = out_batches
                .iter()
                .map(DecodedBatch::memory_bytes)
                .fold(0usize, usize::saturating_add);
            let reserved = r.size().saturating_sub(before);
            if final_bytes > reserved {
                r.try_grow(final_bytes - reserved)
                    .map_err(|_| FormatError::MemoryExceeded)?;
            } else if reserved > final_bytes {
                r.shrink(reserved - final_bytes);
            }
        }

        Ok(out_batches)
    }

    pub(crate) fn build_dict_sub_bitmaps(
        &self,
        resolved_subs: &[Vec<ResolvedSubTarget>],
    ) -> Vec<Vec<Option<Bitmap>>> {
        if resolved_subs.is_empty() {
            return Vec::new();
        }
        let caches = self.caches.lock().unwrap_or_else(|p| p.into_inner());
        resolved_subs
            .iter()
            .map(|clause| {
                clause
                    .iter()
                    .map(|t| {
                        if t.query.needle.is_empty() {
                            return None;
                        }
                        let dict = caches.dicts.get(&t.phys_col)?;
                        let mut matcher =
                            NeedleMatcher::new(&t.query.needle, t.query.case_insensitive);
                        let mut bm = Bitmap::new_zeroed(dict.len());
                        if let Some((offs, bytes)) = dict.values().data().as_utf8_raw_parts() {
                            for i in 0..dict.len() {
                                if let Some(b) = crate::codec::utf8_bytes_at(offs, bytes, i)
                                    && matcher.matches(b)
                                {
                                    let _ = bm.set(i, true);
                                }
                            }
                        }
                        Some(bm)
                    })
                    .collect()
            })
            .collect()
    }

    pub(crate) fn refresh_dict_sub_bitmaps(
        &self,
        resolved_subs: &[Vec<ResolvedSubTarget>],
        dict_sub_bitmaps: &mut Vec<Vec<Option<Bitmap>>>,
    ) {
        if resolved_subs.is_empty() {
            return;
        }
        let needs_refresh = resolved_subs.iter().enumerate().any(|(ci, clause)| {
            clause.iter().enumerate().any(|(di, t)| {
                !t.query.needle.is_empty()
                    && (self.meta.col_dir[t.phys_col].col_flags & COL_FLAG_HAS_FILE_DICT) != 0
                    && dict_sub_bitmaps
                        .get(ci)
                        .and_then(|v| v.get(di))
                        .is_none_or(Option::is_none)
            })
        });
        if needs_refresh {
            *dict_sub_bitmaps = self.build_dict_sub_bitmaps(resolved_subs);
        }
    }

    pub(crate) fn rg_blooms_may_match(
        &self,
        rg_idx: usize,
        lookup_hashes: &[(usize, Vec<u64>)],
    ) -> bool {
        let guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());
        for (cidx, hashes) in lookup_hashes {
            if let Some(bloom) = guard.blooms.get(cidx)
                && !bloom.rg_may_contain_any_hash(rg_idx, hashes)
            {
                return false;
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_rgs_unfiltered_batched(
        &self,
        surviving_rgs: Vec<(usize, Vec<usize>)>,
        proj_indices: &[usize],
        proj_schema: &Arc<FormatSchema>,
        map_proj_by_col: &Arc<HashMap<usize, MapReadMode>>,
        projected_structs: &Arc<HashMap<usize, ProjectedStructNode>>,
        read_threads: usize,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        struct UnfilteredRgPlan {
            rg_idx: usize,
            surviving_mbs: Vec<usize>,
            plan: Arc<RgIoPlan>,
            ranges: Vec<(u64, u64)>,
            rg_bytes: u64,
            l0_needed: bool,
            l0_end: u64,
            dict_cols: Vec<usize>,
        }

        let proj_payload_cols = self
            .meta
            .collect_proj_payload_cols(proj_indices, projected_structs);
        let has_payload_proj = !proj_payload_cols.is_empty();

        let mut planned = Vec::with_capacity(surviving_rgs.len());
        for (rg_idx, surviving_mbs) in surviving_rgs {
            let rg = &self.meta.rg_dir[rg_idx];
            let plan = Arc::new(self.build_rg_io_plan(
                rg_idx,
                &surviving_mbs,
                proj_indices,
                projected_structs,
                map_proj_by_col,
                None,
                &TimeRange::unbounded(),
                &[],
                &[],
                &[],
                &[],
            ));
            let mut ranges = Vec::new();
            let mut rg_bytes = 0u64;
            for &mb_idx in &surviving_mbs {
                for &pidx in plan.all_phys_cols() {
                    if plan.phase2_skip_subcols.contains(&(mb_idx, pidx)) {
                        continue;
                    }
                    if self
                        .meta
                        .schema_meta
                        .schema
                        .fields()
                        .get(pidx)
                        .is_some_and(|f| f.data_type.is_map_utf8())
                        && plan.phase2_map_fast_path.contains(&(mb_idx, pidx))
                    {
                        continue;
                    }
                    let blk = &self.meta.rg_blocks(pidx, rg_idx)[mb_idx];
                    if blk.stored_len > 0 {
                        let total = (BLOCK_FRAME_HEADER_LEN as u64)
                            .checked_add(u64::from(blk.stored_len))
                            .ok_or(FormatError::BoundsExceeded {
                                reason: "Scan block length overflow",
                            })?;
                        let end =
                            blk.offset
                                .checked_add(total)
                                .ok_or(FormatError::BoundsExceeded {
                                    reason: "Scan block end overflow",
                                })?;
                        ranges.push((blk.offset, end));
                        rg_bytes = rg_bytes.saturating_add(total);
                    }
                }
            }
            let l0_needed = has_payload_proj && rg.l0_payload_len > 0;
            let l0_end = rg
                .l0_payload_offset
                .checked_add(u64::from(rg.l0_payload_len))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "Scan L0 payload end overflow",
                })?;
            if l0_needed {
                ranges.push((rg.l0_payload_offset, l0_end));
                rg_bytes = rg_bytes.saturating_add(u64::from(rg.l0_payload_len));
            }
            let dict_cols: Vec<usize> = plan
                .all_phys_cols()
                .copied()
                .filter(|&pidx| {
                    (self.meta.col_dir[pidx].col_flags & COL_FLAG_HAS_FILE_DICT) != 0
                        && surviving_mbs.iter().any(|&mb| {
                            self.meta.rg_blocks(pidx, rg_idx)[mb].encoding == Encoding::Dict
                        })
                })
                .collect();
            planned.push(UnfilteredRgPlan {
                rg_idx,
                surviving_mbs,
                plan,
                ranges,
                rg_bytes,
                l0_needed,
                l0_end,
                dict_cols,
            });
        }

        let mut waves: Vec<Vec<UnfilteredRgPlan>> = Vec::new();
        let mut cur_wave: Vec<UnfilteredRgPlan> = Vec::new();
        let mut cur_bytes = 0u64;
        for item in planned {
            if !cur_wave.is_empty() && cur_bytes.saturating_add(item.rg_bytes) > IO_WAVE_MAX_BYTES {
                waves.push(std::mem::take(&mut cur_wave));
                cur_bytes = 0;
            }
            cur_bytes = cur_bytes.saturating_add(item.rg_bytes);
            cur_wave.push(item);
        }
        if !cur_wave.is_empty() {
            waves.push(cur_wave);
        }

        let empty_pre = HashMap::new();
        let mut out_batches = Vec::new();
        for wave in waves {
            let total_ranges: usize = wave.iter().map(|w| w.ranges.len()).sum();
            let mut wave_ranges = Vec::with_capacity(total_ranges);
            let mut wave_dicts = Vec::new();
            for item in &wave {
                wave_ranges.extend_from_slice(&item.ranges);
                wave_dicts.extend_from_slice(&item.dict_cols);
            }

            let eligible_for_pack_prefetch = has_payload_proj
                && wave.iter().any(|item| {
                    proj_payload_cols.iter().any(|&cidx| {
                        item.surviving_mbs.iter().any(|&mb| {
                            self.meta.rg_blocks(cidx, item.rg_idx)[mb].encoding
                                != Encoding::ConstNull
                        })
                    })
                });
            let cache = Arc::new(self.fetch_blocks_and_lazy_maybe_prefetch_packs(
                &wave_ranges,
                &[],
                &[],
                &wave_dicts,
                eligible_for_pack_prefetch,
            )?);
            let block_reader = BlockCacheReader::Map {
                primary: Arc::clone(&cache),
                fallback: None,
                missing_reason: "missing unfiltered Scan fetched block",
                overflow_reason: "Scan block key overflow",
            };

            for item in wave {
                let rg = &self.meta.rg_dir[item.rg_idx];
                let l0_parsed = if item.l0_needed {
                    cache
                        .get(&(rg.l0_payload_offset, item.l0_end))
                        .map(|b| ParsedL0Payload::parse(b.clone()).map(Arc::new))
                        .transpose()?
                } else {
                    None
                };
                let blks0 = self.meta.rg_blocks(0, item.rg_idx);
                let active_mbs = item
                    .surviving_mbs
                    .into_iter()
                    .map(|mb_idx| {
                        (
                            mb_idx,
                            Bitmap::new_ones(blks0[mb_idx].row_count as usize),
                            HashMap::new(),
                        )
                    })
                    .collect();
                let rg_batches = self.resolve_and_materialize_phase2_mbs(
                    item.rg_idx,
                    active_mbs,
                    &item.plan,
                    proj_indices,
                    proj_schema,
                    map_proj_by_col,
                    projected_structs,
                    l0_parsed.as_ref(),
                    &empty_pre,
                    &block_reader,
                    read_threads,
                    PackCoalesceMode::Scan,
                )?;
                for batch in rg_batches {
                    if !batch.is_empty() {
                        out_batches.push(batch);
                    }
                }
            }
        }
        Ok(out_batches)
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_rgs_filtered_batched(
        &self,
        surviving_rgs: Vec<(usize, Vec<usize>)>,
        proj_indices: &[usize],
        proj_schema: &Arc<FormatSchema>,
        map_proj_by_col: &Arc<HashMap<usize, MapReadMode>>,
        projected_structs: &Arc<HashMap<usize, ProjectedStructNode>>,
        time_col_idx: Option<usize>,
        time_range: &TimeRange,
        lookups: &[(usize, &IdLookup)],
        preds: &[(usize, &Predicate)],
        filter_exprs: &[ResolvedFilterExpr],
        subs: &[Vec<ResolvedSubTarget>],
        dict_sub_bitmaps: &mut Vec<Vec<Option<Bitmap>>>,
        read_threads: usize,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        struct FilteredRgP1 {
            rg_idx: usize,
            surviving_mbs: Vec<usize>,
            plan: Arc<RgIoPlan>,
            deferred_p1_cols: HashSet<usize>,
            p1_ranges: Vec<(u64, u64)>,
            p1_bytes: u64,
            p1_raw_bytes: u64,
            p1_l0_needed: bool,
            l0_end: u64,
            p1_dict_cols: Vec<usize>,
        }

        let has_payload_sub = subs.iter().any(|cl| {
            cl.iter().any(|t| {
                self.meta.col_dir[t.phys_col].locality_group == LocalityGroup::ExternalPayload
            })
        });
        let proj_payload_cols = self
            .meta
            .collect_proj_payload_cols(proj_indices, projected_structs);
        let has_payload_proj = !proj_payload_cols.is_empty();

        let allow_pre_wave1_pack_open = preds.is_empty()
            && filter_exprs.is_empty()
            && time_col_idx.is_none()
            && lookups.is_empty();
        let mut planned = Vec::with_capacity(surviving_rgs.len());
        for (rg_idx, surviving_mbs) in surviving_rgs {
            if self.rg_pruned_by_external_packs(
                rg_idx,
                &surviving_mbs,
                subs,
                allow_pre_wave1_pack_open,
            )? {
                continue;
            }
            let rg = &self.meta.rg_dir[rg_idx];
            let plan = Arc::new(self.build_rg_io_plan(
                rg_idx,
                &surviving_mbs,
                proj_indices,
                projected_structs,
                map_proj_by_col,
                time_col_idx,
                time_range,
                lookups,
                preds,
                filter_exprs,
                subs,
            ));
            let mut p1_ranges = Vec::new();
            let mut p1_bytes = 0u64;
            let mut p1_raw_bytes = 0u64;
            let deferred_p1_cols = self.collect_deferred_p1_cols(
                rg_idx,
                &surviving_mbs,
                &plan,
                &proj_payload_cols,
                has_payload_sub,
                lookups,
                preds,
                filter_exprs,
                subs,
            );
            for &mb_idx in &surviving_mbs {
                for &pidx in &plan.phase1_phys_cols {
                    if deferred_p1_cols.contains(&pidx) {
                        continue;
                    }
                    let blk = &self.meta.rg_blocks(pidx, rg_idx)[mb_idx];
                    p1_raw_bytes = p1_raw_bytes.saturating_add(u64::from(blk.raw_len));
                    if blk.stored_len > 0 {
                        let total = (BLOCK_FRAME_HEADER_LEN as u64)
                            .checked_add(u64::from(blk.stored_len))
                            .ok_or(FormatError::BoundsExceeded {
                                reason: "Phase 1 block length overflow",
                            })?;
                        let end =
                            blk.offset
                                .checked_add(total)
                                .ok_or(FormatError::BoundsExceeded {
                                    reason: "Phase 1 block end overflow",
                                })?;
                        p1_ranges.push((blk.offset, end));
                        p1_bytes = p1_bytes.saturating_add(total);
                    }
                }
            }
            let p1_l0_needed = rg.l0_payload_len > 0 && has_payload_sub;
            let l0_end = rg
                .l0_payload_offset
                .checked_add(u64::from(rg.l0_payload_len))
                .ok_or(FormatError::BoundsExceeded {
                    reason: "Phase 1 L0 payload end overflow",
                })?;
            if p1_l0_needed {
                p1_ranges.push((rg.l0_payload_offset, l0_end));
                p1_bytes = p1_bytes.saturating_add(u64::from(rg.l0_payload_len));
            }
            let p1_dict_cols: Vec<usize> = plan
                .phase1_phys_cols
                .iter()
                .copied()
                .filter(|&pidx| {
                    !deferred_p1_cols.contains(&pidx)
                        && (self.meta.col_dir[pidx].col_flags & COL_FLAG_HAS_FILE_DICT) != 0
                        && surviving_mbs.iter().any(|&mb| {
                            self.meta.rg_blocks(pidx, rg_idx)[mb].encoding == Encoding::Dict
                        })
                })
                .collect();
            planned.push(FilteredRgP1 {
                rg_idx,
                surviving_mbs,
                plan,
                deferred_p1_cols,
                p1_ranges,
                p1_bytes,
                p1_raw_bytes,
                p1_l0_needed,
                l0_end,
                p1_dict_cols,
            });
        }

        // Partition RGs into <= 64 MiB stored / <= 128 MiB decoded-raw Wave-1 batches.
        let mut p1_waves: Vec<Vec<FilteredRgP1>> = Vec::new();
        let mut cur_wave: Vec<FilteredRgP1> = Vec::new();
        let mut cur_bytes = 0u64;
        let mut cur_raw_bytes = 0u64;
        for item in planned {
            if !cur_wave.is_empty()
                && (cur_bytes.saturating_add(item.p1_bytes) > IO_WAVE_MAX_BYTES
                    || cur_raw_bytes.saturating_add(item.p1_raw_bytes) > P1_WAVE_MAX_RAW_BYTES)
            {
                p1_waves.push(std::mem::take(&mut cur_wave));
                cur_bytes = 0;
                cur_raw_bytes = 0;
            }
            cur_bytes = cur_bytes.saturating_add(item.p1_bytes);
            cur_raw_bytes = cur_raw_bytes.saturating_add(item.p1_raw_bytes);
            cur_wave.push(item);
        }
        if !cur_wave.is_empty() {
            p1_waves.push(cur_wave);
        }

        let mut out_batches = Vec::new();
        let empty_deferred = HashSet::new();
        for p1_wave in p1_waves {
            let total_p1_ranges: usize = p1_wave.iter().map(|w| w.p1_ranges.len()).sum();
            let mut wave_p1_ranges = Vec::with_capacity(total_p1_ranges);
            let mut wave_p1_dicts = Vec::new();
            let mut wave_p1_bytes = 0u64;
            for item in &p1_wave {
                wave_p1_ranges.extend_from_slice(&item.p1_ranges);
                wave_p1_dicts.extend_from_slice(&item.p1_dict_cols);
                wave_p1_bytes = wave_p1_bytes.saturating_add(item.p1_bytes);
            }

            // Remote single-wave folding: when `!has_payload_sub` and candidate Phase-2 bytes
            // (blocks + L0 payload + deduped uncached non-inline lazy dicts) fit within 1.5 MiB
            // and combined wave <= 64 MiB, fold Phase 2 into Wave 1 to eliminate the second S3
            // round-trip.
            let mut p2_folded_into_p1 = false;
            if self.reader.is_remote() && !has_payload_sub {
                let mut cand_p2_ranges = Vec::new();
                let mut cand_p2_block_bytes = 0u64;
                let mut cand_p2_dicts = Vec::new();
                for item in &p1_wave {
                    let cand = self.collect_p2_candidate_ranges_and_dicts(
                        item.rg_idx,
                        &item.surviving_mbs,
                        &item.plan,
                        &empty_deferred,
                        item.p1_l0_needed,
                        item.l0_end,
                        has_payload_proj,
                    )?;
                    cand_p2_ranges.extend_from_slice(&cand.ranges);
                    cand_p2_block_bytes = cand_p2_block_bytes.saturating_add(cand.bytes);
                    cand_p2_dicts.extend_from_slice(&cand.dict_cols);
                }
                let cand_p2_dict_bytes = self.uncached_non_inline_lazy_dict_bytes(&cand_p2_dicts);
                let p2_candidate_bytes = cand_p2_block_bytes.saturating_add(cand_p2_dict_bytes);
                if p2_candidate_bytes > 0
                    && p2_candidate_bytes <= REMOTE_SINGLE_WAVE_P2_MAX_BYTES
                    && wave_p1_bytes.saturating_add(p2_candidate_bytes) <= IO_WAVE_MAX_BYTES
                {
                    wave_p1_ranges.extend_from_slice(&cand_p2_ranges);
                    wave_p1_dicts.extend_from_slice(&cand_p2_dicts);
                    p2_folded_into_p1 = true;
                }
            }

            let eligible_for_pack_prefetch = has_payload_sub
                && preds.is_empty()
                && filter_exprs.is_empty()
                && time_col_idx.is_none()
                && lookups.is_empty()
                && p1_wave.iter().any(|item| {
                    !rg_has_hint_pruned_external_sub_clause(
                        &self.meta,
                        item.rg_idx,
                        &item.surviving_mbs,
                        subs,
                    ) && subs.iter().any(|cl| {
                        cl.iter().any(|t| {
                            self.meta.col_dir[t.phys_col].locality_group
                                == LocalityGroup::ExternalPayload
                                && item.surviving_mbs.iter().any(|&mb| {
                                    self.meta.rg_blocks(t.phys_col, item.rg_idx)[mb].encoding
                                        != Encoding::ConstNull
                                })
                        })
                    })
                });

            // Wave 1: Fetch ALL missing Phase-1 dicts + ALL Phase-1 blocks (plus folded Phase 2 on
            // small remote scans) in ONE wave!
            let p1_cache = Arc::new(self.fetch_blocks_and_lazy_maybe_prefetch_packs(
                &wave_p1_ranges,
                &[],
                &[],
                &wave_p1_dicts,
                eligible_for_pack_prefetch,
            )?);
            self.refresh_dict_sub_bitmaps(subs, dict_sub_bitmaps);

            let p1_reader = BlockCacheReader::Map {
                primary: Arc::clone(&p1_cache),
                fallback: None,
                missing_reason: "missing Phase 1 fetched block",
                overflow_reason: "Phase 1 block key overflow",
            };

            struct ActiveRgP2 {
                rg_idx: usize,
                plan: Arc<RgIoPlan>,
                active_mbs: Vec<(usize, Bitmap, HashMap<usize, DecodedPhase1>)>,
                p1_l0_needed: bool,
                p2_l0_needed: bool,
                l0_end: u64,
                p2_ranges: Vec<(u64, u64)>,
                p2_bytes: u64,
                p2_dict_cols: Vec<usize>,
            }

            // One shared 64 MiB chunk-retention cache across all RGs in this `p1_wave`.
            let wave_retained = RetainedPackChunks::default();
            let mut active_rgs = Vec::new();
            for item in p1_wave {
                let rg = &self.meta.rg_dir[item.rg_idx];
                let l0_from_p1 = if item.p1_l0_needed {
                    p1_cache
                        .get(&(rg.l0_payload_offset, item.l0_end))
                        .map(|b| ParsedL0Payload::parse(b.clone()))
                        .transpose()?
                } else {
                    None
                };
                let active_mbs = self.eval_phase1_mbs(
                    item.rg_idx,
                    &item.surviving_mbs,
                    &item.plan,
                    proj_indices,
                    &proj_payload_cols,
                    time_col_idx,
                    time_range,
                    lookups,
                    preds,
                    filter_exprs,
                    subs,
                    dict_sub_bitmaps,
                    l0_from_p1.as_ref(),
                    &p1_reader,
                    None,
                    false,
                    read_threads,
                    &wave_retained,
                    None,
                )?;
                if active_mbs.is_empty() {
                    continue;
                }

                let p2_fetch = if p2_folded_into_p1 {
                    P2CandidateFetch {
                        ranges: Vec::new(),
                        bytes: 0,
                        dict_cols: Vec::new(),
                        l0_needed: rg.l0_payload_len > 0 && !item.p1_l0_needed && has_payload_proj,
                    }
                } else {
                    let active_mb_ids: Vec<usize> =
                        active_mbs.iter().map(|(mb, _, _)| *mb).collect();
                    self.collect_p2_candidate_ranges_and_dicts(
                        item.rg_idx,
                        &active_mb_ids,
                        &item.plan,
                        &item.deferred_p1_cols,
                        item.p1_l0_needed,
                        item.l0_end,
                        has_payload_proj,
                    )?
                };

                active_rgs.push(ActiveRgP2 {
                    rg_idx: item.rg_idx,
                    plan: item.plan,
                    active_mbs,
                    p1_l0_needed: item.p1_l0_needed,
                    p2_l0_needed: p2_fetch.l0_needed,
                    l0_end: item.l0_end,
                    p2_ranges: p2_fetch.ranges,
                    p2_bytes: p2_fetch.bytes,
                    p2_dict_cols: p2_fetch.dict_cols,
                });
            }

            if active_rgs.is_empty() {
                continue;
            }
            let wave_retained_map = wave_retained.into_map();

            // Partition active RGs into <= 64 MiB Wave-2 batches.
            let mut p2_waves: Vec<Vec<ActiveRgP2>> = Vec::new();
            let mut cur_p2: Vec<ActiveRgP2> = Vec::new();
            let mut cur_p2_bytes = 0u64;
            for item in active_rgs {
                if !cur_p2.is_empty()
                    && cur_p2_bytes.saturating_add(item.p2_bytes) > IO_WAVE_MAX_BYTES
                {
                    p2_waves.push(std::mem::take(&mut cur_p2));
                    cur_p2_bytes = 0;
                }
                cur_p2_bytes = cur_p2_bytes.saturating_add(item.p2_bytes);
                cur_p2.push(item);
            }
            if !cur_p2.is_empty() {
                p2_waves.push(cur_p2);
            }

            for p2_wave in p2_waves {
                // Wave 2: Skipped completely when Phase 2 was folded into Wave 1!
                let p2_cache = Arc::new(if p2_folded_into_p1 {
                    HashMap::new()
                } else {
                    let total_p2_ranges: usize = p2_wave.iter().map(|w| w.p2_ranges.len()).sum();
                    let mut wave_p2_ranges = Vec::with_capacity(total_p2_ranges);
                    let mut wave_p2_dicts = Vec::new();
                    for item in &p2_wave {
                        wave_p2_ranges.extend_from_slice(&item.p2_ranges);
                        wave_p2_dicts.extend_from_slice(&item.p2_dict_cols);
                    }
                    self.fetch_blocks_and_lazy(&wave_p2_ranges, &[], &[], &wave_p2_dicts)?
                });

                let p2_reader = BlockCacheReader::Map {
                    primary: Arc::clone(&p2_cache),
                    fallback: Some(Arc::clone(&p1_cache)),
                    missing_reason: "missing Phase 2 fetched block",
                    overflow_reason: "Phase 2 block key overflow",
                };

                for item in p2_wave {
                    let rg = &self.meta.rg_dir[item.rg_idx];
                    let l0_parsed = if item.p1_l0_needed {
                        p1_cache
                            .get(&(rg.l0_payload_offset, item.l0_end))
                            .map(|b| ParsedL0Payload::parse(b.clone()).map(Arc::new))
                            .transpose()?
                    } else if item.p2_l0_needed {
                        let l0_key = (rg.l0_payload_offset, item.l0_end);
                        p2_cache
                            .get(&l0_key)
                            .or_else(|| p1_cache.get(&l0_key))
                            .map(|b| ParsedL0Payload::parse(b.clone()).map(Arc::new))
                            .transpose()?
                    } else {
                        None
                    };
                    let rg_batches = self.resolve_and_materialize_phase2_mbs(
                        item.rg_idx,
                        item.active_mbs,
                        &item.plan,
                        proj_indices,
                        proj_schema,
                        map_proj_by_col,
                        projected_structs,
                        l0_parsed.as_ref(),
                        &wave_retained_map,
                        &p2_reader,
                        read_threads,
                        PackCoalesceMode::Scan,
                    )?;
                    for batch in rg_batches {
                        if !batch.is_empty() {
                            out_batches.push(batch);
                        }
                    }
                }
            }
        }

        Ok(out_batches)
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_rg_point(
        &self,
        rg_idx: usize,
        surviving_mbs: &[usize],
        proj_indices: &[usize],
        proj_schema: &Arc<FormatSchema>,
        map_proj_by_col: &Arc<HashMap<usize, MapReadMode>>,
        projected_structs: &Arc<HashMap<usize, ProjectedStructNode>>,
        time_col_idx: Option<usize>,
        time_range: &TimeRange,
        lookups: &[(usize, &IdLookup)],
        preds: &[(usize, &Predicate)],
        filter_exprs: &[ResolvedFilterExpr],
        subs: &[Vec<ResolvedSubTarget>],
        dict_sub_bitmaps: &mut Vec<Vec<Option<Bitmap>>>,
        limit_remaining: Option<usize>,
        trim_tail: bool,
        read_threads: usize,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        let proj_payload_cols = self
            .meta
            .collect_proj_payload_cols(proj_indices, projected_structs);
        let plan = Arc::new(self.build_rg_io_plan(
            rg_idx,
            surviving_mbs,
            proj_indices,
            projected_structs,
            map_proj_by_col,
            time_col_idx,
            time_range,
            lookups,
            preds,
            filter_exprs,
            subs,
        ));

        let point_plan = plan_point_rg(
            &self.meta,
            rg_idx,
            surviving_mbs,
            &plan,
            self.reader.is_remote(),
            self.retained_tail_start,
        )?;

        let has_non_null_payload_proj = proj_payload_cols.iter().any(|&cidx| {
            surviving_mbs
                .iter()
                .any(|&mb| self.meta.rg_blocks(cidx, rg_idx)[mb].encoding != Encoding::ConstNull)
        });
        let eligible_for_pack_prefetch = !lookups.is_empty() && has_non_null_payload_proj;

        let point_span_pairs: Vec<(u64, u64)> =
            point_plan.spans.iter().map(|r| (r.start, r.end)).collect();
        let fetched = if !point_span_pairs.is_empty() {
            self.fetch_blocks_and_lazy_maybe_prefetch_packs(
                &point_span_pairs,
                &[],
                &[],
                &point_plan.dict_cols,
                eligible_for_pack_prefetch,
            )?
        } else {
            if !point_plan.dict_cols.is_empty() {
                self.ensure_dicts_loaded(&point_plan.dict_cols)?;
            }
            HashMap::new()
        };
        self.refresh_dict_sub_bitmaps(subs, dict_sub_bitmaps);

        let (block_reader, l0_parsed) = build_point_block_reader_and_l0(&point_plan, &fetched)?;

        let retained = RetainedPackChunks::default();
        let active_mbs = self.eval_phase1_mbs(
            rg_idx,
            surviving_mbs,
            &plan,
            proj_indices,
            &proj_payload_cols,
            time_col_idx,
            time_range,
            lookups,
            preds,
            filter_exprs,
            subs,
            dict_sub_bitmaps,
            l0_parsed.as_deref(),
            &block_reader,
            limit_remaining,
            trim_tail,
            read_threads,
            &retained,
            None,
        )?;
        if active_mbs.is_empty() {
            return Ok(Vec::new());
        }
        let retained_chunks = retained.into_map();

        self.resolve_and_materialize_phase2_mbs(
            rg_idx,
            active_mbs,
            &plan,
            proj_indices,
            proj_schema,
            map_proj_by_col,
            projected_structs,
            l0_parsed.as_ref(),
            &retained_chunks,
            &block_reader,
            read_threads,
            PackCoalesceMode::Point,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_rg_late_mat(
        &self,
        rg_idx: usize,
        rg: &RowGroupEntry,
        surviving_mbs: &[usize],
        proj_indices: &[usize],
        proj_schema: &Arc<FormatSchema>,
        map_proj_by_col: &Arc<HashMap<usize, MapReadMode>>,
        projected_structs: &Arc<HashMap<usize, ProjectedStructNode>>,
        time_col_idx: Option<usize>,
        time_range: &TimeRange,
        lookups: &[(usize, &IdLookup)],
        preds: &[(usize, &Predicate)],
        filter_exprs: &[ResolvedFilterExpr],
        subs: &[Vec<ResolvedSubTarget>],
        dict_sub_bitmaps: &mut Vec<Vec<Option<Bitmap>>>,
        limit_remaining: Option<usize>,
        trim_tail: bool,
        read_threads: usize,
    ) -> Result<Vec<DecodedBatch>, FormatError> {
        let proj_payload_cols = self
            .meta
            .collect_proj_payload_cols(proj_indices, projected_structs);
        let plan = Arc::new(self.build_rg_io_plan(
            rg_idx,
            surviving_mbs,
            proj_indices,
            projected_structs,
            map_proj_by_col,
            time_col_idx,
            time_range,
            lookups,
            preds,
            filter_exprs,
            subs,
        ));

        // Phase 1: Coalesce and fetch ONLY filter/substring columns (+ any missing Phase-1 lazy dicts).
        let mut p1_ranges = Vec::new();
        let mut p1_bytes = 0u64;
        for &mb_idx in surviving_mbs {
            for &pidx in &plan.phase1_phys_cols {
                let blk = &self.meta.rg_blocks(pidx, rg_idx)[mb_idx];
                if blk.stored_len > 0 {
                    let total = (BLOCK_FRAME_HEADER_LEN as u64)
                        .checked_add(u64::from(blk.stored_len))
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "Phase 1 block length overflow",
                        })?;
                    let end = blk
                        .offset
                        .checked_add(total)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "Phase 1 block end overflow",
                        })?;
                    p1_ranges.push((blk.offset, end));
                    p1_bytes = p1_bytes.saturating_add(total);
                }
            }
        }

        let has_payload_sub = subs.iter().any(|cl| {
            cl.iter().any(|t| {
                self.meta.col_dir[t.phys_col].locality_group == LocalityGroup::ExternalPayload
            })
        });
        let has_payload_proj = !proj_payload_cols.is_empty();

        let p1_l0_needed = rg.l0_payload_len > 0 && has_payload_sub;
        let p1_l0_end = rg
            .l0_payload_offset
            .checked_add(u64::from(rg.l0_payload_len))
            .ok_or(FormatError::BoundsExceeded {
                reason: "Phase 1 L0 payload end overflow",
            })?;
        if p1_l0_needed {
            p1_ranges.push((rg.l0_payload_offset, p1_l0_end));
            p1_bytes = p1_bytes.saturating_add(u64::from(rg.l0_payload_len));
        }

        let mut p1_dict_cols: Vec<usize> = plan
            .phase1_phys_cols
            .iter()
            .copied()
            .filter(|&pidx| {
                (self.meta.col_dir[pidx].col_flags & COL_FLAG_HAS_FILE_DICT) != 0
                    && surviving_mbs
                        .iter()
                        .any(|&mb| self.meta.rg_blocks(pidx, rg_idx)[mb].encoding == Encoding::Dict)
            })
            .collect();

        // Remote single-wave folding: fold small candidate Phase-2 ranges + dicts into Wave 1
        // when `!has_payload_sub`.
        let empty_deferred = HashSet::new();
        let mut p2_folded_into_p1 = false;
        if self.reader.is_remote() && !has_payload_sub {
            let cand = self.collect_p2_candidate_ranges_and_dicts(
                rg_idx,
                surviving_mbs,
                &plan,
                &empty_deferred,
                p1_l0_needed,
                p1_l0_end,
                has_payload_proj,
            )?;
            let cand_p2_dict_bytes = self.uncached_non_inline_lazy_dict_bytes(&cand.dict_cols);
            let p2_candidate_bytes = cand.bytes.saturating_add(cand_p2_dict_bytes);
            if p2_candidate_bytes > 0
                && p2_candidate_bytes <= REMOTE_SINGLE_WAVE_P2_MAX_BYTES
                && p1_bytes.saturating_add(p2_candidate_bytes) <= IO_WAVE_MAX_BYTES
            {
                p1_ranges.extend_from_slice(&cand.ranges);
                p1_dict_cols.extend_from_slice(&cand.dict_cols);
                p2_folded_into_p1 = true;
            }
        }

        let eligible_for_pack_prefetch = has_payload_sub
            && preds.is_empty()
            && filter_exprs.is_empty()
            && time_col_idx.is_none()
            && lookups.is_empty()
            && !rg_has_hint_pruned_external_sub_clause(&self.meta, rg_idx, surviving_mbs, subs)
            && subs.iter().any(|cl| {
                cl.iter().any(|t| {
                    self.meta.col_dir[t.phys_col].locality_group == LocalityGroup::ExternalPayload
                        && surviving_mbs.iter().any(|&mb| {
                            self.meta.rg_blocks(t.phys_col, rg_idx)[mb].encoding
                                != Encoding::ConstNull
                        })
                })
            });

        let p1_cache = Arc::new(self.fetch_blocks_and_lazy_maybe_prefetch_packs(
            &p1_ranges,
            &[],
            &[],
            &p1_dict_cols,
            eligible_for_pack_prefetch,
        )?);
        self.refresh_dict_sub_bitmaps(subs, dict_sub_bitmaps);

        let l0_from_p1 = if p1_l0_needed {
            p1_cache
                .get(&(rg.l0_payload_offset, p1_l0_end))
                .map(|b| ParsedL0Payload::parse(b.clone()).map(Arc::new))
                .transpose()?
        } else {
            None
        };

        let p1_reader = BlockCacheReader::Map {
            primary: Arc::clone(&p1_cache),
            fallback: None,
            missing_reason: "missing Phase 1 fetched block",
            overflow_reason: "Phase 1 block key overflow",
        };

        // Evaluate Phase 1 on each surviving mini-block (in parallel across MBs when read_threads > 1).
        let retained = RetainedPackChunks::default();
        let active_mbs = self.eval_phase1_mbs(
            rg_idx,
            surviving_mbs,
            &plan,
            proj_indices,
            &proj_payload_cols,
            time_col_idx,
            time_range,
            lookups,
            preds,
            filter_exprs,
            subs,
            dict_sub_bitmaps,
            l0_from_p1.as_deref(),
            &p1_reader,
            limit_remaining,
            trim_tail,
            read_threads,
            &retained,
            None,
        )?;

        if active_mbs.is_empty() {
            return Ok(Vec::new());
        }
        let retained_chunks = retained.into_map();

        let p2_l0_needed = rg.l0_payload_len > 0 && !p1_l0_needed && has_payload_proj;
        let p2_cache = Arc::new(if p2_folded_into_p1 {
            HashMap::new()
        } else {
            let active_mb_ids: Vec<usize> = active_mbs.iter().map(|(mb, _, _)| *mb).collect();
            let p2_fetch = self.collect_p2_candidate_ranges_and_dicts(
                rg_idx,
                &active_mb_ids,
                &plan,
                &empty_deferred,
                p1_l0_needed,
                p1_l0_end,
                has_payload_proj,
            )?;
            self.fetch_blocks_and_lazy(&p2_fetch.ranges, &[], &[], &p2_fetch.dict_cols)?
        });
        let l0_from_p2 = if p2_l0_needed {
            let l0_key = (rg.l0_payload_offset, p1_l0_end);
            p2_cache
                .get(&l0_key)
                .or_else(|| p1_cache.get(&l0_key))
                .map(|b| ParsedL0Payload::parse(b.clone()).map(Arc::new))
                .transpose()?
        } else {
            None
        };
        let l0_ref = l0_from_p1.as_ref().or(l0_from_p2.as_ref());

        let p2_reader = BlockCacheReader::Map {
            primary: Arc::clone(&p2_cache),
            fallback: Some(Arc::clone(&p1_cache)),
            missing_reason: "missing Phase 2 fetched block",
            overflow_reason: "Phase 2 block key overflow",
        };

        // Coalesce all .ctpk / L0 chunk reads across active mini-blocks and projected
        // ExternalPayload columns in wave-bounded batches (<= 128 MiB per wave).
        self.resolve_and_materialize_phase2_mbs(
            rg_idx,
            active_mbs,
            &plan,
            proj_indices,
            proj_schema,
            map_proj_by_col,
            projected_structs,
            l0_ref,
            &retained_chunks,
            &p2_reader,
            read_threads,
            PackCoalesceMode::Scan,
        )
    }

    pub(crate) fn read_block_body(&self, blk: &BlockEntry) -> Result<Vec<u8>, FormatError> {
        if blk.stored_len == 0 {
            return Ok(Vec::new());
        }
        let total = (BLOCK_FRAME_HEADER_LEN as u64)
            .checked_add(u64::from(blk.stored_len))
            .ok_or(FormatError::BoundsExceeded {
                reason: "block length overflow",
            })?;
        let end = blk
            .offset
            .checked_add(total)
            .ok_or(FormatError::BoundsExceeded {
                reason: "block end overflow",
            })?;
        let frame = self.reader.read_range(blk.offset..end)?;
        if frame.len() as u64 != total {
            return Err(FormatError::Corrupt {
                reason: "short read on block",
            });
        }
        Ok(read_framed_block_checked_cow(&frame, blk, MAX_BLOCK_RAW_BYTES)?.into_owned())
    }

    #[cfg(feature = "write")]
    pub(crate) fn open_l0_payload_for_rg(
        &self,
        rg_idx: usize,
    ) -> Result<Option<StreamingL0Payload>, FormatError> {
        let rg = &self.meta.rg_dir[rg_idx];
        if rg.l0_payload_len == 0 {
            return Ok(None);
        }
        let end = rg
            .l0_payload_offset
            .checked_add(u64::from(rg.l0_payload_len))
            .ok_or(FormatError::BoundsExceeded {
                reason: "L0 payload end overflow",
            })?;
        let bytes = self.reader.read_range(rg.l0_payload_offset..end)?;
        if bytes.len() != rg.l0_payload_len as usize {
            return Err(FormatError::Corrupt {
                reason: "short read on L0 payload region",
            });
        }
        Ok(Some(StreamingL0Payload::from_bytes(bytes)?))
    }

    #[cfg(feature = "write")]
    pub(crate) fn read_non_payload_rg_batch(
        &self,
        rg_idx: usize,
    ) -> Result<DecodedBatch, FormatError> {
        let rg = &self.meta.rg_dir[rg_idx];
        let schema = &self.meta.schema_meta.schema;
        let fields = schema.fields();
        let rg_rows = rg.row_count as usize;

        let mut phys_cols = Vec::new();
        for (cidx, _f) in fields.iter().enumerate() {
            if self.meta.col_dir[cidx].locality_group != LocalityGroup::ExternalPayload {
                phys_cols.push(cidx);
                if let Some(sm) = self
                    .meta
                    .schema_meta
                    .shredded_maps
                    .iter()
                    .find(|s| s.logical_col_idx as usize == cidx)
                {
                    for ke in &sm.keys {
                        phys_cols.push(ke.sub_col_idx as usize);
                    }
                } else if let Some(dir) = self
                    .meta
                    .schema_meta
                    .shredded_structs
                    .iter()
                    .find(|s| s.logical_col_idx as usize == cidx)
                {
                    fn push_struct_child_pidxs(
                        children: &[crate::format::ShreddedStructField],
                        phys_cols: &mut Vec<usize>,
                    ) {
                        for sf in children {
                            phys_cols.push(sf.phys_col_id as usize);
                            if !sf.children.is_empty() {
                                push_struct_child_pidxs(&sf.children, phys_cols);
                            }
                        }
                    }
                    push_struct_child_pidxs(&dir.children, &mut phys_cols);
                }
            }
        }
        let dict_cols: Vec<usize> = phys_cols
            .iter()
            .copied()
            .filter(|&pidx| {
                (self.meta.col_dir[pidx].col_flags & COL_FLAG_HAS_FILE_DICT) != 0
                    && self
                        .meta
                        .rg_blocks(pidx, rg_idx)
                        .iter()
                        .any(|b| b.encoding == Encoding::Dict)
            })
            .collect();
        if !dict_cols.is_empty() {
            self.ensure_dicts_loaded(&dict_cols)?;
        }

        // Coalesce all non-payload reads in this RG into 1 `read_range` over `core_offset .. wide_offset + wide_len`.
        let range_start = rg.core_offset;
        let range_end = rg.wide_offset.checked_add(u64::from(rg.wide_len)).ok_or(
            FormatError::BoundsExceeded {
                reason: "RG wide end overflow during GDPR read",
            },
        )?;
        let expected_len = range_end
            .checked_sub(range_start)
            .ok_or(FormatError::Corrupt {
                reason: "invalid RG range during GDPR read",
            })?;
        let rg_slice = if range_end > range_start {
            let b = self.reader.read_range(range_start..range_end)?;
            if b.len() as u64 != expected_len {
                return Err(FormatError::Corrupt {
                    reason: "short read on RG range during GDPR read",
                });
            }
            b
        } else {
            Bytes::new()
        };

        let read_from_rg = |blk: &BlockEntry| -> Result<Cow<'_, [u8]>, FormatError> {
            if blk.stored_len == 0 {
                return Ok(Cow::Borrowed(&[]));
            }
            let rel = blk
                .offset
                .checked_sub(range_start)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or(FormatError::Corrupt {
                    reason: "block offset before RG range during GDPR read",
                })?;
            let total = BLOCK_FRAME_HEADER_LEN
                .checked_add(blk.stored_len as usize)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "block total length overflow during GDPR read",
                })?;
            let end = rel.checked_add(total).ok_or(FormatError::BoundsExceeded {
                reason: "block end offset overflow during GDPR read",
            })?;
            let frame = rg_slice.get(rel..end).ok_or(FormatError::Corrupt {
                reason: "block slice out of RG range during GDPR read",
            })?;
            read_framed_block_checked_cow(frame, blk, MAX_BLOCK_RAW_BYTES)
        };

        let rg_block_reader = BlockCacheReader::Slice {
            base_offset: range_start,
            bytes: rg_slice.clone(),
        };
        let mut cols = Vec::with_capacity(fields.len());
        for (cidx, field) in fields.iter().enumerate() {
            let cd = &self.meta.col_dir[cidx];
            if cd.locality_group == LocalityGroup::ExternalPayload {
                let placeholder = match field.data_type {
                    PhysicalType::Binary => ScalarValue::Binary(Vec::new()),
                    _ => ScalarValue::Utf8(String::new()),
                };
                cols.push(DecodedColumn::try_new_const(placeholder, rg_rows)?);
                continue;
            }

            let blks = self.meta.rg_blocks(cidx, rg_idx);
            if field.data_type.is_map_utf8()
                && let Some(sm) = self
                    .meta
                    .schema_meta
                    .shredded_maps
                    .iter()
                    .find(|s| s.logical_col_idx as usize == cidx)
            {
                let mut flat_parts = Vec::with_capacity(blks.len());
                for (mb_idx, blk) in blks.iter().enumerate() {
                    let raw = read_from_rg(blk)?;
                    let res = decode_shredded_residual_block(&raw, blk)?;
                    let mut sub_owned = Vec::with_capacity(sm.keys.len());
                    for ke in &sm.keys {
                        let sblk = &self.meta.rg_blocks(ke.sub_col_idx as usize, rg_idx)[mb_idx];
                        let sraw = read_from_rg(sblk)?;
                        sub_owned.push((
                            ke.key.as_str(),
                            decode_shredded_subcol(&sraw, blk.row_count as usize)?,
                        ));
                    }
                    let sub_refs: Vec<(&str, &ShreddedSubCol)> =
                        sub_owned.iter().map(|(k, s)| (*k, s)).collect();
                    let unshred =
                        unshred_map(blk.row_count as usize, res.nulls(), Some(&res), &sub_refs)?;
                    flat_parts.push(unshred);
                }
                let refs: Vec<&DecodedFlatColumn> = flat_parts.iter().collect();
                let merged = crate::column::concat_flat_columns(&field.data_type, &refs, rg_rows)?;
                cols.push(DecodedColumn::Flat(merged));
            } else if let Some(dir) = self
                .meta
                .schema_meta
                .shredded_structs
                .iter()
                .find(|s| s.logical_col_idx as usize == cidx)
            {
                let node = ProjectedStructNode::from_shredded_dir(dir, &field.data_type)?;
                let mut col_parts = Vec::with_capacity(blks.len());
                for (mb_idx, blk) in blks.iter().enumerate() {
                    let col = materialize::decode_shredded_struct_col_with_meta(
                        &self.meta,
                        rg_idx,
                        mb_idx,
                        blk.row_count as usize,
                        &node,
                        None,
                        materialize::DictSource::Reader(self),
                        &rg_block_reader,
                        None,
                        None,
                    )?;
                    col_parts.push(col);
                }
                let refs: Vec<&DecodedColumn> = col_parts.iter().collect();
                cols.push(concat_column_refs(&field.data_type, &refs, rg_rows)?);
            } else {
                let has_dict_blk = blks.iter().any(|b| b.encoding == Encoding::Dict);
                let dict = if has_dict_blk {
                    self.get_cached_dict(cidx)
                } else {
                    None
                };
                let mut col_parts = Vec::with_capacity(blks.len());
                for blk in blks {
                    let raw = read_from_rg(blk)?;
                    let col = decode_mini_block(&raw, blk, &field.data_type, dict.as_deref())?;
                    col_parts.push(col);
                }
                let refs: Vec<&DecodedColumn> = col_parts.iter().collect();
                cols.push(concat_column_refs(&field.data_type, &refs, rg_rows)?);
            }
        }

        DecodedBatch::try_new_all(Arc::clone(schema), cols, rg_rows)
    }
}

pub(crate) fn truncate_batch_selection(
    batch: &DecodedBatch,
    keep: usize,
) -> Result<DecodedBatch, FormatError> {
    let raw_len = batch.raw_len();
    let new_sel = match batch.selection() {
        Selection::All => {
            let mut bm = Bitmap::new_zeroed(raw_len);
            for i in 0..keep.min(raw_len) {
                let _ = bm.set(i, true);
            }
            Selection::Mask(bm)
        }
        Selection::Mask(m) => {
            let mut bm = Bitmap::new_zeroed(raw_len);
            for idx in m.iter_ones().take(keep) {
                let _ = bm.set(idx, true);
            }
            Selection::Mask(bm)
        }
        Selection::Indices(v) => Selection::Indices(v[..keep.min(v.len())].to_vec()),
    };
    batch.with_selection(new_sel)
}

pub(crate) fn truncate_batch_selection_tail(
    batch: &DecodedBatch,
    keep: usize,
) -> Result<DecodedBatch, FormatError> {
    let raw_len = batch.raw_len();
    let new_sel = match batch.selection() {
        Selection::All => {
            let mut bm = Bitmap::new_zeroed(raw_len);
            let start = raw_len.saturating_sub(keep);
            for i in start..raw_len {
                let _ = bm.set(i, true);
            }
            Selection::Mask(bm)
        }
        Selection::Mask(m) => {
            let total_ones = m.count_ones();
            let skip = total_ones.saturating_sub(keep);
            let mut bm = Bitmap::new_zeroed(raw_len);
            for idx in m.iter_ones().skip(skip) {
                let _ = bm.set(idx, true);
            }
            Selection::Mask(bm)
        }
        Selection::Indices(v) => {
            let start = v.len().saturating_sub(keep);
            Selection::Indices(v[start..].to_vec())
        }
    };
    batch.with_selection(new_sel)
}

/// Maximum rows coalesced into a single output [`DecodedBatch`] by [`CetraReader::take_rows`].
pub(crate) const TAKE_COALESCE_MAX_ROWS: usize = 65_536;
/// Maximum estimated decoded bytes coalesced into a single output [`DecodedBatch`] by
/// [`CetraReader::take_rows`] (`64 MiB`, keeping large-blob takes well below
/// `MAX_BATCH_DECODED_BYTES` and `u32::MAX` offsets).
pub(crate) const TAKE_COALESCE_MAX_BYTES: usize = 64 * 1024 * 1024;

pub(crate) fn estimate_batch_bytes(batch: &DecodedBatch) -> usize {
    batch
        .columns()
        .iter()
        .map(|c| estimate_column_bytes(c))
        .fold(0usize, usize::saturating_add)
}

pub(crate) fn flush_take_run(
    proj_schema: &Arc<FormatSchema>,
    run: &mut Vec<DecodedBatch>,
    run_rows: usize,
    out: &mut Vec<DecodedBatch>,
) -> Result<(), FormatError> {
    if run.is_empty() {
        return Ok(());
    }
    if run.len() == 1
        && let Some(only) = run.pop()
    {
        out.push(only);
        return Ok(());
    }
    let fields = proj_schema.fields();
    let mut merged_cols = Vec::with_capacity(fields.len());
    let mut col_refs: Vec<&DecodedColumn> = Vec::with_capacity(run.len());
    for (c, field) in fields.iter().enumerate() {
        col_refs.clear();
        for b in run.iter() {
            let col = b.column(c).ok_or(FormatError::Corrupt {
                reason: "missing column during take_rows coalescing",
            })?;
            col_refs.push(col);
        }
        merged_cols.push(concat_column_refs(&field.data_type, &col_refs, run_rows)?);
    }
    run.clear();
    out.push(DecodedBatch::try_new(
        Arc::clone(proj_schema),
        merged_cols,
        run_rows,
        Selection::All,
    )?);
    Ok(())
}

pub(crate) fn coalesce_take_batches(
    proj_schema: &Arc<FormatSchema>,
    batches: Vec<DecodedBatch>,
) -> Result<Vec<DecodedBatch>, FormatError> {
    let mut out = Vec::new();
    let mut cur_run: Vec<DecodedBatch> = Vec::new();
    let mut cur_rows = 0usize;
    let mut cur_bytes = 0usize;

    for batch in batches {
        let b_rows = batch.num_rows();
        let b_bytes = estimate_batch_bytes(&batch);
        let exceeds_rows = cur_rows
            .checked_add(b_rows)
            .is_none_or(|r| r > TAKE_COALESCE_MAX_ROWS);
        let exceeds_bytes = cur_bytes
            .checked_add(b_bytes)
            .is_none_or(|b| b > TAKE_COALESCE_MAX_BYTES);
        if !cur_run.is_empty() && (exceeds_rows || exceeds_bytes) {
            flush_take_run(proj_schema, &mut cur_run, cur_rows, &mut out)?;
            cur_rows = 0;
            cur_bytes = 0;
        }
        cur_rows = cur_rows.saturating_add(b_rows);
        cur_bytes = cur_bytes.saturating_add(b_bytes);
        cur_run.push(batch);
    }
    flush_take_run(proj_schema, &mut cur_run, cur_rows, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod p2_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::bitmap::Bitmap;
    use crate::column::{
        BinaryBuffer, DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer,
    };
    use crate::types::{FormatField, FormatSchema, PhysicalType};
    use bytes::Bytes;

    use super::*;
    use crate::WriteProfile;
    use crate::codec::ZoneValue;
    use crate::format::Codec;
    use crate::io::{SimulatedS3Config, SimulatedS3Reader, SliceReader};
    use crate::payload::pack::{ChunkPackBuilder, PackToc, PackWriteOptions};
    use crate::writer::{CetraWriter, test_spans_write_options};

    struct SharedTocPackResolver {
        pack_id: [u8; 16],
        pack_bytes: Bytes,
        cached: Mutex<Option<Arc<PackToc>>>,
        resolve_calls: AtomicUsize,
        fail_missing: bool,
    }

    impl SharedTocPackResolver {
        fn new(pack_id: [u8; 16], pack_bytes: Bytes, fail_missing: bool) -> Self {
            Self {
                pack_id,
                pack_bytes,
                cached: Mutex::new(None),
                resolve_calls: AtomicUsize::new(0),
                fail_missing,
            }
        }
    }

    impl PackResolver for SharedTocPackResolver {
        fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
            self.resolve_calls.fetch_add(1, Ordering::Relaxed);
            if self.fail_missing || pack_id != self.pack_id {
                return Err(FormatError::MissingPack { pack_id });
            }
            let rr = Arc::new(SliceReader::new(self.pack_bytes.clone()));
            let toc = {
                let mut guard = self.cached.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(ref existing) = *guard {
                    Arc::clone(existing)
                } else {
                    let (toc, _) = PackToc::read_from_with_hint(rr.as_ref(), None)?;
                    *guard = Some(Arc::clone(&toc));
                    toc
                }
            };
            Ok(Arc::new(ChunkPackReader::open_with_toc(rr, toc)?))
        }

        fn cached_toc(&self, pack_id: [u8; 16]) -> Option<Arc<PackToc>> {
            if pack_id != self.pack_id {
                return None;
            }
            self.cached
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        }
    }

    fn build_l1_ext_fixture(pack_id: [u8; 16]) -> (Vec<u8>, Bytes) {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("input", PhysicalType::Utf8, true),
            FormatField::new("pad", PhysicalType::Binary, false),
        ])
        .unwrap();

        let n_rows = 400usize;
        let mut pb = ChunkPackBuilder::new(
            pack_id,
            PackWriteOptions {
                codec: Codec::Lz4,
                zstd_level: 1,
                target_frame_raw_bytes: 64 * 1024,
                enable_trigram_skip: true,
                posting_granularity: crate::payload::posting::PackPostingGranularity::Frame,
                max_frame_raw_bytes_cap: None,
                compress_toc_lz4: true,
                write_threads: 1,
                emit_hash_table: false,
            },
        );

        let mut rng = 0x7777_2026_1234_5678u64;
        let pads: Vec<Vec<u8>> = (0..n_rows)
            .map(|_| {
                let mut b = vec![0u8; 600];
                for chunk in b.chunks_mut(8) {
                    rng = rng
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let bytes = rng.to_le_bytes();
                    chunk.copy_from_slice(&bytes[..chunk.len()]);
                }
                b
            })
            .collect();

        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.row_group_size = n_rows;
        opts.mini_block_size = 200;
        opts.pack_id = Some(pack_id);

        let mut file_bytes = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();

        let words = [
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
            "juliet", "kilo", "lima", "mike", "november", "oscar", "papa",
        ];
        for range in [0..200usize, 200..n_rows] {
            let ids: Vec<i64> = range.clone().map(|i| (i * 2) as i64).collect();
            let mut inputs = Vec::with_capacity(range.len());
            let mut valid = vec![true; range.len()];
            for (pos, row) in range.clone().enumerate() {
                if row % 25 == 0 {
                    valid[pos] = false;
                    inputs.push(String::new());
                } else {
                    let mut s = format!("external_payload_row_{row:04}_");
                    for j in 0..80usize {
                        s.push_str(words[(row * 7 + j * 3) % words.len()]);
                        s.push('_');
                        s.push_str(&format!("{:02x}_", (row.wrapping_mul(31) + j * 13) & 0xFF));
                    }
                    inputs.push(s);
                }
            }
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str))
                                    .unwrap(),
                            ),
                            Some(Bitmap::from_bools(&valid)),
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Binary(
                                BinaryBuffer::try_from_slices(
                                    pads[range.clone()].iter().map(Vec::as_slice),
                                )
                                .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                range.len(),
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
        }
        w.finish().unwrap();

        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();
        (file_bytes, Bytes::from(pack_bytes))
    }

    #[test]
    fn cached_toc_prunes_warm_search_with_preds_and_filter_exprs_zero_data_gets() {
        let pack_id = [0xAAu8; 16];
        let (l1_ext_bytes, pack_bytes) = build_l1_ext_fixture(pack_id);
        let resolver = Arc::new(SharedTocPackResolver::new(pack_id, pack_bytes, false));

        // 1. Warm the shared Arc<PackToc> trigram cache with one scan.
        let cold_reader = CetraReader::open(
            Arc::new(SliceReader::new(l1_ext_bytes.clone())),
            Some(Arc::clone(&resolver) as Arc<dyn PackResolver>),
        )
        .unwrap();
        let warm_res = cold_reader
            .scan(&ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![SubstringQuery::like(
                    "input",
                    "ABSENT_WARM_SEED_NEEDLE",
                )]],
                ..ScanRequest::default()
            })
            .unwrap();
        assert!(warm_res.is_empty());
        assert!(resolver.resolve_calls.load(Ordering::Relaxed) >= 1);
        let shared_toc = resolver.cached_toc(pack_id).expect("shared PackToc");
        assert!(shared_toc.cached_trigram_section().is_some());
        let dbg = format!("{shared_toc:?}");
        assert!(dbg.contains("trigrams_loaded: true"));
        assert!(!dbg.contains("external_payload"));

        // 2. Open a brand-new CetraReader with a counting RangeReader and run a miss query
        //    WITH non-empty predicates AND filter_exprs (which match all rows so zone maps don't prune).
        for remote_hint in [false, true] {
            resolver.resolve_calls.store(0, Ordering::Relaxed);
            let no_cache_cfg = SimulatedS3Config {
                cache_capacity_blocks: 0,
                ..SimulatedS3Config::default()
            };
            let counting_statam = Arc::new(
                SimulatedS3Reader::from_bytes(l1_ext_bytes.clone(), no_cache_cfg)
                    .with_remote_hint(remote_hint),
            );
            let fresh_reader = Arc::new(
                CetraReader::open(
                    counting_statam.clone(),
                    Some(Arc::clone(&resolver) as Arc<dyn PackResolver>),
                )
                .unwrap(),
            );
            counting_statam.reset_counters();

            let req = ScanRequest {
                projection: Some(vec![0]),
                predicates: vec![Predicate::new("id", ZonePred::Ge(ZoneValue::I64(0)))],
                filter_exprs: vec![FilterExpr::Pred(Predicate::new(
                    "id",
                    ZonePred::Le(ZoneValue::I64(10_000)),
                ))],
                substrings: vec![vec![SubstringQuery::like(
                    "input",
                    "ABSENT_ZERO_IO_WARM_NEEDLE",
                )]],
                ..ScanRequest::default()
            };
            let out_scan = fresh_reader.scan(&req).unwrap();
            assert!(out_scan.is_empty());
            assert_eq!(
                counting_statam.counters().gets,
                0,
                "warm PackToc pruning with preds+filter_exprs must issue 0 .cetra data GETs (scan, remote={remote_hint})"
            );
            assert_eq!(
                resolver.resolve_calls.load(Ordering::Relaxed),
                0,
                "warm PackToc pruning must issue 0 PackResolver::resolve calls (scan, remote={remote_hint})"
            );

            let mut iter = fresh_reader.scan_iter(req).unwrap();
            assert!(iter.next_batch(None, None).unwrap().is_none());
            assert_eq!(
                counting_statam.counters().gets,
                0,
                "warm PackToc pruning with preds+filter_exprs must issue 0 .cetra data GETs (scan_iter, remote={remote_hint})"
            );
            assert_eq!(
                resolver.resolve_calls.load(Ordering::Relaxed),
                0,
                "warm PackToc pruning must issue 0 PackResolver::resolve calls (scan_iter, remote={remote_hint})"
            );
        }
    }

    #[test]
    fn cached_toc_without_loaded_trigrams_does_not_open_pack_when_preds_present() {
        let pack_id = [0xABu8; 16];
        let (l1_ext_bytes, pack_bytes) = build_l1_ext_fixture(pack_id);

        // Pre-populate PackToc in cached_toc WITHOUT loading its trigram section.
        let (toc, _) =
            PackToc::read_from_with_hint(&SliceReader::new(pack_bytes.clone()), None).unwrap();
        assert!(toc.cached_trigram_section().is_none());

        let resolver = Arc::new(SharedTocPackResolver::new(pack_id, pack_bytes, true));
        *resolver.cached.lock().unwrap() = Some(toc);

        let reader = CetraReader::open(
            Arc::new(SliceReader::new(l1_ext_bytes)),
            Some(Arc::clone(&resolver) as Arc<dyn PackResolver>),
        )
        .unwrap();

        let out = reader
            .scan(&ScanRequest {
                projection: Some(vec![0]),
                predicates: vec![Predicate::new("id", ZonePred::Eq(ZoneValue::I64(3)))],
                substrings: vec![vec![SubstringQuery::like("input", "ABSENT_NEEDLE_XYZ")]],
                ..ScanRequest::default()
            })
            .unwrap();
        assert!(out.is_empty());
        assert_eq!(
            resolver.resolve_calls.load(Ordering::Relaxed),
            0,
            "uncached trigram PackToc with preds must not call PackResolver::resolve"
        );
    }
}
