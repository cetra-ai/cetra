# Milestone 2b Plan — Pack Sans-I/O Machines & Search/`CR01` Wave Steppers

> **Status:** **Phase `2b.1` is complete** (`a297ddc`, now **Milestone 2b-a**). Phases `2b.2`–`2b.4` are superseded by the hard-refactor-boundary split into **Milestone 2b-b** (`docs/plans/cetra-format/02b-b-m2-search-eval-plan-finish-splits.md`, behavior-preserving `plan_*`/`finish_*` splits + Phase `2b.1` hardening) and **Milestone 2b-c** (the 4 `'static + Send` wave steppers, drafted directly against the compiled M2b-b code).

## Summary

This plan implements **Milestone 2b** of the Cetra format (`cetra-format`) roadmap (`docs/plans/cetra-format/00-design.md` § 6) directly on top of the committed Milestone 2a (`cf/m2a-wasm-open-refactor` / `origin/cf/m1-cetra-format`, `7310229`) codebase. In 4 focused, sequential phases (`2b.1`–`2b.4`), it:
1. Extracts `&PackToc`-level `*_for_toc` splits from M2a's `ChunkPackReader` range-planning/install helpers and implements public pure-sync (`Send` on native) `PackFetchMachine` and `PackSearchMachine` (with `OpenedPackToc::retained_tail` full/straddling tail resolution and `inline_dict_framed`/`inline_trigram`/`inline_posting` 0-I/O fast paths),
2. Implements `'static + Send` `Cr01PackPlanStepper` factored directly out of `prepare_cr01_pack_plan` (preserving exact `EB01` → conditional `Fallback` `PB02` → `FlatEdgeTable` → frames wave ordering and 0 GET regressions),
3. Implements `'static + Send` multi-MB `PackRowSearchStepper` factored directly out of `search_pack_rows_flat_multi_chunk_rows_with_threads` for the `!supports_parallel_local_reads()` path (preserving all 4 local-parallel paths untouched, lazy `TS03`, `RetainedPackChunks`, and `<= 2` S3 waves on long single-chunk hits), and
4. Implements `'static + Send` `InlineFastPathStepper` and `Cr01ColEvalStepper` (plus `ChunkRowIndexCache::lookup_cached_rows_in_rg` and shared `Arc<Cr01PackPlan>`) factored directly out of `eval_inline_fast_path_blocks` and `eval_cr01_col_in_rg` (preserving 1-RTT `SplitInline` partial reads and 0-`PayloadRefs` `CR01` paths).

Milestone 2b stops right after `2b.4` so `rustc`, `check-format-wasm`, and all existing read-counting and local-parallelism tests verify the compiled wave steppers before Milestone 2c (`StagedRangeReader`, `TakeRowsMachine`, `ScanMachine`, `AsyncCetraReader`, `object_store`/`hf://`) is planned.

## Prerequisites

- Milestone 2a is committed (`7310229`) and passing `just lint`, `cargo nextest run -p cetra-format --no-fail-fast`, `just check-format-wasm`, `just check-format-msrv` (Rust `1.88.0`), and `just check-format-boundary`.
- Work in a dedicated git worktree/branch cut from `7310229` (never edit `main` directly).
- No new dependencies are added in Milestone 2b.

## Read First

- `docs/plans/cetra-format/00-design.md` (§ 2.4, § 3 `D-CF-8`, § 4 Invariants & Gates, § 6 Milestone 2a / 2b / 2c / 2d)
- `AGENTS.md` (no compatibility shims, no placeholders, no `unwrap()`/`expect()` outside tests without invariant comment, `unsafe_code = "deny"`, privacy-safe `Debug`/logs/errors)
- `crates/format/src/lib.rs`, `crates/format/src/sans_io.rs`, `crates/format/src/io.rs` (`TailCachedReader::read_ranges` at `io.rs:244–336` as reference for straddling tail stitching)
- `crates/format/src/payload/pack.rs` (`PackToc` `:2362`, `plan_pack_coalesced_ranges` `:2954`, `unpack_pack_coalesced_ranges` `:3017`, `ChunkPackReader` `:3141`, `prepare_frame_chunk_groups` `:3625`, `scan_frames_parallel_static_cancellable` `:4342`, `plan_posting_bucket_ranges` `:4497`, `install_posting_buckets` `:4574`, `plan_edge_posting_bucket_ranges` `:4682`, `install_edge_posting_buckets` `:4805`, `plan_trigram_range` `:5276`, `install_trigram_section_locked` `:5291`, `plan_edge_table_range` `:5584`, `install_edge_table_locked` `:5599`, `decompress_*_with_toc` `:6063–6150`)
- `crates/format/src/payload/search.rs` (`search_pack_chunks` `:1806`, `scan_short_needle_step_a` `:2015`, `search_pack_rows_flat_multi_chunk_rows_with_threads` `:2324`, `prepare_long_needle_posting_pruning` `:3661`, `scan_long_needle_unified_wave` `:3872`, `postscript_can_short_circuit_needle` `:4985`, `pack_short_circuits_all` `:5053`, `load_and_intersect_probes` `:5380`, `tiny_middle_sound_for_window` `:5663`, `lookup_edge_posting_boundary` `:5683`, `build_boundary_pair_filter_from_main_pb02` `:5958`, `resolve_cr01_boundary_plan` `:6562`, `prepare_cr01_pack_plan` `:6661`, `filter_needed_bits_by_trigram` `:7162`, `filter_candidates_by_trigram` `:7205`)
- `crates/format/src/reader/meta.rs` (`ChunkRowIndexCache::lookup_rows_in_rg` `:195–295`, `Cr01HeaderPlan` `:299`, `plan_chunk_row_index_header` `:1275`, `install_chunk_row_index_header` `:1368`)
- `crates/format/src/reader/eval.rs` (`eval_phase1_mbs_batched_payload` `:734`, `eval_cr01_col_in_rg` `:1508`, `eval_inline_fast_path_blocks` `:1957`)

## What It Is, and What It Is Not

- **What works when Milestone 2b is done:**
  - Public pure-sync (`Send` on native) `PackFetchMachine` and `PackSearchMachine` run over `OpenedPackToc` on both native and `wasm32` (`--no-default-features --lib` with `-D warnings`), handling `inline_dict_framed`/`inline_trigram`/`inline_posting`, full & straddling `retained_tail` resolution (0-I/O short-circuit when fully covered), trained Zstd dictionaries, and privacy-safe `fmt::Debug`.
  - Owned `'static + Send` `pub(crate)` wave steppers `Cr01PackPlanStepper`, `PackRowSearchStepper`, `InlineFastPathStepper`, and `Cr01ColEvalStepper` (with `ChunkRowIndexCache::lookup_cached_rows_in_rg` and shared `Arc<Cr01PackPlan>`) are compiled, driven directly by the existing sync paths (zero `dead_code`), and verified to keep every existing GET-count, 1-RTT `SplitInline`, and local-parallelism test green.
- **What is out of scope (deferred to later milestones):**
  - `StagedRangeReader`, `StagedPackResolver`, `IoTarget`, `ScanStep`, `TakeRowsMachine`, `ScanMachine`, `drive_take_sync`/`drive_scan_sync`, `AsyncRangeReader`/`AsyncCetraReader`, optional `object_store`/`hf://` → **Milestone 2c** (planned directly against the compiled M2b steppers).
  - Optional `arrow` feature (`RecordBatch` bridge, `ArrowCetraWriter`/`Reader`/`AsyncArrowCetraReader`) and wire format `v1` freeze → **Milestone 2d**.
  - Miri UB pass across `cetra-format` → **Deferred until after all milestones** per user instruction.

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D-CF-3** | `cetra-format` stays `Apache-2.0`, `publish = true`, MSRV `1.88`, zero workspace deps. |
| **D-CF-8** | Pure-sync Sans-I/O state machines (`PackFetchMachine`, `PackSearchMachine`, wave steppers) drive sync, async `Send`, and `wasm32` `!Send` callers with zero `block_on` and zero `MutexGuard` held across yields. |
| **User Miri** | Skip Miri during Milestone 2b implementation/gates; Miri runs once after all milestones are implemented. |

## Versions

No new dependencies are added in Milestone 2b.

## Phase Dependency Graph

```text
Phase 2b.1 (`*_for_toc` splits, `PackFetchMachine`, & `PackSearchMachine` — `lib.rs`, `sans_io.rs`, `payload/{pack,search}.rs`)
   │
   ▼
Phase 2b.2 (`Cr01PackPlanStepper` + `ChunkPackReader` accessors & post-fetch frame scanner — `payload/{pack,search}.rs`)
   │
   ▼
Phase 2b.3 (`PackRowSearchStepper` for `!supports_parallel_local_reads()` multi-MB search — `payload/search.rs`)
   │
   ▼
Phase 2b.4 (`ChunkRowIndexCache::lookup_cached_rows_in_rg`, `InlineFastPathStepper`, & `Cr01ColEvalStepper` — `reader/{meta,eval}.rs`)
```

All 4 phases run sequentially one at a time in the milestone worktree (each ends with all checks green, `-D warnings` clean on native + `wasm32` + MSRV `1.88.0`, and one commit).

---

## Phase 2b.1 — `*_for_toc` Splits, `PackFetchMachine`, & `PackSearchMachine`

**Goal:** Split M2a's reader-free `ChunkPackReader` range-planning/install methods into `*_for_toc` free functions (delegated to by `ChunkPackReader` with 0 duplication and 0 `dead_code`), and implement public pure-sync (`Send` on native) `PackFetchMachine` and `PackSearchMachine` in `crates/format/src/sans_io.rs` with `retained_tail` full/straddling resolution, `inline_*` 0-I/O fast paths, and privacy-safe `fmt::Debug`.

### Edit
- `crates/format/src/lib.rs`
- `crates/format/src/sans_io.rs`
- `crates/format/src/payload/pack.rs`
- `crates/format/src/payload/search.rs`

### Contracts

```rust
// crates/format/src/payload/pack.rs — `*_for_toc` free functions (called by BOTH `ChunkPackReader` AND `sans_io` -> 0 dead_code!):
pub(crate) fn check_chunks_budget_with_toc(
    toc: &PackToc,
    chunk_ids: &[u32],
    total_chunk_bytes: &mut usize,
    total_frame_bytes: &mut usize,
) -> Result<(), FormatError>;

pub(crate) fn validated_dict_range_for_toc(
    toc: &PackToc,
    data_end: u64,
    file_len: u64,
) -> Result<Option<Range<u64>>, FormatError>;

pub(crate) fn install_decoder_dict_locked_for_toc(
    toc: &PackToc,
    _guard: &std::sync::MutexGuard<'_, ()>,
    framed: &[u8],
) -> Result<Arc<PackDecoderDict>, FormatError>;

pub(crate) fn install_decoder_dict_from_framed_for_toc(
    toc: &PackToc,
    framed: &[u8],
) -> Result<Arc<PackDecoderDict>, FormatError>;

pub(crate) fn resolve_or_append_dict_range_for_toc(
    toc: &PackToc,
    data_end: u64,
    file_len: u64,
    inline_dict_framed: Option<&[u8]>,
    needs_dict: bool,
    ranges: &mut Vec<Range<u64>>,
) -> Result<(Option<Arc<PackDecoderDict>>, bool), FormatError>;

pub(crate) fn prepare_frame_chunk_groups_for_toc(
    toc: &PackToc,
    data_end: u64,
    file_len: u64,
    inline_dict_framed: Option<&[u8]>,
    chunk_ids: &[u32],
) -> Result<PreparedFrameGroups, FormatError>;

pub(crate) fn plan_trigram_range_for_toc(
    toc: &PackToc,
    data_end: u64,
    file_len: u64,
    inline_trigram: Option<&[u8]>,
) -> Result<Option<Range<u64>>, FormatError>;

/// Locked core delegated to by BOTH `ChunkPackReader::install_trigram_section_locked` (callers already hold `trigram_init`)
/// and `install_trigram_section_for_toc` — avoids self-deadlock on `toc.trigram_init` and takes `Option<&[u8]>` so
/// `clippy::needless_pass_by_value` stays clean under `-D warnings`.
pub(crate) fn install_trigram_section_locked_for_toc<'a>(
    toc: &'a PackToc,
    _guard: &std::sync::MutexGuard<'_, ()>,
    inline_trigram: Option<&[u8]>,
    fetched: Option<&[u8]>,
) -> Result<&'a TrigramSectionData, FormatError>;

/// Fast-paths `toc.trigram_cache.get()`, then acquires `toc.trigram_init` briefly ONLY during install
/// (never across yields!) and delegates to `install_trigram_section_locked_for_toc`.
pub(crate) fn install_trigram_section_for_toc<'a>(
    toc: &'a PackToc,
    inline_trigram: Option<&[u8]>,
    fetched: Option<&[u8]>,
) -> Result<&'a TrigramSectionData, FormatError>;

pub(crate) fn plan_posting_bucket_ranges_for_toc(
    toc: &PackToc,
    ts: &TrigramSectionData,
    bucket_ids: &[u16],
) -> Result<PostingBucketPlan, FormatError>;

pub(crate) fn install_posting_buckets_for_toc(
    toc: &PackToc,
    plan: PostingBucketPlan,
    fetched: Vec<Bytes>,
) -> Result<Vec<Arc<PostingBucket>>, FormatError>;

// Also widen existing `pack.rs` helpers to `pub(crate)` (already live via `ChunkPackReader`):
// - `decompress_frame_chunks_as_bytes_with_toc` (`pack.rs:6122`)
// - `decompress_and_run_frame_with_toc` (`pack.rs:6097`)
```

```rust
// crates/format/src/payload/search.rs — pure helpers shared by `filter_candidates_by_trigram` & `PackSearchMachine`:
pub(crate) const MAX_LOCAL_POSTING_PROBES: usize = 64;
pub(crate) const MAX_REMOTE_POSTING_PROBES: usize = 8;
pub(crate) fn pack_bloom_rejects_probes(ts: &TrigramSectionData, probes: &NeedleTrigramProbes) -> bool;
pub(crate) fn select_probe_subset(probes: &NeedleTrigramProbes, max_probes: usize) -> (Vec<u32>, Vec<TrigramAlt>);
pub(crate) fn posting_bucket_ids_for_probes(
    meta: &PostingIndexMeta,
    exact: &[u32],
    disjunctive: &[TrigramAlt],
) -> Vec<u16>;
/// Updated from `pack: &ChunkPackReader` (`search.rs:5327`) to `toc: &PackToc` (only reads `toc.postscript.frame_count` and `toc.chunks`).
pub(crate) fn intersect_from_bucket_slice(
    toc: &PackToc,
    meta: &PostingIndexMeta,
    bucket_ids: &[u16],
    buckets: &[Arc<PostingBucket>],
    exact: &[u32],
    disjunctive: &[TrigramAlt],
) -> Result<PostingIntersection, FormatError>;
/// Factored from `filter_candidates_by_trigram` (`search.rs:7237–7294`, called by both `filter_candidates_by_trigram` and `PackSearchMachine`).
pub(crate) fn filter_chunk_ids_with_intersection(
    toc: &PackToc,
    ts: &TrigramSectionData,
    meta: &PostingIndexMeta,
    chunk_ids: &[u32],
    intersection: &PostingIntersection,
) -> Result<Vec<u32>, FormatError>;
```

```rust
// crates/format/src/sans_io.rs — Public PackFetchMachine & PackSearchMachine (ALL `Send` on native!):
// Uniform misuse contract (matching `OpenMachine`/`PackOpenMachine`):
// - `poll()` is idempotent while awaiting input; calling `poll()` in `Finished | Failed` returns `FormatError::Corrupt`.
// - `feed()` transitions `self.state` via `std::mem::replace(..., Failed)` so any error moves permanently to `Failed`;
//   calling `feed()` when not awaiting input restores state and returns `FormatError::Corrupt`.
// - Every public struct/enum holding payload `Bytes` or `needle` implements manual privacy-safe `fmt::Debug`!

/// Step yielded by [`PackFetchMachine::poll`].
/// Manual privacy-safe `fmt::Debug` (logs range count / chunk count & total byte length ONLY — NEVER payload `Bytes`!).
pub enum PackFetchStep {
    NeedRanges(Vec<Range<u64>>),
    Done(HashMap<u32, Bytes>),
}
impl fmt::Debug for PackFetchStep { ... }

/// Pure-sync 0-to-1-wave state machine fetching required `.ctpk` frames (+ optional trained Zstd dictionary)
/// and decompressing requested `chunk_ids` using `PackFrameDecompressor` (native C zstd or wasm32 ruzstd).
/// Manual privacy-safe `fmt::Debug` (logs `state.name()`, `is_remote`, `chunk_count`, `has_dict` — NEVER payload `Bytes`!).
pub struct PackFetchMachine { ... }
impl fmt::Debug for PackFetchMachine { ... }
impl PackFetchMachine {
    pub fn new(
        opened: &OpenedPackToc,
        cached_dict: Option<Arc<PackDecoderDict>>,
        is_remote: bool,
        chunk_ids: &[u32],
    ) -> Result<Self, FormatError>;
    pub fn poll(&mut self) -> Result<PackFetchStep, FormatError>;
    pub fn feed(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError>;
    /// Returns the resolved `Arc<PackDecoderDict>` (pre-cached or newly decoded) so callers can cache it across scans.
    pub fn decoded_dict(&self) -> Option<Arc<PackDecoderDict>>;
}

/// Output of a completed [`PackSearchMachine`].
/// Manual privacy-safe `fmt::Debug` (logs `matching_chunks_len`, `retained_chunks_len`, `retained_bytes`, `has_dict` — NEVER retained chunk bytes!).
pub struct PackSearchOutput {
    pub matching_chunks: Vec<u32>,
    pub retained_chunks: HashMap<u32, Bytes>,
    pub decoded_dict: Option<Arc<PackDecoderDict>>,
}
impl fmt::Debug for PackSearchOutput { ... }

#[derive(Debug)]
pub enum PackSearchStep {
    NeedRanges(Vec<Range<u64>>),
    Done(PackSearchOutput),
}

/// Pure-sync 0-to-3-wave interior single-chunk substring search state machine over a standalone `.ctpk` pack
/// (`TS03` -> `PB02` -> frames+dict via `NeedleMatcher`, matching `search_pack_chunks` at `payload/search.rs:1806`).
/// Manual privacy-safe `fmt::Debug` (logs `state.name()`, `is_remote`, `needle_len`, `case_insensitive`, `retain_matching_chunks` — NEVER `needle` bytes!).
pub struct PackSearchMachine { ... }
impl fmt::Debug for PackSearchMachine { ... }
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
1. **`payload/pack.rs`:** Extract all 11 `*_for_toc` free functions above (`check_chunks_budget_with_toc`, `validated_dict_range_for_toc`, `install_decoder_dict_locked_for_toc`, `install_decoder_dict_from_framed_for_toc`, `resolve_or_append_dict_range_for_toc`, `prepare_frame_chunk_groups_for_toc`, `plan_trigram_range_for_toc`, `install_trigram_section_locked_for_toc`, `install_trigram_section_for_toc`, `plan_posting_bucket_ranges_for_toc`, `install_posting_buckets_for_toc`), have every corresponding `ChunkPackReader` method delegate directly to them (preserving exact behavior and error strings!), and widen `decompress_frame_chunks_as_bytes_with_toc` (`pack.rs:6122`) and `decompress_and_run_frame_with_toc` (`pack.rs:6097`) to `pub(crate)`:
   - `ChunkPackReader::install_decoder_dict_locked` delegates to `install_decoder_dict_locked_for_toc(&self.toc, _guard, framed)`. Update `ChunkPackReader::install_trigram_section_locked` (`pack.rs:5291`) to take `fetched: Option<&[u8]>` (updating its 3 internal callers in `pack.rs:5349, 8364, 8443`) and delegate to `install_trigram_section_locked_for_toc(&self.toc, _guard, self.inline_trigram.as_deref(), fetched)` so callers already holding `dict_init`/`trigram_init` never self-deadlock and `clippy::needless_pass_by_value` stays clean.
   - Inside `resolve_or_append_dict_range_for_toc`, guard `if !needs_dict || (ps.flags & PACK_FLAG_HAS_DICT) == 0 || ps.dict_len == 0 { return Ok((None, false)); }` BEFORE checking `toc.dict_cache` or `inline_dict_framed` (matching `load_decoder_dict`).
2. **`payload/search.rs`:** Widen `MAX_LOCAL_POSTING_PROBES`, `MAX_REMOTE_POSTING_PROBES`, `pack_bloom_rejects_probes`, and `select_probe_subset` to `pub(crate)`; change `intersect_from_bucket_slice` (`search.rs:5327`) from `&ChunkPackReader` to `&PackToc` and widen to `pub(crate)`; extract `posting_bucket_ids_for_probes` (called by `load_and_intersect_probes`) and `filter_chunk_ids_with_intersection` (called by `filter_candidates_by_trigram`).
3. **Private `TailResolvedWave` helper in `crates/format/src/sans_io.rs`:**
   - Given raw `ranges: Vec<Range<u64>>`, `is_remote: bool`, `file_len: u64`, and `retained_tail: Option<&(u64, Bytes)>`:
     1. Validate `tail_end = tail_start.checked_add(tail.len() as u64)` (`<= file_len`) and every range `r.start <= r.end && r.end <= file_len`.
     2. If `is_remote && ranges.len() > 1`, coalesce via `plan_pack_coalesced_ranges(&ranges, retained_tail.map(|(s, _)| *s))?`; else treat each input range as its own span (`spans = ranges`, `plan = None`).
     3. Classify every span against `retained_tail` (matching `TailCachedReader::read_ranges` at `io.rs:244–336`):
        - Empty (`r.start == r.end`) → `Ready(Bytes::new())`.
        - Fully covered (`r.start >= tail_start && r.end <= tail_end`) → `Ready(tail.slice(...))` (0 wire GETs).
        - Straddling (`r.start < tail_start && r.end > tail_start && r.end <= tail_end`) → wire range `r.start..tail_start` + saved `suffix = tail.slice(0..(r.end - tail_start))`.
        - Miss → wire range `r`.
     4. If **zero** wire ranges remain (all spans `Ready`), resolve immediately without yielding `NeedRanges(vec![])`! Otherwise yield `NeedRanges(wire_ranges)` and on `feed(bufs)` validate `bufs.len() == wire_ranges.len()` and exact byte lengths (`Corrupt` on mismatch), stitch straddling prefixes+suffixes into `BytesMut`, and unpack via `unpack_pack_coalesced_ranges` when coalesced.
4. **Implement `PackFetchMachine` in `crates/format/src/sans_io.rs`:**
   - In `new(...)`: first seed `let mut decoded_dict = cached_dict.or_else(|| opened.toc.dict_cache.get().cloned());` (so `decoded_dict()` still returns the pre-cached dict even when `chunk_ids` is empty!). Validate `chunk_ids` and enforce `check_chunks_budget_with_toc(&opened.toc, chunk_ids, &mut 0, &mut 0)?` (`MAX_BATCH_DECODED_BYTES`). If `chunk_ids.is_empty()`, transition directly to `Ready(HashMap::new())` (0 GETs).
   - Call `prepare_frame_chunk_groups_for_toc(&opened.toc, opened.data_end, opened.file_len, if decoded_dict.is_some() { None } else { opened.inline_dict_framed.as_deref() }, chunk_ids)?`:
     - If `decoded_dict.is_some()` and `has_trailing_dict`, pop the trailing dict range from `ranges` and set `has_trailing_dict = false` (caller already supplied the dict; do not re-fetch or re-decode `inline_dict_framed`!).
     - Otherwise if `prep_dict.is_some()` (e.g. decoded from `inline_dict_framed` or `toc.dict_cache`), store `decoded_dict = prep_dict` so `self.decoded_dict()` returns it!
   - Build `TailResolvedWave` over `ranges`. Route BOTH the 0-wire-range `retained_tail` fast path AND `feed(bufs)` through ONE shared `finish_frames(fetched)` helper that:
     1. If `has_trailing_dict`, pops the trailing dict bytes (`Corrupt` if missing), calls `install_decoder_dict_from_framed_for_toc(&self.toc, &dict_bytes)?`, and stores `self.decoded_dict = Some(dict)`.
     2. Verifies `fetched.len() == frame_groups.len()` (`Corrupt` on mismatch) and decompresses all frames via a local `PackFrameDecompressor::new()` + `decompress_frame_chunks_as_bytes_with_toc` into `Ready(map)`.
5. **Implement `PackSearchMachine` in `crates/format/src/sans_io.rs`:**
   - In `new(...)`:
     - Validate ALL `cid` in `candidate_chunk_filter` (`cid < opened.toc.chunks.len()` → `Corrupt { reason: "chunk_id out of bounds" }`), sorting & deduping when `Some` (or using `(0..chunk_count as u32)` when `None`).
     - If candidate list is empty → `Ready(empty_output)` (0 I/O; note: every `empty_output` preserves `decoded_dict: self.decoded_dict.clone()`!).
     - If `needle.is_empty()`: if `!retain_matching_chunks` → `Ready(PackSearchOutput { matching_chunks: candidates, retained_chunks: HashMap::new(), decoded_dict })` (0 I/O, matching `search_pack_chunks`); if `retain_matching_chunks` → jump directly to Wave 3 over `candidates`!
     - Otherwise extract `probes = extract_needle_trigram_probes(&needle, case_insensitive)`:
       - **Wave 1 (`TS03`):** If `probes.is_empty()` or `opened.toc.postscript.trigram_len == 0` → skip Waves 1–2 directly to Wave 3! Else call `plan_trigram_range_for_toc(&opened.toc, opened.data_end, opened.file_len, opened.inline_trigram.as_deref())?`: if `None`, call `install_trigram_section_for_toc(&opened.toc, opened.inline_trigram.as_deref(), None)?` and advance immediately to Wave 2; if `Some(range)`, run through `TailResolvedWave` (0-I/O advance if fully covered by `retained_tail`, else yield `NeedRanges`).
       - **Wave 2 (`PB02`):** Check `pack_bloom_rejects_probes(ts, &probes)` → if true, `Ready(empty_output)` (0 extra GETs!). If `ts.posting_meta` is `None`, advance directly to Wave 3 over `candidates`. Else select probes (`max_probes = if is_remote { MAX_REMOTE_POSTING_PROBES } else { MAX_LOCAL_POSTING_PROBES }`), compute `bids = posting_bucket_ids_for_probes(meta, &exact, &disj)`, call `plan_posting_bucket_ranges_for_toc(&opened.toc, ts, &bids)?`: if `plan.missing.is_empty()` → filter immediately; else if `let Some(ref inline) = opened.inline_posting` → slice each `m.rel` (OOB → `Corrupt`) and call `install_posting_buckets_for_toc` (0 GETs!); else resolve `plan.missing` ranges via `TailResolvedWave` and route BOTH the 0-wire-range `retained_tail` fast path (when the posting section straddles `tail_start` yet all missing queried buckets lie inside `retained_tail`) AND `feed(bufs)` through ONE shared `finish_posting(fetched)` helper (`install_posting_buckets_for_toc` → `intersect_from_bucket_slice` → `filter_chunk_ids_with_intersection`). If surviving candidates is empty → `Ready(empty_output)`!
       - **Wave 3 (`Frames + Dict`):** If `retain_matching_chunks`, enforce `check_chunks_budget_with_toc` on surviving candidates. Call `prepare_frame_chunk_groups_for_toc` using the same `decoded_dict` / `inline_dict_framed` / trailing-dict-pop logic as Step 4 (saving any newly decoded `inline_dict_framed` or trailing dict into `self.decoded_dict`), run through `TailResolvedWave`, and route BOTH the 0-wire-range `retained_tail` fast path AND `feed(bufs)` through ONE shared `finish_frames(fetched)` helper (popping & installing any trailing dict, validating `fetched.len() == frame_groups.len()`, scanning with a local `PackFrameDecompressor::new()` + `decompress_and_run_frame_with_toc` + `NeedleMatcher` [`scan_frame_chunks` when `!retain_matching_chunks`, or `decompress_frame_chunks_as_bytes_with_toc` + `matcher.matches` when `retain_matching_chunks`], sorting `matching_chunks.sort_unstable()` so output is strictly ascending even when `!toc.frames_contiguous`!).
6. Re-export `PackDecoderDict` (from `format`), `PackFetchStep`, `PackFetchMachine`, `PackSearchOutput`, `PackSearchStep`, and `PackSearchMachine` (from `sans_io`) in `crates/format/src/lib.rs`, and add all 5 `sans_io` types to the compile-time `Send` assertion block in `sans_io.rs:364–373`.

### Tests
Gate the new `sans_io::tests` below with `#[cfg(feature = "write")]` (they build `.ctpk` fixtures using `ChunkPackBuilder`, so `--no-default-features` stays clean):
- `sans_io::tests::pack_fetch_machine_matches_chunk_pack_reader_local_remote_and_tail_straddle`: tests `PackFetchMachine` on local (`retained_tail: None`), small remote (full `retained_tail` → 0 `NeedRanges` waves, including dict-compressed pack whose trailing dict lives in `retained_tail`!), remote straddling `retained_tail` (verifying prefix-only wire range & byte-exact stitch!), trained-dict `frame16` packs (inline dict, uncached trailing dict, and `cached_dict` reuse verifying `decoded_dict()` is populated), empty `chunk_ids`, budget overflow (`MAX_BATCH_DECODED_BYTES`), wrong buffer count/length, and `Debug` privacy (asserting `format!("{step:?}")` and `format!("{machine:?}")` never contain a unique sentinel payload string!).
- `sans_io::tests::pack_search_machine_matches_search_pack_chunks_all_modes`: verifies `PackSearchMachine` against `search_pack_chunks` for `< 3 B` (0 `TS03` GETs!), `3..16 B`, case-insensitive `ILIKE`, empty needle (both `retain_matching_chunks = false` [0 GETs] and `true`), `candidate_chunk_filter` (including out-of-bounds `cid` → `Corrupt` even on empty needle!), 0-hit bloom short-circuit, `inline_trigram`/`inline_posting` vs remote `PB02` fetch vs straddling `retained_tail` vs full-tail dict pack, non-contiguous frame ordering, `retain_matching_chunks = true` byte parity, wave count `<= 3`, and `Debug` privacy (asserting `format!("{machine:?}")` and `format!("{output:?}")` never contain the needle or payload sentinel!).

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`feat(format): add pure-sync PackFetchMachine, PackSearchMachine, and *_for_toc pack helpers`

---

## Phase 2b.2 — `Cr01PackPlanStepper` & Post-Fetch Pack Frame Scanning

**Goal:** Extract `ChunkPackReader`'s post-fetch frame scanner and thin `pub(crate)` accessors in `payload/pack.rs`, and implement owned `'static + Send` `Cr01PackPlanStepper` factored directly out of `prepare_cr01_pack_plan` in `payload/search.rs` with 100% identical wave ordering, GET counts, and local parallel frame-scan behavior.

### Edit
- `crates/format/src/payload/pack.rs`
- `crates/format/src/payload/search.rs`

### Contracts

```rust
// crates/format/src/payload/pack.rs — thin pub(crate) accessors & post-fetch frame scanner (0 dead_code!):
impl ChunkPackReader {
    pub(crate) fn is_remote(&self) -> bool;
    pub(crate) fn retained_tail_start(&self) -> Option<u64>;
    pub(crate) fn inline_posting(&self) -> Option<&Bytes>;
    pub(crate) fn read_pack_ranges_raw(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError>;
    /// Delegates directly to `install_trigram_section_for_toc(&self.toc, self.inline_trigram.as_deref(), fetched)`
    /// (fast-paths `trigram_cache.get()`, locks `trigram_init` briefly ONLY during install, never across yields).
    pub(crate) fn install_trigram_section(&self, fetched: Option<&[u8]>) -> Result<&TrigramSectionData, FormatError>;
    /// Fast-paths `edge_table_cache.get()`, then locks `edge_table_init` briefly ONLY during install and delegates
    /// to `install_edge_table_locked`.
    pub(crate) fn install_edge_table(&self, fetched: Option<Bytes>) -> Result<Arc<FlatEdgeTable>, FormatError>;

    /// Post-fetch half of `scan_frames_parallel_static_cancellable` (`pack.rs:4411–4467`):
    /// checks `cancel`, validates `frame_groups.len() == fetched_frames.len()` (`Corrupt` on mismatch), short-circuits
    /// `frame_groups.is_empty()`, and runs multi-threaded (or sequential when `read_threads <= 1` / `wasm32`) frame
    /// decompression & visitor over already-fetched `(frame_groups, fetched_frames, dict)`. Called directly by
    /// `scan_frames_parallel_static_cancellable`, `Cr01PackPlanStepper` (Phase 2b.2), and `PackRowSearchStepper` (Phase 2b.3)!
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn scan_fetched_frames_parallel_static_cancellable<S, T, Init, F>(
        &self,
        frame_groups: Vec<(u32, Vec<u32>)>,
        fetched_frames: Vec<Bytes>,
        dict: Option<Arc<PackDecoderDict>>,
        read_threads: usize,
        cancel: Option<&Arc<dyn CancelFlag>>,
        init: Init,
        f: F,
    ) -> Result<Vec<T>, FormatError>
    where
        T: Send + 'static,
        Init: Fn() -> Result<S, FormatError> + Send + Sync + 'static,
        F: Fn(&mut S, u32, &[u8], &[u32]) -> Result<Option<T>, FormatError> + Send + Sync + 'static;
}
```

```rust
// crates/format/src/payload/search.rs — Owned `'static + Send` PackSearchWave & Cr01PackPlanStepper:

/// Next pack byte-range wave needed by a pure-sync pack search stepper (`Cr01PackPlanStepper`, `PackRowSearchStepper`).
#[derive(Debug)]
pub(crate) enum PackSearchWave {
    /// Fetch these exact pack-relative byte ranges (already coalesced via `plan_pack_coalesced_ranges` when
    /// `coalesce_remote && ranges.len() > 1`) and pass the resulting `Vec<Bytes>` to `feed(...)`.
    NeedRanges(Vec<Range<u64>>),
    /// Finished (call `into_result()` / `into_bitmaps()`).
    Done,
}

/// Owned `'static + Send` multi-step wave driver factored directly out of `prepare_cr01_pack_plan` (`search.rs:6661–6825`).
/// Manual privacy-safe `fmt::Debug` (NEVER logs `needle` bytes!).
/// Explicit `coalesce_remote: bool` and `retained_tail_start: Option<u64>` so M2c's `ScanMachine` (whose pack
/// `StagedRangeReader` has `is_remote = false`) still coalesces emitted pack `NeedRanges` using the real remote flag!
/// Exact wave sequence (0 extra GETs vs today!):
///   1. `TS03` (`plan_trigram_range` -> `NeedRanges` if `Some` -> `install_trigram_section`), early `Done(None)` if no `posting_meta` or `!unindexed_frames.is_empty()` or (Long) `select_best_short_window == None` or `probes.is_empty()`.
///   2. Main `PB02` buckets (skipped if `pack_bloom_rejects_probes`; chooses `max_probes` via `pack.supports_parallel_local_reads()` [`MAX_LOCAL_POSTING_PROBES` vs `MAX_REMOTE_POSTING_PROBES`], NOT `self.coalesce_remote`, matching `search.rs:6685–6689`; slices `inline_posting` with 0 GETs when present; else 1 wave -> `install_posting_buckets` -> `expand_posting_intersection_cids`), early `Done(None)` if `> CR01_MAX_PB02_SURVIVING_CIDS`.
///   2.5. Long-only `tiny_middle_sound_for_window`: 0 GETs when `no_edges || min_chunk_raw_len >= w_max_match` OR `ts.edge_posting` is `Some` (uses `ep.min_middle_chunk_raw_len`!); ONLY loads `FlatEdgeTable` when `ts.edge_posting.is_none() && min_chunk_raw_len < w_max_match`.
///   3. `resolve_cr01_boundary_plan` (conditional multi-sub-wave — NEVER merges `EB01` and fallback `PB02`!):
///      - **Gate before 3a (`search.rs:6569–6574`):** `let skip_boundary = no_edges || (active_needle.len() >= 5 && pack_rejects_boundary_pigeonhole(ts.edge_blooms.as_ref(), active_needle, case_insensitive));` -> if `true`, immediately resolve `Cr01BoundaryPlan::Skip` (0 GETs!).
///      - 3a (`ts.edge_posting.is_some()` & `active_needle.len() >= 6`): mirror `lookup_edge_posting_boundary` (`search.rs:5699–5755`): if `build_boundary_probe_splits(active_needle, case_insensitive).is_empty()` -> `Fallback` (go to 3b); check per-split `edge_blooms` (if `left_bloom_absent && right_bloom_absent` -> `Cr01BoundaryPlan::Skip` with 0 `EB01` GETs; skip absent-side `tail_bids`/`head_bids`); choose `max_probes` via `pack.supports_parallel_local_reads()` (`search.rs:5704–5708`), load `EB01` buckets (`inline_posting` or 1 wave -> `install_edge_posting_buckets`).
///        * If `best_est <= CR01_MAX_CANDIDATE_CIDS`: ONLY loads/uses `FlatEdgeTable` when `pack.supports_parallel_local_reads() || pack.edge_table_is_cached()` (`search.rs:5826`: 0 GETs on warm remote cache; never loads on cold remote!).
///        * If `cand_cids == None`: on `!supports_parallel_local_reads() && !edge_table_is_cached()` -> `Done(None)` (0 GETs!); else sieve via `FlatEdgeTable`.
///      - 3b (no `EB01` or `EB01` returned `Fallback`): on `!pack.supports_parallel_local_reads() || active_needle.len() < 6` -> `Done(None)` (0 GETs!). On local (`>= 6 B`): main `PB02` boundary buckets (1 wave) -> short-circuit `BoundaryPairFilter::RejectAll` to `Cr01BoundaryPlan::Skip` BEFORE calling `plan_edge_table_range()` (`search.rs:5982–5984, 6022–6027, 6478–6479`)! Else `FlatEdgeTable` sieve (1 wave).
///   4. Data frame scan (`!surviving_cids.is_empty()`): `prepare_frame_chunk_groups` -> 1 wave (frames + optional trailing dict) -> `install_decoder_dict_from_framed` -> `scan_fetched_frames_parallel_static_cancellable`, collecting matched chunk IDs via `collect_set_bits` (strictly sorted ascending & deduped!).
///      - For `Long`: enforce `if w_matched_cids.len() > CR01_MAX_CANDIDATE_CIDS { return Done(None); }` (`search.rs:6813–6815`), then merge `w_boundary_cids` into `w_matched_cids`, `sort_unstable()`, `dedup()`, and emit `Cr01PackPlan::Long { cand_cids }`.
pub(crate) struct Cr01PackPlanStepper { ... }
impl fmt::Debug for Cr01PackPlanStepper { ... }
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
```

### Steps
1. In `crates/format/src/payload/pack.rs`, add the 6 thin `pub(crate)` methods on `ChunkPackReader` (`is_remote`, `retained_tail_start`, `inline_posting`, `read_pack_ranges_raw`, `install_trigram_section`, `install_edge_table`) and factor `scan_fetched_frames_parallel_static_cancellable` out of `scan_frames_parallel_static_cancellable` (`pack.rs:4411–4467`), having `scan_frames_parallel_static_cancellable` call it directly.
2. In `crates/format/src/payload/search.rs`, implement `PackSearchWave` and `Cr01PackPlanStepper` following the exact 4-wave (+ Wave 2.5 / Sub-waves 3a–3b) sequence above:
   - Store Long-needle `window` as `Range<usize>` byte indices into owned `needle: Vec<u8>` (keeping `'static + Send` with 0 copies).
   - Never hold `trigram_init` or `edge_table_init` across `step`/`feed` (always install via `pack.install_trigram_section` / `pack.install_edge_table`).
   - Enforce uniform misuse & state-transition safety:
     - `step()` is idempotent while awaiting `feed` (re-returns the pending `NeedRanges`), returns `Ok(PackSearchWave::Done)` when `Done`, returns `Err(FormatError::Corrupt { .. })` when `Failed`, and transitions via `std::mem::replace(..., Failed)` so any error (including `Cancelled`) leaves the stepper permanently `Failed`.
     - `feed()` when not awaiting restores state and returns `Err(FormatError::Corrupt { .. })`; mismatched `bufs.len()` or span byte lengths moves to `Failed` and returns `Err(FormatError::Corrupt { .. })`.
     - `into_result(self)` returns `None` if not `Done`.
   - Always check `pack.inline_posting()` before yielding `PB02` / `EB01` `NeedRanges` waves (preserving 0 extra GETs on inline-posting packs!).
   - In `prepare_cr01_pack_plan` (`search.rs:6661`): drive `Cr01PackPlanStepper` directly whenever `!pack.supports_parallel_local_reads() || read_threads <= 1` (calling `pack.read_pack_ranges_raw(&ranges)?` and `stepper.feed(bufs)?`, passing `coalesce_remote = pack.is_remote()`, `retained_tail_start = pack.retained_tail_start()`). When `pack.supports_parallel_local_reads() && read_threads > 1`, keep the existing local parallel Wave 4 path untouched (0 local regression, live non-test caller → 0 `dead_code`!).
3. Add a `#[cfg(all(test, not(target_arch = "wasm32")))]` compile-time `Send + 'static` assertion on `Cr01PackPlanStepper`.

### Tests
- `payload::search::tests::cr01_pack_plan_stepper_parity_and_exact_wave_counts`: drives `Cr01PackPlanStepper` directly over BOTH `SimulatedS3Reader` (cold tight-tail, warm-cache, and `inline_posting` packs) AND a counting local test reader (extending `EdgeCountingReader` to track `(gets, waves, edge_reads)` with configurable `supports_parallel_local_reads = false` and `true`, `read_threads = 1` and `4`):
  - On `SimulatedS3Reader`: asserts bit-for-bit identical `Option<Cr01PackPlan>` vs `prepare_cr01_pack_plan` AND explicit expected `(gets, waves, edge_reads)` bounds for every case below (not self-comparison alone!).
  - Against the local `supports_parallel_local_reads = true, read_threads = 4` `prepare_cr01_pack_plan` reference (non-tautological!): asserts bit-for-bit identical `Option<Cr01PackPlan>`, exact `gets` and `edge_reads` parity, and stepper `waves <=` legacy local `waves` (because legacy local `load_posting_buckets` and parallel Wave 4 issue per-bucket/per-frame `read_range` calls whereas the stepper batches each wave into one `read_ranges` call!).
  - Cases:
    1. Absent short needle (bloom reject → explicit `0` `PB02` / `0` frame GETs).
    2. Short needle with interior hit + `EB01` boundary candidates (cold remote: `0` `FlatEdgeTable` reads; warm remote: uses cached `FlatEdgeTable` with `0` extra GETs; local: sieves via `FlatEdgeTable`).
    3. Boundary `Fallback` cases:
       - `3a`: `3..=4 B` short needle (or a `5 B` needle present in `edge_blooms`, so `skip_boundary == false`) on a pack with `edge_table_len > 0` → returns `Ok(None)` with `0` boundary GETs on **both** remote and local (`search.rs:5964–5969`).
       - `3b`: `>= 6 B` short needle on a non-`EB01` pack with `edge_table_len > 0` (built by cloning an uncached `PackToc`, pre-seeding `toc.trigram_cache` with `TrigramSectionData { edge_posting: None, ..ts }`, and opening via `ChunkPackReader::open_with_toc`) → remote returns `Ok(None)` with `0` main-`PB02` boundary GETs; local falls through to main `PB02` → `FlatEdgeTable` sieve without merging waves (and short-circuits `RejectAll` before loading `FlatEdgeTable`).
    4. Long needle (`> 64 B`) on `EB01` pack (`0` `FlatEdgeTable` reads via `ep.min_middle_chunk_raw_len`) AND on non-`EB01` pack (same `trigram_cache` helper) with tiny chunk (Wave 2.5 `FlatEdgeTable` sound/unsound branches).
    5. Dict-compressed pack with uncached dict (`has_trailing_dict == true` coalesced in Wave 4).
    6. Mid-stepper `AtomicCancelFlag`, `step()` idempotency while awaiting `feed`, wrong `feed` length/count, sticky `Failed`, and privacy-safe `fmt::Debug` (never logs needle!).

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`refactor(format): extract Cr01PackPlanStepper and post-fetch pack frame scanner`

---

## Phase 2b.3 — Multi-MB `PackRowSearchStepper` (Remote/Staged Non-Parallel Path)

**Goal:** Implement owned `'static + Send` multi-MB `PackRowSearchStepper` factored directly out of `search_pack_rows_flat_multi_chunk_rows_with_threads` for the `!pack.supports_parallel_local_reads()` path, leaving all 4 local-parallel paths 100% untouched while guaranteeing exact GET counts, `<= 2` S3 waves on long single-chunk hits, and single-pass `RetainedPackChunks` retention.

### Edit
- `crates/format/src/payload/search.rs`

### Contracts

```rust
// crates/format/src/payload/search.rs — pure edge-table matcher factored out of `match_edge_pairs_for_window` (`search.rs:1941–2012`):
/// Called by `match_edge_pairs_for_window` (after `pack.read_edge_table_flat()?`), `PackRowSearchStepper` (Phase 2b.3),
/// and `Cr01ColEvalStepper` (Phase 2b.4). Zero I/O inside!
pub(crate) fn match_edge_pairs_with_table(
    edges: Arc<FlatEdgeTable>,
    distinct_pairs: Vec<(u32, u32)>,
    window: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<HashSet<(u32, u32), BuildHasherDefault<FastPairHasher>>, FormatError>;

// crates/format/src/payload/search.rs — Owned `'static + Send` Multi-MB PackRowSearchStepper:
// Drives the EXACT `!pack.supports_parallel_local_reads()` path of `search_pack_rows_flat_multi_chunk_rows_with_threads`
// (`search.rs:2324–2919`), merging `needed_bits`, `SameFrameSiblings::build_multi_flat`, Step-B `merged_pairs`,
// and unified long-needle frames across ALL surviving MBs in an RG into ONE pack read wave (single-MB callers pass 1-element `Vec`s!).
// Manual privacy-safe `fmt::Debug` (NEVER logs `needle` bytes!).
pub(crate) struct PackRowSearchStepper { ... }
impl fmt::Debug for PackRowSearchStepper { ... }
impl PackRowSearchStepper {
    #[allow(clippy::too_many_arguments)]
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
    /// Returns the result bitmaps when `Done`, or an empty `Vec` if not `Done`.
    pub(crate) fn into_bitmaps(self) -> Vec<Bitmap>;
}
```

### Exact Wave Sequence (Zero Extra GETs on Remote/Staged Readers!)
1. **Step 0 (0 I/O):**
   - Check `cancel` (`Err(Cancelled)`), validate `mb_refs.len() == mb_chunk_rows.len()` (`Corrupt`). If `mb_refs.is_empty()` → `Done(Vec::new())`.
   - **Empty needle (`self.needle.is_empty()`, `search.rs:2346–2359`):** Immediately build `out` with `out[m].set(r, true)` for every `&r` in `mb_chunk_rows[m]` with `r < mb_refs[m].len()` → `Done(out)` (0 I/O, skips `cid`/`no_edges` validation!).
   - If `total_chunk_rows == 0` (`search.rs:2361–2367`) → `Done(zero_bitmaps)`.
   - Otherwise run `collect_slice_step0` (preserving CPU-parallel Step 0 when `threads > 1 && !in_parallel_scope()`, `search.rs:2375–2450`) to build `needed_bits` / `any_pack_row` / `slice_has_multi_chunk` (validating `cid < pack_chunk_count` and `!(is_short_needle && no_edges && pack_refs > 1)`). If `!any_pack_row` → `Done(zero_bitmaps)`.
2. **Wave 1 (`TS03` short-circuit — strictly lazy!):**
   - Fix `postscript_can_short_circuit_needle` (`search.rs:4985`) by adding `if needle.len() < 3 { return false; }` right after `if ps.trigram_len == 0 { return false; }` so `< 3 B` needles NEVER load `TS03` even when `ps.edge_table_len == 0`!
   - Load `TS03` ONLY if `postscript_can_short_circuit_needle(pack.postscript(), &self.needle, self.case_insensitive)` is `true` (`3..=4 B` needles with `edge_table_len > 0` skip Wave 1 and load `TS03` in Wave S1!).
   - If `trigram_section_short_circuits_all(ps, ts, &needle, case_insensitive)`: check `if no_edges && any_multi_chunk { return Err(Corrupt); }` and return `Done(zero_bitmaps)` (0 extra GETs!).
3. **Short-Needle Branch (`is_short_needle`):**
   - **Wave S1 (`skip_boundary` + `filter_needed_bits_by_trigram`):**
     - Ensure `TS03` loaded when `trigram_len > 0 && (needle.len() >= 5 || !probes.is_empty())` (covers `3..=4 B` needles with edge tables!).
     - Compute `let mut skip_boundary = no_edges || (needle.len() >= 5 && trigram_len > 0 && pack_rejects_boundary_pigeonhole(ts.edge_blooms.as_ref(), &needle, case_insensitive));` (`search.rs:2504–2508`).
     - If `trigram_len > 0 && !probes.is_empty()`: check `pack_bloom_rejects_probes(ts, &probes)` (if true → `surviving_chunks = Vec::new()`, 0 `PB02` GETs); else if `ts.posting_meta` is `Some`, load main `PB02` buckets (`MAX_REMOTE_POSTING_PROBES = 8`, slicing `inline_posting` with 0 GETs or 1 coalesced wave) → `surviving_chunks`; else (`trigram_len == 0 || probes.is_empty() || ts.posting_meta.is_none()`) `surviving_chunks = collect_set_bits(&needed_bits)` (`search.rs:7162–7187`).
   - **Wave S2 (`build_boundary_pair_filter`):** Only when `!skip_boundary && any_multi_chunk && trigram_len > 0 && needle.len() >= 6 && ts.edge_posting.is_some()`:
     - Mirror `lookup_edge_posting_boundary` guards (`search.rs:5691–5725`): if `!ts.unindexed_frames.is_empty()` or `build_boundary_probe_splits(&needle, case_insensitive).is_empty()` → `Fallback` (`boundary_filter = None`, 0 `EB01` GETs); if any split has `left_bloom_absent && right_bloom_absent` → `Skip` (`skip_boundary = true`, `boundary_filter = None`, 0 `EB01` GETs!).
     - Otherwise load `EB01` buckets (`max_out_cids = 0`, `MAX_REMOTE_POSTING_PROBES = 8`, `inline_posting` or 1 coalesced wave, NEVER loads `FlatEdgeTable` or main `PB02` fallback!); if the evaluated result is `EdgePostingBoundary::Skip` (or `BoundaryPairFilter::RejectAll`), set `skip_boundary = true` and `boundary_filter = None`.
     - Early exit to `Done(zero_bitmaps)` if `surviving_chunks.is_empty() && (skip_boundary || !any_multi_chunk)`.
   - **Wave S3 (`scan_short_needle_step_a`):** If `!surviving_chunks.is_empty()`: `prepare_frame_chunk_groups` → 1 coalesced wave (frames + optional trailing dict) → `scan_fetched_frames_parallel_static_cancellable`, populating `matched_bits` and retaining matched chunks + `SameFrameSiblings::build_multi_flat` into `RetainedPackChunks` (via RAII `ReservedFrameChunks` so errors refund budget!). Early exit if `!any_matched && (skip_boundary || !any_multi_chunk)`.
   - **Scatter + Wave S4 (Step B `FlatEdgeTable`):** Build `out` and `merged_pairs` (preserving CPU-parallel Scatter when `threads > 1 && !in_parallel_scope()`, `search.rs:2572–2650`); if `need_boundary && !merged_pairs.is_empty()`, ensure `FlatEdgeTable` via `plan_edge_table_range` → 0 or 1 GET → `install_edge_table` → `match_edge_pairs_with_table` → `Done(out)`.
4. **Long-Needle Branch (`!is_short_needle`):**
   - **Wave L1 (`prepare_long_needle_posting_pruning`):** Ensure `TS03` loaded when `trigram_len > 0`; if `ts.posting_meta.is_some()`, combine BOTH `single_plan` (`MAX_REMOTE_POSTING_PROBES = 8`) AND `disjoint_probes` (`MAX_DISJOINT_REMOTE_PROBES = 16`) into ONE `prefetch_bids` list → `inline_posting` or 1 coalesced wave → `install_posting_buckets` → `surviving_single_cids` + `disjoint_probe`. Prune `multi_rows` via `multi_chunk_row_survives_disjoint_postings` (preserving CPU-parallel Disjoint-Pruning when `threads > 1 && !in_parallel_scope()`).
   - **Wave L2 (`scan_long_needle_unified_wave`):** Single-only (no budget check), multi-only (`pack.check_chunks_budget(&multi_cids, &mut 0, &mut 0)?`), or combined single+multi (`pack.check_chunks_budget(&multi_cids, &mut 0, &mut 0)?` on **`multi_cids` ONLY**, NEVER `combined_cids`, matching `search.rs:3918–3929`!) in ONE coalesced frame+dict wave (preserving `<= 2` S3 waves on long single-chunk hits!), scanning single chunks (+ `RetainedPackChunks`) and extracting `fetched_multi` in one pass → post-L2 scatter + `match_long_needle_chunk_iter` + `seq_cache` + `retain_matched_long_needle_chunks` → `Done(out)`.

### Steps
1. In `crates/format/src/payload/search.rs`:
   - Factor `match_edge_pairs_with_table` out of `match_edge_pairs_for_window` (`search.rs:1941–2012`), having `match_edge_pairs_for_window` call `pack.read_edge_table_flat()?` and delegate directly to it.
   - Add `if needle.len() < 3 { return false; }` at the top of `postscript_can_short_circuit_needle` (`search.rs:4993`).
   - Implement `PackRowSearchStepper` following the exact state transitions above (reusing Phase `2b.2`'s `PackSearchWave`, `ChunkPackReader::{inline_posting, install_trigram_section, install_edge_table, scan_fetched_frames_parallel_static_cancellable, read_pack_ranges_raw}`), enforcing the same uniform misuse & state-transition contract as `Cr01PackPlanStepper` (`step()` idempotent while awaiting `feed`, `Ok(Done)` in `Done`, `Err(Corrupt)` in `Failed`, `std::mem::replace(..., Failed)` on any error, `feed()` when not awaiting restores state & returns `Corrupt`, wrong `bufs` count/length moves to `Failed` & returns `Corrupt`).
2. In `search_pack_rows_flat_multi_chunk_rows_with_threads` (`search.rs:2324`): when `!pack.supports_parallel_local_reads()`, drive `PackRowSearchStepper` directly (`NeedRanges(r)` → `pack.read_pack_ranges_raw(&r)?` → `stepper.feed(bufs)?`, passing `coalesce_remote = pack.is_remote()`, `retained_tail_start = pack.retained_tail_start()`). Leave the `pack.supports_parallel_local_reads() == true` local parallel implementation 100% untouched!
3. Add a `#[cfg(all(test, not(target_arch = "wasm32")))]` compile-time `Send + 'static` assertion on `PackRowSearchStepper`.

### Tests
- `payload::search::tests::pack_row_search_stepper_parity_short_long_and_s3_wave_budgets`: compares `PackRowSearchStepper` (driven via `SimulatedS3Reader`) directly against local `supports_parallel_local_reads = true` `search_pack_rows_flat_multi_chunk_rows_with_threads` (non-tautological reference!) across:
  1. Short needle: empty needle (`0 GETs`, skips `cid` validation), cold miss (`0 GETs, 0 waves`), `< 3 B` on both `edge_table_len == 0` and `> 0` (`0 TS03 GETs`), `3..=4 B` (`TS03` in Wave S1), interior hit + `RetainedPackChunks` exact `used_bytes()` + same-frame sibling retention + tight cap, cross-chunk boundary hit (Step B `FlatEdgeTable` wave), `EB01` boundary reject (`0 FlatEdgeTable GETs`).
  2. Long needle (`> 64 B`): cold miss (`0 GETs`), single-only hit (`<= 2` S3 waves!), multi-only hit (disjoint posting pruning + `MAX_BATCH_DECODED_BYTES` rejection), mixed single + multi unified wave (1 frame wave total, budget checked on `multi_cids` only, `RetainedPackChunks` populated for both), dict-compressed pack with uncached dict (`has_trailing_dict`).
  3. Error & misuse paths: `mb_refs.len() != mb_chunk_rows.len()`, out-of-bounds `cid`, `no_edges` + multi-chunk row, mid-wave `AtomicCancelFlag`, `step()` idempotency while awaiting `feed`, wrong `feed` count/length, sticky `Failed`, and privacy-safe `fmt::Debug`.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`refactor(format): extract multi-MB PackRowSearchStepper for remote/staged pack search`

---

## Phase 2b.4 — `lookup_cached_rows_in_rg`, `InlineFastPathStepper`, & `Cr01ColEvalStepper`

**Goal:** Add zero-I/O `ChunkRowIndexCache::lookup_cached_rows_in_rg` (handling inline CR01 sections cleanly), share hoisted `Arc<Cr01PackPlan>` across multi-column `PayloadOrGroup`s, and implement owned `'static + Send` `InlineFastPathStepper` and 2-target `Cr01ColEvalStepper` driven unconditionally by `eval_inline_fast_path_blocks` and `eval_cr01_col_in_rg` with zero GET regressions and full 1-RTT `SplitInline` preservation.

### Edit
- `crates/format/src/reader/meta.rs`
- `crates/format/src/reader/eval.rs`

### Contracts

```rust
// crates/format/src/reader/meta.rs — zero-I/O cached/inline CR01 lookup (delegated to by `lookup_rows_in_rg`!):
impl ChunkRowIndexCache {
    /// Decodes any uncached buckets from `self.inline_section` (0 I/O) and looks up sorted deduped
    /// RG-relative row indices in `rg_first_row..rg_end_row` from `self.buckets` for `(pack_idx, cids)`.
    /// Called by BOTH `lookup_rows_in_rg` (after fetching missing non-inline buckets) AND `Cr01ColEvalStepper` Wave 3!
    pub(crate) fn lookup_cached_rows_in_rg(
        &self,
        pack_idx: u16,
        cids: &[u32],
        rg_first_row: u32,
        rg_end_row: u32,
    ) -> Result<Vec<u32>, FormatError>;
}
```

```rust
// crates/format/src/reader/eval.rs — Owned `'static + Send` InlineFastPathStepper & Cr01ColEvalStepper:

#[derive(Debug)]
pub(crate) enum CetraRangesWave {
    NeedCetraRanges(Vec<Range<u64>>),
    Done,
}

/// Owned `'static + Send` 0-to-2-sub-wave stepper factored directly out of `eval_inline_fast_path_blocks` (`eval.rs:1957–2266`).
/// Borrows `&CetraReader` (for `caches.narrow_trigrams` bloom pruning!) ONLY inside `new(...)` so the stepper holds zero borrows!
/// Sub-wave 1a: missing full blocks (`full_blks` = ancestor headers + monolithic payload blocks), exact sorted/deduped when
///   `exact_cetra_reads == true` else `plan_coalesced_blocks(..., coalesce_remote, cetra_retained_tail_start)`.
/// Sub-wave 1b: missing `SplitInline` partial prefix ranges (`blk.offset..prefix_end`), ALWAYS exact sorted/deduped
///   (NEVER gap-coalesced -> preserves 1-RTT `SplitInline` partial reads!).
/// Manual privacy-safe `fmt::Debug` (NEVER logs `needle` bytes!).
pub(crate) struct InlineFastPathStepper { ... }
impl fmt::Debug for InlineFastPathStepper { ... }
impl InlineFastPathStepper {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        reader: &CetraReader,
        rg_idx: usize,
        needle: Vec<u8>,
        case_insensitive: bool,
        pack_chunk_counts: Vec<usize>,
        pack_has_edges: Vec<bool>,
        read_block: BlockCacheReader,
        threads: usize,
        tasks: Vec<(usize, usize, usize, usize, BlockEntry, Bitmap)>,
        coalesce_remote: bool,
        exact_cetra_reads: bool,
        cetra_retained_tail_start: Option<u64>,
    ) -> Result<Self, FormatError>;
    pub(crate) fn step(
        &mut self,
        reader: &CetraReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<CetraRangesWave, FormatError>;
    pub(crate) fn feed(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError>;
    pub(crate) fn into_result(self) -> (Vec<(usize, Bitmap)>, BlockCacheReader);
}

/// 2-target wave enum returned by [`Cr01ColEvalStepper::step`].
#[derive(Debug)]
pub(crate) enum Cr01ColEvalWave {
    NeedCetraRanges(Vec<Range<u64>>),
    NeedPackRanges(Vec<Range<u64>>),
    Done,
}

/// Owned `'static + Send` 5-site wave driver factored directly out of `eval_cr01_col_in_rg` (`eval.rs:1508–1954`).
/// Shares `cr01_plan: Arc<Cr01PackPlan>` across multi-column `PayloadOrGroup`s with zero cloning!
/// Manual privacy-safe `fmt::Debug` (NEVER logs `needle` bytes!).
/// Exact 5-site wave sequence (0 extra GETs vs today!):
///   Site 1 (`.cetra`, 0–2 sub-waves): drives `InlineFastPathStepper` for `BLOCK_FLAG_NO_INLINE_PAYLOADS == 0` MBs;
///     applies hits; early `Done` if all `remaining` are zero OR `!needs_cr01` (0 `PayloadRefs` reads!).
///   Site 2 (`.cetra`, 0–1 GET): `meta.plan_chunk_row_index_header(cidx)?` (`NoIndex` -> `Corrupt`, `Ready` -> 0 GETs,
///     `Fetch(range)` -> `NeedCetraRanges` -> `meta.install_chunk_row_index_header`).
///   Site 3 (`.cetra`, 0–2 waves Short / 0–1 wave Long):
///     - Always guard `if !cids.is_empty() && self.rg_first_row < self.rg_end_row` BEFORE calling `plan_missing_bucket_ranges` (empty RGs issue 0 bucket fetches!).
///     - Short: FIRST `matched_cids` (`plan_missing_bucket_ranges` -> exact if `exact_cetra_reads` else `plan_coalesced_blocks(..., cetra_coalesce_remote, None)`
///       -> `install_fetched_buckets` -> `lookup_cached_rows_in_rg` -> apply direct hits); ONLY IF `Cr01BoundaryPlan::Candidates`
///       AND some MB still has non-zero `remaining`, run a SEPARATE second lookup for `cand_cids` (NEVER merge with `matched_cids`!).
///     - Long: `cand_cids` (`plan_missing_bucket_ranges` -> fetch/install -> `lookup_cached_rows_in_rg`).
///   Site 4 (`.cetra`, 0–1 wave): if `!cand_masks.is_empty()`, fetch missing candidate `PayloadRefs` + `ancestor_headers`
///     (preserving all existing `primary` entries in `BlockCacheReader::Map` across Site 1 & Site 4!) and decode candidate rows.
///   Site 5 (`.ctpk` pack, 0–1 wave):
///     - Short boundary (`!distinct_pairs.is_empty()`): `pack.plan_edge_table_range` -> `NeedPackRanges` if `Some` -> `pack.install_edge_table` -> `match_edge_pairs_with_table`.
///     - Long (`!unique_cids.is_empty()`): `pack.check_chunks_budget(&unique_cids, &mut 0, &mut 0)?` -> `pack.prepare_frame_chunk_groups(&unique_cids)?`
///       -> coalesced (`pack_coalesce_remote && ranges.len() > 1`) or exact `NeedPackRanges` -> unpack + optional `install_decoder_dict_from_framed`
///       -> `decompress_frame_chunks_as_bytes` -> `NeedleMatcher` / `match_long_needle_chunk_iter` + `seq_cache`.
pub(crate) struct Cr01ColEvalStepper { ... }
impl fmt::Debug for Cr01ColEvalStepper { ... }
impl Cr01ColEvalStepper {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        reader: &CetraReader,
        rg_idx: usize,
        cidx: usize,
        needle: Vec<u8>,
        case_insensitive: bool,
        cr01_plan: Arc<Cr01PackPlan>,
        pack_chunk_count: usize,
        pack_has_edges: bool,
        read_block: BlockCacheReader,
        /// `(pos, mb_idx, mb_row_count, remaining_mask)` for active MBs not already decoded in `decoded_p1`.
        surviving_mbs: Vec<(usize, usize, usize, Bitmap)>,
        threads: usize,
        cetra_coalesce_remote: bool,
        pack_coalesce_remote: bool,
        exact_cetra_reads: bool,
        cetra_retained_tail_start: Option<u64>,
        pack_retained_tail_start: Option<u64>,
    ) -> Result<Self, FormatError>;
    pub(crate) fn step(
        &mut self,
        reader: &CetraReader,
        pack: &ChunkPackReader,
        cancel: Option<&Arc<dyn CancelFlag>>,
    ) -> Result<Cr01ColEvalWave, FormatError>;
    pub(crate) fn feed_cetra(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError>;
    pub(crate) fn feed_pack(&mut self, bufs: Vec<Bytes>) -> Result<(), FormatError>;
    /// Returns `(pos, matched_mask)` for every MB with hits (or an empty `Vec` if not `Done`).
    pub(crate) fn into_hits(self) -> Vec<(usize, Bitmap)>;
}
```

### Steps
1. In `crates/format/src/reader/meta.rs`:
   - Extract `pub(crate) fn lookup_cached_rows_in_rg(&self, pack_idx: u16, cids: &[u32], rg_first_row: u32, rg_end_row: u32) -> Result<Vec<u32>, FormatError>` from `ChunkRowIndexCache::lookup_rows_in_rg` (`meta.rs:195–295`), handling `self.inline_section` decoding into `self.buckets` + sorted deduped row lookup, and delegate `lookup_rows_in_rg` to it (zero duplication!).
   - Gate BOTH `ChunkRowIndexCache::lookup_rows_in_rg` (`meta.rs:195`) AND `CetraFileMeta::chunk_row_index` (`meta.rs:1429`) with `#[cfg(test)]`, because `eval_cr01_col_in_rg` was their only non-test caller — gating keeps all existing unit tests compiling while keeping `--no-default-features --lib -D warnings` free of `dead_code` warnings!
2. In `crates/format/src/reader/eval.rs`:
   - Implement `CetraRangesWave` and `InlineFastPathStepper` following the exact Sub-wave 1a (`full_blks`) + Sub-wave 1b (exact `SplitInline` `partial_ranges`) logic above:
     - `InlineFastPathStepper::new` ONLY plans ranges (including `narrow_trigrams` bloom pruning) and NEVER eagerly runs `eval_inline_fast_path_item` — even for 0-I/O `BlockCacheReader::Slice` tasks, evaluation runs inside `step(reader, cancel)` AFTER checking `cancel` (`eval.rs:5985` expects `Err(Cancelled)` on an already-cancelled empty `Slice`!).
     - Enforce the uniform misuse & sticky-`Failed` contract (`step()` idempotent while awaiting `feed`, `Ok(Done)` in `Done`, `Err(Corrupt)` in `Failed`, `std::mem::replace(..., Failed)` on any error, `feed()` when not awaiting restores state & returns `Corrupt`, wrong `bufs` count/length moves to `Failed` & returns `Corrupt`, `into_result()` returns `(Vec::new(), read_block)` if not `Done`).
     - Drive `InlineFastPathStepper` unconditionally inside `eval_inline_fast_path_blocks` (`eval.rs:1957`, passing `coalesce_remote = self.reader.is_remote()`, `exact_cetra_reads = self.staged_exact_reads`, `cetra_retained_tail_start = self.retained_tail_start`).
   - Update `eval_phase1_mbs_batched_payload` (`eval.rs:734, 771`) to store `Arc<Cr01PackPlan>` and update `eval_cr01_col_in_rg` (`eval.rs:1508`) to accept `&Arc<Cr01PackPlan>` (cloning the `Arc` into `Cr01ColEvalStepper`).
   - Implement `Cr01ColEvalWave` and `Cr01ColEvalStepper` following the exact 5-site sequence above:
     - Index internal `remaining`/`matched`/`mb_spans` by dense `slot_idx` (`0..surviving_mbs.len()`) and map back to each item's sparse caller-provided `pos` in `into_hits()`.
     - Model Site 1 delegation with distinct `RunInline(InlineFastPathStepper)` vs `AwaitInlineCetra(InlineFastPathStepper)` states so calling `feed_cetra` before `step()` has yielded `NeedCetraRanges` restores state and returns `Err(FormatError::Corrupt { .. })` instead of poisoning the stepper!
     - Enforce the uniform misuse & sticky-`Failed` contract across both targets (calling `feed_cetra` while awaiting pack ranges or `feed_pack` while awaiting cetra ranges restores state and returns `Err(FormatError::Corrupt { .. })`; wrong `bufs` count/length moves to sticky `Failed` & returns `Err(FormatError::Corrupt { .. })`; `step()` is idempotent while awaiting either target, returns `Ok(Done)` in `Done`, and `Err(Corrupt)` in `Failed`).
     - Drive `Cr01ColEvalStepper` unconditionally inside `eval_cr01_col_in_rg` (`NeedCetraRanges(r)` → `self.reader.read_ranges(&r)?` → `feed_cetra`; `NeedPackRanges(r)` → `pack.read_pack_ranges_raw(&r)?` → `feed_pack`, passing `cetra_coalesce_remote = self.reader.is_remote()`, `pack_coalesce_remote = pack.is_remote()`, `exact_cetra_reads = self.staged_exact_reads`, `cetra_retained_tail_start = self.retained_tail_start`, `pack_retained_tail_start = pack.retained_tail_start()`).
   - Ensure `BlockCacheReader::Map` updates in Site 1 and Site 4 preserve all existing `primary` entries so Site 4 never drops blocks installed in Site 1!
3. Add `#[cfg(all(test, not(target_arch = "wasm32")))]` compile-time `Send + 'static` assertions on `InlineFastPathStepper` and `Cr01ColEvalStepper`.

### Tests
- `reader::eval::tests::cr01_col_eval_stepper_waves_split_inline_and_multi_target_parity`: drives `Cr01ColEvalStepper` directly with a recording `.cetra` reader and a recording `.ctpk` reader (`is_remote = true`, `exact_cetra_reads = true` and `false`), verifying exact hit bitmaps AND exact emitted byte ranges across:
  1. `SplitInline` inline-only hit: asserts ONLY `blk.offset..prefix_end` is requested on `.cetra` (never full block!), 0 `.ctpk` reads, and early exit before `CR01` header when all rows match inline.
  2. Non-inline `CR01` header (`Cr01HeaderPlan::Fetch`) + non-inline `CR01` buckets (`exact_cetra_reads = true` exact ranges vs `false` coalesced) + `Short` direct hit (0 `PayloadRefs` block reads, 0 `.ctpk` reads, and verifying `cand_cids` buckets are NOT fetched when `matched_cids` resolves all remaining rows!).
  3. `Short` boundary hit on nested struct/list payload column (ancestor headers in Site 4!) + `NeedPackRanges` for `FlatEdgeTable` in Site 5.
  4. `Long` needle hit: `cand_cids` CR01 lookup → Site 4 `decode_cand_blocks` → Site 5 `NeedPackRanges` for frames (+ trailing dict on dict-compressed pack) → exact multi-chunk reconstruction match, plus `MAX_BATCH_DECODED_BYTES` budget rejection.
  5. `narrow_trigrams` bloom pruning in `InlineFastPathStepper`: asserts 0 `.cetra` ranges requested when bloom rejects.
  6. Mid-stepper `AtomicCancelFlag`, `step()` idempotency while awaiting either target, cross-target misuse (`feed_cetra` when awaiting pack, `feed_pack` when awaiting cetra), wrong `feed_*` count/length, sticky `Failed`, and privacy-safe `fmt::Debug` (never logs needle!).
- Verify ALL existing read-counting tests in `reader/eval.rs` (`cr01_inline_header_and_split_inline_s3_1_rtt_and_partial_read`, `eval.rs:6273`, `eval.rs:6486`, `eval.rs:5985`, `eval.rs:6633`) and `reader/tests.rs` (`staged_exact_reads_lookup_rows_in_rg_is_exact`) pass unchanged!

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`refactor(format): extract InlineFastPathStepper, Cr01ColEvalStepper, and lookup_cached_rows_in_rg`
