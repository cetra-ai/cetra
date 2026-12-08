# Cetra Format (`cetra-format`) — Open Adoption & Ecosystem Design Document

**Status:** Finalized — passed Round 4 independent cold review (**0 Blockers, 0 Majors**; ready to commit to `docs/plans/cetra-format/00-design.md`)  
**Scope:** Rename Statam to the **Cetra format** (`.cetra`), decouple it cleanly from `cetra-column`, finalize wire format `v1`, and build the full v1 open-source adoption ecosystem inside `cetra-ai/cetra` under `Apache-2.0` to drive broad community usage and Cetra platform discovery.

---

## 1. Goals & Non-Goals

### Goals

1. **One unified brand, one monorepo (`cetra-ai/cetra`):** Rename the internal Statam format cleanly to the **Cetra format** (`.cetra` data files with `CTR1`/`1RTC` magic, `.ctpk` sibling/shared chunk packs with `CPK1`/`1KPC` magic) and keep all core code inside `cetra-ai/cetra` so every crate download, PyPI/npm install, benchmark share, and GitHub star compounds Cetra's discoverability.
2. **Enterprise-ready open-source trust:** Publish `cetra-format`, `cetra-format-datafusion`, and all ecosystem bindings uniformly under **`Apache-2.0`** with zero dependency on `cetra-column`, `cetra-storage`, `cetra-server`, or any `ee/` Elastic-2.0 code, backed by a frozen `v1` wire specification, backward-compatibility promise, and conformance vectors.
3. **Zero-friction single-file UX + seamless Cetra bucket access:** Support both **self-contained single-file `.cetra`** (embedding the content-addressed chunk pack and search indexes inside one file/URL for external datasets) and **external `.ctpk` packs** (used 1:1 by Cetra L1 `spans` partitions per `D-ST-2`, and N:M capable in the wire format), using one identical pack format and deterministic zero-probe path resolution.
4. **First-class speed everywhere, zero regression on Cetra:** Achieve 100% safe, zero-copy buffer handoff for **both** Cetra's internal `cetra-column` path and external Arrow / DuckDB / Python / Polars / DataFusion / WASM paths from a single shared codec & Sans-I/O engine, preserving Cetra's 43k spans/s ingest and 1-GET cold-open invariants.
5. **Meet developers in the tools they already run:** Deliver v1 integrations under one consistent package name (`cetra-format`) across **Rust/Arrow (`crates.io`)**, **CLI (`cetra-format` + lightweight `cetra format`)**, **Python/Polars/PyArrow (`PyPI`)**, **Hugging Face Hub & `datasets`**, **DuckDB Community Extension (`read_cetra`)**, **Apache DataFusion**, and **TypeScript/WASM (`npm install cetra-format`)**.
6. **Convert format adoption into Cetra platform adoption:** Turn the custom format from a perceived lock-in risk into a commercial advantage (*"Your Cetra S3/R2 bucket is open `.cetra` files — query it directly from DuckDB, Polars, or DataFusion anytime"*), backed by a zero-setup live browser-to-R2 demo and brutally honest benchmarks.

### Non-Goals (v1)

- **Splitting into a separate GitHub repository:** Only revisit much later if external co-maintainers or competing vendors require independent governance.
- **Publishing `cetra-column`:** `cetra-column` remains a private (`publish = false`, `MIT`) internal crate for `cetra-query` and `cetra-storage`; external consumers never depend on it.
- **Inventing a table/catalog format (Iceberg / Delta / Lance manifest replacement):** `.cetra` is a file format (like Parquet or Vortex). Multi-file discovery uses standard directory/URL globs, DataFusion `ListingTable`, and deterministic `.ctpk` resolution — not a new transactional table spec.
- **General full-text relevance ranking (BM25 / Lucene / Tantivy):** `.cetra` accelerates exact and case-insensitive substring search (`LIKE`/`ILIKE`/`CONTAINS`), including multilingual and CJK text, without running a search cluster; it does not compete with ranked full-text search engines.
- **Write/encode support in WASM or non-Rust native SDKs (Go, Java, C++, Spark):** Deferred to v2 based on community pull.
- **Backward compatibility with unreleased `.statam` / `.stpk` v0 files:** Cetra is unreleased; all internal callers, fuzzers, and golden fixtures migrate cleanly with zero legacy shims.

---

## 2. Architecture

### 2.1 Monorepo & Workspace Topology

To prevent foreign-ABI targets (PyO3, DuckDB C++ shim, `wasm-bindgen`) and DataFusion's dependency tree from breaking `cargo nextest --workspace --all-features` or `just deny-policy` on the Cetra server workspace:

- **Root Cargo workspace (`crates/*`):** Contains `crates/format` (`cetra-format`, `Apache-2.0`, `publish = true` with independent semver `0.1.0` and explicit `rust-version = "1.88"` verified by a dedicated MSRV CI job) alongside Cetra's existing crates (`cetra-column`, `cetra-storage`, `cetra-server`, `cetra-cli`, etc.). `cetra-format` has **zero workspace dependencies**; its optional `arrow` feature depends directly on `arrow-array`, `arrow-buffer`, `arrow-data`, `arrow-ipc`, `arrow-schema` (matching the workspace `arrow 59.x` family so `cargo deny` sees one version without pulling the 10-crate umbrella `arrow` package), plus `flatbuffers` (already pulled transitively by `arrow-ipc`, exposed directly to enforce strict `VerifierOptions` caps on untrusted `arrow_schema_ipc` bytes); its optional `object_store` feature depends on `object_store` with `default-features = false` (zero cloud/TLS deps pulled by `cetra-format` under root `deny.toml` `all-features = true`; callers opt into `aws`/`gcp`/`azure`/`http`); and its write/encode/dict-training modules are gated behind a default-on `write` feature disabled on `wasm32` (with C `zstd` strictly under non-`wasm32` target dependencies and an explicit compile-time error if `wasm32` + `write` are combined).
- **Excluded binding manifests (`bindings/*`, same pattern as `fuzz/` per `D-R-7`):** Standalone manifests excluded from root `workspace.members`, each with its own dedicated CI job and dependency audit:
  - `bindings/cli` — standalone `cetra-format` CLI binary (`convert`, `grep`, `inspect`, `verify` with Arrow + Parquet + `object_store`)
  - `bindings/python` — PyO3 `abi3-py311` wheel (`cetra-format` on PyPI, Python import `cetra_format`)
  - `bindings/duckdb` — Rust `cetra-format` staticlib + thin C++ DuckDB glue shim (`read_cetra`, `MultiFileReader`, `COPY TO`, `pushdown_complex_filter`, parallel `httpfs` VFS adapter)
  - `bindings/datafusion` — `cetra-format-datafusion` crate (crates.io, `Apache-2.0`, targeting DataFusion `55.x` aligned with workspace `arrow 59.x` / `object_store 0.13`, moving to `56.x`/`60.x` when the workspace family bumps)
  - `bindings/wasm` — `wasm-bindgen` TypeScript/WASM package (`cetra-format` on npm, `Apache-2.0`)

```mermaid
flowchart TD
    subgraph RootWS["cetra-ai/cetra — Root Cargo Workspace"]
        FMT["cetra-format (Apache-2.0 · crates.io · MSRV 1.88)<br/>Zero workspace deps · Neutral DecodedColumn · Wire v1 (CTR1/CPK1)<br/>Pure-Sync Sans-I/O State Machines + Optional Arrow Feature"]
        COL["cetra-column (MIT · private)<br/>Internal query/WAL buffers"]
        STOR["cetra-storage &amp; cetra-server<br/>Safe zero-copy adapter (cetra-format ↔ cetra-column)<br/>OTLP 43k/s · WAL · Compaction · Evals · UI · SSO"]
        CCLI["cetra binary<br/>Lightweight `cetra format inspect/verify/grep`<br/>(Zero Arrow dep — preserves D-ST-1)"]
        FMT --> STOR
        COL --> STOR
        FMT --> CCLI
        STOR --> CCLI
    end

    subgraph Bindings["Excluded Binding Manifests (Apache-2.0 · Own CI)"]
        FCLI["bindings/cli<br/>Standalone `cetra-format` binary<br/>convert · grep · inspect · verify"]
        PY["bindings/python<br/>PyPI `cetra-format` (import cetra_format)<br/>Arrow PyCapsule + HF datasets + fsspec"]
        DF["bindings/datafusion<br/>crates.io `cetra-format-datafusion` (DF 55.x)<br/>FileFormat + ListingTable + Sink"]
        WASM["bindings/wasm<br/>npm `cetra-format` (read-only)<br/>Browser &amp; Workers fetch()"]
        DUCK["bindings/duckdb<br/>Rust staticlib + thin C++ shim<br/>read_cetra + ILIKE pushdown + COPY TO"]
    end

    FMT --> FCLI
    FMT --> PY
    FMT --> DF
    FMT --> WASM
    FMT --> DUCK

    DUCK_REG["DuckDB Community Registry<br/>(Thin wrapper repo → crates.io)"]
    DUCK -.-> DUCK_REG

    SITE["cetra.sh/format<br/>Live WASM-to-R2 Demo · Docs · Honest Benchmarks"]
    WASM --> SITE
```

### 2.2 Dual-Mode Wire Architecture (Single-File `.cetra` + External `.ctpk`)

Both modes share **one identical chunk-pack wire format** (`CPK1`/`1KPC`: BLAKE3-128 content-addressed chunks, 16 KiB Zstd `frame16` default, optional trained Zstd dictionary, `TS03`/`PB02` trigram postings, `EB01` lazy boundary edge postings, `CR01` 1-RTT chunk-to-row index):

1. **Self-Contained Single-File Mode (default for external writers & `convert`):**
   - Advertised by `FLAG_EMBEDDED_PACK` in `Postscript::flags` and an explicit `(embedded_pack_offset: u64, embedded_pack_len: u64)` descriptor in `FileSchemaMeta` (supports multi-terabyte embedded packs; **+0 bytes** when `!FLAG_EMBEDDED_PACK`, keeping `Postscript` fixed at 112 bytes).
   - **Pack ID, mutual exclusion, & bounds invariants:** An embedded `.ctpk` registers its single UUID at `schema_meta.pack_ids[0]` (`pack_ids.len() == 1`, with `FLAG_HAS_PACK_REFS` set so `PayloadRefs` and `CR01` `pack_idx = 0` are identical across embedded and external modes). Embedded and external packs are mutually exclusive in `v1` (explicit external pack-path tables are forbidden when `FLAG_EMBEDDED_PACK` is set). Readers enforce strict non-overlap bounds: `embedded_pack_len >= PACK_HEADER_LEN + PACK_POSTSCRIPT_LEN` (`160 B`), and `[embedded_pack_offset .. embedded_pack_offset + embedded_pack_len)` must lie strictly within `[max_rg_end .. min(min_lazy_off, hot_tail_start))` (using `FILE_HEADER_LEN` as the lower bound when `rg_dir` is empty).
   - **Section ordering:** `FileHeader (32 B)` → Data Row Groups → Embedded `.ctpk` region (when present) → `CR01` → small Lazy Indexes (`ChunkRowHeader`, lazy blooms/dicts/narrow trigrams) → Hot Tail (`<= 192 KiB` default tail hint `DEFAULT_TAIL_HINT`). Keeping `CR01` / `ChunkRowHeader` and small lazy indexes directly before `hot_tail_start` preserves 1-GET cold open regardless of embedded pack size.
   - **Honest RTT & verification contract:** Cold open of `.cetra` is **1 GET** (`<= 192 KiB`). Opening the embedded `.ctpk` costs **0 extra GETs** when its tail lies within the initial tail prefetch (small files), or **1 lazy GET** on first payload/search access (identical to external `.ctpk`). Full verification validates the embedded pack via streaming `ChunkPackReader` verification rather than buffering the entire pack in memory.
2. **External `.ctpk` Pack Mode (used 1:1 by Cetra L1 `spans` per `D-ST-2`, N:M capable in wire format):**
   - Pre-release, `cetra-storage` drops the `<level>-` prefix from pack filenames so every pack lives at `<parent_dir>/<pack_uuidv7>.ctpk` (hyphenated UUID matching `pack_id: [u8; 16]`).
   - External readers (DuckDB, Python, DataFusion, CLI) deterministically resolve `<parent_dir>/<uuid(pack_id)>.ctpk` with **+0 bytes** in the Hot Tail and **0 probe/404 GETs** on S3/R2.
   - Writers using non-standard pack paths may attach an optional explicit relative-path table in `FileSchemaMeta` behind a flag (**+0 bytes** when omitted).
3. **Fast-Ingest Local Payload Mode (`L0Fast`):**
   - Retained for low-latency streaming flushes (`L0P2` LZ4 local payload frames + per-frame trigram blooms inside one `.cetra` file) and transparently readable by every external reader.
4. **Unified Stream-Friendly Non-`Seek` Header Contract (for BOTH `.cetra` and `.ctpk`):**
   - Both `CetraWriter` and `ChunkPackBuilder` accept any `W: Write` (zero `Seek` required — enabling direct streaming to non-seekable sinks like DuckDB `COPY TO 's3://.../out.cetra'`).
   - **Static vs. dynamic flag partition:**
     - *Static header flags* (known at open; **must match** between Header and Postscript on read/verify to prevent header/trailer mismatch or downgrade): `FLAG_ENCRYPTED`, `FLAG_L1_COMPACT` in `FileHeader`; `PACK_FLAG_ENCRYPTED` in `PackHeader`.
     - *Dynamic postscript-only flags* (always `0` in Header; authoritative in Postscript): `FLAG_HAS_PACK_REFS`, `FLAG_HAS_SHREDDED_MAPS`, `FLAG_HAS_TRIGRAM_INDEX`, `FLAG_HOT_TAIL_LZ4`, `FLAG_EMBEDDED_PACK` in `Postscript`; `PACK_FLAG_TOC_LZ4`, `PACK_FLAG_TOC_ZSTD`, `PACK_FLAG_HAS_TRIGRAM`, `PACK_FLAG_HAS_POSTING`, `PACK_FLAG_HAS_DICT` in `PackPostscript`.
   - `enc_envelope_offset`/`enc_envelope_len` and dynamic `required_features` are always `0` in `FileHeader`/`PackHeader` and authoritative in `Postscript`/`PackPostscript` (static `required_features`, if any, must match).
   - **Streaming embedded-pack staging:** When writing a single-file `.cetra` to a non-`Seek` sink, unique chunk-pack bytes are staged with bounded memory (in memory up to a configurable threshold, spilling transparently to a local temp file above the threshold) and streamed into `out` after all Data RGs complete, before `CR01`/lazy indexes/Hot Tail.

### 2.3 Wire `v1` Type, Encoding, & Neutral Buffer Contract

To deliver **100% safe, zero-copy speed for both Arrow and `cetra-column`** from a **single shared engine** with zero OTel/Cetra hardcoding in the open `v1` wire spec:

- **Decoupled Neutral Column Engine (`DecodedColumn` — Zero Duplication, Zero Copy):**
  - `cetra-format` defines its own `FormatSchema`, `PhysicalType`, `ZoneValue`, and `DecodedColumn` supporting all four representations (**`Flat`**, **`Const`**, **`Dict`**, **`Rle`**) — zero dependency on `cetra-column`, preserving zero-expansion `Const`/`Dict`/`Rle` for `cetra-query` and lossless Arrow `Dictionary`/`RunEndEncoded` round-trips.
  - **Safe zero-copy `FixedSizeBinary` across both Arrow and `cetra-column`:** Fixed-size binary data is stored as flat `Vec<u8>` (`width: u32, bytes: Vec<u8>`) inside `cetra-format` — directly wrapped by Arrow `FixedSizeBinaryArray` (`Buffer::from_vec`), while private `cetra-column` (`FlatData::FixedBytes8`/`FixedBytes16` and `LinksData`) is updated to store flat `Vec<u8>` exposed as `&[[u8; 8]]`/`&[[u8; 16]]` via safe `slice::as_chunks` (stabilized in Rust `1.88`). Zero copies and zero `unsafe` on both sides.
  - **Single-pass safe UTF-8 handoff:** Internal mini-block decoding emits raw `(offsets: Vec<u32>, bytes: Vec<u8>)` without wire-level UTF-8 scanning. Every consumer validates UTF-8 **exactly once** in safe Rust with zero double allocation: Arrow `StringArray::try_new` validates once (via `std::str::from_utf8` + char-boundary check, with safe zero-copy `Vec<u32>` → `OffsetBuffer<i32>` after verifying `last <= i32::MAX as u32`), `cetra-column::Utf8Data::try_new` validates once (requiring no new `cetra-column` constructor), and public `DecodedColumn::Utf8` validates into `String` once when constructed for neutral Rust callers.
  - **Decoupled runtime hooks & GDPR:** `cetra-format` defines its own lightweight cancellation (`CancelFlag`) and memory-budget hook traits (adapted cleanly to `cetra-column`'s `CancelToken`/`Reservation` inside `cetra-storage`). Airtight GDPR erasure rewrite remains a first-class `cetra-format` capability operating over neutral types (taking caller-specified key columns rather than hardcoded `"trace_id"`) and supports both external 1:1 `.ctpk` packs and single-file embedded-`.ctpk` `.cetra` files through the same streaming chunk-filter pipeline.
- **Pure General-Purpose Wire `v1` (No Cetra-Specific Artifacts):**
  - `TableKind` (`Spans`/`Traces`/`Scores`) is removed from `FileHeader` (byte 8 reserved `0`) and `FileSchemaMeta`. All hardcoded OTel column-name lists are replaced with generic physical-layout hints in `WriteOptions` (`core_col_order`, `hot_shredded_map_cols` so hot shredded map sub-columns like `metadata` remain interleaved inside `Core` for 1-GET `map_key_lookup`/`time_bucket_agg` locality, `wide_cols`, `dict_hint_cols`, `high_cardinality_cols`, `auto_promote_wide_utf8`), and time-range scan planning takes an explicit time column name rather than hardcoding `"start_time"`/`"timestamp"`. Cetra's `spans`/`traces`/`scores` presets move into `cetra-storage` (preserving 100% of Cetra's 1-GET/2-GET S3 locality), and verification replaces `table_kind` assertions with schema-based checks.
  - OTel `Events` and `Links` are represented as standard **`List<Struct<...>>`** columns on disk (natively queryable in DuckDB, Polars, and DataFusion, keeping 0-byte `ConstEmptyCollection` for empty rows so the ~6 shredded child columns keep Hot Tail comfortably under `DEFAULT_TAIL_HINT = 192 KiB` without spilling blooms, and mapped back to `cetra_column::DataType::{Events, Links}` in `cetra-storage`'s adapter).
- **Complete Arrow Physical Type Matrix (`v1`):**
  - **Canonical native physical wire types (no duplicate legacy shortcuts):** `Null`, `Bool`, signed integers (`Int8`, `Int16`, `Int32`, `Int64`), unsigned integers (`UInt8`, `UInt16`, `UInt32`, `UInt64` with explicit unsigned zone-map comparisons via `ZoneValue::U64`), floats (`Float16` stored as `Vec<u16>` IEEE-754 binary16 bits with exact 2-byte LE zone maps, `Float32`, `Float64` with IEEE-754 total-order & `NaN`/`-0.0` zone-map rules), `Decimal128(p, s)`, `Decimal256(p, s)` (stored as `Vec<[u8; 32]>` two's-complement LE, `MIN_MAX_VALID = 0` in `v1`), `Date32`, `Date64`, `Time32(unit)`, `Time64(unit)`, `Timestamp { unit, tz }` (unifying `TimestampNs { utc }`), `Duration(unit)`, `Interval`, `Utf8`, `Binary`, `FixedSizeBinary(u32)` (unifying `FixedBytes8`/`FixedBytes16` while keeping internal 8 B/16 B fast paths; exact zone maps when `N <= 16` and 16-byte prefix zone maps when `N > 16`), `List(T)`, `FixedSizeList(T, N)` (dense embeddings without widening to `Float64`), `Struct(fields)` (with struct-level validity bitmap + shredded physical child columns), `Map { key_type, value_type, value_nullable }` (unifying `MapUtf8` and activating the shredded-map fast path whenever `key_type == Utf8 && value_type == Utf8 && value_nullable`).
  - **Recursive `Struct` & `List<Struct<...>>` shredding, `BlockEntry` alignment, & `CR01` contract:** Every `Struct` and `List<Struct<...>>` tree at any depth `<= MAX_NESTING_DEPTH` (`8`) (such as WildChat / SWE-agent `messages: List<Struct<role, content, tool_calls: List<Struct<...>>>>` and Cetra's `events`/`links`) shreds into columnar physical child columns via a recursive parent→child physical-column descriptor in `FileSchemaMeta` (behind `FLAG_HAS_SHREDDED_STRUCTS = 0x0200` in `Postscript::flags`, `+0 B` when clear); `Struct` nested inside a `Map` or `FixedSizeList` encodes inline inside the parent's nested block. Shredded variable-length child physical columns (marked `COL_FLAG_IS_VARLEN_CHILD = 0x80` iff under a `List` ancestor) retain 1:1 mini-block alignment with column 0 (`BlockEntry::first_row`/`row_count` record the owning top-level mini-block span; actual child `item_count: u32` and authoritative child `null_count: u32` live in the parent list offsets / child block header, setting `BlockEntry::null_count = 0` on variable-length child columns so `> 65,535` nested items never overflow `u16` while keeping `BlockEntry` fixed at 64 bytes). When a nested text child field uses `ExternalPayload`, `CR01` indexes **top-level file-global `row_id`s** (`header.total_rows == postscript.row_count`, mapping to nested items via parent list offsets on decode), and `SubstringQuery` / column projections (`ScanRequest::field_paths`) address nested fields via field paths (e.g., `messages.content`).
  - **Physical column budget & `BlockEntry` flags:** Separate `MAX_LOGICAL_COLUMNS` (`1_024`) from `MAX_PHYSICAL_COLUMNS` (`8_192`, bounding untrusted Hot Tail memory while supporting deep/wide shredded structs). Any new per-block flags use `BlockEntry`'s existing `reserved: [u8; 3]` bytes (keeping `BlockEntry` fixed at 64 bytes since all 8 bits of `block_flags` are already allocated).
  - **Lossless Arrow logical schema metadata (`FLAG_HAS_ARROW_SCHEMA = 0x0100`):** Optional standard Arrow IPC encapsulated `Message` bytes (`[0xFF, 0xFF, 0xFF, 0xFF] || len_le_u32 || Message(header = Schema)`, matching Parquet's `ARROW:schema` pre-base64 framing for out-of-the-box interop with PyArrow, Arrow C++, Arrow JS, DuckDB, and `arrow-rs`) stored in `FileSchemaMeta` behind `FLAG_HAS_ARROW_SCHEMA` (`+0 bytes` when omitted on Cetra files, zero `flatbuffers` dependency in `cetra-format` default features, verified via `root_as_message_with_opts` with tight `VerifierOptions` caps plus a panic-safe, depth- and node-budgeted recursive `Schema` walker — never calling `arrow_ipc::convert::fb_to_schema`). Preserves 100% lossless round-trip of `Utf8View`/`LargeUtf8`/`BinaryView`/`LargeBinary`/`LargeList`/`Dictionary`/`RunEndEncoded`/`Interval(YearMonth|DayTime)`/`Decimal32`/`Decimal64` (widened losslessly to `PhysicalType::Decimal128` on write and restored via `arrow_schema_ipc` on read), extension types, and schema/field key-value metadata; `Timestamp(_, Some(""))` canonicalizes to naive `Timestamp(_, None)` in both `FormatSchema` and Arrow IPC (matching Arrow `Schema.fbs` and `arrow-ipc`). Arrow `Union`, `ListView`, and `LargeListView` return a clear non-corrupt `FormatError::UnsupportedType` in `v1`.
  - **Dynamic `Postscript::flags` allocation for M1b:** `FLAG_EMBEDDED_PACK = 0x0040`, `FLAG_HAS_PACK_PATHS = 0x0080`, `FLAG_HAS_ARROW_SCHEMA = 0x0100`, `FLAG_HAS_SHREDDED_STRUCTS = 0x0200` (all dynamic postscript-only flags, always `0` in `FileHeader`, `+0 B` in `FileSchemaMeta` when clear).

### 2.4 Pure-Sync Sans-I/O State Machines & Multi-Target I/O

Because `cetra-format` must run at full native speed on local disk / Cetra `spawn_blocking`, asynchronously with `Send` futures on `object_store` / Tokio / DataFusion, concurrently over DuckDB's `httpfs` VFS, and asynchronously with **`!Send`** futures on browser/Workers `wasm32` `fetch()` (with no OS threads and no `block_on`):

- **Pure-Sync Sans-I/O Machines:** Cold open (`OpenMachine`), pack open (`PackOpenMachine`), and row-group / search / `take_rows` execution (`ScanMachine`) are pure synchronous state machines that consume byte slices and yield explicit I/O requests (`NeedRanges(Vec<Range<u64>>)`, `NeedPack(pack_id)`, `Ready(Batch)`). All decoding, zone-map/bloom/trigram pruning, and SIMD run strictly synchronously inside the machines. The two open machines request one range at a time (`NeedRange(Range<u64>)`, at most two steps); the multi-range machines yield `NeedRanges`.
- **Four Thin Drivers over One Core:**
  1. **Sync driver (`RangeReader`):** Drives the machines synchronously for local files, memory slices, and Cetra's `spawn_blocking` path — zero async overhead, zero boxed futures.
  2. **DuckDB parallel VFS driver:** Executes coalesced `NeedRanges` waves concurrently across pooled DuckDB `FileHandle` positional reads (with range coalescing tuned for `httpfs`), avoiding N sequential HTTP RTTs on R2 while respecting DuckDB's `httpfs` credentials and `CREATE SECRET` config.
  3. **Async `Send` driver (`AsyncRangeReader`):** Drives the machines with `async/await` over `object_store` (S3, Cloudflare R2, GCS, Azure), HTTP/HTTPS, and `hf://` Hub endpoints with parallel coalesced range waves.
  4. **Async `!Send` WASM driver (`wasm32`):** Drives the exact same machines over browser / Cloudflare Workers `fetch()` `Range:` requests (or R2 bindings).
- **WASM Codec & Portability Contract:**
  - LZ4 uses pure-Rust fast block encoding (`codec/lz4.rs`, ported from `liblz4` with BSD-2-Clause attribution in `NOTICE`) and `lz4_flex` decompression across all targets (zero C LZ4 dependency).
  - On `wasm32`: read-only build (`write` feature disabled), Zstd decompression uses a pure-Rust decoder supporting **trained Zstd dictionaries** (e.g., `ruzstd`, required by `L1Compact` `frame16` packs, `D-ST-5`), `FileReader` is gated to `not(target_arch = "wasm32")`, and `parallel` executes sequentially without OS threads.
  - On native `x86_64` / `aarch64`: full C `zstd` + AVX2/NEON SIMD + multi-threaded parallel decode are completely unchanged.

### 2.5 Public Contracts Across Ecosystem Channels

| Channel | Package / Surface | Key Capabilities |
|---|---|---|
| **Rust** | `cetra-format` (crates.io, `Apache-2.0`, MSRV `1.88`) | Neutral `DecodedColumn` API + first-class Arrow `RecordBatch` reader/writer, sync & async Sans-I/O drivers, projection + predicate + `ILIKE` + Top-K pushdown, embedded & `.ctpk` resolution, GDPR rewrite, `verify` & `inspect` APIs. |
| **CLI** | Standalone `cetra-format` binary + lightweight `cetra format` | Standalone binary: `convert` (Parquet/JSONL/CSV ↔ `.cetra`, auto payload detection), `grep` (local/S3/R2/HTTP/`hf://` + GET/byte stats), `inspect`, `verify`. Main `cetra` binary: `cetra format inspect/verify/grep` over local files and S3/R2/HTTP (reusing `cetra-storage`'s existing `object_store`, zero `arrow` dep, preserving `D-ST-1`). |
| **Python** | PyPI `cetra-format` (import `cetra_format`, `abi3-py311`, `Apache-2.0`) | Arrow PyCapsule zero-copy (`Polars`, `PyArrow`, `DuckDB`, `Pandas`), `read`, `scan`, `search`, `convert`, `inspect`; local + S3/R2/HTTP/`hf://` + `fsspec` (batched `cat_ranges` with GIL release); Hugging Face `datasets` helpers. |
| **DuckDB** | `INSTALL cetra FROM community;` | Rust `cetra-format` staticlib + thin C++ DuckDB glue shim (~400–600 lines): `read_cetra(...)` + `COPY ... TO ... (FORMAT cetra)` over stream-friendly non-`Seek` writer; full projection, zone-map/bloom, and `ILIKE`/`LIKE`/`CONTAINS` `pushdown_complex_filter`; parallel VFS reads over DuckDB `httpfs`, S3/R2 secrets, and `hf://`. |
| **DataFusion** | `cetra-format-datafusion` (crates.io, `Apache-2.0`, DF `55.x`) | `FileFormat`, `ListingTable` / `TableProvider`, and write sink with projection, filter, `ILIKE`, limit, and Top-K pushdown over `object_store`. |
| **TS / WASM** | npm `cetra-format` (`Apache-2.0`, read-only) | Async browser & Cloudflare Workers reader over HTTP `Range:` / R2 bindings; schema inspect, column scan, and indexed substring search with live GET/byte/latency telemetry. |

---

## 3. Decisions & Trade-offs

| ID | Decision | Trade-off & Rationale | Alternatives Rejected |
|---|---|---|---|
| **D-CF-1** | **Unify format name as Cetra (`.cetra` / `CTR1`–`1RTC`, `.ctpk` / `CPK1`–`1KPC`, `cetra-format` on crates.io, PyPI, npm, & CLI; DuckDB `cetra` / `read_cetra`)** | One identical package name (`cetra-format`) across Rust, Python, JS/TS, and Homebrew minimizes friction and keeps `@cetra-ai/*` strictly for platform SDK/CLI packages. Every benchmark chart, HN thread, and SQL snippet builds Cetra's brand directly. | Keeping `statam` (splits marketing across two unknown names); bare `cetra` on PyPI/crates.io (collides mentally with `cetra` server binary and `cetra-sdk`); scoped `@cetra-ai/format` on npm. |
| **D-CF-2** | **Keep everything inside `cetra-ai/cetra` with excluded `bindings/*` manifests** | Preserves atomic CI/fuzz/storage testing and funnels all crates.io / PyPI / npm links to `cetra-ai/cetra`, while excluding `bindings/{cli,python,duckdb,datafusion,wasm}` from root `workspace.members` (like `fuzz/`, `D-R-7`) prevents foreign-ABI and `cargo deny` conflicts on the Cetra server workspace. Only DuckDB Community Extensions uses a thin wrapper repo pointing at published `cetra-format`. | Separate `cetra-format` repo (fragments stars & velocity); putting PyO3/DuckDB/WASM/DataFusion in `crates/*` (breaks `cargo nextest --workspace` and `just deny-policy`). |
| **D-CF-3** | **Uniform `Apache-2.0` license for `cetra-format`, `cetra-format-datafusion`, and all bindings; `cetra-column` stays private (`MIT`, `publish = false`)** | Matches Parquet, Arrow, Lance, and Vortex with an explicit patent grant and zero dependency on `cetra-column`, `cetra-server`, or `ee/` Elastic-2.0 code. Keeping `cetra-column` private avoids exposing Cetra-internal WAL/query types (`CBM1`, `GlobalPool`, `CancelToken`) on crates.io. | Publishing `cetra-column` publicly (leaks internal query/WAL APIs); keeping `MIT` on `cetra-format` (lacks explicit patent grant). |
| **D-CF-4** | **Dual-mode chunk packs: embedded `.ctpk` via `FileSchemaMeta` `u64` span (`FLAG_EMBEDDED_PACK`) + deterministic external `<uuid>.ctpk` paths + unified non-`Seek` headers** | Gives external users Parquet-like 1-file/1-URL simplicity *with* full chunk dedup and trigram posting search (no 4 GiB `u32` cap, no OOM verification, 1-GET `CR01` prefetch preserved), lets external readers auto-resolve Cetra's S3 buckets with `+0 B` and `0` probe GETs, and allows streaming writes to non-`Seek` sinks (`COPY TO s3://...`) across both `.cetra` and `.ctpk`. | Storing embedded pack in `LazyIndexEntry` (4 GiB `u32` cap, OOMs `verify_full`, breaks 1-GET `CR01` prefetch); probing multiple S3 pack URLs (extra 404 GETs); requiring `Seek` on writers. |
| **D-CF-5** | **Decoupled neutral `DecodedColumn` engine + pure general-purpose `v1` wire spec (generic layout hints, no `TableKind`, `Events`/`Links` as `List<Struct>`, native Arrow types + recursive `List<Struct>` shredding)** | One shared codec/planner engine feeds both Arrow and `cetra-column` via 100% safe zero-copy buffer moves (including flat `Vec<u8>` fixed-size binaries via `slice::as_chunks` and full `Flat`/`Const`/`Dict`/`Rle` support). Removing `TableKind` and representing `Events`/`Links` as `List<Struct>` keeps `v1` 100% general-purpose with zero Cetra regression and makes OTel events/links natively queryable in DuckDB/Polars/DataFusion. | Maintaining two parallel decoders; keeping Cetra-specific wire tags or OTel column names inside `cetra-format`; widening Arrow types to `I64`/`F64`/JSON. |
| **D-CF-6** | **Thin C++ DuckDB glue shim (~400–600 lines) over Rust `cetra-format` staticlib + parallel `httpfs` VFS adapter** | Matches Lance, Vortex, and Delta's proven DuckDB architecture: delivers full `ILIKE`/`CONTAINS` `pushdown_complex_filter`, `COPY TO`, parallel remote range reads over DuckDB `httpfs`/S3 secrets on stable DuckDB releases accepted by DuckDB Community Extensions today, while keeping core logic in Rust `cetra-format`. | Pure-Rust C API v1 (no `ILIKE` pushdown — kills headline demo); pure-Rust unstable C API v2 (DuckDB 1.5+ only, Community Registry acceptance risk); sequential `httpfs` reads (destroys R2 latency). |
| **D-CF-7** | **Standalone `cetra-format` CLI (`convert`/`grep`/`inspect`/`verify`) + lightweight `cetra format` (`inspect`/`verify`/`grep`)** | Preserves `D-ST-1` (zero `arrow`/`parquet[arrow]` in the shipped `cetra` server binary, verified with default features) while giving external adopters a small standalone format CLI via Cargo, Homebrew, GitHub Releases, and PyPI. | Adding `convert` + `arrow` to `cetra-cli` (reverses `D-ST-1` and bloats `cetra`). |
| **D-CF-8** | **Pure-sync Sans-I/O state machines + live WASM-to-R2 browser explorer on `cetra.sh/format`** | One pure-sync core powers sync local/Cetra reads, parallel DuckDB VFS, async `Send` `object_store`, and async `!Send` `wasm32` `fetch()` with zero `block_on` and zero inner-loop async cost — enabling a zero-backend browser demo on `cetra.sh/format` comparing real Range GETs vs Parquet (`hyparquet`) alongside brutally honest benchmarks. | Sync-only `RangeReader` with `block_on` (breaks WASM & deadlocks `current_thread` Tokio); async everywhere (slows local hot loops). |
| **D-CF-9** | **Freeze wire `v1` at the end of M2; unified public launch after M3–M8** | Waiting until M2's real Arrow/Parquet round-trips (WildChat, SWE-agent, ClickBench) and `wasm32` reads pass before freezing `v1` prevents locking in wire bugs. Launching once M3–M8 are complete ensures HN/community traffic hits zero dead ends. | Freezing `v1` in M1 before Arrow/WASM encoders exist; launching piecemeal before DuckDB/Python/live demo are ready. **Amended by D-CF-10:** the 0.1.0 tag froze `v1`. |

---

## 4. Performance, Zero-Regression Invariants & Gates

Because Cetra's core platform is tuned to **43,000 spans/s** sustained ingest and **20/22 wins over Parquet on live Cloudflare R2**, the format ecosystem enforces two equal performance standards: **zero regression on Cetra's internal paths** AND **first-class speed across every external integration**.

### Architectural Invariants

1. **Zero linkage of external bindings or `arrow` into `cetra-server` / `cetra-cli` (default features):** Standalone CLI, Python, DuckDB, DataFusion, and WASM live in excluded `bindings/*` manifests; `cetra format` inside `cetra` exposes only `inspect`/`verify`/`grep` (preserving `D-ST-1`, enforced on default features so workspace `--all-features` unification does not interfere).
2. **One shared safe zero-copy buffer engine (no double materialization):** `cetra-format` decodes mini-blocks into neutral `DecodedColumn` (`Flat`/`Const`/`Dict`/`Rle`) buffers with flat `Vec<u8>` fixed-size binaries and single-pass UTF-8; both Arrow `ArrayRef` and `cetra-column` wrap those exact buffers with zero copies and zero `unsafe`. Python hands Arrow buffers to Polars/PyArrow/DuckDB via PyCapsule zero-copy; `fsspec` reads use batched `cat_ranges` with the GIL released.
3. **Postscript & Hot Tail byte-neutral when single-file embedded pack and Arrow metadata are off:** Postscript remains 112 bytes; `FLAG_EMBEDDED_PACK`, optional Arrow logical schema metadata, and optional explicit pack-path tables all live behind `FileSchemaMeta` flags adding **+0 bytes** on Cetra's L0/L1 files. Empty `Events`/`Links` `List<Struct>` parent blocks stay compact so Hot Tail remains comfortably under `DEFAULT_TAIL_HINT = 192 KiB` without spilling primary/secondary blooms.
4. **Synchronous hot path & native SIMD/C codecs preserved:** All block decoding, pruning, and local/Cetra reads execute synchronously inside the Sans-I/O machines; pure-Rust Zstd decompression (`ruzstd`, read-only) compiles only under `wasm32` (native builds keep C `zstd` + AVX2/NEON SIMD + multi-threading; LZ4 uses pure-Rust `lz4_flex` everywhere).

### Mandatory Verification Gates

- **Cetra zero-regression (M1 & M2):**
  - Stored bytes: `+0.00%` size delta on Cetra's `W1`–`W4` and `spans`/`traces`/`scores` files (modulo magic bytes and `Events`/`Links` `List<Struct>` equivalence on non-empty rows).
  - Cloud I/O: `0` regressions in S3 GET count, cold-open 1-GET invariant (`<= 192 KiB`), or S3 bytes across the full 88-query cross-format benchmark suite.
  - CPU & Ingest Throughput: Interleaved back-to-back A/B checks on the cross-format benchmark suite and the 120 s sustained ingest benchmark (`43k spans/s` baseline on `big-server-vm`) confirming zero real regression beyond host noise.
  - Correctness, Safety & Boundary: Full `just check-rust` (including `check-format-boundary` verifying `Apache-2.0`, zero server/`ee/` deps, and zero `arrow` in default-feature `cetra-cli`), dedicated Rust `1.88` MSRV check on `cetra-format`, Miri on pure-Rust/SIMD-dispatch tests, and `cargo fuzz` replay all green.
- **Ecosystem first-class speed (M2–M7):**
  - Arrow `RecordBatch` read/write throughput on `cetra-format` matches native `cetra-column` throughput and preserves Cetra's latency/GET advantage over Parquet/Vortex/Lance on local CPU and live S3/R2.
  - DuckDB `read_cetra` (including parallel `httpfs` reads), Python/Polars `cetra_format`, DataFusion `CetraFormat`, and WASM `cetra-format` are each benchmarked end-to-end against native Parquet on the same local and R2 queries (projection, point lookup, `ILIKE` substring search, aggregation) to confirm pushdown and zero-copy handoff work without serialization bottlenecks.

---

## 5. Open Questions

None — all design decisions are settled.

*(Operational prerequisite before M8 launch: reserve package names early across all registries — `cetra-format` & `cetra-format-datafusion` on crates.io, `cetra-format` on PyPI, `cetra-format` on npm, and `cetra` on DuckDB Community Extensions — and allow review lead time for the DuckDB Community Extensions PR.)*

---

## 6. Milestones

> Milestones **M1a → M1b-1 → M1b-2 → M2a → M2b-a → M2b-b → M2b-c → M2c → M2d** run strictly in order (on post-PR-#319/#327 `main`). Splitting M1 into **M1a** (rename, `Apache-2.0`, decouple `cetra-column`, non-`Seek`, remove `TableKind`), **M1b-1** (embedded `.ctpk`, optional metadata, native Arrow scalars / `FixedSizeList` / unified `Map`), and **M1b-2** (recursive `Struct` / `List<Struct<...>>` shredding, nested `ExternalPayload` + `CR01`, & `Events`/`Links` migration), and splitting M2 into **M2a** (`wasm32`/`ruzstd`, `OpenMachine`/`PackOpenMachine`/`DirPackResolver`, and zero-behavior-change reader/pack range-planning helpers + `staged_exact_reads`), **M2b-a** (`PackFetchMachine`/`PackSearchMachine` and `*_for_toc` splits), **M2b-b** (behavior-preserving `plan_*`/`finish_*` splits of I/O-coupled search, pack, and `CR01` eval internals + M2b-a hardening), **M2b-c** (the 4 `'static + Send` search/`CR01` wave steppers), **M2c** (`StagedRangeReader`, `TakeRowsMachine`, `ScanMachine`, sync/async `Send`/`!Send` drivers, and optional `object_store` / `hf://`), and **M2d** (optional `arrow` `RecordBatch` API and wire format `v1` freeze), ensures no plan stacks new state machines on top of an unimplemented refactor — every plan is 3–4 phases and drafted directly against real compiled code. Wire format **`v1` freezes at the end of M2d** once real Arrow/Parquet round-trips and `wasm32` reads pass. Once **M2d** lands (and `cetra-format` `0.1.0` is published or ready to publish), **M3, M4, M5, M6, and M7 are independent** and can run in parallel. **M8** integrates all finished channels for one coordinated public launch.

### Milestone 1a — Brand Rename, Decoupled `Apache-2.0` Core, Non-`Seek` Wire, & Generic Layout

- **Delivers:**
  - Clean repo-wide rename from Statam to the Cetra format (`crates/format`, `.cetra` with `CTR1`/`1RTC` magic, `.ctpk` with `CPK1`/`1KPC` magic), deterministic `<parent_dir>/<pack_uuidv7>.ctpk` naming in `cetra-storage` (no `<level>-` prefix), updating storage, fuzzers, golden test harnesses, `AGENTS.md`, `docs/spec/03-storage.md`, `docs/spec/05-query.md`, `docs/roadmap.md` (track `CF`), and `docs/mvp-decisions.md` (`D-CF-*`, amending `D172`, `D190`, `D-N-8`, `D-ST-1`–`D-ST-5`) — zero legacy shims.
  - Uniform `Apache-2.0` license boundary on `cetra-format` (`LICENSE` + `NOTICE`, root `LICENSE` carve-out, internal fuzz helpers gated out of the public API, explicit Rust `1.88` MSRV + CI job, and `check-format-boundary` CI guard proving zero `cetra-column`/`cetra-server`/`ee/` deps and zero `arrow` in default-feature `cetra-cli`).
  - Decoupled neutral `DecodedColumn` core (`Flat`/`Const`/`Dict`/`Rle`, flat `Vec<u8>` fixed-size binaries, single-pass UTF-8, `CancelFlag`/`MemoryBudget` hooks, neutral GDPR rewrite, pure-Rust `codec/lz4.rs` encoder) inside `cetra-format`, paired with a safe zero-copy `cetra-column` adapter inside `cetra-storage` (leaving `cetra-column` private `MIT`, `publish = false`).
  - Unified static-header / authoritative-postscript non-`Seek` streaming contract across both `.cetra` and `.ctpk`, and removal of `TableKind` and OTel column lists from `cetra-format` (replaced by generic physical-layout hints, explicit `TimeRange::column`, and `cetra-storage` presets).
  - Passes in-worktree M1a Zero-Regression Gates (`just check-rust`, `just check-format-boundary`, Rust `1.88` MSRV, Miri on pure-Rust/SIMD modules, fuzz replay, and in-workspace `cetra_bench`).
- **Depends on:** None (builds directly on post-PR-#319/#327 `main`).
- **Leaves out:** Embedded `.ctpk`, optional pack-path table, native Arrow physical types & schema metadata, recursive `List<Struct<...>>` shredding & `Events`/`Links` migration (all in **M1b**); public Arrow API, Sans-I/O drivers, `v1` freeze, crates.io publishing, and external bindings.

### Milestone 1b-1 — Embedded `.ctpk`, Optional Wire Metadata, & Native Arrow Scalar / `FixedSizeList` / `Map` Types (`v1-draft`)

- **Delivers:**
  - Dual-mode single-file embedded `.ctpk` via `FileSchemaMeta` `u64` offset/len (`FLAG_EMBEDDED_PACK`, `pack_ids[0]`, mutually exclusive with external packs, strict non-overlap bounds, placed before `CR01`/small lazy indexes, streaming verification, bounded-memory `SpillBuffer` staging for non-`Seek` sinks, embedded-`.ctpk` GDPR rewrite) + optional explicit relative pack-path table (`FLAG_HAS_PACK_PATHS`) + optional opaque Arrow IPC schema metadata (`FLAG_HAS_ARROW_SCHEMA`, `+0 B` when omitted).
  - Native Arrow scalar & non-struct composite physical types (`Int8/16/32`, `UInt8/16/32/64`, `Float16/32`, `Decimal256`, `Date64`, `Time32/64`, `Timestamp(unit, tz)`, `Duration`, `FixedSizeBinary(N)`, `FixedSizeList`, unified `Map { key_type, value_type, value_nullable }` preserving `Map<Utf8, Utf8, nullable>` shredding), `ZoneValue::U64`, `BlockEntry::ext_flags`, and `MAX_LOGICAL_COLUMNS` / `MAX_PHYSICAL_COLUMNS = 8_192`.
- **Depends on:** Milestone 1a.
- **Leaves out:** `PhysicalType::Struct` & recursive `List<Struct<...>>` shredding, nested `ExternalPayload` + `CR01` / `field_paths` pruning, `Events`/`Links` migration, and full M1 benchmark gates (all in **M1b-2**).

### Milestone 1b-2 — Recursive `Struct` / `List<Struct<...>>` Shredding, Nested `ExternalPayload`, & `Events`/`Links` Migration (`v1-draft`)

- **Delivers:**
  - `Struct` and recursive `List<Struct<...>>` physical-column shredding (`FLAG_HAS_SHREDDED_STRUCTS`, `COL_FLAG_IS_VARLEN_CHILD`, `> 65,535` nested items without `u16` overflow, inline `StructEncoded` inside `Map`/`FixedSizeList`).
  - Nested `ExternalPayload` + `CR01` top-level `row_id` indexing, `ScanRequest::field_paths` I/O pruning, dotted-path `SubstringQuery`, and GDPR erasure on nested payloads.
  - Migrating OTel `Events`/`Links` off legacy wire tags onto standard `List<Struct<...>>` with zero-copy `cetra-storage` adapters, regenerated `v1-draft` fuzz seeds, docs/spec sync, and full M1 Zero-Regression Gates (§ 4, including `cetra_bench` and `big-server-vm` 120 s sustained ingest A/B gate).
- **Depends on:** Milestone 1b-1.
- **Leaves out:** Public Arrow `RecordBatch` API, Sans-I/O async/WASM I/O drivers, final `v1` wire freeze, crates.io publishing, and all external bindings.

### Milestone 2a — Read-Only `wasm32` Build, Open Sans-I/O Machines, & Reader/Pack Range-Planning Refactoring

- **Delivers:**
  - Read-only `wasm32-unknown-unknown` compilation of `cetra-format` (`write` feature gated, pure-Rust `ruzstd >= 0.9.1` trained-dictionary Zstd decoder with header pre-validation and XXH64 content checksum verification strictly on `wasm32` + dev-dep parity testing, `FileReader` and OS thread gates, and `check-format-wasm` / expanded `check-format-msrv` CI guards under `-D warnings`).
  - Pure-sync (`Send` on native) open Sans-I/O state machines (`OpenMachine`, `PackOpenMachine`) plus `DirPackResolver` and deterministic `<uuid>.ctpk` pack location helpers (`format_pack_uuid`, `PackLocation`, `resolve_pack_location`).
  - Zero-behavior-change refactoring of `CetraReader` and `ChunkPackReader` internals into pure-sync range-planning and install helpers (`.cetra` block / `CR01` / `L0` planners, `top_k` planning helpers, `.ctpk` `plan_*` / `install_*` / unpack helpers with identical read sequences and local parallel frame reads), `staged_exact_reads` mode, and `pub(crate)` visibility — verified directly by `rustc`, all existing tests (including read-counting tests, unchanged), and `check-format-wasm` before M2b is planned.
- **Depends on:** Milestone 1b-2.
- **Leaves out:** `PackFetchMachine`, `PackSearchMachine`, and the `'static + Send` wave steppers (`Cr01PackPlanStepper`, `PackRowSearchStepper`, `InlineFastPathStepper`, `Cr01ColEvalStepper`) (**M2b**); `StagedRangeReader`, `TakeRowsMachine`, `ScanMachine`, sync/async `Send`/`!Send` drivers (`AsyncCetraReader`, `object_store`, `hf://`) (**M2c**); optional `arrow` `RecordBatch` API and wire format `v1` freeze (**M2d**).

### Milestone 2b-a — Pack Sans-I/O Machines (`PackFetchMachine`, `PackSearchMachine`)

- **Delivers:**
  - Pure-sync (`Send` on native) pack Sans-I/O state machines `PackFetchMachine` (frames + trained dictionary fetch and decode) and `PackSearchMachine` (3-wave `TS03` → `PB02` → frames interior chunk search), built on M2a's compiled `plan_*` / `install_*` helpers and `OpenedPackToc` (with `*_for_toc` / `*_locked_for_toc` free-function splits and `retained_tail` straddling/full-hit resolution).
- **Depends on:** Milestone 2a.
- **Leaves out:** Behavior-preserving search/eval `plan_*`/`finish_*` splits (**M2b-b**); the 4 `'static + Send` search/`CR01` wave steppers (**M2b-c**); `StagedRangeReader`, `TakeRowsMachine`, `ScanMachine`, sync/async drivers (**M2c**); optional `arrow` API and wire format `v1` freeze (**M2d**).

### Milestone 2b-b — Behavior-Preserving Search, Pack, & `CR01` Eval `plan_*`/`finish_*` Splits

- **Delivers:**
  - Hardening & complete test coverage for `PackFetchMachine` / `PackSearchMachine` (3-wave `NeedTrigram`, straddling tail, dict, non-contiguous frame ordering, defensive bounds checks).
  - Zero-behavior-change splits of all I/O-coupled internal helpers in `payload/{pack,search}.rs` and `reader/{plan,meta,eval}.rs` into pure `plan_*` / `install_*` / `finish_*` functions (post-fetch frame scanning and chunk decoding, CR01 boundary/window lookup & sieve, multi-MB trigram/long-needle posting & unified frame scanning, exact block unpack, `lookup_cached_rows_in_rg`, on-demand block plan/install, inline fast-path plan/finish, and pure CR01 row/pair/long helpers) — every helper kept live via its existing sync caller with zero steppers, zero `dead_code`, and zero GET/behavior regressions.
- **Depends on:** Milestone 2b-a.
- **Leaves out:** The 4 `'static + Send` search/`CR01` wave steppers (**M2b-c**, drafted directly against the compiled M2b-b helpers); `StagedRangeReader`, `TakeRowsMachine`, `ScanMachine`, sync/async drivers (**M2c**); optional `arrow` API and wire format `v1` freeze (**M2d**).

### Milestone 2b-c — `'static + Send` Search & `CR01` Wave Steppers

- **Delivers:**
  - Owned `'static + Send` wave steppers `Cr01PackPlanStepper`, `PackRowSearchStepper`, `InlineFastPathStepper`, and `Cr01ColEvalStepper` (plus thin `ChunkPackReader` stepper accessors and the `< 3 B` `postscript_can_short_circuit_needle` guard), composed directly from M2b-b's compiled `plan_*` / `finish_*` helpers with zero GET-count or local-parallelism regressions — verified by `rustc`, `check-format-wasm`, and all existing read-counting tests before `M2c` is planned.
- **Depends on:** Milestone 2b-b.
- **Leaves out:** `StagedRangeReader`, `StagedPackResolver`, `TakeRowsMachine`, `ScanMachine`, and `drive_take_sync`/`drive_scan_sync` (**M2c-1**); async `Send`/`!Send` drivers (`AsyncCetraReader`, `object_store`, `hf://`) (**M2c-2**); optional `arrow` `RecordBatch` API and wire format `v1` freeze (**M2d**).

### Milestone 2c-1 — Pure-Sync Staged Readers, `TakeRowsMachine`, & `ScanMachine`

- **Delivers:**
  - `StagedRangeReader`, `StagedPackResolver`, `IoTarget`, `ScanStep`, pure-sync (`Send` on native) `TakeRowsMachine` and `ScanMachine` (all scan modes, `CR01` / non-`CR01` / `SplitInline` / `L0P2` substring search, `Point`, `limit`/`sort_desc_hint`, `top_k` via shared `TakeRowsMachine`, cancellation, and `MemoryBudget` rollback), and `drive_take_sync` / `drive_scan_sync`, built directly on M2a/M2b-c's compiled helpers and wave steppers with zero new crate dependencies and zero behavioral edits to `payload/search.rs` or `reader/eval.rs` (only widening `postscript_can_short_circuit_needle` to `pub(crate)`).
- **Depends on:** Milestone 2b-c.
- **Leaves out:** Runtime-agnostic async `Send`/`!Send` drivers and optional `object_store` / `hf://` feature (**M2c-2**); optional `arrow` `RecordBatch` API and wire format `v1` freeze (**M2d**).

### Milestone 2c-2 — Async `Send`/`!Send` Drivers & Optional `object_store` / `hf://` Feature

- **Delivers:**
  - Runtime-agnostic `Send` (native) / `!Send` (`wasm32`) `AsyncRangeReader`, `AsyncPackResolver`, `AsyncSliceReader`, `AsyncInMemoryPackResolver`, `AsyncCetraReader`, and `AsyncCetraScanStream` driving M2c-1's pure-sync machines with zero `block_on`, plus the optional `object_store` feature (`ObjectStoreRangeReader`, `ObjectStorePackResolver`, case-preserving `HfUrl` / `hf://`) pulling zero cloud/TLS deps by default and verified under `check-format-msrv` and `check-format-wasm`.
- **Depends on:** Milestone 2c-1.
- **Leaves out:** Optional `arrow` `RecordBatch` API and wire format `v1` freeze (**M2d**).

### Milestone 2d-1 — Optional `arrow` Feature: Schema/IPC & Zero-Copy Batch Converters

- **Delivers:**
  - Optional `arrow` feature on `cetra-format` depending directly on `arrow-array`, `arrow-buffer`, `arrow-data`, `arrow-ipc`, `arrow-schema` (matching workspace `59.x`, zero Arrow in default-feature `cetra-cli` and `cetra-format`) plus `flatbuffers` for tight `VerifierOptions` caps; non-corrupt `FormatError::UnsupportedType` for Arrow `Union`, `ListView`, and `LargeListView`.
  - Full `v1` Arrow `Schema` ↔ `FormatSchema` mapping (including lossless `Decimal32`/`Decimal64` widening, `Timestamp(_, Some(""))` normalization, recursive `List<Struct<...>>`, and `field_paths`/projection Arrow schema pruning) and panic-safe, depth- and node-budgeted encapsulated Arrow IPC `Message(header = Schema)` encoding, decoding, and structural validation against `FormatSchema`.
  - Safe zero-copy `RecordBatch` ↔ `DecodedBatch` converters preserving `Flat`/`Const`/`Dict`/`Rle`, single-pass UTF-8 validation on `Utf8Raw`, `Selection` compaction, and lossless logical type/metadata restoration from `arrow_schema_ipc`, verified under MSRV `1.88.0` and read-only `wasm32`.
- **Depends on:** Milestone 2c-2.
- **Leaves out:** High-level `ArrowCetraReader`, `AsyncArrowCetraReader`, `ArrowCetraWriter`, and automatic payload heuristics (**M2d-2**); wire format `v1` freeze, golden conformance vectors, dataset round-trips, and crates.io docs/gates (**M2d-3**).

### Milestone 2d-2 — High-Level Arrow Reader/Writer APIs & Payload Heuristics

- **Delivers:**
  - Sync `ArrowCetraReader` / `ArrowCetraScanIter` (with transparent embedded `.ctpk` and local external `.ctpk` resolution) and async `AsyncArrowCetraReader` / `AsyncArrowCetraScanStream` (`Send` on native, `!Send` on `wasm32`, plus optional `object_store` opener) with projection, `field_paths`, `map_projections`, filter/`ILIKE`, Top-K, cancellation, and `MemoryBudget` hooks.
  - `ArrowCetraWriter` defaulting to single-file embedded `.ctpk` and emitting encapsulated `arrow_schema_ipc`, with lazy-init automatic payload-column heuristics sampling initial batch(es) across both top-level and shredded `Struct`/`List<Struct>` text/binary leaves (with explicit `Auto` / `Explicit` / `None` overrides).
- **Depends on:** Milestone 2d-1.
- **Leaves out:** Wire format `v1` freeze, golden conformance vectors, Parquet/Arrow dataset round-trips, publish-ready docs, and speed/zero-regression gates (**M2d-3**).

### Milestone 2d-3 — Wire Format `v1` Freeze, Golden Conformance Vectors, & Publish Readiness
**Amended by D-CF-10 (2026-12-08):** `v1` is frozen by the 0.1.0 tag. This milestone keeps the golden conformance vectors and the crates.io publish; it changes no wire byte, and any change it needs is a `FORMAT_VERSION` bump with a reader for `v1`.

- **Delivers:**
  - End-to-end Parquet ↔ `.cetra` ↔ Arrow round-trip verification on real-world shaped datasets (WildChat `List<Struct<role, content>>`, SWE-agent nested `tool_calls` + long code payloads + `ILIKE`, ClickBench wide flat/dict/timestamp) and `ruzstd`/`wasm32` read parity.
  - **Wire Format `v1` Freeze:** Authoritative `v1` binary wire specification derived directly from code (including `DEFAULT_TAIL_HINT = 192 KiB` and encapsulated `arrow_schema_ipc`), `docs/spec/03-storage.md` updated from `v1-draft` to frozen `v1`, backward-compatibility guarantee, and committed golden conformance vectors under `fixtures/format/v1/` guarded by `just check-golden`.
  - Publish-ready `cetra-format` (`0.1.0`, `Apache-2.0`, MSRV `1.88`) with crates.io README, crate-level Rustdoc quickstarts tested by `cargo test --doc`, passing all Cetra Zero-Regression & Arrow Speed Gates (§ 4).
- **Depends on:** Milestone 2d-2.
- **Leaves out:** Standalone CLI, Python, DuckDB, DataFusion, TS/WASM npm package, and launch site.

### Milestone 3 — Format CLI (`bindings/cli` + Lightweight `cetra format`)

- **Delivers:**
  - Standalone lightweight `cetra-format` binary (`bindings/cli`, `Apache-2.0`, distributed via Cargo, Homebrew, GitHub Releases): bidirectional `convert` (Parquet/JSONL/CSV ↔ self-contained `.cetra` with compact/fast profiles, payload heuristics, and compression/dedup report), local and remote `grep` (files, HTTP, S3/R2, `hf://` with GET/byte/latency stats), `inspect` (schema, row groups, encodings, Hot Tail, dedup & index breakdown), and `verify` (full streaming CRC-32C & structural check).
  - Lightweight `cetra format inspect / verify / grep` subcommands inside the main `cetra` binary supporting local files and S3/R2/HTTP (reusing `cetra-storage`'s existing `object_store` stack with `http` — adding 0 new crates and zero `arrow`/`parquet[arrow]` dependency, preserving `D-ST-1` — and updating `AGENTS.md` crate-graph documentation).
- **Depends on:** Milestone 2 (independent of M4–M7).
- **Leaves out:** Python library, DuckDB, DataFusion, Hugging Face datasets helpers, and browser WASM UI.

### Milestone 4 — Python Package (`pip install cetra-format`) & Hugging Face Integration

- **Delivers:**
  - Prebuilt `cetra-format` Python wheels (`bindings/python`, `Apache-2.0`, `abi3-py311`, import `cetra_format`) for Linux (`x86_64`/`aarch64`), macOS (`arm64`/`x86_64`), and Windows (`x64`).
  - Zero-copy Arrow PyCapsule interop (`Polars`, `PyArrow`, `DuckDB Python`, `Pandas`) with no hard dataframe dependencies, plus high-level `read`, `scan`, `search`, `convert`, and `inspect` APIs and a Python-backed `cetra-format` console entrypoint.
  - Native support for local paths, HTTP/S3/R2, `hf://` Hub URLs (honoring standard HF auth tokens), and Python `fsspec` / file-like streams (using batched `cat_ranges` with GIL release).
  - Hugging Face `datasets` load/export helpers, benchmarked against Polars/PyArrow Parquet, plus 3–4 flagship public datasets converted and hosted in both `.parquet` and `.cetra` on Hugging Face Hub and public Cloudflare R2 (SWE-agent trajectories, WildChat, Bluesky JSONBench, OpenAssistant) with public CORS headers configured.
- **Depends on:** Milestone 2 (independent of M3, M5, M6, M7).
- **Leaves out:** DuckDB native extension, DataFusion, WASM/browser explorer, and launch site.

### Milestone 5 — DuckDB Community Extension (`INSTALL cetra FROM community`)

- **Delivers:**
  - DuckDB extension (`bindings/duckdb`, `Apache-2.0`: Rust `cetra-format` staticlib + thin C++ DuckDB glue shim) supporting `read_cetra(...)` (single files, globs, HTTP/HTTPS, S3/R2 via parallel pooled `httpfs` VFS reads with DuckDB secrets, `hf://`, and both single-file `.cetra` and Cetra's multi-file S3 buckets) and `COPY (...) TO 'out.cetra' (FORMAT cetra)` over the stream-friendly non-`Seek` writer.
  - End-to-end pushdown of column projections, scalar filters (Zone Maps & SBBF Blooms), and `ILIKE`/`LIKE`/`CONTAINS` via `pushdown_complex_filter` into `.cetra`'s trigram posting indexes, benchmarked head-to-head against DuckDB's native Parquet reader on local disk and live R2.
  - Thin DuckDB Community Extensions wrapper repository linked back to `cetra-ai/cetra` and prepared for Community Registry submission once `cetra-format` `0.1.0` publishes to crates.io.
- **Depends on:** Milestone 2 (independent of M3, M4, M6, M7; Community Registry PR submits after `cetra-format` crates.io publish).
- **Leaves out:** DataFusion, Python, WASM/browser explorer, and launch site.

### Milestone 6 — Apache DataFusion Integration (`cetra-format-datafusion`)

- **Delivers:**
  - Publish-ready `cetra-format-datafusion` crate (`bindings/datafusion`, `Apache-2.0`, targeting DataFusion `55.x` aligned with workspace `arrow 59.x` / `object_store 0.13`) implementing DataFusion's `FileFormat`, `ListingTable` / `TableProvider`, and write sink over `object_store`.
  - End-to-end pushdown of projections, row filters, `ILIKE` substring predicates, limits, and Top-K sorts into `cetra-format`, verified by SQL integration tests, an example query app, and head-to-head Parquet benchmarks.
- **Depends on:** Milestone 2 (independent of M3, M4, M5, M7).
- **Leaves out:** DuckDB, Python, WASM/browser explorer, and launch site.

### Milestone 7 — TypeScript / WASM Reader (`npm install cetra-format`) & Browser Explorer

- **Delivers:**
  - Publish-ready `cetra-format` npm package (`bindings/wasm`, `Apache-2.0`, read-only) running in browsers and Cloudflare Workers, driving the Sans-I/O reader over HTTP `Range:` `fetch()` requests (or R2 bindings) with zero backend proxy.
  - Typed API for 1-RTT metadata open, projected column scans, indexed substring searches, and live I/O telemetry (GET count, bytes transferred, wall latency).
  - Reusable interactive browser explorer component (tested against local/test R2 fixtures with proper CORS `Access-Control-Expose-Headers` and Cloudflare Workers asset-size compliance) comparing live `.cetra` Range GETs side-by-side against a browser Parquet reader (`hyparquet`).
- **Depends on:** Milestone 2 (independent of M3, M4, M5, M6).
- **Leaves out:** Write/encoding support in WASM and wiring public launch datasets into the live site.

### Milestone 8 — `cetra.sh/format` Hub, Live R2 Demos, Release Automation, & Launch

- **Delivers:**
  - Dedicated `cetra.sh/format` landing and docs hub (passing `just check-docs` and Cloudflare Workers budgets) wiring M7's live WASM-to-R2 explorer to M4's public R2 datasets, with 10-second copy-paste DuckDB / Python / Polars / CLI snippets, the *"Zero lock-in: query your Cetra S3 bucket directly"* guide, the `v1` binary spec reference, and a brutally honest reproducible benchmark report (highlighting both wins and where Parquet/Vortex still lead).
  - Automated multi-channel release workflows (crates.io, PyPI, npm, Homebrew tap, DuckDB Community Extension submission) triggered cleanly from `cetra-ai/cetra`.
  - Technical launch post and community outreach assets positioning `.cetra` as an open `Apache-2.0` format built by and powering Cetra.
- **Depends on:** Milestones 3, 4, 5, 6, and 7.
- **Leaves out:** v2 ecosystem expansion (Go/Java/C++/Spark readers, WASM writer, external table-format catalog integrations).
