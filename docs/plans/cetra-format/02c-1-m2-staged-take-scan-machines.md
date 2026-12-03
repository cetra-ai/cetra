# Milestone 2c-1 Plan — Pure-Sync Staged Readers, `TakeRowsMachine`, & `ScanMachine`

## Summary

This plan implements **Milestone 2c-1** of the Cetra format (`cetra-format`) roadmap (`docs/plans/cetra-format/00-design.md` § 6) directly on top of the post-merge `cf/m2b-pack-machines-and-steppers` (`ea34bce`) codebase. In 3 sequential phases (`2c-1.1`–`2c-1.3`), it adds the pure-sync staged I/O infrastructure (`StagedRangeReader`, `StagedPackResolver`, `ChunkPackReader::opened_pack_toc`, `CetraReader::insert_cached_pack`), the shared Sans-I/O step/target types (`IoTarget`, `ScanStep`), the pure-sync (`Send` on native) `TakeRowsMachine` + `drive_take_sync`, and the pure-sync (`Send` on native) `ScanMachine` (covering all scan modes, `CR01` / non-`CR01` / `SplitInline` / `L0P2` / nested `List<Struct<..., ExternalPayload>>` substring search via M2b-c's compiled steppers, `Point`, `limit`/`sort_desc_hint`, `top_k` via shared `TakeRowsMachine`, cancellation, and `MemoryBudget` rollback) + `drive_scan_sync`, followed by a comprehensive `SimulatedS3Reader` parity, GET-count, cancellation, and error-path test matrix. Zero new crate dependencies are added, and every phase compiles cleanly on native (`x86_64`/`aarch64`), MSRV `1.88.0`, and read-only `wasm32-unknown-unknown` with `-D warnings`.

## Prerequisites

- Milestone 2b-c and the `origin/main` merge (`ea34bce`) are committed on `cf/m2b-pack-machines-and-steppers` and passing `cargo fmt --all -- --check`, `just lint`, `cargo nextest run -p cetra-format --no-fail-fast`, `just check-format-boundary`, `just check-format-msrv`, and `just check-format-wasm`.
- Work in a dedicated git worktree cut from `ea34bce` (never directly on `main`).
- Never run Miri during Milestone 2c-1 (deferred until after all milestones are implemented). Ask before running `cetra_bench`.

## Read First

- `docs/plans/cetra-format/00-design.md` (§ 2.3, § 3 `D-CF-3`–`D-CF-8`, § 6 Milestones 2b-c & 2c-1)
- `AGENTS.md` (no compatibility shims, no placeholders, no `unwrap()`/`expect()` outside tests without invariant comment, `unsafe_code = "deny"` on `crates/format`, privacy-safe `Debug`/logs/errors)
- `crates/format/src/lib.rs`
- `crates/format/src/io.rs` (`RangeReader`, `SubRangeReader`, `TailCachedReader`, `validate_range`, `resolve_pack_location`, `SimulatedS3Reader`)
- `crates/format/src/sans_io.rs` (`OpenMachine`, `PackOpenMachine`, `OpenedPackToc`, `PackFetchMachine`, `PackSearchMachine`)
- `crates/format/src/payload/mod.rs` (`FlatPayloadRefs`, `parse_varlen_payload_refs_body`, `decode_payload_refs_flat`)
- `crates/format/src/payload/pack.rs` (`ChunkPackReader`, `from_opened_with_reader`, `toc_arc`, `read_pack_ranges_raw`, `plan_pack_coalesced_ranges`, `prepare_frame_chunk_groups`, `plan_trigram_range`, `install_trigram_section`)
- `crates/format/src/payload/search.rs` (`Cr01PackPlanStepper`, `PackRowSearchStepper`, `PackSearchWave`, `postscript_can_short_circuit_needle`, `pack_short_circuits_all`, `RetainedPackChunks`, `Cr01PackPlan`)
- `crates/format/src/reader/meta.rs` (`CetraFileMeta`, `resolve_field_paths_and_proj_schema`, `resolve_field_path`, `collect_proj_payload_cols`, `collect_missing_lazy_entries`, `load_inline_lazy_indexes`, `fetch_blocks_and_lazy`, `blooms_may_match`, `resolve_pack`)
- `crates/format/src/reader/mod.rs` (`open_with_shared_meta_staged`, `ReaderCaches`, `P2CandidateFetch`, `load_l0_dir`, `rg_pruned_by_external_packs`, `can_defer_payload_p1_via_cr01`, `collect_deferred_p1_cols`, `collect_p2_candidate_ranges_and_dicts`, `take_rows_inner`, `take_rows_with_limits_and_map_proj`, `build_dict_sub_bitmaps`, `refresh_dict_sub_bitmaps`, `truncate_batch_selection`, `truncate_batch_selection_tail`, `TAKE_COALESCE_MAX_ROWS`, `TAKE_COALESCE_MAX_BYTES`, `estimate_batch_bytes`, `flush_take_run`, `PackResolver`)
- `crates/format/src/reader/plan.rs` (`plan_coalesced_blocks`, `fetch_exact_blocks`, `BlockCacheReader`, `RgIoPlan`, `ActiveMiniBlock`, `TakeMiniBlock`, `prune_rg_mini_blocks`, `build_rg_io_plan`, `candidate_rg_range`, `resolve_filter_expr`, `collect_filter_expr_dict_cols`, `resolve_time_column`, `is_sort_col0_mb_monotonic`)
- `crates/format/src/reader/eval.rs` (`AncestorChainMap`, `decode_ancestor_chain_map`, `InlineFastPathStepper`, `CetraRangesWave`, `Cr01ColEvalStepper`, `Cr01ColEvalWave`, `compute_inline_fast_path_meta`, `PayloadOrGroup`, `InlineFastPathMeta`, `group_payload_or_disjuncts`, `eval_phase1_mb_narrow`, `eval_narrow_sub_disjunct`, `trim_bitmap_mask`, `is_always_false_pred`, `is_supported_id_lookup_type`, `is_payload_blk_all_null`)
- `crates/format/src/reader/payload.rs` (`PHASE2_PAYLOAD_WAVE_TARGET_BYTES`, `CollectedChunkRefs`, `PayloadWavePlan`, `ResolvedChunks`, `L0HeaderInfo`, `L0PayloadDir`, `L0FramePlan`, `L0PayloadSource`, `ParsedL0Payload`, `ensure_rg_payload_refs_decoded`, `plan_payload_waves`, `split_payload_waves_multi`, `resolve_rg_payload_chunks_from_by_pack`, `collect_chunk_refs_for_mbs`, `measure_external_pack_bytes`, `max_mb_col_decoded_bytes`, `resolve_external_pack_chunks`, `scan_mb_pass1`, `eval_l0_local_chunks_substring`, `clone_decoded_p1_for_wave`)
- `crates/format/src/reader/materialize.rs` (`materialize_phase2_mbs`, `materialize_take_mbs`, `mask_from_indices`)
- `crates/format/src/reader/stream.rs` (`CetraScanIter::new`, `CoalesceMode::Auto`, `Point`, unfiltered, filtered Wave 1 / Wave 2, `next_mb_from_active_rg`)
- `crates/format/src/reader/top_k.rs` (`TopKOrderedRg`, `SharedTopKP1Plan`, `TopKKey`, `TopKHeapEntry`, `block_top_k_bounds`, `block_pruned_by_heap`, `push_column_top_k`, `plan_top_k_candidate_rgs`, `plan_shared_top_k_p1_wave`, `validate_top_k_spec`, `effective_top_k_limit`, `concat_and_reorder_top_k_batches`)

## What It Is, and What It Is Not

- **What works when Milestone 2c-1 is done:**
  - `StagedRangeReader` (`crates/format/src/io.rs`) serves zero-copy slices from `retained_tail` or staged buffers, assembles straddling/adjacent spans without I/O, computes exact uncovered `missing_subranges`, evicts transient wave bytes via `clear_staged()` without losing `retained_tail`, always returns `supports_parallel_local_reads() == false`, and fails loudly with `FormatError::Corrupt { reason: "unstaged byte range" }` on any un-staged read.
  - `IoTarget`, `ScanStep`, `TakeRowsMachine`, `ScanMachine`, `drive_take_sync`, and `drive_scan_sync` are exported from `cetra_format` (and `cetra_format::sans_io`), compile on both native (`Send`) and `wasm32-unknown-unknown --no-default-features` (`-D warnings`), and pass full parity + S3 GET-count assertions against `CetraReader` / `CetraScanIter`.
  - All `ScanMachine` / `TakeRowsMachine` pack searches, `CR01` evaluations, `SplitInline` fast paths, `L0P2` reads, `Point` lookups, `limit`/`desc_limit`, and `top_k` scans reuse the compiled M2a/M2b-c helpers and wave steppers with zero `block_on`, zero duplicated search logic, and zero double frame decompression.
- **What is out of scope:**
  - Async `Send`/`!Send` traits and drivers (`AsyncRangeReader`, `AsyncPackResolver`, `AsyncCetraReader`, `AsyncCetraScanStream`) and optional `object_store` / `hf://` feature → **Milestone 2c-2**.
  - Optional `arrow` `RecordBatch` API and wire format `v1` freeze → **Milestone 2d**.

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D-CF-3** | `cetra-format` stays `Apache-2.0`, `publish = true`, MSRV `1.88`, zero workspace deps. |
| **D-CF-4** | Dual-mode `.ctpk` (embedded default via `FLAG_EMBEDDED_PACK`, external `<uuid>.ctpk` + optional `FLAG_HAS_PACK_PATHS`). |
| **D-CF-8** | Pure-sync Sans-I/O state machines (`OpenMachine`, `PackOpenMachine`, `PackFetchMachine`, `PackSearchMachine`, `TakeRowsMachine`, `ScanMachine`) drive sync, async `Send`, and `wasm32` `!Send` callers with zero `block_on`. |
| **User M2c Split** | Split M2c into M2c-1 (pure-sync staged readers, `TakeRowsMachine`, `ScanMachine`, sync drivers; 0 new deps) and M2c-2 (async drivers + optional `object_store`/`hf://`). |
| **User Miri** | Skip Miri during implementation; Miri runs once after all milestones are implemented. |

## Versions

No new dependencies are added in Milestone 2c-1 (`Cargo.toml` and `Cargo.lock` do not change).

## Phase Dependency Graph

```text
Phase 2c-1.1 (StagedRangeReader + Pack/Reader Glue + StagedPackResolver + TakeRowsMachine + drive_take_sync)
   │   Edit: crates/format/src/{io.rs, payload/pack.rs, reader/meta.rs, reader/payload.rs, sans_io.rs, sans_io/take.rs (new), lib.rs}
   ▼
Phase 2c-1.2 (Pure-Sync ScanMachine [All Scan Modes + Wave Steppers + Top-K] + drive_scan_sync)
   │   Edit: crates/format/src/{payload/search.rs, reader/payload.rs, sans_io.rs, sans_io/scan.rs (new), lib.rs}
   ▼
Phase 2c-1.3 (Comprehensive SimulatedS3Reader Parity, GET-Count, Cancellation, & Budget Matrix)
       Edit: crates/format/src/{sans_io.rs, sans_io/scan_tests.rs (new)}
```

All three phases run sequentially in one worktree.

---

## Phase 2c-1.1 — `StagedRangeReader`, Glue Additions, `StagedPackResolver`, `TakeRowsMachine`, & `drive_take_sync`

**Goal:** Add `StagedRangeReader`, `ChunkPackReader::opened_pack_toc`, `CetraReader::insert_cached_pack`, the 7 `TakeRowsMachine`-used `pub(crate)` widenings in `reader/payload.rs`, `IoTarget`, `ScanStep`, `StagedPackResolver`, pure-sync (`Send` on native) `TakeRowsMachine`, and `drive_take_sync`.

### Edit
- `crates/format/src/io.rs`
- `crates/format/src/payload/pack.rs`
- `crates/format/src/reader/meta.rs`
- `crates/format/src/reader/payload.rs`
- `crates/format/src/sans_io.rs`
- `crates/format/src/sans_io/take.rs` *(new)*
- `crates/format/src/lib.rs`

### Contracts

```rust
// crates/format/src/io.rs — Pure-sync staged RangeReader (used by TakeRowsMachine, ScanMachine, & StagedPackResolver):

/// In-memory [`RangeReader`] serving exact pre-staged byte ranges and an optional immutable
/// `retained_tail`, failing with `FormatError::Corrupt { reason: "unstaged byte range" }` on any
/// un-staged read. Always reports `supports_parallel_local_reads() == false`.
/// Manual privacy-safe `fmt::Debug` (logs `file_len`, `is_remote`, `retained_tail_len`, `staged_count` only).
pub(crate) struct StagedRangeReader {
    file_len: u64,
    is_remote: bool,
    retained_tail: Option<(u64, Bytes)>,
    staged: Mutex<Vec<(Range<u64>, Bytes)>>,
}

impl StagedRangeReader {
    /// Validates that `retained_tail` (if `Some((tail_start, tail))`) does not overflow `u64`
    /// (`BoundsExceeded`) and satisfies `tail_start + tail.len() <= file_len` (`Corrupt`, matching
    /// `TailCachedReader::new`). Normalizes an empty `tail` (`tail.is_empty()`) to `None` after
    /// validating `tail_start <= file_len` so `retained_tail_start()` never returns `Some` for 0 bytes.
    pub(crate) fn new(
        file_len: u64,
        is_remote: bool,
        retained_tail: Option<(u64, Bytes)>,
    ) -> Result<Self, FormatError>;

    pub(crate) fn retained_tail_start(&self) -> Option<u64>;

    /// Returns the clipped overlap of `self.retained_tail` with `range` as `(overlap_start, slice)`,
    /// using exact `tail_start..tail_start + tail.len()` (never assuming `tail_end == file_len`).
    /// Returns `None` when there is no tail or the overlap is empty.
    /// Takes `&Range<u64>` to satisfy `clippy::needless_pass_by_value` (`-D warnings`).
    pub(crate) fn retained_tail_slice(&self, range: &Range<u64>) -> Option<(u64, Bytes)>;

    /// Validates all `ranges` against `0..=file_len` (`validate_range`), subtracts `retained_tail`
    /// and all currently staged ranges, and returns sorted non-overlapping uncovered sub-ranges
    /// (merging overlapping/adjacent missing sub-ranges without coalescing across gaps).
    pub(crate) fn missing_subranges(
        &self,
        ranges: &[Range<u64>],
    ) -> Result<Vec<Range<u64>>, FormatError>;

    /// Atomically validates `ranges.len() == bufs.len()`, every range against `0..=file_len`, and
    /// `buf.len() as u64 == r.end - r.start` (`FormatError::Corrupt` on mismatch) BEFORE mutating
    /// `self.staged`, then appends each non-empty `(range, buf)`.
    pub(crate) fn insert_ranges(
        &self,
        ranges: &[Range<u64>],
        bufs: Vec<Bytes>,
    ) -> Result<(), FormatError>;

    /// Drops all transient staged ranges while preserving `retained_tail`.
    pub(crate) fn clear_staged(&self);
}
```

```rust
// crates/format/src/payload/pack.rs — Store `retained_tail: Option<(u64, Bytes)>` on ChunkPackReader
// (note: `OpenedPackToc` is already imported at top of `pack.rs`; do NOT qualify `crate::sans_io::OpenedPackToc`
// because `unused_qualifications = "warn"` fails `-D warnings`!):
impl ChunkPackReader {
    /// Reconstructs an [`OpenedPackToc`] view (O(1) `Arc`/`Bytes` clones) for Sans-I/O sync drivers.
    pub(crate) fn opened_pack_toc(&self) -> OpenedPackToc {
        OpenedPackToc {
            toc: Arc::clone(&self.toc),
            file_len: self.reader.file_len(),
            data_end: self.data_end,
            retained_tail: self.retained_tail.clone(),
            inline_dict_framed: self.inline_dict_framed.clone(),
            inline_posting: self.inline_posting.clone(),
            inline_trigram: self.inline_trigram.clone(),
            inline_edge_table: self.inline_edge_table.clone(),
        }
    }
}
```

```rust
// crates/format/src/reader/meta.rs — Right beside `CetraReader::resolve_pack`:
impl CetraReader {
    /// Registers an already-opened [`ChunkPackReader`] directly into `self.caches.packs`
    /// so `resolve_pack` hits the cache with zero I/O (including for embedded `.ctpk` packs
    /// after `StagedRangeReader::clear_staged()` runs).
    pub(crate) fn insert_cached_pack(&self, pack_id: [u8; 16], pack: Arc<ChunkPackReader>) {
        let mut guard = self.caches.lock().unwrap_or_else(|p| p.into_inner());
        guard.packs.insert(pack_id, pack);
    }
}
```

```rust
// crates/format/src/sans_io/take.rs — Shared Sans-I/O Step Types, StagedPackResolver, TakeRowsMachine, & drive_take_sync:

/// Target file for a Sans-I/O range request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IoTarget {
    /// The primary `.cetra` file (also used transparently for embedded `.ctpk` regions).
    Cetra,
    /// An external `.ctpk` pack identified by its 128-bit `pack_id`.
    Pack([u8; 16]),
}

/// Step yielded by [`TakeRowsMachine::poll`] and [`ScanMachine::poll`].
#[derive(Debug)]
pub enum ScanStep {
    /// Driver must attempt to open the external `.ctpk` pack (`pack_id`) via [`PackOpenMachine`]
    /// and call `feed_pack_open(pack_id, Some(opened))`, or `feed_pack_open(pack_id, None)` when
    /// the pack is unavailable (preserving `CetraReader`'s `MissingPack` fallthrough semantics on
    /// 0-match / inline-only rows). Never emitted for embedded `.ctpk` packs.
    NeedPackOpen {
        pack_id: [u8; 16],
        /// Validated relative path (`<uuid>.ctpk` or `pack_paths[i]`).
        relative_path: String,
    },
    /// Driver must fetch `ranges` from `target` (in parallel/coalesced) and pass the returned
    /// `Vec<Bytes>` (exact 1:1 length match) to `feed_ranges(target, bufs)`.
    /// Optional `prefetch_packs` lists external pack IDs the driver MAY speculatively open in
    /// parallel (prefetch failures MUST be ignored; driver only passes them into `feed_pack_open`
    /// if/when `NeedPackOpen` is yielded).
    NeedRanges {
        target: IoTarget,
        ranges: Vec<Range<u64>>,
        prefetch_packs: Vec<([u8; 16], String)>,
    },
    /// One materialized batch (with optional file-global `u64` row IDs; `None` for `TakeRowsMachine`).
    Batch {
        batch: DecodedBatch,
        row_ids: Option<Vec<u64>>,
    },
    /// Take or scan complete. Polling again after `Done` is idempotent and returns `Ok(ScanStep::Done)`.
    Done,
}

/// Pure-sync staged [`PackResolver`] holding per-pack `is_remote = false` [`StagedRangeReader`]s
/// (for both external and embedded `.ctpk` packs) plus `Missing` markers.
pub(super) struct StagedPackResolver { ... }
impl StagedPackResolver {
    pub(super) fn new() -> Self;
    pub(super) fn is_known(&self, pack_id: [u8; 16]) -> bool;
    pub(super) fn is_missing(&self, pack_id: [u8; 16]) -> bool;
    pub(super) fn get_open(
        &self,
        pack_id: [u8; 16],
    ) -> Option<(Arc<StagedRangeReader>, Arc<ChunkPackReader>)>;
    /// Validates `opened.toc.postscript.pack_id == pack_id` (`FormatError::Corrupt` on mismatch,
    /// covering both external and embedded packs!), normalizes an empty `opened.retained_tail` to
    /// `None` (after bounds validation) so `pack.retained_tail_start()` and `pack_staged` agree,
    /// creates an `is_remote = false` `StagedRangeReader` seeded with `opened.retained_tail.clone()`,
    /// constructs `ChunkPackReader::from_opened_with_reader`, stores it in `self`, and calls
    /// `inner_reader.insert_cached_pack(pack_id, Arc::clone(&pack))`.
    pub(super) fn insert_open(
        &self,
        pack_id: [u8; 16],
        opened: OpenedPackToc,
        inner_reader: &CetraReader,
    ) -> Result<(Arc<StagedRangeReader>, Arc<ChunkPackReader>), FormatError>;
    pub(super) fn mark_missing(&self, pack_id: [u8; 16]);
    /// Evicts transient staged ranges across every opened pack (preserving each pack's `retained_tail`).
    pub(super) fn clear_staged(&self);
}

/// Pure-sync state machine for random-access `take_rows` (also reused by `ScanMachine` for `top_k`).
/// Honors `req.projection`, `req.map_projections`, `req.field_paths`, `req.read_threads`, and
/// `req.executor` (via `enter_executor_scope`), and ignores filter/limit/`top_k` fields on
/// `ScanRequest` (matching `CetraReader::take_rows_with_limits_and_map_proj`).
/// Manual privacy-safe `fmt::Debug` (logs row counts, state name, projection len only).
pub struct TakeRowsMachine { ... }
impl TakeRowsMachine {
    pub fn new(
        meta: Arc<CetraFileMeta>,
        is_remote: bool,
        retained_tail: Option<(u64, Bytes)>,
        row_ids: Vec<u64>,
        req: ScanRequest,
    ) -> Result<Self, FormatError>;

    /// Shared-state constructor called directly by `Self::new` (and by `ScanMachine::TopKTake` in
    /// Phase 2c-1.2) so already-opened packs, cached `PackToc`s, dicts, and `L0P2` dirs are reused.
    pub(super) fn new_with_shared_staged(
        staged_cetra: Arc<StagedRangeReader>,
        staged_packs: Arc<StagedPackResolver>,
        inner_reader: Arc<CetraReader>,
        is_remote: bool,
        row_ids: Vec<u64>,
        req: ScanRequest,
    ) -> Result<Self, FormatError>;

    pub fn proj_schema(&self) -> &Arc<FormatSchema>;

    pub fn poll(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<ScanStep, FormatError>;

    pub fn feed_ranges(&mut self, target: IoTarget, bufs: Vec<Bytes>) -> Result<(), FormatError>;

    /// Supplies an opened external pack (`Some(opened)`, validated via `StagedPackResolver::insert_open`)
    /// or signals unavailability (`None` -> marks `Missing` in `StagedPackResolver`).
    pub fn feed_pack_open(
        &mut self,
        pack_id: [u8; 16],
        opened: Option<OpenedPackToc>,
    ) -> Result<(), FormatError>;
}

/// Synchronous driver running [`TakeRowsMachine`] over a [`RangeReader`] + optional [`PackResolver`].
/// Maps `packs: None` and `FormatError::MissingPack` -> `feed_pack_open(pack_id, None)`, propagates
/// non-`MissingPack` errors, uses `ChunkPackReader::opened_pack_toc` and
/// `ChunkPackReader::read_pack_ranges_raw`, and rolls back `budget` to its pre-call `size()` on any
/// error. Zero async, zero `block_on`.
pub fn drive_take_sync(
    machine: &mut TakeRowsMachine,
    reader: &dyn RangeReader,
    packs: Option<&dyn PackResolver>,
    cancel: Option<&Arc<dyn CancelFlag>>,
    budget: Option<&mut (dyn MemoryBudget + '_)>,
) -> Result<Vec<DecodedBatch>, FormatError>;
```

### Steps
1. **`crates/format/src/io.rs`:**
   - Implement `StagedRangeReader` with manual privacy-safe `fmt::Debug` and `RangeReader`:
     - `new`: validate `retained_tail` (`checked_add` → `BoundsExceeded`, `<= file_len` → `Corrupt`), normalizing `tail.is_empty()` to `None`.
     - `retained_tail_start` and `retained_tail_slice`: compute exact `[tail_start .. tail_start + tail.len())` overlap with `range` without assuming `tail_end == file_len`; return `Some((ov_start, tail.slice(..)))` when `ov_start < ov_end`.
     - `missing_subranges`: validate every range with `validate_range(r, self.file_len)?`, skip empty ranges, build sorted merged covered intervals from `retained_tail` + `staged`, subtract covered intervals from each requested range, and sort/merge overlapping or adjacent missing sub-ranges (never coalescing across uncovered gaps).
     - `insert_ranges`: validate `ranges.len() == bufs.len()`, every range with `validate_range`, and every `buf.len() as u64 == r.end - r.start` (`FormatError::Corrupt`) **before** mutating `self.staged`, then push each non-empty `(r.clone(), buf)`.
     - `clear_staged`: clear `staged` while preserving `retained_tail`.
     - `RangeReader::read_range`: validate with `validate_range`; empty range returns `Ok(Bytes::new())`; convert length via `usize::try_from` (`BoundsExceeded` for 32-bit `wasm32` safety); zero-copy fast path from `retained_tail`, else zero-copy fast path from a single `staged` entry, else assemble contiguous bytes across `retained_tail` + `staged` into `BytesMut` (returning `Err(FormatError::Corrupt { reason: "unstaged byte range" })` if any byte in `range` is uncovered).
     - `RangeReader::is_remote(&self) -> bool { self.is_remote }`; `supports_parallel_local_reads(&self) -> bool { false }`.
2. **`crates/format/src/payload/pack.rs`:**
   - Replace `retained_tail_start: Option<u64>` on `ChunkPackReader` with `retained_tail: Option<(u64, Bytes)>`:
     - In `from_opened_with_reader`: clone `retained_tail` (O(1) `Bytes::clone`) before passing it to `TailCachedReader::new`, and store `retained_tail` on `Self`.
     - In `open_with_toc`: store `retained_tail: None`.
     - Update `retained_tail_start(&self)`, `read_ranges_remote_coalesced`, and the 8 existing unit tests in `pack.rs` that access `.retained_tail_start` directly to call `.retained_tail_start()`.
     - Add `pub(crate) fn opened_pack_toc(&self) -> OpenedPackToc` (unqualified `OpenedPackToc` to satisfy `unused_qualifications`).
3. **`crates/format/src/reader/meta.rs`:**
   - Add `pub(crate) fn insert_cached_pack(&self, pack_id: [u8; 16], pack: Arc<ChunkPackReader>)` immediately beside `resolve_pack`.
4. **`crates/format/src/reader/payload.rs`:**
   - Widen ONLY the 7 helpers used by `TakeRowsMachine` to `pub(crate)`: `ensure_rg_payload_refs_decoded`, `collect_chunk_refs_for_mbs`, `measure_external_pack_bytes`, `max_mb_col_decoded_bytes`, `split_payload_waves_multi`, `resolve_external_pack_chunks`, and `clone_decoded_p1_for_wave` (all 7 have live non-test callers in `sans_io/take.rs`).
5. **`crates/format/src/sans_io/take.rs`, `crates/format/src/sans_io.rs`, & `crates/format/src/lib.rs`:**
   - Implement `IoTarget`, `ScanStep`, `StagedPackResolver` (implementing `PackResolver`: `resolve` returns `Ok(Arc::clone(pack))` for `Open`, `Err(FormatError::MissingPack { pack_id })` for `Missing` or unknown; `cached_toc` returns `Some(Arc::clone(pack.toc_arc()))` for `Open`), and reusable `pub(super)` helpers for Phase `2c-1.2`:
     - `pub(super) fn embedded_pack_tail(staged_cetra: &StagedRangeReader, off: u64, len: u64, opened_tail: Option<(u64, Bytes)>) -> Option<(u64, Bytes)>`: compute `emb_end = off.checked_add(len)?`; consider `staged_cetra.retained_tail_slice(&(off..emb_end))` ONLY when `ov_start + ov_bytes.len() as u64 == emb_end` (preserving `ChunkPackReader::retained_tail_start()`'s suffix invariant!), rebase `ov_start - off`, and return whichever of `opened_tail` or rebased slice has strictly larger byte length.
     - `pub(super) fn eligible_prefetch_packs(meta: &CetraFileMeta, is_remote: bool, eligible_query: bool, staged_packs: &StagedPackResolver) -> Result<Vec<([u8; 16], String)>, FormatError>`: returns deduplicated external uncached/non-missing `(pack_id, relative_path)` via `resolve_pack_location` ONLY when `eligible_query && is_remote && !meta.has_embedded_pack() && !meta.schema_meta.pack_ids.is_empty() && meta.schema_meta.pack_ids.len() <= 4`.
     - `pub(super) fn translate_pack_ranges(embedded: Option<(u64, u64)>, pack_id: [u8; 16], ranges: Vec<Range<u64>>) -> Result<(IoTarget, Vec<Range<u64>>), FormatError>`: when `embedded == Some((off, len))`, validate `r.start <= r.end && r.end <= len` (`FormatError::Corrupt`) and translate via `off.checked_add(...)` (`FormatError::BoundsExceeded`) to `(IoTarget::Cetra, translated)`; else return `(IoTarget::Pack(pack_id), ranges)`.
     - **Two-coordinate-space staging protocol (NEVER mix `.cetra` and pack-relative offsets!):**
       * **Rule A — Embedded `PackOpenMachine` (staged in `staged_cetra`, `.cetra`-absolute coordinates):** Translate pack-relative `orig_range` (`0..len`) via `translate_pack_ranges(Some((off, len)), pack_id, vec![orig_range])?` **FIRST** into `.cetra`-absolute `cetra_range`; call `missing = staged_cetra.missing_subranges(&[cetra_range.clone()])?`; if `!missing.is_empty()`, yield `NeedRanges { target: IoTarget::Cetra, ranges: missing, prefetch_packs: Vec::new() }` and insert `(missing, bufs)` into `staged_cetra` on `feed_ranges`; then reconstruct `full_buf = staged_cetra.read_range(cetra_range)?` and pass `full_buf` into `PackOpenMachine::feed(full_buf)?`. When `PackOpenStep::Done(mut opened)` arrives, replace `opened.retained_tail` via `embedded_pack_tail` and register via `staged_packs.insert_open(pack_id, opened, &inner_reader)?` (which also validates `opened.toc.postscript.pack_id == pack_id`).
       * **Rule B — Opened embedded or external pack (staged in `pack_staged`, pack-relative `0..len` coordinates):** Compute pack-relative `pack_missing = pack_staged.missing_subranges(&orig_pack_ranges)?` **FIRST**; if `!pack_missing.is_empty()`, translate *only* the outbound wire request `(wire_target, wire_ranges) = translate_pack_ranges(embedded, pack_id, pack_missing.clone())?`, yield `NeedRanges { target: wire_target, ranges: wire_ranges, prefetch_packs: Vec::new() }`, and on `feed_ranges(target, bufs)` validate `target == wire_target` and insert **`(pack_missing, bufs)` into `pack_staged`** (NOT `staged_cetra`!); then reconstruct `full_bufs = pack_staged.read_ranges(&orig_pack_ranges)?` for the consumer/stepper `feed(...)`.
   - Implement `TakeRowsMachine`:
     - **Validation ordering & `read_threads` in `new` / `new_with_shared_staged`:** Initialize `read_threads = if cfg!(target_arch = "wasm32") { 1 } else { req.read_threads.clamp(1, crate::parallel::MAX_PARALLEL_THREADS) }` once and always pass `self.read_threads` (eliminating `dead_code`/`unused_imports` under `wasm32 -D warnings`). Validate `retained_tail` (in `StagedRangeReader::new`), `req.projection` (bounds check only: `idx >= num_logical` → `FormatError::SchemaMismatch { reason: "projection column index out of bounds" }`; duplicates are permitted just like `take_rows_inner`), `req.field_paths` (`meta.resolve_field_paths_and_proj_schema`), and `req.map_projections` (`String -> usize`, `is_map_utf8()`, matching `CetraScanIter::new`) **BEFORE** early-returning on empty/out-of-bounds `row_ids` or empty file.
     - Sort and deduplicate `row_ids` and filter to `< meta.postscript.row_count` matching `take_rows_inner`. If `row_ids.is_empty() || meta.postscript.row_count == 0 || meta.col_dir.is_empty() || meta.rg_dir.is_empty() || total_valid_rows == 0`, enter an empty state that checks `cancel` on first `poll()` and then returns `Ok(ScanStep::Done)` (0 GETs). If `proj_indices.is_empty()`, check `cancel` on first `poll()`, reserve 0 bytes, and yield one `ScanStep::Batch { batch: DecodedBatch::try_new(Arc::clone(&proj_schema), Vec::new(), total_valid_rows, Selection::All)?, row_ids: None }` followed by `Done` (0 data GETs).
     - Partition touched RGs into I/O waves bounded by `IO_WAVE_MAX_BYTES`, matching `take_rows_inner`.
     - **Per RG wave (`FetchRgBlocks`):** Evict prior wave (`staged_cetra.clear_staged()`, `staged_packs.clear_staged()`), collect projected `.cetra` block ranges (`wave_ranges`, honoring `plan.phase2_skip_subcols` and `plan.phase2_map_fast_path`) AND uncached projected lazy `DT01` `wave_dict_cols`, combine `stage_ranges = wave_ranges + inner_reader.collect_missing_lazy_entries(&[], &[], &wave_dict_cols)?` (keeping `wave_ranges` separate so lazy dict blobs don't bloat `block_cache`), coalesce `stage_ranges` via `plan_coalesced_blocks(&stage_ranges, self.is_remote, staged_cetra.retained_tail_start())?`, subtract `staged_cetra.missing_subranges(&spans)?`, attach `eligible_prefetch_packs(..., has_non_null_payload_proj, ...)`, and yield `NeedRanges { Cetra, ranges, prefetch_packs }` if non-empty. Once fed, call `inner_reader.fetch_blocks_and_lazy(&wave_ranges, &[], &[], &wave_dict_cols)?`. When `!has_payload_proj`, immediately wrap `materialize_take_mbs(..., &ResolvedChunks::empty(), &block_reader, self.read_threads)` inside `enter_executor_scope(self.executor.as_ref())` (checking `cancel` between RGs) and push batches into `ready_batches` (reserving on `budget`).
     - **Payload stage (`FetchPayloads`, only when `has_payload_proj`):**
       1. Wrap decode/resolve/materialize calls inside `enter_executor_scope(self.executor.as_ref())` using `self.read_threads`. Decode `PayloadRefs` from `BlockCacheReader::Map(block_cache)` via `ensure_rg_payload_refs_decoded` + `collect_chunk_refs_for_mbs` per touched RG.
       2. **Step 2a (Metadata/pack opening BEFORE measuring/partitioning; handle `l0_cids` and `ext_by_pack` independently!):**
          - For each touched RG with `!l0_cids.is_empty()` and `l0_dir` not yet in `inner_reader.caches.l0_dirs`: if `rg.l0_payload_len == 0`, return `Err(FormatError::Corrupt { reason: "missing L0 local payload region" })`; if `rg.l0_payload_len < 16`, return `Err(FormatError::Corrupt { reason: "truncated L0 payload header" })`; stage `rg.l0_payload_offset .. rg.l0_payload_offset + region_len.min(64 * 1024)` (via `staged_cetra.missing_subranges`), parse `L0PayloadDir::parse_header(&init, region_len)?`, and if `info.frame_blooms_off > init.len()`, stage `init_end .. rg.l0_payload_offset + info.frame_blooms_off as u64`, then call `inner_reader.load_l0_dir(rg_idx)?`. (Zero `L0P2` GETs on inline-only/all-null takes!)
          - For each `pack_idx` in `ext_by_pack`: resolve `pack_id = meta.schema_meta.pack_ids.get(pack_idx as usize).copied().ok_or(FormatError::Corrupt { reason: "payload ref pack_idx out of bounds" })?`. Check `if staged_packs.is_missing(pack_id) { return Err(FormatError::MissingPack { pack_id }); }`. If `!staged_packs.is_known(pack_id)`: if embedded (`meta.embedded_pack()`), open via `PackOpenMachine::new(len, self.is_remote, None)` using **Rule A**; if external, resolve `relative_path` via `resolve_pack_location` and yield `NeedPackOpen { pack_id, relative_path }` (on `feed_pack_open(pack_id, None)`, mark `Missing` and return `Err(FormatError::MissingPack { pack_id })` on next `poll()`).
       3. **Step 2b (`<= PHASE2_PAYLOAD_WAVE_TARGET_BYTES` single wave vs `> 128 MiB` RG/sub-RG partitioning via `split_payload_waves_multi` + `clone_decoded_p1_for_wave`, matching `take_rows_inner`):**
          - Measure total L0 bytes (`l0_dir.measure_chunks_bytes(&l0_cids)`) + external pack bytes (`measure_external_pack_bytes` + `max_mb_col_decoded_bytes`).
          - **Exact per-sub-wave execution order (matching `take_rows_inner` & `ResolvedChunks`'s single-RG L0 map):**
            1. For a `> 128 MiB` single RG split via `split_payload_waves_multi`, build each sub-wave's `wave_mbs` (using `clone_decoded_p1_for_wave` when not the last wave for `pos`) and call `collect_chunk_refs_for_mbs` to get that sub-wave's `(sub_ext_by_pack, sub_l0_cids)`.
            2. **External packs FIRST:** Validate `pack.check_chunks_budget(&cids, &mut ext_chunk_bytes, &mut ext_frame_bytes)?` across all packs in the sub-wave's `ext_by_pack` **before** staging any pack frames; for each pack, call `pack.prepare_frame_chunk_groups(&cids)?` + `plan_pack_coalesced_ranges(&ranges, pack.retained_tail_start())?` (when `self.is_remote`, else exact `ranges`), stage uncovered ranges into `pack_staged` via **Rule B**, and call `inner_reader.resolve_external_pack_chunks(ext_by_pack, self.read_threads)?` to obtain `mut ext_chunks`.
            3. **Per RG in the sub-wave (one RG at a time):** If `!l0_cids.is_empty()`, convert `l0_vec: Vec<u32> = l0_cids.iter().copied().collect()`, validate `l0_dir.check_chunks_budget(&l0_vec, &mut combined_chunk_bytes, &mut combined_frame_bytes)?` seeded with `(ext_chunk_bytes, ext_frame_bytes)`, plan `l0_plan = l0_dir.plan_missing_frame_ranges(&inner_reader.caches, rg_idx, rg.l0_payload_offset, &l0_vec)?`, coalesce & stage `l0_plan.missing` into `staged_cetra` via `plan_coalesced_blocks` + `staged_cetra.missing_subranges`, read `fetched = if l0_plan.missing.is_empty() { HashMap::new() } else { fetch_exact_blocks(staged_cetra.as_ref(), &raw_ranges)? }`, call `l0_entries = l0_dir.install_fetched_frames(&inner_reader.caches, rg_idx, l0_plan, &fetched)?`, `ext_chunks.set_l0(l0_entries)`, `materialize_take_mbs(...)`, `ext_chunks.clear_l0()`, and push materialized batches into `ready_batches` (reserving their bytes on `budget` and adding to `ready_reserved`).
            4. Evict transient payload buffers via **both** `staged_packs.clear_staged()` and `staged_cetra.clear_staged()` after each sub-wave.
     - **Materialize & Cross-Wave Coalescing (`ready_batches` + `pending_run` + exact reservation accounting):**
       - Maintain `ready_batches: VecDeque<(DecodedBatch, usize)>` (recording per-batch `b_reserved = if budget.is_some() { b.memory_bytes() } else { 0 }` at push time so `budget: None` never underflows!), `pending_run: Vec<DecodedBatch>`, `run_rows: usize`, `run_bytes: usize`, `pending_run_reserved: usize`, and `ready_reserved: usize`. **Never** include already-emitted batches in `pending_run_reserved` or `ready_reserved`!
       - Drain `ready_batches` inside `poll()`: peek `(b, _)` at `ready_batches.front()`:
         * Compute `b_rows = b.num_rows()` and `b_bytes = estimate_batch_bytes(b)`.
         * If `!pending_run.is_empty()` and (`run_rows.checked_add(b_rows).is_none_or(|r| r > TAKE_COALESCE_MAX_ROWS)` || `run_bytes.checked_add(b_bytes).is_none_or(|n| n > TAKE_COALESCE_MAX_BYTES)`): flush `pending_run` via `flush_take_run`, reconcile `budget` between `pending_run_reserved` and `merged.memory_bytes()`, and **only after reconciliation succeeds** reset `pending_run_reserved = 0`, `run_rows = 0`, `run_bytes = 0`, and return `Ok(ScanStep::Batch { batch: merged, row_ids: None })` (leaving `b` at the front of `ready_batches` for the next `poll()`!).
         * Otherwise pop `(b, b_reserved)` from `ready_batches`, transfer `b_reserved` from `ready_reserved` into `pending_run_reserved`, update `run_rows`/`run_bytes`, and push `b` into `pending_run`.
       - When no more waves remain and `ready_batches.is_empty()`: if `!pending_run.is_empty()`, flush it via `flush_take_run`, reconcile `budget` (`pending_run_reserved` -> `merged.memory_bytes()`), reset `pending_run_reserved = 0` only after reconciliation succeeds, and yield `Ok(ScanStep::Batch { batch: merged, row_ids: None })`; on the next `poll()`, transition to `Done` and return `Ok(ScanStep::Done)`.
       - On **any** error inside `TakeRowsMachine::poll()`: drop `pending_run` and `ready_batches`, shrink `budget` by `pending_run_reserved + ready_reserved`, reset both to 0, and transition state to `Failed`.
     - **State discipline & executor scope:** Place a single `let _exec_guard = enter_executor_scope(self.executor.as_ref());` at the top of `TakeRowsMachine::poll()` (so every parallel decode/resolve/materialize call honors `req.executor`). Sticky `Failed` on any error from `poll` or invalid `feed_*` (on invalid `feed_*`, immediately drop `pending_run` and `ready_batches`; any subsequent `poll()` in `Failed` shrinks any remaining `pending_run_reserved + ready_reserved` on `budget`, resets both to 0, and returns `Err(FormatError::Corrupt { .. })`); idempotent `poll` while awaiting `NeedRanges` / `NeedPackOpen` or after `Done` (`Ok(ScanStep::Done)`); validate `target` match in `feed_ranges` and `pack_id` match in `feed_pack_open` (`FormatError::Corrupt` on mismatch). Check `cancel` at the start of every `poll()` working step.
     - Implement `drive_take_sync`: capture `res_before = budget.as_ref().map(|b| b.size())`; loop `machine.poll(cancel, budget.as_deref_mut())` handling `NeedPackOpen` (`packs.map(|p| p.resolve(pack_id))` mapping `None` or `Err(MissingPack)` -> `feed_pack_open(pack_id, None)`, propagating other errors, caching `opened_packs`), `NeedRanges` (`reader.read_ranges`, or `opened_packs.get(&pack_id)` with fallback to `packs.resolve(pack_id)` for partially-driven machines, then `pack.read_pack_ranges_raw`), `Batch` (push), `Done` (break); on any error, drop collected batches and shrink `budget` back to `res_before`.
   - Wire `mod take; pub use take::{IoTarget, ScanStep, TakeRowsMachine, drive_take_sync};` in `crates/format/src/sans_io.rs`, and re-export `IoTarget`, `ScanStep`, `TakeRowsMachine`, `drive_take_sync` in `crates/format/src/lib.rs`.

### Tests
- `io::tests::staged_range_reader_serves_tail_staged_straddling_missing_and_rejects_unstaged`: covers `new` bounds validation & empty-tail normalization, zero-copy `retained_tail` hit, `retained_tail_slice` clipping (including `tail_end < file_len`), `missing_subranges` with overlaps/gaps/tail overlap, atomic `insert_ranges` error leaving `staged` unchanged, straddling `staged + retained_tail` assembly, `clear_staged` preserving `retained_tail`, `supports_parallel_local_reads() == false`, and unstaged range → `FormatError::Corrupt { reason: "unstaged byte range" }`.
- `sans_io::take::tests::take_rows_machine_is_send_and_debug_is_privacy_safe`: compile-time `#[cfg(not(target_arch = "wasm32"))]` `assert_send::<TakeRowsMachine>()` (no `write` feature needed), plus a `#[cfg(feature = "write")]` privacy-safe `Debug` check (or minimal `CetraFileMeta` without `CetraWriter` so `cargo test --no-default-features` stays green).
- `#[cfg(feature = "write")] sans_io::take::tests::take_rows_machine_matches_cetra_reader_for_l0_l1_and_nested_payloads`: verifies `TakeRowsMachine` + `drive_take_sync` against `CetraReader::take_rows` / `CetraReader::take_rows_with_limits_and_map_proj` on `L0Fast` (`L0P2` including > 64 KiB two-step dir header AND inline-only/all-null takes asserting 0 `L0P2` GETs), `L1Compact` external `.ctpk`, `L1Compact` embedded `.ctpk` (0 extra GETs when covered by `retained_tail`, plus embedded `pack_id` mismatch → `Corrupt`), spilled lazy-`DT01` dict column (coalesced in Wave 1), nested `List<Struct<..., ExternalPayload>>`, `field_paths`, `map_projections`, duplicate `projection` indices, duplicate/unsorted `row_ids`, 0-column take (0 data GETs), empty/OOB `row_ids`, cross-wave `flush_take_run` coalescing, `MissingPack` (`feed_pack_open(pack_id, None)`), `AtomicCancelFlag`, `FixedMemoryBudget` rollback to `res_before` on error, idempotent re-poll while awaiting and after `Done`, and out-of-order/mismatched `feed_ranges` / `feed_pack_open` / post-`Failed` poll → `Corrupt` — asserting bit-for-bit identical batches and `take_machine_gets <= cetra_reader_gets` on `SimulatedS3Reader`.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`feat(format): add StagedRangeReader, StagedPackResolver, TakeRowsMachine, and drive_take_sync`

---

## Phase 2c-1.2 — Pure-Sync `ScanMachine` (All Scan Modes + Wave Steppers + Top-K) & `drive_scan_sync`

**Goal:** Widen the remaining 4 `ScanMachine`-used `reader/payload.rs` helpers and `payload/search.rs::postscript_can_short_circuit_needle` to `pub(crate)`, and implement pure-sync (`Send` on native) `ScanMachine` (covering all non-`top_k` scan modes, all 4 M2b-c wave steppers, mixed narrow+payload CNF OR clauses, nested `ExternalPayload` `AncestorChainMap`, and `TopKScanRg` → `TopKTake` reusing `TakeRowsMachine::new_with_shared_staged`) and `drive_scan_sync`.

### Edit
- `crates/format/src/payload/search.rs` (widen `fn postscript_can_short_circuit_needle` to `pub(crate) fn`)
- `crates/format/src/reader/payload.rs` (widen `plan_payload_waves`, `resolve_rg_payload_chunks_from_by_pack`, `scan_mb_pass1`, `eval_l0_local_chunks_substring` to `pub(crate)`)
- `crates/format/src/sans_io.rs`
- `crates/format/src/sans_io/scan.rs` *(new)*
- `crates/format/src/lib.rs`

### Contracts

```rust
// crates/format/src/sans_io/scan.rs — Pure-Sync ScanMachine & drive_scan_sync (Send on native!):

/// Pure-sync state machine executing any [`ScanRequest`] against an opened [`CetraFileMeta`].
/// Manual privacy-safe `fmt::Debug` (NEVER prints predicates, lookup values, or needles).
pub struct ScanMachine { ... }

impl ScanMachine {
    pub fn new(
        meta: Arc<CetraFileMeta>,
        is_remote: bool,
        retained_tail: Option<(u64, Bytes)>,
        req: ScanRequest,
        include_row_ids: bool,
    ) -> Result<Self, FormatError>;

    pub fn proj_schema(&self) -> &Arc<FormatSchema>;

    pub fn poll(
        &mut self,
        cancel: Option<&Arc<dyn CancelFlag>>,
        budget: Option<&mut (dyn MemoryBudget + '_)>,
    ) -> Result<ScanStep, FormatError>;

    pub fn feed_ranges(&mut self, target: IoTarget, bufs: Vec<Bytes>) -> Result<(), FormatError>;

    /// Supplies an opened external pack (`Some(opened)`, validated via `StagedPackResolver::insert_open`)
    /// or signals unavailability (`None` -> marks `Missing` in `StagedPackResolver`).
    pub fn feed_pack_open(
        &mut self,
        pack_id: [u8; 16],
        opened: Option<OpenedPackToc>,
    ) -> Result<(), FormatError>;
}

/// Synchronous driver running [`ScanMachine`] over a [`RangeReader`] + optional [`PackResolver`].
/// Maps `packs: None` and `FormatError::MissingPack` -> `feed_pack_open(pack_id, None)`, propagates
/// non-`MissingPack` errors, uses `ChunkPackReader::opened_pack_toc` and
/// `ChunkPackReader::read_pack_ranges_raw`, and rolls back `budget` to its pre-call `size()` on any
/// error. Zero async, zero `block_on`.
pub fn drive_scan_sync(
    machine: &mut ScanMachine,
    reader: &dyn RangeReader,
    packs: Option<&dyn PackResolver>,
    cancel: Option<&Arc<dyn CancelFlag>>,
    budget: Option<&mut (dyn MemoryBudget + '_)>,
) -> Result<Vec<DecodedBatch>, FormatError>;
```

### Exact `ScanRequest` Validation & `ScanState` Transitions

1. **`ScanMachine::new` validation, `early_empty`, & mode resolution (exact parity with `CetraScanIter::new`):**
   - Place a single `let _exec_guard = enter_executor_scope(self.executor.as_ref());` at the top of `ScanMachine::poll()` (matching `CetraScanIter::next_batch_inner` so every narrow eval, stepper, payload decode, and materialization call honors `req.executor`).
   - Initialize `read_threads = if cfg!(target_arch = "wasm32") { 1 } else { req.read_threads.clamp(1, crate::parallel::MAX_PARALLEL_THREADS) }` once and always pass `self.read_threads` (eliminating `dead_code`/`unused_imports` under `wasm32 -D warnings`).
   - Construct `staged_cetra = Arc::new(StagedRangeReader::new(meta.file_len, is_remote, retained_tail)?)`, `staged_packs = Arc::new(StagedPackResolver::new())`, and `inner_reader = Arc::new(CetraReader::open_with_shared_meta_staged(Arc::clone(&staged_cetra), Arc::clone(&meta), Some(Arc::clone(&staged_packs)), staged_cetra.retained_tail_start(), true)?)`.
   - Validate `req.projection` (bounds check only), `req.field_paths` (`meta.resolve_field_paths_and_proj_schema`), `req.time_range` (`resolve_time_column`), `req.top_k` (`inner_reader.validate_top_k_spec`), `req.id_lookups` (`is_supported_id_lookup_type`, non-`ExternalPayload`), `req.predicates` (`map_key` on `MapUtf8`, `ExternalPayload` only `IsNull`/`IsNotNull`, `is_always_false_pred`), `req.filter_exprs` (`inner_reader.resolve_filter_expr`), `req.substrings` (`meta.resolve_field_path`, `PhysicalType::Utf8`), and `req.map_projections` (`is_map_utf8()`). Retain the original `req.map_projections: HashMap<String, MapReadMode>` and `req.field_paths` on `ScanMachine` so `TopKTake` can build `take_req` cleanly!
   - When `let Some(spec) = req.top_k`, precompute `effective_top_k = effective_top_k_limit(&req, spec).min(usize::try_from(meta.postscript.row_count).unwrap_or(usize::MAX))` inside `ScanMachine::new` (32-bit `wasm32`-safe, no post-move `&req` reference!).
   - Compute `early_empty` (`req.time_range.is_empty() || meta.postscript.row_count == 0 || req.limit == Some(0) || spec.limit == 0 || empty id_lookup || is_always_false_pred || empty substring clause`), `rg_vec` (`candidate_rg_range` filtered by `req.rg_indices`), `can_reverse_early_stop = req.sort_desc_hint && req.limit.is_some() && inner_reader.is_sort_col0_mb_monotonic()`, `desc_limit = can_reverse_early_stop`, and `remaining_limit = if req.top_k.is_none() && req.sort_desc_hint && !can_reverse_early_stop { None } else { req.limit }`. Reverse `rg_vec` when `desc_limit` is `true`.
   - **Post-merge `CoalesceMode::Auto` parity (`reader/stream.rs`):** Resolve `mode = match req.coalesce_mode { CoalesceMode::Auto => if !resolved_lookups.is_empty() && is_remote { CoalesceMode::Point } else { CoalesceMode::Scan }, other => other }`.
   - If `early_empty || rg_vec.is_empty()`, transition directly to an empty state that checks `cancel` on first `poll()` and returns `Ok(ScanStep::Done)` (0 GETs — skipping `LoadLazy` and `PrePlanPackShortCircuit`!).

2. **State 1 — `LoadLazy` (exact parity with `CetraScanIter`):**
   - Collect `bloom_cols`, `sub_cols_with_trigram`, and `preload_dict_cols` (matching `CetraScanIter::new`: time, lookups, predicates + shredded map subcol, `collect_filter_expr_dict_cols`, narrow substring cols).
   - If `!bloom_cols.is_empty() || !sub_cols_with_trigram.is_empty()`: compute missing lazy byte ranges via `inner_reader.collect_missing_lazy_entries(&bloom_cols, &sub_cols_with_trigram, &preload_dict_cols)?`, coalesce via `plan_coalesced_blocks`, stage uncovered ranges into `staged_cetra`, and call `inner_reader.ensure_lazy_indexes_loaded(&bloom_cols, &sub_cols_with_trigram, &preload_dict_cols)?`.
   - Otherwise: call `inner_reader.load_inline_lazy_indexes(&[], &[], &preload_dict_cols)?` (0 I/O — non-inline `DT01` dicts piggyback onto Wave 1!). Never pre-fetch `CR01` headers here.
   - Check `if !lookup_hashes.is_empty() && !inner_reader.blooms_may_match(&lookup_hashes) { transition to Done }` and build `dict_sub_bitmaps = inner_reader.build_dict_sub_bitmaps(&resolved_subs)`.

3. **State 2 — `PrePlanPackShortCircuit` (exact parity with `rg_pruned_by_external_packs`, zero wasted opens on `< 3 B` / empty needles!):**
   - Run ONLY when `allow_pre_wave1_pack_open` (`resolved_preds.is_empty() && resolved_filter_exprs.is_empty() && time_col_idx.is_none() && resolved_lookups.is_empty()`) AND `!resolved_subs.is_empty() && !meta.schema_meta.pack_ids.is_empty()`.
   - For each candidate RG in `rg_vec` with `rg.l0_payload_len == 0` (when `req.top_k.is_none() && remaining_limit.is_some()`, inspect only `rg_vec[0]` eagerly so a multi-RG file whose RG 0 exhausts `remaining_limit` inline does not speculatively open packs for RG 1+): obtain `surviving_mbs` via 0-I/O `inner_reader.prune_rg_mini_blocks(...)` (skip if empty). Inspect each non-empty CNF clause whose disjuncts are ALL `ExternalPayload` and whose non-`ConstNull`/non-`BLOCK_FLAG_ALL_NULL` surviving MBs ALL have `Encoding::PayloadRefs && (block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS) != 0`:
     * If any such clause has `active_disjuncts.is_empty()`, skip this RG immediately (`rg_pruned_by_external_packs` already prunes it with 0 pack opens!).
     * Only collect active disjuncts for short-circuit probing when **`active_disjuncts.iter().all(|sq| sq.needle.len() >= 3)`** (preventing `< 3 B` / empty needles from ever emitting `NeedPackOpen`!).
   - If at least one eligible clause exists: iterate `pack_id` in `meta.schema_meta.pack_ids`, **breaking immediately on the first `Missing` pack** (matching `rg_pruned_by_external_packs`, avoiding extra `NeedPackOpen`s on multi-pack files!): open via **Rule A** (embedded) or `NeedPackOpen` (external; `feed_pack_open(pack_id, None)` marks `Missing` and breaks out cleanly).
   - If all packs opened: evaluate clause-by-clause; ONLY stage `TS03` for clauses where **every** `(disjunct, pack)` passes `postscript_can_short_circuit_needle(pack.postscript(), &sq.needle, sq.case_insensitive)` (avoiding wasted GETs on clauses disqualified by another disjunct on an edge-table pack!), staging `r` via **Rule B** if `pack.plan_trigram_range()?` is `Some(r)` else calling `pack.install_trigram_section(None)?`, and breaking out of a clause on the first `pack_short_circuits_all == Ok(false)`. (`TS03` only — never `PB02`!).

4. **State 3 — `PlanRgs` (strictly 0-I/O pure CPU):**
   - If `req.top_k.is_some()`: call `inner_reader.plan_top_k_candidate_rgs(spec, &rg_vec, time_col_idx, &time_range, &lookup_refs, &lookup_hashes, &pred_refs, &resolved_filter_exprs, &resolved_subs, &dict_sub_bitmaps, cancel)?` (already 0-I/O because `staged_exact_reads == true`). If empty, transition to `Done`; else transition to State 8 (`TopKScanRg`).
   - Otherwise: filter `rg_vec` via `rg_blooms_may_match`, `prune_rg_mini_blocks`, and `rg_pruned_by_external_packs(rg_idx, &mbs, &resolved_subs, false)?`. Unfiltered `proj_indices.is_empty()` (`COUNT(*)`) flows naturally through State 4 Branch B → State 7 with **0 data GETs** (inheriting `desc_limit`, `remaining_limit`, `cancel`, and per-MB `row_ids`). Transition to State 4 (`NextRg`).

5. **State 4 — `NextRg` → `RgWave1` (Evict prior RG, `desc_limit` MB reverse, live `remaining_limit` MB truncation, Wave-1 fetch, & narrow filters FIRST):**
   - Call `staged_cetra.clear_staged()` and `staged_packs.clear_staged()` at the start of each new RG.
   - **Mandatory `desc_limit` MB reversal:** If `self.desc_limit`, call **`surviving_mbs.reverse()`** BEFORE truncation or evaluation (matching `stream.rs`)!
   - If unfiltered and `remaining_limit == Some(rem)`, truncate `surviving_mbs` to the prefix covering `>= rem` rows (`stream.rs`), then call `build_rg_io_plan`.
   - **Branch A (`mode == CoalesceMode::Point`):** Compute the single bounding span `(range_start, range_end)` over `plan.all_phys_cols()` (+ `l0_payload` if needed) and collect uncached `dict_cols` lazy ranges separately (matching `stream.rs::open_rg_point`): when `range_end > range_start`, coalesce `(range_start, range_end)` alongside uncached lazy `dict_cols` into ONE wave with `eligible_prefetch_packs(..., !resolved_lookups.is_empty() && has_non_null_payload_proj, ...)`, call `fetch_blocks_and_lazy`, and wrap the fetched slice in `BlockCacheReader::Slice`; when `range_end <= range_start` (all `stored_len == 0` and `!need_l0_payload`), stage only uncached lazy `dict_cols` and call `inner_reader.ensure_lazy_indexes_loaded(&[], &[], &dict_cols)?` (skipping `(0, 0)` block reads!) and wrap `Bytes::new()` in `BlockCacheReader::Slice`. Call `refresh_dict_sub_bitmaps`, parse `ParsedL0Payload` if needed, and iterate surviving MBs **one at a time** (matching `ActiveRgPhase::PointEval`):
     * For each MB: run `eval_phase1_mb_narrow`; if `!mask.all_zeros() && has_payload_sub`, run State 5 per-MB payload search (recording per-MB `local_retained`); if hits remain, apply `remaining_limit` / `desc_limit` trimming via `trim_bitmap_mask` and enter State 7 (`MbPayloadWave`) immediately with `local_retained` before moving to the next MB (skipping Wave 2!).
   - **Branch B (Unfiltered `Scan`):** Collect all `plan.all_phys_cols()` blocks (honoring `phase2_skip_subcols` and `phase2_map_fast_path`), `l0_payload` if `has_payload_proj && rg.l0_payload_len > 0`, and uncached `dict_cols` lazy ranges; coalesce via `plan_coalesced_blocks` into ONE Wave-1 `NeedRanges { Cetra, ranges, prefetch_packs }` with `eligible_prefetch_packs(..., has_non_null_payload_proj, ...)` (0 GETs when `proj_indices.is_empty()`!). Once fed, build `BlockCacheReader::Map` via `fetch_blocks_and_lazy`, parse `ParsedL0Payload` if needed, build `active_mbs` (respecting `remaining_limit` / `desc_limit` via `trim_bitmap_mask`), and jump directly to State 7 (`MbPayloadWave`).
   - **Branch C (Filtered `Scan`):** Compute `deferred_p1_cols = if remaining_limit.is_none() { collect_deferred_p1_cols(...) } else { HashSet::new() }`, collect non-deferred `plan.phase1_phys_cols` ranges, `p1_l0_needed` (`rg.l0_payload_len > 0 && has_payload_sub`), and `p1_dict_cols`. If `self.is_remote && !has_payload_sub`, check single-wave P2 fold (`collect_p2_candidate_ranges_and_dicts`, `<= REMOTE_SINGLE_WAVE_P2_MAX_BYTES`, `<= IO_WAVE_MAX_BYTES`) matching `stream.rs`. Append `collect_missing_lazy_entries(&[], &[], &p1_dict_cols)?`, coalesce into ONE Wave-1 `NeedRanges { Cetra, ranges, prefetch_packs }` with `eligible_prefetch_packs(..., has_payload_sub && no narrow filters && any non-ConstNull payload sub MB, ...)`. Once fed, build `p1_cache` via `fetch_blocks_and_lazy`, call `refresh_dict_sub_bitmaps`, parse `l0_from_p1` if `p1_l0_needed`, and evaluate **all narrow filters first** via `eval_phase1_mb_narrow` (inside `enter_executor_scope`). If 0 rows survive narrow filters, advance immediately to `NextRg` (**0 `.ctpk` / `CR01` GETs**!). If `!has_payload_sub`, apply `remaining_limit` / `desc_limit` trimming via `trim_bitmap_mask` and advance to State 6 (`RgWave2`); else enter State 5 (`RgWave1Followup`).

6. **State 5 — `RgWave1Followup` (Payload substring search driven strictly by M2b-c's compiled steppers, zero duplicated search logic!):**
   - For each CNF clause with `clause_has_payload == true` (skipping clauses without payload targets, already evaluated in `eval_phase1_mb_narrow`):
     * **Mixed narrow + payload OR disjuncts FIRST (`eval.rs`):** Before payload groups, evaluate every non-`ExternalPayload` disjunct in the clause via `eval_narrow_sub_disjunct`, OR-ing hits into `clause_matched[pos]` and subtracting them from `remaining[pos]` (skipping payload work completely on rows already matched by a narrow disjunct!).
     * Store owned payload group descriptors (`needle: Vec<u8>`, `case_insensitive: bool`, `target_indices: Vec<usize>`) in state across `poll()` yields, constructing borrowed `PayloadOrGroup<'_>` on the stack ONLY when calling `compute_inline_fast_path_meta`!
     * **Per-MB early-stop mode (`limit_remaining.is_some()` or `is_point` or pre-narrow `surviving_mbs.len() < 2`):** Evaluate one surviving MB at a time through mixed narrow disjuncts + Sub-step 5a + Sub-step 5c, passing **one entry per active target column of that single MB in a single `PackRowSearchStepper` pass** (matching `eval_phase1_mb`), AND-ing `clause_matched` into the MB's active mask after each clause (exiting early for that MB if `mask.all_zeros()` after any clause), stopping as soon as `active_rows >= rem` and trimming the last MB with `trim_bitmap_mask`.
     * **Batched multi-MB mode (`limit_remaining.is_none() && !is_point && pre-narrow surviving_mbs.len() >= 2`):**
       - **Sub-step 5a (`InlineFastPath` meta & `InlineFastPathStepper`):** Compute `needs_fast_path_meta` matching `eval.rs` EXACTLY: at least one surviving `(pos, target)` has `!remaining[pos].all_zeros() && !decoded_p1.contains_key(&cidx) && !is_payload_blk_all_null(&rg_blocks[mb_idx])` (do **NOT** require `(blk.block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS) == 0` so narrow-filtered 0-hit pure-chunk scans keep their zero-GET short-circuit!).
         * Probe packs ONLY when `needs_fast_path_meta && group.needle.len() >= 3 && l0_from_p1.is_none() && !meta.schema_meta.pack_ids.is_empty()`: iterate `meta.schema_meta.pack_ids` **one by one**, breaking immediately on the first `Missing` pack; for each open pack, if `!postscript_can_short_circuit_needle(pack.postscript(), &group.needle, group.case_insensitive)` break immediately (`all_short_circuit = false`); else stage/install `TS03` via **Rule B** (if `plan_trigram_range()?` is `Some`, else `install_trigram_section(None)?`) and break immediately if `!pack_short_circuits_all(&pack, &group.needle, group.case_insensitive)?`.
         * **CRITICAL guard against un-staged embedded pack open:** Call `inner_reader.compute_inline_fast_path_meta(&resolved_subs, ci, &group_borrowed, l0_from_p1.as_deref())?` **ONLY** when the probe loop ran AND **every** pack in `meta.schema_meta.pack_ids` was opened and returned `pack_short_circuits_all == Ok(true)`; in all other cases (`!needs_fast_path_meta`, `group.needle.len() < 3`, `l0_from_p1.is_some()`, any `Missing` pack, or any pack returning `false`), skip `compute_inline_fast_path_meta` and use `InlineFastPathMeta::default()`!
         * For targets with `col_inline_ok == true` and `!decoded_p1.contains_key(&cidx)`, drive `InlineFastPathStepper::new(..., coalesce_remote = self.is_remote, exact_cetra_reads = false, cetra_retained_tail_start = staged_cetra.retained_tail_start())?` via `staged_cetra.missing_subranges` + re-read until `CetraRangesWave::Done`, updating `read_block` from `into_result()`, merging hits into `clause_matched[pos]` / subtracting from `remaining[pos]`, and breaking early out of `payload_groups` when `remaining.iter().all(Bitmap::all_zeros)`!
       - **Sub-step 5b (`CR01` branch, exact `eval_phase1_mbs_batched_payload` group-level eligibility + `< 3 B` guard):** Compute group-level `any_projected = group.targets.iter().any(|t| proj_payload_cols.contains(&t.phys_col))`. Eligible ONLY when **`!any_projected`** (matching `reader/eval.rs` — never split a mixed projected/unprojected OR group into both `CR01` AND `PackRowSearchStepper`!), `group.needle.len() >= 3` (guarantees 0 wasted `NeedPackOpen` and 0 wasted `TS03` GETs on empty / 1–2 B needles!), `l0_from_p1.is_none()`, `meta.schema_meta.pack_ids.len() == 1`, and for each eligible target column `!col_inline_ok`, `CR01` lazy index is present on `cidx`, and at least one surviving MB has `!remaining[pos].all_zeros() && !decoded_p1.contains_key(&cidx) && !is_payload_blk_all_null(&rg_blocks[mb_idx])`:
         1. Open the pack (if `staged_packs.is_missing(pack_id)` or `feed_pack_open(pack_id, None)`, fall through cleanly to 5c) and drive `Cr01PackPlanStepper::new(needle, case_insensitive, self.read_threads, self.is_remote, pack.retained_tail_start())` via **Rule B** until `PackSearchWave::Done`.
         2. If `into_result()` returns `Some(plan)`: wrap in `Arc::new(plan)` and for each `CR01`-indexed target column (excluding already-`decoded_p1` pairs) drive `Cr01ColEvalStepper::new(..., cetra_coalesce_remote = self.is_remote, pack_coalesce_remote = self.is_remote, exact_cetra_reads = false, cetra_retained_tail_start = staged_cetra.retained_tail_start(), pack_retained_tail_start = pack.retained_tail_start())?`, servicing `Cr01ColEvalWave::NeedCetraRanges` via `staged_cetra` and `Cr01ColEvalWave::NeedPackRanges` via **Rule B** until `Cr01ColEvalWave::Done`, merging `into_hits()`.
         3. If `into_result()` returns `None` or pack is `Missing`: route those targets cleanly into Sub-step 5c.
       - **Sub-step 5c (Non-`CR01` branch, including any `(pos, cidx)` skipped by 5a/5b because `decoded_p1.contains_key(&cidx)`):**
         1. Plan & stage any Wave-1-deferred `PayloadRefs` + `ancestor_headers` `.cetra` blocks for surviving MBs via `plan_missing_blocks_on_demand` + `plan_coalesced_blocks` + `staged_cetra.missing_subranges` + `install_blocks_on_demand`, and decode/cache `FlatPayloadRefs` into `decoded_p1` (reusing `inner_reader.ensure_p1_col` for top-level columns).
         2. For nested `ExternalPayload` targets (`!t.ancestor_headers.is_empty()` / `t.is_varlen_child`): decode `AncestorChainMap` via `decode_ancestor_chain_map`, decode `FlatPayloadRefs` using `expected_len = anc.expected_item_count` (`parse_varlen_payload_refs_body` + `decode_payload_refs_flat`, matching `eval.rs`), and expand `remaining[pos]` to item-level masks via `anc.expand_top_mask(&remaining[pos], true)?` before BOTH empty-needle matching and `scan_mb_pass1`/`PackRowSearchStepper`/`eval_l0_local_chunks_substring` (folding item-level hit bitmaps back to top-level rows via `anc.fold_item_hits_to_top(&bm, mb_row_count)?`!).
         3. **Empty-needle short-circuit (`payload.rs`):** If `needle.is_empty()`, mark all non-null active rows/items as hits directly from `FlatPayloadRefs` BEFORE `scan_mb_pass1` (emitting **0** `NeedPackOpen` steps and succeeding with `packs: None`!).
         4. Otherwise run `scan_mb_pass1` to collect inline hits, `chunk_rows`, `external_pack_idxs`, and `has_l0`.
         5. **External packs FIRST (matching `eval_payload_refs_substring_batch`):** For each `pack_idx` in `external_pack_idxs`: resolve `pack_id = meta.schema_meta.pack_ids.get(pack_idx as usize).copied().ok_or(FormatError::Corrupt { reason: "payload ref pack_idx out of bounds" })?`; if `staged_packs.is_missing(pack_id)`, return `Err(FormatError::MissingPack { pack_id })`; open via **Rule A** (embedded) or `NeedPackOpen` (external — `feed_pack_open(pack_id, None)` returns **`Err(FormatError::MissingPack { pack_id })`**!); for `external_pack_idxs.len() > 1`, filter per-pack `active_chunk_rows` to `!results[m].get(r)` (matching `payload.rs`); then drive `PackRowSearchStepper::new(..., self.read_threads, self.is_remote, pack.retained_tail_start())` via **Rule B**, passing **`any_projected.then_some((pack_id, &retained))`** into `step` (never retaining unprojected chunks!) and merging/folding `into_bitmaps()`!
         6. **L0 local chunks SECOND (matching `eval_payload_refs_substring_batch`):** If `has_l0`: if `l0_from_p1` is `None`, return `Err(FormatError::Corrupt { reason: "missing L0 local payload region for chunked L0 row" })`; else run `eval_l0_local_chunks_substring` over already-staged `l0_from_p1` (skipping rows already matched in `results`, 0 extra GETs!).
     * At the end of each CNF clause, AND `clause_matched[pos]` into each surviving MB's active mask and prune all-zero MBs before the next clause. If `active_mbs.is_empty()` after State 5, skip States 6–7 and advance directly to `NextRg`!

7. **State 6 — `RgWave2` & State 7 — `MbPayloadWave` (exact parity with `CetraScanIter`):**
   - **State 6 (`RgWave2`):** Compute `p2_l0_needed = rg.l0_payload_len > 0 && !p1_l0_needed && self.has_payload_proj` **unconditionally** (whether `p2_folded_into_p1` is `true` or `false`!). If `!p2_folded_into_p1`, call `collect_p2_candidate_ranges_and_dicts(rg_idx, &active_mb_ids, &plan, &deferred_p1_cols, p1_l0_needed, p1_l0_end, has_payload_proj)?`, append `collect_missing_lazy_entries(&[], &[], &cand.dict_cols)?`, coalesce via `plan_coalesced_blocks`, stage uncovered bytes via `staged_cetra.missing_subranges`, and build `p2_cache` via `fetch_blocks_and_lazy`; else `p2_cache = Arc::new(HashMap::new())`. Wrap `(primary: p2_cache, fallback: Some(p1_cache))` (keeping original Wave-1 `p1_cache` as fallback) in `BlockCacheReader::Map`, and **always** parse `l0_from_p2` when `p2_l0_needed` from `p2_cache.get(&l0_key).or_else(|| p1_cache.get(&l0_key))`!
   - **State 7 (`MbPayloadWave`, per surviving MB):**
     - **Limit, budget, & `row_ids` helper (shared across payload & non-payload yields, matching `stream.rs`):** Skip `batch.is_empty()`. When `remaining_limit == Some(rem)` and `batch.num_rows() > rem`: truncate with **`truncate_batch_selection_tail(&batch, rem)?`** if `self.desc_limit`, else **`truncate_batch_selection(&batch, rem)?`**. Reserve `batch.memory_bytes()` on `budget` (`try_grow`) **BEFORE** decrementing `remaining_limit` or transitioning to `Done` (so OOM cleanly transitions to `Failed` without corrupting `remaining_limit`/`Done`!). Compute `row_ids` (when `include_row_ids == true`) from `first_row + truncated_batch.selection()` **after** truncation, decrement `remaining_limit` (transitioning to `Done` when 0), and yield `ScanStep::Batch { batch, row_ids }`.
     - If `!has_payload_proj`: call `materialize_phase2_mbs` directly (`ResolvedChunks::empty()`), apply the helper, and yield.
     - If `has_payload_proj`: decode `PayloadRefs` via `ensure_rg_payload_refs_decoded`. Scan `collect_chunk_refs_for_mbs` to open every uncached referenced pack (checking `pack_ids.get(pack_idx as usize)` bounds, `staged_packs.is_missing(pack_id)` -> `Err(MissingPack)`, **Rule A** for embedded, `NeedPackOpen` for external) **BEFORE** calling `inner_reader.plan_payload_waves`. Then call `inner_reader.plan_payload_waves(...)`:
       - Handle `PayloadWavePlan::SingleWave { by_pack, .. }` directly and `PayloadWavePlan::MultiWave(waves)` by queuing `sub_masks` (+ `clone_decoded_p1_for_wave`, preserving `local_retained` across all `sub_masks` of a `Point`-mode MB, and continuing to the next MB if `sub_masks.is_empty()`!). For each `MultiWave` sub-mask, call `collect_chunk_refs_for_mbs` to build `by_pack` — **including `(L0_LOCAL_PACK_IDX, l0_cids)` when `!l0_cids.is_empty()`**!
       - For each wave/sub-wave:
         1. Run cumulative `check_chunks_budget` across L0 (`l0_parsed.check_chunks_budget`) + all external packs (`pack.check_chunks_budget`, skipping `L0_LOCAL_PACK_IDX`) **BEFORE** staging any pack frames (matching `resolve_rg_payload_chunks_from_by_pack`, preventing wasted GETs on oversized corrupt waves!).
         2. For each `(pack_idx, cids)` in `by_pack`: **skip `pack_idx == L0_LOCAL_PACK_IDX`** (`ParsedL0Payload` is already in memory, 0 GETs!); filter out chunk IDs already in `pre_resolved` (`local_retained.as_ref().unwrap_or(&retained_chunks)`), **skip if `missing_cids.is_empty()`**, call `pack.prepare_frame_chunk_groups(&missing_cids)?` + `plan_pack_coalesced_ranges` (when `self.is_remote`), and stage uncovered ranges into `pack_staged` via **Rule B**.
         3. Call `resolve_rg_payload_chunks_from_by_pack`, call `materialize_phase2_mbs` (inside `enter_executor_scope`, `self.read_threads`), call `staged_packs.clear_staged()`, apply the limit/budget/`row_ids` helper, and yield!

8. **State 8 — `TopKScanRg` → `TopKTake` (exact parity with `scan_top_k_with_limits_and_keys`):**
   - Use `effective_k = self.effective_top_k` (precomputed in `ScanMachine::new`). Build `prebuilt_plans` for all `candidates` returned by `plan_top_k_candidate_rgs` (order column + filter columns only, matching `top_k.rs`), and initialize `heap: BinaryHeap<TopKHeapEntry>` + `null_rows: BinaryHeap<u64>` (`NULLS LAST`).
   - Call `inner_reader.plan_shared_top_k_p1_wave(&candidates, &prebuilt_plans, spec, has_payload_sub)?` (4 params; uses `self.reader.is_remote()`). When `Some(shared)`: combine `stage_ranges = shared.ranges + collect_missing_lazy_entries(&[], &[], &shared.dict_cols)?` (keeping `shared.ranges` separate so lazy dict blobs stay out of `shared_p1_cache`), coalesce `stage_ranges` into ONE `NeedRanges { Cetra, ranges, prefetch_packs: Vec::new() }` wave, materialize `shared_p1_cache = Arc::new(inner_reader.fetch_blocks_and_lazy(&shared.ranges, &[], &[], &shared.dict_cols)?)` + `refresh_dict_sub_bitmaps` (so `shared_p1_cache` persists for trailing `best_bound == None` RGs even after non-shared middle RGs call `staged_cetra.clear_staged()`).
   - Iterate `candidates`: clear `staged_cetra` & `staged_packs` at the start of **every** candidate RG iteration (after `shared_p1_cache` is materialized, so transient `.ctpk`/`CR01` buffers never accumulate across shared RGs!). Prune `cand.surviving_mbs` against `heap` via `block_pruned_by_heap` **BEFORE** fetching non-shared RG blocks (skipping fully pruned RGs with 0 GETs!). For non-shared RGs (`!in_shared_p1[ci]`): fetch `plan.all_phys_cols()` (which includes `order_col`) + `dict_cols` (including dict-encoded `order_col`) + `p1_l0_needed` with `prefetch_packs: Vec::new()`, and call **`inner_reader.refresh_dict_sub_bitmaps(&resolved_subs, &mut dict_sub_bitmaps)`** (matching `top_k.rs`!). Evaluate narrow filters + State 5 (when `has_payload_sub`, explicitly passing **`is_point = false`** [ignoring `self.mode`!], **`limit_remaining = None`**, and **`proj_payload_cols = &[]`** so batched multi-MB / `CR01` remains eligible even with `id_lookups` on remote readers, and `RetainedPackChunks` is not populated during Top-K Phase 1!). For each surviving MB, re-check `block_pruned_by_heap`, reuse `decoded_p1.remove(&order_col)` when `Some(DecodedPhase1::Col(c))` else decode `order_col` via `decode_mini_block_selected` (passing `&[]` when `blk.stored_len == 0`), and call `push_column_top_k(..., &mut heap, &mut null_rows)?`.
   - Extract `(ordered_rows, sorted_rows, already_in_order)` from `heap` + `null_rows` (`NULLS LAST`, sorted ascending tie-break, capped to `effective_k`, matching `top_k.rs`). If `ordered_rows.is_empty()`, transition directly to `Done`.
   - Otherwise capture `res_before = budget.as_ref().map(|b| b.size())` inside `TopKTake` state, construct `Box::new(TakeRowsMachine::new_with_shared_staged(Arc::clone(&staged_cetra), Arc::clone(&staged_packs), Arc::clone(&inner_reader), self.is_remote, sorted_rows.clone(), take_req)?)` (forwarding original `projection`, `map_projections`, `field_paths`, `read_threads`, `executor`).
   - In `TopKTake`: forward `feed_ranges` and `feed_pack_open` to the inner `TakeRowsMachine` — **on ANY error from forwarded `feed_*`**, transition the outer `ScanMachine` to `ScanState::Failed { rollback_budget_to: res_before }` and drop `taken` (when `ScanMachine::poll` runs in `ScanState::Failed`, shrink `budget` back to `before` if `rollback_budget_to.take()` is `Some(before)` before returning `Err(FormatError::Corrupt { .. })`)! Drive `take_machine.poll(cancel, budget)` collecting `taken: Vec<DecodedBatch>` until `ScanStep::Done`; on **any** error during `TopKTake` (`poll`, `cancel`, or `concat_and_reorder_top_k_batches`), drop `taken`, shrink `budget` back to `res_before`, and transition outer `ScanMachine` to `ScanState::Failed { rollback_budget_to: None }`. On `Done`, call `let mut out = concat_and_reorder_top_k_batches(&self.proj_schema, &self.proj_indices, &ordered_rows, &sorted_rows, already_in_order, taken, budget, res_before)?;` (do **not** re-reserve afterwards — `concat_and_reorder_top_k_batches` already reconciles `budget` to `res_before + out_batch.memory_bytes()`!): if `let Some(batch) = out.pop()`, yield `ScanStep::Batch { batch, row_ids: self.include_row_ids.then_some(ordered_rows) }` followed by `Done`, else transition directly to `Done`!

9. **`drive_scan_sync`, `sans_io.rs`, & `lib.rs`:**
   - Implement `drive_scan_sync` mirroring `drive_take_sync` (`res_before` rollback on error, `packs: None` / `MissingPack -> None`, `opened_pack_toc()`, `read_pack_ranges_raw()`).
   - Wire `mod scan; pub use scan::{ScanMachine, drive_scan_sync};` in `crates/format/src/sans_io.rs`, and re-export `ScanMachine` and `drive_scan_sync` in `crates/format/src/lib.rs`.

### Tests
- `sans_io::scan::tests::scan_machine_is_send_and_debug_is_privacy_safe`: compile-time `#[cfg(not(target_arch = "wasm32"))]` `assert_send::<ScanMachine>()` (no `write` feature needed), plus a `#[cfg(feature = "write")]` privacy-safe `Debug` check asserting zero needle/predicate payload bytes appear.
- `#[cfg(feature = "write")] sans_io::scan::tests::scan_machine_core_and_top_k_smoke`: verifies `ScanMachine` + `drive_scan_sync` parity against `CetraScanIter` / `CetraReader::scan` for unfiltered scan, filtered scan, `id_lookups`, `CR01` + non-`CR01` substring search, `L0P2`, `top_k` (driving `ScanMachine::poll` via a small helper to assert `include_row_ids = true` exact `Vec<u64>` parity!), idempotent post-`Done` poll, and out-of-order `feed_*` → `Corrupt`.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`feat(format): add pure-sync ScanMachine (all modes + top_k) and drive_scan_sync`

---

## Phase 2c-1.3 — Comprehensive `SimulatedS3Reader` Parity, GET-Count, Cancellation, & Budget Matrix

**Goal:** Add a comprehensive integration test module covering every `ScanMachine` and `TakeRowsMachine` mode, pack topology (external `.ctpk`, embedded `.ctpk`, `L0P2`), S3 GET-count invariant, cancellation point, and `MemoryBudget` rollback path against `CetraScanIter` and `CetraReader`.

### Edit
- `crates/format/src/sans_io.rs` (add `#[cfg(all(test, feature = "write"))] mod scan_tests;`)
- `crates/format/src/sans_io/scan_tests.rs` *(new)*

### Steps
1. Create `crates/format/src/sans_io/scan_tests.rs` with reusable fixture builders (using `SimulatedS3Reader` for remote `is_remote = true` and `SliceReader` for local `is_remote = false`, covering `L0Fast` with `L0P2`, `L1Compact` with external `.ctpk`, and `L1Compact` with embedded `.ctpk`).
2. Use the exact matching baseline for each query class (never comparing per-RG `ScanMachine` GETs against `CetraReader::scan`'s cross-RG batched multi-RG path!):
   - **Streaming non-`top_k` scans:** compare batch-for-batch `DecodedBatch`, exact `Vec<u64>` `row_ids`, and `scan_machine_gets <= cetra_scan_iter_gets` against `CetraScanIter::next_batch_with_row_ids` (plus row-level equality against `CetraReader::scan`).
   - **`Point`, `top_k`, `limit`, single-RG, and short-circuited 0-hit queries:** compare exact rows/`row_ids` and `scan_machine_gets <= cetra_reader_gets` against `CetraReader::scan` / `CetraScanIter`.
3. Add the named test cases below, verifying ZERO `"unstaged byte range"` errors across every case. (Do not relax any GET-count assertion; if a test reveals a real GET regression or parity bug in `sans_io/{take,scan}.rs`, stop and report it rather than weakening the test.)

### Tests
- `sans_io::scan_tests::scan_machine_unfiltered_lazy_dict_and_count_star_zero_gets`: unfiltered scan with a spilled lazy-`DT01` dict column (`scan_machine_gets <= cetra_scan_iter_gets`), plus unfiltered `COUNT(*)` (`projection == Some(&[])`, asserting **0 data GETs** and exact row counts + `row_ids`).
- `sans_io::scan_tests::scan_machine_id_lookups_auto_local_vs_remote_point`: verifies `CoalesceMode::Auto` uses `Scan` (late-mat) on local `SliceReader` (`is_remote == false`, matching post-merge `reader/stream.rs`) and `Point` on remote `SimulatedS3Reader` (`is_remote == true`), asserting `scan_machine_gets <= cetra_reader_gets`, 0 extra GETs on hot-bloom miss, `Point` + `has_payload_sub == false` parity, AND `Point` + `has_payload_sub == true` (per-MB payload search + `local_retained` + State 7) parity.
- `sans_io::scan_tests::scan_machine_field_paths_map_projections_limit_desc_and_rg_indices`: verifies nested `List<Struct<..., ExternalPayload>>` `field_paths` projection, `map_projections` (`KeysOnly`, `Keys`, `Full`), `rg_indices`, `limit` + `sort_desc_hint` on both monotonic (`desc_limit == true`, asserting `surviving_mbs.reverse()` + `truncate_batch_selection_tail` + exact `row_ids`) and non-monotonic (`remaining_limit` suppressed to `None`) files, and `limit == Some(0)` / `early_empty` (0 GETs).
- `sans_io::scan_tests::scan_machine_local_embedded_time_range_and_payload_sub_no_pre_open`: verifies local (`is_remote == false`) `time_range` + `ExternalPayload` substring query on an embedded `.ctpk` file performs 0 un-stepped pack opens in `PlanRgs` and matches `CetraReader::scan` identically.
- `sans_io::scan_tests::scan_machine_top_k_overlapping_rgs_lazy_dict_nulls_and_payload_sub`: verifies `top_k` (ascending & descending) with overlapping RGs exercising `SharedTopKP1Plan`, spilled lazy-`DT01` dict `order_col`, `NULL` values (`NULLS LAST` tie-break), `projection == Some(vec![])`, `has_payload_sub == true` (projected & unprojected, confirming `CR01` eligibility), `effective_top_k_limit` combined with `req.limit`, non-contiguous `best_bound == None` trailing RG, and `include_row_ids == true` exact `Vec<u64>` order parity + `scan_machine_gets <= cetra_reader_gets`.
- `sans_io::scan_tests::scan_machine_split_inline_l0p2_folded_p2_and_mixed_nested_clauses`: verifies `SplitInline` `InlineFastPathStepper` (with narrow trigram pruning and `remaining_limit` early stop), `L0Fast` (`L0P2`) substring + projected payload scan, remote `L0Fast` filtered scan with `!has_payload_sub && has_payload_proj` exercising `p2_folded_into_p1` + `l0_from_p2`, a mixed narrow + `ExternalPayload` CNF OR clause (`eval_narrow_sub_disjunct`), and nested `List<Struct<..., ExternalPayload>>` substring search (`AncestorChainMap`) on `SimulatedS3Reader`.
- `sans_io::scan_tests::scan_machine_cr01_short_long_boundary_and_2byte_fallback`: verifies `CR01` `ILIKE` short (`<= 64 B`), exact, long (`> 64 B` `Cr01PackPlan::Long` sibling chunks), multi-chunk boundary (`EB01`/`FlatEdgeTable`), 2-byte needle skip (Sub-step 5b skips `< 3 B` with 0 wasted `TS03` GETs even when `TS03` is non-inline!), `Cr01PackPlanStepper == Ok(None)` fallback on an unindexed/non-probeable 3+ B needle, and 0-hit pre-Wave-1 pack short-circuit (0 RG reads) on BOTH external and embedded `.ctpk` via `SimulatedS3Reader` (1-GET cold open, 0 extra GETs on small embedded pack).
- `sans_io::scan_tests::scan_machine_non_cr01_short_boundary_retained_dedup_empty_needle_and_missing_pack`: verifies projected `ExternalPayload` short-needle (`<= 64 B`) `ILIKE` with boundary match (`PackRowSearchStepper` Step A + Step B `FlatEdgeTable` + `RetainedPackChunks` dedup in Phase 2), empty needle `""` short-circuit (**0 `NeedPackOpen` steps**, succeeds with `packs: None`), `packs: None` `MissingPack` fallthrough on inline-only / 0-hit rows, and `Err(FormatError::MissingPack)` when external chunks are actually required (without re-emitting duplicate `NeedPackOpen` after `Missing`).
- `sans_io::scan_tests::scan_machine_and_take_cancel_budget_rollback_and_protocol_errors`: verifies `AtomicCancelFlag` mid-scan (Wave 1, Wave 1 followup, Wave 2, `TopKScanRg`, `TopKTake`) and mid-take, `FixedMemoryBudget` rollback to `res_before` on OOM during both `drive_scan_sync` (including `TopKTake` and streaming multi-batch `TakeRowsMachine`) and `drive_take_sync`, mismatched `pack_id` in `feed_pack_open`, wrong `IoTarget` / buffer count / buffer length in `feed_ranges` (including inside `TopKTake` transitioning outer `ScanMachine` to `Failed`), idempotent `poll` after `Done`, and polling after `Failed` → `Corrupt`.

### Done When
- `cargo fmt --all -- --check`
- `just lint`
- `unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER && cargo nextest run -p cetra-format --no-fail-fast`
- `just check-format-boundary`
- `just check-format-msrv`
- `just check-format-wasm`

### Commit
`test(format): add SimulatedS3Reader parity, GET-count, cancel, and budget matrix for ScanMachine and TakeRowsMachine`

---

## Implementation amendments (recorded during implementation)

**Process.** Each phase was implemented in smaller sub-steps (temporary `wip:` commits, each with all six checks green), then squashed into the phase's single commit with the subject above. Phases 2c-1.1 and 2c-1.2 partly ran in parallel worktrees (2c-1.2 needs `TakeRowsMachine` only for `TopKTake`). Phase 2c-1.2's State 2 / State 5 / top_k-with-substrings detail lives in `02c-1-2b-state5-addendum.md` (its §8 and §9 hold the decisions taken during implementation).

**Phase 2c-1.1 (`TakeRowsMachine`).**
- `take_rows_inner`'s `resolve_rg_payload_chunks` is not widened: the machine calls its parts (`ensure_rg_payload_refs_decoded`, `collect_chunk_refs_for_mbs`, external packs, then L0) per sub-wave. The threads > 1 fused path (`resolve_and_materialize_take_rg_fused`) is not mirrored; it is output-identical (tested with `read_threads = 4`).
- L0 frames: `plan_missing_frame_ranges` → coalesce → stage → `fetch_exact_blocks` → `install_fetched_frames` is read-identical to `read_chunks_from_reader`.
- The reference's speculative pack-prefetch thread maps to `NeedRanges.prefetch_packs`; `drive_take_sync` / `drive_scan_sync` ignore it.
- `TakeRowsMachine::new` / `new_with_shared_staged` take `row_ids: &[u64]` (clippy `needless_pass_by_value`). `new` takes the file length from `meta.file_len`. `CetraReader::shared_meta()` (`pub(crate)`) was added in `reader/meta.rs`.
- An `L0P2` region shorter than 16 bytes fails with "truncated L0 payload header", as `load_l0_dir` does (the plan's separate length-0 message is not reachable first).
- Budget is reserved per row group / sub-wave batch, at the reference's `reserve_batches` points (code review).
- `CetraReader::take_rows` silently drops row ids `>= row_count`; the machine does the same.
- A coalesced `.cetra` span with any unstaged byte is requested whole (both machines), so a partly staged span never costs more GETs than the reference.

**Phase 2c-1.2 (`ScanMachine`).** See the addendum. In short: per-MB and batched State 5 share one resumable engine; CR01 eligibility keeps `needle.len() >= 3`; the `pack_short_circuits_all` pre-check is mirrored exactly; State 2 mirrors `rg_pruned_by_external_packs`'s order instead of "inspect only `rg_vec[0]` eagerly"; top_k planning runs the State 2 probe per RG before `plan_top_k_candidate_rgs`, and top_k Phase 1 passes no projected payload columns (as `reader/top_k.rs` does).

**GET-count rule on local readers (addendum Q2).** Staged readers never report `supports_parallel_local_reads()`, so on real local files that support parallel reads the machines may read more than `CetraReader` / `CetraScanIter` (results identical). GET-count assertions use remote readers (`SimulatedS3Reader` in `Direct { coalesce_gap_bytes: 0 }` mode — the default `ReadCache1MiB` mode hides GETs) or local readers without parallel reads; cases meant to read assert that the reference makes > 0 GETs.

**Protocol differences between the two machines (intended).** An invalid `feed_*` moves `TakeRowsMachine` to a sticky `Failed`; `ScanMachine` returns `Corrupt` and keeps its pending request (retryable), except inside `TopKTake`, where it fails and rolls the budget back. `TakeRowsMachine::poll` returns its pending request while awaiting even if the cancel flag is set (cancel is seen at the next working step); `ScanMachine::poll` returns `Cancelled` at once (in `TopKTake` through the rollback path). Both return `Ok(Done)` after `Done` regardless of the flag.

**Phase 2c-1.3 (tests).** The tests were written in three parts (fixtures + tests 1–3, then 4–6 and 7–9 in parallel). Corrections to the test descriptions: the spilled lazy `DT01` dict cannot be on the top_k order column (top_k rejects `Utf8` order columns and the writer gives `Int64` columns no file dict), so it is a side column; `packs: None` on a needle without external hits fails with `MissingPack` on both sides when other rows of the same mini-blocks reference the pack (outcome parity asserted); `DEFAULT_TAIL_HINT` is 192 KiB.
