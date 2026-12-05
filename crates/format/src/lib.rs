//! Cetra columnar storage format (`.cetra`), `.ctpk` chunk packs, and range I/O.

#[cfg(all(target_arch = "wasm32", feature = "write"))]
compile_error!(
    "cetra-format does not support the `write` feature on wasm32 targets; disable default features (`default-features = false`) for read-only WASM builds"
);

#[cfg(feature = "arrow")]
pub mod arrow;
pub mod async_io;
pub mod bitmap;
pub mod codec;
pub mod column;
pub mod error;
pub mod format;
#[cfg(feature = "write")]
pub mod gdpr;
pub mod hooks;
pub mod io;
#[cfg(feature = "object_store")]
pub mod object_store_io;
pub(crate) mod parallel;
pub mod payload;
pub mod reader;
pub mod sans_io;
pub mod simd;
pub mod types;
#[cfg(feature = "write")]
pub mod writer;

/// Fuzz entry points. Not part of the public API.
#[doc(hidden)]
#[cfg(all(feature = "write", any(test, fuzzing)))]
pub mod fuzz_entry;

#[cfg(feature = "arrow")]
pub use arrow::{
    ArrowCetraReader, ArrowCetraScanIter, AsyncArrowCetraReader, AsyncArrowCetraScanStream,
    arrow_schema_to_format, decode_arrow_schema_ipc, decoded_batch_to_record_batch,
    encode_arrow_schema_ipc, format_schema_to_arrow, project_arrow_schema,
    record_batch_to_decoded_batch, validate_arrow_schema_compat,
};
#[cfg(all(feature = "arrow", feature = "write"))]
pub use arrow::{ArrowCetraWriter, ArrowWriteOptions, PayloadColumnPolicy, PayloadHeuristicConfig};
pub use async_io::{
    AsyncCetraReader, AsyncCetraScanStream, AsyncInMemoryPackResolver, AsyncMemoryBudget,
    AsyncPackCache, AsyncPackResolver, AsyncRangeReader, AsyncSliceReader, BoxFuture,
};
pub use bitmap::Bitmap;
pub use codec::{
    DICT_PASSTHROUGH_MAX_BYTES, FSST_SUBCHUNK_ROWS, FsstBlockView, FsstTable, ShreddedSubCol,
    ZoneMapSummary, ZonePred, ZoneValue, block_zone_map, decode_mini_block,
    decode_shredded_residual_block, decode_shredded_subcol, decode_single_map_key, unshred_map,
    zone_map_always_matches, zone_map_may_match,
};
#[cfg(feature = "write")]
pub use codec::{
    DictBuilder, EncodedMiniBlock, ShreddedMapBlocks, WriteProfile, encode_mini_block,
    encode_shredded_residual_block, encode_shredded_subcol, select_shredded_keys, shred_map,
};
pub use column::{
    BinaryBuffer, DecodedBatch, DecodedColumn, DecodedDictColumn, DecodedFlat, DecodedFlatColumn,
    DecodedList, DecodedMap, DecodedRleColumn, DecodedStruct, FixedBinaryBuffer, MapUtf8Buffer,
    RawUtf8Buffer, Selection, Utf8Buffer,
};
pub use error::FormatError;
pub use format::{
    BLOB_DEDICATED_FRAME_BYTES, BLOB_MAX_CHUNK_BYTES, BLOB_SMALL_FRAME_TARGET_BYTES,
    BLOCK_FLAG_FSST_SUBCHUNKED, BLOCK_FRAME_HEADER_LEN, BLOCK_MAGIC, BLOOM_MAGIC, BLOOM_RG_MAGIC,
    BlockEntry, CHECKSUM_ALG_CRC32C, CHUNK_LOC_LEN, COL_FLAG_IS_VARLEN_CHILD, COLUMN_DIR_ENTRY_LEN,
    ChunkLoc, Codec, ColumnDirEntry, DEFAULT_TAIL_HINT, DICT_MAGIC, Encoding, ExternalPackHint,
    FILE_HEADER_LEN, FILE_MAGIC, FLAG_EMBEDDED_PACK, FLAG_HAS_ARROW_SCHEMA, FLAG_HAS_PACK_HINTS,
    FLAG_HAS_PACK_PATHS, FLAG_HAS_SHREDDED_STRUCTS, FLAG_HOT_TAIL_ZSTD, FORMAT_VERSION, FileHeader,
    FileSchemaMeta, FrameEntry, LAZY_INDEX_ENTRY_LEN, LazyIndexEntry, LazyIndexKind, LocalityGroup,
    MAX_ARROW_SCHEMA_BYTES, MAX_BATCH_DECODED_BYTES, MAX_BLOCK_RAW_BYTES, MAX_BLOOM_BYTES,
    MAX_CHUNKS_PER_ROW, MAX_DECOMPRESS_RATIO, MAX_DECOMPRESS_SLACK, MAX_DICT_BYTES,
    MAX_FRAME_RAW_BYTES, MAX_HOT_TAIL_BYTES, MAX_LOGICAL_COLUMNS, MAX_NESTING_DEPTH,
    MAX_PACK_HINT_BLOOM_BYTES, MAX_PACK_HINT_INLINE_TOC_BYTES, MAX_PACK_PATH_BYTES,
    MAX_PHYSICAL_COLUMNS, MAX_REF_CHAIN_DEPTH, MAX_ROW_GROUPS, MAX_ROW_PAYLOAD_BYTES,
    MAX_ROWS_PER_FILE, MAX_SHREDDED_KEYS, MAX_TOTAL_BLOCKS, MINI_BLOCK_SIZE, PACK_FRAME_HEADER_LEN,
    PACK_FRAME_MAGIC, PACK_HEADER_LEN, PACK_MAGIC, PACK_POSTSCRIPT_LEN, PACK_POSTSCRIPT_MAGIC,
    POSTSCRIPT_LEN, POSTSCRIPT_MAGIC, PackHeader, PackPostscript, Postscript, ROW_GROUP_SIZE,
    RowGroupEntry, SOA_CHUNK_LOC_MIN_BYTES, SOA_FRAME_ENTRY_MIN_BYTES, ShreddedMapDir,
    ShreddedMapKeyEntry, ShreddedStructDir, ShreddedStructField, decode_block_dir_soa,
    decode_pack_toc_soa, decode_rg_dir_soa, encode_block_dir_soa, encode_pack_toc_soa,
    encode_rg_dir_soa, validate_relative_pack_path,
};
pub use format::{L0_LOCAL_PACK_IDX, PackDecoderDict};
#[cfg(feature = "write")]
pub use gdpr::{
    GdprFileInput, GdprRewriteReport, GdprRewriteResult, GdprRewriteStats, RewrittenCetraFile,
    RewrittenPackFile, SingleFileGdprStats, gdpr_rewrite_day, gdpr_rewrite_single_file_streaming,
};
#[doc(hidden)]
#[cfg(feature = "write")]
pub use gdpr::{extract_rg_non_payload_and_refs, repack_l1_cetra_preserving_packs};
pub use hooks::{AtomicCancelFlag, CancelFlag, FixedMemoryBudget, MemoryBudget};
#[cfg(not(target_arch = "wasm32"))]
pub use io::DirPackResolver;
#[cfg(not(target_arch = "wasm32"))]
pub use io::FileReader;
pub use io::{
    IoCounters, RangeReader, S3_CACHE_BLOCK_BYTES, SimulatedS3Config, SimulatedS3Mode,
    SimulatedS3Reader, SliceReader, SubRangeReader, simulate_wave_latency_ms,
};
pub use io::{PackLocation, format_pack_uuid, resolve_pack_location};
#[cfg(feature = "object_store")]
pub use object_store_io::{
    HfUrl, ObjectStorePackResolver, ObjectStoreRangeReader, resolve_hf_bearer_token,
};
pub use parallel::{ExecutorScopeGuard, TaskExecutor, enter_executor_scope};
pub use payload::{
    PayloadRefRow, decode_payload_refs,
    pack::{ChunkPackReader, PackToc, pack_open_tail_hint},
    posting::PackPostingGranularity,
    search::{search_pack_chunks, search_pack_rows},
};
#[cfg(feature = "write")]
pub use payload::{
    chunker::{
        CDC_AVG, CDC_MIN, DedupBypassDetector, INLINE_PAYLOAD_THRESHOLD, MAX_CHUNK, MIN_CHUNK,
        chunk_payload,
    },
    encode_payload_refs,
    pack::{ChunkPackBuilder, PackWriteOptions, PackWriteStats},
};
pub use reader::{
    CetraFileMeta, CetraReader, CetraScanIter, CoalesceMode, FilterExpr, IdLookup,
    InMemoryPackResolver, MapReadMode, PackResolver, Predicate, ScanRequest, SubstringQuery,
    TimeRange, TopKSpec,
};
pub use sans_io::{
    IoTarget, PackOpenRequest, ScanMachine, ScanStep, TakeRowsMachine, TargetRangeRequest,
    drive_scan_sync, drive_take_sync,
};
pub use sans_io::{
    OpenMachine, OpenStep, OpenedCetraMeta, OpenedPackToc, PackFetchMachine, PackFetchStep,
    PackOpenMachine, PackOpenStep, PackSearchMachine, PackSearchOutput, PackSearchStep,
};
pub use simd::{FilterOp, Sbbf, TrigramBloom, cetra_bloom_hash};
pub use types::{
    FormatField, FormatSchema, Interval, MAX_DECIMAL128_PRECISION, MAX_DECIMAL256_PRECISION,
    MAX_FIXED_BINARY_WIDTH, MAX_FIXED_LIST_LEN, MAX_TZ_BYTES, PhysicalType, ScalarMap, ScalarValue,
    TimeUnit,
};
#[cfg(feature = "write")]
pub use writer::{
    CetraWriter, DEFAULT_EMBEDDED_PACK_SPILL_BYTES, EmbeddedPackOptions, LayoutHints, PackMode,
    WriteOptions, WriteStats,
};
