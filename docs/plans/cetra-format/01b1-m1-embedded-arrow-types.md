# Milestone 1b-1 Plan — Embedded `.ctpk`, Optional Wire Metadata, & Native Arrow Scalar / `FixedSizeList` / `Map` Types (`v1-draft`)

## Summary

This plan implements **Milestone 1b-1** of the Cetra format (`cetra-format`) roadmap (`docs/plans/cetra-format/00-design.md` § 6) directly on top of the completed post-Milestone-1a `crates/format` codebase (`afab762`). In 3 sequential phases (`1b.1`–`1b.3`), it adds self-contained single-file embedded `.ctpk` packs (and optional explicit relative pack-path tables + opaque Arrow IPC schema metadata), unifies and expands `PhysicalType` to all canonical Arrow `v1` scalar types (`Int8`–`UInt64`, `Float16`/`Float32`, `Decimal256`, `Date64`, `Time32`/`Time64`, `Timestamp { unit, tz }`, `Duration`, `FixedSizeBinary(N)`), `ZoneValue::U64`, `BlockEntry::ext_flags`, and `MAX_LOGICAL_COLUMNS`/`MAX_PHYSICAL_COLUMNS`, and adds `FixedSizeList` and unified `Map { key_type, value_type, value_nullable }` preserving the zero-copy `Map<Utf8, Utf8, nullable>` shredded-map fast path. Recursive `Struct`/`List<Struct<...>>` shredding, nested `ExternalPayload` + `CR01` / `field_paths`, and OTel `Events`/`Links` migration follow in **Milestone 1b-2** (`01b2-m1-struct-shredding-events.md`), drafted and reviewed against the real post-`1b.3` codebase.

## Prerequisites

- Milestone 1a (`cf/m1-cetra-format` at `afab762` + `00-design.md` updated with M1b-1/M1b-2 split and wire decisions) is complete and passing `just check-rust`, `just check-format-msrv`, `just check-workflows`, `just check-docs`, Miri, fuzz replay, and `big-server-vm` `cetra_bench`.
- Work in a dedicated git worktree branched from the completed Milestone 1a tip (never directly on `main`).

## Read First

- `docs/plans/cetra-format/00-design.md` (§ 2.2 Dual-Mode Wire Architecture, § 2.3 Wire `v1` Type/Encoding/Neutral Buffer Contract, § 3 `D-CF-4`/`D-CF-5`/`D-CF-9`, § 4 Zero-Regression Invariants & Gates, § 6 Milestone 1b-1)
- `AGENTS.md` (no compatibility shims, no `unwrap()`/`expect()` outside tests, `unsafe_code = "deny"` on `crates/format`, privacy-safe `Debug`/logs/errors)
- `crates/format/src/{format.rs, types.rs, column.rs, io.rs, gdpr.rs, fuzz_entry.rs}`
- `crates/format/src/payload/{mod.rs, pack.rs, search.rs}`
- `crates/format/src/codec/{mod.rs, numeric.rs, dict.rs, nested.rs, zonemap.rs}`
- `crates/format/src/writer/{mod.rs, rg_encode.rs, tail.rs, concat.rs}`
- `crates/format/src/reader/{meta.rs, mod.rs, plan.rs, eval.rs, materialize.rs, payload.rs, stream.rs, top_k.rs, verify.rs}`
- `crates/storage/src/format_io/convert.rs` and `crates/storage/src/engine/{cetra_source.rs, metadata_cache.rs, traces_source.rs}`

## What It Is, and What It Is Not

- **What works when Milestone 1b-1 is done:**
  - Single-file `.cetra` with an embedded `.ctpk` pack (`FLAG_EMBEDDED_PACK`, bounded-memory `SpillBuffer` streaming with zero `Seek`, strict non-overlap bounds, 0-GET small-file open via `TailCachedReader` + `SubRangeReader`, streaming `verify_full`, and embedded-pack GDPR rewrite) alongside Cetra's unchanged external `<uuid>.ctpk` mode and optional explicit relative pack-path table (`FLAG_HAS_PACK_PATHS`).
  - Complete canonical `v1` Arrow scalar & non-struct composite physical type matrix (`Null`, `Bool`, `Int8`/`16`/`32`/`64`, `UInt8`/`16`/`32`/`64`, `Float16`/`32`/`64`, `Decimal128`/`256`, `Date32`/`64`, `Time32`/`64`, `Timestamp { unit, tz }`, `Duration`, `Interval`, `Utf8`, `Binary`, `FixedSizeBinary(u32)`, `List`, `FixedSizeList`, `Map { key_type, value_type, value_nullable }`), `ZoneValue::U64`, `BlockEntry::ext_flags`, `MAX_LOGICAL_COLUMNS = 1_024` / `MAX_PHYSICAL_COLUMNS = 8_192`, and opaque Arrow IPC `Schema` bytes behind `FLAG_HAS_ARROW_SCHEMA` (`+0 B` on Cetra files).
- **What is out of scope (deferred to later milestones):**
  - `PhysicalType::Struct`, recursive `Struct` / `List<Struct<...>>` shredding, nested `ExternalPayload` + `CR01` / `ScanRequest::field_paths`, OTel `Events`/`Links` migration, docs/spec sync, and full M1 benchmark gates → **Milestone 1b-2**.
  - Public `arrow` feature (`RecordBatch` reader/writer), Sans-I/O `OpenMachine`/`ScanMachine`, async `object_store` / `wasm32` drivers, `v1` wire freeze, and crates.io publish → **Milestone 2**.
  - Standalone `cetra-format` CLI & `cetra format` subcommands → **Milestone 3**.
  - Python, DuckDB, DataFusion, TS/WASM bindings & `cetra.sh/format` → **Milestones 4–8**.

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D-CF-3** | `cetra-format` stays `Apache-2.0`, `publish = true`, MSRV `1.88`, zero workspace crate deps; `cetra-column` stays private `MIT`, `publish = false`. |
| **D-CF-4** | Embedded `.ctpk` via `FileSchemaMeta` `u64` `(offset, len)` + `FLAG_EMBEDDED_PACK` (`pack_ids[0]`, mutually exclusive with external packs, placed after RGs and before `CR01`/lazy/Hot Tail); non-`Seek` writers via bounded-memory `SpillBuffer`; optional explicit relative pack paths behind `FLAG_HAS_PACK_PATHS`. |
| **D-CF-5** | Canonical general-purpose `v1` wire types (no `Events`/`Links` tags), safe zero-copy `DecodedColumn` ↔ `cetra-column` adapters, and recursive `Struct` / `List<Struct<...>>` shredding with `CR01` top-level `row_id` indexing. |
| **D-CF-9** | Wire format stays `v1-draft` through M1b and freezes at the end of M2; no backward-compatibility shims with pre-M1b files. |
| **User A1** | Unify legacy shortcuts into canonical `v1` types: `Timestamp { unit, tz }`, `FixedSizeBinary(u32)` (keeping internal 8 B/16 B fast paths), and `Map { key_type, value_type, value_nullable }` (activating shredded-map fast path when `Utf8 → Utf8`). |
| **User A2** | `FLAG_HAS_ARROW_SCHEMA` stores opaque Arrow IPC `Schema` FlatBuffer bytes (`Vec<u8>`) in `FileSchemaMeta` (zero `flatbuffers` dep in `cetra-format` core, 100% lossless extension types & K-V metadata for M2). |
| **User A3** | Shred all `Struct` and `List<Struct<...>>` trees (`depth <= 8`) into physical child columns (`COL_FLAG_IS_VARLEN_CHILD` iff under a `List`); encode `Struct` nested inside `Map` or `FixedSizeList` inline inside the parent's nested block. |

## Versions

No new crates are added to the workspace `Cargo.lock`. One existing workspace dependency moves from `[dev-dependencies]` to non-WASM `[dependencies]` in `crates/format/Cargo.toml`:

| Crate | Exact Version (root `Cargo.toml` / `Cargo.lock`) | Where | Why |
|---|---|---|---|
| `tempfile` | `3.27.0` (`tempfile = "3.27.0"`, root `Cargo.toml:231`) | `crates/format/Cargo.toml` `[target.'cfg(not(target_arch = "wasm32"))'.dependencies]` (removed from `[dev-dependencies]`) | Bounded-memory disk spill in `SpillBuffer` when writing large embedded `.ctpk` packs to non-`Seek` sinks; gated out of `wasm32` for M2 read-only WASM builds. |

*(The Phase `1b.1` implementer verifies `cargo tree --locked -p cetra-format` and `just check-format-msrv` confirm `tempfile 3.27.0` compiles cleanly on Rust `1.88.0` and adds zero workspace crate dependencies.)*

## Phase Dependency Graph

```text
Phase 1b.1 (SubRangeReader, SpillBuffer, FLAG_EMBEDDED_PACK / PACK_PATHS / ARROW_SCHEMA, embedded .ctpk + GDPR)
   │
   ▼
Phase 1b.2 (Canonical Arrow scalar PhysicalTypes, ZoneValue::U64, BlockEntry::ext_flags, MAX_PHYSICAL_COLUMNS)
   │
   ▼
Phase 1b.3 (FixedSizeList & unified Map { key, value, value_nullable } with Map<Utf8, Utf8> fast path)
```

All 3 phases touch `crates/format/src/{format.rs, types.rs, column.rs, writer/*, reader/*}` sequentially and run one at a time in the milestone worktree.

---

## Phase 1b.1 — `SubRangeReader`, `SpillBuffer`, Wire Metadata Extensions, & Non-`Seek` Embedded `.ctpk`

**Goal:** Add `SubRangeReader`, `SpillBuffer`, `FileSchemaMeta` optional extensions (`FLAG_EMBEDDED_PACK`, `FLAG_HAS_PACK_PATHS`, `FLAG_HAS_ARROW_SCHEMA`), and full non-`Seek` embedded `.ctpk` write, read, verification, and GDPR rewrite support with `+0 B` overhead when disabled.

### Edit
- `crates/format/Cargo.toml`
- `crates/format/src/{lib.rs, io.rs, format.rs, gdpr.rs, fuzz_entry.rs}`
- Create: `crates/format/src/writer/spill.rs`
- `crates/format/src/writer/{mod.rs, rg_encode.rs, tests.rs}`
- `crates/format/src/reader/{meta.rs, mod.rs, plan.rs, verify.rs, tests.rs}`

*(Note: `crates/format/src/payload/pack.rs` already defines `ChunkPackBuilder::new_streaming(pack_id, options, out)` at line `443`, `chunk_count(&self) -> u32` at line `519`, and `pack_id(&self) -> [u8; 16]` at line `636`, and `PackWriteOptions` is `Copy`; no edits to `pack.rs` are required.)*

### Contracts

```rust
// crates/format/src/io.rs
/// Views a sub-range `[base .. base + len)` of an inner [`RangeReader`] as offset `0..len`.
pub struct SubRangeReader {
    inner: Arc<dyn RangeReader>,
    base: u64,
    len: u64,
}
impl SubRangeReader {
    /// Rejects `base + len` overflow or `base + len > inner.file_len()` with `FormatError::Corrupt`.
    pub fn new(inner: Arc<dyn RangeReader>, base: u64, len: u64) -> Result<Self, FormatError>;
}
// Implements `fmt::Debug` (printing `base` and `len` only) and `RangeReader`:
// - `file_len()` -> `self.len`
// - `read_range(r)` -> validates `r.start <= r.end && r.end <= self.len`, delegates `self.inner.read_range(base + r.start .. base + r.end)`
// - `read_ranges(rs)` -> translates all ranges in a single batch call to `self.inner.read_ranges(&translated)`
// - `is_remote()` -> `self.inner.is_remote()`
// - `supports_parallel_local_reads()` -> `self.inner.supports_parallel_local_reads()`
```

```rust
// crates/format/src/format.rs
pub const FLAG_EMBEDDED_PACK: u16 = 0x0040;
pub const FLAG_HAS_PACK_PATHS: u16 = 0x0080;
pub const FLAG_HAS_ARROW_SCHEMA: u16 = 0x0100;
// All three are DYNAMIC_FILE_FLAGS (and in KNOWN_FILE_FLAGS); NEVER in STATIC_FILE_FLAGS.

/// Maximum opaque Arrow IPC Schema metadata size (4 MiB).
pub const MAX_ARROW_SCHEMA_BYTES: usize = 4 * 1024 * 1024;
/// Maximum UTF-8 byte length of a single relative pack path in `FileSchemaMeta`.
pub const MAX_PACK_PATH_BYTES: usize = 4_096;

#[derive(Clone, PartialEq, Eq)]
pub struct FileSchemaMeta {
    pub sort_cols: Vec<u16>,
    pub pack_ids: Vec<[u8; 16]>,
    pub schema: Arc<FormatSchema>,
    pub locality_groups: Vec<LocalityGroup>,
    pub shredded_maps: Vec<ShreddedMapDir>,
    /// Present iff `FLAG_EMBEDDED_PACK` is set: `(embedded_pack_offset, embedded_pack_len)`.
    pub embedded_pack: Option<(u64, u64)>,
    /// Present iff `FLAG_HAS_PACK_PATHS` is set: relative paths parallel to `pack_ids`.
    pub pack_paths: Vec<String>,
    /// Present iff `FLAG_HAS_ARROW_SCHEMA` is set: opaque Arrow IPC Schema FlatBuffer bytes.
    pub arrow_schema_ipc: Option<Vec<u8>>,
}
// FileSchemaMeta::Debug prints `has_embedded_pack`, `pack_paths_len`, and `arrow_schema_ipc_len`
// (NEVER raw bytes or path strings).

/// Validates a relative pack path: non-empty, `<= MAX_PACK_PATH_BYTES`, no NUL (`\0`), no `\`,
/// no leading `/`, no Windows drive prefix (`X:` where `X` is ASCII alphabetic), and no empty,
/// `.`, or `..` `/` segment (also catching trailing `/` and `//`). Returns `FormatError::Corrupt`
/// (or `BoundsExceeded` on length) on violation.
pub fn validate_relative_pack_path(path: &str) -> Result<(), FormatError>;

/// Encodes `FileSchemaMeta` (appending optional trailing sections strictly in order; `+0 B` when absent):
/// 1. `embedded_pack` (16 B: `offset: u64 LE`, `len: u64 LE`) when `Some`
/// 2. `pack_paths` (`pack_ids.len()` × `[path_len: u16 LE + UTF-8 bytes]`) when `!is_empty()`
/// 3. `arrow_schema_ipc` (`ipc_len: u32 LE + bytes`) when `Some`
///
/// Enforces on BOTH encode and decode:
/// - `embedded_pack.is_some()` and `!pack_paths.is_empty()` are mutually exclusive (`SchemaMismatch` on encode / `Corrupt` on decode)
/// - `embedded_pack.is_some()` requires `pack_ids.len() == 1` (`SchemaMismatch` on encode / `Corrupt` on decode)
/// - `!pack_paths.is_empty()` requires `pack_paths.len() == pack_ids.len()` and every path valid via `validate_relative_pack_path`
/// - `arrow_schema_ipc` must be non-empty (`len >= 1`: `SchemaMismatch` on encode / `Corrupt` on decode if flag set with `len == 0`) and `<= MAX_ARROW_SCHEMA_BYTES` (`BoundsExceeded`)
pub fn encode_schema(meta: &FileSchemaMeta) -> Result<Vec<u8>, FormatError>;

/// Decodes `FileSchemaMeta` using `file_flags` (`Postscript::flags`) to parse optional trailing sections.
/// Rejects `(file_flags & FLAG_EMBEDDED_PACK) != 0 && (file_flags & FLAG_HAS_PACK_PATHS) != 0`,
/// `(file_flags & FLAG_HAS_PACK_PATHS) != 0 && pack_ids.is_empty()`, pre-checks
/// `cur.require_bytes(pack_ids.len().checked_mul(3)?, ...)` before `Vec::with_capacity(pack_ids.len())`
/// for `pack_paths`, and rejects trailing bytes after EOF.
pub fn decode_schema_with_flags(bytes: &[u8], file_flags: u16) -> Result<FileSchemaMeta, FormatError>;

/// Convenience wrapper for zero-flag schemas / tests: `decode_schema_with_flags(bytes, 0)`.
pub fn decode_schema(bytes: &[u8]) -> Result<FileSchemaMeta, FormatError>;
```

```rust
// crates/format/src/writer/spill.rs
pub const DEFAULT_EMBEDDED_PACK_SPILL_BYTES: usize = 32 * 1024 * 1024;

/// Bounded-memory staging buffer implementing `std::io::Write`.
/// Buffers in RAM up to `spill_threshold_bytes`, then spills transparently to an anonymous
/// `tempfile::tempfile()` (`#[cfg(not(target_arch = "wasm32"))]`; RAM-only on `wasm32`)
/// without requiring `Seek` on the final output sink.
pub(crate) struct SpillBuffer { /* Memory(Vec<u8>) | File { file: std::fs::File, len: u64 } */ }
impl SpillBuffer {
    pub(crate) fn new(spill_threshold_bytes: usize) -> Self;
    pub(crate) fn len(&self) -> u64;
    pub(crate) fn is_spilled(&self) -> bool;
    /// Streams all staged bytes into `out` via a 64 KiB copy buffer (rewinding temp file to 0
    /// before streaming; never reloads a spilled file into RAM).
    pub(crate) fn copy_into<W: std::io::Write>(&mut self, out: &mut W) -> Result<u64, FormatError>;
}

// crates/format/src/writer/mod.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddedPackOptions {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackMode {
    /// Local `L0P2` frames inside each RG (default for `WriteProfile::L0Fast`).
    LocalL0,
    /// External sibling `.ctpk` pack passed via `new` / `new_with_owned_pack` (default for `WriteProfile::L1Compact`).
    External,
    /// Self-contained `.ctpk` embedded after Data RGs and before `CR01`/lazy indexes/Hot Tail (`WriteProfile::L1Compact` only).
    Embedded(EmbeddedPackOptions),
}

// New fields on `WriteOptions` (defaults in `WriteOptions::new(profile)`):
//   pub pack_mode: PackMode,               // L0Fast -> LocalL0, L1Compact -> External
//   pub pack_paths: Vec<String>,           // default Vec::new()
//   pub arrow_schema_ipc: Option<Vec<u8>>, // default None
// Update `WriteOptions::Debug` (log `pack_mode`, `pack_paths_len`, `arrow_schema_ipc_len` — never contents!)
// and `WriteOptions::PartialEq`.
// New field on `WriteStats`:
//   pub embedded_pack_bytes: u64,          // 0 unless an embedded `.ctpk` was emitted

// Replace `PackBuilderTarget::as_mut()` (cannot return `&mut ChunkPackBuilder<PW>` when Embedded holds `SpillBuffer`!)
// with forwarding methods dispatching across all 4 variants:
enum PackBuilderTarget<'a, PW: Write> {
    Borrowed(&'a mut ChunkPackBuilder<PW>),
    Owned(Box<ChunkPackBuilder<PW>>),
    Embedded(Box<ChunkPackBuilder<SpillBuffer>>),
    /// Used by GDPR embedded-pack rewrite (`write_batch_with_prechunked_refs`), where the rewritten
    /// embedded `.ctpk` is finalized before Pass B and streamed verbatim in `finish_into_inner`.
    PrebuiltEmbedded { pack_id: [u8; 16], spill: SpillBuffer },
}
// Forwarding methods on `PackBuilderTarget<'a, PW>` (returning `FormatError::SchemaMismatch` if
// chunk-interning methods are called on `PrebuiltEmbedded`):
//   enable_boundary_tracking, append_blob, append_raw_bypass_with_edge, intern_chunk,
//   lookup_prefix, insert_prefix, mark_boundary_chunks, pack_id, chunk_count
// Plus `pub(crate) fn set_prebuilt_embedded_pack(&mut self, pack_id: [u8; 16], spill: SpillBuffer) -> Result<(), FormatError>` on `CetraWriter`.
```

### Steps
1. Move `tempfile.workspace = true` in `crates/format/Cargo.toml` from `[dev-dependencies]` to `[target.'cfg(not(target_arch = "wasm32"))'.dependencies]`.
2. Implement `SubRangeReader` in `crates/format/src/io.rs` and re-export it in `crates/format/src/lib.rs`.
3. Update `crates/format/src/format.rs` with `FLAG_EMBEDDED_PACK`, `FLAG_HAS_PACK_PATHS`, `FLAG_HAS_ARROW_SCHEMA`, `MAX_ARROW_SCHEMA_BYTES`, `MAX_PACK_PATH_BYTES`, `validate_relative_pack_path`, `FileSchemaMeta` fields + privacy-safe `Debug`, `encode_schema`, and `decode_schema_with_flags` / `decode_schema`. Update `crates/format/src/fuzz_entry.rs:1543` (`FileSchemaMeta` struct literal) and `fuzz_entry.rs:45` (keeping `let _ = decode_schema(data);` so `seed-15-lowlevel-schema` stays covered, and adding `if data.len() >= 2 { let flags = u16::from_le_bytes([data[0], data[1]]) & KNOWN_FILE_FLAGS; let _ = decode_schema_with_flags(&data[2..], flags); }`), and re-export all new public items (`SubRangeReader`, `FLAG_EMBEDDED_PACK`, `FLAG_HAS_PACK_PATHS`, `FLAG_HAS_ARROW_SCHEMA`, `MAX_ARROW_SCHEMA_BYTES`, `MAX_PACK_PATH_BYTES`, `validate_relative_pack_path`, `DEFAULT_EMBEDDED_PACK_SPILL_BYTES`, `EmbeddedPackOptions`, `PackMode`) from `writer/mod.rs` and `crates/format/src/lib.rs` (satisfying `unreachable_pub = "warn"`).
4. Implement `crates/format/src/writer/spill.rs` (`SpillBuffer`) and update `crates/format/src/writer/{mod.rs, rg_encode.rs}`:
   - Add `EmbeddedPackOptions`, `PackMode`, `WriteOptions::{pack_mode, pack_paths, arrow_schema_ipc}`, and `WriteStats::embedded_pack_bytes`; re-export `DEFAULT_EMBEDDED_PACK_SPILL_BYTES` from `writer/mod.rs`.
   - Replace `PackBuilderTarget::as_mut()` calls (`writer/mod.rs:694-696`, `writer/rg_encode.rs:1692, 1740`) with `PackBuilderTarget` forwarding methods. Implement `CetraWriter::set_prebuilt_embedded_pack(&mut self, pack_id: [u8; 16], spill: SpillBuffer)`: requires `self.total_rows == 0 && self.rg_buf_rows == 0`, `WriteProfile::L1Compact`, empty `options.pack_paths`, `spill.len() >= (PACK_HEADER_LEN + PACK_POSTSCRIPT_LEN) as u64` (`FormatError::Corrupt`), and `self.pack_builder` being `None` or an unused `Embedded` (`chunk_count() == 0`), replacing it with `Some(PackBuilderTarget::PrebuiltEmbedded { pack_id, spill })`. In `CetraWriter::write_batch_with_prechunked_refs` (`writer/mod.rs:1764`), reject `matches!(self.pack_builder, Some(PackBuilderTarget::Embedded(_)))` with `FormatError::SchemaMismatch` (preventing an unused `Embedded` builder from silently wiping `pack_ids` on `finish_into_inner`).
   - In `CetraWriter::new_inner` (running **all** new validations and `ChunkPackBuilder::new_streaming` **before** `out.write_all(&header.encode())?` at `writer/mod.rs:716` so rejected configs write 0 bytes to `out`):
     - Reject `WriteProfile::L0Fast` with `PackMode::Embedded(_)` (`FormatError::SchemaMismatch`).
     - Reject `PackMode::LocalL0` with `pack_builder.is_some()` (`FormatError::SchemaMismatch`).
     - Reject `PackMode::Embedded(_)` with `pack_builder.is_some()` or `!options.pack_paths.is_empty()` (`FormatError::SchemaMismatch`).
     - Validate all `options.pack_paths` via `validate_relative_pack_path` and reject empty or `> MAX_ARROW_SCHEMA_BYTES` `options.arrow_schema_ipc`.
     - When `PackMode::Embedded(emb)` is set: resolve `pack_id = options.pack_id.unwrap_or_else(generate_embedded_pack_id)` (non-zero 16-byte ID via `blake3` over atomic counter + `#[cfg(not(miri))]` `std::process::id()` + `#[cfg(not(miri))]` `std::time::SystemTime::now()`, with `if id == [0u8; 16] { id[0] = 1; }` — Miri strict-provenance & isolation safe, zero new RNG deps), construct `let mut pb = ChunkPackBuilder::new_streaming(pack_id, emb.pack_options, SpillBuffer::new(emb.spill_threshold_bytes))?; pb.enable_boundary_tracking();`, store `Some(PackBuilderTarget::Embedded(Box::new(pb)))`, and leave `uses_external_pack = false` until a chunk is actually interned (or `PrebuiltEmbedded` is set).
   - In `finish_into_inner`: after flushing the final RG and **before** `encode_schema` / `assemble_hot_tail_and_lazy`:
     - Match `self.pack_builder.take()`:
       - `Some(PackBuilderTarget::Embedded(pb))`: if `pb.chunk_count() > 0`, capture `let pack_id = pb.pack_id();` before calling `let (mut spill, _pack_stats) = pb.finish_into_inner()?;`, record `let off = self.cur_data_offset;`, stream `let len = spill.copy_into(&mut self.out)?;`, advance `self.cur_data_offset = self.cur_data_offset.checked_add(len).ok_or(FormatError::BoundsExceeded { .. })?;`, set `embedded_pack = Some((off, len))`, `pack_ids = vec![pack_id]`, `uses_external_pack = true`, `embedded_pack_bytes = len`, and set `FLAG_HAS_PACK_REFS | FLAG_EMBEDDED_PACK` in `Postscript::flags`; if `pb.chunk_count() == 0`, drop `pb`, emit `embedded_pack = None`, `pack_ids = vec![]`, `uses_external_pack = false`, and neither flag.
       - `Some(PackBuilderTarget::PrebuiltEmbedded { pack_id, mut spill })`: record `let off = self.cur_data_offset;`, stream `let len = spill.copy_into(&mut self.out)?;`, advance `self.cur_data_offset = self.cur_data_offset.checked_add(len).ok_or(FormatError::BoundsExceeded { .. })?;`, set `embedded_pack = Some((off, len))`, `pack_ids = vec![pack_id]`, `uses_external_pack = true`, `embedded_pack_bytes = len`, and set `FLAG_HAS_PACK_REFS | FLAG_EMBEDDED_PACK`.
       - `Some(PackBuilderTarget::Owned(pb))` / `Some(PackBuilderTarget::Borrowed(_))` / `None`: preserve existing behavior — capture `owned_pack = Some(*pb)` from this single `self.pack_builder.take()` and replace the second `self.pack_builder.take()` at `writer/mod.rs:2179` so `Owned` is never lost!
     - If `!pack_ids.is_empty() && !self.options.pack_paths.is_empty()`: enforce `pack_paths.len() == pack_ids.len()` (`SchemaMismatch` if mismatch) and set `FLAG_HAS_PACK_PATHS`; if `pack_ids.is_empty()`, clear `pack_paths` so `FLAG_HAS_PACK_PATHS` is not set.
     - If `self.options.arrow_schema_ipc.is_some()`: set `FLAG_HAS_ARROW_SCHEMA`.
5. Update `CetraFileMeta` (`reader/meta.rs`):
   - Call `decode_schema_with_flags(schema_slice, ps.flags)?`.
   - Account for `pack_paths` and `arrow_schema_ipc` heap bytes in `CetraFileMeta::memory_bytes` (`meta.rs:320`).
   - Add `pub fn embedded_pack(&self) -> Option<(u64, u64)>` and `pub fn has_embedded_pack(&self) -> bool`.
   - Validate `FLAG_HAS_PACK_PATHS` requires `(ps.flags & FLAG_HAS_PACK_REFS) != 0`, and validate `FLAG_EMBEDDED_PACK` invariants: mutual exclusion with `FLAG_HAS_PACK_PATHS`, `(ps.flags & FLAG_HAS_PACK_REFS) != 0`, `(ps.flags & FLAG_L1_COMPACT) != 0` (matching `CetraWriter` & GDPR `set_prebuilt_embedded_pack`), `schema_meta.pack_ids.len() == 1`, `len >= (PACK_HEADER_LEN + PACK_POSTSCRIPT_LEN) as u64`, no `u64` overflow, and `[off .. off + len)` lies strictly within `[max_rg_end .. min_lazy_off.min(hot_tail_start))`. Compute `max_rg_end` safely using `checked_add` over: `rg.core_offset + u64::from(rg.core_len)` when `rg.core_len > 0`, `rg.wide_offset + u64::from(rg.wide_len)` when `rg.wide_len > 0`, and `rg.l0_payload_offset + u64::from(rg.l0_payload_len)` **only when `rg.l0_payload_len > 0`**, floored at `FILE_HEADER_LEN as u64`.
6. Update `CetraReader` (`reader/meta.rs`, `reader/mod.rs`, `reader/plan.rs`, `reader/verify.rs`):
   - Add `pub(super) fn has_pack_source(&self) -> bool { self.packs.is_some() || self.meta.has_embedded_pack() }` and replace every `self.packs.is_some()` / `self.packs.is_none()` check across `reader/{mod.rs, plan.rs}` (`should_prefetch_packs` `mod.rs:642`, `rg_pruned_by_external_packs` `mod.rs:668`, `needs_pack_short_circuit` `plan.rs:583`).
   - Guard BOTH `cached_toc` fallback lookups (`reader/mod.rs:770–772` in `rg_pruned_by_external_packs` and `reader/plan.rs:685–687` in `prune_row_group_mbs`) with `if !self.meta.has_embedded_pack()` so an external `PackResolver` with a cached TOC for the same UUID can never shadow an embedded pack.
   - In `resolve_pack` (`meta.rs:1360`): check `self.meta.embedded_pack()` **before** `self.packs` (so an external `PackResolver` never shadows an embedded pack); if `Some((off, len))`, return `Err(FormatError::MissingPack { pack_id })` whenever `pack_id != self.meta.schema_meta.pack_ids[0]` (never falling through to `self.packs`, keeping embedded and external packs strictly mutually exclusive!), else open `ChunkPackReader::open(Arc::new(SubRangeReader::new(Arc::clone(&self.reader), off, len)?))?`, verify `opened.pack_id() == pack_id` (returning `FormatError::Corrupt` on mismatch, matching `gdpr.rs:206`), and cache in `self.caches`.
   - In `CetraReader::verify_full` (`reader/mod.rs:962`): when `self.meta.embedded_pack()` is `Some((off, len))`, open streaming `ChunkPackReader` over `SubRangeReader`, call `pack_reader.verify_full(self.meta.schema_meta.pack_ids[0])?`, and validate every `PayloadRefRow::Chunks` ref has either `pidx == L0_LOCAL_PACK_IDX` with `rg.l0_payload_len > 0` (matching `reader/verify.rs:113–118`) or `pidx == 0 && (chunk_id as usize) < pack_reader.toc().chunks.len()`.
   - In `CetraReader::verify_full_with_pack` (`reader/verify.rs:66`): when `self.meta.has_embedded_pack()`, reject `pack.is_some()` (`FormatError::SchemaMismatch`), call `self.verify_full()?`, and return `Ok(())` without falling through to lines 79/121.
7. Update `crates/format/src/gdpr.rs`:
   - `derive_write_options_from_meta` (`gdpr.rs:1369–1416`): preserve `opts.arrow_schema_ipc = meta.schema_meta.arrow_schema_ipc.clone()` so GDPR rewrites and `repack_l1_cetra_preserving_packs` retain `FLAG_HAS_ARROW_SCHEMA`.
   - In BOTH `gdpr_rewrite_single_file_streaming` (`gdpr.rs:542–556`) and `gdpr_rewrite_day` (`gdpr.rs:1147–1154`), unconditionally normalize `write_opts.pack_mode = match write_opts.profile { WriteProfile::L0Fast => PackMode::LocalL0, WriteProfile::L1Compact => PackMode::External }` and `write_opts.pack_paths.clear()` for **all** inputs (both embedded and external!) so caller-supplied `PackMode::Embedded(_)` or stale `pack_paths` can never corrupt an external-pack rewrite.
   - `gdpr_rewrite_single_file_streaming`: clone `Arc::clone(&old_cetra)` before `CetraReader::open` (`gdpr.rs:191`); when `meta.embedded_pack()` is `Some((off, len))`, reject `old_pack.is_some()` or `pack_out.is_some()` (`FormatError::SchemaMismatch`), open old embedded pack via `SubRangeReader` and verify `opened.pack_id() == meta.schema_meta.pack_ids[0]`, run Pass A live-chunk/boundary scan, stream surviving frames into `ChunkPackBuilder::new_streaming(new_pack_id, pack_opts, SpillBuffer::new(DEFAULT_EMBEDDED_PACK_SPILL_BYTES))?` (with `enable_boundary_tracking()`), finalize it to `(spill, pack_stats)` when live chunks remain, attach `(new_pack_id, spill)` via `writer.set_prebuilt_embedded_pack(...)` when live chunks remain (or omit pack if 0 live chunks), run Pass B `write_batch_with_prechunked_refs`, populate `SingleFileGdprStats { pack_stats: Some(pack_stats), new_pack_id: Some(new_pack_id), .. }`, and return `(cetra_out, None, stats)`.
   - `gdpr_rewrite_day`: fully isolate every embedded-pack input file (`meta.embedded_pack() == Some((off, len))`) from the shared external pack maps:
     - **Step 1 (`gdpr.rs:806–810, 863–884`):** Skip the external `pack_readers` map lookup and open the embedded pack via `SubRangeReader` (verifying `opened.pack_id() == meta.schema_meta.pack_ids[0]`) stored per file on `ScannedFilePlan` alongside its own isolated `(embedded_live_chunks, embedded_boundary_utf8_chunks)` bitmaps. While scanning surviving refs, validate `pidx == 0` and mark ONLY the file's own embedded bitmaps (never touching shared `live_chunks` / `boundary_utf8_chunks`!).
     - **Step 3 (`gdpr.rs:1132–1262`):** Force `touches_rewritten_pack = false` for embedded-pack files (so an external pack with a colliding UUID never triggers a rewrite/remap), compute `has_legacy_embedded_dict = (old_pack.postscript().flags & PACK_FLAG_HAS_DICT) != 0` and `live_count` vs `total_chunks`, and rewrite whenever `plan.has_erased || touches_rewritten_pack || has_legacy_embedded_dict || live_count < total_chunks` (matching external-pack orphan-chunk reclamation at `gdpr.rs:924`). When rewriting an embedded-pack file, bypass shared `pack_remap`/`fully_dead_packs`/`pack_id_to_new_idx` and skip `writer.set_pack_ids(new_pack_ids)`:
       - If `live_count == 0`: omit `set_prebuilt_embedded_pack` and record all dropped frames / purged chunks / purged bytes in `GdprRewriteStats`.
       - Else if `live_count < total_chunks || has_legacy_embedded_dict`: rewrite surviving frames into a fresh `SpillBuffer` under `new_pack_id = derive_gdpr_pack_id(old_pack_id)`, attach via `set_prebuilt_embedded_pack`, remap `(0, old_cid)` via the file's own `embedded_chunk_remap` in Pass B, increment `stats.packs_rewritten += 1`, and update `GdprRewriteStats`.
       - Else (`plan.has_erased && live_count == total_chunks && !has_legacy_embedded_dict`): stream `[off .. off + len)` verbatim into `SpillBuffer` in bounded 1 MiB chunks keeping the same `pack_id`, attach via `set_prebuilt_embedded_pack`, and keep `(0, old_cid)` unchanged in Pass B.
       - Never add an embedded pack's ID to `new_packs` or `retired_pack_ids`.
   - `repack_l1_cetra_preserving_packs` (`gdpr.rs:718`): clone `Arc::clone(&reader)` before `CetraReader::open` (`gdpr.rs:723`); when input has `meta.embedded_pack() == Some((off, len))`, stream `[off .. off + len)` verbatim into `SpillBuffer` in bounded 1 MiB chunks, force `write_opts.pack_mode = PackMode::External` and `write_opts.pack_paths.clear()`, and attach via `set_prebuilt_embedded_pack` (preserving embedded pack self-containment and `arrow_schema_ipc`); when `!meta.has_embedded_pack()`, copy `write_opts.pack_paths = meta.schema_meta.pack_paths.clone()` to preserve `FLAG_HAS_PACK_PATHS`.

### Tests
- `io::tests::sub_range_reader_bounds_and_batch_translation`.
- `writer::spill::tests::spill_buffer_transitions_from_memory_to_tempfile_and_copies_exact_bytes` (gated `#[cfg(not(miri))]` for Miri isolation: threshold = 64 B, write 4 KiB, verify `is_spilled() == true` and byte-exact `copy_into`).
- `format::tests::schema_meta_optional_sections_roundtrip_and_zero_byte_overhead_when_absent` (also tests `validate_relative_pack_path` rejecting `/abs`, `../escape`, `a\b`, `C:foo`, NUL, empty; rejects `FLAG_EMBEDDED_PACK | FLAG_HAS_PACK_PATHS`; rejects `FLAG_HAS_ARROW_SCHEMA` with len 0).
- `writer::tests::embedded_pack_streams_to_non_seekable_writer_with_zero_extra_gets_on_small_file_and_verify_full` (verifies `TailCachedReader` + `SimulatedS3Reader` 1-GET cold open + 0 extra GETs for small embedded file, 1 lazy GET for large embedded file, `ILIKE` search, `verify_full`, `verify_full_with_pack(None, ...)`, and 0-chunk empty embedded pack omission).
- `reader::tests::embedded_pack_rejects_overlap_and_mutual_exclusion_with_pack_paths`.
- `gdpr::tests::embedded_pack_single_file_and_day_rewrite_purges_erased_bytes_self_contained`.

### Done When
- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --all-features --test cetra_bench -- -D warnings`
- `cargo nextest run -p cetra-format`
- `just check-format-boundary`
- `just check-format-msrv`

### Commit
`feat(format): add SubRangeReader, SpillBuffer, optional schema metadata, and non-Seek embedded .ctpk support`

---

## Phase 1b.2 — Canonical Arrow Scalar Physical Types, `ZoneValue::U64`, `BlockEntry::ext_flags`, & `MAX_PHYSICAL_COLUMNS`

**Goal:** Unify `Timestamp { unit, tz }` and `FixedSizeBinary(u32)` and add all remaining Arrow scalar physical types (`Int8/16/32`, `UInt8/16/32/64`, `Float16/32`, `Decimal256`, `Date64`, `Time32/64`, `Duration`), `ZoneValue::U64`, `BlockEntry::ext_flags`, and `MAX_LOGICAL_COLUMNS`/`MAX_PHYSICAL_COLUMNS` across `cetra-format` and `cetra-storage`.

### Edit
- `crates/format/src/{lib.rs, format.rs, types.rs, column.rs, gdpr.rs, fuzz_entry.rs}`
- `crates/format/src/payload/{mod.rs, search.rs}`
- `crates/format/src/codec/{mod.rs, numeric.rs, dict.rs, nested.rs, zonemap.rs}`
- `crates/format/src/writer/{mod.rs, rg_encode.rs, concat.rs, tests.rs}`
- `crates/format/src/reader/{meta.rs, mod.rs, plan.rs, eval.rs, stream.rs, top_k.rs, verify.rs, tests.rs}`
- `crates/format/tests/cetra_bench/{queries.rs, schema.rs}`
- `fuzz/corpus/cetra_file/*`
- `crates/storage/src/format_io/convert.rs`
- `crates/storage/src/engine/{cetra_source.rs, metadata_cache.rs}`
- `crates/storage/tests/it/crash.rs`

### Contracts

```rust
// crates/format/src/types.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TimeUnit {
    Second = 0,
    Millisecond = 1,
    Microsecond = 2,
    Nanosecond = 3,
}

pub const MAX_DECIMAL128_PRECISION: u8 = 38;
pub const MAX_DECIMAL256_PRECISION: u8 = 76;
pub const MAX_FIXED_BINARY_WIDTH: u32 = 65_536;
pub const MAX_TZ_BYTES: usize = 256;

// Canonical v1 PhysicalType wire tags (temporary Events=254, Links=255 deleted in Milestone 1b-2):
//   0  => Null
//   1  => Bool
//   2  => Int8
//   3  => Int16
//   4  => Int32
//   5  => Int64
//   6  => UInt8
//   7  => UInt16
//   8  => UInt32
//   9  => UInt64
//   10 => Float16
//   11 => Float32
//   12 => Float64
//   13 => Decimal128 { precision: u8, scale: i8 }            (wire: tag + u8 + i8)
//   14 => Decimal256 { precision: u8, scale: i8 }            (wire: tag + u8 + i8)
//   15 => Date32                                             (i32 days since epoch)
//   16 => Date64                                             (i64 ms since epoch)
//   17 => Time32(TimeUnit)                                   (wire: tag + unit u8; Second|Millisecond only)
//   18 => Time64(TimeUnit)                                   (wire: tag + unit u8; Microsecond|Nanosecond only)
//   19 => Timestamp { unit: TimeUnit, tz: Option<String> }   (wire: tag + unit u8 + tz_len u16 [0 => None] + tz UTF-8)
//   20 => Duration(TimeUnit)                                 (wire: tag + unit u8)
//   21 => Interval
//   22 => Utf8
//   23 => Binary
//   24 => FixedSizeBinary(u32)                               (wire: tag + width u32 LE; 1..=65_536)
//   25 => List(Box<PhysicalType>)                            (wire: tag + inner)
//   26 => MapUtf8 (unified to Map{..} in Phase 1b.3)
//   27 => (reserved for FixedSizeList in Phase 1b.3)
//   28 => (reserved for Struct in Milestone 1b-2)
//   254 => Events (temporary; removed in Milestone 1b-2)
//   255 => Links  (temporary; removed in Milestone 1b-2)

impl PhysicalType {
    pub fn timestamp_utc() -> Self {
        Self::Timestamp { unit: TimeUnit::Nanosecond, tz: Some("UTC".to_owned()) }
    }
    pub fn timestamp_naive_ns() -> Self {
        Self::Timestamp { unit: TimeUnit::Nanosecond, tz: None }
    }
    pub const fn fixed_bytes8() -> Self { Self::FixedSizeBinary(8) }
    pub const fn fixed_bytes16() -> Self { Self::FixedSizeBinary(16) }
}

// New ScalarValue variants (replacing `TimestampNs`, `FixedBytes8`, `FixedBytes16`):
//   Int8(i8), Int16(i16), Int32(i32), Int64(i64),
//   UInt8(u8), UInt16(u16), UInt32(u32), UInt64(u64),
//   Float16(u16), Float32(f32), Float64(f64),
//   Decimal128 { value: i128, precision: u8, scale: i8 },
//   Decimal256 { value: [u8; 32], precision: u8, scale: i8 },
//   Date32(i32), Date64(i64),
//   Time32 { value: i32, unit: TimeUnit },
//   Time64 { value: i64, unit: TimeUnit },
//   Timestamp { value: i64, unit: TimeUnit, tz: Option<String> },
//   Duration { value: i64, unit: TimeUnit },
//   FixedSizeBinary(Vec<u8>) // validated 1 <= len <= MAX_FIXED_BINARY_WIDTH; Debug logs `len` ONLY!
// Privacy-safe Debug: `Decimal256` logs precision/scale only (never value bytes); `FixedSizeBinary` logs len only!
// Exact new `DecodedFlat` variants in `crates/format/src/column.rs` (replacing `TimestampNs`, `FixedBytes8`, `FixedBytes16`):
//   Int8(Vec<i8>), Int16(Vec<i16>), Int32(Vec<i32>), Int64(Vec<i64>),
//   UInt8(Vec<u8>), UInt16(Vec<u16>), UInt32(Vec<u32>), UInt64(Vec<u64>),
//   Float16(Vec<u16>), Float32(Vec<f32>), Float64(Vec<f64>),
//   Decimal128 { values: Vec<i128>, precision: u8, scale: i8 },
//   Decimal256 { values: Vec<[u8; 32]>, precision: u8, scale: i8 },
//   Date32(Vec<i32>), Date64(Vec<i64>),
//   Time32 { values: Vec<i32>, unit: TimeUnit },
//   Time64 { values: Vec<i64>, unit: TimeUnit },
//   Timestamp { values: Vec<i64>, unit: TimeUnit, tz: Option<String> },
//   Duration { values: Vec<i64>, unit: TimeUnit },
//   FixedSizeBinary(FixedBinaryBuffer), // FixedBinaryBuffer { width: u32, bytes: Vec<u8> }, width in 1..=MAX_FIXED_BINARY_WIDTH
//
// `f16_to_f32(bits: u16) -> f32` MUST preserve sign bit on zero (`f16_to_f32(0x8000) == -0.0_f32` so
// `TopKKey::F64::total_cmp` distinguishes `-0.0 < +0.0` cleanly).
// `f16_total_cmp(a: u16, b: u16) -> std::cmp::Ordering`:
//   Uses the exact SQL total-order semantics of `reader/eval.rs:2623` (`f64_total_cmp`):
//   all NaNs equal each other and sort strictly greater than `+inf`; `-0.0 == +0.0` (canonicalize
//   zero to `+0.0` before comparing via `f32::total_cmp` on `f16_to_f32(a)` / `f16_to_f32(b)`).
//   Shared by `types.rs`, `zonemap.rs`, and `eval.rs` (`top_k.rs` widens `Float16` via `f64::from(f16_to_f32(v))`
//   into `TopKKey::F64` with `f64::total_cmp`, preserving `-0.0 < +0.0` matching `Float64` at `top_k.rs:104`).
```

```rust
// crates/format/src/format.rs
pub const MAX_LOGICAL_COLUMNS: usize = 1_024;
pub const MAX_PHYSICAL_COLUMNS: usize = 8_192;
// Delete `MAX_COLUMNS` from `format.rs` and `lib.rs` (no compatibility alias per AGENTS.md); update all 4 internal
// sites (`format.rs`, `lib.rs`, `writer/mod.rs`, `writer/rg_encode.rs:1163`): logical schema/sort/field count checks
// use `MAX_LOGICAL_COLUMNS`, while physical `col_dir` / `num_phys_cols` checks use `MAX_PHYSICAL_COLUMNS`.

// BlockEntry (fixed 64 bytes):
//   byte 29: `pub ext_flags: u8` (`KNOWN_BLOCK_EXT_FLAGS: u8 = 0`, validated `(ext_flags & !KNOWN_BLOCK_EXT_FLAGS) == 0`)
//   bytes 30..32: `pub reserved: [u8; 2]` (must be `[0, 0]`)
```

```rust
// crates/format/src/codec/dict.rs — DT01 wire format (DICT_HEADER_LEN stays 20 bytes!):
// Remove `#[repr(u8)]` AND explicit `= 0..=3` discriminants (avoids E0732); keep wire tags 0..=3 byte-identical!
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DictValueKind {
    Utf8,          // wire_tag() == 0
    Binary,        // wire_tag() == 1
    Fixed8,        // wire_tag() == 2
    Fixed16,       // wire_tag() == 3
    FixedN(u32),   // wire_tag() == 4 (width in 1..=MAX_FIXED_BINARY_WIDTH, width != 8 && width != 16)
}
impl DictValueKind {
    pub const fn wire_tag(self) -> u8 {
        match self {
            Self::Utf8 => 0,
            Self::Binary => 1,
            Self::Fixed8 => 2,
            Self::Fixed16 => 3,
            Self::FixedN(_) => 4,
        }
    }
}
// Remove `DictValueKind::from_u8` and update `dict.rs:338, 2225, 2570` from `as u8` to `.wire_tag()` (and `dict.rs:316`
// writes the 4-byte LE `width` prefix before `v.bytes()` for `FixedN`, even when `entry_count == 0`).
// In `FileDict::decode` (`dict.rs:360`): validate `let kind_tag = bytes[9]; if kind_tag > 4 { return Err(FormatError::Corrupt { reason: "unknown dictionary value kind" }); }`
// BEFORE decompressing `raw_body`, then match `kind_tag` AFTER decompressing `raw_body`:
//   - For `kind_tag == 4` (`FixedN`): parse `width = u32::from_le_bytes(raw_body[0..4])`, validate `raw_body.len() >= 4`,
//     `1 <= width <= MAX_FIXED_BINARY_WIDTH`, `width != 8 && width != 16`, and
//     `raw_body.len() - 4 == entry_count.checked_mul(width as usize)`.
```

```rust
// Exact `ZoneValue` <-> `PhysicalType` mapping (`codec/zonemap.rs` & `reader/eval.rs`):
//   Int8 | Int16 | Int32 | Int64 | Date64 | Time32(_) | Time64(_) | Duration(_) <-> ZoneValue::I64(i64)
//   Timestamp { .. }                                                             <-> ZoneValue::TimestampNs(i64) | ZoneValue::I64(i64)
//   Date32                                                                       <-> ZoneValue::Date(i32)
//   UInt8 | UInt16 | UInt32 | UInt64                                             <-> ZoneValue::U64(u64)
//   Float16 | Float32 | Float64                                                  <-> ZoneValue::F64(f64) (widen via f16_to_f32(v) as f64 / v as f64)
//   Decimal128 { .. }                                                            <-> ZoneValue::Decimal128(i128)
//   Decimal256 { .. } | Interval                                                 ->  MIN_MAX_VALID = 0; zone_map_may_match returns true (cannot prune), zone_map_always_matches returns false, and eval.rs evaluates non-null preds to false
//   Utf8 | Binary | FixedSizeBinary(_)                                           <-> ZoneValue::Bytes(Vec<u8>)
```

```rust
// crates/format/src/codec/numeric.rs — exact wire contract for new scalar types:
// | Type                  | Plain bytes/val | ForBitpack base + pack + max_bw      | DeltaBitpack                                      | Inline Const (`BlockEntry`) |
// |-----------------------|-----------------|--------------------------------------|---------------------------------------------------|-----------------------------|
// | Int8                  | 1 B             | 1 B i8 + pack_u32 (bw <= 8)          | delta_encode_i64 + i8::try_from on decode         | 1 B LE (`min_inline[0..1]`) |
// | Int16                 | 2 B LE          | 2 B i16 LE + pack_u32 (bw <= 16)     | delta_encode_i64 + i16::try_from on decode        | 2 B LE                      |
// | Int32 / Date32/Time32 | 4 B LE          | 4 B i32 LE + pack_u32 (bw <= 32)     | delta_encode_i64 + i32::try_from on decode        | 4 B LE                      |
// | Int64 / Date64/Time64 / Timestamp / Duration | 8 B LE | 8 B i64 LE + pack_u64 (bw <= 64) | delta_encode_i64 (unchanged)               | 8 B LE                      |
// | UInt8                 | 1 B             | 1 B u8 + pack_u32 (bw <= 8)          | delta_encode_i64 + u8::try_from on decode         | 1 B LE                      |
// | UInt16                | 2 B LE          | 2 B u16 LE + pack_u32 (bw <= 16)     | delta_encode_i64 + u16::try_from on decode        | 2 B LE                      |
// | UInt32                | 4 B LE          | 4 B u32 LE + pack_u32 (bw <= 32)     | delta_encode_i64 + u32::try_from on decode        | 4 B LE                      |
// | UInt64                | 8 B LE          | 8 B u64 LE + pack_u64 (bw <= 64)     | bit-cast u64 as i64 via wrapping_sub/wrapping_add | 8 B LE                      |
// | Float16               | 2 B LE (u16)    | N/A (Rle / Plain / Const)            | N/A                                               | 2 B LE (exact bits in min, canonical +0.0 in max; NaN clears MIN_MAX_VALID & sets HAS_NAN) |
// | Float32               | 4 B LE (f32)    | N/A (Rle / Plain / Const)            | N/A                                               | 4 B LE (same NaN/-0.0 rule as Float64) |
// | Decimal256            | 32 B LE         | N/A (Rle / Plain ONLY)               | N/A                                               | FORBIDDEN (reject Const as Corrupt on decode) |
// | FixedSizeBinary(N)    | N B packed      | N/A (Dict / Rle / Plain; Const N<=16)| N/A                                               | N <= 16: N B inline; N > 16: FORBIDDEN (reject Const as Corrupt on decode) |
```

### Steps
1. Add `TimeUnit`, `MAX_DECIMAL128_PRECISION`, `MAX_DECIMAL256_PRECISION`, `MAX_FIXED_BINARY_WIDTH`, `MAX_TZ_BYTES`, `f16_is_nan`/`f16_canonical_zero`/`f16_to_f32`/`f16_total_cmp`, and all canonical `PhysicalType` / `ScalarValue` variants in `crates/format/src/types.rs` (validating `Time32` ∈ `{Second, Millisecond}`, `Time64` ∈ `{Microsecond, Nanosecond}`, `Decimal256` precision `1..=76` & `-p <= s <= p`, `FixedSizeBinary(w)` `1..=65_536`, `Timestamp` `tz` non-empty & `<= MAX_TZ_BYTES`; explicitly update wildcard arms in `ScalarValue::validate` at `types.rs:363`, `ScalarValue::semantic_eq` at `types.rs:395` [including `Float16`/`Float32` NaN/`-0.0`], and `ScalarValue::heap_bytes` at `types.rs:445` [including `FixedSizeBinary(b)` & `Timestamp { tz, .. }`]). Re-export `TimeUnit`, `MAX_LOGICAL_COLUMNS`, `MAX_PHYSICAL_COLUMNS`, `MAX_DECIMAL128_PRECISION`, `MAX_DECIMAL256_PRECISION`, `MAX_FIXED_BINARY_WIDTH`, and `MAX_TZ_BYTES` from `crates/format/src/lib.rs`.
2. Update `DecodedFlat`, `DecodedFlatColumn`, `DecodedColumn`, and `DecodedBatch` in `crates/format/src/column.rs` with all new scalar variants and unified `FixedSizeBinary(FixedBinaryBuffer)` (replacing `FixedBytes8`/`FixedBytes16`; import `crate::types::MAX_FIXED_BINARY_WIDTH` instead of duplicating the private constant at `column.rs:14`; guard `FixedBinaryBuffer::len()` at `column.rs:948` with `if self.width == 0 { return 0; }` so `DecodedFlatColumn::empty(&PhysicalType::FixedSizeBinary(0))` never panics with divide-by-zero; explicitly update the wildcard-armed `DecodedFlatColumn::semantic_eq` at `column.rs:3262–3349` for all new scalar variants, including `Float16` via `f16_total_cmp(a, b) == Ordering::Equal` and `Float32` NaN/`-0.0` semantics):
   - Replace infallible `DecodedFlatColumn::all_nulls` (`column.rs:2401`) with `DecodedFlatColumn::try_all_nulls(dt: &PhysicalType, len: usize) -> Result<Self, FormatError>` and replace infallible `DecodedColumn::nulls` (`column.rs:4065`) with `DecodedColumn::try_all_nulls(dt: &PhysicalType, len: usize) -> Result<Self, FormatError>` (validating `len.checked_mul(width)` and logical materialized bytes `<= MAX_BATCH_DECODED_BYTES`, returning `FormatError::BoundsExceeded` on overflow/OOM — avoiding `unwrap()`/`expect()` under `-D warnings` and preventing silent wrapping on wide `FixedSizeBinary(w)`!).
   - In `DecodedColumn::materialize` (`column.rs:4149`) AND `DecodedRleColumn::materialize` (`column.rs:3927`): add a `MAX_BATCH_DECODED_BYTES` logical-byte pre-check for `Const` and `Rle` columns (covering `FixedSizeBinary(w)` → `len * w`, `Decimal256` → `len * 32`, etc., returning `FormatError::BoundsExceeded` on overflow or `> MAX_BATCH_DECODED_BYTES`), and in `DecodedColumn::materialize` fast-path `if value.is_null() { return DecodedFlatColumn::try_all_nulls(&value.data_type(), *len); }`.
   - Add a `MAX_BATCH_DECODED_BYTES` pre-check in `DecodedFlatColumn::concat` (`column.rs:3390`), and add an all-identical-`Const` O(1) fast path + `MAX_BATCH_DECODED_BYTES` pre-check in `DecodedBatch::concat` (`column.rs:5031–5049`, matching `writer/concat.rs::concat_column_refs` so `CetraReader::scan_top_k` at `top_k.rs:1570` cannot OOM on wide `ConstNull` + `Flat` batches!).
3. Update `crates/format/src/format.rs`: replace `MAX_COLUMNS` with `MAX_LOGICAL_COLUMNS`/`MAX_PHYSICAL_COLUMNS` (deleting `MAX_COLUMNS` from `format.rs` and `lib.rs`), `BlockEntry::ext_flags` + `reserved: [u8; 2]` + `.field("ext_flags", &self.ext_flags)` in `BlockEntry::Debug` (`format.rs:1470–1486`, also update `crates/format/src/payload/mod.rs:5086`, `format.rs:4827`, and hardcoded raw wire tags in `format.rs:4002–4003` [`12u8` → `25u8`, `8u8` → `22u8`] and `format.rs:5111` [`2` → `5`]), and `encode_data_type`/`decode_data_type`.
4. Update `codec/{numeric.rs, dict.rs, zonemap.rs, mod.rs, nested.rs}`:
   - `numeric.rs` & `codec/mod.rs`: implement exact wire table above across `encode`, `decode`, `decode_selected`, `decode_take`, and the wildcard-armed `validate_inner_take_body` (`numeric.rs:2161–2308`, adding all new scalar types across `Plain` / `ForBitpack` / `DeltaBitpack` so empty/all-null sparse selections never fail as `Corrupt`); update `is_monotonic_sample_32` (`numeric.rs:841`) so `UInt64` compares unsigned (never cast to `i64`); update the wildcard RLE helpers `try_encode_rle` (`numeric.rs:936–951`, enforcing `n.checked_mul(row_bytes) <= MAX_BLOCK_RAW_BYTES` symmetrically with `decode_rle_block` so every emitted RLE block is decodable!), `has_runs_sample_64` (`numeric.rs:1160–1197`), and `compute_flat_runs` (`numeric.rs:1214–1248`) for ALL new scalar types (using exact bit equality `v[a] == v[b]` for `Float16(u16)`, `v[a].to_bits() == v[b].to_bits()` for `Float32`, and `v.get(a) == v.get(b)` with 8/16-byte fast paths for `FixedSizeBinary`); in `decode_rle_block` (`numeric.rs:3070`), `decode_rle_block_selected` (`codec/mod.rs:1003`), `decode_rle_block_take` (`numeric.rs:2782`), `decode_narrow_column_take` (`numeric.rs:2847`), and before allocating in `decode_inner_body_take` (`numeric.rs:2556`), compute per-row byte width (`32` for `Decimal256`, `w as usize` for `FixedSizeBinary(w)`, `16` otherwise) and enforce `count.checked_mul(row_bytes) <= MAX_BLOCK_RAW_BYTES` (`FormatError::BoundsExceeded`) to block wide-scalar OOM bombs on `Rle` / selected-`Rle` / duplicate-index `take`.
   - `dict.rs`: implement `DictValueKind::FixedN(u32)` with `wire_tag() == 4`, remove `from_u8`, switch `dict.rs:338, 2225, 2570` to `.wire_tag()`, write the 4-byte LE `width` prefix at `dict.rs:316` (even when `entry_count == 0`), validate `kind_tag <= 4` before decompression + parse `width` from `raw_body[0..4]` after decompression in `FileDict::decode`, and update `DictValueKind::from_data_type` (`FixedSizeBinary(8) => Some(Fixed8)`, `FixedSizeBinary(16) => Some(Fixed16)`, `FixedSizeBinary(w) if (1..=MAX_FIXED_BINARY_WIDTH).contains(&w) => Some(FixedN(w))`, out-of-range `=> None`), `compute_dict_max_entry_len` (`dict.rs:444`), `build_flat_from_slices` (`dict.rs:665`, checking `slices.len().checked_mul(w as usize)` before allocating), `dict_logical_materialized_bytes` (`dict.rs:1130`), and `materialize_from_dict` (`dict.rs:1937`) to use `v.width()` for `DecodedFlat::FixedSizeBinary(v)` so wide `FixedSizeBinary` dictionaries preserve the `MAX_BLOCK_RAW_BYTES` bound.
   - `nested.rs`: update `validate_list_child_header` (`nested.rs:3323–3398`) BOTH to add all new scalar types to the valid `(child_enc, inner)` allowlist (`Plain | ForBitpack | DeltaBitpack | Rle` for `Int8/16/32/64`, `UInt8/16/32/64`, `Date32/64`, `Time32/64`, `Timestamp { .. }`, `Duration(_)`; `Plain | Rle` for `Float16`, `Float32`, `Decimal256`, `FixedSizeBinary(_)`) AND to reject `Encoding::Const` on `Decimal256` and `FixedSizeBinary(w)` with `w > 16`; update `nested.rs:4883–4890` (`FixedBytes8 | FixedBytes16` → `FixedSizeBinary(_)`) for L1 inline child dicts.
   - `zonemap.rs`: add `ZoneValue::U64(u64)` and implement the exact `ZoneValue` mapping table above, unsigned integer zone maps, `Float16`/`Float32` NaN & `-0.0` rules, `FixedSizeBinary(N > 16)` 16 B prefix + `carry_increment_16`, `Decimal256` `MIN_MAX_VALID = 0`. Expand `BLOCK_FLAG_HAS_NAN` checks at `zonemap.rs:767, 1111` to `Float16 | Float32 | Float64`, and in `zone_map_always_matches` (`zonemap.rs:1177`) restrict `eval_exact_bytes_always_matches` to `FixedSizeBinary(w)` with `w <= 16` (for `w > 16`, return `true` only for `IsNotNull`, else `false`).
5. Update `writer/{mod,rg_encode,concat}.rs` and `reader/{meta,mod,plan,eval,stream,top_k,verify}.rs`:
   - `writer/{mod,rg_encode}.rs`: replace `MAX_COLUMNS` (`rg_encode.rs:1163` → `MAX_PHYSICAL_COLUMNS`; logical limits → `MAX_LOGICAL_COLUMNS`), update `rg_encode.rs:2520–2550` both L1Compact and L0Fast adaptive LZ4/Zstd heuristics for new fixed-width `Plain` scalar types, and update `scalar_bloom_hash`/`insert_flat_bloom_range`/`flat_row_bloom_hash` at `rg_encode.rs:2766–2968` for `FixedSizeBinary(N)`, `Timestamp`, and new integer/temporal types.
   - `writer/concat.rs` & `reader/mod.rs:3771–3779` (untrusted wide-scalar OOM guard):
     - In `scalar_byte_len` (`concat.rs:18`), return the fixed slot width for `ScalarValue::Null(PhysicalType::FixedSizeBinary(w))` (`*w as usize`) and `ScalarValue::Null(PhysicalType::Decimal256 { .. })` (`32`), preventing `coalesce_take_batches` and `max_row_group_bytes` from underestimating wide fixed-width nulls.
     - Enforce a `MAX_BATCH_DECODED_BYTES` pre-check before materializing/concatenating in `concat_column_refs` (`concat.rs:1056–1062`) and `concat_flat_columns` (`concat.rs:1066`, returning `FormatError::BoundsExceeded`).
     - In `read_non_payload_rg_batch` (`reader/mod.rs:3771–3779`), replace eager per-MB `col.materialize()?` + `concat_flat_columns` with `concat_column_refs` so all-`Const` RGs stay O(1) and mixed `ConstNull` + `Flat` wide columns respect `MAX_BATCH_DECODED_BYTES`.
   - `reader/plan.rs:1163`: expand `BLOCK_FLAG_HAS_NAN` check to `Float16 | Float32 | Float64`; `resolve_time_column` accepts `PhysicalType::Timestamp { unit: TimeUnit::Nanosecond, .. }`; in `candidate_rg_range` (`plan.rs:388–410`), restrict `ZoneValue::TimestampNs(v)` bound tightening to `matches!(dt, PhysicalType::Timestamp { .. })`.
   - `reader/eval.rs`: update `is_always_false_pred` (`eval.rs:2655`) for `ZoneValue::U64`; update `is_supported_id_lookup_type` and `id_lookup_zone_pred` (`eval.rs:2673–2718`) for `FixedSizeBinary(_)`, `Timestamp { .. }`, `Int8/16/32/64`, `UInt8/16/32/64`, `Date32/64`, `Time32/64`, `Duration`; update ALL wildcard arms in `eval_scalar_pred` (`eval.rs:3140–3185`, including `Int8/16/32`, `UInt8/16/32/64`, `Float16/32`, `Date64`, `Time32/64`, `Timestamp`, `Duration`, `FixedSizeBinary`) alongside `eval_flat_pred` (`eval.rs:2902–3020`): when evaluating `ZoneValue::I64`/`U64` against narrow integer columns (`Int8/16/32`, `UInt8/16/32`) or `ZoneValue::F64` against `Float16`/`Float32` (`eval.rs:2938, 3159`), widen column values to `i64`/`u64`/`f64` (`f64::from(f16_to_f32(v))` / `f64::from(v)` with `f64_total_cmp`) and never narrow the literal so out-of-range / unrepresentable literals evaluate soundly matching `zonemap.rs`!
   - `reader/top_k.rs`: support all signed/unsigned integers, `Float16`/`Float32`/`Float64`, `Date32`/`Date64`, `Time32`/`Time64`, `Timestamp`, `Duration` via `TopKKey::{I64, U64, F64}`; in `block_top_k_bounds` (`top_k.rs:182–198`) for `Float16`, `Float32`, AND `Float64`, widen `lo_raw == 0.0` to `-0.0` AND canonicalize `hi = if hi_raw == 0.0 { 0.0 } else { hi_raw }` so a crafted `-0.0` `max_inline` cannot prune `+0.0` in `DESC`.
   - Update `reader/verify.rs`, `payload/search.rs`, `gdpr.rs`, `tests/cetra_bench/*`, and `fuzz_entry.rs` (including expanding `exercise_direct_mini_block_decoders` at `fuzz_entry.rs:105–123` to cover the new scalar types `Int8`–`UInt64`, `Float16`, `Float32`, `Decimal256`, `Date64`, `Time32`, `Time64`, `Duration`, `FixedSizeBinary(32)`) from `TimestampNs`/`FixedBytes8`/`FixedBytes16` to `Timestamp`/`FixedSizeBinary`, and regenerate `fuzz/corpus/cetra_file/*` (`cargo test -p cetra-format fuzz_entry::tests::write_seed_corpus -- --ignored`).
6. Update `crates/storage/src/{format_io/convert.rs, engine/cetra_source.rs, engine/metadata_cache.rs}` and `crates/storage/tests/it/crash.rs`:
   - Make private `convert::from_format_type` (`convert.rs:56`) and `convert::from_format_scalar` (`convert.rs:180`) fallible (`Result<..., FormatError>` returning `FormatError::SchemaMismatch` for Arrow types `cetra-column` does not represent, e.g. `Int8`, `Float16`, `FixedSizeBinary(20)`, non-`Nanosecond` `Timestamp`, or `Timestamp` with `tz: Some(other)` where `other != "UTC"`; `from_format_schema`/`from_format_batch` already return `Result<..., FormatError>`).
   - Update `cetra_source.rs:2208–2209` (`FixedBytes8 | FixedBytes16` → `FixedSizeBinary(_)`) and expand `cetra_source.rs:2297` `BLOCK_FLAG_HAS_NAN` check to `Float16 | Float32 | Float64`.
   - Keep `DataType::FixedBytes8`/`16` ↔ `PhysicalType::FixedSizeBinary(8)`/`(16)` and `DataType::TimestampNs { utc }` ↔ `PhysicalType::Timestamp { unit: Nanosecond, tz: utc.then(|| "UTC".to_owned()) }` 100% zero-copy.

### Tests
- `types::tests::all_canonical_arrow_scalar_types_validate_and_float16_nan_semantic_eq`.
- `format::tests::block_entry_rejects_unknown_ext_flags_and_nonzero_reserved`.
- `codec::tests::roundtrip_all_arrow_scalar_types_l0_and_l1` (all signed/unsigned ints including `u64::MAX`, `i8::MIN`, `Float16` NaN/`-0.0`/`±inf`, `Float32`, `Decimal256`, `Date64`, `Time32`/`64`, `Timestamp` all 4 units with/without `tz`, `Duration`, `FixedSizeBinary(1)`, `(8)`, `(16)`, `(32)` with `Dict`).
- `codec::numeric::tests::wide_fixed_size_binary_rle_and_duplicate_take_rejects_oom_above_max_block_raw_bytes` (verifies `FormatError::BoundsExceeded` on high-repetition `Rle` / duplicate-index `take` of `FixedSizeBinary(65_536)` AND on `gdpr_rewrite_day` / `read_non_payload_rg_batch` / `take_rows` / `scan_top_k` over a crafted `ConstNull` + `Flat` or 1-run `Rle` `FixedSizeBinary(65_536)` file without OOM).
- `codec::zonemap::tests::unsigned_u64_and_float16_float32_and_fixed_binary_gt16_zone_maps` (explicitly tests `u64::MAX > i64::MAX`, `Float16`/`Float32` NaN 3VL, and `zone_map_always_matches == false` for `Eq` on `FixedSizeBinary(32)`).
- `reader::top_k::tests::top_k_unsigned_u64_above_i64_max_and_float16_float32_neg_zero`.
- `storage::format_io::convert::tests::zero_copy_from_format_batch_preserves_buffer_pointers`.

### Done When
- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --all-features --test cetra_bench -- -D warnings`
- `cargo nextest run -p cetra-format`
- `cargo nextest run -p cetra-storage --lib -- format_io:: engine:: golden_tests::`
- `just check-format-msrv`

### Commit
`feat(format,storage): add canonical Arrow scalar PhysicalTypes, ZoneValue::U64, and BlockEntry::ext_flags`

---

## Phase 1b.3 — `FixedSizeList(T, N)` & Unified `Map { key_type, value_type, value_nullable }`

**Goal:** Add dense `FixedSizeList(T, N)` (e.g. `Float32` embeddings without widening) and unify `PhysicalType::MapUtf8` into general `PhysicalType::Map { key_type, value_type, value_nullable }` while preserving the zero-copy `MapUtf8Buffer` / shredded-map fast path for `Map<Utf8, Utf8, nullable = true>`.

### Edit
- `crates/format/src/{lib.rs, format.rs, types.rs, column.rs, fuzz_entry.rs}`
- `crates/format/src/codec/{mod.rs, numeric.rs, nested.rs, zonemap.rs}`
- `crates/format/src/writer/{mod.rs, rg_encode.rs, concat.rs, tests.rs}`
- `crates/format/src/reader/{meta.rs, mod.rs, plan.rs, eval.rs, materialize.rs, payload.rs, stream.rs, top_k.rs, tests.rs}`
- `crates/format/tests/cetra_bench/schema.rs`
- `fuzz/corpus/cetra_file/*`
- `crates/storage/src/format_io/convert.rs`
- `crates/storage/src/engine/{cetra_source.rs, traces_source.rs}`

### Contracts

```rust
// crates/format/src/types.rs
pub const MAX_FIXED_LIST_LEN: u32 = 65_536;

// In PhysicalType:
//   26 => Map { key_type: Box<PhysicalType>, value_type: Box<PhysicalType>, value_nullable: bool }
//         Wire: tag 26 + key_type + value_type + value_nullable u8 (strictly 0 | 1, else Corrupt)
//         Validation: max_depth == 0 -> BoundsExceeded/InvalidBatch; recurse max_depth - 1 into BOTH key_type & value_type
//   27 => FixedSizeList { item_type: Box<PhysicalType>, len: u32 }
//         Wire: tag 27 + len u32 LE + item_type
//         Validation: len in 1..=MAX_FIXED_LIST_LEN (0 or > MAX -> Corrupt/BoundsExceeded); max_depth == 0 -> error; recurse max_depth - 1
impl PhysicalType {
    pub fn map_utf8() -> Self {
        Self::Map {
            key_type: Box::new(Self::Utf8),
            value_type: Box::new(Self::Utf8),
            value_nullable: true,
        }
    }
    pub fn is_map_utf8(&self) -> bool {
        matches!(
            self,
            Self::Map { key_type, value_type, value_nullable: true }
                if matches!(key_type.as_ref(), Self::Utf8)
                    && matches!(value_type.as_ref(), Self::Utf8)
        )
    }
}

// Unified ScalarValue replacements (replacing ScalarValue::MapUtf8; privacy-safe Debug logs lengths/types only!):
//   FixedSizeList { item_type: PhysicalType, len: u32, values: Vec<ScalarValue> }  // values.len() == len as usize
//   Map { key_type: PhysicalType, value_type: PhysicalType, value_nullable: bool, entries: Vec<(ScalarValue, ScalarValue)> }
//   // Invariants enforced by `ScalarValue::validate`:
//   //   - every key `k`: `!k.is_null() && k.data_type() == *key_type`
//   //   - every value `v`: `(value_nullable || !v.is_null()) && v.data_type() == *value_type`
//   //   (null map values are represented canonically as `ScalarValue::Null(value_type.clone())`, consistent with `List`/`FixedSizeList`/`Struct`!)

// Canonical DecodedFlat rule for Map<Utf8, Utf8, value_nullable = true>:
// - `DecodedFlat::MapUtf8(Box<MapUtf8Buffer>)` is the SINGLE canonical representation when `dt.is_map_utf8()`.
// - `DecodedFlatColumn::try_new` REJECTS `DecodedFlat::Map { key_type: Utf8, value_type: Utf8, value_nullable: true, .. }`
//   with `FormatError::InvalidBatch { reason: "use DecodedFlat::MapUtf8 for Map<Utf8, Utf8, nullable>" }`
//   (eliminating dual code paths across shred_map, concat, semantic_eq, and convert.rs!).
// - `DecodedFlat::FixedSizeList { item_type: PhysicalType, len: u32, values: Box<DecodedColumn> }`
//   Invariant: `len in 1..=MAX_FIXED_LIST_LEN`, `values.data_type() == item_type`, `values.len() == row_count * (len as usize)` (checked_mul).
//   O(1) `DecodedFlatColumn::try_all_nulls` rule (`column.rs:2401`): validate `row_count.checked_mul(*list_len as usize)`
//   (recursively for nested `FixedSizeList`) and logical bytes `<= MAX_BATCH_DECODED_BYTES` (returning `FormatError::BoundsExceeded`
//   on overflow/OOM), then construct `values: Box::new(DecodedColumn::Const { value: ScalarValue::Null((**item_type).clone()), len: child_len })`
//   (O(1) memory, never saturating or allocating `row_count * list_len` flat buffers!).
//   `flat_from_scalar_slice` (`column.rs:4536`) pushes `list_len` `ScalarValue::Null(item_type)` slots for each null parent row.
// - `DecodedFlat::Map { key_type: PhysicalType, value_type: PhysicalType, value_nullable: bool, offsets: Vec<u32>, keys: Box<DecodedColumn>, values: Box<DecodedColumn> }`
//   Invariant: monotonic `offsets`, `offsets[0] == 0`, `keys.len() == values.len() == *offsets.last()`, `!keys.has_nulls()`, `!values.has_nulls()` if `!value_nullable`.

// Exact wire formats & untrusted decode exclusivity in `crates/format/src/codec/nested.rs`:
// 0. Canonical wire-encoding exclusivity (enforced across `decode_nested_column`, `decode_nested_column_selected`,
//    `decode_child_column`, `validate_list_child_header`, and `codec/numeric.rs:1807, 1966, 2897, 3298`):
//    - For `PhysicalType::Map { .. }`: `Encoding::ShreddedMap | Encoding::Plain` is valid IFF `dt.is_map_utf8()` (else `Corrupt`);
//      `Encoding::MapEncoded` is valid IFF `!dt.is_map_utf8()` (else `Corrupt` — never constructs `DecodedFlat::Map` for `Map<Utf8, Utf8, true>`!).
//    - For `PhysicalType::FixedSizeList { .. }`: `Encoding::Const` is FORBIDDEN (`Corrupt`) everywhere including `validate_list_child_header`.
// 1. `Encoding::FixedSizeListEncoded = 15`:
//    - Rejects `Encoding::Const` AND `BLOCK_FLAG_CONST_EMPTY_COLLECTION` as `Corrupt` (`len >= 1`).
//    - `raw_body`: `write_optional_nulls(flat.nulls())` (when `BLOCK_FLAG_HAS_NULLS`), followed by ONE
//      `ListEncoded`-style child envelope (`encode_child_column_payload` — exact 28-byte+ header:
//      `encoding: u8, block_flags: u8, child_len: u32 LE, child_null_count: u32 LE, min_inline_len: u8, min_inline: [u8;16], has_dict: u8, [dict...], body_len: u32 LE, body`).
//    - On encode: validate `let child_len = u32::try_from(values.len()).map_err(|_| FormatError::BoundsExceeded { .. })?;` and reject `values.len() > MAX_BLOCK_RAW_BYTES` symmetrically with decode.
//    - On decode: validate `child_len == row_count.checked_mul(len)` and `<= MAX_BLOCK_RAW_BYTES`; NULL parent rows hold `len` placeholder/null slots in `values`.
//    - Update `logical_const_null_bytes` / `logical_const_value_bytes` (`codec/nested.rs:3547–3592`) so `FixedSizeList`
//      recursively debits `logical_const_null_bytes(item_type, len.checked_mul(*list_len as usize)?)` (blocking forged ConstNull OOM bombs).
//    - Outer `preferred_codec = Codec::None` if child `has_subchunked == true`.
// 2. `Encoding::MapEncoded = 16`:
//    - Supports `Encoding::Const` + `BLOCK_FLAG_CONST_EMPTY_COLLECTION` (0 B) when all rows in mini-block are non-null empty maps (also update `flat_all_equal_scalar` at `codec/numeric.rs:339` for `DecodedFlat::Map` when `keys.is_empty()`).
//    - `raw_body`: `write_optional_nulls(flat.nulls())`, `len_bw: u8`, `pack_u32(&counts, len_bw)` (`sum(counts) == entry_count`),
//      followed by TWO sequential `ListEncoded`-style child envelopes (`keys` child envelope, then `values` child envelope;
//      when `entry_count == 0`, BOTH envelopes are still emitted with `child_len = 0, body_len = 0`, matching `ListEncoded`!).
//    - Split `parse_list_child_header` (`codec/nested.rs:3496`) into `parse_list_child_header_prefix` returning
//      `(ParsedListChildHeader, &[u8])` so `MapEncoded` (and Milestone 1b-2 inline `StructEncoded`) parses sequential child
//      envelopes and checks `remaining.is_empty()` only after the final child!
//    - On encode & decode: enforce `!keys.has_nulls()`, and `!values.has_nulls()` when `!value_nullable`.
//    - Outer `preferred_codec = Codec::None` if either child `has_subchunked == true`.
```

### Steps
1. Replace `PhysicalType::MapUtf8` with `PhysicalType::Map { key_type, value_type, value_nullable }` (`map_utf8()` / `is_map_utf8()`), add `PhysicalType::FixedSizeList { item_type, len }` and `MAX_FIXED_LIST_LEN` (re-export from `crates/format/src/lib.rs`), replace `ScalarValue::MapUtf8` with `ScalarValue::Map`, and add `ScalarValue::FixedSizeList` in `types.rs` and `format.rs` (tags `26`/`27`, `Encoding::{FixedSizeListEncoded = 15, MapEncoded = 16}`).
2. Add `DecodedFlat::FixedSizeList` and `DecodedFlat::Map` across `column.rs` (`try_new`, `len`, `empty`, `try_all_nulls`, `slice`, `take`, `get_scalar`, `semantic_eq`, `validate_utf8`, `concat`, `memory_bytes`, `validate_with_depth`, `dedup_flat_column_bytes`, `flat_from_scalar_slice`, `DecodedColumn::materialize`, privacy-safe `Debug`):
   - Emit `DecodedFlat::MapUtf8` canonically whenever `dt.is_map_utf8()` across `empty`, `try_all_nulls`, `flat_from_scalar_slice`, and `DecodedColumn::materialize` (on `Const { value: ScalarValue::Map { .. } }`), and reject `DecodedFlat::Map` when `is_map_utf8()` in `try_new`.
   - For `FixedSizeList`: guard `DecodedFlat::len()` with `if *len == 0 { 0 }` (preventing div-by-zero) and validate `values.len() % (*len as usize) == 0` in `try_new`; use O(1) `DecodedColumn::Const(Null)` in `try_all_nulls` (with recursive `checked_mul` + `<= MAX_BATCH_DECODED_BYTES`), extend `DecodedColumn::materialize` (`column.rs:4149`) and `decode_const_block` (`codec/numeric.rs`, validating recursive `checked_mul` + `<= MAX_BATCH_DECODED_BYTES` for `ConstNull` while rejecting `Encoding::Const` as `Corrupt`!) recursively for `FixedSizeList` (`FormatError::BoundsExceeded` on overflow/OOM), preserve O(1) `Const` children in `DecodedFlatColumn::concat` (`column.rs:3651`) when all `FixedSizeList` parts share an identical `Const` child (or enforce `MAX_BATCH_DECODED_BYTES` before materializing mixed `Const` + `Flat` children); push `list_len` null slots per null parent row in `flat_from_scalar_slice`; recurse into `FixedSizeList` and `Map` in BOTH `validate_with_depth` (`column.rs:2481`) and `dedup_flat_column_bytes` (`column.rs:4785`).
   - Exact `FixedSizeList` branch in `DecodedFlatColumn::take_with_mask_inner` (`column.rs:2669–2682, 2843–2897`):
     - Compute `total_child = checked_mul_bytes(indices.len(), *list_len as usize, ...)?` and validate `let _ = checked_u32(total_child, "fixed size list take child count exceeds u32::MAX")?;` (matching `DecodedFlat::List` at `column.rs:2860` and `DecodedColumn::try_new_const` at `column.rs:4048`).
     - If `indices.is_empty()` or `out_nulls.as_ref().is_some_and(Bitmap::all_zeros)` (including `self.len() == 0` when all output rows are masked NULL): return O(1) `DecodedColumn::empty(item_type)` (when `total_child == 0`) or `DecodedColumn::Const { value: ScalarValue::Null(item_type.clone()), len: total_child }` after `reconcile_budget(budget.as_deref_mut(), before, nulls_bytes)?`.
     - Else if `let DecodedColumn::Const { value, .. } = values.as_ref()`: charge `reconcile_budget(budget.as_deref_mut(), before, checked_add_bytes(nulls_bytes, value.heap_bytes(), ...)?)?` (matching `column.rs:4199`) and return O(1) `DecodedColumn::Const { value: value.clone(), len: total_child }`.
     - Else (`self.len() > 0`, at least one valid output row): compute `child_indices_bytes = checked_mul_bytes(total_child, 4, ...)?` (+ `child_valid_mask_bytes = total_child.div_ceil(8)` when `out_nulls.is_some()`), call `reconcile_budget(budget.as_deref_mut(), before, checked_add_bytes(nulls_bytes, child_indices_bytes + child_valid_mask_bytes, ...)?)?` **before** allocating `Vec::with_capacity(total_child)` (matching `column.rs:2866–2873`); for NULL parent rows push `0u32` `list_len` times (NEVER reading `indices[out_pos]`, which is unchecked under `valid_mask`!), and for valid parent rows push `row * list_len .. (row + 1) * list_len`; when `out_nulls.is_some()`, pass `child_valid_mask` (clearing the `list_len` child bits of every NULL parent row) via a masked child `take` helper (`DecodedFlatColumn::take_with_mask` / masked `DecodedColumn` helper) so NULL parent slots emit empty/zero placeholders instead of duplicating `values[0]`.
3. Implement `parse_list_child_header_prefix`, `FixedSizeListEncoded`, `MapEncoded` (in BOTH `decode_fixed_size_list_body` and `decode_map_body`, matching `decode_list_body` at `nested.rs:4497–4509`: reject `remaining_depth == 0`, recurse with `remaining_depth - 1` into `decode_child_column` at `nested.rs:4664`, and debit `budget` for row-nulls / offsets / counts via `debit_list_level_budget` for `MapEncoded` and row-nulls for `FixedSizeListEncoded`!), wire-encoding exclusivity, `encode_child_column_payload` (`nested.rs:4920–4924`, routing nested `FixedSizeList` and general `Map` to `encode_nested_column_inner` instead of `encode_narrow_column`), `decode_nested_column_selected` (`nested.rs:3114`, delegating `(FixedSizeListEncoded, FixedSizeList)` and `(MapEncoded, Map)` when `!dt.is_map_utf8()` to `decode_nested_column` preserving the full `row_count`-length contract), `flat_all_equal_scalar` (`codec/numeric.rs:339`), and `logical_const_null_bytes`/`logical_const_value_bytes` `FixedSizeList` accounting in `codec/{nested.rs, numeric.rs}` per Contracts, dispatch them in `codec/mod.rs` (`encode_mini_block_with_locality`, `decode_mini_block`, `decode_mini_block_selected`, and add `Encoding::FixedSizeListEncoded | Encoding::MapEncoded` to `decode_mini_block_take`'s non-narrow exclusion at `codec/mod.rs:972–978`), and route `dt.is_map_utf8()` to the existing `ShreddedMap` / `MapUtf8` fast path unchanged.
4. Update `writer/mod.rs:2251` (`classify_locality_group`: map `PhysicalType::Map { .. } | PhysicalType::FixedSizeList { .. }` → `LocalityGroup::WideRow`), `writer/rg_encode.rs:2514–2516` (add `Encoding::FixedSizeListEncoded | Encoding::MapEncoded => (108, 0)` and switch `MapUtf8` check to `dt.is_map_utf8()`), `writer/concat.rs` (account recursively for `ScalarValue::Null(PhysicalType::FixedSizeList { .. })` and `ScalarValue::FixedSizeList` in `scalar_byte_len` using saturating multiplication, and concatenate `FixedSizeList` child `values` in `concat_flat_columns` via `concat_column_refs` so all-`ConstNull` stays O(1) and mixed `ConstNull` + `Flat` enforces `MAX_BATCH_DECODED_BYTES`!), `reader/{meta,plan,eval,materialize,payload,stream,top_k,mod}.rs`, `crates/storage/src/{format_io/convert.rs, engine/cetra_source.rs, engine/traces_source.rs}`, `tests/cetra_bench/schema.rs`, and `fuzz_entry.rs` (also updating `fuzz_entry.rs:124` from `% 15` to `% 17` and adding `FixedSizeList` + non-Utf8 `Map` variants to `exercise_direct_mini_block_decoders`) + regenerate `fuzz/corpus/cetra_file/*` (`cargo test -p cetra-format fuzz_entry::tests::write_seed_corpus -- --ignored`).

### Tests
- `codec::nested::tests::fixed_size_list_float32_embeddings_roundtrip_and_zero_widening` (verifies `FixedSizeList<Float32, 1536>` with nulls, slice, take, and exact `Float32` child decoding).
- `codec::nested::tests::fixed_size_list_mixed_const_null_and_flat_rejects_oom_above_max_batch_bytes` (verifies BOTH single-MB `ConstNull` 65,535 rows rejected in `decode_const_block` AND multi-MB two sub-limit `ConstNull` MBs [300 rows each ≈ 157 MiB] + one 1-row `Flat` MB of `FixedSizeList<Int64, 65_536>` returning `FormatError::BoundsExceeded` in `read_non_payload_rg_batch` / `concat_column_refs` / `concat_flat_columns` without OOM).
- `codec::nested::tests::general_map_i64_to_f64_and_utf8_to_list_roundtrip_and_selected_decode` (including 0-entry all-empty maps and `!value_nullable` rejection).
- `reader::tests::map_utf8_shredded_fast_path_preserved_under_unified_map_type` (verifies `Map<Utf8, Utf8, nullable=true>` promotes hot shredded sub-columns and passes `MapReadMode::{Full, KeysOnly, Keys}`).

### Done When
- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --all-features --test cetra_bench -- -D warnings`
- `cargo nextest run -p cetra-format`
- `cargo nextest run -p cetra-storage --lib -- format_io:: engine::`
- `just check-format-msrv`

### Commit
`feat(format,storage): add FixedSizeList and unify Map(K, V) preserving Map<Utf8, Utf8> shredding`

