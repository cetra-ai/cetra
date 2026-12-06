# Milestone 2a Plan — Read-Only `wasm32` Build, Open Sans-I/O Machines, & Reader/Pack Range-Planning Refactoring

## Summary

This plan implements **Milestone 2a** of the Cetra format (`cetra-format`) roadmap (`docs/plans/cetra-format/00-design.md` § 6) directly on top of the committed Milestone 1 (`cf/m1-cetra-format`, `0e46de0`) codebase. In 5 focused, sequential phases (`2a.1`, `2a.2`, `2a.3a`, `2a.3b`, `2a.3c`), it:
1. Introduces the read-only `wasm32-unknown-unknown` build (`write` feature gate, pure-Rust `ruzstd >= 0.9.1` trained-dictionary Zstd decoder with pre-init frame-header bounds checks and XXH64 content checksum verification strictly on `wasm32` + dev-dep parity testing, `FileReader` & OS thread gates, and `check-format-wasm` / expanded `check-format-msrv` under `-D warnings`),
2. Extracts pure-sync (`Send` on native) open Sans-I/O state machines (`OpenMachine`, `PackOpenMachine`) plus `DirPackResolver` and deterministic `<uuid>.ctpk` path resolution, and
3. Refactors `CetraReader` and `ChunkPackReader` internals (zero behavioral change) into reusable `pub(crate)` range planners and installers (`.cetra` blocks, `CR01`, `L0`, `top_k`, `.ctpk` sections), `staged_exact_reads` mode, and `pub(crate)` module/type/helper visibility — verified directly by `rustc`, all existing tests, and `check-format-wasm` so Milestone 2b (`PackFetchMachine`, `PackSearchMachine`, the wave steppers, `TakeRowsMachine`, `ScanMachine`, `AsyncCetraReader`/`object_store`, optional `arrow` API, and wire `v1` freeze) is planned directly against real compiled code.

## Prerequisites

- Milestone 1 (M1a + M1b-1 + M1b-2) is committed (`0e46de0`) and passing `just check-rust`, `just check-format-boundary`, `just check-format-msrv`, `just check-workflows`, and `fuzz_entry::tests::`.
- Install the `wasm32-unknown-unknown` target on both the default toolchain (`1.99.1`) and MSRV toolchain (`1.88.0`) before Phase `2a.1` verification:
  - `just format-wasm-toolchain` (`rustup target add wasm32-unknown-unknown`)
  - `just format-msrv-toolchain` (installs `1.88.0` + `rustup target add --toolchain 1.88.0 wasm32-unknown-unknown`)
- Work in a dedicated git worktree cut from Milestone 1's commit (never directly on `main`).

## Read First

- `docs/plans/cetra-format/00-design.md` (§ 2.1–2.4, § 3 `D-CF-2`–`D-CF-9`, § 4 Invariants & Gates, § 6 Milestone 2a / 2b)
- `AGENTS.md` (no compatibility shims, no `unwrap()`/`expect()` outside tests without invariant comment, `unsafe_code = "deny"` on `crates/format`, privacy-safe `Debug`/logs/errors, workflow `run:` steps call `just` recipes)
- `Cargo.toml`, `deny.toml`, `crates/format/Cargo.toml`, `justfile` (`check-format-boundary`, `check-format-msrv`), `.github/workflows/ci.yml` (`rust-policy`, `rust-format-msrv`)
- `crates/format/src/{lib.rs, error.rs, hooks.rs, format.rs, types.rs, column.rs, bitmap.rs, io.rs, parallel.rs}`
- `crates/format/src/codec/{mod.rs, dict.rs, fsst.rs, nested.rs, numeric.rs}`
- `crates/format/src/payload/{mod.rs, pack.rs, search.rs, posting.rs, chunk_row_index.rs}`
- `crates/format/src/writer/{mod.rs, rg_encode.rs, l0_payload.rs, tail.rs, concat.rs}`
- `crates/format/src/reader/{meta.rs, mod.rs, plan.rs, eval.rs, materialize.rs, payload.rs, top_k.rs, verify.rs, tests.rs}`

## What It Is, and What It Is Not

- **What works when Milestone 2a is done:**
  - `cetra-format` (`0.1.0`, `Apache-2.0`, `publish = true`, MSRV `1.88`) compiles cleanly with `-D warnings` under:
    - default features (`["write"]`) on native (`x86_64` / `aarch64`),
    - `--no-default-features --lib` on native and `wasm32-unknown-unknown` (read-only, pure-Rust `ruzstd >= 0.9.1` with trained Zstd dictionaries and XXH64 content checksums, zero C deps, zero OS threads, zero `std::fs`).
  - Pure-sync (`Send` on native) `OpenMachine`, `PackOpenMachine`, `DirPackResolver`, `format_pack_uuid`, `PackLocation`, and `resolve_pack_location` are public, tested, and shared directly with `CetraFileMeta::read_from_with_tail` and `ChunkPackReader::open_with_tail_hint`.
  - `CetraReader` and `ChunkPackReader` are refactored (with zero behavioral change and zero `dead_code` under `-D warnings`) into pure-sync range planners and installers (each existing sync method becomes plan → read → install with identical reads, GET counts and errors), `staged_exact_reads` mode, and `pub(crate)` visibility ready for Milestone 2b.
- **What is out of scope (deferred to later milestones):**
  - `PackFetchMachine` and `PackSearchMachine` (the existing pack fetch/search helpers — `prepare_frame_chunk_groups`, `read_ranges_remote_coalesced`, `fetch_frames_and_dict`, `trigram_section_cached`, `load_posting_buckets`, `filter_candidates_by_trigram` — perform their own I/O through `ChunkPackReader::reader`, so a reader-free machine can only reuse them once Phases `2a.3a`–`2a.3c` have extracted the pure range planners; they are built in M2b on that compiled code, see `00-design.md` § 6), the `'static + Send` wave steppers `Cr01PackPlanStepper`, `PackRowSearchStepper`, `Cr01ColEvalStepper` (with `plan_inline_fast_path_block_ranges` / `eval_inline_fast_path_blocks_with_partials`, which only the stepper would use) and the `ChunkPackReader` accessors `is_remote()` / `retained_tail_start()` / `read_raw_ranges()`, `StagedRangeReader`, `StagedPackResolver`, `TakeRowsMachine`, `ScanMachine`, `drive_take_sync`/`drive_scan_sync`, runtime-agnostic `Send`/`!Send` `AsyncRangeReader`/`AsyncCetraReader`, optional `object_store`/`hf://` integration, optional `arrow` feature (`RecordBatch` bridge + `ArrowCetraWriter`/`ArrowCetraReader`/`AsyncArrowCetraReader`), and wire format `v1` freeze → **Milestone 2b** (planned directly against the real post-M2a compiled code).
  - Standalone CLI, Python, DuckDB, DataFusion, TS/WASM npm package, and `cetra.sh/format` site → **Milestones 3–8**.
  - Miri UB pass across `cetra-format` → **Deferred until after all milestones** per user instruction.

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D-CF-3** | `cetra-format` stays `Apache-2.0`, `publish = true`, MSRV `1.88`, zero workspace deps; `cetra-column` stays private `MIT`, `publish = false`. |
| **D-CF-4** | Dual-mode `.ctpk` (embedded via `FLAG_EMBEDDED_PACK`, deterministic external `<parent>/<uuid>.ctpk` + optional `FLAG_HAS_PACK_PATHS`), non-`Seek` streaming headers. |
| **D-CF-8** | Pure-sync Sans-I/O state machines drive sync, async `Send`, and `wasm32` `!Send` callers with zero `block_on`; `ruzstd` compiles only on `wasm32` (plus `[dev-dependencies]` for native parity testing). |
| **User Miri** | Skip Miri during Milestone 2a implementation/gates; Miri runs once after all milestones are implemented. |

## Versions

Only one new crate is added in Milestone 2a (for `wasm32` read-only Zstd decompression + dev-dep parity testing):

| Crate | Version | Where | Why |
|---|---|---|---|
| `ruzstd` | `0.9.1` (`default-features = false, features = ["std", "hash"]`; verify latest `>= 0.9.1` via `cargo info ruzstd` before editing `Cargo.toml`) | Root `[workspace.dependencies]`; `crates/format/Cargo.toml` under `[target.'cfg(target_arch = "wasm32")'.dependencies]` AND `[dev-dependencies]` | Pure-Rust RFC 8878 Zstd decoder with trained-dictionary support (`Dictionary::decode_dict` + `FrameDecoder::add_dict`) and XXH64 content checksum verification (`hash` → `twox-hash`, license `MIT`) for `wasm32` read-only builds (`L1Compact` `frame16` packs). **MUST be `>= 0.9.1`** because `RUSTSEC-2026-0344` (decompression-bomb OOM DoS) affects `<= 0.9.0`. License `MIT`, MSRV `1.87`. Native production builds have 0 `ruzstd` dep and stay 100% on C `zstd`. |

> **Implementer check:** Before editing `Cargo.toml`, run `cargo info ruzstd` and confirm the exact resolved version (`>= 0.9.1`, zero RustSec advisories via `just deny-advisories` if online, and `just deny-policy` clean), and report the exact resolved version in the phase report.

## Phase Dependency Graph

```text
Phase 2a.1 (Feature & wasm32 Read-Only Foundation: `write` feature, `ruzstd >= 0.9.1`, `FileReader`/thread gates, `check-format-wasm`)
   │
   ▼
Phase 2a.2 (Pure-Sync Open Machines: `OpenMachine`, `PackOpenMachine`, `DirPackResolver`)
   │
   ▼
Phase 2a.3a (`staged_exact_reads`, coalesced/exact block reads, CR01 & L0 planners/installers)   reader/{mod,plan,meta,eval,payload,tests}.rs
   │
   ▼
Phase 2a.3b (`top_k` planning helpers & `pub(crate)` reader widenings)                            reader/{mod,top_k,plan,meta,eval,materialize,payload}.rs
   │
   ▼
Phase 2a.3c (`.ctpk` range planners, installers & coalescing unpack)                              payload/pack.rs
```

All 5 phases run sequentially one at a time in the milestone worktree (`2a.3c` touches only `pack.rs` and could run beside `2a.3a`/`2a.3b`, but they run in order to keep one checkout). Milestone 2a ends after `2a.3c`.

> **Line numbers:** `file:line` references in Phase `2a.2` were measured before Phase `2a.1` (`cff5dd5`); those in `2a.3a`–`2a.3c` were measured on `cff5dd5` and shift with each earlier phase. Either way they are hints: locate each item by the named symbol, and stop and ask if a named symbol is missing or ambiguous.
>
> **Amended 2026-12-02 (user):** `PackFetchMachine` and `PackSearchMachine` moved from Phase `2a.2` to Milestone 2b, because the pack fetch/search helpers they must reuse perform their own I/O until Phase `2a.3` extracts the pure range-planning helpers.
>
> **Amended 2026-12-02 (user), second pass:** after cold review, Phase `2a.3` is split into `2a.3a`, `2a.3b`, `2a.3c` (behavior-preserving helper extraction only), and the three wave steppers move to Milestone 2b.

---

## Phase 2a.1 — Feature Gates & `wasm32` Read-Only Foundation

**Goal:** Gate all write/encode/dict-training modules behind a default-on `write` feature, decouple all read-side helpers currently inside `writer/`, add pure-Rust `ruzstd >= 0.9.1` (with trained Zstd dictionary support, pre-init frame-header bounds checks, and XXH64 content checksum verification) strictly on `wasm32` (+ dev-dep parity tests), gate `FileReader` and OS threads for `wasm32`, and enforce `check-format-wasm` (`-D warnings`) and expanded `check-format-msrv` in `justfile` and CI.

### Edit
- `Cargo.toml` (add `ruzstd` to `[workspace.dependencies]`, update `Cargo.lock`)
- `crates/format/Cargo.toml`
- `crates/format/src/lib.rs`
- `crates/format/src/format.rs`
- `crates/format/src/column.rs`
- `crates/format/src/io.rs`
- `crates/format/src/parallel.rs`
- `crates/format/src/codec/{mod.rs, dict.rs, fsst.rs, nested.rs, numeric.rs}`
- `crates/format/src/payload/{mod.rs, pack.rs, posting.rs, chunk_row_index.rs}`
- `crates/format/src/writer/{mod.rs, rg_encode.rs, l0_payload.rs, tail.rs, concat.rs}`
- `crates/format/src/reader/{eval.rs, meta.rs, mod.rs, payload.rs, verify.rs}`
- `justfile`
- `.github/workflows/ci.yml`

### Contracts

```toml
# Root Cargo.toml [workspace.dependencies]:
ruzstd = { version = "0.9.1", default-features = false, features = ["std", "hash"] }

# crates/format/Cargo.toml:
[features]
default = ["write"]
write = []

[dependencies]
crc32c.workspace = true
lz4_flex.workspace = true
blake3.workspace = true
memchr.workspace = true
bytes.workspace = true
thiserror.workspace = true

[target.'cfg(not(target_arch = "wasm32"))'.dependencies]
zstd = { workspace = true, features = ["zdict_builder"] }
tempfile.workspace = true

[target.'cfg(target_arch = "wasm32")'.dependencies]
ruzstd = { workspace = true }

[dev-dependencies]
# ... existing dev-dependencies ...
ruzstd = { workspace = true }
```

```rust
// crates/format/src/lib.rs (top of file):
#[cfg(all(target_arch = "wasm32", feature = "write"))]
compile_error!("cetra-format does not support the `write` feature on wasm32 targets; disable default features (`default-features = false`) for read-only WASM builds");

// Module gating:
#[cfg(feature = "write")]
pub mod gdpr;
#[cfg(feature = "write")]
pub mod writer;
#[doc(hidden)]
#[cfg(all(feature = "write", any(test, fuzzing)))]
pub mod fuzz_entry;

// Decoupled read-side items moved out of `writer/`:
// 1. `L0_LOCAL_PACK_IDX`, `L0_PAYLOAD_DIR_MAGIC`, `NARROW_TRIGRAM_MAGIC` -> defined in `crates/format/src/format.rs`,
//    re-exported unconditionally at crate root (`pub use format::L0_LOCAL_PACK_IDX;`) and re-exported inside
//    `writer/{l0_payload,tail,mod}.rs` (`pub use crate::format::L0_LOCAL_PACK_IDX;` etc.) so internal writer callers keep compiling cleanly.
// 2. `concat_flat_columns`, `concat_column_refs`, `estimate_column_bytes`, `as_flat_cow`, AND their full transitive helper closure
//    (`null_type_byte_len`, `scalar_byte_len`, `flat_fixed_data_bytes`, `estimate_flat_column_bytes`, `estimate_flat_slice_bytes`,
//    `estimate_flat_slice_bytes_inner`, `estimate_column_slice_bytes`, `estimate_column_slice_materialized_bytes`,
//    `count_intersecting_runs`, `concat_copy_vec`, `concat_raw_utf8_data`, `concat_entry_bitmaps`)
//    -> moved to `crates/format/src/column.rs` (`pub(crate)` where `writer/` calls them), called from `reader/mod.rs:52`, `reader/mod.rs:3832`,
//    `writer/concat.rs`, and `writer/rg_encode.rs`. Keep `#[cfg(test)] pub(crate) use crate::column::{concat_column_refs, concat_flat_columns, estimate_column_bytes, estimate_column_slice_materialized_bytes};`
//    in `crates/format/src/writer/mod.rs` (updating `writer/mod.rs:46`) so existing tests in `writer/tests.rs` and `codec/nested.rs:7158` keep compiling without out-of-scope edits!
// 3. `pub use io::FileReader;` gated `#[cfg(not(target_arch = "wasm32"))]`.
// 4. Write-only re-exports gated `#[cfg(feature = "write")]`:
//    `gdpr::*`, `writer::*`, `payload::chunker::*`, `encode_payload_refs`, `ChunkPackBuilder`,
//    `PackWriteOptions`, `PackWriteStats`, `DictBuilder`, `EncodedMiniBlock`, `ShreddedMapBlocks`,
//    `WriteProfile`, `encode_mini_block`, `encode_shredded_residual_block`, `encode_shredded_subcol`,
//    `shred_map`, `select_shredded_keys`.
```

```rust
// crates/format/src/format.rs — Pure-Rust Zstd backend on wasm32 (plus pub(crate) test entry on native #[cfg(test)]):
// `PackDecoderDict` fields:
//   #[cfg(all(not(miri), not(target_arch = "wasm32")))]
//   inner: zstd::dict::DecoderDictionary<'static>,
//   #[cfg(all(not(miri), target_arch = "wasm32"))]
//   raw_bytes: Arc<[u8]>, // eagerly validated in `PackDecoderDict::new`: FIRST check `dict_bytes.len() >= 8` (blocking `ruzstd` `raw[..4]`/`raw[4..8]` panic on `< 8`-byte untrusted input!), then validate via `ruzstd::decoding::Dictionary::decode_dict(dict_bytes)` (inspect `ruzstd >= 0.9.1`'s `Dictionary::decode_dict` post-FSE `raw_tables[0..12]` slicing: if still unguarded against truncated post-FSE untrusted dicts, STOP and report before proceeding rather than improvising, since wasm `panic = "abort"` cannot catch panics; otherwise add a truncated post-header dict test case!).
//   dict_len: usize,
//
// `#[cfg(any(target_arch = "wasm32", test))]`
// `struct ZstdFrameHeaderMeta { window_size: u64, content_size: Option<u64>, dict_id: Option<u32> }`
// `fn parse_zstd_frame_header(stored: &[u8]) -> Result<ZstdFrameHeaderMeta, FormatError>`:
//   Self-contained ~35-line pure-Rust RFC 8878 §3.1.1.1 frame header pre-parser (needed because `ruzstd::decoding::frame`
//   is `pub(crate)` and `FrameDecoder` has no public `dictionary_id()` getter!):
//   - Require `stored.len() >= 5` and 4-byte LE magic `0xFD2FB528` (reject skippable frames `0x184D2A50..=0x184D2A5F`).
//   - Parse `Frame_Header_Descriptor` byte: `fcs_flag = fhd >> 6`, `single_segment = (fhd & 0x20) != 0`,
//     reject reserved bit `(fhd & 0x08) != 0`, `did_flag = fhd & 0x03`.
//   - If `!single_segment`: read `window_desc: u8`, `exp = window_desc >> 3`, `mantissa = window_desc & 0x07`,
//     guard `10 + u32::from(exp) <= 62` (`BoundsExceeded`), compute `base = 1u64 << (10 + u32::from(exp))`,
//     `window_size = base + (base >> 3) * u64::from(mantissa)`.
//   - Read `dict_id` (`0/1/2/4` LE bytes for `did_flag = 0/1/2/3`, treating `0` as `None`).
//   - Read `content_size` (`0/1/2/4/8` LE bytes per RFC 8878 Table 6, adding `256` for 2-byte form).
//   - If `single_segment`: `window_size = content_size.ok_or(Corrupt)?`.
//
// `#[cfg(any(target_arch = "wasm32", test))]`
// `pub(crate) fn decompress_zstd_pure_rust_into(stored: &[u8], raw_len: usize, dict_bytes: Option<&[u8]>, out: &mut Vec<u8>) -> Result<(), FormatError>`:
//   1. Parse `let hdr = parse_zstd_frame_header(stored)?;` BEFORE calling `decoder.init` (blocking OOM window allocations before init!):
//      - Enforce `raw_len <= MAX_BLOCK_RAW_BYTES` and `hdr.window_size <= MAX_BLOCK_RAW_BYTES as u64` (`FormatError::BoundsExceeded`).
//      - If `let Some(fcs) = hdr.content_size`: reject if `fcs != raw_len as u64` (`FormatError::Corrupt`) BEFORE allocating!
//   2. Create `let mut decoder = ruzstd::decoding::FrameDecoder::new();`.
//   3. If `let Some(db) = dict_bytes`:
//      - Guard `if db.len() < 8 { return Err(FormatError::Corrupt { reason: "invalid zstd pack dictionary" }); }` BEFORE `Dictionary::decode_dict`!
//      - Parse `let dict = ruzstd::decoding::Dictionary::decode_dict(db).map_err(|_| FormatError::Corrupt { reason: "invalid zstd pack dictionary" })?;`
//      - Record `let dict_id = dict.id;` and attach via `decoder.add_dict(dict)`.
//      - Initialize `let mut src = stored; decoder.init(&mut src)` (error -> `Corrupt`).
//      - If `hdr.dict_id.is_none()` (frame header omitted dict ID while caller supplied `dict_bytes` for a `PACK_FRAME_FLAG_USES_DICT` frame),
//        bind explicitly via `decoder.force_dict(dict_id)` (matching C `zstd`'s `decompress_using_ddict`!).
//      Else:
//      - Initialize `let mut src = stored; decoder.init(&mut src)` (error -> `Corrupt`).
//   4. `out.clear(); out.reserve_exact(raw_len);`
//      Loop decoding blocks via `decoder.decode_blocks(&mut src, ruzstd::decoding::BlockDecodingStrategy::UptoBytes(64 * 1024))`
//      draining into `out` (checking `out.len().checked_add(avail) <= Some(raw_len)` on EVERY drain; immediately returning
//      `FormatError::Corrupt` if decoded bytes exceed `raw_len`!) until `decoder.is_finished()`.
//   5. Drain any remaining buffered bytes, reject trailing unconsumed input (`!src.is_empty()`) or final `out.len() != raw_len` with `FormatError::Corrupt`.
//   6. Explicitly verify the XXH64 content checksum whenever the frame carries one:
//      `if let Some(expected_cksum) = decoder.get_checksum_from_data() { if decoder.get_calculated_checksum() != Some(expected_cksum) { return Err(FormatError::ChecksumMismatch { context: "zstd frame content checksum" }); } }`
//      (CRITICAL: `ruzstd::FrameDecoder::decode_blocks` reads the 4-byte checksum without verifying it automatically!).
//   7. Zero `unwrap()`/`expect()`.
```

### Steps
1. Run `cargo info ruzstd` to confirm the exact latest `>= 0.9.1` version (patched for `RUSTSEC-2026-0344`) and verify `twox-hash` (`hash` feature) passes `just deny-policy`. Add `ruzstd` to root `Cargo.toml` `[workspace.dependencies]` and update `crates/format/Cargo.toml` per Contracts.
2. Move the read-side helpers out of `writer/`:
   - `L0_LOCAL_PACK_IDX` (`writer/l0_payload.rs:29`), `L0_PAYLOAD_DIR_MAGIC` (`writer/l0_payload.rs:27`), `NARROW_TRIGRAM_MAGIC` (`writer/tail.rs:19`) → `crates/format/src/format.rs`. Update `reader/{verify.rs:10, payload.rs:45, meta.rs:32}`, `lib.rs:89`, and keep re-exports in `writer/{l0_payload,tail}.rs` so `writer/rg_encode.rs:40` compiles unchanged.
   - `concat_flat_columns`, `concat_column_refs`, `estimate_column_bytes`, `as_flat_cow`, `null_type_byte_len`, `scalar_byte_len`, `flat_fixed_data_bytes`, `estimate_flat_column_bytes` (`writer/concat.rs:103`), `estimate_flat_slice_bytes` (`writer/concat.rs:146`), `estimate_flat_slice_bytes_inner` (`writer/concat.rs:150`), `estimate_column_slice_bytes` (`writer/concat.rs:357`), `count_intersecting_runs` (`writer/concat.rs:379`), `estimate_column_slice_materialized_bytes` (`writer/concat.rs:395`), `concat_copy_vec` (`writer/concat.rs:1603`), `concat_raw_utf8_data` (`writer/concat.rs:2134`), and `concat_entry_bitmaps` (`writer/concat.rs:2162`) → `crates/format/src/column.rs` (`pub(crate)` where `writer/` still calls them; zero `dead_code` under `--no-default-features` because `estimate_flat_slice_bytes_inner` dispatches on a runtime `bool`). Update `reader/mod.rs:52`, `reader/mod.rs:3832`, `writer/mod.rs:46`, `writer/concat.rs` (adding `#[cfg(test)] use crate::column::concat_flat_columns;` for `writer/concat.rs:2190`), and `writer/rg_encode.rs`.
3. Gate ALL write-only modules, structs, imports, and functions behind `#[cfg(feature = "write")]` (enforcing **zero** warnings under `RUSTFLAGS="-D warnings" cargo check --locked -p cetra-format --no-default-features --lib`!):
   - `lib.rs`: add the `compile_error!` guard, gate `pub mod writer;`, `pub mod gdpr;`, `#[cfg(all(feature = "write", any(test, fuzzing)))] pub mod fuzz_entry;`, and all write-only re-exports listed in Contracts (including `EncodedMiniBlock`, `ShreddedMapBlocks`, `WriteProfile`).
   - `format.rs`: gate `compress_zstd` (updating BOTH `#[cfg(all(feature = "write", not(miri)))]` AND `#[cfg(all(feature = "write", miri))]` at `format.rs:3190, 3218`!), `compress_guarded*`, `PackEncoderDict`, `PackDictCompressor`, `FramedWriteInfo` (`format.rs:3586`), `write_framed_block*`, `write_framed_pack_frame*`, `emit_pack_frame_bytes` (`format.rs:4132`), `LZ4_FAST_ACCEL`, `compress_lz4_block*`, and `Lz4FrameScratch` (`format.rs:3921–4030`) behind `#[cfg(feature = "write")]`.
   - `codec/{mod.rs, dict.rs, fsst.rs, nested.rs, numeric.rs}`: gate `pub(crate) mod lz4;` (`codec/mod.rs:7`), `zstd_or_lz4_codec` & `preferred_block_codec` (`codec/mod.rs:138–166`), `EncodedMiniBlock`, `ShreddedMapBlocks`, `WriteProfile`, all `encode_*`, `DictBuilder`, `shred_map`, `select_shredded_keys`, and `zstd::bulk::Compressor` call sites behind `#[cfg(feature = "write")]`.
   - `reader/{eval.rs, meta.rs, mod.rs, payload.rs}`: gate GDPR/write-only items behind `#[cfg(feature = "write")]` — `AncestorChainMap::item_kept_on_take` (`reader/eval.rs:65, 178, 237, 264`), `expand_top_mask_for_gdpr` (`reader/eval.rs:108`), `CetraFileMeta::phys_col_path` (`reader/meta.rs:1310`) & `find_phys_col_path_in_children` (`reader/meta.rs:1757`), `Cow` & `decode_mini_block` & `ShreddedSubCol`/`decode_shredded_residual_block`/`decode_shredded_subcol`/`unshred_map` imports (`reader/mod.rs:17, 31, 33`), `StreamingL0Payload` re-export (`reader/mod.rs:62`) & struct+impl (`reader/payload.rs:5285`), `open_l0_payload_for_rg` (`reader/mod.rs:3654`), and `read_non_payload_rg_batch` (`reader/mod.rs:3677`), plus any other private write-only imports/helpers flagged by `RUSTFLAGS="-D warnings" cargo check --no-default-features --lib` inside Phase `2a.1`'s Edit list.
   - `payload/{mod.rs, pack.rs, posting.rs, chunk_row_index.rs}`: gate `pub mod chunker;` (`payload/mod.rs` + `lib.rs`), `WriteProfile` / `zigzag_encode_i64` (`payload/mod.rs:15, 22`), `std::io::{Cursor, Write}` (`payload/pack.rs:6`), `ChunkPackBuilder`, `PackWriteOptions`, `PackWriteStats`, `encode_payload_refs*`, `PostingBuilder` / `FramePostingInput` / `extract_frame_trigram_keys` / `PB02_ZSTD_LEVEL` / `HIGH_DENSITY_FRAME_TRIGRAMS` / `compress_guarded` import (`posting.rs:9, 15`), and `ChunkRowIndexBuilder` / `choose_cr01_num_buckets` / `write_leb128_u32` / `CR01_ZSTD_LEVEL` / `compress_guarded` & full `use crate::parallel::{MAX_PARALLEL_THREADS, parallel_map_in_order_static};` (`chunk_row_index.rs:6, 11, 27, 39, 47, 424`) behind `#[cfg(feature = "write")]`. Rename `STATAM_PACK_POSTING_MODE` → `CETRA_PACK_POSTING_MODE` in `payload/posting.rs:92, 97, 99, 108, 110`.
   - `parallel.rs`: gate `parallel_map_in_order_static_with_init` (`parallel.rs:795`) behind `#[cfg(feature = "write")]`.
4. Implement the pure-Rust `ruzstd` decompression path in `crates/format/src/format.rs` per Contracts:
   - Implement `decompress_zstd_pure_rust_into` under `#[cfg(any(target_arch = "wasm32", test))]`.
   - Partition `decompress_zstd_into`, `decompress_zstd`, and `PackDecoderDict::new` cleanly into `#[cfg(all(not(miri), not(target_arch = "wasm32")))]` (C `zstd`), `#[cfg(all(not(miri), target_arch = "wasm32"))]` (`ruzstd`), and `#[cfg(miri)]` (Miri stub) matching `format.rs:3154, 3292, 3496, 3554`.
5. Gate remaining `wasm32`-incompatible native APIs:
   - `io.rs`: gate `std::fs::File`, `std::path::Path`, and `pub struct FileReader` behind `#[cfg(not(target_arch = "wasm32"))]`.
   - `parallel.rs`: keep `BatchWorker`, `BatchWorkerDone`, and `BatchWorkerInner::Sequential` (`parallel.rs:362–461`) available on `wasm32` (used by `parallel_map_in_order_static_with_ctx`); gate `MAX_POOL_WORKERS` (`parallel.rs:28`), `WORKER_SPIN_ITERS` (`parallel.rs:32`), `active_executor` (`parallel.rs:64–67`), `ParallelScopeGuard`, `PoolJobFn` (`parallel.rs:90`), `WorkerPool`/`POOL`/`global_pool`/`PoolJob`/`PoolInner`/`PoolPruneGuard`, `BatchState` (`parallel.rs:356`), `BatchShared`, `WorkerFlushGuard`, `BatchWorkerInner::Parallel`, and their native-only imports (`AtomicBool`, `AtomicUsize`, `Ordering`, `Mutex`, `Condvar`, `OnceLock`, `VecDeque`) behind `#[cfg(not(target_arch = "wasm32"))]`, and execute `parallel_map_in_order_static_with_ctx` / `parallel_map_in_order_with_init` sequentially on `wasm32` (zero `std::thread::Builder`, zero `std::thread::scope`, zero warnings!).
   - `reader/mod.rs`: gate `MIN_PARALLEL_WORK_BYTES` (`reader/mod.rs:90`) behind `#[cfg(not(target_arch = "wasm32"))]`, return `1` from `effective_read_threads` (`reader/mod.rs:94`) on `wasm32`, and gate `has_uncached_packs` (`reader/mod.rs:649`), `should_prefetch_packs`, `prefetch_packs`, and the `std::thread::scope` branch in `fetch_blocks_and_lazy_maybe_prefetch_packs` (`reader/mod.rs:948–977`) with `#[cfg(not(target_arch = "wasm32"))]` (prefixing/gating `eligible_for_pack_prefetch` at `reader/mod.rs:960` so zero `unused_variables` warnings on `wasm32`!).
6. Update `justfile` and `.github/workflows/ci.yml` (following `AGENTS.md:261`: workflow `run:` steps call `just` recipes!):
   - Add `just format-wasm-toolchain`: `rustup target add wasm32-unknown-unknown`.
   - Add `just check-format-wasm`:
     ```just
     check-format-wasm:
         RUSTFLAGS="-D warnings" cargo check --locked --target wasm32-unknown-unknown -p cetra-format --no-default-features --lib
         RUSTFLAGS="-D warnings" cargo check --locked -p cetra-format --no-default-features --lib
     ```
   - Update `just format-msrv-toolchain` to also run `rustup target add --toolchain 1.88.0 wasm32-unknown-unknown`.
   - Update `just check-format-msrv` to run:
     - `RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --lib --tests`
     - `RUSTFLAGS="" cargo +1.88.0 check --locked -p cetra-format --no-default-features --lib`
     - `RUSTFLAGS="" cargo +1.88.0 check --locked --target wasm32-unknown-unknown -p cetra-format --no-default-features --lib`
   - Update `just check-format-boundary` to also assert `ruzstd` does NOT appear in native `cargo tree --locked -p cetra-format --edges normal`.
   - In `.github/workflows/ci.yml` (`rust-policy` job), call `just format-wasm-toolchain check-format-wasm` (verify `just check-workflows` passes cleanly!).

### Tests
- `format::tests::pure_rust_zstd_matches_c_zstd_plain_and_trained_dict_frames`: compresses real `L1Compact` blocks AND a real trained-dictionary `frame16` `.ctpk` pack with C `zstd` (including a frame with XXH64 content checksum enabled!), decodes every block and every trained-dict frame via `decompress_zstd_pure_rust_into` verifying byte-exact equality, AND verifies rejection of: truncated input, oversized window/content-size, trailing garbage bytes, short (`0..8`-byte) and corrupt dictionary bytes (0 panics!), wrong `raw_len`, and a **flipped bit in the 4-byte XXH64 content checksum** (`FormatError::ChecksumMismatch`)!
- `just check-format-wasm` passes with `-D warnings` on both `wasm32-unknown-unknown` and native `--no-default-features`.
- Negative check (verified by hand): `RUSTFLAGS="" cargo check --target wasm32-unknown-unknown -p cetra-format --lib` (default `write` enabled) fails with the exact `compile_error!` message.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`
- `just deny-policy`
- `just check-workflows`

### Commit
`feat(format): gate write feature and enable wasm32 read-only build with pure-Rust ruzstd`

---

## Phase 2a.2 — Pure-Sync Open Machines (`OpenMachine`, `PackOpenMachine`) & `DirPackResolver`

**Goal:** Extract pure-sync (`Send` on native) Sans-I/O state machines for `.cetra` open and `.ctpk` open by splitting the existing monolithic open functions into pure prefix/finish steps shared with `CetraFileMeta::read_from_with_tail`, `PackToc::read_from_with_hint` and `ChunkPackReader::open_with_tail_hint` (zero duplicated parsing/validation, identical errors, identical GET counts), plus `DirPackResolver` and deterministic `<parent>/<uuid>.ctpk` path helpers. `PackFetchMachine` and `PackSearchMachine` are out of scope (Milestone 2b).

### Edit
- `crates/format/src/lib.rs`
- `crates/format/src/io.rs`
- `crates/format/src/sans_io.rs` *(new)*
- `crates/format/src/reader/meta.rs`
- `crates/format/src/reader/mod.rs` (one re-export line only: `pub(crate) use meta::{CetraOpenPrefix, cetra_open_finish, cetra_open_prefix, cetra_open_tail_range};` — `mod meta` is private; `sans_io.rs` imports them from `crate::reader::`)
- `crates/format/src/payload/pack.rs`

### Contracts

```rust
// crates/format/src/reader/meta.rs — pure steps split out of `CetraFileMeta::read_from_with_tail`
// (today one function, `meta.rs:410`). Bodies are MOVED verbatim from it, in the same order, with the
// same error variants and reason strings; private helpers they call stay private next to them.

/// Validates `file_len >= FILE_HEADER_LEN + POSTSCRIPT_LEN` ("cetra file smaller than header + postscript")
/// and returns the initial tail range `tail_start..file_len`, where
/// `tail_start = file_len.saturating_sub(u64::from(tail_hint.unwrap_or(DEFAULT_TAIL_HINT)).max(POSTSCRIPT_LEN as u64))`.
pub(crate) fn cetra_open_tail_range(file_len: u64, tail_hint: Option<u32>) -> Result<Range<u64>, FormatError>;

/// Result of the tail step: everything `read_from_with_tail` computes before the optional follow-up read.
pub(crate) struct CetraOpenPrefix {
    pub(crate) ps: Postscript,
    pub(crate) hot_tail_start: u64,
    /// The `tail_start` passed to `cetra_open_prefix` (the finish step's `inline_lazy` loop slices `tail` relative to it).
    pub(crate) tail_start: u64,
    /// `Some(hot_tail_start..file_len - POSTSCRIPT_LEN as u64)` iff `tail.len() < ps.hot_tail_len as usize`.
    pub(crate) body_range: Option<Range<u64>>,
}

/// Runs, in today's order: the tail length check ("short read on cetra postscript"), `Postscript::decode`,
/// the `FLAG_HAS_PACK_PATHS` / `FLAG_EMBEDDED_PACK` flag checks, the row-group/logical-column check,
/// the `hot_tail_len` bounds check, and the `tail_start == 0` `FileHeader` check.
pub(crate) fn cetra_open_prefix(file_len: u64, tail_start: u64, tail: &[u8]) -> Result<CetraOpenPrefix, FormatError>;

/// Selects the stored body (from `tail` when `prefix.body_range.is_none()`, else from `body`, checking
/// `body.len() == ps.hot_tail_len as usize - POSTSCRIPT_LEN` → "short follow-up read on hot tail body"),
/// then runs everything after it in today's order (CRC, decompress, schema, directories, `inline_lazy`,
/// embedded-pack bounds, ...) and returns the `CetraFileMeta`.
/// Passing `body: None` while `prefix.body_range.is_some()` (or `Some` while it is `None`) → `Corrupt { reason: "open machine misuse" }`.
pub(crate) fn cetra_open_finish(prefix: &CetraOpenPrefix, file_len: u64, tail: &[u8], body: Option<&[u8]>) -> Result<CetraFileMeta, FormatError>;
```

```rust
// crates/format/src/payload/pack.rs — pure steps split out of `read_toc_and_tail` (`pack.rs:2548`) and the
// inline-slice code of `ChunkPackReader::open_with_tail_hint` (`pack.rs:2851`). Bodies MOVED verbatim, same order,
// same errors. `read_toc_and_tail` is DELETED (replaced by `drive_pack_open`).

/// Validates `file_len >= PACK_HEADER_LEN + PACK_POSTSCRIPT_LEN` ("pack file smaller than header + postscript"),
/// computes `default_hint` exactly as `read_toc_and_tail` does today (with `is_remote` in place of `reader.is_remote()`),
/// and returns `tail_start..file_len` with `hint = u64::from(tail_hint.unwrap_or(default_hint)).max(PACK_POSTSCRIPT_LEN as u64)`.
pub(crate) fn pack_open_tail_range(file_len: u64, is_remote: bool, tail_hint: Option<u32>) -> Result<Range<u64>, FormatError>;

pub(crate) struct PackOpenPrefix {
    pub(crate) ps: PackPostscript,
    pub(crate) data_end: u64,
    /// The `Vec<(u64, u64)>` returned by `validate_trailer_sections(&ps, data_end)` (used later by the TOC parse).
    pub(crate) trailer_sections: Vec<(u64, u64)>,
    /// `Some(toc_off..toc_off + toc_body_stored_len)` iff `tail.len() < ps.toc_stored_len as usize`.
    pub(crate) body_range: Option<Range<u64>>,
}

/// Runs, in today's order: "short read on pack tail", "short read on pack postscript", `PackPostscript::decode`,
/// the dict-flag check, the `toc_stored_len` bounds check, the `tail_start == 0` `PackHeader` check,
/// and `validate_trailer_sections`.
pub(crate) fn pack_open_prefix(file_len: u64, tail_start: u64, tail: &[u8]) -> Result<PackOpenPrefix, FormatError>;

/// Selects the TOC body (from `tail`, or from `body` checking its length → "short read on pack TOC body"),
/// runs the CRC / decompress / directory parse in today's order, builds `Arc<PackToc>`, then:
/// - `retain = is_remote && tail_start < prefix.data_end && tail.len() <= crate::io::MAX_RETAINED_TAIL_BYTES`;
/// - inline slices use the existing `slice_inline` bounds logic (`pack.rs:2864–2894`), but ALWAYS as
///   zero-copy `tail.slice(start..end)` (the copy for non-retained tails moves to `from_opened_with_reader`);
/// - after the four inline slices are taken, move `tail` (no clone, so `needless_pass_by_value` stays quiet):
///   `retained_tail: retain.then_some((tail_start, tail))`.
/// Body/`body_range` mismatch → `Corrupt { reason: "open machine misuse" }`.
pub(crate) fn pack_open_finish(prefix: &PackOpenPrefix, file_len: u64, is_remote: bool, tail_start: u64, tail: Bytes, body: Option<&[u8]>) -> Result<OpenedPackToc, FormatError>;

/// The one sync driver of `PackOpenMachine` over a `RangeReader` (`PackOpenMachine::new(reader.file_len(), reader.is_remote(), tail_hint)`,
/// then `poll` → `NeedRange(r)` → `feed(reader.read_range(r)?)` until `Done`). Called by `PackToc::read_from_with_hint`
/// (which keeps its own `stored_toc_bytes` → `tail_hint` mapping and returns `Ok((opened.toc, opened.retained_tail))`)
/// and by `ChunkPackReader::open_with_tail_hint` (which returns `Self::from_opened_with_reader(reader, opened)`).
pub(crate) fn drive_pack_open(reader: &dyn RangeReader, tail_hint: Option<u32>) -> Result<OpenedPackToc, FormatError>;

impl ChunkPackReader {
    /// 1. `reader.file_len() != opened.file_len` → `Corrupt { reason: "pack reader file_len mismatch" }`.
    /// 2. If `opened.retained_tail` is `Some((s, t))`: wrap `reader` in `crate::io::TailCachedReader::new(reader, s, t.clone())?`
    ///    and keep the four `inline_*` slices as they are (zero-copy into the retained tail).
    ///    Else: replace each `Some(b)` inline slice by `Bytes::copy_from_slice(&b)` (today's behaviour: never pin the whole tail).
    /// 3. Store `toc`, `data_end`, `retained_tail_start: opened.retained_tail.as_ref().map(|(s, _)| *s)`, and the four `inline_*` fields.
    pub(crate) fn from_opened_with_reader(reader: Arc<dyn RangeReader>, opened: OpenedPackToc) -> Result<Self, FormatError>;
}
// `ChunkPackReader.retained_tail_start: Option<u64>` is KEPT unchanged (the retained bytes live in the `TailCachedReader`).
```

```rust
// crates/format/src/io.rs — Deterministic UUID formatting, pack path resolution, & DirPackResolver:

/// Formats a 128-bit pack ID as lowercase hyphenated UUID, bytes in index order, groups 8-4-4-4-12
/// (identical to `uuid::Uuid::from_bytes(pack_id).to_string()`, which storage uses for `{pack_id}.ctpk`).
/// `[0x01, 0x02, ..., 0x10]` → `"01020304-0506-0708-090a-0b0c0d0e0f10"`.
pub fn format_pack_uuid(pack_id: [u8; 16]) -> String;

/// Resolved location of a `.ctpk` chunk pack referenced by `CetraFileMeta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackLocation {
    Embedded { offset: u64, len: u64 },
    RelativePath(String),
}

/// Resolves `pack_id` against `meta` (zero panics):
/// 1. `pack_idx = meta.schema_meta.pack_ids.iter().position(|id| *id == pack_id).ok_or(FormatError::MissingPack { pack_id })?`.
/// 2. If `let Some((offset, len)) = meta.schema_meta.embedded_pack` → `Ok(PackLocation::Embedded { offset, len })`
///    (the open path — `cetra_open_finish`, today `meta.rs:955` "embedded pack requires exactly one pack_id" — already enforces a single pack id for embedded packs; no extra check).
/// 3. Else if `(meta.postscript.flags & FLAG_HAS_PACK_PATHS) != 0` → `meta.schema_meta.pack_paths.get(pack_idx)
///    .ok_or(FormatError::Corrupt { reason: "pack_paths missing entry for pack_idx" })?` → `Ok(PackLocation::RelativePath(path.clone()))`
///    (paths are already validated by `decode_schema_with_flags`; do not re-validate).
/// 4. Else → `Ok(PackLocation::RelativePath(format!("{}.ctpk", format_pack_uuid(pack_id))))`.
pub fn resolve_pack_location(meta: &CetraFileMeta, pack_id: [u8; 16]) -> Result<PackLocation, FormatError>;

/// Local-directory `PackResolver`: resolves `<parent_dir>/<explicit path or <uuid>.ctpk>` via `FileReader`, caching
/// opened packs in `cache: Mutex<HashMap<[u8; 16], Arc<ChunkPackReader>>>`.
/// Manual privacy-safe `fmt::Debug` (logs `explicit_paths_len` and `cached_packs_len`, NEVER filesystem paths).
#[cfg(not(target_arch = "wasm32"))]
pub struct DirPackResolver {
    parent_dir: std::path::PathBuf,
    explicit_paths: HashMap<[u8; 16], String>,
    cache: Mutex<HashMap<[u8; 16], Arc<ChunkPackReader>>>,
}
#[cfg(not(target_arch = "wasm32"))]
impl DirPackResolver {
    /// Empty `explicit_paths`: every pack resolves to `<parent_dir>/<uuid>.ctpk`.
    pub fn new(parent_dir: impl Into<std::path::PathBuf>) -> Self;
    /// `parent_dir = cetra_path.parent()`, or `"."` when that is `None` or empty (bare filename).
    /// `explicit_paths`: for each id in `meta.schema_meta.pack_ids`, call `resolve_pack_location(meta, id)?` and insert
    /// `RelativePath(p)` entries only when `FLAG_HAS_PACK_PATHS` is set; `Embedded` entries are skipped
    /// (an embedded pack is read through the `.cetra` file itself, not through this resolver).
    pub fn for_cetra_file(cetra_path: impl AsRef<std::path::Path>, meta: &CetraFileMeta) -> Result<Self, FormatError>;
}
#[cfg(not(target_arch = "wasm32"))]
impl PackResolver for DirPackResolver {
    /// 1. Return a cached `Arc` if present.
    /// 2. `rel = explicit_paths.get(&pack_id).cloned().unwrap_or_else(|| format!("{}.ctpk", format_pack_uuid(pack_id)))`.
    /// 3. `FileReader::open(parent_dir.join(rel))`: `Err(FormatError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound`
    ///    → `FormatError::MissingPack { pack_id }`; other errors propagate.
    /// 4. `ChunkPackReader::open(Arc::new(file_reader))?`; `pack.toc().postscript.pack_id != pack_id`
    ///    → `Corrupt { reason: "pack_id header mismatch" }`.
    /// 5. Insert into `cache` and return.
    fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError>;
    /// Returns `cache.get(&pack_id).map(|p| Arc::clone(p.toc_arc()))`.
    fn cached_toc(&self, pack_id: [u8; 16]) -> Option<Arc<PackToc>>;
}
// Imports: reuse the existing ungated `HashMap` / `Mutex` imports and the existing gated `Path` import of `io.rs`
// (write `Path`, never `std::path::Path`, to avoid `unused_qualifications`); add ONLY gated
// `#[cfg(not(target_arch = "wasm32"))] use std::path::PathBuf;` and gated `use crate::reader::PackResolver;` /
// `use crate::payload::pack::{ChunkPackReader, PackToc};` (whatever paths the crate already uses for them), so
// `check-format-wasm` sees no `unused_imports`. `resolve_pack_location` (ungated) additionally needs ungated
// `use crate::format::FLAG_HAS_PACK_PATHS;` and `use crate::reader::CetraFileMeta;`. In the Contracts above, read `std::path::Path` / `std::path::PathBuf` as `Path` / `PathBuf`.
// Locking: `self.cache.lock().unwrap_or_else(|p| p.into_inner())` (repo convention; `unwrap_used` is denied). `resolve` does
// not hold the lock while opening the file; on insert it keeps the first cached `Arc` (`entry(pack_id).or_insert(..)`) and returns it.
```

```rust
// crates/format/src/sans_io.rs — Pure-Sync Open State Machines (ALL `Send` on native!).
// The open machines emit one range at a time (`NeedRange(Range<u64>)`); the multi-range M2b machines use `NeedRanges`.
//
// State table (identical shape for both machines):
//   new(...)        -> validates via `cetra_open_tail_range` / `pack_open_tail_range` (errors returned from `new`) -> NeedTail { range }
//   poll()          -> NeedTail/NeedBody: Ok(NeedRange(range.clone())) (idempotent, state unchanged)
//                      Ready: Ok(Done(..)), state -> Finished
//                      Finished/Failed: Err(Corrupt { reason: "open machine polled after completion" })
//   feed(bytes)     -> NeedTail: `*_open_prefix(file_len, range.start, &bytes)`; if `body_range` is None ->
//                                `*_open_finish(.., body: None)` -> Ready, else -> NeedBody { prefix, tail_start, tail, range: body_range }
//                      NeedBody: `*_open_finish(&prefix, .., tail, Some(&bytes))` -> Ready
//                      Ready/Finished/Failed: Err(Corrupt { reason: "open machine fed when not awaiting input" }), state unchanged
//
// Private state enums (write them exactly so):
//   enum OpenState { NeedTail { range: Range<u64> }, NeedBody { prefix: CetraOpenPrefix, tail: Bytes, range: Range<u64> },
//                    Ready(Box<OpenedCetraMeta>), Finished, Failed }        // `Ready` boxed: `clippy::large_enum_variant`
//   enum PackOpenState { NeedTail { range: Range<u64> }, NeedBody { prefix: PackOpenPrefix, tail_start: u64, tail: Bytes, range: Range<u64> },
//                        Ready(OpenedPackToc), Finished, Failed }
// (`OpenState::NeedBody` takes `tail_start` from `prefix.tail_start`.) Use `std::mem::replace(&mut self.state, Failed)`
// to move out of a state, and restore it explicitly where the table says "state unchanged".
//   Any error returned by a prefix/finish step sets the state to Failed and is returned from `feed` unchanged
//   (so length mismatches surface with today's reason strings). `feed` before the first `poll` is allowed.

/// Output of a completed [`OpenMachine`].
/// Manual privacy-safe `fmt::Debug` (logs `meta`, `tail_start`, and `tail.len()` ONLY — NEVER dumps `tail` bytes).
#[derive(Clone)]
pub struct OpenedCetraMeta {
    pub meta: CetraFileMeta,
    /// Start offset of the initial tail prefetch (`tail_start..file_len`).
    pub tail_start: u64,
    /// Raw bytes of the initial tail prefetch.
    pub tail: Bytes,
}

#[derive(Debug)]
pub enum OpenStep {
    NeedRange(Range<u64>),
    Done(Box<OpenedCetraMeta>),
}

/// Manual privacy-safe `fmt::Debug` (logs `file_len`, `tail_hint`, and the state variant name only).
pub struct OpenMachine { /* file_len, tail_hint, state */ }
impl OpenMachine {
    pub fn new(file_len: u64, tail_hint: Option<u32>) -> Result<Self, FormatError>;
    pub fn poll(&mut self) -> Result<OpenStep, FormatError>;
    pub fn feed(&mut self, bytes: Bytes) -> Result<(), FormatError>;
}

/// Output of a completed [`PackOpenMachine`] (built by `pack_open_finish`).
#[derive(Clone)]
pub struct OpenedPackToc {
    pub toc: Arc<PackToc>,
    pub file_len: u64,
    pub data_end: u64,
    /// Present iff `is_remote && tail_start < data_end && tail.len() <= MAX_RETAINED_TAIL_BYTES`.
    pub retained_tail: Option<(u64, Bytes)>,
    pub(crate) inline_dict_framed: Option<Bytes>,
    pub(crate) inline_posting: Option<Bytes>,
    pub(crate) inline_trigram: Option<Bytes>,
    pub(crate) inline_edge_table: Option<Bytes>,
}
impl fmt::Debug for OpenedPackToc { ... } // privacy-safe: file_len, data_end, retained tail length, inline lengths, frame/chunk counts

#[derive(Debug)]
pub enum PackOpenStep {
    NeedRange(Range<u64>),
    Done(OpenedPackToc),
}

/// Manual privacy-safe `fmt::Debug` (logs `file_len`, `is_remote`, `tail_hint`, and the state variant name only).
pub struct PackOpenMachine { /* file_len, is_remote, tail_hint, state */ }
impl PackOpenMachine {
    pub fn new(file_len: u64, is_remote: bool, tail_hint: Option<u32>) -> Result<Self, FormatError>;
    pub fn poll(&mut self) -> Result<PackOpenStep, FormatError>;
    pub fn feed(&mut self, bytes: Bytes) -> Result<(), FormatError>;
}
```

### Steps
1. **`reader/meta.rs`:** split `CetraFileMeta::read_from_with_tail` into `cetra_open_tail_range`, `CetraOpenPrefix` + `cetra_open_prefix`, and `cetra_open_finish` (moved code, same order and errors). Then rewrite `read_from_with_tail` (keeping its signature) as the sync driver: `let mut m = OpenMachine::new(reader.file_len(), tail_hint)?; loop { match m.poll()? { OpenStep::NeedRange(r) => m.feed(reader.read_range(r)?)?, OpenStep::Done(o) => return Ok((o.meta, o.tail_start, o.tail)) } }`.
2. **`payload/pack.rs`:** split `read_toc_and_tail` + the inline-slice code of `open_with_tail_hint` into `pack_open_tail_range`, `PackOpenPrefix` + `pack_open_prefix`, and `pack_open_finish` (moved code, same order and errors); add `drive_pack_open` and `ChunkPackReader::from_opened_with_reader` per Contracts; delete `read_toc_and_tail`; make `PackToc::read_from_with_hint` and `open_with_tail_hint` call `drive_pack_open`. Keep the existing field `ChunkPackReader.retained_tail_start: Option<u64>` and every existing use and test of it unchanged.
3. **`sans_io.rs`:** implement `OpenMachine` and `PackOpenMachine` per the state table, calling only the prefix/finish steps above (no parsing code in `sans_io.rs`). Add a `#[cfg(all(test, not(target_arch = "wasm32")))]` `const _: fn() = || { fn assert_send<T: Send>() {} assert_send::<OpenMachine>(); ... };` assertion in `sans_io.rs` covering `OpenedCetraMeta`, `OpenStep`, `OpenMachine`, `OpenedPackToc`, `PackOpenStep`, `PackOpenMachine`.
4. **`io.rs`:** add `format_pack_uuid`, `PackLocation`, `resolve_pack_location`, and `DirPackResolver` per Contracts.
5. **`lib.rs`:** declare `pub mod sans_io;`; re-export `OpenedCetraMeta`, `OpenStep`, `OpenMachine`, `OpenedPackToc`, `PackOpenStep`, `PackOpenMachine`, `format_pack_uuid`, `PackLocation`, `resolve_pack_location`, and `#[cfg(not(target_arch = "wasm32"))] DirPackResolver`.

### Tests
- **Zero-behavior-change check:** every existing open test passes unchanged — in particular `reader::tests::read_from_rejects_structural_corruption_and_short_reads` and the existing `ChunkPackReader` open / retained-tail / `TailRecorder` tests in `payload/pack.rs` (`grep -n retained_tail_start` in its `tests` module). The new tests below assert against values that do not depend on the refactored code (since `read_from_with_hint`/`open_with_tail_hint` now run through the machines themselves).
- `sans_io::tests::open_machine_1_get_and_2_get_fallback_match_cetra_reader`: on a `.cetra` file written with the existing writer (build a small file with `CetraWriter` directly in `sans_io::tests`, as `reader::tests::pass20_remote_bounded_block_coalescing_and_single_wave_1536kib` case 9 does; `reader/tests.rs` is not in this phase's Edit list):
  - default hint: exactly one `NeedRange`, equal to `file_len.saturating_sub(DEFAULT_TAIL_HINT as u64)..file_len`;
  - small `tail_hint` (smaller than `hot_tail_len`): exactly two `NeedRange`s, the second equal to `meta.hot_tail_start..file_len - POSTSCRIPT_LEN as u64`;
  - the resulting `CetraFileMeta` equals the default-hint one field-by-field on `file_len`, `postscript`, `schema_meta`, `col_dir`, `rg_dir`, `block_dir`, `hot_bloom_bytes`, `hot_dict_bytes`, `lazy_dir`, `hot_tail_start`, `phys_col_types` (do not add `PartialEq` to `CetraFileMeta`);
  - `poll` repeated in `NeedRange` returns the same range; a short tail returns `Corrupt { reason: "short read on cetra postscript" }`; a short body returns `Corrupt { reason: "short follow-up read on hot tail body" }`; a flipped hot-tail byte returns `ChecksumMismatch`; `feed` and `poll` after `Done`, and any call after a failed `feed`, return `Corrupt`.
- `payload::pack::tests::pack_open_machine_matches_chunk_pack_reader_with_trained_dict` (in `pack.rs`, so it can read private `ChunkPackReader` fields): build the pack exactly as the `>= 2 MiB` half of `pack_dict_training_triggers_at_2mib_skips_under_2mib_and_scans_zero_copy` does (`ChunkPackBuilder::new_with_dict`, 1,200 chunks) but with `PackWriteOptions { target_frame_raw_bytes: 16 * 1024, ..PackWriteOptions::default() }`; assert `PACK_FLAG_HAS_DICT` is set. Then:
  - local (`SliceReader`, `is_remote == false`): default hint → one `NeedRange` equal to `file_len.saturating_sub(PACK_DEFAULT_TAIL_HINT as u64)..file_len`; `retained_tail.is_none()`; small `tail_hint` (below `toc_stored_len`) → two `NeedRange`s, the second equal to `data_end..data_end + toc_stored_len - PACK_POSTSCRIPT_LEN as u64`; `*opened.toc == *default_opened.toc` (existing `impl PartialEq for PackToc`);
  - remote (`SimulatedS3Reader::from_bytes(bytes, SimulatedS3Config::default()).with_remote_hint(true)`): the pack is ~44 KB (≤ `S3_CACHE_BLOCK_BYTES`), so the remote default hint is the whole file: assert `file_len <= S3_CACHE_BLOCK_BYTES`, then `retained_tail == Some((0, t))` with `t.len() as u64 == file_len`;
  - every `Some` inline slice of `OpenedPackToc` equals the raw file bytes `[off..off + len]` for its section (`dict_off..dict_off + dict_len`, posting `trigram_off - posting_len..trigram_off`, `trigram_off..trigram_off + trigram_len`, `edge_table_off..edge_table_off + edge_table_len`, all from `toc.postscript`), and `inline_dict_framed.is_some()`;
  - `from_opened_with_reader` recovers every chunk byte-exact (compare with the input chunks), keeps the inline slices pointing into the retained tail on remote (`Bytes::as_ptr` within the tail) and copies them on local; `file_len` mismatch → `Corrupt { reason: "pack reader file_len mismatch" }`;
  - out-of-order `feed`/`poll` and a wrong-length `feed` → `Corrupt`.
- `io::tests::format_pack_uuid_matches_uuid_display`: the fixed vector `[0x01..=0x10]` → `"01020304-0506-0708-090a-0b0c0d0e0f10"` and all-zero / all-`0xff` vectors.
- `io::tests::dir_pack_resolver_resolves_uuids_explicit_paths_and_missing_packs` (temp dir via `tempfile::tempdir()`; no `.cetra` file is written — `for_cetra_file`'s `meta` input is built by taking any `CetraFileMeta` and setting its public fields directly is NOT possible without a file, so split the cases):
  - `DirPackResolver::new(dir)`: write a small `.ctpk` built with `ChunkPackBuilder::new([id; 16], PackWriteOptions::default())` (a few `intern_chunk` calls, `finish`) to `dir/<format_pack_uuid(id)>.ctpk`; `resolve(id)` opens it; a second `resolve(id)` returns the same `Arc` (`Arc::ptr_eq`); `cached_toc(id)` is `Some`; a missing id → `MissingPack`; the same file copied to `dir/<format_pack_uuid(other)>.ctpk` and resolved as `other` → `Corrupt { reason: "pack_id header mismatch" }`; explicit path: insert into the private `explicit_paths` directly (the test is in `io.rs`) `id → "packs/p.ctpk"`, write the pack there, and resolve it.
  - `for_cetra_file`: `DirPackResolver::for_cetra_file("x.cetra", &meta)` gives private `parent_dir == Path::new(".")` and `for_cetra_file(dir.join("a/b.cetra"), &meta)` gives `dir.join("a")`, where `meta` is a `CetraFileMeta` read (via `CetraFileMeta::read_from`) from a small `.cetra` file written with `CetraWriter` and no packs (so `explicit_paths` is empty). Never call `set_current_dir`.
  - `resolve_pack_location` is covered by `io::tests::resolve_pack_location_cases`: build the `CetraFileMeta` the same way, then mutate its public `schema_meta.pack_ids`, `schema_meta.pack_paths`, `schema_meta.embedded_pack`, and `postscript.flags` to cover: unknown id → `MissingPack`; `embedded_pack = Some((o, l))` → `Embedded { offset: o, len: l }`; `FLAG_HAS_PACK_PATHS` with a path → `RelativePath(path)`; `FLAG_HAS_PACK_PATHS` with `pack_paths` too short → `Corrupt`; no flag → `RelativePath("<uuid>.ctpk")`.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`feat(format): add pure-sync OpenMachine, PackOpenMachine, and DirPackResolver`

---

## Phase 2a.3a — `staged_exact_reads`, Coalesced/Exact Block Reads, and `CR01` / `L0` Range Planners & Installers

**Goal:** Split the four `.cetra` coalescing read sites into pure range planners + installers, add `fetch_exact_blocks` and a private `staged_exact_reads: bool` mode on `CetraReader` (always `false` from the public `open*` constructors) that makes those sites read exactly the ranges they planned (no gap-coalescing; note Point mode still plans one `min_off..max_end` span per RG, which staged mode reads exactly as planned) and suppresses pre-Wave-1 pack opens. Staged mode covers `.cetra` block, lazy, CR01 and L0 reads only; pack-side reads (including embedded packs through `SubRangeReader`) keep `ChunkPackReader`'s own coalescing until Milestone 2b. Zero behavior change when `staged_exact_reads == false`.

### Edit
- `crates/format/src/reader/mod.rs`
- `crates/format/src/reader/plan.rs`
- `crates/format/src/reader/meta.rs`
- `crates/format/src/reader/eval.rs`
- `crates/format/src/reader/payload.rs`
- `crates/format/src/reader/tests.rs`

### Contracts

```rust
// reader/plan.rs — `fetch_coalesced_blocks` (plan.rs:1268, `pub(super)`) is split; all three stay `pub(super)`.

/// The planning loop of `fetch_coalesced_blocks`, moved verbatim (copy + `sort_unstable` + `dedup`, the
/// "invalid block range with start > end" check, and the `crosses_tail` / `within_span` / `within_gap` merge rule
/// with `is_remote` passed in instead of `reader.is_remote()`). Empty `raw_ranges` → `Ok((vec![], vec![]))`.
/// Returns `(coalesced spans, per-span member (s, e) lists)`.
pub(super) fn plan_coalesced_blocks(
    raw_ranges: &[(u64, u64)],
    is_remote: bool,
    retained_tail_start: Option<u64>,
) -> Result<(Vec<Range<u64>>, Vec<Vec<(u64, u64)>>), FormatError>;

/// The unpack loop of `fetch_coalesced_blocks`, moved verbatim with the same error reasons in the same order
/// ("read_ranges returned unexpected span count", "invalid coalesced span", "short read on coalesced block range",
/// "coalesced subrange start out of bounds", "coalesced subrange end out of bounds", "coalesced subrange slice out of bounds").
pub(super) fn unpack_coalesced_blocks(
    coalesced: &[Range<u64>],
    groups: &[Vec<(u64, u64)>],
    fetched: Vec<Bytes>,
) -> Result<HashMap<(u64, u64), Bytes>, FormatError>;

// `fetch_coalesced_blocks` keeps its signature and becomes: empty input → `Ok(HashMap::new())` with NO read (keep this
// early return before planning); `plan_coalesced_blocks(raw_ranges, reader.is_remote(), retained_tail_start)?`;
// `reader.read_ranges(&coalesced)?`; `unpack_coalesced_blocks(&coalesced, &groups, fetched)`.

/// Exact-range reads (used when `staged_exact_reads == true`):
/// 1. Empty `raw_ranges` → `Ok(HashMap::new())`, no read.
/// 2. Copy, `sort_unstable`, `dedup`; any `s > e` → `Corrupt { reason: "invalid block range with start > end" }`.
/// 3. ONE `reader.read_ranges(&ranges)` with `ranges = sorted.iter().map(|&(s, e)| s..e)` (no gap-coalescing);
///    `fetched.len() != ranges.len()` → `Corrupt { reason: "read_ranges returned unexpected span count" }`.
/// 4. Each `bytes.len() as u64 != e - s` → `Corrupt { reason: "short read on exact block range" }`; insert `(s, e) → bytes`.
pub(super) fn fetch_exact_blocks(
    reader: &dyn RangeReader,
    raw_ranges: &[(u64, u64)],
) -> Result<HashMap<(u64, u64), Bytes>, FormatError>;
```

```rust
// reader/mod.rs — `CetraReader` gains a private field `staged_exact_reads: bool` (after `retained_tail_start`).
impl CetraReader {
    /// The one constructor body: exactly today's `open_with_shared_meta` body (pre-seeding `caches.blooms` /
    /// `caches.dicts`), but storing the given `retained_tail_start` and `staged_exact_reads`.
    pub(crate) fn open_with_shared_meta_staged(
        reader: Arc<dyn RangeReader>,
        meta: Arc<CetraFileMeta>,
        packs: Option<Arc<dyn PackResolver>>,
        retained_tail_start: Option<u64>,
        staged_exact_reads: bool,
    ) -> Result<Self, FormatError>;
}
// `open`: keeps today's `read_from_with_tail` + `retain_tail` + `TailCachedReader` logic, then returns
//   `Self::open_with_shared_meta_staged(reader, Arc::new(meta), packs, retain_tail.then_some(tail_start), false)`
//   (replacing today's `open_with_meta` call + `this.retained_tail_start = ...` assignment).
// `open_with_shared_meta(reader, meta, packs)` → `Self::open_with_shared_meta_staged(reader, meta, packs, None, false)`.
// `open_with_meta` is unchanged (it delegates to `open_with_shared_meta`).
```

```rust
// reader/meta.rs — `CetraFileMeta::chunk_row_index` (meta.rs:1118) split into a planner + installer.

/// What `chunk_row_index` needs for `cidx` before any I/O.
pub(crate) enum Cr01HeaderPlan {
    /// No `ChunkRowIndex` lazy-dir entry for `cidx` (today's `Ok(None)`).
    NoIndex,
    /// Already cached, or built from `inline_lazy` (branches A/B) and now cached.
    Ready(Arc<ChunkRowIndexCache>),
    /// Branch C: the caller must read exactly this range and pass the bytes to `install_chunk_row_index_header`.
    Fetch(Range<u64>),
}

impl CetraFileMeta {
    /// Steps 1–6 of today's `chunk_row_index`, moved verbatim and in order: cache check, entry lookup (`NoIndex`),
    /// `MAX_CHUNK_ROW_INDEX_BYTES` / end-overflow / hot-tail-overlap checks, inline branch A, inline-header branch B
    /// (both finish through the private `finish_chunk_row_index` below and return `Ready`), then for branch C the
    /// `fetch_len = section_len.min(CR01_MAX_HEADER_BYTES)` and "cr01 header fetch end overflow" check → `Fetch(entry.offset..hdr_end)`.
    pub(crate) fn plan_chunk_row_index_header(&self, cidx: usize) -> Result<Cr01HeaderPlan, FormatError>;

    /// Branch C after the read, moved verbatim: re-find the `ChunkRowIndex` lazy-dir entry for `cidx`
    /// (missing → `Corrupt { reason: "cr01 header install without lazy index entry" }`), recompute `section_len` /
    /// `fetch_len`, "short read on cr01 header", `ChunkRowIndexHeader::parse`, the full-section branch
    /// (`fetch_len == section_len` → CRC check → `inline_section = Some(header_bytes)`), then `finish_chunk_row_index`.
    pub(crate) fn install_chunk_row_index_header(&self, cidx: usize, header_bytes: Bytes) -> Result<Arc<ChunkRowIndexCache>, FormatError>;
}
// Private helper (meta.rs): steps 8–9 of today's function — the "cr01 header total_rows does not match postscript
// row_count" check, `ChunkRowIndexCache::new(entry_offset, header, inline_section)`, and the first-insert-wins
// `guard.entry(cidx).or_insert_with(..)` — shared by branches A, B, and C:
//   fn finish_chunk_row_index(&self, cidx: usize, entry_offset: u64, header: ChunkRowIndexHeader, inline_section: Option<Bytes>) -> Result<Arc<ChunkRowIndexCache>, FormatError>;
// `chunk_row_index(cidx, reader)` keeps its signature and becomes: `match self.plan_chunk_row_index_header(cidx)? {
//   NoIndex => Ok(None), Ready(c) => Ok(Some(c)), Fetch(r) => Ok(Some(self.install_chunk_row_index_header(cidx, reader.read_range(r)?)?)) }`.

impl ChunkRowIndexCache {
    /// For a non-inline section (`self.inline_section.is_none()`): the touched non-empty buckets of `(pack_idx, cids)`
    /// (`cr01_bucket_for_chunk`, sorted + deduped, `bucket_payload_range(bid)` non-empty) that are not cached, with their
    /// absolute ranges computed exactly as today (`payloads_abs_off`, "cr01 payloads offset overflow",
    /// "cr01 bucket range start overflow", "cr01 bucket range end overflow"). Returns `vec![]` when
    /// `self.inline_section.is_some()`, when `cids` is empty, when `header.entry_count == 0`, or when nothing is missing.
    pub(crate) fn plan_missing_bucket_ranges(&self, pack_idx: u16, cids: &[u32]) -> Result<Vec<(usize, (u64, u64))>, FormatError>;

    /// Decodes ALL `(bid, bytes)` into a `Vec` first with `ChunkRowIndexBucket::decode(bytes, bid, header.num_buckets,
    /// header.total_rows, header.flags)?`, then locks `buckets` once and installs each with today's `guard[bid].get_or_insert(bucket)`
    /// (so a decode error installs nothing, as today).
    pub(crate) fn install_fetched_buckets(&self, fetched: &[(usize, Bytes)]) -> Result<(), FormatError>;

    /// Gains `coalesce: bool`. Order of operations:
    /// 1. Today's early returns (`cids.is_empty() || rg_first_row >= rg_end_row || header.entry_count == 0`).
    /// 2. If `self.inline_section.is_some()`: lock `buckets` once, `missing = touched.filter(|bid| guard[bid].is_none())`, then today's
    ///    per-bid inline slice + decode ("cr01 inline bucket slice out of bounds"), then the same single-lock install (no I/O).
    ///    Else: `let missing = self.plan_missing_bucket_ranges(pack_idx, cids)?;` and if non-empty read them with
    ///    `fetch_coalesced_blocks(reader, &raw, None)` when `coalesce`, else `fetch_exact_blocks(reader, &raw)`
    ///    (`raw` = the `(u64, u64)` ranges in `missing` order), map each bid's range to its bytes
    ///    ("missing fetched cr01 bucket" on a miss), then `self.install_fetched_buckets(&pairs)?`.
    /// 3. Collect every touched bucket from the cache (a missing one → `Corrupt { reason: "cr01 bucket missing after install" }`)
    ///    and run today's per-cid `bucket.lookup` / `partition_point` / sort / dedup unchanged.
    /// The "touched bucket ids" computation is a private helper shared by steps 2 and 3 (no duplicated logic).
    pub(crate) fn lookup_rows_in_rg(
        &self,
        reader: &dyn RangeReader,
        pack_idx: u16,
        cids: &[u32],
        rg_first_row: u32,
        rg_end_row: u32,
        coalesce: bool,
    ) -> Result<Vec<u32>, FormatError>;
}
```

```rust
// reader/payload.rs — `L0PayloadDir::read_chunks_from_reader` (payload.rs:4898) split; all `pub(super)`.

/// Owned plan of the missing `L0P2` frames of one call.
pub(super) struct L0FramePlan {
    /// `plan_l0_chunk_reads`'s unique chunk ids.
    pub(super) unique_cids: BTreeSet<u32>,
    /// Frames served from `caches.l0_frames` (fid → decompressed bytes).
    pub(super) cached: HashMap<u32, Bytes>,
    /// Frames to read: `(fid, abs_start, abs_end, raw_len)`, computed exactly as today
    /// ("L0 frame offset overflow", "L0 frame length overflow", "L0 frame end overflow", "L0 frame_id out of bounds").
    pub(super) missing: Vec<(u32, u64, u64, u32)>,
}

impl L0PayloadDir {
    /// Steps 2–4 of today's function: `plan_l0_chunk_reads(&self.chunks, &self.frames, cids)?`, the `caches.l0_frames`
    /// lookups under the `caches` lock, and the missing-frame range computation. Callers handle empty `cids` first.
    pub(super) fn plan_missing_frame_ranges(&self, caches: &Mutex<ReaderCaches>, rg_idx: usize, l0_offset: u64, cids: &[u32]) -> Result<L0FramePlan, FormatError>;

    /// Steps 6–8: for each `missing` frame take `fetched[&(start, end)]` ("missing L0 payload frame range"),
    /// `read_framed_pack_frame(.., MAX_FRAME_RAW_BYTES)?`, "L0 frame raw_len mismatch", insert into the decompressed map
    /// (seeded with `plan.cached`), then insert the new frames into `caches.l0_frames` under the lock, and return
    /// `slice_l0_chunks_from_frames(&self.chunks, &plan.unique_cids, &decompressed)`.
    pub(super) fn install_fetched_frames(&self, caches: &Mutex<ReaderCaches>, rg_idx: usize, plan: L0FramePlan, fetched: &HashMap<(u64, u64), Bytes>) -> Result<Vec<(u32, Bytes)>, FormatError>;

    /// Gains `coalesce: bool`: empty `cids` → `Ok(vec![])`; `plan_missing_frame_ranges`; if `missing` is non-empty,
    /// `fetch_coalesced_blocks(reader, &raw, retained_tail_start)` when `coalesce`, else `fetch_exact_blocks(reader, &raw)`
    /// (else an empty map, no read); `install_fetched_frames`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn read_chunks_from_reader(&self, reader: &dyn RangeReader, caches: &Mutex<ReaderCaches>, rg_idx: usize, l0_offset: u64, retained_tail_start: Option<u64>, cids: &[u32], coalesce: bool) -> Result<Vec<(u32, Bytes)>, FormatError>;
}
impl L0PayloadSource<'_> {
    /// Gains `coalesce: bool`, passed through to `read_chunks_from_reader` for `DirOnly` (ignored for `Full`).
    pub(super) fn read_chunks_vec(&self, reader: &dyn RangeReader, caches: &Mutex<ReaderCaches>, retained_tail_start: Option<u64>, cids: &[u32], coalesce: bool) -> Result<Vec<(u32, Bytes)>, FormatError>;
}
```

### Steps
1. **`plan.rs`:** split `fetch_coalesced_blocks` into `plan_coalesced_blocks` + `unpack_coalesced_blocks` and add `fetch_exact_blocks` per Contracts.
2. **`mod.rs`:** add the `staged_exact_reads` field and `open_with_shared_meta_staged`; rewire `open` / `open_with_shared_meta` per Contracts. Inside `rg_pruned_by_external_packs` (`mod.rs:707`), add as its first statement `let allow_open_packs = allow_open_packs && !self.staged_exact_reads;` (this covers its four callers: `mod.rs:1586`, `mod.rs:2826`, `stream.rs:626`, `top_k.rs:1356` — none of them changes). In `should_prefetch_packs` (`mod.rs:681`, wasm-gated) add `&& !self.staged_exact_reads`.
3. **`plan.rs` `prune_rg_mini_blocks`:** change `allow_open_uncached_packs` (`plan.rs:663`) to `!self.staged_exact_reads && !self.reader.is_remote() && lookups.is_empty() && preds.is_empty() && filter_exprs.is_empty()`.
4. **Exact reads at the two `CetraReader` sites:** in `fetch_blocks_and_lazy` (`meta.rs:2228`, local `all_ranges`) and `load_blocks_on_demand` (`eval.rs:1478`, local `missing_ranges`), call `fetch_exact_blocks(self.reader.as_ref(), &all_ranges)` / `(.., &missing_ranges)` when `self.staged_exact_reads`, else today's `fetch_coalesced_blocks(.., self.retained_tail_start)`.
5. **`meta.rs`:** split `chunk_row_index` and `lookup_rows_in_rg` per Contracts. Update callers: `eval.rs:1758`, `eval.rs:1791`, `eval.rs:1864` pass `!self.staged_exact_reads`; the test at `eval.rs:7193` passes `true`.
6. **`payload.rs`:** split `read_chunks_from_reader` and add `coalesce` to it and to `L0PayloadSource::read_chunks_vec` per Contracts. Update callers: `mod.rs:2213` and `payload.rs:3199` pass `!self.staged_exact_reads`.

### Tests (all in `reader/tests.rs` unless noted)
- **Zero-behavior-change check:** all existing tests pass unchanged apart from the `coalesce` argument at `eval.rs:7193`; in particular `pass20_remote_bounded_block_coalescing_and_single_wave_1536kib`, `cr01_inline_header_and_split_inline_s3_1_rtt_and_partial_read` (`eval.rs`), `cr01_header_total_rows_mismatch_is_rejected` (`meta.rs`), and the `CountingL0Reader` L0 tests.
- `plan_and_unpack_coalesced_blocks_match_fetch_coalesced_blocks`: on a 6 MiB deterministic byte buffer read through `SimulatedS3Reader::from_bytes(.., SimulatedS3Config::default()).with_remote_hint(false / true)`, for local and remote planning of the ranges used in `pass20_remote_bounded_block_coalescing_and_single_wave_1536kib` cases 1–4, `unpack_coalesced_blocks(&spans, &groups, spans.iter().map(|r| bytes.slice(r.start as usize..r.end as usize)).collect())` equals `fetch_coalesced_blocks`'s map; `plan_coalesced_blocks(&[], ..)` is empty; a `(5, 4)` range → "invalid block range with start > end"; `unpack` with one fewer buffer → "read_ranges returned unexpected span count"; a short buffer → "short read on coalesced block range".
- `fetch_exact_blocks_reads_exact_sorted_deduped_ranges` (clear the recorder right before each measured call): a recording reader (same shape as `pass20`'s `RecordingRangeReader`, `remote = true`) records exactly one `read_ranges` call equal to the sorted, deduped input ranges (with gaps of 1 byte that `fetch_coalesced_blocks` would merge); empty input records no call; `(5, 4)` → "invalid block range with start > end"; a reader returning a 1-byte-short buffer → "short read on exact block range".
- `staged_exact_reads_never_reads_across_block_boundaries`: write a file as `pass20` case 9 does (`id: Int64`, `payload_bin: Binary`, `WriteOptions::new(WriteProfile::L1Compact)`, but `row_group_size = 4_000`, `mini_block_size = 1_000`, `n = 12_000` so there are many adjacent blocks). Test-local `GapCheckingRangeReader { data: Bytes, allowed: Vec<Range<u64>>, remote: bool }`: `read_range(r)` / each range of `read_ranges` returns `Err(FormatError::Corrupt { reason: "read outside staged ranges" })` unless `r` is contained in one `allowed` range; `allowed` = every `blk.offset..blk.offset + BLOCK_FRAME_HEADER_LEN as u64 + u64::from(blk.stored_len)` in `meta.block_dir` plus every `entry.offset..entry.offset + u64::from(entry.len)` in `meta.lazy_dir`. With `meta = CetraFileMeta::read_from(&SliceReader::new(bytes.clone()), None)?` and `remote = true`: `CetraReader::open_with_shared_meta_staged(reader, Arc::new(meta), None, None, true)` runs `scan(&ScanRequest::default())` and `take_rows(&[0, 4_500, 11_999], None, 1)` successfully with the same rows as a `SliceReader` reader; the same calls with `staged_exact_reads = false` fail with "read outside staged ranges" (proving the coalesced path would span blocks).
- `staged_exact_reads_lookup_rows_in_rg_is_exact` (in `reader/tests.rs`): copy the 65,536-row fixture of `cr01_inline_header_and_split_inline_s3_1_rtt_and_partial_read` (`eval.rs:~7020–7110`; CR01 spills, `ChunkRowHeader` inline → branch B, `inline_section == None`). Read through a recording reader shaped like `pass20`'s `RecordingRangeReader` (`remote = true`). For EACH `coalesce` value build a fresh `CetraFileMeta` + `chunk_row_index` (caches are first-insert-wins and shared). Copy the fixture's private helper `make_opt_test_pack_opts` (`eval.rs:~4860`) too; the CR01 column is `cidx = 3`. Take `nb = usize::from(parsed_hdr.num_buckets)` and bucket emptiness from `parsed_hdr.bucket_payload_range(bid)`, where `parsed_hdr` is the `ChunkRowIndexHeader::parse` result the copied fixture code already computes (its fields are `pub(crate)`; `ChunkRowIndexCache.header` itself is private). Pick `cids` by brute force with `cr01_bucket_for_chunk(0, cid, nb)` so they hit two distinct non-empty buckets less than 64 KiB apart. Clear the recorder (`take_calls()`) right before the measured `lookup_rows_in_rg` call. Before the call capture `let missing = cr01.plan_missing_bucket_ranges(0, &cids)?` (2 entries) and `raw: Vec<(u64, u64)>` from it. `coalesce = false` records exactly one `read_ranges` call equal to `raw` mapped to `s..e`; `coalesce = true` records exactly `plan_coalesced_blocks(&raw, true, None)?.0`; both return the same rows.
- `staged_exact_reads_l0_reads_are_exact` (in `reader/tests.rs`): copy the fixture of `take_rows_reads_only_referenced_l0_frames_and_caches_dir` (`tests.rs:~15058`, ≥ 8 frames of 512 KiB) and use the module-level `CountingL0Reader` (`tests.rs:~15008`) unchanged (`is_remote() == false`); clear it (`take_ranges()`) right before each measured call. Get the dir with `reader.load_l0_dir(rg)`; choose `cids` in two adjacent frames using `dir.chunks()` / `dir.frames()`; call `dir.read_chunks_from_reader(reader_ref, &Mutex::new(ReaderCaches::default()), rg, l0_offset, None, &cids, coalesce)` with a FRESH `ReaderCaches` per call: with `raw` = for each chosen fid, `(rel_off, stored_len, _) = dir.frames()[fid]` → `(l0_offset + rel_off, l0_offset + rel_off + PACK_FRAME_HEADER_LEN as u64 + u64::from(stored_len))`: `coalesce = false` reads exactly the two `raw` ranges, `coalesce = true` reads exactly `plan_coalesced_blocks(&raw, false, None)?.0` (one merged span); both return equal chunks.
- `staged_exact_reads_suppresses_pre_wave1_pack_opens`: copy the fixture and the `CountingPackResolver` of `pass13_single_flight_pack_open_trigram_and_edge_table_under_parallel_scan` (`tests.rs:~7760`; the resolver opens the pack with `ChunkPackReader::open_with_tail_hint` over its `SimulatedS3Reader`); open the `.cetra` over a LOCAL `SliceReader` (`is_remote == false`). Assert first that the payload blocks are `Encoding::PayloadRefs` with `BLOCK_FLAG_NO_INLINE_PAYLOADS`. Subs: `vec![vec![ResolvedSubTarget { phys_col: 1, ancestor_headers: vec![], is_varlen_child: false, query: SubstringQuery::like("input", "<absent needle of >= 3 bytes>") }]]` (the literal pattern at `tests.rs:~6933`); `dict_sub_bitmaps = &[vec![None]]`. For each `staged` in `[true, false]`, on a FRESH reader (`open_with_shared_meta_staged(.., None, staged)`) and fresh resolver: (a) `prune_rg_mini_blocks(0, mb_count, None, &TimeRange::unbounded(), &[], &[], &[], &subs, &[vec![None]])` and (b) on another fresh reader, `rg_pruned_by_external_packs(0, &(0..mb_count).collect::<Vec<_>>(), &subs, true)`: `resolve_calls == 0` when `staged`, `>= 1` when not (for (a) and (b) separately).

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`refactor(format): split cetra block, CR01, and L0 reads into planners and add staged_exact_reads`

---

## Phase 2a.3b — `top_k` Planning Helpers & `pub(crate)` Reader Visibility

**Goal:** Factor three pure pieces out of `scan_top_k_with_limits_and_keys` (zero behavior change) and widen the reader modules, types and helpers that Milestone 2b's `TakeRowsMachine` / `ScanMachine` will drive to `pub(crate)`. No logic changes besides the moves.

### Edit
- `crates/format/src/reader/mod.rs`
- `crates/format/src/reader/top_k.rs`
- `crates/format/src/reader/plan.rs`
- `crates/format/src/reader/meta.rs`
- `crates/format/src/reader/eval.rs`
- `crates/format/src/reader/materialize.rs`
- `crates/format/src/reader/payload.rs`

### Contracts

```rust
// reader/top_k.rs — replaces the function-local `struct CandidateRg` (top_k.rs:1323), which is deleted.
pub(crate) struct TopKOrderedRg {
    pub(crate) rg_idx: usize,
    pub(crate) surviving_mbs: Vec<usize>,
    pub(crate) best_bound: Option<TopKKey>,
    pub(crate) worst_bound: Option<TopKKey>,
}

/// `Some` iff the shared Phase-1 wave applies (≥ 2 overlapping candidates and the total fits the cap).
pub(crate) struct SharedTopKP1Plan {
    pub(crate) in_shared_p1: Vec<bool>,
    pub(crate) ranges: Vec<(u64, u64)>,
    pub(crate) dict_cols: Vec<usize>,
}

impl CetraReader {
    /// Moves `top_k.rs:1317–1406` (the per-RG loop: cancel check, `rg_blooms_may_match`, `prune_rg_mini_blocks`,
    /// `rg_pruned_by_external_packs`, best/worst bounds via `block_top_k_bounds`; WITHOUT the local `struct CandidateRg`
    /// at 1323–1328) plus the sort at 1412–1424. The function first recomputes `let order_col = spec.col_idx;`,
    /// `let order_dt = &self.meta.schema_meta.schema.fields()[order_col].data_type;` and `allow_pre_wave1_pack_open`
    /// exactly as today; the caller KEEPS its own `order_col` / `order_dt` (1315–1316, used later), keeps
    /// `if candidates.is_empty() { return Ok((Vec::new(), Vec::new(), Vec::new())); }` right after the call, and keeps
    /// 1426–1458 (`heap`, `null_rows`, `empty_map_proj`, `empty_structs`, `p1_proj`, `has_payload_sub`, `prebuilt_plans`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan_top_k_candidate_rgs(
        &self,
        spec: TopKSpec,
        rg_order: &[usize],
        time_col_idx: Option<usize>,
        time_range: &TimeRange,
        lookups: &[(usize, &IdLookup)],
        lookup_hashes: &[(usize, Vec<u64>)],
        preds: &[(usize, &Predicate)],
        filter_exprs: &[ResolvedFilterExpr],
        subs: &[Vec<ResolvedSubTarget>],
        dict_sub_bitmaps: &[Vec<Option<Bitmap>>],
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Vec<TopKOrderedRg>, FormatError>;

    /// The pure planning part `top_k.rs:1466–1549` moved verbatim (early `if candidates.len() < 2 { return Ok(None) }`;
    /// `None` when `coalesced_count < 2` or `p1_total_bytes > max_coalesce_bytes`; the comment at 1460–1463 moves with the
    /// const): the `candidates.len() >= 2` check, the
    /// `in_shared` overlap marking, the `coalesced_count >= 2` check, the range / L0 / dict collection, the
    /// `max_coalesce_bytes` choice (`IO_WAVE_MAX_BYTES` when `self.reader.is_remote()`, else the moved
    /// `TOP_K_LOCAL_OVERLAP_COALESCE_MAX_BYTES` constant, now a module-level private `const` in `top_k.rs`), and
    /// `uncached_non_inline_lazy_dict_bytes`. Returns `None` wherever today's code yields `(None, Vec::new())`.
    /// The caller keeps the I/O: `cancel` check → `fetch_blocks_and_lazy_maybe_prefetch_packs(&plan.ranges, &[], &[], &plan.dict_cols, false)?`
    /// → `refresh_dict_sub_bitmaps(subs, dict_sub_bitmaps)` → `(Some(Arc::new(cache)), plan.in_shared_p1)`.
    pub(crate) fn plan_shared_top_k_p1_wave(
        &self,
        candidates: &[TopKOrderedRg],
        prebuilt_plans: &[Arc<RgIoPlan>],
        spec: TopKSpec,
        has_payload_sub: bool,
    ) -> Result<Option<SharedTopKP1Plan>, FormatError>;
}

/// Module-level free fn placed just before `effective_top_k_limit`. The body of the Phase-2 closure after
/// `take_rows_inner` returns `taken` (`top_k.rs:~1775–1870`) moved verbatim: the early returns, `DecodedBatch::concat`
/// with its budget `try_grow`/reconcile, the `reorder_idx` build (`for &grow in ordered_rows` + `sorted_rows.binary_search`),
/// the local `ReborrowedBudget` struct (moves with it), per-column `take`, and the final budget reconcile — EXCEPT the
/// final reconcile's `if let (Some(r), Some(before)) = (res.as_deref_mut(), res_before)` is written
/// `(res, res_before)` (last use of the parameter; otherwise `clippy::needless_option_as_deref` fails `just lint`).
/// The closure body becomes: `let taken = self.take_rows_inner(..)?; let already_in_order = ordered_rows == sorted_rows;
/// concat_and_reorder_top_k_batches(proj_schema, proj_indices, &ordered_rows, &sorted_rows, already_in_order, taken, res, res_before)`,
/// followed by the unchanged `})(res.as_deref_mut())` and `match phase2` rollback. (If today's `already_in_order` is computed
/// differently, keep today's expression.)
#[allow(clippy::too_many_arguments)]
pub(crate) fn concat_and_reorder_top_k_batches(
    proj_schema: &Arc<FormatSchema>,
    proj_indices: &[usize],
    ordered_rows: &[u64],
    sorted_rows: &[u64],
    already_in_order: bool,
    taken: Vec<DecodedBatch>,
    mut res: Option<&mut (dyn MemoryBudget + '_)>,
    res_before: Option<usize>,
) -> Result<Vec<DecodedBatch>, FormatError>;
```

### Steps
1. **`top_k.rs` extraction:** add `TopKOrderedRg`, `SharedTopKP1Plan`, `plan_top_k_candidate_rgs`, `plan_shared_top_k_p1_wave`, and `concat_and_reorder_top_k_batches`; `scan_top_k_with_limits_and_keys` calls all three in place of the moved code (so all three have a live non-test caller). If the moved code reads any local not listed in the signatures, stop and report rather than adding a parameter.
2. **Module visibility (`reader/mod.rs:4–13`):** `pub(crate) mod {materialize, meta, payload, plan, top_k};` (`eval` is already `pub(crate)`; `stream`, `verify`, `tests` unchanged).
3. **Widen to `pub(crate)`, by group, types first** (`pub(super)` in `plan.rs`/`meta.rs`/`eval.rs`/`materialize.rs`/`payload.rs` means `pub(in crate::reader)`; widen every listed field too). Each group is widened together so no `private_interfaces` warning appears. In `mod.rs`, `pub(super)` already equals `pub(crate)` (rewriting it is optional and harmless):
   - **Group A (`plan.rs` types):** `ResolvedSubTarget` (+ fields), `ResolvedFilterExpr`, `RgIoPlan` (+ fields, `all_phys_cols`), `ActiveMiniBlock`, `TouchedMbRows`, `TakeMiniBlock`, `BlockCacheReader` (+ `read_block`), `DecodedPhase1`.
   - **Group B (`payload.rs` types):** `L0HeaderInfo` (+ fields), `L0PayloadDir` (+ fields, `parse_header`, `parse_tables`, `chunks`, `frames`, `measure_chunks_bytes`, `check_chunks_budget`, and 2a.3a's `L0FramePlan` (+ fields), `plan_missing_frame_ranges`, `install_fetched_frames`, `read_chunks_from_reader`), `L0FrameCache`, `L0PayloadSource` (+ `chunks`, `frames`, `measure_chunks_bytes`, `check_chunks_budget`, `read_chunks_vec`), `ParsedL0Payload` (+ `parse`, `measure_chunks_bytes`, `check_chunks_budget`, and its own `read_chunks_vec`), `ResolvedChunks` (+ `empty`, `from_pack_entries`, `set_l0`, `clear_l0`, `get`), `PayloadWavePlan`, `CollectedChunkRefs`, `PHASE2_PAYLOAD_WAVE_TARGET_BYTES`.
   - **Group C (`mod.rs`):** `IO_WAVE_MAX_BYTES`, `REMOTE_SINGLE_WAVE_P2_MAX_BYTES`, `ReaderCaches` (+ ALL fields incl. `l0_dirs`, `l0_frames`), `P2CandidateFetch` (+ all fields), the `CetraReader::caches` field, `has_pack_source`, `rg_pruned_by_external_packs`, `load_l0_dir`, `can_defer_payload_p1_via_cr01`, `collect_deferred_p1_cols`, `collect_p2_candidate_ranges_and_dicts`, `take_rows_with_limits_and_map_proj`, `take_rows_inner`, `build_dict_sub_bitmaps`, `refresh_dict_sub_bitmaps`, `rg_blooms_may_match`, `truncate_batch_selection`, `truncate_batch_selection_tail`, `TAKE_COALESCE_MAX_ROWS`, `TAKE_COALESCE_MAX_BYTES`, `estimate_batch_bytes`, `flush_take_run`, `coalesce_take_batches`, and 2a.3a's `open_with_shared_meta_staged` (already `pub(crate)`). Keep `has_uncached_packs`, `should_prefetch_packs`, `prefetch_packs` and `fetch_blocks_and_lazy_maybe_prefetch_packs` as they are.
   - **Group D (`meta.rs`, `impl CetraReader`):** `collect_missing_lazy_entries`, `load_inline_lazy_indexes`, `uncached_non_inline_lazy_dict_bytes`, `fetch_blocks_and_lazy`, `ensure_lazy_indexes_loaded`, `blooms_may_match`, `get_cached_dict`, `resolve_pack`.
   - **Group E (`plan.rs` fns):** `is_sort_col0_mb_monotonic`, `resolve_filter_expr`, `collect_filter_expr_dict_cols`, `candidate_rg_range`, `prune_rg_mini_blocks`, `build_rg_io_plan`, `find_shredded_subcol`, `resolve_time_column`, and 2a.3a's `plan_coalesced_blocks`, `unpack_coalesced_blocks`, `fetch_coalesced_blocks`, `fetch_exact_blocks`.
   - **Group F (`eval.rs`):** `PayloadOrGroup` (+ fields), `InlineFastPathMeta` (+ fields) first, then `eval_phase1_mbs`, `eval_phase1_mbs_batched_payload`, `eval_phase1_mb`, `eval_phase1_mb_narrow`, `ensure_p1_col`, `compute_inline_fast_path_meta`, `load_blocks_on_demand`, `eval_cr01_col_in_rg`, `eval_inline_fast_path_blocks`, `is_payload_blk_all_null`, `group_payload_or_disjuncts`, `eval_narrow_sub_disjunct`, `is_always_false_pred`, `is_supported_id_lookup_type`, `trim_bitmap_mask`.
   - **Group G (`materialize.rs`):** `materialize_phase2_mbs`, `materialize_take_mbs`, `mask_from_indices`.
   - **Group H (`top_k.rs`):** `TopKKey`, `TopKHeapEntry` (+ fields `key`, `global_row`, `descending`) first, then `block_top_k_bounds`, `block_pruned_by_heap`, `push_column_top_k`, `validate_top_k_spec`, `effective_top_k_limit`.
4. If any widening still produces `private_interfaces` (a signature naming a type not in the list), stop and report the item and type instead of widening further.

### Tests
- **Zero-behavior-change check:** all existing tests pass unchanged, in particular every `top_k.rs` test (`scan_top_k_files_prunes_dominated_files_and_merges_ties` and its `RecordingRangeReader` wave assertions) and `desc_limit_returns_exact_newest_timestamps_on_20k_sorted_file`.
- `top_k::tests::plan_shared_top_k_p1_wave_matches_overlap_and_cap`:
  - Ordering: on the 20k sorted file of `reader::tests::desc_limit_returns_exact_newest_timestamps_on_20k_sorted_file` (`reader/tests.rs:1481`; copy its file-building code; 2 row groups), with `rg_order = (0..r.meta.rg_dir.len()).collect::<Vec<_>>()` and `r.plan_top_k_candidate_rgs(spec, &rg_order, None, &TimeRange::default(), &[], &[], &[], &[], &[], &[], None)?`, the candidate `rg_idx` order is `[1, 0]` for `descending = true` and `[0, 1]` for `false`.
  - Shared wave (`spec = TopKSpec::desc(0, 10)`, as the copied fixture uses; call `plan_top_k_candidate_rgs` with the same `spec` to get `c`): on the overlapping two-row-group fixture of `overlapping_multi_rg_top_k_coalesces_phase1_regardless_of_remote_hint` (`top_k.rs:~2770`; copy its file-building code), build `plans` as `Arc::new(r.build_rg_io_plan(c.rg_idx, &c.surviving_mbs, &[spec.col_idx], &empty_structs, &empty_map_proj, None, &TimeRange::default(), &[], &[], &[], &[]))` per candidate (empty `HashMap`s for the two maps); `r.plan_shared_top_k_p1_wave(&c, &plans, spec, false)?` is `Some` with `in_shared_p1[0] == true` and non-empty `ranges`; `r.plan_shared_top_k_p1_wave(&c[..1], &plans[..1], spec, false)?` is `None`.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`refactor(format): extract top_k planning helpers and widen reader internals to pub(crate)`

---

## Phase 2a.3c — `.ctpk` Range Planners, Installers & Coalescing Unpack

**Goal:** Split every I/O-performing `ChunkPackReader` cache loader (coalesced reads, `TS03`, `PB02`, `EB01`, edge table) into a pure range planner + a pure installer, with each existing method becoming plan → read → install with the SAME reads in the same order (same ranges, same `read_range` vs `read_ranges` calls, same GET counts), the same errors, and the same single-flight locking. Frame scans (`scan_frames_parallel_static_cancellable`, `scan_chunks_*`, `fetch_frames_and_dict`, `read_chunks`) are NOT changed, so local parallel per-frame reads stay as they are.

### Edit
- `crates/format/src/payload/pack.rs`

### Contracts

```rust
// payload/pack.rs — coalescing (`read_ranges_remote_coalesced`, pack.rs:3033).

/// Steps 1–4 of today's `read_ranges_remote_coalesced`, moved verbatim: "inverted pack read range", skip empty
/// ranges, sort member indices by `(start, end)`, and today's merge rule (`REMOTE_PACK_UNCONDITIONAL_GAP`,
/// `REMOTE_PACK_COALESCE_MAX_GAP`, `REMOTE_PACK_COALESCE_MAX_SPAN`, `crosses_tail` against `retained_tail_start`).
pub(crate) struct PackCoalescedPlan {
    /// Spans in wire order (sorted by start).
    pub(crate) spans: Vec<Range<u64>>,
    /// For each span, the indices into the input `ranges` it serves.
    pub(crate) members: Vec<Vec<usize>>,
}
pub(crate) fn plan_pack_coalesced_ranges(ranges: &[Range<u64>], retained_tail_start: Option<u64>) -> Result<PackCoalescedPlan, FormatError>;

/// Steps 6–7, moved verbatim: "read_ranges returned wrong coalesced span count", "short read on coalesced pack frame span",
/// the per-member slicing ("coalesced pack range start overflows usize", "coalesced pack range end overflows usize",
/// "coalesced pack slice out of bounds"). Returns one `Bytes` per input range in INPUT order (`Bytes::new()` for empty ranges).
pub(crate) fn unpack_pack_coalesced_ranges(ranges: &[Range<u64>], plan: &PackCoalescedPlan, fetched: Vec<Bytes>) -> Result<Vec<Bytes>, FormatError>;

// `read_ranges_remote_coalesced(&self, ranges)` keeps its name and signature (tests call it directly) and becomes:
// `let plan = plan_pack_coalesced_ranges(ranges, self.retained_tail_start)?; if plan.spans.is_empty() { return Ok(vec![Bytes::new(); ranges.len()]); }
//  let fetched = self.reader.read_ranges(&plan.spans)?; unpack_pack_coalesced_ranges(ranges, &plan, fetched)`.
```

```rust
// payload/pack.rs — TS03 trigram section (`trigram_section_cached` 4602, `read_trigram_section_uncached` 4621).
impl ChunkPackReader {
    /// Private: steps 1–4 of `read_trigram_section_uncached` moved verbatim — `Ok(None)` when `trigram_len == 0`,
    /// then "pack trigram_len exceeds MAX_BLOOM_BYTES", "trigram section range overflow", "trigram section out of pack bounds",
    /// → `Ok(Some(start..end))`.
    fn trigram_section_bounds(&self) -> Result<Option<Range<u64>>, FormatError>;
    /// Private: step 6 moved verbatim — "short read on pack trigram section" (length vs `trigram_len`), magic, CRC, flags, … → `TrigramSectionData`.
    fn decode_trigram_section(&self, section: &[u8]) -> Result<TrigramSectionData, FormatError>;

    /// Exact order: (1) `trigram_cache` set → `Ok(None)`; (2) `trigram_section_bounds()?` is `None` (`trigram_len == 0`)
    /// → `Ok(None)`; (3) `inline_trigram.is_some()` → `Ok(None)`; (4) else `Ok(Some(range))`. Bounds errors therefore
    /// surface before the inline bytes are used, as today.
    pub(crate) fn plan_trigram_range(&self) -> Result<Option<Range<u64>>, FormatError>;

    /// Must be called with `self.toc.trigram_init` held (proof: `_guard`). If cached, returns it. Else builds the data:
    /// `trigram_len == 0` → today's empty `TrigramSectionData`; else from `fetched` if `Some`, else from `inline_trigram`,
    /// else `Corrupt { reason: "pack trigram section not fetched" }`; `decode_trigram_section`; `trigram_cache.set`; return the cached ref
    /// ("trigram cache uninitialized" as today if unset).
    pub(crate) fn install_trigram_section_locked(&self, _guard: &std::sync::MutexGuard<'_, ()>, fetched: Option<Bytes>) -> Result<&TrigramSectionData, FormatError>;
}
// `trigram_section_cached` keeps its signature: fast path `trigram_cache.get()`; lock `trigram_init`
// (`unwrap_or_else(|p| p.into_inner())`); `let fetched = match self.plan_trigram_range()? { Some(r) => Some(self.reader.read_range(r)?), None => None };`
// `self.install_trigram_section_locked(&guard, fetched)` — the read stays under the lock (single-flight unchanged).
// `read_trigram_section_uncached(bypass_inline)` keeps its signature (used by `verify_full` and tests):
// `match self.trigram_section_bounds()? { None => empty data, Some(r) => { section = inline-or-read as today; self.decode_trigram_section(&section) } }`.
```

```rust
// payload/pack.rs — edge table (`read_edge_table_flat` 4973, `read_edge_table_flat_uncached` 4990): same pattern.
impl ChunkPackReader {
    /// Private: steps 1–5 — `Ok(None)` when `edge_table_len == 0`; "non-zero edge_table_len when chunk_count is 0",
    /// "pack edge_table_len exceeds maximum for chunk_count", "edge table range overflow", "edge table out of pack bounds".
    fn edge_table_bounds(&self) -> Result<Option<Range<u64>>, FormatError>;
    /// Private: steps 7–8 — "short read on pack edge table" and the frame-walk decode → `FlatEdgeTable`.
    fn decode_edge_table_flat(&self, framed: &[u8]) -> Result<FlatEdgeTable, FormatError>;
    /// Exact order: (1) `edge_table_cache` set → `Ok(None)`; (2) `edge_table_bounds()?` is `None` → `Ok(None)`;
    /// (3) `inline_edge_table.is_some()` → `Ok(None)`; (4) else `Ok(Some(range))` (bounds errors before inline use, as today).
    pub(crate) fn plan_edge_table_range(&self) -> Result<Option<Range<u64>>, FormatError>;
    /// Called with `self.toc.edge_table_init` held. Cached → return it; `edge_table_len == 0` → today's empty table;
    /// else decode from `fetched`, else `inline_edge_table`, else `Corrupt { reason: "pack edge table not fetched" }`;
    /// in every case (including the empty table) `edge_table_cache.set`, then return `edge_table_cache.get().map_or(table, Arc::clone)` as today.
    /// The empty `TrigramSectionData` / empty `FlatEdgeTable` literals move into private `fn empty_trigram_section() -> TrigramSectionData`
    /// / `fn empty_flat_edge_table() -> FlatEdgeTable` used by both the installers and the `*_uncached` functions.
    pub(crate) fn install_edge_table_locked(&self, _guard: &std::sync::MutexGuard<'_, ()>, fetched: Option<Bytes>) -> Result<Arc<FlatEdgeTable>, FormatError>;
}
// `read_edge_table_flat`: fast path; lock `edge_table_init`; plan → `self.reader.read_range(r)?` → `install_edge_table_locked`.
// `read_edge_table_flat_uncached(bypass_inline)`: `match self.edge_table_bounds()? { None => Ok(empty_flat_edge_table()), Some(r) => (inline-or-read as today) → decode_edge_table_flat }`.
// Ownership (clippy `needless_pass_by_value`): every installer and `unpack_pack_coalesced_ranges` CONSUMES its `fetched` / `plan`
// arguments (`fetched.into_iter()`, `match fetched { Some(b) => .. }`, `plan.out.into_iter()`, `plan.missing.into_iter()`).
```

```rust
// payload/pack.rs — PB02 posting buckets (`load_posting_buckets` 4262).
pub(crate) struct PostingBucketFetch {
    pub(crate) bid: u16,
    /// Absolute pack range `posting_off + b_start .. posting_off + b_end`.
    pub(crate) range: Range<u64>,
    /// Posting-section-relative `b_start .. b_end` (for `inline_posting` slicing; today's `u32` values).
    pub(crate) rel: Range<u32>,
}
pub(crate) struct PostingBucketPlan {
    /// The input `bucket_ids`, copied (the installer fills slot `i` from the cache by `bucket_ids[i]`, as today).
    pub(crate) bucket_ids: Vec<u16>,
    /// One slot per input `bucket_ids` entry, in input order; `Some` for cache hits and empty buckets.
    pub(crate) out: Vec<Option<Arc<PostingBucket>>>,
    /// Distinct missing buckets in first-seen order.
    pub(crate) missing: Vec<PostingBucketFetch>,
}
impl ChunkPackReader {
    /// Steps 3–5 of today's function moved verbatim, given the already-loaded `ts` (callers obtain it via
    /// `trigram_section_cached()?` first, as today): "posting index missing from pack", "posting bucket id out of range",
    /// "pack posting_off underflows trigram_off", cache hits, empty buckets inserted into `toc.posting_buckets` as
    /// `PostingBucket::empty()` (today's plan-time cache write, kept), missing buckets with "posting bucket offset overflow" /
    /// "posting bucket end overflow".
    pub(crate) fn plan_posting_bucket_ranges(&self, ts: &TrigramSectionData, bucket_ids: &[u16]) -> Result<PostingBucketPlan, FormatError>;
    /// `fetched` holds one buffer per `plan.missing` entry, in order (`fetched.len() != plan.missing.len()` →
    /// `Corrupt { reason: "posting bucket fetch count mismatch" }`). Per bucket: `raw.len() != range length` →
    /// "short read on pb02 posting bucket", `PostingBucket::decode(&raw)?`; then today's step 8 (relock,
    /// `entry(bid).or_insert`, fill `out`, "posting bucket cache missing after decode").
    pub(crate) fn install_posting_buckets(&self, plan: PostingBucketPlan, fetched: Vec<Bytes>) -> Result<Vec<Arc<PostingBucket>>, FormatError>;
}
// `load_posting_buckets(bucket_ids)` keeps its signature: empty → `Ok(vec![])`; `let ts = self.trigram_section_cached()?;`
// `let plan = self.plan_posting_bucket_ranges(ts, bucket_ids)?;` no missing → return `out` flattened (as today);
// `fetched` = (a) `inline_posting`: per bucket `let (s, e) = (rel.start as usize, rel.end as usize); if inline.get(s..e).is_none() { return Err(Corrupt { reason: "inline posting bucket out of bounds" }) }; inline.slice(s..e)`, no I/O;
// (b) `self.reader.is_remote() && missing.len() > 1`: `self.read_ranges_remote_coalesced(&ranges)?`;
// (c) else: one `self.reader.read_range(range)?` per missing bucket, in `missing` order (same N reads as today);
// then `install_posting_buckets(plan, fetched)`. (Behavior note, accepted: in (c) a corrupt bucket is now detected after all
// N reads instead of between them, and in the PB02/EB01 inline paths all slices are bounds-checked before any bucket is decoded,
// so a pack with several corrupt buckets may report a different first error; successful paths read and return exactly as today.)
```

```rust
// payload/pack.rs — EB01 edge posting buckets (`load_edge_posting_buckets_both` 4398): same pattern.
pub(crate) struct EdgePostingBucketFetch {
    pub(crate) key: (bool, u16),
    pub(crate) range: Range<u64>,
    pub(crate) rel: Range<u32>,
}
pub(crate) struct EdgePostingBucketPlan {
    /// The input id slices, copied (the installer fills slots by `(true, tail_bids[i])` / `(false, head_bids[i])`).
    pub(crate) tail_bids: Vec<u16>,
    pub(crate) head_bids: Vec<u16>,
    pub(crate) tail_out: Vec<Option<Arc<PostingBucket>>>,
    pub(crate) head_out: Vec<Option<Arc<PostingBucket>>>,
    pub(crate) missing: Vec<EdgePostingBucketFetch>,
}
impl ChunkPackReader {
    /// Today's steps 2–4 after `trigram_section_cached` and the `plan_side` closure (tail first, then head) moved
    /// verbatim, given `ts`; replaces the local `MissingEdgeBucket` struct.
    pub(crate) fn plan_edge_posting_bucket_ranges(&self, ts: &TrigramSectionData, tail_bids: &[u16], head_bids: &[u16]) -> Result<EdgePostingBucketPlan, FormatError>;
    /// `fetched.len() != plan.missing.len()` → "read_ranges returned wrong EB01 posting bucket count" (today's reason);
    /// per bucket "short read on EB01 posting bucket", empty slice → `PostingBucket::empty()`, else `decode`; then today's
    /// install / fill ("EB01 tail posting bucket cache missing after decode", head equivalent).
    pub(crate) fn install_edge_posting_buckets(&self, plan: EdgePostingBucketPlan, fetched: Vec<Bytes>) -> Result<EdgePostingBuckets, FormatError>;
}
// `load_edge_posting_buckets_both` keeps its signature: both empty → `Ok((vec![], vec![]))`; `trigram_section_cached()?`;
// plan; no missing → as today; `fetched` = inline slices (same code as PB02, reason "inline EB01 posting bucket out of bounds") or ONE
// `if self.reader.is_remote() && missing.len() > 1 { self.read_ranges_remote_coalesced(&ranges)? } else { self.reader.read_ranges(&ranges)? }`
// (as today); `install_edge_posting_buckets(plan, fetched)`.
```

```rust
// payload/pack.rs — frames (no logic change; visibility only, for Milestone 2b):
pub(crate) type PreparedFrameGroups = (Vec<(u32, Vec<u32>)>, Vec<Range<u64>>, Option<Arc<PackDecoderDict>>, bool);
impl ChunkPackReader {
    pub(crate) fn prepare_frame_chunk_groups(&self, chunk_ids: &[u32]) -> Result<PreparedFrameGroups, FormatError>;
    pub(crate) fn validated_dict_range(&self) -> Result<Option<Range<u64>>, FormatError>;
    pub(crate) fn install_decoder_dict_from_framed(&self, framed: &[u8]) -> Result<Arc<PackDecoderDict>, FormatError>;
}
```

### Steps
1. Add `PackCoalescedPlan`, `plan_pack_coalesced_ranges`, `unpack_pack_coalesced_ranges` and rewrite `read_ranges_remote_coalesced` per Contracts.
2. Split the `TS03` and edge-table loaders per Contracts (private bounds/decode helpers, `plan_*`, `install_*_locked`), rewriting `trigram_section_cached`, `read_trigram_section_uncached`, `read_edge_table_flat`, `read_edge_table_flat_uncached`.
3. Split `load_posting_buckets` and `load_edge_posting_buckets_both` per Contracts.
4. Widen `PreparedFrameGroups`, `prepare_frame_chunk_groups`, `validated_dict_range`, `install_decoder_dict_from_framed` to `pub(crate)`.
5. Every new `pub(crate)` item has a live non-test caller in this phase: `plan_pack_coalesced_ranges` / `unpack_pack_coalesced_ranges` ← `read_ranges_remote_coalesced`; `plan_trigram_range` / `install_trigram_section_locked` ← `trigram_section_cached`; `plan_edge_table_range` / `install_edge_table_locked` ← `read_edge_table_flat`; `plan_posting_bucket_ranges` / `install_posting_buckets` ← `load_posting_buckets`; `plan_edge_posting_bucket_ranges` / `install_edge_posting_buckets` ← `load_edge_posting_buckets_both`; the widened frame/dict items already have callers. Do NOT add `is_remote()` / `retained_tail_start()` / `read_raw_ranges()` accessors (no caller until Milestone 2b).

### Tests (in `payload/pack.rs` `tests`)
- **Zero-behavior-change check:** every existing test passes unchanged, in particular the read-counting tests `pass13a_inline_trigram_and_edge_table_slicing_zero_extra_reads`, `pass14c_cold_zstd_dict_and_frames_coalesced_into_single_wave`, `pass19_remote_frame_coalescing_gap_cap_tail_boundary_dict_short_read_and_local_passthrough`, `pass20_adaptive_remote_tail_hint_4mib_threshold`, `pass26_ts03_auto_dict_validation_coalescing_and_small_pack_tail`, `local_parallel_frame_scan_reads_ranges_per_worker_and_preserves_s3_batching`, `pb02_oversized_bucket_rejected_before_io`, `pack_toc_shares_edge_table_and_dict_cache_across_readers`, the `read_trigram_section_uncached(true)` / `read_edge_table_flat` corruption tests, and in `payload/search.rs`: `eb01_boundary_posting_roundtrip_frame16_chunk_precision_and_zero_edge_table_read`, `s3_cold_miss_zero_extra_gets_and_long_needle_max_two_waves`, and the 0-GET pruning tests (`unicode_ilike_trigram_pruning_alienacion_and_flat_search_parity`, `cjk_arabic_thai_emoji_ilike_extracts_trigrams_prunes_packs_and_matches_exact`, `long_needle_bloom_prunes_single_and_multi_chunk_rows_with_exact_parity`, `disjunctive_trigram_probes_prune_cyrillic_greek_latin1_with_zero_false_negatives`, `pigeonhole_boundary_bloom_zero_false_negatives_for_all_splits_5_to_64`), and the trigram single-flight test in `reader/tests.rs` (`CountingPackResolver`, `tests.rs:~7851`).
- `plan_pack_coalesced_ranges_matches_pass19_spans` (pure, no reader): with synthetic ranges mirroring `pass19_remote_frame_coalescing_gap_cap_tail_boundary_dict_short_read_and_local_passthrough` (its range sets are local to that test; rebuild them): case 1 `[r_c, r_a, r_b]` with `r_a`/`r_b` within `REMOTE_PACK_UNCONDITIONAL_GAP` and `r_c` far away → `spans == [r_a.start..r_b.end, r_c]`, `members` mapping back to input indices; case 2 ranges totalling > `REMOTE_PACK_COALESCE_MAX_SPAN` → ≥ 2 spans each ≤ the cap; case 3 a > 4 MiB range then a tiny one → `[huge, tiny]`; case 4 `pre_tail` ending before and `in_tail` starting at `retained_tail_start = Some(ts)` → `[pre_tail, in_tail]` (not merged). `unpack_pack_coalesced_ranges` over buffers sliced from a deterministic byte buffer returns input-order buffers equal to direct slices; empty-only input gives no spans; `5..4` → "inverted pack read range"; one fewer buffer → "read_ranges returned wrong coalesced span count".
- `pack_range_planners_skip_inline_cached_and_empty_sections`, on the `pass13a_inline_trigram_and_edge_table_slicing_zero_extra_reads` pack bytes (copy its builder), in this order:
  1. Reader A = `ChunkPackReader::open(SliceReader)` (fresh toc); `let toc = Arc::clone(a.toc_arc());` before any load. Reader B = `ChunkPackReader::open_with_toc(SliceReader of the same bytes, toc)` (no inline slices, shares A's caches).
  2. On B: `plan_trigram_range()? == Some(ps.trigram_off..ps.trigram_off + u64::from(ps.trigram_len))` and `plan_edge_table_range()? == Some(ps.edge_table_off..ps.edge_table_off + u64::from(ps.edge_table_len))`.
  3. `let ts = b.trigram_section_cached()?;` then `b.plan_posting_bucket_ranges(ts, &[bid])?.missing[0].range == posting_off + bucket_offsets[bid]..posting_off + bucket_offsets[bid + 1]` for a non-empty `bid` (with `posting_off = ps.trigram_off - u64::from(ps.posting_len)` and `bucket_offsets` from `ts.posting_meta`); same idea for one non-empty EB01 tail bucket from `ts.edge_posting.tail_meta` (present on this pack).
  4. Run `b.load_posting_buckets(&[bid])?` and `b.read_edge_table_flat()?`; now `plan_trigram_range()`, `plan_edge_table_range()` are `None` and `plan_posting_bucket_ranges(ts, &[bid])?.missing` is empty.
  5. Reader C = a third `ChunkPackReader::open` over `SimulatedS3Reader::from_bytes(.., SimulatedS3Config { cache_capacity_blocks: 0, ..SimulatedS3Config::default() })` (fresh toc, inline slices present): `plan_trigram_range()` / `plan_edge_table_range()` are `None` before any load (inline), and after its loaders `counters().gets` is still 1 (as `pass13a` asserts).
  6. A pack built with `enable_trigram_skip: false` (as `pass19` does): assert `postscript().trigram_len == 0`; `plan_trigram_range()? == None`; under `toc.trigram_init`, `install_trigram_section_locked(&guard, None)` returns a section with `edge_blooms`, `pack_bloom`, `posting_meta`, `edge_posting` all `None` and `unindexed_frames` empty (`TrigramSectionData` has no `PartialEq`).
- `pack_installers_reject_wrong_counts_and_short_buffers` (fixture: reader B of the previous test — the `pass13a` builder, `open_with_toc` on a fresh toc from a separate `open`, nothing loaded; the `pass13a` pack has boundary tracking, so EB01 is present; pick bucket ids whose ranges are non-empty from `ts.posting_meta` / `ts.edge_posting.tail_meta`; plans are consumed, so re-plan before each installer call): `install_posting_buckets` with one fewer buffer → "posting bucket fetch count mismatch", with a 1-byte-short buffer → "short read on pb02 posting bucket"; `install_edge_posting_buckets` likewise ("read_ranges returned wrong EB01 posting bucket count", "short read on EB01 posting bucket"); `install_trigram_section_locked(&guard, None)` on a non-inline, non-empty, uncached section → "pack trigram section not fetched"; `install_edge_table_locked(&guard, None)` likewise → "pack edge table not fetched".

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`refactor(format): split ctpk section loaders into range planners and installers`
