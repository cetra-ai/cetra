//! List-query scoping: time windows, `visible_from`, `around`, default & strict exclusions,
//! full-text search, `trace_id_semi_join`, and `sessions_from_traces`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use cetra_column::{DataType, Field, ScalarValue, Schema};
use cetra_core::names::{environment, metadata_key};
use cetra_core::schema::{spans, traces};
use cetra_query::exec::hash_join::{
    HashJoinSpec, JoinType, ProbeTableBuildOutcome, SharedProbeTable, execute_hash_join_parallel,
    probe_semi_anti_streams, try_build_semi_anti_probe_table,
};
use cetra_query::exec::streaming::{FilterOp, ProjectOp};
use cetra_query::exec::{
    AggExpr, AggFunc, ExecContext, HashAgg, HashAggSpec, IdLookupHint, MapProjection,
    PartitionStream, ScanSource, ScanSpec, SortKey, SubstringHint, TimeRangeHint,
    run_pipeline as exec_run_pipeline,
};
use cetra_query::{BinaryOp, CastMode, Expr, FilterView, QueryError, ScalarFn, UnaryOp};

use crate::query_error::RunError;
use crate::reads::ListScope;
use crate::reads::context::{
    EngineContext, OperatorStream, duration_ms_from_ns_expr, populate_id_lookups,
    rewrite_view_expr_for_raw, run_err_to_query, sessions_view_schema, spans_raw_schema,
    traces_raw_schema, traces_view_projection_with_raw_trace_id,
};
use crate::reads::scores_join::{apply_compiled_filter, compile_optional_filter};
use crate::views::TimeWindow;

/// A set of partition streams paired with their shared `cetra_column::Schema`.
pub(crate) struct StreamSet {
    pub(crate) streams: Vec<Box<dyn PartitionStream>>,
    pub(crate) schema: Arc<Schema>,
}

/// Result of [`search_predicate`] for a list query.
pub(crate) enum SearchPredicate {
    /// Empty or whitespace-only search query.
    None,
    /// Span search predicate and substring hints to attach to a `spans` `ScanSpec`.
    Spans {
        filter: Expr,
        substrings: Vec<SubstringHint>,
    },
    /// Windowed `spans` `trace_id` streams (`FixedBytes16`) to semi-join onto `traces`.
    Traces {
        trace_ids: Vec<Box<dyn PartitionStream>>,
        schema: Arc<Schema>,
    },
}

/// Builds a `ScanSpec` over `ctx.traces` (raw schema) applying `scope.window`, `ctx.around`,
/// and default exclusions (`visible_from` is enforced by `ctx.traces`).
pub(crate) fn scoped_traces_spec(
    ctx: &EngineContext,
    scope: ListScope,
    references_environment: bool,
) -> Result<ScanSpec, RunError> {
    let raw = traces_raw_schema()?;
    scoped_spec_for_table(
        &raw,
        traces::START_TIME,
        traces::ENVIRONMENT,
        traces::METADATA,
        ctx,
        scope,
        references_environment,
    )
}

/// Builds a `ScanSpec` over `ctx.spans` (raw schema) applying `scope.window`, `ctx.around`,
/// and default exclusions (`visible_from` is enforced by `ctx.spans`).
pub(crate) fn scoped_spans_spec(
    ctx: &EngineContext,
    scope: ListScope,
    references_environment: bool,
) -> Result<ScanSpec, RunError> {
    let raw = spans_raw_schema()?;
    scoped_spec_for_table(
        &raw,
        spans::START_TIME,
        spans::ENVIRONMENT,
        spans::METADATA,
        ctx,
        scope,
        references_environment,
    )
}

fn scoped_spec_for_table(
    raw: &Schema,
    time_col_name: &str,
    env_col_name: &str,
    meta_col_name: &str,
    ctx: &EngineContext,
    scope: ListScope,
    references_environment: bool,
) -> Result<ScanSpec, RunError> {
    let time_col = col_expr(raw, time_col_name).map_err(crate::reads::context::query_err_to_run)?;
    let mut filters = Vec::new();
    let mut min_ns = None;
    let mut max_ns = None;

    if let Some(window) = scope.window {
        min_ns = Some(window.from());
        // `TimeWindow` is `[from, to)`; `TimeRangeHint::max_ns` is inclusive.
        max_ns = window.to().checked_sub(1);
        filters.push(cmp_ts(&time_col, BinaryOp::GtEq, window.from()));
        filters.push(cmp_ts(&time_col, BinaryOp::Lt, window.to()));
    }

    let exclusions = default_exclusions(
        raw,
        env_col_name,
        meta_col_name,
        scope.include_eval,
        scope.include_experiments,
        references_environment,
    )?;
    filters.extend(exclusions);

    Ok(ScanSpec {
        projection: None,
        map_projections: BTreeMap::new(),
        time_range: TimeRangeHint {
            min_ns,
            max_ns,
            around_ns: ctx.around,
        },
        id_lookups: Vec::new(),
        filters,
        substrings: Vec::new(),
        sort_hints: Vec::new(),
        limit: None,
    })
}

/// Default list exclusion predicates against `schema` (`environment` and `metadata['cetra.experiment_id']`).
pub(crate) fn default_exclusions(
    schema: &Schema,
    env_col_name: &str,
    meta_col_name: &str,
    include_eval: bool,
    include_experiments: bool,
    references_environment: bool,
) -> Result<Vec<Expr>, RunError> {
    let mut clauses = Vec::new();
    if !(include_eval || references_environment) {
        let env_col =
            col_expr(schema, env_col_name).map_err(crate::reads::context::query_err_to_run)?;
        for &reserved in environment::RESERVED {
            clauses.push(Expr::Binary {
                left: Box::new(env_col.clone()),
                op: BinaryOp::IsDistinctFrom,
                right: Box::new(Expr::Literal(ScalarValue::Utf8(reserved.to_owned()))),
                data_type: DataType::Bool,
            });
        }
    }
    if !include_experiments {
        let meta_col =
            col_expr(schema, meta_col_name).map_err(crate::reads::context::query_err_to_run)?;
        let access = Expr::MapIndex {
            map: Box::new(meta_col),
            key: Box::new(Expr::Literal(ScalarValue::Utf8(
                metadata_key::EXPERIMENT_ID.to_owned(),
            ))),
        };
        clauses.push(Expr::Unary {
            op: UnaryOp::IsNull,
            expr: Box::new(access),
            data_type: DataType::Bool,
        });
    }
    Ok(clauses)
}

/// Strict exclusions predicate list for `traces` (both flags off, `references_environment = false`).
pub(crate) fn strict_traces_exclusions(traces_schema: &Schema) -> Result<Vec<Expr>, RunError> {
    default_exclusions(
        traces_schema,
        traces::ENVIRONMENT,
        traces::METADATA,
        false,
        false,
        false,
    )
}

fn bad_traces_spec(
    ctx: &EngineContext,
    trace_ids: Option<&[[u8; 16]]>,
) -> Result<ScanSpec, QueryError> {
    let traces_raw = traces_raw_schema().map_err(run_err_to_query)?;
    let trace_id_idx = traces_raw
        .index_of(traces::TRACE_ID)
        .ok_or_else(|| QueryError::internal("trace_id missing from traces schema"))?;
    let clean_clauses = strict_traces_exclusions(&traces_raw).map_err(run_err_to_query)?;
    let Some(clean_expr) = reduce_and(clean_clauses) else {
        return Err(QueryError::internal(
            "strict exclusions of traces are empty",
        ));
    };
    let not_clean = Expr::Unary {
        op: UnaryOp::Not,
        expr: Box::new(clean_expr),
        data_type: DataType::Bool,
    };

    let mut filters = vec![not_clean];
    let mut id_lookups = Vec::new();
    if let Some(ids) = trace_ids {
        let trace_col = col_expr(&traces_raw, traces::TRACE_ID)?;
        let list = ids
            .iter()
            .map(|id| Expr::Literal(ScalarValue::FixedBytes16(*id)))
            .collect();
        filters.push(Expr::InList {
            expr: Box::new(trace_col),
            list,
            negated: false,
            redacted: false,
        });
        id_lookups.push(IdLookupHint::Fixed16 {
            column: traces::TRACE_ID.to_owned(),
            values: ids.to_vec(),
        });
    }

    let mut map_projections = BTreeMap::new();
    map_projections.insert(
        traces::METADATA.to_owned(),
        MapProjection::Keys(BTreeSet::from([metadata_key::EXPERIMENT_ID.to_owned()])),
    );
    Ok(ScanSpec {
        projection: Some(vec![trace_id_idx]),
        map_projections,
        time_range: TimeRangeHint {
            min_ns: None,
            max_ns: None,
            around_ns: ctx.around,
        },
        id_lookups,
        filters,
        substrings: Vec::new(),
        sort_hints: Vec::new(),
        limit: None,
    })
}

/// Pre-built strict exclusions filter (D-I-9) reusable across multiple scan waves.
pub(crate) enum StrictExclusionsFilter {
    /// No non-clean traces exist; filtering is a no-op.
    None,
    /// Non-clean trace IDs fit in memory; probe each wave via [`probe_semi_anti_streams`].
    InMemory {
        table: Arc<SharedProbeTable>,
        key_type: DataType,
    },
    /// Non-clean trace IDs exceeded memory; fall back to [`strict_exclusions_spans`].
    SpillFallback,
}

/// Scans `ctx.traces` once for non-clean traces (reserved environments or experiments) and
/// builds a reusable [`StrictExclusionsFilter`] for `spans` waves.
pub(crate) fn prepare_strict_exclusions_spans(
    ctx: &EngineContext,
    exec_ctx: &ExecContext,
) -> Result<StrictExclusionsFilter, QueryError> {
    let spec = bad_traces_spec(ctx, None)?;
    let bad_traces = ctx.traces.open_partitions(&spec, exec_ctx)?;
    if bad_traces.is_empty() {
        return Ok(StrictExclusionsFilter::None);
    }

    let spans_schema = ctx.spans.schema();
    let key_type = col_expr(&spans_schema, spans::TRACE_ID)?.data_type();
    let right = harmonize_trace_id_side(bad_traces, &key_type, exec_ctx)?;
    let right_trace_col = col_expr(&right.schema, traces::TRACE_ID)?;

    match try_build_semi_anti_probe_table(
        right.streams,
        &right.schema,
        &[right_trace_col],
        JoinType::LeftAnti,
        false,
        exec_ctx,
    )? {
        ProbeTableBuildOutcome::Empty | ProbeTableBuildOutcome::AlwaysEmpty => {
            Ok(StrictExclusionsFilter::None)
        }
        ProbeTableBuildOutcome::Ready(table) => {
            Ok(StrictExclusionsFilter::InMemory { table, key_type })
        }
        ProbeTableBuildOutcome::TooLargeForMemory => Ok(StrictExclusionsFilter::SpillFallback),
    }
}

/// Applies a pre-built [`StrictExclusionsFilter`] to `spans_streams`.
pub(crate) fn apply_strict_exclusions_spans(
    filter: &StrictExclusionsFilter,
    ctx: &EngineContext,
    exec_ctx: &ExecContext,
    spans_streams: Vec<Box<dyn PartitionStream>>,
    spans_schema: Arc<Schema>,
) -> Result<Vec<Box<dyn PartitionStream>>, QueryError> {
    if spans_streams.is_empty() {
        return Ok(Vec::new());
    }
    match filter {
        StrictExclusionsFilter::None => Ok(spans_streams),
        StrictExclusionsFilter::InMemory { table, key_type } => {
            let left_trace_col = col_expr(&spans_schema, spans::TRACE_ID)?;
            if left_trace_col.data_type() != *key_type {
                return strict_exclusions_spans(ctx, exec_ctx, spans_streams, spans_schema, None);
            }
            probe_semi_anti_streams(
                spans_streams,
                &spans_schema,
                &[left_trace_col],
                table,
                exec_ctx,
            )
        }
        StrictExclusionsFilter::SpillFallback => {
            strict_exclusions_spans(ctx, exec_ctx, spans_streams, spans_schema, None)
        }
    }
}

/// Applies strict exclusions (D-I-9) to `streams` of `view` (`Traces` or `Spans`).
/// Anti-joins `spans` streams against `TracesSource` for non-clean traces (reserved environments
/// or experiments), restricting the `TracesSource` scan to `trace_ids` when `Some(...)`.
pub(crate) fn strict_exclusions_spans(
    ctx: &EngineContext,
    exec_ctx: &ExecContext,
    spans_streams: Vec<Box<dyn PartitionStream>>,
    spans_schema: Arc<Schema>,
    trace_ids: Option<&[[u8; 16]]>,
) -> Result<Vec<Box<dyn PartitionStream>>, QueryError> {
    if spans_streams.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(ids) = trace_ids
        && ids.is_empty()
    {
        return Ok(spans_streams);
    }

    let spec = bad_traces_spec(ctx, trace_ids)?;
    let bad_traces = ctx.traces.open_partitions(&spec, exec_ctx)?;
    if bad_traces.is_empty() {
        return Ok(spans_streams);
    }

    let left_trace_col = col_expr(&spans_schema, spans::TRACE_ID)?;
    let right = harmonize_trace_id_side(bad_traces, &left_trace_col.data_type(), exec_ctx)?;
    let right_trace_col = col_expr(&right.schema, traces::TRACE_ID)?;

    execute_hash_join_parallel(
        spans_streams,
        spans_schema,
        right.streams,
        right.schema,
        HashJoinSpec {
            join_type: JoinType::LeftAnti,
            left_keys: vec![left_trace_col],
            right_keys: vec![right_trace_col],
            null_equals_null: false,
            residual_filter: None,
        },
        exec_ctx,
    )
}

/// Shared `trace_id` semi-join source for `widgets`, `alerts`, and `prompts`:
/// traces starting in `[from - lookback_ns, to)` (and optionally ending `>= from`)
/// that pass `scope` exclusions and `dashboard_filter`.
///
/// Returns `Ok(None)` when `dashboard_filter` is absent/blank AND `scope.include_eval &&
/// scope.include_experiments` are both true (after still checking `from - lookback_ns` for
/// `i64` underflow -> `RunError::InvalidRequest("from is out of range")`).
/// Parameters for [`trace_id_semi_join`] and [`apply_trace_id_semi_join`].
pub(crate) struct TraceSemiJoinParams<'a> {
    pub(crate) lookback_ns: i64,
    pub(crate) ends_after_from: bool,
    pub(crate) scope: ListScope,
    pub(crate) references_environment: bool,
    pub(crate) dashboard_filter: Option<&'a str>,
}

/// Builds a reusable `trace_id` semi-join stream (`FixedBytes16`) from `traces` over
/// `[from - lookback_ns, to)` (optionally requiring `end_time >= from`).
/// Returns `Ok(None)` when `dashboard_filter` is absent/blank and both `include_eval` and
/// `include_experiments` are `true` (skipping the lookback subtraction just like the oracle).
pub(crate) fn trace_id_semi_join(
    ctx: &EngineContext,
    exec_ctx: &ExecContext,
    params: &TraceSemiJoinParams<'_>,
) -> Result<Option<StreamSet>, RunError> {
    let TraceSemiJoinParams {
        lookback_ns,
        ends_after_from,
        scope,
        references_environment,
        dashboard_filter,
    } = *params;
    let Some(window) = scope.window else {
        return Err(RunError::InvalidRequest(
            "time window is required".to_owned(),
        ));
    };
    let filter_text = crate::reads::present(dashboard_filter);
    if filter_text.is_none() && scope.include_eval && scope.include_experiments {
        return Ok(None);
    }
    let start = window
        .from()
        .checked_sub(lookback_ns)
        .ok_or_else(|| RunError::InvalidRequest("from is out of range".to_owned()))?;
    let wide = TimeWindow::new(start, window.to())?;

    let compiled = compile_optional_filter(FilterView::Traces, filter_text)?;
    let references_environment = references_environment
        || compiled
            .as_ref()
            .is_some_and(|filter| filter.references_environment);
    let wide_scope = ListScope {
        window: Some(wide),
        include_eval: scope.include_eval,
        include_experiments: scope.include_experiments,
    };
    let mut spec = scoped_traces_spec(ctx, wide_scope, references_environment)?;
    // Lookback windows define explicit bounds and should not inherit caller `around`.
    spec.time_range.around_ns = None;

    let traces_raw = traces_raw_schema()?;
    if ends_after_from {
        let end_col = col_expr(&traces_raw, traces::END_TIME)
            .map_err(crate::reads::context::query_err_to_run)?;
        spec.filters
            .push(cmp_ts(&end_col, BinaryOp::GtEq, window.from()));
    }

    let trace_id_idx = traces_raw
        .index_of(traces::TRACE_ID)
        .ok_or_else(|| crate::reads::columns::internal("trace_id missing from traces schema"))?;

    match compiled {
        None => {
            spec.projection = Some(vec![trace_id_idx]);
            let streams = ctx
                .traces
                .open_partitions(&spec, exec_ctx)
                .map_err(crate::reads::context::query_err_to_run)?;
            let out_schema = Arc::new(
                traces_raw
                    .project(&[trace_id_idx])
                    .map_err(|e| crate::reads::context::query_err_to_run(e.into()))?,
            );
            Ok(Some(StreamSet {
                streams,
                schema: out_schema,
            }))
        }
        Some(filter) if filter.scores.is_empty() => {
            let rewritten = rewrite_view_expr_for_raw(
                &filter.expr,
                &traces_raw,
                &[traces::TRACE_ID, traces::ROOT_SPAN_ID],
                true,
            )
            .map_err(crate::reads::context::query_err_to_run)?;
            spec.filters.push(rewritten);
            populate_id_lookups(&mut spec);
            spec.projection = Some(vec![trace_id_idx]);
            let streams = ctx
                .traces
                .open_partitions(&spec, exec_ctx)
                .map_err(crate::reads::context::query_err_to_run)?;
            let out_schema = Arc::new(
                traces_raw
                    .project(&[trace_id_idx])
                    .map_err(|e| crate::reads::context::query_err_to_run(e.into()))?,
            );
            Ok(Some(StreamSet {
                streams,
                schema: out_schema,
            }))
        }
        Some(filter) => {
            const RAW_TID: &str = "__raw_trace_id";
            let raw_streams = ctx
                .traces
                .open_partitions(&spec, exec_ctx)
                .map_err(crate::reads::context::query_err_to_run)?;
            let (_, view_plus_raw_schema) =
                traces_view_projection_with_raw_trace_id(&traces_raw, RAW_TID, exec_ctx.clone())
                    .map_err(crate::reads::context::query_err_to_run)?;
            let view_streams: Vec<Box<dyn PartitionStream>> = raw_streams
                .into_iter()
                .map(|s| {
                    let (proj, _) = traces_view_projection_with_raw_trace_id(
                        &traces_raw,
                        RAW_TID,
                        exec_ctx.clone(),
                    )?;
                    Ok(
                        Box::new(OperatorStream::new(s, vec![Box::new(proj)], exec_ctx))
                            as Box<dyn PartitionStream>,
                    )
                })
                .collect::<Result<Vec<_>, QueryError>>()
                .map_err(crate::reads::context::query_err_to_run)?;

            let filtered =
                apply_compiled_filter(ctx, exec_ctx, view_streams, &view_plus_raw_schema, &filter)
                    .map_err(crate::reads::context::query_err_to_run)?;

            let raw_tid_idx = view_plus_raw_schema.index_of(RAW_TID).ok_or_else(|| {
                crate::reads::columns::internal("__raw_trace_id missing from semi-join schema")
            })?;
            let id_schema = Schema::try_new_arc(vec![Field::new(
                traces::TRACE_ID,
                DataType::FixedBytes16,
                false,
            )])
            .map_err(|e| crate::reads::context::query_err_to_run(e.into()))?;
            let id_col = Expr::Column {
                index: raw_tid_idx,
                name: RAW_TID.to_owned(),
                data_type: DataType::FixedBytes16,
            };
            let id_streams: Vec<Box<dyn PartitionStream>> = filtered
                .into_iter()
                .map(|s| {
                    let proj = ProjectOp::with_schema(
                        vec![id_col.clone()],
                        Arc::clone(&id_schema),
                        exec_ctx.clone(),
                    )?;
                    Ok(
                        Box::new(OperatorStream::new(s, vec![Box::new(proj)], exec_ctx))
                            as Box<dyn PartitionStream>,
                    )
                })
                .collect::<Result<Vec<_>, QueryError>>()
                .map_err(crate::reads::context::query_err_to_run)?;

            Ok(Some(StreamSet {
                streams: id_streams,
                schema: id_schema,
            }))
        }
    }
}

/// Returns `Ok(true)` when `apply_trace_id_semi_join` can be skipped soundly without
/// scanning `traces` or reading `left.trace_id`:
/// - `params.dashboard_filter` is absent/blank, AND
/// - either both `include_eval` and `include_experiments` are `true` (skipping lookback
///   validation, matching `trace_id_semi_join` line 416), OR
/// - after validating `window.from().checked_sub(lookback_ns)` and `TimeWindow::new`:
///   `ctx.visible_from.is_none()`, `ctx.traces.has_no_deletions()`, and
///   `!ctx.traces.may_contain_excluded_traces(exclude_eval, exclude_experiments, &exec_ctx.eval.cancel)?`.
pub(crate) fn can_skip_trace_semi_join(
    ctx: &EngineContext,
    exec_ctx: &ExecContext,
    params: &TraceSemiJoinParams<'_>,
) -> Result<bool, RunError> {
    let TraceSemiJoinParams {
        lookback_ns,
        ends_after_from: _,
        scope,
        references_environment,
        dashboard_filter,
    } = *params;
    let Some(window) = scope.window else {
        return Err(RunError::InvalidRequest(
            "time window is required".to_owned(),
        ));
    };
    if crate::reads::present(dashboard_filter).is_some() {
        return Ok(false);
    }
    if scope.include_eval && scope.include_experiments {
        return Ok(true);
    }
    let start = window
        .from()
        .checked_sub(lookback_ns)
        .ok_or_else(|| RunError::InvalidRequest("from is out of range".to_owned()))?;
    let _ = TimeWindow::new(start, window.to())?;
    if ctx.visible_from.is_some() || !ctx.traces.has_no_deletions() {
        return Ok(false);
    }
    let exclude_eval = !(scope.include_eval || references_environment);
    let exclude_experiments = !scope.include_experiments;
    let may_have_excluded = ctx
        .traces
        .may_contain_excluded_traces(exclude_eval, exclude_experiments, &exec_ctx.eval.cancel)
        .map_err(crate::reads::context::query_err_to_run)?;
    Ok(!may_have_excluded)
}

/// Applies [`trace_id_semi_join`] to `left` using `JoinType::LeftSemi` on `trace_id`,
/// always preserving `left.schema` (harmonizing `right` to `left`'s `trace_id` type).
pub(crate) fn apply_trace_id_semi_join(
    ctx: &EngineContext,
    exec_ctx: &ExecContext,
    left: StreamSet,
    params: &TraceSemiJoinParams<'_>,
) -> Result<Vec<Box<dyn PartitionStream>>, RunError> {
    if can_skip_trace_semi_join(ctx, exec_ctx, params)? {
        return Ok(left.streams);
    }
    apply_trace_id_semi_join_unchecked(ctx, exec_ctx, left, params)
}

/// Applies [`trace_id_semi_join`] to `left` without checking [`can_skip_trace_semi_join`].
///
/// Callers that already checked `!can_skip_trace_semi_join` use this to avoid repeating the
/// `may_contain_excluded_traces` scan.
pub(crate) fn apply_trace_id_semi_join_unchecked(
    ctx: &EngineContext,
    exec_ctx: &ExecContext,
    left: StreamSet,
    params: &TraceSemiJoinParams<'_>,
) -> Result<Vec<Box<dyn PartitionStream>>, RunError> {
    let Some(right) = trace_id_semi_join(ctx, exec_ctx, params)? else {
        return Ok(left.streams);
    };
    if left.streams.is_empty() {
        return Ok(Vec::new());
    }
    let left_trace_col = col_expr(&left.schema, traces::TRACE_ID)
        .map_err(crate::reads::context::query_err_to_run)?;
    let right_trace_col = col_expr(&right.schema, traces::TRACE_ID)
        .map_err(crate::reads::context::query_err_to_run)?;

    let (right_streams, right_schema, right_key) =
        if left_trace_col.data_type() == right_trace_col.data_type() {
            (right.streams, right.schema, right_trace_col)
        } else {
            let rhs = harmonize_trace_id_side(right.streams, &left_trace_col.data_type(), exec_ctx)
                .map_err(crate::reads::context::query_err_to_run)?;
            let rk = col_expr(&rhs.schema, traces::TRACE_ID)
                .map_err(crate::reads::context::query_err_to_run)?;
            (rhs.streams, rhs.schema, rk)
        };

    execute_hash_join_parallel(
        left.streams,
        left.schema,
        right_streams,
        right_schema,
        HashJoinSpec {
            join_type: JoinType::LeftSemi,
            left_keys: vec![left_trace_col],
            right_keys: vec![right_key],
            null_equals_null: false,
            residual_filter: None,
        },
        exec_ctx,
    )
    .map_err(crate::reads::context::query_err_to_run)
}

fn build_span_search_terms(
    spans_raw: &Schema,
    query: &str,
) -> Result<(Expr, Vec<SubstringHint>), RunError> {
    let pattern = cetra_query::like_pattern(query);
    let search_cols = [
        spans::INPUT,
        spans::OUTPUT,
        spans::NAME,
        spans::SYSTEM_INSTRUCTIONS,
    ];
    let mut disjuncts = Vec::with_capacity(search_cols.len());
    let mut substrings = Vec::with_capacity(search_cols.len());
    for col_name in search_cols {
        let col = col_expr(spans_raw, col_name).map_err(crate::reads::context::query_err_to_run)?;
        disjuncts.push(Expr::Like {
            expr: Box::new(col),
            pattern: Box::new(Expr::Literal(ScalarValue::Utf8(pattern.clone()))),
            escape: Some('\\'),
            case_insensitive: true,
            negated: false,
        });
        substrings.push(SubstringHint {
            column: col_name.to_owned(),
            needle: query.to_owned(),
            case_insensitive: true,
        });
    }
    let Some(ilike_expr) = reduce_or(disjuncts) else {
        return Err(crate::reads::columns::internal("empty search column list"));
    };
    Ok((ilike_expr, substrings))
}

/// Builds a windowed `spans` `ScanSpec` projecting only `spans::TRACE_ID` and matching `query`
/// across `input`, `output`, `name`, and `system_instructions` (`Ok(None)` when `query` is blank).
pub(crate) fn build_trace_search_spans_spec(
    query: &str,
    window: TimeWindow,
) -> Result<Option<ScanSpec>, RunError> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(None);
    }
    let spans_raw = spans_raw_schema()?;
    let (ilike_expr, substrings) = build_span_search_terms(&spans_raw, query)?;
    let trace_id_idx = spans_raw
        .index_of(spans::TRACE_ID)
        .ok_or_else(|| crate::reads::columns::internal("trace_id missing from spans schema"))?;
    let start_col =
        col_expr(&spans_raw, spans::START_TIME).map_err(crate::reads::context::query_err_to_run)?;
    let max_ns = window.to().checked_sub(1);
    let filters = vec![
        cmp_ts(&start_col, BinaryOp::GtEq, window.from()),
        cmp_ts(&start_col, BinaryOp::Lt, window.to()),
        ilike_expr,
    ];

    Ok(Some(ScanSpec {
        projection: Some(vec![trace_id_idx]),
        map_projections: BTreeMap::new(),
        time_range: TimeRangeHint {
            min_ns: Some(window.from()),
            max_ns,
            around_ns: None,
        },
        id_lookups: Vec::new(),
        filters,
        substrings: if substrings.is_empty() {
            Vec::new()
        } else {
            vec![substrings]
        },
        sort_hints: Vec::new(),
        limit: None,
    }))
}

/// Builds the full-text search predicate for `Spans` (`spec.filters` + `spec.substrings`) or
/// windowed `spans` `trace_id` semi-join streams for `Traces`.
pub(crate) fn search_predicate(
    ctx: &EngineContext,
    exec_ctx: &ExecContext,
    view: FilterView,
    query: &str,
    window: Option<TimeWindow>,
) -> Result<SearchPredicate, RunError> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(SearchPredicate::None);
    }
    if !matches!(view, FilterView::Spans | FilterView::Traces) {
        return Err(RunError::InvalidRequest(
            "search is not available on this list".to_owned(),
        ));
    }
    let Some(window) = window else {
        return Err(RunError::InvalidRequest(
            "search needs a time range".to_owned(),
        ));
    };
    let spans_raw = spans_raw_schema()?;

    if view == FilterView::Spans {
        let (ilike_expr, substrings) = build_span_search_terms(&spans_raw, query)?;
        return Ok(SearchPredicate::Spans {
            filter: ilike_expr,
            substrings,
        });
    }

    let Some(spec) = build_trace_search_spans_spec(query, window)? else {
        return Ok(SearchPredicate::None);
    };
    let trace_id_idx = spans_raw
        .index_of(spans::TRACE_ID)
        .ok_or_else(|| crate::reads::columns::internal("trace_id missing from spans schema"))?;
    let streams = ctx
        .spans
        .open_partitions(&spec, exec_ctx)
        .map_err(crate::reads::context::query_err_to_run)?;
    let out_schema = Arc::new(
        spans_raw
            .project(&[trace_id_idx])
            .map_err(|e| crate::reads::context::query_err_to_run(e.into()))?,
    );
    Ok(SearchPredicate::Traces {
        trace_ids: streams,
        schema: out_schema,
    })
}

/// Projection indices for the 9 raw `traces` columns required by [`sessions_from_traces`].
pub(crate) fn sessions_from_traces_projection(raw_schema: &Schema) -> Result<Vec<usize>, RunError> {
    let needed = [
        traces::SESSION_ID,
        traces::START_TIME,
        traces::END_TIME,
        traces::TRACE_ID,
        traces::ERROR_COUNT,
        traces::TOTAL_TOKENS,
        traces::COST_TOTAL,
        traces::USER_ID,
        traces::TAGS,
    ];
    let mut indices = Vec::with_capacity(needed.len());
    for name in needed {
        let idx = raw_schema.index_of(name).ok_or_else(|| {
            crate::reads::columns::internal(format!("missing {name} in traces schema"))
        })?;
        indices.push(idx);
    }
    Ok(indices)
}

/// Reusable push-pipeline builder aggregating scoped `traces` partitions into the 11-column
/// `sessions` stream (`SumCostDecimal` cast to `F64`, `FirstNonNullByOrder` for `user_id`,
/// `TagUnion` for `tags`, `duration_ns = end_time - start_time`, `duration_ms`).
pub(crate) fn sessions_from_traces(
    traces_streams: Vec<Box<dyn PartitionStream>>,
    traces_schema: &Arc<Schema>,
    exec_ctx: &ExecContext,
) -> Result<StreamSet, QueryError> {
    let out_schema = sessions_view_schema().map_err(run_err_to_query)?;
    if traces_streams.is_empty() {
        return Ok(StreamSet {
            streams: Vec::new(),
            schema: out_schema,
        });
    }

    let session_col = col_expr(traces_schema, traces::SESSION_ID)?;
    let start_col = col_expr(traces_schema, traces::START_TIME)?;
    let end_col = col_expr(traces_schema, traces::END_TIME)?;
    let trace_col = col_expr(traces_schema, traces::TRACE_ID)?;
    let error_col = col_expr(traces_schema, traces::ERROR_COUNT)?;
    let tokens_col = col_expr(traces_schema, traces::TOTAL_TOKENS)?;
    let cost_col = col_expr(traces_schema, traces::COST_TOTAL)?;
    let user_col = col_expr(traces_schema, traces::USER_ID)?;
    let tags_col = col_expr(traces_schema, traces::TAGS)?;

    let non_null_session = Expr::Unary {
        op: UnaryOp::IsNotNull,
        expr: Box::new(session_col.clone()),
        data_type: DataType::Bool,
    };

    let agg_spec = HashAggSpec {
        group_by: vec![(traces::SESSION_ID.to_owned(), session_col)],
        aggs: vec![
            AggExpr {
                func: AggFunc::Min(start_col.clone()),
                filter: None,
                output_name: traces::START_TIME.to_owned(),
            },
            AggExpr {
                func: AggFunc::Max(end_col),
                filter: None,
                output_name: traces::END_TIME.to_owned(),
            },
            AggExpr {
                func: AggFunc::Count(Expr::Literal(ScalarValue::I64(1))),
                filter: None,
                output_name: "trace_count".to_owned(),
            },
            AggExpr {
                func: AggFunc::Sum(error_col),
                filter: None,
                output_name: traces::ERROR_COUNT.to_owned(),
            },
            AggExpr {
                func: AggFunc::Sum(tokens_col),
                filter: None,
                output_name: traces::TOTAL_TOKENS.to_owned(),
            },
            AggExpr {
                func: AggFunc::SumCostDecimal(cost_col),
                filter: None,
                output_name: traces::COST_TOTAL.to_owned(),
            },
            AggExpr {
                func: AggFunc::FirstNonNullByOrder {
                    value: user_col,
                    order_by: vec![
                        SortKey {
                            expr: start_col,
                            descending: false,
                            nulls_first: true,
                        },
                        SortKey {
                            expr: trace_col,
                            descending: false,
                            nulls_first: true,
                        },
                    ],
                },
                filter: None,
                output_name: traces::USER_ID.to_owned(),
            },
            AggExpr {
                func: AggFunc::TagUnion(tags_col),
                filter: None,
                output_name: traces::TAGS.to_owned(),
            },
        ],
    };

    let sinks = exec_run_pipeline(
        exec_ctx,
        traces_streams,
        {
            let pred = non_null_session;
            let ctx_c = exec_ctx.clone();
            move |_| Ok(vec![Box::new(FilterOp::new(pred.clone(), ctx_c.clone()))])
        },
        {
            let spec_c = agg_spec.clone();
            let schema_c = Arc::clone(traces_schema);
            let ctx_c = exec_ctx.clone();
            move |_| HashAgg::new(spec_c.clone(), Arc::clone(&schema_c), ctx_c.clone())
        },
    )?;

    let agg_stream = HashAgg::combine_sinks_to_stream(sinks, &agg_spec, traces_schema, exec_ctx)?;

    // Post-agg projection producing the 11-column sessions view schema.
    let epoch = Expr::Literal(ScalarValue::TimestampNs {
        value: 0,
        utc: true,
    });
    let agg_session = Expr::Column {
        index: 0,
        name: traces::SESSION_ID.to_owned(),
        data_type: DataType::Utf8,
    };
    let agg_start = Expr::Column {
        index: 1,
        name: traces::START_TIME.to_owned(),
        data_type: DataType::timestamp_utc(),
    };
    let agg_end = Expr::Column {
        index: 2,
        name: traces::END_TIME.to_owned(),
        data_type: DataType::timestamp_utc(),
    };
    let agg_trace_count = Expr::Column {
        index: 3,
        name: "trace_count".to_owned(),
        data_type: DataType::I64,
    };
    let agg_error_count = Expr::Column {
        index: 4,
        name: traces::ERROR_COUNT.to_owned(),
        data_type: DataType::I64,
    };
    let agg_total_tokens = Expr::Column {
        index: 5,
        name: traces::TOTAL_TOKENS.to_owned(),
        data_type: DataType::I64,
    };
    let agg_cost_total = Expr::Column {
        index: 6,
        name: traces::COST_TOTAL.to_owned(),
        data_type: DataType::cost_decimal(),
    };
    let agg_user_id = Expr::Column {
        index: 7,
        name: traces::USER_ID.to_owned(),
        data_type: DataType::Utf8,
    };
    let agg_tags = Expr::Column {
        index: 8,
        name: traces::TAGS.to_owned(),
        data_type: DataType::List(Box::new(DataType::Utf8)),
    };

    let duration_ns = Expr::Binary {
        left: Box::new(Expr::Cast {
            expr: Box::new(agg_end.clone()),
            target: DataType::I64,
            mode: CastMode::Strict,
        }),
        op: BinaryOp::Sub,
        right: Box::new(Expr::Cast {
            expr: Box::new(agg_start.clone()),
            target: DataType::I64,
            mode: CastMode::Strict,
        }),
        data_type: DataType::I64,
    };
    let duration_ms = duration_ms_from_ns_expr(duration_ns.clone());

    let proj_exprs = vec![
        coalesce_expr(agg_session, Expr::Literal(ScalarValue::Utf8(String::new()))),
        coalesce_expr(agg_start, epoch.clone()),
        coalesce_expr(agg_end, epoch),
        duration_ns,
        duration_ms,
        agg_trace_count,
        coalesce_expr(agg_error_count, Expr::Literal(ScalarValue::I64(0))),
        agg_total_tokens,
        Expr::Cast {
            expr: Box::new(agg_cost_total),
            target: DataType::F64,
            mode: CastMode::Strict,
        },
        agg_user_id,
        agg_tags,
    ];

    let project_op = ProjectOp::with_schema(proj_exprs, Arc::clone(&out_schema), exec_ctx.clone())?;
    let out_stream = Box::new(OperatorStream::new(
        agg_stream,
        vec![Box::new(project_op)],
        exec_ctx,
    )) as Box<dyn PartitionStream>;
    Ok(StreamSet {
        streams: vec![out_stream],
        schema: out_schema,
    })
}

fn coalesce_expr(primary: Expr, fallback: Expr) -> Expr {
    let dt = primary.data_type();
    Expr::Call {
        func: ScalarFn::Coalesce,
        args: vec![primary, fallback],
        data_type: dt,
    }
}

fn harmonize_trace_id_side(
    streams: Vec<Box<dyn PartitionStream>>,
    target_type: &DataType,
    exec_ctx: &ExecContext,
) -> Result<StreamSet, QueryError> {
    if *target_type == DataType::FixedBytes16 {
        let schema = Schema::try_new_arc(vec![Field::new(
            traces::TRACE_ID,
            DataType::FixedBytes16,
            false,
        )])?;
        return Ok(StreamSet { streams, schema });
    }
    let out_schema =
        Schema::try_new_arc(vec![Field::new(traces::TRACE_ID, DataType::Utf8, false)])?;
    let col = Expr::Column {
        index: 0,
        name: traces::TRACE_ID.to_owned(),
        data_type: DataType::FixedBytes16,
    };
    let encoded = Expr::Call {
        func: ScalarFn::Encode,
        args: vec![col, Expr::Literal(ScalarValue::Utf8("hex".to_owned()))],
        data_type: DataType::Utf8,
    };
    let out = streams
        .into_iter()
        .map(|s| {
            let proj = ProjectOp::with_schema(
                vec![encoded.clone()],
                Arc::clone(&out_schema),
                exec_ctx.clone(),
            )?;
            Ok(
                Box::new(OperatorStream::new(s, vec![Box::new(proj)], exec_ctx))
                    as Box<dyn PartitionStream>,
            )
        })
        .collect::<Result<Vec<_>, QueryError>>()?;
    Ok(StreamSet {
        streams: out,
        schema: out_schema,
    })
}

fn col_expr(schema: &Schema, name: &str) -> Result<Expr, QueryError> {
    let idx = schema
        .index_of(name)
        .ok_or_else(|| QueryError::internal(format!("missing column {name} in schema")))?;
    Ok(Expr::Column {
        index: idx,
        name: name.to_owned(),
        data_type: schema.fields()[idx].data_type.clone(),
    })
}

fn cmp_ts(col: &Expr, op: BinaryOp, ns: i64) -> Expr {
    Expr::Binary {
        left: Box::new(col.clone()),
        op,
        right: Box::new(Expr::Literal(ScalarValue::TimestampNs {
            value: ns,
            utc: true,
        })),
        data_type: DataType::Bool,
    }
}

fn reduce_and(exprs: Vec<Expr>) -> Option<Expr> {
    exprs.into_iter().reduce(|acc, e| Expr::Binary {
        left: Box::new(acc),
        op: BinaryOp::And,
        right: Box::new(e),
        data_type: DataType::Bool,
    })
}

fn reduce_or(exprs: Vec<Expr>) -> Option<Expr> {
    exprs.into_iter().reduce(|acc, e| Expr::Binary {
        left: Box::new(acc),
        op: BinaryOp::Or,
        right: Box::new(e),
        data_type: DataType::Bool,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytesize::ByteSize;
    use cetra_core::ids::ProjectId;
    use cetra_core::names::environment;
    use cetra_core::span::Span;
    use cetra_query::exec::{CollectSink, run_pipeline};

    use super::*;
    use crate::QueryOptions;
    use crate::config::{
        FlushConfig, MemtableConfig, QueryConfig, S3Config, StorageConfig, WalConfig,
    };
    use crate::reads::columns::{decimal_to_f64_at, i64_at, require_col, string_at};
    use crate::reads::context::{DURATION_NS, spans_raw_schema};
    use crate::test_support::{span_row, span_rows};

    fn test_config(dir: &std::path::Path) -> StorageConfig {
        StorageConfig {
            delete_objects: true,
            data_dir: dir.to_path_buf(),
            min_free_bytes: ByteSize::b(0),
            object_store: None,
            s3: S3Config::default(),
            wal: WalConfig::default(),
            flush: FlushConfig::default(),
            memtable: MemtableConfig::default(),
            query: QueryConfig {
                target_partitions: 2,
                ..QueryConfig::default()
            },
            anchor: Default::default(),
            gc: Default::default(),
            compaction: Default::default(),
            deletion: Default::default(),
        }
    }

    #[tokio::test]
    async fn trace_id_semi_join_underflow_and_search_window_validation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");
        let ctx = EngineContext::from_storage(&storage, project, &QueryOptions::new(None, None))
            .expect("ctx");

        let ctx_c = ctx.clone();
        let err = ctx
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                trace_id_semi_join(
                    &ctx_c,
                    exec_ctx,
                    &TraceSemiJoinParams {
                        lookback_ns: 86_400_000_000_000,
                        ends_after_from: true,
                        scope: ListScope {
                            window: Some(TimeWindow::new(i64::MIN, 0).expect("window")),
                            include_eval: false,
                            include_experiments: false,
                        },
                        references_environment: false,
                        dashboard_filter: None,
                    },
                )
                .map_err(run_err_to_query)?;
                Ok(())
            })
            .await
            .expect_err("underflow");
        match err {
            RunError::InvalidRequest(msg) => assert_eq!(msg, "from is out of range"),
            other => panic!("unexpected {other:?}"),
        }

        let ctx_c = ctx.clone();
        let search_err = ctx
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                search_predicate(&ctx_c, exec_ctx, FilterView::Spans, "hello", None)
                    .map_err(run_err_to_query)?;
                Ok(())
            })
            .await
            .expect_err("search without window");
        match search_err {
            RunError::InvalidRequest(msg) => assert_eq!(msg, "search needs a time range"),
            other => panic!("unexpected {other:?}"),
        }

        // When semi-join is skipped (include_eval && include_experiments && blank filter),
        // `checked_sub` is skipped too so `i64::MIN` returns `Ok(None)`.
        let ctx_c = ctx.clone();
        let skipped = ctx
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                let res = trace_id_semi_join(
                    &ctx_c,
                    exec_ctx,
                    &TraceSemiJoinParams {
                        lookback_ns: 86_400_000_000_000,
                        ends_after_from: true,
                        scope: ListScope {
                            window: Some(TimeWindow::new(i64::MIN, 0).expect("window")),
                            include_eval: true,
                            include_experiments: true,
                        },
                        references_environment: false,
                        dashboard_filter: Some("   "),
                    },
                )
                .map_err(run_err_to_query)?;
                Ok(res.is_none())
            })
            .await
            .expect("skipped semi-join succeeds")
            .0;
        assert!(skipped);

        let _ = storage.shutdown().await;
    }

    #[tokio::test]
    async fn apply_trace_id_semi_join_with_score_filter_preserves_left_schema_and_clock_skew() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");

        let t0 = 1_700_000_000_000_000_000_i64;
        // Clock-skew trace: end_time < start_time (negative duration_ns)
        let mut s_skew = span_row(1, 0, t0 + 10_000, t0 + 10_000);
        s_skew.end_time = t0 + 2_000;
        s_skew.session_id = Some("sess-skew".to_owned());

        let sc =
            crate::test_support::score_row(1, 1, t0 + 10_000, t0 + 10_000, t0 + 10_000, false, "q");
        storage
            .append_spans(project, span_rows(&[s_skew]))
            .await
            .expect("append spans");
        storage
            .append_scores(project, crate::test_support::score_rows(&[sc]))
            .await
            .expect("append scores");

        let ctx = EngineContext::from_storage(&storage, project, &QueryOptions::new(None, None))
            .expect("ctx");

        // `apply_trace_id_semi_join` with `score(...)` filter must keep `left`'s `FixedBytes16` schema.
        let ctx_c = ctx.clone();
        let (batches, _) = ctx
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                let raw = spans_raw_schema().map_err(run_err_to_query)?;
                let tid_idx = raw.index_of(spans::TRACE_ID).expect("tid");
                let spec = ScanSpec {
                    projection: Some(vec![tid_idx]),
                    ..ScanSpec::default()
                };
                let left_schema = ctx_c.spans.projected_schema(&spec)?;
                let left_streams = ctx_c.spans.open_partitions(&spec, exec_ctx)?;
                let joined = apply_trace_id_semi_join(
                    &ctx_c,
                    exec_ctx,
                    StreamSet {
                        streams: left_streams,
                        schema: Arc::clone(&left_schema),
                    },
                    &TraceSemiJoinParams {
                        lookback_ns: 86_400_000_000_000,
                        ends_after_from: true,
                        scope: ListScope {
                            window: Some(TimeWindow::new(t0, t0 + 100_000).expect("win")),
                            include_eval: false,
                            include_experiments: false,
                        },
                        references_environment: false,
                        dashboard_filter: Some("score('q') > 0"),
                    },
                )
                .map_err(run_err_to_query)?;
                let pool = Arc::clone(&exec_ctx.pool);
                let sinks = run_pipeline(
                    exec_ctx,
                    joined,
                    |_| Ok(Vec::new()),
                    move |_| Ok(CollectSink::new(&pool)),
                )?;
                let out: Vec<cetra_column::Batch> = sinks
                    .into_iter()
                    .flat_map(CollectSink::into_batches)
                    .collect();
                for b in &out {
                    assert_eq!(
                        b.schema().fields()[0].data_type,
                        DataType::FixedBytes16,
                        "left FixedBytes16 schema must be preserved"
                    );
                }
                Ok(out)
            })
            .await
            .expect("semi-join");
        assert_eq!(
            batches
                .iter()
                .map(cetra_column::Batch::num_rows)
                .sum::<usize>(),
            1
        );

        // `sessions_from_traces` preserves negative duration_ns for clock skew.
        let ctx_c = ctx.clone();
        let (sess_batches, _) = ctx
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                let raw = traces_raw_schema().map_err(run_err_to_query)?;
                let spec = ScanSpec {
                    projection: Some(
                        sessions_from_traces_projection(&raw).map_err(run_err_to_query)?,
                    ),
                    ..ScanSpec::default()
                };
                let proj = ctx_c.traces.projected_schema(&spec)?;
                let streams = ctx_c.traces.open_partitions(&spec, exec_ctx)?;
                let sess = sessions_from_traces(streams, &proj, exec_ctx)?;
                let pool = Arc::clone(&exec_ctx.pool);
                let sinks = run_pipeline(
                    exec_ctx,
                    sess.streams,
                    |_| Ok(Vec::new()),
                    move |_| Ok(CollectSink::new(&pool)),
                )?;
                Ok(sinks
                    .into_iter()
                    .flat_map(CollectSink::into_batches)
                    .collect::<Vec<_>>())
            })
            .await
            .expect("sessions");
        let b = sess_batches.iter().find(|b| b.num_rows() > 0).expect("row");
        assert_eq!(
            i64_at(b, require_col(b, DURATION_NS).expect("dur"), 0).expect("dur"),
            -8_000
        );

        let _ = storage.shutdown().await;
    }

    #[tokio::test]
    async fn strict_exclusions_with_trace_ids_and_sessions_from_traces() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");

        // Trace 1 (clean, session "s1"): two spans, costs 0.1 + 0.2
        let mut s1: Span = span_row(1, 1, 1_000_000, 2_000_000);
        s1.end_time = 2_000_000;
        s1.session_id = Some("s1".to_owned());
        s1.user_id = Some("u1".to_owned());
        s1.cost_total = Some(0.1);
        s1.tags = vec!["b".to_owned()];

        let mut s1_child: Span = span_row(1, 2, 1_500_000, 3_000_000);
        s1_child.end_time = 3_000_000;
        s1_child.parent_span_id = Some(s1.span_id);
        s1_child.session_id = Some("s1".to_owned());
        s1_child.cost_total = Some(0.2);
        s1_child.tags = vec!["a".to_owned(), "b".to_owned()];

        // Trace 2 (eval trace): root has reserved eval env, child does not -> strict exclusion on Spans
        // must still drop child by anti-joining TracesSource!
        let mut s2_root: Span = span_row(2, 1, 1_000_000, 2_000_000);
        s2_root.environment = Some(environment::EVAL.to_owned());
        s2_root.session_id = Some("s2".to_owned());

        let mut s2_child: Span = span_row(2, 2, 1_500_000, 2_500_000);
        s2_child.parent_span_id = Some(s2_root.span_id);
        s2_child.environment = None;

        let t1_bytes = *s1.trace_id.as_bytes();
        let t2_bytes = *s2_root.trace_id.as_bytes();

        storage
            .append_spans(project, span_rows(&[s1, s1_child, s2_root, s2_child]))
            .await
            .expect("append spans");

        let ctx = EngineContext::from_storage(&storage, project, &QueryOptions::new(None, None))
            .expect("ctx");

        // Test strict_exclusions on Spans restricted to &[t1_bytes, t2_bytes]
        let ctx_c = ctx.clone();
        let (kept_spans, _) = ctx
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                let raw = spans_raw_schema().map_err(run_err_to_query)?;
                let streams = ctx_c
                    .spans
                    .open_partitions(&ScanSpec::default(), exec_ctx)?;
                let filtered = strict_exclusions_spans(
                    &ctx_c,
                    exec_ctx,
                    streams,
                    raw,
                    Some(&[t1_bytes, t2_bytes]),
                )?;
                let pool = Arc::clone(&exec_ctx.pool);
                let sinks = run_pipeline(
                    exec_ctx,
                    filtered,
                    |_| Ok(Vec::new()),
                    move |_| Ok(CollectSink::new(&pool)),
                )?;
                Ok(sinks
                    .into_iter()
                    .flat_map(CollectSink::into_batches)
                    .collect::<Vec<_>>())
            })
            .await
            .expect("strict spans");
        let kept_rows: usize = kept_spans.iter().map(cetra_column::Batch::num_rows).sum();
        assert_eq!(kept_rows, 2, "only clean trace 1's 2 spans must remain");

        // Test sessions_from_traces with default exclusions (drops s2 eval trace)
        let ctx_c = ctx.clone();
        let scope = ListScope {
            window: None,
            include_eval: false,
            include_experiments: false,
        };
        let (sessions, _) = ctx
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                let spec = scoped_traces_spec(&ctx_c, scope, false).map_err(run_err_to_query)?;
                let traces_schema = traces_raw_schema().map_err(run_err_to_query)?;
                let streams = ctx_c.traces.open_partitions(&spec, exec_ctx)?;
                let sess = sessions_from_traces(streams, &traces_schema, exec_ctx)?;
                let pool = Arc::clone(&exec_ctx.pool);
                let sinks = run_pipeline(
                    exec_ctx,
                    sess.streams,
                    |_| Ok(Vec::new()),
                    move |_| Ok(CollectSink::new(&pool)),
                )?;
                Ok(sinks
                    .into_iter()
                    .flat_map(CollectSink::into_batches)
                    .collect::<Vec<_>>())
            })
            .await
            .expect("sessions");

        let total_sessions: usize = sessions.iter().map(cetra_column::Batch::num_rows).sum();
        assert_eq!(total_sessions, 1);
        let b = sessions
            .iter()
            .find(|b| b.num_rows() > 0)
            .expect("one batch");
        assert_eq!(
            string_at(b, require_col(b, traces::SESSION_ID).expect("sid"), 0)
                .expect("str")
                .as_deref(),
            Some("s1")
        );
        assert_eq!(
            i64_at(b, require_col(b, "trace_count").expect("tc"), 0).expect("tc"),
            1
        );
        let cost = decimal_to_f64_at(b, require_col(b, traces::COST_TOTAL).expect("cost"), 0)
            .expect("cost")
            .expect("some");
        assert!((cost - 0.3).abs() < 1e-12);
        assert_eq!(
            i64_at(b, require_col(b, DURATION_NS).expect("dur"), 0).expect("dur"),
            2_000_000
        );

        let _ = storage.shutdown().await;
    }

    #[tokio::test]
    async fn search_predicate_emits_single_cnf_or_clause() {
        use std::sync::Mutex;

        #[derive(Debug)]
        struct RecordingScan {
            schema: Arc<Schema>,
            specs: Mutex<Vec<ScanSpec>>,
        }

        impl ScanSource for RecordingScan {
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
                _ctx: &ExecContext,
            ) -> Result<Vec<Box<dyn PartitionStream>>, QueryError> {
                self.specs.lock().expect("lock").push(spec.clone());
                Ok(Vec::new())
            }

            fn explain_summary(&self, _spec: &ScanSpec) -> String {
                "RecordingScan".to_owned()
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");
        let mut ctx =
            EngineContext::from_storage(&storage, project, &QueryOptions::new(None, None))
                .expect("ctx");
        let recorded = Arc::new(RecordingScan {
            schema: spans_raw_schema().expect("schema"),
            specs: Mutex::new(Vec::new()),
        });
        ctx.spans = Arc::clone(&recorded) as Arc<dyn ScanSource>;

        let window = TimeWindow::new(0, 1000).expect("window");
        let ctx_c = ctx.clone();
        let (spans_hints, _) = ctx
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                let sp =
                    search_predicate(&ctx_c, exec_ctx, FilterView::Spans, "needle", Some(window))
                        .map_err(run_err_to_query)?;
                match sp {
                    SearchPredicate::Spans { substrings, .. } => Ok(substrings),
                    _ => Err(QueryError::internal("expected Spans search predicate")),
                }
            })
            .await
            .expect("spans search_predicate");
        assert_eq!(spans_hints.len(), 4);

        let ctx_c = ctx.clone();
        ctx.run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
            let sp = search_predicate(&ctx_c, exec_ctx, FilterView::Traces, "needle", Some(window))
                .map_err(run_err_to_query)?;
            match sp {
                SearchPredicate::Traces { .. } => Ok(()),
                _ => Err(QueryError::internal("expected Traces search predicate")),
            }
        })
        .await
        .expect("traces search_predicate");

        {
            let specs = recorded.specs.lock().expect("lock");
            assert_eq!(specs.len(), 1);
            assert_eq!(specs[0].substrings.len(), 1);
            assert_eq!(specs[0].substrings[0].len(), 4);
        }

        let _ = storage.shutdown().await;
    }

    #[tokio::test]
    async fn prepare_and_apply_strict_exclusions_filter_modes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");

        // 1. Clean project -> `StrictExclusionsFilter::None` when no bad traces exist.
        let s1: Span = span_row(1, 1, 1_000_000, 2_000_000);
        storage
            .append_spans(project, span_rows(&[s1]))
            .await
            .expect("append clean span");

        let ctx = EngineContext::from_storage(&storage, project, &QueryOptions::new(None, None))
            .expect("ctx");
        let ctx_c = ctx.clone();
        let (clean_kept, _) = ctx
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                let filter = prepare_strict_exclusions_spans(&ctx_c, exec_ctx)?;
                assert!(matches!(filter, StrictExclusionsFilter::None));
                let raw = spans_raw_schema().map_err(run_err_to_query)?;
                let streams = ctx_c
                    .spans
                    .open_partitions(&ScanSpec::default(), exec_ctx)?;
                let kept = apply_strict_exclusions_spans(&filter, &ctx_c, exec_ctx, streams, raw)?;
                let pool = Arc::clone(&exec_ctx.pool);
                let sinks = run_pipeline(
                    exec_ctx,
                    kept,
                    |_| Ok(Vec::new()),
                    move |_| Ok(CollectSink::new(&pool)),
                )?;
                Ok(sinks
                    .into_iter()
                    .flat_map(CollectSink::into_batches)
                    .map(|b| b.num_rows())
                    .sum::<usize>())
            })
            .await
            .expect("clean filter");
        assert_eq!(clean_kept, 1);

        // 2. Append an eval trace with a child span whose own environment is None ->
        //    `prepare_strict_exclusions_spans` builds `InMemory` and drops both eval spans.
        let mut s2_root: Span = span_row(2, 1, 1_000_000, 2_000_000);
        s2_root.environment = Some(environment::EVAL.to_owned());
        let mut s2_child: Span = span_row(2, 2, 1_500_000, 2_500_000);
        s2_child.parent_span_id = Some(s2_root.span_id);
        s2_child.environment = None;
        storage
            .append_spans(project, span_rows(&[s2_root, s2_child]))
            .await
            .expect("append eval spans");

        let ctx = EngineContext::from_storage(&storage, project, &QueryOptions::new(None, None))
            .expect("ctx");
        let ctx_c = ctx.clone();
        let (in_mem_kept, _) = ctx
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                let filter = prepare_strict_exclusions_spans(&ctx_c, exec_ctx)?;
                assert!(matches!(filter, StrictExclusionsFilter::InMemory { .. }));

                let raw = spans_raw_schema().map_err(run_err_to_query)?;
                // Empty streams short-circuits cleanly.
                let empty_out = apply_strict_exclusions_spans(
                    &filter,
                    &ctx_c,
                    exec_ctx,
                    Vec::new(),
                    Arc::clone(&raw),
                )?;
                assert!(empty_out.is_empty());

                // Apply across a normal spans scan.
                let streams = ctx_c
                    .spans
                    .open_partitions(&ScanSpec::default(), exec_ctx)?;
                let filtered = apply_strict_exclusions_spans(
                    &filter,
                    &ctx_c,
                    exec_ctx,
                    streams,
                    Arc::clone(&raw),
                )?;
                let pool = Arc::clone(&exec_ctx.pool);
                let sinks = run_pipeline(
                    exec_ctx,
                    filtered,
                    |_| Ok(Vec::new()),
                    move |_| Ok(CollectSink::new(&pool)),
                )?;
                let in_mem_count: usize = sinks
                    .into_iter()
                    .flat_map(CollectSink::into_batches)
                    .map(|b| b.num_rows())
                    .sum();

                // Verify `SpillFallback` path matches `InMemory`.
                let streams2 = ctx_c
                    .spans
                    .open_partitions(&ScanSpec::default(), exec_ctx)?;
                let fallback_filtered = apply_strict_exclusions_spans(
                    &StrictExclusionsFilter::SpillFallback,
                    &ctx_c,
                    exec_ctx,
                    streams2,
                    raw,
                )?;
                let pool2 = Arc::clone(&exec_ctx.pool);
                let sinks2 = run_pipeline(
                    exec_ctx,
                    fallback_filtered,
                    |_| Ok(Vec::new()),
                    move |_| Ok(CollectSink::new(&pool2)),
                )?;
                let fallback_count: usize = sinks2
                    .into_iter()
                    .flat_map(CollectSink::into_batches)
                    .map(|b| b.num_rows())
                    .sum();
                assert_eq!(in_mem_count, fallback_count);

                Ok(in_mem_count)
            })
            .await
            .expect("strict filter modes");
        assert_eq!(in_mem_kept, 1);

        let _ = storage.shutdown().await;
    }

    #[tokio::test]
    async fn can_skip_trace_semi_join_respects_visible_from_deletions_filter_and_underflow() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");
        let t0 = 1_700_000_000_000_000_000_i64;
        let prod_span = span_row(1, 0, t0 + 10_000, t0 + 20_000);
        storage
            .append_spans(project, span_rows(&[prod_span]))
            .await
            .expect("append prod span");

        let clean_window = TimeWindow::new(t0, t0 + 100_000).expect("window");

        // 1. Clean project, no visible_from, no deletions, no dashboard_filter -> true.
        let ctx_clean =
            EngineContext::from_storage(&storage, project, &QueryOptions::new(None, None))
                .expect("ctx");
        let ctx_c = ctx_clean.clone();
        let can_skip = ctx_clean
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                can_skip_trace_semi_join(
                    &ctx_c,
                    exec_ctx,
                    &TraceSemiJoinParams {
                        lookback_ns: 86_400_000_000_000,
                        ends_after_from: true,
                        scope: ListScope {
                            window: Some(clean_window),
                            include_eval: false,
                            include_experiments: false,
                        },
                        references_environment: false,
                        dashboard_filter: None,
                    },
                )
                .map_err(run_err_to_query)
            })
            .await
            .expect("clean skip")
            .0;
        assert!(can_skip);

        // 2. dashboard_filter present -> false.
        let ctx_c = ctx_clean.clone();
        let with_filter = ctx_clean
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                can_skip_trace_semi_join(
                    &ctx_c,
                    exec_ctx,
                    &TraceSemiJoinParams {
                        lookback_ns: 86_400_000_000_000,
                        ends_after_from: true,
                        scope: ListScope {
                            window: Some(clean_window),
                            include_eval: false,
                            include_experiments: false,
                        },
                        references_environment: false,
                        dashboard_filter: Some("name = 'x'"),
                    },
                )
                .map_err(run_err_to_query)
            })
            .await
            .expect("filter")
            .0;
        assert!(!with_filter);

        // 3. Lookback underflow on i64::MIN when !(include_eval && include_experiments) -> Err.
        let ctx_c = ctx_clean.clone();
        let underflow_err = ctx_clean
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                can_skip_trace_semi_join(
                    &ctx_c,
                    exec_ctx,
                    &TraceSemiJoinParams {
                        lookback_ns: 86_400_000_000_000,
                        ends_after_from: true,
                        scope: ListScope {
                            window: Some(TimeWindow::new(i64::MIN, 0).expect("win")),
                            include_eval: false,
                            include_experiments: false,
                        },
                        references_environment: false,
                        dashboard_filter: None,
                    },
                )
                .map_err(run_err_to_query)
            })
            .await
            .expect_err("underflow");
        match underflow_err {
            RunError::InvalidRequest(msg) => assert_eq!(msg, "from is out of range"),
            other => panic!("unexpected {other:?}"),
        }

        // 4. visible_from.is_some() -> false.
        let ctx_vf =
            EngineContext::from_storage(&storage, project, &QueryOptions::new(None, Some(t0)))
                .expect("ctx vf");
        let ctx_c = ctx_vf.clone();
        let with_vf = ctx_vf
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                can_skip_trace_semi_join(
                    &ctx_c,
                    exec_ctx,
                    &TraceSemiJoinParams {
                        lookback_ns: 86_400_000_000_000,
                        ends_after_from: true,
                        scope: ListScope {
                            window: Some(clean_window),
                            include_eval: false,
                            include_experiments: false,
                        },
                        references_environment: false,
                        dashboard_filter: None,
                    },
                )
                .map_err(run_err_to_query)
            })
            .await
            .expect("visible_from")
            .0;
        assert!(!with_vf);

        // 5. Pending DeletionScope::User -> false.
        storage
            .register_deletion(crate::Deletion {
                id: "018f6b4e-7c1a-7c1a-8c1a-0000000000d2".parse().expect("did"),
                project,
                cutoff: i64::MAX,
                scope: crate::DeletionScope::User {
                    user_id: "erased-user".to_owned(),
                    trace_ids: Vec::new(),
                    session_ids: Vec::new(),
                },
            })
            .await
            .expect("register deletion");
        let ctx_del =
            EngineContext::from_storage(&storage, project, &QueryOptions::new(None, None))
                .expect("ctx del");
        let ctx_c = ctx_del.clone();
        let with_del = ctx_del
            .run_with_ctx(Duration::from_secs(5), move |exec_ctx| {
                can_skip_trace_semi_join(
                    &ctx_c,
                    exec_ctx,
                    &TraceSemiJoinParams {
                        lookback_ns: 86_400_000_000_000,
                        ends_after_from: true,
                        scope: ListScope {
                            window: Some(clean_window),
                            include_eval: false,
                            include_experiments: false,
                        },
                        references_environment: false,
                        dashboard_filter: None,
                    },
                )
                .map_err(run_err_to_query)
            })
            .await
            .expect("deletion")
            .0;
        assert!(!with_del);

        let _ = storage.shutdown().await;
    }
}
