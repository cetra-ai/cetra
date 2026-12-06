# Milestone 2b-b Plan — Phase `2b.1` Hardening & Behavior-Preserving Search, Pack, and `CR01` Eval `plan_*`/`finish_*` Splits

## Summary

This plan implements **Milestone 2b-b** of the Cetra format (`cetra-format`) roadmap (`docs/plans/cetra-format/00-design.md` § 6) directly on top of committed Milestone 2b-a (`cf/m2b-pack-machines-and-steppers`, `a297ddc`). Respecting the hard refactor boundary, it introduces **zero wave steppers** and **zero behavior changes** across existing read/search paths. In 4 focused, sequential phases (`2b-b.1`–`2b-b.4`), it:
1. Hardens Phase `2b.1`'s `sans_io.rs` / `payload/pack.rs` defensive bounds checks and completes the missing `PackSearchMachine` / `PackFetchMachine` test cases (`NeedTrigram` 3-wave, real `< 3 B` / empty-needle 0-GET checks, straddling tail, dict pack, non-contiguous frame ordering, trailing-dict-in-tail),
2. Splits `payload/pack.rs`'s post-fetch frame scanner & chunk decompressor (`scan_fetched_frames_parallel_static_cancellable`, `decompress_fetched_frame_groups_as_bytes_with_toc`, `read_chunks_as_bytes`) and `payload/search.rs`'s CR01 boundary/window/short-scan I/O functions (`match_edge_pairs_with_table`, `select_best_short_window_with_trigram`, `tiny_middle_sound_without_edge_table`, 3-stage `lookup_edge_posting_boundary`, 2-stage `build_boundary_pair_filter_from_main_pb02`, 2-stage `sieve_boundary_filter_with_edge_table`, and `scan_short_needle_frame`/`scan_short_needle_fetched_frames`) into pure `plan_*` / `finish_*` helpers,
3. Splits `payload/search.rs`'s multi-MB search I/O functions (`filter_needed_bits_by_trigram`, `prepare_long_needle_posting_pruning`, `scan_long_needle_unified_wave`, `fetch_chunks_for_long_needle`) into pure `plan_*` / `finish_*` helpers (leaving `postscript_can_short_circuit_needle` untouched so GET counts do not change in M2b-b), and
4. Splits `reader/plan.rs` (`fetch_exact_blocks`), `reader/meta.rs` (`lookup_rows_in_rg` → `lookup_cached_rows_in_rg` + `install_fetched_bucket_map`), and `reader/eval.rs` (`load_blocks_on_demand`, `eval_inline_fast_path_blocks`, `eval_cr01_col_in_rg`, plus shared `Arc<Cr01PackPlan>` and `pack.read_chunks_as_bytes`) into pure `plan_*` / `install_*` / `finish_*` helpers.

Every single extracted helper has an immediate live non-test caller (the existing sync function delegates directly to it) so `rustc`, `just lint`, `just check-format-wasm`, `just check-format-msrv`, and every existing read-counting and parallelism test verify the real compiled helper API with 0 `dead_code` before **Milestone 2b-c** (the 4 `'static + Send` wave steppers) is drafted.

## Prerequisites

- Milestone 2b-a (`a297ddc`, Phase `2b.1`) is committed on branch `cf/m2b-pack-machines-and-steppers` in worktree `.claude/worktrees/cf-m2b` and passing all 6 checks (`cargo fmt`, `just lint`, `cargo nextest run -p cetra-format`, `just check-format-boundary`, `just check-format-msrv`, `just check-format-wasm`).
- Continue in `.claude/worktrees/cf-m2b` on `cf/m2b-pack-machines-and-steppers` (or a fresh branch cut from `a297ddc`; never edit `main` directly).
- No new dependencies are added in Milestone 2b-b.

## Read First

- `docs/plans/cetra-format/00-design.md` (§ 2.4, § 3 `D-CF-8`, § 4 Invariants & Gates, § 6 Milestone 2b-a / 2b-b / 2b-c / 2c / 2d)
- `AGENTS.md` (no compatibility shims, no placeholders, no `unwrap()`/`expect()` outside tests without invariant comment, `unsafe_code = "deny"`, privacy-safe `Debug`/logs/errors)
- `crates/format/src/sans_io.rs` (`TailResolvedWave::complete` `:474–519`, `frame_chunk_spans` `:542–557`, `PackFetchMachine::finish` `:750–783`, `PackSearchMachine::finish_frames` `:1211–1275`, tests `:1850–2205`)
- `crates/format/src/payload/pack.rs` (`check_chunks_budget_with_toc` `:3164–3203`, `trigram_section_bounds_for_toc` `:3398`, `resolve_or_append_dict_range` `:3751–3764`, `read_chunks` `:3910–4006`, `scan_frames_parallel_static_cancellable` `:4653–4779`)
- `crates/format/src/payload/search.rs` (`match_edge_pairs_for_window` `:1941–2012`, `scan_short_needle_step_a` `:2015–2148`, `fetch_chunks_for_long_needle` `:2150–2180`, `prepare_long_needle_posting_pruning` `:3661–3795`, `scan_long_needle_unified_wave` `:3872–4037`, `select_best_short_window` `:4747–4797`, `tiny_middle_sound_for_window` `:5676–5692`, `lookup_edge_posting_boundary` `:5696–5906`, `build_boundary_pair_filter_from_main_pb02` `:5976–6082`, `sieve_boundary_filter_with_edge_table` `:6490–6582`, `prepare_cr01_pack_plan` `:6686–6850`, `append_unindexed_needed_bits` `:6995`, `filter_needed_bits_with_intersection` `:7041–7185`, `filter_needed_bits_by_trigram` `:7187–7228`)
- `crates/format/src/reader/plan.rs` (`plan_coalesced_blocks` `:1275`, `unpack_coalesced_blocks` `:1324`, `fetch_exact_blocks` `:1393–1425`)
- `crates/format/src/reader/meta.rs` (`ChunkRowIndexCache` `:43–296`, `lookup_rows_in_rg` `:195–295`, `plan_chunk_row_index_header` `:1275`, `chunk_row_index` `:1429`)
- `crates/format/src/reader/eval.rs` (`eval_phase1_mbs_batched_payload` `:734–821`, `load_blocks_on_demand` `:1432–1505`, `eval_cr01_col_in_rg` `:1508–1954`, `eval_inline_fast_path_blocks` `:1957–2266`, cancel test `:5985–6017`)

## What It Is, and What It Is Not

- **What works when Milestone 2b-b is done:**
  - Phase `2b.1`'s `PackFetchMachine` / `PackSearchMachine` pass full hardened bounds checks and exercise every wave/straddle/dict/non-contiguous-frame test path.
  - All I/O-coupled internal helpers across `payload/{pack,search}.rs` and `reader/{plan,meta,eval}.rs` are cleanly factored into pure `plan_*` / `install_*` / `finish_*` functions with live non-test callers, zero duplication, zero behavior or GET-count changes, and green native + `wasm32` + MSRV `1.88.0` builds under `-D warnings`.
- **What is out of scope (deferred to later milestones):**
  - Thin `ChunkPackReader` stepper accessors (`is_remote`, `retained_tail_start`, `inline_posting`, `read_pack_ranges_raw`, `install_trigram_section`, `install_edge_table`), the `< 3 B` `postscript_can_short_circuit_needle` GET-reduction guard, gating `lookup_rows_in_rg` / `chunk_row_index` under `#[cfg(test)]`, and the 4 `'static + Send` wave steppers (`Cr01PackPlanStepper`, `PackRowSearchStepper`, `InlineFastPathStepper`, `Cr01ColEvalStepper`) → **Milestone 2b-c** (planned directly against the compiled M2b-b helpers).
  - `StagedRangeReader`, `StagedPackResolver`, `TakeRowsMachine`, `ScanMachine`, sync/async drivers (`AsyncCetraReader`, `object_store`, `hf://`) → **Milestone 2c**.
  - Optional `arrow` feature (`RecordBatch` API) and wire format `v1` freeze → **Milestone 2d**.
  - Miri UB pass across `cetra-format` → **Deferred until after all milestones** per user instruction.

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D-CF-3** | `cetra-format` stays `Apache-2.0`, `publish = true`, MSRV `1.88`, zero workspace deps. |
| **D-CF-8** | Pure-sync Sans-I/O state machines and wave steppers drive sync, async `Send`, and `wasm32` `!Send` callers with zero `block_on` and zero `MutexGuard` held across yields. |
| **User Miri** | Skip Miri during Milestone 2b-b implementation/gates; Miri runs once after all milestones are implemented. |

## Versions

No new dependencies are added in Milestone 2b-b.

## Phase Dependency Graph

```text
Phase 2b-b.1 (Harden Phase 2b.1 guards & complete PackFetchMachine/PackSearchMachine tests — `sans_io.rs`, `payload/pack.rs`)
   │
   ▼
Phase 2b-b.2 (Pack post-fetch scanners/decoders & CR01/boundary/short-scan splits — `payload/{pack,search}.rs`, `sans_io.rs`)
   │
   ▼
Phase 2b-b.3 (Multi-MB trigram, long-needle posting, unified scan, & chunk fetch splits — `payload/search.rs`)
   │
   ▼
Phase 2b-b.4 (Reader exact-block, CR01 cached lookup, on-demand block, inline fast-path, & CR01 eval splits — `reader/{plan,meta,eval}.rs`)
```

All 4 phases run sequentially one at a time in the milestone worktree (each ends with all 6 checks green and one commit).

---

## Phase 2b-b.1 — Harden Phase `2b.1` `sans_io` Guards & Complete Test Coverage

**Goal:** Fix all code-review findings from Phase `2b.1` (`a297ddc`): add defensive bounds checks in `TailResolvedWave::complete`, `frame_chunk_spans`, and `check_chunks_budget_with_toc`, clean up minor nits, and complete the missing `PackSearchMachine` / `PackFetchMachine` tests (`NeedTrigram` 3-wave, real `< 3 B`/empty-needle 0-GET checks, straddling tail, dict pack, non-contiguous frame ordering, `poll()` idempotency, and trailing-dict-in-tail).

### Edit
- `crates/format/src/sans_io.rs`
- `crates/format/src/payload/pack.rs`

### Steps
1. **Defensive bounds checks & cleanups in `crates/format/src/sans_io.rs`:**
   - Update the module doc comment at `sans_io.rs:1–7` to mention `PackFetchMachine` and `PackSearchMachine` alongside `OpenMachine` and `PackOpenMachine`.
   - In `TailResolvedWave::complete` (`sans_io.rs:506`): replace unchecked `BytesMut::with_capacity(buf.len() + suffix.len())` with:
     ```rust
     let total = buf
         .len()
         .checked_add(suffix.len())
         .filter(|&n| n <= isize::MAX as usize)
         .ok_or(FormatError::BoundsExceeded {
             reason: "straddling range exceeds usize",
         })?;
     let mut joined = BytesMut::with_capacity(total);
     ```
   - Update `frame_chunk_spans(toc: &PackToc, cids: &[u32], decoded_len: usize) -> Result<Vec<(u32, usize, usize)>, FormatError>` (`sans_io.rs:542–557`) to check `if end > decoded_len { return Err(FormatError::Corrupt { reason: "chunk slice out of decoded frame bounds" }); }` (matching `decompress_frame_chunks_as_bytes_with_toc` and `scan_short_needle_step_a`), and pass `decoded.len()` at its call site in `PackSearchMachine::finish_frames`.
   - At `sans_io.rs:767` and `sans_io.rs:1224`: pass `self.decoded_dict.as_deref()` directly instead of cloning the `Option<Arc<PackDecoderDict>>` into a local `let dict = self.decoded_dict.clone();`.
2. **Defensive bounds check & cleanup in `crates/format/src/payload/pack.rs`:**
   - In `check_chunks_budget_with_toc` (`pack.rs:3189`): replace direct indexing `&toc.frames[loc.frame_id as usize]` with:
     ```rust
     let entry = toc.frames.get(loc.frame_id as usize).ok_or(FormatError::Corrupt {
         reason: "frame_id out of bounds",
     })?;
     ```
   - Narrow `trigram_section_bounds_for_toc` (`pack.rs:3398`) from `pub(crate) fn` to private `fn` (only called inside `payload/pack.rs`).
3. **Complete missing tests in `crates/format/src/sans_io.rs` (all under `#[cfg(feature = "write")]`):**
   - In `pack_fetch_machine_trained_dict_and_empty_chunk_ids` (`sans_io.rs:1890–1899`):
     - Assert byte-for-byte chunk parity on `PackFetchStep::Done(chunks)` in case `(b)`.
     - Add a sub-case opening a fresh `OpenedPackToc` via `drive_open(&remote, true)` (NOTE: do NOT simply clone `opened_tail.toc` after case `(b)`, because `PackToc::clone` copies `dict_cache`!), setting `inline_dict_framed = None` (keeping `retained_tail = Some(...)`), asserting `opened_trailing.toc.dict_cache.get().is_none()` before constructing `PackFetchMachine`, and then asserting `0` wire waves (`waves.is_empty()`), `decoded_dict().is_some()`, and byte-exact chunks — directly exercising `has_trailing_dict == true` + 0-wire-range `split_trailing_dict`!
   - In `pack_search_machine_matches_search_pack_chunks_all_modes` (`sans_io.rs:1972–2204`):
     - Open a fresh `OpenedPackToc` with `hint_from(file_len, data_end)` (`inline_trigram == None`, `inline_posting == None`) so Wave 1 `PackSearchState::NeedTrigram` is actually executed:
       - Assert `waves.len() == 3` (`TS03` → `PB02` → frames) on a hit, and assert `PackSearchMachine::poll()` is idempotent while awaiting `feed` on Wave 1 (`NeedTrigram`) and Wave 2 (`NeedPostings`).
       - Tighten Case 9a (`hint_from(file_len, ts_off)`, `TS03` inline, `PB02` on wire) from `waves.len() == 2 || waves.len() == 3` to exact `assert_eq!(waves.len(), 2)`.
     - Fix Case 7 (`< 3 B` and empty needle 0-GET invariants):
       - Run a `< 3 B` needle on a fresh `hint_from(file_len, data_end)` open (`inline_trigram == None`) and assert no emitted wire range overlaps `ts_off..data_end` AND `opened.toc.trigram_cache.get().is_none()`.
       - Run `b""` with `retain_matching_chunks = false` on a non-tail open (`opened_local`) and assert `waves.is_empty()`.
     - Add a **straddling `retained_tail`** test in `PackSearchMachine`: set `hint_from(file_len, tail_start)` so `PB02` / `TS03` / frames straddle `tail_start`, plus a sub-case opening with `hint_from(file_len, posting_off)` and setting `opened.inline_posting = None` (keeping `retained_tail` covering `PB02`, so all queried `PB02` buckets lie inside `retained_tail` regardless of bucket index — directly exercising the 0-wire-range `after_trigram` fast path!), verifying exact parity with `search_pack_chunks`.
     - Add a **dict-compressed pack** test in `PackSearchMachine`: test (a) full-tail dict pack, (b) wire trailing dict (`inline_dict_framed = None` on a fresh uncached open), (c) `cached_dict` reuse, and (d) `PackSearchOutput::decoded_dict.is_some()` preserved on early-exit (bloom-rejected / empty-candidate) searches when `cached_dict` is `Some(...)` (or `toc.dict_cache` is already populated).
     - Add a **non-contiguous frame ordering (`!toc.frames_contiguous`)** test in `PackSearchMachine`: clone a multi-frame pack's `PackToc`, call `toc.frames.swap(0, 1)`, swap `c.frame_id` between `0` and `1` across `toc.chunks`, set `toc.frames_contiguous = false` and `toc.postscript.trigram_len = 0`, and assert `PackSearchMachine` returns strictly ascending `matching_chunks` and byte-exact `retained_chunks` for both `retain_matching_chunks = false` and `true`.
     - Add a negative unit test verifying `frame_chunk_spans` rejects a mutated `ChunkLoc` with `offset_in_frame + raw_len > decoded.len()` as `FormatError::Corrupt` (and `check_chunks_budget_with_toc` rejects an out-of-bounds `frame_id` as `FormatError::Corrupt` without panicking).

### Tests
- `sans_io::tests::pack_fetch_machine_trained_dict_and_empty_chunk_ids` (updated with trailing-dict-in-tail & chunk parity)
- `sans_io::tests::pack_search_machine_matches_search_pack_chunks_all_modes` (updated with `NeedTrigram` 3-wave, strict 2-wave, real `< 3 B`/empty 0-GET, `poll()` idempotency, straddling tail, dict pack, non-contiguous frame swap)
- `sans_io::tests::pack_machines_reject_corrupt_toc_frame_and_chunk_bounds`

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`fix(format): harden PackFetchMachine/PackSearchMachine bounds checks and complete test coverage`

---

## Phase 2b-b.2 — Behavior-Preserving Pack & CR01/Boundary `plan_*`/`finish_*` Splits

**Goal:** Extract the pure post-fetch frame scanner/chunk decompressor in `payload/pack.rs` and split `payload/search.rs`'s CR01 boundary, window, edge-pair, and short-needle frame-scan functions into pure `plan_*` / `finish_*` helpers — with every new helper called directly by its existing sync function (0 steppers, 0 behavior change, 0 `dead_code`).

### Edit
- `crates/format/src/payload/pack.rs`
- `crates/format/src/payload/search.rs`
- `crates/format/src/sans_io.rs`

### Contracts

```rust
// crates/format/src/payload/pack.rs — Post-fetch frame scanner & chunk decompressor (all live non-test callers!):

/// Pure post-fetch decompressor for already-fetched `(frame_groups, fetched_frames, dict)` into `HashMap<u32, Bytes>`.
/// Validates `fetched_frames.len() == frame_groups.len()`, creates one `PackFrameDecompressor::new()`, and runs
/// `decompress_frame_chunks_as_bytes_with_toc` across each `(fid, cids)` group.
/// Live callers: `ChunkPackReader::read_chunks_as_bytes` AND `sans_io::PackFetchMachine::finish`!
pub(crate) fn decompress_fetched_frame_groups_as_bytes_with_toc(
    toc: &PackToc,
    frame_groups: &[(u32, Vec<u32>)],
    fetched_frames: &[Bytes],
    dict: Option<&PackDecoderDict>,
) -> Result<HashMap<u32, Bytes>, FormatError>;

impl ChunkPackReader {
    /// Like `read_chunks` but returns zero-copy `Bytes` slices directly: short-circuits `chunk_ids.is_empty()` ->
    /// `Ok(HashMap::new())` (0 I/O!), then `check_chunks_budget` -> `prepare_frame_chunk_groups` ->
    /// `fetch_frames_and_dict` -> `decompress_fetched_frame_groups_as_bytes_with_toc`.
    /// Live callers: `ChunkPackReader::read_chunks` (this phase) and `eval_cr01_col_in_rg` (Phase 2b-b.4)!
    pub(crate) fn read_chunks_as_bytes(
        &self,
        chunk_ids: &[u32],
    ) -> Result<HashMap<u32, Bytes>, FormatError>;

    /// Post-fetch half of `scan_frames_parallel_static_cancellable` (`pack.rs:4722–4778`):
    /// checks `cancel`, validates `frame_groups.len() == fetched_frames.len()` (`Corrupt { reason: "fetched frame count mismatch" }`),
    /// short-circuits `frame_groups.is_empty()` -> `Ok(Vec::new())`, and runs `parallel_frame_scan_workers`
    /// sequential or `parallel_map_in_order_static_with_ctx` frame decompression + visitor.
    /// Live callers: `scan_frames_parallel_static_cancellable`, `scan_short_needle_fetched_frames` (this phase),
    /// and `scan_long_needle_unified_fetched_frames` / `extract_fetched_chunks_for_long_needle` (Phase 2b-b.3)!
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
// crates/format/src/payload/search.rs — Pure zero-I/O splits for CR01, boundary, edge-pair, & short-scan helpers:

/// Pure edge-table matcher factored out of `match_edge_pairs_for_window` (`search.rs:1941–2012`).
/// `pub(crate)` so Phase 2b-c's `Cr01ColEvalStepper` in `reader/eval.rs` can call it directly!
pub(crate) fn match_edge_pairs_with_table(
    edges: Arc<FlatEdgeTable>,
    distinct_pairs: Vec<(u32, u32)>,
    window: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<HashSet<(u32, u32), BuildHasherDefault<FastPairHasher>>, FormatError>;

/// Pure window selector factored out of `select_best_short_window` (`search.rs:4747–4797`).
fn select_best_short_window_with_trigram<'a>(
    ts: Option<&TrigramSectionData>,
    needle: &'a [u8],
    case_insensitive: bool,
) -> Option<&'a [u8]>;

/// Pure fast-path of `tiny_middle_sound_for_window` (`search.rs:5676–5692`).
/// Returns `Some(true)` if `no_edges || min_chunk_raw_len >= w_max_match`,
/// `Some(ep.min_middle_chunk_raw_len as usize >= w_max_match)` if `ts.edge_posting` is `Some`,
/// or `None` when the caller must load `FlatEdgeTable`.
fn tiny_middle_sound_without_edge_table(
    ts: &TrigramSectionData,
    no_edges: bool,
    min_chunk_raw_len: usize,
    w_max_match: usize,
) -> Option<bool>;

/// Stage 1 output of `lookup_edge_posting_boundary` (`search.rs:5704–5774`).
enum EdgePostingBoundaryPlan {
    Skip,
    Fallback,
    NeedBuckets {
        probe_splits: Vec<BoundaryProbeSplit>,
        split_plans: Vec<(BoundarySidePlan, BoundarySidePlan)>,
        tail_bids: Vec<u16>,
        head_bids: Vec<u16>,
    },
}

fn plan_edge_posting_boundary(
    ps: &PackPostscript,
    ts: &TrigramSectionData,
    ep: &EdgePostingMeta,
    needle: &[u8],
    case_insensitive: bool,
    supports_parallel_local_reads: bool,
) -> EdgePostingBoundaryPlan;

/// Stage 2 output of `lookup_edge_posting_boundary` (`search.rs:5778–5837`).
enum EdgePostingBucketsEval {
    Skip,
    Fallback,
    Scored {
        sides: Vec<(BoundarySideFilter, BoundarySideFilter)>,
        aligned_splits: Vec<BoundaryProbeSplit>,
        best_est: usize,
    },
}

#[allow(clippy::too_many_arguments)]
fn eval_edge_posting_boundary_buckets(
    toc: &PackToc,
    ep: &EdgePostingMeta,
    probe_splits: Vec<BoundaryProbeSplit>,
    split_plans: Vec<(BoundarySidePlan, BoundarySidePlan)>,
    tail_bids: &[u16],
    head_bids: &[u16],
    tail_buckets: &[Arc<PostingBucket>],
    head_buckets: &[Arc<PostingBucket>],
) -> Result<EdgePostingBucketsEval, FormatError>;

/// Stage 3 of `lookup_edge_posting_boundary` (`search.rs:5838–5905`).
/// Collects `cand_cids` iff `best_est <= max_out_cids` (guarding `let (Some((best_left, best_right)), Some(best_ps)) = (sides.first(), aligned_splits.first()) else { return EdgePostingBoundary::Fallback; };`
/// so direct calls on empty inputs never panic; `max_out_cids == 0` NEVER sieves because every `Scored` split has `best_est >= 1`),
/// refines against `edge_table` iff `Some`, and returns `Skip` if `out.is_empty()`.
fn finish_edge_posting_boundary(
    toc: &PackToc,
    sides: Vec<(BoundarySideFilter, BoundarySideFilter)>,
    aligned_splits: Vec<BoundaryProbeSplit>,
    best_est: usize,
    case_insensitive: bool,
    max_out_cids: usize,
    edge_table: Option<&FlatEdgeTable>,
) -> EdgePostingBoundary;

/// Stage 1 output of `build_boundary_pair_filter_from_main_pb02` (`search.rs:5982–6002`).
enum MainPb02BoundaryPlan {
    None,
    RejectAll,
    NeedBuckets {
        probe_splits: Vec<BoundaryProbeSplit>,
        split_plans: Vec<(BoundarySidePlan, BoundarySidePlan)>,
        all_bids: Vec<u16>,
    },
}

fn plan_main_pb02_boundary_filter(
    supports_parallel_local_reads: bool,
    ps: &PackPostscript,
    ts: &TrigramSectionData,
    needle: &[u8],
    case_insensitive: bool,
) -> MainPb02BoundaryPlan;

fn finish_main_pb02_boundary_filter(
    toc: &PackToc,
    ts: &TrigramSectionData,
    meta: &PostingIndexMeta,
    probe_splits: Vec<BoundaryProbeSplit>,
    split_plans: Vec<(BoundarySidePlan, BoundarySidePlan)>,
    all_bids: &[u16],
    buckets: &[Arc<PostingBucket>],
) -> Result<Option<(BoundaryPairFilter, Vec<BoundaryProbeSplit>)>, FormatError>;

/// Pre-I/O short-circuit check of `sieve_boundary_filter_with_edge_table` (`search.rs:6498–6508`).
/// Returns `Some(Skip)` for `RejectAll`, `Some(Fallback)` if `!unindexed_frames.is_empty() || splits.is_empty() || splits.len() != aligned_splits.len()`,
/// or `None` when `FlatEdgeTable` must be loaded.
fn precheck_sieve_boundary_filter(
    bf: &BoundaryPairFilter,
    aligned_splits: &[BoundaryProbeSplit],
) -> Option<SievedBoundary>;

/// Pure post-load body of `sieve_boundary_filter_with_edge_table` (`search.rs:6498–6581`, infallible, 0 I/O).
fn sieve_boundary_filter_with_loaded_edge_table(
    toc: &PackToc,
    edge_table: &FlatEdgeTable,
    bf: &BoundaryPairFilter,
    aligned_splits: &[BoundaryProbeSplit],
    case_insensitive: bool,
    max_pre_sieve_cids: usize,
    max_out_cids: usize,
) -> SievedBoundary;

/// Shared per-frame scan + `RetainedPackChunks` / `SameFrameSiblings` retention body of `scan_short_needle_step_a` (`search.rs:2054–2137`).
fn scan_short_needle_frame(
    toc_chunks: &[ChunkLoc],
    m: &mut NeedleMatcher,
    chunk_spans: &mut Vec<(u32, usize, usize)>,
    decoded: &[u8],
    cids: &[u32],
    retain_ctx: Option<&([u8; 16], RetainedPackChunks, Arc<SameFrameSiblings>)>,
) -> Result<Option<Vec<u32>>, FormatError>;

/// Post-fetch half of `scan_short_needle_step_a` over already-fetched `(frame_groups, fetched_frames, dict)`.
#[allow(clippy::too_many_arguments)]
fn scan_short_needle_fetched_frames(
    pack: &ChunkPackReader,
    frame_groups: Vec<(u32, Vec<u32>)>,
    fetched_frames: Vec<Bytes>,
    dict: Option<Arc<PackDecoderDict>>,
    bitset_words: usize,
    needle: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    retain: Option<([u8; 16], &RetainedPackChunks)>,
    cancel: Option<&Arc<dyn CancelFlag>>,
    build_siblings: impl FnOnce(&[ChunkLoc]) -> SameFrameSiblings,
) -> Result<(Vec<u64>, bool), FormatError>;
```

### Steps
1. **`crates/format/src/payload/pack.rs` & `crates/format/src/sans_io.rs`:**
   - Implement `decompress_fetched_frame_groups_as_bytes_with_toc` (validating `fetched_frames.len() == frame_groups.len()` with `FormatError::Corrupt { reason: "pack fetch frame count mismatch" }`, looping `decompress_frame_chunks_as_bytes_with_toc`).
   - Have `sans_io.rs`'s `PackFetchMachine::finish` (`sans_io.rs:750–783`) call `decompress_fetched_frame_groups_as_bytes_with_toc(&self.opened.toc, frame_groups, &frames, self.decoded_dict.as_deref())`.
   - Implement `ChunkPackReader::read_chunks_as_bytes`: immediately return `Ok(HashMap::new())` when `chunk_ids.is_empty()` (preserving 0 `read_ranges` calls on empty input!), then delegate to `check_chunks_budget` → `prepare_frame_chunk_groups` → `fetch_frames_and_dict` → `decompress_fetched_frame_groups_as_bytes_with_toc`. Delegate `ChunkPackReader::read_chunks` (`pack.rs:3910–4006`) directly to `read_chunks_as_bytes` mapping `(cid, bytes.to_vec())`, and **delete** the now-orphaned private method `ChunkPackReader::resolve_or_append_dict_range` (`pack.rs:3751–3764`, whose sole caller was `read_chunks`; `resolve_or_append_dict_range_for_toc` stays live via `prepare_frame_chunk_groups_for_toc`) so `-D warnings` has 0 `dead_code`.
   - Extract `ChunkPackReader::scan_fetched_frames_parallel_static_cancellable` from the `else` branch of `scan_frames_parallel_static_cancellable` (`pack.rs:4722–4778`), having `scan_frames_parallel_static_cancellable`'s `else` branch call `fetch_frames_and_dict` then return `self.scan_fetched_frames_parallel_static_cancellable(...)`. Keep the local-parallel `if` branch (`4677–4718`) 100% untouched.
2. **`crates/format/src/payload/search.rs`:**
   - Factor `match_edge_pairs_with_table` out of `match_edge_pairs_for_window` (`search.rs:1941–2012`): guard `if distinct_pairs.is_empty() { return Ok(HashSet::default()); }` and `if cancel.is_some_and(|c| c.is_cancelled()) { return Err(FormatError::Cancelled); }` at entry inside `match_edge_pairs_with_table` too (for direct M2b-c callers), and keep those same pre-I/O checks in `match_edge_pairs_for_window` before `pack.read_edge_table_flat()?` so empty/cancelled calls skip loading the edge table.
   - Factor `select_best_short_window_with_trigram` out of `select_best_short_window` (`search.rs:4747–4797`): in `select_best_short_window`, keep the empty `>= 5 B` candidate pre-check (`search.rs:4752–4760`) BEFORE loading `pack.trigram_section_cached()?` so needles with no valid window never trigger a wasted `TS03` read, then delegate to `select_best_short_window_with_trigram`; call `select_best_short_window_with_trigram(Some(ts), needle, case_insensitive)` directly in `prepare_cr01_pack_plan` (`search.rs:6772`, where `ts` is already loaded).
   - Factor `tiny_middle_sound_without_edge_table` out of `tiny_middle_sound_for_window` (`search.rs:5676–5692`) and delegate directly.
   - Split `lookup_edge_posting_boundary` (`search.rs:5696–5906`) into `plan_edge_posting_boundary` → `eval_edge_posting_boundary_buckets` → `finish_edge_posting_boundary`, and delegate `lookup_edge_posting_boundary` directly:
     - Stage 1 (`plan_edge_posting_boundary`) → if `NeedBuckets`, load via `pack.load_edge_posting_buckets_both(&tail_bids, &head_bids)?` → Stage 2 (`eval_edge_posting_boundary_buckets`) → if `Scored`, conditionally load `let edge_table = if best_est <= max_out_cids && (pack.supports_parallel_local_reads() || pack.edge_table_is_cached()) { Some(pack.read_edge_table_flat()?) } else { None };` → Stage 3 (`finish_edge_posting_boundary(..., edge_table.as_deref())`).
   - Split `build_boundary_pair_filter_from_main_pb02` (`search.rs:5976–6082`) into `plan_main_pb02_boundary_filter` → `finish_main_pb02_boundary_filter`, delegating directly (keeping `if all_bids.is_empty() { Vec::new() } else { pack.load_posting_buckets(&all_bids)? }`).
   - Split `sieve_boundary_filter_with_edge_table` (`search.rs:6490–6582`) into `precheck_sieve_boundary_filter` → `sieve_boundary_filter_with_loaded_edge_table`, delegating directly (0 `FlatEdgeTable` reads when precheck returns `Some(_)`).
   - Factor `scan_short_needle_frame` and `scan_short_needle_fetched_frames` out of `scan_short_needle_step_a` (`search.rs:2015–2148`):
     - Keep `if surviving_chunks.is_empty() { return Ok((vec![0u64; bitset_words], false)); }` ONCE at the top of `scan_short_needle_step_a` BEFORE branching on `pack.supports_parallel_local_reads()` (preserving exact cancelled + empty-input behavior on both local and remote packs!).
     - When `pack.supports_parallel_local_reads()`: call `pack.scan_frames_parallel_static_cancellable` using `scan_short_needle_frame` (preserves per-frame local parallel I/O 100%).
     - When `!pack.supports_parallel_local_reads()`: check `cancel`, call `pack.prepare_and_fetch_frames(surviving_chunks)?`, and delegate directly to `scan_short_needle_fetched_frames(...)` (identical 1-wave coalesced fetch + live non-test caller!).

### Tests
- `payload::pack::tests::decompress_fetched_frame_groups_and_scan_fetched_frames_validate_counts`: verifies `decompress_fetched_frame_groups_as_bytes_with_toc` and `scan_fetched_frames_parallel_static_cancellable` reject `fetched_frames.len() != frame_groups.len()` as `FormatError::Corrupt`, short-circuit empty inputs, honor `AtomicCancelFlag`, and match `read_chunks` / `scan_frames_parallel_static_cancellable` byte-for-byte.
- `payload::search::tests::cr01_boundary_and_window_plan_finish_splits_preserve_behavior`: exercises `tiny_middle_sound_without_edge_table` (`Some(true)`, `Some(false)`, `None`), 3-stage `lookup_edge_posting_boundary` (both `max_out_cids == 0` never sieving and `max_out_cids > 0` with `edge_table: Some` vs `None`), `plan_main_pb02_boundary_filter` (`None` / `RejectAll` / `NeedBuckets`), and `precheck_sieve_boundary_filter` (`Skip` / `Fallback` / `None`).
- All existing tests in `payload/pack.rs`, `payload/search.rs`, and `reader/eval.rs` pass unchanged.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`refactor(format): split pack post-fetch scanners and CR01 boundary/window helpers into plan/finish functions`

---

## Phase 2b-b.3 — Behavior-Preserving Multi-MB Search `plan_*`/`finish_*` Splits

**Goal:** Split `payload/search.rs`'s multi-MB search I/O functions (`filter_needed_bits_by_trigram`, `prepare_long_needle_posting_pruning`, `scan_long_needle_unified_wave`, `fetch_chunks_for_long_needle`) into pure `plan_*` / `finish_*` helpers — preserving exact GET counts, local parallel I/O, and budget-before-cancel ordering (leaving `postscript_can_short_circuit_needle` untouched for M2b-c).

### Edit
- `crates/format/src/payload/search.rs`

### Contracts

```rust
// crates/format/src/payload/search.rs — Pure zero-I/O splits for multi-MB short & long needle search:

/// Updated from `&ChunkPackReader` (`search.rs:6995, 7041`) to `&PackToc` (zero I/O, only reads `toc.frames`/`toc.chunks`).
fn append_unindexed_needed_bits(
    toc: &PackToc,
    needed_bits: &[u64],
    unindexed_frames: &[u32],
    out: &mut Vec<u32>,
) -> Result<(), FormatError>;

fn filter_needed_bits_with_intersection(
    toc: &PackToc,
    ts: &TrigramSectionData,
    meta: &PostingIndexMeta,
    needed_bits: &[u64],
    pack_chunk_count: usize,
    intersection: PostingIntersection,
) -> Result<Vec<u32>, FormatError>;

/// Stage 1 output of `filter_needed_bits_by_trigram` (`search.rs:7207–7219`).
enum NeededBitsTrigramPlan {
    SkipAll,
    KeepAll,
    NeedBuckets {
        exact: Vec<u32>,
        disjunctive: Vec<TrigramAlt>,
        bucket_ids: Vec<u16>,
    },
}

/// Returns `SkipAll` on pack bloom reject, `KeepAll` when `ts.posting_meta` is `None` or `bucket_ids` is empty
/// (matching `load_and_intersect_probes` returning `PostingIntersection::All`), else `NeedBuckets`.
fn plan_needed_bits_trigram_postings(
    ts: &TrigramSectionData,
    probes: &NeedleTrigramProbes,
    supports_parallel_local_reads: bool,
) -> NeededBitsTrigramPlan;

#[allow(clippy::too_many_arguments)]
fn finish_needed_bits_trigram_postings(
    toc: &PackToc,
    ts: &TrigramSectionData,
    meta: &PostingIndexMeta,
    needed_bits: &[u64],
    pack_chunk_count: usize,
    bucket_ids: &[u16],
    buckets: &[Arc<PostingBucket>],
    exact: &[u32],
    disjunctive: &[TrigramAlt],
) -> Result<Vec<u32>, FormatError>;

/// Stage 1 types of `prepare_long_needle_posting_pruning` (`search.rs:3689–3752`).
enum LongNeedleSinglePlan {
    None,
    SkipAll,
    KeepAll,
    Intersect(Vec<u32>, Vec<TrigramAlt>),
}

struct LongNeedlePostingPlan {
    single_plan: LongNeedleSinglePlan,
    disjoint_probes: Vec<TrigramAlt>,
    prefetch_bids: Vec<u16>,
}

#[allow(clippy::too_many_arguments)]
fn plan_long_needle_posting_pruning(
    ts: &TrigramSectionData,
    meta: &PostingIndexMeta,
    supports_parallel_local_reads: bool,
    any_single: bool,
    has_multi_rows: bool,
    pack_chunk_count: usize,
    needle: &[u8],
    case_insensitive: bool,
) -> LongNeedlePostingPlan;

fn finish_long_needle_posting_pruning(
    toc: &PackToc,
    ts: &TrigramSectionData,
    meta: &PostingIndexMeta,
    plan: &LongNeedlePostingPlan,
    prefetched_buckets: &[Arc<PostingBucket>],
    single_needed_bits: &[u64],
    pack_chunk_count: usize,
) -> Result<(Vec<u32>, Option<DisjointPostingProbe>), FormatError>;

/// Stage 1 output of `scan_long_needle_unified_wave` Case 4 (`search.rs:3918–3929`).
/// Enforces `check_chunks_budget_with_toc(toc, &multi_cids, &mut 0, &mut 0)?` on `multi_cids` ONLY (never `combined_cids`!).
struct LongNeedleUnifiedPlan {
    multi_cids_len: usize,
    surviving_single_bits: Vec<u64>,
    combined_cids: Vec<u32>,
}

fn plan_long_needle_unified_wave_cids(
    toc: &PackToc,
    surviving_single_cids: &[u32],
    multi_needed_bits: &[u64],
    bitset_words: usize,
) -> Result<LongNeedleUnifiedPlan, FormatError>;

/// Per-frame hits returned by `scan_long_needle_unified_frame` (`(matched_single_cids, extracted_multi_chunks)`),
/// keeping `clippy::type_complexity` clean under `-D warnings`.
type UnifiedLongNeedleFrameHits = (Vec<u32>, Vec<(u32, Bytes)>);

/// Pure per-frame scan + retention + multi-chunk extraction body of `scan_long_needle_unified_wave` (`search.rs:3955–4015`).
#[allow(clippy::too_many_arguments)]
fn scan_long_needle_unified_frame(
    toc_chunks: &[ChunkLoc],
    single_bits: &[u64],
    multi_bits: &[u64],
    m: &mut NeedleMatcher,
    single_spans: &mut Vec<(u32, usize, usize)>,
    decoded: &[u8],
    cids: &[u32],
    retain_ctx: Option<&([u8; 16], RetainedPackChunks)>,
) -> Result<Option<UnifiedLongNeedleFrameHits>, FormatError>;

/// Pure post-frame reducer of `scan_long_needle_unified_wave` (`search.rs:4019–4036`).
fn collect_unified_long_needle_wave(
    frame_results: Vec<UnifiedLongNeedleFrameHits>,
    bitset_words: usize,
    multi_cids_len: usize,
) -> UnifiedLongNeedleWave;

/// Post-fetch half of `scan_long_needle_unified_wave` Case 4 over already-fetched `(frame_groups, fetched_frames, dict)`.
#[allow(clippy::too_many_arguments)]
fn scan_long_needle_unified_fetched_frames(
    pack: &ChunkPackReader,
    frame_groups: Vec<(u32, Vec<u32>)>,
    fetched_frames: Vec<Bytes>,
    dict: Option<Arc<PackDecoderDict>>,
    plan: LongNeedleUnifiedPlan,
    multi_needed_bits: &[u64],
    bitset_words: usize,
    needle: &[u8],
    case_insensitive: bool,
    read_threads: usize,
    retain: Option<([u8; 16], &RetainedPackChunks)>,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<UnifiedLongNeedleWave, FormatError>;

/// Post-fetch half of `fetch_chunks_for_long_needle` (`search.rs:2150–2180`) using `scan_fetched_frames_parallel_static_cancellable`.
fn extract_fetched_chunks_for_long_needle(
    pack: &ChunkPackReader,
    frame_groups: Vec<(u32, Vec<u32>)>,
    fetched_frames: Vec<Bytes>,
    dict: Option<Arc<PackDecoderDict>>,
    expected_chunks: usize,
    read_threads: usize,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<HashMap<u32, Bytes>, FormatError>;
```

### Steps
1. Change `append_unindexed_needed_bits` (`search.rs:6995`) and `filter_needed_bits_with_intersection` (`search.rs:7041`) to take `toc: &PackToc` instead of `pack: &ChunkPackReader`, updating all 3 internal call sites (`search.rs:3771, 7180, 7220`).
2. Split `filter_needed_bits_by_trigram` (`search.rs:7187–7228`) into `plan_needed_bits_trigram_postings` + `finish_needed_bits_trigram_postings`, delegating `filter_needed_bits_by_trigram` directly (when matching `NeedBuckets`, re-borrow `let Some(ref meta) = ts.posting_meta else { return Ok(collect_set_bits(needed_bits)); };` — never `.unwrap()`/`.expect()` under `-D warnings`).
3. Split `prepare_long_needle_posting_pruning` (`search.rs:3661–3795`) into `plan_long_needle_posting_pruning` + `finish_long_needle_posting_pruning`, delegating `prepare_long_needle_posting_pruning` directly (keeping `if plan.prefetch_bids.is_empty() { Vec::new() } else { pack.load_posting_buckets(&plan.prefetch_bids)? }`).
4. Split `scan_long_needle_unified_wave` (`search.rs:3872–4037`) Case 4 into `plan_long_needle_unified_wave_cids` (importing `check_chunks_budget_with_toc` from `crate::payload::pack`), `scan_long_needle_unified_frame`, `collect_unified_long_needle_wave`, and `scan_long_needle_unified_fetched_frames`:
   - Preserve exact control-flow & error ordering: no top-level `cancel` check (empty returns `Ok(empty)`, multi-only and combined run budget checks BEFORE `cancel`!).
   - In Case 4: call `plan_long_needle_unified_wave_cids` first; if `pack.supports_parallel_local_reads()`, run `pack.scan_frames_parallel_static_cancellable` using `scan_long_needle_unified_frame` + `collect_unified_long_needle_wave` (preserving local parallel per-frame reads 100%); else check `cancel`, short-circuit `if plan.combined_cids.is_empty() { return Ok(collect_unified_long_needle_wave(Vec::new(), bitset_words, 0)); }` (preserving exact `bitset_words` length and never emitting `read_ranges(&[])`), call `pack.prepare_and_fetch_frames(&plan.combined_cids)?`, and delegate to `scan_long_needle_unified_fetched_frames`.
5. Split `fetch_chunks_for_long_needle` (`search.rs:2150–2180`) by extracting `extract_fetched_chunks_for_long_needle`:
   - Inside `extract_fetched_chunks_for_long_needle`: call `pack.scan_fetched_frames_parallel_static_cancellable` with a per-frame callback that validates each `cid` against `toc_arc.chunks` (`checked_add` + `decoded.get(start..end)` → `FormatError::Corrupt { reason: "chunk slice out of decoded frame bounds" }`), copies slices via `Bytes::copy_from_slice`, and collects all chunks into `HashMap::with_capacity(expected_chunks)`.
   - Keep `collect_set_bits` + `pack.check_chunks_budget` first (preserving exact budget-before-cancel order!).
   - When `!pack.supports_parallel_local_reads()`: check `cancel`, short-circuit `all_needed.is_empty()`, call `pack.prepare_and_fetch_frames(&all_needed)?`, and delegate to `extract_fetched_chunks_for_long_needle`.
   - When `pack.supports_parallel_local_reads()`: keep the existing local parallel / sequential path 100% untouched.
6. Do **not** modify `postscript_can_short_circuit_needle` in this phase (deferred to M2b-c so M2b-b is strictly 0-behavior-change).

### Tests
- `payload::search::tests::multi_mb_search_plan_finish_splits_preserve_behavior`: exercises `plan_needed_bits_trigram_postings` (`SkipAll` / `KeepAll` / `NeedBuckets`), `plan_long_needle_posting_pruning` (combined single + disjoint `prefetch_bids` dedup/sampling), `plan_long_needle_unified_wave_cids` (confirming budget checks `multi_cids` ONLY and not `combined_cids`), and `extract_fetched_chunks_for_long_needle` (parity + `AtomicCancelFlag`).
- All existing `payload/search.rs` tests (including all S3 GET-count, `RetainedPackChunks`, and local-parallel tests) pass unchanged.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`refactor(format): split multi-MB trigram, long-needle, and unified-scan helpers into plan/finish functions`

---

## Phase 2b-b.4 — Behavior-Preserving Reader & `CR01` Eval `plan_*`/`install_*`/`finish_*` Splits

**Goal:** Split `reader/plan.rs` (`fetch_exact_blocks`), `reader/meta.rs` (`lookup_rows_in_rg`), and `reader/eval.rs` (`load_blocks_on_demand`, `eval_inline_fast_path_blocks`, `eval_cr01_col_in_rg`, plus shared `Arc<Cr01PackPlan>` and `pack.read_chunks_as_bytes`) into pure `plan_*` / `install_*` / `finish_*` helpers — with every helper live via its existing sync caller (0 steppers, 0 behavior change, 0 `dead_code`).

### Edit
- `crates/format/src/reader/plan.rs`
- `crates/format/src/reader/meta.rs`
- `crates/format/src/reader/eval.rs`

### Contracts

```rust
// crates/format/src/reader/plan.rs — Exact-block plan/unpack split (delegated to by `fetch_exact_blocks`):

/// Sorts, deduplicates, and validates `raw_ranges` (`s <= e`, else `Corrupt { reason: "invalid block range with start > end" }`).
pub(crate) fn plan_exact_blocks(raw_ranges: &[(u64, u64)]) -> Result<Vec<Range<u64>>, FormatError>;

/// Validates `fetched.len() == ranges.len()` (`"read_ranges returned unexpected span count"`), checks
/// `range.end.checked_sub(range.start)` (`"invalid block range with start > end"`), and validates exact per-range
/// length (`"short read on exact block range"`), building `HashMap<(u64, u64), Bytes>`.
pub(crate) fn unpack_exact_blocks(
    ranges: &[Range<u64>],
    fetched: Vec<Bytes>,
) -> Result<HashMap<(u64, u64), Bytes>, FormatError>;
```

```rust
// crates/format/src/reader/meta.rs — Zero-I/O cached/inline CR01 lookup & map installer (delegated to by `lookup_rows_in_rg`):
// Keep BOTH `lookup_rows_in_rg` and `chunk_row_index` un-gated (NOT `#[cfg(test)]`) in M2b-b since `eval_cr01_col_in_rg` still calls both!

impl ChunkRowIndexCache {
    /// Maps `(bid, range)` from `plan_missing_bucket_ranges` through `fetched` (`Corrupt { reason: "missing fetched cr01 bucket" }`
    /// if absent) and installs them via `self.install_fetched_buckets(&pairs)`.
    pub(crate) fn install_fetched_bucket_map(
        &self,
        missing: &[(usize, (u64, u64))],
        fetched: &HashMap<(u64, u64), Bytes>,
    ) -> Result<(), FormatError>;

    /// Guards `if cids.is_empty() || rg_first_row >= rg_end_row || self.header.entry_count == 0 { return Ok(Vec::new()); }`,
    /// decodes any uncached buckets from `self.inline_section` (0 I/O), and looks up sorted deduped
    /// RG-relative row indices in `rg_first_row..rg_end_row` from `self.buckets` for `(pack_idx, cids)`.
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
// crates/format/src/reader/eval.rs — On-demand block, inline fast-path, & CR01 eval pure splits:

/// Output of [`plan_missing_blocks_on_demand`] (amended during implementation: carries the requested
/// `primary` entries so the installer reproduces `load_blocks_on_demand` exactly).
pub(crate) struct BlocksOnDemandPlan {
    /// Uncached `(start, end)` block ranges, in `blocks` order (the legacy `missing_ranges`).
    pub(crate) missing: Vec<(u64, u64)>,
    /// Requested blocks already in `primary`, filled ONLY when `read_block` is `Map { fallback: Some(_), .. }`
    /// (the legacy `existing_from_primary`).
    pub(crate) carried_from_primary: Vec<((u64, u64), Bytes)>,
}

/// Pure range planner of `CetraReader::load_blocks_on_demand` (`eval.rs:1432–1476`), with the same
/// `stored_len == 0` skip, `overflow_reason` errors and fallback lookup.
/// Returns an empty plan for `BlockCacheReader::Slice`.
pub(crate) fn plan_missing_blocks_on_demand(
    blocks: &[BlockEntry],
    read_block: &BlockCacheReader,
) -> Result<BlocksOnDemandPlan, FormatError>;

/// Pure installer of `CetraReader::load_blocks_on_demand` (`eval.rs:1487–1505`). Callers invoke it only
/// when `plan.missing` is non-empty (otherwise they keep `read_block.clone()`, as the legacy code does).
/// Returns `read_block.clone()` if `read_block` is `BlockCacheReader::Slice`.
/// When `read_block` is `Map { fallback: Some(fb), .. }`: new `primary` = `fetched` plus `carried_from_primary`
/// (inserted after `fetched`, so a carried entry wins on an equal key, as in the legacy loop); `fallback` stays `fb`.
/// Unrequested `primary` entries are dropped, exactly as today (0 read-count change).
/// When `fallback` is `None`, chains `fallback: Some(Arc::clone(primary))` with zero copies.
pub(crate) fn install_blocks_on_demand(
    read_block: &BlockCacheReader,
    carried_from_primary: Vec<((u64, u64), Bytes)>,
    fetched: HashMap<(u64, u64), Bytes>,
) -> BlockCacheReader;

/// Promoted from local struct (`eval.rs:2013–2023`) to `pub(crate)`.
pub(crate) struct SurvivingInlineBlock { ... }

/// Owned `'static + Send` plan produced by `CetraReader::plan_inline_fast_path_blocks` (0 I/O inside!).
pub(crate) struct InlineFastPathPlan {
    pub(crate) items: Vec<SurvivingInlineBlock>,
    pub(crate) missing_full_ranges: Vec<(u64, u64)>,
    /// `plan_missing_blocks_on_demand(&full_blks, read_block)?.carried_from_primary` (amended: needed to
    /// reproduce `load_blocks_on_demand` exactly in sub-wave 1a).
    pub(crate) carried_full_from_primary: Vec<((u64, u64), Bytes)>,
    pub(crate) partial_ranges: Vec<Range<u64>>,
}

impl CetraReader {
    /// Pure range planner for `eval_inline_fast_path_blocks` (`eval.rs:1969–2096`), including `narrow_trigrams`
    /// bloom pruning, `missing_full_ranges`, and sorted/deduped `SplitInline` `partial_ranges`.
    /// Never evaluates items eagerly (cancellation is checked in `finish_inline_fast_path_blocks`!).
    pub(crate) fn plan_inline_fast_path_blocks(
        &self,
        rg_idx: usize,
        needle: &[u8],
        case_insensitive: bool,
        read_block: &BlockCacheReader,
        tasks: Vec<(usize, usize, usize, usize, BlockEntry, Bitmap)>,
    ) -> Result<InlineFastPathPlan, FormatError>;
}

/// Validates `fetched.len() == partial_ranges.len()` (`"short range count on split-inline prefix read"`),
/// checks `range.end.checked_sub(range.start)` (`"invalid block range with start > end"`), and validates exact length
/// (`"short range read on split-inline prefix"`), building `HashMap<(u64, u64), Bytes>`.
pub(crate) fn unpack_split_inline_prefixes(
    partial_ranges: &[Range<u64>],
    fetched: Vec<Bytes>,
) -> Result<HashMap<(u64, u64), Bytes>, FormatError>;

/// Pure post-fetch evaluator of `eval_inline_fast_path_blocks` (`eval.rs:2221–2265`), preserving both
/// sequential & parallel `cancel` checks (including `eval.rs:5985` cancelled empty-`Slice` test!).
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_inline_fast_path_blocks(
    meta: &Arc<CetraFileMeta>,
    rg_idx: usize,
    needle: &[u8],
    case_insensitive: bool,
    pack_chunk_counts: &[usize],
    pack_has_edges: &[bool],
    on_demand: &BlockCacheReader,
    partial_map: HashMap<(u64, u64), Bytes>,
    plan_items: Vec<SurvivingInlineBlock>,
    threads: usize,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<Vec<(usize, Bitmap)>, FormatError>;

/// Pure zero-I/O CR01 column evaluation helpers factored out of `eval_cr01_col_in_rg` (`eval.rs:1508–1954`).
/// All work identically whether `mb_spans`'s 3rd element is sparse `pos` or dense `slot_idx`!
/// `(pos_or_slot, mb_idx, cand_mask)` — matches `collect_cr01_cand_masks`'s `(pos_or_slot, Bitmap)` ordering.
pub(crate) type Cr01CandItem = (usize, usize, Bitmap);
pub(crate) type Cr01DecodedBlock = (usize, Vec<(usize, PayloadRefRow)>);
pub(crate) type Cr01DecodedRow = (usize, usize, Vec<(u16, u32)>);
pub(crate) type Cr01DecodedRows = Vec<Cr01DecodedRow>;

pub(crate) fn apply_cr01_hit_rows(
    hit_rows: &[u32],
    mb_spans: &[(u32, u32, usize)],
    remaining: &mut [Bitmap],
    clause_matched: &mut [Bitmap],
);

/// Sizes each newly created candidate `Bitmap` with `mb_row_count(slot)` (amended after review to keep the legacy sizing source).
pub(crate) fn collect_cr01_cand_masks(
    cand_rows: &[u32],
    mb_spans: &[(u32, u32, usize)],
    remaining: &[Bitmap],
    /// Callers pass `|pos| rg_blocks0[active[pos].0].row_count as usize`.
    mb_row_count: impl Fn(usize) -> usize,
) -> Vec<(usize, Bitmap)>;

pub(crate) fn collect_cr01_cand_blocks(
    meta: &CetraFileMeta,
    rg_idx: usize,
    cidx: usize,
    ancestor_headers: &[usize],
    cand_items: &[Cr01CandItem],
) -> Vec<BlockEntry>;

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_cr01_cand_blocks(
    meta: &CetraFileMeta,
    rg_idx: usize,
    cidx: usize,
    ancestor_headers: &[usize],
    is_varlen_child: bool,
    cand_items: Vec<Cr01CandItem>,
    on_demand: &BlockCacheReader,
    threads: usize,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<Vec<Cr01DecodedBlock>, FormatError>;

pub(crate) fn collect_cr01_short_boundary_pairs(
    decoded_blocks: Vec<Cr01DecodedBlock>,
    filter: &BoundaryPairFilter,
    toc_chunks: &[ChunkLoc],
    pack_chunk_count: usize,
    no_edges: bool,
) -> Result<(Vec<(u32, u32)>, Cr01DecodedRows), FormatError>;

/// Collects, sorts (`sort_unstable()`), and deduplicates (`dedup()`) unique pack chunk IDs across `decoded_blocks`.
pub(crate) fn collect_cr01_long_chunk_ids(
    decoded_blocks: Vec<Cr01DecodedBlock>,
    pack_chunk_count: usize,
    no_edges: bool,
) -> Result<(Vec<u32>, Cr01DecodedRows), FormatError>;

pub(crate) fn match_cr01_long_needle_rows(
    decoded_rows: &[Cr01DecodedRow],
    fetched: &HashMap<u32, Bytes>,
    needle: &[u8],
    case_insensitive: bool,
    cancel: Option<&Arc<dyn CancelFlag>>,
    remaining: &mut [Bitmap],
    clause_matched: &mut [Bitmap],
) -> Result<(), FormatError>;
```

### Steps
1. **`crates/format/src/reader/plan.rs`:**
   - Extract `plan_exact_blocks` and `unpack_exact_blocks` from `fetch_exact_blocks` (`plan.rs:1393–1425`), using `range.end.checked_sub(range.start)` and keeping exact error strings (`"invalid block range with start > end"`, `"read_ranges returned unexpected span count"`, `"short read on exact block range"`).
   - Delegate `fetch_exact_blocks` directly: empty early return → `plan_exact_blocks` → `reader.read_ranges(&ranges)?` → `unpack_exact_blocks(&ranges, fetched)`.
2. **`crates/format/src/reader/meta.rs`:**
   - Extract `ChunkRowIndexCache::install_fetched_bucket_map` (`meta.rs:256–263`) and `ChunkRowIndexCache::lookup_cached_rows_in_rg` (`meta.rs:204–246, 267–295`, repeating the `cids.is_empty() || rg_first_row >= rg_end_row || self.header.entry_count == 0` guard at entry).
   - Delegate `ChunkRowIndexCache::lookup_rows_in_rg` directly: guard `if cids.is_empty() || rg_first_row >= rg_end_row || self.header.entry_count == 0 { return Ok(Vec::new()); }` first, then when `self.inline_section.is_none()` run `plan_missing_bucket_ranges` → fetch → `install_fetched_bucket_map`, then call `self.lookup_cached_rows_in_rg(pack_idx, cids, rg_first_row, rg_end_row)`.
3. **`crates/format/src/reader/eval.rs`:**
   - Add imports for `std::ops::Range` (updating the moved `eval.rs:2027` local from `Vec<std::ops::Range<u64>>` to `Vec<Range<u64>>` so `unused_qualifications` stays clean under `-D warnings`), `crate::format::ChunkLoc`, and `crate::payload::search::BoundaryPairFilter`.
   - Extract `plan_missing_blocks_on_demand` and `install_blocks_on_demand`, delegating `CetraReader::load_blocks_on_demand` (`eval.rs:1432–1505`) directly.
   - Promote `SurvivingInlineBlock`, add `InlineFastPathPlan`, extract `CetraReader::plan_inline_fast_path_blocks`, `unpack_split_inline_prefixes`, and `finish_inline_fast_path_blocks`, and delegate `eval_inline_fast_path_blocks` (`eval.rs:1957–2266`) directly:
     - `plan_inline_fast_path_blocks` → early return `(Vec::new(), read_block.clone())` if `plan.items.is_empty()`.
     - Sub-wave 1a: if `!plan.missing_full_ranges.is_empty()`, fetch via `fetch_exact_blocks` (when `self.staged_exact_reads`) or `fetch_coalesced_blocks(..., self.retained_tail_start)` and install via `install_blocks_on_demand(read_block, plan.carried_full_from_primary, fetched)`; else keep `read_block.clone()`. `plan_inline_fast_path_blocks` fills `missing_full_ranges` and `carried_full_from_primary` from one `plan_missing_blocks_on_demand(&full_blks, read_block)?` call.
     - Sub-wave 1b: if `!plan.partial_ranges.is_empty()`, check `cancel` (`eval.rs:2102`), call `self.reader.read_ranges(&plan.partial_ranges)?`, and unpack via `unpack_split_inline_prefixes`.
     - Call `finish_inline_fast_path_blocks` and return `(hits, on_demand)`.
   - Update `eval_phase1_mbs_batched_payload` (`eval.rs:734, 771`) to store `Arc<Cr01PackPlan>` and update `eval_cr01_col_in_rg` (`eval.rs:1513`) to take `cr01_plan: &Arc<Cr01PackPlan>` (matching `cr01_plan.as_ref()` at `eval.rs:1600, 1756`).
   - Extract the 7 pure CR01 helpers (`apply_cr01_hit_rows`, `collect_cr01_cand_masks`, `collect_cr01_cand_blocks`, `decode_cr01_cand_blocks`, `collect_cr01_short_boundary_pairs`, `collect_cr01_long_chunk_ids`, `match_cr01_long_needle_rows`), have `eval_cr01_col_in_rg` delegate directly to all 7, and replace `pack.read_chunks(&unique_cids)?` + `.map(|(cid, b)| (cid, Bytes::from(b)))` at `eval.rs:1910–1914` with `pack.read_chunks_as_bytes(&unique_cids)?`.

### Tests
- `reader::plan::tests::plan_and_unpack_exact_blocks_validation`: verifies `plan_exact_blocks` (empty, sort+dedup, `start > end` → `Corrupt`) and `unpack_exact_blocks` (count mismatch, `start > end`, short read, exact map).
- `reader::meta::tests::install_fetched_bucket_map_and_lookup_cached_rows_in_rg_paths`: verifies `install_fetched_bucket_map` rejects a missing `(bid, range)` with `"missing fetched cr01 bucket"` and `lookup_cached_rows_in_rg` handles empty/degenerate bounds, inline-section 0-I/O decoding, and missing-bucket `"cr01 bucket missing after install"` errors.
- `reader::eval::tests::install_blocks_on_demand_preserves_primary_across_chained_waves`: verifies `plan_missing_blocks_on_demand` + `install_blocks_on_demand` reproduce `load_blocks_on_demand` exactly when `fallback` is already `Some` (requested `primary` entries carried into the new `primary`, unrequested ones dropped, `fallback` kept) and when `fallback` is `None` (chained), and tests `unpack_split_inline_prefixes` count/`start > end`/length errors.
- Verify ALL existing read-counting & cancellation tests in `reader/eval.rs` (`cr01_inline_header_and_split_inline_s3_1_rtt_and_partial_read`, `eval.rs:5985`, `eval.rs:6273`, `eval.rs:6486`, `eval.rs:6633`) and `reader/tests.rs` (`fetch_exact_blocks_reads_exact_sorted_deduped_ranges`, `staged_exact_reads_lookup_rows_in_rg_is_exact`) pass unchanged!

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`refactor(format): split exact-block, CR01 lookup, on-demand block, inline fast-path, and CR01 eval helpers`
