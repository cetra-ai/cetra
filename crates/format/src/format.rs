//! `cetra-format` binary wire format constants, structs, schema codecs, and framing.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use bytes::Bytes;

use crate::FormatError;
use crate::simd::bitpack::{zigzag_decode_i64, zigzag_encode_i64};
use crate::simd::trigram::{MIN_TRIGRAM_BLOOM_BYTES, TrigramBloom};
use crate::types::{
    FormatField, FormatSchema, MAX_FIXED_BINARY_WIDTH, MAX_FIXED_LIST_LEN, MAX_TZ_BYTES,
    PhysicalType, TimeUnit,
};

/// Magic bytes at offset 0 of a `.cetra` data file.
pub const FILE_MAGIC: [u8; 4] = *b"CTR1";
/// Magic bytes at the very end (`[108..112]`) of a `.cetra` Postscript.
pub const POSTSCRIPT_MAGIC: [u8; 4] = *b"1RTC";
/// Magic bytes at offset 0 of a `.ctpk` chunk pack.
pub const PACK_MAGIC: [u8; 4] = *b"CPK1";
/// Magic bytes at the very end (`[108..112]`) of a `.ctpk` PackPostscript.
pub const PACK_POSTSCRIPT_MAGIC: [u8; 4] = *b"1KPC";
/// Magic bytes at offset 0 of a framed `.cetra` data block.
pub const BLOCK_MAGIC: [u8; 2] = *b"SB";
/// Magic bytes at offset 0 of a framed `.ctpk` pack frame.
pub const PACK_FRAME_MAGIC: [u8; 2] = *b"PF";
/// Magic bytes at offset 0 of a Split-Block Bloom Filter section (`BF01`, single filter).
pub const BLOOM_MAGIC: [u8; 4] = *b"BF01";
/// Magic bytes at offset 0 of a per-Row-Group Split-Block Bloom Filter section (`BF02`).
pub const BLOOM_RG_MAGIC: [u8; 4] = *b"BF02";
/// Magic bytes at offset 0 of a file-level Dictionary section.
pub const DICT_MAGIC: [u8; 4] = *b"DT01";
/// Magic bytes for the local L0 payload directory inside `l0_payload_offset`.
pub const L0_PAYLOAD_DIR_MAGIC: [u8; 4] = *b"L0P2";
/// Pack index sentinel indicating local L0 payload frames inside the Row Group.
pub const L0_LOCAL_PACK_IDX: u16 = 0xFFFF;
/// Magic bytes for a per-block narrow-column trigram section.
pub const NARROW_TRIGRAM_MAGIC: [u8; 4] = *b"NT01";
/// Magic bytes at offset 0 of a `.ctpk` v3 trigram skip section (`TS03`).
pub const PACK_TRIGRAM_V3_MAGIC: [u8; 4] = *b"TS03";
/// Magic bytes at offset 0 of a `.ctpk` `PB02` posting bucket.
pub const POSTING_BUCKET_MAGIC: [u8; 4] = *b"PB02";

/// Current `.cetra` and `.ctpk` wire format version.
pub const FORMAT_VERSION: u16 = 1;
/// Checksum algorithm identifier: CRC-32C.
pub const CHECKSUM_ALG_CRC32C: u8 = 1;
/// Default tail fetch size (192 KiB) for 1-GET cold open covering SoA+Zstd Hot Tails and
/// inline `CR01` headers (including wide schemas and multi-RG spans/scores up to ~181 KiB)
/// while staying inside the final 1 MiB ReadCache block on typical tail remainders; Hot Tail
/// remains hard-capped at `1 MiB`.
pub const DEFAULT_TAIL_HINT: u32 = 192 * 1024;

/// Target rows per PAX Row Group.
pub const ROW_GROUP_SIZE: usize = 131_072;
/// Hard upper bound on rows per PAX Row Group (`RowGroupEntry::row_count`).
pub const MAX_ROW_GROUP_SIZE: usize = 262_144;
/// Target rows per Mini-Block (`L1Compact` and `L0Fast`).
pub const MINI_BLOCK_SIZE: usize = 8_192;
/// Hard upper bound on rows per Mini-Block (`BlockEntry::row_count`).
pub const MAX_MINI_BLOCK_SIZE: usize = u16::MAX as usize;

/// Exact serialized byte length of [`FileHeader`].
pub const FILE_HEADER_LEN: usize = 32;
/// Exact serialized byte length of [`Postscript`].
pub const POSTSCRIPT_LEN: usize = 112;
/// Exact serialized byte length of [`PackHeader`].
pub const PACK_HEADER_LEN: usize = 48;
/// Exact serialized byte length of [`PackPostscript`].
pub const PACK_POSTSCRIPT_LEN: usize = 112;
/// Exact serialized byte length of [`ColumnDirEntry`].
pub const COLUMN_DIR_ENTRY_LEN: usize = 56;
/// Byte length of the `body_len: u32 LE` framing header on SoA directories.
const SOA_DIR_HEADER_LEN: usize = 4;
/// Minimum serialized byte length per entry in an SoA row-group directory (11 mandatory varints).
const SOA_RG_DIR_MIN_ENTRY_BYTES: usize = 11;
/// Minimum serialized byte length per entry in an SoA block directory (5 varints + 6 `u8` cols).
const SOA_BLOCK_DIR_MIN_ENTRY_BYTES: usize = 11;
/// Minimum serialized bytes per `FrameEntry` in the SoA Pack TOC:
/// 10 varint/u8 streams (min 1 byte each) + 4-byte `crc32c` = 14 bytes.
pub const SOA_FRAME_ENTRY_MIN_BYTES: usize = 14;
/// Minimum serialized bytes per `ChunkLoc` in the SoA Pack TOC:
/// 3 varint streams (`frame_id`, `raw_len`, `offset_in_frame`, min 1 byte each) = 3 bytes.
pub const SOA_CHUNK_LOC_MIN_BYTES: usize = 3;
/// Exact serialized byte length of [`ChunkLoc`].
pub const CHUNK_LOC_LEN: usize = 12;
/// Exact serialized byte length of [`LazyIndexEntry`].
pub const LAZY_INDEX_ENTRY_LEN: usize = 24;
/// Exact serialized byte length of a `.cetra` data block header (`SB`).
pub const BLOCK_FRAME_HEADER_LEN: usize = 16;
/// Exact serialized byte length of a `.ctpk` frame header (`PF`).
pub const PACK_FRAME_HEADER_LEN: usize = 16;

// --- File & Postscript flags ---

/// AEAD encryption envelope present.
pub const FLAG_ENCRYPTED: u16 = 0x0001;
/// File written with `L1Compact` profile.
pub const FLAG_L1_COMPACT: u16 = 0x0002;
/// File references one or more external `.ctpk` packs.
pub const FLAG_HAS_PACK_REFS: u16 = 0x0004;
/// File contains shredded map sub-columns.
pub const FLAG_HAS_SHREDDED_MAPS: u16 = 0x0008;
/// File contains at least one narrow-column trigram index.
pub const FLAG_HAS_TRIGRAM_INDEX: u16 = 0x0010;
/// Hot Tail body is raw-block LZ4 compressed.
pub const FLAG_HOT_TAIL_LZ4: u16 = 0x0020;
/// File embeds a self-contained `.ctpk` chunk pack at `FileSchemaMeta::embedded_pack`.
pub const FLAG_EMBEDDED_PACK: u16 = 0x0040;
/// File carries explicit relative external pack paths parallel to `pack_ids`.
pub const FLAG_HAS_PACK_PATHS: u16 = 0x0080;
/// File carries opaque Arrow IPC Schema FlatBuffer metadata in `FileSchemaMeta::arrow_schema_ipc`.
pub const FLAG_HAS_ARROW_SCHEMA: u16 = 0x0100;
/// File contains shredded `Struct` / `List<...<Struct>>` physical child columns.
pub const FLAG_HAS_SHREDDED_STRUCTS: u16 = 0x0200;
/// Hot Tail body is Zstd compressed.
pub const FLAG_HOT_TAIL_ZSTD: u16 = 0x0400;
/// File carries optional 1:1 external `.ctpk` trailer hints + compact trigram filter parallel to `pack_ids`.
pub const FLAG_HAS_PACK_HINTS: u16 = 0x0800;
/// Maximum byte size of an optional folded pack trigram bloom embedded in [`ExternalPackHint`].
pub const MAX_PACK_HINT_BLOOM_BYTES: usize = 4 * 1024;
/// Maximum `.ctpk` stored TOC + postscript size (`32 KiB`) that may be inlined inside an
/// [`ExternalPackHint`] (only when `ts03_len == 0 && dict_len == 0`).
pub const MAX_PACK_HINT_INLINE_TOC_BYTES: usize = 32 * 1024;
/// Maximum compressed `.cetra` Hot Tail size (`160 KiB`) when inlining `.ctpk` TOCs in
/// [`ExternalPackHint`], keeping cold open strictly within `DEFAULT_TAIL_HINT` (`192 KiB`).
#[cfg(feature = "write")]
pub(crate) const MAX_HOT_TAIL_WITH_INLINE_TOC_BYTES: usize = 160 * 1024;
/// Bitmask in [`ExternalPackHint`] serialized `flags` byte: pack has a non-empty `EdgeTable`.
const PACK_HINT_FLAG_HAS_EDGES: u8 = 0x01;
/// Bitmask in [`ExternalPackHint`] serialized `flags` byte: entry carries an inlined `.ctpk` TOC + postscript.
const PACK_HINT_FLAG_HAS_INLINE_TOC: u8 = 0x02;
/// Fixed serialized header bytes per [`ExternalPackHint`] entry before optional bloom bytes.
const PACK_HINT_FIXED_LEN: usize = 43;
/// Mask of all recognized `.cetra` file flags in v1.
pub const KNOWN_FILE_FLAGS: u16 = FLAG_ENCRYPTED
    | FLAG_L1_COMPACT
    | FLAG_HAS_PACK_REFS
    | FLAG_HAS_SHREDDED_MAPS
    | FLAG_HAS_TRIGRAM_INDEX
    | FLAG_HOT_TAIL_LZ4
    | FLAG_EMBEDDED_PACK
    | FLAG_HAS_PACK_PATHS
    | FLAG_HAS_ARROW_SCHEMA
    | FLAG_HAS_SHREDDED_STRUCTS
    | FLAG_HOT_TAIL_ZSTD
    | FLAG_HAS_PACK_HINTS;
/// Static `.cetra` file flags known before streaming starts (mirrored in [`FileHeader::flags`]).
pub const STATIC_FILE_FLAGS: u16 = FLAG_ENCRYPTED | FLAG_L1_COMPACT;
/// Dynamic `.cetra` file flags finalized at EOF (present only in [`Postscript::flags`]).
pub const DYNAMIC_FILE_FLAGS: u16 = FLAG_HAS_PACK_REFS
    | FLAG_HAS_SHREDDED_MAPS
    | FLAG_HAS_TRIGRAM_INDEX
    | FLAG_HOT_TAIL_LZ4
    | FLAG_EMBEDDED_PACK
    | FLAG_HAS_PACK_PATHS
    | FLAG_HAS_ARROW_SCHEMA
    | FLAG_HAS_SHREDDED_STRUCTS
    | FLAG_HOT_TAIL_ZSTD
    | FLAG_HAS_PACK_HINTS;

// --- Pack flags ---

/// Pack AEAD encryption envelope present.
pub const PACK_FLAG_ENCRYPTED: u16 = 0x0001;
/// Pack TOC body is raw-block LZ4 compressed (SoA Pack TOC).
pub const PACK_FLAG_TOC_LZ4: u16 = 0x0002;
/// Pack contains a trigram skip section.
pub const PACK_FLAG_HAS_TRIGRAM: u16 = 0x0004;
/// Pack contains a trained dictionary section.
pub const PACK_FLAG_HAS_DICT: u16 = 0x0008;
/// Pack TOC body is Zstd compressed (SoA Pack TOC).
pub const PACK_FLAG_TOC_ZSTD: u16 = 0x0010;
/// Pack contains a `PB02` trigram posting index section.
pub const PACK_FLAG_HAS_POSTING: u16 = 0x0020;
/// Mask of all recognized `.ctpk` pack flags in v1.
pub const KNOWN_PACK_FLAGS: u16 = PACK_FLAG_ENCRYPTED
    | PACK_FLAG_TOC_LZ4
    | PACK_FLAG_HAS_TRIGRAM
    | PACK_FLAG_HAS_DICT
    | PACK_FLAG_TOC_ZSTD
    | PACK_FLAG_HAS_POSTING;
/// Static `.ctpk` pack flags known before streaming starts (mirrored in [`PackHeader::flags`]).
pub const STATIC_PACK_FLAGS: u16 = PACK_FLAG_ENCRYPTED;
/// Dynamic `.ctpk` pack flags finalized at EOF (present only in [`PackPostscript::flags`]).
pub const DYNAMIC_PACK_FLAGS: u16 = PACK_FLAG_TOC_LZ4
    | PACK_FLAG_HAS_TRIGRAM
    | PACK_FLAG_HAS_DICT
    | PACK_FLAG_TOC_ZSTD
    | PACK_FLAG_HAS_POSTING;

/// Pack frame flag: frame compressed using trained dictionary.
pub const PACK_FRAME_FLAG_USES_DICT: u8 = 0x01;

// --- Column directory flags ---

/// Column has a file-level dictionary.
pub const COL_FLAG_HAS_FILE_DICT: u8 = 0x01;
/// Column file-level dictionary is lexicographically sorted.
pub const COL_FLAG_DICT_SORTED: u8 = 0x02;
/// Column uses `PayloadRefs` external/local chunk encoding.
pub const COL_FLAG_IS_PAYLOAD_REFS: u8 = 0x04;
/// Physical column is a promoted shredded map key sub-column.
pub const COL_FLAG_IS_SHREDDED_SUBCOL: u8 = 0x08;
/// Column dictionary resides inside the Hot Tail.
pub const COL_FLAG_DICT_IN_HOT_TAIL: u8 = 0x10;
/// Column SBBF bloom resides inside the Hot Tail.
pub const COL_FLAG_BLOOM_IN_HOT_TAIL: u8 = 0x20;
/// Column has a narrow trigram index.
pub const COL_FLAG_HAS_TRIGRAM_INDEX: u8 = 0x40;
/// Physical column is a variable-length child of a shredded `List<...<Struct>>` (`BlockEntry::null_count == 0`).
pub const COL_FLAG_IS_VARLEN_CHILD: u8 = 0x80;
/// Mask of all recognized column directory flags in v1.
pub const KNOWN_COL_FLAGS: u8 = COL_FLAG_HAS_FILE_DICT
    | COL_FLAG_DICT_SORTED
    | COL_FLAG_IS_PAYLOAD_REFS
    | COL_FLAG_IS_SHREDDED_SUBCOL
    | COL_FLAG_DICT_IN_HOT_TAIL
    | COL_FLAG_BLOOM_IN_HOT_TAIL
    | COL_FLAG_HAS_TRIGRAM_INDEX
    | COL_FLAG_IS_VARLEN_CHILD;

// --- Mini-block flags ---

/// Mini-block contains at least one null value.
pub const BLOCK_FLAG_HAS_NULLS: u8 = 0x01;
/// Every row in the mini-block is null.
pub const BLOCK_FLAG_ALL_NULL: u8 = 0x02;
/// `min_inline` and `max_inline` hold valid bounds.
pub const BLOCK_FLAG_MIN_MAX_VALID: u8 = 0x04;
/// `F64` mini-block contains at least one `NaN`.
pub const BLOCK_FLAG_HAS_NAN: u8 = 0x08;
/// Constant empty `List`/`MapUtf8` collection.
pub const BLOCK_FLAG_CONST_EMPTY_COLLECTION: u8 = 0x10;
/// `Encoding::Fsst` mini-block uses adaptive `LZ4`/`Zstd`/`None` sub-chunks
/// (`outer codec = Codec::None`, `raw_len == stored_len`).
pub const BLOCK_FLAG_FSST_SUBCHUNKED: u8 = 0x20;
/// `Encoding::Plain` (`Utf8` / `Binary`) mini-block uses adaptive `LZ4`/`Zstd`/`None`
/// sub-chunks (`outer codec = Codec::None`, `raw_len == stored_len`).
pub const BLOCK_FLAG_PLAIN_SUBCHUNKED: u8 = 0x40;
/// `Encoding::PayloadRefs` mini-block contains zero `Inline` rows and zero `L0_LOCAL_PACK_IDX`
/// chunk refs (only external `.ctpk` chunk refs and/or nulls).
pub const BLOCK_FLAG_NO_INLINE_PAYLOADS: u8 = 0x80;
/// Mask of all recognized mini-block flags in v1.
pub const KNOWN_BLOCK_FLAGS: u8 = BLOCK_FLAG_HAS_NULLS
    | BLOCK_FLAG_ALL_NULL
    | BLOCK_FLAG_MIN_MAX_VALID
    | BLOCK_FLAG_HAS_NAN
    | BLOCK_FLAG_CONST_EMPTY_COLLECTION
    | BLOCK_FLAG_FSST_SUBCHUNKED
    | BLOCK_FLAG_PLAIN_SUBCHUNKED
    | BLOCK_FLAG_NO_INLINE_PAYLOADS;
/// Mask of all recognized `BlockEntry::ext_flags` bits in v1.
pub const KNOWN_BLOCK_EXT_FLAGS: u8 = 0;

// --- Hard Untrusted-Input Bounds (spec-v0.md §7) ---

/// Maximum rows allowed in a single `.cetra` file.
pub const MAX_ROWS_PER_FILE: u64 = u32::MAX as u64;
/// Maximum Hot Tail size (16 MiB). Writers target <= 1 MiB.
pub const MAX_HOT_TAIL_BYTES: usize = 16 * 1024 * 1024;
/// Maximum logical columns per file.
pub const MAX_LOGICAL_COLUMNS: usize = 1_024;
/// Maximum physical columns per file (including shredded sub-columns).
pub const MAX_PHYSICAL_COLUMNS: usize = 8_192;
/// Maximum `PhysicalType::List` nesting depth.
pub use crate::types::MAX_NESTING_DEPTH;
/// Maximum Row Groups per file.
pub const MAX_ROW_GROUPS: usize = 262_144;
/// Maximum Mini-Blocks across all columns in a file.
pub const MAX_TOTAL_BLOCKS: usize = 4_194_304;
/// Maximum uncompressed data block size (64 MiB).
pub const MAX_BLOCK_RAW_BYTES: usize = 64 * 1024 * 1024;
/// Maximum uncompressed pack frame size (16 MiB).
pub const MAX_FRAME_RAW_BYTES: usize = 16 * 1024 * 1024;
/// Minimum binary blob length (`32 KiB`) that receives its own dedicated 1-blob-per-frame `PF` frame.
pub const BLOB_DEDICATED_FRAME_BYTES: usize = 32 * 1024;
/// Maximum byte slice per `.ctpk` / L0 blob chunk (`4 MiB <= MAX_FRAME_RAW_BYTES`).
pub const BLOB_MAX_CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// Target uncompressed frame size (`64 KiB`) for batched small (`< 32 KiB`) binary blobs.
pub const BLOB_SMALL_FRAME_TARGET_BYTES: usize = 64 * 1024;
/// Maximum raw `.ctpk` trained Zstd dictionary size (256 KiB).
pub const MAX_PACK_DICT_BYTES: usize = 256 * 1024;
/// Maximum decompression expansion ratio before rejecting as a zip bomb.
pub const MAX_DECOMPRESS_RATIO: u64 = 1_024;
/// Fixed slack bytes added to ratio check for small blocks.
pub const MAX_DECOMPRESS_SLACK: u64 = 16_384;
/// Maximum promoted keys per shredded `MapUtf8` column.
pub const MAX_SHREDDED_KEYS: usize = 64;
/// Maximum delta tail-sharing chain depth in `PayloadRefs`.
pub const MAX_REF_CHAIN_DEPTH: usize = 15;
/// Maximum chunks referenced by a single row payload (`u16::MAX` to match wire `u16` counts).
pub const MAX_CHUNKS_PER_ROW: usize = u16::MAX as usize;
/// Maximum reconstructed bytes for a single row payload (64 MiB).
pub const MAX_ROW_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
/// Maximum reconstructed bytes across one batch's `PayloadRefs` column (256 MiB).
pub const MAX_BATCH_DECODED_BYTES: usize = 256 * 1024 * 1024;
/// Maximum dictionary section size (32 MiB).
pub const MAX_DICT_BYTES: usize = 32 * 1024 * 1024;
/// Maximum bloom filter section size (32 MiB).
pub const MAX_BLOOM_BYTES: usize = 32 * 1024 * 1024;
/// Maximum frames in a `.ctpk` pack.
pub const MAX_PACK_FRAMES: usize = 4_194_304;
/// Maximum chunks in a `.ctpk` pack.
pub const MAX_PACK_CHUNKS: usize = 16_777_216;
/// Maximum length in bytes of a single chunk head or tail edge stored in a pack `EdgeTable`.
pub const PACK_EDGE_LEN: usize = 63;
/// Maximum raw bytes per chunk entry in an `EdgeTable`: `head_len (1) + head (63) + tail_len (1) + tail (63) = 128`.
pub const MAX_EDGE_ENTRY_RAW_BYTES: usize = 2 + 2 * PACK_EDGE_LEN;

/// Maximum number of back-to-back `PF` frames a valid `EdgeTable` for `chunk_count` chunks can occupy.
///
/// Each frame carries up to `MAX_BLOCK_RAW_BYTES` (64 MiB) raw bytes and flushes before adding an
/// entry (`<= MAX_EDGE_ENTRY_RAW_BYTES = 128 B`) that would exceed `MAX_BLOCK_RAW_BYTES`, so every
/// non-final frame carries at least `MAX_BLOCK_RAW_BYTES - MAX_EDGE_ENTRY_RAW_BYTES + 1` raw bytes.
/// Uses saturating arithmetic so unbounded inputs cannot overflow.
pub const fn max_edge_table_frames(chunk_count: usize) -> usize {
    if chunk_count == 0 {
        return 0;
    }
    let max_raw = chunk_count.saturating_mul(MAX_EDGE_ENTRY_RAW_BYTES);
    let min_full_frame_raw = MAX_BLOCK_RAW_BYTES - MAX_EDGE_ENTRY_RAW_BYTES + 1;
    max_raw.div_ceil(min_full_frame_raw)
}

/// Maximum valid stored byte length of a multi-frame `EdgeTable` for `chunk_count` chunks.
///
/// With worst-case incompressible `Codec::None` fallback, stored bytes per frame never exceed
/// `raw_len + PACK_FRAME_HEADER_LEN`. At `chunk_count == MAX_PACK_CHUNKS` (`16_777_216`),
/// `max_frames == 33` and `max_stored == 2_147_484_176 <= u32::MAX`.
pub const fn max_edge_table_stored_bytes(chunk_count: usize) -> usize {
    if chunk_count == 0 {
        return 0;
    }
    let max_raw = chunk_count.saturating_mul(MAX_EDGE_ENTRY_RAW_BYTES);
    let max_frames = max_edge_table_frames(chunk_count);
    max_raw.saturating_add(max_frames.saturating_mul(PACK_FRAME_HEADER_LEN))
}

/// Maximum pack references in a single `.cetra` file.
pub const MAX_PACK_REFS: usize = 65_535;
/// Maximum opaque Arrow IPC Schema metadata size (4 MiB).
pub const MAX_ARROW_SCHEMA_BYTES: usize = 4 * 1024 * 1024;
/// Maximum UTF-8 byte length of a single relative pack path in `FileSchemaMeta`.
pub const MAX_PACK_PATH_BYTES: usize = 4_096;
/// Maximum total byte size of a `.ctpk` `PB02` posting index section (`128 MiB`).
pub const MAX_POSTING_INDEX_BYTES: usize = 128 * 1024 * 1024;
/// Maximum uncompressed body length of a single `PB02` posting bucket (`16 MiB`).
pub const MAX_POSTING_BUCKET_RAW_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of `PB02` posting buckets in a pack.
pub const MAX_POSTING_BUCKETS: u16 = 1024;
/// Maximum on-disk byte length of a single `PB02` bucket (`header(12) + raw(16 MiB) + crc(4)`).
pub const MAX_POSTING_BUCKET_STORED_BYTES: usize = 12 + MAX_POSTING_BUCKET_RAW_BYTES + 4;
/// Maximum total byte size of a `.cetra` `CR01` inverted chunk->row index section (`64 MiB`).
pub const MAX_CHUNK_ROW_INDEX_BYTES: usize = 64 * 1024 * 1024;
/// Maximum uncompressed body length of a single `CR01` bucket (`16 MiB`).
pub const MAX_CR01_BUCKET_RAW_BYTES: usize = 16 * 1024 * 1024;
/// Minimum byte length of a `SplitInline` framed prefix (`BLOCK_FRAME_HEADER_LEN + 14 + 7 + 4`).
pub(crate) const SPLIT_INLINE_MIN_PREFIX_LEN: usize = BLOCK_FRAME_HEADER_LEN + 25;
/// Maximum byte length of a `LazyIndexKind::ChunkRowHeader` entry (`CR01` 16 B header + 65*4 B offsets + 4 B CRC).
pub(crate) const MAX_CR01_HEADER_BYTES: usize = 280;

/// Compression codec identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Codec {
    /// Uncompressed raw bytes.
    None = 0,
    /// Raw-block LZ4.
    Lz4 = 1,
    /// Zstd bulk block compression.
    Zstd = 2,
}

impl Codec {
    /// Parses a wire `u8` tag into [`Codec`].
    pub fn from_u8(v: u8) -> Result<Self, FormatError> {
        match v {
            0 => Ok(Self::None),
            1 => Ok(Self::Lz4),
            2 => Ok(Self::Zstd),
            _ => Err(FormatError::Corrupt {
                reason: "unknown compression codec",
            }),
        }
    }
}

/// Column mini-block encoding identifier (`0..=17`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Encoding {
    /// All-null mini-block (0 bytes in data region).
    ConstNull = 0,
    /// Single constant scalar or empty collection (0 bytes in data region).
    Const = 1,
    /// Run-length encoding.
    Rle = 2,
    /// Frame-of-reference + FastLanes bitpacking.
    ForBitpack = 3,
    /// FastLanes delta + bitpacking.
    DeltaBitpack = 4,
    /// Adaptive Lossless floating-Point (bit-exact `F64`).
    Alp = 5,
    /// Dictionary codes over a file-level dictionary.
    Dict = 6,
    /// Fast Static Symbol Table string/binary compression.
    Fsst = 7,
    /// Packed boolean bitmap.
    BitpackBool = 8,
    /// Plain fixed or length-prefixed values.
    Plain = 9,
    /// Length-prefixed homogeneous list with recursively encoded child block.
    ListEncoded = 10,
    /// Shredded `Map<Utf8, Utf8, nullable>` residual block.
    ShreddedMap = 11,
    /// Tail-sharing payload references (`L0Fast` local or `L1Compact` `.ctpk`).
    PayloadRefs = 12,
    /// Fixed-length homogeneous list with recursively encoded child block.
    FixedSizeListEncoded = 13,
    /// General typed `Map` with length-prefixed entries and recursive key/value child blocks.
    MapEncoded = 14,
    /// Shredded `Struct` parent validity (or inline `Struct` inside `Map`/`FixedSizeList`).
    StructEncoded = 15,
    /// Shredded `List<...<Struct>>` multi-layer lengths and validity header.
    ShreddedListHeader = 16,
    /// Sparse nullable scalar encoding (delta-bitpacked non-null indices + dense values).
    Sparse = 17,
}

impl Encoding {
    /// Parses a wire `u8` tag into [`Encoding`].
    pub fn from_u8(v: u8) -> Result<Self, FormatError> {
        match v {
            0 => Ok(Self::ConstNull),
            1 => Ok(Self::Const),
            2 => Ok(Self::Rle),
            3 => Ok(Self::ForBitpack),
            4 => Ok(Self::DeltaBitpack),
            5 => Ok(Self::Alp),
            6 => Ok(Self::Dict),
            7 => Ok(Self::Fsst),
            8 => Ok(Self::BitpackBool),
            9 => Ok(Self::Plain),
            10 => Ok(Self::ListEncoded),
            11 => Ok(Self::ShreddedMap),
            12 => Ok(Self::PayloadRefs),
            13 => Ok(Self::FixedSizeListEncoded),
            14 => Ok(Self::MapEncoded),
            15 => Ok(Self::StructEncoded),
            16 => Ok(Self::ShreddedListHeader),
            17 => Ok(Self::Sparse),
            _ => Err(FormatError::Corrupt {
                reason: "unknown column encoding",
            }),
        }
    }
}

/// Physical PAX column locality group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LocalityGroup {
    /// Hot narrow columns read on scans and filters.
    Core = 0,
    /// Wide columns materialized after late filtering.
    WideRow = 1,
    /// Heavy payload columns stored as `PayloadRefs` + `.ctpk`.
    ExternalPayload = 2,
}

impl LocalityGroup {
    /// Parses a wire `u8` tag into [`LocalityGroup`].
    pub fn from_u8(v: u8) -> Result<Self, FormatError> {
        match v {
            0 => Ok(Self::Core),
            1 => Ok(Self::WideRow),
            2 => Ok(Self::ExternalPayload),
            _ => Err(FormatError::Corrupt {
                reason: "unknown locality group",
            }),
        }
    }
}

/// Kind of entry in the Lazy Index Directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LazyIndexKind {
    /// SBBF bloom filter stored outside the Hot Tail.
    Bloom = 1,
    /// File-level dictionary stored outside the Hot Tail.
    Dict = 2,
    /// Per-block trigram filter for a narrow `Utf8` column.
    NarrowTrigram = 3,
    /// `CR01` bucketed `chunk_id -> file-global row_ids` inverted index.
    ChunkRowIndex = 4,
    /// `CR01` header + 64-bucket offset table prefix (`<= 280 B`) for 1-RTT cold S3 lookup.
    ChunkRowHeader = 5,
}

impl LazyIndexKind {
    /// Parses a wire `u8` tag into [`LazyIndexKind`].
    pub fn from_u8(v: u8) -> Result<Self, FormatError> {
        match v {
            1 => Ok(Self::Bloom),
            2 => Ok(Self::Dict),
            3 => Ok(Self::NarrowTrigram),
            4 => Ok(Self::ChunkRowIndex),
            5 => Ok(Self::ChunkRowHeader),
            _ => Err(FormatError::Corrupt {
                reason: "unknown lazy index kind",
            }),
        }
    }
}

/// 32-byte `.cetra` File Header at offset 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileHeader {
    /// Format version (`1`).
    pub format_version: u16,
    /// Static file flags (`Postscript::flags & STATIC_FILE_FLAGS`).
    pub flags: u16,
    /// Reserved byte (`0` in v1; previously `table_kind`).
    pub reserved_kind: u8,
    /// Checksum algorithm (`1 = CRC32C`).
    pub checksum_alg: u8,
    /// Reserved bytes (`0` in v1).
    pub reserved0: u16,
    /// Required reader feature bitmask (`0` in v1).
    pub required_features: u32,
    /// Absolute offset of AEAD encryption envelope (`0` if `!ENCRYPTED`).
    pub enc_envelope_offset: u64,
    /// Byte length of AEAD encryption envelope (`0` if `!ENCRYPTED`).
    pub enc_envelope_len: u32,
}

impl FileHeader {
    /// Encodes the 32-byte header with its trailing CRC-32C.
    pub fn encode(&self) -> [u8; FILE_HEADER_LEN] {
        let mut buf = [0u8; FILE_HEADER_LEN];
        buf[0..4].copy_from_slice(&FILE_MAGIC);
        buf[4..6].copy_from_slice(&self.format_version.to_le_bytes());
        buf[6..8].copy_from_slice(&self.flags.to_le_bytes());
        buf[8] = self.reserved_kind;
        buf[9] = self.checksum_alg;
        buf[10..12].copy_from_slice(&self.reserved0.to_le_bytes());
        buf[12..16].copy_from_slice(&self.required_features.to_le_bytes());
        buf[16..24].copy_from_slice(&self.enc_envelope_offset.to_le_bytes());
        buf[24..28].copy_from_slice(&self.enc_envelope_len.to_le_bytes());
        let crc = crc32c::crc32c(&buf[0..28]);
        buf[28..32].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    /// Decodes and validates a 32-byte `.cetra` file header.
    pub fn decode(buf: &[u8]) -> Result<Self, FormatError> {
        if buf.len() != FILE_HEADER_LEN {
            return Err(FormatError::Corrupt {
                reason: "invalid file header length",
            });
        }
        if buf[0..4] != FILE_MAGIC {
            return Err(FormatError::Corrupt {
                reason: "invalid file header magic",
            });
        }
        let expected_crc = read_u32_le(buf, 28);
        let actual_crc = crc32c::crc32c(&buf[0..28]);
        if expected_crc != actual_crc {
            return Err(FormatError::ChecksumMismatch {
                context: "file header",
            });
        }
        let format_version = read_u16_le(buf, 4);
        if format_version != FORMAT_VERSION {
            return Err(FormatError::UnsupportedVersion {
                found: format_version,
                expected: FORMAT_VERSION,
            });
        }
        let flags = read_u16_le(buf, 6);
        let required_features = read_u32_le(buf, 12);
        if required_features != 0 {
            return Err(FormatError::UnsupportedFeature {
                mask: required_features,
            });
        }
        if flags & !STATIC_FILE_FLAGS != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-static or unknown file header flags",
            });
        }
        if flags & FLAG_ENCRYPTED != 0 {
            return Err(FormatError::EncryptionRequired);
        }
        let reserved_kind = buf[8];
        if reserved_kind != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero reserved_kind byte in file header",
            });
        }
        let checksum_alg = buf[9];
        if checksum_alg != CHECKSUM_ALG_CRC32C {
            return Err(FormatError::Corrupt {
                reason: "unsupported checksum algorithm",
            });
        }
        let reserved0 = read_u16_le(buf, 10);
        if reserved0 != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero reserved bytes in file header",
            });
        }
        let enc_envelope_offset = read_u64_le(buf, 16);
        let enc_envelope_len = read_u32_le(buf, 24);
        if enc_envelope_offset != 0 || enc_envelope_len != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero encryption envelope on unencrypted file header",
            });
        }
        Ok(Self {
            format_version,
            flags,
            reserved_kind,
            checksum_alg,
            reserved0,
            required_features,
            enc_envelope_offset,
            enc_envelope_len,
        })
    }
}

/// 112-byte `.cetra` Postscript at the end of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Postscript {
    /// Stored bytes of Hot Tail including this 112-byte Postscript (`>= 112`).
    pub hot_tail_len: u32,
    /// Uncompressed length of `hot_tail_body`.
    pub hot_tail_raw_len: u32,
    /// Format version (`1`).
    pub format_version: u16,
    /// File flags.
    pub flags: u16,
    /// Required reader feature bitmask (`0` in v1).
    pub required_features: u32,
    /// Total rows in file.
    pub row_count: u64,
    /// Logical column count.
    pub num_logical_cols: u32,
    /// Physical column count (logical + shredded map sub-columns).
    pub num_phys_cols: u32,
    /// Count of [`RowGroupEntry`] records.
    pub num_row_groups: u32,
    /// Count of [`BlockEntry`] records.
    pub total_blocks: u32,
    /// Offset of Schema section inside uncompressed Hot Tail body.
    pub schema_off: u32,
    /// Byte length of Schema section.
    pub schema_len: u32,
    /// Offset of `[ColumnDirEntry; num_phys_cols]` inside uncompressed Hot Tail body.
    pub col_dir_off: u32,
    /// Offset of `[RowGroupEntry; num_row_groups]` inside uncompressed Hot Tail body.
    pub rg_dir_off: u32,
    /// Offset of `[BlockEntry; total_blocks]` inside uncompressed Hot Tail body.
    pub block_dir_off: u32,
    /// Offset of Hot Bloom section inside uncompressed Hot Tail body.
    pub hot_bloom_off: u32,
    /// Byte length of Hot Bloom section.
    pub hot_bloom_len: u32,
    /// Offset of Hot Dict section inside uncompressed Hot Tail body.
    pub hot_dict_off: u32,
    /// Byte length of Hot Dict section.
    pub hot_dict_len: u32,
    /// Offset of Lazy Index Directory inside uncompressed Hot Tail body.
    pub lazy_dir_off: u32,
    /// Byte length of Lazy Index Directory.
    pub lazy_dir_len: u32,
    /// Byte length of AEAD encryption envelope (`0` if `!ENCRYPTED`).
    pub enc_envelope_len: u32,
    /// Absolute file offset of AEAD encryption envelope (`0` if `!ENCRYPTED`).
    pub enc_envelope_offset: u64,
    /// CRC-32C over stored `hot_tail_body` (`[0..hot_tail_len - 112]`).
    pub hot_tail_crc32c: u32,
    /// Reserved (`0` in v1).
    pub reserved: u32,
}

impl Postscript {
    /// Encodes the 112-byte Postscript with its CRC-32C and trailing magic `b"1RTC"`.
    pub fn encode(&self) -> [u8; POSTSCRIPT_LEN] {
        let mut buf = [0u8; POSTSCRIPT_LEN];
        buf[0..4].copy_from_slice(&self.hot_tail_len.to_le_bytes());
        buf[4..8].copy_from_slice(&self.hot_tail_raw_len.to_le_bytes());
        buf[8..10].copy_from_slice(&self.format_version.to_le_bytes());
        buf[10..12].copy_from_slice(&self.flags.to_le_bytes());
        buf[12..16].copy_from_slice(&self.required_features.to_le_bytes());
        buf[16..24].copy_from_slice(&self.row_count.to_le_bytes());
        buf[24..28].copy_from_slice(&self.num_logical_cols.to_le_bytes());
        buf[28..32].copy_from_slice(&self.num_phys_cols.to_le_bytes());
        buf[32..36].copy_from_slice(&self.num_row_groups.to_le_bytes());
        buf[36..40].copy_from_slice(&self.total_blocks.to_le_bytes());
        buf[40..44].copy_from_slice(&self.schema_off.to_le_bytes());
        buf[44..48].copy_from_slice(&self.schema_len.to_le_bytes());
        buf[48..52].copy_from_slice(&self.col_dir_off.to_le_bytes());
        buf[52..56].copy_from_slice(&self.rg_dir_off.to_le_bytes());
        buf[56..60].copy_from_slice(&self.block_dir_off.to_le_bytes());
        buf[60..64].copy_from_slice(&self.hot_bloom_off.to_le_bytes());
        buf[64..68].copy_from_slice(&self.hot_bloom_len.to_le_bytes());
        buf[68..72].copy_from_slice(&self.hot_dict_off.to_le_bytes());
        buf[72..76].copy_from_slice(&self.hot_dict_len.to_le_bytes());
        buf[76..80].copy_from_slice(&self.lazy_dir_off.to_le_bytes());
        buf[80..84].copy_from_slice(&self.lazy_dir_len.to_le_bytes());
        buf[84..88].copy_from_slice(&self.enc_envelope_len.to_le_bytes());
        buf[88..96].copy_from_slice(&self.enc_envelope_offset.to_le_bytes());
        buf[96..100].copy_from_slice(&self.hot_tail_crc32c.to_le_bytes());
        buf[100..104].copy_from_slice(&self.reserved.to_le_bytes());
        let ps_crc = crc32c::crc32c(&buf[0..104]);
        buf[104..108].copy_from_slice(&ps_crc.to_le_bytes());
        buf[108..112].copy_from_slice(&POSTSCRIPT_MAGIC);
        buf
    }

    /// Decodes and validates a 112-byte `.cetra` Postscript, enforcing all hard bounds.
    pub fn decode(buf: &[u8]) -> Result<Self, FormatError> {
        if buf.len() != POSTSCRIPT_LEN {
            return Err(FormatError::Corrupt {
                reason: "invalid postscript length",
            });
        }
        if buf[108..112] != POSTSCRIPT_MAGIC {
            return Err(FormatError::Corrupt {
                reason: "invalid postscript magic",
            });
        }
        let expected_crc = read_u32_le(buf, 104);
        let actual_crc = crc32c::crc32c(&buf[0..104]);
        if expected_crc != actual_crc {
            return Err(FormatError::ChecksumMismatch {
                context: "postscript",
            });
        }
        let format_version = read_u16_le(buf, 8);
        if format_version != FORMAT_VERSION {
            return Err(FormatError::UnsupportedVersion {
                found: format_version,
                expected: FORMAT_VERSION,
            });
        }
        let flags = read_u16_le(buf, 10);
        let required_features = read_u32_le(buf, 12);
        if required_features != 0 {
            return Err(FormatError::UnsupportedFeature {
                mask: required_features,
            });
        }
        if flags & !KNOWN_FILE_FLAGS != 0 {
            return Err(FormatError::Corrupt {
                reason: "unknown postscript flags",
            });
        }
        if flags & FLAG_ENCRYPTED != 0 {
            return Err(FormatError::EncryptionRequired);
        }

        let hot_tail_len = read_u32_le(buf, 0);
        let hot_tail_raw_len = read_u32_le(buf, 4);
        if (hot_tail_len as usize) < POSTSCRIPT_LEN {
            return Err(FormatError::Corrupt {
                reason: "hot_tail_len smaller than postscript",
            });
        }
        if (hot_tail_len as usize) > MAX_HOT_TAIL_BYTES
            || (hot_tail_raw_len as usize) > MAX_HOT_TAIL_BYTES
        {
            return Err(FormatError::BoundsExceeded {
                reason: "hot tail exceeds MAX_HOT_TAIL_BYTES",
            });
        }
        let hot_lz4 = (flags & FLAG_HOT_TAIL_LZ4) != 0;
        let hot_zstd = (flags & FLAG_HOT_TAIL_ZSTD) != 0;
        if hot_lz4 && hot_zstd {
            return Err(FormatError::Corrupt {
                reason: "hot tail cannot set both LZ4 and Zstd flags",
            });
        }
        let hot_compressed = hot_lz4 || hot_zstd;
        let stored_body_len = (hot_tail_len as usize) - POSTSCRIPT_LEN;
        if !hot_compressed && (hot_tail_raw_len as usize) != stored_body_len {
            return Err(FormatError::Corrupt {
                reason: "uncompressed hot_tail_raw_len mismatch",
            });
        }
        if hot_compressed {
            check_decompress_bounds(
                hot_tail_raw_len as usize,
                stored_body_len,
                MAX_HOT_TAIL_BYTES,
            )?;
        }

        let row_count = read_u64_le(buf, 16);
        if row_count > MAX_ROWS_PER_FILE {
            return Err(FormatError::BoundsExceeded {
                reason: "row_count exceeds MAX_ROWS_PER_FILE",
            });
        }
        let num_logical_cols = read_u32_le(buf, 24);
        let num_phys_cols = read_u32_le(buf, 28);
        if (num_logical_cols as usize) > MAX_LOGICAL_COLUMNS {
            return Err(FormatError::BoundsExceeded {
                reason: "num_logical_cols exceeds MAX_LOGICAL_COLUMNS",
            });
        }
        if (num_phys_cols as usize) > MAX_PHYSICAL_COLUMNS {
            return Err(FormatError::BoundsExceeded {
                reason: "num_phys_cols exceeds MAX_PHYSICAL_COLUMNS",
            });
        }
        if num_logical_cols > num_phys_cols {
            return Err(FormatError::Corrupt {
                reason: "num_logical_cols exceeds num_phys_cols",
            });
        }
        let num_row_groups = read_u32_le(buf, 32);
        if (num_row_groups as usize) > MAX_ROW_GROUPS {
            return Err(FormatError::BoundsExceeded {
                reason: "num_row_groups exceeds MAX_ROW_GROUPS",
            });
        }
        let total_blocks = read_u32_le(buf, 36);
        if (total_blocks as usize) > MAX_TOTAL_BLOCKS {
            return Err(FormatError::BoundsExceeded {
                reason: "total_blocks exceeds MAX_TOTAL_BLOCKS",
            });
        }

        let schema_off = read_u32_le(buf, 40);
        let schema_len = read_u32_le(buf, 44);
        let col_dir_off = read_u32_le(buf, 48);
        let rg_dir_off = read_u32_le(buf, 52);
        let block_dir_off = read_u32_le(buf, 56);
        let hot_bloom_off = read_u32_le(buf, 60);
        let hot_bloom_len = read_u32_le(buf, 64);
        let hot_dict_off = read_u32_le(buf, 68);
        let hot_dict_len = read_u32_le(buf, 72);
        let lazy_dir_off = read_u32_le(buf, 76);
        let lazy_dir_len = read_u32_le(buf, 80);
        let enc_envelope_len = read_u32_le(buf, 84);
        let enc_envelope_offset = read_u64_le(buf, 88);
        let hot_tail_crc32c = read_u32_le(buf, 96);
        let reserved = read_u32_le(buf, 100);

        if reserved != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero reserved bytes in postscript",
            });
        }
        if enc_envelope_len != 0 || enc_envelope_offset != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero encryption envelope on unencrypted postscript",
            });
        }

        // Validate every Hot Tail section lies strictly within hot_tail_raw_len.
        let raw_limit = hot_tail_raw_len as usize;
        check_slice_range(schema_off, schema_len, raw_limit)?;
        let col_dir_bytes = (num_phys_cols as usize)
            .checked_mul(COLUMN_DIR_ENTRY_LEN)
            .ok_or(FormatError::BoundsExceeded {
                reason: "column directory byte length overflow",
            })?;
        check_range_usize(col_dir_off as usize, col_dir_bytes, raw_limit)?;
        let min_rg_dir_bytes = (num_row_groups as usize)
            .checked_mul(SOA_RG_DIR_MIN_ENTRY_BYTES)
            .and_then(|n| n.checked_add(SOA_DIR_HEADER_LEN))
            .ok_or(FormatError::BoundsExceeded {
                reason: "row group directory byte length overflow",
            })?;
        check_range_usize(rg_dir_off as usize, min_rg_dir_bytes, raw_limit)?;
        let min_block_dir_bytes = (total_blocks as usize)
            .checked_mul(SOA_BLOCK_DIR_MIN_ENTRY_BYTES)
            .and_then(|n| n.checked_add(SOA_DIR_HEADER_LEN))
            .ok_or(FormatError::BoundsExceeded {
                reason: "block directory byte length overflow",
            })?;
        check_range_usize(block_dir_off as usize, min_block_dir_bytes, raw_limit)?;

        if (hot_bloom_len as usize) > MAX_BLOOM_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "hot_bloom_len exceeds MAX_BLOOM_BYTES",
            });
        }
        if hot_bloom_len == 0 && hot_bloom_off != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero hot_bloom_off when hot_bloom_len is 0",
            });
        }
        check_slice_range(hot_bloom_off, hot_bloom_len, raw_limit)?;

        if (hot_dict_len as usize) > MAX_DICT_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "hot_dict_len exceeds MAX_DICT_BYTES",
            });
        }
        if hot_dict_len == 0 && hot_dict_off != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero hot_dict_off when hot_dict_len is 0",
            });
        }
        check_slice_range(hot_dict_off, hot_dict_len, raw_limit)?;

        if !(lazy_dir_len as usize).is_multiple_of(LAZY_INDEX_ENTRY_LEN) {
            return Err(FormatError::Corrupt {
                reason: "lazy_dir_len is not a multiple of entry size",
            });
        }
        if lazy_dir_len == 0 && lazy_dir_off != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero lazy_dir_off when lazy_dir_len is 0",
            });
        }
        check_slice_range(lazy_dir_off, lazy_dir_len, raw_limit)?;

        Ok(Self {
            hot_tail_len,
            hot_tail_raw_len,
            format_version,
            flags,
            required_features,
            row_count,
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
            enc_envelope_len,
            enc_envelope_offset,
            hot_tail_crc32c,
            reserved,
        })
    }
}

/// 48-byte `.ctpk` Pack Header at offset 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackHeader {
    /// Format version (`1`).
    pub format_version: u16,
    /// Static pack flags (`PackPostscript::flags & STATIC_PACK_FLAGS`).
    pub flags: u16,
    /// Required reader feature bitmask (`0` in v1).
    pub required_features: u32,
    /// BLAKE3-128 / unique identifier of this pack.
    pub pack_id: [u8; 16],
    /// Absolute offset of AEAD encryption envelope (`0` if `!ENCRYPTED`).
    pub enc_envelope_offset: u64,
    /// Byte length of AEAD encryption envelope (`0` if `!ENCRYPTED`).
    pub enc_envelope_len: u32,
    /// Reserved (`0` in v1).
    pub reserved: u32,
}

impl PackHeader {
    /// Encodes the 48-byte pack header with trailing CRC-32C.
    pub fn encode(&self) -> [u8; PACK_HEADER_LEN] {
        let mut buf = [0u8; PACK_HEADER_LEN];
        buf[0..4].copy_from_slice(&PACK_MAGIC);
        buf[4..6].copy_from_slice(&self.format_version.to_le_bytes());
        buf[6..8].copy_from_slice(&self.flags.to_le_bytes());
        buf[8..12].copy_from_slice(&self.required_features.to_le_bytes());
        buf[12..28].copy_from_slice(&self.pack_id);
        buf[28..36].copy_from_slice(&self.enc_envelope_offset.to_le_bytes());
        buf[36..40].copy_from_slice(&self.enc_envelope_len.to_le_bytes());
        buf[40..44].copy_from_slice(&self.reserved.to_le_bytes());
        let crc = crc32c::crc32c(&buf[0..44]);
        buf[44..48].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    /// Decodes and validates a 48-byte `.ctpk` pack header.
    pub fn decode(buf: &[u8]) -> Result<Self, FormatError> {
        if buf.len() != PACK_HEADER_LEN {
            return Err(FormatError::Corrupt {
                reason: "invalid pack header length",
            });
        }
        if buf[0..4] != PACK_MAGIC {
            return Err(FormatError::Corrupt {
                reason: "invalid pack header magic",
            });
        }
        let expected_crc = read_u32_le(buf, 44);
        let actual_crc = crc32c::crc32c(&buf[0..44]);
        if expected_crc != actual_crc {
            return Err(FormatError::ChecksumMismatch {
                context: "pack header",
            });
        }
        let format_version = read_u16_le(buf, 4);
        if format_version != FORMAT_VERSION {
            return Err(FormatError::UnsupportedVersion {
                found: format_version,
                expected: FORMAT_VERSION,
            });
        }
        let flags = read_u16_le(buf, 6);
        let required_features = read_u32_le(buf, 8);
        if required_features != 0 {
            return Err(FormatError::UnsupportedFeature {
                mask: required_features,
            });
        }
        if flags & !STATIC_PACK_FLAGS != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-static or unknown pack header flags",
            });
        }
        if flags & PACK_FLAG_ENCRYPTED != 0 {
            return Err(FormatError::EncryptionRequired);
        }
        let mut pack_id = [0u8; 16];
        pack_id.copy_from_slice(&buf[12..28]);
        let enc_envelope_offset = read_u64_le(buf, 28);
        let enc_envelope_len = read_u32_le(buf, 36);
        let reserved = read_u32_le(buf, 40);
        if reserved != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero reserved bytes in pack header",
            });
        }
        if enc_envelope_offset != 0 || enc_envelope_len != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero encryption envelope on unencrypted pack header",
            });
        }
        Ok(Self {
            format_version,
            flags,
            required_features,
            pack_id,
            enc_envelope_offset,
            enc_envelope_len,
            reserved,
        })
    }
}

/// 112-byte `.ctpk` Pack Postscript at the end of a pack file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackPostscript {
    /// Stored bytes of TOC including this 112-byte PackPostscript (`>= 112`).
    pub toc_stored_len: u32,
    /// Uncompressed byte length of the Pack TOC body.
    pub toc_raw_len: u32,
    /// Format version (`1`).
    pub format_version: u16,
    /// Pack flags.
    pub flags: u16,
    /// Required reader feature bitmask (`0` in v1).
    pub required_features: u32,
    /// 128-bit pack identifier.
    pub pack_id: [u8; 16],
    /// Number of [`FrameEntry`] records in TOC.
    pub frame_count: u32,
    /// Number of [`ChunkLoc`] records in TOC.
    pub chunk_count: u32,
    /// Absolute offset of compaction-only `[[u8; 16]; chunk_count]` hash table.
    pub hash_table_off: u64,
    /// Absolute offset of Trigram Skip section (`0` if absent).
    pub trigram_off: u64,
    /// Byte length of Trigram Skip section (`0` if absent).
    pub trigram_len: u32,
    /// Byte length of EdgeTable section (`0` if absent).
    pub edge_table_len: u32,
    /// Absolute offset of EdgeTable section (`0` if absent).
    pub edge_table_off: u64,
    /// Absolute offset of optional DictSection (`0` if absent).
    pub dict_off: u64,
    /// Byte length of optional DictSection (`0` if absent).
    pub dict_len: u32,
    /// Absolute offset of AEAD encryption envelope (`0` if `!ENCRYPTED`).
    pub enc_envelope_offset: u64,
    /// Byte length of AEAD encryption envelope (`0` if `!ENCRYPTED`).
    pub enc_envelope_len: u32,
    /// Byte length of `PB02` posting index section (`0` if absent).
    pub posting_len: u32,
    /// CRC-32C over stored Pack TOC body.
    pub toc_crc32c: u32,
}

impl PackPostscript {
    /// Encodes the 112-byte PackPostscript with CRC-32C and trailing magic `b"1KPC"`.
    pub fn encode(&self) -> [u8; PACK_POSTSCRIPT_LEN] {
        let mut buf = [0u8; PACK_POSTSCRIPT_LEN];
        buf[0..4].copy_from_slice(&self.toc_stored_len.to_le_bytes());
        buf[4..8].copy_from_slice(&self.toc_raw_len.to_le_bytes());
        buf[8..10].copy_from_slice(&self.format_version.to_le_bytes());
        buf[10..12].copy_from_slice(&self.flags.to_le_bytes());
        buf[12..16].copy_from_slice(&self.required_features.to_le_bytes());
        buf[16..32].copy_from_slice(&self.pack_id);
        buf[32..36].copy_from_slice(&self.frame_count.to_le_bytes());
        buf[36..40].copy_from_slice(&self.chunk_count.to_le_bytes());
        buf[40..48].copy_from_slice(&self.hash_table_off.to_le_bytes());
        buf[48..56].copy_from_slice(&self.trigram_off.to_le_bytes());
        buf[56..60].copy_from_slice(&self.trigram_len.to_le_bytes());
        buf[60..64].copy_from_slice(&self.edge_table_len.to_le_bytes());
        buf[64..72].copy_from_slice(&self.edge_table_off.to_le_bytes());
        buf[72..80].copy_from_slice(&self.dict_off.to_le_bytes());
        buf[80..84].copy_from_slice(&self.dict_len.to_le_bytes());
        buf[84..92].copy_from_slice(&self.enc_envelope_offset.to_le_bytes());
        buf[92..96].copy_from_slice(&self.enc_envelope_len.to_le_bytes());
        buf[96..100].copy_from_slice(&self.posting_len.to_le_bytes());
        buf[100..104].copy_from_slice(&self.toc_crc32c.to_le_bytes());
        let ps_crc = crc32c::crc32c(&buf[0..104]);
        buf[104..108].copy_from_slice(&ps_crc.to_le_bytes());
        buf[108..112].copy_from_slice(&PACK_POSTSCRIPT_MAGIC);
        buf
    }

    /// Decodes and validates a 112-byte `.ctpk` PackPostscript.
    pub fn decode(buf: &[u8]) -> Result<Self, FormatError> {
        if buf.len() != PACK_POSTSCRIPT_LEN {
            return Err(FormatError::Corrupt {
                reason: "invalid pack postscript length",
            });
        }
        if buf[108..112] != PACK_POSTSCRIPT_MAGIC {
            return Err(FormatError::Corrupt {
                reason: "invalid pack postscript magic",
            });
        }
        let expected_crc = read_u32_le(buf, 104);
        let actual_crc = crc32c::crc32c(&buf[0..104]);
        if expected_crc != actual_crc {
            return Err(FormatError::ChecksumMismatch {
                context: "pack postscript",
            });
        }
        let format_version = read_u16_le(buf, 8);
        if format_version != FORMAT_VERSION {
            return Err(FormatError::UnsupportedVersion {
                found: format_version,
                expected: FORMAT_VERSION,
            });
        }
        let flags = read_u16_le(buf, 10);
        let required_features = read_u32_le(buf, 12);
        if required_features != 0 {
            return Err(FormatError::UnsupportedFeature {
                mask: required_features,
            });
        }
        if flags & !KNOWN_PACK_FLAGS != 0 {
            return Err(FormatError::Corrupt {
                reason: "unknown pack postscript flags",
            });
        }
        if flags & PACK_FLAG_ENCRYPTED != 0 {
            return Err(FormatError::EncryptionRequired);
        }
        if (flags & PACK_FLAG_TOC_LZ4 != 0) && (flags & PACK_FLAG_TOC_ZSTD != 0) {
            return Err(FormatError::Corrupt {
                reason: "conflicting pack TOC compression flags",
            });
        }

        let toc_stored_len = read_u32_le(buf, 0);
        let toc_raw_len = read_u32_le(buf, 4);
        if (toc_stored_len as usize) < PACK_POSTSCRIPT_LEN {
            return Err(FormatError::Corrupt {
                reason: "toc_stored_len smaller than pack postscript",
            });
        }
        if (toc_stored_len as usize) > MAX_HOT_TAIL_BYTES
            || (toc_raw_len as usize) > MAX_HOT_TAIL_BYTES
        {
            return Err(FormatError::BoundsExceeded {
                reason: "pack TOC exceeds MAX_HOT_TAIL_BYTES",
            });
        }
        let stored_body_len = (toc_stored_len as usize) - PACK_POSTSCRIPT_LEN;
        let toc_compressed = flags & (PACK_FLAG_TOC_LZ4 | PACK_FLAG_TOC_ZSTD) != 0;
        if !toc_compressed && (toc_raw_len as usize) != stored_body_len {
            return Err(FormatError::Corrupt {
                reason: "uncompressed toc_raw_len mismatch",
            });
        }
        if toc_compressed {
            check_decompress_bounds(toc_raw_len as usize, stored_body_len, MAX_HOT_TAIL_BYTES)?;
        }

        let frame_count = read_u32_le(buf, 32);
        let chunk_count = read_u32_le(buf, 36);
        if (frame_count as usize) > MAX_PACK_FRAMES {
            return Err(FormatError::BoundsExceeded {
                reason: "frame_count exceeds MAX_PACK_FRAMES",
            });
        }
        if (chunk_count as usize) > MAX_PACK_CHUNKS {
            return Err(FormatError::BoundsExceeded {
                reason: "chunk_count exceeds MAX_PACK_CHUNKS",
            });
        }

        let min_frames_bytes = (frame_count as usize)
            .checked_mul(SOA_FRAME_ENTRY_MIN_BYTES)
            .ok_or(FormatError::BoundsExceeded {
                reason: "pack frame table size overflow",
            })?;
        let min_chunks_bytes = (chunk_count as usize)
            .checked_mul(SOA_CHUNK_LOC_MIN_BYTES)
            .ok_or(FormatError::BoundsExceeded {
                reason: "pack chunk table size overflow",
            })?;
        let min_toc_raw =
            min_frames_bytes
                .checked_add(min_chunks_bytes)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "pack TOC total size overflow",
                })?;
        if frame_count == 0 && chunk_count == 0 {
            if toc_raw_len != 0 {
                return Err(FormatError::Corrupt {
                    reason: "non-empty pack TOC for empty pack",
                });
            }
        } else if (toc_raw_len as usize) < min_toc_raw {
            return Err(FormatError::Corrupt {
                reason: "pack toc_raw_len smaller than minimum SoA size",
            });
        }

        let mut pack_id = [0u8; 16];
        pack_id.copy_from_slice(&buf[16..32]);
        let hash_table_off = read_u64_le(buf, 40);
        let trigram_off = read_u64_le(buf, 48);
        let trigram_len = read_u32_le(buf, 56);
        let edge_table_len = read_u32_le(buf, 60);
        let edge_table_off = read_u64_le(buf, 64);
        let dict_off = read_u64_le(buf, 72);
        let dict_len = read_u32_le(buf, 80);
        let enc_envelope_offset = read_u64_le(buf, 84);
        let enc_envelope_len = read_u32_le(buf, 92);
        let posting_len = read_u32_le(buf, 96);
        let toc_crc32c = read_u32_le(buf, 100);

        if enc_envelope_offset != 0 || enc_envelope_len != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero encryption envelope on unencrypted pack postscript",
            });
        }
        if chunk_count == 0 && hash_table_off != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero hash_table_off when chunk_count is 0",
            });
        }
        if trigram_len == 0 && trigram_off != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero trigram_off when trigram_len is 0",
            });
        }
        if edge_table_len == 0 && edge_table_off != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero edge_table_off when edge_table_len is 0",
            });
        }
        if chunk_count == 0 && edge_table_len != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero edge_table_len when chunk_count is 0",
            });
        }
        if dict_len == 0 && dict_off != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero dict_off when dict_len is 0",
            });
        }
        if (dict_len as usize) > MAX_PACK_DICT_BYTES + 1024 {
            return Err(FormatError::BoundsExceeded {
                reason: "pack dict_len exceeds MAX_PACK_DICT_BYTES + 1024",
            });
        }
        if (trigram_len as usize) > MAX_BLOOM_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "pack trigram_len exceeds MAX_BLOOM_BYTES",
            });
        }
        if (edge_table_len as usize) > max_edge_table_stored_bytes(chunk_count as usize) {
            return Err(FormatError::BoundsExceeded {
                reason: "pack edge_table_len exceeds maximum for chunk_count",
            });
        }
        if (posting_len as usize) > MAX_POSTING_INDEX_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "pack posting_len exceeds MAX_POSTING_INDEX_BYTES",
            });
        }
        if ((flags & PACK_FLAG_HAS_POSTING) != 0) != (posting_len > 0) {
            return Err(FormatError::Corrupt {
                reason: "pack HAS_POSTING flag mismatch with posting_len",
            });
        }
        if (posting_len > 0) != (trigram_len > 0) {
            return Err(FormatError::Corrupt {
                reason: "pack trigram_len and posting_len must both be zero or both non-zero",
            });
        }

        Ok(Self {
            toc_stored_len,
            toc_raw_len,
            format_version,
            flags,
            required_features,
            pack_id,
            frame_count,
            chunk_count,
            hash_table_off,
            trigram_off,
            trigram_len,
            edge_table_len,
            edge_table_off,
            dict_off,
            dict_len,
            enc_envelope_offset,
            enc_envelope_len,
            posting_len,
            toc_crc32c,
        })
    }
}

/// 56-byte Column Directory Entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnDirEntry {
    /// Physical column index (`0..num_phys_cols`).
    pub phys_col_id: u16,
    /// Logical column index (`0..num_logical_cols`).
    pub logical_col_id: u16,
    /// PAX locality group.
    pub locality_group: LocalityGroup,
    /// Column flags (`COL_FLAG_*`).
    pub col_flags: u8,
    /// Reserved (`0`).
    pub reserved: u16,
    /// Number of mini-blocks for this column.
    pub num_blocks: u32,
    /// Starting index in the global `BlockEntry` array.
    pub first_block_idx: u32,
    /// Dictionary offset (Hot-Tail-relative if `COL_FLAG_DICT_IN_HOT_TAIL`, else file-absolute).
    pub dict_offset: u64,
    /// Dictionary byte length (`0` if none).
    pub dict_len: u32,
    /// Number of entries in dictionary.
    pub dict_entry_count: u32,
    /// Bloom offset (Hot-Tail-relative if `COL_FLAG_BLOOM_IN_HOT_TAIL`, else file-absolute).
    pub bloom_offset: u64,
    /// Bloom byte length (`0` if none).
    pub bloom_len: u32,
    /// Total nulls across all row groups in this column.
    pub null_count_total: u32,
    /// File-absolute offset of narrow-column trigram section (`0` if none).
    pub trigram_offset: u64,
}

impl ColumnDirEntry {
    /// Encodes a 56-byte [`ColumnDirEntry`].
    pub fn encode(&self) -> [u8; COLUMN_DIR_ENTRY_LEN] {
        let mut buf = [0u8; COLUMN_DIR_ENTRY_LEN];
        buf[0..2].copy_from_slice(&self.phys_col_id.to_le_bytes());
        buf[2..4].copy_from_slice(&self.logical_col_id.to_le_bytes());
        buf[4] = self.locality_group as u8;
        buf[5] = self.col_flags;
        buf[6..8].copy_from_slice(&self.reserved.to_le_bytes());
        buf[8..12].copy_from_slice(&self.num_blocks.to_le_bytes());
        buf[12..16].copy_from_slice(&self.first_block_idx.to_le_bytes());
        buf[16..24].copy_from_slice(&self.dict_offset.to_le_bytes());
        buf[24..28].copy_from_slice(&self.dict_len.to_le_bytes());
        buf[28..32].copy_from_slice(&self.dict_entry_count.to_le_bytes());
        buf[32..40].copy_from_slice(&self.bloom_offset.to_le_bytes());
        buf[40..44].copy_from_slice(&self.bloom_len.to_le_bytes());
        buf[44..48].copy_from_slice(&self.null_count_total.to_le_bytes());
        buf[48..56].copy_from_slice(&self.trigram_offset.to_le_bytes());
        buf
    }

    /// Decodes a 56-byte [`ColumnDirEntry`].
    pub fn decode(buf: &[u8]) -> Result<Self, FormatError> {
        if buf.len() != COLUMN_DIR_ENTRY_LEN {
            return Err(FormatError::Corrupt {
                reason: "invalid column directory entry length",
            });
        }
        let dict_len = read_u32_le(buf, 24);
        if (dict_len as usize) > MAX_DICT_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "column dict_len exceeds MAX_DICT_BYTES",
            });
        }
        let bloom_len = read_u32_le(buf, 40);
        if (bloom_len as usize) > MAX_BLOOM_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "column bloom_len exceeds MAX_BLOOM_BYTES",
            });
        }
        let col_flags = buf[5];
        // All 8 bits of `col_flags` are currently allocated in `KNOWN_COL_FLAGS` (0xFF).
        let _ = KNOWN_COL_FLAGS;
        let reserved = read_u16_le(buf, 6);
        if reserved != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero reserved bytes in column directory entry",
            });
        }
        Ok(Self {
            phys_col_id: read_u16_le(buf, 0),
            logical_col_id: read_u16_le(buf, 2),
            locality_group: LocalityGroup::from_u8(buf[4])?,
            col_flags,
            reserved,
            num_blocks: read_u32_le(buf, 8),
            first_block_idx: read_u32_le(buf, 12),
            dict_offset: read_u64_le(buf, 16),
            dict_len,
            dict_entry_count: read_u32_le(buf, 28),
            bloom_offset: read_u64_le(buf, 32),
            bloom_len,
            null_count_total: read_u32_le(buf, 44),
            trigram_offset: read_u64_le(buf, 48),
        })
    }
}

/// Row-Group Directory Entry (stored as columnar SoA in Hot Tail).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowGroupEntry {
    /// Starting global row index in file.
    pub first_row: u32,
    /// Number of rows in this row group (`<= MAX_ROW_GROUP_SIZE`).
    pub row_count: u32,
    /// Absolute offset of Core locality group slice.
    pub core_offset: u64,
    /// Byte length of Core locality group slice.
    pub core_len: u32,
    /// Byte length of WideRow locality group slice.
    pub wide_len: u32,
    /// Absolute offset of WideRow locality group slice (`== core_offset + core_len`).
    pub wide_offset: u64,
    /// Absolute offset of local L0 payload frames (`0` in `L1Compact`).
    pub l0_payload_offset: u64,
    /// Byte length of local L0 payload frames (`0` in `L1Compact`).
    pub l0_payload_len: u32,
    /// Row-group flags (`0` in v1).
    pub rg_flags: u32,
    /// Exact byte length of the L0P2 directory prefix (`16 + frames*16 + chunks*12`,
    /// equal to `L0PayloadDir`'s `frame_blooms_off`) when `l0_payload_len > 0`, else `0`.
    pub l0_dir_len: u32,
    /// Bitmask of external `pack_idx` values referenced by this RG:
    /// bits `0..63` correspond to `pack_idx 0..63`; bit `63` is the conservative overflow
    /// sentinel set whenever any referenced `pack_idx >= 63` (or `u64::MAX` when unknown).
    pub pack_mask: u64,
}

impl RowGroupEntry {
    /// Returns `true` if this row group may reference external pack `pack_idx`.
    #[inline]
    pub fn may_ref_pack(&self, pack_idx: usize) -> bool {
        if pack_idx < 63 {
            (self.pack_mask & (1u64 << pack_idx)) != 0
        } else {
            (self.pack_mask & (1u64 << 63)) != 0
        }
    }
}

/// Mini-Block Directory Entry (including inline 16-byte min/max zone map).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct BlockEntry {
    /// Starting row index relative to the file.
    pub first_row: u32,
    /// Number of rows in this mini-block (`<= MAX_MINI_BLOCK_SIZE`).
    pub row_count: u16,
    /// Number of null rows (`<= row_count`).
    pub null_count: u16,
    /// File-absolute byte offset (`0` for inline `Const`/`ConstNull`).
    pub offset: u64,
    /// Stored byte length in data region (`0` for inline `Const`/`ConstNull`).
    pub stored_len: u32,
    /// Uncompressed block body length.
    pub raw_len: u32,
    /// Block encoding.
    pub encoding: Encoding,
    /// Block compression codec.
    pub codec: Codec,
    /// Block flags (`BLOCK_FLAG_*`).
    pub block_flags: u8,
    /// Active prefix length of `min_inline` (`0..=16`).
    pub min_inline_len: u8,
    /// Active prefix length of `max_inline` (`0..=16`).
    pub max_inline_len: u8,
    /// Extended block flags (`KNOWN_BLOCK_EXT_FLAGS`).
    pub ext_flags: u8,
    /// Reserved (`[0; 2]`).
    pub reserved: [u8; 2],
    /// Inline lower bound / constant payload (`0..min_inline_len`).
    pub min_inline: [u8; 16],
    /// Inline upper bound (`0..max_inline_len`).
    pub max_inline: [u8; 16],
}

impl fmt::Debug for BlockEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockEntry")
            .field("first_row", &self.first_row)
            .field("row_count", &self.row_count)
            .field("null_count", &self.null_count)
            .field("offset", &self.offset)
            .field("stored_len", &self.stored_len)
            .field("raw_len", &self.raw_len)
            .field("encoding", &self.encoding)
            .field("codec", &self.codec)
            .field("block_flags", &self.block_flags)
            .field("min_inline_len", &self.min_inline_len)
            .field("max_inline_len", &self.max_inline_len)
            .field("ext_flags", &self.ext_flags)
            .finish()
    }
}

impl BlockEntry {
    /// Returns the framed byte prefix length for a `PAYLOAD_REFS_MODE_SPLIT_INLINE` block,
    /// or `None` if this block is not a split-inline `PayloadRefs` block.
    pub(crate) fn payload_split_inline_prefix_len(&self) -> Result<Option<u32>, FormatError> {
        if self.encoding != Encoding::PayloadRefs
            || (self.block_flags & BLOCK_FLAG_MIN_MAX_VALID) != 0
            || self.min_inline[0..4] == [0; 4]
        {
            return Ok(None);
        }
        let prefix_len = u32::from_le_bytes([
            self.min_inline[0],
            self.min_inline[1],
            self.min_inline[2],
            self.min_inline[3],
        ]);
        let max_prefix = BLOCK_FRAME_HEADER_LEN.saturating_add(self.stored_len as usize);
        if self.codec != Codec::None
            || (self.block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS) != 0
            || self.min_inline_len != 0
            || self.min_inline[4..16] != [0; 12]
            || self.raw_len != self.stored_len
            || (prefix_len as usize) < SPLIT_INLINE_MIN_PREFIX_LEN
            || (prefix_len as usize) > max_prefix
        {
            return Err(FormatError::Corrupt {
                reason: "invalid split-inline prefix_len in block entry",
            });
        }
        Ok(Some(prefix_len))
    }
}

fn write_varint_u64(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

fn write_varint_u32(buf: &mut Vec<u8>, v: u32) {
    write_varint_u64(buf, u64::from(v));
}

fn read_varint_u64(buf: &[u8], pos: &mut usize) -> Result<u64, FormatError> {
    let mut res: u64 = 0;
    let mut shift: u32 = 0;
    for _ in 0..10 {
        let &b = buf.get(*pos).ok_or(FormatError::Corrupt {
            reason: "truncated varint in SoA directory",
        })?;
        *pos += 1;
        let low = u64::from(b & 0x7F);
        if shift == 63 && low > 1 {
            return Err(FormatError::Corrupt {
                reason: "varint overflow in SoA directory",
            });
        }
        res |= low << shift;
        if b & 0x80 == 0 {
            return Ok(res);
        }
        shift += 7;
    }
    Err(FormatError::Corrupt {
        reason: "overlong varint in SoA directory",
    })
}

fn read_varint_u32(buf: &[u8], pos: &mut usize) -> Result<u32, FormatError> {
    let v = read_varint_u64(buf, pos)?;
    u32::try_from(v).map_err(|_| FormatError::Corrupt {
        reason: "u32 varint overflow in SoA directory",
    })
}

fn read_varint_u16(buf: &[u8], pos: &mut usize) -> Result<u16, FormatError> {
    let v = read_varint_u64(buf, pos)?;
    u16::try_from(v).map_err(|_| FormatError::Corrupt {
        reason: "u16 varint overflow in SoA directory",
    })
}

fn read_soa_u8_col<'a>(
    body: &'a [u8],
    pos: &mut usize,
    count: usize,
) -> Result<&'a [u8], FormatError> {
    let end = pos.checked_add(count).ok_or(FormatError::BoundsExceeded {
        reason: "SoA directory column offset overflow",
    })?;
    let slice = body.get(*pos..end).ok_or(FormatError::Corrupt {
        reason: "truncated SoA directory column",
    })?;
    *pos = end;
    Ok(slice)
}

/// Encodes `entries` into a self-framed columnar SoA row-group directory (`[body_len: u32 LE] || body`).
pub fn encode_rg_dir_soa(entries: &[RowGroupEntry]) -> Result<Vec<u8>, FormatError> {
    if entries.len() > MAX_ROW_GROUPS {
        return Err(FormatError::BoundsExceeded {
            reason: "num_row_groups exceeds MAX_ROW_GROUPS",
        });
    }
    let mut buf = Vec::with_capacity(SOA_DIR_HEADER_LEN + entries.len() * 16);
    buf.resize(SOA_DIR_HEADER_LEN, 0);
    if !entries.is_empty() {
        // 1. first_row (delta-zigzag from 0i64)
        let mut prev_first = 0i64;
        for e in entries {
            let cur = i64::from(e.first_row);
            write_varint_u64(&mut buf, zigzag_encode_i64(cur - prev_first));
            prev_first = cur;
        }
        // 2. row_count
        for e in entries {
            write_varint_u32(&mut buf, e.row_count);
        }
        // 3. core_offset (delta-zigzag from 0u64)
        let mut prev_core = 0u64;
        for e in entries {
            write_varint_u64(
                &mut buf,
                zigzag_encode_i64(e.core_offset.wrapping_sub(prev_core) as i64),
            );
            prev_core = e.core_offset;
        }
        // 4. core_len
        for e in entries {
            write_varint_u32(&mut buf, e.core_len);
        }
        // 5. wide_len
        for e in entries {
            write_varint_u32(&mut buf, e.wide_len);
        }
        // 6. wide_off_delta
        for e in entries {
            let expected = e.core_offset.wrapping_add(u64::from(e.core_len));
            write_varint_u64(
                &mut buf,
                zigzag_encode_i64(e.wide_offset.wrapping_sub(expected) as i64),
            );
        }
        // 7. l0_payload_offset (delta-zigzag from 0u64)
        let mut prev_l0 = 0u64;
        for e in entries {
            write_varint_u64(
                &mut buf,
                zigzag_encode_i64(e.l0_payload_offset.wrapping_sub(prev_l0) as i64),
            );
            prev_l0 = e.l0_payload_offset;
        }
        // 8. l0_payload_len
        for e in entries {
            write_varint_u32(&mut buf, e.l0_payload_len);
        }
        // 9. l0_dir_len
        for e in entries {
            write_varint_u32(&mut buf, e.l0_dir_len);
        }
        // 10. rg_flags
        for e in entries {
            write_varint_u32(&mut buf, e.rg_flags);
        }
        // 11. pack_mask
        for e in entries {
            write_varint_u64(&mut buf, e.pack_mask);
        }
    }
    let body_len =
        u32::try_from(buf.len() - SOA_DIR_HEADER_LEN).map_err(|_| FormatError::BoundsExceeded {
            reason: "SoA row group directory exceeds u32",
        })?;
    buf[..SOA_DIR_HEADER_LEN].copy_from_slice(&body_len.to_le_bytes());
    Ok(buf)
}

/// Decodes `expected_count` entries from a self-framed columnar SoA row-group directory prefix in `buf`.
pub fn decode_rg_dir_soa(
    buf: &[u8],
    expected_count: usize,
) -> Result<Vec<RowGroupEntry>, FormatError> {
    if expected_count > MAX_ROW_GROUPS {
        return Err(FormatError::BoundsExceeded {
            reason: "num_row_groups exceeds MAX_ROW_GROUPS",
        });
    }
    if buf.len() < SOA_DIR_HEADER_LEN {
        return Err(FormatError::Corrupt {
            reason: "truncated SoA row group directory header",
        });
    }
    let body_len = read_u32_le(buf, 0) as usize;
    if body_len > buf.len() - SOA_DIR_HEADER_LEN {
        return Err(FormatError::Corrupt {
            reason: "SoA row group directory length exceeds buffer",
        });
    }
    let min_body = expected_count
        .checked_mul(SOA_RG_DIR_MIN_ENTRY_BYTES)
        .ok_or(FormatError::BoundsExceeded {
            reason: "row group directory byte length overflow",
        })?;
    if body_len < min_body {
        return Err(FormatError::Corrupt {
            reason: "SoA row group directory smaller than minimum entry bytes",
        });
    }
    let body = &buf[SOA_DIR_HEADER_LEN..SOA_DIR_HEADER_LEN + body_len];
    if expected_count == 0 {
        if !body.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in SoA row group directory",
            });
        }
        return Ok(Vec::new());
    }

    let mut out = vec![
        RowGroupEntry {
            first_row: 0,
            row_count: 0,
            core_offset: 0,
            core_len: 0,
            wide_len: 0,
            wide_offset: 0,
            l0_payload_offset: 0,
            l0_payload_len: 0,
            rg_flags: 0,
            l0_dir_len: 0,
            pack_mask: 0,
        };
        expected_count
    ];
    let mut pos = 0usize;

    // 1. first_row
    let mut prev_first = 0i64;
    for e in &mut out {
        let d = zigzag_decode_i64(read_varint_u64(body, &mut pos)?);
        let next = prev_first.checked_add(d).ok_or(FormatError::Corrupt {
            reason: "row group first_row delta overflow",
        })?;
        e.first_row = u32::try_from(next).map_err(|_| FormatError::Corrupt {
            reason: "row group first_row out of u32 range",
        })?;
        prev_first = next;
    }
    // 2. row_count
    for e in &mut out {
        let rc = read_varint_u32(body, &mut pos)?;
        if (rc as usize) > MAX_ROW_GROUP_SIZE {
            return Err(FormatError::BoundsExceeded {
                reason: "row group row_count exceeds MAX_ROW_GROUP_SIZE",
            });
        }
        e.row_count = rc;
    }
    // 3. core_offset
    let mut prev_core = 0u64;
    for e in &mut out {
        let d = zigzag_decode_i64(read_varint_u64(body, &mut pos)?) as u64;
        let cur = prev_core.wrapping_add(d);
        e.core_offset = cur;
        prev_core = cur;
    }
    // 4. core_len
    for e in &mut out {
        e.core_len = read_varint_u32(body, &mut pos)?;
    }
    // 5. wide_len
    for e in &mut out {
        e.wide_len = read_varint_u32(body, &mut pos)?;
    }
    // 6. wide_off_delta
    for e in &mut out {
        let d = zigzag_decode_i64(read_varint_u64(body, &mut pos)?) as u64;
        let expected_wide = e.core_offset.checked_add(u64::from(e.core_len)).ok_or(
            FormatError::BoundsExceeded {
                reason: "row group core_offset + core_len overflow",
            },
        )?;
        let wide_offset = expected_wide.wrapping_add(d);
        if wide_offset != expected_wide {
            return Err(FormatError::Corrupt {
                reason: "row group wide_offset not contiguous with core_offset + core_len",
            });
        }
        e.wide_offset = wide_offset;
    }
    // 7. l0_payload_offset
    let mut prev_l0 = 0u64;
    for e in &mut out {
        let d = zigzag_decode_i64(read_varint_u64(body, &mut pos)?) as u64;
        let cur = prev_l0.wrapping_add(d);
        e.l0_payload_offset = cur;
        prev_l0 = cur;
    }
    // 8. l0_payload_len
    for e in &mut out {
        e.l0_payload_len = read_varint_u32(body, &mut pos)?;
    }
    // 9. l0_dir_len
    for e in &mut out {
        e.l0_dir_len = read_varint_u32(body, &mut pos)?;
    }
    // 10. rg_flags
    for e in &mut out {
        let f = read_varint_u32(body, &mut pos)?;
        if f != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero row group flags",
            });
        }
        e.rg_flags = f;
    }
    // 11. pack_mask
    for e in &mut out {
        e.pack_mask = read_varint_u64(body, &mut pos)?;
    }

    if pos != body.len() {
        return Err(FormatError::Corrupt {
            reason: "trailing bytes in SoA row group directory",
        });
    }
    Ok(out)
}

/// Encodes `entries` into a self-framed columnar SoA block directory (`[body_len: u32 LE] || body`).
pub fn encode_block_dir_soa(entries: &[BlockEntry]) -> Result<Vec<u8>, FormatError> {
    if entries.len() > MAX_TOTAL_BLOCKS {
        return Err(FormatError::BoundsExceeded {
            reason: "total_blocks exceeds MAX_TOTAL_BLOCKS",
        });
    }
    for e in entries {
        if e.min_inline_len > 16 || e.max_inline_len > 16 {
            return Err(FormatError::Corrupt {
                reason: "inline zone-map length exceeds 16 bytes",
            });
        }
        if e.stored_len == 0 && e.offset != 0 {
            return Err(FormatError::Corrupt {
                reason: "non-zero block offset when stored_len is 0",
            });
        }
    }

    let mut buf = Vec::with_capacity(SOA_DIR_HEADER_LEN + entries.len() * 16);
    buf.resize(SOA_DIR_HEADER_LEN, 0);
    if !entries.is_empty() {
        // 1. first_row (delta-zigzag from 0i64)
        let mut prev_first = 0i64;
        for e in entries {
            let cur = i64::from(e.first_row);
            write_varint_u64(&mut buf, zigzag_encode_i64(cur - prev_first));
            prev_first = cur;
        }
        // 2. row_count
        for e in entries {
            write_varint_u32(&mut buf, u32::from(e.row_count));
        }
        // 3. null_count
        for e in entries {
            write_varint_u32(&mut buf, u32::from(e.null_count));
        }
        // 4. stored_len
        for e in entries {
            write_varint_u32(&mut buf, e.stored_len);
        }
        // 5. raw_len
        for e in entries {
            write_varint_u32(&mut buf, e.raw_len);
        }
        // 6. offset (only for stored_len > 0, delta-zigzag from 0u64)
        let mut prev_off = 0u64;
        for e in entries {
            if e.stored_len > 0 {
                write_varint_u64(
                    &mut buf,
                    zigzag_encode_i64(e.offset.wrapping_sub(prev_off) as i64),
                );
                prev_off = e.offset;
            }
        }
        // 7. encoding
        for e in entries {
            buf.push(e.encoding as u8);
        }
        // 8. codec
        for e in entries {
            buf.push(e.codec as u8);
        }
        // 9. block_flags
        for e in entries {
            buf.push(e.block_flags);
        }
        // 10. ext_flags
        for e in entries {
            buf.push(e.ext_flags);
        }
        // 11. min_inline_len
        for e in entries {
            buf.push(e.min_inline_len);
        }
        // 12. max_inline_len
        for e in entries {
            buf.push(e.max_inline_len);
        }
        // 13. min_inline_blob (strictly keyed on min_inline_len)
        for e in entries {
            buf.extend_from_slice(&e.min_inline[..usize::from(e.min_inline_len)]);
        }
        // 14. max_inline_blob (strictly keyed on max_inline_len)
        for e in entries {
            buf.extend_from_slice(&e.max_inline[..usize::from(e.max_inline_len)]);
        }
        // 15. split_prefixes for split-inline PayloadRefs blocks where min_inline_len == 0
        for e in entries {
            if e.encoding == Encoding::PayloadRefs
                && (e.block_flags & BLOCK_FLAG_MIN_MAX_VALID) == 0
                && e.min_inline_len == 0
            {
                let prefix = u32::from_le_bytes([
                    e.min_inline[0],
                    e.min_inline[1],
                    e.min_inline[2],
                    e.min_inline[3],
                ]);
                write_varint_u32(&mut buf, prefix);
            }
        }
    }
    let body_len =
        u32::try_from(buf.len() - SOA_DIR_HEADER_LEN).map_err(|_| FormatError::BoundsExceeded {
            reason: "SoA block directory exceeds u32",
        })?;
    buf[..SOA_DIR_HEADER_LEN].copy_from_slice(&body_len.to_le_bytes());
    Ok(buf)
}

/// Decodes `expected_count` entries from a self-framed columnar SoA block directory prefix in `buf`.
pub fn decode_block_dir_soa(
    buf: &[u8],
    expected_count: usize,
) -> Result<Vec<BlockEntry>, FormatError> {
    if expected_count > MAX_TOTAL_BLOCKS {
        return Err(FormatError::BoundsExceeded {
            reason: "total_blocks exceeds MAX_TOTAL_BLOCKS",
        });
    }
    if buf.len() < SOA_DIR_HEADER_LEN {
        return Err(FormatError::Corrupt {
            reason: "truncated SoA block directory header",
        });
    }
    let body_len = read_u32_le(buf, 0) as usize;
    if body_len > buf.len() - SOA_DIR_HEADER_LEN {
        return Err(FormatError::Corrupt {
            reason: "SoA block directory length exceeds buffer",
        });
    }
    let min_body = expected_count
        .checked_mul(SOA_BLOCK_DIR_MIN_ENTRY_BYTES)
        .ok_or(FormatError::BoundsExceeded {
            reason: "block directory byte length overflow",
        })?;
    if body_len < min_body {
        return Err(FormatError::Corrupt {
            reason: "SoA block directory smaller than minimum entry bytes",
        });
    }
    let body = &buf[SOA_DIR_HEADER_LEN..SOA_DIR_HEADER_LEN + body_len];
    if expected_count == 0 {
        if !body.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "trailing bytes in SoA block directory",
            });
        }
        return Ok(Vec::new());
    }

    let mut out = vec![
        BlockEntry {
            first_row: 0,
            row_count: 0,
            null_count: 0,
            offset: 0,
            stored_len: 0,
            raw_len: 0,
            encoding: Encoding::Plain,
            codec: Codec::None,
            block_flags: 0,
            min_inline_len: 0,
            max_inline_len: 0,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: [0; 16],
            max_inline: [0; 16],
        };
        expected_count
    ];
    let mut pos = 0usize;

    // 1. first_row
    let mut prev_first = 0i64;
    for e in &mut out {
        let d = zigzag_decode_i64(read_varint_u64(body, &mut pos)?);
        let next = prev_first.checked_add(d).ok_or(FormatError::Corrupt {
            reason: "block first_row delta overflow",
        })?;
        e.first_row = u32::try_from(next).map_err(|_| FormatError::Corrupt {
            reason: "block first_row out of u32 range",
        })?;
        prev_first = next;
    }
    // 2. row_count
    for e in &mut out {
        e.row_count = read_varint_u16(body, &mut pos)?;
    }
    // 3. null_count
    for e in &mut out {
        let nc = read_varint_u16(body, &mut pos)?;
        if nc > e.row_count {
            return Err(FormatError::Corrupt {
                reason: "mini-block null_count exceeds row_count",
            });
        }
        e.null_count = nc;
    }
    // 4. stored_len
    for e in &mut out {
        let sl = read_varint_u32(body, &mut pos)?;
        if (sl as usize) > MAX_BLOCK_RAW_BYTES + 1024 {
            return Err(FormatError::BoundsExceeded {
                reason: "mini-block stored_len exceeds MAX_BLOCK_RAW_BYTES + 1024",
            });
        }
        e.stored_len = sl;
    }
    // 5. raw_len
    for e in &mut out {
        let rl = read_varint_u32(body, &mut pos)?;
        if (rl as usize) > MAX_BLOCK_RAW_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "mini-block raw_len exceeds MAX_BLOCK_RAW_BYTES",
            });
        }
        e.raw_len = rl;
    }
    // 6. offset (present iff stored_len > 0)
    let mut prev_off = 0u64;
    for e in &mut out {
        if e.stored_len > 0 {
            let d = zigzag_decode_i64(read_varint_u64(body, &mut pos)?) as u64;
            let cur = prev_off.wrapping_add(d);
            e.offset = cur;
            prev_off = cur;
        }
    }
    // 7. encoding
    for (e, &b) in out
        .iter_mut()
        .zip(read_soa_u8_col(body, &mut pos, expected_count)?)
    {
        e.encoding = Encoding::from_u8(b)?;
    }
    // 8. codec
    for (e, &b) in out
        .iter_mut()
        .zip(read_soa_u8_col(body, &mut pos, expected_count)?)
    {
        e.codec = Codec::from_u8(b)?;
    }
    // 9. block_flags
    // All 8 bits of `block_flags` are currently allocated in `KNOWN_BLOCK_FLAGS` (0xFF).
    let _ = KNOWN_BLOCK_FLAGS;
    for (e, &block_flags) in out
        .iter_mut()
        .zip(read_soa_u8_col(body, &mut pos, expected_count)?)
    {
        if (block_flags & BLOCK_FLAG_FSST_SUBCHUNKED) != 0 && e.encoding != Encoding::Fsst {
            return Err(FormatError::Corrupt {
                reason: "BLOCK_FLAG_FSST_SUBCHUNKED set on non-Fsst encoding",
            });
        }
        if (block_flags & BLOCK_FLAG_PLAIN_SUBCHUNKED) != 0
            && (e.encoding != Encoding::Plain || e.codec != Codec::None)
        {
            return Err(FormatError::Corrupt {
                reason: "BLOCK_FLAG_PLAIN_SUBCHUNKED requires Plain encoding with Codec::None",
            });
        }
        if (block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS) != 0 && e.encoding != Encoding::PayloadRefs
        {
            return Err(FormatError::Corrupt {
                reason: "BLOCK_FLAG_NO_INLINE_PAYLOADS set on non-PayloadRefs encoding",
            });
        }
        e.block_flags = block_flags;
    }
    // 10. ext_flags
    for (e, &ext_flags) in out
        .iter_mut()
        .zip(read_soa_u8_col(body, &mut pos, expected_count)?)
    {
        if (ext_flags & !KNOWN_BLOCK_EXT_FLAGS) != 0 {
            return Err(FormatError::Corrupt {
                reason: "unknown ext_flags in block directory entry",
            });
        }
        e.ext_flags = ext_flags;
    }
    // 11. min_inline_len
    for (e, &n) in out
        .iter_mut()
        .zip(read_soa_u8_col(body, &mut pos, expected_count)?)
    {
        if n > 16 {
            return Err(FormatError::Corrupt {
                reason: "inline zone-map length exceeds 16 bytes",
            });
        }
        e.min_inline_len = n;
    }
    // 12. max_inline_len
    for (e, &n) in out
        .iter_mut()
        .zip(read_soa_u8_col(body, &mut pos, expected_count)?)
    {
        if n > 16 {
            return Err(FormatError::Corrupt {
                reason: "inline zone-map length exceeds 16 bytes",
            });
        }
        e.max_inline_len = n;
    }
    // 13. min_inline_blob
    for e in &mut out {
        let n = usize::from(e.min_inline_len);
        if n > 0 {
            let end = pos.checked_add(n).ok_or(FormatError::BoundsExceeded {
                reason: "SoA min_inline_blob offset overflow",
            })?;
            let slice = body.get(pos..end).ok_or(FormatError::Corrupt {
                reason: "truncated SoA min_inline_blob",
            })?;
            e.min_inline[..n].copy_from_slice(slice);
            pos = end;
        }
    }
    // 14. max_inline_blob
    for e in &mut out {
        let n = usize::from(e.max_inline_len);
        if n > 0 {
            let end = pos.checked_add(n).ok_or(FormatError::BoundsExceeded {
                reason: "SoA max_inline_blob offset overflow",
            })?;
            let slice = body.get(pos..end).ok_or(FormatError::Corrupt {
                reason: "truncated SoA max_inline_blob",
            })?;
            e.max_inline[..n].copy_from_slice(slice);
            pos = end;
        }
    }
    // 15. split_prefixes
    for e in &mut out {
        if e.encoding == Encoding::PayloadRefs
            && (e.block_flags & BLOCK_FLAG_MIN_MAX_VALID) == 0
            && e.min_inline_len == 0
        {
            let prefix = read_varint_u32(body, &mut pos)?;
            e.min_inline[0..4].copy_from_slice(&prefix.to_le_bytes());
        }
    }

    if pos != body.len() {
        return Err(FormatError::Corrupt {
            reason: "trailing bytes in SoA block directory",
        });
    }
    for e in &out {
        e.payload_split_inline_prefix_len()?;
    }
    Ok(out)
}

/// `.ctpk` Pack Frame Directory Entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameEntry {
    /// Absolute offset of the `PF` frame in the `.ctpk` file.
    pub offset: u64,
    /// Stored payload byte length (excluding the 16-byte `PF` header).
    pub stored_len: u32,
    /// Uncompressed frame payload bytes.
    pub raw_len: u32,
    /// Frame compression codec.
    pub codec: Codec,
    /// Frame flags (`PACK_FRAME_FLAG_*`).
    pub flags: u8,
    /// Dictionary ID if `PACK_FRAME_FLAG_USES_DICT` is set.
    pub dict_id: u16,
    /// First chunk ID inside this frame.
    pub first_chunk_id: u32,
    /// Number of consecutive chunks stored in this frame.
    pub chunk_count: u32,
    /// Offset of this frame's trigram filter within TrigramSkipSection.
    pub filter_off: u32,
    /// Byte length of this frame's trigram filter (`0` if omitted).
    pub filter_len: u32,
    /// Header-inclusive CRC-32C over `PF` header prefix `[0..12]` and compressed payload.
    pub crc32c: u32,
}

/// Encodes `.ctpk` Pack TOC `frames` and `chunks` as a columnar SoA delta/varint body.
pub fn encode_pack_toc_soa(
    frames: &[FrameEntry],
    chunks: &[ChunkLoc],
) -> Result<Vec<u8>, FormatError> {
    if frames.len() > MAX_PACK_FRAMES {
        return Err(FormatError::BoundsExceeded {
            reason: "frame_count exceeds MAX_PACK_FRAMES",
        });
    }
    if chunks.len() > MAX_PACK_CHUNKS {
        return Err(FormatError::BoundsExceeded {
            reason: "chunk_count exceeds MAX_PACK_CHUNKS",
        });
    }
    if frames.is_empty() && chunks.is_empty() {
        return Ok(Vec::new());
    }

    let cap = frames
        .len()
        .saturating_mul(16)
        .saturating_add(chunks.len().saturating_mul(4));
    let mut buf = Vec::with_capacity(cap);

    if !frames.is_empty() {
        // 1. stored_len
        for f in frames {
            write_varint_u32(&mut buf, f.stored_len);
        }
        // 2. offset (zigzag delta from expected contiguous frame offset)
        let mut expected_off = PACK_HEADER_LEN as u64;
        for f in frames {
            write_varint_u64(
                &mut buf,
                zigzag_encode_i64(f.offset.wrapping_sub(expected_off) as i64),
            );
            expected_off = f
                .offset
                .wrapping_add(PACK_FRAME_HEADER_LEN as u64)
                .wrapping_add(u64::from(f.stored_len));
        }
        // 3. raw_len
        for f in frames {
            write_varint_u32(&mut buf, f.raw_len);
        }
        // 4. codec
        for f in frames {
            buf.push(f.codec as u8);
        }
        // 5. flags
        for f in frames {
            buf.push(f.flags);
        }
        // 6. dict_id
        for f in frames {
            write_varint_u32(&mut buf, u32::from(f.dict_id));
        }
        // 7. chunk_count
        for f in frames {
            write_varint_u32(&mut buf, f.chunk_count);
        }
        // 8. first_chunk_id (zigzag delta from expected sequential chunk id)
        let mut expected_cid = 0u32;
        for f in frames {
            write_varint_u64(
                &mut buf,
                zigzag_encode_i64(i64::from(f.first_chunk_id) - i64::from(expected_cid)),
            );
            expected_cid = f.first_chunk_id.wrapping_add(f.chunk_count);
        }
        // 9. filter_off
        for f in frames {
            write_varint_u32(&mut buf, f.filter_off);
        }
        // 10. filter_len
        for f in frames {
            write_varint_u32(&mut buf, f.filter_len);
        }
        // 11. crc32c
        for f in frames {
            buf.extend_from_slice(&f.crc32c.to_le_bytes());
        }
    }

    if !chunks.is_empty() {
        // 1. frame_id (zigzag delta from prev_frame_id)
        let mut prev_frame_id = 0u32;
        for c in chunks {
            write_varint_u64(
                &mut buf,
                zigzag_encode_i64(i64::from(c.frame_id) - i64::from(prev_frame_id)),
            );
            prev_frame_id = c.frame_id;
        }
        // 2. raw_len
        for c in chunks {
            write_varint_u32(&mut buf, c.raw_len);
        }
        // 3. offset_in_frame (zigzag delta from expected contiguous offset inside same frame)
        let mut prev_frame_id = 0u32;
        let mut prev_end = 0u32;
        for (i, c) in chunks.iter().enumerate() {
            let expected_off_in_frame = if i > 0 && c.frame_id == prev_frame_id {
                prev_end
            } else {
                0u32
            };
            write_varint_u64(
                &mut buf,
                zigzag_encode_i64(i64::from(c.offset_in_frame) - i64::from(expected_off_in_frame)),
            );
            prev_frame_id = c.frame_id;
            prev_end = c.offset_in_frame.wrapping_add(c.raw_len);
        }
    }

    Ok(buf)
}

/// Decodes a columnar SoA delta/varint `.ctpk` Pack TOC body into `(frames, chunks)`.
pub fn decode_pack_toc_soa(
    buf: &[u8],
    frame_count: usize,
    chunk_count: usize,
) -> Result<(Vec<FrameEntry>, Vec<ChunkLoc>), FormatError> {
    if frame_count > MAX_PACK_FRAMES {
        return Err(FormatError::BoundsExceeded {
            reason: "frame_count exceeds MAX_PACK_FRAMES",
        });
    }
    if chunk_count > MAX_PACK_CHUNKS {
        return Err(FormatError::BoundsExceeded {
            reason: "chunk_count exceeds MAX_PACK_CHUNKS",
        });
    }
    if frame_count == 0 && chunk_count == 0 {
        if !buf.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "non-empty pack TOC for empty pack",
            });
        }
        return Ok((Vec::new(), Vec::new()));
    }

    let min_frames =
        frame_count
            .checked_mul(SOA_FRAME_ENTRY_MIN_BYTES)
            .ok_or(FormatError::BoundsExceeded {
                reason: "pack frame table size overflow",
            })?;
    let min_chunks =
        chunk_count
            .checked_mul(SOA_CHUNK_LOC_MIN_BYTES)
            .ok_or(FormatError::BoundsExceeded {
                reason: "pack chunk table size overflow",
            })?;
    let min_bytes = min_frames
        .checked_add(min_chunks)
        .ok_or(FormatError::BoundsExceeded {
            reason: "pack TOC total size overflow",
        })?;
    if buf.len() < min_bytes {
        return Err(FormatError::Corrupt {
            reason: "truncated SoA pack TOC",
        });
    }

    let mut frames = vec![
        FrameEntry {
            offset: 0,
            stored_len: 0,
            raw_len: 0,
            codec: Codec::None,
            flags: 0,
            dict_id: 0,
            first_chunk_id: 0,
            chunk_count: 0,
            filter_off: 0,
            filter_len: 0,
            crc32c: 0,
        };
        frame_count
    ];
    let mut chunks = vec![
        ChunkLoc {
            frame_id: 0,
            offset_in_frame: 0,
            raw_len: 0,
        };
        chunk_count
    ];

    let mut pos = 0usize;

    if frame_count > 0 {
        // 1. stored_len
        for e in &mut frames {
            let stored_len = read_varint_u32(buf, &mut pos)?;
            if (stored_len as usize) > MAX_FRAME_RAW_BYTES + 1024 {
                return Err(FormatError::BoundsExceeded {
                    reason: "frame stored_len exceeds bound",
                });
            }
            e.stored_len = stored_len;
        }
        // 2. offset
        let mut expected_off = PACK_HEADER_LEN as u64;
        for e in &mut frames {
            let delta = zigzag_decode_i64(read_varint_u64(buf, &mut pos)?) as u64;
            let off = expected_off.wrapping_add(delta);
            e.offset = off;
            expected_off = off
                .wrapping_add(PACK_FRAME_HEADER_LEN as u64)
                .wrapping_add(u64::from(e.stored_len));
        }
        // 3. raw_len
        for e in &mut frames {
            let raw_len = read_varint_u32(buf, &mut pos)?;
            if (raw_len as usize) > MAX_FRAME_RAW_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "frame raw_len exceeds MAX_FRAME_RAW_BYTES",
                });
            }
            e.raw_len = raw_len;
        }
        // 4. codec
        let codec_col = read_soa_u8_col(buf, &mut pos, frame_count)?;
        for (e, &b) in frames.iter_mut().zip(codec_col) {
            e.codec = Codec::from_u8(b)?;
        }
        // 5. flags
        let flags_col = read_soa_u8_col(buf, &mut pos, frame_count)?;
        for (e, &flags) in frames.iter_mut().zip(flags_col) {
            if flags & !PACK_FRAME_FLAG_USES_DICT != 0 {
                return Err(FormatError::Corrupt {
                    reason: "unknown pack frame flags",
                });
            }
            e.flags = flags;
        }
        // 6. dict_id
        for e in &mut frames {
            let dict_id = read_varint_u16(buf, &mut pos)?;
            if (e.flags & PACK_FRAME_FLAG_USES_DICT) == 0 && dict_id != 0 {
                return Err(FormatError::Corrupt {
                    reason: "non-zero dict_id without USES_DICT flag",
                });
            }
            e.dict_id = dict_id;
        }
        // 7. chunk_count
        for e in &mut frames {
            e.chunk_count = read_varint_u32(buf, &mut pos)?;
        }
        // 8. first_chunk_id
        let mut expected_cid = 0u32;
        for e in &mut frames {
            let delta = zigzag_decode_i64(read_varint_u64(buf, &mut pos)?);
            let next = i64::from(expected_cid)
                .checked_add(delta)
                .and_then(|v| u32::try_from(v).ok())
                .ok_or(FormatError::Corrupt {
                    reason: "pack TOC first_chunk_id out of u32 range",
                })?;
            e.first_chunk_id = next;
            expected_cid = next.wrapping_add(e.chunk_count);
        }
        // 9. filter_off
        for e in &mut frames {
            e.filter_off = read_varint_u32(buf, &mut pos)?;
        }
        // 10. filter_len
        for e in &mut frames {
            e.filter_len = read_varint_u32(buf, &mut pos)?;
        }
        // 11. crc32c
        let crc_bytes_len = frame_count
            .checked_mul(4)
            .ok_or(FormatError::BoundsExceeded {
                reason: "pack frame CRC column size overflow",
            })?;
        let crc_col = read_soa_u8_col(buf, &mut pos, crc_bytes_len)?;
        let (crc_chunks, _) = crc_col.as_chunks::<4>();
        for (e, chunk) in frames.iter_mut().zip(crc_chunks) {
            e.crc32c = u32::from_le_bytes(*chunk);
        }
    }

    if chunk_count > 0 {
        // 1. frame_id
        let mut prev_frame_id = 0u32;
        for c in &mut chunks {
            let delta = zigzag_decode_i64(read_varint_u64(buf, &mut pos)?);
            let fid = i64::from(prev_frame_id)
                .checked_add(delta)
                .and_then(|v| u32::try_from(v).ok())
                .ok_or(FormatError::Corrupt {
                    reason: "pack TOC frame_id out of u32 range",
                })?;
            c.frame_id = fid;
            prev_frame_id = fid;
        }
        // 2. raw_len
        for c in &mut chunks {
            let raw_len = read_varint_u32(buf, &mut pos)?;
            if (raw_len as usize) > MAX_FRAME_RAW_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "chunk raw_len exceeds MAX_FRAME_RAW_BYTES",
                });
            }
            c.raw_len = raw_len;
        }
        // 3. offset_in_frame
        let mut prev_frame_id = 0u32;
        let mut prev_end = 0u32;
        for (i, c) in chunks.iter_mut().enumerate() {
            let expected_off_in_frame = if i > 0 && c.frame_id == prev_frame_id {
                prev_end
            } else {
                0u32
            };
            let delta = zigzag_decode_i64(read_varint_u64(buf, &mut pos)?);
            let off = i64::from(expected_off_in_frame)
                .checked_add(delta)
                .and_then(|v| u32::try_from(v).ok())
                .ok_or(FormatError::Corrupt {
                    reason: "pack TOC offset_in_frame out of u32 range",
                })?;
            c.offset_in_frame = off;
            prev_frame_id = c.frame_id;
            prev_end = off.wrapping_add(c.raw_len);
        }
    }

    if pos != buf.len() {
        return Err(FormatError::Corrupt {
            reason: "trailing bytes in SoA pack TOC",
        });
    }

    Ok((frames, chunks))
}

/// 12-byte `.ctpk` Chunk Location Entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkLoc {
    /// Owning frame index (`0..frame_count`).
    pub frame_id: u32,
    /// Byte offset inside the decompressed frame buffer.
    pub offset_in_frame: u32,
    /// Uncompressed chunk byte length.
    pub raw_len: u32,
}

impl ChunkLoc {
    /// Encodes a 12-byte [`ChunkLoc`].
    pub fn encode(&self) -> [u8; CHUNK_LOC_LEN] {
        let mut buf = [0u8; CHUNK_LOC_LEN];
        buf[0..4].copy_from_slice(&self.frame_id.to_le_bytes());
        buf[4..8].copy_from_slice(&self.offset_in_frame.to_le_bytes());
        buf[8..12].copy_from_slice(&self.raw_len.to_le_bytes());
        buf
    }

    /// Decodes a 12-byte [`ChunkLoc`].
    pub fn decode(buf: &[u8]) -> Result<Self, FormatError> {
        if buf.len() != CHUNK_LOC_LEN {
            return Err(FormatError::Corrupt {
                reason: "invalid chunk loc entry length",
            });
        }
        let raw_len = read_u32_le(buf, 8);
        if (raw_len as usize) > MAX_FRAME_RAW_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "chunk raw_len exceeds MAX_FRAME_RAW_BYTES",
            });
        }
        Ok(Self {
            frame_id: read_u32_le(buf, 0),
            offset_in_frame: read_u32_le(buf, 4),
            raw_len,
        })
    }
}

/// 24-byte Lazy Index Directory Entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LazyIndexEntry {
    /// Entry kind (`Bloom`, `Dict`, or `NarrowTrigram`).
    pub kind: LazyIndexKind,
    /// Reserved (`[0; 3]`).
    pub reserved: [u8; 3],
    /// Physical column ID owning this lazy section.
    pub phys_col_id: u32,
    /// File-absolute offset of the lazy section.
    pub offset: u64,
    /// Byte length of the lazy section.
    pub len: u32,
    /// CRC-32C of the lazy section bytes.
    pub crc32c: u32,
}

impl LazyIndexEntry {
    /// Encodes a 24-byte [`LazyIndexEntry`].
    pub fn encode(&self) -> [u8; LAZY_INDEX_ENTRY_LEN] {
        let mut buf = [0u8; LAZY_INDEX_ENTRY_LEN];
        buf[0] = self.kind as u8;
        buf[1..4].copy_from_slice(&self.reserved);
        buf[4..8].copy_from_slice(&self.phys_col_id.to_le_bytes());
        buf[8..16].copy_from_slice(&self.offset.to_le_bytes());
        buf[16..20].copy_from_slice(&self.len.to_le_bytes());
        buf[20..24].copy_from_slice(&self.crc32c.to_le_bytes());
        buf
    }

    /// Decodes a 24-byte [`LazyIndexEntry`].
    pub fn decode(buf: &[u8]) -> Result<Self, FormatError> {
        if buf.len() != LAZY_INDEX_ENTRY_LEN {
            return Err(FormatError::Corrupt {
                reason: "invalid lazy index entry length",
            });
        }
        let kind = LazyIndexKind::from_u8(buf[0])?;
        let mut reserved = [0u8; 3];
        reserved.copy_from_slice(&buf[1..4]);
        if reserved != [0; 3] {
            return Err(FormatError::Corrupt {
                reason: "non-zero reserved bytes in lazy index entry",
            });
        }
        let len = read_u32_le(buf, 16);
        let max_len = match kind {
            LazyIndexKind::Bloom => MAX_BLOOM_BYTES,
            LazyIndexKind::Dict => MAX_DICT_BYTES,
            LazyIndexKind::NarrowTrigram => MAX_BLOCK_RAW_BYTES,
            LazyIndexKind::ChunkRowIndex => MAX_CHUNK_ROW_INDEX_BYTES,
            LazyIndexKind::ChunkRowHeader => MAX_CR01_HEADER_BYTES,
        };
        if (len as usize) > max_len {
            return Err(FormatError::BoundsExceeded {
                reason: "lazy index entry length exceeds bound",
            });
        }
        Ok(Self {
            kind,
            reserved,
            phys_col_id: read_u32_le(buf, 4),
            offset: read_u64_le(buf, 8),
            len,
            crc32c: read_u32_le(buf, 20),
        })
    }
}

/// One promoted key entry in a [`ShreddedMapDir`].
#[derive(Clone, PartialEq, Eq)]
pub struct ShreddedMapKeyEntry {
    /// Promoted map key name.
    pub key: String,
    /// Physical column index storing this key's sub-column.
    pub sub_col_idx: u16,
    /// Number of rows where this key spilled to residual (e.g. duplicate keys or late RG).
    pub residual_count: u32,
}

impl fmt::Debug for ShreddedMapKeyEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShreddedMapKeyEntry")
            .field("key_len", &self.key.len())
            .field("sub_col_idx", &self.sub_col_idx)
            .field("residual_count", &self.residual_count)
            .finish()
    }
}

/// Shredded map metadata for one logical `MapUtf8` column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShreddedMapDir {
    /// Logical column index of the `MapUtf8` column.
    pub logical_col_idx: u16,
    /// Promoted keys (`<= MAX_SHREDDED_KEYS`).
    pub keys: Vec<ShreddedMapKeyEntry>,
}

/// Recursive child descriptor inside a [`ShreddedStructDir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShreddedStructField {
    /// Index into the owning `PhysicalType::Struct(fields)` slice.
    pub field_idx: u16,
    /// Physical column ID holding this child's data (leaf values, or nested Struct/List<Struct> header).
    pub phys_col_id: u16,
    /// Number of `List` wrappers peeled on this field before its inner `Struct` (`0` for leaf or direct `Struct`).
    pub list_depth: u8,
    /// Recursive shredded children when this field is itself `Struct` or `List<...<Struct>>`.
    pub children: Vec<ShreddedStructField>,
}

/// Shredded struct metadata for one logical `Struct` or `List<...<Struct>>` column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShreddedStructDir {
    /// Owning logical column index (`0..num_logical_cols`).
    pub logical_col_idx: u16,
    /// Number of `List` wrappers peeled on this logical column (`0` for top-level `Struct`, `>= 1` for `List<...<Struct>>`).
    pub list_depth: u8,
    /// Immediate shredded child fields (length == inner `Struct`'s field count; `0` for 0-field `Struct`).
    pub children: Vec<ShreddedStructField>,
}

/// Optional 1:1 external `.ctpk` trailer hint + compact pack trigram filter stored in [`FileSchemaMeta`].
#[derive(Clone, PartialEq, Eq)]
pub struct ExternalPackHint {
    /// Total `.ctpk` file length in bytes.
    pub file_len: u64,
    /// Stored byte length of the Pack TOC + 112-byte Postscript.
    pub toc_stored_len: u32,
    /// Total number of chunks in the `.ctpk` pack.
    pub chunk_count: u32,
    /// Byte offset of `TS03` trigram skip section (`0` when absent).
    pub ts03_off: u64,
    /// Byte length of `TS03` trigram skip section (`0` when absent).
    pub ts03_len: u32,
    /// Byte offset of `DictSection` (`0` when absent).
    pub dict_off: u64,
    /// Byte length of `DictSection` (`0` when absent).
    pub dict_len: u32,
    /// Whether the `.ctpk` pack contains a non-empty `EdgeTable`.
    pub has_edges: bool,
    /// Optional folded compact trigram bloom filter (`<= MAX_PACK_HINT_BLOOM_BYTES`).
    pub compact_trigram_bloom: Option<TrigramBloom>,
    /// Optional inlined `.ctpk` trailer (`toc_stored || postscript`, `<= 32 KiB`) emitted when
    /// `ts03_len == 0 && dict_len == 0` and the `.cetra` compressed Hot Tail remains `<= 160 KiB`.
    pub inline_toc: Option<Bytes>,
}

impl fmt::Debug for ExternalPackHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalPackHint")
            .field("file_len", &self.file_len)
            .field("toc_stored_len", &self.toc_stored_len)
            .field("chunk_count", &self.chunk_count)
            .field("ts03_off", &self.ts03_off)
            .field("ts03_len", &self.ts03_len)
            .field("dict_off", &self.dict_off)
            .field("dict_len", &self.dict_len)
            .field("has_edges", &self.has_edges)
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

impl ExternalPackHint {
    /// Builds an [`ExternalPackHint`] from finalized `.ctpk` [`PackWriteStats`].
    #[cfg(feature = "write")]
    pub fn from_pack_stats(stats: &crate::payload::pack::PackWriteStats) -> Self {
        Self {
            file_len: stats.total_bytes,
            toc_stored_len: stats.toc_stored_bytes,
            chunk_count: stats.chunk_count,
            ts03_off: stats.trigram_section_off,
            ts03_len: stats.trigram_section_bytes,
            dict_off: stats.dict_section_off,
            dict_len: stats.dict_section_bytes,
            has_edges: stats.edge_table_bytes > 0,
            compact_trigram_bloom: stats.compact_trigram_bloom.clone(),
            inline_toc: stats.inline_toc.clone(),
        }
    }
}

pub(crate) fn validate_external_pack_hint(hint: &ExternalPackHint) -> Result<(), FormatError> {
    if (hint.toc_stored_len as usize) < PACK_POSTSCRIPT_LEN {
        return Err(FormatError::Corrupt {
            reason: "pack hint toc_stored_len smaller than PACK_POSTSCRIPT_LEN",
        });
    }
    if (hint.toc_stored_len as usize) > MAX_HOT_TAIL_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "pack hint toc_stored_len exceeds MAX_HOT_TAIL_BYTES",
        });
    }
    let min_file_len = (PACK_HEADER_LEN as u64) + u64::from(hint.toc_stored_len);
    if hint.file_len < min_file_len {
        return Err(FormatError::Corrupt {
            reason: "pack hint file_len smaller than header + TOC",
        });
    }
    let data_end = hint.file_len - u64::from(hint.toc_stored_len);
    if (hint.chunk_count as usize) > MAX_PACK_CHUNKS {
        return Err(FormatError::BoundsExceeded {
            reason: "pack hint chunk_count exceeds MAX_PACK_CHUNKS",
        });
    }
    if (hint.ts03_len as usize) > MAX_BLOOM_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "pack hint ts03_len exceeds MAX_BLOOM_BYTES",
        });
    }
    if (hint.dict_len as usize) > MAX_PACK_DICT_BYTES + 1024 {
        return Err(FormatError::BoundsExceeded {
            reason: "pack hint dict_len exceeds MAX_PACK_DICT_BYTES + 1024",
        });
    }
    if hint.ts03_len == 0 {
        if hint.ts03_off != 0 {
            return Err(FormatError::Corrupt {
                reason: "pack hint ts03_off must be 0 when ts03_len is 0",
            });
        }
    } else if hint.ts03_off < PACK_HEADER_LEN as u64
        || hint
            .ts03_off
            .checked_add(u64::from(hint.ts03_len))
            .is_none_or(|end| end > data_end)
    {
        return Err(FormatError::Corrupt {
            reason: "pack hint ts03 range outside pack data bounds",
        });
    }
    if hint.dict_len == 0 {
        if hint.dict_off != 0 {
            return Err(FormatError::Corrupt {
                reason: "pack hint dict_off must be 0 when dict_len is 0",
            });
        }
    } else if hint.dict_off < PACK_HEADER_LEN as u64
        || hint
            .dict_off
            .checked_add(u64::from(hint.dict_len))
            .is_none_or(|end| end > data_end)
    {
        return Err(FormatError::Corrupt {
            reason: "pack hint dict range outside pack data bounds",
        });
    }
    if let Some(ref bloom) = hint.compact_trigram_bloom {
        if hint.ts03_len == 0 {
            return Err(FormatError::Corrupt {
                reason: "pack hint compact_trigram_bloom present with zero ts03_len",
            });
        }
        let blen = bloom.as_bytes().len();
        if blen > MAX_PACK_HINT_BLOOM_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "pack hint compact_trigram_bloom exceeds MAX_PACK_HINT_BLOOM_BYTES",
            });
        }
        if !(MIN_TRIGRAM_BLOOM_BYTES..=MAX_PACK_HINT_BLOOM_BYTES).contains(&blen)
            || !blen.is_power_of_two()
        {
            return Err(FormatError::Corrupt {
                reason: "invalid pack hint compact_trigram_bloom length",
            });
        }
    }
    if let Some(ref toc) = hint.inline_toc {
        if toc.len() > MAX_PACK_HINT_INLINE_TOC_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "pack hint inline_toc exceeds MAX_PACK_HINT_INLINE_TOC_BYTES",
            });
        }
        if hint.ts03_len != 0 || hint.dict_len != 0 || toc.len() != hint.toc_stored_len as usize {
            return Err(FormatError::Corrupt {
                reason: "pack hint inline_toc requires ts03_len == 0, dict_len == 0, and len == toc_stored_len",
            });
        }
    }
    Ok(())
}

/// Complete decoded Schema & Table Metadata section (`schema_off..schema_off + schema_len`).
#[derive(Clone, PartialEq, Eq)]
pub struct FileSchemaMeta {
    /// Logical column indices forming the sort key.
    pub sort_cols: Vec<u16>,
    /// External `.ctpk` pack IDs referenced by this file.
    pub pack_ids: Vec<[u8; 16]>,
    /// Logical schema.
    pub schema: Arc<FormatSchema>,
    /// Locality group for each logical field (same length as `schema.fields()`).
    pub locality_groups: Vec<LocalityGroup>,
    /// Shredded map metadata for promoted `MapUtf8` columns.
    pub shredded_maps: Vec<ShreddedMapDir>,
    /// Present iff `FLAG_EMBEDDED_PACK` is set: `(embedded_pack_offset, embedded_pack_len)`.
    pub embedded_pack: Option<(u64, u64)>,
    /// Present iff `FLAG_HAS_PACK_PATHS` is set: relative paths parallel to `pack_ids`.
    pub pack_paths: Vec<String>,
    /// Present iff `FLAG_HAS_ARROW_SCHEMA` is set: opaque Arrow IPC Schema FlatBuffer bytes.
    pub arrow_schema_ipc: Option<Vec<u8>>,
    /// Shredded struct directories (encoded strictly when `FLAG_HAS_SHREDDED_STRUCTS` is set).
    pub shredded_structs: Vec<ShreddedStructDir>,
    /// Present iff `FLAG_HAS_PACK_HINTS` is set: 1:1 external `.ctpk` hints parallel to `pack_ids`.
    pub pack_hints: Vec<ExternalPackHint>,
}

impl fmt::Debug for FileSchemaMeta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileSchemaMeta")
            .field("sort_cols_len", &self.sort_cols.len())
            .field("pack_ids_len", &self.pack_ids.len())
            .field("fields_len", &self.schema.fields().len())
            .field("locality_groups_len", &self.locality_groups.len())
            .field("shredded_maps_len", &self.shredded_maps.len())
            .field("has_embedded_pack", &self.embedded_pack.is_some())
            .field("pack_paths_len", &self.pack_paths.len())
            .field(
                "arrow_schema_ipc_len",
                &self.arrow_schema_ipc.as_ref().map(Vec::len),
            )
            .field("shredded_structs_len", &self.shredded_structs.len())
            .field("pack_hints_len", &self.pack_hints.len())
            .finish()
    }
}

/// Validates a relative pack path: non-empty, `<= MAX_PACK_PATH_BYTES`, no NUL (`\0`), no `\`,
/// no leading `/`, no Windows drive prefix (`X:` where `X` is ASCII alphabetic), and no empty,
/// `.`, or `..` `/` segment (also catching trailing `/` and `//`).
pub fn validate_relative_pack_path(path: &str) -> Result<(), FormatError> {
    if path.is_empty() {
        return Err(FormatError::Corrupt {
            reason: "relative pack path cannot be empty",
        });
    }
    if path.len() > MAX_PACK_PATH_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "relative pack path exceeds MAX_PACK_PATH_BYTES",
        });
    }
    if path.contains('\0') {
        return Err(FormatError::Corrupt {
            reason: "relative pack path cannot contain NUL byte",
        });
    }
    if path.contains('\\') {
        return Err(FormatError::Corrupt {
            reason: "relative pack path cannot contain backslash",
        });
    }
    if path.starts_with('/') {
        return Err(FormatError::Corrupt {
            reason: "relative pack path cannot start with slash",
        });
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(FormatError::Corrupt {
            reason: "relative pack path cannot contain drive prefix",
        });
    }
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(FormatError::Corrupt {
                reason: "relative pack path contains invalid segment",
            });
        }
    }
    Ok(())
}

/// Encodes [`FileSchemaMeta`] into the Hot Tail Schema section wire format.
pub fn encode_schema(meta: &FileSchemaMeta) -> Result<Vec<u8>, FormatError> {
    let fields = meta.schema.fields();
    if fields.len() > MAX_LOGICAL_COLUMNS {
        return Err(FormatError::BoundsExceeded {
            reason: "schema column count exceeds MAX_LOGICAL_COLUMNS",
        });
    }
    if meta.locality_groups.len() != fields.len() {
        return Err(FormatError::SchemaMismatch {
            reason: "locality_groups length does not match schema field count",
        });
    }
    if meta.sort_cols.len() > u8::MAX as usize || meta.sort_cols.len() > fields.len() {
        return Err(FormatError::SchemaMismatch {
            reason: "invalid sort_cols count",
        });
    }
    let mut seen_sort = HashSet::with_capacity(meta.sort_cols.len());
    for &sc in &meta.sort_cols {
        if (sc as usize) >= fields.len() {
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
    if meta.pack_ids.len() > MAX_PACK_REFS {
        return Err(FormatError::BoundsExceeded {
            reason: "pack_ids exceeds MAX_PACK_REFS",
        });
    }
    if meta.shredded_maps.len() > MAX_LOGICAL_COLUMNS {
        return Err(FormatError::BoundsExceeded {
            reason: "shredded_maps exceeds MAX_LOGICAL_COLUMNS",
        });
    }
    if meta.embedded_pack.is_some() && !meta.pack_paths.is_empty() {
        return Err(FormatError::SchemaMismatch {
            reason: "embedded_pack and pack_paths are mutually exclusive",
        });
    }
    if meta.embedded_pack.is_some() && meta.pack_ids.len() != 1 {
        return Err(FormatError::SchemaMismatch {
            reason: "embedded_pack requires exactly one pack_id",
        });
    }
    if !meta.pack_paths.is_empty() {
        if meta.pack_paths.len() != meta.pack_ids.len() {
            return Err(FormatError::SchemaMismatch {
                reason: "pack_paths length must match pack_ids length",
            });
        }
        for path in &meta.pack_paths {
            validate_relative_pack_path(path)?;
        }
    }
    if !meta.pack_hints.is_empty() {
        if meta.embedded_pack.is_some() {
            return Err(FormatError::SchemaMismatch {
                reason: "embedded_pack and pack_hints are mutually exclusive",
            });
        }
        if meta.pack_hints.len() != meta.pack_ids.len() {
            return Err(FormatError::SchemaMismatch {
                reason: "pack_hints length must match pack_ids length",
            });
        }
        for hint in &meta.pack_hints {
            validate_external_pack_hint(hint)?;
        }
    }
    if let Some(ref ipc) = meta.arrow_schema_ipc {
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

    let mut out = Vec::with_capacity(256);
    out.push(meta.sort_cols.len() as u8);
    for &col in &meta.sort_cols {
        out.extend_from_slice(&col.to_le_bytes());
    }
    out.extend_from_slice(&(meta.pack_ids.len() as u16).to_le_bytes());
    for pack_id in &meta.pack_ids {
        out.extend_from_slice(pack_id);
    }
    out.extend_from_slice(&(fields.len() as u16).to_le_bytes());
    let mut type_nodes = MAX_PHYSICAL_COLUMNS;
    for (field, &lg) in fields.iter().zip(meta.locality_groups.iter()) {
        field
            .data_type
            .validate_with_budget(MAX_NESTING_DEPTH, &mut type_nodes)?;
        let name_bytes = field.name.as_bytes();
        let name_len =
            u16::try_from(name_bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "field name exceeds u16::MAX bytes",
            })?;
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(name_bytes);
        encode_data_type(&field.data_type, &mut out, MAX_NESTING_DEPTH)?;
        out.push(u8::from(field.nullable));
        out.push(lg as u8);
    }

    out.extend_from_slice(&(meta.shredded_maps.len() as u16).to_le_bytes());
    let mut seen_shredded_cols = HashSet::with_capacity(meta.shredded_maps.len());
    let mut seen_sub_cols = HashSet::new();
    for sm in &meta.shredded_maps {
        let Some(field) = fields.get(sm.logical_col_idx as usize) else {
            return Err(FormatError::SchemaMismatch {
                reason: "shredded map logical_col_idx out of bounds",
            });
        };
        if !seen_shredded_cols.insert(sm.logical_col_idx) {
            return Err(FormatError::SchemaMismatch {
                reason: "duplicate shredded map logical_col_idx",
            });
        }
        if !field.data_type.is_map_utf8() {
            return Err(FormatError::SchemaMismatch {
                reason: "shredded map logical column is not Map<Utf8, Utf8, nullable>",
            });
        }
        if sm.keys.len() > MAX_SHREDDED_KEYS {
            return Err(FormatError::BoundsExceeded {
                reason: "shredded map key count exceeds MAX_SHREDDED_KEYS",
            });
        }
        out.extend_from_slice(&sm.logical_col_idx.to_le_bytes());
        out.extend_from_slice(&(sm.keys.len() as u16).to_le_bytes());
        let mut seen_keys = HashSet::with_capacity(sm.keys.len());
        for k in &sm.keys {
            if !seen_keys.insert(k.key.as_str()) {
                return Err(FormatError::SchemaMismatch {
                    reason: "duplicate promoted shredded map key",
                });
            }
            if !seen_sub_cols.insert(k.sub_col_idx) {
                return Err(FormatError::SchemaMismatch {
                    reason: "duplicate shredded map sub_col_idx",
                });
            }
            let kb = k.key.as_bytes();
            let klen = u16::try_from(kb.len()).map_err(|_| FormatError::BoundsExceeded {
                reason: "shredded key name exceeds u16::MAX bytes",
            })?;
            out.extend_from_slice(&klen.to_le_bytes());
            out.extend_from_slice(kb);
            out.extend_from_slice(&k.sub_col_idx.to_le_bytes());
            out.extend_from_slice(&k.residual_count.to_le_bytes());
        }
    }

    if let Some((off, len)) = meta.embedded_pack {
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
    }
    if !meta.pack_paths.is_empty() {
        for path in &meta.pack_paths {
            let pb = path.as_bytes();
            out.extend_from_slice(&(pb.len() as u16).to_le_bytes());
            out.extend_from_slice(pb);
        }
    }
    if let Some(ref ipc) = meta.arrow_schema_ipc {
        out.extend_from_slice(&(ipc.len() as u32).to_le_bytes());
        out.extend_from_slice(ipc);
    }
    if !meta.shredded_structs.is_empty() {
        if meta.shredded_structs.len() > MAX_LOGICAL_COLUMNS {
            return Err(FormatError::BoundsExceeded {
                reason: "shredded_structs exceeds MAX_LOGICAL_COLUMNS",
            });
        }
        out.extend_from_slice(&(meta.shredded_structs.len() as u16).to_le_bytes());
        let mut seen_struct_cols = HashSet::with_capacity(meta.shredded_structs.len());
        let mut node_budget = MAX_PHYSICAL_COLUMNS;
        for ss in &meta.shredded_structs {
            if (ss.logical_col_idx as usize) >= fields.len() {
                return Err(FormatError::SchemaMismatch {
                    reason: "shredded struct logical_col_idx out of bounds",
                });
            }
            if !seen_struct_cols.insert(ss.logical_col_idx) {
                return Err(FormatError::SchemaMismatch {
                    reason: "duplicate shredded struct logical_col_idx",
                });
            }
            let remaining_depth = MAX_NESTING_DEPTH
                .checked_sub(ss.list_depth as usize + 1)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "shredded struct nesting exceeds MAX_NESTING_DEPTH",
                })?;
            let child_count =
                u16::try_from(ss.children.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "shredded struct child count exceeds u16::MAX",
                })?;
            out.extend_from_slice(&ss.logical_col_idx.to_le_bytes());
            out.push(ss.list_depth);
            out.extend_from_slice(&child_count.to_le_bytes());
            for child in &ss.children {
                encode_struct_field(child, &mut out, remaining_depth, &mut node_budget)?;
            }
        }
    }
    if !meta.pack_hints.is_empty() {
        for hint in &meta.pack_hints {
            out.extend_from_slice(&hint.file_len.to_le_bytes());
            out.extend_from_slice(&hint.toc_stored_len.to_le_bytes());
            out.extend_from_slice(&hint.chunk_count.to_le_bytes());
            out.extend_from_slice(&hint.ts03_off.to_le_bytes());
            out.extend_from_slice(&hint.ts03_len.to_le_bytes());
            out.extend_from_slice(&hint.dict_off.to_le_bytes());
            out.extend_from_slice(&hint.dict_len.to_le_bytes());
            let mut hint_flags = 0u8;
            if hint.has_edges {
                hint_flags |= PACK_HINT_FLAG_HAS_EDGES;
            }
            if hint.inline_toc.is_some() {
                hint_flags |= PACK_HINT_FLAG_HAS_INLINE_TOC;
            }
            out.push(hint_flags);
            if let Some(ref bloom) = hint.compact_trigram_bloom {
                let bloom_bytes = bloom.as_bytes();
                let bloom_len =
                    u16::try_from(bloom_bytes.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "pack hint bloom_len exceeds u16::MAX",
                    })?;
                out.extend_from_slice(&bloom_len.to_le_bytes());
                out.extend_from_slice(bloom_bytes);
            } else {
                out.extend_from_slice(&0u16.to_le_bytes());
            }
            if let Some(ref toc) = hint.inline_toc {
                let toc_len =
                    u32::try_from(toc.len()).map_err(|_| FormatError::BoundsExceeded {
                        reason: "pack hint inline_toc length exceeds u32::MAX",
                    })?;
                out.extend_from_slice(&toc_len.to_le_bytes());
                out.extend_from_slice(toc);
            }
        }
    }

    Ok(out)
}

fn encode_struct_field(
    field: &ShreddedStructField,
    out: &mut Vec<u8>,
    remaining_depth: usize,
    node_budget: &mut usize,
) -> Result<(), FormatError> {
    if *node_budget == 0 {
        return Err(FormatError::BoundsExceeded {
            reason: "shredded struct field count exceeds MAX_PHYSICAL_COLUMNS",
        });
    }
    *node_budget -= 1;
    if (field.list_depth as usize) > MAX_NESTING_DEPTH {
        return Err(FormatError::BoundsExceeded {
            reason: "shredded struct field list_depth exceeds MAX_NESTING_DEPTH",
        });
    }
    let child_count =
        u16::try_from(field.children.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "shredded struct child count exceeds u16::MAX",
        })?;
    out.extend_from_slice(&field.field_idx.to_le_bytes());
    out.extend_from_slice(&field.phys_col_id.to_le_bytes());
    out.push(field.list_depth);
    out.extend_from_slice(&child_count.to_le_bytes());
    if !field.children.is_empty() {
        let next_depth = remaining_depth
            .checked_sub(field.list_depth as usize + 1)
            .ok_or(FormatError::BoundsExceeded {
                reason: "shredded struct nesting exceeds MAX_NESTING_DEPTH",
            })?;
        for child in &field.children {
            encode_struct_field(child, out, next_depth, node_budget)?;
        }
    }
    Ok(())
}

/// Decodes [`FileSchemaMeta`] from a Hot Tail Schema section slice using `file_flags`
/// (`Postscript::flags`) to parse optional trailing sections.
pub fn decode_schema_with_flags(
    bytes: &[u8],
    file_flags: u16,
) -> Result<FileSchemaMeta, FormatError> {
    if (file_flags & FLAG_EMBEDDED_PACK) != 0 && (file_flags & FLAG_HAS_PACK_PATHS) != 0 {
        return Err(FormatError::Corrupt {
            reason: "FLAG_EMBEDDED_PACK and FLAG_HAS_PACK_PATHS are mutually exclusive",
        });
    }
    if (file_flags & FLAG_HAS_PACK_HINTS) != 0 {
        if (file_flags & FLAG_HAS_PACK_REFS) == 0 {
            return Err(FormatError::Corrupt {
                reason: "FLAG_HAS_PACK_HINTS requires FLAG_HAS_PACK_REFS",
            });
        }
        if (file_flags & FLAG_EMBEDDED_PACK) != 0 {
            return Err(FormatError::Corrupt {
                reason: "FLAG_EMBEDDED_PACK and FLAG_HAS_PACK_HINTS are mutually exclusive",
            });
        }
    }
    let mut cur = Cursor::new(bytes);

    let sort_col_count = cur.read_u8()? as usize;
    cur.require_bytes(sort_col_count.saturating_mul(2), "truncated sort_cols")?;
    let mut sort_cols = Vec::with_capacity(sort_col_count);
    for _ in 0..sort_col_count {
        sort_cols.push(cur.read_u16()?);
    }

    let pack_ref_count = cur.read_u16()? as usize;
    if pack_ref_count > MAX_PACK_REFS {
        return Err(FormatError::BoundsExceeded {
            reason: "pack_ref_count exceeds MAX_PACK_REFS",
        });
    }
    let pack_bytes = pack_ref_count
        .checked_mul(16)
        .ok_or(FormatError::BoundsExceeded {
            reason: "pack_ids byte size overflow",
        })?;
    cur.require_bytes(pack_bytes, "truncated pack_ids")?;
    let mut pack_ids = Vec::with_capacity(pack_ref_count);
    for _ in 0..pack_ref_count {
        let mut id = [0u8; 16];
        id.copy_from_slice(cur.read_exact(16)?);
        pack_ids.push(id);
    }

    let field_count = cur.read_u16()? as usize;
    if field_count > MAX_LOGICAL_COLUMNS {
        return Err(FormatError::BoundsExceeded {
            reason: "logical_field_count exceeds MAX_LOGICAL_COLUMNS",
        });
    }
    // Each field occupies at least 6 bytes (name_len:2 + name>=1 + tag:1 + nullable:1 + lg:1).
    let min_field_bytes = field_count
        .checked_mul(6)
        .ok_or(FormatError::BoundsExceeded {
            reason: "field table size overflow",
        })?;
    cur.require_bytes(min_field_bytes, "truncated schema fields")?;

    let mut fields = Vec::with_capacity(field_count);
    let mut locality_groups = Vec::with_capacity(field_count);
    let mut remaining_nodes = MAX_PHYSICAL_COLUMNS;
    for _ in 0..field_count {
        let name_len = cur.read_u16()? as usize;
        let name_slice = cur.read_exact(name_len)?;
        let name = std::str::from_utf8(name_slice)
            .map_err(|_| FormatError::Corrupt {
                reason: "invalid utf-8 field name in schema",
            })?
            .to_owned();
        let data_type = decode_data_type(&mut cur, MAX_NESTING_DEPTH, &mut remaining_nodes)?;
        validate_wire_data_type(&data_type, MAX_NESTING_DEPTH)?;
        let nullable = match cur.read_u8()? {
            0 => false,
            1 => true,
            _ => {
                return Err(FormatError::Corrupt {
                    reason: "invalid nullable byte in schema",
                });
            }
        };
        let lg = LocalityGroup::from_u8(cur.read_u8()?)?;
        fields.push(FormatField::new(name, data_type, nullable));
        locality_groups.push(lg);
    }

    let mut seen_sort = HashSet::with_capacity(sort_cols.len());
    for &sc in &sort_cols {
        if (sc as usize) >= fields.len() {
            return Err(FormatError::SchemaMismatch {
                reason: "sort column index out of bounds",
            });
        }
        if !seen_sort.insert(sc) {
            return Err(FormatError::Corrupt {
                reason: "duplicate sort column index in schema",
            });
        }
    }

    let schema = FormatSchema::try_new_arc(fields)?;

    let shredded_map_count = cur.read_u16()? as usize;
    if shredded_map_count > MAX_LOGICAL_COLUMNS {
        return Err(FormatError::BoundsExceeded {
            reason: "shredded_map_count exceeds MAX_LOGICAL_COLUMNS",
        });
    }
    // Each shredded map header occupies at least 4 bytes (logical_col_idx:2 + key_count:2).
    let min_sm_bytes = shredded_map_count
        .checked_mul(4)
        .ok_or(FormatError::BoundsExceeded {
            reason: "shredded map table size overflow",
        })?;
    cur.require_bytes(min_sm_bytes, "truncated shredded maps")?;

    let mut shredded_maps = Vec::with_capacity(shredded_map_count);
    let mut seen_shredded_cols = HashSet::with_capacity(shredded_map_count);
    let mut seen_sub_cols = HashSet::new();
    for _ in 0..shredded_map_count {
        let logical_col_idx = cur.read_u16()?;
        let key_count = cur.read_u16()? as usize;
        if key_count > MAX_SHREDDED_KEYS {
            return Err(FormatError::BoundsExceeded {
                reason: "shredded map key_count exceeds MAX_SHREDDED_KEYS",
            });
        }
        let Some(field) = schema.fields().get(logical_col_idx as usize) else {
            return Err(FormatError::SchemaMismatch {
                reason: "shredded map logical_col_idx out of bounds",
            });
        };
        if !seen_shredded_cols.insert(logical_col_idx) {
            return Err(FormatError::Corrupt {
                reason: "duplicate shredded map logical_col_idx in schema",
            });
        }
        if !field.data_type.is_map_utf8() {
            return Err(FormatError::SchemaMismatch {
                reason: "shredded map logical column is not Map<Utf8, Utf8, nullable>",
            });
        }
        // Each key entry is at least 8 bytes (key_len:2 + sub_col_idx:2 + residual_count:4).
        let min_key_bytes = key_count
            .checked_mul(8)
            .ok_or(FormatError::BoundsExceeded {
                reason: "shredded map key table size overflow",
            })?;
        cur.require_bytes(min_key_bytes, "truncated shredded map keys")?;

        let mut keys = Vec::with_capacity(key_count);
        let mut seen_keys = HashSet::with_capacity(key_count);
        for _ in 0..key_count {
            let key_len = cur.read_u16()? as usize;
            let key_slice = cur.read_exact(key_len)?;
            let key = std::str::from_utf8(key_slice)
                .map_err(|_| FormatError::Corrupt {
                    reason: "invalid utf-8 shredded key name",
                })?
                .to_owned();
            if !seen_keys.insert(key.clone()) {
                return Err(FormatError::Corrupt {
                    reason: "duplicate promoted shredded map key in schema",
                });
            }
            let sub_col_idx = cur.read_u16()?;
            if !seen_sub_cols.insert(sub_col_idx) {
                return Err(FormatError::Corrupt {
                    reason: "duplicate shredded map sub_col_idx in schema",
                });
            }
            let residual_count = cur.read_u32()?;
            keys.push(ShreddedMapKeyEntry {
                key,
                sub_col_idx,
                residual_count,
            });
        }
        shredded_maps.push(ShreddedMapDir {
            logical_col_idx,
            keys,
        });
    }

    let embedded_pack = if (file_flags & FLAG_EMBEDDED_PACK) != 0 {
        if pack_ids.len() != 1 {
            return Err(FormatError::Corrupt {
                reason: "FLAG_EMBEDDED_PACK requires exactly one pack_id",
            });
        }
        cur.require_bytes(16, "truncated embedded_pack descriptor")?;
        let off = cur.read_u64()?;
        let len = cur.read_u64()?;
        Some((off, len))
    } else {
        None
    };

    let pack_paths = if (file_flags & FLAG_HAS_PACK_PATHS) != 0 {
        if pack_ids.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "FLAG_HAS_PACK_PATHS requires non-empty pack_ids",
            });
        }
        let min_paths_bytes = pack_ids
            .len()
            .checked_mul(3)
            .ok_or(FormatError::BoundsExceeded {
                reason: "pack_paths table size overflow",
            })?;
        cur.require_bytes(min_paths_bytes, "truncated pack_paths")?;
        let mut paths = Vec::with_capacity(pack_ids.len());
        for _ in 0..pack_ids.len() {
            let plen = cur.read_u16()? as usize;
            if plen == 0 {
                return Err(FormatError::Corrupt {
                    reason: "empty pack path in schema",
                });
            }
            if plen > MAX_PACK_PATH_BYTES {
                return Err(FormatError::BoundsExceeded {
                    reason: "pack path exceeds MAX_PACK_PATH_BYTES",
                });
            }
            let pslice = cur.read_exact(plen)?;
            let pstr = std::str::from_utf8(pslice).map_err(|_| FormatError::Corrupt {
                reason: "invalid utf-8 pack path in schema",
            })?;
            validate_relative_pack_path(pstr)?;
            paths.push(pstr.to_owned());
        }
        paths
    } else {
        Vec::new()
    };

    let arrow_schema_ipc = if (file_flags & FLAG_HAS_ARROW_SCHEMA) != 0 {
        let ipc_len = cur.read_u32()? as usize;
        if ipc_len == 0 {
            return Err(FormatError::Corrupt {
                reason: "FLAG_HAS_ARROW_SCHEMA set with empty ipc bytes",
            });
        }
        if ipc_len > MAX_ARROW_SCHEMA_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "arrow_schema_ipc exceeds MAX_ARROW_SCHEMA_BYTES",
            });
        }
        Some(cur.read_exact(ipc_len)?.to_vec())
    } else {
        None
    };

    let shredded_structs = if (file_flags & FLAG_HAS_SHREDDED_STRUCTS) != 0 {
        let dir_count = cur.read_u16()? as usize;
        if dir_count == 0 {
            return Err(FormatError::Corrupt {
                reason: "FLAG_HAS_SHREDDED_STRUCTS set with zero directories",
            });
        }
        if dir_count > MAX_LOGICAL_COLUMNS {
            return Err(FormatError::BoundsExceeded {
                reason: "shredded_struct_count exceeds MAX_LOGICAL_COLUMNS",
            });
        }
        let min_dir_bytes = dir_count
            .checked_mul(5)
            .ok_or(FormatError::BoundsExceeded {
                reason: "shredded structs table size overflow",
            })?;
        cur.require_bytes(min_dir_bytes, "truncated shredded structs")?;
        let mut dirs = Vec::with_capacity(dir_count);
        let mut seen_cols = HashSet::with_capacity(dir_count);
        let mut node_budget = MAX_PHYSICAL_COLUMNS;
        for _ in 0..dir_count {
            let logical_col_idx = cur.read_u16()?;
            if (logical_col_idx as usize) >= schema.fields().len() {
                return Err(FormatError::SchemaMismatch {
                    reason: "shredded struct logical_col_idx out of bounds",
                });
            }
            if !seen_cols.insert(logical_col_idx) {
                return Err(FormatError::Corrupt {
                    reason: "duplicate shredded struct logical_col_idx in schema",
                });
            }
            let list_depth = cur.read_u8()?;
            let remaining_depth = MAX_NESTING_DEPTH
                .checked_sub(list_depth as usize + 1)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "shredded struct nesting exceeds MAX_NESTING_DEPTH",
                })?;
            let child_count = cur.read_u16()? as usize;
            if child_count > node_budget {
                return Err(FormatError::BoundsExceeded {
                    reason: "shredded struct child count exceeds node budget",
                });
            }
            let min_child_bytes =
                child_count
                    .checked_mul(7)
                    .ok_or(FormatError::BoundsExceeded {
                        reason: "shredded struct child table size overflow",
                    })?;
            cur.require_bytes(min_child_bytes, "truncated shredded struct children")?;
            let mut children = Vec::with_capacity(child_count);
            for _ in 0..child_count {
                children.push(decode_struct_field(
                    &mut cur,
                    remaining_depth,
                    &mut node_budget,
                )?);
            }
            dirs.push(ShreddedStructDir {
                logical_col_idx,
                list_depth,
                children,
            });
        }
        dirs
    } else {
        Vec::new()
    };

    let pack_hints = if (file_flags & FLAG_HAS_PACK_HINTS) != 0 {
        if pack_ids.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "FLAG_HAS_PACK_HINTS requires non-empty pack_ids",
            });
        }
        let min_hints_bytes =
            pack_ids
                .len()
                .checked_mul(PACK_HINT_FIXED_LEN)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "pack_hints table size overflow",
                })?;
        cur.require_bytes(min_hints_bytes, "truncated pack_hints")?;
        let mut hints = Vec::with_capacity(pack_ids.len());
        for _ in 0..pack_ids.len() {
            cur.require_bytes(PACK_HINT_FIXED_LEN, "truncated pack_hint entry")?;
            let file_len = cur.read_u64()?;
            let toc_stored_len = cur.read_u32()?;
            let chunk_count = cur.read_u32()?;
            let ts03_off = cur.read_u64()?;
            let ts03_len = cur.read_u32()?;
            let dict_off = cur.read_u64()?;
            let dict_len = cur.read_u32()?;
            let hint_flags = cur.read_u8()?;
            if (hint_flags & !(PACK_HINT_FLAG_HAS_EDGES | PACK_HINT_FLAG_HAS_INLINE_TOC)) != 0 {
                return Err(FormatError::Corrupt {
                    reason: "unknown ExternalPackHint flags",
                });
            }
            let bloom_len = cur.read_u16()? as usize;
            let compact_trigram_bloom = if bloom_len == 0 {
                None
            } else {
                if bloom_len > MAX_PACK_HINT_BLOOM_BYTES {
                    return Err(FormatError::BoundsExceeded {
                        reason: "pack hint bloom_len exceeds MAX_PACK_HINT_BLOOM_BYTES",
                    });
                }
                if !bloom_len.is_power_of_two()
                    || !(MIN_TRIGRAM_BLOOM_BYTES..=MAX_PACK_HINT_BLOOM_BYTES).contains(&bloom_len)
                {
                    return Err(FormatError::Corrupt {
                        reason: "invalid pack hint trigram bloom length",
                    });
                }
                let bloom_bytes = cur.read_exact(bloom_len)?.to_vec();
                Some(TrigramBloom::from_bytes(bloom_bytes)?)
            };
            let inline_toc = if (hint_flags & PACK_HINT_FLAG_HAS_INLINE_TOC) != 0 {
                let inline_len = cur.read_u32()? as usize;
                if inline_len > MAX_PACK_HINT_INLINE_TOC_BYTES {
                    return Err(FormatError::BoundsExceeded {
                        reason: "pack hint inline_toc exceeds MAX_PACK_HINT_INLINE_TOC_BYTES",
                    });
                }
                if inline_len == 0 {
                    return Err(FormatError::Corrupt {
                        reason: "empty pack hint inline_toc with flag set",
                    });
                }
                Some(Bytes::copy_from_slice(cur.read_exact(inline_len)?))
            } else {
                None
            };
            let hint = ExternalPackHint {
                file_len,
                toc_stored_len,
                chunk_count,
                ts03_off,
                ts03_len,
                dict_off,
                dict_len,
                has_edges: (hint_flags & PACK_HINT_FLAG_HAS_EDGES) != 0,
                compact_trigram_bloom,
                inline_toc,
            };
            validate_external_pack_hint(&hint)?;
            hints.push(hint);
        }
        hints
    } else {
        Vec::new()
    };

    if !cur.is_eof() {
        return Err(FormatError::Corrupt {
            reason: "trailing bytes after schema section",
        });
    }

    Ok(FileSchemaMeta {
        sort_cols,
        pack_ids,
        schema,
        locality_groups,
        shredded_maps,
        embedded_pack,
        pack_paths,
        arrow_schema_ipc,
        shredded_structs,
        pack_hints,
    })
}

fn decode_struct_field(
    cur: &mut Cursor<'_>,
    remaining_depth: usize,
    node_budget: &mut usize,
) -> Result<ShreddedStructField, FormatError> {
    if *node_budget == 0 {
        return Err(FormatError::BoundsExceeded {
            reason: "shredded struct field count exceeds MAX_PHYSICAL_COLUMNS",
        });
    }
    *node_budget -= 1;
    let field_idx = cur.read_u16()?;
    let phys_col_id = cur.read_u16()?;
    let list_depth = cur.read_u8()?;
    if (list_depth as usize) > MAX_NESTING_DEPTH {
        return Err(FormatError::BoundsExceeded {
            reason: "shredded struct field list_depth exceeds MAX_NESTING_DEPTH",
        });
    }
    let child_count = cur.read_u16()? as usize;
    let children = if child_count > 0 {
        let next_depth = remaining_depth.checked_sub(list_depth as usize + 1).ok_or(
            FormatError::BoundsExceeded {
                reason: "shredded struct nesting exceeds MAX_NESTING_DEPTH",
            },
        )?;
        if child_count > *node_budget {
            return Err(FormatError::BoundsExceeded {
                reason: "shredded struct child count exceeds node budget",
            });
        }
        let min_child_bytes = child_count
            .checked_mul(7)
            .ok_or(FormatError::BoundsExceeded {
                reason: "shredded struct child table size overflow",
            })?;
        cur.require_bytes(min_child_bytes, "truncated shredded struct children")?;
        let mut out = Vec::with_capacity(child_count);
        for _ in 0..child_count {
            out.push(decode_struct_field(cur, next_depth, node_budget)?);
        }
        out
    } else {
        Vec::new()
    };
    Ok(ShreddedStructField {
        field_idx,
        phys_col_id,
        list_depth,
        children,
    })
}

/// Decodes [`FileSchemaMeta`] from a Hot Tail Schema section slice assuming zero file flags.
pub fn decode_schema(bytes: &[u8]) -> Result<FileSchemaMeta, FormatError> {
    decode_schema_with_flags(bytes, 0)
}

fn encode_data_type(
    dt: &PhysicalType,
    out: &mut Vec<u8>,
    remaining_depth: usize,
) -> Result<(), FormatError> {
    match dt {
        PhysicalType::Null => out.push(0),
        PhysicalType::Bool => out.push(1),
        PhysicalType::Int8 => out.push(2),
        PhysicalType::Int16 => out.push(3),
        PhysicalType::Int32 => out.push(4),
        PhysicalType::Int64 => out.push(5),
        PhysicalType::UInt8 => out.push(6),
        PhysicalType::UInt16 => out.push(7),
        PhysicalType::UInt32 => out.push(8),
        PhysicalType::UInt64 => out.push(9),
        PhysicalType::Float16 => out.push(10),
        PhysicalType::Float32 => out.push(11),
        PhysicalType::Float64 => out.push(12),
        PhysicalType::Decimal128 { precision, scale } => {
            out.push(13);
            out.push(*precision);
            out.push(*scale as u8);
        }
        PhysicalType::Decimal256 { precision, scale } => {
            out.push(14);
            out.push(*precision);
            out.push(*scale as u8);
        }
        PhysicalType::Date32 => out.push(15),
        PhysicalType::Date64 => out.push(16),
        PhysicalType::Time32(unit) => {
            out.push(17);
            out.push(*unit as u8);
        }
        PhysicalType::Time64(unit) => {
            out.push(18);
            out.push(*unit as u8);
        }
        PhysicalType::Timestamp { unit, tz } => {
            out.push(19);
            out.push(*unit as u8);
            match tz {
                None => out.extend_from_slice(&0u16.to_le_bytes()),
                Some(s) => {
                    if s.is_empty() || s.len() > MAX_TZ_BYTES {
                        return Err(FormatError::InvalidBatch {
                            reason: "timestamp timezone must be 1..=256 UTF-8 bytes",
                        });
                    }
                    out.extend_from_slice(&(s.len() as u16).to_le_bytes());
                    out.extend_from_slice(s.as_bytes());
                }
            }
        }
        PhysicalType::Duration(unit) => {
            out.push(20);
            out.push(*unit as u8);
        }
        PhysicalType::Interval => out.push(21),
        PhysicalType::Utf8 => out.push(22),
        PhysicalType::Binary => out.push(23),
        PhysicalType::FixedSizeBinary(width) => {
            if *width == 0 || *width > MAX_FIXED_BINARY_WIDTH {
                return Err(FormatError::InvalidBatch {
                    reason: "FixedSizeBinary width out of range (1..=65536)",
                });
            }
            out.push(24);
            out.extend_from_slice(&width.to_le_bytes());
        }
        PhysicalType::List(inner) => {
            if remaining_depth == 0 {
                return Err(FormatError::BoundsExceeded {
                    reason: "PhysicalType::List nesting exceeds MAX_NESTING_DEPTH",
                });
            }
            out.push(25);
            encode_data_type(inner, out, remaining_depth - 1)?;
        }
        PhysicalType::Map {
            key_type,
            value_type,
            value_nullable,
        } => {
            if remaining_depth == 0 {
                return Err(FormatError::BoundsExceeded {
                    reason: "PhysicalType::Map nesting exceeds MAX_NESTING_DEPTH",
                });
            }
            out.push(26);
            encode_data_type(key_type, out, remaining_depth - 1)?;
            encode_data_type(value_type, out, remaining_depth - 1)?;
            out.push(u8::from(*value_nullable));
        }
        PhysicalType::FixedSizeList { item_type, len } => {
            if *len == 0 || *len > MAX_FIXED_LIST_LEN {
                return Err(FormatError::InvalidBatch {
                    reason: "FixedSizeList length out of range (1..=65536)",
                });
            }
            if remaining_depth == 0 {
                return Err(FormatError::BoundsExceeded {
                    reason: "PhysicalType::FixedSizeList nesting exceeds MAX_NESTING_DEPTH",
                });
            }
            out.push(27);
            out.extend_from_slice(&len.to_le_bytes());
            encode_data_type(item_type, out, remaining_depth - 1)?;
        }
        PhysicalType::Struct(fields) => {
            if remaining_depth == 0 {
                return Err(FormatError::BoundsExceeded {
                    reason: "PhysicalType::Struct nesting exceeds MAX_NESTING_DEPTH",
                });
            }
            let field_count =
                u16::try_from(fields.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "struct field count exceeds u16::MAX",
                })?;
            out.push(28);
            out.extend_from_slice(&field_count.to_le_bytes());
            let mut seen = HashSet::with_capacity(fields.len());
            for f in fields {
                if f.name.is_empty() {
                    return Err(FormatError::InvalidBatch {
                        reason: "struct field name cannot be empty",
                    });
                }
                if !seen.insert(f.name.as_str()) {
                    return Err(FormatError::InvalidBatch {
                        reason: "duplicate struct field name",
                    });
                }
                let nb = f.name.as_bytes();
                let nlen = u16::try_from(nb.len()).map_err(|_| FormatError::BoundsExceeded {
                    reason: "struct field name exceeds u16::MAX bytes",
                })?;
                out.extend_from_slice(&nlen.to_le_bytes());
                out.extend_from_slice(nb);
                encode_data_type(&f.data_type, out, remaining_depth - 1)?;
                out.push(u8::from(f.nullable));
            }
        }
    }
    Ok(())
}

fn validate_wire_data_type(dt: &PhysicalType, remaining_depth: usize) -> Result<(), FormatError> {
    dt.validate(remaining_depth).map_err(|err| match err {
        FormatError::InvalidBatch { reason } => FormatError::Corrupt { reason },
        other => other,
    })
}

fn decode_data_type(
    cur: &mut Cursor<'_>,
    remaining_depth: usize,
    remaining_nodes: &mut usize,
) -> Result<PhysicalType, FormatError> {
    if *remaining_nodes == 0 {
        return Err(FormatError::BoundsExceeded {
            reason: "schema type node count exceeds MAX_PHYSICAL_COLUMNS",
        });
    }
    *remaining_nodes -= 1;
    let tag = cur.read_u8()?;
    match tag {
        0 => Ok(PhysicalType::Null),
        1 => Ok(PhysicalType::Bool),
        2 => Ok(PhysicalType::Int8),
        3 => Ok(PhysicalType::Int16),
        4 => Ok(PhysicalType::Int32),
        5 => Ok(PhysicalType::Int64),
        6 => Ok(PhysicalType::UInt8),
        7 => Ok(PhysicalType::UInt16),
        8 => Ok(PhysicalType::UInt32),
        9 => Ok(PhysicalType::UInt64),
        10 => Ok(PhysicalType::Float16),
        11 => Ok(PhysicalType::Float32),
        12 => Ok(PhysicalType::Float64),
        13 => {
            let precision = cur.read_u8()?;
            let scale = cur.read_u8()? as i8;
            let dt = PhysicalType::Decimal128 { precision, scale };
            validate_wire_data_type(&dt, remaining_depth)?;
            Ok(dt)
        }
        14 => {
            let precision = cur.read_u8()?;
            let scale = cur.read_u8()? as i8;
            let dt = PhysicalType::Decimal256 { precision, scale };
            validate_wire_data_type(&dt, remaining_depth)?;
            Ok(dt)
        }
        15 => Ok(PhysicalType::Date32),
        16 => Ok(PhysicalType::Date64),
        17 => {
            let unit = TimeUnit::from_u8(cur.read_u8()?).ok_or(FormatError::Corrupt {
                reason: "invalid Time32 unit",
            })?;
            let dt = PhysicalType::Time32(unit);
            validate_wire_data_type(&dt, remaining_depth)?;
            Ok(dt)
        }
        18 => {
            let unit = TimeUnit::from_u8(cur.read_u8()?).ok_or(FormatError::Corrupt {
                reason: "invalid Time64 unit",
            })?;
            let dt = PhysicalType::Time64(unit);
            validate_wire_data_type(&dt, remaining_depth)?;
            Ok(dt)
        }
        19 => {
            let unit = TimeUnit::from_u8(cur.read_u8()?).ok_or(FormatError::Corrupt {
                reason: "invalid Timestamp unit",
            })?;
            let tz_len = cur.read_u16()? as usize;
            let tz = if tz_len == 0 {
                None
            } else {
                if tz_len > MAX_TZ_BYTES {
                    return Err(FormatError::BoundsExceeded {
                        reason: "timestamp timezone exceeds MAX_TZ_BYTES",
                    });
                }
                let tz_bytes = cur.read_exact(tz_len)?;
                let s = std::str::from_utf8(tz_bytes)
                    .map_err(|_| FormatError::Corrupt {
                        reason: "invalid utf-8 in timestamp timezone",
                    })?
                    .to_owned();
                Some(s)
            };
            Ok(PhysicalType::Timestamp { unit, tz })
        }
        20 => {
            let unit = TimeUnit::from_u8(cur.read_u8()?).ok_or(FormatError::Corrupt {
                reason: "invalid Duration unit",
            })?;
            Ok(PhysicalType::Duration(unit))
        }
        21 => Ok(PhysicalType::Interval),
        22 => Ok(PhysicalType::Utf8),
        23 => Ok(PhysicalType::Binary),
        24 => {
            let width = cur.read_u32()?;
            if width == 0 || width > MAX_FIXED_BINARY_WIDTH {
                return Err(FormatError::Corrupt {
                    reason: "FixedSizeBinary width out of range (1..=65536)",
                });
            }
            Ok(PhysicalType::FixedSizeBinary(width))
        }
        25 => {
            if remaining_depth == 0 {
                return Err(FormatError::BoundsExceeded {
                    reason: "PhysicalType::List nesting exceeds MAX_NESTING_DEPTH",
                });
            }
            let inner = decode_data_type(cur, remaining_depth - 1, remaining_nodes)?;
            Ok(PhysicalType::List(Box::new(inner)))
        }
        26 => {
            if remaining_depth == 0 {
                return Err(FormatError::BoundsExceeded {
                    reason: "PhysicalType::Map nesting exceeds MAX_NESTING_DEPTH",
                });
            }
            let key_type = decode_data_type(cur, remaining_depth - 1, remaining_nodes)?;
            let value_type = decode_data_type(cur, remaining_depth - 1, remaining_nodes)?;
            let value_nullable = match cur.read_u8()? {
                0 => false,
                1 => true,
                _ => {
                    return Err(FormatError::Corrupt {
                        reason: "invalid value_nullable byte in PhysicalType::Map",
                    });
                }
            };
            Ok(PhysicalType::Map {
                key_type: Box::new(key_type),
                value_type: Box::new(value_type),
                value_nullable,
            })
        }
        27 => {
            let len = cur.read_u32()?;
            if len == 0 || len > MAX_FIXED_LIST_LEN {
                return Err(FormatError::Corrupt {
                    reason: "FixedSizeList length out of range (1..=65536)",
                });
            }
            if remaining_depth == 0 {
                return Err(FormatError::BoundsExceeded {
                    reason: "PhysicalType::FixedSizeList nesting exceeds MAX_NESTING_DEPTH",
                });
            }
            let item_type = decode_data_type(cur, remaining_depth - 1, remaining_nodes)?;
            Ok(PhysicalType::FixedSizeList {
                item_type: Box::new(item_type),
                len,
            })
        }
        28 => {
            if remaining_depth == 0 {
                return Err(FormatError::BoundsExceeded {
                    reason: "PhysicalType::Struct nesting exceeds MAX_NESTING_DEPTH",
                });
            }
            let field_count = cur.read_u16()? as usize;
            if field_count > *remaining_nodes {
                return Err(FormatError::BoundsExceeded {
                    reason: "struct field count exceeds remaining schema node budget",
                });
            }
            let min_bytes = field_count
                .checked_mul(5)
                .ok_or(FormatError::BoundsExceeded {
                    reason: "struct field table size overflow",
                })?;
            cur.require_bytes(min_bytes, "truncated struct fields")?;
            let mut fields = Vec::with_capacity(field_count);
            let mut seen_names = HashSet::with_capacity(field_count);
            for _ in 0..field_count {
                let name_len = cur.read_u16()? as usize;
                if name_len == 0 {
                    return Err(FormatError::Corrupt {
                        reason: "struct field name cannot be empty",
                    });
                }
                let name_slice = cur.read_exact(name_len)?;
                let name = std::str::from_utf8(name_slice)
                    .map_err(|_| FormatError::Corrupt {
                        reason: "invalid utf-8 struct field name",
                    })?
                    .to_owned();
                if !seen_names.insert(name.clone()) {
                    return Err(FormatError::Corrupt {
                        reason: "duplicate struct field name in schema",
                    });
                }
                let data_type = decode_data_type(cur, remaining_depth - 1, remaining_nodes)?;
                let nullable = match cur.read_u8()? {
                    0 => false,
                    1 => true,
                    _ => {
                        return Err(FormatError::Corrupt {
                            reason: "invalid nullable byte in struct field",
                        });
                    }
                };
                fields.push(FormatField::new(name, data_type, nullable));
            }
            Ok(PhysicalType::Struct(fields))
        }
        _ => Err(FormatError::Corrupt {
            reason: "unknown PhysicalType tag in schema",
        }),
    }
}

/// Compresses `raw` using `codec` only if `compressed.len() + 16 < raw.len()`,
/// the expansion ratio fits within `MAX_DECOMPRESS_RATIO * stored + MAX_DECOMPRESS_SLACK`,
/// and (when `min_savings_pct > 0 && raw.len() >= 1024`) the compressed payload saves at
/// least `min_savings_pct` percent of `raw.len()`.
///
/// Otherwise falls back to `(Codec::None, raw.to_vec())`.
#[cfg(feature = "write")]
pub fn compress_guarded_min_savings(
    raw: &[u8],
    codec: Codec,
    zstd_level: i32,
    min_savings_pct: u8,
) -> Result<(Codec, Vec<u8>), FormatError> {
    if raw.is_empty() {
        return Ok((Codec::None, Vec::new()));
    }
    let compressed = match codec {
        Codec::None => return Ok((Codec::None, raw.to_vec())),
        Codec::Lz4 => compress_lz4_block(raw)?,
        Codec::Zstd => compress_zstd(raw, zstd_level)?,
    };
    let ratio_ok = (raw.len() as u64)
        <= (compressed.len() as u64)
            .saturating_mul(MAX_DECOMPRESS_RATIO)
            .saturating_add(MAX_DECOMPRESS_SLACK);
    let savings_ok = if min_savings_pct > 0 && raw.len() >= 1024 {
        let keep_pct = u64::from(100u8.saturating_sub(min_savings_pct));
        (compressed.len() as u64).saturating_mul(100) <= (raw.len() as u64).saturating_mul(keep_pct)
    } else {
        true
    };
    if compressed.len().saturating_add(16) < raw.len() && ratio_ok && savings_ok {
        Ok((codec, compressed))
    } else {
        Ok((Codec::None, raw.to_vec()))
    }
}

/// Compresses `raw` using `codec` only if `compressed.len() + 16 < raw.len()` and
/// the expansion ratio fits within `MAX_DECOMPRESS_RATIO * stored + MAX_DECOMPRESS_SLACK`.
///
/// Otherwise falls back to `(Codec::None, raw.to_vec())`.
#[cfg(feature = "write")]
pub fn compress_guarded(
    raw: &[u8],
    codec: Codec,
    zstd_level: i32,
) -> Result<(Codec, Vec<u8>), FormatError> {
    compress_guarded_min_savings(raw, codec, zstd_level, 0)
}

/// Decompresses `stored` into `raw_len` bytes after enforcing `max_raw` and the
/// `MAX_DECOMPRESS_RATIO * stored + MAX_DECOMPRESS_SLACK` expansion ratio guard BEFORE allocating.
pub fn decompress_checked(
    stored: &[u8],
    codec: Codec,
    raw_len: usize,
    max_raw: usize,
) -> Result<Vec<u8>, FormatError> {
    check_decompress_bounds(raw_len, stored.len(), max_raw)?;
    match codec {
        Codec::None => {
            if stored.len() != raw_len {
                return Err(FormatError::Corrupt {
                    reason: "uncompressed payload length mismatch",
                });
            }
            Ok(stored.to_vec())
        }
        Codec::Lz4 => {
            let out =
                lz4_flex::block::decompress(stored, raw_len).map_err(|_| FormatError::Corrupt {
                    reason: "lz4 block decompression failed",
                })?;
            if out.len() != raw_len {
                return Err(FormatError::Corrupt {
                    reason: "lz4 decompressed length mismatch",
                });
            }
            Ok(out)
        }
        Codec::Zstd => {
            let out = decompress_zstd(stored, raw_len)?;
            if out.len() != raw_len {
                return Err(FormatError::Corrupt {
                    reason: "zstd decompressed length mismatch",
                });
            }
            Ok(out)
        }
    }
}

/// Decompresses a payload into `scratch` (reusing its allocation without zero-filling on Zstd
/// or same/smaller LZ4), or borrows `stored` directly with zero copy when `codec == Codec::None`.
pub(crate) fn decompress_checked_into<'a>(
    stored: &'a [u8],
    codec: Codec,
    raw_len: usize,
    max_raw: usize,
    scratch: &'a mut Vec<u8>,
) -> Result<&'a [u8], FormatError> {
    check_decompress_bounds(raw_len, stored.len(), max_raw)?;
    match codec {
        Codec::None => {
            if stored.len() != raw_len {
                return Err(FormatError::Corrupt {
                    reason: "uncompressed payload length mismatch",
                });
            }
            Ok(stored)
        }
        Codec::Lz4 => {
            if scratch.capacity() > raw_len.saturating_add(256 * 1024) {
                *scratch = vec![0u8; raw_len];
            } else {
                scratch.resize(raw_len, 0);
            }
            let written = lz4_flex::block::decompress_into(stored, scratch).map_err(|_| {
                FormatError::Corrupt {
                    reason: "lz4 block decompression failed",
                }
            })?;
            if written != raw_len {
                return Err(FormatError::Corrupt {
                    reason: "lz4 decompressed length mismatch",
                });
            }
            Ok(&scratch[..raw_len])
        }
        Codec::Zstd => {
            #[cfg(not(miri))]
            {
                decompress_zstd_into(stored, raw_len, None, scratch)?;
                Ok(&scratch[..raw_len])
            }
            #[cfg(miri)]
            {
                let _ = (stored, raw_len, scratch);
                Err(FormatError::UnsupportedFeature { mask: 0x02 })
            }
        }
    }
}

/// Checks decompression size and zip-bomb ratio bounds before allocating.
pub fn check_decompress_bounds(
    raw_len: usize,
    stored_len: usize,
    max_raw: usize,
) -> Result<(), FormatError> {
    if raw_len > max_raw {
        return Err(FormatError::BoundsExceeded {
            reason: "decompressed length exceeds maximum allowed",
        });
    }
    let max_by_ratio = (stored_len as u64)
        .saturating_mul(MAX_DECOMPRESS_RATIO)
        .saturating_add(MAX_DECOMPRESS_SLACK);
    if (raw_len as u64) > max_by_ratio {
        return Err(FormatError::BoundsExceeded {
            reason: "decompressed ratio exceeds MAX_DECOMPRESS_RATIO + slack",
        });
    }
    Ok(())
}

#[cfg(all(feature = "write", not(miri)))]
fn compress_zstd(raw: &[u8], level: i32) -> Result<Vec<u8>, FormatError> {
    use std::cell::RefCell;
    thread_local! {
        static COMP: RefCell<Option<(i32, zstd::bulk::Compressor<'static>)>> =
            const { RefCell::new(None) };
    }
    COMP.with(|cell| {
        let mut guard = cell.borrow_mut();
        let needs_new = match guard.as_ref() {
            Some((cached_lvl, _)) => *cached_lvl != level,
            None => true,
        };
        if needs_new {
            let comp = zstd::bulk::Compressor::new(level).map_err(|_| FormatError::Corrupt {
                reason: "zstd compressor init failed",
            })?;
            *guard = Some((level, comp));
        }
        let (_, comp) = guard.as_mut().ok_or(FormatError::Corrupt {
            reason: "zstd compressor missing",
        })?;
        comp.compress(raw).map_err(|_| FormatError::Corrupt {
            reason: "zstd compression failed",
        })
    })
}

#[cfg(all(feature = "write", miri))]
fn compress_zstd(_raw: &[u8], _level: i32) -> Result<Vec<u8>, FormatError> {
    Err(FormatError::UnsupportedFeature { mask: 0x02 })
}

#[cfg(all(not(miri), not(target_arch = "wasm32")))]
fn decompress_zstd_into(
    stored: &[u8],
    raw_len: usize,
    dict: Option<&PackDecoderDict>,
    out: &mut Vec<u8>,
) -> Result<(), FormatError> {
    use std::cell::RefCell;
    thread_local! {
        static DCTX: RefCell<Option<zstd::zstd_safe::DCtx<'static>>> =
            const { RefCell::new(None) };
    }
    DCTX.with(|cell| {
        let mut guard = cell.borrow_mut();
        if guard.is_none() {
            *guard = Some(
                zstd::zstd_safe::DCtx::try_create().ok_or(FormatError::Corrupt {
                    reason: "zstd decompressor init failed",
                })?,
            );
        }
        let Some(dctx) = guard.as_mut() else {
            return Err(FormatError::Corrupt {
                reason: "zstd decompressor init failed",
            });
        };
        out.clear();
        // Reuse existing scratch without zero-filling; round upward allocations to the next
        // 16 KiB bucket via `reserve_exact` so monotonically varying frames (e.g. 28-45 KiB)
        // do not thrash reallocations while keeping `dstCapacity` strictly bounded within
        // `raw_len + 256 KiB` (never doubling to 2x `raw_len`).
        let target_cap = if raw_len >= 4096 {
            raw_len
                .checked_next_multiple_of(16 * 1024)
                .unwrap_or(raw_len)
                .min(MAX_BLOCK_RAW_BYTES)
                .max(raw_len)
        } else {
            raw_len
        };
        if out.capacity() > raw_len.saturating_add(256 * 1024) {
            *out = Vec::with_capacity(target_cap);
        } else if out.capacity() < raw_len {
            out.reserve_exact(target_cap);
        }
        let written = if let Some(d) = dict {
            dctx.decompress_using_ddict(out, stored, d.inner.as_ddict())
                .map_err(|_| FormatError::Corrupt {
                    reason: "zstd dict decompression failed",
                })?
        } else {
            dctx.decompress(out, stored)
                .map_err(|_| FormatError::Corrupt {
                    reason: "zstd decompression failed",
                })?
        };
        if written != raw_len || out.len() != raw_len {
            return Err(FormatError::Corrupt {
                reason: if dict.is_some() {
                    "zstd dict decompressed length mismatch"
                } else {
                    "zstd decompressed length mismatch"
                },
            });
        }
        Ok(())
    })
}

/// Zstd frame header fields that must be checked before any decoder allocation.
///
/// Parsed by [`parse_zstd_frame_header`] (RFC 8878 section 3.1.1.1); the decoder does not expose
/// the dictionary ID or the window size of a frame it has not yet initialised.
#[cfg(any(target_arch = "wasm32", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ZstdFrameHeaderMeta {
    window_size: u64,
    content_size: Option<u64>,
    dict_id: Option<u32>,
}

/// Reads an `n`-byte little-endian integer at `*pos` (`n <= 8`) and advances `*pos`.
#[cfg(any(target_arch = "wasm32", test))]
fn read_zstd_header_le(stored: &[u8], pos: &mut usize, n: usize) -> Result<u64, FormatError> {
    let end = pos.checked_add(n).ok_or(FormatError::Corrupt {
        reason: "invalid zstd frame header",
    })?;
    let bytes = stored.get(*pos..end).ok_or(FormatError::Corrupt {
        reason: "zstd frame header truncated",
    })?;
    *pos = end;
    let mut value = 0u64;
    for (i, b) in bytes.iter().enumerate() {
        value |= u64::from(*b) << (8 * i);
    }
    Ok(value)
}

/// Parses the Zstd frame header of `stored` without initialising a decoder.
///
/// Rejects skippable frames, the reserved header bit and window descriptors whose
/// exponent would overflow `u64` (`BoundsExceeded`), so untrusted input never reaches an
/// allocation sized by the header.
#[cfg(any(target_arch = "wasm32", test))]
fn parse_zstd_frame_header(stored: &[u8]) -> Result<ZstdFrameHeaderMeta, FormatError> {
    let mut pos = 0usize;
    let magic = read_zstd_header_le(stored, &mut pos, 4)?;
    if magic != 0xFD2F_B528 {
        return Err(FormatError::Corrupt {
            reason: "invalid zstd frame magic",
        });
    }
    let fhd = read_zstd_header_le(stored, &mut pos, 1)? as u8;
    if (fhd & 0x08) != 0 {
        return Err(FormatError::Corrupt {
            reason: "reserved zstd frame header bit set",
        });
    }
    let fcs_flag = fhd >> 6;
    let single_segment = (fhd & 0x20) != 0;
    let did_flag = fhd & 0x03;

    let mut window_size = 0u64;
    if !single_segment {
        let window_desc = read_zstd_header_le(stored, &mut pos, 1)? as u8;
        let exp = u32::from(window_desc >> 3);
        let mantissa = u64::from(window_desc & 0x07);
        if 10 + exp > 62 {
            return Err(FormatError::BoundsExceeded {
                reason: "zstd window descriptor exceeds 2^62",
            });
        }
        let base = 1u64 << (10 + exp);
        window_size = base + (base >> 3) * mantissa;
    }

    let dict_id_len = match did_flag {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 4,
    };
    let dict_id = match read_zstd_header_le(stored, &mut pos, dict_id_len)? {
        0 => None,
        id => Some(id as u32),
    };

    let fcs_len = match fcs_flag {
        0 if single_segment => 1,
        0 => 0,
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let content_size = if fcs_len == 0 {
        None
    } else {
        let raw = read_zstd_header_le(stored, &mut pos, fcs_len)?;
        Some(if fcs_flag == 1 { raw + 256 } else { raw })
    };

    if single_segment {
        window_size = content_size.ok_or(FormatError::Corrupt {
            reason: "zstd single-segment frame without content size",
        })?;
    }
    Ok(ZstdFrameHeaderMeta {
        window_size,
        content_size,
        dict_id,
    })
}

/// Pure-Rust Zstd frame decoder (`ruzstd`) used on `wasm32`; the native build tests it against C `zstd`.
///
/// Checks the header bounds before the decoder allocates, binds a trained dictionary when given,
/// refuses output longer than `raw_len`, rejects trailing input and verifies the XXH64 content
/// checksum whenever the frame carries one.
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn decompress_zstd_pure_rust_into(
    stored: &[u8],
    raw_len: usize,
    dict_bytes: Option<&[u8]>,
    out: &mut Vec<u8>,
) -> Result<(), FormatError> {
    use ruzstd::decoding::{BlockDecodingStrategy, Dictionary, FrameDecoder};

    let corrupt = |reason: &'static str| FormatError::Corrupt { reason };
    let hdr = parse_zstd_frame_header(stored)?;
    if raw_len > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "decompressed length exceeds maximum allowed",
        });
    }
    if hdr.window_size > MAX_BLOCK_RAW_BYTES as u64 {
        return Err(FormatError::BoundsExceeded {
            reason: "zstd window exceeds maximum allowed",
        });
    }
    if let Some(fcs) = hdr.content_size
        && fcs != raw_len as u64
    {
        return Err(corrupt("zstd content size mismatch"));
    }

    let mut decoder = FrameDecoder::new();
    let mut src = stored;
    let mut dict_id = None;
    if let Some(db) = dict_bytes {
        if db.len() < 8 {
            return Err(corrupt("invalid zstd pack dictionary"));
        }
        let dict: Dictionary =
            Dictionary::decode_dict(db).map_err(|_| corrupt("invalid zstd pack dictionary"))?;
        dict_id = Some(dict.id);
        decoder
            .add_dict(dict)
            .map_err(|_| corrupt("invalid zstd pack dictionary"))?;
    }
    decoder
        .init(&mut src)
        .map_err(|_| corrupt("zstd frame header decode failed"))?;
    if let (None, Some(id)) = (hdr.dict_id, dict_id) {
        // The frame omits its dictionary ID; bind the supplied dictionary explicitly (as C zstd's
        // `decompress_using_ddict` does).
        decoder
            .force_dict(id)
            .map_err(|_| corrupt("zstd dictionary binding failed"))?;
    }

    out.clear();
    out.reserve_exact(raw_len);
    let drain = |decoder: &mut FrameDecoder, out: &mut Vec<u8>| -> Result<(), FormatError> {
        if let Some(chunk) = decoder.collect() {
            if out
                .len()
                .checked_add(chunk.len())
                .is_none_or(|n| n > raw_len)
            {
                return Err(corrupt("zstd frame decodes past declared length"));
            }
            out.extend_from_slice(&chunk);
        }
        Ok(())
    };
    while !decoder.is_finished() {
        let before = decoder.blocks_decoded();
        decoder
            .decode_blocks(&mut src, BlockDecodingStrategy::UptoBytes(64 * 1024))
            .map_err(|_| corrupt("zstd frame decode failed"))?;
        drain(&mut decoder, out)?;
        if !decoder.is_finished() && decoder.blocks_decoded() == before {
            return Err(corrupt("zstd frame made no progress"));
        }
    }
    drain(&mut decoder, out)?;

    if !src.is_empty() {
        return Err(corrupt("trailing bytes after zstd frame"));
    }
    if out.len() != raw_len {
        return Err(corrupt("zstd decompressed length mismatch"));
    }
    if let Some(expected) = decoder.get_checksum_from_data()
        && decoder.get_calculated_checksum() != Some(expected)
    {
        return Err(FormatError::ChecksumMismatch {
            context: "zstd frame content checksum",
        });
    }
    Ok(())
}

#[cfg(all(not(miri), target_arch = "wasm32"))]
fn decompress_zstd_into(
    stored: &[u8],
    raw_len: usize,
    dict: Option<&PackDecoderDict>,
    out: &mut Vec<u8>,
) -> Result<(), FormatError> {
    decompress_zstd_pure_rust_into(stored, raw_len, dict.map(|d| &*d.raw_bytes), out)
}

#[cfg(not(miri))]
fn decompress_zstd(stored: &[u8], raw_len: usize) -> Result<Vec<u8>, FormatError> {
    let mut out = Vec::with_capacity(raw_len);
    decompress_zstd_into(stored, raw_len, None, &mut out)?;
    Ok(out)
}

#[cfg(miri)]
fn decompress_zstd(_stored: &[u8], _raw_len: usize) -> Result<Vec<u8>, FormatError> {
    Err(FormatError::UnsupportedFeature { mask: 0x02 })
}

/// Prepared Zstd encoder dictionary for `.ctpk` pack frames.
///
/// Digests trained dictionary bytes once into a reusable `ZSTD_CDict` that can be shared
/// across worker threads via `Arc<PackEncoderDict>` and bound to per-worker
/// [`PackDictCompressor`] instances in O(1) without re-digesting the dictionary.
#[cfg(feature = "write")]
pub struct PackEncoderDict {
    #[cfg(not(miri))]
    inner: zstd::dict::EncoderDictionary<'static>,
    dict_len: usize,
}

#[cfg(feature = "write")]
impl fmt::Debug for PackEncoderDict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackEncoderDict")
            .field("dict_len", &self.dict_len)
            .finish()
    }
}

#[cfg(feature = "write")]
impl PackEncoderDict {
    /// Prepares a Zstd encoder dictionary from raw trained dictionary bytes at `zstd_level`.
    #[cfg(not(miri))]
    pub fn new(zstd_level: i32, dict_bytes: &[u8]) -> Result<Self, FormatError> {
        if dict_bytes.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "empty pack dictionary",
            });
        }
        if dict_bytes.len() > MAX_PACK_DICT_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "pack dictionary exceeds MAX_PACK_DICT_BYTES",
            });
        }
        let inner =
            zstd::dict::EncoderDictionary::try_copy(dict_bytes, zstd_level).map_err(|_| {
                FormatError::Corrupt {
                    reason: "invalid zstd pack encoder dictionary",
                }
            })?;
        Ok(Self {
            inner,
            dict_len: dict_bytes.len(),
        })
    }

    /// Returns `FormatError::UnsupportedFeature` under Miri where Zstd C FFI is disabled.
    #[cfg(miri)]
    pub fn new(_zstd_level: i32, _dict_bytes: &[u8]) -> Result<Self, FormatError> {
        Err(FormatError::UnsupportedFeature { mask: 0x02 })
    }
}

/// Prepared Zstd bulk compressor bound to a trained `.ctpk` dictionary.
#[cfg(feature = "write")]
pub struct PackDictCompressor {
    #[cfg(not(miri))]
    inner: zstd::bulk::Compressor<'static>,
    #[cfg(not(miri))]
    prepared: Arc<PackEncoderDict>,
    dict_len: usize,
}

#[cfg(feature = "write")]
impl fmt::Debug for PackDictCompressor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackDictCompressor")
            .field("dict_len", &self.dict_len)
            .finish()
    }
}

#[cfg(feature = "write")]
impl PackDictCompressor {
    /// Creates a Zstd bulk compressor initialized with a trained `.ctpk` dictionary.
    #[cfg(not(miri))]
    pub fn new(zstd_level: i32, dict_bytes: &[u8]) -> Result<Self, FormatError> {
        let dict = Arc::new(PackEncoderDict::new(zstd_level, dict_bytes)?);
        Self::from_prepared(&dict)
    }

    /// Creates a Zstd bulk compressor attached to a pre-digested [`PackEncoderDict`] in O(1).
    #[cfg(not(miri))]
    pub fn from_prepared(dict: &Arc<PackEncoderDict>) -> Result<Self, FormatError> {
        let inner = zstd::bulk::Compressor::new(0).map_err(|_| FormatError::Corrupt {
            reason: "zstd dict compressor init failed",
        })?;
        Ok(Self {
            inner,
            prepared: Arc::clone(dict),
            dict_len: dict.dict_len,
        })
    }

    /// Compresses `raw` using the prepared `ZSTD_CDict` without rebuilding dictionary tables.
    #[cfg(not(miri))]
    fn compress(&mut self, raw: &[u8]) -> Result<Vec<u8>, FormatError> {
        let mut buffer = Vec::with_capacity(zstd::zstd_safe::compress_bound(raw.len()));
        self.inner
            .context_mut()
            .compress_using_cdict(&mut buffer, raw, self.prepared.inner.as_cdict())
            .map_err(|_| FormatError::Corrupt {
                reason: "zstd dict compression failed",
            })?;
        Ok(buffer)
    }

    /// Returns `FormatError::UnsupportedFeature` under Miri where Zstd C FFI is disabled.
    #[cfg(miri)]
    pub fn new(_zstd_level: i32, _dict_bytes: &[u8]) -> Result<Self, FormatError> {
        Err(FormatError::UnsupportedFeature { mask: 0x02 })
    }

    /// Returns `FormatError::UnsupportedFeature` under Miri where Zstd C FFI is disabled.
    #[cfg(miri)]
    pub fn from_prepared(_dict: &Arc<PackEncoderDict>) -> Result<Self, FormatError> {
        Err(FormatError::UnsupportedFeature { mask: 0x02 })
    }
}

/// Prepared Zstd decoder dictionary for `.ctpk` pack frames.
pub struct PackDecoderDict {
    #[cfg(all(not(miri), not(target_arch = "wasm32")))]
    inner: zstd::dict::DecoderDictionary<'static>,
    /// Trained dictionary bytes, validated by `ruzstd` in [`PackDecoderDict::new`] on `wasm32`.
    #[cfg(all(not(miri), target_arch = "wasm32"))]
    raw_bytes: Arc<[u8]>,
    dict_len: usize,
}

impl fmt::Debug for PackDecoderDict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackDecoderDict")
            .field("dict_len", &self.dict_len)
            .finish()
    }
}

impl PackDecoderDict {
    /// Prepares a Zstd decoder dictionary from raw trained dictionary bytes.
    #[cfg(all(not(miri), target_arch = "wasm32"))]
    pub fn new(dict_bytes: &[u8]) -> Result<Self, FormatError> {
        if dict_bytes.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "empty pack dictionary",
            });
        }
        if dict_bytes.len() > MAX_PACK_DICT_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "pack dictionary exceeds MAX_PACK_DICT_BYTES",
            });
        }
        // Header bytes 0..8 are read unguarded by `ruzstd`'s `Dictionary::decode_dict`.
        if dict_bytes.len() < 8 {
            return Err(FormatError::Corrupt {
                reason: "invalid zstd pack dictionary",
            });
        }
        ruzstd::decoding::Dictionary::decode_dict(dict_bytes).map_err(|_| {
            FormatError::Corrupt {
                reason: "invalid zstd pack dictionary",
            }
        })?;
        Ok(Self {
            raw_bytes: Arc::from(dict_bytes),
            dict_len: dict_bytes.len(),
        })
    }

    #[cfg(all(not(miri), not(target_arch = "wasm32")))]
    pub fn new(dict_bytes: &[u8]) -> Result<Self, FormatError> {
        if dict_bytes.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "empty pack dictionary",
            });
        }
        if dict_bytes.len() > MAX_PACK_DICT_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "pack dictionary exceeds MAX_PACK_DICT_BYTES",
            });
        }
        let inner = zstd::dict::DecoderDictionary::try_copy(dict_bytes).map_err(|_| {
            FormatError::Corrupt {
                reason: "invalid zstd pack dictionary",
            }
        })?;
        Ok(Self {
            inner,
            dict_len: dict_bytes.len(),
        })
    }

    /// Returns `FormatError::UnsupportedFeature` under Miri where Zstd C FFI is disabled.
    #[cfg(miri)]
    pub fn new(_dict_bytes: &[u8]) -> Result<Self, FormatError> {
        Err(FormatError::UnsupportedFeature { mask: 0x02 })
    }
}

/// Reusable per-worker scratch buffer for `.ctpk` pack frame decompression.
///
/// Backed by a thread-local `ZSTD_DCtx` so dict and non-dict Zstd frames reuse one context per
/// thread with zero `ZSTD_createDCtx`/`ZSTD_freeDCtx` per query, while `scratch` avoids repeated
/// per-frame heap allocations during sparse takes and streaming substring scans.
pub(crate) struct PackFrameDecompressor<'a> {
    scratch: Vec<u8>,
    _marker: std::marker::PhantomData<&'a PackDecoderDict>,
}

impl fmt::Debug for PackFrameDecompressor<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackFrameDecompressor")
            .field("scratch_cap", &self.scratch.capacity())
            .finish()
    }
}

impl<'a> PackFrameDecompressor<'a> {
    /// Creates an empty reusable pack frame decompressor.
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            scratch: Vec::new(),
            _marker: std::marker::PhantomData,
        }
    }

    /// Decompresses a Zstd dictionary-compressed frame payload into a freshly owned `Vec<u8>`.
    #[cfg(not(miri))]
    pub(crate) fn decompress_with_dict(
        &mut self,
        stored: &[u8],
        raw_len: usize,
        dict: &'a PackDecoderDict,
    ) -> Result<Vec<u8>, FormatError> {
        let mut out = Vec::with_capacity(raw_len);
        decompress_zstd_into(stored, raw_len, Some(dict), &mut out)?;
        Ok(out)
    }

    /// Returns `FormatError::UnsupportedFeature` under Miri where Zstd C FFI is disabled.
    #[cfg(miri)]
    pub(crate) fn decompress_with_dict(
        &mut self,
        _stored: &[u8],
        _raw_len: usize,
        _dict: &'a PackDecoderDict,
    ) -> Result<Vec<u8>, FormatError> {
        Err(FormatError::UnsupportedFeature { mask: 0x02 })
    }

    /// Verifies and decompresses a `.ctpk` `PF` pack frame into the internal reusable `scratch`
    /// buffer, returning a borrowed slice of the decoded frame bytes.
    #[cfg(test)]
    pub(crate) fn read_frame_into_scratch(
        &mut self,
        frame: &[u8],
        max_raw: usize,
        dict: Option<&'a PackDecoderDict>,
    ) -> Result<(Codec, u8, &[u8]), FormatError> {
        let vf = parse_verified_pack_frame(frame, max_raw)?;
        let codec = vf.codec;
        let flags = vf.flags;
        let decoded = self.decompress_verified_frame_into_scratch(vf, max_raw, dict)?;
        Ok((codec, flags, decoded))
    }

    /// Decompresses a pack frame whose header and CRC-32C have already been verified via
    /// [`VerifiedPackFrame`] into the internal reusable `scratch` buffer, avoiding a duplicate
    /// CRC pass.
    pub(crate) fn decompress_verified_frame_into_scratch(
        &mut self,
        vf: VerifiedPackFrame<'_>,
        max_raw: usize,
        dict: Option<&'a PackDecoderDict>,
    ) -> Result<&[u8], FormatError> {
        check_decompress_bounds(vf.raw_len, vf.stored.len(), max_raw)?;
        if (vf.flags & PACK_FRAME_FLAG_USES_DICT) != 0 {
            if vf.codec != Codec::Zstd {
                return Err(FormatError::Corrupt {
                    reason: "pack frame dict flag requires zstd codec",
                });
            }
            let dict = dict.ok_or(FormatError::Corrupt {
                reason: "pack frame requires dictionary but none provided",
            })?;
            #[cfg(not(miri))]
            {
                decompress_zstd_into(vf.stored, vf.raw_len, Some(dict), &mut self.scratch)?;
            }
            #[cfg(miri)]
            {
                let _ = (vf.stored, vf.raw_len, dict);
                return Err(FormatError::UnsupportedFeature { mask: 0x02 });
            }
        } else if vf.codec == Codec::None {
            if vf.stored.len() != vf.raw_len {
                return Err(FormatError::Corrupt {
                    reason: "uncompressed payload length mismatch",
                });
            }
            self.scratch.clear();
            self.scratch.extend_from_slice(vf.stored);
        } else {
            let _ = decompress_checked_into(
                vf.stored,
                vf.codec,
                vf.raw_len,
                max_raw,
                &mut self.scratch,
            )?;
        }
        Ok(&self.scratch[..vf.raw_len])
    }
}

/// Metadata returned when writing a framed block or pack frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(feature = "write")]
pub struct FramedWriteInfo {
    /// Actual codec chosen after the incompressibility guard.
    pub codec: Codec,
    /// Stored payload byte length (excluding the 16-byte header).
    pub stored_len: u32,
    /// Uncompressed payload byte length.
    pub raw_len: u32,
    /// Header-inclusive CRC-32C over the 12-byte header prefix and stored payload bytes.
    pub crc32c: u32,
}

/// Computes the header-inclusive CRC-32C for a `.cetra` `SB` data block frame.
#[inline]
pub(crate) fn block_frame_crc(header_prefix_12: &[u8], stored: &[u8]) -> u32 {
    crc32c::crc32c_append(crc32c::crc32c(header_prefix_12), stored)
}

/// Computes the header-inclusive CRC-32C for a `.ctpk` `PF` pack frame.
#[inline]
pub(crate) fn pack_frame_crc(header_prefix_12: &[u8], stored: &[u8]) -> u32 {
    crc32c::crc32c_append(crc32c::crc32c(header_prefix_12), stored)
}

/// Writes a 16-byte `SB` block header followed by the guarded compressed payload,
/// requiring at least `min_savings_pct` compression savings when `min_savings_pct > 0 && raw.len() >= 1024`.
#[cfg(feature = "write")]
pub fn write_framed_block_with_min_savings(
    encoding: Encoding,
    raw: &[u8],
    codec: Codec,
    zstd_level: i32,
    min_savings_pct: u8,
    out: &mut Vec<u8>,
) -> Result<FramedWriteInfo, FormatError> {
    if raw.len() > MAX_BLOCK_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "block raw payload exceeds MAX_BLOCK_RAW_BYTES",
        });
    }
    let raw_len = u32::try_from(raw.len()).map_err(|_| FormatError::BoundsExceeded {
        reason: "block raw_len overflows u32",
    })?;
    let (actual_codec, stored) =
        compress_guarded_min_savings(raw, codec, zstd_level, min_savings_pct)?;
    let stored_len = u32::try_from(stored.len()).map_err(|_| FormatError::BoundsExceeded {
        reason: "block stored_len overflows u32",
    })?;
    let mut header_prefix = [0u8; 12];
    header_prefix[0..2].copy_from_slice(&BLOCK_MAGIC);
    header_prefix[2] = encoding as u8;
    header_prefix[3] = actual_codec as u8;
    header_prefix[4..8].copy_from_slice(&raw_len.to_le_bytes());
    header_prefix[8..12].copy_from_slice(&stored_len.to_le_bytes());
    let crc = block_frame_crc(&header_prefix, &stored);

    out.reserve(BLOCK_FRAME_HEADER_LEN + stored.len());
    out.extend_from_slice(&header_prefix);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&stored);

    Ok(FramedWriteInfo {
        codec: actual_codec,
        stored_len,
        raw_len,
        crc32c: crc,
    })
}

/// Writes a 16-byte `SB` block header followed by the guarded compressed payload.
#[cfg(feature = "write")]
pub fn write_framed_block(
    encoding: Encoding,
    raw: &[u8],
    codec: Codec,
    zstd_level: i32,
    out: &mut Vec<u8>,
) -> Result<FramedWriteInfo, FormatError> {
    write_framed_block_with_min_savings(encoding, raw, codec, zstd_level, 0, out)
}

/// Single-pass adaptive `SB` block framing comparing LZ4 vs Zstd once (zero duplicate Zstd
/// compression) when `codec == Codec::Zstd` and `lz4_pct_cap > 0` under non-Miri builds.
///
/// Chooses `Codec::Lz4` when eligible and `lz4_len * 100 <= zstd_len * lz4_pct_cap` (or within
/// a `64 B` tiny-block tie-breaker), while still strictly enforcing `min_savings_pct`,
/// `compressed.len() + 16 < raw.len()`, and `MAX_DECOMPRESS_RATIO`.
#[cfg(feature = "write")]
pub fn write_framed_block_adaptive(
    encoding: Encoding,
    raw: &[u8],
    codec: Codec,
    zstd_level: i32,
    lz4_pct_cap: u16,
    min_savings_pct: u8,
    out: &mut Vec<u8>,
) -> Result<FramedWriteInfo, FormatError> {
    #[cfg(miri)]
    let _ = lz4_pct_cap;

    #[cfg(not(miri))]
    if codec == Codec::Zstd && lz4_pct_cap > 0 && !raw.is_empty() {
        if raw.len() > MAX_BLOCK_RAW_BYTES {
            return Err(FormatError::BoundsExceeded {
                reason: "block raw payload exceeds MAX_BLOCK_RAW_BYTES",
            });
        }
        let raw_len = u32::try_from(raw.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "block raw_len overflows u32",
        })?;
        let is_eligible = |stored_len: usize| -> bool {
            let ratio_ok = (raw.len() as u64)
                <= (stored_len as u64)
                    .saturating_mul(MAX_DECOMPRESS_RATIO)
                    .saturating_add(MAX_DECOMPRESS_SLACK);
            let savings_ok = if min_savings_pct > 0 && raw.len() >= 1024 {
                let keep_pct = u64::from(100u8.saturating_sub(min_savings_pct));
                (stored_len as u64).saturating_mul(100)
                    <= (raw.len() as u64).saturating_mul(keep_pct)
            } else {
                true
            };
            stored_len.saturating_add(16) < raw.len() && ratio_ok && savings_ok
        };

        let lz4_buf = compress_lz4_block(raw)?;
        let lz4_ok = is_eligible(lz4_buf.len());
        let zstd_buf = compress_zstd(raw, zstd_level)?;
        let zstd_ok = is_eligible(zstd_buf.len());

        let (actual_codec, stored): (Codec, &[u8]) = if lz4_ok && zstd_ok {
            let lz4_len = lz4_buf.len();
            let zstd_len = zstd_buf.len();
            if (lz4_len as u64).saturating_mul(100)
                <= (zstd_len as u64).saturating_mul(u64::from(lz4_pct_cap))
                || lz4_len <= zstd_len.saturating_add(64)
                || (encoding == Encoding::ShreddedMap
                    && (zstd_len as u64).saturating_mul(100)
                        >= (raw.len() as u64).saturating_mul(65)
                    && (lz4_len as u64).saturating_mul(100)
                        <= (zstd_len as u64).saturating_mul(140))
            {
                (Codec::Lz4, &lz4_buf)
            } else {
                (Codec::Zstd, &zstd_buf)
            }
        } else if lz4_ok {
            (Codec::Lz4, &lz4_buf)
        } else if zstd_ok {
            (Codec::Zstd, &zstd_buf)
        } else {
            (Codec::None, raw)
        };

        let stored_len = u32::try_from(stored.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "block stored_len overflows u32",
        })?;
        let mut header_prefix = [0u8; 12];
        header_prefix[0..2].copy_from_slice(&BLOCK_MAGIC);
        header_prefix[2] = encoding as u8;
        header_prefix[3] = actual_codec as u8;
        header_prefix[4..8].copy_from_slice(&raw_len.to_le_bytes());
        header_prefix[8..12].copy_from_slice(&stored_len.to_le_bytes());
        let crc = block_frame_crc(&header_prefix, stored);

        out.reserve(BLOCK_FRAME_HEADER_LEN + stored.len());
        out.extend_from_slice(&header_prefix);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(stored);

        return Ok(FramedWriteInfo {
            codec: actual_codec,
            stored_len,
            raw_len,
            crc32c: crc,
        });
    }

    write_framed_block_with_min_savings(encoding, raw, codec, zstd_level, min_savings_pct, out)
}

/// Reads, checksum-verifies, and decompresses a framed `.cetra` `SB` data block,
/// returning `Cow::Borrowed` without copying when `codec == Codec::None`.
pub fn read_framed_block_cow<'a>(
    frame: &'a [u8],
    max_raw: usize,
) -> Result<(Encoding, Codec, Cow<'a, [u8]>), FormatError> {
    if frame.len() < BLOCK_FRAME_HEADER_LEN {
        return Err(FormatError::Corrupt {
            reason: "truncated block frame header",
        });
    }
    if frame[0..2] != BLOCK_MAGIC {
        return Err(FormatError::Corrupt {
            reason: "invalid block frame magic",
        });
    }
    let encoding = Encoding::from_u8(frame[2])?;
    let codec = Codec::from_u8(frame[3])?;
    let raw_len = read_u32_le(frame, 4) as usize;
    let stored_len = read_u32_le(frame, 8) as usize;
    let expected_crc = read_u32_le(frame, 12);

    let total_len =
        BLOCK_FRAME_HEADER_LEN
            .checked_add(stored_len)
            .ok_or(FormatError::BoundsExceeded {
                reason: "block frame total length overflow",
            })?;
    if frame.len() != total_len {
        return Err(FormatError::Corrupt {
            reason: "block frame length mismatch",
        });
    }
    let stored = &frame[BLOCK_FRAME_HEADER_LEN..total_len];
    let actual_crc = block_frame_crc(&frame[0..12], stored);
    if actual_crc != expected_crc {
        return Err(FormatError::ChecksumMismatch {
            context: "data block",
        });
    }
    check_decompress_bounds(raw_len, stored.len(), max_raw)?;
    let body = match codec {
        Codec::None => {
            if stored.len() != raw_len {
                return Err(FormatError::Corrupt {
                    reason: "uncompressed payload length mismatch",
                });
            }
            Cow::Borrowed(stored)
        }
        Codec::Lz4 | Codec::Zstd => {
            Cow::Owned(decompress_checked(stored, codec, raw_len, max_raw)?)
        }
    };
    Ok((encoding, codec, body))
}

/// Reads, checksum-verifies, decompresses, and cross-checks a framed `.cetra` `SB`
/// data block against its [`BlockEntry`] metadata (`encoding`, `codec`, `raw_len`).
pub(crate) fn read_framed_block_checked_cow<'a>(
    frame: &'a [u8],
    blk: &BlockEntry,
    max_raw: usize,
) -> Result<Cow<'a, [u8]>, FormatError> {
    let (enc, codec, body) = read_framed_block_cow(frame, max_raw)?;
    if enc != blk.encoding || codec != blk.codec || body.len() != blk.raw_len as usize {
        return Err(FormatError::Corrupt {
            reason: "block frame header does not match BlockEntry",
        });
    }
    Ok(body)
}

/// Reads, checksum-verifies, and decompresses a framed `.cetra` `SB` data block.
pub fn read_framed_block(
    frame: &[u8],
    max_raw: usize,
) -> Result<(Encoding, Codec, Vec<u8>), FormatError> {
    let (encoding, codec, body) = read_framed_block_cow(frame, max_raw)?;
    Ok((encoding, codec, body.into_owned()))
}

/// Writes a 16-byte `PF` pack frame header followed by the guarded compressed payload,
/// enforcing `max_raw` as the upper bound on `raw.len()` and requiring at least
/// `min_savings_pct` compression savings when `min_savings_pct > 0 && raw.len() >= 1024`.
#[cfg(feature = "write")]
pub fn write_framed_pack_frame_with_limit_min_savings(
    raw: &[u8],
    codec: Codec,
    flags: u8,
    zstd_level: i32,
    max_raw: usize,
    min_savings_pct: u8,
    out: &mut Vec<u8>,
) -> Result<FramedWriteInfo, FormatError> {
    if flags != 0 {
        return Err(FormatError::Corrupt {
            reason: "pack frame flags invalid without dictionary compressor",
        });
    }
    if raw.len() > max_raw {
        return Err(FormatError::BoundsExceeded {
            reason: "pack frame raw payload exceeds max_raw",
        });
    }
    let raw_len = u32::try_from(raw.len()).map_err(|_| FormatError::BoundsExceeded {
        reason: "pack frame raw_len overflows u32",
    })?;
    let (actual_codec, stored) =
        compress_guarded_min_savings(raw, codec, zstd_level, min_savings_pct)?;
    emit_pack_frame_bytes(raw_len, actual_codec, flags, &stored, out)
}

/// Writes a 16-byte `PF` pack frame header followed by the guarded compressed payload,
/// enforcing `max_raw` as the upper bound on `raw.len()`.
#[cfg(feature = "write")]
pub fn write_framed_pack_frame_with_limit(
    raw: &[u8],
    codec: Codec,
    flags: u8,
    zstd_level: i32,
    max_raw: usize,
    out: &mut Vec<u8>,
) -> Result<FramedWriteInfo, FormatError> {
    write_framed_pack_frame_with_limit_min_savings(raw, codec, flags, zstd_level, max_raw, 0, out)
}

/// Writes a 16-byte `PF` pack frame header followed by the guarded compressed payload,
/// requiring at least `min_savings_pct` compression savings when `min_savings_pct > 0 && raw.len() >= 1024`.
#[cfg(feature = "write")]
pub fn write_framed_pack_frame_with_min_savings(
    raw: &[u8],
    codec: Codec,
    flags: u8,
    zstd_level: i32,
    min_savings_pct: u8,
    out: &mut Vec<u8>,
) -> Result<FramedWriteInfo, FormatError> {
    write_framed_pack_frame_with_limit_min_savings(
        raw,
        codec,
        flags,
        zstd_level,
        MAX_FRAME_RAW_BYTES,
        min_savings_pct,
        out,
    )
}

/// Writes a 16-byte `PF` pack frame header followed by the guarded compressed payload.
#[cfg(feature = "write")]
pub fn write_framed_pack_frame(
    raw: &[u8],
    codec: Codec,
    flags: u8,
    zstd_level: i32,
    out: &mut Vec<u8>,
) -> Result<FramedWriteInfo, FormatError> {
    write_framed_pack_frame_with_limit(raw, codec, flags, zstd_level, MAX_FRAME_RAW_BYTES, out)
}

/// Acceleration level for `crate::codec::lz4` raw-block compression (`1` = default LZ4 ratio).
#[cfg(feature = "write")]
pub(crate) const LZ4_FAST_ACCEL: i32 = crate::codec::lz4::ACCEL_DEFAULT;

/// Compresses `raw` as a raw LZ4 block into `buf` using [`LZ4_FAST_ACCEL`],
/// resizing `buf` as needed and returning the compressed prefix slice.
#[cfg(feature = "write")]
pub(crate) fn compress_lz4_block_into<'a>(
    raw: &[u8],
    buf: &'a mut Vec<u8>,
) -> Result<&'a [u8], FormatError> {
    if raw.is_empty() {
        return Ok(&[]);
    }
    let max_dst = crate::codec::lz4::max_compressed_size(raw.len());
    if max_dst == 0 {
        return Err(FormatError::BoundsExceeded {
            reason: "lz4 input exceeds max compressed size",
        });
    }
    if buf.len() < max_dst {
        buf.resize(max_dst, 0);
    }
    let comp_len = crate::codec::lz4::compress_fast(raw, &mut buf[..max_dst], LZ4_FAST_ACCEL)
        .map_err(|_| FormatError::Corrupt {
            reason: "lz4 compression failed",
        })?;
    Ok(&buf[..comp_len])
}

/// Compresses `raw` as a raw LZ4 block into a freshly allocated `Vec<u8>` using [`LZ4_FAST_ACCEL`].
#[cfg(feature = "write")]
pub(crate) fn compress_lz4_block(raw: &[u8]) -> Result<Vec<u8>, FormatError> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let max_dst = crate::codec::lz4::max_compressed_size(raw.len());
    if max_dst == 0 {
        return Err(FormatError::BoundsExceeded {
            reason: "lz4 input exceeds max compressed size",
        });
    }
    let mut out = Vec::with_capacity(max_dst);
    crate::codec::lz4::compress_fast_to_vec(raw, &mut out, LZ4_FAST_ACCEL).map_err(|_| {
        FormatError::Corrupt {
            reason: "lz4 compression failed",
        }
    })?;
    Ok(out)
}

/// Reusable scratch buffer for LZ4 pack-frame encoding.
#[derive(Default)]
#[cfg(feature = "write")]
pub(crate) struct Lz4FrameScratch {
    buf: Vec<u8>,
}

#[cfg(feature = "write")]
impl Lz4FrameScratch {
    pub(crate) fn compress_into(&mut self, raw: &[u8]) -> Result<&[u8], FormatError> {
        compress_lz4_block_into(raw, &mut self.buf)
    }
}

/// Writes a 16-byte `PF` pack frame header followed by the guarded compressed payload,
/// reusing `lz4_scratch` when `codec == Codec::Lz4 && !raw.is_empty()` to avoid
/// per-frame allocation and zero-initialization.
#[cfg(feature = "write")]
pub(crate) fn write_framed_pack_frame_with_scratch(
    raw: &[u8],
    codec: Codec,
    flags: u8,
    zstd_level: i32,
    min_savings_pct: u8,
    lz4_scratch: &mut Lz4FrameScratch,
    out: &mut Vec<u8>,
) -> Result<FramedWriteInfo, FormatError> {
    if flags != 0 {
        return Err(FormatError::Corrupt {
            reason: "pack frame flags invalid without dictionary compressor",
        });
    }
    if raw.len() > MAX_FRAME_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "pack frame raw payload exceeds max_raw",
        });
    }
    let raw_len = u32::try_from(raw.len()).map_err(|_| FormatError::BoundsExceeded {
        reason: "pack frame raw_len overflows u32",
    })?;
    if codec == Codec::Lz4 && !raw.is_empty() {
        let comp = lz4_scratch.compress_into(raw)?;
        let comp_len = comp.len();
        let ratio_ok = (raw.len() as u64)
            <= (comp_len as u64)
                .saturating_mul(MAX_DECOMPRESS_RATIO)
                .saturating_add(MAX_DECOMPRESS_SLACK);
        let savings_ok = if min_savings_pct > 0 && raw.len() >= 1024 {
            let keep_pct = u64::from(100u8.saturating_sub(min_savings_pct));
            (comp_len as u64).saturating_mul(100) <= (raw.len() as u64).saturating_mul(keep_pct)
        } else {
            true
        };
        if comp_len.saturating_add(16) < raw.len() && ratio_ok && savings_ok {
            emit_pack_frame_bytes(raw_len, Codec::Lz4, flags, comp, out)
        } else {
            emit_pack_frame_bytes(raw_len, Codec::None, flags, raw, out)
        }
    } else {
        write_framed_pack_frame_with_limit_min_savings(
            raw,
            codec,
            flags,
            zstd_level,
            MAX_FRAME_RAW_BYTES,
            min_savings_pct,
            out,
        )
    }
}

/// Writes a 16-byte `PF` pack frame header, optionally compressing with `dict_compressor`
/// and requiring at least `min_savings_pct` compression savings when `min_savings_pct > 0 && raw.len() >= 1024`.
#[cfg(feature = "write")]
pub fn write_framed_pack_frame_with_compressor_min_savings(
    raw: &[u8],
    codec: Codec,
    flags: u8,
    zstd_level: i32,
    min_savings_pct: u8,
    dict_compressor: Option<&mut PackDictCompressor>,
    out: &mut Vec<u8>,
) -> Result<FramedWriteInfo, FormatError> {
    if flags & !PACK_FRAME_FLAG_USES_DICT != 0 {
        return Err(FormatError::Corrupt {
            reason: "unknown pack frame flags",
        });
    }
    if raw.len() > MAX_FRAME_RAW_BYTES {
        return Err(FormatError::BoundsExceeded {
            reason: "pack frame raw payload exceeds MAX_FRAME_RAW_BYTES",
        });
    }
    #[cfg(not(miri))]
    if codec == Codec::Zstd
        && let Some(comp) = dict_compressor
    {
        let raw_len = u32::try_from(raw.len()).map_err(|_| FormatError::BoundsExceeded {
            reason: "pack frame raw_len overflows u32",
        })?;
        let compressed = comp.compress(raw)?;
        let ratio_ok = (raw.len() as u64)
            <= (compressed.len() as u64)
                .saturating_mul(MAX_DECOMPRESS_RATIO)
                .saturating_add(MAX_DECOMPRESS_SLACK);
        let savings_ok = if min_savings_pct > 0 && raw.len() >= 1024 {
            let keep_pct = u64::from(100u8.saturating_sub(min_savings_pct));
            (compressed.len() as u64).saturating_mul(100)
                <= (raw.len() as u64).saturating_mul(keep_pct)
        } else {
            true
        };
        return if compressed.len().saturating_add(16) < raw.len() && ratio_ok && savings_ok {
            emit_pack_frame_bytes(
                raw_len,
                Codec::Zstd,
                flags | PACK_FRAME_FLAG_USES_DICT,
                &compressed,
                out,
            )
        } else {
            emit_pack_frame_bytes(
                raw_len,
                Codec::None,
                flags & !PACK_FRAME_FLAG_USES_DICT,
                raw,
                out,
            )
        };
    }
    #[cfg(miri)]
    let _ = dict_compressor;

    write_framed_pack_frame_with_min_savings(
        raw,
        codec,
        flags & !PACK_FRAME_FLAG_USES_DICT,
        zstd_level,
        min_savings_pct,
        out,
    )
}

/// Writes a 16-byte `PF` pack frame header, optionally compressing with `dict_compressor`.
///
/// When `dict_compressor` is `Some` and `codec == Codec::Zstd` (non-Miri), compresses `raw`
/// using the dictionary and sets `PACK_FRAME_FLAG_USES_DICT` if smaller than raw (and within
/// the decompression ratio guard); otherwise falls back to `Codec::None` with
/// `PACK_FRAME_FLAG_USES_DICT` cleared.
#[cfg(feature = "write")]
pub fn write_framed_pack_frame_with_compressor(
    raw: &[u8],
    codec: Codec,
    flags: u8,
    zstd_level: i32,
    dict_compressor: Option<&mut PackDictCompressor>,
    out: &mut Vec<u8>,
) -> Result<FramedWriteInfo, FormatError> {
    write_framed_pack_frame_with_compressor_min_savings(
        raw,
        codec,
        flags,
        zstd_level,
        0,
        dict_compressor,
        out,
    )
}

#[cfg(feature = "write")]
fn emit_pack_frame_bytes(
    raw_len: u32,
    actual_codec: Codec,
    actual_flags: u8,
    stored: &[u8],
    out: &mut Vec<u8>,
) -> Result<FramedWriteInfo, FormatError> {
    let stored_len = u32::try_from(stored.len()).map_err(|_| FormatError::BoundsExceeded {
        reason: "pack frame stored_len overflows u32",
    })?;
    let mut header_prefix = [0u8; 12];
    header_prefix[0..2].copy_from_slice(&PACK_FRAME_MAGIC);
    header_prefix[2] = actual_codec as u8;
    header_prefix[3] = actual_flags;
    header_prefix[4..8].copy_from_slice(&raw_len.to_le_bytes());
    header_prefix[8..12].copy_from_slice(&stored_len.to_le_bytes());
    let crc = pack_frame_crc(&header_prefix, stored);

    out.reserve(PACK_FRAME_HEADER_LEN + stored.len());
    out.extend_from_slice(&header_prefix);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(stored);

    Ok(FramedWriteInfo {
        codec: actual_codec,
        stored_len,
        raw_len,
        crc32c: crc,
    })
}

/// Proof token produced only after verifying a `.ctpk` `PF` pack frame's magic, codec,
/// known flags, exact byte length, CRC-32C checksum, caller-supplied `max_raw` bound,
/// dict-codec compatibility, and uncompressed length invariant.
///
/// All fields are private to `format.rs` so no other module can bypass verification.
#[derive(Clone, Copy)]
pub(crate) struct VerifiedPackFrame<'a> {
    codec: Codec,
    flags: u8,
    raw_len: usize,
    header_crc: u32,
    stored: &'a [u8],
}

impl fmt::Debug for VerifiedPackFrame<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifiedPackFrame")
            .field("codec", &self.codec)
            .field("flags", &self.flags)
            .field("raw_len", &self.raw_len)
            .field("header_crc", &self.header_crc)
            .field("stored_len", &self.stored.len())
            .finish()
    }
}

impl<'a> VerifiedPackFrame<'a> {
    #[inline]
    pub(crate) fn codec(&self) -> Codec {
        self.codec
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn flags(&self) -> u8 {
        self.flags
    }

    #[inline]
    pub(crate) fn raw_len(&self) -> usize {
        self.raw_len
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn stored(&self) -> &'a [u8] {
        self.stored
    }
}

/// Parses and checksum-verifies a `.ctpk` `PF` pack frame in one pass, enforcing `raw_len <= max_raw`
/// (e.g. `MAX_FRAME_RAW_BYTES` for chunk frames, `MAX_BLOCK_RAW_BYTES` for 64 MiB `EdgeTable` frames).
///
/// Exact validation order (preserves existing CRC-before-semantic test contracts):
/// 1. Header length (`>= PACK_FRAME_HEADER_LEN`), `PACK_FRAME_MAGIC`, `Codec::from_u8`,
///    `flags & !PACK_FRAME_FLAG_USES_DICT == 0`, exact `PACK_FRAME_HEADER_LEN + stored_len == frame.len()`.
/// 2. CRC-32C (`pack_frame_crc(&frame[0..12], stored) == header_crc`, else `FormatError::ChecksumMismatch`).
/// 3. Post-CRC semantic checks:
///    - `raw_len > max_raw` -> `FormatError::BoundsExceeded`
///    - `(flags & PACK_FRAME_FLAG_USES_DICT) != 0 && codec != Codec::Zstd` -> `FormatError::Corrupt`
///    - `codec == Codec::None && stored.len() != raw_len` -> `FormatError::Corrupt`
pub(crate) fn parse_verified_pack_frame(
    frame: &[u8],
    max_raw: usize,
) -> Result<VerifiedPackFrame<'_>, FormatError> {
    if frame.len() < PACK_FRAME_HEADER_LEN {
        return Err(FormatError::Corrupt {
            reason: "truncated pack frame header",
        });
    }
    if frame[0..2] != PACK_FRAME_MAGIC {
        return Err(FormatError::Corrupt {
            reason: "invalid pack frame magic",
        });
    }
    let codec = Codec::from_u8(frame[2])?;
    let flags = frame[3];
    if flags & !PACK_FRAME_FLAG_USES_DICT != 0 {
        return Err(FormatError::Corrupt {
            reason: "unknown pack frame flags",
        });
    }
    let raw_len = read_u32_le(frame, 4) as usize;
    let stored_len = read_u32_le(frame, 8) as usize;
    let header_crc = read_u32_le(frame, 12);

    let total_len =
        PACK_FRAME_HEADER_LEN
            .checked_add(stored_len)
            .ok_or(FormatError::BoundsExceeded {
                reason: "pack frame total length overflow",
            })?;
    if frame.len() != total_len {
        return Err(FormatError::Corrupt {
            reason: "pack frame length mismatch",
        });
    }
    let stored = &frame[PACK_FRAME_HEADER_LEN..total_len];
    let actual_crc = pack_frame_crc(&frame[0..12], stored);
    if actual_crc != header_crc {
        return Err(FormatError::ChecksumMismatch {
            context: "pack frame",
        });
    }
    if raw_len > max_raw {
        return Err(FormatError::BoundsExceeded {
            reason: "decompressed length exceeds maximum allowed",
        });
    }
    if (flags & PACK_FRAME_FLAG_USES_DICT) != 0 && codec != Codec::Zstd {
        return Err(FormatError::Corrupt {
            reason: "pack frame dict flag requires zstd codec",
        });
    }
    if codec == Codec::None && stored.len() != raw_len {
        return Err(FormatError::Corrupt {
            reason: "uncompressed payload length mismatch",
        });
    }
    Ok(VerifiedPackFrame {
        codec,
        flags,
        raw_len,
        header_crc,
        stored,
    })
}

/// Verifies that `raw` is a valid chunk `PF` frame (`max_raw = MAX_FRAME_RAW_BYTES`) matching
/// `entry` (`codec`, `flags`, `raw_len`, `stored_len`, `crc32c`) with a single CRC-32C pass.
pub(crate) fn verify_pack_frame_matches_entry<'a>(
    raw: &'a [u8],
    entry: &FrameEntry,
) -> Result<VerifiedPackFrame<'a>, FormatError> {
    let expected_total = PACK_FRAME_HEADER_LEN
        .checked_add(entry.stored_len as usize)
        .ok_or(FormatError::BoundsExceeded {
            reason: "raw frame expected length overflow",
        })?;
    if raw.len() != expected_total {
        return Err(FormatError::Corrupt {
            reason: "raw frame byte length mismatch",
        });
    }
    let vf = parse_verified_pack_frame(raw, MAX_FRAME_RAW_BYTES)?;
    if vf.codec != entry.codec
        || vf.flags != entry.flags
        || vf.raw_len != entry.raw_len as usize
        || vf.stored.len() != entry.stored_len as usize
        || vf.header_crc != entry.crc32c
    {
        return Err(FormatError::Corrupt {
            reason: "raw frame PF header does not match FrameEntry",
        });
    }
    Ok(vf)
}

/// Reads, checksum-verifies, and decompresses a framed `.ctpk` `PF` pack frame.
pub fn read_framed_pack_frame(
    frame: &[u8],
    max_raw: usize,
) -> Result<(Codec, u8, Vec<u8>), FormatError> {
    read_framed_pack_frame_with_dict(frame, max_raw, None)
}

/// Reads, checksum-verifies, and decompresses a framed `.ctpk` `PF` pack frame,
/// using `dict` and a reusable [`PackFrameDecompressor`] when `PACK_FRAME_FLAG_USES_DICT` is set.
pub(crate) fn read_framed_pack_frame_with_decompressor<'a>(
    frame: &[u8],
    max_raw: usize,
    dict: Option<&'a PackDecoderDict>,
    dict_decomp: &mut PackFrameDecompressor<'a>,
) -> Result<(Codec, u8, Vec<u8>), FormatError> {
    let vf = parse_verified_pack_frame(frame, max_raw)?;
    let decoded = decompress_verified_pack_frame_with_decompressor(vf, max_raw, dict, dict_decomp)?;
    Ok((vf.codec, vf.flags, decoded))
}

/// Decompresses a `.ctpk` `PF` pack frame whose header and CRC-32C have already been verified via
/// [`VerifiedPackFrame`], returning an owned `Vec<u8>` without computing a duplicate CRC-32C pass.
pub(crate) fn decompress_verified_pack_frame_with_decompressor<'a>(
    vf: VerifiedPackFrame<'_>,
    max_raw: usize,
    dict: Option<&'a PackDecoderDict>,
    dict_decomp: &mut PackFrameDecompressor<'a>,
) -> Result<Vec<u8>, FormatError> {
    check_decompress_bounds(vf.raw_len, vf.stored.len(), max_raw)?;
    if (vf.flags & PACK_FRAME_FLAG_USES_DICT) != 0 {
        if vf.codec != Codec::Zstd {
            return Err(FormatError::Corrupt {
                reason: "pack frame dict flag requires zstd codec",
            });
        }
        let dict = dict.ok_or(FormatError::Corrupt {
            reason: "pack frame requires dictionary but none provided",
        })?;
        let decoded = dict_decomp.decompress_with_dict(vf.stored, vf.raw_len, dict)?;
        if decoded.len() != vf.raw_len {
            return Err(FormatError::Corrupt {
                reason: "zstd dict decompressed length mismatch",
            });
        }
        Ok(decoded)
    } else {
        decompress_checked(vf.stored, vf.codec, vf.raw_len, max_raw)
    }
}

/// Reads, checksum-verifies, and decompresses a framed `.ctpk` `PF` pack frame,
/// using `dict` when `PACK_FRAME_FLAG_USES_DICT` is set.
pub fn read_framed_pack_frame_with_dict(
    frame: &[u8],
    max_raw: usize,
    dict: Option<&PackDecoderDict>,
) -> Result<(Codec, u8, Vec<u8>), FormatError> {
    let mut dict_decomp = PackFrameDecompressor::new();
    read_framed_pack_frame_with_decompressor(frame, max_raw, dict, &mut dict_decomp)
}

fn check_slice_range(off: u32, len: u32, limit: usize) -> Result<(), FormatError> {
    check_range_usize(off as usize, len as usize, limit)
}

fn check_range_usize(off: usize, len: usize, limit: usize) -> Result<(), FormatError> {
    let end = off.checked_add(len).ok_or(FormatError::BoundsExceeded {
        reason: "hot tail section offset + length overflow",
    })?;
    if end > limit {
        return Err(FormatError::Corrupt {
            reason: "hot tail section exceeds hot_tail_raw_len",
        });
    }
    Ok(())
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn is_eof(&self) -> bool {
        self.pos == self.buf.len()
    }

    fn require_bytes(&self, needed: usize, reason: &'static str) -> Result<(), FormatError> {
        if self.remaining() < needed {
            return Err(FormatError::Corrupt { reason });
        }
        Ok(())
    }

    fn read_exact(&mut self, len: usize) -> Result<&'a [u8], FormatError> {
        let end = self.pos.checked_add(len).ok_or(FormatError::Corrupt {
            reason: "schema cursor overflow",
        })?;
        if end > self.buf.len() {
            return Err(FormatError::Corrupt {
                reason: "unexpected end of schema buffer",
            });
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, FormatError> {
        Ok(self.read_exact(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, FormatError> {
        let s = self.read_exact(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, FormatError> {
        let s = self.read_exact(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, FormatError> {
        let s = self.read_exact(8)?;
        Ok(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }
}

#[inline]
fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_postscript_exact_sizes_and_roundtrip() {
        let fh = FileHeader {
            format_version: FORMAT_VERSION,
            flags: FLAG_L1_COMPACT,
            reserved_kind: 0,
            checksum_alg: CHECKSUM_ALG_CRC32C,
            reserved0: 0,
            required_features: 0,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
        };
        let fh_bytes = fh.encode();
        assert_eq!(fh_bytes.len(), 32);
        assert_eq!(FileHeader::decode(&fh_bytes).unwrap(), fh);

        let ps = Postscript {
            hot_tail_len: 1024,
            hot_tail_raw_len: 2048,
            format_version: FORMAT_VERSION,
            flags: FLAG_L1_COMPACT | FLAG_HOT_TAIL_LZ4,
            required_features: 0,
            row_count: 16_384,
            num_logical_cols: 4,
            num_phys_cols: 6,
            num_row_groups: 1,
            total_blocks: 24,
            schema_off: 0,
            schema_len: 100,
            col_dir_off: 100,
            rg_dir_off: 100 + 6 * 56,
            block_dir_off: 100 + 6 * 56 + 48,
            hot_bloom_off: 0,
            hot_bloom_len: 0,
            hot_dict_off: 0,
            hot_dict_len: 0,
            lazy_dir_off: 100 + 6 * 56 + 48 + 24 * 64,
            lazy_dir_len: 24,
            enc_envelope_len: 0,
            enc_envelope_offset: 0,
            hot_tail_crc32c: 0xdead_beef,
            reserved: 0,
        };
        let ps_bytes = ps.encode();
        assert_eq!(ps_bytes.len(), 112);
        assert_eq!(Postscript::decode(&ps_bytes).unwrap(), ps);

        let ph = PackHeader {
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            pack_id: [7u8; 16],
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
            reserved: 0,
        };
        let ph_bytes = ph.encode();
        assert_eq!(ph_bytes.len(), 48);
        assert_eq!(PackHeader::decode(&ph_bytes).unwrap(), ph);

        let pps = PackPostscript {
            toc_stored_len: 200,
            toc_raw_len: 2 * SOA_FRAME_ENTRY_MIN_BYTES as u32 + 5 * SOA_CHUNK_LOC_MIN_BYTES as u32,
            format_version: FORMAT_VERSION,
            flags: PACK_FLAG_TOC_LZ4 | PACK_FLAG_HAS_TRIGRAM | PACK_FLAG_HAS_POSTING,
            required_features: 0,
            pack_id: [9u8; 16],
            frame_count: 2,
            chunk_count: 5,
            hash_table_off: 4096,
            trigram_off: 4200,
            trigram_len: 512,
            edge_table_len: 128,
            edge_table_off: 4712,
            dict_off: 0,
            dict_len: 0,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
            posting_len: 128,
            toc_crc32c: 0x1234_5678,
        };
        let pps_bytes = pps.encode();
        assert_eq!(pps_bytes.len(), 112);
        assert_eq!(PackPostscript::decode(&pps_bytes).unwrap(), pps);

        let col_dir = ColumnDirEntry {
            phys_col_id: 3,
            logical_col_id: 2,
            locality_group: LocalityGroup::WideRow,
            col_flags: COL_FLAG_HAS_FILE_DICT | COL_FLAG_DICT_SORTED,
            reserved: 0,
            num_blocks: 4,
            first_block_idx: 12,
            dict_offset: 800,
            dict_len: 256,
            dict_entry_count: 10,
            bloom_offset: 1200,
            bloom_len: 64,
            null_count_total: 5,
            trigram_offset: 2000,
        };
        let col_dir_bytes = col_dir.encode();
        assert_eq!(col_dir_bytes.len(), 56);
        assert_eq!(ColumnDirEntry::decode(&col_dir_bytes).unwrap(), col_dir);

        let rg = RowGroupEntry {
            first_row: 0,
            row_count: 16_384,
            core_offset: 32,
            core_len: 4096,
            wide_len: 8192,
            wide_offset: 32 + 4096,
            l0_payload_offset: 32 + 4096 + 8192,
            l0_payload_len: 1024,
            rg_flags: 0,
            l0_dir_len: 44,
            pack_mask: 0x05,
        };
        let rg_bytes = encode_rg_dir_soa(&[rg]).unwrap();
        assert_eq!(decode_rg_dir_soa(&rg_bytes, 1).unwrap(), vec![rg]);

        let mut min_inline = [0u8; 16];
        min_inline[..8].copy_from_slice(&[1; 8]);
        let mut max_inline = [0u8; 16];
        max_inline[..8].copy_from_slice(&[9; 8]);
        let blk = BlockEntry {
            first_row: 4096,
            row_count: 4096,
            null_count: 12,
            offset: 1024,
            stored_len: 512,
            raw_len: 2048,
            encoding: Encoding::ForBitpack,
            codec: Codec::Lz4,
            block_flags: BLOCK_FLAG_HAS_NULLS | BLOCK_FLAG_MIN_MAX_VALID,
            min_inline_len: 8,
            max_inline_len: 8,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline,
            max_inline,
        };
        let blk_bytes = encode_block_dir_soa(&[blk]).unwrap();
        assert_eq!(decode_block_dir_soa(&blk_bytes, 1).unwrap(), vec![blk]);

        let frame = FrameEntry {
            offset: 48,
            stored_len: 16_384,
            raw_len: 65_536,
            codec: Codec::Zstd,
            flags: PACK_FRAME_FLAG_USES_DICT,
            dict_id: 1,
            first_chunk_id: 0,
            chunk_count: 32,
            filter_off: 0,
            filter_len: 1024,
            crc32c: 0xabcd_ef01,
        };
        let chunk = ChunkLoc {
            frame_id: 3,
            offset_in_frame: 2048,
            raw_len: 1500,
        };
        let chunk_bytes = chunk.encode();
        assert_eq!(chunk_bytes.len(), 12);
        assert_eq!(ChunkLoc::decode(&chunk_bytes).unwrap(), chunk);

        let toc_bytes = encode_pack_toc_soa(&[frame], &[chunk]).unwrap();
        assert_eq!(
            decode_pack_toc_soa(&toc_bytes, 1, 1).unwrap(),
            (vec![frame], vec![chunk])
        );

        let lazy = LazyIndexEntry {
            kind: LazyIndexKind::NarrowTrigram,
            reserved: [0; 3],
            phys_col_id: 4,
            offset: 99_000,
            len: 4096,
            crc32c: 0x55aa_1122,
        };
        let lazy_bytes = lazy.encode();
        assert_eq!(lazy_bytes.len(), 24);
        assert_eq!(LazyIndexEntry::decode(&lazy_bytes).unwrap(), lazy);
    }

    #[test]
    fn schema_roundtrip_all_16_data_types_and_shredded_maps() {
        let fields = vec![
            FormatField::new("c_null", PhysicalType::Null, true),
            FormatField::new("c_bool", PhysicalType::Bool, false),
            FormatField::new("c_i64", PhysicalType::Int64, false),
            FormatField::new("c_f64", PhysicalType::Float64, true),
            FormatField::new(
                "c_dec",
                PhysicalType::Decimal128 {
                    precision: 38,
                    scale: 18,
                },
                true,
            ),
            FormatField::new("c_ts_utc", PhysicalType::timestamp_utc(), false),
            FormatField::new("c_ts_naive", PhysicalType::timestamp_naive_ns(), true),
            FormatField::new("c_date", PhysicalType::Date32, false),
            FormatField::new("c_interval", PhysicalType::Interval, true),
            FormatField::new("c_utf8", PhysicalType::Utf8, true),
            FormatField::new("c_bin", PhysicalType::Binary, true),
            FormatField::new("c_f8", PhysicalType::fixed_bytes8(), false),
            FormatField::new("c_f16", PhysicalType::fixed_bytes16(), false),
            FormatField::new(
                "c_list",
                PhysicalType::List(Box::new(PhysicalType::List(Box::new(PhysicalType::Utf8)))),
                true,
            ),
            FormatField::new("c_map", PhysicalType::map_utf8(), true),
            FormatField::new(
                "c_events",
                PhysicalType::List(Box::new(PhysicalType::Struct(vec![
                    FormatField::new("time", PhysicalType::timestamp_utc(), false),
                    FormatField::new("name", PhysicalType::Utf8, false),
                    FormatField::new("attributes", PhysicalType::Utf8, true),
                ]))),
                true,
            ),
            FormatField::new(
                "c_links",
                PhysicalType::List(Box::new(PhysicalType::Struct(vec![
                    FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
                    FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
                    FormatField::new("attributes", PhysicalType::Utf8, true),
                ]))),
                true,
            ),
        ];
        let schema = FormatSchema::try_new_arc(fields).unwrap();
        let locality_groups = vec![
            LocalityGroup::Core,
            LocalityGroup::Core,
            LocalityGroup::Core,
            LocalityGroup::Core,
            LocalityGroup::Core,
            LocalityGroup::Core,
            LocalityGroup::Core,
            LocalityGroup::Core,
            LocalityGroup::WideRow,
            LocalityGroup::ExternalPayload,
            LocalityGroup::WideRow,
            LocalityGroup::Core,
            LocalityGroup::Core,
            LocalityGroup::WideRow,
            LocalityGroup::WideRow,
            LocalityGroup::WideRow,
            LocalityGroup::WideRow,
        ];
        let meta = FileSchemaMeta {
            sort_cols: vec![5, 12],
            pack_ids: vec![[1u8; 16], [2u8; 16]],
            schema,
            locality_groups,
            shredded_maps: vec![ShreddedMapDir {
                logical_col_idx: 14,
                keys: vec![
                    ShreddedMapKeyEntry {
                        key: "gen_ai.request.model".to_owned(),
                        sub_col_idx: 17,
                        residual_count: 0,
                    },
                    ShreddedMapKeyEntry {
                        key: "customer_id".to_owned(),
                        sub_col_idx: 18,
                        residual_count: 3,
                    },
                ],
            }],
            embedded_pack: None,
            pack_paths: Vec::new(),
            arrow_schema_ipc: None,
            shredded_structs: Vec::new(),
            pack_hints: Vec::new(),
        };

        let encoded = encode_schema(&meta).unwrap();
        let decoded = decode_schema(&encoded).unwrap();
        assert_eq!(decoded, meta);

        // Excessively nested List (> MAX_NESTING_DEPTH = 8) must fail cleanly.
        let mut deep_bytes = Vec::new();
        deep_bytes.push(0); // sort_cols
        deep_bytes.extend_from_slice(&0u16.to_le_bytes()); // pack_refs
        deep_bytes.extend_from_slice(&1u16.to_le_bytes()); // 1 field
        deep_bytes.extend_from_slice(&1u16.to_le_bytes()); // name_len = 1
        deep_bytes.push(b'x');
        deep_bytes.extend(std::iter::repeat_n(25u8, MAX_NESTING_DEPTH + 1)); // List tags
        deep_bytes.push(22); // Utf8
        deep_bytes.push(1); // nullable
        deep_bytes.push(0); // Core
        deep_bytes.extend_from_slice(&0u16.to_le_bytes()); // shredded_maps
        let err = decode_schema(&deep_bytes).unwrap_err();
        assert!(matches!(err, FormatError::BoundsExceeded { .. }));
    }

    #[test]
    fn rejects_corrupt_crc_unknown_version_unknown_feature_encrypted_flag() {
        let fh = FileHeader {
            format_version: FORMAT_VERSION,
            flags: 0,
            reserved_kind: 0,
            checksum_alg: CHECKSUM_ALG_CRC32C,
            reserved0: 0,
            required_features: 0,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
        };

        // 1. Corrupt CRC
        let mut bad_crc = fh.encode();
        bad_crc[30] ^= 0xFF;
        assert!(matches!(
            FileHeader::decode(&bad_crc).unwrap_err(),
            FormatError::ChecksumMismatch { .. }
        ));

        // 2. Unknown version
        let bad_ver = FileHeader {
            format_version: 99,
            ..fh
        }
        .encode();
        assert!(matches!(
            FileHeader::decode(&bad_ver).unwrap_err(),
            FormatError::UnsupportedVersion {
                found: 99,
                expected: FORMAT_VERSION
            }
        ));

        // 3. Unknown required_features
        let bad_feat = FileHeader {
            required_features: 0x0004_0000,
            ..fh
        }
        .encode();
        assert!(matches!(
            FileHeader::decode(&bad_feat).unwrap_err(),
            FormatError::UnsupportedFeature { mask: 0x0004_0000 }
        ));

        // 4. Encrypted flag without key
        let enc = FileHeader {
            flags: FLAG_ENCRYPTED,
            ..fh
        }
        .encode();
        assert!(matches!(
            FileHeader::decode(&enc).unwrap_err(),
            FormatError::EncryptionRequired
        ));

        // Same 4 checks for Postscript
        let ps = Postscript {
            hot_tail_len: POSTSCRIPT_LEN as u32,
            hot_tail_raw_len: 0,
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            row_count: 0,
            num_logical_cols: 0,
            num_phys_cols: 0,
            num_row_groups: 0,
            total_blocks: 0,
            schema_off: 0,
            schema_len: 0,
            col_dir_off: 0,
            rg_dir_off: 0,
            block_dir_off: 0,
            hot_bloom_off: 0,
            hot_bloom_len: 0,
            hot_dict_off: 0,
            hot_dict_len: 0,
            lazy_dir_off: 0,
            lazy_dir_len: 0,
            enc_envelope_len: 0,
            enc_envelope_offset: 0,
            hot_tail_crc32c: 0,
            reserved: 0,
        };
        let mut bad_ps_crc = ps.encode();
        bad_ps_crc[0] ^= 0x01;
        assert!(matches!(
            Postscript::decode(&bad_ps_crc).unwrap_err(),
            FormatError::ChecksumMismatch { .. }
        ));
        assert!(matches!(
            Postscript::decode(
                &Postscript {
                    format_version: 2,
                    ..ps
                }
                .encode()
            )
            .unwrap_err(),
            FormatError::UnsupportedVersion {
                found: 2,
                expected: 1
            }
        ));
        assert!(matches!(
            Postscript::decode(
                &Postscript {
                    required_features: 1,
                    ..ps
                }
                .encode()
            )
            .unwrap_err(),
            FormatError::UnsupportedFeature { mask: 1 }
        ));
        assert!(matches!(
            Postscript::decode(
                &Postscript {
                    flags: FLAG_ENCRYPTED,
                    ..ps
                }
                .encode()
            )
            .unwrap_err(),
            FormatError::EncryptionRequired
        ));

        // Same for PackPostscript
        let pps = PackPostscript {
            toc_stored_len: PACK_POSTSCRIPT_LEN as u32,
            toc_raw_len: 0,
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            pack_id: [0; 16],
            frame_count: 0,
            chunk_count: 0,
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
            toc_crc32c: 0,
        };
        assert!(matches!(
            PackPostscript::decode(
                &PackPostscript {
                    flags: PACK_FLAG_ENCRYPTED,
                    ..pps
                }
                .encode()
            )
            .unwrap_err(),
            FormatError::EncryptionRequired
        ));
    }

    #[test]
    fn rejects_zip_bomb_and_oversized_counts_without_oom() {
        // 1. Zip bomb: 10-byte stored claim of 10 MiB uncompressed fails ratio guard before alloc.
        let tiny = [0u8; 10];
        let err = decompress_checked(&tiny, Codec::Lz4, 10 * 1024 * 1024, MAX_BLOCK_RAW_BYTES)
            .unwrap_err();
        assert!(matches!(err, FormatError::BoundsExceeded { .. }));

        // 2. Exceeds max_raw even if ratio is OK.
        let fake_large = vec![0u8; 1024];
        let err = decompress_checked(&fake_large, Codec::Lz4, 2048, 1024).unwrap_err();
        assert!(matches!(err, FormatError::BoundsExceeded { .. }));

        // 3. Oversized Postscript counts rejected before any table allocation.
        let bad_ps = Postscript {
            hot_tail_len: POSTSCRIPT_LEN as u32,
            hot_tail_raw_len: 0,
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            row_count: u64::MAX,
            num_logical_cols: 0,
            num_phys_cols: 0,
            num_row_groups: 0,
            total_blocks: 0,
            schema_off: 0,
            schema_len: 0,
            col_dir_off: 0,
            rg_dir_off: 0,
            block_dir_off: 0,
            hot_bloom_off: 0,
            hot_bloom_len: 0,
            hot_dict_off: 0,
            hot_dict_len: 0,
            lazy_dir_off: 0,
            lazy_dir_len: 0,
            enc_envelope_len: 0,
            enc_envelope_offset: 0,
            hot_tail_crc32c: 0,
            reserved: 0,
        }
        .encode();
        assert!(matches!(
            Postscript::decode(&bad_ps).unwrap_err(),
            FormatError::BoundsExceeded { .. }
        ));

        // 4. Schema claiming 1000 fields in a 20-byte buffer rejected before Vec::with_capacity.
        let mut fake_schema = Vec::new();
        fake_schema.push(0); // sort_cols
        fake_schema.extend_from_slice(&0u16.to_le_bytes()); // pack_refs
        fake_schema.extend_from_slice(&1000u16.to_le_bytes()); // field_count = 1000
        assert!(matches!(
            decode_schema(&fake_schema).unwrap_err(),
            FormatError::Corrupt { .. }
        ));

        // 5. BlockEntry::stored_len > MAX_BLOCK_RAW_BYTES + 1024 rejected.
        let bad_block = encode_block_dir_soa(&[BlockEntry {
            first_row: 0,
            row_count: 1,
            null_count: 0,
            offset: 32,
            stored_len: (MAX_BLOCK_RAW_BYTES + 1025) as u32,
            raw_len: 100,
            encoding: Encoding::Plain,
            codec: Codec::None,
            block_flags: 0,
            min_inline_len: 0,
            max_inline_len: 0,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: [0; 16],
            max_inline: [0; 16],
        }])
        .unwrap();
        assert!(matches!(
            decode_block_dir_soa(&bad_block, 1),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 6. SoA Pack TOC stored_len > MAX_FRAME_RAW_BYTES + 1024 rejected.
        let bad_frame = FrameEntry {
            offset: PACK_HEADER_LEN as u64,
            stored_len: (MAX_FRAME_RAW_BYTES + 1025) as u32,
            raw_len: 100,
            codec: Codec::None,
            flags: 0,
            dict_id: 0,
            first_chunk_id: 0,
            chunk_count: 1,
            filter_off: 0,
            filter_len: 0,
            crc32c: 0,
        };
        let bad_toc = encode_pack_toc_soa(&[bad_frame], &[]).unwrap();
        assert!(matches!(
            decode_pack_toc_soa(&bad_toc, 1, 0),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 7. PackPostscript trigram_len > MAX_BLOOM_BYTES and aligned multi-frame edge_table_len bounds.
        assert_eq!(max_edge_table_frames(MAX_PACK_CHUNKS), 33);
        assert_eq!(max_edge_table_stored_bytes(MAX_PACK_CHUNKS), 2_147_484_176);
        assert!(u32::try_from(max_edge_table_stored_bytes(MAX_PACK_CHUNKS)).is_ok());

        let base_pps = PackPostscript {
            toc_stored_len: PACK_POSTSCRIPT_LEN as u32,
            toc_raw_len: 0,
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            pack_id: [0; 16],
            frame_count: 0,
            chunk_count: 0,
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
            toc_crc32c: 0,
        };
        assert!(matches!(
            PackPostscript::decode(
                &PackPostscript {
                    trigram_len: (MAX_BLOOM_BYTES + 1) as u32,
                    ..base_pps
                }
                .encode()
            ),
            Err(FormatError::BoundsExceeded { .. })
        ));
        assert!(matches!(
            PackPostscript::decode(
                &PackPostscript {
                    chunk_count: 0,
                    edge_table_len: 1,
                    ..base_pps
                }
                .encode()
            ),
            Err(FormatError::Corrupt { .. })
        ));

        let pps_100 = PackPostscript {
            chunk_count: 100,
            toc_raw_len: 100 * CHUNK_LOC_LEN as u32,
            toc_stored_len: PACK_POSTSCRIPT_LEN as u32 + 100 * CHUNK_LOC_LEN as u32,
            ..base_pps
        };
        let max_100 = max_edge_table_stored_bytes(100);
        assert_eq!(max_100, 12_816);
        assert!(
            PackPostscript::decode(
                &PackPostscript {
                    edge_table_len: max_100 as u32,
                    ..pps_100
                }
                .encode()
            )
            .is_ok()
        );
        assert!(matches!(
            PackPostscript::decode(
                &PackPostscript {
                    edge_table_len: (max_100 + 1) as u32,
                    ..pps_100
                }
                .encode()
            ),
            Err(FormatError::BoundsExceeded { .. })
        ));

        let toc_raw_1m = 1_000_000 * CHUNK_LOC_LEN as u32;
        let pps_1m = PackPostscript {
            chunk_count: 1_000_000,
            toc_raw_len: toc_raw_1m,
            toc_stored_len: PACK_POSTSCRIPT_LEN as u32 + toc_raw_1m,
            ..base_pps
        };
        let max_1m = max_edge_table_stored_bytes(1_000_000);
        assert_eq!(max_1m, 128_000_032);
        assert!(max_1m > MAX_BLOCK_RAW_BYTES);
        assert!(
            PackPostscript::decode(
                &PackPostscript {
                    edge_table_len: max_1m as u32,
                    ..pps_1m
                }
                .encode()
            )
            .is_ok()
        );
        assert!(matches!(
            PackPostscript::decode(
                &PackPostscript {
                    edge_table_len: (max_1m + 1) as u32,
                    ..pps_1m
                }
                .encode()
            ),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 8. RowGroupEntry core_offset + core_len overflow rejected (no saturating_add).
        let overflow_rg = encode_rg_dir_soa(&[RowGroupEntry {
            first_row: 0,
            row_count: 1,
            core_offset: u64::MAX - 4,
            core_len: 16,
            wide_len: 0,
            wide_offset: u64::MAX,
            l0_payload_offset: 0,
            l0_payload_len: 0,
            rg_flags: 0,
            l0_dir_len: 0,
            pack_mask: 0,
        }])
        .unwrap();
        assert!(matches!(
            decode_rg_dir_soa(&overflow_rg, 1),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 9. PackHeader rejects conflicting TOC compression flags (`LZ4 | ZSTD`).
        let conflicting_hdr = PackHeader {
            format_version: FORMAT_VERSION,
            flags: PACK_FLAG_TOC_LZ4 | PACK_FLAG_TOC_ZSTD,
            required_features: 0,
            pack_id: [0x11; 16],
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
            reserved: 0,
        }
        .encode();
        assert!(matches!(
            PackHeader::decode(&conflicting_hdr),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn incompressibility_guard_falls_back_to_raw() {
        // High-entropy pseudo-random bytes cannot shrink by >16 bytes.
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut raw = Vec::with_capacity(4096);
        for _ in 0..4096 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            raw.push((state >> 24) as u8);
        }

        let (codec, stored) = compress_guarded(&raw, Codec::Lz4, 3).unwrap();
        assert_eq!(codec, Codec::None);
        assert_eq!(stored, raw);

        // Highly compressible data does use Lz4.
        let compressible = vec![b'A'; 4096];
        let (codec_c, stored_c) = compress_guarded(&compressible, Codec::Lz4, 3).unwrap();
        assert_eq!(codec_c, Codec::Lz4);
        assert!(stored_c.len() + 16 < compressible.len());

        // Framed SB block roundtrip.
        let mut framed = Vec::new();
        let info =
            write_framed_block(Encoding::Plain, &compressible, Codec::Lz4, 3, &mut framed).unwrap();
        assert_eq!(info.codec, Codec::Lz4);
        let (enc, c, decoded) = read_framed_block(&framed, MAX_BLOCK_RAW_BYTES).unwrap();
        assert_eq!(enc, Encoding::Plain);
        assert_eq!(c, Codec::Lz4);
        assert_eq!(decoded, compressible);

        // Framed PF pack frame roundtrip with LZ4.
        let mut pack_framed = Vec::new();
        let pinfo = write_framed_pack_frame(&raw, Codec::Lz4, 0, 3, &mut pack_framed).unwrap();
        assert_eq!(pinfo.codec, Codec::None);
        let (pc, pflags, pdecoded) =
            read_framed_pack_frame(&pack_framed, MAX_FRAME_RAW_BYTES).unwrap();
        assert_eq!(pc, Codec::None);
        assert_eq!(pflags, 0);
        assert_eq!(pdecoded, raw);
    }

    #[cfg(not(miri))]
    #[test]
    fn zstd_framed_block_and_pack_frame_roundtrip() {
        let payload = b"{\"role\":\"assistant\",\"content\":\"hello world\"}".repeat(128);
        let mut framed = Vec::new();
        let info =
            write_framed_block(Encoding::Fsst, &payload, Codec::Zstd, 3, &mut framed).unwrap();
        assert_eq!(info.codec, Codec::Zstd);
        let (enc, codec, decoded) = read_framed_block(&framed, MAX_BLOCK_RAW_BYTES).unwrap();
        assert_eq!(enc, Encoding::Fsst);
        assert_eq!(codec, Codec::Zstd);
        assert_eq!(decoded, payload);

        let mut pframed = Vec::new();
        let pinfo = write_framed_pack_frame(&payload, Codec::Zstd, 0, 3, &mut pframed).unwrap();
        assert_eq!(pinfo.codec, Codec::Zstd);
        let (pc, pflags, pdecoded) = read_framed_pack_frame(&pframed, MAX_FRAME_RAW_BYTES).unwrap();
        assert_eq!(pc, Codec::Zstd);
        assert_eq!(pflags, 0);
        assert_eq!(pdecoded, payload);

        // write_framed_pack_frame rejects PACK_FRAME_FLAG_USES_DICT and unknown flags.
        let mut bad = Vec::new();
        assert!(matches!(
            write_framed_pack_frame(
                &payload,
                Codec::Zstd,
                PACK_FRAME_FLAG_USES_DICT,
                3,
                &mut bad
            ),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            write_framed_pack_frame(&payload, Codec::Zstd, 0x80, 3, &mut bad),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            write_framed_pack_frame_with_compressor(&payload, Codec::Zstd, 0x80, 3, None, &mut bad),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[cfg(not(miri))]
    #[test]
    fn zstd_dict_framed_pack_frame_roundtrip_and_guards() {
        let mut samples_buf = Vec::new();
        let mut sample_sizes = Vec::new();
        for i in 0..128u32 {
            let s = format!(
                "{{\"role\":\"assistant\",\"model\":\"gpt-4o\",\"trace\":\"{i:04}\",\"content\":\"structured llm response token alpha beta gamma\"}}"
            );
            sample_sizes.push(s.len());
            samples_buf.extend_from_slice(s.as_bytes());
        }
        let dict_bytes =
            zstd::dict::from_continuous(&samples_buf, &sample_sizes, 32 * 1024).unwrap();
        let mut comp = PackDictCompressor::new(3, &dict_bytes).unwrap();
        let dec_dict = PackDecoderDict::new(&dict_bytes).unwrap();

        let payload = samples_buf[..2048].to_vec();
        let mut framed = Vec::new();
        let info = write_framed_pack_frame_with_compressor(
            &payload,
            Codec::Zstd,
            0,
            3,
            Some(&mut comp),
            &mut framed,
        )
        .unwrap();
        assert_eq!(info.codec, Codec::Zstd);
        assert_ne!(framed[3] & PACK_FRAME_FLAG_USES_DICT, 0);

        let (codec, flags, decoded) =
            read_framed_pack_frame_with_dict(&framed, MAX_FRAME_RAW_BYTES, Some(&dec_dict))
                .unwrap();
        assert_eq!(codec, Codec::Zstd);
        assert_eq!(flags, PACK_FRAME_FLAG_USES_DICT);
        assert_eq!(decoded, payload);

        // Dict flag without dict must return Corrupt.
        let err = read_framed_pack_frame_with_dict(&framed, MAX_FRAME_RAW_BYTES, None).unwrap_err();
        assert!(matches!(err, FormatError::Corrupt { .. }));

        // Dict flag with Codec::None must return Corrupt (even with recomputed header-inclusive CRC).
        let mut bad_codec = framed.clone();
        bad_codec[2] = Codec::None as u8;
        // Without recomputing CRC, flipping the header codec byte triggers ChecksumMismatch.
        let err_crc =
            read_framed_pack_frame_with_dict(&bad_codec, MAX_FRAME_RAW_BYTES, Some(&dec_dict))
                .unwrap_err();
        assert!(matches!(err_crc, FormatError::ChecksumMismatch { .. }));
        let new_crc = pack_frame_crc(&bad_codec[0..12], &bad_codec[PACK_FRAME_HEADER_LEN..]);
        bad_codec[12..16].copy_from_slice(&new_crc.to_le_bytes());
        let err =
            read_framed_pack_frame_with_dict(&bad_codec, MAX_FRAME_RAW_BYTES, Some(&dec_dict))
                .unwrap_err();
        assert!(matches!(err, FormatError::Corrupt { .. }));

        // Incompressible payload falls back to Codec::None and clears PACK_FRAME_FLAG_USES_DICT.
        let mut state: u64 = 0xfeed_cafe_1234_5678;
        let mut random_raw = vec![0u8; 4096];
        for b in &mut random_raw {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *b = (state >> 24) as u8;
        }
        let mut raw_framed = Vec::new();
        let raw_info = write_framed_pack_frame_with_compressor(
            &random_raw,
            Codec::Zstd,
            PACK_FRAME_FLAG_USES_DICT,
            3,
            Some(&mut comp),
            &mut raw_framed,
        )
        .unwrap();
        assert_eq!(raw_info.codec, Codec::None);
        assert_eq!(raw_framed[3] & PACK_FRAME_FLAG_USES_DICT, 0);
        let (rc, rflags, rdecoded) =
            read_framed_pack_frame_with_dict(&raw_framed, MAX_FRAME_RAW_BYTES, Some(&dec_dict))
                .unwrap();
        assert_eq!(rc, Codec::None);
        assert_eq!(rflags, 0);
        assert_eq!(rdecoded, random_raw);
    }

    #[test]
    fn compress_guarded_min_savings_and_cow_zero_copy() {
        // Construct a 4 KiB payload where Zstd saves ~5-9% (>16 bytes, <12% savings).
        let mut mild_entropy = vec![0u8; 4096];
        let mut state: u64 = 0x1234_5678_9abc_def0;
        for b in &mut mild_entropy[..3750] {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *b = (state >> 16) as u8;
        }
        // Remaining 346 bytes are 0u8 (~8.4% compressible).
        let (codec_0, stored_0) =
            compress_guarded_min_savings(&mild_entropy, Codec::Zstd, 3, 0).unwrap();
        assert_eq!(codec_0, Codec::Zstd);
        assert!(stored_0.len() + 16 < mild_entropy.len());
        assert!(stored_0.len() * 100 > mild_entropy.len() * 88);

        // With 12% minimum savings guard, falls back to Codec::None.
        let (codec_12, stored_12) =
            compress_guarded_min_savings(&mild_entropy, Codec::Zstd, 3, 12).unwrap();
        assert_eq!(codec_12, Codec::None);
        assert_eq!(stored_12, mild_entropy);

        // Truly compressible payload (>= 12% savings) keeps Codec::Zstd.
        let compressible = vec![b'A'; 4096];
        let (codec_comp, stored_comp) =
            compress_guarded_min_savings(&compressible, Codec::Zstd, 3, 12).unwrap();
        assert_eq!(codec_comp, Codec::Zstd);
        assert!(stored_comp.len() * 100 <= compressible.len() * 88);

        // Frame with min_savings_pct=12 writes Codec::None, and read_framed_block_cow borrows zero-copy.
        let mut raw_frame = Vec::new();
        let info_none = write_framed_block_with_min_savings(
            Encoding::Plain,
            &mild_entropy,
            Codec::Zstd,
            3,
            12,
            &mut raw_frame,
        )
        .unwrap();
        assert_eq!(info_none.codec, Codec::None);
        let (enc, c, cow_none) = read_framed_block_cow(&raw_frame, MAX_BLOCK_RAW_BYTES).unwrap();
        assert_eq!(enc, Encoding::Plain);
        assert_eq!(c, Codec::None);
        assert!(matches!(cow_none, Cow::Borrowed(_)));
        assert_eq!(cow_none.as_ref(), mild_entropy.as_slice());
        assert_eq!(
            cow_none.as_ptr(),
            raw_frame[BLOCK_FRAME_HEADER_LEN..].as_ptr()
        );

        // Frame with Codec::Zstd returns Cow::Owned.
        let mut zstd_frame = Vec::new();
        let info_zstd = write_framed_block_with_min_savings(
            Encoding::Plain,
            &compressible,
            Codec::Zstd,
            3,
            12,
            &mut zstd_frame,
        )
        .unwrap();
        assert_eq!(info_zstd.codec, Codec::Zstd);
        let (enc_z, c_z, cow_z) = read_framed_block_cow(&zstd_frame, MAX_BLOCK_RAW_BYTES).unwrap();
        assert_eq!(enc_z, Encoding::Plain);
        assert_eq!(c_z, Codec::Zstd);
        assert!(matches!(cow_z, Cow::Owned(_)));
        assert_eq!(cow_z.as_ref(), compressible.as_slice());
    }

    #[test]
    fn m3_privacy_safe_debug_for_shredded_map_and_schema_meta() {
        let secret_key = "SECRET_USER_MAP_KEY_123";
        let entry = ShreddedMapKeyEntry {
            key: secret_key.to_owned(),
            sub_col_idx: 7,
            residual_count: 2,
        };
        let entry_dbg = format!("{entry:?}");
        assert!(entry_dbg.contains("key_len"));
        assert!(!entry_dbg.contains(secret_key));

        let dir = ShreddedMapDir {
            logical_col_idx: 3,
            keys: vec![entry],
        };
        let dir_dbg = format!("{dir:?}");
        assert!(!dir_dbg.contains(secret_key));

        let schema = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new("attrs", PhysicalType::map_utf8(), true),
            ])
            .unwrap(),
        );
        let meta = FileSchemaMeta {
            sort_cols: vec![0],
            pack_ids: vec![[0xAB; 16]],
            schema,
            locality_groups: vec![LocalityGroup::Core, LocalityGroup::WideRow],
            shredded_maps: vec![dir],
            embedded_pack: None,
            pack_paths: Vec::new(),
            arrow_schema_ipc: None,
            shredded_structs: Vec::new(),
            pack_hints: Vec::new(),
        };
        let meta_dbg = format!("{meta:?}");
        assert!(meta_dbg.contains("fields_len"));
        assert!(meta_dbg.contains("shredded_maps_len"));
        assert!(!meta_dbg.contains(secret_key));
    }

    #[test]
    fn m1_m9_pack_frame_flags_and_custom_max_raw_limit() {
        let raw = vec![b'x'; 256];
        let mut framed = Vec::new();
        let info =
            write_framed_pack_frame_with_limit(&raw, Codec::Lz4, 0, 3, 256, &mut framed).unwrap();
        assert_eq!(info.raw_len, 256);
        let (_, flags, dec) = read_framed_pack_frame(&framed, 256).unwrap();
        assert_eq!(flags, 0);
        assert_eq!(dec, raw);

        // Exceeding custom max_raw returns BoundsExceeded.
        let mut over = Vec::new();
        assert!(matches!(
            write_framed_pack_frame_with_limit(&raw, Codec::Lz4, 0, 3, 255, &mut over),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // Flipping PF flags without updating header-inclusive CRC returns ChecksumMismatch;
        // after recomputing CRC, read_framed_pack_frame rejects PACK_FRAME_FLAG_USES_DICT as Corrupt.
        let mut dict_flagged = framed.clone();
        dict_flagged[3] = PACK_FRAME_FLAG_USES_DICT;
        assert!(matches!(
            read_framed_pack_frame(&dict_flagged, MAX_FRAME_RAW_BYTES),
            Err(FormatError::ChecksumMismatch { .. })
        ));
        let recomputed =
            pack_frame_crc(&dict_flagged[0..12], &dict_flagged[PACK_FRAME_HEADER_LEN..]);
        dict_flagged[12..16].copy_from_slice(&recomputed.to_le_bytes());
        assert!(matches!(
            read_framed_pack_frame(&dict_flagged, MAX_FRAME_RAW_BYTES),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn m2_m5_header_inclusive_crcs_strict_entries_and_schema_uniqueness() {
        assert_eq!(MINI_BLOCK_SIZE, 8_192);

        // 1. SB block header-inclusive CRC catches single-bit flips in header bytes [2..12].
        let raw = vec![b'z'; 512];
        let mut sb = Vec::new();
        let sb_info = write_framed_block(Encoding::Plain, &raw, Codec::Lz4, 3, &mut sb).unwrap();
        let blk = BlockEntry {
            first_row: 0,
            row_count: 1,
            null_count: 0,
            offset: 0,
            stored_len: sb_info.stored_len,
            raw_len: sb_info.raw_len,
            encoding: Encoding::Plain,
            codec: sb_info.codec,
            block_flags: 0,
            min_inline_len: 0,
            max_inline_len: 0,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: [0; 16],
            max_inline: [0; 16],
        };
        assert_eq!(
            read_framed_block_checked_cow(&sb, &blk, MAX_BLOCK_RAW_BYTES)
                .unwrap()
                .as_ref(),
            raw.as_slice()
        );
        for hdr_byte in [2usize, 3, 4] {
            let mut tampered = sb.clone();
            tampered[hdr_byte] ^= 0x01;
            // Make sure encoding/codec byte stays valid enum so CRC check runs.
            if hdr_byte == 2 {
                tampered[2] = Encoding::Rle as u8;
            } else if hdr_byte == 3 {
                tampered[3] = Codec::None as u8;
            }
            assert!(matches!(
                read_framed_block_cow(&tampered, MAX_BLOCK_RAW_BYTES),
                Err(FormatError::ChecksumMismatch { .. })
            ));
        }
        // Recomputing SB CRC with mismatched encoding triggers read_framed_block_checked_cow Corrupt.
        let mut wrong_enc_sb = sb.clone();
        wrong_enc_sb[2] = Encoding::Rle as u8;
        let new_crc = block_frame_crc(
            &wrong_enc_sb[0..12],
            &wrong_enc_sb[BLOCK_FRAME_HEADER_LEN..],
        );
        wrong_enc_sb[12..16].copy_from_slice(&new_crc.to_le_bytes());
        assert!(matches!(
            read_framed_block_checked_cow(&wrong_enc_sb, &blk, MAX_BLOCK_RAW_BYTES),
            Err(FormatError::Corrupt { .. })
        ));

        // 2. ColumnDirEntry / BlockEntry / LazyIndexEntry / FrameEntry flags & reserved.
        let mut bad_col = ColumnDirEntry {
            phys_col_id: 0,
            logical_col_id: 0,
            locality_group: LocalityGroup::Core,
            col_flags: COL_FLAG_IS_VARLEN_CHILD,
            reserved: 0,
            num_blocks: 0,
            first_block_idx: 0,
            dict_offset: 0,
            dict_len: 0,
            dict_entry_count: 0,
            bloom_offset: 0,
            bloom_len: 0,
            null_count_total: 0,
            trigram_offset: 0,
        };
        assert_eq!(ColumnDirEntry::decode(&bad_col.encode()).unwrap(), bad_col);
        bad_col.col_flags = 0;
        bad_col.reserved = 1;
        assert!(matches!(
            ColumnDirEntry::decode(&bad_col.encode()),
            Err(FormatError::Corrupt { .. })
        ));

        let mut bad_blk = blk;
        bad_blk.block_flags = 0x80;
        let bad_blk_bytes = encode_block_dir_soa(&[bad_blk]).unwrap();
        assert!(matches!(
            decode_block_dir_soa(&bad_blk_bytes, 1),
            Err(FormatError::Corrupt { .. })
        ));

        let bad_lazy = LazyIndexEntry {
            kind: LazyIndexKind::Bloom,
            reserved: [0, 0, 1],
            phys_col_id: 0,
            offset: 32,
            len: 64,
            crc32c: 0,
        };
        assert!(matches!(
            LazyIndexEntry::decode(&bad_lazy.encode()),
            Err(FormatError::Corrupt { .. })
        ));

        let base_fe = FrameEntry {
            offset: PACK_HEADER_LEN as u64,
            stored_len: 16,
            raw_len: 16,
            codec: Codec::None,
            flags: 0,
            dict_id: 0,
            first_chunk_id: 0,
            chunk_count: 1,
            filter_off: 0,
            filter_len: 0,
            crc32c: 0,
        };
        let bad_flags_toc = encode_pack_toc_soa(
            &[FrameEntry {
                flags: 0x02,
                ..base_fe
            }],
            &[],
        )
        .unwrap();
        assert!(matches!(
            decode_pack_toc_soa(&bad_flags_toc, 1, 0),
            Err(FormatError::Corrupt { .. })
        ));
        let bad_dict_toc = encode_pack_toc_soa(
            &[FrameEntry {
                dict_id: 1,
                ..base_fe
            }],
            &[],
        )
        .unwrap();
        assert!(matches!(
            decode_pack_toc_soa(&bad_dict_toc, 1, 0),
            Err(FormatError::Corrupt { .. })
        ));

        // 3. Postscript & PackPostscript enforce off == 0 when len == 0 and dict_len cap.
        let base_ps = Postscript {
            hot_tail_len: (POSTSCRIPT_LEN + 8) as u32,
            hot_tail_raw_len: 8,
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            row_count: 0,
            num_logical_cols: 0,
            num_phys_cols: 0,
            num_row_groups: 0,
            total_blocks: 0,
            schema_off: 0,
            schema_len: 0,
            col_dir_off: 0,
            rg_dir_off: 0,
            block_dir_off: 4,
            hot_bloom_off: 0,
            hot_bloom_len: 0,
            hot_dict_off: 0,
            hot_dict_len: 0,
            lazy_dir_off: 0,
            lazy_dir_len: 0,
            enc_envelope_len: 0,
            enc_envelope_offset: 0,
            hot_tail_crc32c: 0,
            reserved: 0,
        };
        for mutated in [
            Postscript {
                hot_bloom_off: 1,
                ..base_ps
            },
            Postscript {
                hot_dict_off: 1,
                ..base_ps
            },
            Postscript {
                lazy_dir_off: 1,
                ..base_ps
            },
        ] {
            assert!(matches!(
                Postscript::decode(&mutated.encode()),
                Err(FormatError::Corrupt { .. })
            ));
        }

        let base_pps = PackPostscript {
            toc_stored_len: PACK_POSTSCRIPT_LEN as u32,
            toc_raw_len: 0,
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            pack_id: [0; 16],
            frame_count: 0,
            chunk_count: 0,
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
            toc_crc32c: 0,
        };
        for mutated in [
            PackPostscript {
                hash_table_off: 48,
                ..base_pps
            },
            PackPostscript {
                trigram_off: 48,
                ..base_pps
            },
            PackPostscript {
                edge_table_off: 48,
                ..base_pps
            },
            PackPostscript {
                dict_off: 48,
                ..base_pps
            },
        ] {
            assert!(matches!(
                PackPostscript::decode(&mutated.encode()),
                Err(FormatError::Corrupt { .. })
            ));
        }
        assert!(matches!(
            PackPostscript::decode(
                &PackPostscript {
                    dict_off: 48,
                    dict_len: (MAX_PACK_DICT_BYTES + 1025) as u32,
                    ..base_pps
                }
                .encode()
            ),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 4. Schema uniqueness checks in both encode_schema and decode_schema.
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("ts", PhysicalType::Int64, false),
            FormatField::new("m1", PhysicalType::map_utf8(), true),
            FormatField::new("m2", PhysicalType::map_utf8(), true),
        ])
        .unwrap();
        let valid_meta = FileSchemaMeta {
            sort_cols: vec![0],
            pack_ids: Vec::new(),
            schema: Arc::clone(&schema),
            locality_groups: vec![
                LocalityGroup::Core,
                LocalityGroup::WideRow,
                LocalityGroup::WideRow,
            ],
            shredded_maps: vec![
                ShreddedMapDir {
                    logical_col_idx: 1,
                    keys: vec![
                        ShreddedMapKeyEntry {
                            key: "k1".to_owned(),
                            sub_col_idx: 3,
                            residual_count: 0,
                        },
                        ShreddedMapKeyEntry {
                            key: "k2".to_owned(),
                            sub_col_idx: 4,
                            residual_count: 0,
                        },
                    ],
                },
                ShreddedMapDir {
                    logical_col_idx: 2,
                    keys: vec![ShreddedMapKeyEntry {
                        key: "k1".to_owned(),
                        sub_col_idx: 5,
                        residual_count: 0,
                    }],
                },
            ],
            embedded_pack: None,
            pack_paths: Vec::new(),
            arrow_schema_ipc: None,
            shredded_structs: Vec::new(),
            pack_hints: Vec::new(),
        };
        let encoded_valid = encode_schema(&valid_meta).unwrap();
        assert_eq!(decode_schema(&encoded_valid).unwrap(), valid_meta);

        // Duplicate sort_cols rejected by encode_schema.
        assert!(matches!(
            encode_schema(&FileSchemaMeta {
                sort_cols: vec![0, 0],
                ..valid_meta.clone()
            }),
            Err(FormatError::SchemaMismatch { .. })
        ));
        // Duplicate shredded logical_col_idx rejected by encode_schema.
        assert!(matches!(
            encode_schema(&FileSchemaMeta {
                shredded_maps: vec![
                    ShreddedMapDir {
                        logical_col_idx: 1,
                        keys: vec![],
                    },
                    ShreddedMapDir {
                        logical_col_idx: 1,
                        keys: vec![],
                    },
                ],
                ..valid_meta.clone()
            }),
            Err(FormatError::SchemaMismatch { .. })
        ));
        // Duplicate promoted key within one map rejected by encode_schema.
        assert!(matches!(
            encode_schema(&FileSchemaMeta {
                shredded_maps: vec![ShreddedMapDir {
                    logical_col_idx: 1,
                    keys: vec![
                        ShreddedMapKeyEntry {
                            key: "dup".to_owned(),
                            sub_col_idx: 3,
                            residual_count: 0,
                        },
                        ShreddedMapKeyEntry {
                            key: "dup".to_owned(),
                            sub_col_idx: 4,
                            residual_count: 0,
                        },
                    ],
                }],
                ..valid_meta.clone()
            }),
            Err(FormatError::SchemaMismatch { .. })
        ));
        // Duplicate sub_col_idx across shredded maps rejected by encode_schema.
        assert!(matches!(
            encode_schema(&FileSchemaMeta {
                shredded_maps: vec![
                    ShreddedMapDir {
                        logical_col_idx: 1,
                        keys: vec![ShreddedMapKeyEntry {
                            key: "a".to_owned(),
                            sub_col_idx: 3,
                            residual_count: 0,
                        }],
                    },
                    ShreddedMapDir {
                        logical_col_idx: 2,
                        keys: vec![ShreddedMapKeyEntry {
                            key: "b".to_owned(),
                            sub_col_idx: 3,
                            residual_count: 0,
                        }],
                    },
                ],
                ..valid_meta
            }),
            Err(FormatError::SchemaMismatch { .. })
        ));

        // Craft raw schema bytes with duplicate sort_cols / duplicate shredded entries to verify decode_schema.
        let mut raw_dup_sort = Vec::new();
        raw_dup_sort.push(2); // sort_col_count = 2
        raw_dup_sort.extend_from_slice(&0u16.to_le_bytes());
        raw_dup_sort.extend_from_slice(&0u16.to_le_bytes()); // duplicate
        raw_dup_sort.extend_from_slice(&0u16.to_le_bytes()); // pack_refs
        raw_dup_sort.extend_from_slice(&1u16.to_le_bytes()); // 1 field
        raw_dup_sort.extend_from_slice(&2u16.to_le_bytes());
        raw_dup_sort.extend_from_slice(b"ts");
        raw_dup_sort.push(5); // I64
        raw_dup_sort.push(0); // nullable = false
        raw_dup_sort.push(0); // Core
        raw_dup_sort.extend_from_slice(&0u16.to_le_bytes()); // shredded_maps
        assert!(matches!(
            decode_schema(&raw_dup_sort),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[cfg(not(miri))]
    #[test]
    fn pack_encoder_dict_bounds_and_shared_prepared_determinism() {
        assert!(matches!(
            PackEncoderDict::new(3, &[]),
            Err(FormatError::Corrupt { .. })
        ));
        let oversized = vec![0xABu8; MAX_PACK_DICT_BYTES + 1];
        assert!(matches!(
            PackEncoderDict::new(3, &oversized),
            Err(FormatError::BoundsExceeded { .. })
        ));

        let mut samples_buf = Vec::new();
        let mut sample_sizes = Vec::new();
        for i in 0..128u32 {
            let s = format!(
                "{{\"role\":\"assistant\",\"model\":\"gpt-4o\",\"trace\":\"{i:04}\",\"content\":\"shared prepared encoder dict payload alpha beta gamma\"}}"
            );
            sample_sizes.push(s.len());
            samples_buf.extend_from_slice(s.as_bytes());
        }
        let dict_bytes =
            zstd::dict::from_continuous(&samples_buf, &sample_sizes, 32 * 1024).unwrap();
        let prepared = Arc::new(PackEncoderDict::new(3, &dict_bytes).unwrap());

        let mut comp_a = PackDictCompressor::from_prepared(&prepared).unwrap();
        let mut comp_b = PackDictCompressor::from_prepared(&prepared).unwrap();
        let payload = &samples_buf[..4096];

        let mut framed_a = Vec::new();
        let mut framed_b = Vec::new();
        let info_a = write_framed_pack_frame_with_compressor(
            payload,
            Codec::Zstd,
            0,
            3,
            Some(&mut comp_a),
            &mut framed_a,
        )
        .unwrap();
        let info_b = write_framed_pack_frame_with_compressor(
            payload,
            Codec::Zstd,
            0,
            3,
            Some(&mut comp_b),
            &mut framed_b,
        )
        .unwrap();
        assert_eq!(info_a, info_b);
        assert_eq!(framed_a, framed_b);
    }

    #[test]
    fn verified_pack_frame_rejects_unknown_flags_and_oversize_raw_len() {
        let build_pf_frame = |codec: Codec, flags: u8, raw_len: u32, stored: &[u8]| -> Vec<u8> {
            let mut out = Vec::with_capacity(PACK_FRAME_HEADER_LEN + stored.len());
            out.extend_from_slice(&PACK_FRAME_MAGIC);
            out.push(codec as u8);
            out.push(flags);
            out.extend_from_slice(&raw_len.to_le_bytes());
            out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            let crc = pack_frame_crc(&out[0..12], stored);
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(stored);
            out
        };

        let raw = vec![b'p'; 512];
        let mut framed = Vec::new();
        let info = write_framed_pack_frame(&raw, Codec::Lz4, 0, 3, &mut framed).unwrap();
        let entry = FrameEntry {
            offset: PACK_HEADER_LEN as u64,
            stored_len: info.stored_len,
            raw_len: info.raw_len,
            first_chunk_id: 0,
            chunk_count: 1,
            filter_off: 0,
            filter_len: 0,
            codec: info.codec,
            flags: 0,
            dict_id: 0,
            crc32c: info.crc32c,
        };

        let vf = parse_verified_pack_frame(&framed, MAX_FRAME_RAW_BYTES).unwrap();
        assert_eq!(vf.codec(), info.codec);
        assert_eq!(vf.flags(), 0);
        assert_eq!(vf.raw_len(), 512);
        assert_eq!(vf.stored(), &framed[PACK_FRAME_HEADER_LEN..]);

        let mut scratch_decomp = PackFrameDecompressor::new();
        let (sc, sf, sdec) = scratch_decomp
            .read_frame_into_scratch(&framed, MAX_FRAME_RAW_BYTES, None)
            .unwrap();
        assert_eq!(sc, info.codec);
        assert_eq!(sf, 0);
        assert_eq!(sdec, raw.as_slice());

        let vf_entry = verify_pack_frame_matches_entry(&framed, &entry).unwrap();
        assert_eq!(vf_entry.codec(), entry.codec);
        assert_eq!(vf_entry.raw_len(), entry.raw_len as usize);

        // 1. Unknown flags (0x02) rejected as Corrupt by both helpers.
        let mut unknown_flags = framed.clone();
        unknown_flags[3] = 0x02;
        assert!(matches!(
            parse_verified_pack_frame(&unknown_flags, MAX_FRAME_RAW_BYTES),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            verify_pack_frame_matches_entry(&unknown_flags, &entry),
            Err(FormatError::Corrupt { .. })
        ));
        let unknown_with_crc = build_pf_frame(
            info.codec,
            0x02,
            info.raw_len,
            &framed[PACK_FRAME_HEADER_LEN..],
        );
        let unknown_entry = FrameEntry {
            flags: 0x02,
            crc32c: read_u32_le(&unknown_with_crc, 12),
            ..entry
        };
        assert!(matches!(
            parse_verified_pack_frame(&unknown_with_crc, MAX_FRAME_RAW_BYTES),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            verify_pack_frame_matches_entry(&unknown_with_crc, &unknown_entry),
            Err(FormatError::Corrupt { .. })
        ));

        // 2. Flipping codec byte without updating CRC preserves ChecksumMismatch.
        let mut flipped_codec = framed.clone();
        flipped_codec[2] = Codec::None as u8;
        assert!(matches!(
            parse_verified_pack_frame(&flipped_codec, MAX_FRAME_RAW_BYTES),
            Err(FormatError::ChecksumMismatch { .. })
        ));
        assert!(matches!(
            verify_pack_frame_matches_entry(&flipped_codec, &entry),
            Err(FormatError::ChecksumMismatch { .. })
        ));

        // 3. Mismatched FrameEntry metadata on a self-consistent PF frame returns Corrupt.
        let bad_entry = FrameEntry {
            crc32c: entry.crc32c ^ 1,
            ..entry
        };
        assert!(matches!(
            verify_pack_frame_matches_entry(&framed, &bad_entry),
            Err(FormatError::Corrupt { .. })
        ));

        // 4. raw_len > max_raw rejected as BoundsExceeded, while 16 MiB..=64 MiB is allowed when
        // max_raw == MAX_BLOCK_RAW_BYTES (EdgeTable contract).
        assert!(matches!(
            parse_verified_pack_frame(&framed, 511),
            Err(FormatError::BoundsExceeded { .. })
        ));
        let edge_raw_len = (MAX_FRAME_RAW_BYTES + 4096) as u32;
        let edge_frame = build_pf_frame(Codec::Lz4, 0, edge_raw_len, &[0xAA; 32]);
        let edge_entry = FrameEntry {
            offset: PACK_HEADER_LEN as u64,
            stored_len: 32,
            raw_len: edge_raw_len,
            first_chunk_id: 0,
            chunk_count: 1,
            filter_off: 0,
            filter_len: 0,
            codec: Codec::Lz4,
            flags: 0,
            dict_id: 0,
            crc32c: read_u32_le(&edge_frame, 12),
        };
        let vf_edge = parse_verified_pack_frame(&edge_frame, MAX_BLOCK_RAW_BYTES).unwrap();
        assert_eq!(vf_edge.raw_len(), edge_raw_len as usize);
        assert!(matches!(
            parse_verified_pack_frame(&edge_frame, MAX_FRAME_RAW_BYTES),
            Err(FormatError::BoundsExceeded { .. })
        ));
        assert!(matches!(
            verify_pack_frame_matches_entry(&edge_frame, &edge_entry),
            Err(FormatError::BoundsExceeded { .. })
        ));

        #[cfg(not(miri))]
        {
            let large_edge = vec![b'E'; MAX_FRAME_RAW_BYTES + 1024];
            let mut large_framed = Vec::new();
            write_framed_pack_frame_with_limit(
                &large_edge,
                Codec::Lz4,
                0,
                3,
                MAX_BLOCK_RAW_BYTES,
                &mut large_framed,
            )
            .unwrap();
            let (_, _, decoded_edge) =
                read_framed_pack_frame(&large_framed, MAX_BLOCK_RAW_BYTES).unwrap();
            assert_eq!(decoded_edge.len(), large_edge.len());
            assert!(matches!(
                read_framed_pack_frame(&large_framed, MAX_FRAME_RAW_BYTES),
                Err(FormatError::BoundsExceeded { .. })
            ));
        }

        // 5. PACK_FRAME_FLAG_USES_DICT with Codec::None or Codec::Lz4 rejected as Corrupt.
        for bad_codec in [Codec::None, Codec::Lz4] {
            let stored = b"payload";
            let bad_dict_frame = build_pf_frame(
                bad_codec,
                PACK_FRAME_FLAG_USES_DICT,
                stored.len() as u32,
                stored,
            );
            let bad_dict_entry = FrameEntry {
                offset: PACK_HEADER_LEN as u64,
                stored_len: stored.len() as u32,
                raw_len: stored.len() as u32,
                first_chunk_id: 0,
                chunk_count: 1,
                filter_off: 0,
                filter_len: 0,
                codec: bad_codec,
                flags: PACK_FRAME_FLAG_USES_DICT,
                dict_id: 0,
                crc32c: read_u32_le(&bad_dict_frame, 12),
            };
            assert!(matches!(
                parse_verified_pack_frame(&bad_dict_frame, MAX_FRAME_RAW_BYTES),
                Err(FormatError::Corrupt { .. })
            ));
            assert!(matches!(
                verify_pack_frame_matches_entry(&bad_dict_frame, &bad_dict_entry),
                Err(FormatError::Corrupt { .. })
            ));
        }

        // 6. Privacy: Debug formatting logs stored_len and never leaks payload bytes.
        let probe_payload = b"SENSITIVE_PROMPT_PAYLOAD_123";
        let probe_frame = build_pf_frame(Codec::None, 0, probe_payload.len() as u32, probe_payload);
        let vf_probe = parse_verified_pack_frame(&probe_frame, MAX_FRAME_RAW_BYTES).unwrap();
        let dbg = format!("{vf_probe:?}");
        assert!(
            dbg.contains("stored_len"),
            "expected stored_len in Debug output"
        );
        assert!(
            !dbg.contains("SENSITIVE_PROMPT_PAYLOAD_123"),
            "Debug output leaked payload ASCII"
        );
        assert!(
            !dbg.contains("[83, 69, 78"),
            "Debug output leaked payload raw bytes"
        );
    }

    #[test]
    fn decompress_checked_into_reuses_capacity_and_handles_huge_raw_len() {
        // 1. Codec::None borrows `stored` directly with zero copy and zero scratch allocation.
        let raw_none = b"zero-copy-none-payload";
        let mut scratch = Vec::new();
        let out_none = decompress_checked_into(
            raw_none,
            Codec::None,
            raw_none.len(),
            MAX_BLOCK_RAW_BYTES,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(out_none, raw_none);
        assert_eq!(out_none.as_ptr(), raw_none.as_ptr());
        assert_eq!(scratch.capacity(), 0);

        // 2. Codec::Lz4 reuses scratch allocation for same/smaller frames without reallocating.
        let p_32k = vec![b'L'; 32 * 1024];
        let p_16k = vec![b'S'; 16 * 1024];
        let (c32, s32) = compress_guarded(&p_32k, Codec::Lz4, 0).unwrap();
        let (c16, s16) = compress_guarded(&p_16k, Codec::Lz4, 0).unwrap();
        assert_eq!(c32, Codec::Lz4);
        assert_eq!(c16, Codec::Lz4);

        let out_32k = decompress_checked_into(
            &s32,
            Codec::Lz4,
            p_32k.len(),
            MAX_BLOCK_RAW_BYTES,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(out_32k, p_32k.as_slice());
        let cap_32k = scratch.capacity();
        let ptr_32k = scratch.as_ptr();

        let out_16k = decompress_checked_into(
            &s16,
            Codec::Lz4,
            p_16k.len(),
            MAX_BLOCK_RAW_BYTES,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(out_16k, p_16k.as_slice());
        assert_eq!(scratch.capacity(), cap_32k);
        assert_eq!(scratch.as_ptr(), ptr_32k);

        // 3. Huge `raw_len` near `usize::MAX` fails cleanly without arithmetic overflow or panic.
        for codec in [Codec::None, Codec::Lz4, Codec::Zstd] {
            for huge in [usize::MAX, usize::MAX - 1, usize::MAX - 15] {
                assert!(matches!(
                    decompress_checked_into(
                        &[1, 2, 3, 4],
                        codec,
                        huge,
                        MAX_BLOCK_RAW_BYTES,
                        &mut scratch
                    ),
                    Err(FormatError::BoundsExceeded { .. })
                ));
                assert!(matches!(
                    decompress_checked_into(&[1, 2, 3, 4], codec, huge, usize::MAX, &mut scratch),
                    Err(FormatError::BoundsExceeded { .. })
                ));
            }
        }

        // 4. Zstd scratch capacity stays stable across alternating 32 KiB <-> 128 KiB frames
        // and shrinks when jumping from 512 KiB down to 32 KiB.
        #[cfg(not(miri))]
        {
            let make_zstd_payload = |len: usize| -> Vec<u8> {
                (0..len)
                    .map(|i| {
                        if i % 16 < 2 {
                            ((i >> 4) ^ (i >> 12)) as u8
                        } else {
                            b'Z'
                        }
                    })
                    .collect()
            };
            let z_32k_raw = make_zstd_payload(32 * 1024);
            let z_128k_raw = make_zstd_payload(128 * 1024);
            let z_512k_raw = make_zstd_payload(512 * 1024);
            let (zc32, zs32) = compress_guarded(&z_32k_raw, Codec::Zstd, 1).unwrap();
            let (zc128, zs128) = compress_guarded(&z_128k_raw, Codec::Zstd, 1).unwrap();
            let (zc512, zs512) = compress_guarded(&z_512k_raw, Codec::Zstd, 1).unwrap();
            assert_eq!(zc32, Codec::Zstd);
            assert_eq!(zc128, Codec::Zstd);
            assert_eq!(zc512, Codec::Zstd);

            let mut z_scratch = Vec::new();
            let dec = decompress_checked_into(
                &zs128,
                Codec::Zstd,
                z_128k_raw.len(),
                MAX_BLOCK_RAW_BYTES,
                &mut z_scratch,
            )
            .unwrap();
            assert_eq!(dec, z_128k_raw.as_slice());
            let cap_128k = z_scratch.capacity();
            let ptr_128k = z_scratch.as_ptr();

            for _ in 0..3 {
                let dec32 = decompress_checked_into(
                    &zs32,
                    Codec::Zstd,
                    z_32k_raw.len(),
                    MAX_BLOCK_RAW_BYTES,
                    &mut z_scratch,
                )
                .unwrap();
                assert_eq!(dec32, z_32k_raw.as_slice());
                assert_eq!(z_scratch.capacity(), cap_128k);
                assert_eq!(z_scratch.as_ptr(), ptr_128k);

                let dec128 = decompress_checked_into(
                    &zs128,
                    Codec::Zstd,
                    z_128k_raw.len(),
                    MAX_BLOCK_RAW_BYTES,
                    &mut z_scratch,
                )
                .unwrap();
                assert_eq!(dec128, z_128k_raw.as_slice());
                assert_eq!(z_scratch.capacity(), cap_128k);
                assert_eq!(z_scratch.as_ptr(), ptr_128k);
            }

            let dec512 = decompress_checked_into(
                &zs512,
                Codec::Zstd,
                z_512k_raw.len(),
                MAX_BLOCK_RAW_BYTES,
                &mut z_scratch,
            )
            .unwrap();
            assert_eq!(dec512, z_512k_raw.as_slice());
            let cap_512k = z_scratch.capacity();
            assert!(cap_512k >= 512 * 1024);

            let dec32_after = decompress_checked_into(
                &zs32,
                Codec::Zstd,
                z_32k_raw.len(),
                MAX_BLOCK_RAW_BYTES,
                &mut z_scratch,
            )
            .unwrap();
            assert_eq!(dec32_after, z_32k_raw.as_slice());
            assert!(z_scratch.capacity() < cap_512k);
            assert!(z_scratch.capacity() <= 32 * 1024 + 256 * 1024);
        }
    }

    #[test]
    fn pack_postscript_posting_len_roundtrip_and_flag_mismatch() {
        let valid = PackPostscript {
            toc_stored_len: PACK_POSTSCRIPT_LEN as u32,
            toc_raw_len: 0,
            format_version: FORMAT_VERSION,
            flags: PACK_FLAG_HAS_TRIGRAM | PACK_FLAG_HAS_POSTING,
            required_features: 0,
            pack_id: [0xAB; 16],
            frame_count: 0,
            chunk_count: 0,
            hash_table_off: 0,
            trigram_off: 512,
            trigram_len: 256,
            edge_table_len: 0,
            edge_table_off: 0,
            dict_off: 0,
            dict_len: 0,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
            posting_len: 384,
            toc_crc32c: 0,
        };
        assert_eq!(PackPostscript::decode(&valid.encode()).unwrap(), valid);

        // posting_len > MAX_POSTING_INDEX_BYTES must fail with BoundsExceeded before flag pairing.
        assert!(matches!(
            PackPostscript::decode(
                &PackPostscript {
                    flags: 0,
                    posting_len: (MAX_POSTING_INDEX_BYTES + 1) as u32,
                    ..valid
                }
                .encode()
            ),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // HAS_POSTING with posting_len == 0 -> Corrupt.
        assert!(matches!(
            PackPostscript::decode(
                &PackPostscript {
                    flags: PACK_FLAG_HAS_TRIGRAM | PACK_FLAG_HAS_POSTING,
                    posting_len: 0,
                    ..valid
                }
                .encode()
            ),
            Err(FormatError::Corrupt { .. })
        ));

        // Non-zero posting_len without HAS_POSTING -> Corrupt.
        assert!(matches!(
            PackPostscript::decode(
                &PackPostscript {
                    flags: PACK_FLAG_HAS_TRIGRAM,
                    posting_len: 384,
                    ..valid
                }
                .encode()
            ),
            Err(FormatError::Corrupt { .. })
        ));

        // Non-zero posting_len with zero trigram_len -> Corrupt.
        assert!(matches!(
            PackPostscript::decode(
                &PackPostscript {
                    flags: PACK_FLAG_HAS_POSTING,
                    trigram_off: 0,
                    trigram_len: 0,
                    posting_len: 384,
                    ..valid
                }
                .encode()
            ),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn lz4_fast_accel_is_default_level() {
        assert_eq!(LZ4_FAST_ACCEL, 1);
    }

    #[test]
    fn magic_bytes_are_ctr1_and_cpk1() {
        assert_eq!(FILE_MAGIC, *b"CTR1");
        assert_eq!(POSTSCRIPT_MAGIC, *b"1RTC");
        assert_eq!(PACK_MAGIC, *b"CPK1");
        assert_eq!(PACK_POSTSCRIPT_MAGIC, *b"1KPC");

        let mut hdr = FileHeader {
            format_version: FORMAT_VERSION,
            flags: 0,
            reserved_kind: 0,
            checksum_alg: CHECKSUM_ALG_CRC32C,
            reserved0: 0,
            required_features: 0,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
        }
        .encode();
        assert_eq!(&hdr[0..4], b"CTR1");
        hdr[0..4].copy_from_slice(&[0x53, 0x54, 0x4D, 0x30]);
        assert!(matches!(
            FileHeader::decode(&hdr),
            Err(FormatError::Corrupt { .. })
        ));

        let mut ps = Postscript {
            hot_tail_len: POSTSCRIPT_LEN as u32,
            hot_tail_raw_len: 0,
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            row_count: 0,
            num_logical_cols: 0,
            num_phys_cols: 0,
            num_row_groups: 0,
            total_blocks: 0,
            schema_off: 0,
            schema_len: 0,
            col_dir_off: 0,
            rg_dir_off: 0,
            block_dir_off: 0,
            hot_bloom_off: 0,
            hot_bloom_len: 0,
            hot_dict_off: 0,
            hot_dict_len: 0,
            lazy_dir_off: 0,
            lazy_dir_len: 0,
            enc_envelope_len: 0,
            enc_envelope_offset: 0,
            hot_tail_crc32c: 0,
            reserved: 0,
        }
        .encode();
        assert_eq!(&ps[108..112], b"1RTC");
        ps[108..112].copy_from_slice(&[0x30, 0x4D, 0x54, 0x53]);
        assert!(matches!(
            Postscript::decode(&ps),
            Err(FormatError::Corrupt { .. })
        ));

        let mut ph = PackHeader {
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            pack_id: [1u8; 16],
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
            reserved: 0,
        }
        .encode();
        assert_eq!(&ph[0..4], b"CPK1");
        ph[0..4].copy_from_slice(&[0x53, 0x50, 0x4B, 0x30]);
        assert!(matches!(
            PackHeader::decode(&ph),
            Err(FormatError::Corrupt { .. })
        ));

        let mut pps = PackPostscript {
            toc_stored_len: PACK_POSTSCRIPT_LEN as u32,
            toc_raw_len: 0,
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            pack_id: [1u8; 16],
            frame_count: 0,
            chunk_count: 0,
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
            toc_crc32c: 0,
        }
        .encode();
        assert_eq!(&pps[108..112], b"1KPC");
        pps[108..112].copy_from_slice(&[0x30, 0x4B, 0x50, 0x53]);
        assert!(matches!(
            PackPostscript::decode(&pps),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn file_header_rejects_nonzero_reserved_byte8() {
        for bad_byte in [1u8, 2, 3, 255] {
            let encoded = FileHeader {
                format_version: FORMAT_VERSION,
                flags: 0,
                reserved_kind: bad_byte,
                checksum_alg: CHECKSUM_ALG_CRC32C,
                reserved0: 0,
                required_features: 0,
                enc_envelope_offset: 0,
                enc_envelope_len: 0,
            }
            .encode();
            assert!(matches!(
                FileHeader::decode(&encoded),
                Err(FormatError::Corrupt {
                    reason: "non-zero reserved_kind byte in file header"
                })
            ));
        }
    }

    #[test]
    fn schema_meta_optional_sections_roundtrip_and_zero_byte_overhead_when_absent() {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("ts", PhysicalType::Int64, false),
            FormatField::new("body", PhysicalType::Utf8, true),
        ])
        .unwrap();

        let base = FileSchemaMeta {
            sort_cols: vec![0],
            pack_ids: vec![[0x11; 16]],
            schema: Arc::clone(&schema),
            locality_groups: vec![LocalityGroup::Core, LocalityGroup::ExternalPayload],
            shredded_maps: Vec::new(),
            embedded_pack: None,
            pack_paths: Vec::new(),
            arrow_schema_ipc: None,
            shredded_structs: Vec::new(),
            pack_hints: Vec::new(),
        };
        let base_bytes = encode_schema(&base).unwrap();
        assert_eq!(decode_schema(&base_bytes).unwrap(), base);

        // 1. Embedded pack + Arrow IPC schema roundtrip.
        let emb_meta = FileSchemaMeta {
            embedded_pack: Some((4096, 12345)),
            arrow_schema_ipc: Some(vec![0xAA, 0xBB, 0xCC, 0xDD]),
            ..base.clone()
        };
        let emb_bytes = encode_schema(&emb_meta).unwrap();
        assert_eq!(emb_bytes.len(), base_bytes.len() + 16 + 4 + 4);
        assert_eq!(
            decode_schema_with_flags(&emb_bytes, FLAG_EMBEDDED_PACK | FLAG_HAS_ARROW_SCHEMA)
                .unwrap(),
            emb_meta
        );
        // Debug never leaks raw arrow bytes or path strings.
        let dbg = format!("{emb_meta:?}");
        assert!(dbg.contains("has_embedded_pack: true"));
        assert!(dbg.contains("arrow_schema_ipc_len: Some(4)"));

        // 2. Relative pack_paths + Arrow IPC schema roundtrip.
        let paths_meta = FileSchemaMeta {
            pack_ids: vec![[0x11; 16], [0x22; 16]],
            pack_paths: vec![
                "packs/part-0.ctpk".to_owned(),
                "packs/nested/part-1.ctpk".to_owned(),
            ],
            arrow_schema_ipc: Some(vec![1, 2, 3]),
            ..base.clone()
        };
        let paths_bytes = encode_schema(&paths_meta).unwrap();
        assert_eq!(
            decode_schema_with_flags(&paths_bytes, FLAG_HAS_PACK_PATHS | FLAG_HAS_ARROW_SCHEMA)
                .unwrap(),
            paths_meta
        );
        let paths_dbg = format!("{paths_meta:?}");
        assert!(paths_dbg.contains("pack_paths_len: 2"));
        assert!(!paths_dbg.contains("part-0.ctpk"));

        // 3. validate_relative_pack_path rejects invalid paths.
        for bad in [
            "",
            "/abs.ctpk",
            "../escape.ctpk",
            "a/../b.ctpk",
            "./dot.ctpk",
            "a\\b.ctpk",
            "C:foo.ctpk",
            "a\0b.ctpk",
            "a//b.ctpk",
            "trailing/",
        ] {
            assert!(
                matches!(
                    validate_relative_pack_path(bad),
                    Err(FormatError::Corrupt { .. })
                ),
                "expected Corrupt for path {bad:?}"
            );
        }
        let too_long = "a".repeat(MAX_PACK_PATH_BYTES + 1);
        assert!(matches!(
            validate_relative_pack_path(&too_long),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 4. Rejects FLAG_EMBEDDED_PACK | FLAG_HAS_PACK_PATHS on both encode and decode.
        assert!(matches!(
            encode_schema(&FileSchemaMeta {
                embedded_pack: Some((64, 512)),
                pack_paths: vec!["p.ctpk".to_owned()],
                ..base.clone()
            }),
            Err(FormatError::SchemaMismatch { .. })
        ));
        assert!(matches!(
            decode_schema_with_flags(&base_bytes, FLAG_EMBEDDED_PACK | FLAG_HAS_PACK_PATHS),
            Err(FormatError::Corrupt { .. })
        ));

        // 5. Rejects empty arrow_schema_ipc on encode and len == 0 when flag set on decode.
        assert!(matches!(
            encode_schema(&FileSchemaMeta {
                arrow_schema_ipc: Some(Vec::new()),
                ..base
            }),
            Err(FormatError::SchemaMismatch { .. })
        ));
        let mut bad_ipc_bytes = base_bytes;
        bad_ipc_bytes.extend_from_slice(&0u32.to_le_bytes());
        assert!(matches!(
            decode_schema_with_flags(&bad_ipc_bytes, FLAG_HAS_ARROW_SCHEMA),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn block_entry_rejects_unknown_ext_flags_and_nonzero_reserved() {
        let base = BlockEntry {
            first_row: 0,
            row_count: 10,
            null_count: 1,
            offset: 128,
            stored_len: 64,
            raw_len: 128,
            encoding: Encoding::Plain,
            codec: Codec::None,
            block_flags: 0,
            min_inline_len: 0,
            max_inline_len: 0,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: [0; 16],
            max_inline: [0; 16],
        };
        let base_bytes = encode_block_dir_soa(&[base]).unwrap();
        assert_eq!(decode_block_dir_soa(&base_bytes, 1).unwrap(), vec![base]);

        let dbg = format!("{base:?}");
        assert!(dbg.contains("ext_flags"));

        let bad_ext = BlockEntry {
            ext_flags: 1,
            ..base
        };
        let bad_ext_bytes = encode_block_dir_soa(&[bad_ext]).unwrap();
        assert!(matches!(
            decode_block_dir_soa(&bad_ext_bytes, 1),
            Err(FormatError::Corrupt { .. })
        ));

        // Canonical Arrow scalar types roundtrip in encode_schema / decode_schema.
        let scalar_fields = vec![
            FormatField::new("i8", PhysicalType::Int8, false),
            FormatField::new("i16", PhysicalType::Int16, false),
            FormatField::new("i32", PhysicalType::Int32, false),
            FormatField::new("i64", PhysicalType::Int64, false),
            FormatField::new("u8", PhysicalType::UInt8, false),
            FormatField::new("u16", PhysicalType::UInt16, false),
            FormatField::new("u32", PhysicalType::UInt32, false),
            FormatField::new("u64", PhysicalType::UInt64, false),
            FormatField::new("f16", PhysicalType::Float16, true),
            FormatField::new("f32", PhysicalType::Float32, true),
            FormatField::new(
                "d256",
                PhysicalType::Decimal256 {
                    precision: 76,
                    scale: 12,
                },
                true,
            ),
            FormatField::new("d64", PhysicalType::Date64, false),
            FormatField::new("t32", PhysicalType::Time32(TimeUnit::Millisecond), true),
            FormatField::new("t64", PhysicalType::Time64(TimeUnit::Nanosecond), true),
            FormatField::new(
                "ts",
                PhysicalType::Timestamp {
                    unit: TimeUnit::Microsecond,
                    tz: Some("Europe/Paris".into()),
                },
                false,
            ),
            FormatField::new("dur", PhysicalType::Duration(TimeUnit::Second), true),
            FormatField::new("fsb32", PhysicalType::FixedSizeBinary(32), true),
            FormatField::new(
                "fsl",
                PhysicalType::FixedSizeList {
                    item_type: Box::new(PhysicalType::Float32),
                    len: 1536,
                },
                true,
            ),
            FormatField::new(
                "map_i64_f64",
                PhysicalType::Map {
                    key_type: Box::new(PhysicalType::Int64),
                    value_type: Box::new(PhysicalType::Float64),
                    value_nullable: false,
                },
                true,
            ),
        ];
        let lgs = vec![LocalityGroup::Core; scalar_fields.len()];
        let meta = FileSchemaMeta {
            sort_cols: vec![],
            pack_ids: vec![],
            schema: FormatSchema::try_new_arc(scalar_fields).unwrap(),
            locality_groups: lgs,
            shredded_maps: vec![],
            embedded_pack: None,
            pack_paths: Vec::new(),
            arrow_schema_ipc: None,
            shredded_structs: Vec::new(),
            pack_hints: Vec::new(),
        };
        assert_eq!(decode_schema(&encode_schema(&meta).unwrap()).unwrap(), meta);
    }

    #[test]
    fn decode_data_type_maps_invalid_decimal_and_time_to_corrupt() {
        let mut budget = MAX_PHYSICAL_COLUMNS;
        // Decimal128 (tag 13) with invalid precision = 0.
        let mut cur = Cursor::new(&[13u8, 0, 0]);
        let err = decode_data_type(&mut cur, MAX_NESTING_DEPTH, &mut budget).unwrap_err();
        assert!(err.is_corrupt(), "expected corrupt error, got {err:?}");

        // Decimal256 (tag 14) with invalid precision = 77.
        let mut cur = Cursor::new(&[14u8, 77, 0]);
        let err = decode_data_type(&mut cur, MAX_NESTING_DEPTH, &mut budget).unwrap_err();
        assert!(err.is_corrupt(), "expected corrupt error, got {err:?}");

        // Time32 (tag 17) with invalid unit = Microsecond (2).
        let mut cur = Cursor::new(&[17u8, TimeUnit::Microsecond as u8]);
        let err = decode_data_type(&mut cur, MAX_NESTING_DEPTH, &mut budget).unwrap_err();
        assert!(err.is_corrupt(), "expected corrupt error, got {err:?}");

        // Time64 (tag 18) with invalid unit = Second (0).
        let mut cur = Cursor::new(&[18u8, TimeUnit::Second as u8]);
        let err = decode_data_type(&mut cur, MAX_NESTING_DEPTH, &mut budget).unwrap_err();
        assert!(err.is_corrupt(), "expected corrupt error, got {err:?}");
    }

    /// Deterministic JSON-like payload (compressible, with varying ids) for Zstd frame tests.
    #[cfg(not(miri))]
    fn zstd_test_payload(len: usize, seed: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(len + 128);
        let mut x = seed;
        while out.len() < len {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            out.extend_from_slice(
                format!(
                    "{{\"trace_id\":\"{x:08x}\",\"op\":\"chat.completion\",\"tokens\":{}}}\n",
                    x % 997
                )
                .as_bytes(),
            );
        }
        out.truncate(len);
        out
    }

    /// Compresses with C `zstd`, optionally with a dictionary, XXH64 checksum and dictionary ID.
    #[cfg(not(miri))]
    fn zstd_c_compress(
        raw: &[u8],
        dict: Option<&[u8]>,
        checksum: bool,
        dict_id_flag: bool,
    ) -> Vec<u8> {
        use zstd::zstd_safe::CParameter;
        let mut comp = match dict {
            Some(d) => zstd::bulk::Compressor::with_dictionary(3, d).unwrap(),
            None => zstd::bulk::Compressor::new(3).unwrap(),
        };
        comp.set_parameter(CParameter::ChecksumFlag(checksum))
            .unwrap();
        comp.set_parameter(CParameter::DictIdFlag(dict_id_flag))
            .unwrap();
        comp.compress(raw).unwrap()
    }

    #[cfg(not(miri))]
    fn pure_rust_decode(
        frame: &[u8],
        raw_len: usize,
        dict: Option<&[u8]>,
    ) -> Result<Vec<u8>, FormatError> {
        let mut out = Vec::new();
        decompress_zstd_pure_rust_into(frame, raw_len, dict, &mut out)?;
        Ok(out)
    }

    #[cfg(not(miri))]
    #[test]
    fn pure_rust_zstd_matches_c_zstd_plain_and_trained_dict_frames() {
        // Plain frames: 16 KiB (the `frame16` size), a small frame and a 64 KiB frame, with and
        // without the XXH64 content checksum.
        for &(len, checksum) in &[
            (16 * 1024, false),
            (16 * 1024, true),
            (1024, true),
            (64 * 1024, false),
        ] {
            let raw = zstd_test_payload(len, len as u32);
            let frame = zstd_c_compress(&raw, None, checksum, true);
            assert_eq!(pure_rust_decode(&frame, raw.len(), None).unwrap(), raw);
        }

        use crate::codec::WriteProfile;
        use crate::column::{
            DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer,
        };
        use crate::io::SliceReader;
        use crate::payload::pack::{ChunkPackBuilder, ChunkPackReader, PackWriteOptions};
        use crate::reader::CetraReader;
        use crate::types::{FormatField, FormatSchema, PhysicalType};
        use crate::writer::{CetraWriter, WriteOptions};

        // Real `.cetra` data: every Zstd-coded `SB` block written by the L1Compact writer must
        // decode byte-exact on the pure-Rust path, as on the C path.
        // 200 rows of pseudo-random base-36 text: the writer keeps the block Plain-encoded and
        // Zstd-coded (larger row counts fall back to uncompressed blocks).
        let schema =
            FormatSchema::try_new_arc(vec![FormatField::new("payload", PhysicalType::Utf8, false)])
                .unwrap();
        let n = 200usize;
        let vals: Vec<String> = (0..n)
            .map(|i| {
                let mut x = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
                (0..80)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        char::from(b"0123456789abcdefghijklmnopqrstuvwxyz"[(x % 36) as usize])
                    })
                    .collect()
            })
            .collect();
        let refs: Vec<&str> = vals.iter().map(String::as_str).collect();
        let col = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(refs.iter().copied()).unwrap()),
                None,
            )
            .unwrap(),
        );
        let batch = DecodedBatch::try_new_all(Arc::clone(&schema), vec![col], n).unwrap();
        let mut file = Vec::new();
        let mut writer = CetraWriter::new(
            std::io::Cursor::new(&mut file),
            Arc::clone(&schema),
            WriteOptions::new(WriteProfile::L1Compact),
            None,
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        writer.finish().unwrap();
        let file_reader =
            CetraReader::open(Arc::new(SliceReader::new(file.clone())), None).unwrap();
        let mut zstd_blocks = 0usize;
        for blk in &file_reader.meta().block_dir {
            if blk.codec != Codec::Zstd || blk.stored_len == 0 {
                continue;
            }
            let off = blk.offset as usize;
            let hdr = &file[off..off + BLOCK_FRAME_HEADER_LEN];
            assert_eq!(
                &hdr[0..2],
                &BLOCK_MAGIC,
                "block offset must point at an SB frame"
            );
            let raw_len = read_u32_le(hdr, 4) as usize;
            let stored_len = read_u32_le(hdr, 8) as usize;
            let frame = &file[off..off + BLOCK_FRAME_HEADER_LEN + stored_len];
            let stored = &frame[BLOCK_FRAME_HEADER_LEN..];
            let c_body =
                decompress_checked(stored, Codec::Zstd, raw_len, MAX_BLOCK_RAW_BYTES).unwrap();
            let mut pure = Vec::new();
            decompress_zstd_pure_rust_into(stored, raw_len, None, &mut pure).unwrap();
            assert_eq!(pure, c_body, "cetra Zstd block at {off}");
            let (_, _, framed_body) = read_framed_block(frame, MAX_BLOCK_RAW_BYTES).unwrap();
            assert_eq!(pure, framed_body.as_slice());
            zstd_blocks += 1;
        }
        assert!(
            zstd_blocks > 0,
            "L1Compact must write at least one Zstd block"
        );

        // Real `.ctpk` pack with a trained Zstd dictionary: every dictionary frame must decode
        // byte-exact on the pure-Rust path with the pack's dictionary, as on the C path.
        let mut pack_builder =
            ChunkPackBuilder::new_with_dict([0x33u8; 16], PackWriteOptions::default());
        for i in 0..1_200u32 {
            let chunk = format!(
                "{{\"role\":\"assistant\",\"span\":\"{i:06}\",\"payload\":\"{}\"}}",
                "structured_observability_json_segment_".repeat(52)
            )
            .into_bytes();
            pack_builder.intern_chunk(&chunk).unwrap();
        }
        let mut pack = Vec::new();
        pack_builder.finish(&mut pack).unwrap();
        let pack_reader = ChunkPackReader::open(Arc::new(SliceReader::new(pack.clone()))).unwrap();
        let ps = pack_reader.postscript();
        assert_ne!(
            ps.flags & PACK_FLAG_HAS_DICT,
            0,
            "pack must carry a trained dictionary"
        );
        // The dictionary section is itself a `PF` frame (Zstd, no dictionary): its raw body is the
        // trained dictionary. Check it on both paths, then use it for the dictionary frames.
        let dict_off = ps.dict_off as usize;
        let dict_section = &pack[dict_off..dict_off + ps.dict_len as usize];
        let (dict_codec, _, dict_bytes) =
            read_framed_pack_frame(dict_section, MAX_PACK_DICT_BYTES).unwrap();
        assert_eq!(dict_codec, Codec::Zstd);
        let mut dict_pure = Vec::new();
        decompress_zstd_pure_rust_into(
            &dict_section[PACK_FRAME_HEADER_LEN..],
            dict_bytes.len(),
            None,
            &mut dict_pure,
        )
        .unwrap();
        assert_eq!(dict_pure, dict_bytes);
        let ddict = PackDecoderDict::new(&dict_bytes).unwrap();
        let mut dict_frames = 0usize;
        for f in &pack_reader.toc().frames {
            if f.flags & PACK_FRAME_FLAG_USES_DICT == 0 {
                continue;
            }
            assert_eq!(f.codec, Codec::Zstd);
            let start = f.offset as usize + PACK_FRAME_HEADER_LEN;
            let stored = &pack[start..start + f.stored_len as usize];
            let raw_len = f.raw_len as usize;
            let mut c = Vec::new();
            decompress_zstd_into(stored, raw_len, Some(&ddict), &mut c).unwrap();
            let mut pure = Vec::new();
            decompress_zstd_pure_rust_into(stored, raw_len, Some(&dict_bytes), &mut pure).unwrap();
            assert_eq!(pure, c, "dictionary frame at {}", f.offset);
            dict_frames += 1;
        }
        assert!(
            dict_frames > 0,
            "pack must contain at least one dictionary frame"
        );

        // Trained dictionary frames whose header carries the dictionary ID.
        let samples: Vec<Vec<u8>> = (0..200u32).map(|i| zstd_test_payload(512, i)).collect();
        let dict = zstd::dict::from_samples(&samples, 8 * 1024).unwrap();
        let dict_id = ruzstd::decoding::Dictionary::decode_dict(&dict).unwrap().id;
        let raw = zstd_test_payload(16 * 1024, 4242);
        let frame = zstd_c_compress(&raw, Some(&dict), true, true);
        let hdr = parse_zstd_frame_header(&frame).unwrap();
        assert_eq!(hdr.dict_id, Some(dict_id));
        assert_eq!(hdr.content_size, Some(raw.len() as u64));
        assert_eq!(
            pure_rust_decode(&frame, raw.len(), Some(&dict)).unwrap(),
            raw
        );
        // A trained-dictionary frame cannot decode without its dictionary.
        assert!(pure_rust_decode(&frame, raw.len(), None).is_err());

        // Trained dictionary frame whose header omits the dictionary ID: the caller's dictionary
        // is bound explicitly.
        let frame_no_id = zstd_c_compress(&raw, Some(&dict), false, false);
        assert_eq!(parse_zstd_frame_header(&frame_no_id).unwrap().dict_id, None);
        assert_eq!(
            pure_rust_decode(&frame_no_id, raw.len(), Some(&dict)).unwrap(),
            raw
        );
    }

    #[cfg(not(miri))]
    #[test]
    fn pure_rust_zstd_rejects_malformed_frames_without_panicking() {
        let raw = zstd_test_payload(16 * 1024, 7);
        let frame = zstd_c_compress(&raw, None, true, true);

        // Truncated input, trailing garbage, and a wrong declared raw length.
        for cut in [1, 4, 5, frame.len() / 2, frame.len() - 1] {
            assert!(pure_rust_decode(&frame[..frame.len() - cut], raw.len(), None).is_err());
        }
        let mut trailing = frame.clone();
        trailing.push(0);
        assert!(pure_rust_decode(&trailing, raw.len(), None).is_err());
        assert!(pure_rust_decode(&frame, raw.len() - 1, None).is_err());
        assert!(pure_rust_decode(&frame, raw.len() + 1, None).is_err());

        // A flipped bit in the 4-byte XXH64 content checksum.
        let mut bad_checksum = frame.clone();
        let last = bad_checksum.len() - 1;
        bad_checksum[last] ^= 0x01;
        assert!(matches!(
            pure_rust_decode(&bad_checksum, raw.len(), None),
            Err(FormatError::ChecksumMismatch { .. })
        ));

        // Window descriptor above the decode bound (exponent 31: a 2^41-byte window) is refused
        // by the MAX_BLOCK_RAW_BYTES window bound before the decoder allocates, and so is a
        // skippable frame magic.
        let huge_window = [0x28, 0xB5, 0x2F, 0xFD, 0x00, 31 << 3, 0x01, 0x00, 0x00];
        assert!(matches!(
            pure_rust_decode(&huge_window, 16, None),
            Err(FormatError::BoundsExceeded { .. })
        ));
        let skippable = [0x50, 0x2A, 0x4D, 0x18, 0x00, 0x00, 0x00, 0x00];
        assert!(pure_rust_decode(&skippable, 0, None).is_err());
        // Oversized declared raw length is refused before allocation.
        assert!(matches!(
            pure_rust_decode(&frame, MAX_BLOCK_RAW_BYTES + 1, None),
            Err(FormatError::BoundsExceeded { .. })
        ));
        // Empty and tiny inputs.
        for n in 0..5 {
            assert!(pure_rust_decode(&frame[..n], raw.len(), None).is_err());
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn pure_rust_zstd_rejects_short_and_truncated_dictionaries_without_panicking() {
        let samples: Vec<Vec<u8>> = (0..200u32).map(|i| zstd_test_payload(512, i)).collect();
        let dict = zstd::dict::from_samples(&samples, 8 * 1024).unwrap();
        let raw = zstd_test_payload(16 * 1024, 99);
        let frame = zstd_c_compress(&raw, Some(&dict), true, true);

        // Dictionaries shorter than the 8-byte header prefix are refused.
        for n in 0..8 {
            assert!(pure_rust_decode(&frame, raw.len(), Some(&dict[..n])).is_err());
        }
        // Truncated post-header dictionaries (inside the FSE tables, just before the 12 offset
        // bytes, and later in the content) return an error or the correct bytes, never a panic
        // and never wrong bytes.
        let mut lengths: Vec<usize> = (8..64).collect();
        lengths.extend((64..dict.len()).step_by(29));
        for n in lengths {
            if let Ok(out) = pure_rust_decode(&frame, raw.len(), Some(&dict[..n])) {
                assert_eq!(out, raw, "truncated dictionary of {n} bytes");
            }
        }
    }

    #[test]
    fn soa_rg_dir_and_block_dir_roundtrip_const_interval_nan_and_split_inline() {
        // Empty directories roundtrip to exact 4-byte [0u32 LE] header.
        let empty_rg = encode_rg_dir_soa(&[]).unwrap();
        assert_eq!(empty_rg, [0, 0, 0, 0]);
        assert!(decode_rg_dir_soa(&empty_rg, 0).unwrap().is_empty());
        let empty_blk = encode_block_dir_soa(&[]).unwrap();
        assert_eq!(empty_blk, [0, 0, 0, 0]);
        assert!(decode_block_dir_soa(&empty_blk, 0).unwrap().is_empty());

        // RowGroupEntry SoA roundtrip with l0_dir_len and pack_mask (bits 0..62 and bit 63 overflow).
        let rgs = vec![
            RowGroupEntry {
                first_row: 0,
                row_count: 131_072,
                core_offset: 32,
                core_len: 1024,
                wide_len: 2048,
                wide_offset: 32 + 1024,
                l0_payload_offset: 32 + 1024 + 2048,
                l0_payload_len: 512,
                rg_flags: 0,
                l0_dir_len: 44,
                pack_mask: (1u64 << 0) | (1u64 << 62),
            },
            RowGroupEntry {
                first_row: 131_072,
                row_count: 500,
                core_offset: 32 + 1024 + 2048 + 512,
                core_len: 256,
                wide_len: 0,
                wide_offset: 32 + 1024 + 2048 + 512 + 256,
                l0_payload_offset: 0,
                l0_payload_len: 0,
                rg_flags: 0,
                l0_dir_len: 0,
                pack_mask: 1u64 << 63,
            },
        ];
        let rg_bytes = encode_rg_dir_soa(&rgs).unwrap();
        let rg_decoded = decode_rg_dir_soa(&rg_bytes, rgs.len()).unwrap();
        assert_eq!(rg_decoded, rgs);
        assert!(rg_decoded[0].may_ref_pack(0));
        assert!(!rg_decoded[0].may_ref_pack(1));
        assert!(rg_decoded[0].may_ref_pack(62));
        assert!(!rg_decoded[0].may_ref_pack(63));
        assert!(!rg_decoded[1].may_ref_pack(0));
        assert!(rg_decoded[1].may_ref_pack(63));
        assert!(rg_decoded[1].may_ref_pack(70));

        // BlockEntry SoA roundtrip covering Const Interval, Const all-NaN Float64,
        // split-inline PayloadRefs, normal min/max [0..=16], and empty ConstNull.
        let interval_bytes: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let mut nan_inline = [0u8; 16];
        nan_inline[..8].copy_from_slice(&f64::NAN.to_bits().to_le_bytes());
        let mut split_inline = [0u8; 16];
        split_inline[0..4].copy_from_slice(&4096u32.to_le_bytes());
        let mut norm_min = [0u8; 16];
        norm_min[..5].copy_from_slice(b"alpha");
        let mut norm_max = [0u8; 16];
        norm_max[..5].copy_from_slice(b"omega");

        let blocks = vec![
            BlockEntry {
                first_row: 0,
                row_count: 8192,
                null_count: 0,
                offset: 0,
                stored_len: 0,
                raw_len: 0,
                encoding: Encoding::Const,
                codec: Codec::None,
                block_flags: 0, // BLOCK_FLAG_MIN_MAX_VALID == 0!
                min_inline_len: 16,
                max_inline_len: 0,
                ext_flags: 0,
                reserved: [0; 2],
                min_inline: interval_bytes,
                max_inline: [0; 16],
            },
            BlockEntry {
                first_row: 8192,
                row_count: 8192,
                null_count: 0,
                offset: 0,
                stored_len: 0,
                raw_len: 0,
                encoding: Encoding::Const,
                codec: Codec::None,
                block_flags: BLOCK_FLAG_HAS_NAN, // BLOCK_FLAG_MIN_MAX_VALID == 0!
                min_inline_len: 8,
                max_inline_len: 0,
                ext_flags: 0,
                reserved: [0; 2],
                min_inline: nan_inline,
                max_inline: [0; 16],
            },
            BlockEntry {
                first_row: 16_384,
                row_count: 8192,
                null_count: 3,
                offset: 128,
                stored_len: 8192,
                raw_len: 8192,
                encoding: Encoding::PayloadRefs,
                codec: Codec::None,
                block_flags: BLOCK_FLAG_HAS_NULLS, // BLOCK_FLAG_MIN_MAX_VALID == 0!
                min_inline_len: 0,
                max_inline_len: 0,
                ext_flags: 0,
                reserved: [0; 2],
                min_inline: split_inline,
                max_inline: [0; 16],
            },
            BlockEntry {
                first_row: 24_576,
                row_count: 100,
                null_count: 1,
                offset: 16_500,
                stored_len: 300,
                raw_len: 900,
                encoding: Encoding::Plain,
                codec: Codec::Zstd,
                block_flags: BLOCK_FLAG_HAS_NULLS | BLOCK_FLAG_MIN_MAX_VALID,
                min_inline_len: 5,
                max_inline_len: 5,
                ext_flags: 0,
                reserved: [0; 2],
                min_inline: norm_min,
                max_inline: norm_max,
            },
            BlockEntry {
                first_row: 24_676,
                row_count: 50,
                null_count: 50,
                offset: 0,
                stored_len: 0,
                raw_len: 0,
                encoding: Encoding::ConstNull,
                codec: Codec::None,
                block_flags: BLOCK_FLAG_ALL_NULL | BLOCK_FLAG_HAS_NULLS,
                min_inline_len: 0,
                max_inline_len: 0,
                ext_flags: 0,
                reserved: [0; 2],
                min_inline: [0; 16],
                max_inline: [0; 16],
            },
        ];
        let blk_bytes = encode_block_dir_soa(&blocks).unwrap();
        let blk_decoded = decode_block_dir_soa(&blk_bytes, blocks.len()).unwrap();
        assert_eq!(blk_decoded, blocks);
        assert_eq!(
            blk_decoded[2].payload_split_inline_prefix_len().unwrap(),
            Some(4096)
        );

        // Corruption checks: truncated varint, trailing garbage bytes, body_len exceeding slice.
        assert!(decode_block_dir_soa(&blk_bytes[..blk_bytes.len() - 1], blocks.len()).is_err());
        let mut trailing = blk_bytes.clone();
        let old_len = u32::from_le_bytes(trailing[..4].try_into().unwrap());
        trailing[..4].copy_from_slice(&(old_len + 1).to_le_bytes());
        trailing.push(0xAA);
        assert!(matches!(
            decode_block_dir_soa(&trailing, blocks.len()),
            Err(FormatError::Corrupt { .. })
        ));
        let mut oversized_hdr = blk_bytes;
        oversized_hdr[..4].copy_from_slice(&(old_len + 10).to_le_bytes());
        assert!(matches!(
            decode_block_dir_soa(&oversized_hdr, blocks.len()),
            Err(FormatError::Corrupt { .. })
        ));

        // Truncated varint in RgDir + trailing garbage + oversized body_len.
        assert!(decode_rg_dir_soa(&rg_bytes[..rg_bytes.len() - 1], rgs.len()).is_err());
        let mut rg_trailing = rg_bytes.clone();
        let rg_old_len = u32::from_le_bytes(rg_trailing[..4].try_into().unwrap());
        rg_trailing[..4].copy_from_slice(&(rg_old_len + 1).to_le_bytes());
        rg_trailing.push(0x00);
        assert!(matches!(
            decode_rg_dir_soa(&rg_trailing, rgs.len()),
            Err(FormatError::Corrupt { .. })
        ));
        let mut rg_oversized = rg_bytes;
        rg_oversized[..4].copy_from_slice(&(rg_old_len + 10).to_le_bytes());
        assert!(matches!(
            decode_rg_dir_soa(&rg_oversized, rgs.len()),
            Err(FormatError::Corrupt { .. })
        ));

        // Corrupt min_inline_len > 16, invalid encoding/codec, ext_flags != 0.
        let bad_inline_len = BlockEntry {
            min_inline_len: 17,
            ..blocks[3]
        };
        assert!(matches!(
            encode_block_dir_soa(&[bad_inline_len]),
            Err(FormatError::Corrupt { .. })
        ));
        // Mutate encoded min_inline_len to 17 on wire:
        let single_blk = encode_block_dir_soa(&[blocks[3]]).unwrap();
        let mut bad_wire_min_len = single_blk.clone();
        // Layout for 1 block: 4 (hdr) + 5 varints (5 bytes) + enc(1) + codec(1) + flags(1) + ext(1) + min_len(1)
        // Find where min_inline_len byte is (10 bytes before the 10 blob bytes):
        let min_len_idx = bad_wire_min_len.len() - 10 - 2;
        bad_wire_min_len[min_len_idx] = 17;
        assert!(matches!(
            decode_block_dir_soa(&bad_wire_min_len, 1),
            Err(FormatError::Corrupt { .. })
        ));

        let mut bad_wire_ext = single_blk.clone();
        let ext_idx = bad_wire_ext.len() - 10 - 3;
        bad_wire_ext[ext_idx] = 1;
        assert!(matches!(
            decode_block_dir_soa(&bad_wire_ext, 1),
            Err(FormatError::Corrupt { .. })
        ));

        let mut bad_wire_enc = single_blk.clone();
        let enc_idx = bad_wire_enc.len() - 10 - 6;
        bad_wire_enc[enc_idx] = 250;
        assert!(matches!(
            decode_block_dir_soa(&bad_wire_enc, 1),
            Err(FormatError::Corrupt { .. })
        ));

        let mut bad_wire_codec = single_blk;
        let codec_idx = bad_wire_codec.len() - 10 - 5;
        bad_wire_codec[codec_idx] = 250;
        assert!(matches!(
            decode_block_dir_soa(&bad_wire_codec, 1),
            Err(FormatError::Corrupt { .. })
        ));

        // Postscript::decode rejects FLAG_HOT_TAIL_LZ4 | FLAG_HOT_TAIL_ZSTD simultaneously.
        let bad_ps = Postscript {
            hot_tail_len: (POSTSCRIPT_LEN + 8) as u32,
            hot_tail_raw_len: 8,
            format_version: FORMAT_VERSION,
            flags: FLAG_L1_COMPACT | FLAG_HOT_TAIL_LZ4 | FLAG_HOT_TAIL_ZSTD,
            required_features: 0,
            row_count: 0,
            num_logical_cols: 0,
            num_phys_cols: 0,
            num_row_groups: 0,
            total_blocks: 0,
            schema_off: 0,
            schema_len: 0,
            col_dir_off: 0,
            rg_dir_off: 0,
            block_dir_off: 4,
            hot_bloom_off: 0,
            hot_bloom_len: 0,
            hot_dict_off: 0,
            hot_dict_len: 0,
            lazy_dir_off: 0,
            lazy_dir_len: 0,
            enc_envelope_len: 0,
            enc_envelope_offset: 0,
            hot_tail_crc32c: 0,
            reserved: 0,
        }
        .encode();
        assert!(matches!(
            Postscript::decode(&bad_ps),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn pack_toc_soa_roundtrip_contiguous_non_contiguous_aliased_and_corrupt() {
        // 1. Empty pack (0 frames, 0 chunks).
        let empty = encode_pack_toc_soa(&[], &[]).unwrap();
        assert!(empty.is_empty());
        assert_eq!(decode_pack_toc_soa(&empty, 0, 0).unwrap(), (vec![], vec![]));
        assert!(matches!(
            decode_pack_toc_soa(&[0u8], 0, 0),
            Err(FormatError::Corrupt { .. })
        ));

        // 2. Contiguous multi-frame pack.
        let f0 = FrameEntry {
            offset: PACK_HEADER_LEN as u64,
            stored_len: 100,
            raw_len: 300,
            codec: Codec::Zstd,
            flags: PACK_FRAME_FLAG_USES_DICT,
            dict_id: 0,
            first_chunk_id: 0,
            chunk_count: 2,
            filter_off: 0,
            filter_len: 0,
            crc32c: 0x1122_3344,
        };
        let f1 = FrameEntry {
            offset: PACK_HEADER_LEN as u64 + PACK_FRAME_HEADER_LEN as u64 + 100,
            stored_len: 200,
            raw_len: 500,
            codec: Codec::Lz4,
            flags: 0,
            dict_id: 0,
            first_chunk_id: 2,
            chunk_count: 2,
            filter_off: 128,
            filter_len: 64,
            crc32c: 0x5566_7788,
        };
        let c_contig = vec![
            ChunkLoc {
                frame_id: 0,
                offset_in_frame: 0,
                raw_len: 150,
            },
            ChunkLoc {
                frame_id: 0,
                offset_in_frame: 150,
                raw_len: 150,
            },
            ChunkLoc {
                frame_id: 1,
                offset_in_frame: 0,
                raw_len: 250,
            },
            ChunkLoc {
                frame_id: 1,
                offset_in_frame: 250,
                raw_len: 250,
            },
        ];
        let contig_bytes = encode_pack_toc_soa(&[f0, f1], &c_contig).unwrap();
        assert_eq!(
            decode_pack_toc_soa(&contig_bytes, 2, 4).unwrap(),
            (vec![f0, f1], c_contig)
        );

        // 3. Non-contiguous / gap-padded frames + out-of-order / swapped ChunkLocs + aliased offset_in_frame = 0.
        let gap_f0 = FrameEntry {
            offset: 128,
            stored_len: 50,
            raw_len: 100,
            codec: Codec::None,
            flags: 0,
            dict_id: 0,
            first_chunk_id: 5,
            chunk_count: 2,
            filter_off: 0,
            filter_len: 0,
            crc32c: 1,
        };
        let gap_f1 = FrameEntry {
            offset: 1024,
            stored_len: 80,
            raw_len: 200,
            codec: Codec::Zstd,
            flags: PACK_FRAME_FLAG_USES_DICT,
            dict_id: 3,
            first_chunk_id: 1,
            chunk_count: 2,
            filter_off: 0,
            filter_len: 0,
            crc32c: 2,
        };
        let odd_chunks = vec![
            ChunkLoc {
                frame_id: 1,
                offset_in_frame: 20,
                raw_len: 80,
            },
            ChunkLoc {
                frame_id: 0,
                offset_in_frame: 0,
                raw_len: 100,
            },
            ChunkLoc {
                frame_id: 0,
                offset_in_frame: 0,
                raw_len: 100,
            },
        ];
        let odd_bytes = encode_pack_toc_soa(&[gap_f0, gap_f1], &odd_chunks).unwrap();
        assert_eq!(
            decode_pack_toc_soa(&odd_bytes, 2, 3).unwrap(),
            (vec![gap_f0, gap_f1], odd_chunks)
        );

        // 4. Truncated buffer (< min_bytes) rejected cleanly without OOM.
        assert!(matches!(
            decode_pack_toc_soa(&[0u8; SOA_FRAME_ENTRY_MIN_BYTES - 1], 1, 0),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            decode_pack_toc_soa(&[0u8; SOA_FRAME_ENTRY_MIN_BYTES + 2], 1, 1),
            Err(FormatError::Corrupt { .. })
        ));

        // 5. BoundsExceeded: frame stored_len, frame raw_len, chunk raw_len, frame_count, chunk_count.
        let bad_stored = encode_pack_toc_soa(
            &[FrameEntry {
                stored_len: (MAX_FRAME_RAW_BYTES + 1025) as u32,
                ..f0
            }],
            &[],
        )
        .unwrap();
        assert!(matches!(
            decode_pack_toc_soa(&bad_stored, 1, 0),
            Err(FormatError::BoundsExceeded { .. })
        ));
        let bad_raw = encode_pack_toc_soa(
            &[FrameEntry {
                raw_len: (MAX_FRAME_RAW_BYTES + 1) as u32,
                ..f0
            }],
            &[],
        )
        .unwrap();
        assert!(matches!(
            decode_pack_toc_soa(&bad_raw, 1, 0),
            Err(FormatError::BoundsExceeded { .. })
        ));
        let bad_chunk_raw = encode_pack_toc_soa(
            &[f0],
            &[ChunkLoc {
                frame_id: 0,
                offset_in_frame: 0,
                raw_len: (MAX_FRAME_RAW_BYTES + 1) as u32,
            }],
        )
        .unwrap();
        assert!(matches!(
            decode_pack_toc_soa(&bad_chunk_raw, 1, 1),
            Err(FormatError::BoundsExceeded { .. })
        ));
        assert!(matches!(
            decode_pack_toc_soa(&[], MAX_PACK_FRAMES + 1, 0),
            Err(FormatError::BoundsExceeded { .. })
        ));
        assert!(matches!(
            decode_pack_toc_soa(&[], 0, MAX_PACK_CHUNKS + 1),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 6. Corrupt frame flags, dict_id without USES_DICT, invalid Codec, trailing bytes.
        let bad_flags = encode_pack_toc_soa(&[FrameEntry { flags: 0x04, ..f0 }], &[]).unwrap();
        assert!(matches!(
            decode_pack_toc_soa(&bad_flags, 1, 0),
            Err(FormatError::Corrupt { .. })
        ));
        let bad_dict = encode_pack_toc_soa(
            &[FrameEntry {
                flags: 0,
                dict_id: 2,
                ..f0
            }],
            &[],
        )
        .unwrap();
        assert!(matches!(
            decode_pack_toc_soa(&bad_dict, 1, 0),
            Err(FormatError::Corrupt { .. })
        ));

        let mut bad_codec_toc = encode_pack_toc_soa(
            &[FrameEntry {
                flags: 0,
                dict_id: 0,
                ..f0
            }],
            &[],
        )
        .unwrap();
        // Frame columns for 1 frame: stored_len(100:1B), offset(0:1B), raw_len(300:2B), codec(index 4).
        bad_codec_toc[4] = 250;
        assert!(matches!(
            decode_pack_toc_soa(&bad_codec_toc, 1, 0),
            Err(FormatError::Corrupt { .. })
        ));

        let mut trailing = contig_bytes;
        trailing.push(0xAA);
        assert!(matches!(
            decode_pack_toc_soa(&trailing, 2, 4),
            Err(FormatError::Corrupt { .. })
        ));

        // 7. i64::MAX zigzag delta overflow on first_chunk_id, frame_id, and offset_in_frame.
        // Build a minimal 1-frame 0-chunk TOC with first_chunk_id delta = i64::MAX.
        let mut bad_fcid = Vec::new();
        write_varint_u32(&mut bad_fcid, 1); // stored_len
        write_varint_u64(&mut bad_fcid, zigzag_encode_i64(0)); // offset
        write_varint_u32(&mut bad_fcid, 1); // raw_len
        bad_fcid.push(Codec::None as u8); // codec
        bad_fcid.push(0); // flags
        write_varint_u32(&mut bad_fcid, 0); // dict_id
        write_varint_u32(&mut bad_fcid, 1); // chunk_count
        write_varint_u64(&mut bad_fcid, zigzag_encode_i64(i64::MAX)); // first_chunk_id overflow
        write_varint_u32(&mut bad_fcid, 0); // filter_off
        write_varint_u32(&mut bad_fcid, 0); // filter_len
        bad_fcid.extend_from_slice(&0u32.to_le_bytes()); // crc32c
        assert!(matches!(
            decode_pack_toc_soa(&bad_fcid, 1, 0),
            Err(FormatError::Corrupt { .. })
        ));

        // Build a minimal 1-frame 1-chunk TOC with chunk frame_id delta = i64::MAX.
        let single_f = FrameEntry {
            flags: 0,
            dict_id: 0,
            chunk_count: 1,
            ..f0
        };
        let base_f_bytes = encode_pack_toc_soa(&[single_f], &[]).unwrap();
        let mut bad_cfid = base_f_bytes.clone();
        write_varint_u64(&mut bad_cfid, zigzag_encode_i64(i64::MAX)); // frame_id overflow
        write_varint_u32(&mut bad_cfid, 1); // raw_len
        write_varint_u64(&mut bad_cfid, zigzag_encode_i64(0)); // offset_in_frame
        assert!(matches!(
            decode_pack_toc_soa(&bad_cfid, 1, 1),
            Err(FormatError::Corrupt { .. })
        ));

        // Build a minimal 1-frame 1-chunk TOC with chunk offset_in_frame delta = i64::MAX.
        let mut bad_coff = base_f_bytes;
        write_varint_u64(&mut bad_coff, zigzag_encode_i64(0)); // frame_id
        write_varint_u32(&mut bad_coff, 1); // raw_len
        write_varint_u64(&mut bad_coff, zigzag_encode_i64(i64::MAX)); // offset_in_frame overflow
        assert!(matches!(
            decode_pack_toc_soa(&bad_coff, 1, 1),
            Err(FormatError::Corrupt { .. })
        ));

        // 8. PackPostscript::decode rejects toc_raw_len < min_toc_raw and non-zero toc_raw_len on empty pack.
        let empty_bad_pps = PackPostscript {
            toc_stored_len: (PACK_POSTSCRIPT_LEN + 1) as u32,
            toc_raw_len: 1,
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            pack_id: [0; 16],
            frame_count: 0,
            chunk_count: 0,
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
            toc_crc32c: 0,
        }
        .encode();
        assert!(matches!(
            PackPostscript::decode(&empty_bad_pps),
            Err(FormatError::Corrupt { .. })
        ));

        let too_small_pps = PackPostscript {
            toc_stored_len: (PACK_POSTSCRIPT_LEN + SOA_FRAME_ENTRY_MIN_BYTES - 1) as u32,
            toc_raw_len: (SOA_FRAME_ENTRY_MIN_BYTES - 1) as u32,
            format_version: FORMAT_VERSION,
            flags: 0,
            required_features: 0,
            pack_id: [0; 16],
            frame_count: 1,
            chunk_count: 0,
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
            toc_crc32c: 0,
        }
        .encode();
        assert!(matches!(
            PackPostscript::decode(&too_small_pps),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn external_pack_hint_schema_roundtrip_and_corrupt_validation() {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("ts", PhysicalType::Int64, false),
            FormatField::new("body", PhysicalType::Utf8, true),
        ])
        .unwrap();
        let mut bloom_4k = TrigramBloom::new(MAX_PACK_HINT_BLOOM_BYTES);
        bloom_4k.insert_bytes_ilike_folded(b"openai.chat.completions");

        let hint_with_bloom = ExternalPackHint {
            file_len: 100_000,
            toc_stored_len: 4_096,
            chunk_count: 128,
            ts03_off: 80_000,
            ts03_len: 4_096,
            dict_off: 84_096,
            dict_len: 11_808,
            has_edges: true,
            compact_trigram_bloom: Some(bloom_4k),
            inline_toc: None,
        };
        let hint_no_bloom = ExternalPackHint {
            file_len: 50_000,
            toc_stored_len: PACK_POSTSCRIPT_LEN as u32 + 64,
            chunk_count: 16,
            ts03_off: 0,
            ts03_len: 0,
            dict_off: 0,
            dict_len: 0,
            has_edges: false,
            compact_trigram_bloom: None,
            inline_toc: None,
        };

        let meta = FileSchemaMeta {
            sort_cols: vec![0],
            pack_ids: vec![[0x11; 16], [0x22; 16]],
            schema: Arc::clone(&schema),
            locality_groups: vec![LocalityGroup::Core, LocalityGroup::ExternalPayload],
            shredded_maps: Vec::new(),
            embedded_pack: None,
            pack_paths: Vec::new(),
            arrow_schema_ipc: None,
            shredded_structs: Vec::new(),
            pack_hints: vec![hint_with_bloom.clone(), hint_no_bloom.clone()],
        };
        let encoded = encode_schema(&meta).unwrap();
        let decoded =
            decode_schema_with_flags(&encoded, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS).unwrap();
        assert_eq!(decoded, meta);

        // Debug never leaks bloom bytes.
        let dbg = format!("{hint_with_bloom:?}");
        assert!(dbg.contains("compact_trigram_bloom_bytes: Some(4096)"));
        let meta_dbg = format!("{meta:?}");
        assert!(meta_dbg.contains("pack_hints_len: 2"));

        // 1. FLAG_HAS_PACK_HINTS without FLAG_HAS_PACK_REFS rejected.
        assert!(matches!(
            decode_schema_with_flags(&encoded, FLAG_HAS_PACK_HINTS),
            Err(FormatError::Corrupt { .. })
        ));

        // 2. FLAG_HAS_PACK_HINTS | FLAG_EMBEDDED_PACK rejected on both encode & decode.
        assert!(matches!(
            decode_schema_with_flags(
                &encoded,
                FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS | FLAG_EMBEDDED_PACK
            ),
            Err(FormatError::Corrupt { .. })
        ));
        assert!(matches!(
            encode_schema(&FileSchemaMeta {
                pack_ids: vec![[0x11; 16]],
                embedded_pack: Some((64, 512)),
                pack_hints: vec![hint_no_bloom.clone()],
                ..meta.clone()
            }),
            Err(FormatError::SchemaMismatch { .. })
        ));

        // 3. FLAG_HAS_PACK_HINTS with empty pack_ids rejected.
        let empty_pack_meta = FileSchemaMeta {
            pack_ids: Vec::new(),
            pack_hints: Vec::new(),
            ..meta.clone()
        };
        let empty_pack_bytes = encode_schema(&empty_pack_meta).unwrap();
        assert!(matches!(
            decode_schema_with_flags(&empty_pack_bytes, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS),
            Err(FormatError::Corrupt { .. })
        ));

        // Helper to serialize a single-hint schema with raw wire overrides for corruption tests.
        let single_base = FileSchemaMeta {
            pack_ids: vec![[0x11; 16]],
            pack_hints: Vec::new(),
            ..meta.clone()
        };
        let single_base_bytes = encode_schema(&single_base).unwrap();
        let build_raw_hint_schema =
            |h: &ExternalPackHint,
             hint_flags: u8,
             bloom: &[u8],
             bloom_len_override: Option<u16>| {
                let mut buf = single_base_bytes.clone();
                buf.extend_from_slice(&h.file_len.to_le_bytes());
                buf.extend_from_slice(&h.toc_stored_len.to_le_bytes());
                buf.extend_from_slice(&h.chunk_count.to_le_bytes());
                buf.extend_from_slice(&h.ts03_off.to_le_bytes());
                buf.extend_from_slice(&h.ts03_len.to_le_bytes());
                buf.extend_from_slice(&h.dict_off.to_le_bytes());
                buf.extend_from_slice(&h.dict_len.to_le_bytes());
                buf.push(hint_flags);
                let blen = bloom_len_override.unwrap_or(bloom.len() as u16);
                buf.extend_from_slice(&blen.to_le_bytes());
                buf.extend_from_slice(bloom);
                buf
            };

        // 4. Unknown hint_flags bits rejected.
        let bad_flags = build_raw_hint_schema(&hint_no_bloom, 0x04, &[], None);
        assert!(matches!(
            decode_schema_with_flags(&bad_flags, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS),
            Err(FormatError::Corrupt { .. })
        ));

        // 5. Non-power-of-two and oversized bloom_len rejected.
        let non_pow2_bloom = vec![0u8; 300];
        let bad_pow2 = build_raw_hint_schema(
            &hint_with_bloom,
            PACK_HINT_FLAG_HAS_EDGES,
            &non_pow2_bloom,
            None,
        );
        assert!(matches!(
            decode_schema_with_flags(&bad_pow2, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS),
            Err(FormatError::Corrupt { .. })
        ));
        let oversized_bloom = vec![0u8; MAX_PACK_HINT_BLOOM_BYTES * 2];
        let bad_oversize = build_raw_hint_schema(
            &hint_with_bloom,
            PACK_HINT_FLAG_HAS_EDGES,
            &oversized_bloom,
            None,
        );
        assert!(matches!(
            decode_schema_with_flags(&bad_oversize, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 6. bloom_len > 0 when ts03_len == 0 rejected.
        let bloom_without_ts03 =
            build_raw_hint_schema(&hint_no_bloom, 0, &vec![0u8; MIN_TRIGRAM_BLOOM_BYTES], None);
        assert!(matches!(
            decode_schema_with_flags(
                &bloom_without_ts03,
                FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS
            ),
            Err(FormatError::Corrupt { .. })
        ));

        // 7. ts03_len > MAX_BLOOM_BYTES and dict_len > MAX_PACK_DICT_BYTES + 1024 rejected.
        let bad_ts03_len = ExternalPackHint {
            file_len: (MAX_BLOOM_BYTES as u64) + 8192,
            ts03_off: PACK_HEADER_LEN as u64,
            ts03_len: (MAX_BLOOM_BYTES + 1) as u32,
            ..hint_no_bloom.clone()
        };
        assert!(
            encode_schema(&FileSchemaMeta {
                pack_ids: vec![[0x11; 16]],
                pack_hints: vec![bad_ts03_len.clone()],
                ..meta.clone()
            })
            .is_err()
        );
        let bad_ts03_wire = build_raw_hint_schema(&bad_ts03_len, 0, &[], None);
        assert!(matches!(
            decode_schema_with_flags(&bad_ts03_wire, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS),
            Err(FormatError::BoundsExceeded { .. })
        ));

        let bad_dict_len = ExternalPackHint {
            file_len: (MAX_PACK_DICT_BYTES as u64) + 8192,
            dict_off: PACK_HEADER_LEN as u64,
            dict_len: (MAX_PACK_DICT_BYTES + 1025) as u32,
            ..hint_no_bloom.clone()
        };
        assert!(
            encode_schema(&FileSchemaMeta {
                pack_ids: vec![[0x11; 16]],
                pack_hints: vec![bad_dict_len.clone()],
                ..meta.clone()
            })
            .is_err()
        );
        let bad_dict_wire = build_raw_hint_schema(&bad_dict_len, 0, &[], None);
        assert!(matches!(
            decode_schema_with_flags(&bad_dict_wire, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // 8. ts03_off / dict_off outside PACK_HEADER_LEN..data_end rejected.
        let data_end = hint_no_bloom.file_len - u64::from(hint_no_bloom.toc_stored_len);
        for bad_hint in [
            ExternalPackHint {
                ts03_off: (PACK_HEADER_LEN as u64) - 1,
                ts03_len: 64,
                ..hint_no_bloom.clone()
            },
            ExternalPackHint {
                ts03_off: data_end - 32,
                ts03_len: 64,
                ..hint_no_bloom.clone()
            },
            ExternalPackHint {
                dict_off: (PACK_HEADER_LEN as u64) - 1,
                dict_len: 64,
                ..hint_no_bloom.clone()
            },
            ExternalPackHint {
                dict_off: data_end - 32,
                dict_len: 64,
                ..hint_no_bloom.clone()
            },
        ] {
            assert!(
                encode_schema(&FileSchemaMeta {
                    pack_ids: vec![[0x11; 16]],
                    pack_hints: vec![bad_hint.clone()],
                    ..meta.clone()
                })
                .is_err()
            );
            let bad_wire = build_raw_hint_schema(&bad_hint, 0, &[], None);
            assert!(matches!(
                decode_schema_with_flags(&bad_wire, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS),
                Err(FormatError::Corrupt { .. })
            ));
        }

        // 9. Truncated entry rejected.
        let valid_single_wire = build_raw_hint_schema(&hint_no_bloom, 0, &[], None);
        let truncated = &valid_single_wire[..valid_single_wire.len() - 1];
        assert!(matches!(
            decode_schema_with_flags(truncated, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn external_pack_hint_inline_toc_roundtrip_and_validation() {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("ts", PhysicalType::Int64, false),
            FormatField::new("body", PhysicalType::Utf8, true),
        ])
        .unwrap();
        let toc_len = PACK_POSTSCRIPT_LEN + 64;
        let inline_bytes = Bytes::from(vec![0xABu8; toc_len]);
        let hint_with_inline = ExternalPackHint {
            file_len: 50_000,
            toc_stored_len: toc_len as u32,
            chunk_count: 16,
            ts03_off: 0,
            ts03_len: 0,
            dict_off: 0,
            dict_len: 0,
            has_edges: false,
            compact_trigram_bloom: None,
            inline_toc: Some(inline_bytes.clone()),
        };
        let hint_without_inline = ExternalPackHint {
            inline_toc: None,
            ..hint_with_inline.clone()
        };

        let make_meta = |hint: ExternalPackHint| FileSchemaMeta {
            sort_cols: vec![0],
            pack_ids: vec![[0x11; 16]],
            schema: Arc::clone(&schema),
            locality_groups: vec![LocalityGroup::Core, LocalityGroup::ExternalPayload],
            shredded_maps: Vec::new(),
            embedded_pack: None,
            pack_paths: Vec::new(),
            arrow_schema_ipc: None,
            shredded_structs: Vec::new(),
            pack_hints: vec![hint],
        };

        // (a) Roundtrip with inline_toc: Some(...) and privacy-safe Debug output.
        let meta_inline = make_meta(hint_with_inline.clone());
        let encoded_inline = encode_schema(&meta_inline).unwrap();
        let decoded_inline =
            decode_schema_with_flags(&encoded_inline, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS)
                .unwrap();
        assert_eq!(decoded_inline, meta_inline);
        let dbg = format!("{hint_with_inline:?}");
        assert!(dbg.contains(&format!("inline_toc_bytes: Some({toc_len})")));
        assert!(!dbg.contains("171"));

        // (b) Wire size is unchanged (+0 bytes beyond fixed PACK_HINT_FIXED_LEN) when inline_toc: None.
        let base_meta = FileSchemaMeta {
            pack_hints: Vec::new(),
            ..make_meta(hint_without_inline.clone())
        };
        let base_len = encode_schema(&base_meta).unwrap().len();
        let encoded_no_inline = encode_schema(&make_meta(hint_without_inline.clone())).unwrap();
        assert_eq!(encoded_no_inline.len(), base_len + PACK_HINT_FIXED_LEN);
        assert_eq!(encoded_inline.len(), encoded_no_inline.len() + 4 + toc_len);

        // Helper to build raw single-hint wire bytes bypassing encode_schema validation.
        let base_bytes = encode_schema(&base_meta).unwrap();
        let build_raw_inline = |h: &ExternalPackHint,
                                hint_flags: u8,
                                raw_inline: Option<&[u8]>,
                                len_override: Option<u32>| {
            let mut buf = base_bytes.clone();
            buf.extend_from_slice(&h.file_len.to_le_bytes());
            buf.extend_from_slice(&h.toc_stored_len.to_le_bytes());
            buf.extend_from_slice(&h.chunk_count.to_le_bytes());
            buf.extend_from_slice(&h.ts03_off.to_le_bytes());
            buf.extend_from_slice(&h.ts03_len.to_le_bytes());
            buf.extend_from_slice(&h.dict_off.to_le_bytes());
            buf.extend_from_slice(&h.dict_len.to_le_bytes());
            buf.push(hint_flags);
            buf.extend_from_slice(&0u16.to_le_bytes()); // bloom_len = 0
            if let Some(bytes) = raw_inline {
                let len = len_override.unwrap_or(bytes.len() as u32);
                buf.extend_from_slice(&len.to_le_bytes());
                buf.extend_from_slice(bytes);
            } else if let Some(len) = len_override {
                buf.extend_from_slice(&len.to_le_bytes());
            }
            buf
        };

        // (c) Decode rejects inline_len > MAX_PACK_HINT_INLINE_TOC_BYTES with BoundsExceeded.
        let oversized = vec![0u8; MAX_PACK_HINT_INLINE_TOC_BYTES + 1];
        let wire_oversized = build_raw_inline(
            &hint_without_inline,
            PACK_HINT_FLAG_HAS_INLINE_TOC,
            Some(&oversized),
            None,
        );
        assert!(matches!(
            decode_schema_with_flags(&wire_oversized, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS),
            Err(FormatError::BoundsExceeded { .. })
        ));

        // (d) Decode rejects PACK_HINT_FLAG_HAS_INLINE_TOC with inline_len == 0 as Corrupt.
        let wire_empty = build_raw_inline(
            &hint_without_inline,
            PACK_HINT_FLAG_HAS_INLINE_TOC,
            None,
            Some(0),
        );
        assert!(matches!(
            decode_schema_with_flags(&wire_empty, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS),
            Err(FormatError::Corrupt { .. })
        ));

        // (e) Decode rejects inline_toc: Some(...) with ts03_len > 0, dict_len > 0, or inline_len != toc_stored_len as Corrupt.
        let bad_ts03 = ExternalPackHint {
            ts03_off: PACK_HEADER_LEN as u64,
            ts03_len: 64,
            ..hint_with_inline.clone()
        };
        let wire_ts03 = build_raw_inline(
            &bad_ts03,
            PACK_HINT_FLAG_HAS_INLINE_TOC,
            Some(&inline_bytes),
            None,
        );
        assert!(matches!(
            decode_schema_with_flags(&wire_ts03, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS),
            Err(FormatError::Corrupt { .. })
        ));

        let bad_dict = ExternalPackHint {
            dict_off: PACK_HEADER_LEN as u64,
            dict_len: 64,
            ..hint_with_inline.clone()
        };
        let wire_dict = build_raw_inline(
            &bad_dict,
            PACK_HINT_FLAG_HAS_INLINE_TOC,
            Some(&inline_bytes),
            None,
        );
        assert!(matches!(
            decode_schema_with_flags(&wire_dict, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS),
            Err(FormatError::Corrupt { .. })
        ));

        let bad_len_mismatch = ExternalPackHint {
            toc_stored_len: (toc_len + 16) as u32,
            ..hint_with_inline
        };
        let wire_mismatch = build_raw_inline(
            &bad_len_mismatch,
            PACK_HINT_FLAG_HAS_INLINE_TOC,
            Some(&inline_bytes),
            None,
        );
        assert!(matches!(
            decode_schema_with_flags(&wire_mismatch, FLAG_HAS_PACK_REFS | FLAG_HAS_PACK_HINTS),
            Err(FormatError::Corrupt { .. })
        ));
    }
}
