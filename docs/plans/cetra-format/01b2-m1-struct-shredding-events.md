# Milestone 1b-2 Plan — Recursive `Struct` / `List<Struct<...>>` Shredding, Nested `ExternalPayload` + `CR01`, & `Events`/`Links` Migration (`v1-draft`)

## Summary

This plan implements **Milestone 1b-2** of the Cetra format (`cetra-format`) roadmap (`docs/plans/cetra-format/00-design.md` § 6) directly on top of the completed post-Milestone-1b-1 codebase. In 3 sequential phases (`1b.4`–`1b.6`), it adds `PhysicalType::Struct(Vec<FormatField>)` and recursive `Struct` / `List<Struct<...>>` physical-column shredding (`FLAG_HAS_SHREDDED_STRUCTS = 0x0200`, `COL_FLAG_IS_VARLEN_CHILD = 0x80`, `> 65,535` nested items without `u16` overflow, inline `StructEncoded` inside `Map`/`FixedSizeList`), enables nested `ExternalPayload` + `CR01` top-level `row_id` indexing with `ScanRequest::field_paths` I/O pruning and dotted-path `SubstringQuery` + GDPR erasure, migrates OTel `Events`/`Links` off legacy wire tags onto canonical `List<Struct<...>>` via zero-copy `cetra-storage` adapters, compacts `Encoding` discriminants pre-freeze, regenerates `v1-draft` fuzz seeds, syncs docs/specs, and verifies all Milestone 1 zero-regression gates.

## Prerequisites

- Milestone 1b-1 (`01b1-m1-embedded-arrow-types.md`, Phases `1b.1`–`1b.3`) is complete, code-reviewed, and passing `fmt`, `clippy`, `nextest`, `check-format-boundary`, and `check-format-msrv`.
- Work in the milestone worktree `/home/sebastien/travaux/cetra/.claude/worktrees/cf-m1` (never directly on `main`).

## Read First

- `docs/plans/cetra-format/00-design.md` (§ 2.3 Wire `v1` Type/Encoding/Neutral Buffer Contract, § 3 `D-CF-5`/`D-CF-9`, § 4 Zero-Regression Invariants & Gates, § 6 Milestone 1b-2)
- `AGENTS.md` (no compatibility shims, no `unwrap()`/`expect()` outside tests, `unsafe_code = "deny"` on `crates/format`, privacy-safe `Debug`/logs/errors)
- `crates/format/src/{format.rs, types.rs, column.rs, gdpr.rs, fuzz_entry.rs}`
- `crates/format/src/payload/mod.rs`
- `crates/format/src/codec/{mod.rs, numeric.rs, nested.rs, zonemap.rs}`
- `crates/format/src/writer/{mod.rs, rg_encode.rs, tail.rs, concat.rs}`
- `crates/format/src/reader/{meta.rs, mod.rs, plan.rs, eval.rs, materialize.rs, payload.rs, stream.rs, top_k.rs, verify.rs}`
- `crates/storage/src/format_io/{mod.rs, convert.rs}` and `crates/storage/src/engine/cetra_source.rs`

## What It Is, and What It Is Not

- **What works when Milestone 1b-2 is done:**
  - Recursive `Struct` and `List<Struct<...>>` physical-column shredding (`depth <= 8`, `COL_FLAG_IS_VARLEN_CHILD = 0x80`, `> 65,535` nested items & nulls without `u16` overflow, `DT01` dicts on shredded leaves, inline `StructEncoded` inside `Map`/`FixedSizeList`).
  - Nested `ExternalPayload` + `CR01` top-level `row_id` indexing, `ScanRequest::field_paths` I/O pruning (skipping unreferenced sibling columns & `.ctpk` opens), dotted-path `SubstringQuery` (`LIKE`/`ILIKE`) with ancestor `Struct`/`List` NULL masking, and GDPR erasure on nested payloads.
  - Zero `Events`/`Links` OTel types or wire tags in `cetra-format`; `cetra-storage` bridges `EventsData`/`LinksData` ↔ canonical 3-field `List<Struct<...>>` zero-copy; compacted pre-freeze `Encoding` discriminants (`0..=16`); regenerated `v1-draft` fuzz seeds; updated `docs/spec/03-storage.md`, `docs/mvp-decisions.md`, and `docs/roadmap.md`; and passing M1 Zero-Regression Gates.
- **What is out of scope (deferred to later milestones):**
  - Public `arrow` feature (`RecordBatch` reader/writer), Sans-I/O `OpenMachine`/`ScanMachine`, async `object_store` / `wasm32` drivers, `v1` wire freeze, and crates.io publish → **Milestone 2**.
  - Standalone `cetra-format` CLI & `cetra format` subcommands → **Milestone 3**.
  - Python, DuckDB, DataFusion, TS/WASM bindings & `cetra.sh/format` → **Milestones 4–8**.

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D-CF-3** | `cetra-format` stays `Apache-2.0`, `publish = true`, MSRV `1.88`, zero workspace crate deps; `cetra-column` stays private `MIT`, `publish = false`. |
| **D-CF-5** | Canonical general-purpose `v1` wire types (no `Events`/`Links` tags), safe zero-copy `DecodedColumn` ↔ `cetra-column` adapters, and recursive `Struct` / `List<Struct<...>>` shredding with `CR01` top-level `row_id` indexing. |
| **D-CF-9** | Wire format stays `v1-draft` through M1b-2 and freezes at the end of M2; no backward-compatibility shims with pre-M1b files. |
| **User A3** | Shred all `Struct` and `List<Struct<...>>` trees (`depth <= 8`) into physical child columns (`COL_FLAG_IS_VARLEN_CHILD` iff under a `List`); encode `Struct` nested inside `Map` or `FixedSizeList` inline inside the parent's nested block. |

## Versions

No new crates or dependency changes in Milestone 1b-2 (reuses `Cargo.lock` as left by Milestone 1b-1).

## Phase Dependency Graph

```text
Phase 1b.4 (Struct & recursive List<Struct<...>> shredding core: schema tree, COL_FLAG_IS_VARLEN_CHILD, writer & reader)
   │
   ▼
Phase 1b.5 (Nested ExternalPayload + CR01 top-level row_id indexing, ScanRequest::field_paths, dotted SubstringQuery)
   │
   ▼
Phase 1b.6 (Remove Events/Links from cetra-format, zero-copy storage List<Struct> bridge, fuzz seeds, docs, M1 gates)
```

All 3 phases touch `crates/format/src/{format.rs, types.rs, column.rs, writer/*, reader/*}` sequentially and run one at a time in the milestone worktree.

---

## Phase 1b.4 — `Struct` & Recursive `List<Struct<...>>` Shredding Core

**Goal:** Add `PhysicalType::Struct(Vec<FormatField>)`, recursive physical-column shredding (`FLAG_HAS_SHREDDED_STRUCTS = 0x0200`, `COL_FLAG_IS_VARLEN_CHILD = 0x80`, `ShreddedStructDir` in `FileSchemaMeta`) allocated statically in `CetraWriter::new_inner` for every `Struct` and `List<...<Struct>>` tree up to depth 8 (including `> 65,535` nested items per mini-block), inline `StructEncoded` inside `Map`/`FixedSizeList`, and full writer + reader + GDPR reconstruction.

### Edit
- `crates/format/src/{lib.rs, format.rs, types.rs, column.rs, gdpr.rs, fuzz_entry.rs}`
- `crates/format/src/codec/{mod.rs, numeric.rs, nested.rs, zonemap.rs}`
- `crates/format/src/writer/{mod.rs, rg_encode.rs, concat.rs, tests.rs}`
- `crates/format/src/reader/{meta.rs, mod.rs, plan.rs, eval.rs, materialize.rs, payload.rs, stream.rs, top_k.rs, tests.rs}`
- `crates/storage/src/format_io/convert.rs`

### Contracts

```rust
// crates/format/src/types.rs
// Tag 28 => Struct(Vec<FormatField>)
//   Wire: tag 28 + field_count u16 LE + for each field: (name_len u16 LE + UTF-8 + data_type + nullable u8 [0|1])
//   Validation:
//     - 0-field empty `Struct(vec![])` IS allowed (matches Arrow `DataType::Struct(Fields::empty())`; emits 0 child phys cols).
//     - Reject duplicate or empty child field names within a Struct (`FormatError::InvalidBatch` / `Corrupt`).
//     - Enforce `max_depth == 0 -> BoundsExceeded/InvalidBatch; recurse max_depth - 1` for `PhysicalType::Struct`
//       across `PhysicalType::validate`, `DecodedFlatColumn::validate_with_depth`, `encode_data_type`, and `decode_data_type`!
//     - Enforce cumulative tree-wide type-node budget (`remaining_nodes: &mut usize`, initialized to `MAX_PHYSICAL_COLUMNS`)
//       inside BOTH `PhysicalType::validate` (keeping `pub fn validate(&self, max_depth: usize)` unchanged by delegating to
//       internal `validate_with_budget(&self, max_depth: usize, remaining_nodes: &mut usize)`, sharing one budget across all
//       fields in `FormatSchema::try_new` at `types.rs:417` and `decode_schema_with_flags` at `format.rs:2214`) and
//       `decode_data_type` (pre-checking `field_count <= *remaining_nodes` and
//       `cur.require_bytes(field_count.checked_mul(5)?, "truncated struct fields")?` before `Vec::with_capacity(field_count)`)
//       to block exponential nested-struct DoS bombs!

// crates/format/src/column.rs
// DecodedFlat::Struct { fields: Vec<FormatField>, columns: Vec<DecodedColumn>, row_count: usize }
//   Invariant: columns.len() == fields.len(); every col.len() == row_count (explicit `row_count` preserves exact length for 0-field structs);
//              non-nullable child field has no nulls on active (non-null struct) rows (placeholder values on NULL struct rows are permitted).
// ScalarValue::Struct { fields: Vec<FormatField>, values: Vec<ScalarValue> }
//   Privacy-safe Debug: logs `fields.len()` only.

// crates/format/src/format.rs
pub const FLAG_HAS_SHREDDED_STRUCTS: u16 = 0x0200; // added to DYNAMIC_FILE_FLAGS & KNOWN_FILE_FLAGS (+0 B when clear)
pub const COL_FLAG_IS_VARLEN_CHILD: u8 = 0x80;     // added to KNOWN_COL_FLAGS (0xFF; replace `col_flags & !KNOWN_COL_FLAGS != 0` at format.rs:1356 with `let _ = KNOWN_COL_FLAGS;` to avoid clippy::bad_bit_mask, and update format.rs:5232 test!)
// Encoding::StructEncoded = 17
// Encoding::ShreddedListHeader = 18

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShreddedStructDir {
    /// Owning logical column index (`0..num_logical_cols`).
    pub logical_col_idx: u16,
    /// Number of `List` wrappers peeled on this logical column (`0` for top-level `Struct`, `>= 1` for `List<...<Struct>>`).
    pub list_depth: u8,
    /// Immediate shredded child fields (length == inner `Struct`'s field count; `0` for 0-field `Struct`).
    pub children: Vec<ShreddedStructField>,
}
// Added to `FileSchemaMeta`: `pub shredded_structs: Vec<ShreddedStructDir>`
// Update `FileSchemaMeta::Debug` (`format.rs:1930`) to print `shredded_structs_len`.
// Wire format appended AFTER `arrow_schema_ipc` strictly when `(file_flags & FLAG_HAS_SHREDDED_STRUCTS) != 0` (+0 B when clear):
//   dir_count: u16 LE (must be >= 1 when FLAG_HAS_SHREDDED_STRUCTS is set; 0 -> Corrupt!)
//   for each dir:
//     logical_col_idx: u16 LE, list_depth: u8, child_count: u16 LE, then `encode_struct_field` × child_count
//   `encode_struct_field`:
//     field_idx: u16 LE, phys_col_id: u16 LE, list_depth: u8, child_count: u16 LE, then recursive children (bounded by MAX_NESTING_DEPTH;
//     note: `remaining_depth == 0` rejects ONLY when `child_count > 0`, allowing leaf `ShreddedStructField`s [`child_count == 0`] at depth 0, matching `PhysicalType::validate`!).
//   On decode: enforce `dir_count <= MAX_LOGICAL_COLUMNS`, `cur.require_bytes(dir_count.checked_mul(5)?, "truncated shredded structs")?`
//   before `Vec::with_capacity(dir_count)`, a cumulative `ShreddedStructField` node budget (`<= MAX_PHYSICAL_COLUMNS`),
//   and `cur.require_bytes(child_count * 7, ...)` before `Vec::with_capacity(child_count)` to prevent untrusted Hot Tail OOM!

// Exact Mini-Block Wire Contracts & Dispatch Boundary:
// - `decode_mini_block` / `decode_nested_column` REJECT top-level `Encoding::StructEncoded` and `Encoding::ShreddedListHeader`
//   as `Corrupt` (inline `StructEncoded` is dispatched ONLY inside `codec/nested.rs::decode_child_column` via
//   `parse_list_child_header_prefix`, while `CetraReader` uses dedicated shredded-header decoders!).
// 1. `Encoding::StructEncoded = 17`:
//    - All-null top-level `Struct` (`null_count == row_count`) OR all-null varlen child `Struct` (`item_count == 0` OR `null_count == item_count`):
//        * Emits `Encoding::ConstNull` + `BLOCK_FLAG_ALL_NULL`, `offset = 0, stored_len = 0, raw_len = 0` (0 B).
//    - Shredded top-level `Struct` parent (`!COL_FLAG_IS_VARLEN_CHILD`, `list_depth == 0`, not all-null):
//        * Non-null mini-block (`BLOCK_FLAG_HAS_NULLS == 0`): `Encoding::StructEncoded`, `offset = 0, stored_len = 0, raw_len = 0` (0 B! NEVER `Encoding::Const`).
//          Requires inline-block recognition in ALL 3 sites:
//            (a) `codec/mod.rs:236, 294` (`write_framed_entry_adaptive` / `write_framed_entry_with_min_savings`): emit 0-byte inline `BlockEntry` when `self.encoding == Encoding::StructEncoded && self.raw_body.is_empty() && (self.block_flags & BLOCK_FLAG_HAS_NULLS) == 0`;
//            (b) `writer/rg_encode.rs:2114` (`append_col_blocks`): skip offset relocation when `blk.stored_len == 0 && blk.raw_len == 0 && blk.encoding == Encoding::StructEncoded`;
//            (c) `reader/meta.rs:1163` (`validate_block_in_rg`, passing `col_flags: u8`): treat `Encoding::StructEncoded` as inline iff `(col_flags & COL_FLAG_IS_VARLEN_CHILD) == 0 && (blk.block_flags & BLOCK_FLAG_HAS_NULLS) == 0 && blk.stored_len == 0 && blk.raw_len == 0`, while rejecting `stored_len == 0` if `BLOCK_FLAG_HAS_NULLS != 0` or `COL_FLAG_IS_VARLEN_CHILD != 0`!
//        * Nullable mini-block (`BLOCK_FLAG_HAS_NULLS == 1`): `write_optional_nulls(nulls)` (`row_count.div_ceil(8)` bytes).
//    - Shredded varlen child `Struct` (`COL_FLAG_IS_VARLEN_CHILD`, `list_depth == 0`, `item_count > 0 && null_count < item_count`):
//        * 8-byte header `(item_count: u32 LE, null_count: u32 LE)` + `write_optional_nulls(nulls)` when `null_count > 0`.
//    - Inline `Struct` inside `Map` or `FixedSizeList` (User A3, emitted ONLY inside `codec/nested.rs` child envelopes):
//        * `write_optional_nulls(flat.nulls())` (when `BLOCK_FLAG_HAS_NULLS`) followed by `fields.len()` sequential
//          `ListEncoded`-style child envelopes (`encode_child_column_payload` / `parse_list_child_header_prefix`, verifying `remaining.is_empty()` after the last child).
// 2. `Encoding::ShreddedListHeader = 18` (for `list_depth >= 1`):
//    - Canonical NULL-list compaction invariant (BOTH write & decode):
//        * On write: whenever shredding any `List` layer into `ShreddedListHeader` and its descendants, compact out any
//          placeholder child slices belonging to NULL list rows so `counts_d[r] == 0` for every NULL list row `r`.
//        * On decode: `decode_shredded_list_header` MUST reject any layer `d` NULL row `r` with `counts_d[r] != 0` as
//          `FormatError::Corrupt` (guaranteeing untrusted files never desync with `List::take`, `eval.rs`, `verify.rs`, or GDPR!).
//    - All-null outer list (`null_count == outer_len`, including `item_count == 0` on varlen child):
//        `Encoding::ConstNull` + `BLOCK_FLAG_ALL_NULL`, `offset = 0, stored_len = 0, raw_len = 0` (0 B).
//    - All-empty non-null outer lists when `!COL_FLAG_IS_VARLEN_CHILD && list_depth == 1`:
//        `Encoding::Const` + `BLOCK_FLAG_CONST_EMPTY_COLLECTION` (`offset = 0, stored_len = 0, raw_len = 0`, 0 B!).
//        (`decode_shredded_list_header` MUST reject `Encoding::Const` as `Corrupt` unless `!is_varlen_child && list_depth == 1 && (blk.block_flags & BLOCK_FLAG_CONST_EMPTY_COLLECTION) != 0 && blk.null_count == 0 && blk.stored_len == 0 && blk.raw_len == 0`.)
//    - Otherwise `raw_body` (prefixed by 8-byte `(item_count: u32 LE, null_count: u32 LE)` iff `COL_FLAG_IS_VARLEN_CHILD`):
//        * Outer validity bitmap (`write_optional_nulls`, guarded by `BLOCK_FLAG_HAS_NULLS`).
//        * For each list layer `d in 0..list_depth`:
//            `len_bw: u8` + `pack_u32(&counts_d, len_bw)` (`counts_0.len() == outer_len`, `counts_d.len() == sum(counts_{d-1})`).
//            If `d + 1 < list_depth`: `has_inner_nulls: u8` (`0 | 1`) + optional `sum(counts_d).div_ceil(8)` bitmap bytes.
//        * Innermost `Struct` element validity: `has_elem_nulls: u8` (`0 | 1`) + optional `total_struct_items.div_ceil(8)` bitmap bytes.
// 3. Varlen Child Mini-Blocks (`COL_FLAG_IS_VARLEN_CHILD` set, for ANY leaf or nested header):
//    - `BlockEntry::first_row` and `BlockEntry::row_count` ALWAYS match column 0's top-level mini-block span (1:1 alignment).
//    - `BlockEntry::null_count` is ALWAYS `0` (preventing `u16` overflow when `item_count > 65_535`).
//    - `ColumnDirEntry::null_count_total: u32` (`format.rs:1284`) accumulates `child_null_count: u32` via `u32::saturating_add`.
//    - Zero-body blocks (`Encoding::ConstNull` or `Encoding::Const`, `stored_len == 0, raw_len == 0`): NO 8-byte header;
//      `decode_varlen_child_block` reconstructs exact length `expected_item_count` from the parent `ShreddedListHeader`
//      (returning `DecodedColumn::Flat(DecodedFlatColumn::empty(dt))` when `expected_item_count == 0` on `Encoding::ConstNull`,
//      NEVER passing top-level `entry.row_count` to `decode_const_block`! Also add `decode_const_block_with_len` taking `usize`
//      and reject `(blk.block_flags & BLOCK_FLAG_HAS_NULLS) != 0` on `Encoding::Const` in both `decode_const_block*` at
//      `codec/numeric.rs:562` and `eval_utf8_block_substring_raw` at `reader/eval.rs:3554` since varlen `blk.null_count` is 0!).
//      (When `expected_item_count == 0`, writer emits `Encoding::ConstNull`, `BLOCK_FLAG_ALL_NULL`, `offset = 0, stored_len = 0, raw_len = 0`.)
//    - Non-zero-body blocks: `raw_body` starts with 8-byte `(item_count: u32 LE, null_count: u32 LE)` followed by the standard
//      encoded column body for `item_count` rows (dedicated `encode_varlen_child_block` / `decode_varlen_child_block` bypassing
//      `encode_mini_block_with_locality`'s `u16::MAX` row/null cap, keeping `BLOCK_FLAG_HAS_NULLS` / `BLOCK_FLAG_ALL_NULL` accurate,
//      and validating `header.item_count == expected_item_count && header.null_count <= header.item_count` on decode).
```

### Steps
1. Add `PhysicalType::Struct(Vec<FormatField>)` (with `max_depth - 1` check + cumulative `remaining_nodes` DoS cap), `ScalarValue::Struct` (updating `ScalarValue::validate` at `types.rs:782` [`max_depth == 0`, non-empty & unique field names, cumulative node budget, `values.len() == fields.len()`, `v.data_type() == f.data_type`, recursive `v.validate(max_depth - 1)`, and `!f.nullable && v.is_null()` rejection], `ScalarValue::semantic_eq` at `types.rs:923–1068` [adding `(Self::Struct { fields: f1, values: v1 }, Self::Struct { fields: f2, values: v2 }) => f1 == f2 && v1.len() == v2.len() && v1.iter().zip(v2).all(|(a, b)| a.semantic_eq(b))` BEFORE the `_ => false` wildcard at `:1066`!], and `ScalarValue::heap_bytes` at `types.rs:1071`), and `DecodedFlat::Struct { fields, columns, row_count }` in `types.rs` and `column.rs`:
   - `DecodedFlatColumn::try_new` (`column.rs:2963`): validate non-nullable child fields have no nulls on active (non-null struct) rows.
   - `DecodedFlatColumn::try_all_nulls`: O(1) per-field `DecodedColumn::Const { value: ScalarValue::Null(f.data_type.clone()), len }`, recursing into `PhysicalType::Struct(fields)` in `check_fixed_size_list_null_bounds` (`column.rs:104–121`), `logical_flat_data_bytes` (`column.rs:63`), `logical_const_materialized_bytes` (`column.rs:123`), and `logical_column_materialized_bytes` (`column.rs:258–323`, explicitly matching `DecodedFlat::Struct { columns, .. }` summing `logical_column_materialized_bytes(c, active_rows)` + `nulls` so `Struct` wrapping O(1) `Const` children cannot bypass `MAX_BATCH_DECODED_BYTES` in `concat`/`materialize`!).
   - `DecodedFlatColumn::take_with_mask_inner` (`column.rs:3460`, delegating to `DecodedColumn::take_with_mask_inner` at `column.rs:5868–5935`): pass `out_nulls.as_ref()` (combined `valid_mask & self.nulls[indices]`) to `col.take_with_mask_inner(indices, out_nulls.as_ref(), ...)` (NEVER unmasked `col.take`) so out-of-bounds `indices` on masked-null rows and placeholder child values under NULL struct rows stay safe with `MemoryBudget` rollback!
   - Also update `slice`, `get_scalar`, `flat_from_scalar_slice` (`column.rs:6195`), `semantic_eq`, `validate_utf8`, `concat`, `memory_bytes`, `validate_with_depth`, `dedup_flat_column_bytes`, privacy-safe `Debug`, and add fallback `FormatError::SchemaMismatch` arms for `Struct` in `crates/storage/src/format_io/convert.rs` so workspace clippy stays green.
2. Add `FLAG_HAS_SHREDDED_STRUCTS` (to `DYNAMIC_FILE_FLAGS` & `KNOWN_FILE_FLAGS`), `COL_FLAG_IS_VARLEN_CHILD` (to `KNOWN_COL_FLAGS = 0xFF`; replace `if col_flags & !KNOWN_COL_FLAGS != 0` at `crates/format/src/format.rs:1356` with `let _ = KNOWN_COL_FLAGS;` matching `format.rs:1578–1579` to avoid `clippy::bad_bit_mask` under `-D warnings`, and update the obsolete `col_flags: 0x80` rejection assertion at `crates/format/src/format.rs:5232`), `Encoding::{StructEncoded = 17, ShreddedListHeader = 18}`, `ShreddedStructField`, `ShreddedStructDir`, and `FileSchemaMeta::shredded_structs` (+ `FileSchemaMeta::Debug` `shredded_structs_len` at `format.rs:1930`, `u16::try_from(fields.len())` / `u16::try_from(f.name.len())` bounds in `encode_data_type` tag 28 at `format.rs:2428`, `shredded_structs` encoding/validation in `encode_schema` at `format.rs:1994–2157`, `dir_count == 0` rejection when flag set in `decode_schema_with_flags`, cumulative `<= MAX_PHYSICAL_COLUMNS` node budget, and `cur.require_bytes(child_count * 7)` pre-check) in `format.rs`. Re-export `FLAG_HAS_SHREDDED_STRUCTS`, `COL_FLAG_IS_VARLEN_CHILD`, `ShreddedStructField`, `ShreddedStructDir` from `crates/format/src/lib.rs`. Update `writer/rg_encode.rs:2511–2532` adaptive codec match with `Encoding::StructEncoded | Encoding::ShreddedListHeader => (108, 0)`, and bump `fuzz_entry.rs:107, 155` (`exercise_direct_mini_block_decoders`) from `% 32` / `% 17` to `% 34` (`31 => Events`, `32 => Links`, `_ => Struct(...)`) / `% 19` (`0..=18`) so `PhysicalType::Struct` and `Encoding` tags `17..=18` are reachable!
3. Implement `encode_varlen_child_block` (returning `(EncodedMiniBlock, u32)` where `EncodedMiniBlock::null_count == 0` — zeroed ONLY on the final returned `EncodedMiniBlock`, never before `try_encode_const_or_null`! — and the `u32` is the exact `count_col_nulls(col)` written into the 8-byte `(item_count, null_count)` header and accumulated into `ColumnDirEntry::null_count_total`) and `decode_varlen_child_block` in `codec/mod.rs`:
   - Add a varlen-safe path (`is_varlen_child: bool`) in `encode_dict_codes_precomputed` (`codec/mod.rs:468–525`) / `try_encode_with_file_dict` that allows `null_count_usize > u16::MAX` without overflowing `u16` (setting `EncodedMiniBlock::null_count = 0` and checking `if null_count_usize > 0` at `codec/mod.rs:520` — NOT `if null_count > 0`! — so `BLOCK_FLAG_HAS_NULLS` is always set whenever `write_optional_nulls` writes a bitmap); in `codec/numeric.rs:116–140` (`try_encode_const_or_null`, line `140`), check `if zm.null_count != 0 || (zm.block_flags & BLOCK_FLAG_HAS_NULLS) != 0` so a nullable varlen child can never be mis-encoded as `Encoding::Const`; update `check_const_null_bounds` (`codec/numeric.rs:516–547`) to recurse into `PhysicalType::Struct(fields)`, add `decode_const_block_with_len` taking `usize`, and reject `(blk.block_flags & BLOCK_FLAG_HAS_NULLS) != 0` on `Encoding::Const` in `codec/numeric.rs:562` and `reader/eval.rs:3554`; add the 0-byte inline `StructEncoded` branch in `codec/mod.rs:236, 294`, and `codec/numeric.rs` / `codec/nested.rs` helpers taking `usize` row counts without `u16::MAX` cap.
   - Implement `Encoding::StructEncoded` (both shredded parent and inline-inside-`Map`/`FixedSizeList` via `parse_list_child_header_prefix` per User A3 — updating `validate_list_child_header` at `codec/nested.rs:3490–3599` to allow `(Encoding::StructEncoded, PhysicalType::Struct(_))` & reject `(Encoding::Const, PhysicalType::Struct(_))`, updating `logical_const_null_bytes` (`codec/nested.rs:3793–3822`) BOTH to add `PhysicalType::Null => 0` [so `ConstNull` inline structs with a `Null` field don't fail with `BoundsExceeded`!] AND to sum `logical_const_null_bytes(&f.data_type, len)` over `fields` + `nulls_bytes` while `logical_const_value_bytes` returns `None` for `Struct`, and dispatching inline `StructEncoded` in BOTH `decode_child_column` and `decode_list_body_selected`!) and `Encoding::ShreddedListHeader` (enforcing `counts_d[r] == 0` for NULL list rows and strict `Encoding::Const` validation on decode!) in `codec/nested.rs`.
   - In `codec/zonemap.rs:908–921` (`zone_map_may_match`): fix `ZonePred::IsNull` (`entry.null_count > 0 || (entry.block_flags & BLOCK_FLAG_HAS_NULLS) != 0`) and `ZonePred::IsNotNull` (`(entry.block_flags & BLOCK_FLAG_ALL_NULL) == 0 && entry.null_count < entry.row_count`) so `COL_FLAG_IS_VARLEN_CHILD` blocks (which always have `entry.null_count == 0`) remain sound on `IsNull` and prune `BLOCK_FLAG_ALL_NULL` on `IsNotNull`!
4. Update `CetraWriter` (`writer/{mod.rs, rg_encode.rs, concat.rs}`) & `gdpr.rs`:
   - In `writer/concat.rs`: add explicit `DecodedFlat::Struct { columns, .. }` arms to wildcard-armed `estimate_flat_column_bytes` (`concat.rs:104–154`, `_ => 0` at `:150`) and `estimate_flat_slice_bytes_inner` (`concat.rs:160–288`, `_ => 0` at `:284`) summing child column/slice byte estimates, and add `PhysicalType::Struct(fields)` to `null_type_byte_len` (`concat.rs:17–26`) summing `null_type_byte_len(&f.data_type)` so `write_batch` RG/MB byte limits work accurately on `Struct` and `List<Struct>`!
   - In `classify_locality_group` (`writer/mod.rs:2518–2542`): pass `core_tier_names: &HashSet<&str>` (collected from `layout.core_col_tiers`); `wide_names` takes precedence over `core_tier_names`; `PhysicalType::Struct(_)` defaults to `LocalityGroup::WideRow` unless present in `core_tier_names` (while `List(_)` and `Map { .. }` always stay `LocalityGroup::WideRow`, matching existing behavior). In `gdpr.rs::derive_write_options_from_meta` (`gdpr.rs:1551–1599`), add any `LocalityGroup::Core` `PhysicalType::Struct(_)` column to `opts.layout.core_col_tiers` so GDPR rewrites preserve its `Core` locality!
   - Allocate `shredded_structs` and all their `PhysColWriteState` entries statically in `CetraWriter::new_inner` (initializing `phys_blocks: vec![Vec::new(); phys_col_meta.len()]` at `writer/mod.rs:920` instead of `num_logical`, setting `COL_FLAG_IS_VARLEN_CHILD` at `writer/mod.rs:2126` and `FLAG_HAS_SHREDDED_STRUCTS` at `writer/mod.rs:2402` in `finish_into_inner`! So 0-row files emit valid `shredded_structs` and `ColumnDirEntry`s, and RG0 only builds `DT01` dicts for shredded leaf columns — matching their dotted path e.g. `"events.name"`/`"links.trace_id"` in `is_rg0_dict_candidate` at `writer/rg_encode.rs:2220` against `dict_hint_cols`/`high_cardinality_cols`/`l0_dict_exclude_cols`, and masking out slots under NULL `Struct`/`List` ancestors before `eval_rg0_dict_candidate` so placeholder bytes are never interned into a file-level `DT01` dictionary! — and dynamically appends `shredded_maps` after static struct children in BOTH sequential and parallel RG paths; do NOT insert `COL_FLAG_IS_VARLEN_CHILD` RG0 dict codes into `self.rg0_dict_codes` in `init_rg0` / `init_rg0_parallel` at `rg_encode.rs:973–1003, 1089–1150` since `rg0_dict_codes` is indexed by top-level row offsets — let per-MB encoding use `phys_col_meta[pidx].dict`!). Every shredded struct child `PhysColWriteState` inherits the owning parent logical column's `LocalityGroup` (`WideRow` for `events.*`/`links.*`, NEVER `Core` unless the parent is explicitly in `core_col_tiers`, preserving Cetra's 1-GET `Core` layout). Reject total physical columns `> MAX_PHYSICAL_COLUMNS`.
   - Keep `WriteStats::shredded_subcols` counting shredded map sub-columns only and add `pub shredded_struct_cols: u16` to `WriteStats` (`writer/mod.rs:429, 2459`) counting allocated shredded struct child columns.
   - On RG flush (BOTH sequential `flush_rg_columns` and parallel `encode_rg_columns_parallel`, plus `append_col_blocks` `rg_encode.rs:2106–2133` skipping offset relocation for 0-byte inline `StructEncoded`): compact out child slices under NULL `List` rows so `counts_d[r] == 0` for every NULL list row `r`, emit shredded struct child blocks into `core_buf` or `wide_buf` according to their inherited `LocalityGroup`, encode parent `Struct`/`List<...<Struct>>` columns via `StructEncoded`/`ShreddedListHeader` (emitting 0-byte `ConstNull` when all-null and 0-byte `Const` + `BLOCK_FLAG_CONST_EMPTY_COLLECTION` on empty 1-level lists!), and encode each shredded child column mini-block-by-mini-block (aligned 1:1 with col 0, supporting `> 65,535` items & `> 65,535` nulls, accumulating `ColumnDirEntry::null_count_total` with `u32::saturating_add`, and supporting `DT01` file-level dicts on leaf columns).
5. Update `CetraFileMeta` & `CetraReader` (`reader/{meta.rs, plan.rs, eval.rs, materialize.rs, payload.rs, stream.rs, top_k.rs, mod.rs}`):
   - Store `phys_col_types: Vec<PhysicalType>` on `CetraFileMeta` (populated during `read_from_with_tail`), update `CetraFileMeta::memory_bytes` (`meta.rs:322`) for `shredded_structs` + `phys_col_types`, update `validate_block_in_rg` (`meta.rs:1163`, passing `cd0.col_flags` at `meta.rs:676` AND `cd.col_flags` at `meta.rs:703` so a top-level `Struct` at column 0 validates cleanly!) for 0-byte non-null top-level `StructEncoded`, and have `expected_dict_data_type(pidx)` (`meta.rs:912`) return `self.phys_col_types[pidx]` so `DT01` dicts on shredded struct leaves open cleanly!
   - Enforce complete bijective `shredded_structs` validation in `CetraFileMeta::read_from_with_tail`: (a) every top-level `Struct` / `List<...<Struct>>` in `schema` MUST have a corresponding `ShreddedStructDir` (rejecting files with `Struct` when `FLAG_HAS_SHREDDED_STRUCTS == 0`); (b) every `pidx in num_logical_cols..num_phys_cols` is owned by **exactly one** entry in `shredded_maps ∪ shredded_structs` (disjoint, no orphans, `phys_col_id in num_logical_cols..num_phys_cols`); (c) unique sorted `logical_col_idx`, `children[i].field_idx == i as u16`, `list_depth <= MAX_NESTING_DEPTH`, exact match to schema's `Struct`/`List<...<Struct>>` structure, `col_dir[pidx].logical_col_id == dir.logical_col_idx`; (d) struct children have `(col_flags & COL_FLAG_IS_SHREDDED_SUBCOL) == 0` and `(col_flags & COL_FLAG_IS_VARLEN_CHILD) != 0` iff under `>= 1` `List` ancestor; (e) logical & map sub-cols have `COL_FLAG_IS_VARLEN_CHILD == 0`; (f) every `BlockEntry` of a `COL_FLAG_IS_VARLEN_CHILD` column has `blk.null_count == 0`.
   - In `reader/eval.rs`, `reader/payload.rs`, and `reader/mod.rs`: handle shredded `Struct` / `List<...<Struct>>` parent columns in `ensure_p1_col_with_meta` (`eval.rs:2562`) by decoding ONLY the outer validity bitmap into a dedicated `DecodedPhase1::OuterNulls(Option<Bitmap>)` variant (enforcing the exact same strict `Encoding::Const` validation as `decode_shredded_list_header`, and updating `eval.rs:2614` to resolve `dt = &meta.phys_col_types[pidx]` instead of `&fields[cd.logical_col_id]`, NEVER calling `decode_mini_block` on shredded parents and NEVER storing a partial column in `DecodedPhase1::Col`!):
     - Update `eval_phase1_mb_narrow_impl` (`eval.rs:2118`), `eval_filter_expr_3vl` (`eval.rs:2359`), and `eval_narrow_sub_disjunct` (`eval.rs:1917–1928`) to handle `DecodedPhase1::OuterNulls(opt_bm)` for `IsNull`, `IsNotNull`, AND non-null predicates (returning all-zeros in 2VL, and `(Bitmap::new_zeroed(mb_row_count), valid_bm)` in 3VL so `NOT (struct_col = x)` evaluates to `UNKNOWN` on NULL rows), and add `DecodedFlat::Struct { .. } => Bitmap::new_zeroed(n)` in `eval_flat_pred` (`eval.rs:2899`).
     - Exclude shredded structs from `preload_always_matched_col` (`eval.rs:156`), ignore/discard `DecodedPhase1::OuterNulls` in `materialize.rs` and `payload.rs:1732, 2089` so Phase-2 always runs full shredded-struct reconstruction, and add `DecodedPhase1::OuterNulls(_) => {}` in BOTH `clone_decoded_p1_for_wave` (`payload.rs:3703`) AND `reader/mod.rs:2326–2341` (`take_rows` wave cloning)!
   - Include all projected shredded struct child `pidx`s in `RgIoPlan::phase2_only_phys_cols`, update `preload_proj_dicts` (`materialize.rs:60`, called at `materialize.rs:119` [`materialize_phase2_mbs`], `materialize.rs:204` [`materialize_take_mbs`], and `payload.rs:2478` [`resolve_and_materialize_take_rg_fused`]) to preload dicts over ALL projected physical columns (`plan.all_phys_cols()` / expanding `proj_indices` with all projected shredded struct child `pidx`s!), and pass `DictSource<'_>` / `&HashMap<usize, Arc<FileDict>>` (NOT a single `Option<&FileDict>`!) across **both** `threads <= 1` and `threads > 1` materialization paths so `DT01`-encoded shredded struct leaves (e.g. `events.name`) decode cleanly on single-threaded, multi-MB (`inner_threads == 1`), and multi-threaded paths:
     1. `reader/materialize.rs:497–620` (`materialize_phase2_mb_with_meta`, BOTH `threads <= 1` at `497–516` AND `threads > 1` at `520–620`): preload `pre_dicts` over all projected physical columns and pass `DictSource` / `&pre_dicts` into `decode_uncached_p2_non_payload_col_with_meta`.
     2. `reader/materialize.rs:1213–1329` (`materialize_take_mb_with_meta`, BOTH `threads <= 1` at `1213–1234` AND `threads > 1` at `1242–1329`): preload `pre_dicts` over all projected struct child `pidx`s and pass `DictSource` / `&pre_dicts` into `decode_non_payload_take_with_meta`.
     3. `reader/payload.rs:1728–1778, 1795–1807, 2109–2127` (`resolve_and_materialize_single_mb_fused` & Stage B fallback at `2109–2127`): populate `Stage1Ctx::pre_dicts: Arc<HashMap<usize, Arc<FileDict>>>` over all projected struct child `pidx`s so `Stage1Task::IndepCol` and Stage B fallback decode `DT01`-encoded leaves cleanly.
     4. `reader/payload.rs:2188–2200, 2478–2509` (`resolve_and_materialize_take_rg_fused`): preload `pre_dicts` over all projected physical columns via `preload_proj_dicts` (`payload.rs:2478`) and pass `Arc<HashMap<usize, Arc<FileDict>>>` in `TakeStage1Ctx` so `TakeStage1Task::NonPayloadCol` decodes `DT01`-encoded leaves cleanly.
   - Reconstruct full `Struct` / `List<...<Struct>>` trees recursively across ALL read paths: full scan, masked Phase-2 scan, fused parallel Phase-2 (`reader/payload.rs::resolve_and_materialize_single_mb_fused`), `take_rows` & fused parallel `take_rows` (`reader/payload.rs::resolve_and_materialize_take_rg_fused` at `payload.rs:2148`), `top_k`, and `read_non_payload_rg_batch` (`reader/mod.rs:3646–3686`, adding non-`ExternalPayload` shredded struct child `pidx`s to `phys_cols` so `ensure_dicts_loaded(&dict_cols)` preloads `DT01` dicts for shredded leaves during GDPR reads!).

### Tests
- `writer::tests::struct_and_nested_list_of_struct_shredding_roundtrip_with_nulls_and_empty_lists` (covers 0-field `Struct`, top-level `Struct`, `List<Struct>`, and 2-level `List<Struct<..., tool_calls: List<Struct<...>>>>` with null rows, null struct items, null leaf fields, 0-byte `ConstEmptyCollection`, 0-row files, and `DT01` dict-encoded leaf fields).
- `writer::tests::list_of_struct_over_65535_items_in_single_mini_block_roundtrip` (1,000 rows × 70 items = 70,000 nested items in 1 mini-block INCLUDING `> 65,535` nulls on a `DT01`-dict-encoded leaf column; verifies `BlockEntry::null_count == 0`, exact `ColumnDirEntry::null_count_total`, zero `u16` overflow, bit-exact read/take/verify).
- `codec::nested::tests::struct_inside_map_and_fixed_size_list_inline_roundtrip` (User A3).
- `reader::tests::shredded_struct_corrupt_tree_orphan_pidx_and_varlen_mismatches_rejected` (including exponential nested-struct DoS rejection AND non-zero `counts_d[r]` under a NULL list row rejected as `Corrupt`).

### Done When
- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --all-features --test cetra_bench -- -D warnings`
- `cargo nextest run -p cetra-format`
- `just check-format-msrv`

### Commit
`feat(format): add Struct and recursive List<Struct<...>> physical-column shredding`

---

## Phase 1b.5 — Nested `ExternalPayload` + `CR01` Top-Level Row Indexing, `ScanRequest::field_paths` Pruning, & Dotted-Path `SubstringQuery`

**Goal:** Enable shredded nested `Utf8`/`Binary` child fields (e.g. `messages.content`) to use `ExternalPayload` + `.ctpk` + `CR01` indexed by top-level file-global `row_id`s, add `ScanRequest::field_paths` physical-column I/O pruning, and support dotted-path `SubstringQuery` (`LIKE`/`ILIKE`) and GDPR erasure on nested `ExternalPayload` columns.

### Edit
- `crates/format/src/{format.rs, gdpr.rs}`
- `crates/format/src/payload/mod.rs`
- `crates/format/src/writer/{mod.rs, rg_encode.rs, tail.rs, concat.rs, tests.rs}`
- `crates/format/src/reader/{meta.rs, mod.rs, plan.rs, eval.rs, materialize.rs, payload.rs, stream.rs, top_k.rs, verify.rs, tests.rs}`
- `crates/storage/src/engine/cetra_source.rs`

### Contracts

```rust
// crates/format/src/reader/mod.rs — new field on `ScanRequest` (default: HashMap::new()):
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

// crates/format/src/reader/meta.rs — shared path resolvers:
pub(crate) struct ResolvedFieldPath {
    pub(crate) root_logical_col: usize,
    pub(crate) phys_col_id: usize,
    pub(crate) leaf_type: PhysicalType,
    /// Ordered chain of ALL ancestor `StructEncoded` AND `ShreddedListHeader` physical columns
    /// (outermost -> innermost) needed to apply ancestor Struct/List NULL masks and map top-level
    /// row masks <-> nested item masks. Empty ONLY for top-level logical columns.
    pub(crate) ancestor_headers: Vec<usize>,
    pub(crate) is_varlen_child: bool,
}
impl CetraFileMeta {
    /// Resolves `dotted_path`: checks exact top-level `self.schema_meta.schema.index_of(dotted_path)`
    /// FIRST (so top-level column names containing `.` are never shadowed!), then traverses `shredded_structs`
    /// using greedy child-field matching (checking `field.name == rem` first, then `rem.strip_prefix(&field.name).and_then(|r| r.strip_prefix('.'))`
    /// so struct child field names containing `.` like `http.method` resolve cleanly!), collecting every ancestor
    /// `StructEncoded`/`ShreddedListHeader` `phys_col_id` into `ancestor_headers`.
    pub(crate) fn resolve_field_path(&self, dotted_path: &str) -> Result<Option<ResolvedFieldPath>, FormatError>;
    /// Inverse helper reconstructing `"messages.content"` for `pidx` (used by `gdpr.rs::derive_write_options_from_meta`).
    pub(crate) fn phys_col_path(&self, pidx: usize) -> Option<String>;
}

// Varlen `PayloadRefs` + `CR01` wire invariants (`COL_FLAG_IS_VARLEN_CHILD | COL_FLAG_IS_PAYLOAD_REFS`):
// 1. `PAYLOAD_REFS_MODE_SPLIT_INLINE` is FORBIDDEN on `COL_FLAG_IS_VARLEN_CHILD` columns:
//    - Writer: add `allow_split_inline: bool` to `encode_payload_refs_adaptive` (`payload/mod.rs:651`), passing `false`
//      for varlen children so varlen `PayloadRefs` use subchunked/monolithic mode immediately after the 8-byte
//      `(item_count: u32 LE, null_count: u32 LE)` header.
//    - Reader: `CetraFileMeta::read_from_with_tail` MUST reject any `COL_FLAG_IS_VARLEN_CHILD` block where
//      `blk.payload_split_inline_prefix_len()?.is_some()` with `FormatError::Corrupt`, AND the varlen `PayloadRefs`
//      header-stripping helper MUST ALSO reject `inner.first() == Some(&PAYLOAD_REFS_MODE_SPLIT_INLINE)` as `Corrupt`
//      (defense-in-depth against a crafted block with zeroed `min_inline[0..4]`).
// 2. `encode_payload_refs_l0_from_bytes` (`payload/mod.rs:297`, truncation at `325`; callers at `writer/rg_encode.rs:1436`,
//    `writer/mod.rs:1716`, `payload/mod.rs:4313`): return exact `u32` `null_count` (never truncating to `u16::MAX`!)
//    so varlen `L0Fast` `ExternalPayload` children with `> 65,535` items write accurate 8-byte headers and `ColumnDirEntry::null_count_total`.
// 3. Ancestor NULL masking invariant (BOTH write & read, blocking false-positive CR01/trigram hits & GDPR leaks on placeholder bytes!):
//    - On write (`rg_encode.rs`): compute the active-slot validity mask across every ancestor `Struct` and `List` validity bitmap.
//      Any nested child slot whose ancestor `Struct` or `List` is NULL MUST be masked out BEFORE `.ctpk` chunk interning,
//      `CR01` recording, and `TrigramBloom` insertion (emitting `PayloadRefRow::Null` when nullable, or empty/skipped from
//      `.ctpk`/`CR01`/trigrams when non-nullable).
//    - On read (`eval.rs`): intersect the top-level / item-level mask with every ancestor `StructEncoded` AND `ShreddedListHeader`
//      validity bitmap when evaluating `SubstringQuery`.
// 4. `CR01` header `total_rows == postscript.row_count` (top-level file-global row IDs, NEVER nested item indices).
//    When an active (non-null-ancestor) nested item `k` belongs to top-level file-global row `r` and references chunk `c`,
//    the writer records `(chunk_id = c, row_id = r)` deduplicated per `(c, r)`.
// 5. `plan.rs` null pruning (`plan.rs:613, 662, 788`) checks
//    `blk.encoding == Encoding::ConstNull || (blk.block_flags & BLOCK_FLAG_ALL_NULL) != 0 || blk.null_count == blk.row_count`
//    so varlen child blocks (which always have `blk.null_count == 0`) prune `ConstNull` blocks accurately!
```

### Steps
1. Implement `resolve_field_path` (top-level `index_of` first, then dotted traversal populating `ancestor_headers`) and `phys_col_path` on `CetraFileMeta` (`reader/meta.rs`); in `CetraFileMeta::read_from_with_tail`, validate `(cd.col_flags & COL_FLAG_IS_PAYLOAD_REFS != 0) == (cd.locality_group == LocalityGroup::ExternalPayload)`, require `matches!(phys_col_types[pidx], PhysicalType::Utf8 | PhysicalType::Binary)` for every `ExternalPayload` column, and reject `SplitInline` on `COL_FLAG_IS_VARLEN_CHILD`; add `field_paths` to `ScanRequest` (`Default`, `Debug`, `PartialEq`, plus validation per Contracts); and initialize `field_paths: HashMap::new()` in `crates/storage/src/engine/cetra_source.rs:3227`.
2. Update `payload/mod.rs` (`allow_split_inline: bool` on `encode_payload_refs_adaptive` at `651`, updating all call sites at `writer/rg_encode.rs:1284, 1623`, `writer/mod.rs:1792, 1873, 1924`, and `payload/mod.rs` tests `4885, 4993, 5288, 5308, 5350`; exact `u32` `null_count` return from `encode_payload_refs_l0_from_bytes` at `297`/`325`, updating its callers at `writer/rg_encode.rs:1436`, `writer/mod.rs:1716`, and `payload/mod.rs:4313`) and `writer/{mod.rs, rg_encode.rs, tail.rs, concat.rs}`:
   - Add `pub(crate) fn phys_col_id_for_path(&self, path: &str) -> Option<usize>` on `CetraWriter` (`writer/mod.rs`) for GDPR/repack `prechunked` key remapping.
   - Match dotted paths in `options.payload_cols` and `options.narrow_trigram_cols` against the static `shredded_structs` tree in `CetraWriter::new_inner`, assigning `LocalityGroup::ExternalPayload` / `COL_FLAG_IS_PAYLOAD_REFS` / `COL_FLAG_HAS_TRIGRAM_INDEX` on the matched leaf `PhysColWriteState` (and setting `phys_col_meta[pidx].has_non_dict_data_block = true` at `writer/mod.rs:2245` so `finish_into_inner` emits `NarrowTrigram` inline-payload blooms).
   - During `write_batch` (`writer/mod.rs:1017, 1118–1265, 1318, 1435, 1454, 1473–1551` & `writer/concat.rs`): keep nested `ExternalPayload` inside `rg_buf_cols` while updating `has_local_payload_cols` (`1017`), `estimate_slice_local_payload_raw_bytes` (`1318`), `estimate_slice_non_payload_bytes` (`1435`), `estimate_slice_non_payload_materialized_bytes` (`1454`), `rg_buf_est_non_payload_bytes`, `rg_buf_cur_mb_col_raw`, `reprobe_rg_buf_non_payload_stored_bytes`, `slice_fits_mb_raw_cap` (`MAX_COL_MB_RAW_BYTES`), and `estimate_slice_non_payload_stored` to exclude nested `ExternalPayload` raw bytes from non-payload caps (and include them in local payload byte accounting when only nested `ExternalPayload` exists!), flushing the RG when accumulated nested-payload raw bytes exceed `max_row_group_bytes.min(MAX_RG_RAW_BUFFER_BYTES)` in **both** `L0Fast` and `L1Compact` modes (not gated behind `is_local_payload`, so `concat_rg_column` never exceeds `MAX_BATCH_DECODED_BYTES`).
   - On RG flush: in sequential `flush_rg_columns` (`rg_encode.rs:322–437`), defer any `ExternalPayload` leaf of a `LocalityGroup::Core` shredded struct to Phase C (written into `wide_buf` after `wide_offset` is finalized, mirroring `deferred_wide_residuals` at `rg_encode.rs:320` and the parallel path); apply ancestor `Struct`/`List` NULL masking before `.ctpk` chunk interning, `CR01` recording, and `TrigramBloom` insertion; encode varlen `ExternalPayload` leaves with the 8-byte `(item_count, null_count)` header + non-`SplitInline` `PayloadRefs` (`L0P2` or `.ctpk` embedded/external), fixing `rg_encode.rs:1553` (resolve `is_binary` from physical column type, NOT `self.schema.fields()[cidx]`, avoiding out-of-bounds panic on L0 GDPR rewrites!) and `rg_encode.rs:1587–1600, 1632–1645` (for `COL_FLAG_IS_VARLEN_CHILD` `ExternalPayload`, set `BlockEntry::null_count = 0`, check `null_count_usize > 0` for `BLOCK_FLAG_HAS_NULLS`, write exact `u32` `null_count` into the 8-byte header, and accumulate it via `u32::saturating_add` into `phys_col_meta[pidx].null_count_total`), mapping each active nested item's chunk refs back to its owning top-level file-global `row_id` via the parent list offset chain when feeding `CR01` (deduplicating `(chunk_id, row_id)`). For narrow trigram nested `Utf8` leaves, build per-block `TrigramBloom` over all active non-null nested items (and push `None` into `self.narrow_trigrams[&pidx]` on `ConstNull` / 0-item varlen mini-blocks so `filters.len() == phys_blocks[pidx].len()` at `writer/mod.rs:2244` always holds).
   - Update `write_batch_with_prechunked_refs` (`writer/mod.rs:1974–2027`) AND `rg_encode.rs` mini-block slicing so varlen child entries in `prechunked: &HashMap<usize, Vec<PayloadRefRow>>` are sliced by the ancestor `List` offset span covering `[offset..offset + take]` (at RG level) and `[row_off..row_off + mb_len]` (at mini-block level) — NEVER by top-level row indices!
3. Update `reader/{plan.rs, eval.rs, payload.rs, materialize.rs, stream.rs, top_k.rs, mod.rs}`:
   - Replace `Vec<Vec<(usize, SubstringQuery)>>` across `mod.rs`, `stream.rs`, `top_k.rs`, `plan.rs`, and `eval.rs` with `ResolvedSubTarget { phys_col: usize, ancestor_headers: Vec<usize>, is_varlen_child: bool }`. In `build_rg_io_plan` (`plan.rs:984–988`), insert BOTH `target.phys_col` AND every `h` in `target.ancestor_headers` into `phase1_set` for each `ResolvedSubTarget` (needed for narrow dotted-path `SubstringQuery` when the parent struct is unprojected!).
   - Fix `plan.rs:613, 662, 788` `ConstNull` / `BLOCK_FLAG_ALL_NULL` pruning checks.
   - Collect `proj_payload_cols: Vec<usize>` / `has_payload_proj` over projected **physical** columns (respecting `req.field_paths`, so omitting `messages.content` skips `.ctpk` open completely!) across ALL 10 read sites (`mod.rs:1804, 2549, 2663, 2764, 3262, 3430`, `stream.rs:258, 773`, `payload.rs:362, 2873`) AND ALL multi-wave callers (`payload.rs:482`, `stream.rs:1325`, AND `mod.rs:2350` in `take_rows_inner`!). Pass BOTH logical `proj_indices: &[usize]` AND physical `proj_payload_cols: &[usize]` into `eval_phase1_mbs` (`eval.rs:75`, updating ALL callers at `mod.rs:3003, 3329, 3523`, `top_k.rs:1647` passing `&[]`, and `reader/tests.rs:6717`), and pass physical `proj_payload_cols` (NEVER logical `proj_indices`, since both are `&[usize]`!) into `can_defer_payload_p1_via_cr01` (`mod.rs:824`, updating BOTH callers at `mod.rs:2806` and `stream.rs:1027`!), `eval_phase1_mbs_batched_payload` (`eval.rs:258`, updating callers at `eval.rs:106` and `stream.rs:1162`!), `eval_phase1_mb` (`eval.rs:706`, updating ALL callers at `eval.rs:212`, `stream.rs:1186`, and `stream.rs:1357`!), and `resolve_rg_payload_chunks` (`payload.rs:2863`, updating `payload.rs:482`, `stream.rs:1325`, AND `mod.rs:2350`!)!
   - In `plan.rs`, `materialize.rs`, `payload.rs`, `top_k.rs`, and `take_rows_with_limits_and_map_proj` / `take_rows_inner` (`reader/mod.rs:1597`): accept and apply `req.field_paths` (validating `req.field_paths` **before** early-empty returns in `scan_inner` at `reader/mod.rs:1197`, `scan_iter` at `reader/stream.rs:230–265`, and `take_rows_inner` at `reader/mod.rs:1629`, matching `map_projections` and `validate_top_k_request`!) to compute `proj_schema` and prune unreferenced sibling struct child `pidx`s from `RgIoPlan`.
     - In `top_k.rs`: inside **BOTH** `validate_top_k_request` (`top_k.rs:607–695`, called by `scan_top_k_files` at `703, 733–747`!) AND `scan_top_k_inner` (`top_k.rs:1020–1110`), validate `req.field_paths`, compute and return the **pruned** `proj_schema` (so `scan_top_k_files`'s `proj_schema != expected_proj_schema` check succeeds even when unprojected sibling struct fields differ across files and rejects invalid `field_paths` on empty/pruned files!), switch `sq.column` from `schema.index_of` to `self.meta.resolve_field_path` checking `leaf_type == PhysicalType::Utf8`, and thread `req.field_paths` into `self.take_rows_inner(...)` (`top_k.rs:1746`) so `DecodedBatch::concat(proj_schema, ...)` (`top_k.rs:1777`) matches the pruned batches!
     - **Pruned `ConstNull`/`ConstEmptyCollection` invariant:** when `req.field_paths` prunes sibling fields of a projected `Struct` or `List<...<Struct>>`, any mini-block whose parent header is `Encoding::ConstNull` or `Encoding::Const` (`BLOCK_FLAG_CONST_EMPTY_COLLECTION`) MUST construct `ScalarValue::Null(pruned_dt)` / `ScalarValue::List { item_type: pruned_inner, values: Vec::new() }` using the **pruned** field type from `proj_schema` (NEVER `meta.schema().fields()[cidx].data_type`, which would fail `DecodedBatch::try_new(proj_schema, ...)` with `SchemaMismatch`!).
   - In `reader/mod.rs`, `reader/stream.rs`, `reader/eval.rs`, `reader/payload.rs`, and `reader/materialize.rs`:
     - **Wave-1 CR01 deferral & Wave-2 fetch:** Defer `ancestor_headers` in Wave 1 alongside deferred CR01 `ExternalPayload` substring columns whenever all Phase-1 consumers of an ancestor header are deferred CR01 `ExternalPayload` substring columns (and not required by any non-deferred P1 predicate/filter/narrow-sub); load those deferred `ancestor_headers` on demand via `load_blocks_on_demand` inside `eval_cr01_col_in_rg` / `eval_inline_fast_path_blocks` / `eval.rs:614` ONLY for candidate mini-blocks. Crucially, track every Wave-1-deferred `pidx` that is ALSO needed by Phase 2 (e.g., `SELECT messages.role WHERE messages.content ILIKE '%rare%'` where `messages` header is in both `phase1_set` and `phase2_set`, so `plan.rs:1068–1072` excluded it from `phase2_only_phys_cols`!) and pass those `deferred_p2_phys_cols` into `collect_p2_candidate_ranges_and_dicts` (`mod.rs:892, 3037`, `stream.rs:1245`, passing `&[]` at `mod.rs:2918, 3462, 3554` and `stream.rs:1089`) so Wave 2 fetches any uncached deferred headers for surviving `active_mbs` only (preserving 0 extra GETs on 0-hit queries while never missing Phase-2 headers on direct short-needle `CR01` hits!).
     - **Varlen Phase-1 decoding & mask folding (`eval.rs`):** Update `ensure_p1_col_with_meta` (`eval.rs:2582–2589, 2604–2616`), the parallel missing-block decode loop in `eval_phase1_mbs_batched_payload` (`eval.rs:621–633`), AND the parallel missing-block decode loop in `eval_phase1_mb` (`eval.rs:857–875`) so `COL_FLAG_IS_VARLEN_CHILD` blocks decode via `decode_varlen_child_block` / 8-byte-stripped `decode_payload_refs_flat(&body, item_count, ...)` (rejecting `PAYLOAD_REFS_MODE_SPLIT_INLINE`, and using `expected_item_count` from decoded `ancestor_headers` on `ConstNull` / `Const`, NOT top-level `mb_row_count`). Across `eval_narrow_sub_disjunct` (`eval.rs:1855–1931`, BOTH raw fast path AND `ensure_p1_col_with_meta` fallback!), `eval_inline_fast_path_blocks`, `eval_cr01_col_in_rg` (including `decode_cand_blocks` for `Cr01BoundaryPlan::Candidates` & `Cr01PackPlan::Long` at `eval.rs:1274–1328, 1389–1522` mapping each matching `item_idx` back to its owning top-level `local_r` before setting `clause_matched[pos]` / `remaining[pos]` at `1435, 1518`), and `eval_payload_refs_substring_batch` callers (`eval.rs:657–690, 895–924`), decode ancestor `StructEncoded` validity & `ShreddedListHeader` offsets+validity to expand top-level `mask` → active item-level `item_mask` (masking out NULL ancestor structs/lists!), evaluate on items, and fold ANY matching item bit back to its owning top-level `mb_row_count` bitmap!
     - **ALL remaining `decode_payload_refs_{flat,selected}` sites for varlen `ExternalPayload`:** Update EVERY varlen `PayloadRefs` decode pipeline (stripping the 8-byte header, rejecting `PAYLOAD_REFS_MODE_SPLIT_INLINE`, sizing `ConstNull` by `expected_item_count`, and expanding top-level `mask`/`local_indices` to nested `item_mask` via ancestor `ShreddedListHeader` offsets):
       1. `reader/payload.rs:507–616` (`ensure_rg_payload_refs_decoded`, both `ConstNull` at `524–533` and parallel/sequential decode at `573–586, 597–611`),
       2. `reader/mod.rs:1935–2059` (`take_rows_inner`, both `ConstNull` at `1937–1950` and parallel/sequential decode at `2010–2026, 2038–2055`),
       3. Cache-miss fallbacks at `reader/payload.rs:2306–2357` (`assemble_fused_take_mb`), `reader/materialize.rs:444–471` (`materialize_phase2_mb_with_meta`), and `reader/materialize.rs:1170–1200` (`materialize_take_mb_with_meta`).
     - **Phase-2 & `take_rows` varlen `PayloadRefs` wave planning & fused materialization (`payload.rs` & `materialize.rs`):**
       - Pass `rg_idx` + `read_block` (or pre-decoded per-MB ancestor list offset tables + struct validity masks) into `plan_payload_waves`, `plan_payload_waves_with_caps`, `split_payload_waves_multi` (`payload.rs:618–692, 1056`, updating callers at `stream.rs:1430`, `mod.rs:2085, 2299`, and `reader/tests.rs:10546–10811`), `resolve_rg_payload_chunks` (`payload.rs:2863`), `resolve_rg_payload_chunks_from_by_pack` (`payload.rs:2777`), `collect_chunk_refs_for_mbs` (`payload.rs:2939`), AND `max_mb_col_decoded_bytes` (`payload.rs:3024–3115`, called at `mod.rs:2108` during `take_rows_inner`) so varlen `ExternalPayload` leaves map each top-level row `r` to its active nested item range `[start..end)` (NEVER indexing `FlatPayloadRefs`/`SelectedPayloadRefs` by top-level `r`!), enforce `MAX_ROW_PAYLOAD_BYTES` per nested item, and split waves on top-level row boundaries!
       - In `resolve_and_materialize_single_mb_fused` (`payload.rs:1728+`), `resolve_and_materialize_take_rg_fused` (`payload.rs:2148+`), `materialize_phase2_mb_with_meta` (`materialize.rs:472+`, BOTH `threads <= 1` and `threads > 1`!), and `materialize_take_mb_with_meta` (`materialize.rs:1205+`, BOTH `threads <= 1` and `threads > 1`!): exclude any shredded struct containing a nested `ExternalPayload` leaf from `Stage1Task::IndepCol` / `TakeStage1Task::NonPayloadCol` (which run before `resolved_chunks` exists!) and reconstruct it in Stage B (`run_stage_b_task_static` at `payload.rs:1415–1427`) / Step 4 (`assemble_fused_take_mb` at `payload.rs:2227–2237`) / post-resolution phase using `resolved_chunks` and borrowing `&decoded_p1` (never `.remove()` on child `pidx`s in case `req.projection` has duplicate indices!). Thread `pre_dicts: &HashMap<usize, Arc<FileDict>>` (and `field_paths`) into BOTH `run_stage_b_task_static` and `assemble_fused_take_mb` so sibling `DT01`-dict-encoded leaves (e.g. `messages.role` alongside `messages.content`) decode cleanly, and at `payload.rs:2510–2534` build `u32_indices`/`mask_opt` whenever a payload-bearing shredded struct is projected (or reconstruct directly from `job.local_indices`)!
4. Update `reader/verify.rs` (`verify_payload_refs_against_pack` at `101–160`) and `reader/mod.rs::verify_full`: iterate `0..num_phys_cols` for all `COL_FLAG_IS_PAYLOAD_REFS` columns; on `COL_FLAG_IS_VARLEN_CHILD` blocks, strip the 8-byte `(item_count, null_count)` header (rejecting `PAYLOAD_REFS_MODE_SPLIT_INLINE`), cross-check `item_count` against the parent `ShreddedListHeader`'s total item count for that mini-block, and validate every `PayloadRefRow::Chunks` ref.
5. Update `crates/format/src/gdpr.rs` & `reader/mod.rs::read_non_payload_rg_batch`:
   - In `read_non_payload_rg_batch`: for shredded structs containing a nested `ExternalPayload` child `pidx`, emit empty `""`/`b""` placeholders of length `item_count` while preserving exact list offsets and struct validity.
   - In `gdpr.rs`: update ALL 6 `payload_cols` discovery loops (`243, 414, 578, 649, 751, 949`) AND BOTH `opts.payload_cols`/`trigram_cols` loops in `derive_write_options_from_meta` (`gdpr.rs:1551–1599`, skipping `COL_FLAG_IS_SHREDDED_SUBCOL` and resolving names via `meta.phys_col_path(pidx)`) to iterate `0..meta.col_dir.len()` (`(col_flags & COL_FLAG_IS_PAYLOAD_REFS) != 0`), fix all 4 out-of-bounds `meta.schema().fields()[cidx]` sites (`gdpr.rs:279, 794` → `meta.phys_col_types[cidx] == PhysicalType::Utf8`; `gdpr.rs:416, 951` → `meta.phys_col_path(i).ok_or(Corrupt)?`), and remap `prechunked` keys from old `pidx` to output `writer.phys_col_id_for_path(&path)` via `meta.phys_col_path(old_pidx)` across ALL 4 `write_batch_with_prechunked_refs` call sites (`gdpr_rewrite_single_file_streaming` `gdpr.rs:541`, `repack_l1_cetra_preserving_packs` `gdpr.rs:657`, AND BOTH `gdpr_rewrite_day` branches — embedded-pack at `gdpr.rs:1031–1084` AND external-pack at `gdpr.rs:1168–1226`, in case input `shredded_maps` preceded `shredded_structs`). In Pass A, Pass B, `extract_rg_non_payload_and_refs`, and `gdpr_rewrite_day`, expand `mb_surv_mask` via ancestor `ShreddedListHeader` offsets (skipping NULL `List` ancestors matching `List::take` and Phase 1b.4's `counts_d[r] == 0` compaction, while retaining slots under NULL `Struct` ancestors matching `Struct::take` and masking them to `PayloadRefRow::Null` / empty!), emit `expected_item_count` / `item_mask.count_ones()` `PayloadRefRow::Null`s for varlen `Encoding::ConstNull` blocks (NOT `blk.row_count`), and strip the 8-byte header when reading/remapping varlen `PayloadRefs`.

### Tests
- `reader::tests::field_paths_prunes_unreferenced_struct_children_io` (using `SimulatedS3Reader` byte/GET counters: projecting only `messages.role` reads strictly fewer bytes, skips `messages.content` blocks, never opens `.ctpk`, AND cleanly returns pruned-schema `ConstNull` / `BLOCK_FLAG_CONST_EMPTY_COLLECTION` mini-blocks without `SchemaMismatch`).
- `reader::tests::nested_external_payload_cr01_substring_search_and_embedded_pack` (WildChat-shaped `messages: List<Struct<role, content>>` with `payload_cols = ["messages.content"]`, embedded `.ctpk`, `ILIKE` short + long + boundary search via `CR01` returning exact top-level rows in minimal GETs, plus `top_k` with `field_paths` + `verify_full`).
- `reader::tests::nullable_struct_and_list_placeholder_bytes_excluded_from_cr01_and_substring` (verifies placeholder bytes under NULL `Struct` and NULL `List` ancestors produce 0 false-positive `SubstringQuery` / `CR01` hits and are never interned into `.ctpk`).
- `gdpr::tests::nested_external_payload_erasure_purges_child_chunks_zero_bytes_remaining`.

### Done When
- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --all-features --test cetra_bench -- -D warnings`
- `cargo nextest run -p cetra-format`
- `just check-format-msrv`

### Commit
`feat(format): add nested ExternalPayload CR01 indexing, field_paths pruning, and dotted SubstringQuery`

---

## Phase 1b.6 — Remove `Events`/`Links` from `cetra-format`, Zero-Copy Storage Bridge, Fuzz Seeds, Docs, & Full M1 Gates

**Goal:** Delete legacy `Events`/`Links` types and wire tags from `cetra-format`, bridge `cetra_column::{EventsData, LinksData}` zero-copy to canonical `List<Struct<...>>` in `crates/storage/src/format_io/convert.rs`, regenerate `v1-draft` fuzz seeds, sync docs/specs, and pass every Milestone 1 zero-regression gate.

### Edit
- `crates/format/src/{lib.rs, format.rs, types.rs, column.rs, fuzz_entry.rs}`
- `crates/format/src/codec/{mod.rs, numeric.rs, nested.rs, zonemap.rs}`
- `crates/format/src/writer/{mod.rs, rg_encode.rs, concat.rs, tests.rs}`
- `crates/format/src/reader/{eval.rs, tests.rs}`
- `crates/format/tests/cetra_bench/schema.rs`
- `crates/storage/src/format_io/convert.rs`
- `fuzz/corpus/cetra_file/*`
- `docs/spec/03-storage.md`
- `docs/mvp-decisions.md`
- `docs/roadmap.md`

### Contracts

```rust
// Canonical post-1b.6 `Encoding` discriminant table (`crates/format/src/format.rs`, pre-freeze `v1-draft` — zero dead OTel holes!):
//   0  => ConstNull
//   1  => Const
//   2  => Rle
//   3  => ForBitpack
//   4  => DeltaBitpack
//   5  => Alp
//   6  => Dict
//   7  => Fsst
//   8  => BitpackBool
//   9  => Plain
//   10 => ListEncoded
//   11 => ShreddedMap
//   12 => PayloadRefs          (compacted from 14 after removing EventsStruct=12 & LinksStruct=13)
//   13 => FixedSizeListEncoded (compacted from 15)
//   14 => MapEncoded           (compacted from 16)
//   15 => StructEncoded        (compacted from 17)
//   16 => ShreddedListHeader   (compacted from 18)
// Update `Encoding::from_u8` (`format.rs:387`) and `fuzz_entry.rs:107, 155` (`% 32` [`0..=30`, `_ => Struct(...)`] / `% 17`).

// crates/storage/src/format_io/convert.rs — Canonical Events & Links Struct Shapes (matching crates/core/src/schema.rs:82-99):
//   DataType::Events <-> PhysicalType::List(Box::new(PhysicalType::Struct(vec![
//       FormatField::new("time", PhysicalType::timestamp_utc(), false),
//       FormatField::new("name", PhysicalType::Utf8, false),
//       FormatField::new("attributes", PhysicalType::Utf8, true),
//   ])))
//   DataType::Links <-> PhysicalType::List(Box::new(PhysicalType::Struct(vec![
//       FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
//       FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
//       FormatField::new("attributes", PhysicalType::Utf8, true),
//   ])))
//
// Mandatory canonical recognition in `convert.rs` (so `crates/storage/src/compaction/job.rs:1036, 1053` works unchanged!):
// (CRITICAL: canonical 3-field `Events`/`Links` `List<Struct<...>>` arms MUST appear BEFORE the generic `List` arms in
//  `from_format_type` [line 85], `from_format_scalar` [line 280], and `from_format_flat` [line 695]!)
// - `from_format_type` recognizes the exact 3-field `List<Struct<...>>` shapes above -> `DataType::Events` / `DataType::Links`.
// - `from_format_scalar` & `to_format_scalar` convert `ColScalarValue::{Events, Links}` <-> `FormatScalarValue::List { item_type: Struct(..), values }`
//   (handling `BLOCK_FLAG_CONST_EMPTY_COLLECTION` empty lists, and in `from_format_scalar` at `convert.rs:280` rejecting
//   `FormatScalarValue::Null(_)` elements or null `time`/`name`/`trace_id`/`span_id` fields as `FormatError::Corrupt`, mirroring `from_format_flat`!).
// - Write (`to_format_flat_owned` AND `to_format_flat_ref` at `convert.rs:460–550`):
//     `EventsData::into_parts()` -> `(offsets, times, names, attrs, attr_nulls)` moved directly into
//     `DecodedFlat::List { offsets, values: Flat(Struct { columns: [Timestamp(times), Utf8Raw(names), Utf8Raw(attrs, attr_nulls)] }) }` (0 copies!).
//     `LinksData::into_parts()` -> `(offsets, trace_ids, span_ids, attrs, attr_nulls)` moved directly into
//     `DecodedFlat::List { offsets, values: Flat(Struct { columns: [FixedSizeBinary(16, trace_ids), FixedSizeBinary(8, span_ids), Utf8Raw(attrs, attr_nulls)] }) }` (0 copies!).
// - Read (`from_format_flat`):
//     Unwraps `DecodedFlat::List { offsets, values }` (handling BOTH `DecodedColumn::Flat(Struct)` AND `DecodedColumn::Const(Struct/Null)` for `List::values`!):
//     * If `values.len() == 0` (e.g., mixed `[]` and `NULL` rows where `values` is `Const { value: Null(Struct(..)), len: 0 }` or empty `Flat(Struct)`): maps cleanly to empty `EventsData`/`LinksData` with the original `offsets`.
//     * Rejects `Const { value: Null(_), len > 0 }`, non-null-free element struct validity bitmaps (`struct_flat.has_nulls()`), or nulls in `c0`/`c1` (`FormatError::Corrupt`).
//     * Moves `DecodedColumn::Flat` child buffers zero-copy into `EventsData::try_new` / `LinksData::try_new` (single-pass UTF-8 via `Utf8Data::try_new`),
//       and transparently materializes `DecodedColumn::{Dict, Const, Rle}` children (e.g. `DT01` dict-encoded `events.name` or `ConstNull` `attributes`)!
```

### Steps
1. Delete `PhysicalType::{Events, Links}`, `EventItem`, `LinkItem`, `ScalarValue::{Events, Links}`, `EventsBuffer`, `LinksBuffer`, `DecodedFlat::{Events, Links}`, `Encoding::{EventsStruct, LinksStruct}` (including removing them from `writer/rg_encode.rs:2511–2532` and cleaning stale rustdoc comments at `format.rs:189` and `types.rs:215–218, 510`!), wire tags `254`/`255`, and `decode_events_body`/`decode_links_body` across `crates/format/src/` and `crates/format/src/lib.rs`. Compact `Encoding::{PayloadRefs..ShreddedListHeader}` to `12..=16` per Contracts and update `Encoding::from_u8` (`format.rs:387`) and `fuzz_entry.rs:107, 155` (`% 32` / `% 17`).
2. Update `crates/storage/src/format_io/convert.rs` (placing canonical `Events`/`Links` `List<Struct<...>>` arms BEFORE the generic `List` arms in `from_format_type`, `from_format_scalar`, and `from_format_flat`, updating BOTH `to_format_flat_owned` and `to_format_flat_ref` at `460–550`, plus `DecodedColumn::Const` handling for `List::values` in `from_format_flat`) per Contracts, updating `convert::tests::zero_copy_from_format_batch_preserves_buffer_pointers` (`convert.rs:860–1080`) to construct canonical `List<Struct<...>>` batches and assert zero-copy pointer identity for `EventsData` and `LinksData` (`names`, `trace_ids`, `span_ids`, `times`, `offsets`).
3. Update `crates/format/tests/cetra_bench/schema.rs` and `crates/format/src/fuzz_entry.rs` (including `valid_cetra_and_paired_seeds_verify_and_scan` at `fuzz_entry.rs:2002`) to construct `events` and `links` as canonical `List<Struct<...>>` and add embedded-`.ctpk`, Arrow-scalar, `FixedSizeList`, and nested `List<Struct<...>>` fuzz seeds (`cargo test -p cetra-format --lib fuzz_entry::tests::write_seed_corpus -- --ignored`). Verify Hot Tail size on `W1`–`W4` `spans` (with the +6 shredded `events`/`links` physical columns) remains `<= 192 KiB` (`DEFAULT_TAIL_HINT`)!
4. Update `docs/spec/03-storage.md` (embedded `.ctpk`, `FLAG_HAS_PACK_PATHS`, `FLAG_HAS_ARROW_SCHEMA`, `FLAG_HAS_SHREDDED_STRUCTS`, `COL_FLAG_IS_VARLEN_CHILD`, `MAX_PHYSICAL_COLUMNS = 8_192`, canonical Arrow `v1-draft` types, `Events`/`Links` as `List<Struct<...>>`), `docs/mvp-decisions.md` (amend `D-CF-4`/`D-CF-5` with M1b wire details), and `docs/roadmap.md` (Track `CF` Milestone 1b status).
5. Run all **Milestone 1 Zero-Regression Gates** (`00-design.md` § 4):
   - `just check-rust` (includes `check-format-boundary`, `check-ee`, `check-golden`, `deny-policy`, `--test cetra_bench` clippy)
   - `just check-format-msrv` (Rust `1.88.0`)
   - `just check-workflows` and `just check-docs`
   - Miri on pure-Rust/SIMD modules (`simd::`, `bitmap::`, `types::`, `column::`, `codec::{alp,fsst,lz4,zonemap}::`)
   - `cargo test -p cetra-format --lib fuzz_entry::tests::`
   - `big-server-vm`: `STATAM_BENCH_SCALE=full` `cetra_bench` (verifying stored bytes parity on `W1`–`W4`, Hot Tail `<= 192 KiB`, `0` S3 GET/byte regressions, CPU parity) AND 120 s sustained ingest A/B gate (`43k spans/s` baseline, zero regression).

### Tests
- `storage::format_io::convert::tests::zero_copy_from_format_batch_preserves_buffer_pointers` (explicitly asserts pointer identity for `EventsData` and `LinksData` through `List<Struct<...>>` + `Dict`/`Const`/`Rle` child materialization!).
- `rg -n '\bEventsBuffer\b|\bLinksBuffer\b|\bEventsStruct\b|\bLinksStruct\b|PhysicalType::Events|PhysicalType::Links' crates/format/src/` exits 1 (0 matches).
- `fuzz_entry::tests::replay_corpus_and_regressions` passes on all regenerated `v1-draft` seeds.
- `W1`–`W4` `spans` Hot Tail size verified `<= 192 KiB` (`DEFAULT_TAIL_HINT`).

### Done When
- `just check-rust`
- `just check-format-msrv`
- `just check-workflows`
- `just check-docs`
- `rg -n '\bEventsBuffer\b|\bLinksBuffer\b|\bEventsStruct\b|\bLinksStruct\b|PhysicalType::Events|PhysicalType::Links' crates/format/src/` exits 1 (0 matches)
- Miri gate passes with 0 UB
- `big-server-vm` `STATAM_BENCH_SCALE=full` `cetra_bench` + 120 s sustained ingest A/B gates pass

### Commit
`refactor(format,storage): migrate Events/Links to List<Struct>, regenerate v1-draft seeds, and verify M1 gates`
