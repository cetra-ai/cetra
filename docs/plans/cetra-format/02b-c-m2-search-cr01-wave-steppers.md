# Milestone 2b-c Plan — `'static + Send` Search & `CR01` Wave Steppers

## Summary

This plan implements **Milestone 2b-c** of the Cetra format (`cetra-format`) roadmap (`docs/plans/cetra-format/00-design.md` § 6) directly on top of the compiled Milestone 2b-b (`cf/m2b-pack-machines-and-steppers`, `b69a030`) `plan_*` / `install_*` / `finish_*` helpers. In 3 focused, sequential phases (`2b-c.1`–`2b-c.3`), it composes the 4 owned `'static + Send` wave steppers directly from M2b-b's verified pure helpers:
1. Thin `ChunkPackReader` stepper accessors + `PackSearchWave` + `'static + Send` `Cr01PackPlanStepper` driven by `prepare_cr01_pack_plan` when `!pack.supports_parallel_local_reads() || read_threads <= 1` (preserving local parallel Wave 4 and exact local single-threaded `EB01` → `FlatEdgeTable` parity),
2. The `< 3 B` guard in `postscript_can_short_circuit_needle` + `'static + Send` multi-MB `PackRowSearchStepper` driven by `search_pack_rows_flat_multi_chunk_rows_with_threads` when `!pack.supports_parallel_local_reads()` (leaving all local-parallel paths untouched and preserving `<= 2` S3 waves on long single-chunk hits + `RetainedPackChunks`), and
3. `'static + Send` `InlineFastPathStepper` and 2-target `Cr01ColEvalStepper` driven unconditionally by `eval_inline_fast_path_blocks` and `eval_cr01_col_in_rg` (gating now-test-only `ChunkRowIndexCache::lookup_rows_in_rg` & `CetraFileMeta::chunk_row_index` under `#[cfg(test)]` and preserving 1-RTT `SplitInline` partial prefix reads).

Milestone 2b-c stops right after `2b-c.3` so `rustc`, `just lint`, `just check-format-wasm`, `just check-format-msrv`, and all existing read-counting and parallelism tests verify the 4 compiled steppers before **Milestone 2c** (`StagedRangeReader`, `TakeRowsMachine`, `ScanMachine`, `AsyncCetraReader`, `object_store`/`hf://`) is planned.

## Prerequisites

- Milestone 2b-b is committed (`b69a030`) on branch `cf/m2b-pack-machines-and-steppers` in worktree `.claude/worktrees/cf-m2b` and passing all 6 checks (`cargo fmt`, `just lint`, `cargo nextest run -p cetra-format`, `just check-format-boundary`, `just check-format-msrv`, `just check-format-wasm`).
- Continue in `.claude/worktrees/cf-m2b` on `cf/m2b-pack-machines-and-steppers` (or a fresh branch cut from `b69a030`; never edit `main` directly).
- No new dependencies are added in Milestone 2b-c.

## Read First

- `docs/plans/cetra-format/00-design.md` (§ 2.4, § 3 `D-CF-8`, § 4 Invariants & Gates, § 6 Milestone 2b-b / 2b-c / 2c / 2d)
- `AGENTS.md` (no compatibility shims, no placeholders, no `unwrap()`/`expect()` outside tests without invariant comment, `unsafe_code = "deny"`, privacy-safe `Debug`/logs/errors)
- `crates/format/src/payload/pack.rs` (`ChunkPackReader`, `PreparedFrameGroups`, `PackCoalescedPlan`, `PostingBucketPlan`, `EdgePostingBucketPlan`, `plan_pack_coalesced_ranges`, `unpack_pack_coalesced_ranges`, `install_trigram_section_for_toc`, `decompress_fetched_frame_groups_as_bytes_with_toc`, `ChunkPackReader::{check_chunks_budget, prepare_frame_chunk_groups, install_decoder_dict_from_framed, scan_fetched_frames_parallel_static_cancellable, plan_posting_bucket_ranges, install_posting_buckets, plan_edge_posting_bucket_ranges, install_edge_posting_buckets, plan_trigram_range, plan_edge_table_range, install_edge_table_locked, edge_table_is_cached}`)
- `crates/format/src/payload/search.rs` (`select_best_short_window_with_trigram`, `tiny_middle_sound_without_edge_table`, `EdgePostingBoundaryPlan`, `plan_edge_posting_boundary`, `EdgePostingBucketsEval`, `eval_edge_posting_boundary_buckets`, `finish_edge_posting_boundary`, `MainPb02BoundaryPlan`, `plan_main_pb02_boundary_filter`, `finish_main_pb02_boundary_filter`, `precheck_sieve_boundary_filter`, `sieve_boundary_filter_with_loaded_edge_table`, `scan_short_needle_fetched_frames`, `match_edge_pairs_with_table`, `postscript_can_short_circuit_needle`, `prepare_cr01_pack_plan`, `NeededBitsTrigramPlan`, `plan_needed_bits_trigram_postings`, `finish_needed_bits_trigram_postings`, `LongNeedlePostingPlan`, `plan_long_needle_posting_pruning`, `finish_long_needle_posting_pruning`, `LongNeedleUnifiedPlan`, `plan_long_needle_unified_wave_cids`, `scan_long_needle_unified_fetched_frames`, `extract_fetched_chunks_for_long_needle`, `search_pack_rows_flat_multi_chunk_rows_with_threads`)
- `crates/format/src/reader/plan.rs` (`plan_coalesced_blocks`, `unpack_coalesced_blocks`, `plan_exact_blocks`, `unpack_exact_blocks`)
- `crates/format/src/reader/meta.rs` (`MissingBucketRanges`, `Cr01HeaderPlan`, `ChunkRowIndexCache::{plan_missing_bucket_ranges, install_fetched_bucket_map, lookup_cached_rows_in_rg, lookup_rows_in_rg}`, `CetraFileMeta::{plan_chunk_row_index_header, install_chunk_row_index_header, chunk_row_index}`)
- `crates/format/src/reader/eval.rs` (`BlocksOnDemandPlan`, `plan_missing_blocks_on_demand`, `install_blocks_on_demand`, `InlineFastPathPlan`, `CetraReader::plan_inline_fast_path_blocks`, `unpack_split_inline_prefixes`, `finish_inline_fast_path_blocks`, `eval_inline_fast_path_blocks`, `Cr01CandItem`, `Cr01DecodedBlock`, `Cr01DecodedRow`, `Cr01DecodedRows`, `apply_cr01_hit_rows`, `collect_cr01_cand_masks`, `collect_cr01_cand_blocks`, `decode_cr01_cand_blocks`, `collect_cr01_short_boundary_pairs`, `collect_cr01_long_chunk_ids`, `match_cr01_long_needle_rows`, `eval_cr01_col_in_rg`)

## What It Is, and What It Is Not

- **What works when Milestone 2b-c is done:**
  - All 4 owned `'static + Send` wave steppers (`Cr01PackPlanStepper`, `PackRowSearchStepper`, `InlineFastPathStepper`, `Cr01ColEvalStepper`) are compiled, driven directly by the existing sync paths (zero `dead_code` on native and `wasm32 --no-default-features --lib` under `-D warnings`), implement manual privacy-safe `fmt::Debug`, enforce uniform idempotent/misuse/sticky-`Failed` contracts, and pass every existing read-counting, 1-RTT `SplitInline`, and local-parallelism test unchanged.
  - `< 3 B` needles on packs with `edge_table_len == 0` no longer waste a `TS03` read (`postscript_can_short_circuit_needle`).
- **What is out of scope (deferred to later milestones):**
  - `StagedRangeReader`, `StagedPackResolver`, `IoTarget`, `ScanStep`, `TakeRowsMachine`, `ScanMachine`, `drive_take_sync`/`drive_scan_sync`, `AsyncRangeReader`/`AsyncCetraReader`, optional `object_store`/`hf://` → **Milestone 2c** (planned directly against the compiled M2b-c steppers).
  - Optional `arrow` feature (`RecordBatch` API) and wire format `v1` freeze → **Milestone 2d**.
  - Miri UB pass across `cetra-format` → **Deferred until after all milestones** per user instruction.

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D-CF-3** | `cetra-format` stays `Apache-2.0`, `publish = true`, MSRV `1.88`, zero workspace deps. |
| **D-CF-8** | Pure-sync Sans-I/O wave steppers drive sync, async `Send`, and `wasm32` `!Send` callers with zero `block_on` and zero `MutexGuard` held across yields. |
| **User Miri** | Skip Miri during Milestone 2b-c implementation/gates; Miri runs once after all milestones are implemented. |

## Versions

No new dependencies are added in Milestone 2b-c.

## Phase Dependency Graph

```text
Phase 2b-c.1 (ChunkPackReader stepper accessors, PackSearchWave, & Cr01PackPlanStepper — `payload/{pack,search}.rs`)
   │
   ▼
Phase 2b-c.2 (postscript `< 3 B` guard & multi-MB PackRowSearchStepper — `payload/search.rs`)
   │
   ▼
Phase 2b-c.3 (InlineFastPathStepper, 2-target Cr01ColEvalStepper, & test-only CR01 gates — `reader/{meta,eval}.rs`)
```

All 3 phases run sequentially one at a time in the milestone worktree (each ends with all 6 checks green and one commit).

---

## Uniform Stepper Contract (Applies to All 4 Steppers)

Every stepper in Milestone 2b-c (`Cr01PackPlanStepper`, `PackRowSearchStepper`, `InlineFastPathStepper`, `Cr01ColEvalStepper`) enforces these exact invariants:
1. **`Send + 'static` (on native) and zero held locks across yields:** No borrows, no `MutexGuard` held across `step`/`feed`, verified by a `#[cfg(all(test, not(target_arch = "wasm32")))]` compile-time `assert_send_static` test.
2. **Privacy-safe manual `fmt::Debug`:** Logs only state name, counts, and booleans/lengths — NEVER `needle` bytes or payload bytes.
3. **Idempotent `step()`, sticky `Failed`, non-destructive misuse:**
   - Calling `step(...)` while awaiting `feed*` re-returns the pending `Need*Ranges` wave immediately (before checking `cancel` and without re-running work).
   - Calling `step(...)` in `Done` returns `Ok(Done)`; calling `step(...)` in `Failed` returns `Err(FormatError::Corrupt { .. })`.
   - Any error during `step(...)` (including `FormatError::Cancelled`) transitions state via `std::mem::replace(..., Failed)` so the stepper is permanently `Failed`.
   - Calling `feed*` when not awaiting that target restores the previous state and returns `Err(FormatError::Corrupt { .. })` (never poisons a valid state!).
   - Calling `feed*` with wrong `bufs.len()` or wrong per-range byte length moves permanently to `Failed` and returns `Err(FormatError::Corrupt { .. })`.
   - `into_result(self)` / `into_bitmaps(self)` / `into_hits(self)` return `None` / empty `Vec` if not `Done` (`InlineFastPathStepper::into_result` returns `(Vec::new(), self.read_block)` if not `Done`).
4. **Shared pack-wave helper in `payload/search.rs` (private `PendingPackWave`):**
   - Given raw `ranges: Vec<Range<u64>>`, `coalesce_remote: bool`, `retained_tail_start: Option<u64>`:
     - If `ranges.is_empty()` → resolve immediately to `Vec::new()` without yielding `NeedRanges(vec![])`.
     - Validate `r.start <= r.end` for every range upfront (`Corrupt` on inverted range, symmetric across coalesced and non-coalesced paths!).
     - If `coalesce_remote && ranges.len() > 1`, computes `plan = plan_pack_coalesced_ranges(&ranges, retained_tail_start)?` (0 wire spans if `plan.spans.is_empty()` → resolves immediately without yielding `NeedRanges(vec![])`, else yields `plan.spans.clone()` and unpacks via `unpack_pack_coalesced_ranges(&ranges, &plan, bufs)?` in `feed`).
     - Otherwise yields `ranges.clone()` and validates `bufs.len() == ranges.len()` and `r.end.checked_sub(r.start) == Some(buf.len() as u64)` in `feed`.
   - Reused by `Cr01PackPlanStepper` (`2b-c.1`) and `PackRowSearchStepper` (`2b-c.2`) with zero duplication.
5. **Enum size discipline (`clippy::large_enum_variant` under `-D warnings`):** Box large awaiting/resume payloads (e.g. `RunInline(Box<InlineFastPathStepper>)`, `AwaitInlineCetra(Box<InlineFastPathStepper>)`, or boxed `EdgePostingBucketPlan` payloads) and keep shared stepper fields (`needle`, `surviving_cids`, etc.) on the outer struct rather than duplicated across enum variants.

---

## Phase 2b-c.1 — `ChunkPackReader` Stepper Accessors, `PackSearchWave`, & `Cr01PackPlanStepper`

**Goal:** Add the 6 thin `pub(crate)` stepper accessors on `ChunkPackReader` and implement owned `'static + Send` `Cr01PackPlanStepper` composed directly from M2b-b's compiled helpers, driven by `prepare_cr01_pack_plan` when `!pack.supports_parallel_local_reads() || read_threads <= 1`.

### Edit
- `crates/format/src/payload/pack.rs`
- `crates/format/src/payload/search.rs`

### Contracts

```rust
// crates/format/src/payload/pack.rs — 6 thin pub(crate) stepper accessors (all live in Phase 2b-c.1!):
impl ChunkPackReader {
    pub(crate) fn is_remote(&self) -> bool;
    pub(crate) fn retained_tail_start(&self) -> Option<u64>;
    pub(crate) fn inline_posting(&self) -> Option<&Bytes>;
    pub(crate) fn read_pack_ranges_raw(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError>;
    /// Delegates to `install_trigram_section_for_toc(&self.toc, self.inline_trigram.as_deref(), fetched)`
    /// (fast-paths `trigram_cache.get()`, locks `trigram_init` briefly ONLY during install, never across yields).
    pub(crate) fn install_trigram_section(
        &self,
        fetched: Option<&[u8]>,
    ) -> Result<&TrigramSectionData, FormatError>;
    /// Fast-paths `edge_table_cache.get()`, then locks `edge_table_init` briefly ONLY during install and delegates
    /// to `install_edge_table_locked`.
    pub(crate) fn install_edge_table(
        &self,
        fetched: Option<Bytes>,
    ) -> Result<Arc<FlatEdgeTable>, FormatError>;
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

/// Owned `'static + Send` multi-step wave driver composing M2b-b's compiled helpers for `prepare_cr01_pack_plan`.
/// Manual privacy-safe `fmt::Debug` (NEVER logs `needle` bytes!).
/// Explicit `coalesce_remote: bool` and `retained_tail_start: Option<u64>` so M2c's `ScanMachine` (whose pack
/// `StagedRangeReader` has `is_remote = false`) still coalesces emitted pack `NeedRanges` using the real remote flag!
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

### Exact Wave Sequence (Composing M2b-b Helpers Directly — 0 Extra GETs!)
All 5 local-vs-remote decisions query `pack.supports_parallel_local_reads()` dynamically (NOT `self.coalesce_remote`!), because `prepare_cr01_pack_plan` drives `Cr01PackPlanStepper` for local single-threaded (`supports_parallel_local_reads() == true && read_threads <= 1`) as well as remote readers. Check `cancel` (`Err(Cancelled)`) on every non-awaiting working-state entry in `Cr01PackPlanStepper::step` (never on `Done`, `Failed`, or `Await*`, preserving idempotency and guaranteeing immediate cancellation between any two waves!):

1. **Wave 1 (`TS03`):**
   - Check `cancel` (`Err(Cancelled)`). If `self.needle.is_empty() || pack.toc().postscript.trigram_len == 0` → `Done(None)`.
   - Call `pack.plan_trigram_range()?`: if `Some(range)` → yield `NeedRanges(vec![range])`, then on next `step` call `pack.install_trigram_section(Some(&bytes))?`; if `None` → call `pack.install_trigram_section(None)?`.
   - If `ts.posting_meta.is_none() || !ts.unindexed_frames.is_empty()` → `Done(None)`.
   - Compute `is_short = max_haystack_match_bytes(&self.needle, self.case_insensitive) <= MAX_EDGE_NEEDLE_LEN`.
   - For `Long`: call `select_best_short_window_with_trigram(Some(ts), &self.needle, self.case_insensitive)` → if `None`, `Done(None)`; store owned `window_range: Range<usize>` (or owned `active_needle: Vec<u8>`, `<= 64 B`) so the stepper remains `'static + Send`.
   - Extract `probes = extract_needle_trigram_probes(active_needle, self.case_insensitive)` → if `probes.is_empty()`, `Done(None)`.
2. **Wave 2 (Main `PB02` buckets):**
   - If `pack_bloom_rejects_probes(ts, &probes)` → `surviving_cids = Vec::new()` (0 GETs!).
   - Else select probes using `max_probes = if pack.supports_parallel_local_reads() { MAX_LOCAL_POSTING_PROBES } else { MAX_REMOTE_POSTING_PROBES }`, compute `bids = posting_bucket_ids_for_probes(meta, &exact, &disj)`. If `bids.is_empty()`, `intersection = PostingIntersection::All`; else call `pack.plan_posting_bucket_ranges(ts, &bids)?`:
     - If `plan.missing.is_empty()` → `pack.install_posting_buckets(plan, Vec::new())?`.
     - Else if `let Some(inline) = pack.inline_posting()` → slice each `m.rel` (`OOB -> Corrupt { reason: "inline posting bucket out of bounds" }`) and call `pack.install_posting_buckets(plan, fetched)?` (0 GETs!).
     - Else yield via `PendingPackWave` → `pack.install_posting_buckets(plan, fetched)?`.
   - Compute `intersect_from_bucket_slice(pack.toc(), meta, &bids, &buckets, &exact, &disj)?` → `expand_posting_intersection_cids(..., CR01_MAX_PB02_SURVIVING_CIDS)` → if `None`, `Done(None)`.
3. **Wave 2.5 (Long-only `tiny_middle_sound`):**
   - Call `tiny_middle_sound_without_edge_table(ts, no_edges, pack.toc().min_chunk_raw_len as usize, w_max_match)`:
     - `Some(true)` → continue (0 GETs!).
     - `Some(false)` → `Done(None)` (0 GETs!).
     - `None` → load `FlatEdgeTable` (`pack.plan_edge_table_range()?` → 0 or 1 GET → `pack.install_edge_table(...)`), check `edge_table.min_middle_chunk_raw_len() as usize >= w_max_match` → if `false`, `Done(None)`.
4. **Wave 3 (`resolve_cr01_boundary_plan` — conditional multi-sub-wave, NEVER merges `EB01` and fallback `PB02`!):**
   - **Pre-gate:** `let skip_boundary = no_edges || (active_needle.len() >= 5 && pack_rejects_boundary_pigeonhole(ts.edge_blooms.as_ref(), active_needle, self.case_insensitive));` → if `true`, `boundary = Cr01BoundaryPlan::Skip` (0 GETs!).
   - **Sub-wave 3a (`ts.edge_posting` is `Some(ep)`):**
     - Call `plan_edge_posting_boundary(pack.postscript(), ts, ep, active_needle, self.case_insensitive, pack.supports_parallel_local_reads())`:
       - `Skip` → `boundary = Cr01BoundaryPlan::Skip`.
       - `Fallback` → jump to Sub-wave 3b.
       - `NeedBuckets { probe_splits, split_plans, tail_bids, head_bids }`: call `pack.plan_edge_posting_bucket_ranges(ts, &tail_bids, &head_bids)?`; resolve `plan.missing` via `plan.missing.is_empty()` / `pack.inline_posting()` (0 GETs!) / `PendingPackWave` → `pack.install_edge_posting_buckets(plan, fetched)?` → `eval_edge_posting_boundary_buckets(...)`:
         - `Skip` → `boundary = Cr01BoundaryPlan::Skip`.
         - `Fallback` → jump to Sub-wave 3b.
         - `Scored { sides, aligned_splits, best_est }`:
           - **Stage 2 → Stage 3 conditional `FlatEdgeTable` load (handles local single-threaded & warm remote parity!):** If `best_est <= CR01_MAX_CANDIDATE_CIDS && (pack.supports_parallel_local_reads() || pack.edge_table_is_cached())`, ensure `FlatEdgeTable` via `pack.plan_edge_table_range()?` (0 GETs if cached/inline, 1 GET on cold local!) → `pack.install_edge_table(...)`, and call `finish_edge_posting_boundary(..., CR01_MAX_CANDIDATE_CIDS, Some(et.as_ref()))`; else call `finish_edge_posting_boundary(..., CR01_MAX_CANDIDATE_CIDS, None)` with 0 edge-table GETs!
           - Match `EdgePostingBoundary`:
             - `Skip` → `Cr01BoundaryPlan::Skip`.
             - `Fallback` → jump to Sub-wave 3b.
             - `Candidates { filter, cand_cids: Some(cand_cids), .. }` → `Cr01BoundaryPlan::Candidates { filter, cand_cids }`.
             - `Candidates { filter, aligned_splits, cand_cids: None }`: if `!pack.supports_parallel_local_reads() && !pack.edge_table_is_cached()` → `Done(None)` (0 GETs!); else run **Sieve** (`precheck_sieve_boundary_filter` → if `None`, ensure `FlatEdgeTable` via `plan_edge_table_range`/`install_edge_table` → `sieve_boundary_filter_with_loaded_edge_table(..., 65_536, CR01_MAX_CANDIDATE_CIDS)`).
   - **Sub-wave 3b (no `EB01` or `EB01` returned `Fallback`):**
     - Call `plan_main_pb02_boundary_filter(pack.supports_parallel_local_reads(), pack.postscript(), ts, active_needle, self.case_insensitive)`:
       - `None` → `Done(None)` (0 GETs on remote and `< 6 B`!).
       - `RejectAll` → `Cr01BoundaryPlan::Skip` (0 GETs, skips `FlatEdgeTable`!).
       - `NeedBuckets { probe_splits, split_plans, all_bids }`: load `all_bids` (0 GETs if empty or `inline_posting`, else `PendingPackWave`) → `finish_main_pb02_boundary_filter(pack.toc(), ts, probe_splits, split_plans, &all_bids, &buckets)?` (note: 6-arg compiled signature without separate `meta`!) → if `None`, `Done(None)`; if `Some((filter, aligned_splits))`, run **Sieve** (`precheck_sieve_boundary_filter` short-circuits `RejectAll` → `Skip` BEFORE loading `FlatEdgeTable`!).
5. **Wave 4 (Data frame scan):**
   - If `surviving_cids.is_empty()` → `matched_cids = Vec::new()` (0 GETs!).
   - Else check `cancel` (`Err(Cancelled)`, matching `scan_short_needle_step_a`), call `pack.prepare_frame_chunk_groups(&surviving_cids)?` → yield `ranges` via `PendingPackWave` → if `has_trailing_dict`, pop last buffer (`Corrupt` if missing) and call `pack.install_decoder_dict_from_framed(&dict_framed)?` → call `scan_short_needle_fetched_frames(pack, frame_groups, fetched_frames, dict, bitset_words, active_needle, self.case_insensitive, self.read_threads, None, cancel, |_| SameFrameSiblings::empty())?` → `collect_set_bits(&matched_bits)` (sorted ascending & deduped).
   - For `Short`: `Done(Some(Cr01PackPlan::Short { matched_cids, boundary }))`.
   - For `Long`: enforce `if matched_cids.len() > CR01_MAX_CANDIDATE_CIDS { return Done(None); }`, merge `w_boundary_cids`, `sort_unstable()`, `dedup()`, and return `Done(Some(Cr01PackPlan::Long { cand_cids }))`.

### Steps
1. In `crates/format/src/payload/pack.rs`, add the 6 thin `pub(crate)` methods on `ChunkPackReader` (`is_remote`, `retained_tail_start`, `inline_posting`, `read_pack_ranges_raw`, `install_trigram_section`, `install_edge_table`).
2. In `crates/format/src/payload/search.rs`:
   - Import `std::ops::Range` at module top and update the existing qualified `Vec<std::ops::Range<usize>>` local (and remove the duplicate `use std::ops::Range;` in `mod tests`) so `unused_qualifications` stays clean under `-D warnings`.
   - Optionally add `#[cfg_attr(test, derive(Debug, PartialEq, Eq))]` to `BoundarySideFilter`, `BoundaryPairFilter`, `Cr01BoundaryPlan`, and `Cr01PackPlan` (all inner fields already implement `Debug + PartialEq + Eq`) for direct `assert_eq!` parity assertions in tests.
   - Add private `PendingPackWave`, `pub(crate) enum PackSearchWave`, and `pub(crate) struct Cr01PackPlanStepper` implementing the exact sequence and Uniform Stepper Contract above.
   - In `prepare_cr01_pack_plan`: when `!pack.supports_parallel_local_reads() || read_threads <= 1`, construct `Cr01PackPlanStepper::new(needle.to_vec(), case_insensitive, read_threads, pack.is_remote(), pack.retained_tail_start())`, loop `stepper.step(pack, cancel)?` (`NeedRanges(r)` → `pack.read_pack_ranges_raw(&r)?` → `stepper.feed(bufs)?`; `Done` → break), and return `Ok(stepper.into_result())`. Leave the `else` branch (`pack.supports_parallel_local_reads() && read_threads > 1`) 100% untouched (keeps local parallel Wave 4 AND keeps `resolve_cr01_boundary_plan` / `sieve_boundary_filter_with_edge_table` live with 0 `dead_code`!).
   - Add a `#[cfg(all(test, not(target_arch = "wasm32")))]` compile-time `Send + 'static` assertion on `Cr01PackPlanStepper`.

### Tests
- `payload::search::tests::cr01_pack_plan_stepper_parity_and_exact_wave_counts`: drives `Cr01PackPlanStepper` over BOTH `SimulatedS3Reader` (cold tight-tail, warm-cache, and `inline_posting` packs — asserting parity with `prepare_cr01_pack_plan` AND explicit expected `(gets, waves, edge_reads)` bounds per case) AND a counting local test reader (`supports_parallel_local_reads = false` and `true`, `read_threads = 1` and `4` — asserting exact `Option<Cr01PackPlan>`, `gets`, and `edge_reads` parity vs `read_threads = 4` local `prepare_cr01_pack_plan`, with stepper `waves <=` legacy local `waves`):
  1. Absent short needle (bloom reject → `0` `PB02` / `0` frame GETs).
  2. Short needle with interior hit + `EB01` boundary candidates: cold remote (`0` `FlatEdgeTable` reads), warm remote (uses cached `FlatEdgeTable`, `0` extra GETs), and local single-threaded (`supports_parallel_local_reads = true, read_threads = 1`, verifies Stage 2 → Stage 3 `FlatEdgeTable` load matches `read_threads = 4` reference bit-for-bit!).
  3. Boundary `Fallback` cases: `3a` (`3..=4 B` needle on pack with `edge_table_len > 0` → `Ok(None)`, `0` boundary GETs on both remote & local); `3b` (`>= 6 B` on non-`EB01` pack via cloned `PackToc` with `trigram_cache` having `edge_posting: None` → remote `Ok(None)` with `0` main-`PB02` GETs; local falls through to main `PB02` → `FlatEdgeTable` sieve without merging waves, plus `RejectAll` short-circuit with `0` `FlatEdgeTable` GETs).
  4. Long needle (`> 64 B`) on `EB01` pack (`0` `FlatEdgeTable` reads) AND non-`EB01` pack with tiny chunk (Wave 2.5 `FlatEdgeTable` sound/unsound).
  5. Dict-compressed pack with uncached trailing dict (`has_trailing_dict == true` coalesced in Wave 4).
  6. Mid-stepper `AtomicCancelFlag`, `step()` idempotency while awaiting `feed`, wrong `feed` count/length, sticky `Failed`, and privacy-safe `fmt::Debug` (never logs needle!).

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`feat(format): add ChunkPackReader stepper accessors and Cr01PackPlanStepper`

---

## Phase 2b-c.2 — `< 3 B` Short-Circuit Guard & Multi-MB `PackRowSearchStepper`

**Goal:** Add the `< 3 B` guard in `postscript_can_short_circuit_needle` and implement owned `'static + Send` multi-MB `PackRowSearchStepper` composed directly from M2b-b's compiled helpers, driven by `search_pack_rows_flat_multi_chunk_rows_with_threads` when `!pack.supports_parallel_local_reads()` while leaving all local-parallel paths 100% untouched.

### Edit
- `crates/format/src/payload/search.rs`

### Contracts

```rust
// crates/format/src/payload/search.rs — Owned `'static + Send` Multi-MB PackRowSearchStepper:
// Drives the exact `!pack.supports_parallel_local_reads()` path of `search_pack_rows_flat_multi_chunk_rows_with_threads`,
// merging `needed_bits`, `SameFrameSiblings::build_multi_flat`, Step-B `merged_pairs`, and unified long-needle frames
// across ALL surviving MBs in an RG into ONE pack read wave (single-MB callers pass 1-element `Vec`s!).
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

### Exact Wave Sequence (Composing M2b-b Helpers Directly — 0 Extra GETs!)
1. **Step 0 (0 I/O):**
   - Check `cancel` (`Err(Cancelled)`), validate `self.mb_refs.len() == self.mb_chunk_rows.len()` (`Corrupt { reason: "multi-mb payload search refs/chunk_rows length mismatch" }`).
   - If `self.mb_refs.is_empty()` → `Done(Vec::new())`.
   - **Empty needle (`self.needle.is_empty()`):** Set `out[m].set(r, true)` for every `&r` in `self.mb_chunk_rows[m]` with `r < self.mb_refs[m].len()` → `Done(out)` (0 I/O, skips `cid`/`no_edges` validation!).
   - If `total_chunk_rows == 0` → `Done(zero_bitmaps)`.
   - Run `collect_slice_step0` (preserving CPU-parallel Step 0 when `threads > 1 && !in_parallel_scope()`) to build `needed_bits`, `any_pack_row`, `slice_has_multi_chunk` (validating `cid < pack_chunk_count` and `!(is_short_needle && no_edges && pack_refs > 1)`). If `!any_pack_row` → `Done(zero_bitmaps)`.
2. **Wave 1 (`TS03` short-circuit — strictly lazy!):**
   - With `if needle.len() < 3 { return false; }` at the top of `postscript_can_short_circuit_needle`, load `TS03` ONLY if `postscript_can_short_circuit_needle(pack.postscript(), &self.needle, self.case_insensitive)` is `true` (`plan_trigram_range` → 0 or 1 GET → `install_trigram_section`).
   - If loaded and `trigram_section_short_circuits_all(ps, ts, &self.needle, self.case_insensitive)` is `true`: enforce `if no_edges && any_multi_chunk { return Err(Corrupt { reason: "multi-chunk row references pack without edge table" }); }` and return `Done(zero_bitmaps)` (0 extra GETs!).
3. **Short-Needle Branch (`is_short_needle`):**
   - **Wave S1 (`skip_boundary` + `filter_needed_bits_by_trigram`):**
     - Ensure `TS03` is loaded if `trigram_len > 0 && (self.needle.len() >= 5 || !probes.is_empty())` (`3..=4 B` needles with `edge_table_len > 0` load `TS03` here!).
     - Compute `let mut skip_boundary = no_edges || (self.needle.len() >= 5 && trigram_len > 0 && pack_rejects_boundary_pigeonhole(ts.edge_blooms.as_ref(), &self.needle, self.case_insensitive));`.
     - Compute `surviving_chunks`: if `pack_chunk_count == 0` → `Vec::new()`; else if `trigram_len == 0 || probes.is_empty()` → `collect_set_bits(&needed_bits)`; else call `plan_needed_bits_trigram_postings(ts, &probes, false)`:
       - `SkipAll` → `Vec::new()` (0 `PB02` GETs!).
       - `KeepAll` → `collect_set_bits(&needed_bits)`.
       - `NeedBuckets { exact, disjunctive, bucket_ids }` → resolve via `plan_posting_bucket_ranges` / `inline_posting` / `PendingPackWave` → `install_posting_buckets` → `finish_needed_bits_trigram_postings(pack.toc(), ts, meta, &needed_bits, pack_chunk_count, &bucket_ids, &buckets, &exact, &disjunctive)?` (re-borrowing `let Some(ref meta) = ts.posting_meta` without `.unwrap()`!).
   - **Wave S2 (`EB01` boundary filter — `max_out_cids = 0`, NEVER loads `FlatEdgeTable` or main `PB02`!):**
     - Only when `!skip_boundary && any_multi_chunk && trigram_len > 0 && self.needle.len() >= 6` and `ts.edge_posting` is `Some(ep)`:
       - Call `plan_edge_posting_boundary(pack.postscript(), ts, ep, &self.needle, self.case_insensitive, false)`:
         - `Skip` → `skip_boundary = true; boundary_filter = None;` (0 `EB01` GETs!).
         - `Fallback` → `boundary_filter = None;` (0 `EB01` GETs!).
         - `NeedBuckets { probe_splits, split_plans, tail_bids, head_bids }` → resolve via `plan_edge_posting_bucket_ranges` / `inline_posting` / `PendingPackWave` → `install_edge_posting_buckets` → `eval_edge_posting_boundary_buckets(...)`:
           - `Skip` → `skip_boundary = true; boundary_filter = None;`.
           - `Fallback` → `boundary_filter = None;`.
           - `Scored { sides, aligned_splits, best_est }` → call `finish_edge_posting_boundary(pack.toc(), sides, aligned_splits, best_est, self.case_insensitive, 0, None)` (every `Scored` split has `best_est >= 1 > 0`, so `FlatEdgeTable` is NEVER needed even when cached!): `Skip` → `skip_boundary = true`; `Candidates { filter, .. }` → `boundary_filter = Some(Arc::new(filter))` (if `BoundaryPairFilter::RejectAll`, set `skip_boundary = true; boundary_filter = None;`).
     - Early exit to `Done(zero_bitmaps)` if `surviving_chunks.is_empty() && (skip_boundary || !any_multi_chunk)`.
   - **Wave S3 (`scan_short_needle_step_a`):**
     - If `surviving_chunks.is_empty()` → `(matched_bits = vec![0u64; bitset_words], any_matched = false)` (0 GETs!).
     - Else check `cancel` (`Err(Cancelled)`), call `pack.prepare_frame_chunk_groups(&surviving_chunks)?` → yield via `PendingPackWave` → pop & install any trailing dict via `pack.install_decoder_dict_from_framed` → call `scan_short_needle_fetched_frames(pack, frame_groups, fetched_frames, dict, needed_bits.len(), &self.needle, self.case_insensitive, self.read_threads, retain, cancel, |toc_chunks| if any_multi_chunk { SameFrameSiblings::build_multi_flat(...) } else { SameFrameSiblings::empty() })?`.
     - Early exit to `Done(zero_bitmaps)` if `!any_matched && (skip_boundary || !any_multi_chunk)`.
   - **Scatter + Wave S4 (Step B `FlatEdgeTable`):**
     - Build `out` and `merged_pairs` (preserving CPU-parallel Scatter when `threads > 1 && !in_parallel_scope()`).
     - If `need_boundary && !merged_pairs.is_empty()`: check `cancel` (`Err(Cancelled)`, matching `match_edge_pairs_for_window`), ensure `FlatEdgeTable` via `pack.plan_edge_table_range()?` (0 or 1 GET) → `pack.install_edge_table(...)` → `match_edge_pairs_with_table(edges, distinct_pairs, &self.needle, self.case_insensitive, self.read_threads, cancel)?`, apply matched pairs into `out` → `Done(out)`.
4. **Long-Needle Branch (`!is_short_needle`):**
   - Collect `single_needed_bits`, `any_single`, `multi_rows` (exact logic of the multi-MB long branch).
   - **Wave L1 (`prepare_long_needle_posting_pruning`):**
     - If `trigram_len == 0` → `(surviving_single_cids = if any_single { collect_set_bits(&single_needed_bits) } else { Vec::new() }, disjoint_probe = None)`.
     - Else ensure `TS03` loaded (`plan_trigram_range` → 0 or 1 GET → `install_trigram_section`): if `ts.posting_meta` is `None`, fallback to all `single_needed_bits` / `None`; else call `plan_long_needle_posting_pruning(ts, meta, false, any_single, !multi_rows.is_empty(), pack_chunk_count, &self.needle, self.case_insensitive)` → load `plan.prefetch_bids` (0 GETs if empty or `inline_posting`, else `PendingPackWave` → `install_posting_buckets`) → `finish_long_needle_posting_pruning(pack.toc(), ts, meta, &plan, &buckets, &single_needed_bits, pack_chunk_count)?`.
     - Prune `multi_rows` via `multi_chunk_row_survives_disjoint_postings` (preserving CPU-parallel Disjoint-Pruning when `threads > 1 && !in_parallel_scope()`).
     - Check `cancel` (`Err(Cancelled)`, preserving `prefilter_long_multi_rows_with_short_window`'s cancel check on `!supports_parallel_local_reads()`!).
     - Build `multi_needed_bits` / `any_multi_needed`.
   - **Wave L2 (`scan_long_needle_unified_wave` — preserves `<= 2` S3 waves on long single-chunk hits!):**
     - Case 1 (`surviving_single_cids.is_empty() && !any_multi_needed`): empty `UnifiedLongNeedleWave` (0 GETs!).
     - Case 2 (`!any_multi_needed`, single-only): check `cancel`, `pack.prepare_frame_chunk_groups(&surviving_single_cids)?` → `PendingPackWave` → optional trailing dict → `scan_short_needle_fetched_frames(..., |_| SameFrameSiblings::empty())?`.
     - Case 3 (`surviving_single_cids.is_empty()`, multi-only): `all_needed = collect_set_bits(&multi_needed_bits)` → `pack.check_chunks_budget(&all_needed, &mut 0, &mut 0)?` (BEFORE `cancel`!) → check `cancel` → if `!all_needed.is_empty()`, `prepare_frame_chunk_groups(&all_needed)?` → `PendingPackWave` → optional trailing dict → `extract_fetched_chunks_for_long_needle(...)`.
     - Case 4 (both single + multi): `plan = plan_long_needle_unified_wave_cids(pack.toc(), &surviving_single_cids, &multi_needed_bits, bitset_words)?` (checks budget on **`multi_cids` ONLY**, BEFORE `cancel`!) → check `cancel` → if `plan.combined_cids.is_empty()`, `collect_unified_long_needle_wave(Vec::new(), bitset_words, 0)`; else `prepare_frame_chunk_groups(&plan.combined_cids)?` → `PendingPackWave` → optional trailing dict → `scan_long_needle_unified_fetched_frames(...)`.
   - **Post-L2 scatter:** Apply single hits + `match_long_needle_chunk_iter` + `seq_cache` + `retain_matched_long_needle_chunks` → `Done(out)`.

### Steps
1. In `crates/format/src/payload/search.rs`:
   - Add `if needle.len() < 3 { return false; }` immediately after `if ps.trigram_len == 0 { return false; }` in `postscript_can_short_circuit_needle`.
   - Implement `PackRowSearchStepper` following the exact wave sequence and Uniform Stepper Contract above, reusing `PendingPackWave`, `PackSearchWave`, and M2b-b's compiled helpers.
   - In `search_pack_rows_flat_multi_chunk_rows_with_threads`: when `!pack.supports_parallel_local_reads()`, construct `PackRowSearchStepper::new(mb_refs.iter().map(Arc::clone).collect(), mb_chunk_rows.iter().map(Arc::clone).collect(), pack_idx, needle.to_vec(), case_insensitive, read_threads, pack.is_remote(), pack.retained_tail_start())`, drive `stepper.step(pack, retain, cancel)?` (`NeedRanges(r)` → `pack.read_pack_ranges_raw(&r)?` → `stepper.feed(bufs)?`; `Done` → break), and return `Ok(stepper.into_bitmaps())`. Leave the `pack.supports_parallel_local_reads() == true` local parallel implementation 100% untouched!
   - Add a `#[cfg(all(test, not(target_arch = "wasm32")))]` compile-time `Send + 'static` assertion on `PackRowSearchStepper`.

### Tests
- `payload::search::tests::pack_row_search_stepper_parity_short_long_and_s3_wave_budgets`: drives `PackRowSearchStepper` (via `SimulatedS3Reader`) and compares bit-for-bit against local `supports_parallel_local_reads = true` `search_pack_rows_flat_multi_chunk_rows_with_threads` (non-tautological reference!) across:
  1. Short needle: empty needle (`0` GETs, skips `cid` validation), cold miss (`0` GETs, `0` waves), `< 3 B` on BOTH `edge_table_len == 0` and `> 0` (`0` `TS03` GETs!), `3..=4 B` (`TS03` in Wave S1), interior hit + `RetainedPackChunks` exact `used_bytes()` + same-frame sibling retention + tight cap, cross-chunk boundary hit (Step B `FlatEdgeTable` wave), `EB01` boundary reject (`0` `FlatEdgeTable` GETs, even when `edge_table` is pre-cached!).
  2. Long needle (`> 64 B`): cold miss (`0` GETs), single-only hit (`<= 2` S3 waves!), multi-only hit (disjoint posting pruning + `MAX_BATCH_DECODED_BYTES` rejection), mixed single + multi unified wave (`1` frame wave total, budget checked on `multi_cids` only, `RetainedPackChunks` populated for both), dict-compressed pack with uncached trailing dict (`has_trailing_dict`).
  3. Error & misuse paths: `mb_refs.len() != mb_chunk_rows.len()`, out-of-bounds `cid`, `no_edges` + multi-chunk row, mid-wave `AtomicCancelFlag`, `step()` idempotency while awaiting `feed`, wrong `feed` count/length, sticky `Failed`, and privacy-safe `fmt::Debug`.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`feat(format): add multi-MB PackRowSearchStepper and skip TS03 short-circuit for < 3 B needles`

---

## Phase 2b-c.3 — `InlineFastPathStepper` & 2-Target `Cr01ColEvalStepper`

**Goal:** Implement owned `'static + Send` `InlineFastPathStepper` and 2-target `Cr01ColEvalStepper` in `reader/eval.rs` composed directly from M2b-b's compiled helpers, drive them unconditionally inside `eval_inline_fast_path_blocks` and `eval_cr01_col_in_rg`, and gate now-test-only `lookup_rows_in_rg` & `chunk_row_index` under `#[cfg(test)]` in `reader/meta.rs` so native and `wasm32` builds have 0 `dead_code`.

### Edit
- `crates/format/src/reader/meta.rs`
- `crates/format/src/reader/eval.rs`

### Contracts

```rust
// crates/format/src/reader/eval.rs — Owned `'static + Send` InlineFastPathStepper & Cr01ColEvalStepper:

#[derive(Debug)]
pub(crate) enum CetraRangesWave {
    NeedCetraRanges(Vec<Range<u64>>),
    Done,
}

/// Owned `'static + Send` 0-to-2-sub-wave stepper composing M2b-b's `plan_inline_fast_path_blocks`,
/// `install_blocks_on_demand`, `unpack_split_inline_prefixes`, and `finish_inline_fast_path_blocks`.
/// Borrows `&CetraReader` ONLY inside `new(...)` (for `plan_inline_fast_path_blocks` / `narrow_trigrams` pruning)
/// and NEVER evaluates items inside `new(...)` — even for 0-I/O `BlockCacheReader::Slice`, evaluation runs in
/// `step(reader, cancel)` AFTER checking `cancel` (preserving the cancelled empty-`Slice` test!).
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
    /// Returns `(hits, on_demand_reader)` when `Done`, or `(Vec::new(), self.read_block)` if not `Done`.
    pub(crate) fn into_result(self) -> (Vec<(usize, Bitmap)>, BlockCacheReader);
}

/// 2-target wave enum returned by [`Cr01ColEvalStepper::step`].
#[derive(Debug)]
pub(crate) enum Cr01ColEvalWave {
    NeedCetraRanges(Vec<Range<u64>>),
    NeedPackRanges(Vec<Range<u64>>),
    Done,
}

/// Owned `'static + Send` 5-site wave driver composing M2b-b's CR01 & inline fast-path helpers for `eval_cr01_col_in_rg`.
/// Shares `cr01_plan: Arc<Cr01PackPlan>` across multi-column `PayloadOrGroup`s with zero cloning!
/// Manual privacy-safe `fmt::Debug` (NEVER logs `needle` bytes!).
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
        // `(pos, mb_idx, mb_row_count, remaining_mask)` for active MBs not already decoded in `decoded_p1`;
        // `new(...)` filters out zero `remaining_mask` and `is_payload_blk_all_null` MBs defensively.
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
    /// Returns `(pos, matched_mask)` for every MB with non-zero hits (or an empty `Vec` if not `Done`).
    pub(crate) fn into_hits(self) -> Vec<(usize, Bitmap)>;
}
```

### Exact Wave Sequences & Critical Invariants

#### `InlineFastPathStepper`
Check `cancel` (`Err(Cancelled)`) on every non-awaiting working-state entry in `InlineFastPathStepper::step` (never on `Done`, `Failed`, or `Await*`, preserving idempotency and immediate cancellation before Sub-wave 1a, Sub-wave 1b, and Finish!):
1. **`new(...)`:** If `tasks.is_empty()` → start in `Done` (0 I/O). Otherwise call `reader.plan_inline_fast_path_blocks(rg_idx, &needle, case_insensitive, &read_block, tasks)?` (which returns flat fields `items`, `missing_full_ranges`, `carried_full_from_primary`, `partial_ranges`). If `plan.items.is_empty()` → start in `Done`; else start in `Ready` (NEVER call `finish_inline_fast_path_blocks` inside `new`!).
2. **Sub-wave 1a (`!plan.missing_full_ranges.is_empty()`):**
   - If `exact_cetra_reads`: `plan_exact_blocks(&plan.missing_full_ranges)?` → yield `NeedCetraRanges` → `unpack_exact_blocks`.
   - Else: `plan_coalesced_blocks(&plan.missing_full_ranges, coalesce_remote, cetra_retained_tail_start)?` → yield `NeedCetraRanges` → `unpack_coalesced_blocks`.
   - Call `install_blocks_on_demand(&self.read_block, carried_full_from_primary, fetched)` (NOTE compiled arg order: `(read_block, carried_from_primary, fetched)`!).
   - **CRITICAL:** When `plan.missing_full_ranges.is_empty()`, do **NOT** call `install_blocks_on_demand` — keep `self.read_block` directly!
3. **Sub-wave 1b (`!plan.partial_ranges.is_empty()`):**
   - Check `cancel` (`Err(Cancelled)`), yield exact `NeedCetraRanges(plan.partial_ranges.clone())` (ALWAYS exact, NEVER gap-coalesced → preserves 1-RTT `SplitInline` partial prefix reads!) → `unpack_split_inline_prefixes(&partial_ranges, bufs)?`.
4. **Finish (inside `step(reader, cancel)`):** Call `finish_inline_fast_path_blocks(&reader.meta, self.rg_idx, &self.needle, self.case_insensitive, &self.pack_chunk_counts, &self.pack_has_edges, &self.read_block, partial_map, items, self.threads, cancel)?` → `Done`.

#### `Cr01ColEvalStepper`
Check `cancel` (`Err(Cancelled)`) on every non-awaiting working-state entry in `Cr01ColEvalStepper::step` across Sites 2–5 (never on `Done`, `Failed`, or `Await*`, preserving idempotency and guaranteeing immediate cancellation between any two waves; Site 1 delegates cancellation to `InlineFastPathStepper::step`!):
- **`new(...)` filtering & dense `slot_idx` indexing:**
  - Compute `rg_first_row = rg.first_row` and `rg_end_row = rg.first_row.checked_add(rg.row_count)` (`FormatError::BoundsExceeded`, matching `eval_cr01_col_in_rg`).
  - Filter `surviving_mbs` by `!rem.all_zeros() && !is_payload_blk_all_null(&rg_blocks[mb_idx])` BEFORE assigning dense `slot_idx`s `0..n` (so `ConstNull` blocks with `block_flags == 0` never enter Site 1 `inline_tasks`!). If no slots remain → start directly in `Done`.
  - Store dense `0..n` arrays (`positions`, `mb_indices`, `mb_row_counts`, `remaining`, `matched` initialized to `Bitmap::new_zeroed(mb_row_count)`) and sorted `mb_spans: Vec<(u32, u32, usize)>` with `(s, e, slot_idx)`. Map `(slot, bm)` → `(self.positions[slot], bm)` in `into_hits()` (omitting `bm.all_zeros()`).
  - Compute `needs_cr01` from `self.cr01_plan` (same predicate as `eval_cr01_col_in_rg`) and iterate sorted `&mb_spans` to build `inline_tasks` (using `slot_idx` as first tuple element, preserving deterministic legacy order) for slots where `(blk.block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS) == 0`.
  - **Initial state:** if `!inline_tasks.is_empty()` → start in `RunInline(Box::new(InlineFastPathStepper::new(...)?))`; else if `!needs_cr01` → start directly in `Done` (0 CR01 header GETs!); else → start in Site 2 (`PlanHeader`).
- **Site 1 (`.cetra`, 0–2 sub-waves):** Drive the embedded `InlineFastPathStepper` using distinct `RunInline(Box<InlineFastPathStepper>)` vs `AwaitInlineCetra(Box<InlineFastPathStepper>)` states so calling `feed_cetra` before `step()` has yielded `NeedCetraRanges` restores state and returns `Corrupt` (never poisoning the stepper!). On completion, apply inline hits to `self.matched`/`self.remaining`, save `self.read_block = on_demand`, and early-exit to `Done` if all `self.remaining` are zero OR `!needs_cr01` (0 `PayloadRefs` reads!).
- **Site 2 (`.cetra`, 0–1 GET):** `reader.meta.plan_chunk_row_index_header(self.cidx)?`:
  - `Cr01HeaderPlan::NoIndex` → `Err(FormatError::Corrupt { reason: "missing expected CR01 chunk row index" })`.
  - `Cr01HeaderPlan::Ready(cr01)` → 0 GETs.
  - `Cr01HeaderPlan::Fetch(range)` → yield `NeedCetraRanges(vec![range])`, validate `bufs.len() == 1` & exact len in `feed_cetra`, then call `reader.meta.install_chunk_row_index_header(self.cidx, bytes)?` in `step`.
- **Site 3 (`.cetra`, 0–2 waves Short / 0–1 wave Long):**
  - Always guard `if !cids.is_empty() && self.rg_first_row < self.rg_end_row` BEFORE calling `cr01.plan_missing_bucket_ranges(0, cids)?` (empty RGs issue 0 bucket GETs!).
  - When `!missing.is_empty()`, plan ranges with `plan_exact_blocks` (if `exact_cetra_reads`) or `plan_coalesced_blocks(&raw, self.cetra_coalesce_remote, None)` (`retained_tail_start = None`, matching `lookup_rows_in_rg`), yield `NeedCetraRanges`, unpack (`unpack_exact_blocks` / `unpack_coalesced_blocks`) inside `feed_cetra`, and in `step` call `cr01.install_fetched_bucket_map(&missing, &fetched)?` followed by `cr01.lookup_cached_rows_in_rg(0, cids, self.rg_first_row, self.rg_end_row)?`.
  - **Short:** FIRST look up `matched_cids` and apply via `apply_cr01_hit_rows(&hit_rows, &self.mb_spans, &mut self.remaining, &mut self.matched)`. ONLY IF `Cr01BoundaryPlan::Candidates { cand_cids, .. }` AND some slot still has `!self.remaining[slot].all_zeros()`, run a **separate** second lookup for `cand_cids` (NEVER merge with `matched_cids`!).
  - **Long:** Look up `cand_cids`.
- **Site 4 (`.cetra`, 0–1 wave):**
  - Call `collect_cr01_cand_masks(&cand_rows, &self.mb_spans, &self.remaining, |slot| self.mb_row_counts[slot])` (dense `slot_idx` sizing from `rg_blocks0[mb_idx].row_count`!). If empty → `Done`.
  - Build `cand_items: Vec<Cr01CandItem>` as `(slot, self.mb_indices[slot], cand_mask)`, collect `needed_blks = collect_cr01_cand_blocks(&reader.meta, self.rg_idx, self.cidx, &self.ancestor_headers, &cand_items)`, call `plan = plan_missing_blocks_on_demand(&needed_blks, &self.read_block)?`.
  - If `!plan.missing.is_empty()`, plan via `plan_exact_blocks` / `plan_coalesced_blocks(..., self.cetra_coalesce_remote, self.cetra_retained_tail_start)`, unpack in `feed_cetra`, and in `step` call `install_blocks_on_demand(&self.read_block, plan.carried_from_primary, fetched)` (NOTE: when `plan.missing.is_empty()`, do NOT call `install_blocks_on_demand` — keep `&self.read_block` directly!).
  - Call `decode_cr01_cand_blocks(&reader.meta, self.rg_idx, self.cidx, &self.ancestor_headers, self.is_varlen_child, cand_items, &on_demand, self.threads, cancel)?`.
- **Site 5 (`.ctpk` pack, 0–1 wave):**
  - **Short boundary:** Call `collect_cr01_short_boundary_pairs(decoded_blocks, filter, &pack.toc().chunks, self.pack_chunk_count, !self.pack_has_edges)?` → if `pairs.is_empty()`, `Done`. Else check `cancel` (`Err(Cancelled)`, matching `match_edge_pairs_for_window`), call `pack.plan_edge_table_range()?`: if `Some(r)` → yield `NeedPackRanges(vec![r])`, validate `bufs.len() == 1` & exact len in `feed_pack`, call `pack.install_edge_table(Some(bytes))?` in `step`; if `None` → `pack.install_edge_table(None)?` in `step`. Run `match_edge_pairs_with_table(edges, pairs, &self.needle, self.case_insensitive, self.threads, cancel)?` and apply `matched_pairs` to `self.matched`/`self.remaining` → `Done`.
  - **Long:** Call `collect_cr01_long_chunk_ids(decoded_blocks, self.pack_chunk_count, !self.pack_has_edges)?` → if `unique_cids.is_empty()`, `Done`. Else call `pack.check_chunks_budget(&unique_cids, &mut 0, &mut 0)?` → `let (frame_groups, ranges, dict, has_trailing_dict) = pack.prepare_frame_chunk_groups(&unique_cids)?;` → validate `ranges.len() == frame_groups.len() + usize::from(has_trailing_dict)` → if `!self.pack_coalesce_remote || ranges.len() <= 1`: emit exact `NeedPackRanges(ranges)` and validate `bufs.len() == ranges.len()` and `r.end.checked_sub(r.start) == Some(buf.len() as u64)` in `feed_pack`; else coalesce via `plan_pack_coalesced_ranges(&ranges, self.pack_retained_tail_start)?` (0 I/O if `plan.spans.is_empty()`, else yield `NeedPackRanges(plan.spans.clone())` → `unpack_pack_coalesced_ranges` in `feed_pack`) → in `step`: pop & install trailing dict via `pack.install_decoder_dict_from_framed` if `has_trailing_dict`, call `decompress_fetched_frame_groups_as_bytes_with_toc(pack.toc(), &frame_groups, &fetched_frames, dict.as_deref())?`, then `match_cr01_long_needle_rows(&decoded_rows, &fetched_chunks, &self.needle, self.case_insensitive, cancel, &mut self.remaining, &mut self.matched)?` → `Done`.

### Steps
1. In `crates/format/src/reader/meta.rs`: gate `ChunkRowIndexCache::lookup_rows_in_rg` and `CetraFileMeta::chunk_row_index` with `#[cfg(test)]` (they have 0 remaining non-test callers once `eval_cr01_col_in_rg` drives `Cr01ColEvalStepper` unconditionally; keeps `--no-default-features --lib` and `wasm32` clean of `dead_code` under `-D warnings`, while `fetch_coalesced_blocks`/`fetch_exact_blocks` stay live via `fetch_blocks_and_lazy`).
2. In `crates/format/src/reader/eval.rs`:
   - Replace `match_edge_pairs_for_window` import with `match_edge_pairs_with_table` (0 `unused_imports`!) and add the needed `pub(crate)` imports (`std::fmt`, `PackDecoderDict`, `PackCoalescedPlan`, `decompress_fetched_frame_groups_as_bytes_with_toc`, `plan_pack_coalesced_ranges`, `unpack_pack_coalesced_ranges`, `ChunkRowIndexCache`, `Cr01HeaderPlan`, `MissingBucketRanges`, `plan_coalesced_blocks`, `plan_exact_blocks`, `unpack_coalesced_blocks`, `unpack_exact_blocks`).
   - Implement `CetraRangesWave` and `InlineFastPathStepper` following the Uniform Stepper Contract and exact sequence above, and drive `InlineFastPathStepper` unconditionally inside `eval_inline_fast_path_blocks` (`NeedCetraRanges(r)` → `self.reader.read_ranges(&r)?` → `stepper.feed(bufs)?`, passing `coalesce_remote = self.reader.is_remote()`, `exact_cetra_reads = self.staged_exact_reads`, `cetra_retained_tail_start = self.retained_tail_start`).
   - Implement `Cr01ColEvalWave` and `Cr01ColEvalStepper` following the Uniform Stepper Contract (including cross-target misuse: `feed_cetra` when awaiting pack or before Site 1 yields `NeedCetraRanges`, and `feed_pack` when awaiting cetra, both restore state and return `Corrupt`) and exact 5-site sequence above, and drive `Cr01ColEvalStepper` unconditionally inside `eval_cr01_col_in_rg`:
     - Build `surviving_mbs` filtering `!remaining[pos].all_zeros() && !decoded_p1.contains_key(&cidx) && !is_payload_blk_all_null(&rg_blocks[*mb_idx])`, passing `rg_blocks0[*mb_idx].row_count as usize` as `mb_row_count` (matching legacy `eval_cr01_col_in_rg`).
     - Drive `stepper.step(self, pack, cancel)?` (`NeedCetraRanges(r)` → `self.reader.read_ranges(&r)?` → `stepper.feed_cetra(bufs)?`; `NeedPackRanges(r)` → `pack.read_pack_ranges_raw(&r)?` → `stepper.feed_pack(bufs)?`, passing `cetra_coalesce_remote = self.reader.is_remote()`, `pack_coalesce_remote = pack.is_remote()`, `exact_cetra_reads = self.staged_exact_reads`, `cetra_retained_tail_start = self.retained_tail_start`, `pack_retained_tail_start = pack.retained_tail_start()`).
     - After `Done`, apply `for (pos, hits) in stepper.into_hits() { clause_matched[pos] = clause_matched[pos].or(&hits)?; remaining[pos] = remaining[pos].and(&hits.not())?; }`.
   - Add `#[cfg(all(test, not(target_arch = "wasm32")))]` compile-time `Send + 'static` assertions on `InlineFastPathStepper` and `Cr01ColEvalStepper`.

### Tests
- `reader::eval::tests::cr01_col_eval_stepper_waves_split_inline_and_multi_target_parity`: drives `Cr01ColEvalStepper` directly with a recording `.cetra` reader and recording `.ctpk` reader (`is_remote = true`, `exact_cetra_reads = true` and `false`), verifying exact hit bitmaps (including sparse `pos` active MBs!) AND exact emitted byte ranges across:
  1. `SplitInline` inline-only hit: asserts ONLY `blk.offset..prefix_end` is requested on `.cetra` (never full block!), `0` `.ctpk` reads, and early exit before `CR01` header when all rows match inline.
  2. Non-inline `CR01` header (`Cr01HeaderPlan::Fetch`) + non-inline `CR01` buckets (`exact_cetra_reads = true` exact ranges vs `false` coalesced) + `Short` direct hit (`0` `PayloadRefs` reads, `0` `.ctpk` reads, and verifying `cand_cids` buckets are NOT fetched when `matched_cids` resolves all remaining rows!).
  3. `Short` boundary hit on nested struct/list payload column (ancestor headers in Site 4!) + `NeedPackRanges` for `FlatEdgeTable` in Site 5.
  4. `Long` needle hit: `cand_cids` CR01 lookup → Site 4 `decode_cr01_cand_blocks` → Site 5 `NeedPackRanges` for frames (+ trailing dict on dict-compressed pack) → exact multi-chunk reconstruction match, plus `MAX_BATCH_DECODED_BYTES` budget rejection.
  5. `narrow_trigrams` bloom pruning in `InlineFastPathStepper`: asserts `0` `.cetra` ranges requested when bloom rejects.
  6. Mid-stepper `AtomicCancelFlag`, `step()` idempotency while awaiting either target, cross-target misuse (`feed_cetra` before Site 1 yields / when awaiting pack, `feed_pack` when awaiting cetra), wrong `feed_*` count/length, sticky `Failed`, and privacy-safe `fmt::Debug` (never logs needle!).
- Verify ALL existing read-counting & cancellation tests in `reader/eval.rs` (`cr01_inline_header_and_split_inline_s3_1_rtt_and_partial_read`, cancelled empty-`Slice` test, and multi-RG/nested/repacked CR01 tests) and `reader/tests.rs` (`staged_exact_reads_lookup_rows_in_rg_is_exact`) pass unchanged!

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`feat(format): add InlineFastPathStepper and 2-target Cr01ColEvalStepper`
