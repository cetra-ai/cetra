# Phase 2c-1.2b addendum: payload substring search in `ScanMachine` (State 5 and State 2)

Read with `02c-1-m2-staged-take-scan-machines.md` (Phase 2c-1.2 items 3 and 6, now superseded where this
document differs) and `.claude/2c-1.2-answers.md` (binding: Rule A / Rule B staging, the b1a/b1b split).
Everything below was checked against the code at HEAD `cfdded6` (branch `cf/m2c1-scan-a`). Line numbers
are those of that commit. Crate: `crates/format`, paths relative to `crates/format/src/`.

Sub-steps, each its own WIP commit, in this order:

| Step | Delivers | Subject |
|---|---|---|
| b1a | per-MB mode: engine, `SubstringBatch`, Point, Wave-1 per-MB, `pre_resolved` hand-off | `wip: 2c-1.2b1a ScanMachine per-MB payload search` |
| b1b | batched multi-MB dispatch (same engine), removes the b1a fallback | `wip: 2c-1.2b1b ScanMachine batched payload search` |
| b2 | CR01 branch (5b) | `wip: 2c-1.2b2 ScanMachine CR01 payload search` |
| b3 | InlineFastPath (5a), State 2, `postscript_can_short_circuit_needle` widening | `wip: 2c-1.2b3 ScanMachine inline fast path and pre-plan pack short-circuit` |

---------------------------------------------------------------------------------------------------

## 0. Facts the whole design rests on (all verified)

**F1. The inner `CetraReader` reads only staged bytes.** `ScanMachine::new` opens it with
`staged_exact_reads = true` over `StagedRangeReader` (scan.rs 329-335). Any helper that reads an
unstaged `.cetra` or pack range fails with `Corrupt "unstaged byte range"`. So every reference helper that
does I/O must be replaced by: compute the ranges (pure), stage them (yield `NeedRanges`), then call the
pure remainder.

**F2. `eval_phase1_mb` (eval.rs 1013-1308) and `eval_phase1_mbs_batched_payload` (eval.rs 490-1010) are
the same algorithm.** Per-MB mode is the batched algorithm over a one-element `active` list, minus the
CR01 branch. Checked statement by statement:
- clause loop, `clause_matched`/`remaining`, narrow disjuncts first, `group_payload_or_disjuncts`,
  `needs_fast_path_meta`, inline tasks, `missing` / `batch_pairs`, `load_blocks_on_demand`,
  `decode_ancestor_chain_map`, `ensure_p1_col`, `expand_top_mask`, `eval_payload_refs_substring_batch`,
  `fold_item_hits_to_top`, `mask.and(&clause_matched)`.
- Differences: (a) per-MB has no CR01 branch; (b) per-MB checks `remaining.all_zeros()` before the cancel
  check at group start, batched the other way round (irrelevant unless both are true; the machine uses the
  batched order); (c) the per-MB `clause.is_empty()` branch (eval.rs 1059-1061) is dead code
  (`clause_has_payload` is false for an empty clause) and `new()` already sets `early_empty` for empty
  clauses; (d) the "unexpected Phase 1 variant" error text differs (use the batched text); (e) the narrow
  stage: per-MB runs `eval_phase1_mb_narrow` for its one MB, batched runs it for every surviving MB first.
So the machine has ONE resumable engine (`SubEval`, section 2.4) over `Vec<ActiveMiniBlock>`; per-MB mode
feeds it one MB, batched mode feeds it all surviving MBs. This is the design for b1a, so b1b only adds
dispatch and tests.

**F3. Mode dispatch in the reference** (stream.rs 1166-1240, answered in `2c-1.2-answers.md`):
batched iff `remaining_limit.is_none() && has_payload_sub && surviving_mbs.len() >= 2` (Wave 1 of a
filtered Scan RG); otherwise per-MB. `ActiveRgPhase::PointEval` (stream.rs 1363-1402) is always per-MB with
a fresh `RetainedPackChunks` per MB.

**F4. Deferral and CR01 only exist in batched mode.** `collect_deferred_p1_cols` (reader/mod.rs 925) defers
a payload column only through `can_defer_payload_p1_via_cr01` (mod.rs 899), which needs
`surviving_mbs.len() >= 2`, `limit_remaining.is_none()` (the caller passes `None`),
`l0_payload_len == 0`, exactly one pack, the column not projected, and
`meta.has_chunk_row_index(col)`. The stream.rs caller only calls it when `remaining_limit.is_none()`
(stream.rs 1029). Point mode and any request with a `limit` never defer. Consequence: for per-MB-only
requests, a column with a CR01 index behaves exactly like a column without one.

**F5. CR01 indexes are written for every L1Compact column that has chunk rows in an external pack**
(writer/mod.rs 2463-2484, `rg_encode::record_cr01_rows` skips only `L0_LOCAL_PACK_IDX` rows). L0Fast files
never have CR01. The existing scan.rs fixture (`build_fixture`, 3000-byte payloads, `L1Compact`) therefore
HAS a CR01 index on column 5.

**F6. Inline-ness is dynamic, not metadata.** `col_inline_ok` (eval.rs 1401-1430) is true only when every
pack of the file is open AND short-circuits the needle (`pack_short_circuits_all`). There is no metadata
bit to gate on. Running only 5c (never 5a) is result-identical (an all-short-circuit pack can never match,
so 5c's pack search also returns zero) and never reads more than the reference (reference reads pack
open + TS03 for every group when `needs_fast_path_meta`; 5c reads them only when a chunk row exists).
The only case where 5a saves reads is a deferred (uncached) payload block, which requires CR01 (F4).
So 5a is needed for GET parity only together with CR01 (b2/b3), never in b1.

**F7. Pack staged readers are NOT remote.** `StagedPackResolver::insert_open` builds each pack's
`StagedRangeReader` with `is_remote = false` (take.rs 138-142). Therefore `pack.is_remote()` is false in the
machine: every stepper that takes a `coalesce_remote` / `pack_coalesce_remote` flag must be given
`self.is_remote`, and the retained tail from `pack.retained_tail_start()`. The reference passes
`pack.is_remote()` / `self.reader.is_remote()` (real values).

**F8. `supports_parallel_local_reads()` is false on every staged reader** (io.rs 544-546), so
`pack_short_circuits_all` reads only `TS03` (never `PB02`), `search_pack_rows_flat_multi_chunk_rows_with_threads`
takes its `drive_pack_row_search` stepper path (search.rs 2528), and `prepare_cr01_pack_plan` takes its
stepper path. The reference takes those paths only when the real reader has
`supports_parallel_local_reads() == false` (remote/simulated readers, and the test `CountingReader`, which
does not override the trait default `false`, io.rs 66-71). With a real `SliceReader` / `FileReader` the
reference may take the non-stepper PB02 path and read fewer ranges (see Open Question Q2).

**F9. `pre_resolved` retained chunks skip pack frame reads** (payload.rs 3170-3188): in
`resolve_rg_payload_chunks_from_by_pack`, chunks found in `pre_resolved` are not read from the pack; the
pack is still resolved and `check_chunks_budget` still runs on the FULL cid list. The machine's
`finish_payload_wave` currently passes `&HashMap::new()` (scan.rs 1966-1971); b1a fixes that.

---------------------------------------------------------------------------------------------------

## 1. Changes outside State 5 that b1a must make (Wave-1 changes when substrings exist)

These are the `&[]` / `false` placeholders in scan.rs that the 2c-1.2a implementer left. Every one is a
mirror of a stream.rs line.

### 1.1 `ScanMachine` new fields

```rust
resolved_subs: Arc<Vec<Vec<ResolvedSubTarget>>>,   // Arc so a step can clone it and keep &mut self free
sub_cols_with_trigram: Vec<usize>,
dict_sub_bitmaps: Vec<Vec<Option<Bitmap>>>,        // starts Vec::new(); set in LoadLazy; refreshed after waves
has_payload_sub: bool,
```

`has_payload_sub` = any target of any clause has `meta.col_dir[t.phys_col].locality_group ==
LocalityGroup::ExternalPayload` (stream.rs 1015-1020; compute once in `new`). `ResolvedSubTarget`
is `crate::reader::plan::ResolvedSubTarget` (plan.rs 38, fields `phys_col`, `query`, `ancestor_headers`,
`is_varlen_child`, all `pub(crate)`), `DecodedPhase1` is `crate::reader::plan::DecodedPhase1` (plan.rs 210).

### 1.2 `new()` (scan.rs 301-555). Replace the `// WIP 2c-1.2b` rejection (314-319)

1. After `resolved_preds`/`resolved_filter_exprs`, mirror stream.rs 216-242 exactly:
   for each `clause in req.substrings`: `if clause.is_empty() { early_empty = true }`; for each `sq`:
   `meta.resolve_field_path(&sq.column)?` (reader/meta.rs 1571, `pub(crate)`, returns
   `Result<Option<ResolvedFieldPath>, FormatError>`) `.ok_or(FormatError::SchemaMismatch { reason:
   "substring query column not found in schema" })?`; `if rfp.leaf_type != PhysicalType::Utf8` return
   `SchemaMismatch { reason: "substring query on non-Utf8 column" }`; push
   `ResolvedSubTarget { phys_col: rfp.phys_col_id, ancestor_headers: rfp.ancestor_headers,
   is_varlen_child: rfp.is_varlen_child, query: sq }`. (`PhysicalType` is `crate::types::PhysicalType`.)
2. `sub_cols_with_trigram` (stream.rs 320-330): every `t.phys_col` of every target with
   `(meta.col_dir[t.phys_col].col_flags & COL_FLAG_HAS_TRIGRAM_INDEX) != 0` (import it from
   `crate::format`), sorted and deduped.
3. `preload_dict_cols` (stream.rs 350-354): after the existing filter-expr loop, push `t.phys_col` for every
   target of every clause.
4. `has_filters` (stream.rs 356-360) gains `|| !resolved_subs.is_empty()`.
5. The temporary gate (section 1.8) goes here, after `remaining_limit`, `mode` and `proj_payload_cols` are
   known.
6. Keep the `// WIP 2c-1.2c` top_k rejection.

### 1.3 `lazy_wave_ranges` and `step_load_lazy` (scan.rs 793-803, 862-880)

Reference: stream.rs 441-460. Reference condition for the lazy wave is
`!bloom_cols.is_empty() || !sub_cols_with_trigram.is_empty()`; the machine only tests bloom columns today.
- Change `lazy_wave_ranges(&self, bloom: &[usize], dict: &[usize])` to
  `lazy_wave_ranges(&self, bloom: &[usize], trigram: &[usize], dict: &[usize])`, passing `trigram` as the
  middle argument of `self.inner.collect_missing_lazy_entries(bloom, trigram, dict)` (reader/meta.rs 2406).
  All other callers (Point 1086, unfiltered 1228, filtered 1401, Wave 2 1520) pass `&[]`.
- `step_load_lazy`: `if self.bloom_cols.is_empty() && self.sub_cols_with_trigram.is_empty() {
  load_inline_lazy_indexes(&[], &[], &preload_dict_cols); }` else `lazy_wave_ranges(&bloom_cols,
  &sub_cols_with_trigram, &preload_dict_cols)` -> `cetra_wave(&lazy, false)` -> on re-entry
  `ensure_lazy_indexes_loaded(&bloom_cols, &sub_cols_with_trigram, &preload_dict_cols)` (reader/meta.rs 2566)
  then the existing blooms check.
- At the end of BOTH branches (stream.rs 458): `self.dict_sub_bitmaps = self.inner.build_dict_sub_bitmaps(&self.resolved_subs);`
  (reader/mod.rs 2529). The early `Done` on a failed bloom check precedes it, as in the reference.

### 1.4 `step_next_rg` (scan.rs 883-975)

Replace the placeholders (stream.rs 608-666):
- `prune_rg_mini_blocks(..., &self.resolved_filter_exprs, &*subs, &self.dict_sub_bitmaps)` (scan.rs 906-916).
- `rg_pruned_by_external_packs(rg_idx, &surviving, &*subs, allow_pre_wave1_pack_open)` (scan.rs 924-929).
  In staged mode the function forces `allow_open_packs = false` (reader/mod.rs 738) and only consults
  packs already open with a cached `TS03`: 0 I/O. Opening packs before Wave 1 is State 2 (b3), not b1.
- `build_rg_io_plan(..., &self.resolved_filter_exprs, &*subs)` (scan.rs 952-964).
`let subs = Arc::clone(&self.resolved_subs);` at the top of the function so the borrow does not conflict.

### 1.5 `step_point_wave` (scan.rs 994-1159)

After the `fetch_blocks_and_lazy` call and before parsing L0 (stream.rs 818-819) add
`self.inner.refresh_dict_sub_bitmaps(&self.resolved_subs, &mut self.dict_sub_bitmaps);`
(reader/mod.rs 2566; `self.resolved_subs` derefs to `&Vec<Vec<_>>` -> pass `&self.resolved_subs`).
Nothing else changes: the single bounding span already contains the payload-refs blocks, the ancestor
headers and the L0 region (the substring columns and their ancestors are in `plan.phase1_phys_cols`,
plan.rs 1011-1018, hence in `all_phys_cols()`).

### 1.6 `step_filtered_wave1` (scan.rs 1300-1486), reference `open_rg_filtered_scan` stream.rs 1005-1297

Exact values and order (all `has_payload_sub` references use the new field):
1. `deferred_p1` (stream.rs 1029-1043): `if remaining_limit.is_none() { collect_deferred_p1_cols(rg_idx,
   &open.surviving, &plan, &proj_payload_cols, self.has_payload_sub, &lookup_refs, &pred_refs,
   &resolved_filter_exprs, &*subs) } else { HashSet::new() }` (scan.rs 1325-1339 passes `false` / `&[]` today).
2. `p1_ranges`/`p1_bytes` loop unchanged (scan.rs 1341-1356).
3. `p1_l0_needed = rg.l0_payload_len > 0 && self.has_payload_sub` (stream.rs 1071). When true: push
   `(rg.l0_payload_offset, p1_l0_end)` to `p1_ranges` and `p1_bytes += u64::from(rg.l0_payload_len)` (stream.rs
   1078-1081). `p1_l0_end` is already computed (scan.rs 1310).
4. `p1_dict_cols` unchanged.
5. P2 fold: `if self.is_remote && !self.has_payload_sub { ... }` (stream.rs 1097). With substrings it never
   folds, so `p2_folded = false`. Pass `p1_l0_needed` (not `false`) to `collect_p2_candidate_ranges_and_dicts`
   (scan.rs 1378-1386, 1511-1519).
6. Pack-prefetch eligibility for the wave (stream.rs 1121-1135), passed as the second argument of
   `cetra_wave(&wanted, eligible)` (scan.rs 1404 passes `false`):
   `eligible = has_payload_sub && resolved_preds.is_empty() && resolved_filter_exprs.is_empty() &&
   time_col_idx.is_none() && resolved_lookups.is_empty() && subs.iter().any(|cl| cl.iter().any(|t|
   col_dir[t.phys_col].locality_group == ExternalPayload && open.surviving.iter().any(|&mb|
   self.rg_blocks_at(t.phys_col, rg_idx, mb).map(|b| b.encoding != Encoding::ConstNull) == Ok(true))))`
   (propagate the `Result` instead of comparing it).
7. After the wave is staged: `p1_cache = fetch_blocks_and_lazy(&p1_ranges, &[], &[], &p1_dict_cols)` (unchanged),
   then `self.inner.refresh_dict_sub_bitmaps(&self.resolved_subs, &mut self.dict_sub_bitmaps)` (stream.rs 1147),
   then `l0_from_p1 = if p1_l0_needed { p1_cache.get(&(rg.l0_payload_offset, p1_l0_end)).map(|b|
   ParsedL0Payload::parse(b.clone()).map(Arc::new)).transpose()? } else { None }` (stream.rs 1150-1157).
8. Dispatch. If `!self.has_payload_sub`: keep the existing `eval_phase1_mb` loop but pass `&*subs` and
   `&self.dict_sub_bitmaps` instead of `&[]`, `&[]` (scan.rs 1426-1444) and `None` for `l0_local` is still
   right (no payload substring, `l0_local` is unused). This covers narrow-only substring clauses.
   If `self.has_payload_sub`: create the State 5 state (section 2.3) and return it; do not call
   `eval_phase1_mb` (it would try to read unstaged payload blocks / packs).
9. After State 5 finishes with a non-empty `active`: `retained_chunks = retained.into_map()` (stream.rs 1245), go
   to Wave 2 (section 1.7). Empty `active` -> `ScanState::NextRg` (stream.rs 1242-1244).

### 1.7 `step_rg_wave2` and `RgFiltered` (scan.rs 133-141, 1490-1570)

Reference stream.rs 1247-1286.
- `RgFiltered` gains `l0_from_p1: Option<Arc<ParsedL0Payload>>`, `p1_l0_needed: bool`,
  `retained_chunks: RetainedChunkMap` (`type RetainedChunkMap = HashMap<([u8; 16], u32), Bytes>;`, as in
  stream.rs 45).
- `p2_l0_needed = rg.l0_payload_len > 0 && !p1_l0_needed && self.has_payload_proj` (stream.rs 1249).
  `l0_from_p2` is parsed only when `p2_l0_needed` (from `p2_cache.get(&l0_key).or_else(|| p1_cache.get(&l0_key))`,
  `l0_key = (rg.l0_payload_offset, p1_l0_end)`), and `l0_parsed = l0_from_p1.or(l0_from_p2)` (stream.rs 1279).
  The machine currently parses whenever `l0_payload_len > 0 && has_payload_proj` (scan.rs 1543-1551); change it.
- `collect_p2_candidate_ranges_and_dicts(rg_idx, &active_ids, &plan, &deferred_p1, p1_l0_needed, p1_l0_end,
  has_payload_proj)` (scan.rs 1511-1519 passes `false`).

### 1.8 The temporary "reject CR01" gate (b1a and b1b; removed by b2)

Place in `new()` after `mode`, `remaining_limit` and `proj_payload_cols` are computed. It rejects exactly
the requests on which the reference could take Sub-step 5b (CR01), which the machine does not implement yet:

```rust
// WIP 2c-1.2b2: the CR01 branch (5b).
let batched_possible = remaining_limit.is_none() && mode != CoalesceMode::Point;
if batched_possible
    && meta.schema_meta.pack_ids.len() == 1
    && resolved_subs.iter().any(|clause| {
        group_payload_or_disjuncts(&meta, clause).iter().any(|g| {
            !g.needle.is_empty()
                && !g.targets.iter().any(|t| proj_payload_cols.contains(&t.phys_col))
                && g.targets.iter().any(|t| meta.has_chunk_row_index(t.phys_col))
        })
    })
{
    return Err(FormatError::SchemaMismatch {
        reason: "scan machine: not yet implemented (2c-1.2b2)",
    });
}
```

`group_payload_or_disjuncts(&CetraFileMeta, &[ResolvedSubTarget])` is `pub(crate)` in reader/eval.rs 3661;
`meta.has_chunk_row_index(cidx)` is `pub(crate)` in reader/meta.rs 1372 (a lazy-dir lookup, no I/O).
Why this is exactly right: 5b needs a group with `!any_projected`, one pack, a non-empty needle and a CR01
column (eval.rs 743-782); and 5b exists only in batched mode (F2), which needs `remaining_limit.is_none()`
and is never used in Point mode (F3). Requests with a `limit`, Point requests, projected payload columns,
and every L0Fast file pass the gate. `l0_local.is_none()` (also required by 5b) is per-RG, so the gate is
slightly conservative (a CR01 file has no L0 region anyway). There is NO gate for inline columns (F6).
Consequences for tests: on the L1Compact fixtures b1a/b1b tests must use `limit`, Point, or a projection
that contains the payload column (column 5); unlimited, unprojected multi-MB scans on L1Compact are
rejected until b2.

---------------------------------------------------------------------------------------------------

## 2. Sub-step b1a: per-MB mode

### 2.1 Mirrors

| Reference | Lines | Machine |
|---|---|---|
| `eval_phase1_mb` (clause loop after the narrow part) | eval.rs 1013-1308 | `SubEval` engine, section 2.4 |
| `eval_payload_refs_substring_batch` | payload.rs 3521-3730 | `SubstringBatch`, section 2.5 |
| `load_blocks_on_demand` | eval.rs 1440-1463 | section 2.4 step G4 |
| Wave-1 per-MB loop | stream.rs 1193-1240 | `Wave1Followup`, section 2.3 |
| `PointEval` per MB | stream.rs 1363-1402 | `ActiveRg.sub_eval`, section 2.6 |
| `local_retained` / `pre_resolved` | stream.rs 1324-1336, 1452-1458 | section 2.7 |

### 2.2 Widenings (fn line only, nothing else)

- reader/payload.rs 3733: `fn scan_mb_pass1(` -> `pub(crate) fn scan_mb_pass1(`.
  Signature: `(refs: &FlatPayloadRefs, active_mask: &Bitmap, needle: &[u8], case_insensitive: bool, matcher: &mut Option<NeedleMatcher>) -> (Bitmap, Vec<usize>, Vec<u16>, bool)`
  (hit bitmap, chunk rows, external pack idxs in first-seen order, has L0 chunks).
- reader/payload.rs 3900: `pub(super) fn eval_l0_local_chunks_substring(` -> `pub(crate) fn ...`.
  Signature: `(l0: &ParsedL0Payload, mb_refs: &[Arc<FlatPayloadRefs>], active_chunk_rows: &[Arc<Vec<usize>>], needle: &[u8], case_insensitive: bool, matcher: &mut NeedleMatcher, read_threads: usize, cancel: Option<&Arc<dyn CancelFlag>>, results: &mut [Bitmap]) -> Result<(), FormatError>`.
Already `pub(crate)` and usable as is: `group_payload_or_disjuncts`, `eval_narrow_sub_disjunct`,
`is_payload_blk_all_null`, `decode_ancestor_chain_map`, `AncestorChainMap`, `plan_missing_blocks_on_demand`,
`PayloadOrGroup` (all reader/eval.rs); `CetraReader::{ensure_p1_col, load_blocks_on_demand,
eval_phase1_mb_narrow, refresh_dict_sub_bitmaps, build_dict_sub_bitmaps, collect_deferred_p1_cols,
has_pack_source}`; `payload::search::{PackRowSearchStepper, PackSearchWave, NeedleMatcher,
RetainedPackChunks}`; `CetraFileMeta::has_chunk_row_index`; `FlatPayloadRefs` (`crate::payload`).
Not needed and must NOT be widened in b1a: `eval_payload_refs_substring_batch` (`pub(super)`),
`postscript_can_short_circuit_needle` (b3).

### 2.3 New machine state

```rust
type RetainedChunkMap = HashMap<([u8; 16], u32), Bytes>;   // same alias as reader/stream.rs 45

enum ScanState {
    // ... existing ...
    /// State 5: payload substring search of a filtered Scan row group (after Wave 1).
    RgWave1Followup(Box<Wave1Followup>),
}                                                        // name(): "RgWave1Followup"

/// State 5 of a filtered Scan row group. Everything Wave 1 produced, plus the evaluation in progress.
struct Wave1Followup {
    rg_idx: usize,
    plan: Arc<RgIoPlan>,
    p1_cache: Arc<HashMap<(u64, u64), Bytes>>,
    p1_reader: BlockCacheReader,            // BlockCacheReader::Map { primary: p1_cache, fallback: None, .. }
    l0_from_p1: Option<Arc<ParsedL0Payload>>,
    p1_l0_needed: bool,
    p1_l0_end: u64,
    deferred_p1: HashSet<usize>,
    retained: RetainedPackChunks,           // `RetainedPackChunks::default()`, one per RG (stream.rs 1166)
    mode: FollowupMode,
    /// Narrow-then-substring evaluation of the MB(s) in flight.
    eval: Option<Box<SubEval>>,
    /// Per-MB mode: mini-blocks not yet evaluated (stream.rs `surviving_mbs` loop order).
    queue: VecDeque<usize>,
    /// Mini-blocks that survived (the reference `active_mbs`) and their running row count.
    active: VecDeque<ActiveMiniBlock>,
    active_rows: usize,
}

enum FollowupMode {
    /// `remaining_limit.is_some()` or fewer than 2 surviving mini-blocks (reference per-MB loop).
    PerMb,
    /// b1b only: `remaining_limit.is_none() && surviving.len() >= 2`.
    Batched { surviving: Vec<usize> },
}
```
b1a WIP fallback: when the reference would batch (`remaining_limit.is_none() && has_payload_sub &&
surviving.len() >= 2`) run `PerMb` anyway, with `// WIP 2c-1.2b1b` at the one `if` that b1b replaces
(mirrored in `FollowupMode` selection). Results are identical (F2); reads may exceed the reference.

`ActiveRg` (scan.rs 151-161) gains:
```rust
    /// RG-level chunks retained by Wave-1 substring search (reference `ActiveRgCursor.retained_chunks`);
    /// empty for Point/unfiltered row groups.
    retained_chunks: RetainedChunkMap,
    /// Point mode: chunks retained while evaluating `current` (reference `local_retained`); None otherwise.
    current_retained: Option<RetainedChunkMap>,
    /// `local_retained` of the pending MultiWave mini-block (reference `PendingMbWaves.local_retained`).
    multi_retained: Option<RetainedChunkMap>,
    /// Point mode: the substring evaluation of the next mini-block, kept across `NeedRanges` yields.
    sub_eval: Option<Box<PointEval>>,
```
```rust
struct PointEval { eval: SubEval, retained: RetainedPackChunks }   // fresh `RetainedPackChunks::default()` per MB
```
`ActivePhase::Point(VecDeque<usize>)` is unchanged. Every existing `ActiveRg { .. }` literal gets
`retained_chunks: HashMap::new()`, `current_retained: None`, `multi_retained: None`, `sub_eval: None`,
except the filtered one (`step_rg_wave2`), which gets `retained_chunks` from `RgFiltered`.

### 2.4 The resumable engine `SubEval` (mirror of eval.rs 1052-1305 and 599-998)

```rust
/// What the clause loop needs from its caller.
struct SubCtx<'a> {
    rg_idx: usize,
    read_block: &'a BlockCacheReader,
    l0_local: Option<&'a ParsedL0Payload>,   // Wave 1: l0_from_p1.as_deref(); Point: cur.l0_parsed.as_deref()
    retained: &'a RetainedPackChunks,
}

/// CNF substring evaluation over `active`, resumable across I/O yields.
struct SubEval {
    /// (mb_idx, running mask, decoded Phase-1 columns); masks narrow clause by clause.
    active: Vec<ActiveMiniBlock>,
    /// Index into `resolved_subs` of the clause being evaluated (the reference `ci`).
    clause: usize,
    cs: Option<ClauseState>,
}

struct ClauseState {
    clause_matched: Vec<Bitmap>,   // one per `active` position
    remaining: Vec<Bitmap>,
    group: usize,                  // index into group_payload_or_disjuncts(meta, clause)
    gs: GroupState,
}

enum GroupState {
    /// Nothing done for this group. Re-runnable: it mutates nothing before it yields.
    Fresh,
    /// Blocks are loaded, refs decoded, pass 1 done; the pack/L0 search is in progress.
    Search(Box<GroupSearch>),
}

struct GroupSearch {
    /// (position in `active`, phys_col) per search input, parallel to `batch`'s inputs.
    entries: Vec<(usize, usize)>,
    /// Nested columns: item <-> top-row mapping per (pos, phys_col).
    anc_by_pair: HashMap<(usize, usize), AncestorChainMap>,
    batch: SubstringBatch,
}

enum SubOut { Need, Done }
```

`SubEval::new(active: Vec<ActiveMiniBlock>) -> Self` = `{ active, clause: 0, cs: None }`.
The machine method:

```rust
fn step_sub_eval(
    &mut self,
    ev: &mut SubEval,
    ctx: &SubCtx<'_>,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<SubOut, FormatError>
```
(`let subs = Arc::clone(&self.resolved_subs);` first; `ctx` and `ev` borrow from the caller's boxed state, not
from `self`, so `&mut self` stays free for `self.pending = ...`.)

**Clause loop**, in this order:
1. `if ev.active.is_empty() { return Ok(Done) }`.
2. `while ev.clause < subs.len()`: `clause = &subs[ev.clause]`. If no target of `clause` has
   `col_dir[t.phys_col].locality_group == ExternalPayload`, `ev.clause += 1; continue` (narrow-only clauses
   were already applied by `eval_phase1_mb_narrow`, eval.rs 1056-1058).
3. If `ev.cs.is_none()`, build it (pure; all of reference eval.rs 610-649 / 1063-1095):
   - `clause_matched[pos] = Bitmap::new_zeroed(mask.len())`, `remaining[pos] = mask.clone()` for each `pos`.
   - **Narrow disjuncts first**: `for (di, target) in clause.iter().enumerate()`, skip targets whose column is
     `ExternalPayload`; `dict_bm = self.dict_sub_bitmaps.get(ev.clause).and_then(|v| v.get(di)).and_then(Option::as_ref)`;
     `for pos in 0..active.len()`: skip if `remaining[pos].all_zeros()`;
     `mb_row_count = meta.rg_blocks(0, rg_idx)[mb_idx].row_count as usize`;
     `hits = eval_narrow_sub_disjunct(&self.meta, rg_idx, mb_idx, mb_row_count, target, dict_bm, &remaining[pos], &|c| self.inner.get_cached_dict(c), ctx.read_block, &mut active[pos].2)?`
     (signature at eval.rs 3728); if `!hits.all_zeros()`: `clause_matched[pos] = clause_matched[pos].or(&hits)?; remaining[pos] = remaining[pos].and(&hits.not())?`.
   - `group = 0`, `gs = GroupState::Fresh`.
4. **Group loop.** `groups = group_payload_or_disjuncts(&self.meta, clause)` (recomputed every entry; it is pure
   and cheap). While `cs.group < groups.len()`:
   - `Fresh`:
     G1. `check_cancel(cancel)?`; if every `remaining[pos]` is all-zero -> stop the group loop (eval.rs 658-660).
     G2. `any_projected = group.targets.iter().any(|t| self.proj_payload_cols.contains(&t.phys_col))`.
     G3. (b1: no `compute_inline_fast_path_meta`, no inline tasks, no CR01 hoist; see F6. b2 and b3 insert
         their code HERE, before G4.)
     G4. Build `batch_pairs: Vec<(usize, &ResolvedSubTarget)>` and `missing: Vec<(usize, &ResolvedSubTarget,
         usize, BlockEntry)>`, eval.rs 830-845 / 1125-1141 (`BlockEntry` is `crate::format::BlockEntry`):
         `for &t in &group.targets { cidx = t.phys_col; rg_blocks = meta.rg_blocks(cidx, rg_idx);
         for (pos, (mb_idx, _, decoded_p1)) in active.iter().enumerate() { if remaining[pos].all_zeros() { continue }
         blk = &rg_blocks[*mb_idx]; if is_payload_blk_all_null(blk) { continue }
         mb_row_count = meta.rg_blocks(0, rg_idx)[*mb_idx].row_count as usize;
         if !decoded_p1.contains_key(&cidx) { missing.push((pos, t, mb_row_count, *blk)) } batch_pairs.push((pos, t)) } }`.
     G5. `if batch_pairs.is_empty()` -> group done (go to "group done"). Else `missing.retain(|&(pos, ..)|
         !remaining[pos].all_zeros())`; `active_pairs = batch_pairs` filtered by `!remaining[pos].all_zeros()`
         (eval.rs 849-853; a no-op in b1 but keep it, b2 changes `remaining` inside the loop).
     G6. **Stage on-demand blocks** (`load_blocks_on_demand`, eval.rs 855-863 and 1440-1463):
         `needed_blks = missing.iter().map(|m| m.3)` followed by, for each `(pos, t)` in `active_pairs`,
         `meta.rg_blocks(h, rg_idx)[active[pos].0]` for each `h in t.ancestor_headers`.
         `plan = plan_missing_blocks_on_demand(&needed_blks, ctx.read_block)?` (eval.rs 3047; empty for
         `BlockCacheReader::Slice`, i.e. Point mode). If `!plan.missing.is_empty()` and
         `self.cetra_wave(&plan.missing, false)?` returns `Some(pending)`: `self.pending = Some(pending)`;
         return `Ok(SubOut::Need)` leaving `gs == Fresh` (nothing was mutated; the whole group re-runs on
         re-entry and finds the blocks staged). `cetra_wave` (scan.rs 807) already coalesces exactly like
         `fetch_coalesced_blocks` (the reference path on a normal reader; the staged inner reader would use
         exact reads, which is why the machine coalesces itself). Then
         `on_demand = self.inner.load_blocks_on_demand(&needed_blks, ctx.read_block)?` (re-plans, reads the
         now-staged exact ranges, installs). Reads of `.cetra` blocks happen ONLY here in b1; the blocks go to
         `staged_cetra` (`Sink::Cetra`).
     G7. `anc_by_pair`: for `(pos, t)` in `active_pairs` with non-empty `t.ancestor_headers` and not yet in the
         map: `decode_ancestor_chain_map(&self.meta, rg_idx, mb_idx, mb_row_count, &t.ancestor_headers,
         &|b| on_demand.read_block(b))?` (eval.rs 176; `mb_row_count` as above).
     G8. Decode the `missing` columns, sequentially (the reference parallel branch for `threads > 1 &&
         missing.len() >= 2` produces the same values): for `(pos, t, mb_row_count, _)` in `missing`:
         `check_cancel(cancel)?`; `expected_len = anc_by_pair.get(&(pos, t.phys_col)).map_or(mb_row_count, |a| a.expected_item_count)`;
         `self.inner.ensure_p1_col(t.phys_col, rg_idx, active[pos].0, expected_len, &on_demand, &mut active[pos].2)?`
         (eval.rs 1344; it decodes `FlatPayloadRefs` for `ExternalPayload`, including varlen children).
     G9. Item masks (eval.rs 943-957): for `(pos, t)` in `active_pairs`: if `anc_by_pair` has `(pos, t.phys_col)`
         -> `imask = anc.expand_top_mask(&remaining[pos], true)?`; if `imask.all_zeros()` skip the pair;
         `Some(imask)`; else `None`. Push `(pos, t.phys_col)` to `entries` and
         `(Arc<FlatPayloadRefs>, Bitmap)` to `inputs`, where the Arc is
         `match &active[pos].2[&cidx] { DecodedPhase1::FlatPayloadRefs(r) => Arc::clone(r), _ => return Err(FormatError::Corrupt { reason: "unexpected Phase 1 variant for ExternalPayload substring query" }) }`
         and the mask is `imask.unwrap_or_else(|| remaining[pos].clone())`.
     G10. If `inputs.is_empty()` -> group done. Else `batch = SubstringBatch::new(inputs, group.needle,
          group.case_insensitive, any_projected)`; `cs.gs = GroupState::Search(Box::new(GroupSearch { entries, anc_by_pair, batch }))`;
          continue with `Search`.
   - `Search(gs)`: call `self.step_substring_batch(&mut gs.batch, ctx, cancel)?` (section 2.5). `None` -> `Ok(Need)`
     (`self.pending` is set). `Some(bms)`: for `((pos, cidx), bm)` in `gs.entries.iter().zip(bms)`:
     `top_bm = gs.anc_by_pair.get(&(pos, cidx)).map(|anc| anc.fold_item_hits_to_top(&bm, mb_row_count_of(pos)))` (`?`);
     `hits = top_bm.as_ref().unwrap_or(&bm).and(&remaining[pos])?`; if `!hits.all_zeros()`:
     `clause_matched[pos] = clause_matched[pos].or(&hits)?; remaining[pos] = remaining[pos].and(&hits.not())?`
     (eval.rs 981-995). Then group done.
   - **Group done**: `cs.group += 1; cs.gs = Fresh`.
5. **Clause done** (eval.rs 1000-1006 / 1301-1304): `for (pos, (_, mask, _)) in active.iter_mut().enumerate()
   { *mask = mask.and(&clause_matched[pos])?; }`, `active.retain(|(_, m, _)| m.count_ones() > 0)`,
   `ev.cs = None; ev.clause += 1`; `if active.is_empty() { return Ok(Done) }`.
6. After the last clause `return Ok(Done)`; the result is `ev.active` (masks final, `decoded_p1` carried).

Cancel points (match the reference): group start (G1), per decoded column (G8), the narrow stage per MB
(the callers' `check_cancel`), plus everything inside the steppers and `SubstringBatch`.

### 2.5 `SubstringBatch`: `eval_payload_refs_substring_batch` as a resumable stage

Mirror of payload.rs 3521-3730 (the machine does NOT call that function). One search input = one
`(Arc<FlatPayloadRefs>, item mask)`.

```rust
struct SubstringBatch {
    needle: Vec<u8>,
    case_insensitive: bool,
    /// `any_projected`: pass `Some((pack_id, retained))` to the pack stepper (reference
    /// `any_projected.then_some(retained)`).
    retain: bool,
    refs: Vec<Arc<FlatPayloadRefs>>,
    /// Pass-1 inline hits; pack and L0 hits are OR-ed in. Sized `refs[m].len()` (item level for nested).
    results: Vec<Bitmap>,
    active_chunk_rows: Vec<Arc<Vec<usize>>>,
    /// `external_pack_idxs`, ascending (the reference iterates a `BTreeSet<u16>`).
    pack_idxs: Vec<u16>,
    has_l0: bool,
    pack_pos: usize,
    stepper: Option<PackRowSearchStepper>,
    stage: BatchStage,
}
enum BatchStage { Packs, L0, Done }
```

`SubstringBatch::new(inputs: Vec<(Arc<FlatPayloadRefs>, Bitmap)>, needle: &[u8], ci: bool, retain: bool) -> Self` (pure):
1. If `inputs.is_empty()` or every mask is all-zero: `results = refs.map(|r| Bitmap::new_zeroed(r.len()))`,
   `stage = Done` (payload.rs 3534-3539).
2. Else if `needle.is_empty()`: `results[m]` has bit `i` set for every `i in mask.iter_ones()` with
   `i < refs.len()` and `refs.row_kind(i) != FLAT_REF_NULL` (`crate::payload::FLAT_REF_NULL`);
   `stage = Done`. This path never opens a pack (0 `NeedPackOpen`, works with `packs: None`), payload.rs 3540-3553.
3. Else pass 1 (payload.rs 3608-3624, serial form; the parallel form gives the same values):
   `let mut matcher: Option<NeedleMatcher> = None;` and for each input call
   `scan_mb_pass1(&refs[m], &mask, needle, ci, &mut matcher)` -> `(bm, chunk_rows, ext_packs, mb_has_l0)`;
   `results.push(bm)`, `active_chunk_rows.push(Arc::new(chunk_rows))`, union `ext_packs` into a `BTreeSet<u16>`,
   `has_l0 |= mb_has_l0`. If the set is empty and `!has_l0` -> `stage = Done` (payload.rs 3626-3628); else
   `stage = Packs`. Do not store the `NeedleMatcher`; build a fresh one for L0 (payload.rs 3714-3715 does
   `get_or_insert_with`, equivalent).

```rust
fn step_substring_batch(
    &mut self,
    b: &mut SubstringBatch,
    ctx: &SubCtx<'_>,
    cancel: Option<&Arc<dyn CancelFlag>>,
) -> Result<Option<Vec<Bitmap>>, FormatError>   // None: self.pending is set
```
Loop:
- `Done` -> `return Ok(Some(std::mem::take(&mut b.results)))`.
- `Packs`: `check_cancel(cancel)?` (payload.rs 3634). If `b.pack_pos >= b.pack_idxs.len()`: `stage = L0` (if
  `b.has_l0`) else `Done`; continue. Otherwise, if `b.stepper.is_none()`:
  1. `pack_idx = b.pack_idxs[b.pack_pos]`; `pack_id = self.pack_id_of(pack_idx)?` (`Corrupt "payload ref
     pack_idx out of bounds"`, matches payload.rs 3637-3644).
  2. `if self.ensure_pack_open(pack_id)? { return Ok(None) }` (scan.rs 1695: Rule A for an embedded pack,
     `NeedPackOpen` for an external one, `Err(MissingPack)` when marked missing = the reference
     `resolve_pack` error). On re-entry the pack is known and the loop continues here.
  3. `let (_, pack) = self.staged_packs.get_open(pack_id).ok_or(FormatError::MissingPack { pack_id })?;`
  4. Row filter (payload.rs 3632, 3673-3690): `multi_pack = b.pack_idxs.len() > 1`; the slice is
     `b.active_chunk_rows.clone()` when `!multi_pack || b.pack_pos == 0`, else
     `b.active_chunk_rows.iter().enumerate().map(|(m, rows)| Arc::new(rows.iter().copied().filter(|&r| !b.results[m].get(r)).collect::<Vec<usize>>()))`.
  5. `b.stepper = Some(PackRowSearchStepper::new(b.refs.clone(), rows, pack_idx, b.needle.clone(),
     b.case_insensitive, self.read_threads, self.is_remote, pack.retained_tail_start()))`
     (search.rs 8730; `coalesce_remote = self.is_remote` per F7).
  Then drive the stepper (the loop of `drive_pack_row_search`, search.rs 10090-10120):
  ```
  loop {
      let retain = b.retain.then_some((pack_id, ctx.retained));      // Option<([u8;16], &RetainedPackChunks)>
      match stepper.step(&pack, retain, cancel)? {
          PackSearchWave::NeedRanges(spans) => {
              if let Some(p) = self.pack_spans_wave(pack_id, &spans)? { self.pending = Some(p); return Ok(None); }
              let (staged, _) = get_open(pack_id)...;
              stepper.feed(staged.read_ranges(&spans)?)?;            // every span is staged now
          }
          PackSearchWave::Done => break,
      }
  }
  ```
  `step` returns the same wave again while it is awaiting `feed`, so on re-entry after the wire bytes were
  inserted the machine calls `step` again, finds nothing missing, reads and feeds. Keep `b.stepper` between
  yields. On `Done`: `for (m, bm) in stepper.into_bitmaps().into_iter().enumerate() { for bit in bm.iter_ones()
  { let _ = b.results[m].set(bit, true); } }` (payload.rs 3703-3707); `b.stepper = None; b.pack_pos += 1`.
- `L0` (payload.rs 3710-3727): `let l0 = ctx.l0_local.ok_or(FormatError::Corrupt { reason: "missing L0 local
  payload region for chunked L0 row" })?;` `let mut matcher = NeedleMatcher::new(&b.needle, b.case_insensitive);`
  `eval_l0_local_chunks_substring(l0, &b.refs, &b.active_chunk_rows, &b.needle, b.case_insensitive, &mut matcher,
  self.read_threads, cancel, &mut b.results)?`; `stage = Done`. Pure: the L0 region was fetched with Wave 1
  (`p1_l0_needed`) or the Point slice. This runs AFTER every external pack (matches the reference order).

New helper shared by this stage and by `pack_wire_need` (refactor that function to use it):
```rust
/// The pending wave that stages `spans` (pack-relative, already planned/coalesced by the caller) in the
/// staged reader of `pack_id` (Rule B), or `None` when every byte is already staged.
fn pack_spans_wave(&self, pack_id: [u8; 16], spans: &[Range<u64>]) -> Result<Option<Pending>, FormatError> {
    let Some((staged, _)) = self.staged_packs.get_open(pack_id) else { return Err(FormatError::MissingPack { pack_id }) };
    let missing = staged.missing_subranges(spans)?;
    if missing.is_empty() { return Ok(None); }
    let (target, wire) = translate_pack_ranges(self.pack_span(pack_id)?, pack_id, missing.clone())?;
    Ok(Some(Pending::Wire(PendingWire { target, ranges: wire, sink: Sink::Pack { pack_id, rel: missing }, prefetch_packs: Vec::new() })))
}
```
The pack-relative missing ranges go into `Sink::Pack.rel`; the wire ranges are `.cetra` coordinates for an
embedded pack (Rule B, `2c-1.2-answers.md` Q1). The stepper's `NeedRanges` spans are already coalesced by the
stepper (`PendingPackWave::begin`, search.rs 7600-7640) using the flags passed to `new`; the machine must NOT
coalesce them again (unlike `pack_wire_need`, which plans its own spans).

Errors: `MissingPack` (pack not available), `Corrupt` from the stepper/validation, `Cancelled`. A pack
`feed_pack_open(None)` marks the pack missing; the NEXT `poll` returns `Err(MissingPack)` through
`ensure_pack_open`. No payload content or needle is ever put in an error.

### 2.6 Where the engine runs (b1a)

**Wave-1 per-MB loop** (`step_wave1_followup`, mirrors stream.rs 1193-1240). Entered with
`mode == PerMb`. Destructure the box into disjoint field borrows before calling `step_sub_eval`.
```
loop {
    check_cancel(cancel)?;
    if f.eval.is_none() {
        let Some(mb_idx) = f.queue.pop_front() else { break };
        (mask, decoded_p1) = self.inner.eval_phase1_mb_narrow(rg_idx, mb_idx, &plan, self.time_col_idx,
            &self.time_range, &lookup_refs, &pred_refs, &self.resolved_filter_exprs, &*subs,
            &self.dict_sub_bitmaps, &f.p1_reader, None)?;                       // eval.rs 1311
        if mask.all_zeros() { continue }                                         // eval_phase1_mb returns early
        f.eval = Some(Box::new(SubEval::new(vec![(mb_idx, mask, decoded_p1)])));
    }
    let ctx = SubCtx { rg_idx, read_block: &f.p1_reader, l0_local: f.l0_from_p1.as_deref(), retained: &f.retained };
    match self.step_sub_eval(eval, &ctx, cancel)? { Need => return Ok((state_back, Some(Emit::Need))), Done => {} }
    let ev = f.eval.take();  let Some((mb_idx, mut mask, decoded_p1)) = ev.active.pop() else { continue };
    let hits = mask.count_ones();   if hits == 0 { continue }
    // limit handling, byte-for-byte the existing scan.rs 1449-1467 code (lim/rem/trim_bitmap_mask/active_rows),
    // with `break` also clearing `f.queue`.
}
```
Then (queue exhausted): `retained_chunks = f.retained.into_map()` (reference moves it after the loop, stream.rs
1245; clone the handle first if `f.retained` is borrowed), `if f.active.is_empty() -> NextRg`, else
`RgWave2(RgFiltered { .., l0_from_p1, p1_l0_needed, retained_chunks })`.

**Point mode** (`next_active_mb`, scan.rs 1627-1680; reference stream.rs 1363-1402). Change it to
`&mut self`, and make it return `Result<NextMb, FormatError>` with
`enum NextMb { Mb(ActiveMiniBlock, Option<RetainedChunkMap>), None, Need }`. In the `ActivePhase::Point(queue)`
arm:
```
loop {
    check_cancel(cancel)?;
    if cur.sub_eval.is_none() {
        let Some(mb_idx) = queue.pop_front() else { return Ok(NextMb::None) };
        (mask, decoded_p1) = inner.eval_phase1_mb_narrow(cur.rg_idx, mb_idx, &cur.plan, time_col_idx, &time_range,
            &lookup_refs, &pred_refs, &resolved_filter_exprs, &*subs, &self.dict_sub_bitmaps,
            &cur.block_reader, None)?;
        if mask.all_zeros() { continue }
        if !self.has_payload_sub {  // unchanged fast path: the narrow part is the whole evaluation
            -> existing hits/limit code, retained = RetainedPackChunks::default().into_map() equivalent empty map
        }
        cur.sub_eval = Some(Box::new(PointEval { eval: SubEval::new(vec![(mb_idx, mask, decoded_p1)]),
                                                 retained: RetainedPackChunks::default() }));
    }
    run step_sub_eval with ctx { read_block: &cur.block_reader, l0_local: cur.l0_parsed.as_deref(), retained: &pe.retained }
    Need -> return NextMb::Need;  Done -> take pe, pop the single active entry (none => continue)
    hits = mask.count_ones(); if hits == 0 { continue }
    if let Some(rem) = self.remaining_limit && hits > rem { trim_bitmap_mask(&mut mask, rem, self.desc_limit) }
    return Ok(NextMb::Mb((mb_idx, mask, decoded_p1), Some(pe.retained.into_map())));
}
```
`step_active` (scan.rs 1573-1624) maps: `Mb(mb, retained)` -> `cur.current = Some(mb); cur.current_retained = retained;`
`None` -> `NextRg`; `Need` -> `return Ok((ScanState::Active(cur), Some(Emit::Need)))`.
`ActivePhase::Ready` -> `Mb(mb, None)`. (When `!has_payload_sub` the existing `eval_phase1_mb` call with
`&*subs`/`&self.dict_sub_bitmaps` in place of `&[]` may stay; narrow-only substrings are handled by it.)

### 2.7 State 7 changes (scan.rs 1849-1989)

1. Field `ActiveRg.current_retained` is set in `step_active` as above; clear it (`= None`) whenever
   `cur.current = None`.
2. `finish_payload_wave(&mut self, cur: &ActiveRg, wave, by_pack, multi: bool)`: build
   `pre_resolved: &RetainedChunkMap = if multi { cur.multi_retained.as_ref() } else { cur.current_retained.as_ref() }.unwrap_or(&cur.retained_chunks)`
   (reference `local_retained.as_ref().unwrap_or(&cur.retained_chunks)`, stream.rs 1332 and 1452). Pass it to
   `resolve_rg_payload_chunks_from_by_pack(by_pack, l0, pre_resolved, self.read_threads)` (replace the
   `&HashMap::new()` at scan.rs 1969) and to `pack_wire_need`.
3. `pack_wire_need(&self, by_pack, pre_resolved)` (scan.rs 1781-1813): for each external `(pidx, cids)`, FIRST
   `missing_cids = cids.iter().copied().filter(|cid| !pre_resolved.contains_key(&(pack_id, *cid))).collect::<Vec<u32>>()`;
   `if missing_cids.is_empty() { continue }` (F9, plan State 7 step 2); then
   `pack.prepare_frame_chunk_groups(&missing_cids)?` and the rest as today.
   `check_wave_chunks_budget` keeps using the FULL `by_pack` (F9).
4. MultiWave (scan.rs 1933-1943): when creating `cur.multi`, also `cur.multi_retained = cur.current_retained.take()`
   (so a Point-mode MB keeps its retained chunks for every sub-wave, reference `PendingMbWaves.local_retained`);
   the multi branch of `payload_step` passes `multi = true`; clear `multi_retained` when `cur.multi` becomes
   `None`. The SingleWave branch passes `multi = false`.
5. `clear_staged` after a wave stays (scan.rs 1984). `retained` Bytes live in the maps, not in the staged readers.

### 2.8 Tests for b1a (`sans_io::scan::tests`, prefix `scan_machine_`)

All use `assert_parity`-style comparison: bit-identical batches and row IDs against `CetraScanIter`, and
`machine_cetra + machine_pack <= ref_cetra + ref_pack` for remote AND local readers (the harness `CountingReader`
returns `supports_parallel_local_reads() == false`, so both sides take the stepper paths, F8). Add a fixture
helper that varies the data (needle at row ids with known positions; a `needle straddling a payload sub-chunk
boundary` row: payload rows over 64 KiB are split into sub-chunks, `PAYLOAD_REFS_SUBCHUNK_MIN_RAW`, payload/mod.rs 58;
place the needle across a split and assert `ref_pack > 0`). Respect the gate (section 1.8): on L1Compact use
`limit`, Point, or a projection containing column 5.
1. `scan_machine_substring_matches_reference_short_needle_with_limit`: `ScanRequest { substrings: vec![vec![SubstringQuery::like("input", "NEEDLE_HIT_")]], limit: Some(20), projection: Some(vec![0,2]) }` on L0Fast, L1Compact external, L1Compact embedded; local and remote; with row IDs.
2. `scan_machine_substring_boundary_match_across_chunks`: row of 200 KiB with the needle straddling a sub-chunk boundary, `limit: Some(5)`; L1Compact external and embedded, remote. Asserts the row is found and equals the reference.
3. `scan_machine_substring_ilike_and_long_needle`: `SubstringQuery::ilike`, needle longer than `MAX_EDGE_NEEDLE_LEN` (64, search.rs 39) with `limit`.
4. `scan_machine_empty_needle_opens_no_pack`: needle `""`; run with `packs: None` through `drive_scan_sync`; assert Ok, identical to the reference, and that no `NeedPackOpen` step was emitted (use `drive_collect`-style loop counting steps).
5. `scan_machine_two_byte_needle_has_no_trigram_read`: needle of 2 bytes; no pack GET for a pack with no chunk row hit; parity.
6. `scan_machine_substring_mixed_narrow_and_payload_or_clause`: one clause `[like("name","span-op-3"), like("input","NEEDLE_HIT_")]` plus `limit`; parity.
7. `scan_machine_substring_nested_external_payload`: a `List<Struct<..., ExternalPayload>>` fixture (see reader/tests.rs fixtures named with `shredded`/`varlen` payload children; build one with a nested struct whose `Utf8` leaf is an external payload) with `limit`; exercises `AncestorChainMap`, `expand_top_mask`, `fold_item_hits_to_top`.
8. `scan_machine_substring_l0_local_chunks`: L0Fast, needle only in L0-local chunk rows, `limit`; exercises `eval_l0_local_chunks_substring` and Wave-1 L0 fetch (`p1_l0_needed`).
9. `scan_machine_substring_missing_pack_when_needed_and_fallthrough_when_not`: L1Compact external, `packs: None`: (a) a needle that needs the chunk rows -> `Err(MissingPack)`; (b) a needle that matches only inline rows or whose RG is pruned by narrow filters -> Ok and identical to the reference (reference gets the real resolver).
10. `scan_machine_point_lookup_with_payload_substring`: `coalesce_mode: Point` + `IdLookup::eq("trace_id", tid_of_row_45)` + `like("input","NEEDLE_HIT_45_")` (hit) and with `NEEDLE_HIT_46_` (no hit); projection with column 5 so `local_retained` feeds State 7 and `pack GETs` equal 0 extra frame reads (assert machine pack GETs <= reference).
11. `scan_machine_substring_retained_chunks_reach_state7`: filtered scan, `projection: Some(vec![0,5])`, `limit`, L1Compact: asserts machine pack GETs <= reference (this fails if `pre_resolved` is not honoured; reference reads each matched chunk once).
12. `scan_machine_substring_cancel_and_budget`: extend the existing cancel/budget test with a substring request (cancel flag set after the first `NeedRanges`).
13. Extend `scan_machine_is_send_and_debug_is_privacy_safe` with a substring needle `SECRET_NEEDLE_VALUE` and assert `Debug` (state names only) does not contain it, for the new `ScanState`.
14. `scan_machine_unlimited_cr01_substring_is_rejected_until_b2`: (temporary, deleted in b2) L1Compact, no limit, unprojected `like("input", ..)` -> `Err(SchemaMismatch { reason: "scan machine: not yet implemented (2c-1.2b2)" })`.
Also keep the 2c-1.2a `cases()` matrix green (it has no substrings).

### 2.9 Size note

The engine and `SubstringBatch` are N-generic from the start (F2), so b1a is the largest step
(about 650-800 lines of code plus tests). If the implementer wants a smaller first commit, section 1 alone
(1.1-1.7, narrow-only substring requests on the `name` column with its trigram bloom, no payload) is a
self-contained `wip: 2c-1.2b1a0` commit with parity tests on a `like("name", ...)` request; this is optional
and does not change any contract here.

---------------------------------------------------------------------------------------------------

## 3. Sub-step b1b: batched multi-MB mode

Mirror of `eval_phase1_mbs_batched_payload` (eval.rs 490-1010), non-CR01 and non-inline parts only, called
from stream.rs 1168-1191. By F2 the clause/group/5c machinery is already `SubEval`; b1b adds only the
dispatch and the narrow stage.

1. **Dispatch** (`step_filtered_wave1`, where the b1a `// WIP 2c-1.2b1b` fallback is):
   `mode = if self.remaining_limit.is_none() && self.has_payload_sub && open.surviving.len() >= 2 { Batched } else { PerMb }`
   (stream.rs 1168). `Batched` stores `surviving`.
2. **Narrow stage** (eval.rs 509-594, serial branch 566-590): on the first entry of `step_wave1_followup`
   in `Batched` mode, if `f.eval.is_none()`: `check_cancel`; for each `mb_idx in surviving`: `check_cancel`;
   `(mask, decoded_p1) = inner.eval_phase1_mb_narrow(rg_idx, mb_idx, &plan, time_col_idx, &time_range,
   &lookup_refs, &pred_refs, &resolved_filter_exprs, &*subs, &dict_sub_bitmaps, &p1_reader, None)?`; keep when
   `mask.count_ones() > 0`. If none kept -> `NextRg` (reference returns an empty `Vec`, stream.rs 1242).
   Else `f.eval = Some(Box::new(SubEval::new(kept)))`. (The reference computes this stage in parallel when
   `narrow_workers > 1`; same output order and values.)
3. **Search**: `step_sub_eval` with `ctx { read_block: &f.p1_reader, l0_local: f.l0_from_p1.as_deref(),
   retained: &f.retained }`, exactly as per-MB. On `Done`: `f.active = ev.active.into()` (reference
   `.into()`, no limit handling since `remaining_limit.is_none()`), then the common tail of 2.6.
   `SubEval` already evaluates every clause once across all MBs (narrow disjuncts disjunct-major, groups with
   one `PackRowSearchStepper` pass over ALL MBs' inputs, one `load_blocks_on_demand` per group over all MBs).
4. The reference passes `any_projected.then_some(retained)`: unchanged (the `retain` flag of `SubstringBatch`).
5. Gate (1.8) stays. Remove only the b1a fallback.

Tests (L0Fast, and L1Compact with `projection` containing column 5 so the gate passes; local and remote):
1. `scan_machine_batched_substring_unlimited_l0_fast`: unlimited, `like("input","NEEDLE_HIT_")`, several RGs with several MBs each; parity incl. row IDs.
2. `scan_machine_batched_substring_dedups_pack_waves_across_mbs`: L1Compact external, `projection: Some(vec![0,5])`, narrow predicate that leaves several MBs per RG; assert `machine pack GETs <= reference pack GETs` (a per-MB fallback would exceed it; the single stepper pass over all MBs is what keeps it equal).
3. `scan_machine_batched_substring_nested_and_mixed_or`: nested List<Struct<ExternalPayload>> and a mixed narrow+payload OR clause, unlimited.
4. `scan_machine_batched_substring_two_groups_same_column`: clause with two needles on the same column (two `PayloadOrGroup`s), unlimited; exercises groups after a partial `remaining`.
5. `scan_machine_batched_substring_narrow_filters_to_zero_skips_pack_reads`: predicate that kills every row -> 0 pack GETs and 0 `NeedPackOpen`.

---------------------------------------------------------------------------------------------------

## 4. Sub-step b2: CR01 (Sub-step 5b)

Reference: `eval_phase1_mbs_batched_payload` eval.rs 740-829 (hoist and target loop), `eval_cr01_col_in_rg`
eval.rs 1468-1534, steppers `Cr01PackPlanStepper` (search.rs 7800; `new(needle: Vec<u8>, ci: bool, read_threads: usize, coalesce_remote: bool, retained_tail_start: Option<u64>)`, `step(&mut self, pack: &ChunkPackReader, cancel) -> Result<PackSearchWave>`, `feed(Vec<Bytes>)`, `into_result() -> Option<Cr01PackPlan>`, as used by `prepare_cr01_pack_plan` search.rs 7389-7411) and `Cr01ColEvalStepper` (eval.rs 2134; `new` 2248, `step(&mut self, reader: &CetraReader, pack: &ChunkPackReader, cancel) -> Result<Cr01ColEvalWave>` 2386, `feed_cetra` 2493, `feed_pack` 2546, `into_hits() -> Vec<(usize, Bitmap)>` 2563). CR01 exists only in batched mode (F2/F4): per-MB mode runs `SubEval` with `cr01_allowed = false`.

### 4.1 Eligibility (exact reference; plan item 6 5b differs in two places, see Q3 and Q4)

Hoist (once per payload group, G3 before G4), eval.rs 743-782:
`l0_local.is_none() && meta.schema_meta.pack_ids.len() == 1 && !any_projected && !group.needle.is_empty()` and
`any_cr01_col`, where `any_cr01_col = group.targets.iter().any(|t| !col_inline_ok(t) && meta.has_chunk_row_index(t.phys_col) && exists pos: !remaining[pos].all_zeros() && !active[pos].2.contains_key(&t.phys_col) && !is_payload_blk_all_null(&rg_blocks[active[pos].0]))`.
In b2 `col_inline_ok` is always false (5a is b3); b3 supplies the real value. `SubCtx` gains `cr01_allowed: bool`
(true only in batched mode); eligibility also requires it.

### 4.2 New state

```rust
enum GroupState {
    Fresh,
    /// 5b hoist: opening the single pack and driving the pack plan.
    Cr01Plan(Box<Cr01PlanState>),
    /// 5b target loop: `idx` is the next `group.targets` index to classify; `current` is a column evaluation in flight.
    Cr01Targets(Box<Cr01TargetsState>),
    Search(Box<GroupSearch>),
}
struct Cr01PlanState { stepper: Cr01PackPlanStepper }
struct Cr01TargetsState {
    pack: Arc<ChunkPackReader>,
    plan: Arc<Cr01PackPlan>,
    idx: usize,
    batch_pairs: Vec<(usize, usize)>,              // (pos, target index in group.targets) built so far
    missing: Vec<(usize, usize, usize, BlockEntry)>,
    current: Option<(usize /*target idx*/, Cr01ColEvalStepper)>,
}
```
(`Cr01PackPlan` is `crate::payload::search::Cr01PackPlan`, search.rs 7377; store target INDICES, not
references, so the state is owned.)

### 4.3 Steps (after 5a in b3; in b2 directly after G2)

1. **Hoist.** If eligible: `pack_id = pack_ids[0]`; `if self.staged_packs.is_missing(pack_id) { fall through (reference: Err(MissingPack) -> None) }`
   else `if self.ensure_pack_open(pack_id)? { return Need }`. (`ensure_pack_open` errors on a missing pack; check
   `is_missing` first so a missing pack falls through to 5c instead of failing, eval.rs 765-769; a pack that
   becomes missing through `feed_pack_open(None)` is detected by the `is_missing` check on re-entry.)
   Then create `Cr01PackPlanStepper::new(group.needle.to_vec(), ci, self.read_threads, self.is_remote, pack.retained_tail_start())`
   and drive it with the same loop as 2.5 (spans -> `pack_spans_wave` -> `read_ranges` -> `feed`) until
   `PackSearchWave::Done`. `into_result()`: `Some(plan)` -> `Arc::new(plan)` and `Cr01Targets`; `None` ->
   not eligible, go on as if the hoist failed (5c for all targets).
2. **Target loop** (eval.rs 787-846), per `&t in &group.targets`, in order. `col_inline_ok` -> (b3). Else if
   the CR01 plan exists and `meta.has_chunk_row_index(cidx)`: push `(pos, t)` to `batch_pairs` for every `pos`
   with `!remaining[pos].all_zeros() && decoded_p1.contains_key(&cidx) && !is_payload_blk_all_null(..)`
   (those already-decoded MBs go through 5c), then run the column evaluation (4.4) and `continue`. Otherwise
   the b1 classification (G4 body) for this target.
3. After the target loop, the b1 steps G5-G10 run on the accumulated `batch_pairs` / `missing`
   (`remaining` has been reduced by the CR01 hits, so G5's retain/filter now matter).

### 4.4 One CR01 column (`eval_cr01_col_in_rg`)

`surviving_mbs: Vec<(usize, usize, usize, Bitmap)>` = for each `pos` with `!active[pos].2.contains_key(&cidx)`:
`(pos, mb_idx, mb_row_count, remaining[pos].clone())` (eval.rs 1484-1496). Create
`Cr01ColEvalStepper::new(&self.inner, rg_idx, cidx, group.needle.to_vec(), ci, Arc::clone(&plan), pack.toc().chunks.len(), pack.postscript().edge_table_len > 0, ctx.read_block.clone(), surviving_mbs, self.read_threads, self.is_remote /*cetra_coalesce_remote*/, self.is_remote /*pack_coalesce_remote, F7*/, false /*exact_cetra_reads: reference passes self.staged_exact_reads = false*/, self.staged_cetra.retained_tail_start(), pack.retained_tail_start())`.
Loop `stepper.step(&self.inner, &pack, cancel)?`:
- `NeedCetraRanges(ranges)`: new helper `cetra_spans_wave(&self, ranges: &[Range<u64>]) -> Result<Option<Pending>>`
  (`missing = staged_cetra.missing_subranges(ranges)?`; non-empty -> `Pending::Wire { target: IoTarget::Cetra,
  ranges: missing, sink: Sink::Cetra, prefetch_packs: Vec::new() }`). `Some(p)` -> pending, return Need. `None` ->
  `stepper.feed_cetra(self.staged_cetra.read_ranges(&ranges)?)?`.
- `NeedPackRanges(ranges)`: `pack_spans_wave(pack_id, &ranges)`; `None` -> `stepper.feed_pack(staged.read_ranges(&ranges)?)?`.
- `Done`: for `(pos, hits)` in `stepper.into_hits()`: `clause_matched[pos] = clause_matched[pos].or(&hits)?;
  remaining[pos] = remaining[pos].and(&hits.not())?` (eval.rs 1529-1532).
The CR01 stepper includes its own CR01 header, bucket and candidate-block waves (they come back as
`NeedCetraRanges`) and an internal `InlineFastPathStepper`; nothing else to add.

### 4.5 Wave-1 and gate changes

- Remove the 1.8 gate. `collect_deferred_p1_cols` (passed `has_payload_sub = true`, section 1.6) now defers
  CR01 columns in batched row groups; the batched path 5c reads deferred blocks on demand through G6
  (`load_blocks_on_demand`), exactly like the reference.
- Tests (remote and local with `read_threads = 1`; `prepare_cr01_pack_plan` with a parallel-local reader and
  `read_threads > 1` takes a non-stepper path, F8):
  `scan_machine_cr01_short_needle`, `scan_machine_cr01_long_needle` (> 64 bytes), `scan_machine_cr01_ilike`,
  `scan_machine_cr01_multi_column_group` (two columns, same needle), `scan_machine_cr01_nested_column`,
  `scan_machine_cr01_falls_back_to_5c_when_projected` (projection contains the column),
  `scan_machine_cr01_missing_pack_falls_through_to_5c` (`packs: None`: the 5c path then fails with
  `MissingPack` only if a chunk row needs the pack, else succeeds),
  `scan_machine_cr01_skips_ctpk_when_header_proves_no_match`. Fixtures must have the needle PRESENT in the pack
  (otherwise the reference takes 5a, F6, which b3 implements); assert `ref_pack > 0`.

---------------------------------------------------------------------------------------------------

## 5. Sub-step b3: InlineFastPath (5a), State 2, widening

### 5.1 Widening

search.rs 5447: `fn postscript_can_short_circuit_needle(` -> `pub(crate) fn postscript_can_short_circuit_needle(`
(signature `(ps: &PackPostscript, needle: &[u8], case_insensitive: bool) -> bool`; false when `trigram_len == 0`,
`needle.len() < 3`, edge-table needle shorter than 5, or a too-long edge needle with no usable window). It has a
live non-test caller in b3 (both 5.2 and 5.3).

### 5.2 Sub-step 5a (G3 in the engine)

Reference: `compute_inline_fast_path_meta` eval.rs 1365-1437 (called when `needs_fast_path_meta`, eval.rs 666-682
batched, 1108-1118 per-MB), the inline tasks (eval.rs 684-738 batched, 1120-1162 per-MB), and
`eval_inline_fast_path_blocks` eval.rs 1670-1705 driving `InlineFastPathStepper` (eval.rs 1787; `new` 1831,
`step(&mut self, reader: &CetraReader, cancel) -> Result<CetraRangesWave>` 1887, `feed` 1977,
`into_result() -> (Vec<(usize, Bitmap)>, BlockCacheReader)` 1999).

New state: `GroupState::Inline(Box<InlineState>)` before `Cr01Plan`:
```rust
struct InlineState {
    phase: InlinePhase,
    fast_meta: InlineFastPathMeta,           // crate::reader::eval::InlineFastPathMeta (fields pub(crate))
    stepper: Option<InlineFastPathStepper>,
}
enum InlinePhase { Probe { pack_pos: usize, resolved: usize }, RunStepper }
```

1. `needs_fast_path_meta` exactly as eval.rs 666-677: some `(pos, target)` with `!remaining[pos].all_zeros() &&
   !active[pos].2.contains_key(&cidx) && !is_payload_blk_all_null(&rg_blocks[mb_idx])`. Not required:
   `(block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS) == 0` (the plan's remark, keep it that way).
2. **Probe loop** (mirrors the I/O of `compute_inline_fast_path_meta` lines 1377-1399, pack by pack): run only
   when `needs_fast_path_meta && l0_local.is_none() && !pack_ids.is_empty()`. Plan guard `group.needle.len() >= 3`
   is an allowed deviation (see Q5). For `pack_id` in `pack_ids` order:
   a. `if self.staged_packs.is_missing(pack_id) { all_short_circuit = false; break }`; `if self.ensure_pack_open(pack_id)? { return Need }`
      (the reference treats `Err(MissingPack)` as `all_short_circuit = false; break`, other errors propagate).
   b. `pack = get_open(pack_id)`; `if !postscript_can_short_circuit_needle(pack.postscript(), &needle, ci) { all_short_circuit = false; break }`
      (reference: `pack_short_circuits_all` returns false before any I/O).
   c. Stage `TS03` (Rule B) when `pack.plan_trigram_range()?` is `Some(r)`: `staged.missing_subranges(&[r.clone()])`,
      non-empty -> `pack_spans_wave(pack_id, &[r])` pending and Need; on re-entry
      `pack.install_trigram_section(Some(staged.read_range(r)?.as_ref()))?` (payload/pack.rs 4148). When `None`:
      `pack.install_trigram_section(None)?`. Skip entirely if `pack.toc().cached_trigram_section().is_some()`.
   d. `if !pack_short_circuits_all(&pack, &needle, ci)? { all_short_circuit = false; break }` (search.rs 5521; pure now).
   If the loop finished with every pack opened and short-circuiting: `fast_meta = self.inner.compute_inline_fast_path_meta(&subs, ci, &group, ctx.l0_local)?`
   (pure: packs open, `TS03` cached; its `needed_by_other` check reuses the cached `TS03`). Otherwise `fast_meta = InlineFastPathMeta::default()`.
3. **Inline tasks**: for each `&t in &group.targets` with `fast_meta.col_inline_ok.get(&cidx) == Some(&true)`, for each
   `pos` with `!remaining[pos].all_zeros()`, `!decoded_p1.contains_key(&cidx)` and a non-null block:
   `(pos, cidx, mb_idx, mb_row_count, *blk, remaining[pos].clone())` (batched order eval.rs 686-714).
4. If tasks exist: `InlineFastPathStepper::new(&self.inner, rg_idx, needle.to_vec(), ci, fast_meta.pack_chunk_counts.clone(),
   fast_meta.pack_has_edges.clone(), ctx.read_block.clone(), self.read_threads, tasks, self.is_remote /*coalesce_remote*/,
   false /*exact_cetra_reads*/, self.staged_cetra.retained_tail_start())?`; loop `step(&self.inner, cancel)?`:
   `NeedCetraRanges(ranges)` -> `cetra_spans_wave(&ranges)` (4.4 helper); `None` -> `feed(self.staged_cetra.read_ranges(&ranges)?)`;
   `Done` -> `(hits, _) = stepper.into_result()` (the on-demand reader is discarded, as in eval.rs 717-727); for
   `(pos, bm)`: `hits = bm.and(&remaining[pos])?`, merge into `clause_matched` / `remaining`. Then
   `if remaining.iter().all(Bitmap::all_zeros) { stop the group loop }` (eval.rs 735-737).
5. The batch/missing loop (G4) skips `col_inline_ok` targets except pairs whose block is already decoded
   (eval.rs 792-801: `col_inline_ok` and `decoded_p1.contains_key(&cidx)` -> `batch_pairs`).
Per-MB mode keeps `needs_fast_path_meta` per MB (it is the one-MB case of the same code) and builds
`inline_tasks` with `pos = 0` (eval.rs 1134): the batched code with one MB.

### 5.3 State 2: `PrePlanPackShortCircuit` (reference `rg_pruned_by_external_packs`, mod.rs 731-882, with `allow_open_packs = true`)

Superseded plan wording: the plan's "inspect only `rg_vec[0]` eagerly when `remaining_limit.is_some()`" is not
needed. `CetraScanIter` opens one RG at a time and the machine's `step_next_rg` already does too; State 2 runs
per RG, lazily, from `step_next_rg`.

When: `allow_pre_wave1_pack_open` (scan.rs 920-923, unchanged) `&& !self.resolved_subs.is_empty() &&
!meta.schema_meta.pack_ids.is_empty() && self.inner.has_pack_source() && meta.rg_dir[rg_idx].l0_payload_len == 0`
and `surviving` is non-empty. New state (the RG was already popped, so it carries everything):
```rust
ScanState::PrePlanPackShortCircuit(Box<PreProbe>)
struct PreProbe {
    rg_idx: usize,
    surviving: Vec<usize>,
    clause: usize,        // next clause to analyse
    step: ProbeStep,
}
enum ProbeStep {
    Analyse,
    /// Opening every pack of the file in `pack_ids` order, then the (disjunct, pack) checks of one clause.
    OpenPacks { next: usize },
    Check { disj: usize, pack: usize, probes: Vec<(Vec<u8>, bool)> },
}
```
Refactor: split the tail of `step_next_rg` (scan.rs 933-972: `desc_limit` reverse, limit truncation,
`build_rg_io_plan`, `RgWave1`) into `fn finish_next_rg(&mut self, rg_idx, surviving) -> (ScanState, Option<Emit>)`;
the pure `rg_pruned_by_external_packs(.., false)` call stays where it is and is also made after the probe.

Algorithm (clauses in order, exactly the reference's early returns):
1. `Analyse` clause `ci` (mod.rs 751-783): if `clause.is_empty()` skip. For each target: not `ExternalPayload` ->
   skip the whole clause (`continue 'clause`); look at the surviving MBs' blocks of that column: `ConstNull` or
   `BLOCK_FLAG_ALL_NULL` -> ignore; not (`PayloadRefs` and `BLOCK_FLAG_NO_INLINE_PAYLOADS`) -> skip the clause;
   else the target is an `active disjunct` (`&SubstringQuery`). No active disjunct -> the clause prunes the RG
   with 0 I/O: end the probe (the later pure `rg_pruned_by_external_packs` call returns `true`).
2. If every active disjunct's needle has `len() < 3` -> nothing can short-circuit (the reference opens the packs
   anyway; skipping them is an allowed deviation, Q5): next clause.
3. `OpenPacks`: for `pack_id` in `pack_ids` order from `next`: `if is_missing { end probe, not pruned }` (reference
   `Err(MissingPack) => return Ok(false)`: no further clause is looked at); `if ensure_pack_open(pack_id)? { return Need }`.
4. `Check`: d-major, as mod.rs 801-812: for `sq` in active disjuncts, for `pack` in `pack_ids` order:
   if `!postscript_can_short_circuit_needle(pack.postscript(), &sq.needle, sq.case_insensitive)` -> clause fails;
   else stage `TS03` (5.2 step 2c) then `if !pack_short_circuits_all(&pack, &sq.needle, sq.case_insensitive)?` -> clause fails.
   First failure breaks both loops (same `TS03` reads as the reference, which also breaks at the first `false`).
   All pass -> the RG is pruned: `(ScanState::NextRg, None)` (the machine's pure call would also return true).
   Clause failed -> next clause (packs stay open; `TS03` stays cached in the toc, so later clauses re-read nothing).
5. End (not pruned): call `self.inner.rg_pruned_by_external_packs(rg_idx, &surviving, &*subs, false)?`; if `true` ->
   `NextRg`; else `finish_next_rg`.
Staging detail: the `TS03` wave of pack `p` is `Pending::Wire` from `pack_spans_wave(p, &[range])` (Rule B; an
embedded pack's range is translated into `.cetra` coordinates and lands in the pack's staged reader). No `PB02`
is ever staged (F8). `staged_cetra.clear_staged()` / `staged_packs.clear_staged()` stay at the start of
`step_next_rg` (scan.rs 895-896); the probe only runs after them, within the same RG.

`ScanState::name()` returns `"PrePlanPackShortCircuit"`.

Tests (remote and local, `read_threads = 1`):
1. `scan_machine_pre_wave1_pack_short_circuit_zero_hit_needle_reads_no_rg_data`: L1Compact external, needle absent from the pack and from every inline payload, no narrow filters: reference prunes every RG before Wave 1; assert machine `.cetra` GETs <= reference and equal results (empty).
2. `scan_machine_pre_wave1_short_needle_does_not_open_packs`: 2-byte and empty needle: 0 `NeedPackOpen` (count steps), parity.
3. `scan_machine_pre_wave1_missing_pack_falls_through`: `packs: None` with a 3+ byte needle absent from inline rows: no pruning, the RG proceeds; if chunk rows need the pack -> `MissingPack`, parity with the reference given a resolver that has it.
4. `scan_machine_pre_wave1_multi_clause_stops_at_first_pruning_clause`: two clauses, the first not prunable, the second prunable.
5. `scan_machine_pre_wave1_skipped_when_narrow_filters_present`: with a time range or predicate State 2 is not entered (reference `allow_open_packs = false`); parity.
6. 5a: `scan_machine_inline_fast_path_split_inline_blocks` (a fixture with `SplitInline` payload blocks; the reference's `col_inline_ok` requires the needle to be absent from every pack: `TS03` short-circuits all packs); `scan_machine_inline_fast_path_skips_when_other_clause_needs_column` (the `needed_by_other` rule, eval.rs 1401-1430); `scan_machine_inline_fast_path_not_used_with_l0_local`.

---------------------------------------------------------------------------------------------------

## 6. Open questions (not decided here)

**Q1. `pack_short_circuits_all` pre-check in
`eval_payload_refs_substring_batch` (payload.rs 3646-3671).** The reference calls it per external pack
BEFORE the pack stepper and, when true, validates `chunk_id < pack_chunk_count` and the no-edge multi-chunk
rule over `active_chunk_rows` and skips the stepper. This addendum does NOT mirror that call: the pack
stepper's own `ShortCircuit` stage performs the same `TS03` read and check (search.rs 8869-8888) and returns
zero bitmaps with the same `Corrupt` errors, so reads are equal. Differences: (a) when no row of the pass
references that pack (`!any_pack_row`, multi-pack filtered rows), the reference still reads `TS03` through the
pre-check, the stepper does not (machine reads fewer: allowed); (b) the order of two possible `Corrupt` errors
could differ on adversarial input. Option A (recommended): omit the pre-check, as written. Option B: mirror it
exactly (stage `TS03` via 5.2 step 2c, call `pack_short_circuits_all`, run the validation loop, `continue`),
which needs `postscript_can_short_circuit_needle` widened already in b1a.

**Q2. Local readers with `supports_parallel_local_reads() == true`** (real `SliceReader`/`FileReader` over the
pack, and the pack `ChunkPackReader`s in tests built over `SliceReader`, e.g. `resolver_of`): the reference
may read `PB02` posting buckets in `pack_short_circuits_all` (search.rs 5536-5663),
`search_pack_rows_flat_multi_chunk_rows_with_threads` takes its non-stepper path (search.rs 2528-2540), and
`prepare_cr01_pack_plan` with `read_threads > 1` takes a different code path (search.rs 7396, 7412-7440). The
machine cannot (staged readers report `false`, F8). Results are the same; read counts can be lower on the
reference side. Parity tests with `<=` must use the harness `CountingReader` (default `false`) or remote
readers. Decision needed: accept that on real local files the machine may read more than `CetraScanIter`, or
add an explicit non-parity note to the plan.

**Q3. CR01 eligibility `needle.len() >= 3` (plan item 6, 5b) vs the reference `!needle.is_empty()` (eval.rs 746).**
The reference opens the pack and runs `Cr01PackPlanStepper` for 1- and 2-byte needles too; for those
`extract_needle_trigram_probes` is expected to return no probes and the plan to be `None`, so the plan's guard
only saves a pack open. I could not prove "no probes for any 1-2 byte needle" for case-insensitive Unicode
folding (`extract_ilike_trigram_probes`, search.rs 4800, not read). Option A: mirror the reference
(`!needle.is_empty()`), reads equal. Option B: keep the plan's `>= 3` (<= reads, a corner case could differ in
results only if some 1-2 byte ILIKE needle yields probes; then the 5c fallback gives the same hits).

**Q4. Plan item 6 (5b) says `into_result()` `None` or a missing pack "route those targets cleanly into 5c".**
Confirmed for the target loop (they go to `batch_pairs`/`missing` like any non-CR01 target, eval.rs 842-845).
Note the deferred blocks of those targets then load on demand (G6). No decision needed; recorded so the
implementer does not "fail" on `None`.

**Q5. Deliberate read-saving deviations (allowed by the `<=` rule, but they are deviations):** (a) 5a probe and
State 2 skip the pack open when every active needle is shorter than 3 bytes (the reference opens the packs and
immediately gets `false` from `postscript_can_short_circuit_needle`); (b) State 2 re-orders nothing but never
opens packs for needles < 3 bytes. Confirm they are acceptable or require exact mirroring (open the packs too).

**Q6. Plan item 6 per-MB wording** ("`limit_remaining.is_some()` or `is_point` or pre-narrow
`surviving_mbs.len() < 2`") is the reference dispatch F3. Note the plan says "pre-narrow" survivors; the
reference compares `surviving_mbs.len()` BEFORE the narrow filters (stream.rs 1168), which is what is written
here. The `Point` flag is not a parameter of the engine; Point mode simply never reaches Wave 1 (it goes
through `ActiveRg.sub_eval`).

**Q7. Test fixtures on L1Compact for unlimited unprojected substring scans** cannot exist in b1 (gate 1.8, F5);
the batched external-pack path is covered in b1b only through the "payload column projected" route (which also
exercises `retain`). Unlimited unprojected L1Compact coverage arrives with b2 (CR01) and b3 (5a). Confirm this
sequencing is acceptable.

---------------------------------------------------------------------------------------------------

## 7. Not verified

- Which exact `ancestor_headers` / `is_varlen_child` fixtures exist for the nested `List<Struct<..., ExternalPayload>>`
  tests (reader/tests.rs has shredded-struct payload tests, not read); the implementer must locate or build one.
- Whether a fixture row of 200 KiB really splits at the position needed for the boundary-needle test with the
  default `PackWriteOptions` (the constant `PAYLOAD_REFS_SUBCHUNK_MIN_RAW` is 64 KiB, payload/mod.rs 58; the
  actual split offset was not computed). Assert `ref_pack > 0` and that the reference finds the row.
- `extract_ilike_trigram_probes` behaviour for 1-2 byte needles (Q3).
- `Send` of every new state type was not compile-checked; `PackRowSearchStepper`, `Cr01PackPlanStepper`,
  `Cr01ColEvalStepper` and `InlineFastPathStepper` are documented `'static + Send`; `NeedleMatcher` is not stored
  in any state on purpose. `AncestorChainMap` and `DecodedPhase1` are already carried by `ActiveMiniBlock`.
- The `StagedRangeReader::read_ranges` default impl (io.rs 41-47) reads each span with `read_range`, which is
  exact against staged data; assumed fine for coalesced multi-hundred-KiB spans.
- Exact line numbers inside `search.rs` for `PackRowSearchStepper::new` (8730 region), `into_bitmaps` (8924
  region) were read, not grepped individually; use the type names.

---------------------------------------------------------------------------------------------------

## 8. Decisions on the open questions (main session, binding)

- **Q1 → Option B (mirror exactly).** Stage `TS03` and call `pack_short_circuits_all` per external pack before the stepper, with the same validation loop and `continue`, as `eval_payload_refs_substring_batch` does. Widen `postscript_can_short_circuit_needle` (search.rs 5447) in b1a. Reason: same reads and the same error order as the reference.
- **Q2 → accept, with a plan note.** The machine's staged readers never take the `supports_parallel_local_reads()` paths. GET-count assertions (`<=`) compare against a reference reader whose `supports_parallel_local_reads()` is `false` (the harness `CountingReader`, or remote readers). On real local files that support parallel reads the machine may read more than `CetraScanIter`; results stay identical. This also applies to Phase 2c-1.3's local cases.
- **Q3 → keep the plan's `needle.len() >= 3`.** Non-eligible short needles go to 5c, which gives the same hits; the machine reads fewer or equal.
- **Q4** — as written.
- **Q5 → accepted** (read-saving, results identical).
- **Q6** — as written (survivor count before the narrow filters, stream.rs 1168).
- **Q7 → accepted.**
- **§0 State 2 note:** the addendum's resumable `PrePlanPackShortCircuit` that mirrors `rg_pruned_by_external_packs`'s order replaces plan item 3's "inspect only `rg_vec[0]` eagerly".

## 9. top_k with substrings (main session, binding; after b911b4c)

The reference `plan_top_k_candidate_rgs` (reader/top_k.rs 1648–1760) calls, per RG in order, `rg_blooms_may_match` → `prune_rg_mini_blocks` → `rg_pruned_by_external_packs(rg_idx, &surviving_mbs, subs, allow_pre_wave1_pack_open)` (top_k.rs 1664, 1695), and that call may open packs and stage `TS03`. On the staged inner reader `allow_open_packs` is forced `false` (only cached packs are consulted). So the machine's top_k planning must first run the State 2 probe (`PreProbe`, `step_pre_probe`, added in b3) over the RGs in `rg_order`, in order, with the same per-RG gating the reference applies before the call (bloom, then `prune_rg_mini_blocks` surviving MBs, skip RGs with no survivors) and the same `allow_pre_wave1_pack_open` condition (top_k.rs 1664). Once packs are open and `TS03` installed, call `plan_top_k_candidate_rgs` as today: its `rg_pruned_by_external_packs` then sees the opened packs and returns the reference's result with 0 I/O. Make the probe resumable inside the top_k plan state (a `TopKPlan` state holding the probe position), reusing `PreProbe` rather than copying it.

Then in State 8 Phase 1 with substrings: pass `&self.resolved_subs` and `&self.dict_sub_bitmaps` (not `&[]`) to `plan_top_k_candidate_rgs` and `build_rg_io_plan`; `plan_shared_top_k_p1_wave(.., has_payload_sub)`; add the L0 range to each candidate's Phase-1 wave when `p1_l0_needed` (as top_k.rs does); `refresh_dict_sub_bitmaps` after each Phase-1 fetch; run the State 5 followup (batched when ≥ 2 survivors, else per-MB — same dispatch as the reference's `eval_phase1_mbs` in top_k.rs) with `limit_remaining = None`, `proj_payload_cols = &[]` (no retained chunks), resumable from a slot in `TopKRun`.
