//! Native spillable `SortedTraceMerger` and `TracesSource` (`mode=lookup`, `mode=list`,
//! `mode=range`, and generalized `TwoPhase` rank→fetch for non-time sorts).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cetra_column::{
    Batch, Bitmap, CancelToken, Column, ColumnError, DataType, FixedBytes, FlatColumn, FlatData,
    MapData, Reservation, ScalarValue, Schema, Selection, Utf8Data,
};
use cetra_core::enums::SpanStatus;
use cetra_core::ids::ProjectId;
use cetra_core::names::{environment, metadata_key};
use cetra_core::schema::{spans, traces};
use cetra_format::format::{BLOCK_FLAG_ALL_NULL, BLOCK_FLAG_CONST_EMPTY_COLLECTION};
use cetra_format::{Encoding, ZonePred, ZoneValue, zone_map_may_match};
use cetra_query::exec::sort_window::ExternalSort;
use cetra_query::exec::streaming::TopKSink;
use cetra_query::exec::{
    ControlFlow, ExecContext, IdLookupHint, MapProjection, PartitionStream, PushSink, ScanSource,
    ScanSpec, SortKey, TimeRangeHint, collect_expr_map_projections, run_pipeline,
};
use cetra_query::{BinaryOp, EvalContext, Expr, QueryError, eval_filter};
use chrono::NaiveDate;

use crate::catalog::{FileMeta, FileTable};
use crate::deletion::{PendingDeletion, ProjectMemSnapshot, applicable};
use crate::memtable::{MemBatch, MemSnapshot};
use crate::objects::StorageIo;
use crate::partials::MergeColumns;
use crate::verify::Suspects;

use super::cetra_source::{CetraSource, load_cached_statam_meta, map_statam_err};
use super::metadata_cache::MetadataCache;

use super::{
    BufferedBatchStream, DAY_NS, HashPartitionedSortSink, TimeBounds, apply_tombstones_and_filters,
    cap_partitions, claim_shared_limit, day_of_ns, extract_time_bounds, handoff_res, read_bool_at,
    read_fixed16_at, read_str_at, reconcile_res, rollback_res, transfer_or_grow,
};

const MERGE_CHUNK_ROWS: usize = 1024;
const USD_UNITS: f64 = 1e18;

const MIN15: i64 = 15 * 60 * 1_000_000_000;
const HOUR1: i64 = 60 * 60 * 1_000_000_000;
const HOUR6: i64 = 6 * HOUR1;
const HOUR24: i64 = 24 * HOUR1;
const MAX_ZERO_EXCLUDED_CHECK_FILES: usize = 256;
const NEWEST_FIRST_MIN_SOURCES: usize = 2;
const NEWEST_FIRST_MIN_BATCH_K: usize = 256;
const MAX_NEWEST_FIRST_CANDIDATES: usize = 2_048;
const MAX_NEWEST_FIRST_FILES: usize = 16;
const MAX_NEWEST_FIRST_FRONTIER_ROWS: usize = 250_000;

/// Execution mode override for [`TracesSource`].
#[derive(Debug, Clone)]
pub(crate) enum TraceListMode {
    /// Widening-window 5-slice fast path (`15m / 1h / 6h / 24h / whole-range`)
    /// returning at most `fetch` traces ordered by `(start_time DESC, trace_id DESC)`
    /// when `descending` is `true`, or `(start_time ASC, trace_id ASC)` when `false`.
    Widening {
        /// Maximum traces to return.
        fetch: usize,
        /// `true` for `(start_time DESC, trace_id DESC)`, `false` for `(start_time ASC, trace_id ASC)`.
        descending: bool,
    },
    /// Two-phase rank→fetch for non-time sorts (`cost_total`, `duration_ns`, `total_tokens`, etc.).
    TwoPhase {
        /// Sort keys bound against `TracesSource::schema()`.
        sort_keys: Vec<SortKey>,
        /// Maximum traces to emit after `offset`.
        limit: usize,
        /// Number of leading ranked traces to skip before Phase 2 fetch.
        offset: usize,
    },
}

/// Native [`ScanSource`] for the `traces` view over `traces` Statam files and
/// pre-filtered `spans` memtable partials.
#[derive(Clone)]
pub(crate) struct TracesSource {
    io: StorageIo,
    project: ProjectId,
    schema: Arc<Schema>,
    files: Vec<Arc<FileMeta>>,
    spans_mem: ProjectMemSnapshot,
    lookback: i64,
    deletions: Arc<[Arc<PendingDeletion>]>,
    metadata_cache: Arc<MetadataCache>,
    suspects: Suspects,
    runtime: tokio::runtime::Handle,
    list_mode: Option<TraceListMode>,
    visible_from: Option<i64>,
}

impl std::fmt::Debug for TracesSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mode = match &self.list_mode {
            Some(TraceListMode::Widening { .. }) => "widening",
            Some(TraceListMode::TwoPhase { .. }) => "two_phase",
            None => "range",
        };
        let mem_batches: usize = self
            .spans_mem
            .as_snapshot()
            .partitions
            .iter()
            .filter(|(key, _)| key.project == self.project)
            .map(|(_, batches)| batches.len())
            .sum();
        f.debug_struct("TracesSource")
            .field("mode", &mode)
            .field("files", &self.files.len())
            .field("mem_batches", &mem_batches)
            .field("deletions", &self.deletions.len())
            .field("lookback", &self.lookback)
            .field("visible_from", &self.visible_from)
            .field("schema_len", &self.schema.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
struct RangeScanArgs<'a> {
    bounds: TimeBounds,
    around_ns: Option<i64>,
    trace_ids: Option<&'a BTreeSet<[u8; 16]>>,
    merge_columns: &'a MergeColumns,
    map_projections: &'a BTreeMap<String, MapProjection>,
    post_filters_full: &'a [Expr],
    final_projection: Option<&'a [usize]>,
    limit: Option<usize>,
}

enum CandidateSource {
    Mem(MemBatch),
    File(Arc<FileMeta>),
}

impl CandidateSource {
    fn max_time(&self) -> i64 {
        match self {
            Self::Mem(b) => b.max_time,
            Self::File(f) => f.max_time,
        }
    }

    fn min_time(&self) -> i64 {
        match self {
            Self::Mem(b) => b.min_time,
            Self::File(f) => f.min_time,
        }
    }
}

struct DiscoveryPlan<'a> {
    window: TimeBounds,
    descending: bool,
    disc_indices: &'a [usize],
    disc_filters_full: &'a [Expr],
}

struct OrderedSliceState {
    verified_ids: HashSet<[u8; 16]>,
    frontier: Vec<(i64, [u8; 16])>,
    winners: Vec<WinnerEntry>,
    winner_batches: Vec<Batch>,
    winner_res: Reservation,
    nf_res: Reservation,
}

type WinnerEntry = (i64, [u8; 16]);

struct OrderedSliceResult {
    winners: Vec<WinnerEntry>,
    batches: Vec<Batch>,
    batches_res: Reservation,
}

impl OrderedSliceState {
    fn tracked_bytes(&self) -> usize {
        self.verified_ids
            .len()
            .saturating_mul(size_of::<[u8; 16]>() + 8)
            .saturating_add(size_of_val(self.frontier.as_slice()))
            .saturating_add(size_of_val(self.winners.as_slice()))
    }

    fn free_all(&mut self) {
        self.nf_res.free();
        self.winner_res.free();
    }

    /// Reconciles `nf_res`. Returns `Ok(true)` if within budget and frontier cap,
    /// `Ok(false)` if `MAX_NEWEST_FIRST_FRONTIER_ROWS` or `QueryError::TooLarge` is hit
    /// (signaling clean fallback to the spillable `open_range_streams` path).
    fn try_reconcile(&mut self) -> Result<bool, QueryError> {
        if self.frontier.len() > MAX_NEWEST_FIRST_FRONTIER_ROWS {
            return Ok(false);
        }
        let bytes = self.tracked_bytes();
        match reconcile_res(Some(&mut self.nf_res), 0, bytes) {
            Ok(()) => Ok(true),
            Err(QueryError::TooLarge) => Ok(false),
            Err(err) => Err(err),
        }
    }
}

struct OrderedSliceArgs<'a> {
    window: TimeBounds,
    descending: bool,
    slice_files: Vec<Arc<FileMeta>>,
    slice_mems: Vec<MemBatch>,
    effective_fetch: usize,
    merge_cols: &'a MergeColumns,
    merged_schema: &'a Arc<Schema>,
    start_idx: usize,
    trace_idx: usize,
    map_projections: &'a BTreeMap<String, MapProjection>,
    filters: &'a [Expr],
    sort_keys: &'a [SortKey],
}

#[inline]
fn source_best_time(src: &CandidateSource, descending: bool) -> i64 {
    if descending {
        src.max_time()
    } else {
        src.min_time()
    }
}

#[inline]
fn worst_time_sentinel(descending: bool) -> i64 {
    if descending { i64::MIN } else { i64::MAX }
}

#[inline]
fn is_better_time(lhs: i64, rhs: i64, descending: bool) -> bool {
    if descending { lhs > rhs } else { lhs < rhs }
}

#[inline]
fn is_worse_time(lhs: i64, rhs: i64, descending: bool) -> bool {
    if descending { lhs < rhs } else { lhs > rhs }
}

fn push_discovery_candidate(
    start: i64,
    id: [u8; 16],
    plan: &DiscoveryPlan<'_>,
    winner_cutoff: Option<i64>,
    state: &mut OrderedSliceState,
) {
    if plan.window.min.is_some_and(|lo| start < lo) || plan.window.max.is_some_and(|hi| start > hi)
    {
        return;
    }
    if winner_cutoff.is_some_and(|cutoff| is_worse_time(start, cutoff, plan.descending)) {
        return;
    }
    if !state.verified_ids.contains(&id) {
        state.frontier.push((start, id));
    }
}

fn scan_mem_candidate_discovery(
    mem_batch: &MemBatch,
    plan: &DiscoveryPlan<'_>,
    winner_cutoff: Option<i64>,
    state: &mut OrderedSliceState,
    cancel: &CancelToken,
) -> Result<bool, QueryError> {
    if cancel.is_cancelled() {
        return Err(QueryError::Cancelled);
    }
    if mem_batch.batch.num_rows() == 0 {
        return Ok(true);
    }

    if let Some(partials) = mem_batch.cached_trace_partials() {
        let start_col = partials
            .column_by_name(traces::START_TIME)
            .ok_or_else(|| QueryError::internal("discovery start_time column missing"))?;
        let id_col = partials
            .column_by_name(traces::TRACE_ID)
            .ok_or_else(|| QueryError::internal("discovery trace_id column missing"))?;
        for_each_active_row(&partials, |row| {
            let start = read_ts_at(start_col, row)
                .ok_or_else(|| QueryError::internal("discovery start_time null"))?;
            let id = read_fixed16_at(id_col, row)
                .ok_or_else(|| QueryError::internal("discovery trace_id null"))?;
            push_discovery_candidate(start, id, plan, winner_cutoff, state);
            Ok(())
        })?;
        return state.try_reconcile();
    }

    let start_col = mem_batch
        .batch
        .column_by_name(spans::START_TIME)
        .ok_or_else(|| QueryError::internal("discovery start_time column missing"))?;
    let id_col = mem_batch
        .batch
        .column_by_name(spans::TRACE_ID)
        .ok_or_else(|| QueryError::internal("discovery trace_id column missing"))?;
    let mut min_start_by_trace: foldhash::HashMap<[u8; 16], i64> = foldhash::HashMap::default();
    for_each_active_row(&mem_batch.batch, |row| {
        let start = read_ts_at(start_col, row)
            .ok_or_else(|| QueryError::internal("discovery start_time null"))?;
        let id = read_fixed16_at(id_col, row)
            .ok_or_else(|| QueryError::internal("discovery trace_id null"))?;
        min_start_by_trace
            .entry(id)
            .and_modify(|cur| *cur = (*cur).min(start))
            .or_insert(start);
        Ok(())
    })?;
    for (id, start) in min_start_by_trace {
        push_discovery_candidate(start, id, plan, winner_cutoff, state);
    }
    state.try_reconcile()
}

impl TracesSource {
    /// Creates a [`TracesSource`] over `files` and pre-filtered `spans_mem` for `project`.
    ///
    /// `spans_mem` is enforced at compile time via [`ProjectMemSnapshot`] to have been projected
    /// by `deletion::project_snapshot(Table::Spans, ...)` (`QE-M16`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        io: StorageIo,
        project: ProjectId,
        files: Vec<Arc<FileMeta>>,
        spans_mem: ProjectMemSnapshot,
        lookback: i64,
        deletions: Arc<[Arc<PendingDeletion>]>,
        metadata_cache: Arc<MetadataCache>,
        suspects: Suspects,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self, QueryError> {
        let schema = FileTable::Traces.column_schema();
        Ok(Self {
            io,
            project,
            schema,
            files,
            spans_mem,
            lookback,
            deletions,
            metadata_cache,
            suspects,
            runtime,
            list_mode: None,
            visible_from: None,
        })
    }

    /// Configures a widening-window or two-phase rank→fetch list mode on this source.
    pub(crate) fn with_list_mode(mut self, mode: TraceListMode) -> Self {
        self.list_mode = Some(mode);
        self
    }

    /// Sets an inclusive `start_time >= visible_from` visibility floor enforced on every scan.
    pub(crate) fn with_visible_from(mut self, visible_from: Option<i64>) -> Self {
        self.visible_from = visible_from;
        self
    }

    /// Returns `true` iff this source has zero pending deletions attached.
    pub(crate) fn has_no_deletions(&self) -> bool {
        self.deletions.is_empty()
    }

    /// Sound whole-project existence check (unbounded in time, ignoring `visible_from`):
    /// returns `Ok(false)` ONLY when it is mathematically proven that ZERO `traces` files
    /// and ZERO `spans_mem` memtable batches in this project can contain:
    /// - any `environment IN environment::RESERVED` (when `exclude_eval`), OR
    /// - any `metadata['cetra.experiment_id']` entry (when `exclude_experiments`).
    ///
    /// Returning `Ok(true)` is always safe (caller runs the normal `LeftSemi` join).
    pub(crate) fn may_contain_excluded_traces(
        &self,
        exclude_eval: bool,
        exclude_experiments: bool,
        cancel: &CancelToken,
    ) -> Result<bool, QueryError> {
        if !exclude_eval && !exclude_experiments {
            return Ok(false);
        }

        for (key, batches) in &self.spans_mem.as_snapshot().partitions {
            if key.project != self.project {
                continue;
            }
            for batch in batches {
                if batch.batch.num_rows() == 0 {
                    continue;
                }
                if exclude_eval
                    && let Some(env_idx) = batch.batch.schema().index_of(spans::ENVIRONMENT)
                {
                    let Some(col) = batch.batch.column(env_idx) else {
                        return Ok(true);
                    };
                    for r in 0..batch.batch.raw_len() {
                        if let Some(env) = read_str_at(col, r)
                            && environment::RESERVED.contains(&env)
                        {
                            return Ok(true);
                        }
                    }
                }
                if exclude_experiments
                    && let Some(meta_idx) = batch.batch.schema().index_of(spans::METADATA)
                {
                    let Some(col) = batch.batch.column(meta_idx) else {
                        return Ok(true);
                    };
                    match col {
                        Column::Flat(f) => match f.data() {
                            FlatData::MapUtf8(map) => {
                                let keys = map.keys();
                                for i in 0..keys.len() {
                                    if keys.get(i) == Some(metadata_key::EXPERIMENT_ID) {
                                        return Ok(true);
                                    }
                                }
                            }
                            _ => return Ok(true),
                        },
                        Column::Const {
                            value: ScalarValue::Null(_),
                            ..
                        } => {}
                        Column::Const {
                            value: ScalarValue::MapUtf8(entries),
                            ..
                        } => {
                            if entries
                                .iter()
                                .any(|(k, _)| k == metadata_key::EXPERIMENT_ID)
                            {
                                return Ok(true);
                            }
                        }
                        _ => return Ok(true),
                    }
                }
            }
        }

        let active_count = self.files.iter().filter(|f| f.rows > 0).count();
        if active_count > MAX_ZERO_EXCLUDED_CHECK_FILES {
            return Ok(true);
        }

        let env_pred = ZonePred::In(
            environment::RESERVED
                .iter()
                .map(|s| ZoneValue::Bytes(s.as_bytes().to_vec()))
                .collect(),
        );

        for file in &self.files {
            if file.rows == 0 {
                continue;
            }
            if cancel.is_cancelled() {
                return Err(QueryError::Cancelled);
            }
            let (meta, _, _) = load_cached_statam_meta(
                &self.io,
                file,
                &self.metadata_cache,
                &self.suspects,
                &self.runtime,
                cancel,
            )?;

            if exclude_eval
                && let Some(env_idx) = meta.schema_meta.schema.index_of(traces::ENVIRONMENT)
            {
                if meta.schema_meta.schema.fields()[env_idx].data_type
                    != cetra_format::PhysicalType::Utf8
                {
                    return Ok(true);
                }
                let Some(cd) = meta.col_dir.get(env_idx) else {
                    return Ok(true);
                };
                if u64::from(cd.null_count_total) < meta.postscript.row_count {
                    let dict = meta
                        .hot_dict(env_idx)
                        .map_err(|e| map_statam_err(&self.suspects, file.id, e))?;
                    let start = cd.first_block_idx as usize;
                    let end = start.saturating_add(cd.num_blocks as usize);
                    let Some(blocks) = meta.block_dir.get(start..end) else {
                        return Ok(true);
                    };
                    for blk in blocks {
                        if zone_map_may_match(
                            blk,
                            &cetra_format::PhysicalType::Utf8,
                            cd.col_flags,
                            &env_pred,
                            dict.as_ref(),
                        ) {
                            return Ok(true);
                        }
                    }
                }
            }

            if exclude_experiments
                && let Some(meta_idx) = meta.schema_meta.schema.index_of(traces::METADATA)
            {
                if !meta.schema_meta.schema.fields()[meta_idx]
                    .data_type
                    .is_map_utf8()
                {
                    return Ok(true);
                }
                if let Some(sm) = meta
                    .schema_meta
                    .shredded_maps
                    .iter()
                    .find(|s| usize::from(s.logical_col_idx) == meta_idx)
                    && sm.keys.iter().any(|k| k.key == metadata_key::EXPERIMENT_ID)
                {
                    return Ok(true);
                }
                let Some(cd) = meta.col_dir.get(meta_idx) else {
                    return Ok(true);
                };
                let start = cd.first_block_idx as usize;
                let end = start.saturating_add(cd.num_blocks as usize);
                let Some(blocks) = meta.block_dir.get(start..end) else {
                    return Ok(true);
                };
                for blk in blocks {
                    let clean_block = blk.row_count == 0
                        || blk.null_count == blk.row_count
                        || (blk.block_flags & BLOCK_FLAG_ALL_NULL) != 0
                        || (blk.encoding == Encoding::Const
                            && (blk.block_flags & BLOCK_FLAG_CONST_EMPTY_COLLECTION) != 0);
                    if !clean_block {
                        return Ok(true);
                    }
                }
            }
        }

        Ok(false)
    }

    fn effective_bounds(&self, spec: &ScanSpec) -> TimeBounds {
        let hint = TimeBounds {
            min: spec.time_range.min_ns,
            max: spec.time_range.max_ns,
        };
        let from_filters = extract_time_bounds(&spec.filters, traces::START_TIME);
        hint.intersect_with(&from_filters)
    }

    fn effective_trace_ids(&self, spec: &ScanSpec) -> Option<BTreeSet<[u8; 16]>> {
        let mut found: Option<BTreeSet<[u8; 16]>> = None;
        for hint in &spec.id_lookups {
            if let IdLookupHint::Fixed16 { column, values } = hint
                && column == traces::TRACE_ID
            {
                let set: BTreeSet<[u8; 16]> = values.iter().copied().collect();
                found = Some(match found {
                    None => set,
                    Some(prev) => prev.intersection(&set).copied().collect(),
                });
            }
        }
        if let Some(filter_ids) = lookup_trace_ids_in_filters(&spec.filters) {
            found = Some(match found {
                None => filter_ids,
                Some(prev) => prev.intersection(&filter_ids).copied().collect(),
            });
        }
        found
    }

    fn data_bounds(&self, bounds: TimeBounds) -> Option<(i64, i64)> {
        let active_files: Vec<&Arc<FileMeta>> = self.files.iter().filter(|f| f.rows > 0).collect();
        let mut mem_batches: Vec<&MemBatch> = Vec::new();
        for (key, batches) in &self.spans_mem.as_snapshot().partitions {
            if key.project == self.project {
                for b in batches {
                    if b.batch.num_rows() > 0 {
                        mem_batches.push(b);
                    }
                }
            }
        }
        if active_files.is_empty() && mem_batches.is_empty() {
            return None;
        }
        let min = active_files
            .iter()
            .map(|f| f.min_time)
            .chain(mem_batches.iter().map(|b| b.min_time))
            .min()?;
        let max = active_files
            .iter()
            .map(|f| f.max_time)
            .chain(mem_batches.iter().map(|b| b.max_time))
            .max()?;
        Some((bounds.min.unwrap_or(min), bounds.max.unwrap_or(max)))
    }

    fn compute_map_projections(
        &self,
        spec: &ScanSpec,
        projected_indices: Option<&[usize]>,
        extra_exprs: &[Expr],
        output_included: bool,
    ) -> BTreeMap<String, MapProjection> {
        let mut out: BTreeMap<String, MapProjection> = BTreeMap::new();
        let merge_into =
            |out: &mut BTreeMap<String, MapProjection>, name: &str, proj: MapProjection| {
                if let Some(existing) = out.get_mut(name) {
                    existing.merge(proj);
                } else {
                    out.insert(name.to_owned(), proj);
                }
            };
        if output_included {
            match projected_indices {
                None => {
                    for f in self.schema.fields() {
                        if f.data_type == DataType::MapUtf8 {
                            let proj = spec
                                .map_projections
                                .get(&f.name)
                                .cloned()
                                .unwrap_or(MapProjection::Full);
                            merge_into(&mut out, &f.name, proj);
                        }
                    }
                }
                Some(indices) => {
                    for &idx in indices {
                        if let Some(f) = self.schema.fields().get(idx)
                            && f.data_type == DataType::MapUtf8
                        {
                            let proj = spec
                                .map_projections
                                .get(&f.name)
                                .cloned()
                                .unwrap_or(MapProjection::Full);
                            merge_into(&mut out, &f.name, proj);
                        }
                    }
                }
            }
        }
        for f in &spec.filters {
            collect_expr_map_projections(f, &self.schema, &mut out);
        }
        for e in extra_exprs {
            collect_expr_map_projections(e, &self.schema, &mut out);
        }
        out
    }

    fn open_range_streams(
        &self,
        args: RangeScanArgs<'_>,
        ctx: &ExecContext,
    ) -> Result<Vec<Box<dyn PartitionStream>>, QueryError> {
        let RangeScanArgs {
            bounds,
            around_ns,
            trace_ids,
            merge_columns,
            map_projections,
            post_filters_full,
            final_projection,
            limit,
        } = args;
        if bounds.contradicts() || limit == Some(0) {
            return Ok(Vec::new());
        }
        if let Some(ids) = &trace_ids
            && ids.is_empty()
        {
            return Ok(Vec::new());
        }

        let padded = padded_bounds(bounds, self.lookback);
        let input_names = merge_columns.input();
        let output_names = merge_columns.output();
        let input_indices = indices_of_names(&self.schema, &input_names)?;
        let output_indices = indices_of_names(&self.schema, &output_names)?;
        let input_schema = Arc::new(self.schema.project(&input_indices)?);

        // Push ONLY padded `start_time` bounds and `trace_id` lookups to partial scans.
        let mut full_to_input: Vec<Option<usize>> = vec![None; self.schema.len()];
        for (pos, &full_idx) in input_indices.iter().enumerate() {
            full_to_input[full_idx] = Some(pos);
        }
        let partial_filters_full = build_partial_filters(&self.schema, padded, trace_ids)?;
        let partial_filters_input: Vec<Expr> = partial_filters_full
            .iter()
            .map(|f| f.remap_columns(&full_to_input))
            .collect::<Result<Vec<_>, _>>()?;

        let lookup_without_bounds =
            trace_ids.is_some() && bounds.min.is_none() && bounds.max.is_none();
        let effective_around = if lookup_without_bounds {
            around_ns
        } else {
            None
        };

        let mut id_lookups = Vec::new();
        if let Some(ids) = &trace_ids {
            id_lookups.push(IdLookupHint::Fixed16 {
                column: traces::TRACE_ID.to_owned(),
                values: ids.iter().copied().collect(),
            });
        }

        let file_spec = ScanSpec {
            projection: Some(input_indices.clone()),
            map_projections: map_projections.clone(),
            time_range: TimeRangeHint {
                min_ns: padded.min,
                max_ns: padded.max,
                around_ns: effective_around,
            },
            id_lookups: id_lookups.clone(),
            filters: partial_filters_full,
            substrings: Vec::new(),
            sort_hints: Vec::new(),
            limit: None,
        };

        // Prune `traces` files and group gated files by their exact pending `Vec<u64>` seqs.
        let surviving_files = prune_trace_files(&self.files, padded, effective_around);
        let mut clean_files: Vec<Arc<FileMeta>> = Vec::new();
        type GatedGroup = (Vec<Arc<PendingDeletion>>, Vec<Arc<FileMeta>>);
        let mut gated: BTreeMap<Vec<u64>, GatedGroup> = BTreeMap::new();
        for file in surviving_files {
            let pending = applicable(&self.deletions, Some(file.deletions_applied_seq), i64::MIN);
            if pending.is_empty() {
                clean_files.push(file);
            } else {
                let key: Vec<u64> = pending.iter().map(|d| d.seq).collect();
                gated
                    .entry(key)
                    .or_insert_with(|| (pending, Vec::new()))
                    .1
                    .push(file);
            }
        }

        let mut partial_streams: Vec<Box<dyn PartitionStream>> = Vec::new();
        if !clean_files.is_empty() {
            let statam_src = Arc::new(CetraSource::new(
                self.io.clone(),
                FileTable::Traces,
                Arc::clone(&self.schema),
                clean_files,
                Arc::from([]),
                Arc::clone(&self.metadata_cache),
                self.suspects.clone(),
                self.runtime.clone(),
            ));
            partial_streams.extend(statam_src.open_partitions(&file_spec, ctx)?);
        }
        for (pending, group_files) in gated.into_values() {
            let statam_src = Arc::new(CetraSource::new(
                self.io.clone(),
                FileTable::Traces,
                Arc::clone(&self.schema),
                group_files,
                Arc::from(pending),
                Arc::clone(&self.metadata_cache),
                self.suspects.clone(),
                self.runtime.clone(),
            ));
            partial_streams.extend(statam_src.open_partitions(&file_spec, ctx)?);
        }

        // Lazily stream memtable spans into cached partials (projected to `input_indices`).
        let mem_batches = select_mem_batches(self.spans_mem.as_snapshot(), self.project, padded);
        if !mem_batches.is_empty() {
            let trace_id_set: Option<Arc<foldhash::HashSet<[u8; 16]>>> =
                trace_ids.map(|ids| Arc::new(ids.iter().copied().collect()));
            let slots = ctx.target_partitions.max(1).min(mem_batches.len());
            let mut grouped: Vec<VecDeque<MemBatch>> =
                (0..slots).map(|_| VecDeque::new()).collect();
            for (idx, mem_batch) in mem_batches.into_iter().enumerate() {
                grouped[idx % slots].push_back(mem_batch);
            }
            for batches in grouped {
                if batches.is_empty() {
                    continue;
                }
                partial_streams.push(Box::new(MemPartialsStream {
                    batches,
                    input_indices: input_indices.clone(),
                    filters: partial_filters_input.clone(),
                    trace_ids: trace_id_set.clone(),
                    eval: ctx.eval.clone(),
                }));
            }
        }

        if partial_streams.is_empty() {
            return Ok(Vec::new());
        }

        let target_partitions = ctx.target_partitions.max(1);
        let capped = cap_partitions(partial_streams, target_partitions);
        let trace_id_input_idx = input_schema
            .index_of(traces::TRACE_ID)
            .ok_or_else(|| QueryError::internal("trace_id missing from merge input schema"))?;
        let sort_keys = vec![SortKey {
            expr: Expr::Column {
                index: trace_id_input_idx,
                name: traces::TRACE_ID.to_owned(),
                data_type: DataType::FixedBytes16,
            },
            descending: false,
            nulls_first: false,
        }];

        let sorted_streams: Vec<Box<dyn PartitionStream>> = if target_partitions == 1 {
            let sort_schema = Arc::clone(&input_schema);
            let sort_keys_for_sink = sort_keys.clone();
            let ctx_for_sink = ctx.clone();
            let sinks = run_pipeline(
                ctx,
                capped,
                |_| Ok(Vec::new()),
                move |_| {
                    Ok(ExternalSort::new(
                        Arc::clone(&sort_schema),
                        sort_keys_for_sink.clone(),
                        None,
                        ctx_for_sink.clone(),
                    ))
                },
            )?;
            vec![ExternalSort::merge_sinks(
                sinks,
                input_schema,
                sort_keys,
                None,
                ctx,
            )?]
        } else {
            let part_schema = Arc::clone(&input_schema);
            let ctx_for_sink = ctx.clone();
            let sinks = run_pipeline(
                ctx,
                capped,
                |_| Ok(Vec::new()),
                move |_| {
                    Ok(HashPartitionedSortSink::new(
                        Arc::clone(&part_schema),
                        trace_id_input_idx,
                        target_partitions,
                        ctx_for_sink.clone(),
                    ))
                },
            )?;
            HashPartitionedSortSink::into_partition_streams(sinks, &input_schema, &sort_keys, ctx)?
        };

        // Prepare post-merge filter remapping and final projection indices.
        let mut full_to_merged: Vec<Option<usize>> = vec![None; self.schema.len()];
        for (merged_pos, &full_idx) in output_indices.iter().enumerate() {
            full_to_merged[full_idx] = Some(merged_pos);
        }
        let post_filters: Vec<Expr> = post_filters_full
            .iter()
            .map(|f| f.remap_columns(&full_to_merged))
            .collect::<Result<Vec<_>, _>>()?;

        let merged_to_output: Option<Vec<usize>> = match final_projection {
            Some(indices) => {
                let mut out = Vec::with_capacity(indices.len());
                for &full_idx in indices {
                    let pos = full_to_merged[full_idx].ok_or_else(|| {
                        QueryError::internal("projected column missing from merged schema")
                    })?;
                    out.push(pos);
                }
                Some(out)
            }
            None => {
                // `output_indices` is already `0..self.schema.len()` in schema order.
                None
            }
        };

        let active_p = sorted_streams.len().max(1);
        let budget_bytes = (ctx.pool.spill_share() / (4 * active_p)).max(4096);
        let max_traces_per_chunk = (ctx.pool.cap() / (4096 * active_p)).clamp(8, MERGE_CHUNK_ROWS);
        let shared_limit = limit.map(|l| Arc::new(AtomicUsize::new(l)));

        let streams = sorted_streams
            .into_iter()
            .map(|input| {
                let merger = SortedTraceMerger::new(merge_columns, &self.schema)?
                    .with_bounds(bounds)
                    .with_initial_cap(max_traces_per_chunk);
                Ok(Box::new(NativeTraceMergeStream {
                    input,
                    input_res: ctx.pool.register("trace_merge_in", false),
                    merger,
                    merger_res: ctx.pool.register("trace_merger", false),
                    scratch_res: ctx.pool.register("trace_merge_scratch", false),
                    post_filters: post_filters.clone(),
                    projection: merged_to_output.clone(),
                    remaining: shared_limit.clone(),
                    eval: ctx.eval.clone(),
                    active_input: None,
                    budget_bytes,
                    max_traces_per_chunk,
                    done: false,
                }) as Box<dyn PartitionStream>)
            })
            .collect::<Result<Vec<_>, QueryError>>()?;
        Ok(streams)
    }

    fn open_widening_list(
        &self,
        spec: &ScanSpec,
        fetch: usize,
        descending: bool,
        bounds: TimeBounds,
        trace_ids: Option<&BTreeSet<[u8; 16]>>,
        ctx: &ExecContext,
    ) -> Result<Vec<Box<dyn PartitionStream>>, QueryError> {
        let effective_fetch = spec.limit.map_or(fetch, |l| l.min(fetch));
        if effective_fetch == 0 || bounds.contradicts() {
            return Ok(Vec::new());
        }
        if let Some(ids) = &trace_ids
            && ids.is_empty()
        {
            return Ok(Vec::new());
        }

        let Some((a, b)) = self.data_bounds(bounds) else {
            return Ok(Vec::new());
        };
        if a > b {
            return Ok(Vec::new());
        }
        let windows = widening_slices_ordered(a, b, descending);

        let filter_names = filter_col_names(&self.schema, &spec.filters);
        let phase1_cols = MergeColumns::new(&str_refs(&filter_names));
        let phase1_indices = indices_of_names(&self.schema, &phase1_cols.output())?;
        let phase1_schema = Arc::new(self.schema.project(&phase1_indices)?);
        let p1_start_idx = phase1_schema
            .index_of(traces::START_TIME)
            .ok_or_else(|| QueryError::internal("phase 1 start_time missing"))?;
        let p1_trace_idx = phase1_schema
            .index_of(traces::TRACE_ID)
            .ok_or_else(|| QueryError::internal("phase 1 trace_id missing"))?;

        let list_sort_keys = vec![
            SortKey {
                expr: Expr::Column {
                    index: p1_start_idx,
                    name: traces::START_TIME.to_owned(),
                    data_type: DataType::timestamp_utc(),
                },
                descending,
                nulls_first: false,
            },
            SortKey {
                expr: Expr::Column {
                    index: p1_trace_idx,
                    name: traces::TRACE_ID.to_owned(),
                    data_type: DataType::FixedBytes16,
                },
                descending,
                nulls_first: false,
            },
        ];

        let p1_map_projections = self.compute_map_projections(spec, None, &[], false);

        let mut phase2_names = requested_col_names(&self.schema, spec.projection.as_deref())?;
        phase2_names.extend(filter_names);
        let phase2_cols = MergeColumns::new(&str_refs(&phase2_names));
        let phase2_indices = indices_of_names(&self.schema, &phase2_cols.output())?;
        let phase2_schema = Arc::new(self.schema.project(&phase2_indices)?);
        let p2_start_idx = phase2_schema
            .index_of(traces::START_TIME)
            .ok_or_else(|| QueryError::internal("phase 2 start_time missing"))?;
        let p2_trace_idx = phase2_schema
            .index_of(traces::TRACE_ID)
            .ok_or_else(|| QueryError::internal("phase 2 trace_id missing"))?;

        let p2_sort_keys = vec![
            SortKey {
                expr: Expr::Column {
                    index: p2_start_idx,
                    name: traces::START_TIME.to_owned(),
                    data_type: DataType::timestamp_utc(),
                },
                descending,
                nulls_first: false,
            },
            SortKey {
                expr: Expr::Column {
                    index: p2_trace_idx,
                    name: traces::TRACE_ID.to_owned(),
                    data_type: DataType::FixedBytes16,
                },
                descending,
                nulls_first: false,
            },
        ];

        let p2_map_projections =
            self.compute_map_projections(spec, spec.projection.as_deref(), &[], true);

        struct Candidate {
            start: i64,
            id: [u8; 16],
            slice: usize,
        }

        let mut p1_res = ctx.pool.register("widening_p1", false);
        let mut seen: BTreeSet<[u8; 16]> = BTreeSet::new();
        let mut candidates: Vec<Candidate> = Vec::new();
        let widening_p1_bytes = |seen: &BTreeSet<[u8; 16]>, candidates: &[Candidate]| -> usize {
            seen.len() * (size_of::<[u8; 16]>() + 16) + size_of_val(candidates)
        };

        for (slice_idx, window) in windows.iter().copied().enumerate() {
            if ctx.eval.cancel.is_cancelled() {
                p1_res.free();
                return Err(QueryError::Cancelled);
            }
            let ordered_res = if trace_ids.is_none()
                && effective_fetch <= MAX_NEWEST_FIRST_CANDIDATES
            {
                let slice_files = prune_trace_files(&self.files, window, None);
                let slice_mems =
                    select_mem_batches(self.spans_mem.as_snapshot(), self.project, window);
                if slice_files.len().saturating_add(slice_mems.len()) >= NEWEST_FIRST_MIN_SOURCES {
                    match self.try_ordered_slice(
                        OrderedSliceArgs {
                            window,
                            descending,
                            slice_files,
                            slice_mems,
                            effective_fetch,
                            merge_cols: &phase2_cols,
                            merged_schema: &phase2_schema,
                            start_idx: p2_start_idx,
                            trace_idx: p2_trace_idx,
                            map_projections: &p2_map_projections,
                            filters: &spec.filters,
                            sort_keys: &p2_sort_keys,
                        },
                        ctx,
                    ) {
                        Ok(res) => res,
                        Err(err) => {
                            p1_res.free();
                            return Err(err);
                        }
                    }
                } else {
                    None
                }
            } else {
                None
            };

            if let Some(mut res) = ordered_res {
                if candidates.is_empty()
                    && (res.winners.len() >= effective_fetch || slice_idx + 1 == windows.len())
                {
                    p1_res.free();
                    if res.batches.is_empty() {
                        res.batches_res.free();
                        return Ok(Vec::new());
                    }
                    return project_and_buffer_batches(
                        res.batches,
                        Some(res.batches_res),
                        &self.schema,
                        &phase2_indices,
                        spec.projection.as_deref(),
                        ctx,
                    );
                }
                drop(res.batches);
                res.batches_res.free();
                for (start, id) in res.winners {
                    if seen.insert(id) {
                        candidates.push(Candidate {
                            start,
                            id,
                            slice: slice_idx,
                        });
                    }
                }
                reconcile_res(Some(&mut p1_res), 0, widening_p1_bytes(&seen, &candidates))?;
            } else {
                let streams = self.open_range_streams(
                    RangeScanArgs {
                        bounds: window,
                        around_ns: None,
                        trace_ids,
                        merge_columns: &phase1_cols,
                        map_projections: &p1_map_projections,
                        post_filters_full: &spec.filters,
                        final_projection: None,
                        limit: None,
                    },
                    ctx,
                )?;
                if streams.is_empty() {
                    continue;
                }

                let sink_schema = Arc::clone(&phase1_schema);
                let sink_keys = list_sort_keys.clone();
                let sink_ctx = ctx.clone();
                let sinks = run_pipeline(
                    ctx,
                    streams,
                    |_| Ok(Vec::new()),
                    move |_| {
                        Ok(TopKSink::new(
                            Arc::clone(&sink_schema),
                            sink_keys.clone(),
                            effective_fetch,
                            0,
                            sink_ctx.clone(),
                        ))
                    },
                )?;
                let batches = TopKSink::merge(
                    sinks,
                    Arc::clone(&phase1_schema),
                    &list_sort_keys,
                    0,
                    effective_fetch,
                    ctx,
                )?;

                for batch in batches {
                    let start_col = batch
                        .column(p1_start_idx)
                        .ok_or_else(|| QueryError::internal("phase 1 start_time column missing"))?;
                    let id_col = batch
                        .column(p1_trace_idx)
                        .ok_or_else(|| QueryError::internal("phase 1 trace_id column missing"))?;
                    for_each_active_row(&batch, |row| {
                        let start = read_ts_at(start_col, row)
                            .ok_or_else(|| QueryError::internal("phase 1 start_time null"))?;
                        let id = read_fixed16_at(id_col, row)
                            .ok_or_else(|| QueryError::internal("phase 1 trace_id null"))?;
                        if seen.insert(id) {
                            candidates.push(Candidate {
                                start,
                                id,
                                slice: slice_idx,
                            });
                        }
                        Ok(())
                    })?;
                    reconcile_res(Some(&mut p1_res), 0, widening_p1_bytes(&seen, &candidates))?;
                }
            }

            if descending {
                candidates.sort_by(|l, r| r.start.cmp(&l.start).then_with(|| r.id.cmp(&l.id)));
            } else {
                candidates.sort_by(|l, r| l.start.cmp(&r.start).then_with(|| l.id.cmp(&r.id)));
            }
            candidates.truncate(effective_fetch);
            seen = candidates.iter().map(|c| c.id).collect();
            reconcile_res(Some(&mut p1_res), 0, widening_p1_bytes(&seen, &candidates))?;
            if candidates.len() >= effective_fetch {
                break;
            }
        }

        if candidates.is_empty() {
            p1_res.free();
            return Ok(Vec::new());
        }

        // Phase 2: fetch full requested columns per winning `slice` under exact padded bounds.
        let mut groups: BTreeMap<usize, BTreeSet<[u8; 16]>> = BTreeMap::new();
        for c in &candidates {
            groups.entry(c.slice).or_default().insert(c.id);
        }
        drop(candidates);
        drop(seen);
        let groups_bytes: usize = groups.len() * (size_of::<usize>() + 32)
            + groups
                .values()
                .map(|ids| ids.len() * (size_of::<[u8; 16]>() + 16))
                .sum::<usize>();
        reconcile_res(Some(&mut p1_res), 0, groups_bytes)?;

        let mut phase2_streams: Vec<Box<dyn PartitionStream>> = Vec::with_capacity(groups.len());
        for (slice_idx, ids) in groups {
            if ctx.eval.cancel.is_cancelled() {
                p1_res.free();
                return Err(QueryError::Cancelled);
            }
            phase2_streams.extend(self.open_range_streams(
                RangeScanArgs {
                    bounds: windows[slice_idx],
                    around_ns: None,
                    trace_ids: Some(&ids),
                    merge_columns: &phase2_cols,
                    map_projections: &p2_map_projections,
                    post_filters_full: &spec.filters,
                    final_projection: None,
                    limit: None,
                },
                ctx,
            )?);
        }
        p1_res.free();
        if phase2_streams.is_empty() {
            return Ok(Vec::new());
        }

        let capped = cap_partitions(phase2_streams, ctx.target_partitions.max(1));
        let sink_schema = Arc::clone(&phase2_schema);
        let sink_keys = p2_sort_keys.clone();
        let sink_ctx = ctx.clone();
        let sinks = run_pipeline(
            ctx,
            capped,
            |_| Ok(Vec::new()),
            move |_| {
                Ok(TopKSink::new(
                    Arc::clone(&sink_schema),
                    sink_keys.clone(),
                    effective_fetch,
                    0,
                    sink_ctx.clone(),
                ))
            },
        )?;
        let sorted_batches = TopKSink::merge(
            sinks,
            Arc::clone(&phase2_schema),
            &p2_sort_keys,
            0,
            effective_fetch,
            ctx,
        )?;

        project_and_buffer_batches(
            sorted_batches,
            None,
            &self.schema,
            &phase2_indices,
            spec.projection.as_deref(),
            ctx,
        )
    }

    /// Scans `(start_time, trace_id)` from one `CandidateSource` into `state.frontier`.
    /// Returns `Ok(true)` to continue, or `Ok(false)` if `state` hit the frontier cap or
    /// memory limit (caller falls back to the spillable `open_range_streams` path).
    fn scan_candidate_source(
        &self,
        source: &CandidateSource,
        plan: &DiscoveryPlan<'_>,
        winner_cutoff: Option<i64>,
        state: &mut OrderedSliceState,
        ctx: &ExecContext,
    ) -> Result<bool, QueryError> {
        let mut drain_stream = |mut stream: Box<dyn PartitionStream>| -> Result<bool, QueryError> {
            let mut stream_res = ctx.pool.register("widening_nf_scan", false);
            loop {
                let batch = match stream.next_batch(&ctx.eval.cancel, Some(&mut stream_res)) {
                    Ok(Some(b)) => b,
                    Ok(None) => break,
                    Err(QueryError::TooLarge) => {
                        stream_res.free();
                        return Ok(false);
                    }
                    Err(err) => {
                        stream_res.free();
                        return Err(err);
                    }
                };
                let start_col = batch
                    .column(0)
                    .ok_or_else(|| QueryError::internal("discovery start_time column missing"))?;
                let id_col = batch
                    .column(1)
                    .ok_or_else(|| QueryError::internal("discovery trace_id column missing"))?;
                for_each_active_row(&batch, |row| {
                    let start = read_ts_at(start_col, row)
                        .ok_or_else(|| QueryError::internal("discovery start_time null"))?;
                    if winner_cutoff
                        .is_some_and(|cutoff| is_worse_time(start, cutoff, plan.descending))
                    {
                        return Ok(());
                    }
                    let id = read_fixed16_at(id_col, row)
                        .ok_or_else(|| QueryError::internal("discovery trace_id null"))?;
                    if !state.verified_ids.contains(&id) {
                        state.frontier.push((start, id));
                    }
                    Ok(())
                })?;
                // Release batch reservation immediately before the next `next_batch` call,
                // because both `MemPartialsStream` and `StatamPartitionStream` add on top of `res.size()`.
                drop(batch);
                stream_res.free();
                if !state.try_reconcile()? {
                    return Ok(false);
                }
            }
            stream_res.free();
            Ok(true)
        };

        match source {
            CandidateSource::Mem(mem_batch) => scan_mem_candidate_discovery(
                mem_batch,
                plan,
                winner_cutoff,
                state,
                &ctx.eval.cancel,
            ),
            CandidateSource::File(file) => {
                let pending =
                    applicable(&self.deletions, Some(file.deletions_applied_seq), i64::MIN);
                let statam_src = CetraSource::new(
                    self.io.clone(),
                    FileTable::Traces,
                    Arc::clone(&self.schema),
                    vec![Arc::clone(file)],
                    Arc::from(pending),
                    Arc::clone(&self.metadata_cache),
                    self.suspects.clone(),
                    self.runtime.clone(),
                );
                let file_spec = ScanSpec {
                    projection: Some(plan.disc_indices.to_vec()),
                    map_projections: BTreeMap::new(),
                    time_range: TimeRangeHint {
                        min_ns: plan.window.min,
                        max_ns: plan.window.max,
                        around_ns: None,
                    },
                    id_lookups: Vec::new(),
                    filters: plan.disc_filters_full.to_vec(),
                    substrings: Vec::new(),
                    sort_hints: Vec::new(),
                    limit: None,
                };
                let streams = statam_src.open_partitions(&file_spec, ctx)?;
                for stream in streams {
                    if ctx.eval.cancel.is_cancelled() {
                        return Err(QueryError::Cancelled);
                    }
                    if !drain_stream(stream)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
    }

    fn try_ordered_slice(
        &self,
        args: OrderedSliceArgs<'_>,
        ctx: &ExecContext,
    ) -> Result<Option<OrderedSliceResult>, QueryError> {
        if args.effective_fetch == 0 {
            return Ok(Some(OrderedSliceResult {
                winners: Vec::new(),
                batches: Vec::new(),
                batches_res: ctx.pool.register("widening_nf_winners", false),
            }));
        }

        let mut sources: Vec<CandidateSource> =
            Vec::with_capacity(args.slice_mems.len() + args.slice_files.len());
        sources.extend(args.slice_mems.into_iter().map(CandidateSource::Mem));
        sources.extend(args.slice_files.into_iter().map(CandidateSource::File));
        sources.sort_by(|a, b| {
            let time_cmp = if args.descending {
                b.max_time()
                    .cmp(&a.max_time())
                    .then_with(|| b.min_time().cmp(&a.min_time()))
            } else {
                a.min_time()
                    .cmp(&b.min_time())
                    .then_with(|| a.max_time().cmp(&b.max_time()))
            };
            time_cmp.then_with(|| match (a, b) {
                (CandidateSource::Mem(_), CandidateSource::File(_)) => std::cmp::Ordering::Less,
                (CandidateSource::File(_), CandidateSource::Mem(_)) => std::cmp::Ordering::Greater,
                (CandidateSource::File(fa), CandidateSource::File(fb)) => fa.path.cmp(&fb.path),
                (CandidateSource::Mem(_), CandidateSource::Mem(_)) => std::cmp::Ordering::Equal,
            })
        });

        let disc_indices = indices_of_names(&self.schema, &[traces::START_TIME, traces::TRACE_ID])?;
        let disc_filters_full = build_partial_filters(&self.schema, args.window, None)?;
        let disc_plan = DiscoveryPlan {
            window: args.window,
            descending: args.descending,
            disc_indices: &disc_indices,
            disc_filters_full: &disc_filters_full,
        };

        let mut state = OrderedSliceState {
            verified_ids: HashSet::new(),
            frontier: Vec::new(),
            winners: Vec::new(),
            winner_batches: Vec::new(),
            winner_res: ctx.pool.register("widening_nf_winners", false),
            nf_res: ctx.pool.register("widening_newest_first", false),
        };
        let mut next_src_idx: usize = 0;
        let mut scanned_files: usize = 0;
        let mut wave_sources: usize = 1;
        let mut batch_k = if args.filters.is_empty() {
            args.effective_fetch
                .saturating_add((args.effective_fetch / 4).max(16))
                .clamp(16, MAX_NEWEST_FIRST_CANDIDATES)
        } else {
            args.effective_fetch
                .saturating_mul(2)
                .clamp(NEWEST_FIRST_MIN_BATCH_K, MAX_NEWEST_FIRST_CANDIDATES)
        };

        loop {
            if ctx.eval.cancel.is_cancelled() {
                state.free_all();
                return Err(QueryError::Cancelled);
            }

            while state
                .frontier
                .last()
                .is_some_and(|(_, id)| state.verified_ids.contains(id))
            {
                state.frontier.pop();
            }

            let frontier_best = state
                .frontier
                .last()
                .map_or(worst_time_sentinel(args.descending), |&(t, _)| t);
            let unscanned_best = sources
                .get(next_src_idx)
                .map_or(worst_time_sentinel(args.descending), |s| {
                    source_best_time(s, args.descending)
                });
            let remaining_bound = if args.descending {
                frontier_best.max(unscanned_best)
            } else {
                frontier_best.min(unscanned_best)
            };

            if state.winners.len() >= args.effective_fetch
                && is_better_time(
                    state.winners[args.effective_fetch - 1].0,
                    remaining_bound,
                    args.descending,
                )
            {
                state.nf_res.free();
                return Ok(Some(OrderedSliceResult {
                    winners: state.winners,
                    batches: state.winner_batches,
                    batches_res: state.winner_res,
                }));
            }
            if state.frontier.is_empty() && next_src_idx >= sources.len() {
                state.nf_res.free();
                return Ok(Some(OrderedSliceResult {
                    winners: state.winners,
                    batches: state.winner_batches,
                    batches_res: state.winner_res,
                }));
            }

            if next_src_idx < sources.len() {
                let winner_cutoff = (state.winners.len() >= args.effective_fetch)
                    .then(|| state.winners[args.effective_fetch - 1].0);
                if winner_cutoff
                    .is_some_and(|cutoff| is_worse_time(unscanned_best, cutoff, args.descending))
                {
                    next_src_idx = sources.len();
                    continue;
                }
                let winners_better = state
                    .winners
                    .iter()
                    .take_while(|(t, _)| is_better_time(*t, unscanned_best, args.descending))
                    .count();
                let frontier_better = if args.descending {
                    state.frontier.len()
                        - state
                            .frontier
                            .partition_point(|&(t, _)| t <= unscanned_best)
                } else {
                    state.frontier.len()
                        - state
                            .frontier
                            .partition_point(|&(t, _)| t >= unscanned_best)
                };
                let unscanned_overlaps_top = if args.descending {
                    unscanned_best >= frontier_best
                } else {
                    unscanned_best <= frontier_best
                };
                let need_more_sources = state.frontier.is_empty()
                    || unscanned_overlaps_top
                    || winners_better.saturating_add(frontier_better) < args.effective_fetch;
                if need_more_sources {
                    let end = (next_src_idx + wave_sources).min(sources.len());
                    let mut scanned_any = false;
                    while next_src_idx < end {
                        if ctx.eval.cancel.is_cancelled() {
                            state.free_all();
                            return Err(QueryError::Cancelled);
                        }
                        let src = &sources[next_src_idx];
                        // Check `winner_cutoff` BEFORE `MAX_NEWEST_FIRST_FILES` so we finish
                        // instead of falling back when remaining sources are already worse.
                        if winner_cutoff.is_some_and(|cutoff| {
                            is_worse_time(
                                source_best_time(src, args.descending),
                                cutoff,
                                args.descending,
                            )
                        }) {
                            next_src_idx = sources.len();
                            break;
                        }
                        if matches!(src, CandidateSource::File(_))
                            && scanned_files >= MAX_NEWEST_FIRST_FILES
                        {
                            state.free_all();
                            return Ok(None);
                        }
                        let ok = match self.scan_candidate_source(
                            src,
                            &disc_plan,
                            winner_cutoff,
                            &mut state,
                            ctx,
                        ) {
                            Ok(ok) => ok,
                            Err(err) => {
                                state.free_all();
                                return Err(err);
                            }
                        };
                        if !ok {
                            state.free_all();
                            return Ok(None);
                        }
                        if matches!(src, CandidateSource::File(_)) {
                            scanned_files += 1;
                        }
                        next_src_idx += 1;
                        scanned_any = true;
                    }
                    if scanned_any {
                        if args.descending {
                            state.frontier.sort_unstable();
                        } else {
                            state.frontier.sort_unstable_by(|a, b| b.cmp(a));
                        }
                    }
                    wave_sources = wave_sources.saturating_mul(2).min(8);
                    continue;
                }
            }

            let remaining_budget =
                MAX_NEWEST_FIRST_CANDIDATES.saturating_sub(state.verified_ids.len());
            if remaining_budget == 0 {
                state.free_all();
                return Ok(None);
            }
            let take_k = batch_k.min(remaining_budget);
            let mut batch_ids: BTreeSet<[u8; 16]> = BTreeSet::new();
            while batch_ids.len() < take_k {
                let Some((_, id)) = state.frontier.pop() else {
                    break;
                };
                if state.verified_ids.insert(id) {
                    batch_ids.insert(id);
                }
            }
            match state.try_reconcile() {
                Ok(true) => {}
                Ok(false) => {
                    state.free_all();
                    return Ok(None);
                }
                Err(err) => {
                    state.free_all();
                    return Err(err);
                }
            }
            if batch_ids.is_empty() {
                continue;
            }

            let mut streams = match self.open_range_streams(
                RangeScanArgs {
                    bounds: args.window,
                    around_ns: None,
                    trace_ids: Some(&batch_ids),
                    merge_columns: args.merge_cols,
                    map_projections: args.map_projections,
                    post_filters_full: args.filters,
                    final_projection: None,
                    limit: None,
                },
                ctx,
            ) {
                Ok(streams) => streams,
                Err(QueryError::TooLarge) => {
                    state.free_all();
                    return Ok(None);
                }
                Err(err) => {
                    state.free_all();
                    return Err(err);
                }
            };
            if !streams.is_empty() {
                if !state.winner_batches.is_empty() {
                    let prev_batches = std::mem::take(&mut state.winner_batches);
                    let prev_res = std::mem::replace(
                        &mut state.winner_res,
                        ctx.pool.register("widening_nf_winners", false),
                    );
                    streams.push(Box::new(BufferedBatchStream::new(prev_batches, prev_res)));
                }
                let streams = cap_partitions(streams, ctx.target_partitions.max(1));
                let sink_schema = Arc::clone(args.merged_schema);
                let sink_keys = args.sort_keys.to_vec();
                let sink_ctx = ctx.clone();
                let sinks = match run_pipeline(
                    ctx,
                    streams,
                    |_| Ok(Vec::new()),
                    move |_| {
                        Ok(TopKSink::new(
                            Arc::clone(&sink_schema),
                            sink_keys.clone(),
                            args.effective_fetch,
                            0,
                            sink_ctx.clone(),
                        ))
                    },
                ) {
                    Ok(sinks) => sinks,
                    Err(QueryError::TooLarge) => {
                        state.free_all();
                        return Ok(None);
                    }
                    Err(err) => {
                        state.free_all();
                        return Err(err);
                    }
                };
                let batches = match TopKSink::merge(
                    sinks,
                    Arc::clone(args.merged_schema),
                    args.sort_keys,
                    0,
                    args.effective_fetch,
                    ctx,
                ) {
                    Ok(batches) => batches,
                    Err(QueryError::TooLarge) => {
                        state.free_all();
                        return Ok(None);
                    }
                    Err(err) => {
                        state.free_all();
                        return Err(err);
                    }
                };
                let batch_bytes: usize = batches.iter().map(Batch::memory_bytes).sum();
                match reconcile_res(Some(&mut state.winner_res), 0, batch_bytes) {
                    Ok(()) => {}
                    Err(QueryError::TooLarge) => {
                        state.free_all();
                        return Ok(None);
                    }
                    Err(err) => {
                        state.free_all();
                        return Err(err);
                    }
                }
                state.winners.clear();
                for batch in &batches {
                    let start_col = match batch.column(args.start_idx) {
                        Some(col) => col,
                        None => {
                            state.free_all();
                            return Err(QueryError::internal("phase 2 start_time column missing"));
                        }
                    };
                    let id_col = match batch.column(args.trace_idx) {
                        Some(col) => col,
                        None => {
                            state.free_all();
                            return Err(QueryError::internal("phase 2 trace_id column missing"));
                        }
                    };
                    if let Err(err) = for_each_active_row(batch, |row| {
                        let start = read_ts_at(start_col, row)
                            .ok_or_else(|| QueryError::internal("phase 2 start_time null"))?;
                        let id = read_fixed16_at(id_col, row)
                            .ok_or_else(|| QueryError::internal("phase 2 trace_id null"))?;
                        state.winners.push((start, id));
                        Ok(())
                    }) {
                        state.free_all();
                        return Err(err);
                    }
                }
                state.winner_batches = batches;
            }

            if state.winners.len() >= args.effective_fetch {
                let cutoff = state.winners[args.effective_fetch - 1].0;
                let cut = if args.descending {
                    state.frontier.partition_point(|&(t, _)| t < cutoff)
                } else {
                    state.frontier.partition_point(|&(t, _)| t > cutoff)
                };
                if cut > 0 {
                    state.frontier.drain(..cut);
                }
            }
            match state.try_reconcile() {
                Ok(true) => {}
                Ok(false) => {
                    state.free_all();
                    return Ok(None);
                }
                Err(err) => {
                    state.free_all();
                    return Err(err);
                }
            }
            batch_k = batch_k.saturating_mul(2).min(MAX_NEWEST_FIRST_CANDIDATES);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_two_phase_list(
        &self,
        spec: &ScanSpec,
        sort_keys: &[SortKey],
        limit: usize,
        offset: usize,
        bounds: TimeBounds,
        trace_ids: Option<&BTreeSet<[u8; 16]>>,
        ctx: &ExecContext,
    ) -> Result<Vec<Box<dyn PartitionStream>>, QueryError> {
        let effective_limit = spec.limit.map_or(limit, |l| l.min(limit));
        if effective_limit == 0 || bounds.contradicts() {
            return Ok(Vec::new());
        }
        if let Some(ids) = &trace_ids
            && ids.is_empty()
        {
            return Ok(Vec::new());
        }

        // Phase 1: extract columns referenced by `spec.filters` and `sort_keys`,
        // remap `sort_keys` onto Phase 1's narrower merged schema, and rank via TopK(offset + limit).
        let mut p1_col_indices = BTreeSet::new();
        for filter in &spec.filters {
            filter.referenced_columns(&mut p1_col_indices);
        }
        for sk in sort_keys {
            sk.expr.referenced_columns(&mut p1_col_indices);
        }
        let mut p1_names = Vec::with_capacity(p1_col_indices.len());
        for idx in p1_col_indices {
            let field = self
                .schema
                .fields()
                .get(idx)
                .ok_or(ColumnError::InvalidBatch {
                    reason: "sort key or filter column index out of bounds",
                })?;
            p1_names.push(field.name.clone());
        }
        let phase1_cols = MergeColumns::new(&str_refs(&p1_names));
        let phase1_indices = indices_of_names(&self.schema, &phase1_cols.output())?;
        let phase1_schema = Arc::new(self.schema.project(&phase1_indices)?);

        let mut full_to_p1: Vec<Option<usize>> = vec![None; self.schema.len()];
        for (p1_pos, &full_idx) in phase1_indices.iter().enumerate() {
            full_to_p1[full_idx] = Some(p1_pos);
        }
        let p1_sort_keys: Vec<SortKey> = sort_keys
            .iter()
            .map(|sk| {
                Ok(SortKey {
                    expr: sk.expr.remap_columns(&full_to_p1)?,
                    descending: sk.descending,
                    nulls_first: sk.nulls_first,
                })
            })
            .collect::<Result<Vec<_>, QueryError>>()?;

        let sort_exprs: Vec<Expr> = sort_keys.iter().map(|sk| sk.expr.clone()).collect();
        let p1_map_projections = self.compute_map_projections(spec, None, &sort_exprs, false);
        let p1_streams = self.open_range_streams(
            RangeScanArgs {
                bounds,
                around_ns: spec.time_range.around_ns,
                trace_ids,
                merge_columns: &phase1_cols,
                map_projections: &p1_map_projections,
                post_filters_full: &spec.filters,
                final_projection: None,
                limit: None,
            },
            ctx,
        )?;
        if p1_streams.is_empty() {
            return Ok(Vec::new());
        }

        let sink_schema = Arc::clone(&phase1_schema);
        let sink_keys = p1_sort_keys.clone();
        let sink_ctx = ctx.clone();
        let sinks = run_pipeline(
            ctx,
            p1_streams,
            |_| Ok(Vec::new()),
            move |_| {
                Ok(TopKSink::new(
                    Arc::clone(&sink_schema),
                    sink_keys.clone(),
                    effective_limit,
                    offset,
                    sink_ctx.clone(),
                ))
            },
        )?;
        let ranked_batches = TopKSink::merge(
            sinks,
            Arc::clone(&phase1_schema),
            &p1_sort_keys,
            offset,
            effective_limit,
            ctx,
        )?;

        let p1_trace_idx = phase1_schema
            .index_of(traces::TRACE_ID)
            .ok_or_else(|| QueryError::internal("phase 1 trace_id missing"))?;
        let mut meta_res = ctx.pool.register("two_phase_meta", false);
        let mut winning_ids: Vec<[u8; 16]> = Vec::new();
        for batch in &ranked_batches {
            let id_col = batch
                .column(p1_trace_idx)
                .ok_or_else(|| QueryError::internal("phase 1 trace_id column missing"))?;
            for_each_active_row(batch, |row| {
                let id = read_fixed16_at(id_col, row)
                    .ok_or_else(|| QueryError::internal("phase 1 trace_id null"))?;
                winning_ids.push(id);
                Ok(())
            })?;
            reconcile_res(
                Some(&mut meta_res),
                0,
                winning_ids.capacity() * size_of::<[u8; 16]>(),
            )?;
        }
        drop(ranked_batches);
        if winning_ids.is_empty() {
            meta_res.free();
            return Ok(Vec::new());
        }

        // Phase 2: fetch full requested columns ONLY for `<= limit` winning trace_ids.
        let mut phase2_names = requested_col_names(&self.schema, spec.projection.as_deref())?;
        phase2_names.extend(filter_col_names(&self.schema, &spec.filters));
        let phase2_cols = MergeColumns::new(&str_refs(&phase2_names));
        let phase2_indices = indices_of_names(&self.schema, &phase2_cols.output())?;
        let phase2_schema = Arc::new(self.schema.project(&phase2_indices)?);
        let p2_trace_idx = phase2_schema
            .index_of(traces::TRACE_ID)
            .ok_or_else(|| QueryError::internal("phase 2 trace_id missing"))?;

        let winning_set: BTreeSet<[u8; 16]> = winning_ids.iter().copied().collect();
        let winning_ids_bytes = winning_ids.capacity() * size_of::<[u8; 16]>();
        let winning_set_bytes = winning_set.len() * (size_of::<[u8; 16]>() + 16);
        reconcile_res(
            Some(&mut meta_res),
            0,
            winning_ids_bytes + winning_set_bytes,
        )?;
        let p2_around = if trace_ids.is_some() {
            spec.time_range.around_ns
        } else {
            None
        };
        let p2_map_projections =
            self.compute_map_projections(spec, spec.projection.as_deref(), &[], true);
        let p2_streams = self.open_range_streams(
            RangeScanArgs {
                bounds,
                around_ns: p2_around,
                trace_ids: Some(&winning_set),
                merge_columns: &phase2_cols,
                map_projections: &p2_map_projections,
                post_filters_full: &spec.filters,
                final_projection: None,
                limit: None,
            },
            ctx,
        )?;
        drop(winning_set);
        reconcile_res(Some(&mut meta_res), 0, winning_ids_bytes)?;
        if p2_streams.is_empty() {
            meta_res.free();
            return Ok(Vec::new());
        }

        let p2_pool = Arc::clone(&ctx.pool);
        let p2_sinks = match run_pipeline(
            ctx,
            p2_streams,
            |_| Ok(Vec::new()),
            move |_| Ok(CollectedWithRes::new(&p2_pool)),
        ) {
            Ok(s) => s,
            Err(err) => {
                meta_res.free();
                return Err(err);
            }
        };

        let mut p2_batches: Vec<Batch> = Vec::new();
        let mut p2_sink_res: Vec<Reservation> = Vec::with_capacity(p2_sinks.len());
        for s in p2_sinks {
            for b in s.batches {
                if !b.is_empty() {
                    p2_batches.push(b);
                }
            }
            p2_sink_res.push(s.res);
        }
        if p2_batches.is_empty() {
            drop(p2_sink_res);
            meta_res.free();
            return Ok(Vec::new());
        }

        let mut p2_res = ctx.pool.register("two_phase_p2", false);
        let refs: Vec<&Batch> = p2_batches.iter().collect();
        let combined = match Batch::concat(Arc::clone(&phase2_schema), &refs, Some(&mut p2_res)) {
            Ok(c) => c,
            Err(err) => {
                drop(p2_batches);
                drop(p2_sink_res);
                p2_res.free();
                meta_res.free();
                return Err(err.into());
            }
        };
        drop(p2_batches);
        drop(p2_sink_res);
        reconcile_res(Some(&mut p2_res), 0, combined.memory_bytes())?;

        let id_col = combined
            .column(p2_trace_idx)
            .ok_or_else(|| QueryError::internal("phase 2 trace_id column missing"))?;
        let mut row_by_id: HashMap<[u8; 16], u32> = HashMap::with_capacity(combined.num_rows());
        let row_by_id_bytes = row_by_id.capacity() * (size_of::<[u8; 16]>() + size_of::<u32>() + 8);
        reconcile_res(Some(&mut meta_res), 0, winning_ids_bytes + row_by_id_bytes)?;
        for row in 0..combined.num_rows() {
            if (row & 1023) == 0 && ctx.eval.cancel.is_cancelled() {
                drop(combined);
                p2_res.free();
                meta_res.free();
                return Err(QueryError::Cancelled);
            }
            if let Some(id) = read_fixed16_at(id_col, row) {
                row_by_id.insert(id, row as u32);
            }
        }

        let mut gather_indices = Vec::with_capacity(winning_ids.len());
        let gather_bytes = gather_indices.capacity() * size_of::<u32>();
        reconcile_res(
            Some(&mut meta_res),
            0,
            winning_ids_bytes + row_by_id_bytes + gather_bytes,
        )?;
        for (i, id) in winning_ids.iter().enumerate() {
            if (i & 1023) == 0 && ctx.eval.cancel.is_cancelled() {
                drop(combined);
                p2_res.free();
                meta_res.free();
                return Err(QueryError::Cancelled);
            }
            if let Some(&row_idx) = row_by_id.get(id) {
                gather_indices.push(row_idx);
            }
        }
        drop(row_by_id);
        drop(winning_ids);
        reconcile_res(Some(&mut meta_res), 0, gather_bytes)?;

        if gather_indices.is_empty() {
            drop(gather_indices);
            meta_res.free();
            drop(combined);
            p2_res.free();
            return Ok(Vec::new());
        }

        let combined = project_batch_to_requested(
            combined,
            &self.schema,
            &phase2_indices,
            spec.projection.as_deref(),
        )?;
        reconcile_res(Some(&mut p2_res), 0, combined.memory_bytes())?;

        let out_schema = combined.schema();
        let chunk_size = ctx.batch_size.max(1);
        let mut chunks = Vec::new();
        let mut out_res = ctx.pool.register("two_phase_out", false);
        for chunk_indices in gather_indices.chunks(chunk_size) {
            if ctx.eval.cancel.is_cancelled() {
                drop(chunks);
                out_res.free();
                drop(gather_indices);
                meta_res.free();
                drop(combined);
                p2_res.free();
                return Err(QueryError::Cancelled);
            }
            let chunk_start_res = out_res.size();
            let mut cols = Vec::with_capacity(combined.columns().len());
            for col in combined.columns() {
                cols.push(Column::Flat(col.take(chunk_indices, Some(&mut out_res))?));
            }
            let chunk = Batch::try_new_all(Arc::clone(out_schema), cols, chunk_indices.len())?;
            reconcile_res(Some(&mut out_res), chunk_start_res, chunk.memory_bytes())?;
            chunks.push(chunk);
        }
        drop(gather_indices);
        meta_res.free();
        drop(combined);
        p2_res.free();

        if chunks.is_empty() {
            out_res.free();
            return Ok(Vec::new());
        }
        Ok(vec![Box::new(BufferedBatchStream::new(chunks, out_res))])
    }
}

impl ScanSource for TracesSource {
    fn schema(&self) -> Arc<Schema> {
        Arc::clone(&self.schema)
    }

    fn projected_schema(&self, spec: &ScanSpec) -> Result<Arc<Schema>, QueryError> {
        match &spec.projection {
            Some(indices) => Ok(Arc::new(self.schema.project(indices)?)),
            None => Ok(Arc::clone(&self.schema)),
        }
    }

    fn open_partitions(
        &self,
        spec: &ScanSpec,
        ctx: &ExecContext,
    ) -> Result<Vec<Box<dyn PartitionStream>>, QueryError> {
        let _ = self.projected_schema(spec)?;
        if ctx.eval.cancel.is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        let scoped_spec;
        let spec = if let Some(vf) = self.visible_from {
            scoped_spec = super::apply_visible_from(spec, &self.schema, traces::START_TIME, vf)?;
            &scoped_spec
        } else {
            spec
        };
        let bounds = self.effective_bounds(spec);
        let trace_ids = self.effective_trace_ids(spec);

        match &self.list_mode {
            Some(TraceListMode::Widening { fetch, descending }) => {
                self.open_widening_list(spec, *fetch, *descending, bounds, trace_ids.as_ref(), ctx)
            }
            Some(TraceListMode::TwoPhase {
                sort_keys,
                limit,
                offset,
            }) => self.open_two_phase_list(
                spec,
                sort_keys,
                *limit,
                *offset,
                bounds,
                trace_ids.as_ref(),
                ctx,
            ),
            None => {
                let mut requested = requested_col_names(&self.schema, spec.projection.as_deref())?;
                requested.extend(filter_col_names(&self.schema, &spec.filters));
                let merge_columns = MergeColumns::new(&str_refs(&requested));
                let map_projections =
                    self.compute_map_projections(spec, spec.projection.as_deref(), &[], true);
                self.open_range_streams(
                    RangeScanArgs {
                        bounds,
                        around_ns: spec.time_range.around_ns,
                        trace_ids: trace_ids.as_ref(),
                        merge_columns: &merge_columns,
                        map_projections: &map_projections,
                        post_filters_full: &spec.filters,
                        final_projection: spec.projection.as_deref(),
                        limit: spec.limit,
                    },
                    ctx,
                )
            }
        }
    }

    fn explain_summary(&self, spec: &ScanSpec) -> String {
        let mode = match &self.list_mode {
            Some(TraceListMode::Widening { .. }) => "list",
            Some(TraceListMode::TwoPhase { .. }) => "list",
            None => {
                if self.effective_trace_ids(spec).is_some() {
                    "lookup"
                } else {
                    "range"
                }
            }
        };
        format!(
            "TracesSource(mode={mode}, files={}, filters={}, deletions={})",
            self.files.len(),
            spec.filters.len(),
            self.deletions.len()
        )
    }
}

struct CollectedWithRes {
    batches: Vec<Batch>,
    res: Reservation,
}

impl CollectedWithRes {
    fn new(pool: &Arc<cetra_column::ScopedPool>) -> Self {
        Self {
            batches: Vec::new(),
            res: pool.register("two_phase_collect", false),
        }
    }
}

impl PushSink for CollectedWithRes {
    fn consume(
        &mut self,
        batch: Batch,
        batch_res: &mut Reservation,
    ) -> Result<ControlFlow, QueryError> {
        transfer_or_grow(batch_res, &mut self.res, batch.memory_bytes())?;
        self.batches.push(batch);
        Ok(ControlFlow::Continue)
    }
}

fn project_batch_to_requested(
    batch: Batch,
    full_schema: &Schema,
    merged_full_indices: &[usize],
    projection: Option<&[usize]>,
) -> Result<Batch, QueryError> {
    let mut full_to_merged: Vec<Option<usize>> = vec![None; full_schema.len()];
    for (pos, &full_idx) in merged_full_indices.iter().enumerate() {
        full_to_merged[full_idx] = Some(pos);
    }
    match projection {
        None => Ok(batch),
        Some(indices) => {
            let mut proj = Vec::with_capacity(indices.len());
            for &full_idx in indices {
                let pos = full_to_merged[full_idx].ok_or_else(|| {
                    QueryError::internal("projected column missing from merged batch")
                })?;
                proj.push(pos);
            }
            Ok(batch.into_project(&proj)?)
        }
    }
}

fn project_and_buffer_batches(
    batches: Vec<Batch>,
    mut incoming_res: Option<Reservation>,
    full_schema: &Schema,
    merged_full_indices: &[usize],
    projection: Option<&[usize]>,
    ctx: &ExecContext,
) -> Result<Vec<Box<dyn PartitionStream>>, QueryError> {
    let mut out = Vec::with_capacity(batches.len());
    let mut res = ctx.pool.register("trace_list_out", false);
    for b in batches {
        let old_bytes = b.memory_bytes();
        if b.is_empty() {
            if let Some(inc) = incoming_res.as_mut() {
                inc.shrink(inc.size().min(old_bytes));
            }
            continue;
        }
        let proj = match project_batch_to_requested(b, full_schema, merged_full_indices, projection)
        {
            Ok(p) => p,
            Err(err) => {
                if let Some(mut inc) = incoming_res {
                    inc.free();
                }
                res.free();
                return Err(err);
            }
        };
        let new_bytes = proj.memory_bytes();
        if let Some(inc) = incoming_res.as_mut() {
            if let Err(err) = transfer_or_grow(inc, &mut res, new_bytes) {
                inc.free();
                res.free();
                return Err(err.into());
            }
            let excess = old_bytes.saturating_sub(new_bytes);
            inc.shrink(inc.size().min(excess));
        } else if let Err(err) = res.try_grow(new_bytes) {
            res.free();
            return Err(err.into());
        }
        out.push(proj);
    }
    if let Some(mut inc) = incoming_res {
        inc.free();
    }
    if out.is_empty() {
        res.free();
        return Ok(Vec::new());
    }
    Ok(vec![Box::new(BufferedBatchStream::new(out, res))])
}

// ---------------------------------------------------------------------------
// Stream wrapper: MemPartialsStream & NativeTraceMergeStream
// ---------------------------------------------------------------------------

struct MemPartialsStream {
    batches: VecDeque<MemBatch>,
    input_indices: Vec<usize>,
    filters: Vec<Expr>,
    trace_ids: Option<Arc<foldhash::HashSet<[u8; 16]>>>,
    eval: EvalContext,
}

impl PartitionStream for MemPartialsStream {
    fn next_batch(
        &mut self,
        cancel: &CancelToken,
        mut res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        let before = res.as_ref().map_or(0, |r| r.size());
        let eval_ctx = self.eval.with_cancel(cancel.clone());

        while let Some(mem_batch) = self.batches.pop_front() {
            if cancel.is_cancelled() {
                rollback_res(res, before);
                return Err(QueryError::Cancelled);
            }
            if mem_batch.batch.num_rows() == 0 {
                continue;
            }

            let partials = if let Some(id_set) = &self.trace_ids {
                if let Some(cached) = mem_batch.cached_trace_partials() {
                    cached
                } else {
                    let Some(tid_col) = mem_batch.batch.column_by_name(spans::TRACE_ID) else {
                        rollback_res(res, before);
                        return Err(QueryError::internal("memtable trace_id column missing"));
                    };
                    let mut matching_rows: Vec<u32> = Vec::new();
                    if let Err(err) = for_each_active_row(&mem_batch.batch, |row| {
                        let Some(id) = read_fixed16_at(tid_col, row) else {
                            return Err(QueryError::internal("memtable trace_id null"));
                        };
                        if id_set.contains(&id) {
                            let idx = u32::try_from(row).map_err(|_| ColumnError::Overflow {
                                reason: "memtable row index exceeds u32",
                            })?;
                            matching_rows.push(idx);
                        }
                        Ok(())
                    }) {
                        rollback_res(res, before);
                        return Err(err);
                    }
                    if matching_rows.is_empty() {
                        continue;
                    }
                    let filtered_spans = match mem_batch
                        .batch
                        .with_selection(Selection::Indices(matching_rows))
                    {
                        Ok(b) => b,
                        Err(err) => {
                            rollback_res(res, before);
                            return Err(err.into());
                        }
                    };
                    match crate::partials::partials_from_spans_batch(&filtered_spans) {
                        Ok(p) => Arc::new(p),
                        Err(e) => {
                            rollback_res(res, before);
                            return Err(QueryError::internal(format!("trace partials error: {e}")));
                        }
                    }
                }
            } else {
                match mem_batch.trace_partials() {
                    Ok(p) => p,
                    Err(e) => {
                        rollback_res(res, before);
                        return Err(QueryError::internal(format!("trace partials error: {e}")));
                    }
                }
            };
            if partials.num_rows() == 0 {
                continue;
            }
            let batch = match partials.project(&self.input_indices) {
                Ok(b) => b,
                Err(err) => {
                    rollback_res(res, before);
                    return Err(err.into());
                }
            };
            drop(partials);

            reconcile_res(res.as_deref_mut(), before, batch.memory_bytes())?;

            let filtered = apply_tombstones_and_filters(
                batch,
                None,
                &self.filters,
                &eval_ctx,
                res.as_deref_mut(),
                before,
            )?;
            if filtered.is_empty() {
                rollback_res(res.as_deref_mut(), before);
                continue;
            }

            reconcile_res(res, before, filtered.memory_bytes())?;
            return Ok(Some(filtered));
        }

        rollback_res(res, before);
        Ok(None)
    }
}

struct NativeTraceMergeStream {
    input: Box<dyn PartitionStream>,
    input_res: Reservation,
    merger: SortedTraceMerger,
    merger_res: Reservation,
    scratch_res: Reservation,
    post_filters: Vec<Expr>,
    projection: Option<Vec<usize>>,
    remaining: Option<Arc<AtomicUsize>>,
    eval: EvalContext,
    active_input: Option<(Batch, usize)>,
    budget_bytes: usize,
    max_traces_per_chunk: usize,
    done: bool,
}

impl NativeTraceMergeStream {
    fn abort_and_free(&mut self, res: Option<&mut Reservation>, before: usize) {
        self.done = true;
        self.active_input = None;
        self.merger.clear();
        self.scratch_res.free();
        self.merger_res.free();
        self.input_res.free();
        rollback_res(res, before);
    }

    fn finish_and_filter_merger(
        &mut self,
        eval_ctx: &EvalContext,
    ) -> Result<Option<Batch>, QueryError> {
        if self.merger.flushed_rows() == 0 {
            self.merger_res.free();
            return Ok(None);
        }
        let mut merged = self.merger.take_batch()?;
        let merged_bytes = merged.memory_bytes();
        let transfer = transfer_or_grow(&mut self.merger_res, &mut self.scratch_res, merged_bytes);
        self.merger_res.free();
        transfer?;

        // 1. Evaluate all post-merge user filters (bounds already filtered pre-builder).
        for filter in &self.post_filters {
            let mask = eval_filter(filter, &merged, eval_ctx, Some(&mut self.scratch_res))?;
            merged = merged.into_filter_mask(&mask)?;
            drop(mask);
            reconcile_res(Some(&mut self.scratch_res), 0, merged.memory_bytes())?;
            if merged.is_empty() {
                self.scratch_res.free();
                return Ok(None);
            }
        }

        // 2. Apply shared `limit`.
        if self.remaining.is_some() {
            let take = claim_shared_limit(self.remaining.as_ref(), merged.num_rows());
            if self
                .remaining
                .as_ref()
                .is_some_and(|r| r.load(Ordering::Acquire) == 0)
            {
                self.done = true;
                self.active_input = None;
                self.input_res.free();
                self.merger.clear();
            }
            if take == 0 {
                self.done = true;
                self.active_input = None;
                self.input_res.free();
                self.merger.clear();
                self.scratch_res.free();
                return Ok(None);
            }
            if take < merged.num_rows() {
                self.done = true;
                self.active_input = None;
                self.input_res.free();
                self.merger.clear();
                let end = u32::try_from(take).map_err(|_| ColumnError::Overflow {
                    reason: "traces limit exceeds u32::MAX",
                })?;
                let sel = match merged.selection() {
                    Selection::All => Selection::Indices((0..end).collect()),
                    Selection::Mask(m) => {
                        Selection::Indices(m.iter_ones().take(take).map(|i| i as u32).collect())
                    }
                    Selection::Indices(idx) => Selection::Indices(idx[..take].to_vec()),
                };
                merged = merged.into_with_selection(sel)?;
                reconcile_res(Some(&mut self.scratch_res), 0, merged.memory_bytes())?;
            }
        }

        // 3. Project to requested output schema.
        if let Some(indices) = &self.projection {
            merged = merged.into_project(indices)?;
            reconcile_res(Some(&mut self.scratch_res), 0, merged.memory_bytes())?;
        }

        if merged.num_rows().saturating_mul(4) < merged.raw_len() {
            let compacted = merged.compact(Some(&mut self.scratch_res))?;
            drop(merged);
            merged = compacted;
            reconcile_res(Some(&mut self.scratch_res), 0, merged.memory_bytes())?;
        }

        Ok(Some(merged))
    }
}

impl PartitionStream for NativeTraceMergeStream {
    fn next_batch(
        &mut self,
        cancel: &CancelToken,
        mut res: Option<&mut Reservation>,
    ) -> Result<Option<Batch>, QueryError> {
        let before = res.as_ref().map_or(0, |r| r.size());
        let eval_ctx = self.eval.with_cancel(cancel.clone());

        loop {
            if cancel.is_cancelled() {
                self.abort_and_free(res, before);
                return Err(QueryError::Cancelled);
            }
            if self.done
                || self
                    .remaining
                    .as_ref()
                    .is_some_and(|r| r.load(Ordering::Acquire) == 0)
            {
                self.abort_and_free(res, before);
                return Ok(None);
            }

            if self.active_input.is_none() {
                match self.input.next_batch(cancel, Some(&mut self.input_res)) {
                    Ok(Some(b)) => {
                        if b.is_empty() {
                            self.input_res.free();
                            continue;
                        }
                        let compacted = if b.selection().is_all(b.raw_len()) {
                            b
                        } else {
                            match b.compact(Some(&mut self.input_res)) {
                                Ok(c) => {
                                    drop(b);
                                    if let Err(err) = reconcile_res(
                                        Some(&mut self.input_res),
                                        0,
                                        c.memory_bytes(),
                                    ) {
                                        self.abort_and_free(res, before);
                                        return Err(err);
                                    }
                                    c
                                }
                                Err(err) => {
                                    self.abort_and_free(res, before);
                                    return Err(err.into());
                                }
                            }
                        };
                        self.active_input = Some((compacted, 0));
                    }
                    Ok(None) => {
                        self.done = true;
                        self.input_res.free();
                        if let Err(err) = self.merger.flush_pending() {
                            self.abort_and_free(res, before);
                            return Err(err);
                        }
                        if self.merger.is_empty() {
                            self.abort_and_free(res, before);
                            return Ok(None);
                        }
                        match self.finish_and_filter_merger(&eval_ctx) {
                            Ok(Some(out)) => {
                                let out_bytes = out.memory_bytes();
                                if let Err(err) = handoff_res(
                                    &mut self.scratch_res,
                                    res.as_deref_mut(),
                                    before,
                                    out_bytes,
                                ) {
                                    self.abort_and_free(res, before);
                                    return Err(err);
                                }
                                self.scratch_res.free();
                                return Ok(Some(out));
                            }
                            Ok(None) => {
                                self.scratch_res.free();
                                rollback_res(res, before);
                                return Ok(None);
                            }
                            Err(err) => {
                                self.abort_and_free(res, before);
                                return Err(err);
                            }
                        }
                    }
                    Err(err) => {
                        self.abort_and_free(res, before);
                        return Err(err);
                    }
                }
            }

            // Process contiguous trace_id runs from `active_input` up to chunk/memory budget.
            let Some((batch, mut offset)) = self.active_input.take() else {
                continue;
            };
            let total = batch.raw_len();
            let reconcile_threshold = self.budget_bytes.min(64 * 1024);
            let ready_to_emit = match self.merger.consume_batch_chunk(
                &batch,
                &mut offset,
                total,
                Some(ChunkBudget {
                    budget_bytes: self.budget_bytes,
                    max_traces: self.max_traces_per_chunk,
                    merger_res: &mut self.merger_res,
                    reconcile_threshold,
                    cancel,
                }),
            ) {
                Ok(ready) => ready,
                Err(err) => {
                    drop(batch);
                    self.abort_and_free(res, before);
                    return Err(err);
                }
            };

            if self.merger.size() != self.merger_res.size()
                && let Err(err) = reconcile_res(Some(&mut self.merger_res), 0, self.merger.size())
            {
                drop(batch);
                self.abort_and_free(res, before);
                return Err(err);
            }

            if offset < total {
                self.active_input = Some((batch, offset));
            } else {
                drop(batch);
                self.input_res.free();
            }

            if ready_to_emit {
                match self.finish_and_filter_merger(&eval_ctx) {
                    Ok(Some(out)) => {
                        let out_bytes = out.memory_bytes();
                        if let Err(err) = handoff_res(
                            &mut self.scratch_res,
                            res.as_deref_mut(),
                            before,
                            out_bytes,
                        ) {
                            self.abort_and_free(res, before);
                            return Err(err);
                        }
                        self.scratch_res.free();
                        return Ok(Some(out));
                    }
                    Ok(None) => {
                        self.scratch_res.free();
                    }
                    Err(err) => {
                        self.abort_and_free(res, before);
                        return Err(err);
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// SortedTraceMerger: streaming 30-column rollup matching `crates/storage/src/partials.rs`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TraceColumn {
    ProjectId = 0,
    TraceId = 1,
    StartTime = 2,
    EndTime = 3,
    Name = 4,
    RootSpanId = 5,
    HasRoot = 6,
    Status = 7,
    SessionId = 8,
    UserId = 9,
    Environment = 10,
    Release = 11,
    Tags = 12,
    Metadata = 13,
    InputPreview = 14,
    OutputPreview = 15,
    SpanCount = 16,
    ErrorCount = 17,
    LlmCount = 18,
    InputTokens = 19,
    OutputTokens = 20,
    CacheReadTokens = 21,
    CacheWriteTokens = 22,
    ReasoningTokens = 23,
    TotalTokens = 24,
    CostTotal = 25,
    Models = 26,
    Prompts = 27,
    LastIngestTime = 28,
    PartialCount = 29,
}

impl TraceColumn {
    const COUNT: usize = 30;

    fn name(self) -> &'static str {
        match self {
            Self::ProjectId => traces::PROJECT_ID,
            Self::TraceId => traces::TRACE_ID,
            Self::StartTime => traces::START_TIME,
            Self::EndTime => traces::END_TIME,
            Self::Name => traces::NAME,
            Self::RootSpanId => traces::ROOT_SPAN_ID,
            Self::HasRoot => traces::HAS_ROOT,
            Self::Status => traces::STATUS,
            Self::SessionId => traces::SESSION_ID,
            Self::UserId => traces::USER_ID,
            Self::Environment => traces::ENVIRONMENT,
            Self::Release => traces::RELEASE,
            Self::Tags => traces::TAGS,
            Self::Metadata => traces::METADATA,
            Self::InputPreview => traces::INPUT_PREVIEW,
            Self::OutputPreview => traces::OUTPUT_PREVIEW,
            Self::SpanCount => traces::SPAN_COUNT,
            Self::ErrorCount => traces::ERROR_COUNT,
            Self::LlmCount => traces::LLM_COUNT,
            Self::InputTokens => traces::INPUT_TOKENS,
            Self::OutputTokens => traces::OUTPUT_TOKENS,
            Self::CacheReadTokens => traces::CACHE_READ_TOKENS,
            Self::CacheWriteTokens => traces::CACHE_WRITE_TOKENS,
            Self::ReasoningTokens => traces::REASONING_TOKENS,
            Self::TotalTokens => traces::TOTAL_TOKENS,
            Self::CostTotal => traces::COST_TOTAL,
            Self::Models => traces::MODELS,
            Self::Prompts => traces::PROMPTS,
            Self::LastIngestTime => traces::LAST_INGEST_TIME,
            Self::PartialCount => traces::PARTIAL_COUNT,
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            traces::PROJECT_ID => Some(Self::ProjectId),
            traces::TRACE_ID => Some(Self::TraceId),
            traces::START_TIME => Some(Self::StartTime),
            traces::END_TIME => Some(Self::EndTime),
            traces::NAME => Some(Self::Name),
            traces::ROOT_SPAN_ID => Some(Self::RootSpanId),
            traces::HAS_ROOT => Some(Self::HasRoot),
            traces::STATUS => Some(Self::Status),
            traces::SESSION_ID => Some(Self::SessionId),
            traces::USER_ID => Some(Self::UserId),
            traces::ENVIRONMENT => Some(Self::Environment),
            traces::RELEASE => Some(Self::Release),
            traces::TAGS => Some(Self::Tags),
            traces::METADATA => Some(Self::Metadata),
            traces::INPUT_PREVIEW => Some(Self::InputPreview),
            traces::OUTPUT_PREVIEW => Some(Self::OutputPreview),
            traces::SPAN_COUNT => Some(Self::SpanCount),
            traces::ERROR_COUNT => Some(Self::ErrorCount),
            traces::LLM_COUNT => Some(Self::LlmCount),
            traces::INPUT_TOKENS => Some(Self::InputTokens),
            traces::OUTPUT_TOKENS => Some(Self::OutputTokens),
            traces::CACHE_READ_TOKENS => Some(Self::CacheReadTokens),
            traces::CACHE_WRITE_TOKENS => Some(Self::CacheWriteTokens),
            traces::REASONING_TOKENS => Some(Self::ReasoningTokens),
            traces::TOTAL_TOKENS => Some(Self::TotalTokens),
            traces::COST_TOTAL => Some(Self::CostTotal),
            traces::MODELS => Some(Self::Models),
            traces::PROMPTS => Some(Self::Prompts),
            traces::LAST_INGEST_TIME => Some(Self::LastIngestTime),
            traces::PARTIAL_COUNT => Some(Self::PartialCount),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    root: u8,
    start_time: i64,
    tie: Option<[u8; 8]>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Ranked<T> {
    rank: Rank,
    value: T,
}

#[derive(Debug, Clone, PartialEq)]
enum Acc {
    Fixed16([u8; 16]),
    I64(i64),
    Usd(i128),
    Bool(bool),
    RankedStr(Ranked<String>),
    RankedFixed8(Ranked<[u8; 8]>),
    StrSet(BTreeSet<String>),
    StrMap(BTreeMap<String, Ranked<String>>),
}

struct RowCtx {
    rank: Rank,
    root: bool,
    preview: bool,
}

struct TraceAcc {
    slots: Vec<Option<Acc>>,
}

impl TraceAcc {
    fn new(slot_count: usize) -> Self {
        Self {
            slots: vec![None; slot_count],
        }
    }

    fn reset(&mut self) {
        self.slots.fill(None);
    }

    fn update_from_col(
        &mut self,
        slot_idx: usize,
        col_kind: TraceColumn,
        col: &Column,
        row: usize,
        ctx: &RowCtx,
        size: &mut usize,
    ) -> Result<(), QueryError> {
        if col.is_null(row) {
            return Ok(());
        }
        let slot = &mut self.slots[slot_idx];
        match col_kind {
            TraceColumn::TraceId => {
                let id = read_fixed16_at(col, row)
                    .ok_or_else(|| QueryError::internal("trace_id column type mismatch"))?;
                *slot = Some(Acc::Fixed16(id));
            }
            TraceColumn::ProjectId
            | TraceColumn::Name
            | TraceColumn::SessionId
            | TraceColumn::UserId
            | TraceColumn::Environment
            | TraceColumn::Release => {
                let text = read_str_at(col, row)
                    .ok_or_else(|| QueryError::internal("string column type mismatch"))?;
                ranked_str_slot(slot, text, ctx.rank, size);
            }
            TraceColumn::InputPreview | TraceColumn::OutputPreview => {
                if ctx.preview {
                    let text = read_str_at(col, row)
                        .ok_or_else(|| QueryError::internal("preview column type mismatch"))?;
                    ranked_str_slot(slot, text, ctx.rank, size);
                }
            }
            TraceColumn::Status => {
                if ctx.root {
                    let text = read_str_at(col, row)
                        .ok_or_else(|| QueryError::internal("status column type mismatch"))?;
                    ranked_str_slot(slot, text, ctx.rank, size);
                }
            }
            TraceColumn::RootSpanId => {
                if ctx.root {
                    let bytes = read_fixed8_at(col, row)
                        .ok_or_else(|| QueryError::internal("root_span_id column type mismatch"))?;
                    let candidate = Ranked {
                        rank: ctx.rank,
                        value: bytes,
                    };
                    match slot {
                        Some(Acc::RankedFixed8(kept)) => {
                            if candidate < *kept {
                                *kept = candidate;
                            }
                        }
                        _ => {
                            *slot = Some(Acc::RankedFixed8(candidate));
                            *size = size.saturating_add(8);
                        }
                    }
                }
            }
            TraceColumn::HasRoot => {
                let val = read_bool_at(col, row)
                    .ok_or_else(|| QueryError::internal("has_root column type mismatch"))?;
                match slot {
                    Some(Acc::Bool(kept)) => *kept |= val,
                    _ => *slot = Some(Acc::Bool(val)),
                }
            }
            TraceColumn::StartTime => {
                let ts = read_ts_at(col, row)
                    .ok_or_else(|| QueryError::internal("start_time column type mismatch"))?;
                match slot {
                    Some(Acc::I64(kept)) => *kept = (*kept).min(ts),
                    _ => *slot = Some(Acc::I64(ts)),
                }
            }
            TraceColumn::EndTime | TraceColumn::LastIngestTime => {
                let ts = read_ts_at(col, row)
                    .ok_or_else(|| QueryError::internal("timestamp column type mismatch"))?;
                match slot {
                    Some(Acc::I64(kept)) => *kept = (*kept).max(ts),
                    _ => *slot = Some(Acc::I64(ts)),
                }
            }
            TraceColumn::Tags | TraceColumn::Models | TraceColumn::Prompts => {
                let visited = visit_str_list(col, row, |s| match slot {
                    Some(Acc::StrSet(set)) => {
                        if !set.contains(s) {
                            *size = size.saturating_add(s.len());
                            set.insert(s.to_owned());
                        }
                    }
                    _ => {
                        let mut set = BTreeSet::new();
                        *size = size.saturating_add(s.len());
                        set.insert(s.to_owned());
                        *slot = Some(Acc::StrSet(set));
                    }
                })?;
                if visited && slot.is_none() {
                    *slot = Some(Acc::StrSet(BTreeSet::new()));
                }
            }
            TraceColumn::Metadata => {
                let visited = visit_str_map(col, row, |key, value| {
                    if !matches!(slot, Some(Acc::StrMap(_))) {
                        *slot = Some(Acc::StrMap(BTreeMap::new()));
                    }
                    let Some(Acc::StrMap(map)) = slot else {
                        return;
                    };
                    match map.get_mut(key) {
                        Some(kept) => {
                            if (ctx.rank, value) < (kept.rank, kept.value.as_str()) {
                                let old_len = kept.value.len();
                                kept.rank = ctx.rank;
                                kept.value = value.to_owned();
                                *size = size.saturating_sub(old_len).saturating_add(value.len());
                            }
                        }
                        None => {
                            *size = size.saturating_add(key.len()).saturating_add(value.len());
                            map.insert(
                                key.to_owned(),
                                Ranked {
                                    rank: ctx.rank,
                                    value: value.to_owned(),
                                },
                            );
                        }
                    }
                })?;
                if visited && slot.is_none() {
                    *slot = Some(Acc::StrMap(BTreeMap::new()));
                }
            }
            TraceColumn::SpanCount
            | TraceColumn::ErrorCount
            | TraceColumn::LlmCount
            | TraceColumn::InputTokens
            | TraceColumn::OutputTokens
            | TraceColumn::CacheReadTokens
            | TraceColumn::CacheWriteTokens
            | TraceColumn::ReasoningTokens
            | TraceColumn::TotalTokens
            | TraceColumn::PartialCount => {
                let val = read_i64_at(col, row)
                    .ok_or_else(|| QueryError::internal("integer column type mismatch"))?;
                match slot {
                    Some(Acc::I64(kept)) => *kept = kept.saturating_add(val),
                    _ => *slot = Some(Acc::I64(val)),
                }
            }
            TraceColumn::CostTotal => {
                let val = read_f64_at(col, row)
                    .ok_or_else(|| QueryError::internal("cost_total column type mismatch"))?;
                let units = usd_units(val);
                match slot {
                    Some(Acc::Usd(kept)) => *kept = kept.saturating_add(units),
                    _ => *slot = Some(Acc::Usd(units)),
                }
            }
        }
        Ok(())
    }
}

fn ranked_str_slot(slot: &mut Option<Acc>, text: &str, rank: Rank, size: &mut usize) {
    match slot {
        Some(Acc::RankedStr(kept)) => {
            if (rank, text) < (kept.rank, kept.value.as_str()) {
                let old_len = kept.value.len();
                kept.rank = rank;
                kept.value = text.to_owned();
                *size = size.saturating_sub(old_len).saturating_add(text.len());
            }
        }
        _ => {
            *slot = Some(Acc::RankedStr(Ranked {
                rank,
                value: text.to_owned(),
            }));
            *size = size.saturating_add(text.len());
        }
    }
}

fn usd_units(value: f64) -> i128 {
    (value * USD_UNITS).round() as i128
}

fn usd_from_units(units: i128) -> f64 {
    units as f64 / USD_UNITS
}

fn col_matches_trace_type(col: TraceColumn, dt: &DataType) -> bool {
    match col {
        TraceColumn::TraceId => *dt == DataType::FixedBytes16,
        TraceColumn::StartTime => matches!(dt, DataType::TimestampNs { .. } | DataType::I64),
        TraceColumn::HasRoot => *dt == DataType::Bool,
        TraceColumn::RootSpanId => matches!(dt, DataType::FixedBytes8 | DataType::Null),
        TraceColumn::EndTime | TraceColumn::LastIngestTime => {
            matches!(
                dt,
                DataType::TimestampNs { .. } | DataType::I64 | DataType::Null
            )
        }
        TraceColumn::ProjectId
        | TraceColumn::Name
        | TraceColumn::Status
        | TraceColumn::SessionId
        | TraceColumn::UserId
        | TraceColumn::Environment
        | TraceColumn::Release
        | TraceColumn::InputPreview
        | TraceColumn::OutputPreview => matches!(dt, DataType::Utf8 | DataType::Null),
        TraceColumn::Tags | TraceColumn::Models | TraceColumn::Prompts => {
            matches!(dt, DataType::List(inner) if **inner == DataType::Utf8)
                || *dt == DataType::Null
        }
        TraceColumn::Metadata => matches!(dt, DataType::MapUtf8 | DataType::Null),
        TraceColumn::SpanCount
        | TraceColumn::ErrorCount
        | TraceColumn::LlmCount
        | TraceColumn::InputTokens
        | TraceColumn::OutputTokens
        | TraceColumn::CacheReadTokens
        | TraceColumn::CacheWriteTokens
        | TraceColumn::ReasoningTokens
        | TraceColumn::TotalTokens
        | TraceColumn::PartialCount => matches!(dt, DataType::I64 | DataType::Null),
        TraceColumn::CostTotal => matches!(dt, DataType::F64 | DataType::Null),
    }
}

struct BatchAccessors<'a> {
    cols: [Option<&'a Column>; TraceColumn::COUNT],
    start_col: &'a Column,
    has_root_col: &'a Column,
    root_span_col: &'a Column,
    trace_id_col: &'a Column,
    flat_trace_ids: Option<&'a [[u8; 16]]>,
    flat_start_times: Option<&'a [i64]>,
    flat_has_roots: Option<&'a Bitmap>,
}

impl<'a> BatchAccessors<'a> {
    fn resolve(batch: &'a Batch, input_cols: &[TraceColumn]) -> Result<Self, QueryError> {
        if !batch.selection().is_all(batch.raw_len()) {
            return Err(ColumnError::InvalidBatch {
                reason: "SortedTraceMerger requires Selection::All",
            }
            .into());
        }
        let mut cols: [Option<&'a Column>; TraceColumn::COUNT] = [None; TraceColumn::COUNT];
        for &col_kind in input_cols {
            let name = col_kind.name();
            let col = batch.column_by_name(name).ok_or_else(|| {
                QueryError::internal(format!("partial batch missing column {name}"))
            })?;
            if !col_matches_trace_type(col_kind, &col.data_type()) {
                return Err(QueryError::internal(format!(
                    "partial batch column {name} type mismatch"
                )));
            }
            cols[col_kind as usize] = Some(col);
        }

        let resolve_key = |kind: TraceColumn| -> Result<&'a Column, QueryError> {
            if let Some(col) = cols[kind as usize] {
                return Ok(col);
            }
            let name = kind.name();
            let col = batch.column_by_name(name).ok_or_else(|| {
                QueryError::internal(format!("partial batch missing column {name}"))
            })?;
            if !col_matches_trace_type(kind, &col.data_type()) {
                return Err(QueryError::internal(format!(
                    "partial batch column {name} type mismatch"
                )));
            }
            Ok(col)
        };

        let start_col = resolve_key(TraceColumn::StartTime)?;
        let has_root_col = resolve_key(TraceColumn::HasRoot)?;
        let root_span_col = resolve_key(TraceColumn::RootSpanId)?;
        let trace_id_col = resolve_key(TraceColumn::TraceId)?;

        let flat_trace_ids = match trace_id_col {
            Column::Flat(f) if f.nulls().is_none() => match f.data() {
                FlatData::FixedBytes16(v) => Some(v.as_slice()),
                _ => None,
            },
            _ => None,
        };
        let flat_start_times = match start_col {
            Column::Flat(f) if f.nulls().is_none() => match f.data() {
                FlatData::TimestampNs { values, .. } | FlatData::I64(values) => {
                    Some(values.as_slice())
                }
                _ => None,
            },
            _ => None,
        };
        let flat_has_roots = match has_root_col {
            Column::Flat(f) if f.nulls().is_none() => match f.data() {
                FlatData::Bool(bm) => Some(bm),
                _ => None,
            },
            _ => None,
        };

        Ok(Self {
            cols,
            start_col,
            has_root_col,
            root_span_col,
            trace_id_col,
            flat_trace_ids,
            flat_start_times,
            flat_has_roots,
        })
    }

    #[inline]
    fn read_trace_id(&self, row: usize) -> Result<[u8; 16], QueryError> {
        if let Some(ids) = self.flat_trace_ids {
            ids.get(row)
                .copied()
                .ok_or_else(|| QueryError::internal("partial trace_id out of bounds"))
        } else {
            read_fixed16_at(self.trace_id_col, row)
                .ok_or_else(|| QueryError::internal("partial trace_id missing"))
        }
    }

    #[inline]
    fn read_start_time(&self, row: usize) -> Result<i64, QueryError> {
        if let Some(ts) = self.flat_start_times {
            ts.get(row)
                .copied()
                .ok_or_else(|| QueryError::internal("partial start_time out of bounds"))
        } else {
            read_ts_at(self.start_col, row)
                .ok_or_else(|| QueryError::internal("partial start_time missing"))
        }
    }

    #[inline]
    fn read_has_root(&self, row: usize) -> Result<bool, QueryError> {
        if let Some(bm) = self.flat_has_roots {
            if row < bm.len() {
                Ok(bm.get(row))
            } else {
                Err(QueryError::internal("partial has_root out of bounds"))
            }
        } else {
            read_bool_at(self.has_root_col, row)
                .ok_or_else(|| QueryError::internal("partial has_root missing"))
        }
    }
}

fn push_valid_null_bit(nulls: &mut Option<Bitmap>, row_idx: usize, is_valid: bool) {
    if is_valid {
        if let Some(bm) = nulls {
            bm.push(true);
        }
    } else {
        nulls
            .get_or_insert_with(|| Bitmap::new_ones(row_idx))
            .push(false);
    }
}

fn push_list_item_buf(
    bytes: &mut Vec<u8>,
    item_offsets: &mut Vec<u32>,
    s: &str,
) -> Result<(), QueryError> {
    let next_bytes = bytes
        .len()
        .checked_add(s.len())
        .ok_or(ColumnError::Overflow {
            reason: "list utf8 byte length overflow",
        })?;
    let byte_end = u32::try_from(next_bytes).map_err(|_| ColumnError::Overflow {
        reason: "list utf8 byte length exceeds u32::MAX",
    })?;
    let _ = u32::try_from(item_offsets.len()).map_err(|_| ColumnError::Overflow {
        reason: "list items exceed u32::MAX",
    })?;
    bytes.extend_from_slice(s.as_bytes());
    item_offsets.push(byte_end);
    Ok(())
}

fn push_map_entry_buf(
    key_bytes: &mut Vec<u8>,
    key_offsets: &mut Vec<u32>,
    val_bytes: &mut Vec<u8>,
    val_offsets: &mut Vec<u32>,
    k: &str,
    v: &str,
) -> Result<(), QueryError> {
    let next_k = key_bytes
        .len()
        .checked_add(k.len())
        .ok_or(ColumnError::Overflow {
            reason: "map key byte length overflow",
        })?;
    let k_end = u32::try_from(next_k).map_err(|_| ColumnError::Overflow {
        reason: "map key byte length exceeds u32::MAX",
    })?;
    let next_v = val_bytes
        .len()
        .checked_add(v.len())
        .ok_or(ColumnError::Overflow {
            reason: "map value byte length overflow",
        })?;
    let v_end = u32::try_from(next_v).map_err(|_| ColumnError::Overflow {
        reason: "map value byte length exceeds u32::MAX",
    })?;
    let _ = u32::try_from(key_offsets.len()).map_err(|_| ColumnError::Overflow {
        reason: "map entries exceed u32::MAX",
    })?;
    key_bytes.extend_from_slice(k.as_bytes());
    key_offsets.push(k_end);
    val_bytes.extend_from_slice(v.as_bytes());
    val_offsets.push(v_end);
    Ok(())
}

enum ColBuilder {
    Fixed16(Vec<[u8; 16]>),
    Fixed8 {
        vals: Vec<[u8; 8]>,
        nulls: Option<Bitmap>,
    },
    Bool(Bitmap),
    TimestampNs {
        vals: Vec<i64>,
        nulls: Option<Bitmap>,
    },
    I64 {
        vals: Vec<i64>,
        nulls: Option<Bitmap>,
    },
    F64 {
        vals: Vec<f64>,
        nulls: Option<Bitmap>,
    },
    Utf8 {
        offsets: Vec<u32>,
        bytes: Vec<u8>,
        nulls: Option<Bitmap>,
    },
    ListUtf8 {
        offsets: Vec<u32>,
        item_offsets: Vec<u32>,
        bytes: Vec<u8>,
    },
    MapUtf8 {
        offsets: Vec<u32>,
        key_offsets: Vec<u32>,
        key_bytes: Vec<u8>,
        val_offsets: Vec<u32>,
        val_bytes: Vec<u8>,
    },
}

impl ColBuilder {
    fn new(col: TraceColumn) -> Self {
        match col {
            TraceColumn::TraceId => Self::Fixed16(Vec::new()),
            TraceColumn::RootSpanId => Self::Fixed8 {
                vals: Vec::new(),
                nulls: None,
            },
            TraceColumn::HasRoot => Self::Bool(Bitmap::new_zeroed(0)),
            TraceColumn::StartTime | TraceColumn::EndTime | TraceColumn::LastIngestTime => {
                Self::TimestampNs {
                    vals: Vec::new(),
                    nulls: None,
                }
            }
            TraceColumn::SpanCount
            | TraceColumn::ErrorCount
            | TraceColumn::LlmCount
            | TraceColumn::InputTokens
            | TraceColumn::OutputTokens
            | TraceColumn::CacheReadTokens
            | TraceColumn::CacheWriteTokens
            | TraceColumn::ReasoningTokens
            | TraceColumn::TotalTokens
            | TraceColumn::PartialCount => Self::I64 {
                vals: Vec::new(),
                nulls: None,
            },
            TraceColumn::CostTotal => Self::F64 {
                vals: Vec::new(),
                nulls: None,
            },
            TraceColumn::ProjectId
            | TraceColumn::Name
            | TraceColumn::Status
            | TraceColumn::SessionId
            | TraceColumn::UserId
            | TraceColumn::Environment
            | TraceColumn::Release
            | TraceColumn::InputPreview
            | TraceColumn::OutputPreview => Self::Utf8 {
                offsets: Vec::new(),
                bytes: Vec::new(),
                nulls: None,
            },
            TraceColumn::Tags | TraceColumn::Models | TraceColumn::Prompts => Self::ListUtf8 {
                offsets: Vec::new(),
                item_offsets: Vec::new(),
                bytes: Vec::new(),
            },
            TraceColumn::Metadata => Self::MapUtf8 {
                offsets: Vec::new(),
                key_offsets: Vec::new(),
                key_bytes: Vec::new(),
                val_offsets: Vec::new(),
                val_bytes: Vec::new(),
            },
        }
    }

    fn clear(&mut self) {
        match self {
            Self::Fixed16(v) => *v = Vec::new(),
            Self::Fixed8 { vals, nulls } => {
                *vals = Vec::new();
                *nulls = None;
            }
            Self::Bool(bm) => *bm = Bitmap::new_zeroed(0),
            Self::TimestampNs { vals, nulls } | Self::I64 { vals, nulls } => {
                *vals = Vec::new();
                *nulls = None;
            }
            Self::F64 { vals, nulls } => {
                *vals = Vec::new();
                *nulls = None;
            }
            Self::Utf8 {
                offsets,
                bytes,
                nulls,
            } => {
                *offsets = Vec::new();
                *bytes = Vec::new();
                *nulls = None;
            }
            Self::ListUtf8 {
                offsets,
                item_offsets,
                bytes,
            } => {
                *offsets = Vec::new();
                *item_offsets = Vec::new();
                *bytes = Vec::new();
            }
            Self::MapUtf8 {
                offsets,
                key_offsets,
                key_bytes,
                val_offsets,
                val_bytes,
            } => {
                *offsets = Vec::new();
                *key_offsets = Vec::new();
                *key_bytes = Vec::new();
                *val_offsets = Vec::new();
                *val_bytes = Vec::new();
            }
        }
    }

    fn memory_bytes(&self) -> usize {
        match self {
            Self::Fixed16(v) => v.len() * 16,
            Self::Fixed8 { vals, nulls } => {
                vals.len() * 8 + nulls.as_ref().map_or(0, Bitmap::memory_bytes)
            }
            Self::Bool(bm) => bm.memory_bytes(),
            Self::TimestampNs { vals, nulls } | Self::I64 { vals, nulls } => {
                vals.len() * 8 + nulls.as_ref().map_or(0, Bitmap::memory_bytes)
            }
            Self::F64 { vals, nulls } => {
                vals.len() * 8 + nulls.as_ref().map_or(0, Bitmap::memory_bytes)
            }
            Self::Utf8 {
                offsets,
                bytes,
                nulls,
            } => {
                if offsets.is_empty() {
                    0
                } else {
                    offsets.len() * 4 + bytes.len() + nulls.as_ref().map_or(0, Bitmap::memory_bytes)
                }
            }
            Self::ListUtf8 {
                offsets,
                item_offsets,
                bytes,
            } => {
                if offsets.is_empty() {
                    0
                } else {
                    offsets.len() * 4 + item_offsets.len() * 4 + bytes.len()
                }
            }
            Self::MapUtf8 {
                offsets,
                key_offsets,
                key_bytes,
                val_offsets,
                val_bytes,
            } => {
                if offsets.is_empty() {
                    0
                } else {
                    offsets.len() * 4
                        + key_offsets.len() * 4
                        + key_bytes.len()
                        + val_offsets.len() * 4
                        + val_bytes.len()
                }
            }
        }
    }

    fn push_fixed16(&mut self, val: [u8; 16], cap: usize) -> Result<(), QueryError> {
        let Self::Fixed16(vals) = self else {
            return Err(QueryError::internal("builder variant mismatch for fixed16"));
        };
        if vals.is_empty() {
            vals.reserve(cap.min(256));
        }
        vals.push(val);
        Ok(())
    }

    fn push_fixed8(&mut self, val: Option<[u8; 8]>, cap: usize) -> Result<(), QueryError> {
        let Self::Fixed8 { vals, nulls } = self else {
            return Err(QueryError::internal("builder variant mismatch for fixed8"));
        };
        let row_idx = vals.len();
        if vals.is_empty() {
            vals.reserve(cap.min(256));
        }
        match val {
            Some(b) => {
                push_valid_null_bit(nulls, row_idx, true);
                vals.push(b);
            }
            None => {
                push_valid_null_bit(nulls, row_idx, false);
                vals.push([0u8; 8]);
            }
        }
        Ok(())
    }

    fn push_bool(&mut self, val: bool) -> Result<(), QueryError> {
        let Self::Bool(bm) = self else {
            return Err(QueryError::internal("builder variant mismatch for bool"));
        };
        bm.push(val);
        Ok(())
    }

    fn push_ts(&mut self, val: Option<i64>, cap: usize) -> Result<(), QueryError> {
        let Self::TimestampNs { vals, nulls } = self else {
            return Err(QueryError::internal(
                "builder variant mismatch for timestamp_ns",
            ));
        };
        let row_idx = vals.len();
        if vals.is_empty() {
            vals.reserve(cap.min(256));
        }
        match val {
            Some(v) => {
                push_valid_null_bit(nulls, row_idx, true);
                vals.push(v);
            }
            None => {
                push_valid_null_bit(nulls, row_idx, false);
                vals.push(0);
            }
        }
        Ok(())
    }

    fn push_i64(&mut self, val: Option<i64>, cap: usize) -> Result<(), QueryError> {
        let Self::I64 { vals, nulls } = self else {
            return Err(QueryError::internal("builder variant mismatch for i64"));
        };
        let row_idx = vals.len();
        if vals.is_empty() {
            vals.reserve(cap.min(256));
        }
        match val {
            Some(v) => {
                push_valid_null_bit(nulls, row_idx, true);
                vals.push(v);
            }
            None => {
                push_valid_null_bit(nulls, row_idx, false);
                vals.push(0);
            }
        }
        Ok(())
    }

    fn push_f64(&mut self, val: Option<f64>, cap: usize) -> Result<(), QueryError> {
        let Self::F64 { vals, nulls } = self else {
            return Err(QueryError::internal("builder variant mismatch for f64"));
        };
        let row_idx = vals.len();
        if vals.is_empty() {
            vals.reserve(cap.min(256));
        }
        match val {
            Some(v) => {
                push_valid_null_bit(nulls, row_idx, true);
                vals.push(v);
            }
            None => {
                push_valid_null_bit(nulls, row_idx, false);
                vals.push(0.0);
            }
        }
        Ok(())
    }

    fn push_str(&mut self, val: Option<&str>, cap: usize) -> Result<(), QueryError> {
        let Self::Utf8 {
            offsets,
            bytes,
            nulls,
        } = self
        else {
            return Err(QueryError::internal("builder variant mismatch for utf8"));
        };
        let row_idx = if offsets.is_empty() {
            let cap = cap.min(256);
            offsets.reserve(cap + 1);
            offsets.push(0);
            0
        } else {
            offsets.len() - 1
        };
        match val {
            Some(s) => {
                let next_len = bytes
                    .len()
                    .checked_add(s.len())
                    .ok_or(ColumnError::Overflow {
                        reason: "utf8 byte length overflow",
                    })?;
                let end = u32::try_from(next_len).map_err(|_| ColumnError::Overflow {
                    reason: "utf8 byte length exceeds u32::MAX",
                })?;
                bytes.extend_from_slice(s.as_bytes());
                offsets.push(end);
                push_valid_null_bit(nulls, row_idx, true);
            }
            None => {
                let end = u32::try_from(bytes.len()).map_err(|_| ColumnError::Overflow {
                    reason: "utf8 byte length exceeds u32::MAX",
                })?;
                offsets.push(end);
                push_valid_null_bit(nulls, row_idx, false);
            }
        }
        Ok(())
    }

    fn push_list_row_from_set(
        &mut self,
        set: Option<&BTreeSet<String>>,
        cap: usize,
    ) -> Result<(), QueryError> {
        let Self::ListUtf8 {
            offsets,
            item_offsets,
            bytes,
        } = self
        else {
            return Err(QueryError::internal("builder variant mismatch for list"));
        };
        if offsets.is_empty() {
            let cap = cap.min(256);
            offsets.reserve(cap + 1);
            offsets.push(0);
            item_offsets.reserve(cap + 1);
            item_offsets.push(0);
        }
        if let Some(items) = set {
            for s in items {
                push_list_item_buf(bytes, item_offsets, s.as_str())?;
            }
        }
        let item_count = u32::try_from(item_offsets.len().saturating_sub(1)).map_err(|_| {
            ColumnError::Overflow {
                reason: "list items exceed u32::MAX",
            }
        })?;
        offsets.push(item_count);
        Ok(())
    }

    fn push_list_row_from_col<'a>(
        &mut self,
        col: &'a Column,
        row: usize,
        cap: usize,
        scratch: &mut Vec<&'a str>,
    ) -> Result<(), QueryError> {
        let Self::ListUtf8 {
            offsets,
            item_offsets,
            bytes,
        } = self
        else {
            return Err(QueryError::internal("builder variant mismatch for list"));
        };
        if offsets.is_empty() {
            let cap = cap.min(256);
            offsets.reserve(cap + 1);
            offsets.push(0);
            item_offsets.reserve(cap + 1);
            item_offsets.push(0);
        }
        let cp_bytes = bytes.len();
        let cp_items = item_offsets.len();
        let mut prev_range: Option<(usize, usize)> = None;
        let mut unordered = false;
        let mut overflow_err: Option<QueryError> = None;

        let non_null = visit_str_list(col, row, |s| {
            if unordered || overflow_err.is_some() {
                return;
            }
            if let Some((ps, pe)) = prev_range
                && &bytes[ps..pe] >= s.as_bytes()
            {
                unordered = true;
                return;
            }
            let start = bytes.len();
            if let Err(err) = push_list_item_buf(bytes, item_offsets, s) {
                overflow_err = Some(err);
                return;
            }
            prev_range = Some((start, bytes.len()));
        })?;
        if let Some(err) = overflow_err {
            bytes.truncate(cp_bytes);
            item_offsets.truncate(cp_items);
            return Err(err);
        }
        if non_null && unordered {
            bytes.truncate(cp_bytes);
            item_offsets.truncate(cp_items);
            scratch.clear();
            let _ = visit_str_list(col, row, |s| scratch.push(s))?;
            scratch.sort_unstable();
            scratch.dedup();
            for &s in scratch.iter() {
                push_list_item_buf(bytes, item_offsets, s)?;
            }
        }
        let item_count = u32::try_from(item_offsets.len().saturating_sub(1)).map_err(|_| {
            ColumnError::Overflow {
                reason: "list items exceed u32::MAX",
            }
        })?;
        offsets.push(item_count);
        Ok(())
    }

    fn push_map_row_from_map(
        &mut self,
        map: Option<&BTreeMap<String, Ranked<String>>>,
        cap: usize,
    ) -> Result<(), QueryError> {
        let Self::MapUtf8 {
            offsets,
            key_offsets,
            key_bytes,
            val_offsets,
            val_bytes,
        } = self
        else {
            return Err(QueryError::internal("builder variant mismatch for map"));
        };
        if offsets.is_empty() {
            let cap = cap.min(256);
            offsets.reserve(cap + 1);
            offsets.push(0);
            key_offsets.reserve(cap + 1);
            key_offsets.push(0);
            val_offsets.reserve(cap + 1);
            val_offsets.push(0);
        }
        if let Some(entries) = map {
            for (k, r) in entries {
                push_map_entry_buf(
                    key_bytes,
                    key_offsets,
                    val_bytes,
                    val_offsets,
                    k.as_str(),
                    r.value.as_str(),
                )?;
            }
        }
        let entry_count = u32::try_from(key_offsets.len().saturating_sub(1)).map_err(|_| {
            ColumnError::Overflow {
                reason: "map entries exceed u32::MAX",
            }
        })?;
        offsets.push(entry_count);
        Ok(())
    }

    fn push_map_row_from_col<'a>(
        &mut self,
        col: &'a Column,
        row: usize,
        cap: usize,
        scratch: &mut Vec<(&'a str, &'a str)>,
    ) -> Result<(), QueryError> {
        let Self::MapUtf8 {
            offsets,
            key_offsets,
            key_bytes,
            val_offsets,
            val_bytes,
        } = self
        else {
            return Err(QueryError::internal("builder variant mismatch for map"));
        };
        if offsets.is_empty() {
            let cap = cap.min(256);
            offsets.reserve(cap + 1);
            offsets.push(0);
            key_offsets.reserve(cap + 1);
            key_offsets.push(0);
            val_offsets.reserve(cap + 1);
            val_offsets.push(0);
        }
        let cp_k_bytes = key_bytes.len();
        let cp_k_off = key_offsets.len();
        let cp_v_bytes = val_bytes.len();
        let cp_v_off = val_offsets.len();
        let mut prev_key_range: Option<(usize, usize)> = None;
        let mut unordered = false;
        let mut overflow_err: Option<QueryError> = None;

        let non_null = visit_str_map(col, row, |k, v| {
            if unordered || overflow_err.is_some() {
                return;
            }
            if let Some((ps, pe)) = prev_key_range
                && &key_bytes[ps..pe] >= k.as_bytes()
            {
                unordered = true;
                return;
            }
            let start = key_bytes.len();
            if let Err(err) =
                push_map_entry_buf(key_bytes, key_offsets, val_bytes, val_offsets, k, v)
            {
                overflow_err = Some(err);
                return;
            }
            prev_key_range = Some((start, key_bytes.len()));
        })?;
        if let Some(err) = overflow_err {
            key_bytes.truncate(cp_k_bytes);
            key_offsets.truncate(cp_k_off);
            val_bytes.truncate(cp_v_bytes);
            val_offsets.truncate(cp_v_off);
            return Err(err);
        }
        if non_null && unordered {
            key_bytes.truncate(cp_k_bytes);
            key_offsets.truncate(cp_k_off);
            val_bytes.truncate(cp_v_bytes);
            val_offsets.truncate(cp_v_off);
            scratch.clear();
            let _ = visit_str_map(col, row, |k, v| scratch.push((k, v)))?;
            scratch.sort_unstable();
            scratch.dedup_by(|a, b| a.0 == b.0);
            for &(k, v) in scratch.iter() {
                push_map_entry_buf(key_bytes, key_offsets, val_bytes, val_offsets, k, v)?;
            }
        }
        let entry_count = u32::try_from(key_offsets.len().saturating_sub(1)).map_err(|_| {
            ColumnError::Overflow {
                reason: "map entries exceed u32::MAX",
            }
        })?;
        offsets.push(entry_count);
        Ok(())
    }

    fn take_column(&mut self) -> Result<Column, QueryError> {
        match self {
            Self::Fixed16(vals) => {
                let vals = std::mem::take(vals);
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::FixedBytes16(FixedBytes::from(vals)),
                    None,
                )?))
            }
            Self::Fixed8 { vals, nulls } => {
                let vals = std::mem::take(vals);
                let nulls = nulls.take();
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::FixedBytes8(FixedBytes::from(vals)),
                    nulls,
                )?))
            }
            Self::Bool(bm) => {
                let bm = std::mem::replace(bm, Bitmap::new_zeroed(0));
                Ok(Column::Flat(FlatColumn::try_new(FlatData::Bool(bm), None)?))
            }
            Self::TimestampNs { vals, nulls } => {
                let vals = std::mem::take(vals);
                let nulls = nulls.take();
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::TimestampNs {
                        values: vals,
                        utc: true,
                    },
                    nulls,
                )?))
            }
            Self::I64 { vals, nulls } => {
                let vals = std::mem::take(vals);
                let nulls = nulls.take();
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::I64(vals),
                    nulls,
                )?))
            }
            Self::F64 { vals, nulls } => {
                let vals = std::mem::take(vals);
                let nulls = nulls.take();
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::F64(vals),
                    nulls,
                )?))
            }
            Self::Utf8 {
                offsets,
                bytes,
                nulls,
            } => {
                if offsets.is_empty() {
                    return Ok(Column::Flat(FlatColumn::empty(&DataType::Utf8)));
                }
                let offsets = std::mem::take(offsets);
                let bytes = std::mem::take(bytes);
                let nulls = nulls.take();
                let data = Utf8Data::try_new(offsets, bytes)?;
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::Utf8(data),
                    nulls,
                )?))
            }
            Self::ListUtf8 {
                offsets,
                item_offsets,
                bytes,
            } => {
                if offsets.is_empty() {
                    return Ok(Column::Flat(FlatColumn::empty(&DataType::List(Box::new(
                        DataType::Utf8,
                    )))));
                }
                let offsets = std::mem::take(offsets);
                let item_offsets = std::mem::take(item_offsets);
                let bytes = std::mem::take(bytes);
                let child = FlatColumn::try_new(
                    FlatData::Utf8(Utf8Data::try_new(item_offsets, bytes)?),
                    None,
                )?;
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::List {
                        item_type: DataType::Utf8,
                        offsets,
                        values: Box::new(Column::Flat(child)),
                    },
                    None,
                )?))
            }
            Self::MapUtf8 {
                offsets,
                key_offsets,
                key_bytes,
                val_offsets,
                val_bytes,
            } => {
                if offsets.is_empty() {
                    return Ok(Column::Flat(FlatColumn::empty(&DataType::MapUtf8)));
                }
                let offsets = std::mem::take(offsets);
                let key_offsets = std::mem::take(key_offsets);
                let key_bytes = std::mem::take(key_bytes);
                let val_offsets = std::mem::take(val_offsets);
                let val_bytes = std::mem::take(val_bytes);
                let keys_data = Utf8Data::try_new(key_offsets, key_bytes)?;
                let vals_data = Utf8Data::try_new(val_offsets, val_bytes)?;
                let map_data = MapData::try_new(offsets, keys_data, vals_data, None)?;
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::MapUtf8(Box::new(map_data)),
                    None,
                )?))
            }
        }
    }
}

struct FastScratch<'a> {
    strs: Vec<&'a str>,
    map: Vec<(&'a str, &'a str)>,
}

impl<'a> FastScratch<'a> {
    fn new() -> Self {
        Self {
            strs: Vec::new(),
            map: Vec::new(),
        }
    }
}

struct ChunkBudget<'a, 'b> {
    budget_bytes: usize,
    max_traces: usize,
    merger_res: &'a mut Reservation,
    reconcile_threshold: usize,
    cancel: &'b CancelToken,
}

/// Streaming columnar trace partial merger for `trace_id ASC` sorted input,
/// matching `partials.rs` accumulation rules.
pub(crate) struct SortedTraceMerger {
    input_cols: Vec<TraceColumn>,
    output_cols: Vec<TraceColumn>,
    slot_of: [Option<usize>; TraceColumn::COUNT],
    output_schema: Arc<Schema>,
    builders: Vec<ColBuilder>,
    row_count: usize,
    builders_bytes: usize,
    pending_id: Option<[u8; 16]>,
    pending_acc: TraceAcc,
    pending_size: usize,
    last_flushed_id: Option<[u8; 16]>,
    bounds: TimeBounds,
    initial_cap: usize,
}

impl std::fmt::Debug for SortedTraceMerger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SortedTraceMerger")
            .field("input_cols", &self.input_cols.len())
            .field("output_cols", &self.output_cols.len())
            .field("row_count", &self.row_count)
            .field("has_pending", &self.pending_id.is_some())
            .field("size_bytes", &self.size())
            .finish()
    }
}

impl SortedTraceMerger {
    /// Creates a [`SortedTraceMerger`] for `columns` against the 30-column `full_schema`.
    pub(crate) fn new(columns: &MergeColumns, full_schema: &Schema) -> Result<Self, QueryError> {
        let input_names = columns.input();
        let output_names = columns.output();
        let mut input_cols = Vec::with_capacity(input_names.len());
        let mut slot_of = [None; TraceColumn::COUNT];
        for (slot_idx, name) in input_names.iter().enumerate() {
            let col = TraceColumn::from_name(name)
                .ok_or_else(|| QueryError::internal(format!("unknown trace column {name}")))?;
            slot_of[col as usize] = Some(slot_idx);
            input_cols.push(col);
        }

        let mut output_cols = Vec::with_capacity(output_names.len());
        let mut builders = Vec::with_capacity(output_names.len());
        for name in &output_names {
            let col = TraceColumn::from_name(name)
                .ok_or_else(|| QueryError::internal(format!("unknown trace column {name}")))?;
            output_cols.push(col);
            builders.push(ColBuilder::new(col));
        }
        let output_indices = indices_of_names(full_schema, &output_names)?;
        let output_schema = Arc::new(full_schema.project(&output_indices)?);
        let pending_acc = TraceAcc::new(input_cols.len());

        Ok(Self {
            input_cols,
            output_cols,
            slot_of,
            output_schema,
            builders,
            row_count: 0,
            builders_bytes: 0,
            pending_id: None,
            pending_acc,
            pending_size: 0,
            last_flushed_id: None,
            bounds: TimeBounds::open(),
            initial_cap: 256,
        })
    }

    pub(crate) fn with_bounds(mut self, bounds: TimeBounds) -> Self {
        self.bounds = bounds;
        self
    }

    pub(crate) fn with_initial_cap(mut self, cap: usize) -> Self {
        self.initial_cap = cap.clamp(1, 256);
        self
    }

    /// Number of distinct traces currently accumulated (flushed + pending).
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.row_count + usize::from(self.pending_id.is_some())
    }

    /// Number of completed traces currently materialized in output builders.
    fn flushed_rows(&self) -> usize {
        self.row_count
    }

    /// True when no traces have been pushed (neither flushed nor pending).
    pub(crate) fn is_empty(&self) -> bool {
        self.row_count == 0 && self.pending_id.is_none()
    }

    /// Tracked logical byte size of output builders + pending accumulator state.
    pub(crate) fn size(&self) -> usize {
        self.builders_bytes + self.pending_size
    }

    fn clear(&mut self) {
        for builder in &mut self.builders {
            builder.clear();
        }
        self.row_count = 0;
        self.builders_bytes = 0;
        self.pending_id = None;
        self.pending_acc.reset();
        self.pending_size = 0;
        self.last_flushed_id = None;
    }

    fn fold_pending_row(&mut self, acc: &BatchAccessors<'_>, row: usize) -> Result<(), QueryError> {
        let start_time = acc.read_start_time(row)?;
        let root = acc.read_has_root(row)?;
        let tie = if acc.root_span_col.is_null(row) {
            None
        } else {
            Some(
                read_fixed8_at(acc.root_span_col, row)
                    .ok_or_else(|| QueryError::internal("root_span_id column type mismatch"))?,
            )
        };
        let ctx = RowCtx {
            rank: Rank {
                root: u8::from(!root),
                start_time,
                tie,
            },
            root,
            preview: true,
        };
        for (slot_idx, &col_kind) in self.input_cols.iter().enumerate() {
            let col = acc.cols[col_kind as usize]
                .ok_or_else(|| QueryError::internal("missing input column accessor"))?;
            self.pending_acc.update_from_col(
                slot_idx,
                col_kind,
                col,
                row,
                &ctx,
                &mut self.pending_size,
            )?;
        }
        Ok(())
    }

    fn push_single_row<'a>(
        &mut self,
        acc: &BatchAccessors<'a>,
        row: usize,
        run_id: [u8; 16],
        start_time: i64,
        has_root: bool,
        scratch: &mut FastScratch<'a>,
    ) -> Result<(), QueryError> {
        let cap = self.initial_cap;
        for (&col_kind, builder) in self.output_cols.iter().zip(self.builders.iter_mut()) {
            match col_kind {
                TraceColumn::TraceId => builder.push_fixed16(run_id, cap)?,
                TraceColumn::StartTime => builder.push_ts(Some(start_time), cap)?,
                TraceColumn::HasRoot => builder.push_bool(has_root)?,
                TraceColumn::Status => {
                    let err_col = acc.cols[TraceColumn::ErrorCount as usize];
                    let errors = match err_col {
                        Some(c) if !c.is_null(row) => read_i64_at(c, row).ok_or_else(|| {
                            QueryError::internal("error_count column type mismatch")
                        })?,
                        _ => 0,
                    };
                    if errors > 0 {
                        builder.push_str(Some(SpanStatus::Error.as_str()), cap)?;
                    } else if has_root
                        && let Some(status_col) = acc.cols[TraceColumn::Status as usize]
                        && !status_col.is_null(row)
                    {
                        let text = read_str_at(status_col, row)
                            .ok_or_else(|| QueryError::internal("status column type mismatch"))?;
                        builder.push_str(Some(text), cap)?;
                    } else {
                        builder.push_str(Some(SpanStatus::Unset.as_str()), cap)?;
                    }
                }
                TraceColumn::RootSpanId => {
                    let col = acc.cols[TraceColumn::RootSpanId as usize]
                        .ok_or_else(|| QueryError::internal("missing root_span_id accessor"))?;
                    if has_root && !col.is_null(row) {
                        let bytes = read_fixed8_at(col, row).ok_or_else(|| {
                            QueryError::internal("root_span_id column type mismatch")
                        })?;
                        builder.push_fixed8(Some(bytes), cap)?;
                    } else {
                        builder.push_fixed8(None, cap)?;
                    }
                }
                TraceColumn::ProjectId
                | TraceColumn::Name
                | TraceColumn::SessionId
                | TraceColumn::UserId
                | TraceColumn::Environment
                | TraceColumn::Release
                | TraceColumn::InputPreview
                | TraceColumn::OutputPreview => {
                    let col = acc.cols[col_kind as usize]
                        .ok_or_else(|| QueryError::internal("missing string column accessor"))?;
                    if col.is_null(row) {
                        builder.push_str(None, cap)?;
                    } else {
                        let text = read_str_at(col, row)
                            .ok_or_else(|| QueryError::internal("string column type mismatch"))?;
                        builder.push_str(Some(text), cap)?;
                    }
                }
                TraceColumn::EndTime | TraceColumn::LastIngestTime => {
                    let col = acc.cols[col_kind as usize]
                        .ok_or_else(|| QueryError::internal("missing timestamp column accessor"))?;
                    if col.is_null(row) {
                        builder.push_ts(None, cap)?;
                    } else {
                        let ts = read_ts_at(col, row).ok_or_else(|| {
                            QueryError::internal("timestamp column type mismatch")
                        })?;
                        builder.push_ts(Some(ts), cap)?;
                    }
                }
                TraceColumn::SpanCount
                | TraceColumn::ErrorCount
                | TraceColumn::LlmCount
                | TraceColumn::InputTokens
                | TraceColumn::OutputTokens
                | TraceColumn::CacheReadTokens
                | TraceColumn::CacheWriteTokens
                | TraceColumn::ReasoningTokens
                | TraceColumn::TotalTokens
                | TraceColumn::PartialCount => {
                    let col = acc.cols[col_kind as usize]
                        .ok_or_else(|| QueryError::internal("missing integer column accessor"))?;
                    if col.is_null(row) {
                        builder.push_i64(None, cap)?;
                    } else {
                        let val = read_i64_at(col, row)
                            .ok_or_else(|| QueryError::internal("integer column type mismatch"))?;
                        builder.push_i64(Some(val), cap)?;
                    }
                }
                TraceColumn::CostTotal => {
                    let col = acc.cols[col_kind as usize]
                        .ok_or_else(|| QueryError::internal("missing cost_total accessor"))?;
                    if col.is_null(row) {
                        builder.push_f64(None, cap)?;
                    } else {
                        let val = read_f64_at(col, row).ok_or_else(|| {
                            QueryError::internal("cost_total column type mismatch")
                        })?;
                        builder.push_f64(Some(usd_from_units(usd_units(val))), cap)?;
                    }
                }
                TraceColumn::Tags | TraceColumn::Models | TraceColumn::Prompts => {
                    let col = acc.cols[col_kind as usize]
                        .ok_or_else(|| QueryError::internal("missing list column accessor"))?;
                    builder.push_list_row_from_col(col, row, cap, &mut scratch.strs)?;
                }
                TraceColumn::Metadata => {
                    let col = acc.cols[col_kind as usize]
                        .ok_or_else(|| QueryError::internal("missing metadata column accessor"))?;
                    builder.push_map_row_from_col(col, row, cap, &mut scratch.map)?;
                }
            }
        }
        self.row_count += 1;
        self.builders_bytes = self.builders.iter().map(ColBuilder::memory_bytes).sum();
        Ok(())
    }

    fn flush_pending(&mut self) -> Result<(), QueryError> {
        let Some(id) = self.pending_id.take() else {
            return Ok(());
        };
        let start_slot = self.slot_of[TraceColumn::StartTime as usize]
            .ok_or_else(|| QueryError::internal("missing start_time slot in SortedTraceMerger"))?;
        let Some(Acc::I64(start_time)) = self.pending_acc.slots[start_slot] else {
            self.pending_acc.reset();
            self.pending_size = 0;
            return Err(QueryError::internal(
                "missing pending start_time in SortedTraceMerger",
            ));
        };

        if self.bounds.contains(start_time) {
            let cap = self.initial_cap;
            let error_slot = self.slot_of[TraceColumn::ErrorCount as usize];
            let status_slot = self.slot_of[TraceColumn::Status as usize];

            for (&col_kind, builder) in self.output_cols.iter().zip(self.builders.iter_mut()) {
                if col_kind == TraceColumn::Status {
                    let errors = error_slot
                        .and_then(|s| self.pending_acc.slots[s].as_ref())
                        .and_then(|a| match a {
                            Acc::I64(v) => Some(*v),
                            _ => None,
                        })
                        .unwrap_or(0);
                    if errors > 0 {
                        builder.push_str(Some(SpanStatus::Error.as_str()), cap)?;
                    } else if let Some(Acc::RankedStr(r)) =
                        status_slot.and_then(|s| self.pending_acc.slots[s].as_ref())
                    {
                        builder.push_str(Some(r.value.as_str()), cap)?;
                    } else {
                        builder.push_str(Some(SpanStatus::Unset.as_str()), cap)?;
                    }
                    continue;
                }

                let slot_idx = self.slot_of[col_kind as usize].ok_or_else(|| {
                    QueryError::internal(format!("missing slot for {}", col_kind.name()))
                })?;
                let slot = &self.pending_acc.slots[slot_idx];
                match col_kind {
                    TraceColumn::TraceId => {
                        let Some(Acc::Fixed16(tid)) = slot else {
                            return Err(QueryError::internal("missing trace_id in merger"));
                        };
                        builder.push_fixed16(*tid, cap)?;
                    }
                    TraceColumn::ProjectId
                    | TraceColumn::Name
                    | TraceColumn::SessionId
                    | TraceColumn::UserId
                    | TraceColumn::Environment
                    | TraceColumn::Release
                    | TraceColumn::InputPreview
                    | TraceColumn::OutputPreview => match slot {
                        Some(Acc::RankedStr(r)) => {
                            builder.push_str(Some(r.value.as_str()), cap)?;
                        }
                        _ => builder.push_str(None, cap)?,
                    },
                    TraceColumn::RootSpanId => match slot {
                        Some(Acc::RankedFixed8(r)) => builder.push_fixed8(Some(r.value), cap)?,
                        _ => builder.push_fixed8(None, cap)?,
                    },
                    TraceColumn::HasRoot => {
                        builder.push_bool(matches!(slot, Some(Acc::Bool(true))))?;
                    }
                    TraceColumn::StartTime | TraceColumn::EndTime | TraceColumn::LastIngestTime => {
                        match slot {
                            Some(Acc::I64(v)) => builder.push_ts(Some(*v), cap)?,
                            _ => builder.push_ts(None, cap)?,
                        }
                    }
                    TraceColumn::SpanCount
                    | TraceColumn::ErrorCount
                    | TraceColumn::LlmCount
                    | TraceColumn::InputTokens
                    | TraceColumn::OutputTokens
                    | TraceColumn::CacheReadTokens
                    | TraceColumn::CacheWriteTokens
                    | TraceColumn::ReasoningTokens
                    | TraceColumn::TotalTokens
                    | TraceColumn::PartialCount => match slot {
                        Some(Acc::I64(v)) => builder.push_i64(Some(*v), cap)?,
                        _ => builder.push_i64(None, cap)?,
                    },
                    TraceColumn::CostTotal => match slot {
                        Some(Acc::Usd(units)) => {
                            builder.push_f64(Some(usd_from_units(*units)), cap)?;
                        }
                        _ => builder.push_f64(None, cap)?,
                    },
                    TraceColumn::Tags | TraceColumn::Models | TraceColumn::Prompts => {
                        let set = match slot {
                            Some(Acc::StrSet(set)) => Some(set),
                            _ => None,
                        };
                        builder.push_list_row_from_set(set, cap)?;
                    }
                    TraceColumn::Metadata => {
                        let map = match slot {
                            Some(Acc::StrMap(map)) => Some(map),
                            _ => None,
                        };
                        builder.push_map_row_from_map(map, cap)?;
                    }
                    TraceColumn::Status => unreachable!("handled above"),
                }
            }
            self.row_count += 1;
            self.builders_bytes = self.builders.iter().map(ColBuilder::memory_bytes).sum();
        }

        self.last_flushed_id = Some(id);
        self.pending_acc.reset();
        self.pending_size = 0;
        Ok(())
    }

    fn consume_batch_chunk(
        &mut self,
        partials: &Batch,
        offset: &mut usize,
        end: usize,
        mut chunk_limit: Option<ChunkBudget<'_, '_>>,
    ) -> Result<bool, QueryError> {
        let acc = BatchAccessors::resolve(partials, &self.input_cols)?;
        let mut scratch = FastScratch::new();

        while *offset < end {
            if let Some(ref cb) = chunk_limit
                && cb.cancel.is_cancelled()
            {
                return Err(QueryError::Cancelled);
            }
            let run_id = acc.read_trace_id(*offset)?;
            let mut run_end = *offset + 1;
            if let Some(ids) = acc.flat_trace_ids {
                while run_end < end && ids[run_end] == run_id {
                    run_end += 1;
                }
            } else {
                while run_end < end && read_fixed16_at(acc.trace_id_col, run_end) == Some(run_id) {
                    run_end += 1;
                }
            }

            if let Some(prev_id) = self.pending_id
                && prev_id != run_id
            {
                self.flush_pending()?;
            }

            if self.pending_id.is_none() {
                if let Some(prev_flushed) = self.last_flushed_id
                    && run_id <= prev_flushed
                {
                    return Err(QueryError::internal(
                        "unsorted trace_id in SortedTraceMerger",
                    ));
                }
                if let Some(ref cb) = chunk_limit
                    && self.row_count > 0
                    && (self.size() >= cb.budget_bytes || self.row_count >= cb.max_traces)
                {
                    return Ok(true);
                }
            }

            if self.pending_id.is_none() && run_end == *offset + 1 && run_end < end {
                let start_time = acc.read_start_time(*offset)?;
                let has_root = acc.read_has_root(*offset)?;
                if self.bounds.contains(start_time) {
                    self.push_single_row(
                        &acc,
                        *offset,
                        run_id,
                        start_time,
                        has_root,
                        &mut scratch,
                    )?;
                }
                self.last_flushed_id = Some(run_id);
            } else {
                if self.pending_id.is_none() {
                    self.pending_id = Some(run_id);
                    self.pending_size = self.input_cols.len() * size_of::<Option<Acc>>();
                }
                for row in *offset..run_end {
                    self.fold_pending_row(&acc, row)?;
                }
                if run_end < end {
                    self.flush_pending()?;
                }
            }

            *offset = run_end;

            if let Some(ref mut cb) = chunk_limit
                && self.size().abs_diff(cb.merger_res.size()) >= cb.reconcile_threshold
            {
                reconcile_res(Some(cb.merger_res), 0, self.size())?;
            }
        }

        Ok(false)
    }

    /// Folds `trace_id`-sorted rows in `start..end` of `partials` (`Selection::All`).
    #[cfg(test)]
    pub(crate) fn push_range(
        &mut self,
        partials: &Batch,
        start: usize,
        end: usize,
    ) -> Result<(), QueryError> {
        if start >= end || partials.is_empty() {
            return Ok(());
        }
        if end > partials.raw_len() {
            return Err(ColumnError::InvalidBatch {
                reason: "push_range requires valid start..end bounds",
            }
            .into());
        }
        let mut offset = start;
        let _ = self.consume_batch_chunk(partials, &mut offset, end, None)?;
        Ok(())
    }

    fn take_batch(&mut self) -> Result<Batch, QueryError> {
        let row_count = self.row_count;
        if row_count == 0 {
            return Ok(Batch::empty(Arc::clone(&self.output_schema)));
        }
        let mut columns = Vec::with_capacity(self.builders.len());
        for builder in &mut self.builders {
            columns.push(builder.take_column()?);
        }
        self.row_count = 0;
        self.builders_bytes = 0;
        Ok(Batch::try_new_all(
            Arc::clone(&self.output_schema),
            columns,
            row_count,
        )?)
    }

    /// Flushes any trailing pending trace and returns the finalized `Batch`.
    #[cfg(test)]
    pub(crate) fn finish(mut self) -> Result<Batch, QueryError> {
        self.flush_pending()?;
        self.take_batch()
    }
}

// ---------------------------------------------------------------------------
// Helpers: pruning, bounds, filter analysis, column readers
// ---------------------------------------------------------------------------

fn padded_bounds(bounds: TimeBounds, lookback: i64) -> TimeBounds {
    if bounds.min.is_none() && bounds.max.is_none() {
        return TimeBounds::open();
    }
    TimeBounds {
        min: bounds.min.map(|a| a.saturating_sub(lookback)),
        max: bounds.max.map(|b| b.saturating_add(lookback)),
    }
}

fn widening_slices_ordered(a: i64, b: i64, descending: bool) -> Vec<TimeBounds> {
    let mut out = Vec::with_capacity(5);
    if descending {
        let c1 = b.saturating_sub(MIN15);
        let c2 = b.saturating_sub(HOUR1);
        let c3 = b.saturating_sub(HOUR6);
        let c4 = b.saturating_sub(HOUR24);
        let raw: [(i64, Option<i64>); 5] = [
            (c1, Some(b)),
            (c2, c1.checked_sub(1)),
            (c3, c2.checked_sub(1)),
            (c4, c3.checked_sub(1)),
            (a, c4.checked_sub(1)),
        ];
        for (lo, hi_opt) in raw {
            let Some(hi) = hi_opt else { break };
            let lo = lo.max(a);
            let hi = hi.min(b);
            if lo > hi {
                break;
            }
            out.push(TimeBounds {
                min: Some(lo),
                max: Some(hi),
            });
        }
    } else {
        let c1 = a.saturating_add(MIN15);
        let c2 = a.saturating_add(HOUR1);
        let c3 = a.saturating_add(HOUR6);
        let c4 = a.saturating_add(HOUR24);
        let raw: [(Option<i64>, i64); 5] = [
            (Some(a), c1),
            (c1.checked_add(1), c2),
            (c2.checked_add(1), c3),
            (c3.checked_add(1), c4),
            (c4.checked_add(1), b),
        ];
        for (lo_opt, hi) in raw {
            let Some(lo) = lo_opt else { break };
            let lo = lo.max(a);
            let hi = hi.min(b);
            if lo > hi {
                break;
            }
            out.push(TimeBounds {
                min: Some(lo),
                max: Some(hi),
            });
        }
    }
    out
}

fn prune_trace_files(
    files: &[Arc<FileMeta>],
    padded: TimeBounds,
    around_ns: Option<i64>,
) -> Vec<Arc<FileMeta>> {
    let day_start = padded
        .min
        .and_then(day_of_ns)
        .unwrap_or(NaiveDate::MIN)
        .pred_opt()
        .unwrap_or(NaiveDate::MIN);
    let day_end = padded
        .max
        .and_then(day_of_ns)
        .unwrap_or(NaiveDate::MAX)
        .succ_opt()
        .unwrap_or(NaiveDate::MAX);
    let (day_start, day_end) = if day_start > day_end {
        (NaiveDate::MIN, NaiveDate::MAX)
    } else {
        (day_start, day_end)
    };

    let around_window = around_ns.map(|t| (t.saturating_sub(DAY_NS), t.saturating_add(DAY_NS)));

    files
        .iter()
        .filter(|file| {
            if file.rows == 0 {
                return false;
            }
            if file.day < day_start || file.day > day_end {
                return false;
            }
            if let Some(min) = padded.min
                && file.max_time < min
            {
                return false;
            }
            if let Some(max) = padded.max
                && file.min_time > max
            {
                return false;
            }
            if let Some((lo, hi)) = around_window
                && (file.max_time < lo || file.min_time > hi)
            {
                return false;
            }
            true
        })
        .cloned()
        .collect()
}

fn select_mem_batches(
    snapshot: &MemSnapshot,
    project: ProjectId,
    padded: TimeBounds,
) -> Vec<MemBatch> {
    let mut selected = Vec::new();
    for (key, batches) in &snapshot.partitions {
        if key.project != project {
            continue;
        }
        for batch in batches {
            if let Some(min) = padded.min
                && batch.max_time < min
            {
                continue;
            }
            if let Some(max) = padded.max
                && batch.min_time > max
            {
                continue;
            }
            selected.push(batch.clone());
        }
    }
    selected
}

fn build_partial_filters(
    schema: &Schema,
    padded: TimeBounds,
    trace_ids: Option<&BTreeSet<[u8; 16]>>,
) -> Result<Vec<Expr>, QueryError> {
    let mut exprs = Vec::new();
    let start_idx = schema
        .index_of(traces::START_TIME)
        .ok_or_else(|| QueryError::internal("traces schema missing start_time"))?;
    let start_col = Expr::Column {
        index: start_idx,
        name: traces::START_TIME.to_owned(),
        data_type: DataType::timestamp_utc(),
    };
    if let Some(min) = padded.min {
        exprs.push(Expr::Binary {
            left: Box::new(start_col.clone()),
            op: BinaryOp::GtEq,
            right: Box::new(Expr::Literal(ScalarValue::TimestampNs {
                value: min,
                utc: true,
            })),
            data_type: DataType::Bool,
        });
    }
    if let Some(max) = padded.max {
        exprs.push(Expr::Binary {
            left: Box::new(start_col),
            op: BinaryOp::LtEq,
            right: Box::new(Expr::Literal(ScalarValue::TimestampNs {
                value: max,
                utc: true,
            })),
            data_type: DataType::Bool,
        });
    }
    if let Some(ids) = trace_ids {
        let trace_idx = schema
            .index_of(traces::TRACE_ID)
            .ok_or_else(|| QueryError::internal("traces schema missing trace_id"))?;
        let trace_col = Expr::Column {
            index: trace_idx,
            name: traces::TRACE_ID.to_owned(),
            data_type: DataType::FixedBytes16,
        };
        if ids.is_empty() {
            exprs.push(Expr::Literal(ScalarValue::Bool(false)));
        } else if ids.len() == 1
            && let Some(only) = ids.iter().next()
        {
            exprs.push(Expr::Binary {
                left: Box::new(trace_col),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Literal(ScalarValue::FixedBytes16(*only))),
                data_type: DataType::Bool,
            });
        } else {
            let list = ids
                .iter()
                .map(|id| Expr::Literal(ScalarValue::FixedBytes16(*id)))
                .collect();
            exprs.push(Expr::InList {
                expr: Box::new(trace_col),
                list,
                negated: false,
                redacted: false,
            });
        }
    }
    Ok(exprs)
}

fn lookup_trace_ids_in_filters(filters: &[Expr]) -> Option<BTreeSet<[u8; 16]>> {
    let mut found: Option<BTreeSet<[u8; 16]>> = None;
    for filter in filters {
        if let Some(ids) = conjunct_trace_ids(filter) {
            found = Some(match found {
                None => ids,
                Some(prev) => prev.intersection(&ids).copied().collect(),
            });
        }
    }
    found
}

fn conjunct_trace_ids(expr: &Expr) -> Option<BTreeSet<[u8; 16]>> {
    match expr {
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
            ..
        } => match (conjunct_trace_ids(left), conjunct_trace_ids(right)) {
            (Some(l), Some(r)) => Some(l.intersection(&r).copied().collect()),
            (Some(ids), None) | (None, Some(ids)) => Some(ids),
            (None, None) => None,
        },
        Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
            ..
        } => {
            let lit = match (is_trace_id_col(left), is_trace_id_col(right)) {
                (true, false) => right,
                (false, true) => left,
                _ => return None,
            };
            let id = expr_fixed16(lit)?;
            Some(std::iter::once(id).collect())
        }
        Expr::InList {
            expr,
            list,
            negated: false,
            ..
        } if is_trace_id_col(expr) => {
            let mut ids = BTreeSet::new();
            for item in list {
                ids.insert(expr_fixed16(item)?);
            }
            Some(ids)
        }
        _ => None,
    }
}

fn is_trace_id_col(expr: &Expr) -> bool {
    matches!(expr, Expr::Column { name, .. } if name == traces::TRACE_ID)
}

fn expr_fixed16(expr: &Expr) -> Option<[u8; 16]> {
    match expr {
        Expr::Literal(ScalarValue::FixedBytes16(b)) => Some(*b),
        Expr::Literal(ScalarValue::Binary(b)) if b.len() == 16 => b.as_slice().try_into().ok(),
        Expr::Cast {
            expr,
            target: DataType::FixedBytes16,
            ..
        } => expr_fixed16(expr),
        _ => None,
    }
}

fn requested_col_names(
    schema: &Schema,
    projection: Option<&[usize]>,
) -> Result<Vec<String>, QueryError> {
    match projection {
        None => Ok(schema.fields().iter().map(|f| f.name.clone()).collect()),
        Some(indices) => {
            let mut out = Vec::with_capacity(indices.len());
            for &idx in indices {
                let field = schema.fields().get(idx).ok_or(ColumnError::InvalidBatch {
                    reason: "projection index out of bounds",
                })?;
                out.push(field.name.clone());
            }
            Ok(out)
        }
    }
}

fn filter_col_names(schema: &Schema, filters: &[Expr]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for filter in filters {
        filter.referenced_columns(&mut set);
    }
    set.into_iter()
        .filter_map(|idx| schema.fields().get(idx).map(|f| f.name.clone()))
        .collect()
}

fn str_refs(names: &[String]) -> Vec<&str> {
    names.iter().map(String::as_str).collect()
}

fn indices_of_names(schema: &Schema, names: &[&str]) -> Result<Vec<usize>, QueryError> {
    names
        .iter()
        .map(|name| {
            schema
                .index_of(name)
                .ok_or_else(|| QueryError::internal(format!("column {name} missing from schema")))
        })
        .collect()
}

fn for_each_active_row(
    batch: &Batch,
    mut f: impl FnMut(usize) -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    let raw_len = batch.raw_len();
    match batch.selection() {
        Selection::All => {
            for row in 0..raw_len {
                f(row)?;
            }
        }
        Selection::Mask(mask) => {
            for row in mask.iter_ones() {
                f(row)?;
            }
        }
        Selection::Indices(indices) => {
            for &row in indices {
                f(row as usize)?;
            }
        }
    }
    Ok(())
}

fn read_i64_at(col: &Column, row: usize) -> Option<i64> {
    match col {
        Column::Flat(f) => {
            if f.is_null(row) {
                return None;
            }
            match f.data() {
                FlatData::I64(v) => v.get(row).copied(),
                _ => None,
            }
        }
        Column::Const { value, len } => {
            if row >= *len {
                return None;
            }
            match value {
                ScalarValue::I64(v) => Some(*v),
                _ => None,
            }
        }
        Column::Dict(d) => {
            if d.is_null(row) {
                return None;
            }
            let code = *d.codes().get(row)? as usize;
            if d.values().is_null(code) {
                return None;
            }
            match d.values().data() {
                FlatData::I64(v) => v.get(code).copied(),
                _ => None,
            }
        }
        Column::Rle(r) => {
            if row >= r.len() {
                return None;
            }
            let phys = r.run_ends().partition_point(|&e| (e as usize) <= row);
            if r.values().is_null(phys) {
                return None;
            }
            match r.values().data() {
                FlatData::I64(v) => v.get(phys).copied(),
                _ => None,
            }
        }
    }
}

fn read_ts_at(col: &Column, row: usize) -> Option<i64> {
    match col {
        Column::Flat(f) => {
            if f.is_null(row) {
                return None;
            }
            match f.data() {
                FlatData::TimestampNs { values, .. } => values.get(row).copied(),
                FlatData::I64(v) => v.get(row).copied(),
                _ => None,
            }
        }
        Column::Const { value, len } => {
            if row >= *len {
                return None;
            }
            match value {
                ScalarValue::TimestampNs { value, .. } => Some(*value),
                ScalarValue::I64(v) => Some(*v),
                _ => None,
            }
        }
        Column::Dict(d) => {
            if d.is_null(row) {
                return None;
            }
            let code = *d.codes().get(row)? as usize;
            if d.values().is_null(code) {
                return None;
            }
            match d.values().data() {
                FlatData::TimestampNs { values, .. } => values.get(code).copied(),
                FlatData::I64(v) => v.get(code).copied(),
                _ => None,
            }
        }
        Column::Rle(r) => {
            if row >= r.len() {
                return None;
            }
            let phys = r.run_ends().partition_point(|&e| (e as usize) <= row);
            if r.values().is_null(phys) {
                return None;
            }
            match r.values().data() {
                FlatData::TimestampNs { values, .. } => values.get(phys).copied(),
                FlatData::I64(v) => v.get(phys).copied(),
                _ => None,
            }
        }
    }
}

fn read_f64_at(col: &Column, row: usize) -> Option<f64> {
    match col {
        Column::Flat(f) => {
            if f.is_null(row) {
                return None;
            }
            match f.data() {
                FlatData::F64(v) => v.get(row).copied(),
                _ => None,
            }
        }
        Column::Const { value, len } => {
            if row >= *len {
                return None;
            }
            match value {
                ScalarValue::F64(v) => Some(*v),
                _ => None,
            }
        }
        Column::Dict(d) => {
            if d.is_null(row) {
                return None;
            }
            let code = *d.codes().get(row)? as usize;
            if d.values().is_null(code) {
                return None;
            }
            match d.values().data() {
                FlatData::F64(v) => v.get(code).copied(),
                _ => None,
            }
        }
        Column::Rle(r) => {
            if row >= r.len() {
                return None;
            }
            let phys = r.run_ends().partition_point(|&e| (e as usize) <= row);
            if r.values().is_null(phys) {
                return None;
            }
            match r.values().data() {
                FlatData::F64(v) => v.get(phys).copied(),
                _ => None,
            }
        }
    }
}

fn read_fixed8_at(col: &Column, row: usize) -> Option<[u8; 8]> {
    match col {
        Column::Flat(f) => {
            if f.is_null(row) {
                return None;
            }
            match f.data() {
                FlatData::FixedBytes8(v) => v.get(row).copied(),
                _ => None,
            }
        }
        Column::Const { value, len } => {
            if row >= *len {
                return None;
            }
            match value {
                ScalarValue::FixedBytes8(b) => Some(*b),
                _ => None,
            }
        }
        Column::Dict(d) => {
            if d.is_null(row) {
                return None;
            }
            let code = *d.codes().get(row)? as usize;
            if d.values().is_null(code) {
                return None;
            }
            match d.values().data() {
                FlatData::FixedBytes8(v) => v.get(code).copied(),
                _ => None,
            }
        }
        Column::Rle(r) => {
            if row >= r.len() {
                return None;
            }
            let phys = r.run_ends().partition_point(|&e| (e as usize) <= row);
            if r.values().is_null(phys) {
                return None;
            }
            match r.values().data() {
                FlatData::FixedBytes8(v) => v.get(phys).copied(),
                _ => None,
            }
        }
    }
}

fn visit_flat_str_list<'a>(
    flat: &'a FlatColumn,
    idx: usize,
    mut f: impl FnMut(&'a str),
) -> Result<bool, QueryError> {
    if idx >= flat.len() {
        return Err(QueryError::internal("string list row out of bounds"));
    }
    match flat.data() {
        FlatData::List {
            offsets, values, ..
        } => {
            let start = *offsets
                .get(idx)
                .ok_or_else(|| QueryError::internal("string list start offset out of bounds"))?
                as usize;
            let end = *offsets
                .get(idx + 1)
                .ok_or_else(|| QueryError::internal("string list end offset out of bounds"))?
                as usize;
            if let Column::Flat(vf) = values.as_ref()
                && vf.nulls().is_none()
                && let FlatData::Utf8(u) = vf.data()
            {
                for i in start..end {
                    let s = u.get(i).ok_or_else(|| {
                        QueryError::internal("string list item out of bounds or invalid utf8")
                    })?;
                    f(s);
                }
            } else {
                for i in start..end {
                    if i >= values.len() {
                        return Err(QueryError::internal("string list item index out of bounds"));
                    }
                    if !values.is_null(i) {
                        let s = read_str_at(values, i).ok_or_else(|| {
                            QueryError::internal("string list item type mismatch")
                        })?;
                        f(s);
                    }
                }
            }
            Ok(true)
        }
        _ => Err(QueryError::internal("string list column type mismatch")),
    }
}

fn visit_str_list<'a>(
    col: &'a Column,
    row: usize,
    mut f: impl FnMut(&'a str),
) -> Result<bool, QueryError> {
    if row >= col.len() {
        return Err(QueryError::internal("string list row out of bounds"));
    }
    if col.is_null(row) {
        return Ok(false);
    }
    match col {
        Column::Flat(flat) => visit_flat_str_list(flat, row, f),
        Column::Const { value, .. } => match value {
            ScalarValue::List { values, .. } => {
                for v in values {
                    match v {
                        ScalarValue::Utf8(s) => f(s.as_str()),
                        ScalarValue::Null(_) => {}
                        _ => {
                            return Err(QueryError::internal("string list item type mismatch"));
                        }
                    }
                }
                Ok(true)
            }
            _ => Err(QueryError::internal("string list column type mismatch")),
        },
        Column::Dict(d) => {
            let code = *d
                .codes()
                .get(row)
                .ok_or_else(|| QueryError::internal("string list dict code out of bounds"))?
                as usize;
            visit_flat_str_list(d.values(), code, f)
        }
        Column::Rle(r) => {
            let phys = r.run_ends().partition_point(|&e| (e as usize) <= row);
            visit_flat_str_list(r.values(), phys, f)
        }
    }
}

fn visit_flat_str_map<'a>(
    flat: &'a FlatColumn,
    idx: usize,
    mut f: impl FnMut(&'a str, &'a str),
) -> Result<bool, QueryError> {
    if idx >= flat.len() {
        return Err(QueryError::internal("metadata map row out of bounds"));
    }
    match flat.data() {
        FlatData::MapUtf8(m) => {
            let offsets = m.offsets();
            let start = *offsets
                .get(idx)
                .ok_or_else(|| QueryError::internal("metadata map start offset out of bounds"))?
                as usize;
            let end = *offsets
                .get(idx + 1)
                .ok_or_else(|| QueryError::internal("metadata map end offset out of bounds"))?
                as usize;
            let keys = m.keys();
            let values = m.values();
            let val_nulls = m.value_nulls();
            for i in start..end {
                if val_nulls.is_some_and(|bm| !bm.get(i)) {
                    continue;
                }
                let k = keys.get(i).ok_or_else(|| {
                    QueryError::internal("metadata map key out of bounds or invalid utf8")
                })?;
                let v = values.get(i).ok_or_else(|| {
                    QueryError::internal("metadata map value out of bounds or invalid utf8")
                })?;
                f(k, v);
            }
            Ok(true)
        }
        _ => Err(QueryError::internal("metadata map column type mismatch")),
    }
}

fn visit_str_map<'a>(
    col: &'a Column,
    row: usize,
    mut f: impl FnMut(&'a str, &'a str),
) -> Result<bool, QueryError> {
    if row >= col.len() {
        return Err(QueryError::internal("metadata map row out of bounds"));
    }
    if col.is_null(row) {
        return Ok(false);
    }
    match col {
        Column::Flat(flat) => visit_flat_str_map(flat, row, f),
        Column::Const { value, .. } => match value {
            ScalarValue::MapUtf8(entries) => {
                for (k, v) in entries {
                    if let Some(val) = v {
                        f(k.as_str(), val.as_str());
                    }
                }
                Ok(true)
            }
            _ => Err(QueryError::internal("metadata map column type mismatch")),
        },
        Column::Dict(d) => {
            let code = *d
                .codes()
                .get(row)
                .ok_or_else(|| QueryError::internal("metadata map dict code out of bounds"))?
                as usize;
            visit_flat_str_map(d.values(), code, f)
        }
        Column::Rle(r) => {
            let phys = r.run_ends().partition_point(|&e| (e as usize) <= row);
            visit_flat_str_map(r.values(), phys, f)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cetra_column::{DictColumn, Field, GlobalPool, RleColumn};
    use cetra_core::schema::traces_schema;
    use proptest::prelude::*;

    struct VecBatchesStream {
        batches: VecDeque<Batch>,
    }

    impl PartitionStream for VecBatchesStream {
        fn next_batch(
            &mut self,
            _cancel: &CancelToken,
            res: Option<&mut Reservation>,
        ) -> Result<Option<Batch>, QueryError> {
            let Some(batch) = self.batches.pop_front() else {
                return Ok(None);
            };
            if let Some(r) = res {
                r.try_grow(batch.memory_bytes())
                    .map_err(|_| QueryError::TooLarge)?;
            }
            Ok(Some(batch))
        }
    }

    /// Simple `BTreeMap`-backed reference oracle for verifying `SortedTraceMerger` bit-for-bit.
    struct OracleTraceMerger {
        input_cols: Vec<TraceColumn>,
        output_cols: Vec<TraceColumn>,
        slot_of: [Option<usize>; TraceColumn::COUNT],
        output_schema: Arc<Schema>,
        traces: BTreeMap<[u8; 16], TraceAcc>,
    }

    impl OracleTraceMerger {
        fn new(columns: &MergeColumns, full_schema: &Schema) -> Result<Self, QueryError> {
            let input_names = columns.input();
            let output_names = columns.output();
            let mut input_cols = Vec::with_capacity(input_names.len());
            let mut slot_of = [None; TraceColumn::COUNT];
            for (slot_idx, name) in input_names.iter().enumerate() {
                let col = TraceColumn::from_name(name)
                    .ok_or_else(|| QueryError::internal(format!("unknown trace column {name}")))?;
                slot_of[col as usize] = Some(slot_idx);
                input_cols.push(col);
            }
            let mut output_cols = Vec::with_capacity(output_names.len());
            for name in &output_names {
                let col = TraceColumn::from_name(name)
                    .ok_or_else(|| QueryError::internal(format!("unknown trace column {name}")))?;
                output_cols.push(col);
            }
            let output_indices = indices_of_names(full_schema, &output_names)?;
            let output_schema = Arc::new(full_schema.project(&output_indices)?);
            Ok(Self {
                input_cols,
                output_cols,
                slot_of,
                output_schema,
                traces: BTreeMap::new(),
            })
        }

        fn push_batch(&mut self, partials: &Batch) -> Result<(), QueryError> {
            if partials.is_empty() {
                return Ok(());
            }
            let acc = BatchAccessors::resolve(partials, &self.input_cols)?;
            let slot_count = self.input_cols.len();
            for row in 0..partials.raw_len() {
                let start_time = acc.read_start_time(row)?;
                let root = acc.read_has_root(row)?;
                let tie = if acc.root_span_col.is_null(row) {
                    None
                } else {
                    Some(
                        read_fixed8_at(acc.root_span_col, row)
                            .ok_or_else(|| QueryError::internal("root_span_id mismatch"))?,
                    )
                };
                let trace_id = acc.read_trace_id(row)?;
                let ctx = RowCtx {
                    rank: Rank {
                        root: u8::from(!root),
                        start_time,
                        tie,
                    },
                    root,
                    preview: true,
                };
                let trace_acc = self
                    .traces
                    .entry(trace_id)
                    .or_insert_with(|| TraceAcc::new(slot_count));
                let mut dummy_size = 0usize;
                for (slot_idx, &col_kind) in self.input_cols.iter().enumerate() {
                    let col = acc.cols[col_kind as usize].unwrap();
                    trace_acc.update_from_col(
                        slot_idx,
                        col_kind,
                        col,
                        row,
                        &ctx,
                        &mut dummy_size,
                    )?;
                }
            }
            Ok(())
        }

        fn finish(self, bounds: TimeBounds) -> Result<Batch, QueryError> {
            let start_slot = self.slot_of[TraceColumn::StartTime as usize].unwrap();
            let rows: Vec<&TraceAcc> = self
                .traces
                .values()
                .filter(|acc| match acc.slots[start_slot] {
                    Some(Acc::I64(ts)) => bounds.contains(ts),
                    _ => false,
                })
                .collect();
            let row_count = rows.len();
            if row_count == 0 {
                return Ok(Batch::empty(self.output_schema));
            }
            let mut columns = Vec::with_capacity(self.output_cols.len());
            for &col_kind in &self.output_cols {
                columns.push(oracle_build_column(col_kind, &self.slot_of, &rows)?);
            }
            Ok(Batch::try_new_all(self.output_schema, columns, row_count)?)
        }
    }

    fn oracle_build_column(
        col_kind: TraceColumn,
        slot_of: &[Option<usize>; TraceColumn::COUNT],
        rows: &[&TraceAcc],
    ) -> Result<Column, QueryError> {
        let n = rows.len();
        if col_kind == TraceColumn::Status {
            let error_slot = slot_of[TraceColumn::ErrorCount as usize];
            let status_slot = slot_of[TraceColumn::Status as usize];
            let mut strs = Vec::with_capacity(n);
            for acc in rows {
                let errors = error_slot
                    .and_then(|s| acc.slots[s].as_ref())
                    .and_then(|a| match a {
                        Acc::I64(v) => Some(*v),
                        _ => None,
                    })
                    .unwrap_or(0);
                if errors > 0 {
                    strs.push(SpanStatus::Error.as_str());
                } else if let Some(Acc::RankedStr(r)) =
                    status_slot.and_then(|s| acc.slots[s].as_ref())
                {
                    strs.push(r.value.as_str());
                } else {
                    strs.push(SpanStatus::Unset.as_str());
                }
            }
            let data = Utf8Data::try_from_slices(strs)?;
            return Ok(Column::Flat(FlatColumn::try_new(
                FlatData::Utf8(data),
                None,
            )?));
        }

        let slot_idx = slot_of[col_kind as usize].unwrap();
        match col_kind {
            TraceColumn::TraceId => {
                let vals = rows
                    .iter()
                    .map(|acc| match acc.slots[slot_idx] {
                        Some(Acc::Fixed16(id)) => id,
                        _ => unreachable!(),
                    })
                    .collect();
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::FixedBytes16(vals),
                    None,
                )?))
            }
            TraceColumn::ProjectId
            | TraceColumn::Name
            | TraceColumn::SessionId
            | TraceColumn::UserId
            | TraceColumn::Environment
            | TraceColumn::Release
            | TraceColumn::InputPreview
            | TraceColumn::OutputPreview => {
                let mut nulls = Bitmap::new_ones(n);
                let mut vals = Vec::with_capacity(n);
                for (i, acc) in rows.iter().enumerate() {
                    match &acc.slots[slot_idx] {
                        Some(Acc::RankedStr(r)) => vals.push(r.value.as_str()),
                        _ => {
                            let _ = nulls.set(i, false);
                            vals.push("");
                        }
                    }
                }
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::Utf8(Utf8Data::try_from_slices(vals)?),
                    Some(nulls),
                )?))
            }
            TraceColumn::RootSpanId => {
                let mut nulls = Bitmap::new_ones(n);
                let mut vals = FixedBytes::<8>::with_capacity(n);
                for (i, acc) in rows.iter().enumerate() {
                    match &acc.slots[slot_idx] {
                        Some(Acc::RankedFixed8(r)) => vals.push(r.value),
                        _ => {
                            let _ = nulls.set(i, false);
                            vals.push([0u8; 8]);
                        }
                    }
                }
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::FixedBytes8(vals),
                    Some(nulls),
                )?))
            }
            TraceColumn::HasRoot => {
                let mut bm = Bitmap::new_zeroed(n);
                for (i, acc) in rows.iter().enumerate() {
                    if let Some(Acc::Bool(true)) = &acc.slots[slot_idx] {
                        let _ = bm.set(i, true);
                    }
                }
                Ok(Column::Flat(FlatColumn::try_new(FlatData::Bool(bm), None)?))
            }
            TraceColumn::StartTime | TraceColumn::EndTime | TraceColumn::LastIngestTime => {
                let mut nulls = Bitmap::new_ones(n);
                let mut vals = Vec::with_capacity(n);
                for (i, acc) in rows.iter().enumerate() {
                    match &acc.slots[slot_idx] {
                        Some(Acc::I64(v)) => vals.push(*v),
                        _ => {
                            let _ = nulls.set(i, false);
                            vals.push(0);
                        }
                    }
                }
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::TimestampNs {
                        values: vals,
                        utc: true,
                    },
                    Some(nulls),
                )?))
            }
            TraceColumn::SpanCount
            | TraceColumn::ErrorCount
            | TraceColumn::LlmCount
            | TraceColumn::InputTokens
            | TraceColumn::OutputTokens
            | TraceColumn::CacheReadTokens
            | TraceColumn::CacheWriteTokens
            | TraceColumn::ReasoningTokens
            | TraceColumn::TotalTokens
            | TraceColumn::PartialCount => {
                let mut nulls = Bitmap::new_ones(n);
                let mut vals = Vec::with_capacity(n);
                for (i, acc) in rows.iter().enumerate() {
                    match &acc.slots[slot_idx] {
                        Some(Acc::I64(v)) => vals.push(*v),
                        _ => {
                            let _ = nulls.set(i, false);
                            vals.push(0);
                        }
                    }
                }
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::I64(vals),
                    Some(nulls),
                )?))
            }
            TraceColumn::CostTotal => {
                let mut nulls = Bitmap::new_ones(n);
                let mut vals = Vec::with_capacity(n);
                for (i, acc) in rows.iter().enumerate() {
                    match &acc.slots[slot_idx] {
                        Some(Acc::Usd(u)) => vals.push(usd_from_units(*u)),
                        _ => {
                            let _ = nulls.set(i, false);
                            vals.push(0.0);
                        }
                    }
                }
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::F64(vals),
                    Some(nulls),
                )?))
            }
            TraceColumn::Tags | TraceColumn::Models | TraceColumn::Prompts => {
                let mut offsets = Vec::with_capacity(n + 1);
                offsets.push(0u32);
                let mut items: Vec<&str> = Vec::new();
                for acc in rows {
                    if let Some(Acc::StrSet(set)) = &acc.slots[slot_idx] {
                        for s in set {
                            items.push(s.as_str());
                        }
                    }
                    offsets.push(items.len() as u32);
                }
                let child =
                    FlatColumn::try_new(FlatData::Utf8(Utf8Data::try_from_slices(items)?), None)?;
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::List {
                        item_type: DataType::Utf8,
                        offsets,
                        values: Box::new(Column::Flat(child)),
                    },
                    None,
                )?))
            }
            TraceColumn::Metadata => {
                let mut offsets = Vec::with_capacity(n + 1);
                offsets.push(0u32);
                let mut keys = Vec::new();
                let mut vals = Vec::new();
                for acc in rows {
                    if let Some(Acc::StrMap(map)) = &acc.slots[slot_idx] {
                        for (k, r) in map {
                            keys.push(k.as_str());
                            vals.push(r.value.as_str());
                        }
                    }
                    offsets.push(keys.len() as u32);
                }
                let map_data = MapData::try_new(
                    offsets,
                    Utf8Data::try_from_slices(keys)?,
                    Utf8Data::try_from_slices(vals)?,
                    None,
                )?;
                Ok(Column::Flat(FlatColumn::try_new(
                    FlatData::MapUtf8(Box::new(map_data)),
                    None,
                )?))
            }
            TraceColumn::Status => unreachable!(),
        }
    }

    const ALL_TRACE_COLUMNS: [TraceColumn; TraceColumn::COUNT] = [
        TraceColumn::ProjectId,
        TraceColumn::TraceId,
        TraceColumn::StartTime,
        TraceColumn::EndTime,
        TraceColumn::Name,
        TraceColumn::RootSpanId,
        TraceColumn::HasRoot,
        TraceColumn::Status,
        TraceColumn::SessionId,
        TraceColumn::UserId,
        TraceColumn::Environment,
        TraceColumn::Release,
        TraceColumn::Tags,
        TraceColumn::Metadata,
        TraceColumn::InputPreview,
        TraceColumn::OutputPreview,
        TraceColumn::SpanCount,
        TraceColumn::ErrorCount,
        TraceColumn::LlmCount,
        TraceColumn::InputTokens,
        TraceColumn::OutputTokens,
        TraceColumn::CacheReadTokens,
        TraceColumn::CacheWriteTokens,
        TraceColumn::ReasoningTokens,
        TraceColumn::TotalTokens,
        TraceColumn::CostTotal,
        TraceColumn::Models,
        TraceColumn::Prompts,
        TraceColumn::LastIngestTime,
        TraceColumn::PartialCount,
    ];

    fn make_minimal_partial_batch(schema: &Arc<Schema>, rows: &[([u8; 16], i64)]) -> Batch {
        let mut trace_ids = Vec::with_capacity(rows.len());
        let mut starts = Vec::with_capacity(rows.len());
        let mut has_roots = Bitmap::new_zeroed(rows.len());
        let mut root_span_ids = Vec::with_capacity(rows.len());
        for (i, &(tid, ts)) in rows.iter().enumerate() {
            trace_ids.push(tid);
            starts.push(ts);
            let _ = has_roots.set(i, false);
            root_span_ids.push([0u8; 8]);
        }
        Batch::try_new_all(
            Arc::clone(schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(FlatData::FixedBytes16(FixedBytes::from(trace_ids)), None)
                        .unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::TimestampNs {
                            values: starts,
                            utc: true,
                        },
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(FlatColumn::try_new(FlatData::Bool(has_roots), None).unwrap()),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::FixedBytes8(FixedBytes::from(root_span_ids)),
                        Some(Bitmap::new_zeroed(rows.len())),
                    )
                    .unwrap(),
                ),
            ],
            rows.len(),
        )
        .unwrap()
    }

    fn tid(n: u32) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[12..16].copy_from_slice(&n.to_be_bytes());
        out
    }

    fn sid(n: u32) -> [u8; 8] {
        let mut out = [0u8; 8];
        out[4..8].copy_from_slice(&n.to_be_bytes());
        out
    }

    fn assert_batches_bit_identical(actual: &Batch, expected: &Batch) {
        assert_eq!(actual.schema(), expected.schema(), "schema mismatch");
        assert_eq!(actual.num_rows(), expected.num_rows(), "row count mismatch");
        for (col_idx, field) in actual.schema().fields().iter().enumerate() {
            let ac = actual.column(col_idx).unwrap();
            let ec = expected.column(col_idx).unwrap();
            for row in 0..actual.num_rows() {
                let av = ac.get_scalar(row).unwrap();
                let ev = ec.get_scalar(row).unwrap();
                match (&av, &ev) {
                    (ScalarValue::F64(a), ScalarValue::F64(b)) => {
                        assert_eq!(
                            a.to_bits(),
                            b.to_bits(),
                            "f64 bit mismatch at col {} row {row}: {a} vs {b}",
                            field.name
                        );
                    }
                    _ => assert_eq!(av, ev, "value mismatch at col {} row {row}", field.name),
                }
            }
        }
    }

    fn encode_col_variant(col: &Column, mode: u8) -> Column {
        let n = col.len();
        if n == 0 {
            return col.clone();
        }
        match mode % 4 {
            0 => col.clone(),
            1 => {
                // Const if all rows have identical scalar value.
                let first = col.get_scalar(0).unwrap();
                if (1..n).all(|r| col.get_scalar(r).unwrap().semantic_eq(&first)) {
                    Column::try_new_const(first, n).unwrap()
                } else {
                    col.clone()
                }
            }
            2 => {
                // Dict encoding over the flat values.
                if let Column::Flat(flat) = col {
                    let codes: Vec<u32> = (0..n as u32).collect();
                    Column::Dict(DictColumn::try_new(flat.clone(), codes, None).unwrap())
                } else {
                    col.clone()
                }
            }
            _ => {
                // Rle encoding with 1-row runs.
                if let Column::Flat(flat) = col {
                    let run_ends: Vec<u32> = (1..=n as u32).collect();
                    Column::Rle(RleColumn::try_new(flat.clone(), run_ends).unwrap())
                } else {
                    col.clone()
                }
            }
        }
    }

    fn build_full_partial_batch(rows: &[PartialRowSpec], enc_seed: &[u8]) -> Batch {
        let schema = traces_schema();
        let n = rows.len();
        let mut columns = Vec::with_capacity(TraceColumn::COUNT);

        let str_col = |extract: fn(&PartialRowSpec) -> Option<&str>| -> Column {
            let mut nulls = Bitmap::new_ones(n);
            let mut vals = Vec::with_capacity(n);
            for (i, r) in rows.iter().enumerate() {
                match extract(r) {
                    Some(s) => vals.push(s),
                    None => {
                        let _ = nulls.set(i, false);
                        vals.push("");
                    }
                }
            }
            Column::Flat(
                FlatColumn::try_new(
                    FlatData::Utf8(Utf8Data::try_from_slices(vals).unwrap()),
                    Some(nulls),
                )
                .unwrap(),
            )
        };

        let opt_i64_col = |extract: fn(&PartialRowSpec) -> Option<i64>| -> Column {
            let mut nulls = Bitmap::new_ones(n);
            let mut vals = Vec::with_capacity(n);
            for (i, r) in rows.iter().enumerate() {
                match extract(r) {
                    Some(v) => vals.push(v),
                    None => {
                        let _ = nulls.set(i, false);
                        vals.push(0);
                    }
                }
            }
            Column::Flat(FlatColumn::try_new(FlatData::I64(vals), Some(nulls)).unwrap())
        };

        for (c_idx, &kind) in ALL_TRACE_COLUMNS.iter().enumerate() {
            let flat = match kind {
                TraceColumn::ProjectId => str_col(|r| Some(r.project.as_str())),
                TraceColumn::TraceId => Column::Flat(
                    FlatColumn::try_new(
                        FlatData::FixedBytes16(rows.iter().map(|r| r.trace_id).collect()),
                        None,
                    )
                    .unwrap(),
                ),
                TraceColumn::StartTime => Column::Flat(
                    FlatColumn::try_new(
                        FlatData::TimestampNs {
                            values: rows.iter().map(|r| r.start_time).collect(),
                            utc: true,
                        },
                        None,
                    )
                    .unwrap(),
                ),
                TraceColumn::EndTime => Column::Flat(
                    FlatColumn::try_new(
                        FlatData::TimestampNs {
                            values: rows.iter().map(|r| r.end_time).collect(),
                            utc: true,
                        },
                        None,
                    )
                    .unwrap(),
                ),
                TraceColumn::Name => str_col(|r| Some(r.name.as_str())),
                TraceColumn::RootSpanId => {
                    let mut nulls = Bitmap::new_ones(n);
                    let mut vals = FixedBytes::<8>::with_capacity(n);
                    for (i, r) in rows.iter().enumerate() {
                        match r.root_span_id {
                            Some(b) => vals.push(b),
                            None => {
                                let _ = nulls.set(i, false);
                                vals.push([0u8; 8]);
                            }
                        }
                    }
                    Column::Flat(
                        FlatColumn::try_new(FlatData::FixedBytes8(vals), Some(nulls)).unwrap(),
                    )
                }
                TraceColumn::HasRoot => Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Bool(Bitmap::from_bools(
                            &rows.iter().map(|r| r.has_root).collect::<Vec<_>>(),
                        )),
                        None,
                    )
                    .unwrap(),
                ),
                TraceColumn::Status => str_col(|r| Some(r.status.as_str())),
                TraceColumn::SessionId => str_col(|r| r.session_id.as_deref()),
                TraceColumn::UserId => str_col(|r| r.user_id.as_deref()),
                TraceColumn::Environment => str_col(|r| r.environment.as_deref()),
                TraceColumn::Release => str_col(|r| r.release.as_deref()),
                TraceColumn::Tags => list_col(rows.iter().map(|r| r.tags.as_slice())),
                TraceColumn::Metadata => {
                    let mut offsets = Vec::with_capacity(n + 1);
                    offsets.push(0u32);
                    let mut keys = Vec::new();
                    let mut vals = Vec::new();
                    let mut val_nulls =
                        Bitmap::new_ones(rows.iter().map(|r| r.metadata.len()).sum());
                    let mut entry_idx = 0usize;
                    for r in rows {
                        for (k, v) in &r.metadata {
                            keys.push(k.as_str());
                            match v {
                                Some(s) => vals.push(s.as_str()),
                                None => {
                                    let _ = val_nulls.set(entry_idx, false);
                                    vals.push("");
                                }
                            }
                            entry_idx += 1;
                        }
                        offsets.push(keys.len() as u32);
                    }
                    let map = MapData::try_new(
                        offsets,
                        Utf8Data::try_from_slices(keys).unwrap(),
                        Utf8Data::try_from_slices(vals).unwrap(),
                        Some(val_nulls),
                    )
                    .unwrap();
                    Column::Flat(
                        FlatColumn::try_new(FlatData::MapUtf8(Box::new(map)), None).unwrap(),
                    )
                }
                TraceColumn::InputPreview => str_col(|r| r.input_preview.as_deref()),
                TraceColumn::OutputPreview => str_col(|r| r.output_preview.as_deref()),
                TraceColumn::SpanCount => opt_i64_col(|r| Some(r.span_count)),
                TraceColumn::ErrorCount => opt_i64_col(|r| Some(r.error_count)),
                TraceColumn::LlmCount => opt_i64_col(|r| Some(r.llm_count)),
                TraceColumn::InputTokens => opt_i64_col(|r| r.input_tokens),
                TraceColumn::OutputTokens => opt_i64_col(|r| r.output_tokens),
                TraceColumn::CacheReadTokens => opt_i64_col(|r| r.cache_read_tokens),
                TraceColumn::CacheWriteTokens => opt_i64_col(|r| r.cache_write_tokens),
                TraceColumn::ReasoningTokens => opt_i64_col(|r| r.reasoning_tokens),
                TraceColumn::TotalTokens => opt_i64_col(|r| r.total_tokens),
                TraceColumn::CostTotal => {
                    let mut nulls = Bitmap::new_ones(n);
                    let mut vals = Vec::with_capacity(n);
                    for (i, r) in rows.iter().enumerate() {
                        match r.cost_total {
                            Some(v) => vals.push(v),
                            None => {
                                let _ = nulls.set(i, false);
                                vals.push(0.0);
                            }
                        }
                    }
                    Column::Flat(FlatColumn::try_new(FlatData::F64(vals), Some(nulls)).unwrap())
                }
                TraceColumn::Models => list_col(rows.iter().map(|r| r.models.as_slice())),
                TraceColumn::Prompts => list_col(rows.iter().map(|r| r.prompts.as_slice())),
                TraceColumn::LastIngestTime => Column::Flat(
                    FlatColumn::try_new(
                        FlatData::TimestampNs {
                            values: rows.iter().map(|r| r.last_ingest_time).collect(),
                            utc: true,
                        },
                        None,
                    )
                    .unwrap(),
                ),
                TraceColumn::PartialCount => opt_i64_col(|r| Some(r.partial_count)),
            };
            let mode = enc_seed
                .get(c_idx % enc_seed.len().max(1))
                .copied()
                .unwrap_or(0);
            columns.push(encode_col_variant(&flat, mode));
        }

        Batch::try_new_all(schema, columns, n).unwrap()
    }

    fn list_col<'a>(iter: impl Iterator<Item = &'a [String]>) -> Column {
        let mut offsets = vec![0u32];
        let mut items: Vec<&str> = Vec::new();
        for list in iter {
            for s in list {
                items.push(s.as_str());
            }
            offsets.push(items.len() as u32);
        }
        let child = FlatColumn::try_new(
            FlatData::Utf8(Utf8Data::try_from_slices(items).unwrap()),
            None,
        )
        .unwrap();
        Column::Flat(
            FlatColumn::try_new(
                FlatData::List {
                    item_type: DataType::Utf8,
                    offsets,
                    values: Box::new(Column::Flat(child)),
                },
                None,
            )
            .unwrap(),
        )
    }

    #[derive(Clone)]
    struct PartialRowSpec {
        project: String,
        trace_id: [u8; 16],
        start_time: i64,
        end_time: i64,
        name: String,
        root_span_id: Option<[u8; 8]>,
        has_root: bool,
        status: String,
        session_id: Option<String>,
        user_id: Option<String>,
        environment: Option<String>,
        release: Option<String>,
        tags: Vec<String>,
        metadata: Vec<(String, Option<String>)>,
        input_preview: Option<String>,
        output_preview: Option<String>,
        span_count: i64,
        error_count: i64,
        llm_count: i64,
        input_tokens: Option<i64>,
        output_tokens: Option<i64>,
        cache_read_tokens: Option<i64>,
        cache_write_tokens: Option<i64>,
        reasoning_tokens: Option<i64>,
        total_tokens: Option<i64>,
        cost_total: Option<f64>,
        models: Vec<String>,
        prompts: Vec<String>,
        last_ingest_time: i64,
        partial_count: i64,
    }

    #[test]
    fn pass26_native_trace_merge_stream_batched_reconcile_parity_and_tight_oom() {
        let full_schema = Schema::try_new_arc(vec![
            Field::new(traces::TRACE_ID, DataType::FixedBytes16, false),
            Field::new(
                traces::START_TIME,
                DataType::TimestampNs { utc: true },
                false,
            ),
            Field::new(traces::HAS_ROOT, DataType::Bool, false),
            Field::new(traces::ROOT_SPAN_ID, DataType::FixedBytes8, true),
        ])
        .unwrap();
        let merge_columns = MergeColumns::new(&[traces::TRACE_ID, traces::START_TIME]);

        let make_rows = |count: usize, base: u32| -> Vec<([u8; 16], i64)> {
            let mut out = Vec::with_capacity(count * 2);
            for i in 0..count {
                let t = tid(base + i as u32);
                out.push((t, 1_000 + (i as i64) * 10 + 5));
                out.push((t, 1_000 + (i as i64) * 10));
            }
            out
        };

        // 1. Batched reconcile parity across > 64 KiB of trace rows and multiple batches:
        //    verifies exact merged row count, min(start_time) merge, and 0 leaked reservation bytes.
        let global = GlobalPool::new(16 * 1024 * 1024);
        let pool = global.try_admit(0, 16 * 1024 * 1024).unwrap();
        let cancel = CancelToken::new();
        let b1 = make_minimal_partial_batch(&full_schema, &make_rows(200, 0));
        let b2 = make_minimal_partial_batch(&full_schema, &make_rows(200, 200));
        let mut stream = NativeTraceMergeStream {
            input: Box::new(VecBatchesStream {
                batches: VecDeque::from([b1, b2]),
            }),
            input_res: pool.register("in", false),
            merger: SortedTraceMerger::new(&merge_columns, &full_schema).unwrap(),
            merger_res: pool.register("merger", false),
            scratch_res: pool.register("scratch", false),
            post_filters: Vec::new(),
            projection: None,
            remaining: None,
            eval: EvalContext::new(0, cancel.clone()),
            active_input: None,
            budget_bytes: 256 * 1024,
            max_traces_per_chunk: 500,
            done: false,
        };

        let mut out_res = pool.register("out", false);
        let mut total_merged = 0usize;
        while let Some(batch) = stream.next_batch(&cancel, Some(&mut out_res)).unwrap() {
            total_merged += batch.num_rows();
            assert_eq!(out_res.size(), batch.memory_bytes());
            out_res.free();
        }
        assert_eq!(total_merged, 400);
        assert_eq!(stream.merger_res.size(), 0);
        assert_eq!(stream.input_res.size(), 0);
        assert_eq!(stream.scratch_res.size(), 0);
        assert_eq!(global.used(), 0);

        // 2. Tight-budget OOM test: pool cap allows reading one small input batch (~4 KiB)
        //    but cannot fit the merger's reconciliation -> must return TooLarge and
        //    release ALL reservations cleanly (global.used() == 0).
        let small_batch = make_minimal_partial_batch(&full_schema, &make_rows(80, 0));
        let batch_mem = small_batch.memory_bytes();
        let tight_global = GlobalPool::new(batch_mem + 256);
        let tight_pool = tight_global.try_admit(0, batch_mem + 256).unwrap();
        let mut tight_stream = NativeTraceMergeStream {
            input: Box::new(VecBatchesStream {
                batches: VecDeque::from([small_batch]),
            }),
            input_res: tight_pool.register("in", false),
            merger: SortedTraceMerger::new(&merge_columns, &full_schema).unwrap(),
            merger_res: tight_pool.register("merger", false),
            scratch_res: tight_pool.register("scratch", false),
            post_filters: Vec::new(),
            projection: None,
            remaining: None,
            eval: EvalContext::new(0, cancel.clone()),
            active_input: None,
            budget_bytes: 256 * 1024,
            max_traces_per_chunk: 500,
            done: false,
        };
        let mut tight_out = tight_pool.register("out", false);
        let err = tight_stream
            .next_batch(&cancel, Some(&mut tight_out))
            .unwrap_err();
        assert!(
            matches!(err, QueryError::TooLarge),
            "expected TooLarge under tight pool, got {err:?}"
        );
        assert_eq!(tight_out.size(), 0);
        assert_eq!(tight_stream.merger_res.size(), 0);
        assert_eq!(tight_stream.input_res.size(), 0);
        assert_eq!(tight_stream.scratch_res.size(), 0);
        assert!(tight_stream.active_input.is_none());
        assert!(tight_stream.merger.is_empty());
        assert_eq!(tight_global.used(), 0);
    }

    #[test]
    fn sorted_trace_merger_cross_batch_split_and_single_trace_eof() {
        let full_schema = traces_schema();
        let merge_columns = MergeColumns::all();
        let base_row = |t: u32, start: i64, has_root: bool, span: u32, cost: f64| PartialRowSpec {
            project: "proj".to_owned(),
            trace_id: tid(t),
            start_time: start,
            end_time: start + 50,
            name: format!("n-{t}-{start}"),
            root_span_id: has_root.then(|| sid(span)),
            has_root,
            status: if has_root { "ok" } else { "unset" }.to_owned(),
            session_id: Some(format!("s-{start}")),
            user_id: Some("u1".to_owned()),
            environment: Some("prod".to_owned()),
            release: Some("r1".to_owned()),
            tags: vec![format!("tag-{start}")],
            metadata: vec![("k".to_owned(), Some(format!("v-{start}")))],
            input_preview: Some(format!("in-{start}")),
            output_preview: None,
            span_count: 1,
            error_count: 0,
            llm_count: 1,
            input_tokens: Some(10),
            output_tokens: Some(20),
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            total_tokens: Some(30),
            cost_total: Some(cost),
            models: vec![format!("m-{start}")],
            prompts: vec![format!("p@{t}")],
            last_ingest_time: start + 10,
            partial_count: 1,
        };

        // Case A: Trace 2 spans 3 batches (trailing row of B1 + all of B2 + leading row of B3),
        // followed by trailing single-row Trace 3 at EOF.
        let b1 = build_full_partial_batch(
            &[
                base_row(1, 100, true, 1, 0.1),
                base_row(2, 200, false, 2, 0.2),
            ],
            &[0],
        );
        let b2 = build_full_partial_batch(
            &[
                base_row(2, 150, true, 3, 0.3),
                base_row(2, 250, true, 4, 0.4),
            ],
            &[2],
        );
        let b3 = build_full_partial_batch(
            &[
                base_row(2, 180, false, 5, 0.5),
                base_row(3, 300, true, 6, 0.6),
            ],
            &[3],
        );

        let mut oracle = OracleTraceMerger::new(&merge_columns, &full_schema).unwrap();
        oracle.push_batch(&b1).unwrap();
        oracle.push_batch(&b2).unwrap();
        oracle.push_batch(&b3).unwrap();
        let expected = oracle.finish(TimeBounds::open()).unwrap();

        let global = GlobalPool::new(16 * 1024 * 1024);
        let pool = global.try_admit(0, 16 * 1024 * 1024).unwrap();
        let cancel = CancelToken::new();
        let mut stream = NativeTraceMergeStream {
            input: Box::new(VecBatchesStream {
                batches: VecDeque::from([b1, b2, b3]),
            }),
            input_res: pool.register("in", false),
            merger: SortedTraceMerger::new(&merge_columns, &full_schema)
                .unwrap()
                .with_initial_cap(1),
            merger_res: pool.register("merger", false),
            scratch_res: pool.register("scratch", false),
            post_filters: Vec::new(),
            projection: None,
            remaining: None,
            eval: EvalContext::new(0, cancel.clone()),
            active_input: None,
            budget_bytes: 128,
            max_traces_per_chunk: 1,
            done: false,
        };
        let mut out_batches = Vec::new();
        let mut out_res = pool.register("out", false);
        while let Some(batch) = stream.next_batch(&cancel, Some(&mut out_res)).unwrap() {
            assert_eq!(out_res.size(), batch.memory_bytes());
            out_batches.push(batch);
            out_res.free();
        }
        assert!(out_batches.len() >= 2, "expected chunked emissions");
        let refs: Vec<&Batch> = out_batches.iter().collect();
        let actual = Batch::concat(Arc::clone(&full_schema), &refs, None).unwrap();
        assert_batches_bit_identical(&actual, &expected);
        assert_eq!(global.used(), 0);

        // Case B: Single-trace-only stream (1 batch, 1 row -> must NOT be dropped on EOF!).
        let single_b = build_full_partial_batch(&[base_row(7, 500, true, 7, 0.25)], &[0]);
        let mut merger = SortedTraceMerger::new(&merge_columns, &full_schema).unwrap();
        merger.push_range(&single_b, 0, single_b.raw_len()).unwrap();
        assert!(!merger.is_empty());
        assert_eq!(merger.len(), 1);
        assert!(merger.size() > 0);
        let merged_single = merger.finish().unwrap();
        assert_eq!(merged_single.num_rows(), 1);

        let mut single_stream = NativeTraceMergeStream {
            input: Box::new(VecBatchesStream {
                batches: VecDeque::from([single_b]),
            }),
            input_res: pool.register("in", false),
            merger: SortedTraceMerger::new(&merge_columns, &full_schema).unwrap(),
            merger_res: pool.register("merger", false),
            scratch_res: pool.register("scratch", false),
            post_filters: Vec::new(),
            projection: None,
            remaining: None,
            eval: EvalContext::new(0, cancel.clone()),
            active_input: None,
            budget_bytes: 64 * 1024,
            max_traces_per_chunk: 100,
            done: false,
        };
        let only = single_stream
            .next_batch(&cancel, Some(&mut out_res))
            .unwrap()
            .unwrap();
        assert_batches_bit_identical(&only, &merged_single);
        drop(only);
        out_res.free();
        assert!(
            single_stream
                .next_batch(&cancel, Some(&mut out_res))
                .unwrap()
                .is_none()
        );
        assert_eq!(global.used(), 0);
    }

    #[test]
    fn sorted_trace_merger_unsorted_duplicate_tags_and_metadata_single_row() {
        let full_schema = traces_schema();
        let merge_columns = MergeColumns::all();
        let mk = |t: u32, tags: Vec<&str>, meta: Vec<(&str, Option<&str>)>| PartialRowSpec {
            project: "proj".to_owned(),
            trace_id: tid(t),
            start_time: 1_000 + i64::from(t),
            end_time: 1_100 + i64::from(t),
            name: format!("t-{t}"),
            root_span_id: Some(sid(t)),
            has_root: true,
            status: "ok".to_owned(),
            session_id: None,
            user_id: None,
            environment: None,
            release: None,
            tags: tags.into_iter().map(str::to_owned).collect(),
            metadata: meta
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.map(str::to_owned)))
                .collect(),
            input_preview: None,
            output_preview: None,
            span_count: 1,
            error_count: 0,
            llm_count: 0,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            total_tokens: None,
            cost_total: None,
            models: vec![
                "z-model".to_owned(),
                "a-model".to_owned(),
                "z-model".to_owned(),
            ],
            prompts: vec!["p@2".to_owned(), "p@1".to_owned(), "p@1".to_owned()],
            last_ingest_time: 2_000,
            partial_count: 1,
        };

        // Row 1 (trace 2) is an interior single-row run (`run_end == offset + 1 && run_end < total`),
        // so it exercises the streaming fast path's checkpoint-and-sort fallback.
        let batch = build_full_partial_batch(
            &[
                mk(1, vec!["a"], vec![("k", Some("v"))]),
                mk(
                    2,
                    vec!["z", "a", "z", "m", "a"],
                    vec![
                        ("b", Some("2")),
                        ("a", Some("z")),
                        ("c", None),
                        ("a", Some("a")),
                        ("b", Some("1")),
                    ],
                ),
                mk(3, vec!["b"], vec![("x", Some("y"))]),
            ],
            &[0],
        );

        let mut oracle = OracleTraceMerger::new(&merge_columns, &full_schema).unwrap();
        oracle.push_batch(&batch).unwrap();
        let expected = oracle.finish(TimeBounds::open()).unwrap();

        let mut merger = SortedTraceMerger::new(&merge_columns, &full_schema).unwrap();
        merger.push_range(&batch, 0, batch.raw_len()).unwrap();
        let actual = merger.finish().unwrap();

        assert_batches_bit_identical(&actual, &expected);
        assert_eq!(
            actual
                .column_by_name(traces::TAGS)
                .unwrap()
                .get_scalar(1)
                .unwrap(),
            ScalarValue::List {
                item_type: DataType::Utf8,
                values: vec![
                    ScalarValue::Utf8("a".to_owned()),
                    ScalarValue::Utf8("m".to_owned()),
                    ScalarValue::Utf8("z".to_owned()),
                ],
            }
        );
        assert_eq!(
            actual
                .column_by_name(traces::METADATA)
                .unwrap()
                .get_scalar(1)
                .unwrap(),
            ScalarValue::MapUtf8(vec![
                ("a".to_owned(), Some("a".to_owned())),
                ("b".to_owned(), Some("1".to_owned())),
            ])
        );

        // Also check DataType::I64 timestamps and DataType::Null on nullable/list/map columns.
        let null_typed_schema = Schema::try_new_arc(vec![
            Field::new(traces::TRACE_ID, DataType::FixedBytes16, false),
            Field::new(traces::START_TIME, DataType::I64, false),
            Field::new(traces::HAS_ROOT, DataType::Bool, false),
            Field::new(traces::ROOT_SPAN_ID, DataType::Null, true),
            Field::new(traces::SESSION_ID, DataType::Null, true),
            Field::new(traces::TAGS, DataType::Null, true),
            Field::new(traces::METADATA, DataType::Null, true),
        ])
        .unwrap();
        let cols_subset = MergeColumns::new(&[
            traces::TRACE_ID,
            traces::START_TIME,
            traces::SESSION_ID,
            traces::TAGS,
            traces::METADATA,
        ]);
        let null_batch = Batch::try_new_all(
            Arc::clone(&null_typed_schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::FixedBytes16(FixedBytes::from(vec![tid(1), tid(2)])),
                        None,
                    )
                    .unwrap(),
                ),
                Column::Flat(FlatColumn::try_new(FlatData::I64(vec![100, 200]), None).unwrap()),
                Column::Flat(
                    FlatColumn::try_new(FlatData::Bool(Bitmap::from_bools(&[false, true])), None)
                        .unwrap(),
                ),
                Column::Flat(FlatColumn::try_new(FlatData::Null(2), None).unwrap()),
                Column::Flat(FlatColumn::try_new(FlatData::Null(2), None).unwrap()),
                Column::Flat(FlatColumn::try_new(FlatData::Null(2), None).unwrap()),
                Column::Flat(FlatColumn::try_new(FlatData::Null(2), None).unwrap()),
            ],
            2,
        )
        .unwrap();
        let mut null_merger = SortedTraceMerger::new(&cols_subset, &full_schema).unwrap();
        null_merger
            .push_range(&null_batch, 0, null_batch.raw_len())
            .unwrap();
        let null_out = null_merger.finish().unwrap();
        assert_eq!(null_out.num_rows(), 2);
        assert!(
            null_out
                .column_by_name(traces::SESSION_ID)
                .unwrap()
                .is_null(0)
        );
        assert_eq!(
            null_out
                .column_by_name(traces::TAGS)
                .unwrap()
                .get_scalar(0)
                .unwrap(),
            ScalarValue::List {
                item_type: DataType::Utf8,
                values: vec![],
            }
        );
        assert_eq!(
            null_out
                .column_by_name(traces::METADATA)
                .unwrap()
                .get_scalar(0)
                .unwrap(),
            ScalarValue::MapUtf8(vec![])
        );
    }

    #[test]
    fn sorted_trace_merger_rejects_unsorted_trace_id() {
        let full_schema = Schema::try_new_arc(vec![
            Field::new(traces::TRACE_ID, DataType::FixedBytes16, false),
            Field::new(
                traces::START_TIME,
                DataType::TimestampNs { utc: true },
                false,
            ),
            Field::new(traces::HAS_ROOT, DataType::Bool, false),
            Field::new(traces::ROOT_SPAN_ID, DataType::FixedBytes8, true),
        ])
        .unwrap();
        let merge_columns = MergeColumns::new(&[traces::TRACE_ID, traces::START_TIME]);

        // 1. Descending within a batch.
        let desc_batch = make_minimal_partial_batch(&full_schema, &[(tid(2), 10), (tid(1), 20)]);
        let mut merger = SortedTraceMerger::new(&merge_columns, &full_schema).unwrap();
        let err = merger
            .push_range(&desc_batch, 0, desc_batch.raw_len())
            .unwrap_err();
        assert!(matches!(err, QueryError::Internal { .. }));

        // 2. Non-contiguous duplicate trace_id (`A, B, A`).
        let split_dup =
            make_minimal_partial_batch(&full_schema, &[(tid(1), 10), (tid(2), 20), (tid(1), 30)]);
        let mut merger2 = SortedTraceMerger::new(&merge_columns, &full_schema).unwrap();
        let err2 = merger2
            .push_range(&split_dup, 0, split_dup.raw_len())
            .unwrap_err();
        assert!(matches!(err2, QueryError::Internal { .. }));

        // 3. Descending across batch boundary via NativeTraceMergeStream cleans up reservations.
        let global = GlobalPool::new(1024 * 1024);
        let pool = global.try_admit(0, 1024 * 1024).unwrap();
        let cancel = CancelToken::new();
        let b1 = make_minimal_partial_batch(&full_schema, &[(tid(5), 10)]);
        let b2 = make_minimal_partial_batch(&full_schema, &[(tid(3), 20)]);
        let mut stream = NativeTraceMergeStream {
            input: Box::new(VecBatchesStream {
                batches: VecDeque::from([b1, b2]),
            }),
            input_res: pool.register("in", false),
            merger: SortedTraceMerger::new(&merge_columns, &full_schema).unwrap(),
            merger_res: pool.register("merger", false),
            scratch_res: pool.register("scratch", false),
            post_filters: Vec::new(),
            projection: None,
            remaining: None,
            eval: EvalContext::new(0, cancel.clone()),
            active_input: None,
            budget_bytes: 1024 * 1024,
            max_traces_per_chunk: 500,
            done: false,
        };
        let mut out_res = pool.register("out", false);
        let err3 = stream.next_batch(&cancel, Some(&mut out_res)).unwrap_err();
        assert!(matches!(err3, QueryError::Internal { .. }));
        assert_eq!(out_res.size(), 0);
        assert_eq!(stream.merger_res.size(), 0);
        assert_eq!(stream.input_res.size(), 0);
        assert_eq!(stream.scratch_res.size(), 0);
        assert!(stream.active_input.is_none());
        assert_eq!(global.used(), 0);
    }

    #[test]
    fn sorted_trace_merger_tight_pool_and_cancel_cleanup() {
        let full_schema = Schema::try_new_arc(vec![
            Field::new(traces::TRACE_ID, DataType::FixedBytes16, false),
            Field::new(
                traces::START_TIME,
                DataType::TimestampNs { utc: true },
                false,
            ),
            Field::new(traces::HAS_ROOT, DataType::Bool, false),
            Field::new(traces::ROOT_SPAN_ID, DataType::FixedBytes8, true),
        ])
        .unwrap();
        let merge_columns = MergeColumns::new(&[traces::TRACE_ID, traces::START_TIME]);

        let rows: Vec<([u8; 16], i64)> = (0..30).map(|i| (tid(i), 100 + i64::from(i))).collect();
        let b1 = make_minimal_partial_batch(&full_schema, &rows[..15]);
        let b2 = make_minimal_partial_batch(&full_schema, &rows[15..]);

        // 1. Mid-stream cancel after emitting first chunk (while `active_input` is populated).
        let global = GlobalPool::new(1024 * 1024);
        let pool = global.try_admit(0, 1024 * 1024).unwrap();
        let cancel = CancelToken::new();
        let mut stream = NativeTraceMergeStream {
            input: Box::new(VecBatchesStream {
                batches: VecDeque::from([b1.clone(), b2.clone()]),
            }),
            input_res: pool.register("in", false),
            merger: SortedTraceMerger::new(&merge_columns, &full_schema).unwrap(),
            merger_res: pool.register("merger", false),
            scratch_res: pool.register("scratch", false),
            post_filters: Vec::new(),
            projection: None,
            remaining: None,
            eval: EvalContext::new(0, cancel.clone()),
            active_input: None,
            budget_bytes: 1024 * 1024,
            max_traces_per_chunk: 5,
            done: false,
        };
        let mut out_res = pool.register("out", false);
        let first = stream
            .next_batch(&cancel, Some(&mut out_res))
            .unwrap()
            .unwrap();
        assert_eq!(first.num_rows(), 5);
        assert!(stream.active_input.is_some());
        drop(first);
        out_res.free();

        cancel.cancel();
        let err = stream.next_batch(&cancel, Some(&mut out_res)).unwrap_err();
        assert!(matches!(err, QueryError::Cancelled));
        assert_eq!(out_res.size(), 0);
        assert_eq!(stream.merger_res.size(), 0);
        assert_eq!(stream.input_res.size(), 0);
        assert_eq!(stream.scratch_res.size(), 0);
        assert!(stream.active_input.is_none());
        assert!(stream.merger.is_empty());
        assert_eq!(global.used(), 0);

        // 2. Tight-pool TooLarge during mid-batch chunking (`active_input.is_some()` path).
        let tight_cap = b1.memory_bytes() + 48;
        let tight_global = GlobalPool::new(tight_cap);
        let tight_pool = tight_global.try_admit(0, tight_cap).unwrap();
        let fresh_cancel = CancelToken::new();
        let mut tight_stream = NativeTraceMergeStream {
            input: Box::new(VecBatchesStream {
                batches: VecDeque::from([b1, b2]),
            }),
            input_res: tight_pool.register("in", false),
            merger: SortedTraceMerger::new(&merge_columns, &full_schema).unwrap(),
            merger_res: tight_pool.register("merger", false),
            scratch_res: tight_pool.register("scratch", false),
            post_filters: Vec::new(),
            projection: None,
            remaining: None,
            eval: EvalContext::new(0, fresh_cancel.clone()),
            active_input: None,
            budget_bytes: 256,
            max_traces_per_chunk: 8,
            done: false,
        };
        let mut tight_out = tight_pool.register("out", false);
        let err2 = tight_stream
            .next_batch(&fresh_cancel, Some(&mut tight_out))
            .unwrap_err();
        assert!(matches!(err2, QueryError::TooLarge));
        assert_eq!(tight_out.size(), 0);
        assert_eq!(tight_stream.merger_res.size(), 0);
        assert_eq!(tight_stream.input_res.size(), 0);
        assert_eq!(tight_stream.scratch_res.size(), 0);
        assert!(tight_stream.active_input.is_none());
        assert!(tight_stream.merger.is_empty());
        assert_eq!(tight_global.used(), 0);
    }

    #[test]
    fn native_trace_merge_stream_limit_filter_projection_and_limit_1_unsorted() {
        let full_schema = traces_schema();
        let merge_columns =
            MergeColumns::new(&[traces::TRACE_ID, traces::START_TIME, traces::SPAN_COUNT]);
        let input_indices = indices_of_names(&full_schema, &merge_columns.input()).unwrap();
        let output_indices = indices_of_names(&full_schema, &merge_columns.output()).unwrap();
        let merged_schema = Arc::new(full_schema.project(&output_indices).unwrap());
        let trace_id_idx = merged_schema.index_of(traces::TRACE_ID).unwrap();
        let span_count_idx = merged_schema.index_of(traces::SPAN_COUNT).unwrap();
        let projection = vec![trace_id_idx, span_count_idx];
        let projected_schema = Arc::new(merged_schema.project(&projection).unwrap());

        let mk_row = |t: u32, span_count: i64| PartialRowSpec {
            project: "proj".to_owned(),
            trace_id: tid(t),
            start_time: 1_000 + i64::from(t) * 10,
            end_time: 1_100 + i64::from(t) * 10,
            name: format!("t-{t}"),
            root_span_id: Some(sid(t)),
            has_root: true,
            status: "ok".to_owned(),
            session_id: None,
            user_id: None,
            environment: None,
            release: None,
            tags: Vec::new(),
            metadata: Vec::new(),
            input_preview: None,
            output_preview: None,
            span_count,
            error_count: 0,
            llm_count: 0,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            total_tokens: None,
            cost_total: None,
            models: Vec::new(),
            prompts: Vec::new(),
            last_ingest_time: 2_000,
            partial_count: 1,
        };

        // (a) Chunk 1 (traces 1..=2) filters completely to empty (`span_count < 2`);
        //     Chunk 2 (traces 3..=4) emits 2 projected rows;
        //     Chunk 3 (traces 5..=6, stopped at trace 7) exhausts `LIMIT 3` mid-chunk at trace 5;
        //     queued batch `b2` is never read and all reservations return to 0.
        let b1 = build_full_partial_batch(
            &[
                mk_row(1, 1),
                mk_row(2, 1),
                mk_row(3, 2),
                mk_row(4, 2),
                mk_row(5, 3),
                mk_row(6, 4),
                mk_row(7, 5),
            ],
            &[0],
        )
        .project(&input_indices)
        .unwrap();
        let b2 = build_full_partial_batch(&[mk_row(8, 6)], &[0])
            .project(&input_indices)
            .unwrap();

        let post_filters = vec![Expr::Binary {
            left: Box::new(Expr::Column {
                index: span_count_idx,
                name: traces::SPAN_COUNT.to_owned(),
                data_type: DataType::I64,
            }),
            op: BinaryOp::GtEq,
            right: Box::new(Expr::Literal(ScalarValue::I64(2))),
            data_type: DataType::Bool,
        }];

        let global = GlobalPool::new(1024 * 1024);
        let pool = global.try_admit(0, 1024 * 1024).unwrap();
        let cancel = CancelToken::new();
        let mut stream = NativeTraceMergeStream {
            input: Box::new(VecBatchesStream {
                batches: VecDeque::from([b1, b2]),
            }),
            input_res: pool.register("in", false),
            merger: SortedTraceMerger::new(&merge_columns, &full_schema)
                .unwrap()
                .with_initial_cap(2),
            merger_res: pool.register("merger", false),
            scratch_res: pool.register("scratch", false),
            post_filters,
            projection: Some(projection),
            remaining: Some(Arc::new(AtomicUsize::new(3))),
            eval: EvalContext::new(0, cancel.clone()),
            active_input: None,
            budget_bytes: 1024 * 1024,
            max_traces_per_chunk: 2,
            done: false,
        };

        let mut out_batches = Vec::new();
        let mut out_res = pool.register("out", false);
        while let Some(batch) = stream.next_batch(&cancel, Some(&mut out_res)).unwrap() {
            assert_eq!(out_res.size(), batch.memory_bytes());
            out_batches.push(batch);
            out_res.free();
        }
        assert_eq!(out_res.size(), 0);
        assert_eq!(stream.merger_res.size(), 0);
        assert_eq!(stream.input_res.size(), 0);
        assert_eq!(stream.scratch_res.size(), 0);
        assert!(stream.active_input.is_none());
        assert!(stream.merger.is_empty());
        assert_eq!(global.used(), 0);

        assert_eq!(out_batches.len(), 2);
        let refs: Vec<&Batch> = out_batches.iter().collect();
        let actual = Batch::concat(projected_schema, &refs, None).unwrap();
        assert_eq!(actual.num_rows(), 3);
        let expected_rows = [(tid(3), 2i64), (tid(4), 2i64), (tid(5), 3i64)];
        for (row, (exp_tid, exp_spans)) in expected_rows.into_iter().enumerate() {
            assert_eq!(
                actual.column(0).unwrap().get_scalar(row).unwrap(),
                ScalarValue::FixedBytes16(exp_tid)
            );
            assert_eq!(
                actual.column(1).unwrap().get_scalar(row).unwrap(),
                ScalarValue::I64(exp_spans)
            );
        }

        // (b) Unsorted `trace_id` immediately following a 1-trace `max_traces_per_chunk == 1` /
        //     `remaining: Some(1)` boundary must return `Err(QueryError::Internal { .. })`
        //     immediately instead of emitting the 1-row limit and ignoring the unsorted row.
        let min_schema = Schema::try_new_arc(vec![
            Field::new(traces::TRACE_ID, DataType::FixedBytes16, false),
            Field::new(
                traces::START_TIME,
                DataType::TimestampNs { utc: true },
                false,
            ),
            Field::new(traces::HAS_ROOT, DataType::Bool, false),
            Field::new(traces::ROOT_SPAN_ID, DataType::FixedBytes8, true),
        ])
        .unwrap();
        let min_cols = MergeColumns::new(&[traces::TRACE_ID, traces::START_TIME]);

        for rows in [
            vec![(tid(2), 100), (tid(1), 200)],
            vec![(tid(2), 100), (tid(2), 110), (tid(1), 200)],
        ] {
            let unsorted = make_minimal_partial_batch(&min_schema, &rows);
            let mut bad_stream = NativeTraceMergeStream {
                input: Box::new(VecBatchesStream {
                    batches: VecDeque::from([unsorted]),
                }),
                input_res: pool.register("in", false),
                merger: SortedTraceMerger::new(&min_cols, &min_schema).unwrap(),
                merger_res: pool.register("merger", false),
                scratch_res: pool.register("scratch", false),
                post_filters: Vec::new(),
                projection: None,
                remaining: Some(Arc::new(AtomicUsize::new(1))),
                eval: EvalContext::new(0, cancel.clone()),
                active_input: None,
                budget_bytes: 1024 * 1024,
                max_traces_per_chunk: 1,
                done: false,
            };
            let err = bad_stream
                .next_batch(&cancel, Some(&mut out_res))
                .unwrap_err();
            assert!(matches!(err, QueryError::Internal { .. }));
            assert_eq!(out_res.size(), 0);
            assert_eq!(bad_stream.merger_res.size(), 0);
            assert_eq!(bad_stream.input_res.size(), 0);
            assert_eq!(bad_stream.scratch_res.size(), 0);
            assert!(bad_stream.active_input.is_none());
            assert!(bad_stream.merger.is_empty());
            assert_eq!(global.used(), 0);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn sorted_trace_merger_matches_oracle(
            seed in prop::collection::vec(any::<u8>(), 48..256),
            col_picks in prop::collection::vec(0..TraceColumn::COUNT, 0..16),
            lo_pick in 0..8usize,
            hi_pick in 0..8usize,
            has_lo in any::<bool>(),
            has_hi in any::<bool>(),
            budget_pick in 0..4usize,
            chunk_rows_pick in 1..4usize,
        ) {
            let mut at = 0usize;
            let mut next_u8 = || -> u8 {
                let b = seed[at % seed.len()];
                at += 1;
                b
            };

            let trace_count = 1 + usize::from(next_u8() % 6);
            let mut all_rows: Vec<PartialRowSpec> = Vec::new();
            let words = ["alpha", "beta", "gamma", "delta"];

            for t_idx in 1..=trace_count {
                let partial_count = 1 + usize::from(next_u8() % 4);
                for _ in 0..partial_count {
                    let start_time = 1_000 + i64::from(next_u8() % 6) * 10;
                    let has_root = next_u8().is_multiple_of(2);
                    let root_span_id = if next_u8().is_multiple_of(3) {
                        None
                    } else {
                        Some(sid(1 + u32::from(next_u8() % 8)))
                    };
                    let status = match next_u8() % 3 {
                        0 => "unset",
                        1 => "ok",
                        _ => "error",
                    }
                    .to_owned();
                    let opt_str = |b: u8| -> Option<String> {
                        b.is_multiple_of(2).then(|| words[usize::from(b) % words.len()].to_owned())
                    };
                    let opt_i64 = |b: u8| -> Option<i64> {
                        b.is_multiple_of(2).then(|| i64::from(b))
                    };
                    let tag_n = usize::from(next_u8() % 4);
                    let tags: Vec<String> = (0..tag_n)
                        .map(|_| words[usize::from(next_u8()) % words.len()].to_owned())
                        .collect();
                    let meta_n = usize::from(next_u8() % 4);
                    let metadata: Vec<(String, Option<String>)> = (0..meta_n)
                        .map(|_| {
                            let k = format!("k{}", next_u8() % 3);
                            let v = opt_str(next_u8());
                            (k, v)
                        })
                        .collect();
                    let cost_total = if next_u8().is_multiple_of(2) {
                        Some(f64::from(next_u8()) / 16.0)
                    } else {
                        None
                    };
                    let models = (0..usize::from(next_u8() % 3))
                        .map(|_| words[usize::from(next_u8()) % words.len()].to_owned())
                        .collect();
                    let prompts = (0..usize::from(next_u8() % 3))
                        .map(|_| format!("p@{}", next_u8() % 3))
                        .collect();

                    all_rows.push(PartialRowSpec {
                        project: "p1".to_owned(),
                        trace_id: tid(t_idx as u32),
                        start_time,
                        end_time: start_time + i64::from(next_u8() % 20),
                        name: words[usize::from(next_u8()) % words.len()].to_owned(),
                        root_span_id,
                        has_root,
                        status,
                        session_id: opt_str(next_u8()),
                        user_id: opt_str(next_u8()),
                        environment: opt_str(next_u8()),
                        release: opt_str(next_u8()),
                        tags,
                        metadata,
                        input_preview: opt_str(next_u8()),
                        output_preview: opt_str(next_u8()),
                        span_count: 1 + i64::from(next_u8() % 3),
                        error_count: i64::from(next_u8() % 2),
                        llm_count: i64::from(next_u8() % 2),
                        input_tokens: opt_i64(next_u8()),
                        output_tokens: opt_i64(next_u8()),
                        cache_read_tokens: opt_i64(next_u8()),
                        cache_write_tokens: opt_i64(next_u8()),
                        reasoning_tokens: opt_i64(next_u8()),
                        total_tokens: opt_i64(next_u8()),
                        cost_total,
                        models,
                        prompts,
                        last_ingest_time: start_time + 5,
                        partial_count: 1,
                    });
                }
            }

            let full_schema = traces_schema();
            let requested: Vec<&str> = col_picks
                .iter()
                .map(|&i| ALL_TRACE_COLUMNS[i].name())
                .collect();
            let merge_columns = MergeColumns::new(&requested);
            let input_indices = indices_of_names(&full_schema, &merge_columns.input()).unwrap();
            let output_indices = indices_of_names(&full_schema, &merge_columns.output()).unwrap();
            let output_schema = Arc::new(full_schema.project(&output_indices).unwrap());

            let bounds = TimeBounds {
                min: has_lo.then(|| 1_000 + (lo_pick as i64) * 10),
                max: has_hi.then(|| 1_000 + (hi_pick as i64) * 10),
            };

            // Split `all_rows` across arbitrary batch boundaries with varied encodings.
            let mut batches = Vec::new();
            let mut pos = 0usize;
            while pos < all_rows.len() {
                let take = (1 + usize::from(next_u8() % 4)).min(all_rows.len() - pos);
                let full_b = build_full_partial_batch(&all_rows[pos..pos + take], &seed[pos % seed.len()..]);
                batches.push(full_b.project(&input_indices).unwrap());
                pos += take;
            }

            let mut oracle = OracleTraceMerger::new(&merge_columns, &full_schema).unwrap();
            for b in &batches {
                oracle.push_batch(b).unwrap();
            }
            let expected = oracle.finish(bounds).unwrap();

            let budgets = [64usize, 256, 1024, 64 * 1024];
            let budget_bytes = budgets[budget_pick];
            let global = GlobalPool::new(16 * 1024 * 1024);
            let pool = global.try_admit(0, 16 * 1024 * 1024).unwrap();
            let cancel = CancelToken::new();
            let mut stream = NativeTraceMergeStream {
                input: Box::new(VecBatchesStream {
                    batches: VecDeque::from(batches),
                }),
                input_res: pool.register("in", false),
                merger: SortedTraceMerger::new(&merge_columns, &full_schema)
                    .unwrap()
                    .with_bounds(bounds)
                    .with_initial_cap(chunk_rows_pick),
                merger_res: pool.register("merger", false),
                scratch_res: pool.register("scratch", false),
                post_filters: Vec::new(),
                projection: None,
                remaining: None,
                eval: EvalContext::new(0, cancel.clone()),
                active_input: None,
                budget_bytes,
                max_traces_per_chunk: chunk_rows_pick,
                done: false,
            };

            let mut out_batches = Vec::new();
            let mut out_res = pool.register("out", false);
            while let Some(batch) = stream.next_batch(&cancel, Some(&mut out_res)).unwrap() {
                prop_assert_eq!(out_res.size(), batch.memory_bytes());
                out_batches.push(batch);
                out_res.free();
            }
            prop_assert_eq!(stream.merger_res.size(), 0);
            prop_assert_eq!(stream.input_res.size(), 0);
            prop_assert_eq!(stream.scratch_res.size(), 0);
            prop_assert!(stream.active_input.is_none());
            prop_assert_eq!(global.used(), 0);

            let actual = if out_batches.is_empty() {
                Batch::empty(output_schema)
            } else {
                let refs: Vec<&Batch> = out_batches.iter().collect();
                Batch::concat(output_schema, &refs, None).unwrap()
            };
            assert_batches_bit_identical(&actual, &expected);
        }
    }

    #[test]
    fn compute_map_projections_shreds_filter_only_metadata_key() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let cache = Arc::new(MetadataCache::new(1024));
        let suspects = Suspects::new(Arc::new(crate::verify::VerifyQueue::default()));
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().unwrap();
        let src = TracesSource::new(
            StorageIo::from_store(store),
            project,
            Vec::new(),
            ProjectMemSnapshot::empty(),
            0,
            Arc::from([]),
            cache,
            suspects,
            rt.handle().clone(),
        )
        .unwrap();

        let schema = src.schema();
        let trace_id_idx = schema.index_of(traces::TRACE_ID).unwrap();
        let start_time_idx = schema.index_of(traces::START_TIME).unwrap();
        let meta_idx = schema.index_of(traces::METADATA).unwrap();

        let meta_col = Expr::Column {
            index: meta_idx,
            name: traces::METADATA.to_owned(),
            data_type: DataType::MapUtf8,
        };
        let exp_is_null = Expr::Unary {
            op: cetra_query::UnaryOp::IsNull,
            expr: Box::new(Expr::MapIndex {
                map: Box::new(meta_col.clone()),
                key: Box::new(Expr::Literal(ScalarValue::Utf8(
                    "cetra.experiment_id".to_owned(),
                ))),
            }),
            data_type: DataType::Bool,
        };
        let team_eq = Expr::Binary {
            left: Box::new(Expr::MapIndex {
                map: Box::new(meta_col.clone()),
                key: Box::new(Expr::Literal(ScalarValue::Utf8("team".to_owned()))),
            }),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Literal(ScalarValue::Utf8("core".to_owned()))),
            data_type: DataType::Bool,
        };

        // 1. Filter-only `metadata['cetra.experiment_id'] IS NULL` with `metadata` absent from projection
        //    and with `output_included = false` (Phase 1 of widening/two-phase).
        let spec_proj_no_meta = ScanSpec {
            projection: Some(vec![trace_id_idx, start_time_idx]),
            filters: vec![exp_is_null.clone()],
            ..Default::default()
        };
        assert_eq!(
            src.compute_map_projections(
                &spec_proj_no_meta,
                spec_proj_no_meta.projection.as_deref(),
                &[],
                true
            )
            .get(traces::METADATA),
            Some(&MapProjection::Keys(BTreeSet::from([
                "cetra.experiment_id".to_owned()
            ])))
        );
        assert_eq!(
            src.compute_map_projections(&spec_proj_no_meta, None, &[], false)
                .get(traces::METADATA),
            Some(&MapProjection::Keys(BTreeSet::from([
                "cetra.experiment_id".to_owned()
            ])))
        );

        // 2. `spec.projection = None` or containing `metadata` without narrowing -> `Full`.
        let spec_all = ScanSpec {
            projection: None,
            filters: vec![exp_is_null.clone()],
            ..Default::default()
        };
        assert_eq!(
            src.compute_map_projections(&spec_all, spec_all.projection.as_deref(), &[], true)
                .get(traces::METADATA),
            Some(&MapProjection::Full)
        );
        let spec_with_meta = ScanSpec {
            projection: Some(vec![trace_id_idx, meta_idx]),
            filters: vec![exp_is_null],
            ..Default::default()
        };
        assert_eq!(
            src.compute_map_projections(
                &spec_with_meta,
                spec_with_meta.projection.as_deref(),
                &[],
                true
            )
            .get(traces::METADATA),
            Some(&MapProjection::Full)
        );

        // 3. `spec.map_projections = Keys({"env"})` + filter on `metadata['team']` -> `Keys({"env", "team"})`.
        let spec_merged = ScanSpec {
            projection: Some(vec![trace_id_idx, meta_idx]),
            map_projections: BTreeMap::from([(
                traces::METADATA.to_owned(),
                MapProjection::Keys(BTreeSet::from(["env".to_owned()])),
            )]),
            filters: vec![team_eq],
            ..Default::default()
        };
        assert_eq!(
            src.compute_map_projections(&spec_merged, spec_merged.projection.as_deref(), &[], true)
                .get(traces::METADATA),
            Some(&MapProjection::Keys(BTreeSet::from([
                "env".to_owned(),
                "team".to_owned(),
            ])))
        );

        // 4. `extra_exprs` (e.g. TwoPhase sort key on `metadata['rank_k']`) merges with filter keys.
        let rank_expr = Expr::MapIndex {
            map: Box::new(meta_col),
            key: Box::new(Expr::Literal(ScalarValue::Utf8("rank_k".to_owned()))),
        };
        assert_eq!(
            src.compute_map_projections(&spec_all, None, &[rank_expr], false)
                .get(traces::METADATA),
            Some(&MapProjection::Keys(BTreeSet::from([
                "cetra.experiment_id".to_owned(),
                "rank_k".to_owned(),
            ])))
        );
    }

    #[test]
    fn widening_and_range_scans_filter_shredded_metadata_key_correctly() {
        use cetra_query::exec::{CollectSink, ExecMetrics, SpillManager, WorkerPool};
        use object_store::ObjectStoreExt;
        use object_store::path::Path as ObjectPath;

        use crate::catalog::FileId;
        use crate::format_io::write_file_batch;
        use crate::memtable::Memtable;
        use crate::partials::partials_from_spans_batch;
        use crate::test_support::{span_row, span_rows};
        use crate::wal::Table;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let cache = Arc::new(MetadataCache::new(1024 * 1024));
        let suspects = Suspects::new(Arc::new(crate::verify::VerifyQueue::default()));
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().unwrap();

        let base = 20_000 * DAY_NS;
        let day = day_of_ns(base).unwrap();

        let make_span = |t: u16, s: u8, dt_s: i64, cost: f64, meta: &[(&str, &str)]| {
            let ts = base + dt_s * 1_000_000_000;
            let mut sp = span_row(t, s, ts, ts + 500);
            sp.cost_total = Some(cost);
            for &(k, v) in meta {
                sp.metadata.insert(k.to_owned(), v.to_owned());
            }
            sp
        };

        // Flushed Statam traces files:
        // - trace 1: multi-key metadata, NO experiment_id -> KEEP (t=+10s, cost=10.0)
        // - trace 2: multi-key metadata, HAS experiment_id -> EXCLUDE
        // - trace 3: empty metadata -> KEEP (t=+30s, cost=30.0)
        // - trace 4: multi-key metadata, NO experiment_id -> KEEP (t=+40s, cost=20.0)
        // - trace 5: HAS experiment_id on disk -> EXCLUDE (even with extra memtable span)
        let disk_a = partials_from_spans_batch(&span_rows(&[
            make_span(1, 0, 10, 10.0, &[("env", "prod"), ("team", "core")]),
            make_span(
                2,
                0,
                20,
                50.0,
                &[("env", "prod"), ("cetra.experiment_id", "exp-1")],
            ),
            make_span(3, 0, 30, 30.0, &[]),
        ]))
        .unwrap();
        let disk_b = partials_from_spans_batch(&span_rows(&[
            make_span(4, 0, 40, 20.0, &[("env", "prod"), ("region", "us")]),
            make_span(
                5,
                0,
                50,
                60.0,
                &[("cetra.experiment_id", "exp-2"), ("team", "ml")],
            ),
        ]))
        .unwrap();

        let write_trace_file = |path: &str, batch: Batch| -> Arc<FileMeta> {
            let written = write_file_batch(FileTable::Traces, 0, &[Arc::new(batch)]).unwrap();
            let size = written.bytes.len() as u64;
            rt.block_on(store.put(&ObjectPath::from(path), written.bytes.into()))
                .unwrap();
            Arc::new(FileMeta {
                id: FileId::new_v7(),
                table: FileTable::Traces,
                project,
                day,
                level: 0,
                path: path.to_owned(),
                size,
                footer_size: written.footer_size.max(8),
                rows: written.rows,
                min_time: written.min_time,
                max_time: written.max_time,
                min_ingest_time: written.min_ingest_time,
                max_ingest_time: written.max_ingest_time,
                fully_merged: false,
                deletions_applied_seq: 0,
                pack: None,
            })
        };

        let f_a = write_trace_file("tables/traces/shred_a.parquet", disk_a);
        let f_b = write_trace_file("tables/traces/shred_b.parquet", disk_b);

        // Memtable spans:
        // - trace 5 extra span WITHOUT experiment_id (merged trace STILL has experiment_id -> EXCLUDE)
        // - trace 6 new trace WITHOUT experiment_id -> KEEP (t=+60s, cost=40.0)
        // - trace 7 new trace WITH experiment_id -> EXCLUDE
        let mut spans_mt = Memtable::new(Table::Spans);
        spans_mt
            .insert(
                project,
                span_rows(&[
                    make_span(5, 1, 51, 5.0, &[("extra", "mem")]),
                    make_span(6, 0, 60, 40.0, &[("env", "staging"), ("team", "infra")]),
                    make_span(
                        7,
                        0,
                        70,
                        70.0,
                        &[("env", "staging"), ("cetra.experiment_id", "exp-3")],
                    ),
                ]),
                1,
            )
            .unwrap();
        let projected_spans = crate::deletion::project_snapshot(
            Table::Spans,
            &spans_mt.snapshot(),
            project,
            None,
            &[],
        )
        .unwrap();

        let src = TracesSource::new(
            StorageIo::from_store(store),
            project,
            vec![f_a, f_b],
            projected_spans,
            0,
            Arc::from([]),
            cache,
            suspects,
            rt.handle().clone(),
        )
        .unwrap();

        let spill_dir = tempfile::tempdir().unwrap();
        let ctx = ExecContext {
            pool: GlobalPool::standalone(16 * 1024 * 1024),
            eval: EvalContext::new(0, CancelToken::new()),
            spill: Arc::new(SpillManager::with_fixed_cap(
                spill_dir.path().to_path_buf(),
                16 * 1024 * 1024,
            )),
            workers: Arc::new(WorkerPool::new(2).unwrap()),
            batch_size: 16,
            target_partitions: 2,
            metrics: ExecMetrics::default(),
        };

        let schema = src.schema();
        let trace_id_idx = schema.index_of(traces::TRACE_ID).unwrap();
        let start_time_idx = schema.index_of(traces::START_TIME).unwrap();
        let meta_idx = schema.index_of(traces::METADATA).unwrap();
        let cost_idx = schema.index_of(traces::COST_TOTAL).unwrap();

        let exp_is_null = Expr::Unary {
            op: cetra_query::UnaryOp::IsNull,
            expr: Box::new(Expr::MapIndex {
                map: Box::new(Expr::Column {
                    index: meta_idx,
                    name: traces::METADATA.to_owned(),
                    data_type: DataType::MapUtf8,
                }),
                key: Box::new(Expr::Literal(ScalarValue::Utf8(
                    "cetra.experiment_id".to_owned(),
                ))),
            }),
            data_type: DataType::Bool,
        };

        let spec = ScanSpec {
            projection: Some(vec![trace_id_idx, start_time_idx]),
            filters: vec![exp_is_null],
            ..Default::default()
        };

        let collect_ids = |source: &TracesSource, s: &ScanSpec| -> Vec<[u8; 16]> {
            let streams = source.open_partitions(s, &ctx).unwrap();
            let pool = Arc::clone(&ctx.pool);
            let sinks = run_pipeline(
                &ctx,
                streams,
                |_| Ok(Vec::new()),
                move |_| Ok(CollectSink::new(&pool)),
            )
            .unwrap();
            let mut ids = Vec::new();
            for sink in sinks {
                for b in sink.into_batches() {
                    let b = b.compact(None).unwrap();
                    assert_eq!(b.schema().len(), 2);
                    let id_col = b.column(0).unwrap();
                    for r in 0..b.num_rows() {
                        ids.push(read_fixed16_at(id_col, r).unwrap());
                    }
                }
            }
            ids
        };

        let expected_id = |t: u16| *span_row(t, 0, base, base).trace_id.as_bytes();

        // 1. Range mode: exact set {1, 3, 4, 6}.
        let mut range_ids = collect_ids(&src, &spec);
        range_ids.sort();
        let mut expected_all = vec![
            expected_id(1),
            expected_id(3),
            expected_id(4),
            expected_id(6),
        ];
        expected_all.sort();
        assert_eq!(range_ids, expected_all);

        // 2. Widening mode (sorted by start_time DESC): [6 (+60s), 4 (+40s), 3 (+30s), 1 (+10s)].
        let widening = src.clone().with_list_mode(TraceListMode::Widening {
            fetch: 3,
            descending: true,
        });
        let widening_ids = collect_ids(&widening, &spec);
        assert_eq!(
            widening_ids,
            vec![expected_id(6), expected_id(4), expected_id(3)]
        );

        // 3. TwoPhase mode (sorted by cost_total DESC): [6 (40), 3 (30), 4 (20), 1 (10)] -> offset 1, limit 2 => [3, 4].
        let two_phase = src.with_list_mode(TraceListMode::TwoPhase {
            sort_keys: vec![SortKey {
                expr: Expr::Column {
                    index: cost_idx,
                    name: traces::COST_TOTAL.to_owned(),
                    data_type: DataType::F64,
                },
                descending: true,
                nulls_first: false,
            }],
            limit: 2,
            offset: 1,
        });
        let tp_ids = collect_ids(&two_phase, &spec);
        assert_eq!(tp_ids, vec![expected_id(3), expected_id(4)]);
    }

    #[test]
    fn traces_source_may_contain_excluded_traces_memtable_l0_and_l1() {
        use std::collections::HashSet;

        use object_store::ObjectStoreExt;
        use object_store::path::Path as ObjectPath;
        use uuid::Uuid;

        use crate::catalog::FileId;
        use crate::format_io::write_file_batch;
        use crate::memtable::Memtable;
        use crate::partials::partials_from_spans_batch;
        use crate::test_support::{span_row, span_rows};
        use crate::wal::Table;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let cache = Arc::new(MetadataCache::new(1024 * 1024));
        let suspects = Suspects::new(Arc::new(crate::verify::VerifyQueue::default()));
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().unwrap();

        let base = 20_000 * DAY_NS;
        let day = day_of_ns(base).unwrap();

        let make_span = |t: u16, s: u8, dt_s: i64, env: Option<&str>, meta: &[(&str, &str)]| {
            let ts = base + dt_s * 1_000_000_000;
            let mut sp = span_row(t, s, ts, ts + 500);
            sp.environment = env.map(str::to_owned);
            for &(k, v) in meta {
                sp.metadata.insert(k.to_owned(), v.to_owned());
            }
            sp
        };

        let write_trace_file = |path: &str, level: u8, batch: Batch| -> Arc<FileMeta> {
            let written = write_file_batch(FileTable::Traces, level, &[Arc::new(batch)]).unwrap();
            let size = written.bytes.len() as u64;
            rt.block_on(store.put(&ObjectPath::from(path), written.bytes.into()))
                .unwrap();
            Arc::new(FileMeta {
                id: FileId::new_v7(),
                table: FileTable::Traces,
                project,
                day,
                level,
                path: path.to_owned(),
                size,
                footer_size: written.footer_size.max(8),
                rows: written.rows,
                min_time: written.min_time,
                max_time: written.max_time,
                min_ingest_time: written.min_ingest_time,
                max_ingest_time: written.max_ingest_time,
                fully_merged: level > 0,
                deletions_applied_seq: 0,
                pack: None,
            })
        };

        // L0 clean prod file (empty metadata, environment = "production")
        let l0_clean = write_trace_file(
            "tables/traces/l0_clean.cetra",
            0,
            partials_from_spans_batch(&span_rows(&[make_span(1, 0, 10, Some("production"), &[])]))
                .unwrap(),
        );
        // L1 compacted clean file with shredded non-experiment metadata + empty residual
        let l1_clean = write_trace_file(
            "tables/traces/l1_clean.cetra",
            1,
            partials_from_spans_batch(&span_rows(&[
                make_span(2, 0, 20, Some("production"), &[("team", "core")]),
                make_span(3, 0, 30, None, &[("team", "infra")]),
            ]))
            .unwrap(),
        );

        let mut clean_mt = Memtable::new(Table::Spans);
        clean_mt
            .insert(
                project,
                span_rows(&[make_span(4, 0, 40, Some("staging"), &[("tier", "api")])]),
                1,
            )
            .unwrap();
        let clean_mem = crate::deletion::project_snapshot(
            Table::Spans,
            &clean_mt.snapshot(),
            project,
            None,
            &[],
        )
        .unwrap();

        let cancel = CancelToken::new();
        let make_source = |files: Vec<Arc<FileMeta>>, mem, deletions| {
            TracesSource::new(
                StorageIo::from_store(Arc::clone(&store)),
                project,
                files,
                mem,
                0,
                deletions,
                Arc::clone(&cache),
                suspects.clone(),
                rt.handle().clone(),
            )
            .unwrap()
        };

        // 1. Clean memtable + L0 + shredded L1 -> false for both flags.
        let clean_src = make_source(
            vec![Arc::clone(&l0_clean), Arc::clone(&l1_clean)],
            clean_mem.clone(),
            Arc::from([]),
        );
        assert!(clean_src.has_no_deletions());
        assert!(
            !clean_src
                .may_contain_excluded_traces(true, true, &cancel)
                .unwrap()
        );
        assert!(
            !clean_src
                .may_contain_excluded_traces(true, false, &cancel)
                .unwrap()
        );
        assert!(
            !clean_src
                .may_contain_excluded_traces(false, true, &cancel)
                .unwrap()
        );
        assert!(
            !clean_src
                .may_contain_excluded_traces(false, false, &cancel)
                .unwrap()
        );

        // 2. Pending deletion attached -> has_no_deletions() == false.
        let del_src = make_source(
            vec![Arc::clone(&l0_clean)],
            clean_mem.clone(),
            Arc::from([Arc::new(PendingDeletion {
                id: Uuid::now_v7(),
                seq: 1,
                project,
                cutoff: i64::MAX,
                registered_at: 0,
                trace_ids: HashSet::new(),
                users: HashSet::from(["u1".to_owned()]),
                sessions: HashSet::new(),
            })]),
        );
        assert!(!del_src.has_no_deletions());

        // 3. Eval span in memtable -> true iff exclude_eval.
        let mut eval_mt = Memtable::new(Table::Spans);
        eval_mt
            .insert(
                project,
                span_rows(&[make_span(5, 0, 50, Some("cetra-eval"), &[])]),
                1,
            )
            .unwrap();
        let eval_mem = crate::deletion::project_snapshot(
            Table::Spans,
            &eval_mt.snapshot(),
            project,
            None,
            &[],
        )
        .unwrap();
        let eval_mem_src = make_source(vec![Arc::clone(&l0_clean)], eval_mem, Arc::from([]));
        assert!(
            eval_mem_src
                .may_contain_excluded_traces(true, true, &cancel)
                .unwrap()
        );
        assert!(
            eval_mem_src
                .may_contain_excluded_traces(true, false, &cancel)
                .unwrap()
        );
        assert!(
            !eval_mem_src
                .may_contain_excluded_traces(false, true, &cancel)
                .unwrap()
        );

        // 4. Eval span on disk (L0) -> true iff exclude_eval.
        let l0_eval = write_trace_file(
            "tables/traces/l0_eval.cetra",
            0,
            partials_from_spans_batch(&span_rows(&[make_span(
                6,
                0,
                60,
                Some("cetra-playground"),
                &[],
            )]))
            .unwrap(),
        );
        let eval_disk_src = make_source(
            vec![Arc::clone(&l0_clean), l0_eval],
            clean_mem.clone(),
            Arc::from([]),
        );
        assert!(
            eval_disk_src
                .may_contain_excluded_traces(true, true, &cancel)
                .unwrap()
        );
        assert!(
            eval_disk_src
                .may_contain_excluded_traces(true, false, &cancel)
                .unwrap()
        );
        assert!(
            !eval_disk_src
                .may_contain_excluded_traces(false, true, &cancel)
                .unwrap()
        );

        // 5. Experiment span in memtable -> true iff exclude_experiments.
        let mut exp_mt = Memtable::new(Table::Spans);
        exp_mt
            .insert(
                project,
                span_rows(&[make_span(
                    7,
                    0,
                    70,
                    Some("production"),
                    &[("cetra.experiment_id", "exp-mem")],
                )]),
                1,
            )
            .unwrap();
        let exp_mem =
            crate::deletion::project_snapshot(Table::Spans, &exp_mt.snapshot(), project, None, &[])
                .unwrap();
        let exp_mem_src = make_source(vec![Arc::clone(&l1_clean)], exp_mem, Arc::from([]));
        assert!(
            exp_mem_src
                .may_contain_excluded_traces(true, true, &cancel)
                .unwrap()
        );
        assert!(
            exp_mem_src
                .may_contain_excluded_traces(false, true, &cancel)
                .unwrap()
        );
        assert!(
            !exp_mem_src
                .may_contain_excluded_traces(true, false, &cancel)
                .unwrap()
        );

        // 6. Experiment span on disk (L0 unshredded + L1 shredded) -> true iff exclude_experiments.
        let l0_exp = write_trace_file(
            "tables/traces/l0_exp.cetra",
            0,
            partials_from_spans_batch(&span_rows(&[make_span(
                8,
                0,
                80,
                Some("production"),
                &[("cetra.experiment_id", "exp-l0")],
            )]))
            .unwrap(),
        );
        let l1_exp = write_trace_file(
            "tables/traces/l1_exp.cetra",
            1,
            partials_from_spans_batch(&span_rows(&[make_span(
                9,
                0,
                90,
                Some("production"),
                &[("cetra.experiment_id", "exp-l1")],
            )]))
            .unwrap(),
        );
        for disk_exp in [l0_exp, l1_exp] {
            let exp_disk_src = make_source(
                vec![Arc::clone(&l1_clean), disk_exp],
                clean_mem.clone(),
                Arc::from([]),
            );
            assert!(
                exp_disk_src
                    .may_contain_excluded_traces(true, true, &cancel)
                    .unwrap()
            );
            assert!(
                exp_disk_src
                    .may_contain_excluded_traces(false, true, &cancel)
                    .unwrap()
            );
            assert!(
                !exp_disk_src
                    .may_contain_excluded_traces(true, false, &cancel)
                    .unwrap()
            );
        }
    }

    #[test]
    fn widening_newest_first_matches_range_across_many_l0_files_and_cross_file_merges() {
        use std::collections::HashSet;

        use cetra_core::span::Span;
        use cetra_format::{CetraFileMeta, SliceReader};
        use cetra_query::exec::{CollectSink, ExecMetrics, SpillManager, WorkerPool};
        use object_store::ObjectStore;
        use object_store::ObjectStoreExt;
        use object_store::path::Path as ObjectPath;
        use uuid::Uuid;

        use crate::catalog::FileId;
        use crate::format_io::write_file_batch;
        use crate::memtable::Memtable;
        use crate::partials::partials_from_spans_batch;
        use crate::test_support::{Call, ChaosStore, span_row, span_rows};
        use crate::wal::Table;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let inner: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let chaos = Arc::new(ChaosStore::new(Arc::clone(&inner)));
        let cache = Arc::new(MetadataCache::new(32 * 1024 * 1024));
        let suspects = Suspects::new(Arc::new(crate::verify::VerifyQueue::default()));
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().unwrap();

        let base = 20_000 * DAY_NS;
        let day = day_of_ns(base).unwrap();

        let make_span = |t: u16, s: u8, dt_s: i64, name: &str, cost: f64, meta: &[(&str, &str)]| {
            let ts = base + dt_s * 1_000_000_000;
            let mut sp = span_row(t, s, ts, ts + 500);
            sp.name = name.to_owned();
            sp.cost_total = Some(cost);
            for &(k, v) in meta {
                sp.metadata.insert(k.to_owned(), v.to_owned());
            }
            sp
        };

        let write_l0_file = |idx: usize, spans: Vec<Span>| -> Arc<FileMeta> {
            let batch = partials_from_spans_batch(&span_rows(&spans)).unwrap();
            let written = write_file_batch(FileTable::Traces, 0, &[Arc::new(batch)]).unwrap();
            let path = format!("tables/traces/nf_l0_{idx:02}.cetra");
            let size = written.bytes.len() as u64;
            rt.block_on(inner.put(
                &ObjectPath::from(path.as_str()),
                written.bytes.clone().into(),
            ))
            .unwrap();
            let meta = Arc::new(
                CetraFileMeta::read_from_with_hint(
                    &SliceReader::new(written.bytes),
                    Some(written.footer_size.max(8)),
                )
                .unwrap(),
            );
            let id = FileId::new_v7();
            cache.insert_cetra(id, meta);
            Arc::new(FileMeta {
                id,
                table: FileTable::Traces,
                project,
                day,
                level: 0,
                path,
                size,
                footer_size: written.footer_size.max(8),
                rows: written.rows,
                min_time: written.min_time,
                max_time: written.max_time,
                min_ingest_time: written.min_ingest_time,
                max_ingest_time: written.max_ingest_time,
                fully_merged: false,
                deletions_applied_seq: 0,
                pack: None,
            })
        };

        // 20 sequential L0 files (each with >= 20 traces, spanning 200 seconds inside Slice 0):
        // - file_idx 0..20 covers base + [file_idx*10 .. file_idx*10 + 9] seconds.
        // - Special cases injected:
        //   * Trace 9001: late span in newest file #19 (t = 199s) and early span in file #2 (t = 15s)
        //     -> merged start_time drops to 15s (out of Top-10).
        //   * Trace 9002: late span in memtable (t = 200s, NO cetra.experiment_id) and early span
        //     in file #5 (t = 50s, WITH cetra.experiment_id) -> merged start_time = 50s, rejected
        //     post-merge by `metadata['cetra.experiment_id'] IS NULL`.
        //   * Traces 9003 & 9004: tied start_time at t = 198s across file #18 and file #19
        //     (verifying strict `>` preserves `trace_id DESC` tie-breaking).
        //   * Trace 9005: newest trace in file #19 at t = 201s covered by pending deletion.
        let mut files = Vec::with_capacity(20);
        for file_idx in 0..20_usize {
            let mut spans = Vec::with_capacity(22);
            for j in 0..20_usize {
                let trace_num = u16::try_from(file_idx * 100 + j + 1).unwrap();
                let dt_s = i64::try_from(file_idx * 10 + (j % 10)).unwrap();
                let meta: &[(&str, &str)] = if trace_num % 7 == 0 {
                    &[("env", "prod"), ("cetra.experiment_id", "exp-bulk")]
                } else {
                    &[("env", "prod")]
                };
                spans.push(make_span(
                    trace_num,
                    0,
                    dt_s,
                    &format!("bulk_{trace_num}"),
                    f64::from(trace_num),
                    meta,
                ));
            }
            if file_idx == 2 {
                spans.push(make_span(9001, 0, 15, "late_early_drop", 91.0, &[]));
            }
            if file_idx == 5 {
                spans.push(make_span(
                    9002,
                    0,
                    50,
                    "mem_plus_exp",
                    92.0,
                    &[("cetra.experiment_id", "exp-cross")],
                ));
            }
            if file_idx == 18 {
                spans.push(make_span(9003, 0, 198, "tie_a", 93.0, &[]));
            }
            if file_idx == 19 {
                spans.push(make_span(9001, 1, 199, "late_early_drop", 1.0, &[]));
                spans.push(make_span(9004, 0, 198, "tie_b", 94.0, &[]));
                spans.push(make_span(9005, 0, 201, "deleted_newest", 95.0, &[]));
            }
            files.push(write_l0_file(file_idx, spans));
        }

        // Active memtable with newest spans (including 9002 late span without experiment_id).
        let mut spans_mt = Memtable::new(Table::Spans);
        spans_mt
            .insert(
                project,
                span_rows(&[
                    make_span(9002, 1, 200, "mem_plus_exp_late", 2.0, &[("extra", "mem")]),
                    make_span(9006, 0, 202, "mem_newest_a", 96.0, &[("env", "prod")]),
                    make_span(9007, 0, 197, "mem_recent_b", 97.0, &[("env", "prod")]),
                ]),
                1,
            )
            .unwrap();

        let deleted_id = span_row(9005, 0, base, base).trace_id;
        let deletions: Arc<[Arc<PendingDeletion>]> = Arc::from([Arc::new(PendingDeletion {
            id: Uuid::now_v7(),
            seq: 1,
            project,
            cutoff: i64::MAX,
            registered_at: 0,
            trace_ids: HashSet::from([*deleted_id.as_bytes()]),
            users: HashSet::new(),
            sessions: HashSet::new(),
        })]);

        let projected_spans = crate::deletion::project_snapshot(
            Table::Spans,
            &spans_mt.snapshot(),
            project,
            None,
            &deletions,
        )
        .unwrap();

        let spill_dir = tempfile::tempdir().unwrap();
        let make_ctx = |pool_cap: usize| ExecContext {
            pool: GlobalPool::standalone(pool_cap),
            eval: EvalContext::new(0, CancelToken::new()),
            spill: Arc::new(SpillManager::with_fixed_cap(
                spill_dir.path().to_path_buf(),
                64 * 1024 * 1024,
            )),
            workers: Arc::new(WorkerPool::new(2).unwrap()),
            batch_size: 16,
            target_partitions: 2,
            metrics: ExecMetrics::default(),
        };
        let ctx = make_ctx(32 * 1024 * 1024);

        let schema = FileTable::Traces.column_schema();
        let trace_id_idx = schema.index_of(traces::TRACE_ID).unwrap();
        let start_time_idx = schema.index_of(traces::START_TIME).unwrap();
        let name_idx = schema.index_of(traces::NAME).unwrap();
        let cost_idx = schema.index_of(traces::COST_TOTAL).unwrap();
        let meta_idx = schema.index_of(traces::METADATA).unwrap();

        type RowTuple = (i64, [u8; 16], Option<String>, Option<f64>);

        let collect_rows =
            |source: &TracesSource, s: &ScanSpec, run_ctx: &ExecContext| -> Vec<RowTuple> {
                let streams = source.open_partitions(s, run_ctx).unwrap();
                let pool = Arc::clone(&run_ctx.pool);
                let sinks = run_pipeline(
                    run_ctx,
                    streams,
                    |_| Ok(Vec::new()),
                    move |_| Ok(CollectSink::new(&pool)),
                )
                .unwrap();
                let mut out = Vec::new();
                for sink in sinks {
                    for b in sink.into_batches() {
                        let b = b.compact(None).unwrap();
                        let ts_col = b.column(0).unwrap();
                        let id_col = b.column(1).unwrap();
                        let name_col = b.column(2).unwrap();
                        let cost_col = b.column(3).unwrap();
                        for r in 0..b.num_rows() {
                            let ts = read_ts_at(ts_col, r).unwrap();
                            let id = read_fixed16_at(id_col, r).unwrap();
                            let name = read_str_at(name_col, r).map(str::to_owned);
                            let cost = match cost_col.get_scalar(r).unwrap() {
                                ScalarValue::F64(v) => Some(v),
                                ScalarValue::Null(_) => None,
                                other => panic!("unexpected cost scalar: {other:?}"),
                            };
                            out.push((ts, id, name, cost));
                        }
                    }
                }
                out
            };

        let expected_range_topk = |source: &TracesSource,
                                   s: &ScanSpec,
                                   fetch: usize,
                                   run_ctx: &ExecContext|
         -> Vec<RowTuple> {
            let mut rows = collect_rows(source, s, run_ctx);
            rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
            rows.truncate(fetch);
            rows
        };

        let visible_cut = base + 30 * 1_000_000_000; // cuts files 0..=2 while keeping newer files
        let range_src = TracesSource::new(
            StorageIo::from_store(Arc::clone(&chaos) as Arc<dyn ObjectStore>),
            project,
            files.clone(),
            projected_spans.clone(),
            HOUR1,
            Arc::clone(&deletions),
            Arc::clone(&cache),
            suspects.clone(),
            rt.handle().clone(),
        )
        .unwrap()
        .with_visible_from(Some(visible_cut));
        let widening_src = range_src.clone().with_list_mode(TraceListMode::Widening {
            fetch: 10,
            descending: true,
        });

        let proj_spec = ScanSpec {
            projection: Some(vec![start_time_idx, trace_id_idx, name_idx, cost_idx]),
            ..Default::default()
        };

        // 1. Unfiltered Widening { fetch: 10 }: bit-for-bit parity + strictly fewer file reads.
        let io_before_range = chaos.count(Call::Get);
        let range_top10 = expected_range_topk(&range_src, &proj_spec, 10, &ctx);
        let range_io = chaos.count(Call::Get) - io_before_range;

        let io_before_widening = chaos.count(Call::Get);
        let widening_top10 = collect_rows(&widening_src, &proj_spec, &ctx);
        let widening_io = chaos.count(Call::Get) - io_before_widening;

        assert_eq!(widening_top10.len(), 10);
        assert_eq!(widening_top10, range_top10);
        assert!(
            widening_io < range_io && widening_io < 20,
            "expected newest-first to prune older L0 files: widening_io={widening_io}, range_io={range_io}"
        );
        // Verify deleted trace 9005 and dropped multi-partial trace 9001 are absent from Top-10.
        assert!(!widening_top10.iter().any(|r| r.1 == *deleted_id.as_bytes()));
        let id_9001 = *span_row(9001, 0, base, base).trace_id.as_bytes();
        assert!(!widening_top10.iter().any(|r| r.1 == id_9001));

        // 2. Tied start_time cursor `after_expr` positioned at t = 198s (between tie_b and tie_a).
        let id_9003 = *span_row(9003, 0, base, base).trace_id.as_bytes();
        let id_9004 = *span_row(9004, 0, base, base).trace_id.as_bytes();
        let (high_tie, low_tie) = if id_9004 > id_9003 {
            (id_9004, id_9003)
        } else {
            (id_9003, id_9004)
        };
        let tie_ts = base + 198 * 1_000_000_000;
        let start_col_expr = Expr::Column {
            index: start_time_idx,
            name: traces::START_TIME.to_owned(),
            data_type: DataType::timestamp_utc(),
        };
        let trace_col_expr = Expr::Column {
            index: trace_id_idx,
            name: traces::TRACE_ID.to_owned(),
            data_type: DataType::FixedBytes16,
        };
        let tie_lit = Expr::Literal(ScalarValue::TimestampNs {
            value: tie_ts,
            utc: true,
        });
        let cursor_pred = Expr::Binary {
            left: Box::new(Expr::Binary {
                left: Box::new(start_col_expr.clone()),
                op: BinaryOp::Lt,
                right: Box::new(tie_lit.clone()),
                data_type: DataType::Bool,
            }),
            op: BinaryOp::Or,
            right: Box::new(Expr::Binary {
                left: Box::new(Expr::Binary {
                    left: Box::new(start_col_expr),
                    op: BinaryOp::Eq,
                    right: Box::new(tie_lit),
                    data_type: DataType::Bool,
                }),
                op: BinaryOp::And,
                right: Box::new(Expr::Binary {
                    left: Box::new(trace_col_expr),
                    op: BinaryOp::Lt,
                    right: Box::new(Expr::Literal(ScalarValue::FixedBytes16(high_tie))),
                    data_type: DataType::Bool,
                }),
                data_type: DataType::Bool,
            }),
            data_type: DataType::Bool,
        };
        let cursor_spec = ScanSpec {
            projection: Some(vec![start_time_idx, trace_id_idx, name_idx, cost_idx]),
            filters: vec![cursor_pred],
            ..Default::default()
        };
        let widening_after = collect_rows(&widening_src, &cursor_spec, &ctx);
        let range_after = expected_range_topk(&range_src, &cursor_spec, 10, &ctx);
        assert_eq!(widening_after, range_after);
        assert_eq!(widening_after[0].1, low_tie);

        // 3. `metadata['cetra.experiment_id'] IS NULL`: rejects trace 9002 post-merge.
        let exp_is_null = Expr::Unary {
            op: cetra_query::UnaryOp::IsNull,
            expr: Box::new(Expr::MapIndex {
                map: Box::new(Expr::Column {
                    index: meta_idx,
                    name: traces::METADATA.to_owned(),
                    data_type: DataType::MapUtf8,
                }),
                key: Box::new(Expr::Literal(ScalarValue::Utf8(
                    "cetra.experiment_id".to_owned(),
                ))),
            }),
            data_type: DataType::Bool,
        };
        let exp_spec = ScanSpec {
            projection: Some(vec![start_time_idx, trace_id_idx, name_idx, cost_idx]),
            filters: vec![exp_is_null],
            ..Default::default()
        };
        assert_eq!(
            collect_rows(&widening_src, &exp_spec, &ctx),
            expected_range_topk(&range_src, &exp_spec, 10, &ctx)
        );

        // 4. `lookback == 0` across >= 2 files + cross-file partials.
        let range_lb0 = TracesSource::new(
            StorageIo::from_store(Arc::clone(&chaos) as Arc<dyn ObjectStore>),
            project,
            files.clone(),
            projected_spans,
            0,
            Arc::clone(&deletions),
            Arc::clone(&cache),
            suspects.clone(),
            rt.handle().clone(),
        )
        .unwrap();
        let widening_lb0 = range_lb0.clone().with_list_mode(TraceListMode::Widening {
            fetch: 10,
            descending: true,
        });
        assert_eq!(
            collect_rows(&widening_lb0, &exp_spec, &ctx),
            expected_range_topk(&range_lb0, &exp_spec, 10, &ctx)
        );

        // 5. Multi-slice dataset where Slice 0 holds fewer than `fetch` traces, continuing into Slice 1.
        let slice_f0 = write_l0_file(
            21,
            vec![
                make_span(9101, 0, -2_000, "s1_a", 1.0, &[]),
                make_span(9102, 0, -2_100, "s1_b", 2.0, &[]),
                make_span(9103, 0, -2_200, "s1_c", 3.0, &[]),
                make_span(9104, 0, -2_300, "s1_d", 4.0, &[]),
            ],
        );
        let slice_f1 = write_l0_file(
            22,
            vec![
                make_span(9105, 0, -1_900, "s1_e", 5.0, &[]),
                make_span(9106, 0, -1_800, "s1_f", 6.0, &[]),
                make_span(9107, 0, 100, "s0_a", 7.0, &[]),
                make_span(9108, 0, 200, "s0_b", 8.0, &[]),
            ],
        );
        let slice_f2 = write_l0_file(
            23,
            vec![
                make_span(9109, 0, 300, "s0_c", 9.0, &[]),
                make_span(9110, 0, -2_400, "s1_g", 10.0, &[]),
            ],
        );
        let empty_mem = crate::deletion::project_snapshot(
            Table::Spans,
            &Memtable::new(Table::Spans).snapshot(),
            project,
            None,
            &[],
        )
        .unwrap();
        let multi_slice_range = TracesSource::new(
            StorageIo::from_store(Arc::clone(&chaos) as Arc<dyn ObjectStore>),
            project,
            vec![slice_f0, slice_f1, slice_f2],
            empty_mem,
            HOUR1,
            Arc::from([]),
            Arc::clone(&cache),
            suspects,
            rt.handle().clone(),
        )
        .unwrap();
        let multi_slice_widening =
            multi_slice_range
                .clone()
                .with_list_mode(TraceListMode::Widening {
                    fetch: 6,
                    descending: true,
                });
        assert_eq!(
            collect_rows(&multi_slice_widening, &proj_spec, &ctx),
            expected_range_topk(&multi_slice_range, &proj_spec, 6, &ctx)
        );

        // 6. Ultra-selective filter (exhausting MAX_NEWEST_FIRST_FILES -> fallback) AND tight memory pool fallback.
        let selective_spec = ScanSpec {
            projection: Some(vec![start_time_idx, trace_id_idx, name_idx, cost_idx]),
            filters: vec![Expr::Binary {
                left: Box::new(Expr::Column {
                    index: name_idx,
                    name: traces::NAME.to_owned(),
                    data_type: DataType::Utf8,
                }),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Literal(ScalarValue::Utf8("bulk_105".to_owned()))),
                data_type: DataType::Bool,
            }],
            ..Default::default()
        };
        assert_eq!(
            collect_rows(&widening_src, &selective_spec, &ctx),
            expected_range_topk(&range_src, &selective_spec, 10, &ctx)
        );

        let tight_ctx = make_ctx(64 * 1024);
        assert_eq!(
            collect_rows(&widening_src, &proj_spec, &tight_ctx),
            expected_range_topk(&range_src, &proj_spec, 10, &tight_ctx)
        );
    }

    #[test]
    fn widening_asc_oldest_first_matches_range_across_many_l0_files_and_cross_file_merges() {
        use std::collections::HashSet;

        use cetra_core::span::Span;
        use cetra_format::{CetraFileMeta, SliceReader};
        use cetra_query::exec::{CollectSink, ExecMetrics, SpillManager, WorkerPool};
        use object_store::ObjectStore;
        use object_store::ObjectStoreExt;
        use object_store::path::Path as ObjectPath;
        use uuid::Uuid;

        use crate::catalog::FileId;
        use crate::format_io::write_file_batch;
        use crate::memtable::Memtable;
        use crate::partials::partials_from_spans_batch;
        use crate::test_support::{Call, ChaosStore, span_row, span_rows};
        use crate::wal::Table;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let inner: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let chaos = Arc::new(ChaosStore::new(Arc::clone(&inner)));
        let cache = Arc::new(MetadataCache::new(32 * 1024 * 1024));
        let suspects = Suspects::new(Arc::new(crate::verify::VerifyQueue::default()));
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().unwrap();

        let base = 20_000 * DAY_NS;
        let day = day_of_ns(base).unwrap();

        let make_span = |t: u16, s: u8, dt_s: i64, name: &str, cost: f64, meta: &[(&str, &str)]| {
            let ts = base + dt_s * 1_000_000_000;
            let mut sp = span_row(t, s, ts, ts + 500);
            sp.name = name.to_owned();
            sp.cost_total = Some(cost);
            for &(k, v) in meta {
                sp.metadata.insert(k.to_owned(), v.to_owned());
            }
            sp
        };

        let write_l0_file = |idx: usize, spans: Vec<Span>| -> Arc<FileMeta> {
            let batch = partials_from_spans_batch(&span_rows(&spans)).unwrap();
            let written = write_file_batch(FileTable::Traces, 0, &[Arc::new(batch)]).unwrap();
            let path = format!("tables/traces/of_l0_{idx:02}.cetra");
            let size = written.bytes.len() as u64;
            rt.block_on(inner.put(
                &ObjectPath::from(path.as_str()),
                written.bytes.clone().into(),
            ))
            .unwrap();
            let meta = Arc::new(
                CetraFileMeta::read_from_with_hint(
                    &SliceReader::new(written.bytes),
                    Some(written.footer_size.max(8)),
                )
                .unwrap(),
            );
            let id = FileId::new_v7();
            cache.insert_cetra(id, meta);
            Arc::new(FileMeta {
                id,
                table: FileTable::Traces,
                project,
                day,
                level: 0,
                path,
                size,
                footer_size: written.footer_size.max(8),
                rows: written.rows,
                min_time: written.min_time,
                max_time: written.max_time,
                min_ingest_time: written.min_ingest_time,
                max_ingest_time: written.max_ingest_time,
                fully_merged: false,
                deletions_applied_seq: 0,
                pack: None,
            })
        };

        // 20 sequential L0 files (each with >= 20 traces, spanning 200 seconds inside Slice 0):
        // - file_idx 0..20 covers base + [file_idx*10 .. file_idx*10 + 9] seconds.
        // - visible_from = base + 5s (cutting file #0).
        // - Special cases injected:
        //   * Trace 9001: straddles visible_from — early partial in file #0 (t = 2s < 5s)
        //     and late partial in file #3 (t = 32s >= 5s) -> rejected by visible_from on merge.
        //   * Trace 9002: early partial in file #3 (t = 35s, NO cetra.experiment_id) and late
        //     partial in file #15 (t = 150s, WITH cetra.experiment_id) -> bloom lookback merges
        //     later partial and rejects it under `metadata['cetra.experiment_id'] IS NULL`.
        //   * Traces 9003 & 9004: tied start_time at t = 6s across file #0 and file #1
        //     (verifying strict `<` preserves `trace_id ASC` tie-breaking).
        //   * Trace 9005: oldest visible trace in file #0 at t = 5s covered by pending deletion.
        let mut files = Vec::with_capacity(20);
        for file_idx in 0..20_usize {
            let mut spans = Vec::with_capacity(22);
            for j in 0..20_usize {
                let trace_num = u16::try_from(file_idx * 100 + j + 1).unwrap();
                let dt_s = i64::try_from(file_idx * 10 + (j % 10)).unwrap();
                let meta: &[(&str, &str)] = if trace_num % 7 == 0 {
                    &[("env", "prod"), ("cetra.experiment_id", "exp-bulk")]
                } else {
                    &[("env", "prod")]
                };
                spans.push(make_span(
                    trace_num,
                    0,
                    dt_s,
                    &format!("bulk_{trace_num}"),
                    f64::from(trace_num),
                    meta,
                ));
            }
            if file_idx == 0 {
                spans.push(make_span(9001, 0, 2, "straddle_vf", 91.0, &[]));
                spans.push(make_span(9003, 0, 6, "tie_a", 93.0, &[]));
                spans.push(make_span(9005, 0, 5, "deleted_oldest", 95.0, &[]));
            }
            if file_idx == 1 {
                spans.push(make_span(9004, 0, 6, "tie_b", 94.0, &[]));
            }
            if file_idx == 3 {
                spans.push(make_span(9001, 1, 32, "straddle_vf", 1.0, &[]));
                spans.push(make_span(9002, 0, 35, "early_plus_exp", 92.0, &[]));
            }
            if file_idx == 15 {
                spans.push(make_span(
                    9002,
                    1,
                    150,
                    "early_plus_exp_late",
                    2.0,
                    &[("cetra.experiment_id", "exp-cross")],
                ));
            }
            files.push(write_l0_file(file_idx, spans));
        }

        // Active memtable with oldest visible spans and late span.
        let mut spans_mt = Memtable::new(Table::Spans);
        spans_mt
            .insert(
                project,
                span_rows(&[
                    make_span(9006, 0, 5, "mem_oldest_a", 96.0, &[("env", "prod")]),
                    make_span(9007, 0, 7, "mem_recent_b", 97.0, &[("env", "prod")]),
                    make_span(9008, 0, 195, "mem_late", 98.0, &[("env", "prod")]),
                ]),
                1,
            )
            .unwrap();

        let deleted_id = span_row(9005, 0, base, base).trace_id;
        let deletions: Arc<[Arc<PendingDeletion>]> = Arc::from([Arc::new(PendingDeletion {
            id: Uuid::now_v7(),
            seq: 1,
            project,
            cutoff: i64::MAX,
            registered_at: 0,
            trace_ids: HashSet::from([*deleted_id.as_bytes()]),
            users: HashSet::new(),
            sessions: HashSet::new(),
        })]);

        let projected_spans = crate::deletion::project_snapshot(
            Table::Spans,
            &spans_mt.snapshot(),
            project,
            None,
            &deletions,
        )
        .unwrap();

        let spill_dir = tempfile::tempdir().unwrap();
        let make_ctx = |pool_cap: usize| ExecContext {
            pool: GlobalPool::standalone(pool_cap),
            eval: EvalContext::new(0, CancelToken::new()),
            spill: Arc::new(SpillManager::with_fixed_cap(
                spill_dir.path().to_path_buf(),
                64 * 1024 * 1024,
            )),
            workers: Arc::new(WorkerPool::new(2).unwrap()),
            batch_size: 16,
            target_partitions: 2,
            metrics: ExecMetrics::default(),
        };
        let ctx = make_ctx(32 * 1024 * 1024);

        let schema = FileTable::Traces.column_schema();
        let trace_id_idx = schema.index_of(traces::TRACE_ID).unwrap();
        let start_time_idx = schema.index_of(traces::START_TIME).unwrap();
        let name_idx = schema.index_of(traces::NAME).unwrap();
        let cost_idx = schema.index_of(traces::COST_TOTAL).unwrap();
        let meta_idx = schema.index_of(traces::METADATA).unwrap();

        type RowTuple = (i64, [u8; 16], Option<String>, Option<f64>);

        let collect_rows =
            |source: &TracesSource, s: &ScanSpec, run_ctx: &ExecContext| -> Vec<RowTuple> {
                let streams = source.open_partitions(s, run_ctx).unwrap();
                let pool = Arc::clone(&run_ctx.pool);
                let sinks = run_pipeline(
                    run_ctx,
                    streams,
                    |_| Ok(Vec::new()),
                    move |_| Ok(CollectSink::new(&pool)),
                )
                .unwrap();
                let mut out = Vec::new();
                for sink in sinks {
                    for b in sink.into_batches() {
                        let b = b.compact(None).unwrap();
                        let ts_col = b.column(0).unwrap();
                        let id_col = b.column(1).unwrap();
                        let name_col = b.column(2).unwrap();
                        let cost_col = b.column(3).unwrap();
                        for r in 0..b.num_rows() {
                            let ts = read_ts_at(ts_col, r).unwrap();
                            let id = read_fixed16_at(id_col, r).unwrap();
                            let name = read_str_at(name_col, r).map(str::to_owned);
                            let cost = match cost_col.get_scalar(r).unwrap() {
                                ScalarValue::F64(v) => Some(v),
                                ScalarValue::Null(_) => None,
                                other => panic!("unexpected cost scalar: {other:?}"),
                            };
                            out.push((ts, id, name, cost));
                        }
                    }
                }
                out
            };

        let expected_range_topk = |source: &TracesSource,
                                   s: &ScanSpec,
                                   fetch: usize,
                                   run_ctx: &ExecContext|
         -> Vec<RowTuple> {
            let mut rows = collect_rows(source, s, run_ctx);
            rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            rows.truncate(fetch);
            rows
        };

        let visible_cut = base + 5 * 1_000_000_000; // cuts file #0 at t < 5s
        let range_src = TracesSource::new(
            StorageIo::from_store(Arc::clone(&chaos) as Arc<dyn ObjectStore>),
            project,
            files.clone(),
            projected_spans.clone(),
            HOUR1,
            Arc::clone(&deletions),
            Arc::clone(&cache),
            suspects.clone(),
            rt.handle().clone(),
        )
        .unwrap()
        .with_visible_from(Some(visible_cut));
        let widening_src = range_src.clone().with_list_mode(TraceListMode::Widening {
            fetch: 10,
            descending: false,
        });

        let proj_spec = ScanSpec {
            projection: Some(vec![start_time_idx, trace_id_idx, name_idx, cost_idx]),
            ..Default::default()
        };

        // 1. Unfiltered Widening { fetch: 10, descending: false }: bit-for-bit parity + fewer reads.
        let io_before_range = chaos.count(Call::Get);
        let range_top10 = expected_range_topk(&range_src, &proj_spec, 10, &ctx);
        let range_io = chaos.count(Call::Get) - io_before_range;

        let io_before_widening = chaos.count(Call::Get);
        let widening_top10 = collect_rows(&widening_src, &proj_spec, &ctx);
        let widening_io = chaos.count(Call::Get) - io_before_widening;

        assert_eq!(widening_top10.len(), 10);
        assert_eq!(widening_top10, range_top10);
        assert!(
            widening_io < range_io && widening_io < 20,
            "expected oldest-first to prune newer L0 files: widening_io={widening_io}, range_io={range_io}"
        );
        // Verify deleted trace 9005 and visible_from-straddling trace 9001 are absent.
        assert!(!widening_top10.iter().any(|r| r.1 == *deleted_id.as_bytes()));
        let id_9001 = *span_row(9001, 0, base, base).trace_id.as_bytes();
        assert!(!widening_top10.iter().any(|r| r.1 == id_9001));

        // 2. Tied start_time cursor `after_expr` at t = 6s (between tie_a and tie_b).
        let id_9003 = *span_row(9003, 0, base, base).trace_id.as_bytes();
        let id_9004 = *span_row(9004, 0, base, base).trace_id.as_bytes();
        let (low_tie, high_tie) = if id_9003 < id_9004 {
            (id_9003, id_9004)
        } else {
            (id_9004, id_9003)
        };
        let tie_ts = base + 6 * 1_000_000_000;
        let start_col_expr = Expr::Column {
            index: start_time_idx,
            name: traces::START_TIME.to_owned(),
            data_type: DataType::timestamp_utc(),
        };
        let trace_col_expr = Expr::Column {
            index: trace_id_idx,
            name: traces::TRACE_ID.to_owned(),
            data_type: DataType::FixedBytes16,
        };
        let tie_lit = Expr::Literal(ScalarValue::TimestampNs {
            value: tie_ts,
            utc: true,
        });
        let cursor_pred = Expr::Binary {
            left: Box::new(Expr::Binary {
                left: Box::new(start_col_expr.clone()),
                op: BinaryOp::Gt,
                right: Box::new(tie_lit.clone()),
                data_type: DataType::Bool,
            }),
            op: BinaryOp::Or,
            right: Box::new(Expr::Binary {
                left: Box::new(Expr::Binary {
                    left: Box::new(start_col_expr.clone()),
                    op: BinaryOp::Eq,
                    right: Box::new(tie_lit),
                    data_type: DataType::Bool,
                }),
                op: BinaryOp::And,
                right: Box::new(Expr::Binary {
                    left: Box::new(trace_col_expr),
                    op: BinaryOp::Gt,
                    right: Box::new(Expr::Literal(ScalarValue::FixedBytes16(low_tie))),
                    data_type: DataType::Bool,
                }),
                data_type: DataType::Bool,
            }),
            data_type: DataType::Bool,
        };
        let cursor_spec = ScanSpec {
            projection: Some(vec![start_time_idx, trace_id_idx, name_idx, cost_idx]),
            filters: vec![cursor_pred],
            ..Default::default()
        };
        let widening_after = collect_rows(&widening_src, &cursor_spec, &ctx);
        let range_after = expected_range_topk(&range_src, &cursor_spec, 10, &ctx);
        assert_eq!(widening_after, range_after);
        assert_eq!(widening_after[0].1, high_tie);

        // 3. `metadata['cetra.experiment_id'] IS NULL`: rejects trace 9002 post-merge.
        let exp_is_null = Expr::Unary {
            op: cetra_query::UnaryOp::IsNull,
            expr: Box::new(Expr::MapIndex {
                map: Box::new(Expr::Column {
                    index: meta_idx,
                    name: traces::METADATA.to_owned(),
                    data_type: DataType::MapUtf8,
                }),
                key: Box::new(Expr::Literal(ScalarValue::Utf8(
                    "cetra.experiment_id".to_owned(),
                ))),
            }),
            data_type: DataType::Bool,
        };
        let exp_spec = ScanSpec {
            projection: Some(vec![start_time_idx, trace_id_idx, name_idx, cost_idx]),
            filters: vec![exp_is_null.clone()],
            ..Default::default()
        };
        assert_eq!(
            collect_rows(&widening_src, &exp_spec, &ctx),
            expected_range_topk(&range_src, &exp_spec, 10, &ctx)
        );
        // Also start directly at t >= 34s so trace 9002 (35s in file #3 + 150s in file #15) is
        // popped in the first batch, merged via bloom lookback, and rejected by `exp_is_null`.
        let id_9002 = *span_row(9002, 0, base, base).trace_id.as_bytes();
        let exp_at_35_spec = ScanSpec {
            projection: Some(vec![start_time_idx, trace_id_idx, name_idx, cost_idx]),
            filters: vec![
                exp_is_null,
                Expr::Binary {
                    left: Box::new(start_col_expr),
                    op: BinaryOp::GtEq,
                    right: Box::new(Expr::Literal(ScalarValue::TimestampNs {
                        value: base + 34 * 1_000_000_000,
                        utc: true,
                    })),
                    data_type: DataType::Bool,
                },
            ],
            ..Default::default()
        };
        let exp_at_35_rows = collect_rows(&widening_src, &exp_at_35_spec, &ctx);
        assert_eq!(
            exp_at_35_rows,
            expected_range_topk(&range_src, &exp_at_35_spec, 10, &ctx)
        );
        assert!(!exp_at_35_rows.iter().any(|r| r.1 == id_9002));

        // 4. `lookback == 0` across >= 2 files + cross-file partials.
        let range_lb0 = TracesSource::new(
            StorageIo::from_store(Arc::clone(&chaos) as Arc<dyn ObjectStore>),
            project,
            files.clone(),
            projected_spans,
            0,
            Arc::clone(&deletions),
            Arc::clone(&cache),
            suspects.clone(),
            rt.handle().clone(),
        )
        .unwrap();
        let widening_lb0 = range_lb0.clone().with_list_mode(TraceListMode::Widening {
            fetch: 10,
            descending: false,
        });
        assert_eq!(
            collect_rows(&widening_lb0, &exp_spec, &ctx),
            expected_range_topk(&range_lb0, &exp_spec, 10, &ctx)
        );

        // 5. Multi-slice spillover across the `a + 15m` boundary: Slice 0 holds 3 traces,
        //    Slice 1 holds 7 traces, so fetch=6 continues from Slice 0 into Slice 1.
        let slice_f0 = write_l0_file(
            21,
            vec![
                make_span(9101, 0, 2_000, "s1_a", 1.0, &[]),
                make_span(9102, 0, 2_100, "s1_b", 2.0, &[]),
                make_span(9103, 0, 2_200, "s1_c", 3.0, &[]),
                make_span(9104, 0, 2_300, "s1_d", 4.0, &[]),
            ],
        );
        let slice_f1 = write_l0_file(
            22,
            vec![
                make_span(9105, 0, 1_900, "s1_e", 5.0, &[]),
                make_span(9106, 0, 1_800, "s1_f", 6.0, &[]),
                make_span(9107, 0, 100, "s0_a", 7.0, &[]),
                make_span(9108, 0, 200, "s0_b", 8.0, &[]),
            ],
        );
        let slice_f2 = write_l0_file(
            23,
            vec![
                make_span(9109, 0, 300, "s0_c", 9.0, &[]),
                make_span(9110, 0, 2_400, "s1_g", 10.0, &[]),
            ],
        );
        let empty_mem = crate::deletion::project_snapshot(
            Table::Spans,
            &Memtable::new(Table::Spans).snapshot(),
            project,
            None,
            &[],
        )
        .unwrap();
        let multi_slice_range = TracesSource::new(
            StorageIo::from_store(Arc::clone(&chaos) as Arc<dyn ObjectStore>),
            project,
            vec![slice_f0, slice_f1, slice_f2],
            empty_mem,
            HOUR1,
            Arc::from([]),
            Arc::clone(&cache),
            suspects,
            rt.handle().clone(),
        )
        .unwrap();
        let multi_slice_widening =
            multi_slice_range
                .clone()
                .with_list_mode(TraceListMode::Widening {
                    fetch: 6,
                    descending: false,
                });
        assert_eq!(
            collect_rows(&multi_slice_widening, &proj_spec, &ctx),
            expected_range_topk(&multi_slice_range, &proj_spec, 6, &ctx)
        );

        // 6. Selective late-file filter (exhausting MAX_NEWEST_FIRST_FILES -> fallback)
        //    AND tight memory pool fallback.
        let selective_spec = ScanSpec {
            projection: Some(vec![start_time_idx, trace_id_idx, name_idx, cost_idx]),
            filters: vec![Expr::Binary {
                left: Box::new(Expr::Column {
                    index: name_idx,
                    name: traces::NAME.to_owned(),
                    data_type: DataType::Utf8,
                }),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Literal(ScalarValue::Utf8("bulk_1905".to_owned()))),
                data_type: DataType::Bool,
            }],
            ..Default::default()
        };
        let selective_rows = collect_rows(&widening_src, &selective_spec, &ctx);
        assert!(!selective_rows.is_empty());
        assert_eq!(
            selective_rows,
            expected_range_topk(&range_src, &selective_spec, 10, &ctx)
        );

        let tight_ctx = make_ctx(64 * 1024);
        assert_eq!(
            collect_rows(&widening_src, &proj_spec, &tight_ctx),
            expected_range_topk(&range_src, &proj_spec, 10, &tight_ctx)
        );
    }

    #[test]
    fn widening_newest_first_single_slice_matches_range_with_multi_wave_and_projection() {
        use std::collections::BTreeSet;

        use cetra_core::span::Span;
        use cetra_format::{CetraFileMeta, SliceReader};
        use cetra_query::exec::{CollectSink, ExecMetrics, SpillManager, WorkerPool};
        use object_store::ObjectStore;
        use object_store::ObjectStoreExt;
        use object_store::path::Path as ObjectPath;

        use crate::catalog::FileId;
        use crate::format_io::write_file_batch;
        use crate::memtable::Memtable;
        use crate::partials::partials_from_spans_batch;
        use crate::test_support::{span_row, span_rows};
        use crate::wal::Table;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let inner: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let cache = Arc::new(MetadataCache::new(32 * 1024 * 1024));
        let suspects = Suspects::new(Arc::new(crate::verify::VerifyQueue::default()));
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().unwrap();

        let base = 20_000 * DAY_NS;
        let day = day_of_ns(base).unwrap();

        // 400 traces (> NEWEST_FIRST_MIN_BATCH_K = 256) distributed across 12 overlapping L0 files.
        // 6 matching traces lie in oldest indices 0..144 and 6 lie in newest indices 256..400,
        // with 0 matching traces in 144..256. Thus in BOTH DESC and ASC, Wave 1 (batch_k = 256)
        // yields 6 winners (< fetch = 10) and keeps `winner_batches` non-empty into Wave 2.
        let matching_indices: BTreeSet<usize> =
            [10, 30, 50, 70, 90, 110, 270, 290, 310, 330, 350, 370]
                .into_iter()
                .collect();

        let mut file_spans: Vec<Vec<Span>> = vec![Vec::new(); 12];
        for i in 0..400_usize {
            let trace_num = u16::try_from(i + 1).unwrap();
            let ts = base + i64::try_from(i).unwrap() * 1_000_000_000;
            let is_match = matching_indices.contains(&i);
            let mut root = span_row(trace_num, 0, ts, ts + 500);
            root.name = if is_match {
                "target_match".to_owned()
            } else {
                format!("other_{i}")
            };
            root.cost_total = Some(1.0 + (i as f64) * 0.25);
            let root_id = root.span_id;
            file_spans[i % 12].push(root);

            // Cross-file split partials on every 5th trace (including all 12 matching traces).
            if i.is_multiple_of(5) {
                let mut child = span_row(trace_num, 1, ts + 200_000_000, ts + 500);
                child.parent_span_id = Some(root_id);
                child.name = "child_span".to_owned();
                child.cost_total = Some(2.5);
                file_spans[(i + 5) % 12].push(child);
            }
        }

        let files: Vec<Arc<FileMeta>> = file_spans
            .into_iter()
            .enumerate()
            .map(|(idx, spans)| {
                let batch = partials_from_spans_batch(&span_rows(&spans)).unwrap();
                let written = write_file_batch(FileTable::Traces, 0, &[Arc::new(batch)]).unwrap();
                let path = format!("tables/traces/mw_l0_{idx:02}.statam");
                let size = written.bytes.len() as u64;
                rt.block_on(inner.put(
                    &ObjectPath::from(path.as_str()),
                    written.bytes.clone().into(),
                ))
                .unwrap();
                let meta = Arc::new(
                    CetraFileMeta::read_from_with_hint(
                        &SliceReader::new(written.bytes),
                        Some(written.footer_size.max(8)),
                    )
                    .unwrap(),
                );
                let id = FileId::new_v7();
                cache.insert_cetra(id, meta);
                Arc::new(FileMeta {
                    id,
                    table: FileTable::Traces,
                    project,
                    day,
                    level: 0,
                    path,
                    size,
                    footer_size: written.footer_size.max(8),
                    rows: written.rows,
                    min_time: written.min_time,
                    max_time: written.max_time,
                    min_ingest_time: written.min_ingest_time,
                    max_ingest_time: written.max_ingest_time,
                    fully_merged: false,
                    deletions_applied_seq: 0,
                    pack: None,
                })
            })
            .collect();

        let empty_mem = crate::deletion::project_snapshot(
            Table::Spans,
            &Memtable::new(Table::Spans).snapshot(),
            project,
            None,
            &[],
        )
        .unwrap();

        let spill_dir = tempfile::tempdir().unwrap();
        let make_ctx = |pool_cap: usize| ExecContext {
            pool: GlobalPool::standalone(pool_cap),
            eval: EvalContext::new(0, CancelToken::new()),
            spill: Arc::new(SpillManager::with_fixed_cap(
                spill_dir.path().to_path_buf(),
                64 * 1024 * 1024,
            )),
            workers: Arc::new(WorkerPool::new(2).unwrap()),
            batch_size: 16,
            target_partitions: 2,
            metrics: ExecMetrics::default(),
        };
        let ctx = make_ctx(32 * 1024 * 1024);
        let tight_ctx = make_ctx(64 * 1024);

        let schema = FileTable::Traces.column_schema();
        let start_time_idx = schema.index_of(traces::START_TIME).unwrap();
        let trace_id_idx = schema.index_of(traces::TRACE_ID).unwrap();
        let name_idx = schema.index_of(traces::NAME).unwrap();
        let span_count_idx = schema.index_of(traces::SPAN_COUNT).unwrap();
        let cost_idx = schema.index_of(traces::COST_TOTAL).unwrap();

        type RowTuple = (i64, [u8; 16], Option<String>, Option<i64>, Option<f64>);

        let collect_rows =
            |source: &TracesSource, s: &ScanSpec, run_ctx: &ExecContext| -> Vec<RowTuple> {
                let streams = source.open_partitions(s, run_ctx).unwrap();
                let pool = Arc::clone(&run_ctx.pool);
                let sinks = run_pipeline(
                    run_ctx,
                    streams,
                    |_| Ok(Vec::new()),
                    move |_| Ok(CollectSink::new(&pool)),
                )
                .unwrap();
                let mut out = Vec::new();
                for sink in sinks {
                    for b in sink.into_batches() {
                        let b = b.compact(None).unwrap();
                        let ts_col = b.column(0).unwrap();
                        let id_col = b.column(1).unwrap();
                        let name_col = b.column(2).unwrap();
                        let count_col = b.column(3).unwrap();
                        let cost_col = b.column(4).unwrap();
                        for r in 0..b.num_rows() {
                            let ts = read_ts_at(ts_col, r).unwrap();
                            let id = read_fixed16_at(id_col, r).unwrap();
                            let name = read_str_at(name_col, r).map(str::to_owned);
                            let span_count = read_i64_at(count_col, r);
                            let cost = match cost_col.get_scalar(r).unwrap() {
                                ScalarValue::F64(v) => Some(v),
                                ScalarValue::Null(_) => None,
                                other => panic!("unexpected cost scalar: {other:?}"),
                            };
                            out.push((ts, id, name, span_count, cost));
                        }
                    }
                }
                out
            };

        let expected_range_topk = |source: &TracesSource,
                                   s: &ScanSpec,
                                   fetch: usize,
                                   descending: bool,
                                   run_ctx: &ExecContext|
         -> Vec<RowTuple> {
            let mut rows = collect_rows(source, s, run_ctx);
            if descending {
                rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
            } else {
                rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            }
            rows.truncate(fetch);
            rows
        };

        let spec = ScanSpec {
            projection: Some(vec![
                start_time_idx,
                trace_id_idx,
                name_idx,
                span_count_idx,
                cost_idx,
            ]),
            filters: vec![Expr::Binary {
                left: Box::new(Expr::Column {
                    index: name_idx,
                    name: traces::NAME.to_owned(),
                    data_type: DataType::Utf8,
                }),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Literal(ScalarValue::Utf8("target_match".to_owned()))),
                data_type: DataType::Bool,
            }],
            ..Default::default()
        };

        let range_src = TracesSource::new(
            StorageIo::from_store(Arc::clone(&inner)),
            project,
            files,
            empty_mem,
            HOUR1,
            Arc::from([]),
            cache,
            suspects,
            rt.handle().clone(),
        )
        .unwrap();

        for descending in [true, false] {
            let widening_src = range_src.clone().with_list_mode(TraceListMode::Widening {
                fetch: 10,
                descending,
            });
            let range_rows = expected_range_topk(&range_src, &spec, 10, descending, &ctx);
            let widening_rows = collect_rows(&widening_src, &spec, &ctx);
            assert_eq!(ctx.pool.reserved(), 0);
            assert_eq!(widening_rows.len(), 10);
            assert_eq!(widening_rows, range_rows);
            for row in &widening_rows {
                assert_eq!(row.2.as_deref(), Some("target_match"));
                assert_eq!(row.3, Some(2));
                assert!(row.4.is_some_and(|c| c > 2.5));
            }

            // Out-of-order projection omitting both sort keys (`start_time`, `trace_id`)
            // exercises `project_and_buffer_batches(..., Some(res.batches_res), ...)` directly.
            let no_sort_spec = ScanSpec {
                projection: Some(vec![span_count_idx, name_idx]),
                filters: spec.filters.clone(),
                ..Default::default()
            };
            let streams = widening_src.open_partitions(&no_sort_spec, &ctx).unwrap();
            let pool = Arc::clone(&ctx.pool);
            let sinks = run_pipeline(
                &ctx,
                streams,
                |_| Ok(Vec::new()),
                move |_| Ok(CollectSink::new(&pool)),
            )
            .unwrap();
            let mut no_sort_rows = Vec::new();
            for sink in sinks {
                for b in sink.into_batches() {
                    let b = b.compact(None).unwrap();
                    assert_eq!(b.columns().len(), 2);
                    let count_col = b.column(0).unwrap();
                    let name_col = b.column(1).unwrap();
                    for r in 0..b.num_rows() {
                        no_sort_rows.push((
                            read_i64_at(count_col, r),
                            read_str_at(name_col, r).map(str::to_owned),
                        ));
                    }
                }
            }
            assert_eq!(ctx.pool.reserved(), 0);
            let expected_no_sort: Vec<(Option<i64>, Option<String>)> =
                widening_rows.iter().map(|r| (r.3, r.2.clone())).collect();
            assert_eq!(no_sort_rows, expected_no_sort);

            let range_tight = expected_range_topk(&range_src, &spec, 10, descending, &tight_ctx);
            let widening_tight = collect_rows(&widening_src, &spec, &tight_ctx);
            assert_eq!(tight_ctx.pool.reserved(), 0);
            assert_eq!(widening_tight, range_tight);
        }
    }

    #[test]
    fn widening_newest_first_skips_empty_first_slice_and_short_circuits_second_slice() {
        use cetra_core::span::Span;
        use cetra_format::{CetraFileMeta, SliceReader};
        use cetra_query::exec::{CollectSink, ExecMetrics, SpillManager, WorkerPool};
        use object_store::ObjectStore;
        use object_store::ObjectStoreExt;
        use object_store::path::Path as ObjectPath;

        use crate::catalog::FileId;
        use crate::format_io::write_file_batch;
        use crate::memtable::Memtable;
        use crate::partials::partials_from_spans_batch;
        use crate::test_support::{Call, ChaosStore, span_row, span_rows};
        use crate::wal::Table;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let inner: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let chaos = Arc::new(ChaosStore::new(Arc::clone(&inner)));
        let cache = Arc::new(MetadataCache::new(32 * 1024 * 1024));
        let suspects = Suspects::new(Arc::new(crate::verify::VerifyQueue::default()));
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().unwrap();

        let now = 20_000 * DAY_NS + 4 * HOUR1;
        let day = day_of_ns(now).unwrap();

        let write_l0_file = |idx: usize, spans: Vec<Span>| -> Arc<FileMeta> {
            let batch = partials_from_spans_batch(&span_rows(&spans)).unwrap();
            let written = write_file_batch(FileTable::Traces, 0, &[Arc::new(batch)]).unwrap();
            let path = format!("tables/traces/skip_slice_{idx:02}.statam");
            let size = written.bytes.len() as u64;
            rt.block_on(inner.put(
                &ObjectPath::from(path.as_str()),
                written.bytes.clone().into(),
            ))
            .unwrap();
            let meta = Arc::new(
                CetraFileMeta::read_from_with_hint(
                    &SliceReader::new(written.bytes),
                    Some(written.footer_size.max(8)),
                )
                .unwrap(),
            );
            let id = FileId::new_v7();
            cache.insert_cetra(id, meta);
            Arc::new(FileMeta {
                id,
                table: FileTable::Traces,
                project,
                day,
                level: 0,
                path,
                size,
                footer_size: written.footer_size.max(8),
                rows: written.rows,
                min_time: written.min_time,
                max_time: written.max_time,
                min_ingest_time: written.min_ingest_time,
                max_ingest_time: written.max_ingest_time,
                fully_merged: false,
                deletions_applied_seq: 0,
                pack: None,
            })
        };

        // Slice 0: [now - 15m, now] -> empty.
        // Slice 1: [now - 1h, now - 15m - 1] -> 10 traces across 2 files at ~now - 30m.
        // Slice 2+: [now - 3h, now - 1h - 1] -> older file at now - 3h (never read if short-circuited).
        let mid_ts = now - 30 * 60 * 1_000_000_000;
        let mut f0_spans = Vec::new();
        let mut f1_spans = Vec::new();
        for i in 0..10_usize {
            let trace_num = u16::try_from(i + 1).unwrap();
            let ts = mid_ts + i64::try_from(i).unwrap() * 1_000_000_000;
            let mut sp = span_row(trace_num, 0, ts, ts + 500);
            sp.name = format!("slice1_{i}");
            sp.cost_total = Some(10.0 + i as f64);
            if i % 2 == 0 {
                f0_spans.push(sp);
            } else {
                f1_spans.push(sp);
            }
        }
        let f0 = write_l0_file(0, f0_spans);
        let f1 = write_l0_file(1, f1_spans);

        let old_ts = now - 3 * HOUR1;
        let mut all_files = vec![f0, f1];
        for file_idx in 2..7_usize {
            let mut spans = Vec::new();
            for i in 0..4_usize {
                let trace_num = u16::try_from(file_idx * 100 + i).unwrap();
                let ts = old_ts + i64::try_from(file_idx * 10 + i).unwrap() * 1_000_000_000;
                let mut sp = span_row(trace_num, 0, ts, ts + 500);
                sp.name = format!("slice2_{file_idx}_{i}");
                sp.cost_total = Some(1.0 + i as f64);
                spans.push(sp);
            }
            all_files.push(write_l0_file(file_idx, spans));
        }

        let empty_mem = crate::deletion::project_snapshot(
            Table::Spans,
            &Memtable::new(Table::Spans).snapshot(),
            project,
            None,
            &[],
        )
        .unwrap();

        let spill_dir = tempfile::tempdir().unwrap();
        let ctx = ExecContext {
            pool: GlobalPool::standalone(32 * 1024 * 1024),
            eval: EvalContext::new(0, CancelToken::new()),
            spill: Arc::new(SpillManager::with_fixed_cap(
                spill_dir.path().to_path_buf(),
                64 * 1024 * 1024,
            )),
            workers: Arc::new(WorkerPool::new(2).unwrap()),
            batch_size: 16,
            target_partitions: 2,
            metrics: ExecMetrics::default(),
        };

        let schema = FileTable::Traces.column_schema();
        let start_time_idx = schema.index_of(traces::START_TIME).unwrap();
        let trace_id_idx = schema.index_of(traces::TRACE_ID).unwrap();
        let name_idx = schema.index_of(traces::NAME).unwrap();
        let cost_idx = schema.index_of(traces::COST_TOTAL).unwrap();

        let spec = ScanSpec {
            projection: Some(vec![start_time_idx, trace_id_idx, name_idx, cost_idx]),
            time_range: TimeRangeHint {
                min_ns: None,
                max_ns: Some(now),
                around_ns: None,
            },
            ..Default::default()
        };

        let range_src = TracesSource::new(
            StorageIo::from_remote_store(Arc::clone(&chaos) as Arc<dyn ObjectStore>),
            project,
            all_files,
            empty_mem,
            HOUR1,
            Arc::from([]),
            cache,
            suspects,
            rt.handle().clone(),
        )
        .unwrap();
        let widening_src = range_src.clone().with_list_mode(TraceListMode::Widening {
            fetch: 6,
            descending: true,
        });

        type RowTuple = (i64, [u8; 16], Option<String>, Option<f64>);
        let collect_rows = |source: &TracesSource| -> Vec<RowTuple> {
            let streams = source.open_partitions(&spec, &ctx).unwrap();
            let pool = Arc::clone(&ctx.pool);
            let sinks = run_pipeline(
                &ctx,
                streams,
                |_| Ok(Vec::new()),
                move |_| Ok(CollectSink::new(&pool)),
            )
            .unwrap();
            let mut out = Vec::new();
            for sink in sinks {
                for b in sink.into_batches() {
                    let b = b.compact(None).unwrap();
                    let ts_col = b.column(0).unwrap();
                    let id_col = b.column(1).unwrap();
                    let name_col = b.column(2).unwrap();
                    let cost_col = b.column(3).unwrap();
                    for r in 0..b.num_rows() {
                        let ts = read_ts_at(ts_col, r).unwrap();
                        let id = read_fixed16_at(id_col, r).unwrap();
                        let name = read_str_at(name_col, r).map(str::to_owned);
                        let cost = match cost_col.get_scalar(r).unwrap() {
                            ScalarValue::F64(v) => Some(v),
                            ScalarValue::Null(_) => None,
                            other => panic!("unexpected cost scalar: {other:?}"),
                        };
                        out.push((ts, id, name, cost));
                    }
                }
            }
            out
        };

        let io_before_range = chaos.count(Call::Get);
        let mut range_rows = collect_rows(&range_src);
        let range_io = chaos.count(Call::Get) - io_before_range;
        assert_eq!(ctx.pool.reserved(), 0);
        range_rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        range_rows.truncate(6);

        let io_before_widening = chaos.count(Call::Get);
        let widening_rows = collect_rows(&widening_src);
        let widening_io = chaos.count(Call::Get) - io_before_widening;
        assert_eq!(ctx.pool.reserved(), 0);

        assert_eq!(widening_rows.len(), 6);
        assert_eq!(widening_rows, range_rows);
        // 6 GETs = 2 (slice 0 lookback-padded scan) + 2 (slice 1 discovery)
        // + 2 (slice 1 single-pass merge), skipping Phase 2 and slice 2 (range mode: 7 GETs).
        assert_eq!(widening_io, 6);
        assert!(
            widening_io < range_io,
            "expected widening to skip slice 2 and Phase 2: widening_io={widening_io}, range_io={range_io}"
        );

        // Out-of-order projection omitting both sort keys (`start_time`, `trace_id`).
        let span_count_idx = schema.index_of(traces::SPAN_COUNT).unwrap();
        let no_sort_spec = ScanSpec {
            projection: Some(vec![span_count_idx, name_idx]),
            time_range: spec.time_range,
            ..Default::default()
        };
        let streams = widening_src.open_partitions(&no_sort_spec, &ctx).unwrap();
        let pool = Arc::clone(&ctx.pool);
        let sinks = run_pipeline(
            &ctx,
            streams,
            |_| Ok(Vec::new()),
            move |_| Ok(CollectSink::new(&pool)),
        )
        .unwrap();
        let mut no_sort_rows = Vec::new();
        for sink in sinks {
            for b in sink.into_batches() {
                let b = b.compact(None).unwrap();
                assert_eq!(b.columns().len(), 2);
                let count_col = b.column(0).unwrap();
                let name_col = b.column(1).unwrap();
                for r in 0..b.num_rows() {
                    no_sort_rows.push((
                        read_i64_at(count_col, r),
                        read_str_at(name_col, r).map(str::to_owned),
                    ));
                }
            }
        }
        assert_eq!(ctx.pool.reserved(), 0);
        let expected_no_sort: Vec<(Option<i64>, Option<String>)> = widening_rows
            .iter()
            .map(|r| (Some(1), r.2.clone()))
            .collect();
        assert_eq!(no_sort_rows, expected_no_sort);
    }

    #[test]
    fn widening_discovery_does_not_populate_uncached_mem_partials_and_matches_cached() {
        use std::sync::OnceLock;

        use cetra_query::exec::{CollectSink, ExecMetrics, SpillManager, WorkerPool};
        use object_store::ObjectStore;

        use crate::deletion::project_snapshot;
        use crate::memtable::PartitionKey;
        use crate::test_support::{span_row, span_rows};
        use crate::wal::Table;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let cache = Arc::new(MetadataCache::new(8 * 1024 * 1024));
        let suspects = Suspects::new(Arc::new(crate::verify::VerifyQueue::default()));
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().unwrap();

        let win_min = 20_000 * DAY_NS + HOUR1;
        let win_max = win_min + 10 * 60 * 1_000_000_000; // <= MIN15 so slice 0 is [win_min, win_max]
        let day = day_of_ns(win_min).unwrap();

        // Batch 0:
        // - trace 1: root BEFORE win_min, child INSIDE [win_min, win_max] -> MIN(start_time) < win_min (excluded).
        // - trace 2: single span near win_min (earliest in-window).
        // - trace 3: single span in-window.
        let mut t1_root = span_row(1, 0, win_min - 5_000_000_000, win_min);
        t1_root.name = "excluded_before_win".to_owned();
        t1_root.cost_total = Some(10.0);
        let t1_root_id = t1_root.span_id;
        let mut t1_child = span_row(1, 1, win_min + 2_000_000_000, win_min);
        t1_child.parent_span_id = Some(t1_root_id);
        t1_child.name = "child_in_win".to_owned();
        t1_child.cost_total = Some(1.0);

        let mut t2 = span_row(2, 0, win_min + 1_000_000_000, win_min);
        t2.name = "in_win_t2".to_owned();
        t2.cost_total = Some(2.0);
        let mut t3 = span_row(3, 0, win_min + 3_000_000_000, win_min);
        t3.name = "in_win_t3".to_owned();
        t3.cost_total = Some(3.0);
        let batch0 = span_rows(&[t1_root, t1_child, t2, t3]);

        // Batch 1: traces 4, 5 in-window.
        let mut t4 = span_row(4, 0, win_min + 4_000_000_000, win_min);
        t4.name = "in_win_t4".to_owned();
        t4.cost_total = Some(4.0);
        let mut t5 = span_row(5, 0, win_min + 5_000_000_000, win_min);
        t5.name = "in_win_t5".to_owned();
        t5.cost_total = Some(5.0);
        let batch1 = span_rows(&[t4, t5]);

        // Batch 2:
        // - trace 6: single span in-window.
        // - trace 7: root INSIDE [win_min, win_max], child AFTER win_max -> included (latest in-window).
        let mut t6 = span_row(6, 0, win_min + 6_000_000_000, win_min);
        t6.name = "in_win_t6".to_owned();
        t6.cost_total = Some(6.0);
        let mut t7_root = span_row(7, 0, win_max - 1_000_000_000, win_max);
        t7_root.name = "included_boundary_t7".to_owned();
        t7_root.cost_total = Some(7.0);
        let t7_root_id = t7_root.span_id;
        let mut t7_child = span_row(7, 1, win_max + 5_000_000_000, win_max);
        t7_child.parent_span_id = Some(t7_root_id);
        t7_child.name = "child_after_win".to_owned();
        t7_child.cost_total = Some(2.5);
        let batch2 = span_rows(&[t6, t7_root, t7_child]);

        // Batch 3: trace 8 in-window.
        let mut t8 = span_row(8, 0, win_min + 7_000_000_000, win_min);
        t8.name = "in_win_t8".to_owned();
        t8.cost_total = Some(8.0);
        let batch3 = span_rows(&[t8]);

        // Batch 4: 0-row MemBatch with explicit in-window bounds so `select_mem_batches` selects it
        // and `scan_mem_candidate_discovery`'s `num_rows() == 0` guard is exercised.
        let empty_raw = Batch::empty(FileTable::Spans.column_schema());

        let build_snapshot = |prewarm: bool| -> (Arc<MemSnapshot>, ProjectMemSnapshot) {
            let mut mems = vec![
                MemBatch::from_batch(Table::Spans, batch0.clone()).unwrap(),
                MemBatch::from_batch(Table::Spans, batch1.clone()).unwrap(),
                MemBatch::from_batch(Table::Spans, batch2.clone()).unwrap(),
                MemBatch::from_batch(Table::Spans, batch3.clone()).unwrap(),
                MemBatch {
                    batch: Arc::new(empty_raw.clone()),
                    min_time: win_min,
                    max_time: win_max,
                    min_ingest_time: win_min,
                    bytes: 0,
                    partials: Arc::new(OnceLock::new()),
                },
            ];
            if prewarm {
                for m in &mut mems {
                    let _ = m.trace_partials().unwrap();
                }
            }
            let mut partitions = BTreeMap::new();
            partitions.insert(PartitionKey { project, day }, mems);
            let raw_snap = Arc::new(MemSnapshot { partitions });
            let proj_snap = project_snapshot(Table::Spans, &raw_snap, project, None, &[]).unwrap();
            (raw_snap, proj_snap)
        };

        let (uncached_raw, uncached_mem) = build_snapshot(false);
        let (_cached_raw, cached_mem) = build_snapshot(true);

        let spill_dir = tempfile::tempdir().unwrap();
        let ctx = ExecContext {
            pool: GlobalPool::standalone(32 * 1024 * 1024),
            eval: EvalContext::new(0, CancelToken::new()),
            spill: Arc::new(SpillManager::with_fixed_cap(
                spill_dir.path().to_path_buf(),
                64 * 1024 * 1024,
            )),
            workers: Arc::new(WorkerPool::new(2).unwrap()),
            batch_size: 16,
            target_partitions: 2,
            metrics: ExecMetrics::default(),
        };

        let schema = FileTable::Traces.column_schema();
        let start_time_idx = schema.index_of(traces::START_TIME).unwrap();
        let trace_id_idx = schema.index_of(traces::TRACE_ID).unwrap();
        let name_idx = schema.index_of(traces::NAME).unwrap();
        let span_count_idx = schema.index_of(traces::SPAN_COUNT).unwrap();
        let cost_idx = schema.index_of(traces::COST_TOTAL).unwrap();

        let spec = ScanSpec {
            projection: Some(vec![
                start_time_idx,
                trace_id_idx,
                name_idx,
                span_count_idx,
                cost_idx,
            ]),
            time_range: TimeRangeHint {
                min_ns: Some(win_min),
                max_ns: Some(win_max),
                around_ns: None,
            },
            ..Default::default()
        };

        let uncached_base = TracesSource::new(
            StorageIo::from_store(Arc::clone(&store)),
            project,
            Vec::new(),
            uncached_mem,
            HOUR1,
            Arc::from([]),
            Arc::clone(&cache),
            suspects.clone(),
            rt.handle().clone(),
        )
        .unwrap();
        let cached_base = TracesSource::new(
            StorageIo::from_store(store),
            project,
            Vec::new(),
            cached_mem,
            HOUR1,
            Arc::from([]),
            cache,
            suspects,
            rt.handle().clone(),
        )
        .unwrap();

        type RowTuple = (i64, [u8; 16], Option<String>, Option<i64>, Option<f64>);
        let collect_rows = |source: &TracesSource| -> Vec<RowTuple> {
            let streams = source.open_partitions(&spec, &ctx).unwrap();
            let pool = Arc::clone(&ctx.pool);
            let sinks = run_pipeline(
                &ctx,
                streams,
                |_| Ok(Vec::new()),
                move |_| Ok(CollectSink::new(&pool)),
            )
            .unwrap();
            let mut out = Vec::new();
            for sink in sinks {
                for b in sink.into_batches() {
                    let b = b.compact(None).unwrap();
                    let ts_col = b.column(0).unwrap();
                    let id_col = b.column(1).unwrap();
                    let name_col = b.column(2).unwrap();
                    let count_col = b.column(3).unwrap();
                    let cost_col = b.column(4).unwrap();
                    for r in 0..b.num_rows() {
                        let ts = read_ts_at(ts_col, r).unwrap();
                        let id = read_fixed16_at(id_col, r).unwrap();
                        let name = read_str_at(name_col, r).map(str::to_owned);
                        let span_count = read_i64_at(count_col, r);
                        let cost = read_f64_at(cost_col, r);
                        out.push((ts, id, name, span_count, cost));
                    }
                }
            }
            out
        };

        let excluded_id = span_row(1, 0, win_min, win_min)
            .trace_id
            .as_bytes()
            .to_owned();
        let included_boundary_id = span_row(7, 0, win_min, win_min)
            .trace_id
            .as_bytes()
            .to_owned();

        for descending in [true, false] {
            let uncached_src = uncached_base
                .clone()
                .with_list_mode(TraceListMode::Widening {
                    fetch: 5,
                    descending,
                });
            let cached_src = cached_base.clone().with_list_mode(TraceListMode::Widening {
                fetch: 5,
                descending,
            });
            let uncached_rows = collect_rows(&uncached_src);
            let cached_rows = collect_rows(&cached_src);
            assert_eq!(ctx.pool.reserved(), 0);
            assert_eq!(uncached_rows.len(), 5);
            assert_eq!(uncached_rows, cached_rows);
            assert!(
                uncached_rows.iter().all(|r| r.1 != excluded_id),
                "trace 1 with root before win_min must be excluded (descending={descending})"
            );
            if descending {
                assert_eq!(uncached_rows[0].1, included_boundary_id);
                assert_eq!(uncached_rows[0].3, Some(2));
                assert_eq!(uncached_rows[0].4, Some(9.5));
            }
        }

        for batches in uncached_raw.partitions.values() {
            for mem_batch in batches {
                assert!(
                    mem_batch.cached_trace_partials().is_none(),
                    "uncached MemBatch partials must remain unpopulated after widening discovery"
                );
            }
        }
    }

    #[test]
    fn mem_partials_stream_trace_id_prefilter_skips_non_matching_batches_and_handles_selections() {
        use cetra_query::exec::{CollectSink, ExecMetrics, SpillManager, WorkerPool};
        use object_store::ObjectStore;

        use crate::deletion::project_snapshot;
        use crate::memtable::PartitionKey;
        use crate::test_support::{span_row, span_rows};
        use crate::wal::Table;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let cache = Arc::new(MetadataCache::new(8 * 1024 * 1024));
        let suspects = Suspects::new(Arc::new(crate::verify::VerifyQueue::default()));
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().unwrap();

        let base = 20_000 * DAY_NS + 2 * HOUR1;
        let day = day_of_ns(base).unwrap();

        let target_a = span_row(100, 0, base, base).trace_id;
        let target_b = span_row(200, 0, base, base).trace_id;
        let target_hidden = span_row(300, 0, base, base).trace_id;

        // Build 10 raw batches; only batch 2 and batch 7 contain active target rows.
        let mut raw_batches: Vec<Batch> = Vec::with_capacity(10);
        for idx in 0..10_usize {
            let ts = base + i64::try_from(idx).unwrap() * 10_000_000_000;
            let batch = match idx {
                2 => {
                    // Selection::Mask hiding row 1 (`target_hidden`) and row 2 (extra `target_a` span).
                    let mut a_root = span_row(100, 0, ts, ts);
                    a_root.end_time = ts + 1_000;
                    a_root.name = "trace_a_root".to_owned();
                    a_root.input_preview = Some("prompt_a".to_owned());
                    a_root.output_preview = Some("reply_a_root".to_owned());
                    a_root.total_tokens = Some(15);
                    a_root.cost_total = Some(0.15);

                    let mut hidden = span_row(300, 0, ts + 100, ts);
                    hidden.name = "masked_out_target".to_owned();
                    hidden.total_tokens = Some(99);
                    hidden.cost_total = Some(9.99);

                    let mut a_masked = span_row(100, 2, ts + 200, ts);
                    a_masked.name = "masked_out_a".to_owned();
                    a_masked.total_tokens = Some(500);
                    a_masked.cost_total = Some(5.0);

                    let mut other = span_row(50, 0, ts + 300, ts);
                    other.name = "other_in_mask_batch".to_owned();

                    let raw = span_rows(&[a_root, hidden, a_masked, other]);
                    let bm = Bitmap::from_bools(&[true, false, false, true]);
                    raw.with_selection(Selection::Mask(bm)).unwrap()
                }
                7 => {
                    // Selection::Indices keeping row 1 (second span of `target_a`) and row 3 (`target_b`),
                    // while hiding row 0 (non-target) and row 2 (`target_hidden`).
                    let other = span_row(51, 0, ts, ts);

                    let mut a_child = span_row(100, 1, ts + 2_000_000_000, ts);
                    a_child.parent_span_id = Some(span_row(100, 0, ts, ts).span_id);
                    a_child.end_time = ts + 5_000_000_000;
                    a_child.name = "trace_a_child".to_owned();
                    a_child.output_preview = Some("reply_a_child".to_owned());
                    a_child.total_tokens = Some(25);
                    a_child.cost_total = Some(0.25);

                    let mut hidden = span_row(300, 1, ts + 3_000_000_000, ts);
                    hidden.name = "indices_hidden_target".to_owned();

                    let mut b_root = span_row(200, 0, ts + 1_000_000_000, ts);
                    b_root.end_time = ts + 1_500_000_000;
                    b_root.name = "trace_b".to_owned();
                    b_root.input_preview = Some("prompt_b".to_owned());
                    b_root.output_preview = Some("reply_b".to_owned());
                    b_root.total_tokens = Some(30);
                    b_root.cost_total = Some(0.30);

                    let raw = span_rows(&[other, a_child, hidden, b_root]);
                    raw.with_selection(Selection::Indices(vec![1, 3])).unwrap()
                }
                _ => {
                    let s1 = span_row(u16::try_from(idx + 1).unwrap(), 0, ts, ts);
                    let mut s2 = span_row(u16::try_from(idx + 1).unwrap(), 1, ts + 500, ts);
                    s2.parent_span_id = Some(s1.span_id);
                    span_rows(&[s1, s2])
                }
            };
            raw_batches.push(batch);
        }

        let build_snapshot = |prewarm: bool| -> (Arc<MemSnapshot>, ProjectMemSnapshot) {
            let mems: Vec<MemBatch> = raw_batches
                .iter()
                .map(|b| {
                    let m = MemBatch::from_batch(Table::Spans, b.clone()).unwrap();
                    if prewarm {
                        let _ = m.trace_partials().unwrap();
                    }
                    m
                })
                .collect();
            let mut partitions = BTreeMap::new();
            partitions.insert(PartitionKey { project, day }, mems);
            let raw_snap = Arc::new(MemSnapshot { partitions });
            let proj_snap = project_snapshot(Table::Spans, &raw_snap, project, None, &[]).unwrap();
            (raw_snap, proj_snap)
        };

        let (uncached_raw, uncached_mem) = build_snapshot(false);
        let (_cached_raw, cached_mem) = build_snapshot(true);

        let spill_dir = tempfile::tempdir().unwrap();
        let ctx = ExecContext {
            pool: GlobalPool::standalone(32 * 1024 * 1024),
            eval: EvalContext::new(0, CancelToken::new()),
            spill: Arc::new(SpillManager::with_fixed_cap(
                spill_dir.path().to_path_buf(),
                64 * 1024 * 1024,
            )),
            workers: Arc::new(WorkerPool::new(2).unwrap()),
            batch_size: 16,
            target_partitions: 3,
            metrics: ExecMetrics::default(),
        };

        let uncached_src = TracesSource::new(
            StorageIo::from_store(Arc::clone(&store)),
            project,
            Vec::new(),
            uncached_mem,
            HOUR1,
            Arc::from([]),
            Arc::clone(&cache),
            suspects.clone(),
            rt.handle().clone(),
        )
        .unwrap();
        let cached_src = TracesSource::new(
            StorageIo::from_store(store),
            project,
            Vec::new(),
            cached_mem,
            HOUR1,
            Arc::from([]),
            cache,
            suspects,
            rt.handle().clone(),
        )
        .unwrap();

        let schema = FileTable::Traces.column_schema();
        let proj_names = [
            traces::TRACE_ID,
            traces::SPAN_COUNT,
            traces::START_TIME,
            traces::END_TIME,
            traces::INPUT_PREVIEW,
            traces::OUTPUT_PREVIEW,
            traces::TOTAL_TOKENS,
            traces::COST_TOTAL,
        ];
        let merge_cols = MergeColumns::new(&proj_names);
        let final_proj = indices_of_names(&schema, &proj_names).unwrap();

        let targets: BTreeSet<[u8; 16]> = [
            target_a.as_bytes().to_owned(),
            target_b.as_bytes().to_owned(),
            target_hidden.as_bytes().to_owned(),
        ]
        .into_iter()
        .collect();

        type SummaryTuple = (
            [u8; 16],
            Option<i64>,
            i64,
            Option<i64>,
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<f64>,
        );

        let run_lookup = |src: &TracesSource| -> Vec<SummaryTuple> {
            let streams = src
                .open_range_streams(
                    RangeScanArgs {
                        bounds: TimeBounds::open(),
                        around_ns: None,
                        trace_ids: Some(&targets),
                        merge_columns: &merge_cols,
                        map_projections: &BTreeMap::new(),
                        post_filters_full: &[],
                        final_projection: Some(&final_proj),
                        limit: None,
                    },
                    &ctx,
                )
                .unwrap();
            let pool = Arc::clone(&ctx.pool);
            let sinks = run_pipeline(
                &ctx,
                streams,
                |_| Ok(Vec::new()),
                move |_| Ok(CollectSink::new(&pool)),
            )
            .unwrap();
            let mut rows = Vec::new();
            for sink in sinks {
                for b in sink.into_batches() {
                    let b = b.compact(None).unwrap();
                    let id_col = b.column(0).unwrap();
                    let count_col = b.column(1).unwrap();
                    let start_col = b.column(2).unwrap();
                    let end_col = b.column(3).unwrap();
                    let in_col = b.column(4).unwrap();
                    let out_col = b.column(5).unwrap();
                    let tok_col = b.column(6).unwrap();
                    let cost_col = b.column(7).unwrap();
                    for r in 0..b.num_rows() {
                        rows.push((
                            read_fixed16_at(id_col, r).unwrap(),
                            read_i64_at(count_col, r),
                            read_ts_at(start_col, r).unwrap(),
                            read_ts_at(end_col, r),
                            read_str_at(in_col, r).map(str::to_owned),
                            read_str_at(out_col, r).map(str::to_owned),
                            read_i64_at(tok_col, r),
                            read_f64_at(cost_col, r),
                        ));
                    }
                }
            }
            rows.sort_by_key(|row| row.0);
            rows
        };

        let uncached_rows = run_lookup(&uncached_src);
        let cached_rows = run_lookup(&cached_src);
        assert_eq!(ctx.pool.reserved(), 0);
        assert_eq!(uncached_rows.len(), 2);
        assert_eq!(uncached_rows, cached_rows);

        let hidden_bytes = target_hidden.as_bytes().to_owned();
        assert!(
            uncached_rows.iter().all(|r| r.0 != hidden_bytes),
            "masked/unselected target_hidden must not be returned"
        );
        let a_row = uncached_rows
            .iter()
            .find(|r| r.0 == *target_a.as_bytes())
            .expect("target_a missing");
        assert_eq!(a_row.1, Some(2));
        assert_eq!(a_row.6, Some(40));
        assert_eq!(a_row.7, Some(0.40));

        for batches in uncached_raw.partitions.values() {
            assert_eq!(batches.len(), 10);
            for mem_batch in batches {
                assert!(
                    mem_batch.cached_trace_partials().is_none(),
                    "uncached MemBatch partials must remain unpopulated after trace_id pre-filter"
                );
            }
        }
    }
}
