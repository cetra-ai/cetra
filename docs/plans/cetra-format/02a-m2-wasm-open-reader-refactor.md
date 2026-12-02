# Milestone 2a Plan — Read-Only `wasm32` Build, Open/Pack Sans-I/O Machines, & Reader/Pack Wave-Stepper Refactoring

## Summary

This plan implements **Milestone 2a** of the Cetra format (`cetra-format`) roadmap (`docs/plans/cetra-format/00-design.md` § 6) directly on top of the committed Milestone 1 (`cf/m1-cetra-format`, `0e46de0`) codebase. In 3 focused, sequential phases (`2a.1`–`2a.3`), it:
1. Introduces the read-only `wasm32-unknown-unknown` build (`write` feature gate, pure-Rust `ruzstd >= 0.9.1` trained-dictionary Zstd decoder with pre-init frame-header bounds checks and XXH64 content checksum verification strictly on `wasm32` + dev-dep parity testing, `FileReader` & OS thread gates, and `check-format-wasm` / expanded `check-format-msrv` under `-D warnings`),
2. Extracts pure-sync (`Send` on native) open & pack Sans-I/O state machines (`OpenMachine`, `PackOpenMachine`, `PackFetchMachine`, `PackSearchMachine`) plus `DirPackResolver` and deterministic `<uuid>.ctpk` path resolution, and
3. Refactors `CetraReader` and `ChunkPackReader` internals (zero behavioral change) into reusable `pub(crate)` range-planning helpers, `'static + Send` wave steppers (`Cr01PackPlanStepper`, `PackRowSearchStepper`, `Cr01ColEvalStepper`), `staged_exact_reads` mode, and `pub(crate)` module/type/helper visibility — verified directly by `rustc`, all existing tests, and `check-format-wasm` so Milestone 2b (`TakeRowsMachine`, `ScanMachine`, `AsyncCetraReader`/`object_store`, optional `arrow` API, and wire `v1` freeze) is planned directly against real compiled code.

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
  - Pure-sync (`Send` on native) `OpenMachine`, `PackOpenMachine`, `PackFetchMachine`, `PackSearchMachine`, `DirPackResolver`, `format_pack_uuid`, `PackLocation`, and `resolve_pack_location` are public, tested, and shared directly with `CetraFileMeta::read_from_with_tail` and `ChunkPackReader::open_with_tail_hint`.
  - `CetraReader` and `ChunkPackReader` are refactored (with zero behavioral change and zero `dead_code` under `-D warnings`) into pure-sync range-planning helpers, `'static + Send` wave steppers (`Cr01PackPlanStepper`, `PackRowSearchStepper`, `Cr01ColEvalStepper`), `staged_exact_reads` mode, and `pub(crate)` visibility ready for Milestone 2b.
- **What is out of scope (deferred to later milestones):**
  - `StagedRangeReader`, `StagedPackResolver`, `TakeRowsMachine`, `ScanMachine`, `drive_take_sync`/`drive_scan_sync`, runtime-agnostic `Send`/`!Send` `AsyncRangeReader`/`AsyncCetraReader`, optional `object_store`/`hf://` integration, optional `arrow` feature (`RecordBatch` bridge + `ArrowCetraWriter`/`ArrowCetraReader`/`AsyncArrowCetraReader`), and wire format `v1` freeze → **Milestone 2b** (planned directly against the real post-M2a compiled code).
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
Phase 2a.2 (Pure-Sync Open & Pack Machines: `OpenMachine`, `PackOpenMachine`, `PackFetchMachine`, `PackSearchMachine`, `DirPackResolver`)
   │
   ▼
Phase 2a.3 (Zero-Behavior-Change Reader & Pack Range-Planning Refactoring, `'static + Send` Wave Steppers, & `staged_exact_reads`)
```

All 3 phases run sequentially one at a time in the milestone worktree.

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

## Phase 2a.2 — Pure-Sync Open & Pack Machines (`OpenMachine`, `PackOpenMachine`, `PackFetchMachine`, `PackSearchMachine`) & `DirPackResolver`

**Goal:** Extract pure-sync (`Send` on native) Sans-I/O state machines for `.cetra` open, `.ctpk` open, `.ctpk` chunk fetching, and `.ctpk` 3-wave interior chunk search (sharing `OpenedPackToc` with `ChunkPackReader` so zero parsing/validation logic is duplicated), plus `DirPackResolver` and deterministic `<parent>/<uuid>.ctpk` path helpers.

### Edit
- `crates/format/src/lib.rs`
- `crates/format/src/io.rs`
- `crates/format/src/sans_io.rs` *(new)*
- `crates/format/src/reader/meta.rs`
- `crates/format/src/payload/pack.rs`
- `crates/format/src/payload/search.rs`

### Contracts

```rust
// crates/format/src/io.rs — Deterministic UUID formatting, pack path resolution, & DirPackResolver:

/// Formats a 128-bit pack ID as lowercase hyphenated UUID (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`).
pub fn format_pack_uuid(pack_id: [u8; 16]) -> String;

/// Resolved location of a `.ctpk` chunk pack referenced by `CetraFileMeta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackLocation {
    Embedded { offset: u64, len: u64 },
    RelativePath(String),
}

/// Resolves `pack_id` against `meta` (zero panics):
/// 1. First finds `pack_idx = meta.schema_meta.pack_ids.iter().position(|id| *id == pack_id).ok_or(FormatError::MissingPack { pack_id })?` (matching `reader/meta.rs:2301`).
/// 2. If `let Some((offset, len)) = meta.schema_meta.embedded_pack` (verifying `pack_idx == 0`) -> `Ok(PackLocation::Embedded { offset, len })`.
/// 3. Else if `(meta.postscript.flags & FLAG_HAS_PACK_PATHS) != 0` -> looks up `meta.schema_meta.pack_paths.get(pack_idx).ok_or(FormatError::Corrupt { reason: "pack_paths missing entry for pack_idx" })?`, validates via `validate_relative_pack_path`, returns `Ok(PackLocation::RelativePath(path.to_owned()))`.
/// 4. Else -> `Ok(PackLocation::RelativePath(format!("{}.ctpk", format_pack_uuid(pack_id))))`.
pub fn resolve_pack_location(meta: &CetraFileMeta, pack_id: [u8; 16]) -> Result<PackLocation, FormatError>;

/// Local-directory `PackResolver` resolving `<parent_dir>/<pack_path_or_uuid.ctpk>` via `FileReader`
/// with internal `Mutex<HashMap<[u8; 16], Arc<ChunkPackReader>>>` caching (0 probe/404 opens).
/// Manual privacy-safe `fmt::Debug` (logs `explicit_paths_len` and `cached_packs_len`, NEVER filesystem paths).
#[cfg(not(target_arch = "wasm32"))]
pub struct DirPackResolver { /* parent_dir: PathBuf, explicit_paths: HashMap<[u8; 16], String>, cache: Mutex<...> */ }
#[cfg(not(target_arch = "wasm32"))]
impl DirPackResolver {
    pub fn new(parent_dir: impl Into<std::path::PathBuf>) -> Self;
    /// Constructs a `DirPackResolver` bound to `cetra_path`'s parent directory (defaulting to `.` when
    /// `cetra_path.parent()` is `None` or empty `""` for bare filenames!) and any validated `meta.schema_meta.pack_paths`.
    pub fn for_cetra_file(cetra_path: impl AsRef<std::path::Path>, meta: &CetraFileMeta) -> Result<Self, FormatError>;
}
#[cfg(not(target_arch = "wasm32"))]
impl PackResolver for DirPackResolver {
    // Maps `io::ErrorKind::NotFound` on `FileReader::open` -> `FormatError::MissingPack { pack_id }` (per `PackResolver::resolve` contract!).
    // Verifies `pack.toc().postscript.pack_id == pack_id` (`FormatError::Corrupt` on mismatch).
    // Returns cached `PackToc` from `cached_toc`.
}
```

```rust
// crates/format/src/sans_io.rs — Pure-Sync Open & Pack State Machines (ALL `Send` on native!):
// Uniform misuse contract across EVERY machine (`OpenMachine`, `PackOpenMachine`, `PackFetchMachine`, `PackSearchMachine`):
// calling `feed` when not awaiting input, calling `poll`/`feed` after `Done`, or supplying mismatched buffer count
// or byte lengths ALWAYS returns `FormatError::Corrupt`!

/// Output of a completed [`OpenMachine`].
/// Manual privacy-safe `fmt::Debug` (logs `meta`, `tail_start`, and `tail.len()` ONLY — NEVER dumps `tail` bytes,
/// which contain the entire `.cetra` file including payload data on `<= 192 KiB` files!).
#[derive(Clone)]
pub struct OpenedCetraMeta {
    pub meta: CetraFileMeta,
    /// Start offset of the initial tail prefetch (`tail_start..file_len`).
    pub tail_start: u64,
    /// Raw bytes of the initial tail prefetch (retained by remote drivers when `tail_start < meta.hot_tail_start && tail.len() <= 1 MiB`).
    pub tail: Bytes,
}
impl fmt::Debug for OpenedCetraMeta { ... }

#[derive(Debug)]
pub enum OpenStep {
    /// Caller must fetch `range` from the `.cetra` file and call [`OpenMachine::feed`].
    NeedRange(Range<u64>),
    /// Hot Tail parsed and validated.
    Done(Box<OpenedCetraMeta>),
}

/// Pure-sync 1-to-2-step state machine for opening a `.cetra` file's Hot Tail.
/// Manual privacy-safe `fmt::Debug` (logs `file_len`, `tail_hint`, and state variant/lengths only — NEVER buffered `Bytes`!).
pub struct OpenMachine { /* file_len, tail_hint, state */ }
impl fmt::Debug for OpenMachine { ... }
impl OpenMachine {
    pub fn new(file_len: u64, tail_hint: Option<u32>) -> Result<Self, FormatError>;
    pub fn poll(&mut self) -> Result<OpenStep, FormatError>;
    pub fn feed(&mut self, bytes: Bytes) -> Result<(), FormatError>;
}

/// Output of a completed [`PackOpenMachine`].
/// Carries `file_len`, `data_end`, `retained_tail: Option<(u64, Bytes)>` (set ONLY when `retain_tail` holds so local packs pin 0 tail bytes!),
/// and inline trailer slices (populated for BOTH local and remote packs!).
#[derive(Clone)]
pub struct OpenedPackToc {
    pub toc: Arc<PackToc>,
    pub file_len: u64,
    pub data_end: u64,
    /// Present iff `is_remote && tail_start < data_end && tail.len() <= MAX_RETAINED_TAIL_BYTES` (consistent with `ChunkPackReader`!).
    pub retained_tail: Option<(u64, Bytes)>,
    pub(crate) inline_dict_framed: Option<Bytes>,
    pub(crate) inline_posting: Option<Bytes>,
    pub(crate) inline_trigram: Option<Bytes>,
    pub(crate) inline_edge_table: Option<Bytes>,
}
impl fmt::Debug for OpenedPackToc { ... } // privacy-safe: logs lengths & frame/chunk counts only

#[derive(Debug)]
pub enum PackOpenStep {
    NeedRange(Range<u64>),
    Done(OpenedPackToc),
}

/// Pure-sync 1-to-2-step state machine for opening a `.ctpk` chunk pack's TOC.
/// Manual privacy-safe `fmt::Debug` (logs `file_len`, `is_remote`, `tail_hint`, and state variant/lengths only — NEVER buffered `Bytes`!).
pub struct PackOpenMachine { /* file_len, is_remote, tail_hint, state */ }
impl fmt::Debug for PackOpenMachine { ... }
impl PackOpenMachine {
    pub fn new(file_len: u64, is_remote: bool, tail_hint: Option<u32>) -> Result<Self, FormatError>;
    pub fn poll(&mut self) -> Result<PackOpenStep, FormatError>;
    pub fn feed(&mut self, bytes: Bytes) -> Result<(), FormatError>;
}

/// Pure-sync 1-wave state machine fetching required `.ctpk` frames (+ optional Zstd dictionary)
/// and decompressing requested `chunk_ids` using `PackFrameDecompressor` (native C zstd or wasm32 ruzstd).
/// Manual privacy-safe `fmt::Debug` on `PackFetchStep` (logs range count / chunk count & total bytes ONLY — NEVER payload `Bytes`!).
pub enum PackFetchStep {
    NeedRanges(Vec<Range<u64>>),
    Done(HashMap<u32, Bytes>),
}
impl fmt::Debug for PackFetchStep { ... }
pub struct PackFetchMachine { ... }
impl fmt::Debug for PackFetchMachine { ... } // logs state/counts/lengths only, NEVER payload `Bytes`!
impl PackFetchMachine {
    pub fn new(
        opened: &OpenedPackToc,
        cached_dict: Option<Arc<PackDecoderDict>>,
        is_remote: bool,
        chunk_ids: Vec<u32>,
    ) -> Result<Self, FormatError>;
    pub fn poll(&mut self) -> Result<PackFetchStep, FormatError>;
    pub fn feed(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError>;
    /// Returns newly decoded `Arc<PackDecoderDict>` (if fetched) so callers can cache it across scans.
    pub fn decoded_dict(&self) -> Option<Arc<PackDecoderDict>>;
}

/// Pure-sync 3-wave interior single-chunk substring search state machine over a standalone `.ctpk` pack
/// (`TS03` -> `PB02` -> frames+dict via `NeedleMatcher`, matching `search_pack_chunks` at `payload/search.rs:1802`).
/// Row-level multi-chunk boundary search (`EB01`/`EdgeTable`/`match_long_needle_chunk_iter`) runs in `ScanMachine` (Milestone 2b).
#[derive(Debug)]
pub enum PackSearchStep {
    NeedRanges(Vec<Range<u64>>),
    Done(PackSearchOutput),
}
pub struct PackSearchOutput {
    pub matching_chunks: Vec<u32>,
    pub retained_chunks: HashMap<u32, Bytes>,
    pub decoded_dict: Option<Arc<PackDecoderDict>>,
}
impl fmt::Debug for PackSearchOutput { ... } // logs counts only, NEVER retained chunk bytes!
pub struct PackSearchMachine { ... }
impl fmt::Debug for PackSearchMachine { ... } // logs state/counts only, NEVER needle bytes!
impl PackSearchMachine {
    pub fn new(
        opened: &OpenedPackToc,
        cached_dict: Option<Arc<PackDecoderDict>>,
        is_remote: bool,
        needle: Vec<u8>,
        case_insensitive: bool,
        candidate_chunk_filter: Option<Vec<u32>>,
        retain_matching_chunks: bool,
    ) -> Result<Self, FormatError>;
    pub fn poll(&mut self) -> Result<PackSearchStep, FormatError>;
    pub fn feed(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError>;
}
```

### Steps
1. Add `format_pack_uuid`, `PackLocation`, `resolve_pack_location`, and `DirPackResolver` (`#[cfg(not(target_arch = "wasm32"))]`) to `crates/format/src/io.rs` and re-export them from `crates/format/src/lib.rs` (gating `DirPackResolver` behind `#[cfg(not(target_arch = "wasm32"))]`).
2. Extract `OpenMachine` in `crates/format/src/sans_io.rs` sharing the exact Hot Tail decode/validation helper from `reader/meta.rs:436–1028`. Refactor `CetraFileMeta::read_from_with_tail` (`reader/meta.rs:410`) into a thin sync loop over `OpenMachine` (0 duplicated parsing code, identical errors, identical 1-GET / 2-GET behavior).
3. Extract `PackOpenMachine` in `crates/format/src/sans_io.rs` sharing the exact TOC + inline trailer slicing helper from `payload/pack.rs:2514–2830`. Store `retained_tail: Option<(u64, Bytes)>` on `ChunkPackReader` (consistent with `OpenedPackToc`, updating `open_with_toc` at `payload/pack.rs:2870` to `retained_tail: None`, and internal `self.retained_tail_start` references in `payload/pack.rs:2986` and unit tests at `lines 7918, 8029, 8174, 8181, 8190, 8201, 8863` to `self.retained_tail.as_ref().map(|(s, _)| *s)`), refactor `read_toc_and_tail` / `ChunkPackReader::open_with_tail_hint` (`payload/pack.rs:2477–2842`) into a thin sync loop over `PackOpenMachine` delegating to `pub(crate) fn from_opened_with_reader(reader: Arc<dyn RangeReader>, opened: OpenedPackToc) -> Result<Self, FormatError>` (validating `reader.file_len() == opened.file_len` → `Corrupt` on mismatch, called directly by `open_with_tail_hint` → 0 `dead_code`!).
4. Implement `PackFetchMachine` in `crates/format/src/sans_io.rs`:
   - Reuse the exact range planning/coalescing logic from `payload/pack.rs:3321–3450` (`prepare_frame_chunk_groups` + `prepare_and_fetch_frames` / `read_ranges_remote_coalesced`, respecting `opened.retained_tail`, `opened.inline_dict_framed`, `opened.data_end`, and `cached_dict`), subtracting ranges already covered by `opened.retained_tail`.
   - On `feed`, validate `bufs.len() == pending_ranges.len()` and exact byte lengths, stage/decode frames + dict via `PackFrameDecompressor`, populate `opened.toc.dict_cache`, and emit `PackFetchStep::Done(chunks)`.
5. Implement `PackSearchMachine` (3-wave interior single-chunk search matching `search_pack_chunks` at `payload/search.rs:1802–1837` and `filter_candidates_by_trigram` at `payload/search.rs:7205–7270`):
   - **Validation & empty needle:** Reject any `cid >= opened.toc.chunks.len()` in `candidate_chunk_filter` with `FormatError::Corrupt` (matching `search.rs:7250`). When `needle.is_empty()`: if `retain_matching_chunks == false`, return `PackSearchStep::Done` in 0 waves (matching `search.rs:1815–1817`); if `retain_matching_chunks == true`, proceed directly to Wave 3 over all (or filtered) chunks to populate `retained_chunks`.
   - **Wave 1 (`NeedTrigram`):** Extract needle probes via `extract_needle_trigram_probes` FIRST — if probes are empty (`< 3 B` or non-ASCII needle, matching `search.rs:7218–7221`), skip Waves 1–2 directly to Wave 3 (0 wasted `TS03` GETs!). Otherwise, if `TS03` exists and is neither cached in `opened.toc.trigram_cache` nor present in `opened.inline_trigram`, yield `NeedRanges([trigram_range])` and decode `TS03`.
   - **Wave 2 (`NeedPosting`):** If `PB02` posting buckets are needed and neither cached in `opened.toc.posting_buckets` nor present in `opened.inline_posting`, compute coalesced bucket ranges subtracting any individual buckets covered by `opened.retained_tail` (serving covered buckets directly from `opened.retained_tail` with 0 GETs!) and yield `NeedRanges(bucket_ranges)`; intersect posting lists (and `candidate_chunk_filter` if given) to produce candidate chunks.
   - **Wave 3 (`NeedFrames`):** For candidate chunks (or all chunks if needle `< 3` bytes or no `TS03`), compute coalesced `(frames + dict)` ranges via `prepare_frame_chunk_groups`, yield `NeedRanges(ranges)`, verify chunks via `NeedleMatcher`, and emit `PackSearchStep::Done(PackSearchOutput { matching_chunks, retained_chunks, decoded_dict })`.
6. Declare `pub mod sans_io;` and re-export `OpenedCetraMeta`, `OpenStep`, `OpenMachine`, `OpenedPackToc`, `PackOpenStep`, `PackOpenMachine`, `PackFetchStep`, `PackFetchMachine`, `PackSearchStep`, `PackSearchOutput`, and `PackSearchMachine` from `crates/format/src/lib.rs`, plus a compile-time `#[cfg(all(test, not(target_arch = "wasm32")))]` assertion verifying all of them are `Send`.

### Tests
- `sans_io::tests::open_machine_1_get_and_2_get_fallback_match_cetra_reader`: verifies `OpenMachine` on both small (`<= 192 KiB` Hot Tail, 1 step) and artificially small `tail_hint` (2 steps), producing identical `CetraFileMeta`, rejecting truncated/corrupt/oversized inputs, and rejecting out-of-order `feed`/`poll` with `Corrupt`.
- `sans_io::tests::pack_open_and_fetch_machine_match_chunk_pack_reader_with_trained_dict`: verifies `PackOpenMachine` + `PackFetchMachine` on both local (0 retained tail bytes!) and remote (`is_remote = true`) `L1Compact` `frame16` packs with trained Zstd dictionary, asserting exact GET count and byte-exact chunk recovery.
- `sans_io::tests::pack_search_machine_matches_search_pack_chunks`: verifies `PackSearchMachine` against `search_pack_chunks` for `< 3 B`, `3..16 B`, case-insensitive `ILIKE`, candidate-filtered, and 0-hit needles (with and without `inline_trigram`/`inline_posting`, on both local and remote packs), asserting exact match sets and wave count `<= 3`.
- `io::tests::dir_pack_resolver_resolves_uuids_explicit_paths_and_missing_packs`: verifies `DirPackResolver::for_cetra_file` (bare filename + nested dir + `<uuid>.ctpk` + `FLAG_HAS_PACK_PATHS` + `NotFound -> MissingPack` + mismatched `pack_id` -> `Corrupt`).

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`feat(format): add pure-sync OpenMachine, PackOpenMachine, PackFetchMachine, PackSearchMachine, and DirPackResolver`

---

## Phase 2a.3 — Zero-Behavior-Change Reader & Pack Range-Planning Refactoring, Wave Steppers, & `staged_exact_reads`

**Goal:** Refactor existing I/O-performing helpers across `reader/` and `payload/` into reusable `pub(crate)` range-planning pairs and `'static + Send` wave steppers invoked directly by the existing sync `CetraReader` / `ChunkPackReader` paths (zero behavioral change, zero `dead_code` / `private_interfaces` warnings under `-D warnings`), widen the existing internal reader/payload modules, types, fields, and helpers needed by Milestone 2b to `pub(crate)`, and add `staged_exact_reads: bool` support on `CetraReader`.

### Edit
- `crates/format/src/payload/pack.rs`
- `crates/format/src/payload/search.rs`
- `crates/format/src/reader/{meta.rs, mod.rs, plan.rs, eval.rs, materialize.rs, payload.rs, top_k.rs, tests.rs}`

### Contracts

```rust
// crates/format/src/reader/plan.rs — factored out of `fetch_coalesced_blocks` (plan.rs:1268),
// which delegates directly to `plan_coalesced_blocks` -> `reader.read_ranges` -> `unpack_coalesced_blocks`:
pub(crate) fn plan_coalesced_blocks(
    raw_ranges: &[(u64, u64)],
    is_remote: bool,
    retained_tail_start: Option<u64>,
) -> Result<(Vec<Range<u64>>, Vec<Vec<(u64, u64)>>), FormatError>;

pub(crate) fn unpack_coalesced_blocks(
    coalesced: &[Range<u64>],
    groups: &[Vec<(u64, u64)>],
    fetched: Vec<Bytes>,
) -> Result<HashMap<(u64, u64), Bytes>, FormatError>;

/// Exact-range variant used when `staged_exact_reads == true` (sorts/dedups `raw_ranges`, validates
/// `s <= e`, reads exact `s..e` ranges via `reader.read_ranges` with 0 gap-coalescing, validates lengths).
pub(crate) fn fetch_exact_blocks(
    reader: &dyn RangeReader,
    raw_ranges: &[(u64, u64)],
) -> Result<HashMap<(u64, u64), Bytes>, FormatError>;
```

```rust
// crates/format/src/reader/mod.rs — `CetraReader` private `staged_exact_reads: bool` field
// (`false` in all public `open*` methods; `open` and `open_with_shared_meta` delegate directly here -> 0 dead_code!):
impl CetraReader {
    pub(crate) fn open_with_shared_meta_staged(
        reader: Arc<dyn RangeReader>,
        meta: Arc<CetraFileMeta>,
        packs: Option<Arc<dyn PackResolver>>,
        retained_tail_start: Option<u64>,
        staged_exact_reads: bool,
    ) -> Result<Self, FormatError>;
}
```

```rust
// crates/format/src/reader/meta.rs — factored out of `ChunkRowIndexCache::lookup_rows_in_rg` (meta.rs:93)
// and `CetraFileMeta::chunk_row_index` (meta.rs:1118–1234):
impl CetraFileMeta {
    /// Returns `Some(header_range)` iff `cidx` has a non-inline, uncached `CR01` section whose header must be fetched;
    /// `None` if already cached or inline (`meta.inline_lazy` `ChunkRowIndex`/`ChunkRowHeader`).
    pub(crate) fn plan_chunk_row_index_header_range(&self, cidx: usize) -> Result<Option<Range<u64>>, FormatError>;
    /// Parses and caches a fetched `CR01` header slice into `self.chunk_row_indexes` (used by `chunk_row_index` & `Cr01ColEvalStepper` Wave 2).
    pub(crate) fn install_chunk_row_index_header(&self, cidx: usize, header_bytes: &[u8]) -> Result<Arc<ChunkRowIndexCache>, FormatError>;
}
impl ChunkRowIndexCache {
    /// Returns `(bucket_id, (abs_start, abs_end))` for every uncached non-empty `CR01` bucket touched
    /// by `(pack_idx, cids)`. Returns an empty `Vec` when `self.inline_section.is_some()` or all buckets are cached.
    pub(crate) fn plan_missing_bucket_ranges(
        &self,
        pack_idx: u16,
        cids: &[u32],
    ) -> Result<Vec<(usize, (u64, u64))>, FormatError>;

    /// Decodes and installs pre-fetched `(bucket_id, bytes)` slices into `self.buckets` (used by `lookup_rows_in_rg` & `Cr01ColEvalStepper` Wave 3).
    pub(crate) fn install_fetched_buckets(&self, fetched: &[(usize, Bytes)]) -> Result<(), FormatError>;

    /// Existing `lookup_rows_in_rg` gains `coalesce: bool` (existing callers pass `!self.staged_exact_reads`),
    /// delegating to `plan_missing_bucket_ranges` + `fetch_coalesced_blocks` (when `coalesce`) or `fetch_exact_blocks`
    /// + `install_fetched_buckets`. Also called by `Cr01ColEvalStepper` after Wave 3 installs buckets (0 I/O when cached,
    /// guaranteeing `lookup_rows_in_rg` always has a non-test caller!).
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
// crates/format/src/reader/payload.rs — factored out of `L0PayloadDir::read_chunks_from_reader` (payload.rs:4898):
impl L0PayloadDir {
    /// Plans missing `L0P2` frame reads via `plan_l0_chunk_reads` (`payload.rs:4649`) minus `caches.l0_frames`,
    /// returning `(unique_cids, cached_frames, missing_frame_ranges: Vec<(fid, abs_start, abs_end, raw_len)>)`.
    /// Called directly by `read_chunks_from_reader` (0 dead_code!) and by `TakeRowsMachine` (Milestone 2b).
    pub(crate) fn plan_missing_frame_ranges(
        &self,
        caches: &Mutex<ReaderCaches>,
        rg_idx: usize,
        l0_offset: u64,
        cids: &[u32],
    ) -> Result<(BTreeSet<u32>, HashMap<u32, Bytes>, Vec<(u32, u64, u64, u32)>), FormatError>;

    /// Existing `read_chunks_from_reader` (and `L0PayloadSource::read_chunks_vec` at `payload.rs:5092`)
    /// gain `coalesce: bool` (existing callers pass `!self.staged_exact_reads`), delegating to
    /// `plan_missing_frame_ranges` + `fetch_coalesced_blocks` (when `coalesce`) or `fetch_exact_blocks`.
    pub(crate) fn read_chunks_from_reader(
        &self,
        reader: &dyn RangeReader,
        caches: &Mutex<ReaderCaches>,
        rg_idx: usize,
        l0_offset: u64,
        retained_tail_start: Option<u64>,
        cids: &[u32],
        coalesce: bool,
    ) -> Result<Vec<(u32, Bytes)>, FormatError>;
}
```

```rust
// crates/format/src/payload/pack.rs — ChunkPackReader helpers for wave steppers & Milestone 2b:
impl ChunkPackReader {
    pub(crate) fn is_remote(&self) -> bool;
    pub(crate) fn retained_tail_start(&self) -> Option<u64>;
    pub(crate) fn read_raw_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError>;
}

// crates/format/src/payload/search.rs & reader/eval.rs — Owned `'static + Send` Pure-Sync Wave Steppers
// (EVERY stepper is `'static + Send` with explicit `coalesce_remote: bool` and `retained_tail_start: Option<u64>`,
// and its existing sync function genuinely reads the `ranges` payload via `pack.read_raw_ranges` / `reader.read_ranges`
// and calls `feed*` -> ZERO duplication, ZERO double frame decompression, ZERO `dead_code` under `-D warnings`!):

/// Next pack byte-range wave needed by a pure-sync pack search stepper.
pub(crate) enum PackSearchWave {
    /// Fetch these pack-relative byte ranges (already coalesced via `plan_pack_coalesced_ranges` using
    /// explicit `coalesce_remote` + `retained_tail_start`) and pass the resulting `Vec<Bytes>` to `feed(...)`.
    NeedRanges(Vec<Range<u64>>),
    /// Finished (no more pack I/O needed; call `into_result()` / `into_bitmaps()`).
    Done,
}

/// Multi-step `'static + Send` wave driver factored directly out of `prepare_cr01_pack_plan` (`payload/search.rs:6661–6825`):
///   0. `TS03` range (`plan_trigram_range`) when `trigram_len > 0` and not cached (required for 3–4 B needles on edge-table packs!)
///   1. `PB02` + `EB01` bucket ranges (`select_probe_subset`, `load_and_intersect_probes`, `build_boundary_probe_splits`),
///      PLUS fallback main `PB02` buckets (`build_boundary_pair_filter_from_main_pb02`) whenever `ts.edge_posting.is_none()`,
///      `needle.len() < 6`, or `lookup_edge_posting_boundary` returns `EdgePostingBoundary::Fallback` (`search.rs:5810, 5867`)
///   2. Optional `FlatEdgeTable` range whenever `resolve_cr01_boundary_plan` (`search.rs:6562–6637`),
///      `lookup_edge_posting_boundary` (`search.rs:5826–5830`), or `tiny_middle_sound_for_window` needs it and `!pack.edge_table_is_cached()`
///   3. `surviving_cids` / `w_surviving_cids` frames+dict ranges (`prepare_frame_chunk_groups` + `plan_pack_coalesced_ranges`)
/// `prepare_cr01_pack_plan` runs this stepper synchronously (`NeedRanges(r)` -> `pack.read_raw_ranges(&r)?` -> `feed(bufs)?`,
/// passing `coalesce_remote = pack.is_remote()`, `retained_tail_start = pack.retained_tail_start()`).
pub(crate) struct Cr01PackPlanStepper { ... }
impl Cr01PackPlanStepper {
    pub(crate) fn new(
        needle: Vec<u8>,
        case_insensitive: bool,
        read_threads: usize,
        coalesce_remote: bool,
        retained_tail_start: Option<u64>,
    ) -> Self;
    pub(crate) fn step(
        &mut self,
        pack: &ChunkPackReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<PackSearchWave, FormatError>;
    pub(crate) fn feed(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError>;
    pub(crate) fn into_result(self) -> Option<Cr01PackPlan>;
}

/// 4-step `'static + Send` multi-MB wave driver factored directly out of `search_pack_rows_flat_multi_chunk_rows_with_threads`
/// (`payload/search.rs:2324–2919`), merging `needed_bits`, `SameFrameSiblings::build_multi_flat`, Step-B `merged_pairs`,
/// and unified long-needle frames across ALL surviving MBs in an RG into ONE pack read wave (single-MB callers pass 1-element `Vec`s!),
/// while preserving the local-only `prefilter_long_multi_rows_with_short_window` branch when `pack.supports_parallel_local_reads()`
/// is `true` (`search.rs:2825–2839, 4826–4982`):
///   1. `TS03` range (if not cached)
///   2. `PB02` + `EB01` / disjoint window bucket ranges (`filter_needed_bits_by_trigram`, `build_boundary_pair_filter`,
///      `prepare_long_needle_posting_pruning`)
///   3. Surviving frames+dict ranges (`prepare_frame_chunk_groups` + `plan_pack_coalesced_ranges`) for Step A / unified long wave
///   4. Optional Step-B `FlatEdgeTable` range (only when short-needle Step A leaves `!merged_pairs.is_empty()` and `!pack.edge_table_is_cached()`)
/// `search_pack_rows_flat_multi_chunk_rows_with_threads` drives this stepper synchronously (`NeedRanges(r)` ->
/// `pack.read_raw_ranges(&r)?` -> `feed(bufs)?`).
pub(crate) struct PackRowSearchStepper { ... }
impl PackRowSearchStepper {
    pub(crate) fn new(
        mb_refs: Vec<Arc<FlatPayloadRefs>>,
        mb_chunk_rows: Vec<Arc<Vec<usize>>>,
        pack_idx: u16,
        needle: Vec<u8>,
        case_insensitive: bool,
        read_threads: usize,
        coalesce_remote: bool,
        retained_tail_start: Option<u64>,
    ) -> Self;
    pub(crate) fn step(
        &mut self,
        pack: &ChunkPackReader,
        retain: Option<([u8; 16], &RetainedPackChunks)>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<PackSearchWave, FormatError>;
    pub(crate) fn feed(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError>;
    pub(crate) fn into_bitmaps(self) -> Vec<Bitmap>;
}

/// 2-target wave enum returned by [`Cr01ColEvalStepper::step`].
/// Both variants are genuinely read by `eval_cr01_col_in_rg` (`.cetra` -> `self.reader.read_ranges`, `.ctpk` -> `pack.read_raw_ranges`)!
pub(crate) enum Cr01ColEvalWave {
    NeedCetraRanges(Vec<Range<u64>>),
    NeedPackRanges(Vec<Range<u64>>),
    Done,
}

/// Pure range planner & pre-fetched evaluation helpers factored directly out of `eval_inline_fast_path_blocks`
/// (`reader/eval.rs:1958–1979, 2023–2108`):
/// - `plan_inline_fast_path_block_ranges` applies `caches.narrow_trigrams` bloom pruning FIRST, skips full blocks already
///   in `read_block`, and returns `(surviving_tasks, missing_full_ranges: Vec<(u64, u64)>, missing_split_prefix_ranges: Vec<(u64, u64)>)`.
/// - `eval_inline_fast_path_blocks_with_partials` accepts pre-fetched `partial_map: HashMap<(u64, u64), Bytes>` (for `SplitInline`
///   prefix reads, preventing any second read of `partial_ranges`!) plus updated `read_block` (with full blocks merged in!).
///   Called directly by BOTH `eval_inline_fast_path_blocks` AND `Cr01ColEvalStepper` Wave 1 (0 `dead_code`, 0 double reads!).
impl CetraReader {
    pub(crate) fn plan_inline_fast_path_block_ranges(
        &self,
        rg_idx: usize,
        needle: &[u8],
        case_insensitive: bool,
        read_block: &BlockCacheReader,
        tasks: Vec<(usize, usize, usize, usize, BlockEntry, Bitmap)>,
    ) -> Result<
        (
            Vec<(usize, usize, usize, usize, BlockEntry, Bitmap)>,
            Vec<(u64, u64)>,
            Vec<(u64, u64)>,
        ),
        FormatError,
    >;

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_inline_fast_path_blocks_with_partials(
        &self,
        rg_idx: usize,
        needle: &[u8],
        case_insensitive: bool,
        pack_chunk_counts: &[usize],
        pack_has_edges: &[bool],
        read_block: &BlockCacheReader,
        partial_map: HashMap<(u64, u64), Bytes>,
        threads: usize,
        surviving_tasks: Vec<(usize, usize, usize, usize, BlockEntry, Bitmap)>,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<(Vec<(usize, Bitmap)>, BlockCacheReader), FormatError>;
}

/// 5-step `'static + Send` wave driver factored directly out of `eval_cr01_col_in_rg` (`reader/eval.rs:1497–1940`):
///   1. Pruned `InlineFastPath` `.cetra` ranges (`plan_inline_fast_path_block_ranges` -> `NeedCetraRanges`; merges full blocks
///      into `*read_block`, passes `SplitInline` `partial_map` into `eval_inline_fast_path_blocks_with_partials` -> 0 double reads!)
///   2. Non-inline `CR01` header `.cetra` range (`meta.plan_chunk_row_index_header_range` -> `NeedCetraRanges` -> `meta.install_chunk_row_index_header`)
///   3. Missing `CR01` bucket `.cetra` ranges (`cr01.plan_missing_bucket_ranges` over `matched_cids ∪ cand_cids` -> `NeedCetraRanges` ->
///      `cr01.install_fetched_buckets`, then calls `cr01.lookup_rows_in_rg(reader.reader.as_ref(), self.pack_idx, ..., !reader.staged_exact_reads)`
///      which hits 100% cache with 0 I/O and keeps `lookup_rows_in_rg` live!)
///   4. Candidate `PayloadRefs` + `ancestor_headers` `.cetra` ranges (`eval.rs:1653` -> `NeedCetraRanges`; merges into `*read_block`
///      preserving ALL existing `primary` entries so Wave 4 never drops blocks installed by Wave 1!)
///   5. Post-`decode_cand_blocks` pack verification range (`FlatEdgeTable` at `eval.rs:1833` OR `unique_cids` frames+dict at `eval.rs:1897` -> `NeedPackRanges`)
/// Explicit `exact_cetra_reads: bool`: when `true` (passed by `eval_cr01_col_in_rg` via `self.staged_exact_reads`), `.cetra` waves emit
/// exact sorted/deduped `s..e` ranges without gap-coalescing (respecting `GapCheckingRangeReader`); when `false` (sync non-staged or
/// M2b `ScanMachine`), `.cetra` waves coalesce via `plan_coalesced_blocks(..., coalesce_remote, cetra_retained_tail_start)`.
/// Tuple contract: `surviving_mbs` carries `(pos, mb_idx, remaining_mask)`; `into_hits(self)` returns `Vec<(pos, matched_mask)>`.
/// `eval_cr01_col_in_rg` (which takes immutable `read_block: &BlockCacheReader` at `eval.rs:1508`) clones it into a local
/// `let mut read_block = read_block.clone();` passed into `step(...)`, and takes `cr01_plan: Arc<Cr01PackPlan>` (updating `eval.rs:727, 1502`).
pub(crate) struct Cr01ColEvalStepper { ... }
impl Cr01ColEvalStepper {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        rg_idx: usize,
        cidx: usize,
        pack_idx: u16,
        needle: Vec<u8>,
        case_insensitive: bool,
        cr01_plan: Arc<Cr01PackPlan>,
        surviving_mbs: Vec<(usize, usize, Bitmap)>, // (pos, mb_idx, remaining_mask)
        read_threads: usize,
        coalesce_remote: bool,
        exact_cetra_reads: bool,
        cetra_retained_tail_start: Option<u64>,
        pack_retained_tail_start: Option<u64>,
    ) -> Self;
    pub(crate) fn step(
        &mut self,
        reader: &CetraReader,
        pack: &ChunkPackReader,
        read_block: &mut BlockCacheReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Cr01ColEvalWave, FormatError>;
    pub(crate) fn feed_cetra(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError>;
    pub(crate) fn feed_pack(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError>;
    pub(crate) fn into_hits(self) -> Vec<(usize, Bitmap)>; // (pos, matched_mask)
}

// crates/format/src/reader/top_k.rs — Exact contracts factored out of `scan_top_k_with_limits_and_keys` (`top_k.rs:1285`):
pub(crate) struct TopKOrderedRg {
    pub(crate) rg_idx: usize,
    pub(crate) surviving_mbs: Vec<usize>,
    pub(crate) best_bound: Option<TopKKey>,
    pub(crate) worst_bound: Option<TopKKey>,
}
pub(crate) struct SharedTopKP1Plan {
    pub(crate) in_shared_p1: Vec<bool>,
    pub(crate) ranges: Vec<(u64, u64)>,
    pub(crate) dict_cols: Vec<usize>,
}
impl CetraReader {
    /// Factored from `top_k.rs:1317–1424` (called directly by `scan_top_k_with_limits_and_keys`).
    /// Gates `allow_pre_wave1_pack_open` with `!self.staged_exact_reads` (matching `prune_rg_mini_blocks`) so
    /// staged readers never trigger un-stepped pack I/O, and checks `cancel` per RG (`top_k.rs:1332`)!
    pub(crate) fn plan_top_k_candidate_rgs(
        &self,
        rg_order: &[usize],
        order_col: usize,
        order_ty: &PhysicalType,
        spec: TopKSpec,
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

    /// Factored from `top_k.rs:1465–1552` (called directly by `scan_top_k_with_limits_and_keys`).
    pub(crate) fn plan_shared_top_k_p1_wave(
        &self,
        candidates: &[TopKOrderedRg],
        prebuilt_plans: &[Arc<RgIoPlan>],
        spec: TopKSpec,
        has_payload_sub: bool,
        is_remote: bool,
    ) -> Result<Option<SharedTopKP1Plan>, FormatError>;
}
/// Factored from `top_k.rs:1775–1870` (called directly by `scan_top_k_with_limits_and_keys`).
pub(crate) fn concat_and_reorder_top_k_batches(
    proj_schema: &Arc<FormatSchema>,
    proj_indices: &[usize],
    ordered_rows: &[u64],
    sorted_rows: &[u64],
    taken: Vec<DecodedBatch>,
    res: Option<&mut (dyn MemoryBudget + '_)>,
    res_before: Option<usize>,
) -> Result<Vec<DecodedBatch>, FormatError>;
```

### Steps
1. **`reader/plan.rs` & `reader/mod.rs`:**
   - Factor `plan_coalesced_blocks` + `unpack_coalesced_blocks` out of `fetch_coalesced_blocks` (`reader/plan.rs:1268`), add `fetch_exact_blocks`, and have `fetch_coalesced_blocks` delegate to `plan_coalesced_blocks` → `reader.read_ranges` → `unpack_coalesced_blocks`.
   - Add private `staged_exact_reads: bool` to `CetraReader`, add `open_with_shared_meta_staged`, and have BOTH `open` (`reader/mod.rs:512`, passing `retain_tail.then_some(tail_start), false`) and `open_with_shared_meta` (`reader/mod.rs:540`, passing `None, false`) delegate directly to it (keeping `open_with_meta` delegating through `open_with_shared_meta` at `staged_exact_reads = false`).
   - Gate `allow_open_uncached_packs` in `prune_rg_mini_blocks` (`reader/plan.rs:663`) with `!self.staged_exact_reads && !self.reader.is_remote() && ...`, AND add `&& !self.staged_exact_reads` to `should_prefetch_packs` (`reader/mod.rs:658`), so neither pruning nor prefetch spawns hidden pack opens when `staged_exact_reads == true`!
2. **Wire `staged_exact_reads` into all 4 internal coalescing sites (preventing internal re-coalescing across unstaged gaps):**
   - `fetch_blocks_and_lazy` (`reader/meta.rs:2200, 2226`): use `fetch_exact_blocks` when `self.staged_exact_reads` is `true`, else `fetch_coalesced_blocks`.
   - `load_blocks_on_demand` (`reader/eval.rs:1425, 1471`): use `fetch_exact_blocks` when `self.staged_exact_reads` is `true`, else `fetch_coalesced_blocks`.
   - `CetraFileMeta::chunk_row_index` (`reader/meta.rs:1118–1234`) & `ChunkRowIndexCache::lookup_rows_in_rg` (`reader/meta.rs:93, 179`): extract `plan_chunk_row_index_header_range` / `install_chunk_row_index_header` and `plan_missing_bucket_ranges` / `install_fetched_buckets`, add `coalesce: bool` to `lookup_rows_in_rg`, and update all call sites (`Cr01ColEvalStepper` calls `lookup_rows_in_rg(..., !reader.staged_exact_reads)` after Wave 3 installs buckets; test at `reader/eval.rs:7186` passes `true`).
   - `L0PayloadDir::read_chunks_from_reader` (`reader/payload.rs:4898, 4952`) & `L0PayloadSource::read_chunks_vec` (`reader/payload.rs:5092`): extract `plan_missing_frame_ranges`, add `coalesce: bool`, and update call sites (`reader/payload.rs:3199` and `reader/mod.rs:2175` pass `!self.staged_exact_reads`).
3. **`payload/pack.rs`, `payload/search.rs`, & `reader/eval.rs` pure range-planning & `'static + Send` wave-stepper extraction (all driven directly by existing sync functions → 0 `dead_code`, 0 `private_interfaces`!):**
   - In `payload/pack.rs`: add `pub(crate) fn is_remote(&self) -> bool { self.reader.is_remote() }`, `pub(crate) fn retained_tail_start(&self) -> Option<u64> { self.retained_tail.as_ref().map(|(s, _)| *s) }`, and `pub(crate) fn read_raw_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> { self.reader.read_ranges(ranges) }` on `ChunkPackReader` (called by `prepare_cr01_pack_plan`, `search_pack_rows_flat_multi_chunk_rows_with_threads`, and `eval_cr01_col_in_rg`!), factor `pub(crate) fn plan_pack_coalesced_ranges` out of `read_ranges_remote_coalesced` (`payload/pack.rs:2962`) and delegate `read_ranges_remote_coalesced` to it, and widen BOTH `type PreparedFrameGroups` (`payload/pack.rs:2737`) AND `prepare_frame_chunk_groups` (`payload/pack.rs:3321`) to `pub(crate)`.
   - Factor `pub(crate)` `plan_trigram_range`, `plan_posting_bucket_ranges`, `plan_edge_posting_bucket_ranges`, and `plan_edge_table_range` out of the existing `ChunkPackReader` / `payload/search.rs` read methods and delegate the existing sync methods to them.
   - Widen `postscript_can_short_circuit_needle` (`search.rs:4985`) to `pub(crate)`.
   - Implement `pub(crate) Cr01PackPlanStepper` (including Wave 0 `TS03`, fallback main `PB02` buckets, and `FlatEdgeTable` waves) and `pub(crate) PackRowSearchStepper` (multi-MB `Vec<Arc<FlatPayloadRefs>>` / `Vec<Arc<Vec<usize>>>` → `into_bitmaps() -> Vec<Bitmap>`, preserving local-only `prefilter_long_multi_rows_with_short_window`) with exact contracts above, driven directly by `prepare_cr01_pack_plan` and `search_pack_rows_flat_multi_chunk_rows_with_threads` (sync loops call `pack.read_raw_ranges(&ranges)?` and `stepper.feed(bufs)?`; internal types `SameFrameSiblings`/`DisjointPostingProbe`/`UnifiedLongNeedleWave` stay private with 0 `E0446`!).
   - Implement `pub(crate) plan_inline_fast_path_block_ranges` and `pub(crate) eval_inline_fast_path_blocks_with_partials` (called directly by BOTH `eval_inline_fast_path_blocks` AND `Cr01ColEvalStepper` Wave 1, passing pre-fetched `SplitInline` `partial_map` with 0 double reads!), and implement `pub(crate) Cr01ColEvalStepper` + `Cr01ColEvalWave` (taking `Arc<Cr01PackPlan>` + explicit `exact_cetra_reads: bool`, updating `eval_phase1_mbs_batched_payload` at `eval.rs:727` and `eval_cr01_col_in_rg` at `eval.rs:1502`, with `eval_cr01_col_in_rg` cloning `read_block` locally, passing `exact_cetra_reads = self.staged_exact_reads`, and reading both `NeedCetraRanges` and `NeedPackRanges`!).
   - Add a `#[cfg(all(test, not(target_arch = "wasm32")))]` compile-time `Send + 'static` assertion for `Cr01PackPlanStepper`, `PackRowSearchStepper`, and `Cr01ColEvalStepper`!
4. **`reader/top_k.rs` refactoring & `pub(crate)` module/type/field/method visibility widenings (readiness for Milestone 2b, with ZERO `E0446` / `dead_code` errors!):**
   - In `reader/mod.rs:4–13`: widen `mod materialize; mod meta; mod payload; mod plan; mod top_k;` to **`pub(crate) mod {materialize, meta, payload, plan, top_k};`** (alongside existing `pub(crate) mod eval;`)!
   - In `reader/top_k.rs`: implement `TopKOrderedRg`, `SharedTopKP1Plan`, `plan_top_k_candidate_rgs` (gating `allow_pre_wave1_pack_open` with `!self.staged_exact_reads` and checking `cancel`), `plan_shared_top_k_p1_wave`, and `concat_and_reorder_top_k_batches` with exact signatures above (all called directly by `scan_top_k_with_limits_and_keys` at `top_k.rs:1285` → 0 `dead_code`!); widen `TopKKey` (`top_k.rs:92`), `TopKHeapEntry` + fields (`top_k.rs:131–135`), `block_top_k_bounds` (`top_k.rs:187`), `block_pruned_by_heap` (`top_k.rs:306`), `push_column_top_k` (`top_k.rs:391`), `validate_top_k_spec` (`top_k.rs:1886`), and `effective_top_k_limit` (`top_k.rs:1905`) to `pub(crate)`.
   - Widen existing internal reader types, fields, constants, and methods to `pub(crate)` (keeping `has_uncached_packs` and `should_prefetch_packs` behind Phase `2a.1`'s `#[cfg(not(target_arch = "wasm32"))]` gate — do NOT widen `should_prefetch_packs`!):
     - `reader/mod.rs`: `IO_WAVE_MAX_BYTES` (`mod.rs:81`), `REMOTE_SINGLE_WAVE_P2_MAX_BYTES` (`mod.rs:87`), `ReaderCaches` + ALL fields (`blooms`, `dicts`, `narrow_trigrams`, `packs`, `l0_dirs`, `l0_frames` at `mod.rs:471–478`), `P2CandidateFetch` + ALL fields (`ranges`, `bytes`, `dict_cols`, `l0_needed` at `mod.rs:480–485`), `CetraReader::caches` (`mod.rs:494`), `has_pack_source` (`mod.rs:645`), `rg_pruned_by_external_packs` (`mod.rs:684`), `load_l0_dir` (`mod.rs:567`), `can_defer_payload_p1_via_cr01` (`mod.rs:851`), `collect_deferred_p1_cols` (`mod.rs:877`), `collect_p2_candidate_ranges_and_dicts` (`mod.rs:980`), `take_rows_with_limits_and_map_proj` (`mod.rs:1688`), `build_dict_sub_bitmaps` (`mod.rs:2465`), `refresh_dict_sub_bitmaps` (`mod.rs:2502`), `rg_blooms_may_match` (`mod.rs:2525`), `truncate_batch_selection` (`mod.rs:3882`), `truncate_batch_selection_tail` (`mod.rs:3907`), `TAKE_COALESCE_MAX_ROWS` (`mod.rs:3939`), `TAKE_COALESCE_MAX_BYTES` (`mod.rs:3943`), `estimate_batch_bytes` (`mod.rs:3945`), `flush_take_run` (`mod.rs:3953`), `coalesce_take_batches` (`mod.rs:3991`).
     - `reader/meta.rs`: `collect_missing_lazy_entries` (`meta.rs:2087`), `load_inline_lazy_indexes` (`meta.rs:2157`), `uncached_non_inline_lazy_dict_bytes` (`meta.rs:2169`), `fetch_blocks_and_lazy` (`meta.rs:2200`), `ensure_lazy_indexes_loaded` (`meta.rs:2244`), `blooms_may_match` (`meta.rs:2255`), `get_cached_dict` (`meta.rs:2271`), `resolve_pack` (`meta.rs:2280`).
     - `reader/plan.rs`: `ResolvedSubTarget` + fields (`plan.rs:38–43`), `ResolvedFilterExpr`, `RgIoPlan` + fields (`plan.rs:53–60`) + `all_phys_cols` (`plan.rs:63`), `ActiveMiniBlock`, `TouchedMbRows`, `TakeMiniBlock`, `BlockCacheReader` + `read_block` (`plan.rs:79, 93`), `DecodedPhase1`, `is_sort_col0_mb_monotonic` (`plan.rs:222`), `resolve_filter_expr` (`plan.rs:290`), `collect_filter_expr_dict_cols` (`plan.rs:339`), `candidate_rg_range` (`plan.rs:362`), `prune_rg_mini_blocks` (`plan.rs:517`), `build_rg_io_plan` (`plan.rs:896`), `find_shredded_subcol` (`plan.rs:1125`), `resolve_time_column` (`plan.rs:1362`).
     - `reader/eval.rs`: `eval_phase1_mbs` (`eval.rs:283`), `eval_phase1_mbs_batched_payload` (`eval.rs:476`), `eval_phase1_mb` (`eval.rs:998`), `eval_phase1_mb_narrow` (`eval.rs:1296`), `ensure_p1_col` (`eval.rs:1329`), `compute_inline_fast_path_meta` (`eval.rs:1350`), `load_blocks_on_demand` (`eval.rs:1425`), `eval_cr01_col_in_rg` (`eval.rs:1497`), `eval_inline_fast_path_blocks` (`eval.rs:1943`), `is_payload_blk_all_null` (`eval.rs:2256`), `PayloadOrGroup` + fields (`eval.rs:2260–2263`), `InlineFastPathMeta` + fields (`eval.rs:2267–2271`), `group_payload_or_disjuncts` (`eval.rs:2273`), `eval_narrow_sub_disjunct` (`eval.rs:2340`), `is_always_false_pred` (`eval.rs:3255`), `is_supported_id_lookup_type` (`eval.rs:3274`), `trim_bitmap_mask` (`eval.rs:4634`).
     - `reader/materialize.rs`: `materialize_phase2_mbs` (`materialize.rs:84`), `materialize_take_mbs` (`materialize.rs:181`), `mask_from_indices` (`materialize.rs:1992`).
     - `reader/payload.rs`: `PHASE2_PAYLOAD_WAVE_TARGET_BYTES` (`payload.rs:74`), `CollectedChunkRefs`, `PayloadWavePlan`, `ResolvedChunks` + methods (`empty`, `from_pack_entries`, `set_l0`, `clear_l0`, `get` at `payload.rs:242–315`), `ensure_rg_payload_refs_decoded` (`payload.rs:567`), `plan_payload_waves` (`payload.rs:723`), `plan_payload_waves_with_caps` (`payload.rs:744`), `split_payload_waves_multi` (`payload.rs:1211`), `resolve_rg_payload_chunks_from_by_pack` (`payload.rs:3131`), `resolve_rg_payload_chunks` (`payload.rs:3217`), `collect_chunk_refs_for_mbs` (`payload.rs:3259`), `measure_external_pack_bytes` (`payload.rs:3331`), `max_mb_col_decoded_bytes` (`payload.rs:3368`), `resolve_external_pack_chunks` (`payload.rs:3483`), `eval_payload_refs_substring_batch` (`payload.rs:3520`), `scan_mb_pass1` (`payload.rs:3732`), `eval_l0_local_chunks_substring` (`payload.rs:3899`), `clone_decoded_p1_for_wave` (`payload.rs:4067`), `L0HeaderInfo` + fields (`payload.rs:4727–4732`), `L0PayloadDir` + fields + `parse_header`/`parse_tables`/`measure_chunks_bytes`/`check_chunks_budget` (`payload.rs:4736–4896`), `L0FrameCache` (`payload.rs:4987`), `L0PayloadSource` + methods (`chunks`, `frames`, `measure_chunks_bytes`, `check_chunks_budget`, `read_chunks_vec` at `payload.rs:5042–5092`), `ParsedL0Payload` + `parse` (`payload.rs:5118–5127`).
   - Verify EVERY `pub(crate)` item added or widened has at least one non-test caller inside `cetra-format` so `just check-format-wasm` (`--no-default-features --lib` with `-D warnings`) compiles with 0 `dead_code` warnings!

### Tests
- `reader::tests::staged_exact_reads_bypasses_gap_coalescing_and_prune_pack_open`: uses a test-local `GapCheckingRangeReader` (failing on any read that spans an unstaged gap!) to verify `open_with_shared_meta_staged(..., true)` issues exact non-coalesced reads in `fetch_blocks_and_lazy`, `load_blocks_on_demand`, `lookup_rows_in_rg`, and `read_chunks_from_reader`; verifies `prune_rg_mini_blocks` and `plan_top_k_candidate_rgs` perform 0 I/O on local (`is_remote == false`) `ExternalPayload` substring queries when `staged_exact_reads == true`; and verifies `Cr01PackPlanStepper`, `PackRowSearchStepper`, and `Cr01ColEvalStepper` directly against `prepare_cr01_pack_plan`, `search_pack_rows_flat_multi_chunk_rows_with_threads`, and `eval_cr01_col_in_rg` on short (`3–4 B` + `>= 6 B`) and long (`> 64 B`) needles with and without `EB01`/`EdgeTable`.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`refactor(format): extract range-planning helpers, wave steppers, and staged_exact_reads mode`
