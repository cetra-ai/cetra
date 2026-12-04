# Milestone 2d-1 Plan — Optional `arrow` Feature: Schema/IPC & Zero-Copy Batch Converters

## Summary

This plan implements **Milestone 2d-1** of the Cetra format (`cetra-format`) roadmap (`docs/plans/cetra-format/00-design.md` § 6) on top of `26d7113` (Milestone 2c-2 + `origin/main` through PR #348). In 3 small, sequential phases (`2d-1.1`–`2d-1.3`), it adds the optional `arrow` feature to `cetra-format` (depending directly on `arrow-array`, `arrow-buffer`, `arrow-data`, `arrow-ipc`, `arrow-schema` matching workspace `59.x`, plus `flatbuffers` for strict verifier caps — zero umbrella `arrow` crate, zero Arrow in default-feature `cetra-cli`/`cetra-format`), adds non-corrupt `FormatError::UnsupportedType`, implements full `v1` Arrow `Schema` ↔ `FormatSchema` mapping, panic-safe / DAG-OOM-bounded encapsulated Arrow IPC `Message(header = Schema)` encode/decode/validation, and `field_paths`/projection Arrow schema pruning, and delivers safe zero-copy `RecordBatch` ↔ `DecodedBatch` converters preserving `Flat`/`Const`/`Dict`/`Rle` and single-pass UTF-8 validation. Every phase compiles cleanly on native, MSRV `1.88.0`, and read-only `wasm32-unknown-unknown` with `-D warnings`.

## Prerequisites

- Commit `26d7113` on `cf/m2b-pack-machines-and-steppers` is passing `cargo fmt --all -- --check`, `just lint`, `cargo nextest run -p cetra-format --all-features --no-fail-fast`, `just check-format-boundary`, `just check-format-msrv`, `just check-format-wasm`, and `just deny-policy`.
- Work in a dedicated git worktree cut from the plan commit (never directly on `main`).
- Never run Miri during Milestone 2d-1 (deferred until all milestones are implemented). Ask before running `cetra_bench`.

## Read First

- `docs/plans/cetra-format/00-design.md` (§ 2.1, § 2.3, § 3 `D-CF-3`, `D-CF-5`, `D-CF-7`, § 6 Milestone 2d-1)
- `AGENTS.md` (no compatibility shims, no placeholders, no `unwrap()`/`expect()` outside tests without invariant comment, `unsafe_code = "deny"` on `crates/format`, privacy-safe `Debug`/errors, pinned `arrow`/`parquet`/`object_store` family)
- `Cargo.toml` (`arrow = { version = "59.2", default-features = false }`, `parquet`, `object_store`)
- `crates/format/Cargo.toml` (all `[lints.rust]` and `[lints.clippy]` rules, especially `unsafe_code = "deny"`, `unused_qualifications`, `unwrap_used`, `expect_used`, `todo`, `unimplemented`, `needless_pass_by_value`, `redundant_clone`, `missing_debug_implementations`, `unreachable_pub`)
- `crates/format/src/error.rs` (`FormatError`, `is_corrupt`) and `crates/storage/src/error.rs` (exhaustive match on `FormatError` in `source_label`, lines 1386–1402, and unit test lines 1150–1216)
- `crates/format/src/types.rs` (`PhysicalType`, `TimeUnit`, `Interval`, `FormatField`, `FormatSchema`, `ScalarValue`, `ScalarValue::semantic_eq`, `MAX_DECIMAL128_PRECISION`, `MAX_DECIMAL256_PRECISION`, `MAX_FIXED_BINARY_WIDTH`, `MAX_FIXED_LIST_LEN`, `MAX_TZ_BYTES`, `MAX_NESTING_DEPTH`)
- `crates/format/src/format.rs` (`MAX_ARROW_SCHEMA_BYTES`, `MAX_LOGICAL_COLUMNS`, `MAX_PHYSICAL_COLUMNS`)
- `crates/format/src/bitmap.rs` (`Bitmap::{from_bytes, from_words, into_words, to_bytes}`)
- `crates/format/src/column.rs` (`RawUtf8Buffer`, `Utf8Buffer`, `BinaryBuffer`, `FixedBinaryBuffer`, `MapUtf8Buffer`, `DecodedFlat`, `DecodedFlatColumn::{try_new, take, get_scalar, has_nulls, is_null, into_parts}`, `DecodedDictColumn`, `DecodedRleColumn`, `DecodedColumn`, `Selection`, `DecodedBatch`)
- `crates/format/src/reader/meta.rs` (`resolve_field_paths_and_proj_schema` lines 1649–1732 and `SelectNode` / `mark_path_in_select_tree` lines 1895–1969)
- `crates/format/src/lib.rs` and `justfile` (`check-format-boundary`, `check-format-msrv`, `check-format-wasm`)

## What It Is, and What It Is Not

- **What works when Milestone 2d-1 is done:**
  - `cetra-format --features arrow` compiles on native (with and without `write`, with and without `object_store`), MSRV `1.88.0`, and `wasm32-unknown-unknown --no-default-features --features arrow`.
  - Default-feature `cetra-format` and `cetra-cli` still pull **zero** `arrow*` and **zero** `flatbuffers` crates (`just check-format-boundary` enforced).
  - Full `v1` Arrow `Schema` ↔ `FormatSchema` conversion, encapsulated Arrow IPC `Message(header = Schema)` encode/decode/validation (panic-safe & DAG-OOM-bounded), `project_arrow_schema` (supporting `projection` + `field_paths` with dotted-name backtracking), `record_batch_to_decoded_batch`, and zero-copy `decoded_batch_to_record_batch` are exported and tested across all 38 supported Arrow `DataType` variants plus explicit `UnsupportedType` rejection for `Union`, `ListView`, and `LargeListView`.
- **What is out of scope:**
  - High-level `ArrowCetraReader`, `AsyncArrowCetraReader`, `ArrowCetraWriter`, and lazy-init automatic payload heuristics → **Milestone 2d-2**.
  - Wire format `v1` binary spec, committed `fixtures/format/v1/` golden conformance vectors, WildChat/SWE-agent/ClickBench Parquet round-trips, crates.io README/rustdocs, and Arrow speed gates → **Milestone 2d-3**.

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D-CF-3** | `cetra-format` stays `Apache-2.0`, `publish = true`, MSRV `1.88`, zero workspace deps. |
| **D-CF-5** | Safe zero-copy buffer handoff across Arrow and `cetra-column` (`unsafe_code = "deny"`), preserving `Flat`/`Const`/`Dict`/`Rle` and single-pass UTF-8 validation. |
| **D-CF-7 / D-ST-1** | Zero `arrow*` and `flatbuffers` crates in default-feature `cetra-cli` and `cetra-format`; `arrow` feature depends directly on `arrow-{array,buffer,data,ipc,schema}` (never umbrella `arrow`). |
| **User M2d Split** | Milestone 2d splits into `M2d-1` (Schema/IPC & Converters), `M2d-2` (Arrow Reader/Writer/Heuristics), and `M2d-3` (`v1` Freeze/Golden Vectors/Docs). |
| **User M2d IPC Framing** | `arrow_schema_ipc` stores a standard Arrow IPC encapsulated `Message` (`[0xFF; 4] || padded_len_le_u32 || Message(header = Schema)`, 8-byte aligned, matching Parquet `ARROW:schema` pre-base64). Verified via `arrow_ipc::root_as_message_with_opts` with tight `flatbuffers::VerifierOptions` + custom panic-safe recursive `Schema` walker (never `arrow_ipc::convert::fb_to_schema`). |
| **User M2d Types & Errors** | Add non-corrupt `FormatError::UnsupportedType { reason: &'static str }` (`is_corrupt() == false`) for `Union`, `ListView`, `LargeListView`; `Timestamp(u, Some(""))` canonicalizes to naive `Timestamp(u, None)` in both `FormatSchema` and `arrow_schema_ipc` (matching Arrow `Schema.fbs` and `arrow-ipc`, while `decoded_batch_to_record_batch` still respects a caller-provided `target_schema` carrying `Some("")`). |
| **User Miri** | Skip Miri during implementation; Miri runs once after all milestones are implemented. |

## Versions

All 6 crates are already resolved in root `Cargo.lock` (**0 new crates downloaded**, max transitive MSRV across all 85 transitive crates is `1.87.0` <= `1.88.0`, 0 new default-feature dependencies):

| Crate | Workspace Pin | Locked Version | MSRV | License | Where | Why |
|---|---|---|---|---|---|---|
| `arrow-array` | `{ version = "59.2", default-features = false }` | `59.3.3` | `1.85` | `Apache-2.0 AND MIT` | Root `Cargo.toml`; optional under `cetra-format/arrow` (Phase `2d-1.1`) | Arrow `RecordBatch` and typed array APIs (`wasm32`-clean with `default-features = false`). |
| `arrow-buffer` | `{ version = "59.2", default-features = false }` | `59.3.3` | `1.85` | `Apache-2.0` | Root `Cargo.toml`; optional under `cetra-format/arrow` (Phase `2d-1.1`) | Zero-copy `Buffer::from_vec`, `ScalarBuffer`, `OffsetBuffer`, `BooleanBuffer`, `NullBuffer`, `i256`, `Interval*`. |
| `arrow-data` | `{ version = "59.2", default-features = false }` | `59.3.3` | `1.85` | `Apache-2.0` | Root `Cargo.toml`; optional under `cetra-format/arrow` (Phase `2d-1.1`) | Safe `ArrayData::builder(...).build()` for custom `RunEndEncoded` field metadata. |
| `arrow-ipc` | `{ version = "59.2", default-features = false }` | `59.3.3` | `1.85` | `Apache-2.0` | Root `Cargo.toml`; optional under `cetra-format/arrow` (Phase `2d-1.1`) | `IpcDataGenerator` schema encoding + generated FlatBuffer types (`root_as_message_with_opts`, `MessageHeader`, `Schema`, `Field`, `Type`). `default-features = false` avoids `lz4`/`zstd` C deps. |
| `arrow-schema` | `{ version = "59.2", default-features = false }` | `59.3.3` | `1.85` | `Apache-2.0` | Root `Cargo.toml`; optional under `cetra-format/arrow` (Phase `2d-1.1`) | `Schema`, `SchemaRef`, `Field`, `FieldRef`, `Fields`, `DataType`, `TimeUnit`, `IntervalUnit`. |
| `flatbuffers` | `"25.12.19"` | `25.12.19` | `1.51` | `Apache-2.0` | Root `Cargo.toml`; optional under `cetra-format/arrow` (Phase `2d-1.1`) | Already pulled transitively by `arrow-ipc`; exposed directly to construct tight `flatbuffers::VerifierOptions` for `root_as_message_with_opts`. |

> **Implementer check:** Verify `Cargo.lock` resolves the exact versions above (`59.3.3` for all five `arrow-*` crates, `25.12.19` for `flatbuffers`), confirm `just deny-policy` (or `cargo deny --offline check bans licenses sources`) passes, and report exact resolved versions in Phase `2d-1.1`'s report.

## Phase Dependency Graph

```text
Phase 2d-1.1 (Optional arrow feature, FormatError::UnsupportedType, arrow/schema.rs + panic-safe IPC + CI guards)
   │   Edit: Cargo.toml, Cargo.lock, crates/format/Cargo.toml, crates/format/src/error.rs,
   │         crates/storage/src/error.rs, crates/format/src/arrow/{mod.rs, schema.rs} (new),
   │         crates/format/src/lib.rs, justfile
   ▼
Phase 2d-1.2 (Arrow RecordBatch -> DecodedBatch converter: arrow/to_format.rs)
   │   Edit: crates/format/src/arrow/to_format.rs (new), crates/format/src/arrow/mod.rs, crates/format/src/lib.rs
   ▼
Phase 2d-1.3 (Zero-copy DecodedBatch -> Arrow RecordBatch converter: arrow/to_arrow.rs)
       Edit: crates/format/src/arrow/schema.rs, crates/format/src/arrow/to_arrow.rs (new), crates/format/src/arrow/mod.rs, crates/format/src/lib.rs
```

All three phases run sequentially in one worktree.

---

## Phase 2d-1.1 — Optional `arrow` Feature, `FormatError::UnsupportedType`, `arrow/schema.rs` (Type Mapping, Panic-Safe IPC, Projection Pruning), & CI Guards

**Goal:** Wire the optional `arrow` feature (`arrow-{array,buffer,data,ipc,schema}` + `flatbuffers`) and non-corrupt `FormatError::UnsupportedType`, implement full `v1` Arrow ↔ `FormatSchema` mapping, panic-safe / DAG-OOM-bounded encapsulated Arrow IPC `Message(header = Schema)` encode/decode/validation, and `project_arrow_schema`, and extend `justfile`'s boundary, MSRV `1.88.0`, and `wasm32` checks.

### Edit
- `Cargo.toml` (add `arrow-array`, `arrow-buffer`, `arrow-data`, `arrow-ipc`, `arrow-schema`, and `flatbuffers` under `[workspace.dependencies]`)
- `Cargo.lock` (regenerated via `cargo check --workspace --offline`)
- `crates/format/Cargo.toml` (add feature `arrow = ["dep:arrow-array", "dep:arrow-buffer", "dep:arrow-data", "dep:arrow-ipc", "dep:arrow-schema", "dep:flatbuffers"]` and those 6 optional deps under `[dependencies]`)
- `crates/format/src/error.rs` (add `FormatError::UnsupportedType { reason: &'static str }`, `is_corrupt() == false`, update unit test)
- `crates/storage/src/error.rs` (add `cetra_format::FormatError::UnsupportedType { reason } => reason` arm to `source_label` and assert it in the existing `source_label` unit test)
- `crates/format/src/arrow/mod.rs` *(new, compiled under `#[cfg(feature = "arrow")]`)*
- `crates/format/src/arrow/schema.rs` *(new)*
- `crates/format/src/lib.rs` (declare `#[cfg(feature = "arrow")] pub mod arrow;` and re-export `arrow`'s public functions under `#[cfg(feature = "arrow")]`)
- `justfile` (extend `check-format-boundary`, `check-format-msrv`, `check-format-wasm`)

### Contracts

```toml
# Root Cargo.toml (in pinned families section right next to `arrow = { version = "59.2", default-features = false }`):
arrow-array = { version = "59.2", default-features = false }
arrow-buffer = { version = "59.2", default-features = false }
arrow-data = { version = "59.2", default-features = false }
arrow-ipc = { version = "59.2", default-features = false }
arrow-schema = { version = "59.2", default-features = false }
# Must stay on `arrow-ipc`'s `25.x` major (`arrow-ipc 59.3.3` depends on `flatbuffers 25.x`).
flatbuffers = "25.12.19"

# crates/format/Cargo.toml:
[features]
default = ["write"]
write = []
object_store = ["dep:object_store", "dep:url"]
arrow = [
    "dep:arrow-array",
    "dep:arrow-buffer",
    "dep:arrow-data",
    "dep:arrow-ipc",
    "dep:arrow-schema",
    "dep:flatbuffers",
]

[dependencies]
arrow-array = { workspace = true, optional = true }
arrow-buffer = { workspace = true, optional = true }
arrow-data = { workspace = true, optional = true }
arrow-ipc = { workspace = true, optional = true }
arrow-schema = { workspace = true, optional = true }
flatbuffers = { workspace = true, optional = true }
```

```rust
// crates/format/src/error.rs:
    /// Arrow or schema type is unsupported by wire format v1 (e.g., Union, ListView, LargeListView).
    #[error("unsupported type: {reason}")]
    UnsupportedType {
        /// Static diagnostic reason (never payload bytes).
        reason: &'static str,
    },
// In FormatError::is_corrupt(): Self::UnsupportedType { .. } => false.
```

```rust
// crates/format/src/arrow/schema.rs (re-exported via `pub use schema::*` in `arrow/mod.rs` and `lib.rs`):
use std::collections::HashMap;
use arrow_schema::{Schema, SchemaRef};
use crate::error::FormatError;
use crate::types::FormatSchema;

/// Maps an Arrow [`Schema`] to its canonical `cetra-format` v1 [`FormatSchema`].
///
/// - Widens `Decimal32(p, s)` and `Decimal64(p, s)` losslessly to `PhysicalType::Decimal128 { precision: p, scale: s }`.
/// - Canonicalizes `Timestamp(u, Some(""))` to `PhysicalType::Timestamp { unit, tz: None }`.
/// - Maps `LargeUtf8`/`Utf8View` -> `Utf8`, `LargeBinary`/`BinaryView` -> `Binary`,
///   `LargeList` -> `List`, `Interval(*)` -> `Interval`, `Dictionary(K, V)` -> physical `V`,
///   `RunEndEncoded(R, V)` -> physical `V` (with effective nullability `field.is_nullable() || v_field.is_nullable()`).
/// - Rejects `Union`, `ListView`, and `LargeListView` with [`FormatError::UnsupportedType`].
/// - Enforces `MAX_LOGICAL_COLUMNS`, `MAX_PHYSICAL_COLUMNS`, `MAX_NESTING_DEPTH`,
///   non-empty unique column/struct field names, and `PhysicalType` bounds.
pub fn arrow_schema_to_format(schema: &Schema) -> Result<FormatSchema, FormatError>;

/// Synthesizes a canonical Arrow [`Schema`] from a [`FormatSchema`] (used when a `.cetra`
/// file omits `FLAG_HAS_ARROW_SCHEMA`, e.g., Cetra-native buckets).
///
/// Uses `"item"` (nullable = `true`) for `List`/`FixedSizeList`, and `"entries"` (non-nullable
/// `Struct` of `("key", non-nullable)` + `("value", value_nullable)`) with `keys_sorted = false`
/// for `Map`.
pub fn format_schema_to_arrow(schema: &FormatSchema) -> Schema;

/// Encodes an Arrow [`Schema`] as a standard 8-byte-aligned encapsulated Arrow IPC
/// `Message(header = Schema)` (`[0xFF; 4] || padded_len_le_u32 || Message`, matching Parquet
/// `ARROW:schema` pre-base64 framing).
///
/// Validates `arrow_schema_to_format(schema)?`, enforces `<= IPC_MAX_METADATA_ENTRIES` total
/// metadata entries and `<= MAX_ARROW_SCHEMA_BYTES`. Note: matching Arrow `Schema.fbs` and
/// `arrow-ipc`, `Timestamp(u, Some(""))` encodes identically to naive `Timestamp(u, None)`.
pub fn encode_arrow_schema_ipc(schema: &Schema) -> Result<Vec<u8>, FormatError>;

/// Decodes and validates encapsulated Arrow IPC `Message(header = Schema)` bytes without ever
/// panicking or expanding exponential FlatBuffer DAGs.
///
/// Enforces `<= MAX_ARROW_SCHEMA_BYTES`, tight `flatbuffers::VerifierOptions`, `MessageHeader::Schema`,
/// `bodyLength() == 0`, strict depth & node-count caps, and `v1` type validity. Never calls
/// `arrow_ipc::convert::fb_to_schema`.
pub fn decode_arrow_schema_ipc(bytes: &[u8]) -> Result<Schema, FormatError>;

/// Validates that an Arrow [`Schema`] (e.g. decoded from untrusted `arrow_schema_ipc`) is
/// structurally compatible with a file's [`FormatSchema`] (identical column count, names,
/// nullability, physical types, decimal precision/scale, fixed widths, and struct fields).
///
/// Returns `FormatError::Corrupt` on any structural mismatch so untrusted IPC bytes fail closed.
pub fn validate_arrow_schema_compat(
    arrow_schema: &Schema,
    format_schema: &FormatSchema,
) -> Result<(), FormatError>;

/// Projects `arrow_schema` according to `projection` (top-level column indices in requested order;
/// `None` keeps all columns, `Some(&[])` produces an empty schema) and `field_paths` (pruning
/// `Struct` / `List<...<Struct>>` / `LargeList<...<Struct>>` / `Dictionary`- or `RunEndEncoded`-wrapped
/// struct sub-trees while preserving Arrow field metadata, nullability, and logical types on all
/// kept fields, matching `CetraFileMeta::resolve_field_paths_and_proj_schema` backtracking).
pub fn project_arrow_schema(
    arrow_schema: &Schema,
    projection: Option<&[usize]>,
    field_paths: &HashMap<String, Vec<String>>,
) -> Result<SchemaRef, FormatError>;
```

### Steps
1. **`Cargo.toml`, `crates/format/Cargo.toml`, `crates/format/src/error.rs`, `crates/storage/src/error.rs`:**
   - Add the 6 workspace deps to root `Cargo.toml` and optional `arrow` feature + deps to `crates/format/Cargo.toml`.
   - Add `FormatError::UnsupportedType { reason: &'static str }` to `crates/format/src/error.rs` (`is_corrupt() == false`), update `error_classification_is_store_and_is_corrupt`, add the match arm in `crates/storage/src/error.rs::source_label`, and assert `FormatError::UnsupportedType` in `crates/storage/src/error.rs`'s `source_label` unit test.
2. **Implement `arrow_schema_to_format` & `format_schema_to_arrow` in `crates/format/src/arrow/schema.rs`:**
   - Validate top-level `schema.fields().len() <= MAX_LOGICAL_COLUMNS` (`FormatError::BoundsExceeded`), non-empty names, and **unique** top-level column names (`FormatError::InvalidBatch { reason: "duplicate column name" }`).
   - Helper for effective nullability (used for BOTH top-level fields and `Struct` child fields — in Arrow, `RunArray` has no top-level validity bitmap and stores nulls exclusively in `v_field`):
     ```rust
     fn effective_field_nullable(field: &Field) -> bool {
         match field.data_type() {
             DataType::RunEndEncoded(_, v_field) => field.is_nullable() || v_field.is_nullable(),
             _ => field.is_nullable(),
         }
     }
     ```
   - Recursive helper `arrow_data_type_to_physical(dt: &DataType, max_depth: usize, remaining_nodes: &mut usize) -> Result<PhysicalType, FormatError>`:
     * **Wrapper fast path (do NOT decrement `remaining_nodes` on `Dictionary`/`RunEndEncoded` wrappers so the node budget matches `FormatSchema::try_new` 1:1!):**
       - `Dictionary(k, v)`: require `matches!(k.as_ref(), DataType::Int8 | Int16 | Int32 | Int64 | UInt8 | UInt16 | UInt32 | UInt64)` (else `FormatError::InvalidBatch`); reject nested `Dictionary` or `RunEndEncoded` inside `v` (`FormatError::UnsupportedType { reason: "nested dictionary or run-end-encoded value type is unsupported" }`); return `arrow_data_type_to_physical(v, max_depth, remaining_nodes)`.
       - `RunEndEncoded(r_field, v_field)`: require `!r_field.is_nullable()` and `matches!(r_field.data_type(), DataType::Int16 | DataType::Int32 | DataType::Int64)` (else `FormatError::InvalidBatch`); reject nested `Dictionary` or `RunEndEncoded` inside `v_field.data_type()` (`FormatError::UnsupportedType`); return `arrow_data_type_to_physical(v_field.data_type(), max_depth, remaining_nodes)`.
     * **Unsupported types (before decrementing):**
       - `Union(_, _)` -> `Err(FormatError::UnsupportedType { reason: "arrow Union type is unsupported in wire format v1" })`.
       - `ListView(_)` -> `Err(FormatError::UnsupportedType { reason: "arrow ListView type is unsupported in wire format v1" })`.
       - `LargeListView(_)` -> `Err(FormatError::UnsupportedType { reason: "arrow LargeListView type is unsupported in wire format v1" })`.
     * Decrement `remaining_nodes` (starting from `MAX_PHYSICAL_COLUMNS`, returning `FormatError::BoundsExceeded` at `0`).
     * Map all remaining physical `DataType` variants:
       - `Null`, `Boolean`, `Int8..64`, `UInt8..64`, `Float16`, `Float32`, `Float64`, `Date32`, `Date64`, `Duration(u)` -> 1:1.
       - `Time32(u)`: accept only `Second | Millisecond` (else `FormatError::InvalidBatch`). `Time64(u)`: accept only `Microsecond | Nanosecond` (else `FormatError::InvalidBatch`).
       - `Timestamp(u, tz)`: `let tz_opt = tz.as_deref().filter(|s| !s.is_empty()).map(str::to_owned);` (canonicalizing `Some("")` -> `None`; `FormatSchema::try_new` validates `tz.len() <= MAX_TZ_BYTES`).
       - `Decimal32(p, s)`: require `1..=DECIMAL32_MAX_PRECISION` (`9`) and `-(p as i8) <= s && s <= p as i8` (else `FormatError::InvalidBatch`), map to `PhysicalType::Decimal128 { precision: p, scale: s }`.
       - `Decimal64(p, s)`: require `1..=DECIMAL64_MAX_PRECISION` (`18`) and `-(p as i8) <= s && s <= p as i8` (else `FormatError::InvalidBatch`), map to `PhysicalType::Decimal128 { precision: p, scale: s }`.
       - `Decimal128(p, s)` / `Decimal256(p, s)`: validate `1..=38` / `1..=76` and `-p <= s <= p`, map 1:1.
       - `Interval(YearMonth | DayTime | MonthDayNano)` -> `PhysicalType::Interval`.
       - `Utf8 | LargeUtf8 | Utf8View` -> `PhysicalType::Utf8`.
       - `Binary | LargeBinary | BinaryView` -> `PhysicalType::Binary`.
       - `FixedSizeBinary(w)`: require `1..=MAX_FIXED_BINARY_WIDTH as i32` (else `FormatError::InvalidBatch`), map to `PhysicalType::FixedSizeBinary(w as u32)`.
       - `List(f) | LargeList(f)`: check `max_depth > 0` (`FormatError::InvalidBatch`), recurse `max_depth - 1` on `f.data_type()` -> `PhysicalType::List(Box::new(...))`.
       - `FixedSizeList(f, n)`: require `1..=MAX_FIXED_LIST_LEN as i32`, check `max_depth > 0`, recurse `max_depth - 1` -> `PhysicalType::FixedSizeList { item_type, len: n as u32 }`.
       - `Map(entries_field, _)`: check `max_depth > 0`; require `!entries_field.is_nullable()`, `DataType::Struct(entry_fields)` with `entry_fields.len() == 2`, `!effective_field_nullable(&entry_fields[0])`, recurse `max_depth - 1` on `entry_fields[0]` and `entry_fields[1]` -> `PhysicalType::Map { key_type, value_type, value_nullable: effective_field_nullable(&entry_fields[1]) }`.
       - `Struct(fields)`: check `max_depth > 0`, validate non-empty unique field names, recurse `max_depth - 1` on each field using `effective_field_nullable(f)` -> `PhysicalType::Struct(...)`.
   - Call `FormatSchema::try_new(fields)` so all core invariants are verified.
   - `format_schema_to_arrow`: straightforward recursive canonical synthesis (`PhysicalType::Interval` -> `DataType::Interval(IntervalUnit::MonthDayNano)`, `Field::new("item", inner, true)` for `List`/`FixedSizeList`, `Field::new("entries", DataType::Struct(Fields::from(vec![Field::new("key", k, false), Field::new("value", v, value_nullable)])), false)` with `keys_sorted = false` for `Map`).
3. **Implement panic-safe encapsulated Arrow IPC encode/decode & compatibility validation in `crates/format/src/arrow/schema.rs`:**
   - Constants:
     * `const ARROW_IPC_CONTINUATION_MARKER: [u8; 4] = [0xFF; 4];`
     * `const IPC_VERIFIER_MAX_DEPTH: usize = 32;` (worst-case valid `v1` FlatBuffer table depth at `MAX_NESTING_DEPTH = 8` — including `RunEndEncoded` wrapping each of 8 nested `Map`s plus a `Dictionary` leaf — is `30 <= 32`)
     * `const IPC_VERIFIER_MAX_TABLES: usize = 65_536;`
     * `const IPC_VERIFIER_MAX_APPARENT_SIZE: usize = MAX_ARROW_SCHEMA_BYTES * 4;` (`16 MiB`; accounts for `flatbuffers::Verifier` re-counting deduplicated vtables, field slots, and vector offsets on valid dense schemas up to `MAX_ARROW_SCHEMA_BYTES = 4 MiB`, while capping DAG-expansion bombs tightly at `16 MiB`)
     * `const IPC_SCHEMA_MAX_WALK_DEPTH: usize = MAX_NESTING_DEPTH * 3 + 4;` (`28`; accommodates up to `26` `Field` walk frames at `MAX_NESTING_DEPTH = 8`)
     * `const IPC_SCHEMA_MAX_WALK_NODES: usize = MAX_PHYSICAL_COLUMNS * 4;` (`32_768`; accommodates `MAX_PHYSICAL_COLUMNS` `RunEndEncoded`/`Map` fields which each expand to up to 3–4 FlatBuffer `Field` tables)
     * `const IPC_MAX_METADATA_ENTRIES: usize = 4_096;` (enforced symmetrically on BOTH encode and decode!)
   - `encode_arrow_schema_ipc(schema)`:
     1. Validate `arrow_schema_to_format(schema)?;`.
     2. Count total metadata entries across top-level `schema.metadata()` and every `Field` recursively — explicitly walking **both** `r_field` and `v_field` of `DataType::RunEndEncoded(r_field, v_field)` as well as `Dictionary(_, v)`'s inner `v` (do NOT rely on Arrow's internal `Field::_fields`, which skips `r_field`!) so encode and decode counts match 1:1. If `> IPC_MAX_METADATA_ENTRIES`, return `Err(FormatError::BoundsExceeded { reason: "arrow schema metadata exceeds limit" })`.
     3. Encode via `arrow_ipc::writer::IpcDataGenerator::default().schema_to_bytes_with_dictionary_tracker(schema, &mut arrow_ipc::writer::DictionaryTracker::new(true), &arrow_ipc::writer::IpcWriteOptions::default())`.
     4. Compute `pad = (8 - (encoded.ipc_message.len() % 8)) % 8`, `padded_len = encoded.ipc_message.len().checked_add(pad)` (`FormatError::BoundsExceeded`). Require `padded_len > 0`, `padded_len <= i32::MAX as usize`, and `8usize.checked_add(padded_len).is_some_and(|n| n <= MAX_ARROW_SCHEMA_BYTES)` (else `FormatError::BoundsExceeded { reason: "arrow_schema_ipc exceeds MAX_ARROW_SCHEMA_BYTES" }`).
     5. Build `Vec<u8>` with `ARROW_IPC_CONTINUATION_MARKER`, `(padded_len as u32).to_le_bytes()`, `encoded.ipc_message`, and `pad` zero bytes.
   - `decode_arrow_schema_ipc(bytes)`:
     1. If `bytes.len() > MAX_ARROW_SCHEMA_BYTES`: return `Err(FormatError::BoundsExceeded { reason: "arrow_schema_ipc exceeds MAX_ARROW_SCHEMA_BYTES" })`.
     2. If `bytes.len() < 8` or `bytes[..4] != ARROW_IPC_CONTINUATION_MARKER`: return `Err(FormatError::Corrupt { reason: "invalid arrow_schema_ipc continuation marker" })`.
     3. Parse `len = i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]])`; require `len > 0` and `(len as usize) == bytes.len() - 8` (else `FormatError::Corrupt { reason: "invalid arrow_schema_ipc message length" }`).
     4. Configure `let opts = flatbuffers::VerifierOptions { max_depth: IPC_VERIFIER_MAX_DEPTH, max_tables: IPC_VERIFIER_MAX_TABLES, max_apparent_size: IPC_VERIFIER_MAX_APPARENT_SIZE, ignore_missing_null_terminator: false };` (plain struct literal avoids `clippy::field_reassign_with_default` under `-D warnings`!).
     5. Verify `arrow_ipc::root_as_message_with_opts(&opts, &bytes[8..])`: map unit variants `flatbuffers::InvalidFlatbuffer::TooManyTables | flatbuffers::InvalidFlatbuffer::ApparentSizeTooLarge | flatbuffers::InvalidFlatbuffer::DepthLimitReached` to `FormatError::BoundsExceeded { reason: "arrow_schema_ipc flatbuffer verifier limit exceeded" }`, and all other `InvalidFlatbuffer` variants to `FormatError::Corrupt { reason: "invalid arrow_schema_ipc flatbuffer message" }`.
     6. Require `msg.header_type() == arrow_ipc::MessageHeader::Schema` and `msg.bodyLength() == 0`; extract `let fb_schema = msg.header_as_schema().ok_or(FormatError::Corrupt { reason: "arrow_schema_ipc missing Schema header" })?;`.
     7. Require `fb_schema.endianness() == arrow_ipc::Endianness::Little` (else `FormatError::Corrupt { reason: "unsupported arrow_schema_ipc endianness" }`).
     8. Walk `fb_schema.fields()` (`None -> FormatError::Corrupt { reason: "arrow_schema_ipc missing fields" }`; `c_fields.len() > MAX_LOGICAL_COLUMNS -> FormatError::BoundsExceeded { reason: "schema column count exceeds MAX_LOGICAL_COLUMNS" }`) with `remaining_nodes = IPC_SCHEMA_MAX_WALK_NODES` and `remaining_meta = IPC_MAX_METADATA_ENTRIES`:
        - Helper `fb_field_to_arrow(fb_field: arrow_ipc::Field<'_>, max_depth: usize, remaining_nodes: &mut usize, remaining_meta: &mut usize) -> Result<Field, FormatError>`:
          * Decrement `remaining_nodes` (`FormatError::BoundsExceeded` at 0); check `max_depth > 0` (`FormatError::BoundsExceeded` at 0).
          * Extract `name = fb_field.name().unwrap_or_default()` (matches Arrow `Schema.fbs` optional `name` on list/map items; `arrow_schema_to_format` still rejects empty top-level/`Struct` names below).
          * Decode base data type via `fb_field_data_type(fb_field, max_depth - 1, remaining_nodes, remaining_meta)?` covering every `arrow_ipc::Type::*` variant with **zero `.unwrap()` / zero `panic!()`**:
            - `Null`, `Bool`, `Int` (`type_as_int()`, match `(8|16|32|64, true|false)`), `Binary`, `BinaryView`, `LargeBinary`, `Utf8`, `Utf8View`, `LargeUtf8`, `FixedSizeBinary` (`type_as_fixed_size_binary()`), `FloatingPoint` (`HALF|SINGLE|DOUBLE`), `Date` (`DAY|MILLISECOND`), `Time` (`(32, SECOND|MILLISECOND) | (64, MICROSECOND|NANOSECOND)`), `Timestamp` (`SECOND|MILLISECOND|MICROSECOND|NANOSECOND`, `timezone().filter(|s| !s.is_empty()).map(Arc::from)` — canonicalizing any raw `""` to `None`), `Interval` (`YEAR_MONTH|DAY_TIME|MONTH_DAY_NANO`), `Duration` (`SECOND|MILLISECOND|MICROSECOND|NANOSECOND`), `Decimal` (`type_as_decimal()`, check `precision` `u8::try_from`, `scale` `i8::try_from`, match `bitWidth()` `32|64|128|256`), `List` (`children.len() == 1`), `LargeList` (`len == 1`), `FixedSizeList` (`len == 1` + `type_as_fixed_size_list()`), `Struct_` (`fb_field.children()` `None` decodes to `Fields::empty()`, `Some(c)` walks all children), `RunEndEncoded` (`len == 2`), `Map` (`len == 1` + `type_as_map()`).
            - `Union` / `ListView` / `LargeListView` -> `Err(FormatError::UnsupportedType { .. })`.
            - Any missing table, wrong child count, unknown enum discriminant, or `Type::NONE` -> `Err(FormatError::Corrupt { .. })`.
          * If `let Some(dict) = fb_field.dictionary()`: require `dict.dictionaryKind() == arrow_ipc::DictionaryKind::DenseArray` (else `FormatError::Corrupt`), require `let Some(int) = dict.indexType()`, match `(int.bitWidth(), int.is_signed())` to `Int8..64`/`UInt8..64` (else `FormatError::Corrupt`), construct `Field::new(name, DataType::Dictionary(Box::new(idx_dt), Box::new(val_dt)), fb_field.nullable()).with_dict_is_ordered(dict.isOrdered())` (NEVER deprecated `Field::new_dict`!). Else `Field::new(name, val_dt, fb_field.nullable())`.
          * Parse `custom_metadata()` (decrementing `remaining_meta` per entry -> `FormatError::BoundsExceeded`; require both `key()` and `value()` present, else `FormatError::Corrupt`).
        - Parse top-level `fb_schema.custom_metadata()` with the same `remaining_meta` budget.
        - Validate the decoded `Schema` via `arrow_schema_to_format(&schema)`: preserve `FormatError::UnsupportedType { .. }` and `FormatError::BoundsExceeded { .. }`, and map any `FormatError::InvalidBatch` / `SchemaMismatch` to `FormatError::Corrupt { reason: "invalid schema in arrow_schema_ipc" }` (unambiguous: untrusted bytes from disk never return `InvalidBatch`).
   - `validate_arrow_schema_compat(arrow_schema, format_schema)`:
     * Convert `let derived = arrow_schema_to_format(arrow_schema).map_err(|e| match e { FormatError::UnsupportedType { .. } | FormatError::BoundsExceeded { .. } => e, _ => FormatError::Corrupt { reason: "arrow_schema_ipc incompatible with file schema" } })?;`.
     * If `derived != *format_schema`, return `Err(FormatError::Corrupt { reason: "arrow_schema_ipc does not match file FormatSchema" })`.
   - `project_arrow_schema(arrow_schema, projection, field_paths)`:
     * Mirror `crates/format/src/reader/meta.rs` (`SelectNode::{All, Partial}` + `mark_path_in_select_tree`, lines 1895–1969) verbatim on Arrow `Fields`:
       - Helper `peel_arrow_struct_fields(dt: &DataType) -> Option<&Fields>` peels any chain of `DataType::List(f) | DataType::LargeList(f) | DataType::Dictionary(_, inner) | DataType::RunEndEncoded(_, f)` until reaching `DataType::Struct(fields)` (returning `None` otherwise).
       - For EVERY `(col_name, paths)` entry in `field_paths` (even if that column is excluded by `projection`, matching `resolve_field_paths_and_proj_schema`!): look up `col_name` in `arrow_schema` (`SchemaMismatch` if missing), require `peel_arrow_struct_fields(field.data_type()).is_some()` (`SchemaMismatch` otherwise), require `!paths.is_empty()` (`SchemaMismatch`), reject empty/leading-dot/trailing-dot/`..` paths (`SchemaMismatch`), and mark each path using exact-match-first (`f.name() == rem`) then `rem.strip_prefix(f.name()).and_then(|r| r.strip_prefix('.'))` backtracking on `SchemaMismatch`, validating child paths even when the parent node is already `SelectNode::All`!
       - Helper `prune_arrow_data_type(dt: &DataType, node: &SelectNode) -> DataType` recursively rebuilds `Struct` (keeping selected child `FieldRef`s in original order) and re-wraps any peeled `List`/`LargeList`/`Dictionary`/`RunEndEncoded` wrappers while preserving every `Field`'s name, nullability, metadata, and `dict_is_ordered`!
     * Apply `projection`: `None` -> `0..arrow_schema.fields().len()`, `Some(indices)` -> verify `indices.len() <= MAX_LOGICAL_COLUMNS` (`FormatError::BoundsExceeded { reason: "projected column count exceeds MAX_LOGICAL_COLUMNS" }`) and every index `< arrow_schema.fields().len()` (`FormatError::InvalidBatch { reason: "projection index out of bounds" }`), map each index to its (optionally pruned, preserving outer `Field` name/nullability/metadata/`dict_is_ordered`) `FieldRef`, preserve `arrow_schema.metadata().clone()`, and return `Ok(Arc::new(Schema::new_with_metadata(proj_fields, arrow_schema.metadata().clone())))`.
4. **`crates/format/src/arrow/mod.rs` & `crates/format/src/lib.rs`:**
   - In `crates/format/src/arrow/mod.rs`: `mod schema; pub use schema::{arrow_schema_to_format, decode_arrow_schema_ipc, encode_arrow_schema_ipc, format_schema_to_arrow, project_arrow_schema, validate_arrow_schema_compat};` (consistent private submodules + `pub use` across all 3 phases!).
   - In `crates/format/src/lib.rs`: declare `#[cfg(feature = "arrow")] pub mod arrow;` and re-export all 6 functions under `#[cfg(feature = "arrow")]`.
5. **`justfile`:**
   - In `check-format-boundary`:
     * Assert `cli_tree` (default-feature `cetra-cli`) pulls zero `^(arrow|flatbuffers)(-|$)`.
     * Assert `native_tree` (default-feature `cetra-format`) pulls zero `^(arrow|flatbuffers)(-|$)`.
     * Run `arrow_tree=$(cargo tree --locked -p cetra-format --features arrow --edges normal --prefix none)` on its own line and assert zero `^(arrow|parquet)$` (never umbrella `arrow` or `parquet`).
   - In `check-format-msrv`:
     * Add `RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --features arrow --lib --tests`
     * Add `RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --no-default-features --features arrow --lib`
     * Add `RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --features arrow,object_store --lib --tests`
     * Add `RUSTFLAGS="" cargo +1.88.0 check --locked --target wasm32-unknown-unknown -p cetra-format --no-default-features --features arrow --lib`
   - In `check-format-wasm`:
     * Add `RUSTFLAGS="-D warnings" cargo check --locked --target wasm32-unknown-unknown -p cetra-format --no-default-features --features arrow --lib`
     * Add `RUSTFLAGS="-D warnings" cargo check --locked -p cetra-format --no-default-features --features arrow --lib`

### Tests
- `error::tests::error_classification_is_store_and_is_corrupt` (`crates/format/src/error.rs`): asserts `FormatError::UnsupportedType` has `!is_store_error()` and `!is_corrupt()`.
- `crates/storage/src/error.rs` `source_label` test: asserts `FormatError::UnsupportedType { reason: "..." }` returns that reason.
- `arrow::schema::tests::arrow_schema_full_v1_type_matrix_and_ipc_round_trip`:
  - Builds an Arrow `Schema` containing ALL 38 supported `DataType` variants (including `Float16`, `Decimal32(9, 2)`, `Decimal64(18, 4)`, `Decimal128(38, -5)`, `Decimal256(76, 10)`, `Timestamp(_, None)`, `Timestamp(_, Some("UTC"))`, `Interval(YearMonth|DayTime|MonthDayNano)`, `LargeUtf8`, `Utf8View`, `LargeBinary`, `BinaryView`, `LargeList`, `FixedSizeList`, `Map` with custom `"entries"`/`"keys"`/`"values"` & `keys_sorted = true`, 0-field `Struct`, recursive `List<Struct<role, content, tool_calls: List<Struct<name, args>>>>`, `Dictionary(Int8/UInt16/Int32, Utf8/LargeUtf8)` with `dict_is_ordered = true`, `RunEndEncoded(Int16/Int32/Int64, Utf8)` with outer `nullable = false` + `v_field.nullable = true` AND another with outer `false` + `v_field.nullable = false` + custom child names/metadata, extension-type field metadata & schema metadata).
  - Verifies `arrow_schema_to_format` produces exact `PhysicalType`s (`Decimal32`/`64` widened to `Decimal128`; REE outer `false` + `v_field.nullable = true` maps to `FormatField::nullable == true`, while outer `false` + `v_field.nullable = false` maps to `false`).
  - Verifies `Timestamp(u, Some(""))` passes `arrow_schema_to_format` (maps to `tz: None`), `encode_arrow_schema_ipc`, and `validate_arrow_schema_compat` (treated equivalent to `Timestamp(u, None)`), and IPC round-trip decodes cleanly as `Timestamp(u, None)`.
  - Verifies `encode_arrow_schema_ipc` produces 8-byte-aligned encapsulated bytes (`[0xFF; 4]`, exact length) that BOTH `decode_arrow_schema_ipc` AND `arrow_ipc::convert::try_schema_from_ipc_buffer` decode identically to the original `Schema`, AND explicitly asserts `decoded.field_with_name(...).unwrap().dict_is_ordered() == Some(true)` (since `Field::eq` ignores `dict_is_ordered`!).
  - Verifies a valid `MAX_NESTING_DEPTH = 8` nested `Map` schema round-trips cleanly through `encode_arrow_schema_ipc` -> `decode_arrow_schema_ipc`!
  - Verifies `validate_arrow_schema_compat` succeeds on the original schema and fails with `FormatError::Corrupt` on mismatched column count, name, nullability, decimal precision/scale, or physical type.
  - Verifies `format_schema_to_arrow` synthesizes a valid canonical Arrow `Schema` that round-trips cleanly through `arrow_schema_to_format` and `validate_arrow_schema_compat`.
- `arrow::schema::tests::arrow_schema_rejects_unsupported_and_malformed_ipc_without_panicking`:
  - `Union`, `ListView`, `LargeListView`, nested `Dictionary(_, Dictionary(..))`, nested `RunEndEncoded(_, Dictionary(..))` -> `Err(FormatError::UnsupportedType { .. })`.
  - Duplicate top-level column names, empty names, `Decimal32(10, 0)`, `Decimal32(5, -6)`, `FixedSizeBinary(0)`, `FixedSizeList(_, 0)`, `Time32(Nanosecond)`, `Timestamp(_, Some("x".repeat(257)))`, nesting depth `> MAX_NESTING_DEPTH`, `> IPC_MAX_METADATA_ENTRIES` on encode -> `Err(FormatError::InvalidBatch | BoundsExceeded)`.
  - Malformed / adversarial `decode_arrow_schema_ipc` inputs (empty, `< 8 B`, wrong continuation marker, negative length, length != `bytes.len() - 8`, `> MAX_ARROW_SCHEMA_BYTES`, random/truncated FlatBuffer bytes, non-Schema `MessageHeader`, `bodyLength != 0`, `Endianness::Big`, crafted FlatBuffer with `timezone = ""` normalizing cleanly to `None`, crafted FlatBuffer `Field` missing `type_as_int()` / missing `children` / wrong child count / unknown `Type` discriminant / unknown `DictionaryKind`, crafted FlatBuffer DAG reusing one `Struct` table across nested levels exceeding `IPC_SCHEMA_MAX_WALK_NODES` or `max_apparent_size`) -> ALL return `Err(FormatError::Corrupt | BoundsExceeded | UnsupportedType)` (except raw `timezone = ""` which normalizes to `Ok`) with **zero panics**!
- `arrow::schema::tests::project_arrow_schema_projection_and_field_paths`:
  - Verifies `projection: None`, reordered `Some(&[2, 0])`, empty `Some(&[])`, OOB index -> `InvalidBatch`.
  - Verifies `field_paths` pruning nested `List<Struct<role, content: Utf8View, tool_calls: List<Struct<id, args>>>>` preserving `Utf8View` and field metadata, dotted struct field names (e.g. `"http.status_code"` alongside `"http"` struct), overlapping valid paths `["tool_calls", "tool_calls.id"]` (keeps full `tool_calls`) vs overlapping invalid path `["tool_calls", "tool_calls.missing"]` -> `Err(SchemaMismatch)`, `Dictionary`/`RunEndEncoded`-wrapped `Struct`, `field_paths` referencing a column excluded by `projection` (still validated!), and invalid column / invalid nested path / empty path -> `SchemaMismatch`.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --all-features --no-fail-fast`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --no-fail-fast`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-storage --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`
- `just deny-policy` (or `cargo deny --offline check bans licenses sources`)

### Commit
`feat(format): add optional arrow feature, FormatError::UnsupportedType, and panic-safe Arrow schema/IPC mapping`

---

## Phase 2d-1.2 — Arrow `RecordBatch` → `DecodedBatch` Converter (`arrow/to_format.rs`)

**Goal:** Implement `record_batch_to_decoded_batch` converting any Arrow `RecordBatch` across all 38 supported `v1` Arrow `DataType` variants (including sliced arrays, `Decimal32`/`Decimal64` widening, `Dictionary`, `RunEndEncoded`, `Map`/`MapUtf8` including dictionary/REE map children, and recursive `Struct`/`List<Struct>`) into a validated `DecodedBatch` with 32-bit `wasm32`-safe integer conversions.

### Edit
- `crates/format/src/arrow/to_format.rs` *(new)*
- `crates/format/src/arrow/mod.rs` (declare `mod to_format;` and `pub use to_format::record_batch_to_decoded_batch;`)
- `crates/format/src/lib.rs` (re-export `record_batch_to_decoded_batch` under `#[cfg(feature = "arrow")]`)

### Contracts

```rust
// crates/format/src/arrow/to_format.rs:
use std::sync::Arc;
use arrow_array::RecordBatch;
use crate::column::DecodedBatch;
use crate::error::FormatError;
use crate::types::FormatSchema;

/// Converts an Arrow [`RecordBatch`] into a validated [`DecodedBatch`] matching `format_schema`.
///
/// - Validates schema compatibility via `arrow_schema_to_format(batch.schema().as_ref())? == **format_schema`
///   (returning `FormatError::SchemaMismatch` / `UnsupportedType` / `InvalidBatch` / `BoundsExceeded` on mismatch).
/// - Handles arbitrary non-zero Arrow array slices (`arr.offset() != 0`) across all types.
/// - Preserves Arrow `Dictionary` as `DecodedColumn::Dict` and `RunEndEncoded` as `DecodedColumn::Rle`.
/// - Emits `DecodedFlat::Utf8Raw` for strings (already UTF-8 validated by Arrow) and canonical
///   `DecodedFlat::MapUtf8` when `PhysicalType::is_map_utf8()`.
pub fn record_batch_to_decoded_batch(
    batch: &RecordBatch,
    format_schema: &Arc<FormatSchema>,
) -> Result<DecodedBatch, FormatError>;
```

### Steps
1. **Schema & bitmap helpers in `crates/format/src/arrow/to_format.rs`:**
   - Validate `arrow_schema_to_format(batch.schema_ref().as_ref())? == **format_schema` (return `FormatError::SchemaMismatch { reason: "record batch schema does not match FormatSchema" }` on inequality, propagating `UnsupportedType` / `InvalidBatch` / `BoundsExceeded` directly; `schema_ref()` avoids cloning `Arc<Schema>`).
   - Helper `boolean_buffer_to_bitmap(buf: &BooleanBuffer) -> Result<Bitmap, FormatError>`:
     * Pack `u64` words via `let chunks = buf.bit_chunks();` collecting `let mut words: Vec<u64> = chunks.iter().collect(); if chunks.remainder_len() > 0 { words.push(chunks.remainder_bits()); }` (**NEVER** `chunks.iter_padded()`, which appends an extra zero word when `len % 64 == 0`!), mask trailing bits above `buf.len()`, and call `Bitmap::from_words(words, buf.len())`.
   - Helper `null_buffer_to_bitmap(nulls: Option<&NullBuffer>, len: usize) -> Result<Option<Bitmap>, FormatError>`:
     * Match `nulls`:
       - `None` => `Ok(None)`
       - `Some(n)` if `n.len() != len` => `Err(FormatError::InvalidBatch { reason: "null buffer length mismatch" })`
       - `Some(n)` if `n.null_count() == 0` => `Ok(None)`
       - `Some(n)` => `Ok(Some(boolean_buffer_to_bitmap(n.inner())?))`
2. **Implement recursive `arrow_array_to_decoded_column(array: &dyn Array, expected: &PhysicalType) -> Result<DecodedColumn, FormatError>`:**
   - **Check `Dictionary` & `RunEndEncoded` first:**
     * `DataType::Dictionary(k_dt, _)`: dispatch over the 8 integer key types (`Int8Type`..`Int64Type`, `UInt8Type`..`UInt64Type`) via generic helper `dict_array_to_decoded<K: ArrowDictionaryKeyType>(arr: &DictionaryArray<K>, expected: &PhysicalType) -> Result<DecodedColumn, FormatError> where K::Native: Into<i128>`:
       - Convert `arr.values().as_ref()` to `DecodedFlatColumn` via `arrow_array_to_flat_column(arr.values().as_ref(), expected)?`.
       - Extract `nulls = null_buffer_to_bitmap(arr.nulls(), arr.len())?`.
       - Build `codes: Vec<u32>` of length `arr.len()` (**32-bit `wasm32`-safe — never `.as_usize()` on `i64`/`u64`!**): for each row `i`, if `arr.is_null(i)` push `0`; else `let k: i128 = arr.keys().value(i).into();` (`if k < 0` -> `Err(FormatError::InvalidBatch { reason: "negative dictionary key" })`, `let code = u32::try_from(k).map_err(|_| FormatError::Overflow { reason: "dictionary key exceeds u32::MAX" })?`, verify `(code as usize) < values.len()` -> `InvalidBatch`, push `code`).
       - Return `Ok(DecodedColumn::Dict(DecodedDictColumn::try_new(Arc::new(values), codes, nulls)?))`.
     * `DataType::RunEndEncoded(_, _)`: dispatch over `Int16Type`, `Int32Type`, `Int64Type` via generic helper `run_array_to_decoded<R: RunEndIndexType>(arr: &RunArray<R>, expected: &PhysicalType) -> Result<DecodedColumn, FormatError> where R::Native: Into<i64>`:
       - If `arr.is_empty()`: return `Ok(DecodedColumn::Rle(DecodedRleColumn::try_new(Arc::new(DecodedFlatColumn::empty(expected)), Vec::new())?))`.
       - Use `let start_phys = arr.get_start_physical_index(); let end_phys = arr.get_end_physical_index();`:
         * Slice `arr.values().slice(start_phys, end_phys - start_phys + 1)` and convert via `arrow_array_to_flat_column(..., expected)?`.
         * For each physical run `p` in `start_phys..=end_phys`: `let raw: i64 = arr.run_ends().values()[p].into();` (**`wasm32`-safe — never `.as_usize()`!**), require `raw > 0` (`InvalidBatch`), compute `let logical_end_u64 = (raw as u64).saturating_sub(arr.offset() as u64).min(arr.len() as u64);`, convert via `u32::try_from(logical_end_u64).map_err(|_| FormatError::Overflow { reason: "rle run_end exceeds u32::MAX" })?`, and push to `run_ends`.
       - Return `Ok(DecodedColumn::Rle(DecodedRleColumn::try_new(Arc::new(values), run_ends)?))`.
     * All other types: `Ok(DecodedColumn::Flat(arrow_array_to_flat_column(array, expected)?))`.
3. **Implement `arrow_array_to_flat_column(array: &dyn Array, expected: &PhysicalType) -> Result<DecodedFlatColumn, FormatError>`:**
   - Extract `nulls = null_buffer_to_bitmap(array.nulls(), array.len())?`.
   - Convert every physical type cleanly (all downcasts checked with `.ok_or(FormatError::InvalidBatch { .. })?` — zero `unwrap()`!):
     * `Null` -> `DecodedFlat::Null(array.len())` (pass `None` for `nulls`).
     * `Boolean` -> `DecodedFlat::Bool(boolean_buffer_to_bitmap(arr.values())?)`.
     * `Int8..64`, `UInt8..64`, `Float32`, `Float64`, `Date32`, `Date64`, `Time32`, `Time64`, `Timestamp` (using `expected`'s canonicalized `tz`), `Duration` -> `arr.values().to_vec()`.
     * `Float16` -> `arr.values().iter().map(|v| v.to_bits()).collect::<Vec<u16>>()`.
     * `Decimal32(p, s)` / `Decimal64(p, s)` -> `arr.values().iter().map(|&v| i128::from(v)).collect::<Vec<i128>>()` into `DecodedFlat::Decimal128 { values, precision: p, scale: s }`.
     * `Decimal128(p, s)` -> `arr.values().to_vec()` into `DecodedFlat::Decimal128`.
     * `Decimal256(p, s)` -> `arr.values().iter().map(|v| v.to_le_bytes()).collect()` into `DecodedFlat::Decimal256`.
     * `Interval(YearMonth)` -> `Interval { months: v, days: 0, nanos: 0 }`; `Interval(DayTime)` -> `Interval { months: 0, days: v.days, nanos: i64::from(v.milliseconds) * 1_000_000 }`; `Interval(MonthDayNano)` -> `Interval { months: v.months, days: v.days, nanos: v.nanoseconds }`.
     * `Utf8` / `LargeUtf8` -> **32-bit `wasm32`-safe rebasing**: extract `base = offsets.first().copied().ok_or(FormatError::InvalidBatch { reason: "empty string offsets" })?` and `last = offsets.last().copied().ok_or(FormatError::InvalidBatch { reason: "empty string offsets" })?`, require `base >= 0 && last >= base` (`InvalidBatch`), compute `base_usize = usize::try_from(base)` / `last_usize = usize::try_from(last)` (`Overflow`), for each offset `o` check `if o < base { return Err(FormatError::InvalidBatch { reason: "non-monotonic string offset" }); }` then `u32::try_from(o - base)` (`Overflow`), check `arr.value_data().get(base_usize..last_usize)` (`InvalidBatch`), build `RawUtf8Buffer::try_new(rebased_offsets, bytes)?` -> `DecodedFlat::Utf8Raw`.
     * `Utf8View` -> iterate `0..arr.len()`: for null rows push current byte len, for valid rows append `arr.value(i).as_bytes()` checking `u32` overflow, build `RawUtf8Buffer::try_new` -> `DecodedFlat::Utf8Raw`.
     * `Binary` / `LargeBinary` / `BinaryView` -> identical to `Utf8`/`LargeUtf8`/`Utf8View`, producing `BinaryBuffer::try_new` -> `DecodedFlat::Binary`.
     * `FixedSizeBinary(w)` -> (`FixedSizeBinaryArray::slice` pre-slices `value_data` and keeps `offset() == 0`; use `start = arr.offset().checked_mul(w_usize)`, `end = start.checked_add(arr.len().checked_mul(w_usize))` with checked `.get(start..end)` -> `InvalidBatch`), build `FixedBinaryBuffer::try_new(w as u32, bytes)?` -> `DecodedFlat::FixedSizeBinary`.
     * `List` / `LargeList` -> `wasm32`-safe rebase (`usize::try_from(base)`, `usize::try_from(last - base)`, checking `o < base` -> `InvalidBatch` before `u32::try_from(o - base)` -> `Overflow`), verify `base_usize.checked_add(child_len).is_some_and(|e| e <= arr.values().len())` (`InvalidBatch`), slice `arr.values().slice(base_usize, child_len)`, recurse `arrow_array_to_decoded_column`, return `DecodedFlat::List`.
     * `FixedSizeList(_, n)` -> (`FixedSizeListArray::slice` pre-slices `values` with `offset() == 0`; compute `start = arr.offset().checked_mul(n)`, `child_len = arr.len().checked_mul(n)`, verify `start.checked_add(child_len).is_some_and(|e| e <= arr.values().len())` -> `InvalidBatch`, then `arr.values().slice(start, child_len)`), recurse `arrow_array_to_decoded_column`, return `DecodedFlat::FixedSizeList`.
     * `Map(_, _)` -> verify `arr.entries().null_count() == 0` (`FormatError::InvalidBatch { reason: "map entries struct cannot contain nulls" }`), `wasm32`-safe rebase of `arr.offsets()` (checking `o < base` -> `InvalidBatch` before `u32::try_from(o - base)` -> `Overflow`), verify `base_usize.checked_add(entry_count).is_some_and(|e| e <= arr.keys().len() && e <= arr.values().len())` (`InvalidBatch`), slice `keys = arr.keys().slice(base_usize, entry_count)` and `values = arr.values().slice(base_usize, entry_count)`:
       - If `expected.is_map_utf8()`: convert `keys` and `values` via `arrow_array_to_decoded_column(..., &PhysicalType::Utf8)?` (handles flat `Utf8`/`LargeUtf8`/`Utf8View` zero-extra-copy AND `Dictionary`/`RunEndEncoded` map keys/values seamlessly!), materialize only if non-`Flat`, verify `!keys_flat.has_nulls()` (`FormatError::InvalidBatch { reason: "map keys cannot contain nulls" }`), extract `(key_buf, _)` and `(val_buf, val_nulls)` via `into_parts()` (using existing `Utf8Buffer::into_raw()` if `DecodedFlat::Utf8`), construct `MapUtf8Buffer::try_new(rebased_offsets, key_buf, val_buf, val_nulls)?` -> `DecodedFlat::MapUtf8(Box::new(...))`.
       - Otherwise: recurse `arrow_array_to_decoded_column` on `keys` and `values` -> `DecodedFlat::Map`.
     * `Struct(_)` -> convert each child column (`arr.columns()` are already sliced by `StructArray::slice`) via `arrow_array_to_decoded_column`, return `DecodedFlat::Struct { fields, columns, row_count: arr.len() }`.
     * Wrap in `DecodedFlatColumn::try_new(flat, nulls)`.
4. **Build `DecodedBatch`:**
   - `DecodedBatch::try_new_all(Arc::clone(format_schema), cols, batch.num_rows())`.
5. **Re-export in `arrow/mod.rs` and `lib.rs`.**

### Tests
- `arrow::to_format::tests::record_batch_to_decoded_batch_all_v1_types_and_slices`:
  - Converts a multi-row `RecordBatch` containing ALL 38 supported Arrow `DataType` variants (with nulls, empty strings/lists/maps, 0-field struct, nullable parent struct with non-nullable child, `Decimal32`/`64`/`128`/`256`, `Float16`, all 3 `Interval` units, `Utf8View`/`LargeUtf8`/`BinaryView`/`LargeBinary`/`LargeList`, `Map<Utf8, Utf8, nullable>` -> `DecodedFlat::MapUtf8`, `Map<Dictionary(Int8, Utf8), RunEndEncoded(Int32, Utf8), nullable>` -> `DecodedFlat::MapUtf8`, `Map<Utf8, Utf8, non-null>` -> `DecodedFlat::Map`, `Map<Int32, List<Utf8>>`, `Dictionary(Int8/Int32, Utf8/LargeUtf8)` with null key slots, `RunEndEncoded(Int16/Int32/Int64, Utf8)` with null runs).
  - Verifies exact decoded values, null masks, `DecodedColumn::Dict` preservation, `DecodedColumn::Rle` preservation, and `DecodedFlat::MapUtf8` canonicalization.
  - Slices the `RecordBatch` with `batch.slice(2, 5)` (non-zero offset!) and verifies EVERY column — especially `Boolean` (including `len % 64 == 0` and non-aligned offsets!), `FixedSizeBinary`, `FixedSizeList`, `List`/`LargeList`, `Map`/`MapUtf8`, `Struct`, `Dictionary`, and `RunEndEncoded` — converts to the exact expected sliced rows!
  - Verifies 0-row `RecordBatch` and 0-column `RecordBatch` (with `row_count = 7`).
  - Verifies safe-Rust constructible error paths: schema mismatch -> `SchemaMismatch`, `Union`/`ListView`/`LargeListView` -> `UnsupportedType`, non-nullable `FormatSchema` column receiving a `DictionaryArray` with an active key referencing a null in `values()` -> `InvalidBatch`, non-nullable `FormatSchema` column receiving a `RunArray` (constructed safely via `ArrayData::builder(DataType::RunEndEncoded(r_field, Field::new("values", Utf8, false)))...build()`, since `RunArray::try_new` hardcodes `values` nullable = `true`) with a null in `values()` -> `InvalidBatch`, and a `Map` schema with nullable key field (constructed safely via `RecordBatch::new_empty(schema)`) -> `InvalidBatch`.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --all-features --no-fail-fast`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`feat(format): add Arrow RecordBatch to DecodedBatch converter`

---

## Phase 2d-1.3 — Zero-Copy `DecodedBatch` → Arrow `RecordBatch` Converter (`arrow/to_arrow.rs`)

**Goal:** Implement safe zero-copy `decoded_batch_to_record_batch` converting any `DecodedBatch` (including non-`All` `Selection`, `Flat`/`Const`/`Dict`/`Rle`, `Utf8Raw` single-pass UTF-8 validation, `Decimal32`/`Decimal64` lossless narrowing, `MapUtf8`/`Map` including dictionary/REE children, and recursive `Struct`/`List<Struct>`) into an Arrow `RecordBatch` matching `target_schema`.

### Edit
- `crates/format/src/arrow/schema.rs` (extract `pub(super) fn arrow_schema_to_format_inner(schema: &Schema, allow_duplicate_top_level: bool) -> Result<FormatSchema, FormatError>`; `arrow_schema_to_format` delegates with `false`)
- `crates/format/src/arrow/to_arrow.rs` *(new)*
- `crates/format/src/arrow/mod.rs` (declare `mod to_arrow;` and `pub use to_arrow::decoded_batch_to_record_batch;`)
- `crates/format/src/lib.rs` (re-export `decoded_batch_to_record_batch` under `#[cfg(feature = "arrow")]`)

### Contracts

```rust
// crates/format/src/arrow/to_arrow.rs:
use arrow_array::RecordBatch;
use arrow_schema::SchemaRef;
use crate::column::DecodedBatch;
use crate::error::FormatError;

/// Converts a [`DecodedBatch`] into an Arrow [`RecordBatch`] conforming to `target_schema`.
///
/// - Compacts `Selection::Mask` / `Selection::Indices` via `batch.compact()?`; when
///   `Selection::All`, moves owned column buffers zero-copy via `Arc::try_unwrap` + `Buffer::from_vec`.
/// - Performs single-pass safe UTF-8 validation on `DecodedFlat::Utf8Raw` via `StringArray::try_new`
///   (mapping UTF-8 errors to `FormatError::InvalidUtf8`).
/// - Restores Arrow logical types specified by `target_schema` (`Decimal32`/`Decimal64`,
///   `Utf8View`/`LargeUtf8`, `BinaryView`/`LargeBinary`, `LargeList`, `Interval(YearMonth|DayTime)`,
///   `Dictionary(K, V)`, `RunEndEncoded(R, V)`, custom `Map`/`List`/`Struct` field names & metadata).
pub fn decoded_batch_to_record_batch(
    batch: DecodedBatch,
    target_schema: &SchemaRef,
) -> Result<RecordBatch, FormatError>;
```

### Steps
1. **Duplicate-projection validation, selection compaction, & zero-copy helpers in `crates/format/src/arrow/schema.rs` & `crates/format/src/arrow/to_arrow.rs`:**
   - In `crates/format/src/arrow/schema.rs`: factor `arrow_schema_to_format`'s body into `pub(super) fn arrow_schema_to_format_inner(schema: &Schema, allow_duplicate_top_level: bool) -> Result<FormatSchema, FormatError>` (skipping only the top-level duplicate-name check when `allow_duplicate_top_level == true`, so `project_arrow_schema(..., Some(&[0, 0]), ...)` projected schemas work seamlessly with `decoded_batch_to_record_batch`, while `arrow_schema_to_format`, IPC, and `record_batch_to_decoded_batch` keep rejecting duplicate top-level names!).
   - In `decoded_batch_to_record_batch`: validate `arrow_schema_to_format_inner(target_schema.as_ref(), true)? == **batch.schema()` (return `FormatError::SchemaMismatch { reason: "target Arrow schema does not match DecodedBatch schema" }` on mismatch).
   - If `!batch.selection().is_all(batch.raw_len())`, replace `batch = batch.compact()?;`.
   - Decompose `let (_schema, cols, row_count, _sel) = batch.into_parts();` and unwrap each column `Arc` zero-copy when sole owner via `Arc::unwrap_or_clone(arc)` (use `Arc::unwrap_or_clone` for `values_arc` inside `DecodedDictColumn::into_parts()` and `DecodedRleColumn::into_parts()` too so owned buffers move zero-copy!).
   - If `cols.is_empty()`: return `RecordBatch::try_new_with_options(Arc::clone(target_schema), Vec::new(), &RecordBatchOptions::new().with_row_count(Some(row_count))).map_err(|_| FormatError::InvalidBatch { reason: "failed to construct empty-column RecordBatch" })`.
   - **Zero-copy `bitmap_to_boolean_buffer(bm: Bitmap) -> BooleanBuffer`:**
     * `let len = bm.len();`
     * `#[cfg(target_endian = "little")]` `{ let buf = Buffer::from_vec(bm.into_words()); BooleanBuffer::new(buf, 0, len) }`
     * `#[cfg(not(target_endian = "little"))]` `{ let buf = Buffer::from_vec(bm.to_bytes()); BooleanBuffer::new(buf, 0, len) }`
   - `bitmap_to_null_buffer(nulls: Option<Bitmap>) -> Option<NullBuffer>`: `nulls.filter(|bm| !bm.all_ones()).map(|bm| NullBuffer::new(bitmap_to_boolean_buffer(bm)))` (**CRITICAL:** always return `None` when 0 rows are null — in `arrow-array 59.3.3`, `DictionaryArray::is_nullable()` checks `self.nulls().is_some()` even when `null_count() == 0`, which makes `ListArray::try_new` reject non-nullable `List<Dictionary>` items if an all-ones `NullBuffer` is attached!).
   - **Zero-copy `u32_offsets_to_i32(offsets: Vec<u32>) -> Result<OffsetBuffer<i32>, FormatError>`:**
     * Validate `!offsets.is_empty()` and `offsets.windows(2).all(|w| w[0] <= w[1])` (`FormatError::InvalidBatch { reason: "invalid monotonic offsets" }`).
     * Verify `offsets.last().copied().unwrap_or(0) <= i32::MAX as u32` (else `FormatError::Overflow { reason: "offset exceeds i32::MAX for 32-bit Arrow offsets" }`).
     * `let len = offsets.len(); let buf = Buffer::from_vec(offsets); let scalar = ScalarBuffer::<i32>::new(buf, 0, len); Ok(OffsetBuffer::new(scalar))` (`OffsetBuffer::new` is guaranteed panic-free after the checks above; `OffsetBuffer::try_new` does not exist in `arrow-buffer 59.3.3`!).
   - **`u32_offsets_to_i64(offsets: Vec<u32>) -> Result<OffsetBuffer<i64>, FormatError>`:**
     * Validate `!offsets.is_empty()` and `offsets.windows(2).all(|w| w[0] <= w[1])` (`InvalidBatch`), widen `offsets.into_iter().map(i64::from).collect::<Vec<i64>>()`, return `Ok(OffsetBuffer::new(ScalarBuffer::from(wide)))`.
2. **Implement `decoded_column_to_arrow(col: DecodedColumn, target_dt: &DataType) -> Result<ArrayRef, FormatError>`:**
   - **Target is `DataType::Dictionary(k_dt, v_dt)`:** (dispatch generic helper with `where K: ArrowDictionaryKeyType, K::Native: TryFrom<usize>`)
     * Compute `k_max_code: usize` (`i8::MAX as usize`, `u8::MAX as usize`, `i16::MAX as usize`, `u16::MAX as usize`, `i32::MAX as usize`, `u32::MAX as usize`, `usize::try_from(i64::MAX).unwrap_or(usize::MAX)` for `Int64Type`, `usize::MAX` for `UInt64Type`; `k_max_entries = k_max_code.saturating_add(1)`).
     * Match `col`:
       - `DecodedColumn::Dict(d)`: decompose `(values_arc, codes, nulls) = d.into_parts()`, unwrap/clone `values_flat`.
         * Fast path (when `!values_flat.has_nulls()` AND every active (non-null) `code` satisfies `(code as usize) <= k_max_code && (code as usize) < values_flat.len()`): convert `values_arr = decoded_flat_to_arrow(values_flat, v_dt)?`, and build `Vec<K::Native>` emitting `K::Native::default()` (`0`) on null slots (`nulls.as_ref().is_some_and(|bm| !bm.get(i))` — since `DecodedDictColumn::try_new` allows arbitrary dummy `u32` codes in null slots!) and `K::Native::try_from(code as usize)` on active slots, then `PrimitiveArray::<K>::new(ScalarBuffer::from(keys), bitmap_to_null_buffer(nulls))`!
         * Remap path (whenever `values_flat.has_nulls()` — including `DecodedFlat::Null(n)` or value-level nulls — OR for multi-batch `FileDict` where active codes exceed `k_max_code`): build keys + `NullBufferBuilder` (calling `.finish()` so `key_nulls` is **`None`** whenever 0 rows are null!). For each row `i`, compute `is_null = nulls.as_ref().is_some_and(|bm| !bm.get(i)) || values_flat.is_null(codes[i] as usize)`. Route null rows into `NullBufferBuilder::append_null()` (pushing `K::Native::default()` without allocating a dictionary slot!); for non-null active rows, call `append_non_null()` and map unique `codes[i]` in first-seen order to `new_idx = used_codes.len()`, converting via `K::Native::try_from(new_idx).map_err(|_| FormatError::Overflow { reason: "distinct dictionary values exceed key type capacity" })?` (and checking `used_codes.len() < k_max_entries` before pushing so capacity is enforced inside the loop before `try_from`!), extract `remapped_values = values_flat.take(&used_codes, None)?`, convert `values_arr = decoded_flat_to_arrow(remapped_values, v_dt)?`, and build `PrimitiveArray::<K>::new(ScalarBuffer::from(keys), key_nulls)`! (This guarantees `values_arr.is_nullable() == false` and exact `DictionaryArray::is_null` / `null_count` semantics even when `values_flat` had nulls!)
         * Return `DictionaryArray::<K>::try_new(keys, values_arr)`.
       - `DecodedColumn::Const { value, len }`:
         * If `len == 0`: empty `values_arr` (from `DecodedFlatColumn::empty(&value.data_type())`), empty `keys`.
         * Else if `matches!(value, ScalarValue::Null(_))`: empty `values_arr`, all-null `keys` of length `len`.
         * Else: 1-element `values_arr` (from `DecodedColumn::try_new_const(value, 1)?.materialize()?`), all-zero non-null `keys` of length `len` (zero value expansion!).
       - `DecodedColumn::Flat(_) | DecodedColumn::Rle(_)`: extract `f: DecodedFlatColumn` via `match col { DecodedColumn::Flat(f) => f, other => other.materialize()? }` (zero-copy for owned `Flat`!), `len = f.len()`.
         * If `len == 0`: empty `values_arr` + empty `keys`.
         * Fast path (ONLY when `len <= k_max_entries && !f.has_nulls()`!): convert `values_arr = decoded_flat_to_arrow(f, v_dt)?`, emit non-null keys `0..len` (`nulls = None`). (NEVER take this path when `f.has_nulls()`, because Arrow `DictionaryArray::is_null` checks only `keys.nulls()`, and `DecodedFlat::Null(len)` has `f.has_nulls() == true` even with `f.nulls() == None`!)
         * General deduplicating path (handles nulls, `DecodedFlat::Null(len)`, and `len > k_max_entries`):
           - Use `NullBufferBuilder` (calling `.finish()` so `key_nulls` is **`None`** whenever 0 rows are null!). Route every null row (`f.is_null(row)`) via `append_null()` (push key `0`, do not allocate a dictionary entry).
           - For active rows, call `append_non_null()` and deduplicate into `(first_indices: Vec<u32>, keys: Vec<K::Native>)`, converting `row` via `u32::try_from(row).map_err(|_| FormatError::Overflow { reason: "row index exceeds u32::MAX" })?`, checking `first_indices.len() < k_max_entries` before pushing each new distinct index, and mapping `K::Native::try_from(idx)` failure directly to `FormatError::Overflow { reason: "distinct dictionary values exceed key type capacity" }`:
             * Fast hash dedup for primitives (by bit pattern / bytes), `Utf8`, `Utf8Raw` (raw bytes slice — preserving later `InvalidUtf8` check!), `Binary`, and `FixedSizeBinary`.
             * General fallback for composite types (`List`, `FixedSizeList`, `Map`, `MapUtf8`, `Struct`) using `f.get_scalar(row)?` + `ScalarValue::semantic_eq` against seen unique scalars.
           - Extract `unique_flat = f.take(&first_indices, None)?`, convert `values_arr = decoded_flat_to_arrow(unique_flat, v_dt)?`, build `DictionaryArray::<K>::try_new(PrimitiveArray::<K>::new(ScalarBuffer::from(keys), key_nulls), values_arr)`.
   - **Target is `DataType::RunEndEncoded(r_field, v_field)`:** (dispatch generic helper with `where R: RunEndIndexType, R::Native: TryFrom<u32> + TryFrom<usize>`)
     * Helper `build_ree_array<R: RunEndIndexType>(r_field: &FieldRef, v_field: &FieldRef, run_ends: Vec<R::Native>, values: ArrayRef, logical_len: usize) -> Result<ArrayRef, FormatError>`:
       - Check `if !v_field.is_nullable() && values.logical_null_count() > 0 { return Err(FormatError::InvalidBatch { reason: "null value in non-nullable RunEndEncoded values field" }); }` (using `logical_null_count()`, NOT `null_count()`, because `NullArray::null_count()` is always `0` while `NullArray::logical_null_count() == self.len`, and `ArrayData::validate_nulls` does not enforce `!v_field.is_nullable()`!).
       - Build `run_ends_arr = PrimitiveArray::<R>::new(ScalarBuffer::from(run_ends), None)`.
       - Build via safe `ArrayData::builder(DataType::RunEndEncoded(Arc::clone(r_field), Arc::clone(v_field))).len(logical_len).add_child_data(run_ends_arr.into_data()).add_child_data(values.into_data()).build()` (preserves exact `r_field`/`v_field` names, nullability, and metadata with zero `unsafe`!), then `Ok(arrow_array::make_array(data))`.
     * Match `col`:
       - `DecodedColumn::Rle(rle)`: decompose `(values_arc, run_ends_u32) = rle.into_parts()`, convert `values_arr = decoded_flat_to_arrow(values_flat, v_field.data_type())?`, convert each `e` in `run_ends_u32` via `R::Native::try_from(e)` (`FormatError::Overflow` if `> R::MAX`), `logical_len = run_ends_u32.last().copied().unwrap_or(0) as usize`, call `build_ree_array`.
       - `DecodedColumn::Const { value, len }`: if `len == 0` -> empty `run_ends` & empty `values`; else single run `[R::Native::try_from(len)?]` + 1-element `values` (zero expansion!).
       - `DecodedColumn::Flat(_) | DecodedColumn::Dict(_)`: extract `flat` via `match col { DecodedColumn::Flat(f) => f, other => other.materialize()? }` (zero-copy for owned `Flat`!), `len = flat.len()`, if `len == 0` -> empty `run_ends` & empty `values`; else verify `R::Native::try_from(len)` (`FormatError::Overflow`), build 1-per-row runs `1..=len`, convert `values_arr`, call `build_ree_array`.
   - **All other target types:**
     * `DecodedColumn::Flat(f)` -> `decoded_flat_to_arrow(f, target_dt)`.
     * `DecodedColumn::Const { .. } | DecodedColumn::Dict(_) | DecodedColumn::Rle(_)` -> `decoded_flat_to_arrow(col.materialize()?, target_dt)`.
3. **Implement `decoded_flat_to_arrow(col: DecodedFlatColumn, target_dt: &DataType) -> Result<ArrayRef, FormatError>`:**
   - Decompose `(flat, nulls) = col.into_parts()`, convert `arrow_nulls = bitmap_to_null_buffer(nulls)`.
   - Zero-copy conversions for every `(flat, target_dt)` pair:
     * `Null(len)` -> `Arc::new(NullArray::new(len))`.
     * `Bool(bm)` -> `Arc::new(BooleanArray::new(bitmap_to_boolean_buffer(bm), arrow_nulls))`.
     * `Int8..64`, `UInt8..64`, `Float32`, `Float64`, `Date32`, `Date64`, `Time32`, `Time64`, `Duration` -> `PrimitiveArray::new(ScalarBuffer::from(vals), arrow_nulls)`.
     * `Timestamp { values, unit, .. }` -> `Timestamp{Second,Millisecond,Microsecond,Nanosecond}Array::new(ScalarBuffer::from(values), arrow_nulls).with_timezone_opt(target_tz.clone())` (respecting exact `target_tz`, including `Some("")` if provided in `target_schema`!).
     * `Float16(vals)` -> `let len = vals.len(); Float16Array::new(ScalarBuffer::new(Buffer::from_vec(vals), 0, len), arrow_nulls)` (zero-copy!).
     * `Decimal128 { values, precision, scale }`:
       - Target `Decimal128(p, s)` -> `Decimal128Array::new(ScalarBuffer::from(values), arrow_nulls).with_precision_and_scale(p, s).map_err(|_| FormatError::InvalidBatch { reason: "invalid Decimal128 precision or scale" })?` (zero-copy!).
       - Target `Decimal32(p, s)` -> narrow active values via `i32::try_from(v)` (emit `0i32` on null slots; on active overflow return `FormatError::Overflow { reason: "decimal128 value overflows Decimal32" }`), wrap in `Decimal32Array::new(ScalarBuffer::from(narrow), arrow_nulls).with_precision_and_scale(p, s).map_err(|_| FormatError::InvalidBatch { reason: "invalid Decimal32 precision or scale" })?`.
       - Target `Decimal64(p, s)` -> narrow active values via `i64::try_from(v)` (emit `0i64` on null slots; on active overflow return `FormatError::Overflow`), wrap in `Decimal64Array::new(...).with_precision_and_scale(p, s).map_err(|_| FormatError::InvalidBatch { reason: "invalid Decimal64 precision or scale" })?`.
     * `Decimal256 { values, precision, scale }` -> `values.into_iter().map(i256::from_le_bytes).collect()` -> `Decimal256Array::new(ScalarBuffer::from(vals), arrow_nulls).with_precision_and_scale(p, s).map_err(|_| FormatError::InvalidBatch { reason: "invalid Decimal256 precision or scale" })?`.
     * `Interval(vals)`:
       - Target `Interval(MonthDayNano)` -> `IntervalMonthDayNanoArray::new(ScalarBuffer::from(vals.into_iter().map(|iv| IntervalMonthDayNano::new(iv.months, iv.days, iv.nanos)).collect::<Vec<_>>()), arrow_nulls)`.
       - Target `Interval(YearMonth)` -> for null slots emit `0i32`; for active rows require `iv.days == 0 && iv.nanos == 0` (else `FormatError::Overflow { reason: "interval has non-zero days or nanos for YearMonth" }`), emit `iv.months` into `IntervalYearMonthArray`.
       - Target `Interval(DayTime)` -> for null slots emit `IntervalDayTime::ZERO`; for active rows require `iv.months == 0`, `iv.nanos % 1_000_000 == 0`, and `i32::try_from(iv.nanos / 1_000_000)` succeeds (else `FormatError::Overflow`), emit `IntervalDayTime::new(iv.days, ms)` into `IntervalDayTimeArray`.
     * `Utf8Raw(raw)` / `Utf8(utf8)`:
       - Target `DataType::Utf8`: decompose `(offsets, bytes) = into_parts()`, **single-pass safe zero-copy**: `StringArray::try_new(u32_offsets_to_i32(offsets)?, Buffer::from_vec(bytes), arrow_nulls).map_err(|_| FormatError::InvalidUtf8)`!
       - Target `DataType::LargeUtf8`: decompose `(offsets, bytes) = into_parts()`, `LargeStringArray::try_new(u32_offsets_to_i64(offsets)?, Buffer::from_vec(bytes), arrow_nulls).map_err(|_| FormatError::InvalidUtf8)`.
       - Target `DataType::Utf8View`: for `Utf8(utf8)` call `let (offsets, s) = utf8.into_string_parts();` (already UTF-8 + char-boundary validated!); for `Utf8Raw(raw)` decompose `(offsets, bytes)` and validate UTF-8 once via `let s = std::str::from_utf8(&bytes).map_err(|_| FormatError::InvalidUtf8)?;` plus `s.is_char_boundary(off)` (`FormatError::InvalidUtf8`). Check `s.len() < u32::MAX as usize` (`FormatError::Overflow`, guarding `GenericByteViewBuilder`'s internal `block.len() < u32::MAX` assertion across all items!), then build `StringViewBuilder` calling `builder.append_null()` on null slots and `builder.try_append_value(&s[start..end]).map_err(|_| FormatError::Overflow { reason: "utf8 view value overflows builder" })?` on active slots.
     * `Binary(bin)`: decompose `(offsets, bytes) = bin.into_parts()`:
       - Target `DataType::Binary`: `BinaryArray::try_new(u32_offsets_to_i32(offsets)?, Buffer::from_vec(bytes), arrow_nulls)`.
       - Target `DataType::LargeBinary`: `LargeBinaryArray::try_new(u32_offsets_to_i64(offsets)?, Buffer::from_vec(bytes), arrow_nulls)`.
       - Target `DataType::BinaryView`: check `bytes.len() < u32::MAX as usize` (`FormatError::Overflow`), then build `BinaryViewBuilder` calling `builder.append_null()` on null slots and `builder.try_append_value(&bytes[start..end]).map_err(|_| FormatError::Overflow { reason: "binary view value overflows builder" })?` on active slots.
     * `FixedSizeBinary(fsb)`: `let width = fsb.width() as i32; FixedSizeBinaryArray::try_new(width, Buffer::from_vec(fsb.into_bytes()), arrow_nulls)` (zero-copy!).
     * `List { offsets, values, .. }`:
       - Target `DataType::List(item_field)`: `ListArray::try_new(Arc::clone(item_field), u32_offsets_to_i32(offsets)?, decoded_column_to_arrow(*values, item_field.data_type())?, arrow_nulls)`.
       - Target `DataType::LargeList(item_field)`: `LargeListArray::try_new(Arc::clone(item_field), u32_offsets_to_i64(offsets)?, decoded_column_to_arrow(*values, item_field.data_type())?, arrow_nulls)`.
     * `FixedSizeList { len, values, .. }`:
       - Target `DataType::FixedSizeList(item_field, n)`: `FixedSizeListArray::try_new(Arc::clone(item_field), n, decoded_column_to_arrow(*values, item_field.data_type())?, arrow_nulls)`.
     * `MapUtf8(buf)`: decompose `(offsets, keys_raw, vals_raw, val_nulls) = buf.into_parts()`, **capture `let entry_count = keys_raw.len();` before moving**, extract `entries_field`, `keys_sorted`, and `entry_fields = [key_field, val_field]` from `target_dt`:
       - Convert `keys_arr = decoded_column_to_arrow(DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(keys_raw), None)?), key_field.data_type())?` (handles `Utf8`/`LargeUtf8`/`Utf8View` AND `Dictionary`/`RunEndEncoded` map keys, validating UTF-8 in one pass!).
       - Convert `vals_arr = decoded_column_to_arrow(DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(vals_raw), val_nulls)?), val_field.data_type())?`.
       - Build `entries = StructArray::try_new_with_length(entry_fields.clone(), vec![keys_arr, vals_arr], None, entry_count)` and `MapArray::try_new(Arc::clone(entries_field), u32_offsets_to_i32(offsets)?, entries, arrow_nulls, keys_sorted)`.
     * `Map { offsets, keys, values, .. }`:
       - **Capture `let entry_count = keys.len();` before moving**, convert `keys_arr = decoded_column_to_arrow(*keys, key_field.data_type())?`, `vals_arr = decoded_column_to_arrow(*values, val_field.data_type())?`, wrap in `StructArray::try_new_with_length` + `MapArray::try_new`.
     * `Struct { columns, row_count, .. }`:
       - Convert each `(col, field)` via `decoded_column_to_arrow(col, field.data_type())?`, return `StructArray::try_new_with_length(target_fields.clone(), arrays, arrow_nulls, row_count)`.
4. **Build `RecordBatch`:**
   - `RecordBatch::try_new(Arc::clone(target_schema), arrays).map_err(|_| FormatError::InvalidBatch { reason: "failed to construct Arrow RecordBatch" })`.
5. **Re-export in `arrow/mod.rs` and `lib.rs`.**

### Tests
- `arrow::to_arrow::tests::full_v1_round_trip_record_batch_to_decoded_and_back`:
  - Round-trips the full 38-type `RecordBatch` (including `Float16`, `Decimal32`/`64`/`128`/`256`, `Timestamp(_, Some(""))` with caller-supplied `target_schema`, all 3 `Interval` units, `Utf8View`/`LargeUtf8`/`BinaryView`/`LargeBinary`/`LargeList`, `MapUtf8` with custom `Map` field names & `keys_sorted = true`, `Map<Dictionary(Int8, Utf8), RunEndEncoded(Int32, Utf8), nullable>` with `nullable = true` on both the map `"value"` struct field and REE `v_field`, 0-field `Struct`, recursive `List<Struct<...>>`, `Dictionary(Int8/Int32, Utf8/LargeUtf8)` with `dict_is_ordered = true`, `RunEndEncoded(Int16/Int32/Int64, Utf8)` with custom child field names/metadata, and nullable parent `Struct` with non-nullable child) via `record_batch_to_decoded_batch` -> `decoded_batch_to_record_batch`, asserting **exact `RecordBatch` equality** (both schema metadata AND array data)!
  - Verifies zero-copy invariants on owned `Selection::All` batches: checks that the returned `Buffer::as_ptr()` for `Int64`, `Float16`, `FixedSizeBinary`, `Utf8Raw` values/offsets, and `Bitmap` (on little-endian) equals the original `Vec::as_ptr()` prior to `decoded_batch_to_record_batch`!
- `arrow::to_arrow::tests::selection_const_dict_rle_and_error_paths`:
  - Verifies `Selection::Mask` and `Selection::Indices` compaction produces exact filtered `RecordBatch`.
  - Verifies `DecodedColumn::Const`, `DecodedColumn::Dict`, and `DecodedColumn::Rle` targeting BOTH matching Arrow types (`Dictionary`, `RunEndEncoded`) AND flat Arrow types (`Utf8`, `Int64`), including:
    * `Flat` with nulls -> `Dictionary(Int8, Utf8)` (preserving `DictionaryArray::is_null(i)` / `null_count()`!),
    * `Flat` `DecodedFlat::Null(200)` -> `Dictionary(Int8, Null)` (0 dict entries, 200 null keys — no `i8` overflow!),
    * `Flat` with 200 rows and 4 distinct values -> `Dictionary(Int8, Utf8)` (dedup avoids `i8` overflow!),
    * `DecodedColumn::Dict` with 200-entry `values` where active codes are `130..140` targeting `Dictionary(Int8, Utf8)` (remaps active codes into `0..10` instead of overflowing `i8`!), a `DecodedColumn::Dict` with dummy `u32::MAX` codes in null slots (Fast path substitutes `0` cleanly), a `DecodedColumn::Dict` backed by `DecodedFlat::Null(200)` targeting `Dictionary(Int8, Null)` (routes nulls into `keys`'s `NullBuffer`, no `i8` overflow!), AND a `DecodedColumn::Dict` with `values_flat = ["a", NULL]` (both unreferenced null `codes = [0, 0]` inside non-nullable `List(Field::new("item", Dictionary(Int8, Utf8), false))` succeeding AND referenced null `codes = [0, 1]` with `nulls = None` producing `dict.is_null(1) && dict.null_count() == 1`),
    * Non-nullable `List(Field::new("item", Dictionary(Int8, Utf8), false))` containing `> 128` flat items (4 distinct values, 0 nulls) AND remapped `FileDict` codes `130..140` (0 nulls) — verifying `keys.nulls()` is `None` so `ListArray::try_new` succeeds!
    * Duplicate-column projection (`project_arrow_schema(..., Some(&[0, 0]), &HashMap::new())`) round-tripped through `decoded_batch_to_record_batch` cleanly!
    * `Const` -> 1-entry `Dictionary` / 1-run `RunEndEncoded`.
  - Verifies 0-row and 0-column (`row_count = 5`) `DecodedBatch` conversion.
  - Verifies error paths:
    * Invalid UTF-8 bytes inside `DecodedFlat::Utf8Raw` -> `Err(FormatError::InvalidUtf8)` (for `Utf8`, `LargeUtf8`, and `Utf8View` targets!).
    * Non-char-boundary offset inside `DecodedFlat::Utf8Raw` -> `Err(FormatError::InvalidUtf8)`.
    * Out-of-range `Decimal128` value targeting `Decimal32` / `Decimal64` -> `Err(FormatError::Overflow { .. })`.
    * `Interval` with non-zero `days` targeting `YearMonth` or non-ms `nanos` targeting `DayTime` -> `Err(FormatError::Overflow { .. })`.
    * `Dictionary(Int8, Utf8)` with `> 128` distinct active values -> `Err(FormatError::Overflow { .. })`.
    * `RunEndEncoded` with `!v_field.is_nullable()` and a null run — BOTH for typed values (`Utf8`) AND for `DataType::Null` with outer `nullable = true` (`NullArray::logical_null_count() > 0`) -> `Err(FormatError::InvalidBatch { .. })`.
    * Target schema mismatch -> `Err(FormatError::SchemaMismatch { .. })`.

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
`feat(format): add safe zero-copy DecodedBatch to Arrow RecordBatch converter`

---

## Implementation amendments

Recorded after implementation (commits `41a27ed`, `7eba7ca`, `c2fc40d`, `e7bd2a6` on `cf/m2b-pack-machines-and-steppers`).

### API differences found in `arrow-*` 59.3.3 (Phase 2d-1.1)
- `IpcDataGenerator` has no `Default`; the encoder uses the unit struct literal `IpcDataGenerator {}`.
- `arrow_schema::Field::with_data_type` does exist in `arrow-schema` 59.3.3 (`field.rs`); `project_arrow_schema` does not use it and rebuilds pruned fields with a private helper that keeps name, nullability, metadata and `dict_is_ordered`.
- `UnionFields::new` does not exist; the tests use `UnionFields::try_new`.
- `DECIMAL32_MAX_PRECISION` (`9`) and `DECIMAL64_MAX_PRECISION` (`18`) are private constants in `schema.rs`.
- A crafted IPC `Field` whose `type_type` says `Int` but has no `Int` table is rejected by the FlatBuffers verifier itself (inconsistent union), so the error is "invalid arrow_schema_ipc flatbuffer message" (`Corrupt`); the decoder's own missing-table check is defensive.

### Tests
- Each phase added named tests beyond the ones the plan lists (boolean slices at odd bit offsets, error paths, zero-row and zero-column batches, zero-copy pointer checks, selections over `Const`/`Dict`/`Rle`, and others); the plan's named tests exist with their listed cases.
- `Float16` test arrays are built from raw `u16` bits because `half` is not a direct dependency of `cetra-format`.
- The 38-type fixture lives once, in `crates/format/src/arrow/test_fixtures.rs` (`#[cfg(test)]`), shared by the `to_format` and `to_arrow` tests.

### Behaviour beyond the plan (code review, `e7bd2a6`)
- `record_batch_to_decoded_batch` rejects any string, binary, list or map offset smaller than the previous one, not only one smaller than the first.
- `decoded_batch_to_record_batch` checks every offset of a `Utf8Raw` column targeting `Utf8View`, null rows included, as the `Utf8`/`LargeUtf8` paths already did.
- Dictionary targets: a `Flat`/`Rle` column with nulls whose non-null row count fits the key type gets one dictionary entry per non-null row, in row order (no deduplication, no `ScalarValue::semantic_eq` scan). Deduplication runs only when the non-null rows exceed the key capacity. Without nulls, the plan's identity fast path is unchanged.
- `.github/dependabot.yml` ignores `flatbuffers` semver-major updates: it stays on the major `arrow-ipc` uses, since two versions would fail `cargo deny`.
- New tests pin the IPC budgets: 8 nested `Map`s whose values are `RunEndEncoded(Int32, <next Map>)` with a `Dictionary(Int32, Utf8)` innermost value round-trip (one level deeper is rejected), and a schema of exactly `MAX_PHYSICAL_COLUMNS` nodes built from `RunEndEncoded` leaves round-trips (one more leaf is `BoundsExceeded`).

### Kept as the plan specifies
- `Utf8Raw` → `Utf8`/`LargeUtf8` maps every `try_new` failure, including an offset past the byte buffer, to `FormatError::InvalidUtf8`.
- Arrow's `DictionaryArray` built by `try_new` reports `is_ordered() == false`; `dict_is_ordered` survives on the output schema's fields, which is what `RecordBatch` equality and IPC use.
- `crates/storage/src/error.rs::EngineErrorKind::from_format` maps `FormatError::UnsupportedType` to `Internal`, like the other variants it does not name. Nothing in storage reaches it until the Arrow converters are wired in; choosing its kind is left for that change.
