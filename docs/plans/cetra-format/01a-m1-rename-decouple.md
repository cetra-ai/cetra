# Milestone 1a Plan — Brand Rename, Decoupled `Apache-2.0` Core, Non-`Seek` Wire, & Generic Layout

Milestone 1a renames Cetra's native columnar format from `cetra-statam` (`.statam`/`.stpk`, `STM0`/`SPK0`) to **`cetra-format`** (`.cetra`/`.ctpk`, `CTR1`/`CPK1`) under `Apache-2.0`, decouples `cetra-format` completely from `cetra-column` behind a safe zero-copy neutral buffer engine (`DecodedColumn`) and its own pure-Rust LZ4 fast encoder (`codec/lz4.rs`), switches `.cetra` and `.ctpk` writers to a unified non-`Seek` static-header / authoritative-postscript streaming contract, drops `<level>-` from deterministic `<uuid>.ctpk` pack paths, removes Cetra-specific wire artifacts (`TableKind`, OTel column lists, hardcoded `"trace_id"`/`"start_time"`), adds `check-format-boundary` and Rust `1.88.0` MSRV CI gates, and passes all M1a in-worktree zero-regression checks.

---

## Prerequisites

- **Base commit:** `origin/main` at `48af0a2` (includes PR #319 Round 10 43k spans/s ingest work, PR #299 bench runbook, and PR #327 pure-Rust safe `lz4.rs` encoder with zero `lzzzz` C dependency).
- **Worktree:** Dedicated git worktree `.claude/worktrees/cf-m1` on branch `cf/m1-cetra-format` (never edit the primary checkout directly).
- **Toolchain:** Workspace pinned Rust (`rust-toolchain.toml` = `1.99.1`), plus Rust `1.88.0` installed via `rustup toolchain install 1.88.0 --profile minimal` for the `cetra-format` MSRV check, plus Miri (`rustup +nightly component add miri`) for the pure-Rust/SIMD gate.

## Read First

1. [00-design.md](00-design.md) — full architecture, decisions `D-CF-1`–`D-CF-9`, Zero-Regression Invariants & Gates (§ 4), and Milestone 1a / 1b split (§ 6).
2. `AGENTS.md` — workspace rules (no compatibility shims, no placeholders, no `unwrap()`/`expect()` outside tests, no payload content in errors/logs, pinned dependency families, `just check-rust`).
3. `docs/mvp-decisions.md` — `D172` (line 227), `D190` (line 245), `D-N-8` (line 664), `D-ST-1`–`D-ST-5` (lines 1190–1194).
4. `docs/spec/03-storage.md` & `docs/spec/05-query.md` — storage object paths, format sections, verification, and `StatamSource`.
5. `crates/column/src/{bitmap.rs, column.rs, types.rs, error.rs, lz4.rs}` — `FixedBytes8`/`FixedBytes16`, `MapData`, `EventsData`, `LinksData`, `Utf8Data`, `Bitmap`, pure-Rust `lz4` encoder.
6. `crates/statam/src/{format.rs, lib.rs, error.rs, gdpr.rs, payload/pack.rs, writer/mod.rs, writer/rg_encode.rs, reader/meta.rs, reader/plan.rs, reader/eval.rs, reader/verify.rs}`.
7. `crates/storage/src/{objects.rs, error.rs, statam_io/mod.rs, statam_io/io.rs, engine/statam_source.rs, engine/metadata_cache.rs, compaction/job.rs, compaction/merge.rs, catalog/committer.rs}`.

---

## What It Is, and What It Is Not

**What works when Milestone 1a is done:**
- `crates/format` (`cetra-format`, `version = "0.1.0"`, `license = "Apache-2.0"`, `publish = true`, explicit `rust-version = "1.88"`) compiles with **zero workspace crate dependencies**, zero `cetra-column` dependency (carrying its own pure-Rust `codec/lz4.rs` with BSD-2-Clause attribution in `NOTICE`), and internal fuzz helpers gated behind `#[doc(hidden)] #[cfg(any(test, fuzzing))]`.
- `cetra-column` stays private (`publish = false`, `MIT`) with safe zero-copy flat-`Vec<u8>` `FixedBytes<N>` storage (`Deref<Target = [[u8; N]]>` via `slice::as_chunks`) and `into_parts()` / `into_words()` movers.
- Cetra storage writes and reads `.cetra` (`CTR1`/`1RTC`) and `.ctpk` (`CPK1`/`1KPC`) with deterministic `<parent_dir>/<pack_uuidv7>.ctpk` pack paths (no `<level>-` prefix), zero-copy `cetra-format ↔ cetra-column` conversion in `crates/storage/src/format_io/convert.rs` (including zero-copy `write_owned` on flush and compaction), and `spans`/`traces`/`scores` layout presets in `crates/storage/src/format_io/presets.rs`.
- Both `CetraWriter` and `ChunkPackBuilder` stream to any `W: Write` (no `Seek`), with static header flags cross-checked against authoritative postscript flags.
- `TableKind` and all 8 OTel column lists are removed from `crates/format`, replaced by generic `LayoutHints`, explicit `TimeRange::column`, schema-evolution `expected_schema` verification, and `Option<WriteOptions>` on streaming GDPR rewrite.
- `just check-rust` (including `just check-format-boundary`), `just check-format-msrv` (Rust `1.88.0`), Miri (on pure-Rust/SIMD modules), fuzz replay (`cetra_file`), and in-workspace `STATAM_BENCH_SCALE=full` `cetra_bench` all pass with zero regression.

**What is out of scope (and where it goes):**
- Single-file embedded `.ctpk` packs + temp-file staging (`tempfile`) + optional explicit external pack-path table (`FLAG_HAS_PACK_PATHS`) → **Milestone 1b** (planned directly against the post-M1a decoupled `crates/format` codebase).
- Native Arrow physical types (`Int8/16/32`, `UInt8/16/32/64`, `Float16/32`, `Decimal256`, `Date64`, `Time32/64`, `Timestamp(unit, tz)`, `Duration`, `FixedSizeBinary(N)`, `FixedSizeList`, general `Map(K, V)`) + optional Arrow logical schema metadata (`FLAG_HAS_ARROW_SCHEMA`) → **Milestone 1b**.
- `Struct` and recursive `List<Struct<...>>` shredding + `CR01` nested paths + `Events`/`Links` migration off legacy tags `14`/`15` → **Milestone 1b**.
- External `docs/research/statam/bench/` (`strata-src`) update and `big-server-vm` 120 s sustained ingest A/B gate → **end of Milestone 1b**.
- Public Arrow `RecordBatch` API, Sans-I/O async/WASM drivers, and wire `v1` freeze → **Milestone 2**.
- Standalone CLI, lightweight `cetra format`, Python, DuckDB, DataFusion, WASM, and `cetra.sh/format` → **Milestones 3–8**.

---

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D-CF-1** | Unified brand & wire identity: `.cetra` (`CTR1`/`1RTC`), `.ctpk` (`CPK1`/`1KPC`), crate `cetra-format`. Inner section magics (`SB`, `PF`, `BF01`, `BF02`, `DT01`, `TS03`, `PB02`, `EB01`, `CR01`, `NT01`) remain unchanged. |
| **D-CF-2** | Monorepo `cetra-ai/cetra`; `crates/format` in root workspace, future bindings in excluded `bindings/*`. |
| **D-CF-3** | `cetra-format` is `Apache-2.0` (`publish = true`, MSRV `1.88`, zero workspace deps); `cetra-column` stays private `MIT` (`publish = false`). |
| **D-CF-4** | Deterministic external `<parent_dir>/<pack_uuidv7>.ctpk` (no `<level>-` prefix) and unified non-`Seek` static-header / authoritative-postscript contract across `.cetra` and `.ctpk`. *(Embedded `.ctpk` and `FLAG_HAS_PACK_PATHS` arrive in M1b.)* |
| **D-CF-5** | Decoupled neutral `DecodedColumn` (`Flat`/`Const`/`Dict`/`Rle`) engine with safe flat `Vec<u8>` fixed-size binaries (`slice::as_chunks`), single-pass safe UTF-8 (`RawUtf8Buffer`), and generic `WriteOptions` layout hints (no `TableKind` or hardcoded OTel lists). *(New Arrow physical types and `List<Struct>` shredding arrive in M1b.)* |
| **D-CF-9** | Built on post-PR-#319/#327 `main`; wire `v1` stays `v1-draft` through M1a/M1b and freezes at the end of M2. |
| **D-ST-1..5** | Amended in M1a to reflect `cetra-format` / `.cetra` / `.ctpk` rename, `<pack_id>.ctpk` path (no `<level>-`), and zero `arrow` in default-feature `cetra-cli`. |

---

## Versions

No new dependencies are added in Milestone 1a (LZ4 fast encoding uses pure-Rust `codec/lz4.rs` copied from `crates/column/src/lz4.rs` from PR #327; `tempfile` for embedded-pack staging arrives in Milestone 1b; `arrow-*`, `object_store`, and `ruzstd` arrive in Milestone 2).

---

## Phase Dependency Graph

```mermaid
flowchart TD
    P1["Phase 1.1<br/>cetra-column: FixedBytes&lt;N&gt;<br/>&amp; zero-copy into_parts/into_words"]
    P2["Phase 1.2<br/>Rename crates/statam → crates/format<br/>.cetra/.ctpk, CTR1/CPK1, &lt;uuid&gt;.ctpk, Apache-2.0"]
    P3["Phase 1.3<br/>Neutral core modules in crates/format<br/>+ storage format_io/convert.rs"]
    P4A["Phase 1.4a<br/>Migrate Bitmap, CancelFlag, MemoryBudget,<br/>&amp; GlobalPool across format + storage"]
    P4B["Phase 1.4b<br/>Migrate PhysicalType/Schema/DecodedBatch + lz4.rs,<br/>drop cetra-column dep from cetra-format"]
    P5["Phase 1.5<br/>Unified non-Seek static-header /<br/>authoritative-postscript (.cetra &amp; .ctpk)"]
    P6["Phase 1.6<br/>Remove TableKind &amp; OTel hardcodes<br/>Generic layout hints, TimeRange col, GDPR opts"]
    P7["Phase 1.7<br/>Docs, specs, roadmap, decisions, AGENTS.md,<br/>CI MSRV/boundary guards &amp; M1a gates"]

    P1 --> P2 --> P3 --> P4A --> P4B --> P5 --> P6 --> P7
```

All 8 phases run sequentially in `.claude/worktrees/cf-m1` (each leaves the workspace compiling green with `just check-rust` / targeted tests passing and one clean commit).

---

## Phase 1.1 — Safe Zero-Copy `FixedBytes<N>` & Buffer Movers in `cetra-column`

**Goal:** Replace `Vec<[u8; 8]>`/`Vec<[u8; 16]>` in `cetra-column`'s `FlatData` and `LinksData` with flat-`Vec<u8>` `FixedBytes<N>` (safe `Deref<Target = [[u8; N]]>` via `slice::as_chunks`) and add `into_words`/`into_parts` zero-copy movers so `cetra-format` and `cetra-column` share buffers with zero copies under `unsafe_code = "forbid"`.

### Edit
- `crates/column/src/bitmap.rs`
- `crates/column/src/column.rs`
- `crates/column/src/frame.rs`
- `crates/column/src/fuzz_entry.rs`
- `crates/column/src/lib.rs`
- `crates/core/src/batch.rs`
- `crates/query/src/{eval.rs, fn_string.rs, encode/mod.rs, exec/sort_key.rs, exec/sort_window.rs, exec/hash_join.rs, exec/hash_agg.rs, tombstone.rs, sql/optimize.rs, fuzz_entry.rs}`
- `crates/storage/src/{anchor.rs, compaction/job.rs, compaction/merge.rs, compaction/rewrite.rs, crash_tests.rs, dedup.rs, engine/mod.rs, engine/parquet_export.rs, engine/traces_source.rs, golden_tests/dump.rs, partials.rs, reads/cursor.rs, reads/deletions.rs, reads/experiments.rs, reads/targets.rs, reads/traces.rs, statam_io/mod.rs, test_support.rs}`
- `crates/storage/tests/it/crash.rs`
- `crates/server/src/api/convert.rs`
- `crates/statam/src/{codec/dict.rs, codec/mod.rs, codec/nested.rs, codec/numeric.rs, codec/zonemap.rs, fuzz_entry.rs, gdpr.rs, reader/eval.rs, reader/stream.rs, reader/tests.rs, reader/verify.rs, writer/concat.rs, writer/rg_encode.rs, writer/tests.rs}`
- `crates/statam/tests/statam_bench/schema.rs`

*(Note: `Batch::into_parts` already exists at `crates/column/src/batch.rs:241`. `crates/column/src/lib.rs:4` enables `#![warn(missing_docs)]` — every new `pub` item MUST have a `///` doc comment.)*

### Contracts

```rust
// crates/column/src/column.rs

/// Contiguous flat-byte storage for fixed-width `N`-byte values (`bytes.len() % N == 0`).
///
/// Derefs safely to `&[[u8; N]]` via `slice::as_chunks` (zero `unsafe`) and converts
/// zero-copy to/from `Vec<u8>`.
#[derive(Clone, PartialEq, Eq)]
pub struct FixedBytes<const N: usize> {
    bytes: Vec<u8>,
}

impl<const N: usize> Default for FixedBytes<N> {
    fn default() -> Self { Self::new() }
}

impl<const N: usize> fmt::Debug for FixedBytes<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FixedBytes")
            .field("width", &N)
            .field("len", &self.len())
            .finish()
    }
}

impl<const N: usize> FixedBytes<N> {
    /// Creates an empty fixed-bytes buffer.
    pub const fn new() -> Self {
        const { assert!(N > 0, "FixedBytes width must be > 0"); }
        Self { bytes: Vec::new() }
    }
    /// Creates an empty buffer pre-allocated for `count` fixed-width entries.
    pub fn with_capacity(count: usize) -> Self {
        const { assert!(N > 0, "FixedBytes width must be > 0"); }
        Self { bytes: Vec::with_capacity(count.saturating_mul(N)) }
    }
    /// Wraps raw flat bytes zero-copy, rejecting lengths not divisible by `N`.
    pub fn try_from_bytes(bytes: Vec<u8>) -> Result<Self, ColumnError> {
        const { assert!(N > 0, "FixedBytes width must be > 0"); }
        if !bytes.len().is_multiple_of(N) {
            return Err(ColumnError::InvalidBatch {
                reason: "fixed-bytes length is not a multiple of width",
            });
        }
        Ok(Self { bytes })
    }
    /// Copies a slice of `[u8; N]` chunks into contiguous flat storage.
    pub fn from_chunks(chunks: &[[u8; N]]) -> Self {
        const { assert!(N > 0, "FixedBytes width must be > 0"); }
        Self { bytes: chunks.as_flattened().to_vec() }
    }
    /// Appends one `N`-byte value.
    pub fn push(&mut self, value: [u8; N]) { self.bytes.extend_from_slice(&value); }
    /// Appends a slice of `N`-byte values.
    pub fn extend_from_chunks(&mut self, chunks: &[[u8; N]]) {
        self.bytes.extend_from_slice(chunks.as_flattened());
    }
    /// Underlying flat byte slice.
    pub fn as_bytes(&self) -> &[u8] { &self.bytes }
    /// Consumes the buffer and returns the flat `Vec<u8>` zero-copy.
    pub fn into_bytes(self) -> Vec<u8> { self.bytes }
    /// Safe `&[[u8; N]]` view via `slice::as_chunks`.
    pub fn as_chunks(&self) -> &[[u8; N]] {
        const { assert!(N > 0, "FixedBytes width must be > 0"); }
        self.bytes.as_chunks::<N>().0
    }
    /// Alias for [`Self::as_chunks`] matching `Vec::as_slice`.
    pub fn as_slice(&self) -> &[[u8; N]] { self.as_chunks() }
    /// Number of `N`-byte entries.
    pub fn len(&self) -> usize {
        const { assert!(N > 0, "FixedBytes width must be > 0"); }
        self.bytes.len() / N
    }
    /// True when `len() == 0`.
    pub fn is_empty(&self) -> bool { self.bytes.is_empty() }
    /// Heap bytes owned by this buffer.
    pub fn memory_bytes(&self) -> usize { self.bytes.len() }
}

impl<const N: usize> std::ops::Deref for FixedBytes<N> {
    type Target = [[u8; N]];
    #[inline]
    fn deref(&self) -> &Self::Target { self.as_chunks() }
}

impl<const N: usize> From<Vec<[u8; N]>> for FixedBytes<N> {
    fn from(values: Vec<[u8; N]>) -> Self { Self::from_chunks(&values) }
}

impl<const N: usize> FromIterator<[u8; N]> for FixedBytes<N> {
    fn from_iter<T: IntoIterator<Item = [u8; N]>>(iter: T) -> Self {
        let iter = iter.into_iter();
        let (lower, _) = iter.size_hint();
        let mut out = Self::with_capacity(lower);
        for item in iter { out.push(item); }
        out
    }
}

impl<'a, const N: usize> IntoIterator for &'a FixedBytes<N> {
    type Item = &'a [u8; N];
    type IntoIter = std::slice::Iter<'a, [u8; N]>;
    fn into_iter(self) -> Self::IntoIter { self.as_chunks().iter() }
}
```

Updated enum/struct fields and zero-copy movers in `crates/column`:
```rust
// crates/column/src/bitmap.rs
impl Bitmap {
    /// Consumes the bitmap and returns its packed `u64` words zero-copy.
    pub fn into_words(self) -> Vec<u64> { self.words }
}

// crates/column/src/column.rs
pub enum FlatData {
    // ...
    FixedBytes8(FixedBytes<8>),
    FixedBytes16(FixedBytes<16>),
    // ...
}

pub struct LinksData {
    offsets: Vec<u32>,
    trace_ids: FixedBytes<16>,
    span_ids: FixedBytes<8>,
    attributes: Utf8Data,
    attribute_nulls: Option<Bitmap>,
}

impl LinksData {
    /// Validates offsets, equal child lengths, and optional `attribute_nulls`.
    pub fn try_new(
        offsets: Vec<u32>,
        trace_ids: FixedBytes<16>,
        span_ids: FixedBytes<8>,
        attributes: Utf8Data,
        attribute_nulls: Option<Bitmap>,
    ) -> Result<Self, ColumnError>;
    /// Linked 16-byte trace IDs.
    pub fn trace_ids(&self) -> &[[u8; 16]] { self.trace_ids.as_chunks() }
    /// Linked 8-byte span IDs.
    pub fn span_ids(&self) -> &[[u8; 8]] { self.span_ids.as_chunks() }
    /// Consumes `LinksData` into `(offsets, trace_id_bytes, span_id_bytes, attributes, attribute_nulls)` zero-copy.
    pub fn into_parts(self) -> (Vec<u32>, Vec<u8>, Vec<u8>, Utf8Data, Option<Bitmap>);
}

impl Utf8Data {
    /// Consumes `Utf8Data` into raw `(offsets, utf8_bytes)` zero-copy.
    pub fn into_parts(self) -> (Vec<u32>, Vec<u8>) { (self.offsets, self.bytes.into_bytes()) }
    /// Consumes `Utf8Data` into validated `(offsets, String)` zero-copy.
    pub fn into_string_parts(self) -> (Vec<u32>, String) { (self.offsets, self.bytes) }
}
impl BinaryData {
    /// Consumes `BinaryData` into `(offsets, bytes)` zero-copy.
    pub fn into_parts(self) -> (Vec<u32>, Vec<u8>) { (self.offsets, self.bytes) }
}
impl MapData {
    /// Consumes `MapData` into `(offsets, keys, values, value_nulls)` zero-copy.
    pub fn into_parts(self) -> (Vec<u32>, Utf8Data, Utf8Data, Option<Bitmap>);
}
impl EventsData {
    /// Consumes `EventsData` into `(offsets, times, names, attributes, attribute_nulls)` zero-copy.
    pub fn into_parts(self) -> (Vec<u32>, Vec<i64>, Utf8Data, Utf8Data, Option<Bitmap>);
}
impl FlatColumn {
    /// Consumes `FlatColumn` into `(data, nulls)` zero-copy.
    pub fn into_parts(self) -> (FlatData, Option<Bitmap>);
}
impl DictColumn {
    /// Consumes `DictColumn` into `(values, codes, nulls)` zero-copy.
    pub fn into_parts(self) -> (Arc<FlatColumn>, Vec<u32>, Option<Bitmap>);
}
impl RleColumn {
    /// Consumes `RleColumn` into `(values, run_ends)` zero-copy.
    pub fn into_parts(self) -> (Arc<FlatColumn>, Vec<u32>);
}
```

### Steps
1. Add `FixedBytes<const N: usize>` (with `as_slice`, `FromIterator`, `IntoIterator` for `&FixedBytes<N>`, manual `Default`, and `///` doc comments) in `crates/column/src/column.rs` and re-export it from `crates/column/src/lib.rs`.
2. Add `Bitmap::into_words` in `crates/column/src/bitmap.rs` and documented `into_parts` / `into_string_parts` on `Utf8Data`, `BinaryData`, `MapData`, `EventsData`, `LinksData`, `FlatColumn`, `DictColumn`, and `RleColumn`.
3. Change `FlatData::FixedBytes8`/`FixedBytes16` and `LinksData::{trace_ids, span_ids}` to `FixedBytes<8>`/`FixedBytes<16>`. Update `column.rs` (`slice_inner`, `take_with_mask_inner` gathering directly into `FixedBytes::<N>::with_capacity`, `concat_inner`, `flat_from_scalar_slice`, `memory_bytes`, `semantic_eq`, `Debug`, and test assertion at `column.rs:5371` using `v.as_slice() == ...`) so slicing/concat operates on flat byte slices (`start * N .. end * N`).
4. Update `crates/column/src/frame.rs`: `write_flat_data` writes `v.as_bytes()` directly; `read_fixed8_vec`/`read_fixed16_vec` (`frame.rs:1992-2006`) retain `Self::checked_byte_len` and `self.reserve_checked(byte_len, pool)?`, reading a flat `Vec<u8>` and wrapping via `FixedBytes::try_from_bytes`.
5. Update `crates/core/src/batch.rs` (`FixedBytes8Builder`, `FixedBytes16Builder`, `LinksBuilder`) to push directly into `FixedBytes<8>`/`FixedBytes<16>`.
6. Update all constructor sites (`FlatData::FixedBytes8(...)`, `FlatData::FixedBytes16(...)`, `LinksData::try_new(...)`) across `crates/query`, `crates/storage`, `crates/server`, and `crates/statam` (`FixedBytes::from(...)` / `FixedBytes::try_from_bytes(...)` / `.collect()`), using `v.as_bytes()` directly in `crates/statam/src/codec/{numeric.rs, dict.rs}`.

### Tests
- `column::tests::fixed_bytes_try_from_bytes_rejects_misaligned_length` (lengths 1, 7, 9 for `N = 8`; 15, 17 for `N = 16`).
- `column::tests::fixed_bytes_zero_copy_roundtrip_and_deref` (verify pointer identity `into_bytes().as_ptr() == orig_ptr`, `as_slice()`, `for x in &fb`, and `collect()`).
- `column::tests::bitmap_and_column_into_parts_preserve_pointer_identity`.
- `frame::tests::fixed_bytes_and_links_frame_roundtrip` (CBM1 wire format bit-identical).

### Done When
- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --all-features -- -D warnings`
- `cargo clippy -p cetra-statam --test statam_bench -- -D warnings`
- `cargo nextest run -p cetra-column -p cetra-core -p cetra-query -p cetra-statam`
- `cargo nextest run -p cetra-storage --lib -- engine:: golden_tests::`
- `cargo nextest run -p cetra-server --lib -- api::convert::`

### Commit
`refactor(column): back FixedBytes8/16 and LinksData with flat Vec<u8> FixedBytes<N>`

---

## Phase 1.2 — Repo-Wide Rename (`crates/statam` → `crates/format`), `.cetra`/`.ctpk`, `<uuid>.ctpk`, & `Apache-2.0` License Files

**Goal:** Rename `crates/statam` to `crates/format` (`cetra-format`, `0.1.0`, `Apache-2.0`, `rust-version = "1.88"`, keeping `publish = false` until Phase 1.4b drops the path-only `cetra-column` dependency), switch wire magics to `CTR1`/`1RTC` and `CPK1`/`1KPC`, rename `.statam`/`.stpk` to `.cetra`/`.ctpk`, drop `<level>-` from `Objects::pack_file_path`, add `Apache-2.0` license files (with `liblz4` BSD-2-Clause notice) and root `LICENSE` carve-out, merge fuzz replay tests inside `src/fuzz_entry.rs` so `pub mod fuzz_entry;` is gated out of public API, and update all workspace/storage/cli/fuzz callers.

### Edit
- Rename directory: `crates/statam/` → `crates/format/` (all files inside; rename `tests/statam_bench.rs` → `tests/cetra_bench.rs` and `tests/statam_bench/` → `tests/cetra_bench/`; delete `crates/format/tests/fuzz_replay.rs` after moving its tests into `crates/format/src/fuzz_entry.rs`)
- Create: `crates/format/LICENSE` (full standard Apache License 2.0 text), `crates/format/NOTICE` (copyright + Yann Collet `liblz4` BSD-2-Clause notice), `crates/format/README.md`
- `LICENSE` (root)
- `Cargo.toml`, `Cargo.lock`
- `crates/storage/Cargo.toml`
- Rename directory: `crates/storage/src/statam_io/` → `crates/storage/src/format_io/`
- Rename file: `crates/storage/src/engine/statam_source.rs` → `crates/storage/src/engine/cetra_source.rs`
- `crates/storage/src/{lib.rs, error.rs, objects.rs, flush.rs, unwind.rs, verify.rs, test_support.rs, quarantine_tests.rs, anchor.rs, gc.rs, media.rs, snapshot.rs, fuzz_entry.rs, deletion_tests.rs, s3_fault_tests.rs}`
- `crates/storage/src/catalog/{committer.rs, db.rs, mod.rs}`
- `crates/storage/src/engine/{mod.rs, metadata_cache.rs, traces_source.rs, scores_source.rs}`
- `crates/storage/src/compaction/{job.rs, merge.rs, plan.rs, rewrite.rs, slice.rs, verify_pass.rs}`
- `crates/storage/src/golden_tests/mod.rs`
- `crates/storage/src/model_tests/{check.rs, concurrent.rs, harness.rs}`
- `crates/storage/src/reads/{context.rs, facets.rs, traces.rs, widgets.rs}`
- `crates/storage/tests/{trace_bench.rs, common/parquet_stats.rs, it/crash.rs, it/bench_support.rs}`
- `crates/cli/src/main.rs` (`first_statam_under` → `first_cetra_under`, `.statam` → `.cetra`)
- `crates/column/src/frame.rs` (doc comment line 116)
- `fuzz/Cargo.toml`
- Rename file: `fuzz/fuzz_targets/statam_file.rs` → `fuzz/fuzz_targets/cetra_file.rs`
- Rename directory: `fuzz/corpus/statam_file/` → `fuzz/corpus/cetra_file/` (regenerated for `CTR1`/`CPK1`)
- `justfile` (`fuzz_targets`, `_fuzz-max-len`, `_fuzz-max-files`)

*(Note: `publish = false` stays on `crates/format/Cargo.toml` through Phase 1.4a so `cargo-deny`'s `allow-wildcard-paths = true` continues to permit the temporary path-only `cetra-column` dependency; Phase 1.4b flips `publish = true` in the exact same commit that removes `cetra-column`.)*

### Contracts

```toml
# crates/format/Cargo.toml
[package]
name = "cetra-format"
description = "Cetra open columnar storage format (.cetra), content-addressed chunk packs (.ctpk), and indexed range I/O"
version = "0.1.0"
edition.workspace = true
rust-version = "1.88"
publish = false # flipped to `true` in Phase 1.4b when `cetra-column` is removed
license = "Apache-2.0"
repository.workspace = true
readme = "README.md"

[[test]]
name = "cetra_bench"
test = false

# IMPORTANT: keep `[lints.rust] unsafe_code = "deny"` (plus clippy lints) from `crates/statam/Cargo.toml:11-31`!
# Do NOT replace with `[lints] workspace = true` (which enables `unsafe_code = "forbid"` and breaks `simd/*.rs` intrinsics).
```

```text
# crates/format/NOTICE
cetra-format
Copyright 2026 sebastiencs

This crate includes a pure-Rust port of Yann Collet's liblz4 fast block encoder
(BSD-2-Clause license, Copyright (c) 2011-2020, Yann Collet).
```

```rust
// crates/format/src/format.rs — file/pack magics (inner section magics SB/PF/BF01/BF02/DT01/TS03/PB02/EB01/CR01/NT01 unchanged)
pub const FILE_MAGIC: [u8; 4] = *b"CTR1";
pub const POSTSCRIPT_MAGIC: [u8; 4] = *b"1RTC";
pub const PACK_MAGIC: [u8; 4] = *b"CPK1";
pub const PACK_POSTSCRIPT_MAGIC: [u8; 4] = *b"1KPC";
```

Public symbol renames:
- `StatamError` → `FormatError`, `StatamFileMeta` → `CetraFileMeta`, `StatamReader` → `CetraReader`, `StatamWriter` → `CetraWriter`, `StatamScanIter` → `CetraScanIter`, `RewrittenStatamFile` → `RewrittenCetraFile`, `SingleFileGdprStats::statam_stats` → `cetra_stats` (`gdpr.rs:132`, `compaction/job.rs:1117`), `repack_l1_statam_preserving_packs` → `repack_l1_cetra_preserving_packs`, `statam_bloom_hash` → `cetra_bloom_hash`, `fuzz_statam_file` → `fuzz_cetra_file`.
- `crates/format/src/lib.rs`: gate `#[doc(hidden)] #[cfg(any(test, fuzzing))] pub mod fuzz_entry;`.
- `crates/storage`: `statam_io` → `format_io`, `StatamSource` → `CetraSource`, `verify_statam_file` → `verify_cetra_file`, `get_statam`/`insert_statam`/`refresh_statam_weight` → `get_cetra`/`insert_cetra`/`refresh_cetra_weight`, `statam_rows` → `cetra_rows`, `EngineError::from_statam` → `EngineError::from_format`, `EngineErrorKind::Statam` → `EngineErrorKind::Format`, `FileWriteError::statam` → `FileWriteError::format`, `FileWriteError::Statam` → `FileWriteError::Format`, `AnchorError::statam` → `AnchorError::format`, `AnchorError::Statam` → `AnchorError::Format`.
- Diagnostic strings & domain separators: update `crates/format/src/gdpr.rs:1396` `b"statam-gdpr-rewrite-v1:"` → `b"cetra-gdpr-rewrite-v1:"`, `crates/format/src/error.rs` `"corrupt statam data"` → `"corrupt format data"`, `crates/storage/src/error.rs` `"statam"` / `"corrupt statam file"` → `"format"` / `"corrupt cetra file"`, and `crates/storage/src/engine/cetra_source.rs:972` `"corrupt statam file"` → `"corrupt cetra file"`.

Deterministic external pack path (`crates/storage/src/objects.rs`):
```rust
/// `tables/<table>/project=<project>/day=<YYYY-MM-DD>/<level>-<file_id>.cetra`
pub(crate) fn table_file_path(table: FileTable, project: ProjectId, day: NaiveDate, level: u8) -> (String, FileId);

/// `tables/spans/project=<project>/day=<YYYY-MM-DD>/<pack_id>.ctpk` (no `<level>-` prefix)
pub(crate) fn pack_file_path(project: ProjectId, day: NaiveDate, pack_id: Uuid) -> String;
```

Root `LICENSE` carve-out paragraph (added right after the Elastic-2.0 paragraph):
```text
The contents of these directories are licensed under the Apache License, Version 2.0
(see the LICENSE and NOTICE files in each of them):

- crates/format/
```

### Steps
1. `git mv crates/statam crates/format`, rename `tests/statam_bench.rs` → `tests/cetra_bench.rs` and `tests/statam_bench/` → `tests/cetra_bench/` (updating `#[path = "cetra_bench/..."]`, and fixing the 8 pre-existing clippy warnings in `tests/cetra_bench/{queries.rs:1572, s3_parquet.rs:164,177,184,239, workloads.rs:157,585,721}` so `cargo clippy -p cetra-format --test cetra_bench -- -D warnings` passes cleanly!), update `crates/format/Cargo.toml` (`[[test]] name = "cetra_bench"`), create `crates/format/{LICENSE, NOTICE, README.md}`.
2. Merge any unique corpus/regression replay assertions from `crates/format/tests/fuzz_replay.rs` into the **existing** `#[cfg(test)] mod tests` at the bottom of `crates/format/src/fuzz_entry.rs` (renaming `replay_statam_file_corpus` → `replay_corpus_and_regressions`, `valid_statam_and_paired_seeds_verify_and_scan` → `valid_cetra_and_paired_seeds_verify_and_scan`, updating the 4 `stpk`→`ctpk` seed strings inside that merged test, updating `corpus_dir()` at `fuzz_entry.rs:509` to `"../../fuzz/corpus/cetra_file"`, and resolving paths via `CARGO_MANIFEST_DIR` → `../../fuzz/corpus/cetra_file` and `../../fuzz/regressions/cetra_file`), delete `crates/format/tests/fuzz_replay.rs`, and gate `#[doc(hidden)] #[cfg(any(test, fuzzing))] pub mod fuzz_entry;` in `crates/format/src/lib.rs`.
3. Update root `LICENSE`, root `Cargo.toml`, `crates/storage/Cargo.toml`, `fuzz/Cargo.toml`, `fuzz/fuzz_targets/cetra_file.rs`, and `justfile` (`fuzz_targets`, `_fuzz-max-len`, `_fuzz-max-files`).
4. Update magics (`CTR1`/`1RTC`/`CPK1`/`1KPC`) and rename public symbols across `crates/format/src/` (including `b"cetra-gdpr-rewrite-v1:"` in `gdpr.rs:1396`).
5. In `crates/storage/`, rename `statam_io` → `format_io` and `engine/statam_source.rs` → `engine/cetra_source.rs`; update `Objects::table_file_path` (`.cetra`) and `Objects::pack_file_path` (drop `level: u8`, emit `<pack_id>.ctpk`, updating `catalog/committer.rs:3828-3829` and comments in `catalog/{committer,db,mod}.rs`); update `golden_tests/mod.rs` (`CACHE_NAME = "golden-cache.cetra"`, `CACHE_LOCATION = "tables/spans/golden-cache.cetra"`); update all remaining storage callers and `crates/cli/src/main.rs`.
6. In `crates/format/src/fuzz_entry.rs`, rename the 6 seed filenames containing `statam`/`stpk` (`seed-09-stpk-single`, `seed-10-stpk-multi-frame`, `seed-17-truncated-statam`, `seed-18-corrupt-crc-statam`, `seed-20-stpk-zstd-dict`, `seed-22-binary-blobs-stpk`) to `cetra`/`ctpk`, remove stale `seed-*` files from `fuzz/corpus/cetra_file/`, regenerate `fuzz/corpus/cetra_file/` seeds (`cargo test -p cetra-format --lib fuzz_entry::tests::write_seed_corpus -- --ignored`), and verify `cargo test -p cetra-format --lib fuzz_entry::tests::` replays all 23 seeds cleanly.
7. Update `Cargo.lock` and verify `just check-rust` and `cetra_bench` compilation.

### Tests
- `format::tests::magic_bytes_are_ctr1_and_cpk1` (rejects legacy magic byte arrays constructed via hex literals `[0x53, 0x54, 0x4D, 0x30]` and `[0x53, 0x50, 0x4B, 0x30]` with `FormatError::Corrupt`, keeping the `Done When` grep strictly at 0 matches).
- `objects::tests::pack_file_path_omits_level_prefix_and_uses_ctpk_extension`.
- `fuzz_entry::tests::replay_corpus_and_regressions` replays all 23 seeds in `fuzz/corpus/cetra_file/`.
- `crates/cli` test `gc_orphans_fails_when_objects_are_missing` passes with `.cetra`.

### Done When
- `just check-rust`
- `cargo clippy -p cetra-format --test cetra_bench -- -D warnings`
- `rg -n "cetra_statam|cetra-statam|\.statam|\.stpk|STM0|0MTS|SPK0|0KPS" crates/ fuzz/ Cargo.toml justfile` returns 0 matches (note: `migrations/catalog/0008_statam_packs.sql` is an immutable migration filename).

### Commit
`refactor(format,storage,cli,fuzz): rename cetra-statam to Apache-2.0 cetra-format (.cetra/.ctpk)`

---

## Phase 1.3 — Neutral Core Modules in `crates/format` & Zero-Copy Storage Adapter

**Goal:** Add standalone zero-`cetra-column` data structures (`Bitmap`, `PhysicalType`, `FormatSchema`, `ScalarValue`, `DecodedFlat`, `DecodedColumn`, `DecodedBatch`, `RawUtf8Buffer`, `CancelFlag`, `MemoryBudget`, and decoupled `FormatError` variants) covering all 16 live types (zero placeholder variants) inside `crates/format/src/`, plus the zero-copy `cetra-format ↔ cetra-column` adapter in `crates/storage/src/format_io/convert.rs`.

### Edit
- Create: `crates/format/src/bitmap.rs`
- Create: `crates/format/src/types.rs`
- Create: `crates/format/src/column.rs`
- Create: `crates/format/src/hooks.rs`
- `crates/format/src/lib.rs` (declare `pub mod bitmap; pub mod column; pub mod hooks; pub mod types;` and re-export all new public types at crate root EXCEPT `types::MAX_NESTING_DEPTH` which collides with `format::MAX_NESTING_DEPTH` until Phase 1.4b)
- `crates/format/src/error.rs` (add decoupled `InvalidUtf8`, `InvalidBatch`, `Overflow` variants + `is_corrupt()`)
- Create: `crates/storage/src/format_io/convert.rs`
- `crates/storage/src/format_io/mod.rs` (declare `pub(crate) mod convert;`)
- `crates/storage/src/error.rs` (add arms for `FormatError::{InvalidUtf8, InvalidBatch, Overflow}` to exhaustive `FileWriteError::source_label` and `EngineError::from_format`)

### Contracts

```rust
// crates/format/src/error.rs — new variants added to FormatError:
#[error("invalid utf-8 in format data")]
InvalidUtf8,
#[error("invalid column or batch: {reason}")]
InvalidBatch { reason: &'static str },
#[error("value overflow: {reason}")]
Overflow { reason: &'static str },

// FormatError::is_corrupt(&self):
//   InvalidUtf8 => true  (corrupt UTF-8 read from disk/S3 triggers storage quarantine!)
//   InvalidBatch { .. } | Overflow { .. } => false
```

```rust
// crates/format/src/bitmap.rs
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitmap { words: Vec<u64>, len: usize }
impl Bitmap {
    pub fn with_capacity(bits: usize) -> Self;
    pub fn new_zeroed(len: usize) -> Self;
    pub fn new_ones(len: usize) -> Self;
    pub fn from_bools(bools: &[bool]) -> Self;
    /// Returns `FormatError::Corrupt` if `bytes.len() != len.div_ceil(8)` or unused high bits in the final byte are non-zero.
    pub fn from_bytes(bytes: &[u8], len: usize) -> Result<Self, FormatError>;
    /// Returns `FormatError::Corrupt` if `words.len() != len.div_ceil(64)` or unused high bits in the final word are non-zero.
    pub fn from_words(words: Vec<u64>, len: usize) -> Result<Self, FormatError>;
    pub fn into_words(self) -> Vec<u64>;
    pub fn words(&self) -> &[u64];
    pub fn to_bytes(&self) -> Vec<u8>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn get(&self, idx: usize) -> bool;
    /// Sets bit `idx`; returns `Err(FormatError::BoundsExceeded { reason: "bitmap index out of bounds" })` when `idx >= len`.
    pub fn set(&mut self, idx: usize, value: bool) -> Result<(), FormatError>;
    pub fn push(&mut self, value: bool);
    pub fn count_ones(&self) -> usize;
    pub fn count_zeros(&self) -> usize;
    pub fn all_zeros(&self) -> bool;
    pub fn all_ones(&self) -> bool;
    /// Returns `FormatError::InvalidBatch` on length mismatch.
    pub fn and(&self, other: &Self) -> Result<Self, FormatError>;
    /// Returns `FormatError::InvalidBatch` on length mismatch.
    pub fn or(&self, other: &Self) -> Result<Self, FormatError>;
    /// Masks off unused trailing high bits (`>= self.len()`) in the final `u64` word so `count_ones()`, `all_ones()`, `PartialEq`, and `into_words()`/`from_words()` invariants hold.
    pub fn not(&self) -> Self;
    /// Returns `FormatError::BoundsExceeded` if `offset + len > self.len()`.
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError>;
    pub fn iter_ones(&self) -> impl Iterator<Item = usize> + '_;
    pub fn memory_bytes(&self) -> usize;
}
```

```rust
// crates/format/src/types.rs — exact 16 live types (zero placeholder variants; M1b adds new Arrow types + Struct)
pub const MAX_NESTING_DEPTH: usize = 8; // raised to 16 in M1b when recursive List<Struct> lands

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Interval { pub months: i32, pub days: i32, pub nanos: i64 }
impl Interval {
    pub const fn canonical_key(&self) -> i128 {
        self.months as i128 * 30 * 86_400_000_000_000
            + self.days as i128 * 86_400_000_000_000
            + self.nanos as i128
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PhysicalType {
    Null,
    Bool,
    Int64,
    Float64,
    Decimal128 { precision: u8, scale: i8 },
    TimestampNs { utc: bool },
    Date32,
    Interval,
    Utf8,
    Binary,
    FixedBytes8,
    FixedBytes16,
    List(Box<PhysicalType>),
    MapUtf8,
    Events,
    Links,
}

impl PhysicalType {
    pub const fn timestamp_utc() -> Self { Self::TimestampNs { utc: true } }
    /// Validates `Decimal128` (`precision in 1..=38`, `-precision <= scale <= precision`) and recursive `List` depth <= `max_depth` (`FormatError::InvalidBatch`).
    pub fn validate(&self, max_depth: usize) -> Result<(), FormatError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FormatField { pub name: String, pub data_type: PhysicalType, pub nullable: bool }
impl FormatField { pub fn new(name: impl Into<String>, data_type: PhysicalType, nullable: bool) -> Self; }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatSchema { fields: Vec<FormatField> }
impl FormatSchema {
    /// Rejects empty field names or invalid `data_type` (`FormatError::InvalidBatch`).
    pub fn try_new(fields: Vec<FormatField>) -> Result<Self, FormatError>;
    pub fn try_new_arc(fields: Vec<FormatField>) -> Result<Arc<Self>, FormatError>;
    pub fn fields(&self) -> &[FormatField];
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn index_of(&self, name: &str) -> Option<usize>;
    pub fn project(&self, indices: &[usize]) -> Result<Self, FormatError>;
}

// Privacy-safe Debug (sizes/flags only, never payload text!):
#[derive(Clone, PartialEq, Eq)]
pub struct EventItem { pub time: i64, pub name: String, pub attributes: Option<String> }
#[derive(Clone, PartialEq, Eq)]
pub struct LinkItem { pub trace_id: [u8; 16], pub span_id: [u8; 8], pub attributes: Option<String> }

/// Neutral scalar value for `DecodedColumn::Const`. Privacy-safe `Debug` NEVER prints Utf8/Binary/Map/Events/Links payload content!
#[derive(Clone, PartialEq)]
pub enum ScalarValue {
    Null(PhysicalType),
    Bool(bool),
    Int64(i64),
    Float64(f64),
    Decimal128 { value: i128, precision: u8, scale: i8 },
    TimestampNs { value: i64, utc: bool },
    Date32(i32),
    Interval(Interval),
    Utf8(String),
    Binary(Vec<u8>),
    FixedBytes8([u8; 8]),
    FixedBytes16([u8; 16]),
    List { item_type: PhysicalType, values: Vec<ScalarValue> },
    MapUtf8(Vec<(String, Option<String>)>),
    Events(Vec<EventItem>),
    Links(Vec<LinkItem>),
}
impl ScalarValue {
    pub fn data_type(&self) -> PhysicalType;
    pub fn is_null(&self) -> bool;
    /// Value equality with `NaN == NaN` and `-0.0 == +0.0` semantics (matching `cetra_column::ScalarValue::semantic_eq` for `Const` concat).
    pub fn semantic_eq(&self, other: &Self) -> bool;
}
```

```rust
// crates/format/src/column.rs — ALL public buffer/column structs AND enums (`DecodedFlat`, `DecodedColumn`, `DecodedBatch`, etc.)
// MUST implement manual privacy-safe `fmt::Debug` (counts/lengths only, NEVER payload bytes!) to satisfy `missing_debug_implementations = "warn"`.
// All 7 buffer `take(&self, indices: &[u32], null_mask: Option<&Bitmap>)` methods match `cetra-column`:
// output-indexed `null_mask.len() == indices.len()`; when bit `out_pos == 0`, skip indexing `self` and emit an empty/zeroed value
// (required by `codec/dict.rs::materialize_from_dict` for empty dicts and `MAX_BLOCK_RAW_BYTES` OOM safety).

#[derive(Clone, PartialEq, Eq)]
pub struct RawUtf8Buffer { offsets: Vec<u32>, bytes: Vec<u8> }
impl RawUtf8Buffer {
    pub fn try_new(offsets: Vec<u32>, bytes: Vec<u8>) -> Result<Self, FormatError>;
    pub fn try_from_slices<'a>(values: impl IntoIterator<Item = &'a str>) -> Result<Self, FormatError>;
    pub fn empty() -> Self;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn offsets(&self) -> &[u32];
    pub fn bytes(&self) -> &[u8];
    pub fn get_bytes(&self, row: usize) -> Option<&[u8]>;
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError>;
    pub fn take(&self, indices: &[u32], null_mask: Option<&Bitmap>) -> Result<Self, FormatError>;
    pub fn memory_bytes(&self) -> usize;
    pub fn into_parts(self) -> (Vec<u32>, Vec<u8>);
    pub fn validate_utf8(self) -> Result<Utf8Buffer, FormatError>;
}

#[derive(Clone, PartialEq, Eq)]
pub struct Utf8Buffer { offsets: Vec<u32>, bytes: String }
impl Utf8Buffer {
    pub fn try_new(offsets: Vec<u32>, bytes: Vec<u8>) -> Result<Self, FormatError>;
    pub fn try_from_slices<'a>(values: impl IntoIterator<Item = &'a str>) -> Result<Self, FormatError>;
    /// Wraps already-valid UTF-8 `String` zero-copy, validating monotonic `offsets`, `offsets[0] == 0`,
    /// `offsets.last() == bytes.len()`, and `bytes.is_char_boundary(off)` at every offset (no full UTF-8 rescan).
    pub fn try_from_string(offsets: Vec<u32>, bytes: String) -> Result<Self, FormatError>;
    pub fn empty() -> Self;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn offsets(&self) -> &[u32];
    pub fn bytes(&self) -> &str;
    pub fn get(&self, row: usize) -> Option<&str>;
    pub fn get_bytes(&self, row: usize) -> Option<&[u8]>;
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError>;
    pub fn take(&self, indices: &[u32], null_mask: Option<&Bitmap>) -> Result<Self, FormatError>;
    pub fn memory_bytes(&self) -> usize;
    pub fn into_parts(self) -> (Vec<u32>, Vec<u8>);
    pub fn into_string_parts(self) -> (Vec<u32>, String);
    /// Zero-copy downgrade to `RawUtf8Buffer` (no offset re-validation; used by `codec/nested.rs` for dict-decoded `Events` names).
    pub fn into_raw(self) -> RawUtf8Buffer { RawUtf8Buffer { offsets: self.offsets, bytes: self.bytes.into_bytes() } }
}

#[derive(Clone, PartialEq, Eq)]
pub struct BinaryBuffer { offsets: Vec<u32>, bytes: Vec<u8> }
impl BinaryBuffer {
    pub fn try_new(offsets: Vec<u32>, bytes: Vec<u8>) -> Result<Self, FormatError>;
    pub fn try_from_slices<'a>(values: impl IntoIterator<Item = &'a [u8]>) -> Result<Self, FormatError>;
    pub fn empty() -> Self;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn offsets(&self) -> &[u32];
    pub fn bytes(&self) -> &[u8];
    pub fn get(&self, row: usize) -> Option<&[u8]>;
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError>;
    pub fn take(&self, indices: &[u32], null_mask: Option<&Bitmap>) -> Result<Self, FormatError>;
    pub fn memory_bytes(&self) -> usize;
    pub fn into_parts(self) -> (Vec<u32>, Vec<u8>);
}

#[derive(Clone, PartialEq, Eq)]
pub struct FixedBinaryBuffer { width: u32, bytes: Vec<u8> }
impl FixedBinaryBuffer {
    /// Rejects `width == 0 || width > 65_536` or `!bytes.len().is_multiple_of(width as usize)` with `FormatError::InvalidBatch`.
    pub fn try_new(width: u32, bytes: Vec<u8>) -> Result<Self, FormatError>;
    /// Rejects `width == 0 || width > 65_536` with `FormatError::InvalidBatch`.
    pub fn try_empty(width: u32) -> Result<Self, FormatError>;
    pub fn width(&self) -> u32;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn bytes(&self) -> &[u8];
    pub fn get(&self, row: usize) -> Option<&[u8]>;
    pub fn into_bytes(self) -> Vec<u8>;
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError>;
    pub fn take(&self, indices: &[u32], null_mask: Option<&Bitmap>) -> Result<Self, FormatError>;
    pub fn memory_bytes(&self) -> usize;
}

#[derive(Clone, PartialEq, Eq)]
pub struct MapUtf8Buffer {
    offsets: Vec<u32>,
    keys: RawUtf8Buffer,
    values: RawUtf8Buffer,
    value_nulls: Option<Bitmap>,
}
impl MapUtf8Buffer {
    pub fn try_new(offsets: Vec<u32>, keys: RawUtf8Buffer, values: RawUtf8Buffer, value_nulls: Option<Bitmap>) -> Result<Self, FormatError>;
    pub fn empty() -> Self;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn entry_count(&self) -> usize;
    pub fn offsets(&self) -> &[u32];
    pub fn keys(&self) -> &RawUtf8Buffer;
    pub fn values(&self) -> &RawUtf8Buffer;
    pub fn value_nulls(&self) -> Option<&Bitmap>;
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError>;
    pub fn take(&self, indices: &[u32], null_mask: Option<&Bitmap>) -> Result<Self, FormatError>;
    pub fn memory_bytes(&self) -> usize;
    pub fn into_parts(self) -> (Vec<u32>, RawUtf8Buffer, RawUtf8Buffer, Option<Bitmap>);
}

#[derive(Clone, PartialEq, Eq)]
pub struct EventsBuffer {
    offsets: Vec<u32>,
    times: Vec<i64>,
    names: RawUtf8Buffer,
    attributes: RawUtf8Buffer,
    attribute_nulls: Option<Bitmap>,
}
impl EventsBuffer {
    pub fn try_new(offsets: Vec<u32>, times: Vec<i64>, names: RawUtf8Buffer, attributes: RawUtf8Buffer, attribute_nulls: Option<Bitmap>) -> Result<Self, FormatError>;
    pub fn empty() -> Self;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn event_count(&self) -> usize;
    pub fn offsets(&self) -> &[u32];
    pub fn times(&self) -> &[i64];
    pub fn names(&self) -> &RawUtf8Buffer;
    pub fn attributes(&self) -> &RawUtf8Buffer;
    pub fn attribute_nulls(&self) -> Option<&Bitmap>;
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError>;
    pub fn take(&self, indices: &[u32], null_mask: Option<&Bitmap>) -> Result<Self, FormatError>;
    pub fn memory_bytes(&self) -> usize;
    pub fn into_parts(self) -> (Vec<u32>, Vec<i64>, RawUtf8Buffer, RawUtf8Buffer, Option<Bitmap>);
}

#[derive(Clone, PartialEq, Eq)]
pub struct LinksBuffer {
    offsets: Vec<u32>,
    trace_ids: FixedBinaryBuffer, // width == 16
    span_ids: FixedBinaryBuffer,  // width == 8
    attributes: RawUtf8Buffer,
    attribute_nulls: Option<Bitmap>,
}
impl LinksBuffer {
    /// Validates `trace_ids.width() == 16`, `span_ids.width() == 8`, equal child lengths, monotonic `offsets`, and `attribute_nulls` (`FormatError::InvalidBatch`).
    pub fn try_new(offsets: Vec<u32>, trace_ids: FixedBinaryBuffer, span_ids: FixedBinaryBuffer, attributes: RawUtf8Buffer, attribute_nulls: Option<Bitmap>) -> Result<Self, FormatError>;
    pub fn empty() -> Self;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn link_count(&self) -> usize;
    pub fn offsets(&self) -> &[u32];
    pub fn trace_ids(&self) -> &FixedBinaryBuffer;
    pub fn span_ids(&self) -> &FixedBinaryBuffer;
    pub fn attributes(&self) -> &RawUtf8Buffer;
    pub fn attribute_nulls(&self) -> Option<&Bitmap>;
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError>;
    pub fn take(&self, indices: &[u32], null_mask: Option<&Bitmap>) -> Result<Self, FormatError>;
    pub fn memory_bytes(&self) -> usize;
    pub fn into_parts(self) -> (Vec<u32>, FixedBinaryBuffer, FixedBinaryBuffer, RawUtf8Buffer, Option<Bitmap>);
}

#[derive(Clone, PartialEq)]
pub enum DecodedFlat {
    Null(usize),
    Bool(Bitmap),
    Int64(Vec<i64>),
    Float64(Vec<f64>),
    Decimal128 { values: Vec<i128>, precision: u8, scale: i8 },
    TimestampNs { values: Vec<i64>, utc: bool },
    Date32(Vec<i32>),
    Interval(Vec<Interval>),
    /// Raw unvalidated UTF-8 bytes emitted by mini-block decoders for single-pass validation at the consumer.
    Utf8Raw(RawUtf8Buffer),
    /// Validated UTF-8 (used by `FileDict` and public neutral callers after `validate_utf8`).
    Utf8(Utf8Buffer),
    Binary(BinaryBuffer),
    FixedBytes8(FixedBinaryBuffer),   // width == 8
    FixedBytes16(FixedBinaryBuffer),  // width == 16
    List { item_type: PhysicalType, offsets: Vec<u32>, values: Box<DecodedColumn> },
    MapUtf8(Box<MapUtf8Buffer>),
    Events(Box<EventsBuffer>),
    Links(Box<LinksBuffer>),
}
impl DecodedFlat {
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    /// Zero-scan `(offsets, raw_bytes)` view for both `DecodedFlat::Utf8` and `DecodedFlat::Utf8Raw`.
    pub fn as_utf8_raw_parts(&self) -> Option<(&[u32], &[u8])>;
}
// `DecodedFlatColumn::try_new` enforces all container invariants (returning `FormatError::InvalidBatch` on violation):
//   - `DecodedFlat::Null(len)`: validates `nulls.len() == len` if `Some`, normalizes `nulls` to `None`, and `is_null(row)` returns `true` for all `row < len`
//   - All other variants: `nulls.as_ref().is_none_or(|b| b.len() == data.len())` (normalizing all-ones to `None`)
//   - `FixedBytes8`: `buf.width() == 8`; `FixedBytes16`: `buf.width() == 16`
//   - `Decimal128`: `precision in 1..=38` and `-precision <= scale <= precision`
//   - `List`: monotonic `offsets`, `offsets[0] == 0`, `offsets.last() == values.len()`, `values.data_type() == item_type`.

#[derive(Clone, PartialEq)]
pub struct DecodedFlatColumn { data: DecodedFlat, nulls: Option<Bitmap> }
impl DecodedFlatColumn {
    pub fn try_new(data: DecodedFlat, nulls: Option<Bitmap>) -> Result<Self, FormatError>;
    pub fn empty(dt: &PhysicalType) -> Self;
    /// Normalizes `len == 0` and `PhysicalType::Null` to `nulls: None` so `all_nulls(dt, 0) == empty(dt)`.
    pub fn all_nulls(dt: &PhysicalType, len: usize) -> Self;
    pub fn data(&self) -> &DecodedFlat;
    pub fn nulls(&self) -> Option<&Bitmap>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn has_nulls(&self) -> bool;
    pub fn is_null(&self, row: usize) -> bool;
    pub fn data_type(&self) -> PhysicalType;
    pub fn memory_bytes(&self) -> usize;
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError>;
    /// Snapshots `budget.size()`, pre-checks estimated output bytes BEFORE allocating, rolls back via `shrink` on any error,
    /// and reconciles to exact `out.memory_bytes()` on `Ok` (matching `crates/column/src/column.rs:2179-2196`).
    pub fn take(&self, indices: &[u32], budget: Option<&mut dyn MemoryBudget>) -> Result<Self, FormatError>;
    pub fn get_scalar(&self, row: usize) -> Result<ScalarValue, FormatError>;
    pub fn semantic_eq(&self, other: &Self) -> bool;
    pub fn into_parts(self) -> (DecodedFlat, Option<Bitmap>);
}

#[derive(Clone, PartialEq)]
pub struct DecodedDictColumn { values: Arc<DecodedFlatColumn>, codes: Vec<u32>, nulls: Option<Bitmap> }
impl DecodedDictColumn {
    /// Normalizes all-ones `nulls` to `None`, rejects `nulls.len() != codes.len()`, and rejects any non-null `code as usize >= values.len()`.
    pub fn try_new(values: Arc<DecodedFlatColumn>, codes: Vec<u32>, nulls: Option<Bitmap>) -> Result<Self, FormatError>;
    pub fn values(&self) -> &Arc<DecodedFlatColumn>;
    pub fn codes(&self) -> &[u32];
    pub fn nulls(&self) -> Option<&Bitmap>;
    pub fn has_nulls(&self) -> bool;
    pub fn is_null(&self, row: usize) -> bool;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn into_parts(self) -> (Arc<DecodedFlatColumn>, Vec<u32>, Option<Bitmap>);
}

#[derive(Clone, PartialEq)]
pub struct DecodedRleColumn { values: Arc<DecodedFlatColumn>, run_ends: Vec<u32> }
impl DecodedRleColumn {
    /// Validates `run_ends.len() == values.len()`, `run_ends[0] > 0` when non-empty, and strictly increasing `run_ends`.
    pub fn try_new(values: Arc<DecodedFlatColumn>, run_ends: Vec<u32>) -> Result<Self, FormatError>;
    pub fn values(&self) -> &Arc<DecodedFlatColumn>;
    pub fn run_ends(&self) -> &[u32];
    pub fn has_nulls(&self) -> bool;
    pub fn materialize(&self) -> Result<DecodedFlatColumn, FormatError>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn into_parts(self) -> (Arc<DecodedFlatColumn>, Vec<u32>);
}

#[derive(Clone, PartialEq)]
pub enum DecodedColumn {
    Flat(DecodedFlatColumn),
    Const { value: ScalarValue, len: usize },
    Dict(DecodedDictColumn),
    Rle(DecodedRleColumn),
}
impl DecodedColumn {
    /// Validates `len <= u32::MAX` and `value.data_type().validate(MAX_NESTING_DEPTH)` (plus nested scalar/decimal bounds).
    pub fn try_new_const(value: ScalarValue, len: usize) -> Result<Self, FormatError>;
    pub fn empty(dt: &PhysicalType) -> Self;
    pub fn nulls(dt: &PhysicalType, len: usize) -> Self;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn has_nulls(&self) -> bool;
    pub fn is_null(&self, row: usize) -> bool;
    pub fn data_type(&self) -> PhysicalType;
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError>;
    pub fn materialize(&self) -> Result<DecodedFlatColumn, FormatError>;
    /// Preserves `Const` (`O(1)` length change, checking `indices` in bounds); materializes `Flat`/`Dict`/`Rle` into `DecodedColumn::Flat(...)`
    /// using the same snapshot/pre-check/rollback/reconcile `budget` contract as `DecodedFlatColumn::take`.
    pub fn take(&self, indices: &[u32], budget: Option<&mut dyn MemoryBudget>) -> Result<Self, FormatError>;
    pub fn get_scalar(&self, row: usize) -> Result<ScalarValue, FormatError>;
    pub fn semantic_eq(&self, other: &Self) -> bool;
    pub fn memory_bytes(&self) -> usize;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection { All, Mask(Bitmap), Indices(Vec<u32>) }
impl Selection {
    pub fn is_all(&self, raw_len: usize) -> bool;
}

#[derive(Clone, PartialEq)]
pub struct DecodedBatch {
    schema: Arc<FormatSchema>,
    columns: Vec<Arc<DecodedColumn>>,
    raw_len: usize,
    selection: Selection,
}
impl DecodedBatch {
    /// Mirrors `cetra_column::Batch::try_new` (wraps each `DecodedColumn` in `Arc::new`).
    pub fn try_new(schema: Arc<FormatSchema>, columns: Vec<DecodedColumn>, raw_len: usize, selection: Selection) -> Result<Self, FormatError>;
    /// Zero-copy shared-column variant taking `Vec<Arc<DecodedColumn>>`. Validates `raw_len <= u32::MAX`, `columns.len() == schema.len()`,
    /// each `col.len() == raw_len`, `col.data_type() == field.data_type`, `selection` bounds, and checks `!field.nullable` **ONLY on active
    /// rows per `selection`** (mirroring `crates/column/src/batch.rs:133-153` so selective decode's null-padded inactive slots pass!).
    pub fn try_new_shared(schema: Arc<FormatSchema>, columns: Vec<Arc<DecodedColumn>>, raw_len: usize, selection: Selection) -> Result<Self, FormatError>;
    /// Explicit `raw_len` is required so 0-column (`COUNT(*)`) batches with `raw_len > 0` work.
    pub fn try_new_all(schema: Arc<FormatSchema>, columns: Vec<DecodedColumn>, raw_len: usize) -> Result<Self, FormatError>;
    pub fn empty(schema: Arc<FormatSchema>) -> Self;
    pub fn concat(schema: Arc<FormatSchema>, batches: &[&DecodedBatch]) -> Result<Self, FormatError>;
    pub fn slice(&self, offset: usize, len: usize) -> Result<Self, FormatError>;
    pub fn num_rows(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn raw_len(&self) -> usize;
    pub fn schema(&self) -> &Arc<FormatSchema>;
    pub fn column(&self, idx: usize) -> Option<&DecodedColumn>;
    pub fn column_arc(&self, idx: usize) -> Option<&Arc<DecodedColumn>>;
    pub fn column_by_name(&self, name: &str) -> Option<&DecodedColumn>;
    pub fn columns(&self) -> &[Arc<DecodedColumn>];
    pub fn selection(&self) -> &Selection;
    pub fn with_selection(&self, selection: Selection) -> Result<Self, FormatError>;
    pub fn compact(&self) -> Result<Self, FormatError>;
    /// Deduplicates shared `Arc<DecodedFlatColumn>` pointers across `Dict`/`Rle` and includes `Selection` bytes (matching `cetra_column::Batch::memory_bytes`).
    pub fn memory_bytes(&self) -> usize;
    pub fn into_parts(self) -> (Arc<FormatSchema>, Vec<Arc<DecodedColumn>>, usize, Selection);
    /// Recursively converts `DecodedFlat::Utf8Raw` → `DecodedFlat::Utf8` (through `List`, `Dict::values`, `Rle::values`)
    /// and validates UTF-8 in place on `RawUtf8Buffer` fields inside `MapUtf8Buffer`, `EventsBuffer`, and `LinksBuffer`.
    pub fn validate_utf8(self) -> Result<Self, FormatError>;
}
// Cross-variant Utf8 / Utf8Raw invariants (required because mini-block decoders emit Utf8Raw while callers construct Utf8):
//   1. `DecodedFlatColumn::semantic_eq` and `DecodedColumn::semantic_eq` treat `DecodedFlat::Utf8` and `DecodedFlat::Utf8Raw`
//      as equal whenever their offsets and raw byte slices match.
//   2. `DecodedBatch::concat` supports concatenating mixed `Utf8` + `Utf8Raw` (and `Const(Utf8)` + `Utf8Raw`), emitting
//      `Utf8` only when all inputs are validated `Utf8`/`Const(Utf8)` and `Utf8Raw` whenever any input is `Utf8Raw`.
//   3. `DecodedFlatColumn::get_scalar(row)` on `DecodedFlat::Utf8Raw`, `MapUtf8Buffer`, `EventsBuffer`, and `LinksBuffer`
//      validates UTF-8 on that single row's slice(s) (`std::str::from_utf8`) and returns `Err(FormatError::InvalidUtf8)` on
//      invalid bytes.
```

```rust
// crates/format/src/hooks.rs
pub trait CancelFlag: Send + Sync { fn is_cancelled(&self) -> bool; }

#[derive(Debug, Default)]
pub struct AtomicCancelFlag(std::sync::atomic::AtomicBool);
impl AtomicCancelFlag {
    pub const fn new() -> Self { Self(std::sync::atomic::AtomicBool::new(false)) }
    pub fn cancel(&self) { self.0.store(true, std::sync::atomic::Ordering::Release); }
}
impl CancelFlag for AtomicCancelFlag {
    fn is_cancelled(&self) -> bool { self.0.load(std::sync::atomic::Ordering::Acquire) }
}

pub trait MemoryBudget {
    fn try_grow(&mut self, delta: usize) -> Result<(), FormatError>;
    fn shrink(&mut self, delta: usize);
    fn size(&self) -> usize;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedMemoryBudget {
    limit: usize,
    used: usize,
}
impl FixedMemoryBudget {
    pub const fn new(limit: usize) -> Self { Self { limit, used: 0 } }
    pub const fn limit(&self) -> usize { self.limit }
}
impl MemoryBudget for FixedMemoryBudget {
    fn try_grow(&mut self, delta: usize) -> Result<(), FormatError> {
        let next = self.used.checked_add(delta).ok_or(FormatError::MemoryExceeded)?;
        if next > self.limit {
            return Err(FormatError::MemoryExceeded);
        }
        self.used = next;
        Ok(())
    }
    fn shrink(&mut self, delta: usize) { self.used = self.used.saturating_sub(delta); }
    fn size(&self) -> usize { self.used }
}
```

```rust
// crates/storage/src/format_io/convert.rs
// Add `#![allow(dead_code)]` at the top of this module temporarily through Phase 1.4a (removed in Phase 1.4b once all
// storage callers are wired) so `cargo clippy --all-targets -- -D warnings` passes in Phases 1.3 and 1.4a.
pub(crate) fn column_err_to_format(err: cetra_column::ColumnError) -> FormatError;
// Exact mapping covering all 5 `cetra_column::ColumnError` variants (`crates/column/src/error.rs:18-50`):
//   ColumnError::InvalidUtf8 => FormatError::InvalidUtf8,
//   ColumnError::MemoryLimit { .. } => FormatError::MemoryExceeded,
//   ColumnError::Overflow { reason } => FormatError::Overflow { reason },
//   ColumnError::InvalidBatch { reason } => FormatError::InvalidBatch { reason },
//   ColumnError::InvalidFrame { reason } => FormatError::Corrupt { reason },
pub(crate) fn to_format_schema(schema: &cetra_column::Schema) -> Result<cetra_format::FormatSchema, FormatError>;
pub(crate) fn from_format_schema(schema: &cetra_format::FormatSchema) -> Result<cetra_column::Schema, FormatError>;
fn to_format_bitmap(b: &cetra_column::Bitmap) -> Result<cetra_format::Bitmap, FormatError>; // used by shared-Arc fallback
pub(crate) fn to_format_bitmap_owned(b: cetra_column::Bitmap) -> Result<cetra_format::Bitmap, FormatError>; // zero-copy via Bitmap::into_words()
pub(crate) fn from_format_bitmap(b: cetra_format::Bitmap) -> Result<cetra_column::Bitmap, FormatError>;
#[cfg(test)]
pub(crate) fn to_format_batch(batch: &cetra_column::Batch) -> Result<cetra_format::DecodedBatch, FormatError>;
/// Moves column buffers zero-copy when `Arc::strong_count == 1`, and falls back to `to_format_column_ref(&shared)`
/// when `Arc::try_unwrap` returns `Err(shared)` (e.g., already-sorted flush batches where `sort_batch_with_parallel` clones `Batch`,
/// and inner `Arc<FlatColumn>` inside `Dict`/`Rle`).
pub(crate) fn to_format_batch_owned(batch: cetra_column::Batch) -> Result<cetra_format::DecodedBatch, FormatError>;
pub(crate) fn from_format_batch(batch: cetra_format::DecodedBatch) -> Result<cetra_column::Batch, FormatError>;
fn from_format_column(col: cetra_format::DecodedColumn) -> Result<cetra_column::Column, FormatError>;
/// Owned (`'static`) adapter so `Arc<dyn CancelFlag>` can move into parallel worker pools.
pub(crate) struct CancelTokenAdapter(pub(crate) cetra_column::CancelToken); // impl CancelFlag
pub(crate) struct ReservationAdapter<'a>(pub(crate) &'a mut cetra_column::Reservation); // impl MemoryBudget
```

### Steps
1. Add `InvalidUtf8`, `InvalidBatch`, `Overflow` to `crates/format/src/error.rs` and update `is_corrupt()`. In `crates/storage/src/error.rs`, add the 3 arms to exhaustive `FileWriteError::source_label` (`InvalidUtf8 => "invalid_utf8"`, `InvalidBatch { reason } => reason`, `Overflow { reason } => reason`) and map `InvalidBatch | Overflow` to `EngineErrorKind::Column` in `EngineError::from_format` (`InvalidUtf8` is handled by `is_corrupt()`).
2. Implement `crates/format/src/bitmap.rs` with the full method contract above (`set` returns `Result<(), FormatError>`).
3. Implement `crates/format/src/types.rs` (`MAX_NESTING_DEPTH = 8`, `Interval`, `PhysicalType`, `FormatField`, `FormatSchema`, `EventItem`, `LinkItem`, `ScalarValue` with privacy-safe `Debug`).
4. Implement `crates/format/src/column.rs` with every struct, enum, and method in Contracts above (privacy-safe `Debug` everywhere; cross-variant `Utf8`/`Utf8Raw` `semantic_eq`, `concat`, and single-row `get_scalar` UTF-8 validation).
5. Implement `crates/format/src/hooks.rs` (`CancelFlag`, `AtomicCancelFlag`, `MemoryBudget`, `FixedMemoryBudget`).
6. Implement `crates/storage/src/format_io/convert.rs` (with temporary `#![allow(dead_code)]`) with zero-copy moves in `from_format_batch` and `to_format_batch_owned` (`Vec<T>`, `Bitmap::into_words`/`from_words`, `FixedBytes::try_from_bytes`/`into_bytes`, `RawUtf8Buffer::into_parts` → `Utf8Data::try_new` single-pass UTF-8 validation!). In `from_format_column`, preserve `Dict`/`Rle`/`Const` without expansion (and materialize any non-`Flat` nested `List` child via `child.materialize()?` if needed, or preserve recursively).

### Tests
- `column::tests::raw_utf8_and_scalar_debug_hide_payload_bytes`.
- `column::tests::mixed_utf8_and_utf8_raw_semantic_eq_and_concat`.
- `bitmap::tests::set_out_of_bounds_returns_bounds_exceeded`.
- `column::tests::decoded_column_all_encodings_slice_take_concat_roundtrip` (including 0-column `DecodedBatch::try_new_all(empty_schema, vec![], 5)`).
- `storage::format_io::convert::tests::zero_copy_from_format_batch_preserves_buffer_pointers` (`Int64`, `Float64`, `FixedBytes8`/`FixedBytes16`, `Binary`, `Utf8Raw`→`Utf8Data`, `MapUtf8`, `Events`, `Links`, and `Bitmap` keep identical pointers!).
- `storage::format_io::convert::tests::to_format_batch_owned_handles_shared_arc_fallback` (cloning a `Batch` so `Arc::strong_count == 2` succeeds cleanly alongside the `strong_count == 1` zero-copy pointer-identity path).
- `storage::format_io::convert::tests::dict_rle_const_roundtrip_without_expansion`.
- `storage::format_io::convert::tests::cancel_and_reservation_adapters_propagate_errors`.

### Done When
- `cargo fmt --all -- --check`
- `cargo clippy -p cetra-format -p cetra-storage --all-targets -- -D warnings`
- `cargo nextest run -p cetra-format --lib -- bitmap:: types:: column:: hooks::`
- `cargo nextest run -p cetra-storage --lib -- format_io::convert::`

### Commit
`feat(format,storage): add decoupled neutral DecodedColumn core and zero-copy storage adapter`

---

## Phase 1.4a — Migrate `CancelFlag`, `MemoryBudget`, & Internal `Bitmap` in `crates/format`

**Goal:** Replace `cetra_column::{CancelToken, Reservation}` across `crates/format` with `crate::hooks::{CancelFlag, MemoryBudget, FixedMemoryBudget}` (bridged in `crates/storage` via `format_io::convert`) and migrate SIMD/filter/search/GDPR/reader mask bitmaps to `crate::bitmap::Bitmap` (leaving `cetra_column::Column`-bound bitmaps and `decode_mini_block_take`'s `GlobalPool` OOM guard for Phase 1.4b when `cetra_column::Column` itself is removed).

### Edit
- `crates/format/src/{lib.rs, gdpr.rs, fuzz_entry.rs}`
- `crates/format/src/simd/filter.rs`
- `crates/format/src/payload/{mod.rs, pack.rs, search.rs}`
- `crates/format/src/codec/{mod.rs, alp.rs, dict.rs, fsst.rs, nested.rs, numeric.rs, zonemap.rs}`
- `crates/format/src/writer/{mod.rs, rg_encode.rs, concat.rs, tests.rs}`
- `crates/format/src/reader/{mod.rs, plan.rs, eval.rs, materialize.rs, payload.rs, stream.rs, top_k.rs, tests.rs}`
- `crates/storage/src/engine/cetra_source.rs`
- `crates/storage/src/compaction/job.rs`

### Steps
1. Replace `Option<&cetra_column::CancelToken>` / `cetra_column::CancelToken` with `Option<&Arc<dyn CancelFlag>>` across `payload/{pack,search}.rs`, `reader/{eval,mod,payload,stream,top_k}.rs`, and `gdpr.rs`, so all 12 `'static` parallel worker sites (`parallel_map_in_order_static_with_ctx`) clone via `cancel.map(Arc::clone)`. Update `crates/storage` callers (`cetra_source.rs`, `compaction/job.rs`) to construct `let cancel_flag: Arc<dyn CancelFlag> = Arc::new(CancelTokenAdapter(cancel.clone()));` and pass `Some(&cancel_flag)`. *(Note: `crates/storage/src/format_io/io.rs` stores `cetra_column::CancelToken` directly inside its `RangeReader` impl, and `format_io/mod.rs` only passes `None` to `next_batch`.)*
2. Replace `Option<&mut cetra_column::Reservation>` with `Option<&mut dyn MemoryBudget>` across `reader/{mod,stream,top_k}.rs` (adjusting `Option<&mut dyn MemoryBudget>` reborrowing / closure lifetimes in `reader/mod.rs:1795, 2218` for `reserve_batches` / `flush_sub_rgs`). Update `cetra_source.rs` to pass `Some(&mut ReservationAdapter(res))`, and migrate `reader/{tests,stream,top_k}.rs` tests off `GlobalPool` to `FixedMemoryBudget`. In `reader/top_k.rs:1574` (where `Batch` is still `cetra_column::Batch` until Phase 1.4b): estimate concatenated bytes from `refs.iter().map(|b| b.memory_bytes()).sum()`, call `r.try_grow(est_bytes)` *before* allocation (rolling back to `res_before` on error so OOM is caught before allocating), call `Batch::concat(Arc::clone(proj_schema), &refs, None)?`, drop `taken`, and reconcile `r` against `before + concat_batch.memory_bytes()`. *(Keep `GlobalPool::standalone(MAX_BATCH_DECODED_BYTES)` in `codec/mod.rs::decode_mini_block_take` through Phase 1.4a so duplicate take indices retain pre-allocation OOM protection until Phase 1.4b switches `col` to `DecodedColumn::take(..., Some(&mut FixedMemoryBudget::new(MAX_BATCH_DECODED_BYTES)))`.)*
3. Add a single temporary unwrap-free `pub(crate) fn col_to_fmt_bitmap(b: &cetra_column::Bitmap) -> Result<crate::bitmap::Bitmap, FormatError>` / `pub(crate) fn fmt_to_col_bitmap(b: &crate::bitmap::Bitmap) -> Result<cetra_column::Bitmap, FormatError>` bridge pair in `crates/format/src/lib.rs` (deleted in Phase 1.4b; zero `.unwrap()` under `unwrap_used = "warn"` + `-D warnings`), and switch `simd/filter.rs`, `gdpr.rs` (`FErase` return type), and internal `payload/{mod,search}.rs` / `reader/{plan,eval,stream,top_k}.rs` mask bitmaps to `crate::bitmap::Bitmap` (converting via that bridge at the `cetra_column::FlatColumn` and `cetra_column::Selection::Mask` boundaries for this intermediate phase only; in `crates/storage/src/compaction/job.rs:1032-1042`, convert `eval_filter`'s owned `cetra_column::Bitmap` zero-copy via `convert::to_format_bitmap_owned` and use `cetra_format::Bitmap::new_zeroed`).

### Tests
- `reader::tests::cancel_flag_aborts_scan_and_pack_search`.
- `reader::tests::memory_budget_exceeded_returns_memory_exceeded_error`.
- Existing `cetra-format` and `cetra-storage` cancellation/memory-limit/deletion tests pass.

### Done When
- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --all-features -- -D warnings`
- `cargo clippy -p cetra-format --test cetra_bench -- -D warnings`
- `cargo nextest run -p cetra-format`
- `cargo nextest run -p cetra-storage --lib -- format_io:: engine:: compaction::`

### Commit
`refactor(format,storage): migrate Bitmap, CancelFlag, and MemoryBudget off cetra-column`

---

## Phase 1.4b — Migrate `crates/format` Schema/Batch/Column & Pure-Rust `lz4.rs`, and Drop `cetra-column` Dependency

**Goal:** Copy pure-Rust `crates/column/src/lz4.rs` into `crates/format/src/codec/lz4.rs`, switch all remaining `crates/format` modules (`format`, `codec`, `payload`, `writer`, `reader`, `gdpr`, `fuzz_entry`, `tests/cetra_bench`) to `PhysicalType`/`FormatSchema`/`DecodedColumn`/`DecodedBatch` (with single-pass `Utf8Raw` mini-block decoding and preserved `FileDict::decode` UTF-8 validation), remove `cetra-column` from `crates/format/Cargo.toml` (flipping `publish = true`), and bridge `crates/storage` zero-copy on both read and write via `format_io::convert`.

### Edit
- Create: `crates/format/src/codec/lz4.rs` (copied from `crates/column/src/lz4.rs` preserving Yann Collet's BSD-2-Clause header)
- `crates/format/Cargo.toml`, `Cargo.lock`
- `crates/format/src/{lib.rs, error.rs, format.rs, gdpr.rs, fuzz_entry.rs}`
- `crates/format/src/payload/{mod.rs, search.rs}`
- `crates/format/src/codec/{mod.rs, alp.rs, dict.rs, fsst.rs, nested.rs, numeric.rs, zonemap.rs}`
- `crates/format/src/writer/{mod.rs, rg_encode.rs, concat.rs, tests.rs}`
- `crates/format/src/reader/{mod.rs, meta.rs, plan.rs, eval.rs, materialize.rs, payload.rs, stream.rs, top_k.rs, verify.rs, tests.rs}`
- `crates/format/tests/cetra_bench/*`
- `crates/storage/src/format_io/{mod.rs, convert.rs}`
- `crates/storage/src/engine/{cetra_source.rs, traces_source.rs, metadata_cache.rs}`
- `crates/storage/src/compaction/{job.rs, merge.rs}`
- `crates/storage/src/error.rs`
- `crates/storage/tests/{it/crash.rs, it/bench_support.rs}`

### Steps
1. Copy `crates/column/src/lz4.rs` into `crates/format/src/codec/lz4.rs` (keeping Yann Collet's BSD-2-Clause notice header intact), expose `pub(crate) mod lz4;` in `crates/format/src/codec/mod.rs`, **change its `pub` items to `pub(crate)`** (keeping `ACCEL_DEFAULT`, `Lz4CompressError`, `max_compressed_size`, `compress_fast`, `compress_fast_to_vec` as `pub(crate)` since `format.rs:3218` calls them, and making BOTH `MAX_INPUT_SIZE` and `ACCEL_MAX` plain private `const` — NOT `#[cfg(test)]`, since `clamp_accel` calls `ACCEL_MAX` and `max_compressed_size` uses `MAX_INPUT_SIZE` in production code — so neither `unreachable_pub` nor `dead_code` triggers under `-D warnings`), add `#[cfg(miri)]` scaling to its 5 heavy tests (`fast_reset_across_many_calls_mixed_sizes_matches_decode`: 12 iters; `boundaries_around_64k_limit_roundtrip`: `[65_535, 65_547, 65_548]`; `incompressible_random_and_highly_repetitive_roundtrip`: 4 KiB buffers & 2 accels; `proptest_roundtrip_against_lz4_flex`: `0..=4_096` byte vecs; `limited_output_tight_sweep_and_post_error_reuse`: reduce the `tight_len` loop to `&[0, exact_len - 1]` WITHOUT shrinking `u32_resume` below `LZ4_64K_LIMIT`) so Phase 1.7's Miri gate completes fast, and update `crates/format/src/format.rs` from `cetra_column::lz4::*` to `crate::codec::lz4::*`.
2. Replace all remaining `cetra_column::*` usages across `crates/format/src/` (including `payload/search.rs:10931`!; replace `DataType::cost_decimal()` in `format.rs:3944` & `fuzz_entry.rs` with `PhysicalType::Decimal128 { precision: 38, scale: 18 }` and `COST_DECIMAL_PRECISION`/`COST_DECIMAL_SCALE` in `fuzz_entry.rs:494, 765-766, 1033-1034` with local test constants `38` / `18`) and `crates/format/tests/cetra_bench/*` with `crate::{types, column, bitmap}::*`. Delete the temporary `col_to_fmt_bitmap`/`fmt_to_col_bitmap` bridge from `crates/format/src/lib.rs`, replace `GlobalPool::standalone(MAX_BATCH_DECODED_BYTES)` in `crates/format/src/codec/mod.rs::decode_mini_block_take` with `let mut budget = FixedMemoryBudget::new(MAX_BATCH_DECODED_BYTES);` passed into `DecodedColumn::take(&u32_indices, Some(&mut budget))` (mapping `FormatError::MemoryExceeded` → `FormatError::BoundsExceeded { reason: "mini-block take exceeds MAX_BATCH_DECODED_BYTES" }`), remove the now-redundant `DecodedColumn::Flat(...)` wrapper at the 7 `col.take(...)` call sites (`codec/mod.rs:967-975`, `gdpr.rs:1342-1343`, `reader/materialize.rs:906, 946`, `reader/payload.rs:2399`, `reader/top_k.rs:679, 1604`) since `DecodedColumn::take` returns `DecodedColumn` directly, use `Utf8Buffer::into_raw()` in `codec/nested.rs:5003` for dict-decoded `Events` names, and in `crates/format/src/format.rs:190` re-export `pub use crate::types::MAX_NESTING_DEPTH;` (`= 8`, matching existing `codec/mod.rs:1667-1688` tests).
3. Ensure single-pass UTF-8 decoding with **zero** wire-level UTF-8 re-validation:
   - Mini-block `Utf8` decoders (`Plain`, `Fsst`, `Rle`, `List` child, `PayloadRefs`, `MapUtf8`, `Events`, `Links`) emit `DecodedFlat::Utf8Raw(RawUtf8Buffer)` / `RawUtf8Buffer`.
   - **Replace `FastUtf8Ref<'a>` (`codec/mod.rs:87-108`) with a zero-scan raw-byte view (`bytes: &'a [u8], offsets: &'a [u32]`, constructible from both `&Utf8Buffer` and `&RawUtf8Buffer` with NO `std::str::from_utf8`)**, generalize `utf8_bytes_at`/`utf8_len_at` (`codec/mod.rs:64-82`) to take `(offsets: &[u32], bytes: &[u8])` (via `DecodedFlat::as_utf8_raw_parts()`), and update `SubColUtf8Ref` (`codec/nested.rs:396, 404, 417`), `ResidualMapRef`, `shred_map`, `unshred_map`, `decode_single_map_key`, `unshred_map_keys_only_selected`, and `filter_residual_to_keys` (`reader/eval.rs:3280-3308`, accumulating `(offsets: Vec<u32>, bytes: Vec<u8>)` directly and calling `RawUtf8Buffer::try_new(offsets, bytes)?`) to slice `&[u8]` and build `RawUtf8Buffer` (preventing double UTF-8 validation on shredded map reads!).
   - Ensure every encoder, concatenator, evaluator, Top-K, GDPR, and benchmark path accepts BOTH `DecodedFlat::Utf8` and `DecodedFlat::Utf8Raw` — explicitly updating refutable `if let` / `_ =>` wildcard match sites at `reader/eval.rs:3759, 3795, 3820`, `writer/mod.rs:1054, 1074, 1097, 1335`, `writer/rg_encode.rs:998, 1013, 1374, 1667, 2766, 2883, 2902`, `writer/concat.rs:1164, 1177`, `codec/dict.rs:183, 195, 293, 452, 652, 1092, 1172, 1732, 1900`, `codec/nested.rs:5019, 5041, 5116, 5253`, and `tests/cetra_bench/queries.rs:1371, 1572-1605` `read_str_at`.
   - Update the unit test at `codec/nested.rs:6518-6523` (which previously asserted wire-level UTF-8 rejection on `MapUtf8`) to assert `Ok(flat)` followed by `Err(FormatError::InvalidUtf8)` on `map.keys().clone().validate_utf8()`, and update `reader/tests.rs` / `writer/tests.rs` `DecodedFlat::Utf8` pattern matches on decoded scan outputs to accept `DecodedFlat::Utf8Raw` (or call `validate_utf8()` first).
4. **Preserve `DT01` UTF-8 validation:** `FileDict::decode` (`codec/dict.rs`) calls `RawUtf8Buffer::validate_utf8()` for `DictValueKind::Utf8` so corrupt dictionaries are still rejected on open/`verify_full`.
5. Delete `cetra-column.workspace = true` from `crates/format/Cargo.toml`, flip `publish = false ...` to exact `publish = true` (removing the trailing comment so Phase 1.7's `grep -q '^publish = true$'` matches!), and delete `FormatError::Column(ColumnError)` from `crates/format/src/error.rs`:
   - In `crates/storage/src/error.rs`: remove `FormatError::Column(_)` arms (keeping `InvalidUtf8`/`InvalidBatch`/`Overflow` arms from Phase 1.3), update the unit test at `crates/storage/src/error.rs:1181-1182` from `FormatError::Column(ColumnError::InvalidUtf8)` / `"column"` to `FormatError::InvalidUtf8` / `"invalid_utf8"`, and add assertions for `InvalidBatch` and `Overflow`.
   - In `crates/storage/src/engine/cetra_source.rs:977-982` (`map_format_err`): replace `FormatError::Column(c) => QueryError::Column(c)` with exact arms `FormatError::InvalidBatch { reason } => QueryError::Column(ColumnError::InvalidBatch { reason })` and `FormatError::Overflow { reason } => QueryError::Column(ColumnError::Overflow { reason })` (`InvalidUtf8` is already caught by `err.is_corrupt()` at line 970); and in `FileScanCursor::next_batch` (`cetra_source.rs:2732`), map `Batch::try_new(...)?` via `.map_err(crate::format_io::convert::column_err_to_format)?`.
6. Update `crates/storage` (`format_io/{mod.rs, convert.rs}`, `engine/cetra_source.rs`, `engine/traces_source.rs`, `compaction/{job.rs, merge.rs}`, `error.rs`) and external integration tests (`tests/it/{crash.rs, bench_support.rs}`):
   - Remove the temporary `#![allow(dead_code)]` from `crates/storage/src/format_io/convert.rs` (keeping `from_format_column` and `to_format_bitmap` private `fn`, and `#[cfg(test)] pub(crate) fn to_format_batch` gated to tests so `--lib` has zero `dead_code` warnings!).
   - In `crates/storage/src/compaction/job.rs::push_surviving_spans_batch` (which returns `Result<(), FormatError>`), map `cetra_column::ColumnError` via `.map_err(format_io::convert::column_err_to_format)` (and convert `&DecodedBatch` in `should_erase`/`on_surviving` callbacks via `format_io::convert::from_format_batch(batch.clone())`).
   - Change `write_prepared_to_sink` (`format_io/mod.rs:229`) to take `prepared: PreparedBatch` by value (`write_file_batch_to_sink` and `write_file_batch_with_parallel` already own `prepared` and drop it immediately after).
   - Add `BatchFileWriter::write_owned(&mut self, batch: Batch) -> Result<(), FileWriteError>` calling `convert::to_format_batch_owned(batch)` (zero-copy buffer moves when `Arc` refcount == 1, falling back to `to_format_column_ref` when `strong_count > 1`), **gate `BatchFileWriter::write(&mut self, batch: &Batch)` with `#[cfg(test)]`** (since all 3 non-test callers — `write_prepared_to_sink` and `crates/storage/src/compaction/merge.rs:1109, 1124` — switch to `writer.write_owned(...)`, leaving `write` test-only and preventing `-D dead_code` in `--lib`!), and update `format_io/mod.rs` conversion sites (`BatchFileWriter::new_with_pack_and_mb` line `410` via `convert::to_format_schema(&col_schema)?`, `read_time_column` lines `788-820` and `read_trace_anchors` line `880` via `convert::from_format_batch(batch)?`).
   - `Utf8Raw` validates once on read inside `cetra_column::Utf8Data::try_new`.
   - **External integration tests (`crates/storage/tests/it/{crash.rs, bench_support.rs}`):** these live outside the `cetra_storage` crate and cannot import `pub(crate) format_io::convert`; update `tests/it/crash.rs:682-783` (`scan_cetra_columns`, `read_fixed16` using `.and_then(|s| <[u8; 16]>::try_from(s).ok())`, `read_i64` using `DecodedFlat::Int64`/`ScalarValue::Int64`, `for_each_row`) and `tests/it/bench_support.rs:400-430` directly to `cetra_format::{FormatSchema, FormatField, PhysicalType, DecodedBatch, DecodedColumn, DecodedFlatColumn, DecodedFlat, Utf8Buffer, ScalarValue, Selection}`.

### Tests
- `codec::lz4::tests::*` pass inside `cetra-format`.
- `codec::dict::tests::file_dict_decode_rejects_invalid_utf8`.
- `codec::tests::utf8_mini_block_emits_raw_buffer_and_validates_once_on_convert`.
- `cargo tree -p cetra-format --edges normal --prefix none | awk '{print $1}' | grep -E '^cetra-' | grep -vx 'cetra-format'` returns 0 lines.

### Done When
- `just check-rust`
- `cargo clippy -p cetra-format --test cetra_bench -- -D warnings`
- `cargo tree -p cetra-format --edges normal --prefix none | awk '{print $1}' | grep -E '^cetra-' | grep -vx 'cetra-format'` exits 1 (empty).

### Commit
`refactor(format,storage): vendor pure-Rust lz4 encoder and drop cetra-column dep from cetra-format`

---

## Phase 1.5 — Unified Non-`Seek` Static-Header / Authoritative-Postscript Contract (`.cetra` & `.ctpk`)

**Goal:** Eliminate `Seek` from `CetraWriter`, `ChunkPackBuilder`, and `gdpr` by partitioning static header flags vs. dynamic postscript-only flags across both `FileHeader`/`Postscript` and `PackHeader`/`PackPostscript`.

### Edit
- `crates/format/src/format.rs`
- `crates/format/src/writer/{mod.rs, rg_encode.rs, tests.rs}`
- `crates/format/src/payload/pack.rs`
- `crates/format/src/reader/{meta.rs, mod.rs, tests.rs}`
- `crates/format/src/gdpr.rs`
- `crates/format/src/fuzz_entry.rs`
- `fuzz/corpus/cetra_file/*`
- `crates/storage/src/format_io/mod.rs`
- `crates/storage/src/compaction/merge.rs`

### Contracts

```rust
// crates/format/src/format.rs
pub const STATIC_FILE_FLAGS: u16 = FLAG_ENCRYPTED | FLAG_L1_COMPACT;
pub const DYNAMIC_FILE_FLAGS: u16 =
    FLAG_HAS_PACK_REFS | FLAG_HAS_SHREDDED_MAPS | FLAG_HAS_TRIGRAM_INDEX | FLAG_HOT_TAIL_LZ4;

pub const STATIC_PACK_FLAGS: u16 = PACK_FLAG_ENCRYPTED;
pub const DYNAMIC_PACK_FLAGS: u16 =
    PACK_FLAG_TOC_LZ4 | PACK_FLAG_HAS_TRIGRAM | PACK_FLAG_HAS_DICT | PACK_FLAG_TOC_ZSTD | PACK_FLAG_HAS_POSTING;

// Header decode & cross-check rules:
// 1. FileHeader::decode: reject (flags & !STATIC_FILE_FLAGS) != 0, enc_envelope_offset != 0,
//    enc_envelope_len != 0, or required_features != 0.
// 2. FileHeader vs Postscript (meta.rs & reader/mod.rs):
//    hdr.format_version == ps.format_version
//    && hdr.flags == (ps.flags & STATIC_FILE_FLAGS)
//    && hdr.checksum_alg == CHECKSUM_ALG_CRC32C
//    (remove hdr.required_features != ps.required_features; keep hdr.table_kind == schema_meta.table_kind until Phase 1.6).
// 3. PackHeader::decode: reject (flags & !STATIC_PACK_FLAGS) != 0, enc_envelope_offset != 0,
//    enc_envelope_len != 0, or required_features != 0.
// 4. PackHeader vs PackPostscript (pack.rs):
//    hdr.format_version == ps.format_version
//    && hdr.pack_id == ps.pack_id
//    && hdr.flags == (ps.flags & STATIC_PACK_FLAGS)
//    (remove hdr.required_features != ps.required_features).
```

### Steps
1. Add `STATIC_FILE_FLAGS`, `DYNAMIC_FILE_FLAGS`, `STATIC_PACK_FLAGS`, `DYNAMIC_PACK_FLAGS` in `crates/format/src/format.rs`, update `FileHeader::decode` and `PackHeader::decode` per Contracts, and update `header_postscript_exact_sizes_and_roundtrip` (`format.rs:3762, 3807`) so `FileHeader`/`PackHeader` tests pass static flags only (moving dynamic flags to `Postscript`/`PackPostscript`).
2. Update `CetraWriter<W: Write, PW: Write = Cursor<Vec<u8>>>` in `writer/{mod,rg_encode}.rs`: drop `+ Seek`, remove `start_offset` (reusing existing `cur_data_offset` initialized to `FILE_HEADER_LEN`), write the final static `FileHeader::encode()` immediately in `new_inner`, remove `seek()`/`stream_position()` from `new_inner` and `finish_into_inner`, and add `use std::io::{Seek, SeekFrom};` inside `writer/tests.rs` (for `writer/tests.rs:1211`).
3. Update `ChunkPackBuilder<W: Write>` in `payload/pack.rs`: drop `+ Seek`, remove `start_offset` (reusing existing `written_len` initialized to `PACK_HEADER_LEN`), write the final static `PackHeader::encode()` immediately in **all three constructors** (`new`, `new_with_dict`, and `new_streaming`, replacing the 48 zero-byte placeholder in `new`/`new_with_dict`!), remove `seek()`/`stream_position()` from `finish_into_inner`, and update ALL FOUR `PackHeader::flags` test sites in `payload/pack.rs`:
   - `payload/pack.rs:6113-6138`: set `ps.flags &= !(PACK_FLAG_TOC_LZ4 | PACK_FLAG_TOC_ZSTD)`, set `hdr.flags = ps.flags & STATIC_PACK_FLAGS`, and **delete** lines `6127` (`ps.flags = hdr.flags;`) and `6137` (`hdr.flags = ps.flags;`) so dynamic flags stay on `ps.flags` and never leak into `hdr.flags`.
   - `payload/pack.rs:6338`, `6401`, and `6514`: mask `hdr.flags = ps.flags & STATIC_PACK_FLAGS` (preventing `.unwrap()` panic at `6518` and early header failure on tests #7/#8).
4. Update cross-checks in `reader/meta.rs:427`, `reader/mod.rs:952`, `payload/pack.rs:2544`, and `payload/pack.rs:5229` per Contracts.
5. Drop `+ Seek` bounds from `gdpr.rs`, `crates/storage/src/format_io/mod.rs`, and `crates/storage/src/compaction/merge.rs`.
6. Regenerate `fuzz/corpus/cetra_file/*` seeds (`cargo test -p cetra-format --lib fuzz_entry::tests::write_seed_corpus -- --ignored`) so committed seeds match the non-`Seek` static-header wire contract and `fuzz_entry::tests::` replay passes.

### Tests
- `writer::tests::cetra_writer_streams_to_non_seekable_writer` (`L0Fast` and `L1Compact` via a `Write`-only wrapper without `Seek` + `verify_full`).
- `payload::pack::tests::chunk_pack_builder_streams_to_non_seekable_writer` (+ `ChunkPackReader::verify_full`).
- `reader::tests::header_rejects_dynamic_flag_bits_and_static_flag_mismatch`.
- `payload::pack::tests::pack_header_rejects_dynamic_flag_bits_and_encrypted_mismatch`.

### Done When
- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --all-features -- -D warnings`
- `cargo nextest run -p cetra-format`
- `cargo nextest run -p cetra-storage --lib -- format_io:: compaction:: golden_tests::`

### Commit
`feat(format,storage): adopt unified non-Seek static-header / authoritative-postscript wire contract`

---

## Phase 1.6 — Remove `TableKind` & Hardcoded OTel Column Lists; Generic Layout Hints & `TimeRange` Column

**Goal:** Remove `TableKind` from `FileHeader` (byte 8 reserved `0`) and `FileSchemaMeta`, replace all 8 OTel column lists and hardcoded `"trace_id"`/`"start_time"` references with generic `WriteOptions` layout hints, explicit `TimeRange::column`, schema-evolution `expected_schema` verification, and `Option<WriteOptions>` on streaming GDPR rewrite, moving Cetra's presets into `crates/storage/src/format_io/presets.rs`.

### Edit
- `crates/format/src/{format.rs, lib.rs, gdpr.rs, fuzz_entry.rs}`
- `fuzz/corpus/cetra_file/*`
- `crates/format/src/writer/{mod.rs, rg_encode.rs, tests.rs}`
- `crates/format/src/reader/{meta.rs, mod.rs, plan.rs, eval.rs, stream.rs, top_k.rs, verify.rs, tests.rs}`
- `crates/format/tests/cetra_bench/queries.rs`
- Create: `crates/storage/src/format_io/presets.rs`
- `crates/storage/src/format_io/mod.rs`
- `crates/storage/src/engine/{cetra_source.rs, metadata_cache.rs}`
- `crates/storage/src/compaction/job.rs`
- `crates/storage/src/test_support.rs`
- `crates/storage/tests/it/bench_support.rs`

### Contracts

```rust
// crates/format/src/format.rs
// FileHeader byte [8] is `reserved_kind: u8` (MUST be 0 on write and validated == 0 on decode).
// FileSchemaMeta: delete `table_kind` field and delete leading `table_kind: u8` byte from encode_schema/decode_schema.

// crates/format/src/writer/mod.rs
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutHints {
    pub core_col_tiers: Vec<Vec<String>>,
    pub hot_shredded_map_cols: Vec<String>,
    /// Tier index after which `HotShredded` map sub-columns are placed; if `None` or
    /// `>= core_col_tiers.len()`, `HotShredded` is emitted immediately before `OtherShredded` (never dropped).
    pub hot_shredded_after_tier: Option<usize>,
    pub wide_cols: Vec<String>,
    pub dict_hint_cols: Vec<String>,
    pub l0_dict_exclude_cols: Vec<String>,
    pub high_cardinality_cols: Vec<String>,
    /// Columns whose values are unique per row so `build_rg_sbbf` skips sort+dedup in `L1Compact`
    /// (`["span_id", "score_id"]` in Cetra presets; NOT `"trace_id"`, which must still dedup in L1!).
    pub unique_bloom_cols: Vec<String>,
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

pub struct WriteOptions {
    pub profile: WriteProfile,
    pub sort_cols: Vec<u16>,
    pub bloom_cols: Vec<String>,
    pub hot_bloom_col: Option<String>,
    pub payload_cols: Vec<String>,
    pub narrow_trigram_cols: Vec<String>,
    pub layout: LayoutHints,
    pub row_group_size: usize,
    pub max_row_group_bytes: usize,
    pub mini_block_size: usize,
    pub zstd_level: i32,
    pub compress_hot_tail_lz4: bool,
    pub pack_id: Option<[u8; 16]>,
    pub write_threads: usize,
    pub executor: Option<Arc<dyn TaskExecutor>>,
}
impl WriteOptions {
    /// Generic defaults: empty `sort_cols`/`bloom_cols`/`payload_cols`/`narrow_trigram_cols`,
    /// `hot_bloom_col: None` (NOT `"trace_id"`!), `layout: LayoutHints::default()`, and profile-derived
    /// `row_group_size`/`max_row_group_bytes`/`mini_block_size`/`zstd_level`/`compress_hot_tail_lz4`.
    pub fn new(profile: WriteProfile) -> Self;
}
// Also remove `.field("table_kind", ...)` from `fmt::Debug for CetraWriter`, replace `table_kind` with
// `layout` in `fmt::Debug` (`writer/mod.rs:206`) and `PartialEq` (`writer/mod.rs:227`) for `WriteOptions`,
// and re-export `LayoutHints` in `crates/format/src/lib.rs:69`.

// crates/format/src/reader/mod.rs
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TimeRange {
    pub column: Option<String>,
    pub min_ns: Option<i64>,
    pub max_ns: Option<i64>,
}
impl TimeRange {
    pub fn unbounded() -> Self { Self::default() }
    pub fn new(column: impl Into<String>, min_ns: Option<i64>, max_ns: Option<i64>) -> Self {
        Self { column: Some(column.into()), min_ns, max_ns }
    }
    pub fn is_empty(&self) -> bool {
        matches!((self.min_ns, self.max_ns), (Some(lo), Some(hi)) if lo > hi)
    }
    pub fn is_all(&self) -> bool {
        self.min_ns.is_none() && self.max_ns.is_none()
    }
    pub fn min_ns_or_min(&self) -> i64 { self.min_ns.unwrap_or(i64::MIN) }
    pub fn max_ns_or_max(&self) -> i64 { self.max_ns.unwrap_or(i64::MAX) }
    pub fn bounds_ns(&self) -> (i64, i64) { (self.min_ns_or_min(), self.max_ns_or_max()) }
}
// Internal reader entrypoints (`plan.rs`, `stream.rs`, `top_k.rs`) take `&TimeRange`;
// post-resolution parallel workers (`eval_phase1_mb_narrow_static` in `reader/eval.rs:174, 301`) take
// `Copy` `'static` `time_bounds: (i64, i64)` (avoiding capturing `&TimeRange` in `'static` `move` closures!).
// Update `cetra_source.rs:1327-1328, 2400-2401, 2541-2542, 3176` (`self.plan.time_range.clone()`), `plan.rs`, and `eval.rs`.

// crates/format/src/reader/verify.rs
/// When `expected_schema` is `Some(expected)`, verifies schema-evolution compatibility
/// (not strict equality, so older files written before adding nullable columns still pass):
///   - every field in `self.meta.schema_meta.schema` must exist in `expected` with identical `data_type`;
///   - every non-nullable field in `expected` must exist in `self.meta.schema_meta.schema`.
/// Any mismatch returns `FormatError::Corrupt { reason: "schema mismatch against expected schema" }`.
pub fn verify_full_with_pack(
    &self,
    pack: Option<([u8; 16], &ChunkPackReader)>,
    expected_rows: u64,
    expected_schema: Option<&FormatSchema>,
) -> Result<(), FormatError>;

// crates/format/src/gdpr.rs — preserves existing Arc<dyn RangeReader> + Bitmap-returning FErase + FSurv generics,
// adding ONLY `write_options: Option<WriteOptions>`!
pub fn gdpr_rewrite_single_file_streaming<WS, WP, FErase, FSurv>(
    old_cetra: Arc<dyn RangeReader>,
    old_pack: Option<([u8; 16], Arc<dyn RangeReader>)>,
    new_pack_id: [u8; 16],
    cetra_out: WS,
    pack_out: Option<WP>,
    write_options: Option<WriteOptions>,
    cancel: Option<&Arc<dyn CancelFlag>>,
    should_erase: &mut FErase,
    on_surviving_batch: &mut FSurv,
) -> Result<(WS, Option<WP>, SingleFileGdprStats), FormatError>
where
    WS: Write,
    WP: Write,
    FErase: FnMut(&DecodedBatch) -> Result<Bitmap, FormatError>,
    FSurv: FnMut(&DecodedBatch) -> Result<(), FormatError>;
```

`cetra-storage` `TimeRange` column mapping (`crates/storage/src/format_io/mod.rs::time_column`):
- `FileTable::Spans` → `"start_time"` (`spans::START_TIME`)
- `FileTable::Traces` → `"start_time"` (`traces::START_TIME`)
- `FileTable::Scores` → `"created_at"` (`scores::CREATED_AT`)

### Steps
1. Delete `pub enum TableKind` from `crates/format/src/{format.rs, lib.rs}`, enforce `reserved_kind == 0` in `FileHeader::decode`, remove `table_kind` from `FileSchemaMeta`, `encode_schema`/`decode_schema` (updating all 3 hand-crafted raw `decode_schema` test buffers in `format.rs`: `4011`, `4238`, `5122` to omit the leading `TableKind` byte), `reader/{meta,mod,verify}.rs` (cleaning up any now-unused `header_opt` binding at `reader/meta.rs:425`), and `writer/mod.rs` (`fmt::Debug` for `CetraWriter`, plus `fmt::Debug` and `PartialEq` for `WriteOptions`). Implement the schema-evolution compatibility check for `expected_schema` in `verify_full_with_pack`.
2. Delete all 8 hardcoded OTel column lists from `crates/format/src/writer/mod.rs`; add `LayoutHints` (including `unique_bloom_cols`, re-exported from `crates/format/src/lib.rs:69`) and `WriteOptions::new(profile)`; update `classify_locality_group` (`writer/mod.rs:2180`) to read `self.options.layout.wide_cols`.
3. Update `crates/format/src/writer/rg_encode.rs` (`core_column_plan`, `promote_generic_wide_utf8_cols`, `is_rg0_dict_candidate`, `eval_rg0_dict_candidate`, lines `546` & `836` using `self.options.layout.hot_shredded_map_cols.contains(...)` instead of `== "metadata"`, and `build_rg_sbbf` line `1987` using `self.options.layout.unique_bloom_cols.contains(...)` instead of `matches!(col_name, "span_id" | "score_id")`) to read `self.options.layout`:
   - **`core_column_plan` exact ordering:** track `let mut placed = vec![false; fields.len()];` to deduplicate across tiers. When `layout.core_col_tiers` is non-empty, for each tier `t` in `0..core_col_tiers.len()` iterate `(cidx, field)` in **schema order** (emitting `CoreWriteStep::Col(cidx)` and setting `placed[cidx] = true` when `logical_locality[cidx] == LocalityGroup::Core && !placed[cidx] && tier.iter().any(|n| n == &field.name)`), insert `HotShredded` immediately after tier `t` when `hot_shredded_after_tier == Some(t)`, then emit `HotShredded` if not yet emitted, then emit `OtherShredded`, and finally emit all remaining `!placed[cidx]` `Core` columns in schema order (reproducing `rg_encode.rs:131-156` byte-for-byte!). When `layout.core_col_tiers` is empty, emit all `Core` columns in schema order, then `HotShredded`, then `OtherShredded`.
4. Update `TimeRange` across `reader/{mod,plan,eval,stream,top_k}.rs` and `tests/cetra_bench/queries.rs` (passing `"start_time"` for `TableKindBench::Spans` and `"created_at"` for `TableKindBench::Scores`): delete `find_time_column`'s `"start_time"`/`"timestamp"` hardcode and add `resolve_time_column(schema, time_range) -> Result<Option<usize>, FormatError>`: if `time_range.is_all()` return `Ok(None)`; if `time_range.column.is_none()` while bounds are set return `Err(FormatError::SchemaMismatch { reason: "time_range bounds require a column name" })`; if the named column is absent from the file schema return `Ok(None)` (schema evolution); if present with a type other than `PhysicalType::TimestampNs { .. }` return `Err(FormatError::SchemaMismatch { .. })`. Validate `resolve_time_column` inside `scan_top_k_multi`'s per-reader validation loop (`top_k.rs:530-542`) before the `early_empty` check so single-file and multi-file error semantics match, and pass `Copy` `'static` `time_bounds: (i64, i64)` (`time_range.bounds_ns()`) into `eval_phase1_mb_narrow_static` (`reader/eval.rs:174, 301`).
5. Add ONE shared `#[cfg(test)] pub(crate) fn test_spans_write_options(profile: WriteProfile) -> WriteOptions` (plus `traces`/`scores` variants) in `crates/format/src/writer/mod.rs` used by all 9 `#[cfg(test)]` modules in `crates/format/src/` (`writer/tests.rs`, `reader/{tests,eval,verify,stream,mod,meta}.rs`, `gdpr.rs`, `fuzz_entry.rs`), plus matching preset helpers in `tests/cetra_bench/queries.rs` (for `TableKindBench::Spans`/`Scores` so benchmark presets keep identical 6-tier `LayoutHints`/`unique_bloom_cols`/blooms/payloads/trigrams!).
6. Update `gdpr.rs`: add `write_options: Option<WriteOptions>` to `gdpr_rewrite_single_file_streaming`, remove `"trace_id"` hardcode from `derive_write_options_from_meta` (preserving whichever column has `COL_FLAG_BLOOM_IN_HOT_TAIL`, reconstructing `opts.layout.wide_cols` from `meta.col_dir[i].locality_group == LocalityGroup::WideRow`, and setting `opts.layout.auto_promote_wide_utf8 = false`). When caller passes `write_options: Some(mut opts)`, always override `opts.pack_id = written_pack_id`, **always override `opts.payload_cols` from the input file's `ExternalPayload` columns** (matching `gdpr_rewrite_day:1129` so Pass B's prechunked `PayloadRefRow`s are never dropped!), and preserve `meta.schema_meta.sort_cols` if `opts.sort_cols.is_empty()`.
7. Create `crates/storage/src/format_io/presets.rs` with `write_options_for_table(table: FileTable, profile: WriteProfile) -> WriteOptions` constructed via `let mut opts = WriteOptions::new(profile);` (NOT an exhaustive struct literal, so M1b field additions never break `presets.rs`!) encoding Cetra's exact layout:
   - `core_col_tiers` (6 tiers, reproducing `rg_encode.rs:131-156` identically):
     - Tier 0: `["status", "span_kind", "model", "name", "data_type", "value_num", "value_str"]`
     - Tier 1: `["start_time", "created_at"]`
     - Tier 2: `["trace_id"]`
     - Tier 3: `["cost_total", "total_tokens"]`
     - Tier 4: `["span_id", "score_id", "parent_span_id", "user_id", "session_id", "end_time", "ingest_time"]`
     - Tier 5: `["duration_ns", "environment", "provider", "service_name", "release"]`
   - `hot_shredded_map_cols = ["metadata"]`, `hot_shredded_after_tier = Some(1)`,
   - `wide_cols` (exact 14 names from `WIDE_ROW_COL_NAMES`), `dict_hint_cols` (exact names from `KNOWN_LOW_CARD_DICT_COLS`), `l0_dict_exclude_cols = ["session_id", "user_id"]`, `high_cardinality_cols = ["trace_id", "span_id", "parent_span_id", "score_id"]`, `unique_bloom_cols = ["span_id", "score_id"]`, `auto_promote_wide_utf8 = false`,
   - `bloom_cols`, `hot_bloom_col = Some("trace_id")`, `payload_cols`, and `narrow_trigram_cols` matching existing per-table defaults.
8. Update `crates/storage/src/{format_io/mod.rs, engine/cetra_source.rs, engine/metadata_cache.rs, compaction/job.rs, test_support.rs}` and `crates/storage/tests/it/bench_support.rs`:
   - In `format_io/mod.rs`: declare `pub(crate) mod presets;`, update `BatchFileWriter::new_with_pack_and_mb` (`format_io/mod.rs:403`) from `WriteOptions::for_table(table_kind(table), profile)` to `presets::write_options_for_table(table, profile)`, delete dead `pub(crate) fn table_kind` at `format_io/mod.rs:32`, and update the `table_kind` test assertion at `format_io/mod.rs:1053`,
   - In `cetra_source.rs`: reuse existing `format_io::time_column(self.table)` (`format_io/mod.rs:97`) to construct `TimeRange::new(...)`, clone `self.plan.time_range.clone()` at line `3176`, and update the 4 test sites (`cetra_source.rs:4923, 5352, 5502, 6504`) to `crate::format_io::presets::write_options_for_table(FileTable::Spans, ...)`,
   - Update `metadata_cache.rs:303` and `tests/it/bench_support.rs:421` from `WriteOptions::for_table(...)` to `WriteOptions::new(...)` / presets,
   - `verify_cetra_file` passes `Some(&to_format_schema(&file.table.column_schema())?)` as `expected_schema`,
   - `compaction/job.rs:1059` passes `Some(opts)` to `gdpr_rewrite_single_file_streaming` where `opts = presets::write_options_for_table(FileTable::Spans, WriteProfile::L1Compact)` with `opts.sort_cols = format_io::sort_col_indices(FileTable::Spans)` and `opts.pack_id = Some(new_pack_id)` (preserving Cetra's 6-tier S3 locality & blooms across GDPR rewrites!),
   - `test_support.rs::cetra_rows` replaces the `meta.schema_meta.table_kind` switch with column-presence inference (`schema.index_of("score_id").is_some()` → `scores_schema()`, `schema.index_of("span_count").is_some()` → `traces_schema()`, else `spans_schema()`).
9. Regenerate `fuzz/corpus/cetra_file/*` seeds (`cargo test -p cetra-format --lib fuzz_entry::tests::write_seed_corpus -- --ignored`) so committed seeds match the `TableKind`-free `FileHeader`/`FileSchemaMeta` wire layout and `fuzz_entry::tests::` replay passes.

### Tests
- `writer::tests::layout_hints_interleave_hot_shredded_maps_at_configured_tier`.
- `format::tests::file_header_rejects_nonzero_reserved_byte8`.
- `reader::tests::time_range_prunes_arbitrary_timestamp_column_name` (plus rejects non-timestamp column with `SchemaMismatch`).
- `gdpr::tests::streaming_rewrite_preserves_caller_write_options_and_hot_bloom_without_trace_id`.

### Done When
- `just check-rust`
- `cargo clippy -p cetra-format --test cetra_bench -- -D warnings`
- `rg -n '\bTableKind\b|HOT_ANALYTICS_TIER|WIDE_ROW_COL_NAMES|KNOWN_LOW_CARD_DICT_COLS' crates/format/src/` exits 1 (0 matches).

### Commit
`refactor(format,storage): remove TableKind and OTel hardcodes in favor of generic layout hints`

---

## Phase 1.7 — Docs/Spec Sync, `check-format-boundary`, Rust `1.88` MSRV CI, & M1a Verification Gates

**Goal:** Add `just check-format-boundary`, `just format-msrv-toolchain`, `just check-format-msrv`, the Rust `1.88.0` MSRV CI job, `--test cetra_bench` in `just lint`, and `cetra_file` in `nightly.yml`; synchronize `AGENTS.md`, `docs/spec/{03-storage.md, 05-query.md}`, `docs/roadmap.md`, and `docs/mvp-decisions.md`; and verify all M1a automated zero-regression gates (`just check-rust`, MSRV `1.88.0`, Miri on pure-Rust/SIMD modules, fuzz replay, and `STATAM_BENCH_SCALE=full` `cetra_bench`).

### Edit
- `justfile` (add `check-format-boundary`, `format-msrv-toolchain`, `check-format-msrv`, wire `check-format-boundary` into `check-rust`, and append `--test cetra_bench` directly to the existing `cargo clippy --workspace --all-targets --all-features ...` command in `lint` — NO `-p` flag, matching `--test ingest_bench` etc.)
- `.github/workflows/ci.yml` (add `check-format-boundary` to `rust-policy`, add `rust-format-msrv` job calling `just format-msrv-toolchain` + `just check-format-msrv` + `just assert-clean`, include in `ci-ok.needs`)
- `.github/workflows/nightly.yml` (add `cetra_file` to `fuzz.strategy.matrix.target`)
- `AGENTS.md` (add `crates/format` to Layout and Crate dependency graph, update stale `Parquet` storage wording at lines 11 & 116 to `.cetra`/`.ctpk` with `.parquet` export, document `check-format-boundary` and `check-format-msrv`, note controlled SIMD `unsafe` inside `crates/format` only)
- `docs/spec/03-storage.md` (replace `Statam`/`.statam`/`.stpk`/`STM0`/`SPK0`/`TableKind` with `cetra-format`/`.cetra`/`.ctpk`/`CTR1`/`CPK1`, `<pack_uuidv7>.ctpk`, schema-based verification)
- `docs/spec/05-query.md` (replace `StatamSource`/`Statam`/`.stpk` with `CetraSource`/`cetra-format`/`.ctpk`)
- `docs/roadmap.md` (mark Track `ST` Done; add Track `CF — Cetra format` row referencing `plans/cetra-format/00-design.md` and `D-CF-1`–`D-CF-9`)
- `docs/mvp-decisions.md` (update MVP scope summary, amend `D172`, `D190`, `D-N-8` — noting that `publish = true` causes `tools/packaging/notices.sh` to include `cetra-format 0.1.0 (Apache-2.0)` in `THIRD-PARTY-NOTICES.md` — and `D-ST-1`–`D-ST-5`, add `## Track CF — Cetra format` with `D-CF-1`–`D-CF-9`)

### Contract: `justfile` Recipes & `rust-format-msrv` CI Job

```bash
check-format-boundary:
    #!/usr/bin/env bash
    set -euo pipefail
    grep -q 'Apache License' crates/format/LICENSE
    grep -q 'Version 2.0' crates/format/LICENSE
    test -s crates/format/NOTICE
    grep -q '^license = "Apache-2.0"$' crates/format/Cargo.toml
    grep -q '^publish = true$' crates/format/Cargo.toml
    grep -q '^rust-version = "1.88"$' crates/format/Cargo.toml
    ws_deps=$(cargo tree --locked -p cetra-format --edges normal,build --prefix none | awk '{print $1}' | grep -E '^cetra-' | grep -vx 'cetra-format' || true)
    if [ -n "$ws_deps" ]; then
      echo "cetra-format must not depend on workspace crates: $ws_deps" >&2
      exit 1
    fi
    ee_files=$(git grep -l 'SPDX-License-Identifier: Elastic-2.0' -- crates/format/ || true)
    if [ -n "$ee_files" ]; then
      echo "Elastic-2.0 file found inside crates/format/: $ee_files" >&2
      exit 1
    fi
    cli_arrow=$(cargo tree --locked -p cetra-cli --edges normal --prefix none | awk '{print $1}' | grep -E '^arrow(-|$)' || true)
    if [ -n "$cli_arrow" ]; then
      echo "cetra-cli default features must not pull arrow crates (D-ST-1): $cli_arrow" >&2
      exit 1
    fi

# Install the Rust 1.88.0 MSRV toolchain for cetra-format checks.
format-msrv-toolchain:
    rustup toolchain install 1.88.0 --profile minimal --no-self-update

# Check cetra-format compiles cleanly on its published MSRV (Rust 1.88.0).
check-format-msrv:
    RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --lib --tests
```

Exact `rust-format-msrv` job in `.github/workflows/ci.yml` (follows `AGENTS.md` rule: every workflow `run:` step calls a `just` recipe and ends with `just assert-clean`):
```yaml
  rust-format-msrv:
    name: Rust MSRV 1.88 (cetra-format)
    runs-on: ubuntu-latest
    timeout-minutes: 15
    env:
      # Override workflow RUSTFLAGS (-Clinker-features=-lld requires Rust 1.90+).
      RUSTFLAGS: ""
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          persist-credentials: false
      - name: Install just
        uses: taiki-e/install-action@fe3acb53a98b62c772db35de75ce0e4595e7ca8c # v2.90.8
        with:
          tool: just@1.59.0
      - run: just format-msrv-toolchain
      - run: just check-format-msrv
      - run: just assert-clean
```

### Steps
1. Add `check-format-boundary`, `format-msrv-toolchain`, and `check-format-msrv` to `justfile`, include `check-format-boundary` in `check-rust`, and append `--test cetra_bench` directly to the existing `cargo clippy --workspace --all-targets --all-features ...` line in `lint` (without `-p`, matching `--test ingest_bench` etc.).
2. Update `.github/workflows/ci.yml` (`rust-policy`, `rust-format-msrv`, `ci-ok.needs`) and `.github/workflows/nightly.yml` (`cetra_file` in fuzz matrix).
3. Update `AGENTS.md`, `docs/spec/03-storage.md`, `docs/spec/05-query.md`, `docs/roadmap.md`, and `docs/mvp-decisions.md`.
4. Run all **M1a Automated Verification Gates** (`00-design.md` § 4):
   - **Workspace & boundary:** `just check-rust` (includes `check-format-boundary`, `check-ee`, `check-golden`, `deny-policy`).
   - **Workflows & docs:** `just check-workflows` and `just check-docs`.
   - **MSRV `1.88.0`:** `just check-format-msrv`.
   - **Miri (pure-Rust/SIMD modules, zero C `zstd-sys` FFI):** `PROPTEST_CASES=4 MIRIFLAGS="-Zmiri-disable-isolation" cargo +nightly miri test -p cetra-format --lib -- simd:: bitmap:: types:: column:: codec::alp:: codec::fsst:: codec::lz4:: codec::zonemap::`.
   - **Fuzz replay:** `cargo test -p cetra-format --lib fuzz_entry::tests::`.
   - **In-workspace benchmark gate:** `STATAM_BENCH_SCALE=full cargo test --release -p cetra-format --test cetra_bench -- --nocapture`, recording stored bytes on `W1`–`W4`, S3 GET/byte counts, cold-open Hot Tail size (`<= 192 KiB`), and latency vs. `9207b30` baseline.

### Tests
- `just check-format-boundary`, `just check-format-msrv`, `just check-ee`, `just check-workflows`, `just check-docs`.
- `fuzz_entry::tests::replay_corpus_and_regressions` passes on all 23 seeds in `fuzz/corpus/cetra_file/`.
- Miri passes with 0 UB on all pure-Rust/SIMD modules (`simd::`, `bitmap::`, `types::`, `column::`, `codec::{alp,fsst,lz4,zonemap}::`).

### Done When
- `just check-rust`
- `just check-format-msrv`
- `just check-workflows`
- `just check-docs`
- `PROPTEST_CASES=4 MIRIFLAGS="-Zmiri-disable-isolation" cargo +nightly miri test -p cetra-format --lib -- simd:: bitmap:: types:: column:: codec::alp:: codec::fsst:: codec::lz4:: codec::zonemap::`
- `cargo test -p cetra-format --lib fuzz_entry::tests::`
- `STATAM_BENCH_SCALE=full cargo test --release -p cetra-format --test cetra_bench -- --nocapture`

### Commit
`docs,ci(format): sync specs/decisions for cetra-format, add MSRV 1.88 + boundary guards, and verify M1a gates`
