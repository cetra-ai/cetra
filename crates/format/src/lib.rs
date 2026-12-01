//! Cetra columnar storage format (`.cetra`), `.ctpk` chunk packs, and range I/O.

pub mod bitmap;
pub mod codec;
pub mod column;
pub mod error;
pub mod format;
pub mod gdpr;
pub mod hooks;
pub mod io;
pub(crate) mod parallel;
pub mod payload;
pub mod reader;
pub mod simd;
pub mod types;
pub mod writer;

/// Fuzz entry points. Not part of the public API.
#[doc(hidden)]
#[cfg(any(test, fuzzing))]
pub mod fuzz_entry;

pub use bitmap::Bitmap;
pub use codec::{
    DICT_PASSTHROUGH_MAX_BYTES, DictBuilder, EncodedMiniBlock, FSST_SUBCHUNK_ROWS, FsstBlockView,
    FsstTable, ShreddedMapBlocks, ShreddedSubCol, WriteProfile, ZoneMapSummary, ZonePred,
    ZoneValue, block_zone_map, decode_mini_block, decode_shredded_residual_block,
    decode_shredded_subcol, decode_single_map_key, encode_mini_block,
    encode_shredded_residual_block, encode_shredded_subcol, select_shredded_keys, shred_map,
    unshred_map, zone_map_always_matches, zone_map_may_match,
};
pub use column::{
    BinaryBuffer, DecodedBatch, DecodedColumn, DecodedDictColumn, DecodedFlat, DecodedFlatColumn,
    DecodedRleColumn, EventsBuffer, FixedBinaryBuffer, LinksBuffer, MapUtf8Buffer, RawUtf8Buffer,
    Selection, Utf8Buffer,
};
pub use error::FormatError;
pub use format::{
    BLOB_DEDICATED_FRAME_BYTES, BLOB_MAX_CHUNK_BYTES, BLOB_SMALL_FRAME_TARGET_BYTES,
    BLOCK_ENTRY_LEN, BLOCK_FLAG_FSST_SUBCHUNKED, BLOCK_FRAME_HEADER_LEN, BLOCK_MAGIC, BLOOM_MAGIC,
    BLOOM_RG_MAGIC, BlockEntry, CHECKSUM_ALG_CRC32C, CHUNK_LOC_LEN, COLUMN_DIR_ENTRY_LEN, ChunkLoc,
    Codec, ColumnDirEntry, DEFAULT_TAIL_HINT, DICT_MAGIC, Encoding, FILE_HEADER_LEN, FILE_MAGIC,
    FORMAT_VERSION, FRAME_ENTRY_LEN, FileHeader, FileSchemaMeta, FrameEntry, LAZY_INDEX_ENTRY_LEN,
    LazyIndexEntry, LazyIndexKind, LocalityGroup, MAX_BATCH_DECODED_BYTES, MAX_BLOCK_RAW_BYTES,
    MAX_BLOOM_BYTES, MAX_CHUNKS_PER_ROW, MAX_COLUMNS, MAX_DECOMPRESS_RATIO, MAX_DECOMPRESS_SLACK,
    MAX_DICT_BYTES, MAX_FRAME_RAW_BYTES, MAX_HOT_TAIL_BYTES, MAX_NESTING_DEPTH,
    MAX_REF_CHAIN_DEPTH, MAX_ROW_GROUPS, MAX_ROW_PAYLOAD_BYTES, MAX_ROWS_PER_FILE,
    MAX_SHREDDED_KEYS, MAX_TOTAL_BLOCKS, MINI_BLOCK_SIZE, PACK_FRAME_HEADER_LEN, PACK_FRAME_MAGIC,
    PACK_HEADER_LEN, PACK_MAGIC, PACK_POSTSCRIPT_LEN, PACK_POSTSCRIPT_MAGIC, POSTSCRIPT_LEN,
    POSTSCRIPT_MAGIC, PackHeader, PackPostscript, Postscript, ROW_GROUP_ENTRY_LEN, ROW_GROUP_SIZE,
    RowGroupEntry, ShreddedMapDir, ShreddedMapKeyEntry, TableKind,
};
pub use gdpr::{
    GdprFileInput, GdprRewriteReport, GdprRewriteResult, GdprRewriteStats, RewrittenCetraFile,
    RewrittenPackFile, SingleFileGdprStats, gdpr_rewrite_day, gdpr_rewrite_single_file_streaming,
};
#[doc(hidden)]
pub use gdpr::{extract_rg_non_payload_and_refs, repack_l1_cetra_preserving_packs};
pub use hooks::{AtomicCancelFlag, CancelFlag, FixedMemoryBudget, MemoryBudget};
pub use io::{
    FileReader, IoCounters, RangeReader, S3_CACHE_BLOCK_BYTES, SimulatedS3Config, SimulatedS3Mode,
    SimulatedS3Reader, SliceReader, simulate_wave_latency_ms,
};
pub use parallel::{ExecutorScopeGuard, TaskExecutor, enter_executor_scope};
pub use payload::{
    PayloadRefRow,
    chunker::{
        CDC_AVG, CDC_MIN, DedupBypassDetector, INLINE_PAYLOAD_THRESHOLD, MAX_CHUNK, MIN_CHUNK,
        chunk_payload,
    },
    decode_payload_refs, encode_payload_refs,
    pack::{ChunkPackBuilder, ChunkPackReader, PackToc, PackWriteOptions, PackWriteStats},
    posting::PackPostingGranularity,
    search::{search_pack_chunks, search_pack_rows},
};
pub use reader::{
    CetraFileMeta, CetraReader, CetraScanIter, CoalesceMode, FilterExpr, IdLookup,
    InMemoryPackResolver, MapReadMode, PackResolver, Predicate, ScanRequest, SubstringQuery,
    TimeRange, TopKSpec,
};
pub use simd::{FilterOp, Sbbf, TrigramBloom, cetra_bloom_hash};
pub use types::{
    EventItem, FormatField, FormatSchema, Interval, LinkItem, PhysicalType, ScalarValue,
};
pub use writer::{CetraWriter, L0_LOCAL_PACK_IDX, WriteOptions, WriteStats};

/// Temporary Phase 1.4a bridge converting `&cetra_column::Bitmap` to `crate::bitmap::Bitmap`
/// (removed in Phase 1.4b when `cetra-column` is dropped).
pub(crate) fn col_to_fmt_bitmap(b: &cetra_column::Bitmap) -> Result<Bitmap, FormatError> {
    Bitmap::from_words(b.words().to_vec(), b.len())
}

/// Temporary Phase 1.4a bridge converting `&crate::bitmap::Bitmap` to `cetra_column::Bitmap`
/// (removed in Phase 1.4b when `cetra-column` is dropped).
pub(crate) fn fmt_to_col_bitmap(b: &Bitmap) -> Result<cetra_column::Bitmap, FormatError> {
    Ok(cetra_column::Bitmap::from_words(
        b.words().to_vec(),
        b.len(),
    )?)
}
