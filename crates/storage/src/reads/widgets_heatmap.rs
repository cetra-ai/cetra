//! Two-pass distribution heatmap query execution and Y-bin edge computation (`Shape::Heatmap`).

use std::sync::Arc;

use cetra_column::{Batch, DataType, ScalarValue, Schema};
use cetra_query::exec::{
    AggExpr, AggFunc, ExecContext, HashAgg, HashAggSpec, PartitionStream,
    run_pipeline as exec_run_pipeline,
};
use cetra_query::{BinaryOp, Expr};

use crate::query_error::RunError;
use crate::reads::buckets::BUCKET;
use crate::reads::columns::{
    active_rows, internal, raw_f64_at, raw_i64_at, raw_time_at, require_col,
};
use crate::reads::context::{EngineContext, query_err_to_run};
use crate::reads::widgets::{
    BIN_INPUT, BinScale, HeatmapCell, ROWS, WidgetData, WidgetScopeCfg, col_expr,
    prepare_widget_streams,
};
use crate::views::TimeWindow;

const MIN_VAL: &str = "min_val";
const MAX_VAL: &str = "max_val";
const P99_VAL: &str = "p99_val";
const MIN_POS_VAL: &str = "min_pos_val";
const BIN_COL: &str = "bin";

/// Computes finite `y_edges` and `overflow` flag from Pass 1 stats.
/// Constant ranges (`min == max`) return 1 bin `([min, max], false)`.
/// Non-constant ranges return strictly ascending `y_edges[i] < y_edges[i + 1]`.
/// Returns `(Vec::new(), false)` when stats are non-finite or inverted (`min > max`).
pub(super) fn compute_heatmap_edges(
    min: f64,
    max: f64,
    p99: f64,
    min_pos: Option<f64>,
    count: usize,
    scale: BinScale,
) -> (Vec<f64>, bool) {
    if !min.is_finite() || !max.is_finite() || min > max || count < 1 {
        return (Vec::new(), false);
    }
    if min == max {
        return (vec![min, max], false);
    }
    let p99_clamped = if p99.is_finite() {
        p99.clamp(min, max)
    } else {
        max
    };
    let (cap, overflow, regular_bins) = if count >= 2 && p99_clamped > min && max > p99_clamped {
        (p99_clamped, true, count - 1)
    } else {
        (max, false, count)
    };

    let mut edges = Vec::with_capacity(count + 1);
    let use_log = scale == BinScale::Log
        && cap > 0.0
        && min_pos.is_some_and(|mp| mp.is_finite() && mp > 0.0 && mp < cap);

    if use_log {
        // Invariant: `use_log` guarantees `min_pos` is `Some(mp)` with `0 < mp < cap`.
        let mp = min_pos.unwrap_or(cap);
        if min <= 0.0 && regular_bins >= 2 {
            // Bin 0 captures non-positive / zero values `[min, mp)`; remaining bins are log-spaced `[mp, cap]`.
            edges.push(min);
            push_log_edges(&mut edges, mp, cap, regular_bins - 1);
        } else if min > 0.0 {
            push_log_edges(&mut edges, min, cap, regular_bins);
        } else {
            push_linear_edges(&mut edges, min, cap, regular_bins);
        }
    } else {
        push_linear_edges(&mut edges, min, cap, regular_bins);
    }

    if overflow {
        edges.push(max);
    }

    // Deduplicate any float-collapsed adjacent boundaries so `y_edges[i] < y_edges[i + 1]`.
    let mut deduped: Vec<f64> = Vec::with_capacity(edges.len());
    for edge in edges {
        if !edge.is_finite() {
            continue;
        }
        if deduped.last().is_none_or(|&prev| edge > prev) {
            deduped.push(edge);
        }
    }
    if deduped.len() < 2 {
        return (vec![min, max], false);
    }
    let final_overflow = overflow && deduped.len() >= 3;
    (deduped, final_overflow)
}

fn push_linear_edges(out: &mut Vec<f64>, lo: f64, hi: f64, n: usize) {
    let span = hi - lo;
    out.push(lo);
    for i in 1..n {
        let t = i as f64 / n as f64;
        let v = if span.is_finite() {
            lo + span * t
        } else {
            lo * (1.0 - t) + hi * t
        };
        if v.is_finite() && v > lo && v < hi {
            out.push(v);
        }
    }
    out.push(hi);
}

fn push_log_edges(out: &mut Vec<f64>, lo: f64, hi: f64, n: usize) {
    let ln_lo = lo.ln();
    let ln_hi = hi.ln();
    out.push(lo);
    for i in 1..n {
        let t = i as f64 / n as f64;
        let v = (ln_lo + (ln_hi - ln_lo) * t).exp();
        // Guard against 1-ULP overshoot (`v >= hi`) so exact `hi` is never dropped.
        if v.is_finite() && v > lo && v < hi {
            out.push(v);
        }
    }
    out.push(hi);
}

fn run_heatmap_agg(
    streams: Vec<Box<dyn PartitionStream>>,
    schema: &Arc<Schema>,
    agg_spec: &HashAggSpec,
    exec_ctx: &ExecContext,
    mut on_row: impl FnMut(&Batch, usize) -> Result<(), RunError>,
) -> Result<(), RunError> {
    let sinks = exec_run_pipeline(exec_ctx, streams, |_| Ok(Vec::new()), {
        let spec_c = agg_spec.clone();
        let schema_c = Arc::clone(schema);
        let ctx_c = exec_ctx.clone();
        move |_| HashAgg::new(spec_c.clone(), Arc::clone(&schema_c), ctx_c.clone())
    })
    .map_err(query_err_to_run)?;

    let mut stream = HashAgg::combine_sinks_to_stream(sinks, agg_spec, schema, exec_ctx)
        .map_err(query_err_to_run)?;
    let mut res = exec_ctx.pool.register("widget_heatmap_agg_read", false);
    while let Some(batch) = stream
        .next_batch(&exec_ctx.eval.cancel, Some(&mut res))
        .map_err(query_err_to_run)?
    {
        for phys_row in active_rows(&batch) {
            on_row(&batch, phys_row)?;
        }
        drop(batch);
        res.free();
    }
    Ok(())
}

struct Pass1Stats {
    rows: u64,
    min_val: Option<f64>,
    max_val: Option<f64>,
    p99_val: Option<f64>,
    min_pos_val: Option<f64>,
}

/// Two-pass distribution heatmap executor (`Shape::Heatmap`).
pub(super) fn run_heatmap(
    ctx: &EngineContext,
    exec_ctx: &ExecContext,
    window: TimeWindow,
    bucket_ns: i64,
    cfg: &WidgetScopeCfg<'_>,
) -> Result<WidgetData, RunError> {
    let bins = cfg
        .plan
        .bins
        .as_ref()
        .ok_or_else(|| internal("heatmap without bins"))?;

    let empty_heatmap = || WidgetData::Heatmap {
        bucket_ns,
        y_field: bins.field.clone(),
        y_edges: Vec::new(),
        overflow: false,
        cells: Vec::new(),
    };

    // Pass 1: global min, max, p99 (and min > 0 for log scale) across all finite values.
    let p1 = prepare_widget_streams(ctx, exec_ctx, window, None, cfg)?;
    if p1.streams.is_empty() {
        return Ok(empty_heatmap());
    }
    let bin_col = col_expr(&p1.schema, BIN_INPUT)?;
    let mut p1_aggs = vec![
        AggExpr {
            func: AggFunc::CountStar,
            filter: None,
            output_name: ROWS.to_owned(),
        },
        AggExpr {
            func: AggFunc::Min(bin_col.clone()),
            filter: None,
            output_name: MIN_VAL.to_owned(),
        },
        AggExpr {
            func: AggFunc::Max(bin_col.clone()),
            filter: None,
            output_name: MAX_VAL.to_owned(),
        },
        AggExpr {
            func: AggFunc::ApproxPercentileCont {
                expr: bin_col.clone(),
                quantile: 0.99,
            },
            filter: None,
            output_name: P99_VAL.to_owned(),
        },
    ];
    if bins.scale == BinScale::Log {
        let pos_filter = Expr::Binary {
            left: Box::new(bin_col.clone()),
            op: BinaryOp::Gt,
            right: Box::new(Expr::Literal(ScalarValue::F64(0.0))),
            data_type: DataType::Bool,
        };
        p1_aggs.push(AggExpr {
            func: AggFunc::Min(bin_col),
            filter: Some(pos_filter),
            output_name: MIN_POS_VAL.to_owned(),
        });
    }
    let p1_spec = HashAggSpec {
        group_by: Vec::new(),
        aggs: p1_aggs,
    };

    let mut stats: Option<Pass1Stats> = None;
    run_heatmap_agg(
        p1.streams,
        &p1.schema,
        &p1_spec,
        exec_ctx,
        |batch, phys_row| {
            let rows = u64::try_from(raw_i64_at(require_col(batch, ROWS)?, phys_row)?)
                .map_err(|_| internal("row count is negative"))?;
            let min_val = raw_f64_at(require_col(batch, MIN_VAL)?, phys_row)?;
            let max_val = raw_f64_at(require_col(batch, MAX_VAL)?, phys_row)?;
            let p99_val = raw_f64_at(require_col(batch, P99_VAL)?, phys_row)?;
            let min_pos_val = if bins.scale == BinScale::Log {
                raw_f64_at(require_col(batch, MIN_POS_VAL)?, phys_row)?
            } else {
                None
            };
            stats = Some(Pass1Stats {
                rows,
                min_val,
                max_val,
                p99_val,
                min_pos_val,
            });
            Ok(())
        },
    )?;

    let Some(stats) = stats else {
        return Ok(empty_heatmap());
    };
    if stats.rows == 0 {
        return Ok(empty_heatmap());
    }
    let (Some(min), Some(max)) = (stats.min_val, stats.max_val) else {
        return Ok(empty_heatmap());
    };
    let (y_edges, overflow) = compute_heatmap_edges(
        min,
        max,
        stats.p99_val.unwrap_or(max),
        stats.min_pos_val,
        bins.count,
        bins.scale,
    );
    if y_edges.len() < 2 {
        return Ok(empty_heatmap());
    }

    // Pass 2: assign exact bin index via `Expr::Case` over `y_edges` and aggregate `(bucket, bin)`.
    let p2 = prepare_widget_streams(ctx, exec_ctx, window, Some(bucket_ns), cfg)?;
    if p2.streams.is_empty() {
        return Ok(empty_heatmap());
    }
    let bucket_col = col_expr(&p2.schema, BUCKET)?;
    let bin_col = col_expr(&p2.schema, BIN_INPUT)?;
    let num_bins = y_edges.len() - 1;
    let bin_idx_expr = if num_bins == 1 {
        Expr::Literal(ScalarValue::I64(0))
    } else {
        let when_then = (0..num_bins - 1)
            .map(|b| {
                let cond = Expr::Binary {
                    left: Box::new(bin_col.clone()),
                    op: BinaryOp::Lt,
                    right: Box::new(Expr::Literal(ScalarValue::F64(y_edges[b + 1]))),
                    data_type: DataType::Bool,
                };
                (cond, Expr::Literal(ScalarValue::I64(b as i64)))
            })
            .collect();
        Expr::Case {
            operand: None,
            when_then,
            else_expr: Some(Box::new(Expr::Literal(ScalarValue::I64(
                (num_bins - 1) as i64,
            )))),
            data_type: DataType::I64,
        }
    };
    let p2_spec = HashAggSpec {
        group_by: vec![
            (BUCKET.to_owned(), bucket_col),
            (BIN_COL.to_owned(), bin_idx_expr),
        ],
        aggs: vec![AggExpr {
            func: AggFunc::CountStar,
            filter: None,
            output_name: ROWS.to_owned(),
        }],
    };

    let mut cells = Vec::new();
    run_heatmap_agg(
        p2.streams,
        &p2.schema,
        &p2_spec,
        exec_ctx,
        |batch, phys_row| {
            let time = raw_time_at(require_col(batch, BUCKET)?, phys_row)?;
            let bin_i64 = raw_i64_at(require_col(batch, BIN_COL)?, phys_row)?;
            let bin =
                usize::try_from(bin_i64).map_err(|_| internal("heatmap bin index is negative"))?;
            let count = u64::try_from(raw_i64_at(require_col(batch, ROWS)?, phys_row)?)
                .map_err(|_| internal("row count is negative"))?;
            if count > 0 {
                cells.push(HeatmapCell { time, bin, count });
            }
            Ok(())
        },
    )?;

    if cells.is_empty() {
        return Ok(empty_heatmap());
    }
    cells.sort_by_key(|a| (a.time, a.bin));

    Ok(WidgetData::Heatmap {
        bucket_ns,
        y_field: bins.field.clone(),
        y_edges,
        overflow,
        cells,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytesize::ByteSize;
    use cetra_core::enums::{ScoreSource, SpanKind, SpanStatus};
    use cetra_core::ids::ProjectId;
    use cetra_core::score::ScoreValue;

    use super::*;
    use crate::QueryOptions;
    use crate::config::{
        FlushConfig, MemtableConfig, QueryConfig, S3Config, StorageConfig, WalConfig,
    };
    use crate::reads::buckets::{Bucket, BucketWidth};
    use crate::reads::widgets::{
        Agg, Bins, Breakdown, GroupBy, Measure, Shape, WidgetError, WidgetQuery, WidgetRequest,
        WidgetSource, validate_request, validate_shape, widget_query,
    };
    use crate::test_support::{score_row, score_rows, span_row, span_rows};
    use crate::views::QueryContext;

    const T0: i64 = 1_700_000_000_000_000_000;
    const MIN: i64 = 60_000_000_000;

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

    fn window() -> TimeWindow {
        TimeWindow::new(T0, T0 + 60 * MIN).expect("window")
    }

    fn count_measure() -> Measure {
        Measure {
            agg: Agg::Count,
            field: None,
            condition: None,
        }
    }

    fn assert_strictly_ascending(edges: &[f64]) {
        assert!(edges.len() >= 2, "expected at least 2 edges, got {edges:?}");
        for w in edges.windows(2) {
            assert!(
                w[0].is_finite() && w[1].is_finite(),
                "non-finite: {edges:?}"
            );
            assert!(w[0] < w[1], "not strictly ascending: {edges:?}");
        }
    }

    // ---------------------------------------------------------------- pure edge tests

    #[test]
    fn edges_empty_on_non_finite_or_inverted() {
        assert_eq!(
            compute_heatmap_edges(f64::NAN, 10.0, 9.0, None, 8, BinScale::Linear),
            (Vec::new(), false)
        );
        assert_eq!(
            compute_heatmap_edges(0.0, f64::INFINITY, 9.0, None, 8, BinScale::Log),
            (Vec::new(), false)
        );
        assert_eq!(
            compute_heatmap_edges(10.0, 5.0, 8.0, None, 8, BinScale::Linear),
            (Vec::new(), false)
        );
        assert_eq!(
            compute_heatmap_edges(0.0, 10.0, 9.0, None, 0, BinScale::Linear),
            (Vec::new(), false)
        );
    }

    #[test]
    fn edges_constant_field_returns_single_bin_no_overflow() {
        for scale in [BinScale::Linear, BinScale::Log] {
            let (edges, overflow) = compute_heatmap_edges(42.0, 42.0, 42.0, Some(42.0), 12, scale);
            assert_eq!(edges, vec![42.0, 42.0]);
            assert!(!overflow);
        }
    }

    #[test]
    fn edges_linear_no_overflow_when_p99_equals_max() {
        let (edges, overflow) = compute_heatmap_edges(0.0, 100.0, 100.0, None, 5, BinScale::Linear);
        assert!(!overflow);
        assert_eq!(edges.len(), 6);
        assert_eq!(edges[0], 0.0);
        assert_eq!(edges[5], 100.0);
        assert_strictly_ascending(&edges);
    }

    #[test]
    fn edges_linear_with_outlier_caps_at_p99_and_sets_overflow() {
        let (edges, overflow) =
            compute_heatmap_edges(0.0, 10_000.0, 100.0, None, 5, BinScale::Linear);
        assert!(overflow);
        assert_eq!(edges.len(), 6);
        assert_eq!(edges[0], 0.0);
        assert_eq!(edges[4], 100.0);
        assert_eq!(edges[5], 10_000.0);
        assert_strictly_ascending(&edges);
    }

    #[test]
    fn edges_linear_extreme_f64_span_does_not_overflow_to_inf() {
        let min = -1e308;
        let max = 1e308;
        let (edges, overflow) = compute_heatmap_edges(min, max, max, None, 4, BinScale::Linear);
        assert!(!overflow);
        assert_eq!(edges.len(), 5);
        assert_eq!(edges[0], min);
        assert_eq!(edges[4], max);
        assert_strictly_ascending(&edges);
    }

    #[test]
    fn edges_log_positive_range_strictly_ascending_preserves_exact_endpoints() {
        let (edges, overflow) =
            compute_heatmap_edges(1.0, 10_000.0, 1_000.0, Some(1.0), 5, BinScale::Log);
        assert!(overflow);
        assert_eq!(edges.len(), 6);
        assert_eq!(edges[0], 1.0);
        assert_eq!(edges[4], 1_000.0);
        assert_eq!(edges[5], 10_000.0);
        assert_strictly_ascending(&edges);
    }

    #[test]
    fn edges_log_with_zeros_and_negatives_reserves_bin_zero() {
        let (edges, overflow) =
            compute_heatmap_edges(-5.0, 100.0, 100.0, Some(1.0), 5, BinScale::Log);
        assert!(!overflow);
        assert_eq!(edges.len(), 6);
        assert_eq!(edges[0], -5.0);
        assert_eq!(edges[1], 1.0);
        assert_eq!(edges[5], 100.0);
        assert_strictly_ascending(&edges);
    }

    #[test]
    fn edges_log_all_non_positive_falls_back_to_linear() {
        let (edges, overflow) = compute_heatmap_edges(-20.0, 0.0, 0.0, None, 4, BinScale::Log);
        assert!(!overflow);
        assert_eq!(edges, vec![-20.0, -15.0, -10.0, -5.0, 0.0]);
    }

    #[test]
    fn edges_deduplicates_collapsed_tiny_ranges() {
        let min = 1.0;
        let max = 1.0 + f64::EPSILON * 2.0;
        let (edges, overflow) = compute_heatmap_edges(min, max, max, Some(min), 24, BinScale::Log);
        assert!(!overflow);
        assert_strictly_ascending(&edges);
        assert!(edges.len() < 25);
        assert_eq!(edges.first(), Some(&min));
        assert_eq!(edges.last(), Some(&max));
    }

    // ---------------------------------------------------------------- storage query tests

    #[test]
    fn heatmap_validation_rejects_bad_shape_and_bins_combinations() {
        // 1. Both bins and breakdown set: single "bins" error on validate_shape and Series/Total.
        let both = WidgetQuery {
            source: WidgetSource::Traces,
            filter: None,
            measures: vec![count_measure()],
            breakdown: Some(Breakdown {
                field: "status".to_owned(),
                limit: 5,
                other: false,
            }),
            bins: Some(Bins {
                field: "duration_ns".to_owned(),
                count: 12,
                scale: BinScale::Log,
            }),
            stages: Vec::new(),
        };
        let Err(WidgetError::Fields(errs)) = validate_shape(&both) else {
            panic!("expected Fields error");
        };
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].path, "bins");
        assert_eq!(errs[0].message, "bins and breakdown cannot both be set");

        let Err(WidgetError::Fields(series_errs)) = validate_request(Shape::Series, &both) else {
            panic!("expected Fields error on Series");
        };
        assert_eq!(series_errs.len(), 1);
        assert_eq!(series_errs[0].path, "bins");

        // 2. Bad bins.field and bins.count bounds.
        let bad_bins = WidgetQuery {
            source: WidgetSource::Scores,
            filter: None,
            measures: vec![count_measure()],
            breakdown: None,
            bins: Some(Bins {
                field: "name".to_owned(),
                count: 3,
                scale: BinScale::Linear,
            }),
            stages: Vec::new(),
        };
        let Err(WidgetError::Fields(errs)) = validate_request(Shape::Heatmap, &bad_bins) else {
            panic!("expected Fields error");
        };
        assert_eq!(errs.len(), 2);
        assert_eq!(errs[0].path, "bins.field");
        assert_eq!(errs[0].message, "not a numeric field of this source");
        assert_eq!(errs[1].path, "bins.count");
        assert_eq!(errs[1].message, "must be 4 to 24");

        // 3. bins on Series/Total without breakdown -> "bins is only valid for heatmap queries".
        let valid_heatmap_q = WidgetQuery {
            source: WidgetSource::Traces,
            filter: None,
            measures: vec![count_measure()],
            breakdown: None,
            bins: Some(Bins {
                field: "duration_ns".to_owned(),
                count: 24,
                scale: BinScale::Log,
            }),
            stages: Vec::new(),
        };
        assert!(validate_request(Shape::Heatmap, &valid_heatmap_q).is_ok());
        for shape in [Shape::Series, Shape::Total] {
            let Err(WidgetError::Fields(errs)) = validate_request(shape, &valid_heatmap_q) else {
                panic!("expected Fields error on {shape:?}");
            };
            assert_eq!(errs.len(), 1);
            assert_eq!(errs[0].path, "bins");
            assert_eq!(errs[0].message, "bins is only valid for heatmap queries");
        }

        // 4. Heatmap without bins, with breakdown, >1 measure, non-count agg, and measure where.
        let bad_heatmap = WidgetQuery {
            source: WidgetSource::Spans,
            filter: None,
            measures: vec![
                Measure {
                    agg: Agg::Sum,
                    field: Some("duration_ns".to_owned()),
                    condition: Some("status = 'ok'".to_owned()),
                },
                count_measure(),
            ],
            breakdown: Some(Breakdown {
                field: "status".to_owned(),
                limit: 5,
                other: false,
            }),
            bins: None,
            stages: Vec::new(),
        };
        let Err(WidgetError::Fields(errs)) = validate_request(Shape::Heatmap, &bad_heatmap) else {
            panic!("expected Fields error");
        };
        let pairs: Vec<(&str, &str)> = errs
            .iter()
            .map(|e| (e.path.as_str(), e.message.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("bins", "a heatmap query needs bins"),
                (
                    "breakdown",
                    "a heatmap distribution query cannot have a breakdown"
                ),
                (
                    "measures",
                    "a heatmap distribution query has exactly one measure"
                ),
                (
                    "measures[0].agg",
                    "a heatmap distribution query must use count"
                ),
                (
                    "measures[0].where",
                    "a heatmap distribution measure cannot have a condition"
                ),
            ]
        );
    }

    #[tokio::test]
    async fn heatmap_traces_computed_duration_ns_bins_and_ignores_group_by() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");

        // 4 traces across 2 15m buckets with distinct durations (raw traces lack `duration_ns` column).
        let mut spans = Vec::new();
        for (t, at_min, dur_ms, model) in [
            (1u16, 5, 10_i64, "m1"),
            (2, 10, 100, "m2"),
            (3, 20, 1_000, "m1"),
            (4, 25, 10_000, "m3"),
        ] {
            let mut s = span_row(t, 0, T0 + at_min * MIN, T0 + at_min * MIN);
            s.span_kind = SpanKind::Llm;
            s.response_model = Some(model.to_owned());
            s.end_time = s.start_time + dur_ms * 1_000_000;
            spans.push(s);
        }
        storage
            .append_spans(project, span_rows(&spans))
            .await
            .expect("append");

        let opts = QueryOptions::new(None, None);
        let ctx = QueryContext::new(storage.query(project, opts).await.expect("query"), None)
            .expect("ctx");

        let q = WidgetQuery {
            source: WidgetSource::Traces,
            filter: None,
            measures: vec![count_measure()],
            breakdown: None,
            bins: Some(Bins {
                field: "duration_ns".to_owned(),
                count: 6,
                scale: BinScale::Log,
            }),
            stages: Vec::new(),
        };
        let data = widget_query(
            &ctx,
            WidgetRequest {
                window: window(),
                bucket: Bucket::Fixed(BucketWidth::M15),
                dashboard_filter: None,
                group_by: Some(GroupBy::Model),
                include_eval: true,
                include_experiments: true,
                query: &q,
                shape: Shape::Heatmap,
                compare: false,
                timeout: Duration::from_secs(10),
            },
        )
        .await
        .expect("heatmap traces");

        let WidgetData::Heatmap {
            bucket_ns,
            y_field,
            y_edges,
            overflow,
            cells,
        } = data
        else {
            panic!("expected Heatmap");
        };
        assert_eq!(bucket_ns, 15 * MIN);
        assert_eq!(y_field, "duration_ns");
        let _ = overflow;
        assert_eq!(y_edges.len(), 7);
        assert_eq!(y_edges[0], 10_000_000.0);
        assert_eq!(y_edges[6], 10_000_000_000.0);
        assert_strictly_ascending(&y_edges);
        let total: u64 = cells.iter().map(|c| c.count).sum();
        assert_eq!(total, 4);
        assert!(
            cells
                .windows(2)
                .all(|w| (w[0].time, w[0].bin) < (w[1].time, w[1].bin))
        );
        assert!(cells.iter().all(|c| c.bin < 6));

        let _ = storage.shutdown().await;
    }

    #[tokio::test]
    async fn heatmap_bimodal_outliers_produce_overflow_top_bin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");

        let mut spans = Vec::new();
        // 150 clustered spans in [10ms, 100ms], plus 1 extreme 5s outlier so p99 < max.
        for i in 0..150u16 {
            let mut s = span_row(i + 1, 0, T0 + 5 * MIN, T0 + 5 * MIN);
            let dur_ms = 10 + i64::from(i % 91);
            s.end_time = s.start_time + dur_ms * 1_000_000;
            spans.push(s);
        }
        let mut outlier = span_row(200, 0, T0 + 20 * MIN, T0 + 20 * MIN);
        outlier.end_time = outlier.start_time + 5_000_000_000;
        spans.push(outlier);

        storage
            .append_spans(project, span_rows(&spans))
            .await
            .expect("append");

        let opts = QueryOptions::new(None, None);
        let ctx = QueryContext::new(storage.query(project, opts).await.expect("query"), None)
            .expect("ctx");

        let q = WidgetQuery {
            source: WidgetSource::Spans,
            filter: None,
            measures: vec![count_measure()],
            breakdown: None,
            bins: Some(Bins {
                field: "duration_ns".to_owned(),
                count: 8,
                scale: BinScale::Log,
            }),
            stages: Vec::new(),
        };
        let WidgetData::Heatmap {
            y_edges,
            overflow,
            cells,
            ..
        } = widget_query(
            &ctx,
            WidgetRequest {
                window: window(),
                bucket: Bucket::Fixed(BucketWidth::M15),
                dashboard_filter: None,
                group_by: None,
                include_eval: true,
                include_experiments: true,
                query: &q,
                shape: Shape::Heatmap,
                compare: false,
                timeout: Duration::from_secs(10),
            },
        )
        .await
        .expect("heatmap outlier")
        else {
            panic!("expected Heatmap");
        };

        assert!(overflow);
        assert_eq!(y_edges.len(), 9);
        assert_eq!(y_edges.last(), Some(&5_000_000_000.0));
        assert!(y_edges[7] < 5_000_000_000.0);
        assert_strictly_ascending(&y_edges);
        let total: u64 = cells.iter().map(|c| c.count).sum();
        assert_eq!(total, 151);
        // The 20m bucket holds only the 5s outlier in the overflow top bin (index 7).
        let bucket_20m = T0 + 15 * MIN;
        let outlier_cells: Vec<&HeatmapCell> =
            cells.iter().filter(|c| c.time >= bucket_20m).collect();
        assert_eq!(outlier_cells.len(), 1);
        assert_eq!(outlier_cells[0].bin, 7);
        assert_eq!(outlier_cells[0].count, 1);

        let _ = storage.shutdown().await;
    }

    #[tokio::test]
    async fn heatmap_scores_negative_and_zero_values_log_and_linear() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");

        let mut scores = Vec::new();
        for (sid, val) in (1u128..).zip([
            ScoreValue::Numeric(-2.0),
            ScoreValue::Numeric(0.0),
            ScoreValue::Numeric(1.0),
            ScoreValue::Numeric(10.0),
            ScoreValue::Numeric(100.0),
            ScoreValue::Numeric(f64::NAN),
            ScoreValue::Numeric(f64::INFINITY),
            ScoreValue::Categorical {
                label: "good".to_owned(),
                value: None,
            },
        ]) {
            let mut sc = score_row(sid, 1, T0 + 5 * MIN, T0 + 5 * MIN, T0 + 5 * MIN, false, "q");
            sc.value = val;
            scores.push(sc);
        }
        // Issue score must still be excluded by WidgetSource::Scores scope.
        let mut issue_sc = score_row(99, 1, T0 + 5 * MIN, T0 + 5 * MIN, T0 + 5 * MIN, false, "q");
        issue_sc.source = ScoreSource::Issue;
        issue_sc.value = ScoreValue::Numeric(500.0);
        scores.push(issue_sc);

        storage
            .append_scores(project, score_rows(&scores))
            .await
            .expect("append scores");

        let opts = QueryOptions::new(None, None);
        let ctx = QueryContext::new(storage.query(project, opts).await.expect("query"), None)
            .expect("ctx");

        let mk_req = |scale: BinScale| WidgetQuery {
            source: WidgetSource::Scores,
            filter: None,
            measures: vec![count_measure()],
            breakdown: None,
            bins: Some(Bins {
                field: "value_num".to_owned(),
                count: 4,
                scale,
            }),
            stages: Vec::new(),
        };

        // Log scale: bin 0 is [-2.0, 1.0) holding both -2.0 and 0.0; non-finite/categorical dropped.
        let log_q = mk_req(BinScale::Log);
        let WidgetData::Heatmap {
            y_edges,
            overflow: _,
            cells,
            ..
        } = widget_query(
            &ctx,
            WidgetRequest {
                window: window(),
                bucket: Bucket::Fixed(BucketWidth::M15),
                dashboard_filter: None,
                group_by: None,
                include_eval: true,
                include_experiments: true,
                query: &log_q,
                shape: Shape::Heatmap,
                compare: false,
                timeout: Duration::from_secs(10),
            },
        )
        .await
        .expect("log scores")
        else {
            panic!("expected Heatmap");
        };
        assert_eq!(y_edges[0], -2.0);
        assert_eq!(y_edges[1], 1.0);
        assert_eq!(y_edges.last(), Some(&100.0));
        assert_strictly_ascending(&y_edges);
        assert_eq!(cells.iter().map(|c| c.count).sum::<u64>(), 5);
        assert_eq!(cells.iter().find(|c| c.bin == 0).map(|c| c.count), Some(2));

        // Linear scale: bins [-2.0, 100.0] across 4 bins.
        let lin_q = mk_req(BinScale::Linear);
        let WidgetData::Heatmap {
            y_edges: lin_edges,
            overflow: _,
            cells: lin_cells,
            ..
        } = widget_query(
            &ctx,
            WidgetRequest {
                window: window(),
                bucket: Bucket::Fixed(BucketWidth::M15),
                dashboard_filter: None,
                group_by: None,
                include_eval: true,
                include_experiments: true,
                query: &lin_q,
                shape: Shape::Heatmap,
                compare: false,
                timeout: Duration::from_secs(10),
            },
        )
        .await
        .expect("linear scores")
        else {
            panic!("expected Heatmap");
        };
        assert_eq!(lin_edges.len(), 5);
        assert_eq!(lin_edges[0], -2.0);
        assert_eq!(lin_edges.last(), Some(&100.0));
        assert_strictly_ascending(&lin_edges);
        assert_eq!(lin_cells.iter().map(|c| c.count).sum::<u64>(), 5);

        let _ = storage.shutdown().await;
    }

    #[tokio::test]
    async fn heatmap_empty_window_returns_empty_edges_and_cells() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");

        // Ingest one span with NULL `ttft_ns` inside the main window.
        let s = span_row(1, 0, T0 + 5 * MIN, T0 + 5 * MIN);
        storage
            .append_spans(project, span_rows(&[s]))
            .await
            .expect("append");

        let opts = QueryOptions::new(None, None);
        let ctx = QueryContext::new(storage.query(project, opts).await.expect("query"), None)
            .expect("ctx");

        // 1. Disjoint empty time window.
        let q_dur = WidgetQuery {
            source: WidgetSource::Traces,
            filter: None,
            measures: vec![count_measure()],
            breakdown: None,
            bins: Some(Bins {
                field: "duration_ns".to_owned(),
                count: 12,
                scale: BinScale::Log,
            }),
            stages: Vec::new(),
        };
        let empty_win = TimeWindow::new(T0 + 500 * MIN, T0 + 560 * MIN).expect("empty win");
        let WidgetData::Heatmap {
            y_field,
            y_edges,
            overflow,
            cells,
            ..
        } = widget_query(
            &ctx,
            WidgetRequest {
                window: empty_win,
                bucket: Bucket::Fixed(BucketWidth::M15),
                dashboard_filter: None,
                group_by: None,
                include_eval: true,
                include_experiments: true,
                query: &q_dur,
                shape: Shape::Heatmap,
                compare: false,
                timeout: Duration::from_secs(10),
            },
        )
        .await
        .expect("empty window")
        else {
            panic!("expected Heatmap");
        };
        assert_eq!(y_field, "duration_ns");
        assert!(y_edges.is_empty());
        assert!(!overflow);
        assert!(cells.is_empty());

        // 2. Non-empty window where all rows have NULL in the binned field (`ttft_ns`).
        let q_ttft = WidgetQuery {
            source: WidgetSource::Spans,
            filter: None,
            measures: vec![count_measure()],
            breakdown: None,
            bins: Some(Bins {
                field: "ttft_ns".to_owned(),
                count: 8,
                scale: BinScale::Linear,
            }),
            stages: Vec::new(),
        };
        let WidgetData::Heatmap {
            y_edges,
            overflow,
            cells,
            ..
        } = widget_query(
            &ctx,
            WidgetRequest {
                window: window(),
                bucket: Bucket::Fixed(BucketWidth::M15),
                dashboard_filter: None,
                group_by: None,
                include_eval: true,
                include_experiments: true,
                query: &q_ttft,
                shape: Shape::Heatmap,
                compare: false,
                timeout: Duration::from_secs(10),
            },
        )
        .await
        .expect("all null field")
        else {
            panic!("expected Heatmap");
        };
        assert!(y_edges.is_empty());
        assert!(!overflow);
        assert!(cells.is_empty());

        let _ = storage.shutdown().await;
    }

    #[tokio::test]
    async fn heatmap_respects_widget_filter_and_dashboard_filter() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");

        // Trace 1: error, score('q') = 0.9, duration 100ms
        // Trace 2: error, score('q') = 0.2, duration 500ms (excluded by dashboard_filter)
        // Trace 3: ok,    score('q') = 0.9, duration 900ms (excluded by widget filter)
        // Trace 4: error, score('q') = 0.8, duration 200ms
        let mut spans = Vec::new();
        let mut scores = Vec::new();
        for (t, is_err, dur_ms, score_val) in [
            (1u16, true, 100_i64, 0.9),
            (2, true, 500, 0.2),
            (3, false, 900, 0.9),
            (4, true, 200, 0.8),
        ] {
            let mut s = span_row(t, 0, T0 + 5 * MIN, T0 + 5 * MIN);
            s.end_time = s.start_time + dur_ms * 1_000_000;
            if is_err {
                s.status = SpanStatus::Error;
            }
            spans.push(s);
            let mut sc = score_row(
                u128::from(t),
                t,
                T0 + 5 * MIN,
                T0 + 5 * MIN,
                T0 + 5 * MIN,
                false,
                "q",
            );
            sc.value = ScoreValue::Numeric(score_val);
            scores.push(sc);
        }
        storage
            .append_spans(project, span_rows(&spans))
            .await
            .expect("append spans");
        storage
            .append_scores(project, score_rows(&scores))
            .await
            .expect("append scores");

        let opts = QueryOptions::new(None, None);
        let ctx = QueryContext::new(storage.query(project, opts).await.expect("query"), None)
            .expect("ctx");

        let q = WidgetQuery {
            source: WidgetSource::Traces,
            filter: Some("status = 'error'".to_owned()),
            measures: vec![count_measure()],
            breakdown: None,
            bins: Some(Bins {
                field: "duration_ns".to_owned(),
                count: 4,
                scale: BinScale::Linear,
            }),
            stages: Vec::new(),
        };
        let WidgetData::Heatmap {
            y_edges,
            overflow: _,
            cells,
            ..
        } = widget_query(
            &ctx,
            WidgetRequest {
                window: window(),
                bucket: Bucket::Fixed(BucketWidth::M15),
                dashboard_filter: Some("score('q') > 0.5"),
                group_by: None,
                include_eval: true,
                include_experiments: true,
                query: &q,
                shape: Shape::Heatmap,
                compare: false,
                timeout: Duration::from_secs(10),
            },
        )
        .await
        .expect("filtered heatmap")
        else {
            panic!("expected Heatmap");
        };

        // Only traces 1 (100ms) and 4 (200ms) survive both filters!
        assert_eq!(y_edges[0], 100_000_000.0);
        assert_eq!(y_edges.last(), Some(&200_000_000.0));
        assert_strictly_ascending(&y_edges);
        assert_eq!(cells.iter().map(|c| c.count).sum::<u64>(), 2);

        let _ = storage.shutdown().await;
    }
}
