//! Execution and assembly for flow-conserving multi-stage `shape: "sankey"` widget queries.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::Arc;

use cetra_column::{Batch, DataType, ScalarValue};
use cetra_query::exec::streaming::FilterOp;
use cetra_query::exec::{
    ExecContext, HashAgg, HashAggSpec, PushOperator, run_pipeline as exec_run_pipeline,
};
use cetra_query::{BinaryOp, Expr};

use super::columns::{
    active_rows, internal, raw_decimal_to_f64_at, raw_f64_at, raw_i64_at, raw_string_at,
    require_col,
};
use super::context::{EngineContext, query_err_to_run};
use super::widgets::{
    Agg, MeasurePlan, PreparedStreams, SankeyLink, SankeyNode, SankeyStage, WidgetData, WidgetPlan,
    WidgetScopeCfg, build_measure_aggs, cmp_f64_desc, col_expr, prepare_widget_streams,
};
use crate::query_error::RunError;
use crate::views::TimeWindow;

pub(super) struct RawHopEdge {
    pub(super) stage: usize,
    pub(super) src_slot: i64,
    pub(super) dst_slot: i64,
    pub(super) value: f64,
}

struct StageRank {
    label: String,
    value: Option<f64>,
}

impl Eq for StageRank {}

impl PartialEq for StageRank {
    fn eq(&self, other: &Self) -> bool {
        cmp_stage_rank(self, other) == Ordering::Equal
    }
}

impl Ord for StageRank {
    fn cmp(&self, other: &Self) -> Ordering {
        // Max-heap keeps the worst rank (`Ordering::Greater`) at root.
        cmp_stage_rank(self, other)
    }
}

impl PartialOrd for StageRank {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn cmp_stage_rank(a: &StageRank, b: &StageRank) -> Ordering {
    let ord = match (a.value, b.value) {
        (Some(va), Some(vb)) => cmp_f64_desc(va, vb),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    ord.then_with(|| a.label.cmp(&b.label))
}

struct NodeCandidate {
    slot: i64,
    label: Option<String>,
    other: bool,
    total: f64,
}

fn empty_sankey(plan: &WidgetPlan) -> WidgetData {
    WidgetData::Sankey {
        stages: plan
            .stages
            .iter()
            .map(|s| SankeyStage {
                field: s.field.clone(),
                nodes: Vec::new(),
            })
            .collect(),
        links: Vec::new(),
    }
}

fn read_m0_value(
    batch: &Batch,
    phys_row: usize,
    m0: &MeasurePlan,
) -> Result<Option<f64>, RunError> {
    let col = require_col(batch, &m0.col_name)?;
    if m0.agg == Agg::Sum && m0.is_cost {
        raw_decimal_to_f64_at(col, phys_row)
    } else {
        raw_f64_at(col, phys_row)
    }
}

fn slot_expr(stage_col: &Expr, top_names: &[String]) -> Expr {
    Expr::Case {
        operand: None,
        when_then: top_names
            .iter()
            .enumerate()
            .map(|(idx, name)| {
                (
                    Expr::Binary {
                        left: Box::new(stage_col.clone()),
                        op: BinaryOp::Eq,
                        right: Box::new(Expr::Literal(ScalarValue::Utf8(name.clone()))),
                        data_type: DataType::Bool,
                    },
                    Expr::Literal(ScalarValue::I64(idx as i64)),
                )
            })
            .collect(),
        else_expr: Some(Box::new(Expr::Literal(ScalarValue::I64(-1)))),
        data_type: DataType::I64,
    }
}

/// Derives surviving node totals from hop edges, prunes zero-total nodes, sorts nodes
/// (`total DESC, label ASC`, `other: true` last), remaps link indices, and sorts links
/// `(stage ASC, value DESC, source ASC, target ASC)`.
pub(super) fn assemble_sankey(
    stage_fields: &[String],
    top_names: &[Vec<String>],
    raw_edges: Vec<RawHopEdge>,
) -> (Vec<SankeyStage>, Vec<SankeyLink>) {
    let n_stages = stage_fields.len();
    let surviving_edges: Vec<RawHopEdge> = raw_edges
        .into_iter()
        .filter(|edge| edge.value.is_finite() && edge.value > 0.0)
        .collect();

    let mut totals: BTreeMap<(usize, i64), f64> = BTreeMap::new();
    for edge in &surviving_edges {
        *totals.entry((edge.stage, edge.src_slot)).or_insert(0.0) += edge.value;
        if n_stages > 0 && edge.stage + 1 == n_stages - 1 {
            *totals.entry((edge.stage + 1, edge.dst_slot)).or_insert(0.0) += edge.value;
        }
    }

    let mut stages = Vec::with_capacity(n_stages);
    let mut slot_to_index: Vec<BTreeMap<i64, usize>> = Vec::with_capacity(n_stages);

    for (s, field) in stage_fields.iter().enumerate() {
        let mut candidates: Vec<NodeCandidate> = Vec::new();
        for (&(stage_idx, slot), &total) in &totals {
            if stage_idx != s || !(total.is_finite() && total > 0.0) {
                continue;
            }
            if slot == -1 {
                candidates.push(NodeCandidate {
                    slot,
                    label: None,
                    other: true,
                    total,
                });
            } else if slot >= 0 {
                let Some(name) = top_names.get(s).and_then(|v| v.get(slot as usize)) else {
                    continue;
                };
                candidates.push(NodeCandidate {
                    slot,
                    label: Some(name.clone()),
                    other: false,
                    total,
                });
            }
        }

        candidates.sort_by(|a, b| {
            a.other
                .cmp(&b.other)
                .then_with(|| cmp_f64_desc(a.total, b.total))
                .then_with(|| a.label.cmp(&b.label))
        });

        let mut map = BTreeMap::new();
        let mut nodes = Vec::with_capacity(candidates.len());
        for (idx, c) in candidates.into_iter().enumerate() {
            map.insert(c.slot, idx);
            nodes.push(SankeyNode {
                label: c.label,
                other: c.other,
                total: c.total,
            });
        }
        slot_to_index.push(map);
        stages.push(SankeyStage {
            field: field.clone(),
            nodes,
        });
    }

    let mut links = Vec::with_capacity(surviving_edges.len());
    for edge in surviving_edges {
        let Some(&source) = slot_to_index
            .get(edge.stage)
            .and_then(|m| m.get(&edge.src_slot))
        else {
            continue;
        };
        let Some(&target) = slot_to_index
            .get(edge.stage + 1)
            .and_then(|m| m.get(&edge.dst_slot))
        else {
            continue;
        };
        links.push(SankeyLink {
            stage: edge.stage,
            source,
            target,
            value: edge.value,
        });
    }

    links.sort_by(|a, b| {
        a.stage
            .cmp(&b.stage)
            .then_with(|| cmp_f64_desc(a.value, b.value))
            .then_with(|| a.source.cmp(&b.source))
            .then_with(|| a.target.cmp(&b.target))
    });

    (stages, links)
}

pub(super) fn run_sankey(
    ctx: &EngineContext,
    exec_ctx: &ExecContext,
    window: TimeWindow,
    cfg: &WidgetScopeCfg<'_>,
) -> Result<WidgetData, RunError> {
    let plan = cfg.plan;
    let m0 = plan
        .measures
        .first()
        .ok_or_else(|| internal("sankey requires one measure"))?;

    // Pass 1: stage ranking over the uniform population.
    let mut top_names: Vec<Vec<String>> = Vec::with_capacity(plan.stages.len());
    for (stage_idx, stage) in plan.stages.iter().enumerate() {
        let PreparedStreams { streams, schema } =
            prepare_widget_streams(ctx, exec_ctx, window, None, cfg)?;
        if streams.is_empty() {
            return Ok(empty_sankey(plan));
        }

        let stage_col_name = format!("stage_{stage_idx}");
        let stage_col = col_expr(&schema, &stage_col_name)?;
        let aggs = build_measure_aggs(&schema, plan)?;
        let agg_spec = HashAggSpec {
            group_by: vec![(stage_col_name.clone(), stage_col)],
            aggs,
        };

        let sinks = exec_run_pipeline(exec_ctx, streams, |_| Ok(Vec::new()), {
            let spec_c = agg_spec.clone();
            let schema_c = Arc::clone(&schema);
            let ctx_c = exec_ctx.clone();
            move |_| HashAgg::new(spec_c.clone(), Arc::clone(&schema_c), ctx_c.clone())
        })
        .map_err(query_err_to_run)?;

        let mut stream = HashAgg::combine_sinks_to_stream(sinks, &agg_spec, &schema, exec_ctx)
            .map_err(query_err_to_run)?;
        let mut heap: BinaryHeap<StageRank> = BinaryHeap::with_capacity(stage.limit);
        let mut res = exec_ctx.pool.register("widget_sankey_rank", false);
        while let Some(batch) = stream
            .next_batch(&exec_ctx.eval.cancel, Some(&mut res))
            .map_err(query_err_to_run)?
        {
            let key_col = require_col(&batch, &stage_col_name)?;
            for phys_row in active_rows(&batch) {
                let label = raw_string_at(key_col, phys_row)?
                    .ok_or_else(|| internal("sankey stage key is null"))?;
                let value = read_m0_value(&batch, phys_row, m0)?;
                let item = StageRank { label, value };
                if heap.len() < stage.limit {
                    heap.push(item);
                } else if let Some(worst) = heap.peek()
                    && cmp_stage_rank(&item, worst) == Ordering::Less
                {
                    let _ = heap.pop();
                    heap.push(item);
                }
            }
            drop(batch);
            res.free();
        }

        let mut ranked: Vec<StageRank> = heap.into_iter().collect();
        ranked.sort_by(cmp_stage_rank);
        let names: Vec<String> = ranked.into_iter().map(|r| r.label).collect();
        if names.is_empty() {
            return Ok(empty_sankey(plan));
        }
        top_names.push(names);
    }

    // Pass 2: flow-conserving hop scans filtered by the conjunction of all `other == false` stages.
    let mut raw_edges = Vec::new();
    for hop_stage in 0..(plan.stages.len() - 1) {
        let PreparedStreams { streams, schema } =
            prepare_widget_streams(ctx, exec_ctx, window, None, cfg)?;
        if streams.is_empty() {
            return Ok(empty_sankey(plan));
        }

        let mut kept_filter: Option<Expr> = None;
        for (k, stage) in plan.stages.iter().enumerate() {
            if stage.other {
                continue;
            }
            let stage_col = col_expr(&schema, &format!("stage_{k}"))?;
            let pred = Expr::InList {
                expr: Box::new(stage_col),
                list: top_names[k]
                    .iter()
                    .map(|name| Expr::Literal(ScalarValue::Utf8(name.clone())))
                    .collect(),
                negated: false,
                redacted: false,
            };
            kept_filter = Some(match kept_filter {
                None => pred,
                Some(acc) => Expr::Binary {
                    left: Box::new(acc),
                    op: BinaryOp::And,
                    right: Box::new(pred),
                    data_type: DataType::Bool,
                },
            });
        }

        let slot_a = slot_expr(
            &col_expr(&schema, &format!("stage_{hop_stage}"))?,
            &top_names[hop_stage],
        );
        let slot_b = slot_expr(
            &col_expr(&schema, &format!("stage_{}", hop_stage + 1))?,
            &top_names[hop_stage + 1],
        );
        let aggs = build_measure_aggs(&schema, plan)?;
        let agg_spec = HashAggSpec {
            group_by: vec![
                ("src_slot".to_owned(), slot_a),
                ("dst_slot".to_owned(), slot_b),
            ],
            aggs,
        };

        let sinks =
            exec_run_pipeline(
                exec_ctx,
                streams,
                {
                    let pred = kept_filter.clone();
                    let ctx_c = exec_ctx.clone();
                    move |_| match &pred {
                        Some(p) => Ok(vec![Box::new(FilterOp::new(p.clone(), ctx_c.clone()))
                            as Box<dyn PushOperator>]),
                        None => Ok(Vec::new()),
                    }
                },
                {
                    let spec_c = agg_spec.clone();
                    let schema_c = Arc::clone(&schema);
                    let ctx_c = exec_ctx.clone();
                    move |_| HashAgg::new(spec_c.clone(), Arc::clone(&schema_c), ctx_c.clone())
                },
            )
            .map_err(query_err_to_run)?;

        let mut stream = HashAgg::combine_sinks_to_stream(sinks, &agg_spec, &schema, exec_ctx)
            .map_err(query_err_to_run)?;
        let mut res = exec_ctx.pool.register("widget_sankey_hop", false);
        while let Some(batch) = stream
            .next_batch(&exec_ctx.eval.cancel, Some(&mut res))
            .map_err(query_err_to_run)?
        {
            let src_col = require_col(&batch, "src_slot")?;
            let dst_col = require_col(&batch, "dst_slot")?;
            for phys_row in active_rows(&batch) {
                let src_slot = raw_i64_at(src_col, phys_row)?;
                let dst_slot = raw_i64_at(dst_col, phys_row)?;
                if let Some(value) = read_m0_value(&batch, phys_row, m0)?
                    && value.is_finite()
                    && value > 0.0
                {
                    raw_edges.push(RawHopEdge {
                        stage: hop_stage,
                        src_slot,
                        dst_slot,
                        value,
                    });
                }
            }
            drop(batch);
            res.free();
        }
    }

    let stage_fields: Vec<String> = plan.stages.iter().map(|s| s.field.clone()).collect();
    let (stages, links) = assemble_sankey(&stage_fields, &top_names, raw_edges);
    Ok(WidgetData::Sankey { stages, links })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytesize::ByteSize;
    use cetra_core::enums::{SpanKind, SpanStatus};
    use cetra_core::ids::ProjectId;
    use cetra_core::score::ScoreValue;

    use super::*;
    use crate::QueryOptions;
    use crate::config::{
        FlushConfig, MemtableConfig, QueryConfig, S3Config, StorageConfig, WalConfig,
    };
    use crate::reads::buckets::{Bucket, BucketWidth};
    use crate::reads::widgets::{
        Breakdown, GroupBy, Measure, Shape, Stage, WidgetError, WidgetQuery, WidgetRequest,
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

    fn stage(field: &str, limit: usize, other: bool) -> Stage {
        Stage {
            field: field.to_owned(),
            limit,
            other,
        }
    }

    fn measure(agg: Agg, field: Option<&str>, condition: Option<&str>) -> Measure {
        Measure {
            agg,
            field: field.map(str::to_owned),
            condition: condition.map(str::to_owned),
        }
    }

    fn base_sankey_request<'a>(query: &'a WidgetQuery) -> WidgetRequest<'a> {
        WidgetRequest {
            window: window(),
            bucket: Bucket::Fixed(BucketWidth::M15),
            dashboard_filter: None,
            group_by: None,
            include_eval: false,
            include_experiments: false,
            query,
            shape: Shape::Sankey,
            compare: false,
            timeout: Duration::from_secs(10),
        }
    }

    #[test]
    fn assemble_prunes_zero_nodes_sorts_deterministically_and_places_other_last() {
        let fields = vec!["s0".to_owned(), "s1".to_owned(), "s2".to_owned()];
        let top_names = vec![
            vec!["alpha".to_owned(), "beta".to_owned(), "unused".to_owned()],
            vec!["mid_b".to_owned(), "mid_a".to_owned()],
            vec!["end_1".to_owned(), "end_2".to_owned()],
        ];
        let raw_edges = vec![
            // Non-positive / non-finite edges must be dropped.
            RawHopEdge {
                stage: 0,
                src_slot: 2,
                dst_slot: 0,
                value: 0.0,
            },
            RawHopEdge {
                stage: 0,
                src_slot: 2,
                dst_slot: 0,
                value: -2.0,
            },
            RawHopEdge {
                stage: 0,
                src_slot: 2,
                dst_slot: 0,
                value: f64::NAN,
            },
            RawHopEdge {
                stage: 0,
                src_slot: 2,
                dst_slot: 0,
                value: f64::INFINITY,
            },
            // Hop 0: alpha -> mid_a (5), beta -> mid_b (5), other -> mid_a (20)
            // Note: mid_a and mid_b vs tie-breaking & other having larger total than named nodes.
            RawHopEdge {
                stage: 0,
                src_slot: 0,
                dst_slot: 1,
                value: 5.0,
            },
            RawHopEdge {
                stage: 0,
                src_slot: 1,
                dst_slot: 0,
                value: 5.0,
            },
            RawHopEdge {
                stage: 0,
                src_slot: -1,
                dst_slot: 1,
                value: 20.0,
            },
            // Hop 1: mid_a -> end_1 (15), mid_a -> end_2 (10), mid_b -> end_2 (5)
            RawHopEdge {
                stage: 1,
                src_slot: 1,
                dst_slot: 0,
                value: 15.0,
            },
            RawHopEdge {
                stage: 1,
                src_slot: 1,
                dst_slot: 1,
                value: 10.0,
            },
            RawHopEdge {
                stage: 1,
                src_slot: 0,
                dst_slot: 1,
                value: 5.0,
            },
        ];

        let (stages, links) = assemble_sankey(&fields, &top_names, raw_edges);
        assert_eq!(stages.len(), 3);

        // Stage 0: "unused" pruned; tie on 5.0 sorted by label ASC ("alpha" < "beta"); "other" (20.0) placed LAST.
        assert_eq!(
            stages[0].nodes,
            vec![
                SankeyNode {
                    label: Some("alpha".to_owned()),
                    other: false,
                    total: 5.0,
                },
                SankeyNode {
                    label: Some("beta".to_owned()),
                    other: false,
                    total: 5.0,
                },
                SankeyNode {
                    label: None,
                    other: true,
                    total: 20.0,
                },
            ]
        );
        // Stage 1: mid_a (25.0) before mid_b (5.0).
        assert_eq!(
            stages[1].nodes,
            vec![
                SankeyNode {
                    label: Some("mid_a".to_owned()),
                    other: false,
                    total: 25.0,
                },
                SankeyNode {
                    label: Some("mid_b".to_owned()),
                    other: false,
                    total: 5.0,
                },
            ]
        );
        // Stage 2: end_1 (15.0) and end_2 (15.0) tied -> label ASC ("end_1" < "end_2").
        assert_eq!(
            stages[2].nodes,
            vec![
                SankeyNode {
                    label: Some("end_1".to_owned()),
                    other: false,
                    total: 15.0,
                },
                SankeyNode {
                    label: Some("end_2".to_owned()),
                    other: false,
                    total: 15.0,
                },
            ]
        );

        // Links sorted by (stage ASC, value DESC, source ASC, target ASC).
        assert_eq!(
            links,
            vec![
                SankeyLink {
                    stage: 0,
                    source: 2, // other
                    target: 0, // mid_a
                    value: 20.0,
                },
                SankeyLink {
                    stage: 0,
                    source: 0, // alpha
                    target: 0, // mid_a
                    value: 5.0,
                },
                SankeyLink {
                    stage: 0,
                    source: 1, // beta
                    target: 1, // mid_b
                    value: 5.0,
                },
                SankeyLink {
                    stage: 1,
                    source: 0, // mid_a
                    target: 0, // end_1
                    value: 15.0,
                },
                SankeyLink {
                    stage: 1,
                    source: 0, // mid_a
                    target: 1, // end_2
                    value: 10.0,
                },
                SankeyLink {
                    stage: 1,
                    source: 1, // mid_b
                    target: 1, // end_2
                    value: 5.0,
                },
            ]
        );
    }

    #[test]
    fn assemble_preserves_literal_other_label_separately_from_other_flag() {
        let fields = vec!["s0".to_owned(), "s1".to_owned()];
        let top_names = vec![
            vec!["Other".to_owned(), "named".to_owned()],
            vec!["ok".to_owned()],
        ];
        let raw_edges = vec![
            RawHopEdge {
                stage: 0,
                src_slot: 0, // literal "Other"
                dst_slot: 0,
                value: 3.0,
            },
            RawHopEdge {
                stage: 0,
                src_slot: 1, // "named"
                dst_slot: 0,
                value: 5.0,
            },
            RawHopEdge {
                stage: 0,
                src_slot: -1, // rolled-up other: true
                dst_slot: 0,
                value: 10.0,
            },
        ];

        let (stages, links) = assemble_sankey(&fields, &top_names, raw_edges);
        assert_eq!(
            stages[0].nodes,
            vec![
                SankeyNode {
                    label: Some("named".to_owned()),
                    other: false,
                    total: 5.0,
                },
                SankeyNode {
                    label: Some("Other".to_owned()),
                    other: false,
                    total: 3.0,
                },
                SankeyNode {
                    label: None,
                    other: true,
                    total: 10.0,
                },
            ]
        );
        assert_eq!(links.len(), 3);
        assert_eq!(links[0].source, 2); // other: true
        assert_eq!(links[1].source, 0); // "named"
        assert_eq!(links[2].source, 1); // literal "Other"
    }

    #[tokio::test]
    async fn sankey_validation_rejects_bad_stages_list_fields_duplicates_and_scores_sum() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");
        let opts = QueryOptions::new(None, None);
        let ctx = QueryContext::new(storage.query(project, opts).await.expect("query"), None)
            .expect("ctx");

        // 1. validate_shape catches breakdown+stages, stage count, unknown/list/duplicate fields, limit bounds.
        let bad_shape = WidgetQuery {
            source: WidgetSource::Spans,
            filter: None,
            measures: vec![measure(Agg::Count, None, None)],
            breakdown: Some(Breakdown {
                field: "status".to_owned(),
                limit: 5,
                other: true,
            }),
            bins: None,
            stages: vec![
                stage("tags", 0, true),
                stage("model", 13, false),
                stage("model", 6, true),
                stage("no_such_field", 6, true),
            ],
        };
        let WidgetError::Fields(errs) = validate_shape(&bad_shape).expect_err("bad shape") else {
            panic!("expected Fields error");
        };
        let pairs: Vec<(&str, &str)> = errs
            .iter()
            .map(|e| (e.path.as_str(), e.message.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("stages", "stages and breakdown cannot both be set"),
                ("stages", "a sankey chart has 2 or 3 stages"),
                ("stages[0].field", "a sankey stage cannot be a list field"),
                ("stages[0].limit", "must be 1 to 12"),
                ("stages[1].limit", "must be 1 to 12"),
                ("stages[2].field", "sankey stages must use distinct fields"),
                ("stages[3].field", "not a breakdown field of this source"),
            ]
        );

        // 1-stage query also rejected.
        let one_stage = WidgetQuery {
            source: WidgetSource::Traces,
            filter: None,
            measures: vec![measure(Agg::Count, None, None)],
            breakdown: None,
            bins: None,
            stages: vec![stage("models", 6, true)],
        };
        let WidgetError::Fields(errs) = validate_shape(&one_stage).expect_err("one stage") else {
            panic!("expected Fields error");
        };
        assert_eq!(errs[0].path, "stages");
        assert_eq!(errs[0].message, "a sankey chart has 2 or 3 stages");
        assert_eq!(errs[1].path, "stages[0].field");
        assert_eq!(errs[1].message, "a sankey stage cannot be a list field");

        // 2. validate_request rejects stages on Series/Total without duplicating breakdown conflict.
        let valid_sankey_q = WidgetQuery {
            source: WidgetSource::Traces,
            filter: None,
            measures: vec![measure(Agg::Count, None, None)],
            breakdown: None,
            bins: None,
            stages: vec![stage("name", 6, true), stage("status", 6, true)],
        };
        assert!(validate_request(Shape::Sankey, &valid_sankey_q).is_ok());
        for other_shape in [Shape::Series, Shape::Total] {
            let WidgetError::Fields(errs) =
                validate_request(other_shape, &valid_sankey_q).expect_err("stages on non-sankey")
            else {
                panic!("expected Fields error");
            };
            assert_eq!(errs.len(), 1);
            assert_eq!(errs[0].path, "stages");
            assert_eq!(errs[0].message, "stages is only valid for sankey queries");
        }

        // 3. validate_request on Shape::Sankey rejects missing stages, breakdown, multiple measures,
        //    non-count/sum agg, and condition.
        let bad_sankey_req = WidgetQuery {
            source: WidgetSource::Spans,
            filter: None,
            measures: vec![
                measure(Agg::Avg, Some("duration_ns"), Some("status = 'ok'")),
                measure(Agg::Count, None, None),
            ],
            breakdown: Some(Breakdown {
                field: "status".to_owned(),
                limit: 5,
                other: true,
            }),
            bins: None,
            stages: Vec::new(),
        };
        let WidgetError::Fields(errs) =
            validate_request(Shape::Sankey, &bad_sankey_req).expect_err("bad sankey req")
        else {
            panic!("expected Fields error");
        };
        let pairs: Vec<(&str, &str)> = errs
            .iter()
            .map(|e| (e.path.as_str(), e.message.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("stages", "a sankey query needs 2 or 3 stages"),
                ("breakdown", "a sankey query cannot have a breakdown"),
                ("measures", "a sankey query has exactly one measure"),
                ("measures[0].agg", "a sankey query must use count or sum"),
                (
                    "measures[0].where",
                    "a sankey measure cannot have a condition"
                ),
            ]
        );

        // 4. validate_request on Shape::Sankey rejects Sum on Scores (both direct and via widget_query).
        let scores_sum = WidgetQuery {
            source: WidgetSource::Scores,
            filter: None,
            measures: vec![measure(Agg::Sum, Some("value_num"), None)],
            breakdown: None,
            bins: None,
            stages: vec![stage("name", 6, true), stage("source", 6, true)],
        };
        let WidgetError::Fields(errs) = widget_query(&ctx, base_sankey_request(&scores_sum))
            .await
            .expect_err("scores sum")
        else {
            panic!("expected Fields error");
        };
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].path, "measures[0].field");
        assert_eq!(
            errs[0].message,
            "a sankey query cannot sum signed score values"
        );

        let _ = storage.shutdown().await;
    }

    #[tokio::test]
    async fn sankey_two_stage_count_and_three_stage_sum_cost_decimal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");

        // Ingest 7 spans across 3 features, 3 models, 2 statuses with exact decimal costs.
        let rows_spec = [
            (1u16, "chat", "gpt-4o", SpanStatus::Ok, 0.1),
            (2, "chat", "gpt-4o", SpanStatus::Ok, 0.2),
            (3, "chat", "claude-3", SpanStatus::Error, 0.3),
            (4, "rag", "gpt-4o", SpanStatus::Ok, 0.15),
            (5, "rag", "gemini-2", SpanStatus::Ok, 0.25),
            (6, "agent", "claude-3", SpanStatus::Ok, 0.4),
            (7, "agent", "gemini-2", SpanStatus::Error, 0.6),
        ];
        let mut spans = Vec::with_capacity(rows_spec.len());
        for (t, feat, model, status, cost) in rows_spec {
            let mut s = span_row(t, 0, T0 + i64::from(t) * MIN, T0 + i64::from(t) * MIN);
            s.name = if t <= 4 { "flow-a" } else { "flow-b" }.to_owned();
            s.span_kind = SpanKind::Llm;
            s.metadata.insert("feature".to_owned(), feat.to_owned());
            s.response_model = Some(model.to_owned());
            s.status = status;
            s.cost_total = Some(cost);
            spans.push(s);
        }
        storage
            .append_spans(project, span_rows(&spans))
            .await
            .expect("append spans");

        let opts = QueryOptions::new(None, None);
        let ctx = QueryContext::new(storage.query(project, opts).await.expect("query"), None)
            .expect("ctx");

        // 1. Two-stage Count on Traces (`name` -> `status`).
        let q_traces = WidgetQuery {
            source: WidgetSource::Traces,
            filter: None,
            measures: vec![measure(Agg::Count, None, None)],
            breakdown: None,
            bins: None,
            stages: vec![stage("name", 6, true), stage("status", 6, true)],
        };
        let WidgetData::Sankey { stages, links } =
            widget_query(&ctx, base_sankey_request(&q_traces))
                .await
                .expect("2-stage traces count")
        else {
            panic!("expected Sankey");
        };
        assert_eq!(stages.len(), 2);
        assert_eq!(stages[0].field, "name");
        assert_eq!(stages[1].field, "status");
        let s0_sum: f64 = stages[0].nodes.iter().map(|n| n.total).sum();
        let s1_sum: f64 = stages[1].nodes.iter().map(|n| n.total).sum();
        assert_eq!(s0_sum, 7.0);
        assert_eq!(s1_sum, 7.0);
        assert_eq!(links.iter().map(|l| l.value).sum::<f64>(), 7.0);

        // 2. Three-stage Sum(cost_total) on Spans with limit=2, other=true on stages 0 and 1.
        // Total cost = 0.1+0.2+0.3+0.15+0.25+0.4+0.6 = 2.0 exactly in decimal!
        // Stage 0 totals: agent=1.0, chat=0.6, rag=0.4 -> top 2: agent, chat; other: rag (0.4).
        // Stage 1 totals: gemini-2=0.85, claude-3=0.7, gpt-4o=0.45 -> top 2: gemini-2, claude-3; other: gpt-4o (0.45).
        let q_spans = WidgetQuery {
            source: WidgetSource::Spans,
            filter: None,
            measures: vec![measure(Agg::Sum, Some("cost_total"), None)],
            breakdown: None,
            bins: None,
            stages: vec![
                stage("metadata['feature']", 2, true),
                stage("model", 2, true),
                stage("status", 6, true),
            ],
        };
        let WidgetData::Sankey { stages, links } =
            widget_query(&ctx, base_sankey_request(&q_spans))
                .await
                .expect("3-stage spans cost")
        else {
            panic!("expected Sankey");
        };
        assert_eq!(stages.len(), 3);
        let stage_sums: Vec<f64> = stages
            .iter()
            .map(|st| st.nodes.iter().map(|n| n.total).sum())
            .collect();
        for s in &stage_sums {
            assert!((*s - 2.0).abs() < 1e-12, "expected 2.0, got {s}");
        }
        assert!(stages[0].nodes.last().expect("s0 last").other);
        assert!(stages[1].nodes.last().expect("s1 last").other);

        // Flow conservation on every middle node in stage 1:
        // sum(incoming links) == sum(outgoing links) == node.total.
        for (node_idx, node) in stages[1].nodes.iter().enumerate() {
            let incoming: f64 = links
                .iter()
                .filter(|l| l.stage == 0 && l.target == node_idx)
                .map(|l| l.value)
                .sum();
            let outgoing: f64 = links
                .iter()
                .filter(|l| l.stage == 1 && l.source == node_idx)
                .map(|l| l.value)
                .sum();
            assert!(
                (incoming - node.total).abs() < 1e-12,
                "node {node_idx} incoming {incoming} != total {}",
                node.total
            );
            assert!(
                (outgoing - node.total).abs() < 1e-12,
                "node {node_idx} outgoing {outgoing} != total {}",
                node.total
            );
        }

        let _ = storage.shutdown().await;
    }

    #[tokio::test]
    async fn sankey_flow_conservation_when_one_stage_disables_other() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");

        // Stage 2 (`service_name`, limit=1, other=false):
        //   "svc-top" has 4 rows, "svc-tail" has 2 rows (excluded by stage 2's other=false!).
        // Middle stage (`model`, limit=2, other=true):
        //   "m-shared" appears in BOTH "svc-top" (2 rows) and "svc-tail" (2 rows)!
        //   "m-only-tail" appears ONLY in "svc-tail" (0 rows surviving stage 2 filter).
        // Without filtering hop 0->1 by stage 2's top set, "m-shared" would have incoming=4
        // and outgoing=2, breaking flow conservation!
        let specs = [
            (1u16, "f1", "m-shared", "svc-top"),
            (2, "f1", "m-shared", "svc-top"),
            (3, "f2", "m-top", "svc-top"),
            (4, "f3", "m-top", "svc-top"),
            (5, "f1", "m-shared", "svc-tail"),
            (6, "f2", "m-shared", "svc-tail"),
        ];
        let mut spans = Vec::with_capacity(specs.len());
        for (t, feat, model, svc) in specs {
            let mut s = span_row(t, 0, T0 + i64::from(t) * MIN, T0 + i64::from(t) * MIN);
            s.span_kind = SpanKind::Llm;
            s.metadata.insert("feature".to_owned(), feat.to_owned());
            s.response_model = Some(model.to_owned());
            s.service_name = Some(svc.to_owned());
            spans.push(s);
        }
        storage
            .append_spans(project, span_rows(&spans))
            .await
            .expect("append spans");

        let opts = QueryOptions::new(None, None);
        let ctx = QueryContext::new(storage.query(project, opts).await.expect("query"), None)
            .expect("ctx");

        let q = WidgetQuery {
            source: WidgetSource::Spans,
            filter: None,
            measures: vec![measure(Agg::Count, None, None)],
            breakdown: None,
            bins: None,
            stages: vec![
                stage("metadata['feature']", 2, true),
                stage("model", 2, true),
                stage("service_name", 1, false),
            ],
        };
        let WidgetData::Sankey { stages, links } = widget_query(&ctx, base_sankey_request(&q))
            .await
            .expect("flow conservation")
        else {
            panic!("expected Sankey");
        };

        // Only the 4 rows with service_name = "svc-top" survive across ALL stages and hops.
        assert_eq!(stages[2].nodes.len(), 1);
        assert_eq!(stages[2].nodes[0].label.as_deref(), Some("svc-top"));
        assert_eq!(stages[2].nodes[0].total, 4.0);

        for (stage_idx, st) in stages.iter().enumerate() {
            let sum: f64 = st.nodes.iter().map(|n| n.total).sum();
            assert_eq!(sum, 4.0, "stage {stage_idx} total {sum} != 4.0");
        }
        for (node_idx, node) in stages[1].nodes.iter().enumerate() {
            let incoming: f64 = links
                .iter()
                .filter(|l| l.stage == 0 && l.target == node_idx)
                .map(|l| l.value)
                .sum();
            let outgoing: f64 = links
                .iter()
                .filter(|l| l.stage == 1 && l.source == node_idx)
                .map(|l| l.value)
                .sum();
            assert_eq!(incoming, node.total);
            assert_eq!(outgoing, node.total);
        }

        let _ = storage.shutdown().await;
    }

    #[tokio::test]
    async fn sankey_uniform_population_drops_null_empty_stage_and_non_positive_sum() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");

        let mut spans = Vec::new();
        let mut mk = |t: u16,
                      feat: Option<&str>,
                      model: Option<&str>,
                      cost: Option<f64>,
                      tok: Option<i64>| {
            let mut s = span_row(t, 0, T0 + i64::from(t) * MIN, T0 + i64::from(t) * MIN);
            s.span_kind = SpanKind::Llm;
            if let Some(f) = feat {
                s.metadata.insert("feature".to_owned(), f.to_owned());
            }
            s.response_model = model.map(str::to_owned);
            s.cost_total = cost;
            s.total_tokens = tok;
            spans.push(s);
        };

        // Valid rows (both stages non-empty, positive finite cost & tokens):
        mk(1, Some("chat"), Some("gpt-4o"), Some(1.5), Some(100));
        mk(2, Some("rag"), Some("claude-3"), Some(2.5), Some(200));

        // Dropped in ALL queries (NULL or "" in ANY stage):
        mk(3, None, Some("gpt-4o"), Some(10.0), Some(1000));
        mk(4, Some(""), Some("gpt-4o"), Some(10.0), Some(1000));
        mk(5, Some("chat"), None, Some(10.0), Some(1000));
        mk(6, Some("chat"), Some(""), Some(10.0), Some(1000));

        // Dropped in Sum queries (NULL, <= 0, NaN, ±Inf):
        mk(7, Some("chat"), Some("gpt-4o"), None, None);
        mk(8, Some("chat"), Some("gpt-4o"), Some(0.0), Some(0));
        mk(9, Some("chat"), Some("gpt-4o"), Some(-5.0), Some(-50));
        mk(10, Some("chat"), Some("gpt-4o"), Some(f64::NAN), Some(10));
        mk(
            11,
            Some("chat"),
            Some("gpt-4o"),
            Some(f64::INFINITY),
            Some(10),
        );
        mk(
            12,
            Some("chat"),
            Some("gpt-4o"),
            Some(f64::NEG_INFINITY),
            Some(10),
        );

        storage
            .append_spans(project, span_rows(&spans))
            .await
            .expect("append spans");

        let opts = QueryOptions::new(None, None);
        let ctx = QueryContext::new(storage.query(project, opts).await.expect("query"), None)
            .expect("ctx");

        // 1. Sum(cost_total) (F64 -> SumCostDecimal): must NOT fail on NaN/Inf and must sum only 1.5 + 2.5 = 4.0.
        let q_cost = WidgetQuery {
            source: WidgetSource::Spans,
            filter: None,
            measures: vec![measure(Agg::Sum, Some("cost_total"), None)],
            breakdown: None,
            bins: None,
            stages: vec![
                stage("metadata['feature']", 6, true),
                stage("model", 6, true),
            ],
        };
        let WidgetData::Sankey { stages, links } = widget_query(&ctx, base_sankey_request(&q_cost))
            .await
            .expect("cost sankey")
        else {
            panic!("expected Sankey");
        };
        assert_eq!(stages[0].nodes.len(), 2);
        let total_cost: f64 = stages[0].nodes.iter().map(|n| n.total).sum();
        assert!((total_cost - 4.0).abs() < 1e-12);
        assert_eq!(links.len(), 2);

        // 2. Sum(total_tokens) (I64 -> Sum): drops NULL, <= 0, and NULL/empty stages -> 100 + 200 + 30 = 330.
        //    (Rows 10, 11, 12 have valid positive I64 tokens=10 and valid stages.)
        let q_tok = WidgetQuery {
            source: WidgetSource::Spans,
            filter: None,
            measures: vec![measure(Agg::Sum, Some("total_tokens"), None)],
            breakdown: None,
            bins: None,
            stages: vec![
                stage("metadata['feature']", 6, true),
                stage("model", 6, true),
            ],
        };
        let WidgetData::Sankey { stages, .. } = widget_query(&ctx, base_sankey_request(&q_tok))
            .await
            .expect("tokens sankey")
        else {
            panic!("expected Sankey");
        };
        let total_tok: f64 = stages[0].nodes.iter().map(|n| n.total).sum();
        assert_eq!(total_tok, 330.0);

        // 3. Count drops only NULL/empty stage rows (rows 3..=6), keeping rows 1, 2, 7..=12 (8 rows).
        let q_cnt = WidgetQuery {
            source: WidgetSource::Spans,
            filter: None,
            measures: vec![measure(Agg::Count, None, None)],
            breakdown: None,
            bins: None,
            stages: vec![
                stage("metadata['feature']", 6, true),
                stage("model", 6, true),
            ],
        };
        let WidgetData::Sankey { stages, .. } = widget_query(&ctx, base_sankey_request(&q_cnt))
            .await
            .expect("count sankey")
        else {
            panic!("expected Sankey");
        };
        let total_cnt: f64 = stages[0].nodes.iter().map(|n| n.total).sum();
        assert_eq!(total_cnt, 8.0);

        let _ = storage.shutdown().await;
    }

    #[tokio::test]
    async fn sankey_ignores_group_by_and_respects_filters() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");

        let mut spans = Vec::new();
        for (t, env, status, model) in [
            (1u16, "prod", SpanStatus::Ok, "gpt-4o"),
            (2, "prod", SpanStatus::Error, "gpt-4o"),
            (3, "staging", SpanStatus::Ok, "claude-3"),
            (4, "prod", SpanStatus::Ok, "gemini-2"),
        ] {
            let mut s = span_row(t, 0, T0 + i64::from(t) * MIN, T0 + i64::from(t) * MIN);
            s.span_kind = SpanKind::Llm;
            s.environment = Some(env.to_owned());
            s.status = status;
            s.response_model = Some(model.to_owned());
            spans.push(s);
        }
        let mut sc1 = score_row(1, 1, T0 + MIN, T0 + MIN, T0 + MIN, false, "q");
        sc1.value = ScoreValue::Numeric(0.9);
        let mut sc4 = score_row(2, 4, T0 + 4 * MIN, T0 + 4 * MIN, T0 + 4 * MIN, false, "q");
        sc4.value = ScoreValue::Numeric(0.2);

        storage
            .append_spans(project, span_rows(&spans))
            .await
            .expect("append spans");
        storage
            .append_scores(project, score_rows(&[sc1, sc4]))
            .await
            .expect("append scores");

        let opts = QueryOptions::new(None, None);
        let ctx = QueryContext::new(storage.query(project, opts).await.expect("query"), None)
            .expect("ctx");

        let q = WidgetQuery {
            source: WidgetSource::Spans,
            filter: Some("status = 'ok'".to_owned()),
            measures: vec![measure(Agg::Count, None, None)],
            breakdown: None,
            bins: None,
            stages: vec![stage("environment", 6, true), stage("model", 6, true)],
        };
        let req = WidgetRequest {
            dashboard_filter: Some("environment = 'prod' AND score('q') > 0.5"),
            group_by: Some(GroupBy::Environment),
            ..base_sankey_request(&q)
        };
        let WidgetData::Sankey { stages, links } =
            widget_query(&ctx, req).await.expect("filtered sankey")
        else {
            panic!("expected Sankey");
        };
        // Only trace 1 passes status = 'ok' AND environment = 'prod' AND score('q') > 0.5.
        assert_eq!(stages[0].nodes.len(), 1);
        assert_eq!(stages[0].nodes[0].label.as_deref(), Some("prod"));
        assert_eq!(stages[0].nodes[0].total, 1.0);
        assert_eq!(stages[1].nodes.len(), 1);
        assert_eq!(stages[1].nodes[0].label.as_deref(), Some("gpt-4o"));
        assert_eq!(links.len(), 1);

        let _ = storage.shutdown().await;
    }

    #[tokio::test]
    async fn sankey_empty_window_returns_stage_shells_with_empty_nodes_and_links() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = crate::Storage::open(test_config(dir.path()))
            .await
            .expect("open");
        let project: ProjectId = "018f6b4e-7c1a-7c1a-8c1a-000000000001".parse().expect("pid");

        let mut s = span_row(1, 0, T0 + 5 * MIN, T0 + 5 * MIN);
        s.span_kind = SpanKind::Llm;
        s.response_model = Some("gpt-4o".to_owned());
        storage
            .append_spans(project, span_rows(&[s]))
            .await
            .expect("append spans");

        let opts = QueryOptions::new(None, None);
        let ctx = QueryContext::new(storage.query(project, opts).await.expect("query"), None)
            .expect("ctx");

        let q = WidgetQuery {
            source: WidgetSource::Spans,
            filter: None,
            measures: vec![measure(Agg::Count, None, None)],
            breakdown: None,
            bins: None,
            stages: vec![
                stage("environment", 6, true),
                stage("model", 6, true),
                stage("status", 6, true),
            ],
        };
        let empty_win = TimeWindow::new(T0 + 500 * MIN, T0 + 560 * MIN).expect("empty win");
        let WidgetData::Sankey { stages, links } = widget_query(
            &ctx,
            WidgetRequest {
                window: empty_win,
                ..base_sankey_request(&q)
            },
        )
        .await
        .expect("empty window sankey") else {
            panic!("expected Sankey");
        };
        assert_eq!(stages.len(), 3);
        assert_eq!(stages[0].field, "environment");
        assert_eq!(stages[1].field, "model");
        assert_eq!(stages[2].field, "status");
        assert!(stages.iter().all(|s| s.nodes.is_empty()));
        assert!(links.is_empty());

        let _ = storage.shutdown().await;
    }
}
