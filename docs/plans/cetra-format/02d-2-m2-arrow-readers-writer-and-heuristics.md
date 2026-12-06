# Milestone 2d-2 Plan — High-Level Arrow Reader/Writer APIs & Automatic Payload Heuristics

## Summary

This plan implements **Milestone 2d-2** of the Cetra format (`cetra-format`) roadmap (`docs/plans/cetra-format/00-design.md` § 6) directly on top of Milestone 2d-1 (`6c8e1ce`). In 3 small, sequential phases (`2d-2.1`–`2d-2.3`), it adds the ergonomic high-level Arrow APIs behind the optional `arrow` feature with zero new crate dependencies: sync `ArrowCetraReader` and `ArrowCetraScanIter` (widening `CetraScanIter` budget lifetimes to two independent lifetimes, adding 1-tail-read `open_file` resolving embedded & external `.ctpk` transparently, `arrow_schema_ipc` restoration / canonical fallback, and `Iterator` support), async `AsyncArrowCetraReader` and `AsyncArrowCetraScanStream` (`Send` on native, `!Send` on `wasm32`, plus optional `#[cfg(feature = "object_store")] open_object_store` / `open_object_store_with_len` verified on both native and `wasm32` in `justfile`), and `ArrowCetraWriter` / `ArrowWriteOptions` (`#[cfg(feature = "write")]`, single-file `PackMode::Embedded` default, encapsulated `arrow_schema_ipc` emission, and lazy-init automatic payload-column heuristics sampling initial `DecodedBatch`es across both top-level and shredded `Struct`/`List<...<Struct>>` `Utf8`/`Binary` leaves with `Auto` / `Explicit` / `None` overrides).

## Prerequisites

- Milestone 2d-1 (`6c8e1ce`) is committed on `cf/m2b-pack-machines-and-steppers` and passing `cargo fmt --all -- --check`, `just lint`, `cargo nextest run -p cetra-format --all-features --no-fail-fast`, `cargo nextest run -p cetra-format --no-fail-fast`, `just check-format-boundary`, `just check-format-msrv`, `just check-format-wasm`, and `just deny-policy`.
- Work in a dedicated git worktree cut from the plan commit (never directly on `main`).
- Never run Miri during Milestone 2d-2 (deferred until all milestones are implemented). Ask before running `cetra_bench`.

## Read First

- `docs/plans/cetra-format/00-design.md` (§ 2.1, § 2.2, § 2.3, § 2.4, § 3 `D-CF-4`, `D-CF-5`, `D-CF-8`, § 6 Milestone 2d-2)
- `AGENTS.md` (no compatibility shims, no placeholders, no `unwrap()`/`expect()` outside tests without invariant comment, `unsafe_code = "deny"` on `crates/format`, privacy-safe `Debug`/errors)
- `crates/format/Cargo.toml` (all `[lints.rust]` and `[lints.clippy]` rules, especially `unsafe_code = "deny"`, `unused_qualifications`, `unwrap_used`, `expect_used`, `large_futures`, `needless_pass_by_value`, `redundant_clone`, `missing_debug_implementations`, `unreachable_pub`)
- `crates/format/src/arrow/{mod.rs, schema.rs, to_format.rs, to_arrow.rs}` (compiled M2d-1 contracts)
- `crates/format/src/reader/{mod.rs, meta.rs, stream.rs}` (`CetraReader`, `CetraFileMeta`, `CetraScanIter` lines 405–432, `ScanRequest`, `map_projections` normalization lines 1347–1372, `take_rows_with_limits_and_map_proj` lines 1751–1815)
- `crates/format/src/io.rs` (`FileReader::open`, `DirPackResolver::for_cetra_file`)
- `crates/format/src/async_io.rs` (`AsyncCetraReader`, `AsyncCetraScanStream`, `AsyncRangeReader`, `AsyncPackResolver`, `AsyncMemoryBudget`, `AsyncSliceReader`, `AsyncInMemoryPackResolver`)
- `crates/format/src/object_store_io.rs` (`ObjectStoreRangeReader`, `ObjectStorePackResolver::for_cetra_location`)
- `crates/format/src/writer/mod.rs` (`WriteOptions`, `PackMode`, `EmbeddedPackOptions`, `WriteProfile`, `LayoutHints`, `CetraWriter` lines 658–960 & 1042–1050, `WriteStats`, `peel_shredded_struct_type`, `PackBuilderTarget`)
- `crates/format/src/lib.rs` and `justfile` (`check-format-msrv`, `check-format-wasm`)

## What It Is, and What It Is Not

- **What works when Milestone 2d-2 is done:**
  - Sync `ArrowCetraReader` & `ArrowCetraScanIter` read embedded `.ctpk`, external `.ctpk`, and `L0Fast` `.cetra` files (with or without `FLAG_HAS_ARROW_SCHEMA`), restoring Arrow logical types & metadata via `arrow_schema_ipc` (failing closed on corrupt/incompatible IPC bytes) or synthesizing a canonical Arrow schema when omitted, supporting `projection` (including duplicate indices & empty projection), `field_paths`, `map_projections`, predicates, `ILIKE` substring pushdown, `top_k`, `take_rows`, `CancelFlag`, `MemoryBudget` rollback, and `Iterator<Item = Result<RecordBatch, FormatError>>`.
  - Async `AsyncArrowCetraReader` & `AsyncArrowCetraScanStream` drive `AsyncCetraReader` with `Send` futures on native (`tokio::spawn`-safe) and `!Send` futures on `wasm32`, plus `#[cfg(feature = "object_store")] open_object_store` and `open_object_store_with_len` resolving external `.ctpk` siblings transparently (verified on native, MSRV `1.88.0`, and `wasm32-unknown-unknown --no-default-features --features arrow,object_store`).
  - `ArrowCetraWriter` (`#[cfg(feature = "write")]`) streams Arrow `RecordBatch`es to any non-`Seek` `W: Write` defaulting to single-file `PackMode::Embedded` + encapsulated `arrow_schema_ipc`, with lazy-init automatic payload-column heuristics sampling initial batch(es) across both top-level and shredded `Struct`/`List<...<Struct>>` `Utf8`/`Binary` leaves (respecting parent validity bitmaps, `Auto { config, include, exclude }`, `Explicit`, and `None` policies, excluding `sort_cols`/`bloom_cols`/`hot_bloom_col`, and avoiding top-level dotted-name shadowing).
- **What is out of scope:**
  - WildChat/SWE-agent/ClickBench Parquet↔`.cetra`↔Arrow round-trip suite, `ruzstd`/`wasm32` parity tests, committed `fixtures/format/v1/` golden conformance vectors, authoritative `v1` binary wire spec, crates.io README/rustdoc quickstarts, and speed/zero-regression gates → **Milestone 2d-3**.

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D-CF-3** | `cetra-format` stays `Apache-2.0`, `publish = true`, MSRV `1.88`, zero workspace deps. |
| **D-CF-4** | Single-file `PackMode::Embedded` is the default for external Arrow writers (`ArrowWriteOptions::new(L1Compact)`), dropping the embedded pack with `+0 B` when 0 chunks spill; readers transparently open both embedded and external `.ctpk`. |
| **D-CF-5** | Safe zero-copy Arrow interop (`unsafe_code = "deny"`), lossless Arrow logical type restoration via encapsulated `arrow_schema_ipc` with canonical fallback when omitted (e.g. Cetra-native buckets). |
| **D-CF-8** | Pure-sync Sans-I/O machines power both sync `ArrowCetraReader` and runtime-agnostic `Send`/`!Send` `AsyncArrowCetraReader` with zero `block_on`. |
| **User M2d Heuristics** | `ArrowCetraWriter` uses lazy-init sampling over initial batch(es) across both top-level and shredded `Struct`/`List<...<Struct>>` text/binary leaves, with `Auto` / `Explicit` / `None` overrides. |
| **User Miri** | Skip Miri during implementation; Miri runs once after all milestones are implemented. |

## Versions

**Zero new dependencies** (`Cargo.toml` and `Cargo.lock` are unchanged across all 3 phases). Every feature combination uses the exact dependencies already locked in M2c-2 and M2d-1.

## Phase Dependency Graph

```text
Phase 2d-2.1 (Sync ArrowCetraReader & ArrowCetraScanIter + shared resolve_file_arrow_schema + CetraScanIter budget lifetime widening)
   │   Edit: crates/format/src/reader/stream.rs, crates/format/src/arrow/schema.rs,
   │         crates/format/src/arrow/reader.rs (new), crates/format/src/arrow/mod.rs, crates/format/src/lib.rs
   ▼
Phase 2d-2.2 (Async AsyncArrowCetraReader & AsyncArrowCetraScanStream + object_store openers + justfile gates)
   │   Edit: crates/format/src/arrow/async_reader.rs (new), crates/format/src/arrow/mod.rs,
   │         crates/format/src/lib.rs, justfile
   ▼
Phase 2d-2.3 (ArrowCetraWriter, ArrowWriteOptions, & Lazy-Init Automatic Payload Heuristics)
       Edit: crates/format/src/writer/mod.rs, crates/format/src/arrow/writer.rs (new),
             crates/format/src/arrow/mod.rs, crates/format/src/lib.rs
```

All three phases run sequentially in one worktree.

---

## Phase 2d-2.1 — Sync `ArrowCetraReader` & `ArrowCetraScanIter`

**Goal:** Widen `CetraScanIter`'s `MemoryBudget` parameter to two independent lifetimes, add `resolve_file_arrow_schema` in `arrow/schema.rs`, and implement sync `ArrowCetraReader` and `ArrowCetraScanIter` (with 1-tail-read `open_file`, transparent embedded/external `.ctpk` resolution, projection/`field_paths`/`map_projections`/predicate/`ILIKE`/`top_k`/`take_rows`, `CancelFlag`/`MemoryBudget` rollback, sticky failure, and `Iterator`).

### Edit
- `crates/format/src/reader/stream.rs` (widen `CetraScanIter::{next_batch, next_batch_with_row_ids}` parameter from `Option<&mut dyn MemoryBudget>` to `Option<&mut (dyn MemoryBudget + '_)>`, matching `next_batch_inner<'b>` at line 429)
- `crates/format/src/arrow/schema.rs` (add `pub(super) fn resolve_file_arrow_schema` and `pub(super) fn validate_and_project_arrow_schema`)
- `crates/format/src/arrow/reader.rs` *(new)*
- `crates/format/src/arrow/mod.rs` (declare `mod reader;` and `pub use reader::{ArrowCetraReader, ArrowCetraScanIter};`)
- `crates/format/src/lib.rs` (re-export `ArrowCetraReader`, `ArrowCetraScanIter` under `#[cfg(feature = "arrow")]`)

### Contracts

```rust
// crates/format/src/reader/stream.rs (lines 405–424):
    pub fn next_batch(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        res: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Option<DecodedBatch>, FormatError>;

    pub fn next_batch_with_row_ids(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        res: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Option<(DecodedBatch, Vec<u64>)>, FormatError>;
```

```rust
// crates/format/src/arrow/schema.rs:
/// Resolves a `.cetra` file's Arrow [`SchemaRef`]:
/// - When `meta.schema_meta.arrow_schema_ipc` is `Some(bytes)`, decodes via
///   [`decode_arrow_schema_ipc`] and validates structural compatibility via
///   [`validate_arrow_schema_compat`] (failing closed with `Corrupt` / `BoundsExceeded` / `UnsupportedType`).
/// - When `None`, synthesizes the canonical Arrow schema via [`format_schema_to_arrow`].
pub(super) fn resolve_file_arrow_schema(meta: &CetraFileMeta) -> Result<SchemaRef, FormatError>;
```

```rust
// crates/format/src/arrow/reader.rs (#[cfg(feature = "arrow")]):
use std::collections::HashMap;
use std::sync::Arc;
use arrow_array::RecordBatch;
use arrow_schema::SchemaRef;
use crate::error::FormatError;
use crate::hooks::{CancelFlag, MemoryBudget};
use crate::io::RangeReader;
use crate::reader::{CetraFileMeta, CetraReader, CetraScanIter, MapReadMode, PackResolver, ScanRequest};

/// Synchronous Arrow [`RecordBatch`] reader wrapping [`CetraReader`].
/// Manual privacy-safe `fmt::Debug` (logs `row_count`, `num_row_groups`, `num_columns`,
/// `has_arrow_schema_ipc`, `has_embedded_pack` only — NEVER paths or payload bytes!).
pub struct ArrowCetraReader {
    reader: Arc<CetraReader>,
    schema: SchemaRef,
}

impl ArrowCetraReader {
    pub fn open(
        reader: Arc<dyn RangeReader>,
        packs: Option<Arc<dyn PackResolver>>,
    ) -> Result<Self, FormatError>;

    /// Opens a local `.cetra` file with a single tail read, resolving embedded `.ctpk`
    /// automatically and constructing a [`DirPackResolver::for_cetra_file`] for external `.ctpk`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_file(path: impl AsRef<std::path::Path>) -> Result<Self, FormatError>;

    pub fn open_with_meta(
        reader: Arc<dyn RangeReader>,
        meta: CetraFileMeta,
        packs: Option<Arc<dyn PackResolver>>,
    ) -> Result<Self, FormatError>;

    pub fn open_with_shared_meta(
        reader: Arc<dyn RangeReader>,
        meta: Arc<CetraFileMeta>,
        packs: Option<Arc<dyn PackResolver>>,
    ) -> Result<Self, FormatError>;

    /// Wraps an already-opened [`Arc<CetraReader>`] (e.g., one configured with `.with_executor(...)`),
    /// resolving and validating its Arrow [`SchemaRef`].
    pub fn from_reader(reader: Arc<CetraReader>) -> Result<Self, FormatError>;

    pub fn schema(&self) -> &SchemaRef;
    pub fn meta(&self) -> &CetraFileMeta;
    pub fn inner(&self) -> &Arc<CetraReader>;
    pub fn verify_full(&self) -> Result<(), FormatError>;

    pub fn scan(&self, req: &ScanRequest) -> Result<Vec<RecordBatch>, FormatError>;

    pub fn scan_with_hooks(
        &self,
        req: ScanRequest,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Vec<RecordBatch>, FormatError>;

    pub fn scan_iter(&self, req: ScanRequest) -> Result<ArrowCetraScanIter, FormatError>;

    /// Random-access row fetch reading `req.projection`, `req.field_paths`, `req.map_projections`,
    /// and `req.read_threads`. (Custom executors come from the wrapped [`CetraReader`] via
    /// [`Self::from_reader`]; `req.executor` is not read by sync `take_rows`.)
    pub fn take_rows(
        &self,
        row_indices: &[u64],
        req: &ScanRequest,
    ) -> Result<Vec<RecordBatch>, FormatError>;

    /// Hooked variant of [`Self::take_rows`] enforcing cooperative `cancel` and `budget` rollback.
    pub fn take_rows_with_hooks(
        &self,
        row_indices: &[u64],
        req: &ScanRequest,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Vec<RecordBatch>, FormatError>;
}

/// Streaming synchronous Arrow scan cursor wrapping [`CetraScanIter`].
/// Sticky-failed on any error (subsequent calls return `FormatError::Corrupt { reason: "arrow scan iter polled after failure" }`).
/// Manual privacy-safe `fmt::Debug` (logs `num_columns` and `failed` only).
pub struct ArrowCetraScanIter {
    inner: CetraScanIter,
    target_schema: SchemaRef,
    failed: bool,
}

impl ArrowCetraScanIter {
    pub fn schema(&self) -> &SchemaRef;

    pub fn next_batch(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Option<RecordBatch>, FormatError>;

    pub fn next_batch_with_row_ids(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<Option<(RecordBatch, Vec<u64>)>, FormatError>;
}

impl Iterator for ArrowCetraScanIter {
    type Item = Result<RecordBatch, FormatError>;
    fn next(&mut self) -> Option<Self::Item> {
        self.next_batch(None, None).transpose()
    }
}
```

### Steps
1. **`crates/format/src/reader/stream.rs` & `crates/format/src/arrow/schema.rs`:**
   - Widen `CetraScanIter::{next_batch, next_batch_with_row_ids}` in `crates/format/src/reader/stream.rs:408,421` to `res: Option<&mut (dyn MemoryBudget + '_)>` (two independent lifetimes, matching `next_batch_inner<'b>` at line 429 so callers can reborrow `budget` across loops and error-rollback branches!).
   - In `crates/format/src/arrow/schema.rs`, implement `pub(super) fn resolve_file_arrow_schema(meta: &CetraFileMeta) -> Result<SchemaRef, FormatError>`:
     * If `let Some(ipc) = meta.schema_meta.arrow_schema_ipc.as_deref()`: `let schema = decode_arrow_schema_ipc(ipc)?; validate_arrow_schema_compat(&schema, meta.schema())?; Ok(Arc::new(schema))`.
     * Else: `Ok(Arc::new(format_schema_to_arrow(meta.schema())))`.
   - Also define a small shared helper `pub(super) fn validate_and_project_arrow_schema(arrow_schema: &Schema, projection: Option<&[usize]>, field_paths: &HashMap<String, Vec<String>>) -> Result<SchemaRef, FormatError>` in `schema.rs` that checks OOB `projection` indices FIRST (`idx >= arrow_schema.fields().len() -> FormatError::SchemaMismatch { reason: "projection column index out of bounds" }`, matching `CetraReader` error precedence!), then calls `project_arrow_schema(arrow_schema, projection, field_paths)` (which enforces `indices.len() <= MAX_LOGICAL_COLUMNS -> BoundsExceeded` and prunes `field_paths` BEFORE any I/O!).
2. **Implement `ArrowCetraReader` & `ArrowCetraScanIter` in `crates/format/src/arrow/reader.rs`:**
   - Constructors:
     * `from_reader(reader)`: `let schema = resolve_file_arrow_schema(reader.meta())?; Ok(Self { reader, schema })`.
     * `open`, `open_with_meta`, `open_with_shared_meta`: delegate to `CetraReader::{open, open_with_meta, open_with_shared_meta}` then `Self::from_reader(Arc::new(inner))`.
     * `open_file(path)` (`#[cfg(not(target_arch = "wasm32"))]`): single tail read:
       1. `let path = path.as_ref();`
       2. `let file_reader: Arc<dyn RangeReader> = Arc::new(crate::io::FileReader::open(path)?);`
       3. `let meta = CetraFileMeta::read_from(file_reader.as_ref(), None)?;`
       4. `let packs: Option<Arc<dyn PackResolver>> = if meta.has_embedded_pack() { None } else { Some(Arc::new(crate::io::DirPackResolver::for_cetra_file(path, &meta)?)) };`
       5. `let inner = CetraReader::open_with_meta(file_reader, meta, packs)?;`
       6. `Self::from_reader(Arc::new(inner))`
   - `scan(&self, req: &ScanRequest)`:
     * Precompute `let target_schema = validate_and_project_arrow_schema(&self.schema, req.projection.as_deref(), &req.field_paths)?;` BEFORE any I/O (rejects OOB `projection` with `SchemaMismatch` and `projection.len() > MAX_LOGICAL_COLUMNS` with `BoundsExceeded` without doing wasted I/O!).
     * Call `let decoded_batches = self.reader.scan(req)?;` (still validates shredded-vs-inline `field_paths`, `map_projections`, filters, and `top_k` before I/O).
     * Convert each `DecodedBatch` via `decoded_batch_to_record_batch(b, &target_schema)?` into `Vec<RecordBatch>`.
   - `scan_iter(&self, req: ScanRequest)`:
     * Precompute `let target_schema = validate_and_project_arrow_schema(&self.schema, req.projection.as_deref(), &req.field_paths)?;`.
     * Construct `let inner = self.reader.scan_iter(req)?;`.
     * Return `Ok(ArrowCetraScanIter { inner, target_schema, failed: false })`.
   - `ArrowCetraScanIter::next_batch_with_row_ids`:
     * If `self.failed`: return `Err(FormatError::Corrupt { reason: "arrow scan iter polled after failure" })`.
     * Capture `res_before = budget.as_ref().map(|b| b.size())`.
     * Call `self.inner.next_batch_with_row_ids(cancel, budget.as_deref_mut())`:
       - On `Ok(Some((decoded, row_ids)))`: convert `decoded_batch_to_record_batch(decoded, &self.target_schema)`:
         * On `Ok(rb)`: return `Ok(Some((rb, row_ids)))`.
         * On `Err(e)`: set `self.failed = true`, shrink `budget` back to `res_before` (if `b.size() > before`), return `Err(e)`.
       - On `Ok(None)`: return `Ok(None)`.
       - On `Err(e)`: set `self.failed = true`, shrink `budget` back to `res_before` (if `b.size() > before`), return `Err(e)`.
   - `ArrowCetraScanIter::next_batch`:
     * Same sticky-failure + `res_before` rollback pattern calling `self.inner.next_batch(cancel, budget.as_deref_mut())` (avoiding `row_ids` allocation when caller only wants batches!).
   - `scan_with_hooks(&self, req, cancel, mut budget)`:
     * Capture `res_before = budget.as_ref().map(|b| b.size())`.
     * Create `let mut iter = self.scan_iter(req)?;`, collect `RecordBatch`es via `iter.next_batch(cancel, budget.as_deref_mut())`; on any `Err(e)`, drop `out` and shrink `budget` back to `res_before` (if `b.size() > before`), return `Err(e)`.
   - `take_rows_with_hooks(&self, row_indices, req, cancel, mut budget)`:
     * Check `if cancel.is_some_and(|c| c.is_cancelled()) { return Err(FormatError::Cancelled); }` first (matching `CetraReader::take_rows_inner`).
     * Precompute `let target_schema = validate_and_project_arrow_schema(&self.schema, req.projection.as_deref(), &req.field_paths)?;` BEFORE any I/O or budget reservation!
     * Validate & normalize `req.map_projections` identically to `crates/format/src/reader/mod.rs:1347-1372`:
       - Look up `cidx = schema.index_of(col_name)` (`SchemaMismatch { reason: "map_projections column not found in schema" }`), require `schema.fields()[cidx].data_type.is_map_utf8()` (`SchemaMismatch { reason: "map_projections specified for non-Map<Utf8, Utf8, nullable> column" }`), omit `MapReadMode::Full` (preserving the fused parallel take fast path at `reader/mod.rs:2285`!), insert `MapReadMode::KeysOnly`, and sort+dedup `MapReadMode::Keys(keys)`.
     * Capture `res_before = budget.as_ref().map(|b| b.size())`.
     * Call `let decoded_batches = self.reader.take_rows_with_limits_and_map_proj(row_indices, req.projection.as_deref(), &Arc::new(map_proj_by_col), &req.field_paths, req.read_threads, cancel, budget.as_deref_mut())?;` (rolls back `budget` on reader error).
     * Convert via `match decoded_batches.into_iter().map(|b| decoded_batch_to_record_batch(b, &target_schema)).collect::<Result<Vec<_>, _>>()` so both partial `RecordBatch`es and remaining unconverted `DecodedBatch`es are dropped before shrinking `budget` back to `res_before` on `Err(e)`.
     * `take_rows` delegates to `take_rows_with_hooks(row_indices, req, None, None)`.
3. **Wire exports in `crates/format/src/arrow/mod.rs` and `crates/format/src/lib.rs`.**

### Tests
- `#[cfg(feature = "write")] arrow::reader::tests::arrow_cetra_reader_open_scan_iter_take_rows_and_external_packs`:
  - Writes a rich multi-RG `.cetra` file with `arrow_schema_ipc` (`Decimal32`, `Decimal64`, `Utf8View`, `LargeUtf8`, `Dictionary`, `RunEndEncoded`, `List<Struct<role, content>>`, `Map<Utf8, Utf8, nullable>`) in **both** embedded `.ctpk` mode (`PackMode::Embedded`) and external `.ctpk` mode (`PackMode::External` + `ChunkPackBuilder`, including `open_file` on a temp directory with `<uuid>.ctpk` AND `FLAG_HAS_PACK_PATHS` `"packs/p0.ctpk"`).
  - Writes a Cetra-native file WITHOUT `arrow_schema_ipc` (`arrow_schema_ipc = None`) and verifies `ArrowCetraReader` synthesizes the canonical Arrow schema and reads all batches cleanly.
  - Verifies `scan`, `scan_with_hooks`, `scan_iter` (`Iterator` `collect::<Result<Vec<_>, _>>()`, `next_batch_with_row_ids` exact row-ID parity, sticky failure returning `Corrupt` after error), `take_rows`, `take_rows_with_hooks`, `projection` (reordered, duplicate `Some(vec![0, 0])`, empty `Some(vec![])`), `field_paths` pruning preserving `Utf8View` & field metadata, `map_projections` (`Full`, `KeysOnly`, `Keys`), `ILIKE` substring query on payload column, `top_k`, `verify_full`, `AtomicCancelFlag`, `FixedMemoryBudget` rollback to a non-zero baseline (`res_before = 128`) on OOM, and privacy-safe `Debug` (asserting file path and payload text do NOT appear in `format!("{reader:?}")` / `format!("{iter:?}")`).
  - Verifies error & rollback paths:
    * Tampered/corrupt or schema-mismatched `arrow_schema_ipc` -> `Err(FormatError::Corrupt { .. })` on `open`.
    * OOB `projection` -> `SchemaMismatch`; `projection.len() > MAX_LOGICAL_COLUMNS` -> `BoundsExceeded` leaving `budget.size() == res_before` (with non-zero `res_before = 128`) on `take_rows_with_hooks`.
    * Invalid `map_projections` column -> `SchemaMismatch`.
    * Post-decode conversion failure (e.g. a file with `Decimal128` value `> i32::MAX` paired with `arrow_schema_ipc` declaring `Decimal32(9, 2)`, or invalid UTF-8 bytes in `Utf8Raw`) fails inside `decoded_batch_to_record_batch` AFTER `inner` grew `budget` -> verifies `budget.size() == res_before` (with non-zero `res_before = 128`) on `scan_iter`, `scan_with_hooks`, and `take_rows_with_hooks`, AND sticky `failed` on `scan_iter` returns `Corrupt` on the next call!

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --all-features --no-fail-fast`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`feat(format): add sync ArrowCetraReader and ArrowCetraScanIter`

---

## Phase 2d-2.2 — Async `AsyncArrowCetraReader` & `AsyncArrowCetraScanStream` (+ Optional `object_store` Openers)

**Goal:** Implement runtime-agnostic `Send` (native) / `!Send` (`wasm32`) `AsyncArrowCetraReader` and `AsyncArrowCetraScanStream` wrapping `AsyncCetraReader` / `AsyncCetraScanStream`, add `#[cfg(feature = "object_store")] open_object_store` and `open_object_store_with_len`, and extend `justfile` MSRV/WASM checks to cover `--no-default-features --features arrow,object_store`.

### Edit
- `crates/format/src/arrow/async_reader.rs` *(new)*
- `crates/format/src/arrow/mod.rs` (declare `mod async_reader;` and `pub use async_reader::{AsyncArrowCetraReader, AsyncArrowCetraScanStream};`)
- `crates/format/src/lib.rs` (re-export `AsyncArrowCetraReader`, `AsyncArrowCetraScanStream` under `#[cfg(feature = "arrow")]`)
- `justfile` (extend `check-format-msrv` and `check-format-wasm` with native & `wasm32` `--no-default-features --features arrow,object_store --lib`)

### Contracts

```rust
// crates/format/src/arrow/async_reader.rs (#[cfg(feature = "arrow")]):
use std::sync::Arc;
use arrow_array::RecordBatch;
use arrow_schema::SchemaRef;
use crate::async_io::{
    AsyncCetraReader, AsyncCetraScanStream, AsyncMemoryBudget, AsyncPackResolver, AsyncRangeReader,
};
use crate::error::FormatError;
use crate::hooks::CancelFlag;
use crate::reader::{CetraFileMeta, ScanRequest};

/// Asynchronous Arrow [`RecordBatch`] reader wrapping [`AsyncCetraReader`]
/// (`Send + Sync` on native; `!Send` on `wasm32`, zero `block_on`).
/// Manual privacy-safe `fmt::Debug` (logs `row_count`, `num_row_groups`, `num_columns`,
/// `has_arrow_schema_ipc`, `has_embedded_pack` only — NEVER paths, URLs, or payload bytes!).
pub struct AsyncArrowCetraReader {
    inner: AsyncCetraReader,
    schema: SchemaRef,
}

impl AsyncArrowCetraReader {
    pub async fn open(
        reader: Arc<dyn AsyncRangeReader>,
        packs: Option<Arc<dyn AsyncPackResolver>>,
    ) -> Result<Self, FormatError>;

    pub async fn open_with_tail_hint(
        reader: Arc<dyn AsyncRangeReader>,
        packs: Option<Arc<dyn AsyncPackResolver>>,
        tail_hint: Option<u32>,
    ) -> Result<Self, FormatError>;

    /// Opens a `.cetra` object from any [`object_store::ObjectStore`], issuing `head` for `file_len`
    /// and attaching [`ObjectStorePackResolver::for_cetra_location`] for external `.ctpk` packs
    /// (embedded packs bypass the resolver automatically).
    #[cfg(feature = "object_store")]
    pub async fn open_object_store(
        store: Arc<dyn object_store::ObjectStore>,
        location: object_store::path::Path,
        is_remote: bool,
    ) -> Result<Self, FormatError>;

    /// Zero-`head` variant of [`Self::open_object_store`] when `file_len` is already known.
    #[cfg(feature = "object_store")]
    pub async fn open_object_store_with_len(
        store: Arc<dyn object_store::ObjectStore>,
        location: object_store::path::Path,
        file_len: u64,
        is_remote: bool,
    ) -> Result<Self, FormatError>;

    pub fn from_reader(reader: AsyncCetraReader) -> Result<Self, FormatError>;

    pub fn schema(&self) -> &SchemaRef;
    pub fn meta(&self) -> &Arc<CetraFileMeta>;
    pub fn inner(&self) -> &AsyncCetraReader;

    pub async fn scan(&self, req: ScanRequest) -> Result<Vec<RecordBatch>, FormatError>;

    pub async fn scan_with_hooks(
        &self,
        req: ScanRequest,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Vec<RecordBatch>, FormatError>;

    pub fn scan_stream(&self, req: ScanRequest) -> Result<AsyncArrowCetraScanStream, FormatError>;

    pub async fn take_rows(
        &self,
        row_ids: &[u64],
        req: ScanRequest,
    ) -> Result<Vec<RecordBatch>, FormatError>;

    pub async fn take_rows_with_hooks(
        &self,
        row_ids: &[u64],
        req: ScanRequest,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Vec<RecordBatch>, FormatError>;
}

/// Streaming asynchronous Arrow scan cursor wrapping [`AsyncCetraScanStream`].
/// Sticky-failed on any error (subsequent polls return `FormatError::Corrupt { reason: "async arrow scan stream polled after failure" }`).
/// Manual privacy-safe `fmt::Debug` (logs `num_columns` and `failed` only).
pub struct AsyncArrowCetraScanStream {
    inner: AsyncCetraScanStream,
    target_schema: SchemaRef,
    failed: bool,
}

impl AsyncArrowCetraScanStream {
    pub fn schema(&self) -> &SchemaRef;

    pub async fn next_batch(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Option<RecordBatch>, FormatError>;

    pub async fn next_batch_with_row_ids(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut AsyncMemoryBudget<'_>>,
    ) -> Result<Option<(RecordBatch, Vec<u64>)>, FormatError>;
}
```

### Steps
1. **Implement `AsyncArrowCetraReader` & `AsyncArrowCetraScanStream` in `crates/format/src/arrow/async_reader.rs`:**
   - `from_reader(reader)`: `let schema = resolve_file_arrow_schema(reader.meta())?; Ok(Self { inner: reader, schema })`.
   - `open` delegates to `open_with_tail_hint(reader, packs, None).await`.
   - `open_with_tail_hint`: `let inner = AsyncCetraReader::open_with_tail_hint(reader, packs, tail_hint).await?; Self::from_reader(inner)`.
   - `#[cfg(feature = "object_store")] open_object_store(store, location, is_remote)`:
     * `let resolver = Arc::new(crate::object_store_io::ObjectStorePackResolver::for_cetra_location(Arc::clone(&store), &location, is_remote));`
     * `let reader = Arc::new(crate::object_store_io::ObjectStoreRangeReader::open(store, location, is_remote).await?);`
     * `Self::open(reader, Some(resolver)).await`
   - `#[cfg(feature = "object_store")] open_object_store_with_len(store, location, file_len, is_remote)`:
     * Same using `ObjectStoreRangeReader::with_len(store, location, file_len, is_remote)`.
   - `scan_stream(&self, req: ScanRequest)`:
     * Precompute `let target_schema = validate_and_project_arrow_schema(&self.schema, req.projection.as_deref(), &req.field_paths)?;`.
     * Construct `let inner = self.inner.scan_stream(req)?;`.
     * Return `Ok(AsyncArrowCetraScanStream { inner, target_schema, failed: false })`.
   - `AsyncArrowCetraScanStream::next_batch_with_row_ids`:
     * If `self.failed`: return `Err(FormatError::Corrupt { reason: "async arrow scan stream polled after failure" })`.
     * Capture `res_before = budget.as_ref().map(|b| b.size())`.
     * Call `self.inner.next_batch_with_row_ids(cancel, budget.as_deref_mut()).await`:
       - On `Ok(Some((decoded, row_ids)))`: convert `decoded_batch_to_record_batch(decoded, &self.target_schema)`:
         * On `Ok(rb)`: return `Ok(Some((rb, row_ids)))`.
         * On `Err(e)`: set `self.failed = true`, shrink `budget` back to `res_before`, return `Err(e)`.
       - On `Ok(None)`: return `Ok(None)`.
       - On `Err(e)`: set `self.failed = true`, shrink `budget` back to `res_before`, return `Err(e)`.
   - `AsyncArrowCetraScanStream::next_batch`: delegates to `self.next_batch_with_row_ids(cancel, budget).await.map(|opt| opt.map(|(b, _)| b))`.
   - `scan_with_hooks`: capture `res_before`, create `let mut stream = self.scan_stream(req)?;`, loop `stream.next_batch(cancel, budget.as_deref_mut()).await` pushing into `out`; on any `Err(e)`, drop `out` and shrink `budget` back to `res_before`! `scan` delegates to `scan_with_hooks(req, None, None).await`.
   - `take_rows_with_hooks(&self, row_ids, req, cancel, mut budget)`:
     * Check `if cancel.is_some_and(|c| c.is_cancelled()) { return Err(FormatError::Cancelled); }` first.
     * Precompute `let target_schema = validate_and_project_arrow_schema(&self.schema, req.projection.as_deref(), &req.field_paths)?;` BEFORE any I/O or budget reservation!
     * Capture `res_before = budget.as_ref().map(|b| b.size())`.
     * Call `let decoded_batches = self.inner.take_rows_with_hooks(row_ids, req, cancel, budget.as_deref_mut()).await?;` (rolls back `budget` on reader error).
     * Convert via `match decoded_batches.into_iter().map(|b| decoded_batch_to_record_batch(b, &target_schema)).collect::<Result<Vec<_>, _>>()` so both partial `RecordBatch`es and remaining unconverted `DecodedBatch`es are dropped before shrinking `budget` back to `res_before` on `Err(e)`.
     * `take_rows` delegates to `take_rows_with_hooks(row_ids, req, None, None).await`.
2. **Wire exports in `crates/format/src/arrow/mod.rs` and `crates/format/src/lib.rs`.**
3. **Extend `justfile`:**
   - In `check-format-msrv`:
     * Add `RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --no-default-features --features arrow,object_store --lib`
     * Add `RUSTFLAGS="" cargo +1.88.0 check --locked --target wasm32-unknown-unknown -p cetra-format --no-default-features --features arrow,object_store --lib`
   - In `check-format-wasm`:
     * Add `RUSTFLAGS="-D warnings" cargo check --locked --target wasm32-unknown-unknown -p cetra-format --no-default-features --features arrow,object_store --lib`
     * Add `RUSTFLAGS="-D warnings" cargo check --locked -p cetra-format --no-default-features --features arrow,object_store --lib`

### Tests
- `#[cfg(feature = "write")] arrow::async_reader::tests::async_arrow_reader_scan_stream_take_rows_send_and_hooks` (`#[tokio::test]`):
  - Verifies exact parity between `AsyncArrowCetraReader` and sync `ArrowCetraReader` on embedded `.ctpk`, external `.ctpk`, and Cetra-native (no `arrow_schema_ipc`) files across `open`, `open_with_tail_hint`, `scan`, `scan_with_hooks`, `scan_stream` (`next_batch` & `next_batch_with_row_ids`, post-`Done` idempotence even when `cancel` is later set, sticky `failed` -> `Corrupt`), `take_rows`, `take_rows_with_hooks`, `projection` (including duplicate `Some(vec![0, 0])` and empty `Some(vec![])`), `field_paths`, `map_projections`, `ILIKE`, `top_k`, `AtomicCancelFlag`, `FixedMemoryBudget` rollback to a non-zero baseline (`res_before = 128`, including post-decode `decoded_batch_to_record_batch` failure rollback + sticky `failed`, and `projection.len() > MAX_LOGICAL_COLUMNS` -> `BoundsExceeded` leaving `budget.size() == res_before`), and privacy-safe `Debug`.
  - Compile-time `#[cfg(not(target_arch = "wasm32"))]` checks: `fn assert_send_sync<T: Send + Sync>()` on `AsyncArrowCetraReader`, `fn assert_send_type<T: Send>()` on `AsyncArrowCetraScanStream`, and `fn assert_send<T: Send>(_: &T)` on `open`, `open_with_tail_hint`, `scan`, `scan_with_hooks`, `take_rows`, `take_rows_with_hooks`, `AsyncArrowCetraScanStream::next_batch`, and `next_batch_with_row_ids` futures (plus `open_object_store` / `open_object_store_with_len` under `#[cfg(feature = "object_store")]`!).
- `#[cfg(all(feature = "write", feature = "object_store"))] arrow::async_reader::tests::async_arrow_reader_open_object_store_embedded_and_external` (`#[tokio::test]` using `object_store::memory::InMemory`):
  - Verifies `open_object_store` and `open_object_store_with_len` on embedded `.ctpk` AND external `<parent>/<uuid>.ctpk` + `FLAG_HAS_PACK_PATHS` `"packs/p0.ctpk"` files, plus fail-closed `Corrupt` on tampered `arrow_schema_ipc` and `NotFound`.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --all-features --no-fail-fast`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`feat(format): add async AsyncArrowCetraReader, AsyncArrowCetraScanStream, and object_store openers`

---

## Phase 2d-2.3 — `ArrowCetraWriter`, `ArrowWriteOptions`, & Lazy-Init Automatic Payload Heuristics

**Goal:** Add a `pub(crate)` borrowed-pack constructor to `CetraWriter`, and implement `ArrowCetraWriter`, `ArrowWriteOptions`, `PayloadColumnPolicy`, and `PayloadHeuristicConfig` (`#[cfg(feature = "write")]`), defaulting to single-file `PackMode::Embedded` + encapsulated `arrow_schema_ipc`, with lazy-init automatic payload-column detection over initial `DecodedBatch` samples across both top-level and shredded `Struct`/`List<...<Struct>>` `Utf8`/`Binary` leaves.

### Edit
- `crates/format/src/writer/mod.rs` (add `pub(crate) fn new_with_borrowed_pack` on `impl<'a, W: Write, PW: Write> CetraWriter<'a, W, PW>` and have `CetraWriter::new` delegate to it so it has a live non-test caller in every `write` build)
- `crates/format/src/arrow/writer.rs` *(new, compiled under `#[cfg(feature = "write")]`)*
- `crates/format/src/arrow/mod.rs` (declare `#[cfg(feature = "write")] mod writer;` and `#[cfg(feature = "write")] pub use writer::{ArrowCetraWriter, ArrowWriteOptions, PayloadColumnPolicy, PayloadHeuristicConfig};`)
- `crates/format/src/lib.rs` (re-export `ArrowCetraWriter`, `ArrowWriteOptions`, `PayloadColumnPolicy`, `PayloadHeuristicConfig` under `#[cfg(all(feature = "arrow", feature = "write"))]`)

### Contracts

```rust
// crates/format/src/writer/mod.rs:
// 1. Inside `impl<'a, W: Write> CetraWriter<'a, W, std::io::Cursor<Vec<u8>>>`:
//    update `pub fn new(...)` to delegate directly to
//    `Self::new_with_borrowed_pack(out, schema, options, pack_builder)`.
// 2. Inside `impl<'a, W: Write, PW: Write> CetraWriter<'a, W, PW>`:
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
```

```rust
// crates/format/src/arrow/writer.rs (#[cfg(all(feature = "arrow", feature = "write"))]):
use std::io::Write;
use std::sync::Arc;
use arrow_array::RecordBatch;
use arrow_schema::SchemaRef;
use crate::codec::WriteProfile;
use crate::error::FormatError;
use crate::payload::pack::ChunkPackBuilder;
use crate::reader::CetraFileMeta;
use crate::types::FormatSchema;
use crate::writer::{CetraWriter, EmbeddedPackOptions, PackMode, WriteOptions, WriteStats};

/// Tuning parameters for automatic `ExternalPayload` column detection in [`ArrowCetraWriter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayloadHeuristicConfig {
    /// Maximum rows to buffer/sample before finalizing `payload_cols` (default: `4_096`; `0` disables this limit).
    pub sample_rows: usize,
    /// Maximum decoded bytes (`DecodedBatch::memory_bytes()`) to buffer/sample before finalizing
    /// `payload_cols` (default: `4 * 1024 * 1024`; `0` disables this limit).
    /// When both `sample_rows == 0` and `sample_bytes == 0`, no sampling occurs and the writer
    /// initializes eagerly with `include` only.
    pub sample_bytes: usize,
    /// Promote an eligible `Utf8`/`Binary` column or shredded struct leaf when mean non-null byte
    /// length `>= min_mean_bytes` (default: `512`).
    pub min_mean_bytes: usize,
    /// Long-tail promotion: also promote when max non-null byte length `>= min_max_bytes` AND
    /// mean non-null byte length `>= min_long_tail_mean_bytes` (default: `2_048` / `128`).
    pub min_max_bytes: usize,
    /// Minimum mean non-null byte length paired with `min_max_bytes` (default: `128`).
    pub min_long_tail_mean_bytes: usize,
    /// Minimum non-null values observed before auto-promotion triggers (default: `1`; always
    /// requires at least `1` non-null value even if set to `0`).
    pub min_sampled_non_null: usize,
    /// Also inspect shredded `Struct` and `List<...<Struct>>` `Utf8`/`Binary` leaves via dotted paths
    /// such as `"messages.content"` (default: `true`).
    pub include_nested_struct_leaves: bool,
    /// In `WriteProfile::L1Compact`, automatically add resolved `Utf8` payload columns (both
    /// `include` and auto-promoted) to `narrow_trigram_cols` so inline-payload substring searches
    /// stay indexed (default: `true`).
    pub auto_narrow_trigram: bool,
}

impl Default for PayloadHeuristicConfig {
    fn default() -> Self {
        Self {
            sample_rows: 4_096,
            sample_bytes: 4 * 1024 * 1024,
            min_mean_bytes: 512,
            min_max_bytes: 2_048,
            min_long_tail_mean_bytes: 128,
            min_sampled_non_null: 1,
            include_nested_struct_leaves: true,
            auto_narrow_trigram: true,
        }
    }
}

/// Controls how [`ArrowCetraWriter`] selects `ExternalPayload` columns (overwriting `write.payload_cols`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PayloadColumnPolicy {
    /// Sample initial batch(es) and auto-promote eligible `Utf8`/`Binary` top-level columns and
    /// shredded `Struct`/`List<...<Struct>>` leaves, honoring explicit `include` (always promoted
    /// if eligible) and `exclude` (never auto-promoted; matches exact top-level names, exact
    /// dotted leaf paths, and struct prefixes so `"messages"` excludes `"messages.*"` and
    /// `"messages.meta"` excludes `"messages.meta.*"`).
    Auto {
        config: PayloadHeuristicConfig,
        include: Vec<String>,
        exclude: Vec<String>,
    },
    /// Promote only these exact column names or dotted shredded-struct leaf paths (no sampling).
    Explicit(Vec<String>),
    /// Disable `ExternalPayload` promotion (no sampling).
    None,
}

impl PayloadColumnPolicy {
    pub fn auto() -> Self;
    pub fn auto_with_config(config: PayloadHeuristicConfig) -> Self;
    pub fn explicit(cols: impl IntoIterator<Item = impl Into<String>>) -> Self;
    pub fn none() -> Self;
}
impl Default for PayloadColumnPolicy {
    fn default() -> Self { Self::auto() }
}

/// Configuration for [`ArrowCetraWriter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrowWriteOptions {
    /// Underlying [`WriteOptions`]. Defaults to `PackMode::Embedded(EmbeddedPackOptions::default())`
    /// for `WriteProfile::L1Compact` and `PackMode::LocalL0` for `WriteProfile::L0Fast`.
    pub write: WriteOptions,
    /// Payload-column selection policy (default: `PayloadColumnPolicy::auto()`).
    pub payload_policy: PayloadColumnPolicy,
    /// When `true` (default), encodes `schema` via [`encode_arrow_schema_ipc`] and stores it in
    /// `write.arrow_schema_ipc` (`FLAG_HAS_ARROW_SCHEMA`). When `false`, sets `write.arrow_schema_ipc = None`.
    pub write_arrow_schema_ipc: bool,
}

impl ArrowWriteOptions {
    /// Creates options for `profile`: `L1Compact` uses `PackMode::Embedded(EmbeddedPackOptions::default())`
    /// (single-file self-contained `.cetra` default); `L0Fast` uses `PackMode::LocalL0`.
    pub fn new(profile: WriteProfile) -> Self;
    pub fn with_pack_mode(mut self, pack_mode: PackMode) -> Self;
    pub fn with_payload_policy(mut self, policy: PayloadColumnPolicy) -> Self;
    pub fn with_arrow_schema_ipc(mut self, enabled: bool) -> Self;
}
impl Default for ArrowWriteOptions {
    fn default() -> Self { Self::new(WriteProfile::L1Compact) }
}

/// Streaming Arrow [`RecordBatch`] writer wrapping [`CetraWriter`] (non-`Seek` `W: Write`).
/// Manual privacy-safe `fmt::Debug` (logs `state`, `num_columns`, `buffered_batches`,
/// `sampled_rows`, `sampled_bytes` — NEVER payload text or bytes!).
pub struct ArrowCetraWriter<'a, W: Write, PW: Write = std::io::Cursor<Vec<u8>>> { ... }

impl<'a, W: Write> ArrowCetraWriter<'a, W, std::io::Cursor<Vec<u8>>> {
    pub fn new(
        out: W,
        schema: SchemaRef,
        options: ArrowWriteOptions,
        pack_builder: Option<&'a mut ChunkPackBuilder>,
    ) -> Result<Self, FormatError>;
}

impl<W: Write, PW: Write> ArrowCetraWriter<'static, W, PW> {
    pub fn new_with_owned_pack(
        out: W,
        schema: SchemaRef,
        options: ArrowWriteOptions,
        pack: Option<ChunkPackBuilder<PW>>,
    ) -> Result<Self, FormatError>;
}

impl<'a, W: Write, PW: Write> ArrowCetraWriter<'a, W, PW> {
    /// Sets or updates the external `.ctpk` `pack_id` recorded in `FileSchemaMeta` (matching
    /// [`CetraWriter::set_pack_id`]; no-op if the writer is in the `Failed` state).
    pub fn set_pack_id(&mut self, pack_id: [u8; 16]);
    pub fn schema(&self) -> &SchemaRef;
    pub fn format_schema(&self) -> &Arc<FormatSchema>;
    /// Returns the resolved `payload_cols` once the inner [`CetraWriter`] has been initialized
    /// (`None` while still sampling or if `Failed`).
    pub fn resolved_payload_cols(&self) -> Option<&[String]>;
    pub fn write_batch(&mut self, batch: &RecordBatch) -> Result<(), FormatError>;
    pub fn finish(self) -> Result<WriteStats, FormatError>;
    #[allow(clippy::type_complexity)]
    pub fn finish_into_inner(self) -> Result<(W, WriteStats, Option<ChunkPackBuilder<PW>>), FormatError>;
    #[allow(clippy::type_complexity)]
    pub fn finish_with_meta(self) -> Result<(W, WriteStats, CetraFileMeta, Option<ChunkPackBuilder<PW>>), FormatError>;
}
```

### Steps
1. **`crates/format/src/writer/mod.rs`:**
   - Add `pub(crate) fn new_with_borrowed_pack` on `impl<'a, W: Write, PW: Write> CetraWriter<'a, W, PW>` delegating to `Self::new_inner(out, schema, options, pack_builder.map(PackBuilderTarget::Borrowed))`, and update `CetraWriter::new` (`crates/format/src/writer/mod.rs:662-674`) to delegate directly to `Self::new_with_borrowed_pack(out, schema, options, pack_builder)` (giving `new_with_borrowed_pack` a live non-test caller even when `feature = "arrow"` is disabled, avoiding `dead_code` warnings on default-feature builds!).
2. **State machine & eager validation in `crates/format/src/arrow/writer.rs`:**
   - Private `enum PackTarget<'a, PW: Write> { Borrowed(&'a mut ChunkPackBuilder<PW>), Owned(Box<ChunkPackBuilder<PW>>) }` and helper `construct_cetra_writer(out, schema, options, pack_target) -> Result<CetraWriter<'a, W, PW>, FormatError>`:
     * `Some(PackTarget::Borrowed(pb))` -> `CetraWriter::new_with_borrowed_pack(out, schema, options, Some(pb))`
     * `Some(PackTarget::Owned(pb))` -> `CetraWriter::new_with_owned_pack_scoped(out, schema, options, Some(*pb))` (generic in `'a`, so no `PW: 'static` bound is needed)
     * `None` -> `CetraWriter::new_with_borrowed_pack(out, schema, options, None)`
   - Private `enum WriterState<'a, W: Write, PW: Write>`:
     * `Sampling(Box<SamplingState<'a, W, PW>>)` — holds `out`, `pack_target`, `write_options: WriteOptions`, `config: PayloadHeuristicConfig`, `include: Vec<String>`, `utf8_paths: HashSet<String>`, `candidates: Vec<SamplingCandidate>`, `stats: Vec<LeafStats>`, `buffered: Vec<DecodedBatch>`, `sampled_rows: usize`, `sampled_bytes: usize`, `pack_id_override: Option<[u8; 16]>`.
     * `Writing { writer: CetraWriter<'a, W, PW>, resolved_payload_cols: Vec<String> }`.
     * `Failed` (poisoned sentinel state entered via `std::mem::replace` during `flush_sampling_to_writer` so a failed `CetraWriter` construction or mid-drain write error never panics or leaves partial state: in `Failed`, `write_batch`/`finish*` return `Err(FormatError::Corrupt { reason: "arrow writer used after flush failure" })`, `resolved_payload_cols()` returns `None`, `set_pack_id` is a no-op, and `Debug` logs `state: "Failed"`).
   - Eager validation in `new_inner(out, schema, mut options, pack_target)`:
     1. `let format_schema = Arc::new(arrow_schema_to_format(schema.as_ref())?);`
     2. If `format_schema.is_empty()`: return `Err(FormatError::SchemaMismatch { reason: "schema must contain at least one field" })`.
     3. Set `options.write.arrow_schema_ipc`: if `options.write_arrow_schema_ipc` is `true`, set `Some(encode_arrow_schema_ipc(schema.as_ref())?)`; if `false`, set `None` (clearing any pre-populated bytes).
     4. Validate `options.write` invariants eagerly (mirroring `CetraWriter::new_inner` lines 726–783 AND `new_with_owned_pack` lines 688–698): `row_group_size`, `max_row_group_bytes`, `mini_block_size`, `sort_cols` bounds & uniqueness, `L0Fast` + `Embedded`, `LocalL0` + `pack_target.is_some()`, `Embedded` + (`pack_target.is_some()` || `!pack_paths.is_empty()`), `validate_relative_pack_path` on every `pack_paths` entry, and for `Some(PackTarget::Owned(ref p))`: if `options.write.pack_id` is `None`, set `Some(p.pack_id())`; if `Some(id)` and `id != p.pack_id()`, return `Err(FormatError::SchemaMismatch { reason: "WriteOptions::pack_id does not match owned ChunkPackBuilder::pack_id" })`.
     5. Dispatch on `options.payload_policy`:
        - `Explicit(cols)`: deduplicate `cols` preserving order -> set `options.write.payload_cols = cols.clone()`, construct `CetraWriter` eagerly via `construct_cetra_writer`, return `WriterState::Writing { writer, resolved_payload_cols: cols }`.
        - `None`: `options.write.payload_cols.clear()`, construct `CetraWriter` eagerly, return `WriterState::Writing { writer, resolved_payload_cols: Vec::new() }`.
        - `Auto { config, include, exclude }`:
          * Deduplicate `include` preserving order. Collect blocked top-level names from `options.write.sort_cols` (by index), `options.write.bloom_cols`, and `options.write.hot_bloom_col`.
          * **Eagerly validate `include` against blocked sort/bloom/hot_bloom top-level columns:** for each name in `include`, if `format_schema.index_of(name)` is `Some(idx)` with `matches!(format_schema.fields()[idx].data_type, PhysicalType::Utf8 | PhysicalType::Binary)` and `name` is in `sort_cols`/`bloom_cols`/`hot_bloom_col`, return `Err(FormatError::SchemaMismatch { .. })` immediately (matching `CetraWriter::new_inner` lines 898–937!).
          * Discover eligible auto-sampling candidates (skipping any column/leaf already in `include`, blocked by `sort_cols`/`bloom_cols`/`hot_bloom_col`, or matched by `exclude`):
            - Top-level `Utf8` / `Binary` columns.
            - If `config.include_nested_struct_leaves`: peel any chain of `PhysicalType::List(...)` around `PhysicalType::Struct(struct_fields)` (matching `writer/mod.rs`'s `peel_shredded_struct_type` — never peeling `FixedSizeList` or `Map`!), recursively walking child `Struct`/`List<...<Struct>>` fields, checking `exclude` against every intermediate struct prefix (both top-level struct column names like `"messages"` and nested struct prefixes like `"messages.tool_calls"` BEFORE recursing into children, so excluding any struct prefix excludes all descendants!), skipping any exact dotted path in `exclude` or `include`, and skipping any dotted path where `format_schema.index_of(&dotted_path).is_some()` (avoiding top-level shadowing per `writer/mod.rs:875`!).
          * Also collect `utf8_paths: HashSet<String>` of all eligible `Utf8` top-level and unshadowed shredded-struct leaf paths (always walking shredded structs even when `config.include_nested_struct_leaves == false`, so explicit `include` entries for shredded `Utf8` leaves still receive `auto_narrow_trigram`). Like `WriteOptions::payload_cols` and `Explicit`, deduplicated `include` entries are passed through verbatim to `resolved_payload_cols()` and `write_options.payload_cols` (where `CetraWriter` silently ignores unknown, non-`Utf8`/non-`Binary`, or top-level-shadowed dotted names).
          * If `candidates.is_empty()` OR (`config.sample_rows == 0 && config.sample_bytes == 0`): overwrite `options.write.payload_cols = include.clone()`, apply a shared helper that adds matching `Utf8` entries in `include` (`utf8_paths.contains(p)`) to `options.write.narrow_trigram_cols` if not already present (when `config.auto_narrow_trigram && options.write.profile == WriteProfile::L1Compact`), construct `CetraWriter` eagerly via `construct_cetra_writer`, and return `WriterState::Writing { writer, resolved_payload_cols: include }`!
          * Otherwise enter `WriterState::Sampling(...)` storing `write_options: options.write`, `utf8_paths`, etc.
3. **Implement `write_batch`, parent-validity-aware sampling, & `flush_sampling_to_writer` in `crates/format/src/arrow/writer.rs`:**
   - **`write_batch(&mut self, batch: &RecordBatch)` (exact numbered order):**
     1. If `matches!(self.state, WriterState::Failed)`: return `Err(FormatError::Corrupt { reason: "arrow writer used after flush failure" })`.
     2. Validate incoming Arrow schema matches `self.schema` structurally (same field count and every `(bf, sf)` has `bf.name() == sf.name() && bf.data_type() == sf.data_type() && bf.is_nullable() == sf.is_nullable()`, else `Err(FormatError::SchemaMismatch { reason: "record batch Arrow schema does not match writer schema" })`).
     3. Convert `let decoded = record_batch_to_decoded_batch(batch, &self.format_schema)?;`.
     4. If `batch.num_rows() == 0`: return `Ok(())`.
     5. If `WriterState::Writing { writer, .. }`: return `writer.write_batch(&decoded)`.
     6. If `WriterState::Sampling(s)`:
        - For each `(cand, st)` in `s.candidates.iter().zip(s.stats.iter_mut())`: fetch `let Some(col) = decoded.column(cand.root_col) else { return Err(FormatError::InvalidBatch { reason: "candidate column index out of bounds" }); };` and call `walk_shredded_struct_column(col, &cand.steps, None, st)?`.
        - Update `s.sampled_rows = s.sampled_rows.saturating_add(batch.num_rows())` and `s.sampled_bytes = s.sampled_bytes.saturating_add(decoded.memory_bytes())`.
        - Push `decoded` to `s.buffered`.
        - If `(s.config.sample_rows > 0 && s.sampled_rows >= s.config.sample_rows) || (s.config.sample_bytes > 0 && s.sampled_bytes >= s.config.sample_bytes)`: call `self.flush_sampling_to_writer()?`.
        - Return `Ok(())`.
   - **Parent-validity-aware sampling helpers (`-> Result<(), FormatError>`):**
     * `walk_shredded_struct_column(col: &DecodedColumn, steps: &[StructStep], active: Option<&Bitmap>, stats: &mut LeafStats) -> Result<(), FormatError>`:
       - Short-circuit `DecodedColumn::Const { value, len }` when `len == 0 || matches!(value, ScalarValue::Null(_))` -> return `Ok(())` in O(1) without materializing!
       - If `steps.is_empty()`: call `accumulate_column_stats(col, active, stats)` and return `Ok(())`.
       - Otherwise unwrap `DecodedColumn::Flat(f)` (or materialize `Const`/`Dict`/`Rle` via `col.materialize()?`):
         * `StructStep::List`: match `f.data()` as `DecodedFlat::List { offsets, values, .. }`:
           - If `active.is_none() && f.nulls().is_none()`: recurse with `active = None` (zero-alloc fast path!).
           - Otherwise build `child_active: Bitmap` of length `values.len()` setting bits `offsets[r]..offsets[r+1]` to `true` iff `active.is_none_or(|bm| bm.get(r)) && !f.is_null(r)`, and recurse with `Some(&child_active)`.
         * `StructStep::Field(field_idx)`: match `f.data()` as `DecodedFlat::Struct { columns, .. }`:
           - Intersect `active` with `f.nulls()` (`(Some(a), Some(b)) => Some(a.and(b)?)`, `(Some(a), None) => Some(a.clone())`, `(None, Some(b)) => Some(b.clone())`, `(None, None) => None`) and recurse on `&columns[*field_idx]`.
     * `accumulate_column_stats(col: &DecodedColumn, active: Option<&Bitmap>, stats: &mut LeafStats)`:
       - `Flat(f)`: for `Utf8Raw`/`Utf8`/`Binary`, iterate `row in 0..f.len()` skipping `!active.is_none_or(|bm| bm.get(row)) || f.is_null(row)`, updating `non_null_count += 1`, `total_bytes = total_bytes.saturating_add(byte_len as u64)`, `max_bytes = max_bytes.max(byte_len)`.
       - `Const { value, len }`: if `len > 0` and `ScalarValue::Utf8(s)` / `Binary(b)`, compute `cnt = active.map_or(len, Bitmap::count_ones) as u64`; if `cnt > 0`, add `cnt` (`saturating_add`), `cnt.saturating_mul(byte_len as u64)` (`saturating_add`), `max_bytes = max_bytes.max(byte_len)`.
       - `Dict(d)`: iterate `row in 0..d.len()` skipping inactive rows (`!active.is_none_or(|bm| bm.get(row)) || d.is_null(row)`), look up `d.codes()[row] as usize` byte length in `d.values()`.
       - `Rle(rle)`: track `let mut prev = 0usize;`; for each `(run_idx, &end)` in `rle.run_ends().iter().enumerate()`: let `end = end as usize`; if `!rle.values().is_null(run_idx)`: compute `cnt = active.map_or(end.saturating_sub(prev), |bm| (prev..end).filter(|&r| bm.get(r)).count()) as u64`; **only if `cnt > 0`**, look up byte length of `run_idx` and update `non_null_count` (`saturating_add(cnt)`), `total_bytes` (`saturating_add(cnt.saturating_mul(byte_len as u64))`), and `max_bytes = max_bytes.max(byte_len)`; always advance `prev = end` at the end of every run (including null runs).
   - **Promotion rule & `flush_sampling_to_writer(&mut self) -> Result<(), FormatError>`:**
     * Replace `self.state` with `WriterState::Failed` via `std::mem::replace`.
     * Resolve `payload_cols`: start with `s.include`; for each candidate `(cand, st)` promote if `st.non_null_count > 0 && st.non_null_count >= s.config.min_sampled_non_null as u64`: compute `let mean: u64 = st.total_bytes / st.non_null_count;` (zero div-by-zero, zero 32-bit truncation!), if `mean >= s.config.min_mean_bytes as u64 || (st.max_bytes >= s.config.min_max_bytes && mean >= s.config.min_long_tail_mean_bytes as u64)` and `!payload_cols.contains(&cand.path)`, push `cand.path.clone()`.
     * Overwrite `s.write_options.payload_cols = payload_cols.clone()`.
     * If `s.config.auto_narrow_trigram && s.write_options.profile == WriteProfile::L1Compact`: for each `p` in `&payload_cols` where `s.utf8_paths.contains(p)`, push `p.clone()` to `s.write_options.narrow_trigram_cols` if not already present.
     * Construct `let mut writer = construct_cetra_writer(s.out, Arc::clone(&self.format_schema), s.write_options, s.pack_target)?;`.
     * If `let Some(pid) = s.pack_id_override { writer.set_pack_id(pid); }`.
     * Drain `for batch in s.buffered { writer.write_batch(&batch)?; }`.
     * Install `self.state = WriterState::Writing { writer, resolved_payload_cols: payload_cols }; Ok(())`.
   - **`set_pack_id(&mut self, pack_id)`:** in `Sampling(s)` sets `s.pack_id_override = Some(pack_id)`; in `Writing { writer, .. }` calls `writer.set_pack_id(pack_id)`; in `Failed` is a no-op.
   - **`finish` / `finish_into_inner` / `finish_with_meta`:** if `Sampling`, call `self.flush_sampling_to_writer()?` first (handling 0-row files cleanly!); if `Failed`, return `Err(FormatError::Corrupt { reason: "arrow writer used after flush failure" })`; else delegate to `writer.finish*()`.
4. **Wire exports in `crates/format/src/arrow/mod.rs` and `crates/format/src/lib.rs`.**

### Tests
- `arrow::writer::tests::arrow_cetra_writer_embedded_default_auto_heuristics_and_round_trip` (`#[tokio::test]`):
  - **Default embedded single-file + Auto heuristics:** writes an Arrow `RecordBatch` stream with short ID/role columns (`"id"`, `"status"`), a long top-level text column (`"prompt"`, mean > 512 B), a long-tail text column (`"stderr"`, mostly short `"ok"` with a 4 KiB traceback, mean >= 128 B), a long `Binary` blob column (`"blob"`, mean > 512 B), a `Dictionary(Int8, Utf8)` / `RunEndEncoded(Int32, Utf8)` long text column, and a nested `List<Struct<role: Utf8, content: Utf8View>>` column (`"messages"`, where `"messages.role"` is short and `"messages.content"` is > 1 KiB).
  - Verifies `resolved_payload_cols()` auto-promotes the long columns & `"messages.content"` while NOT promoting `"id"`, `"status"`, or `"messages.role"`, writes an embedded `.ctpk` (`stats.embedded_pack_bytes > 0`, `meta.has_embedded_pack() == true`), emits `arrow_schema_ipc`, and round-trips identically through BOTH `ArrowCetraReader` AND `AsyncArrowCetraReader` (including `ILIKE` substring search on both `"prompt"` and `"messages.content"`!).
  - **Lazy flush mid-stream (`sample_rows` AND `sample_bytes`):** verifies with `sample_rows = 4, sample_bytes = 0` across 3 batches of 3 rows that `resolved_payload_cols()` is `None` after batch 1 and `Some(...)` after batch 2; verifies with `sample_rows = 0, sample_bytes = 1_024` that byte-threshold flush triggers mid-stream; verifies `sample_rows = 0, sample_bytes = 0` initializes eagerly!
  - **Null parent masking (flat + RLE) & `min_sampled_non_null == 0`:** verifies a `Struct` / `List<Struct>` with null parent rows hiding 4 KiB masked-out strings (both flat `Utf8` AND `RunEndEncoded(Int32, Utf8)` child runs) does NOT falsely promote the child column (neither mean nor `max_bytes` long-tail), and `min_sampled_non_null = 0` on an all-null column does NOT panic!
  - **`sort_cols`/`bloom_cols`/`hot_bloom_col` & `exclude`/`include` overrides:** verifies `Auto` excludes a long column in `bloom_cols` / `hot_bloom_col` / `sort_cols` / `exclude` (including parent struct name `"messages"` AND nested struct prefix `"messages.meta"` excluding `"messages.meta.*"`), eagerly rejects `Auto { include: ["id"], .. }` when `"id"` is in `bloom_cols`, promotes a short column in `include`, and ignores top-level-shadowed dotted leaf paths (`"a.b"` top-level column alongside struct `"a"` with child `"b"`).
  - **`Explicit`, `None`, `External` pack (`new` with `&mut ChunkPackBuilder` and `new_with_owned_pack` including `pack_id` mismatch eager check & `set_pack_id`), `L0Fast`, `write_arrow_schema_ipc = false` (clearing pre-populated `options.write.arrow_schema_ipc`), 0-row file (`finish()` with 0 `write_batch` calls), and empty batch while `Sampling`:** verifies every mode produces a valid `.cetra` file readable by `ArrowCetraReader`, and `PackMode::Embedded` with 0 payload chunks omits the embedded pack (`embedded_pack_bytes == 0`, `!meta.has_embedded_pack()`).
  - **Eager validation, poisoning, & error paths:** 0-column schema -> `SchemaMismatch` on `new`; `L0Fast` + `PackMode::Embedded` -> `SchemaMismatch` on `new`; Arrow logical type mismatch (`Decimal128` batch into `Decimal32` writer) on `write_batch` (even while `Sampling`) -> immediate `SchemaMismatch`; failing `Write` sink on `flush_sampling_to_writer` transitions to `Failed` so subsequent `write_batch` and `finish` return `Err(FormatError::Corrupt { .. })` without panicking; privacy-safe `Debug` never prints payload strings.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --all-features --no-fail-fast`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`
- `just deny-policy` (or `cargo deny --offline check bans licenses sources`)

### Commit
`feat(format): add ArrowCetraWriter with embedded pack default and automatic payload heuristics`

---

## Implementation amendments

Recorded after implementation (commits `4485a70`, `d604554`, `61eb11c`, `ffae083` on `cf/m2b-pack-machines-and-steppers`).

### Phase 2d-2.1
- An Arrow schema stored with `Timestamp(u, Some(""))` reads back as `Timestamp(u, None)`: the IPC encoding canonicalizes the empty time zone (2d-1, `User M2d Types & Errors`), so the reader's schema differs from the writer's input for that field.
- `map_projections` validation in `take_rows_with_hooks` uses the `FormatSchema` (`index_of`, `is_map_utf8`), the same check `CetraReader` uses.
- The post-decode conversion-failure tests store an `Interval` column with non-zero days under an IPC schema declaring `Interval(YearMonth)`: compatible schemas, and the conversion fails with `Overflow` after the inner reader grew the budget.

### Phase 2d-2.2
- A missing object fails `open_object_store` with `FormatError::Corrupt { reason: "object not found" }` (the 2c-2 `ObjectStoreRangeReader` mapping); there is no `NotFound` variant.
- On the Cetra-native layout (no `arrow_schema_ipc`) the async results are compared with the sync reader's output, since the canonical schema widens `Decimal32` to `Decimal128`.

### Phase 2d-2.3
- `WriterState::Writing` holds `Box<CetraWriter>` (`clippy::large_enum_variant`).
- The `ArrowCetraWriter` impl blocks have no `PW: 'static` bound. The plan's first draft required it, because `CetraWriter::new_with_owned_pack` lives on `CetraWriter<'static, W, PW>`. The fix moves the body to `pub(crate) CetraWriter::new_with_owned_pack_scoped` on the generic `impl<'a, W: Write, PW: Write> CetraWriter<'a, W, PW>`; `new_with_owned_pack` delegates to it, and `construct_cetra_writer` calls the scoped constructor for an owned pack. The public borrowed constructor is the `Cursor<Vec<u8>>` one, so no caller is restricted.
- A private `peel_struct` mirrors `writer/mod.rs`'s private `peel_shredded_struct_type`.

### Code review (`ffae083`)
- `ArrowCetraScanIter`'s `Iterator::next` returns `None` once the iterator has failed, so `.flatten()` and `filter_map(Result::ok)` terminate; `next_batch` / `next_batch_with_row_ids` still return the sticky `Corrupt` error.
- The option checks shared by `CetraWriter::new_inner` and the Arrow writer's eager validation live in one `pub(crate) fn validate_write_options(schema_len, &WriteOptions, has_pack_builder)` in `writer/mod.rs` (same checks, order and errors). The Arrow writer keeps its own owned-pack `pack_id` check.
- Sampling accumulates a batch's statistics into scratch counters and merges them only when every candidate's walk succeeded.
- The reader tests write payload columns, so the embedded, external (`<uuid>.ctpk`), `FLAG_HAS_PACK_PATHS` and `object_store` cases read chunks from the pack; a missing external pack fails with `MissingPack`. New tests cover a later-batch failure rolling the whole scan back, `set_pack_id` while sampling, a promoted `List<Struct>` leaf with and without `exclude`, and a sink failing while the buffered batches drain.

### Kept as the plan specifies
- `ArrowCetraScanIter` and `AsyncArrowCetraScanStream` mark themselves failed on every error, `Cancelled` included, although the inner `CetraScanIter` could resume after a cancel.
- The Arrow writer enters `Failed` only when the flush at the end of sampling fails; an error from the inner `CetraWriter` afterwards leaves it `Writing`, as `CetraWriter` itself does not poison.
- Using the writer after a failed flush returns `FormatError::Corrupt { reason: "arrow writer used after flush failure" }`.
