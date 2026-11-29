//! The catalogs and schemas every oracle case is planned against.

use std::sync::Arc;

use cetra_column::types::{DataType, Field, Schema};
use cetra_query::exec::source::BatchSource;
use cetra_query::filter::FilterView;
use cetra_query::sql::{
    SqlCatalog, scores_view_schema, sessions_view_schema, spans_view_schema, traces_view_schema,
};

/// The four filter views, in the order outcomes are written.
pub const FILTER_VIEWS: [FilterView; 4] = [
    FilterView::Traces,
    FilterView::Spans,
    FilterView::Sessions,
    FilterView::Scores,
];

/// The catalog every SQL case is planned against: the four views of `SqlCatalog::new(None, None)`
/// plus the two server views, empty.
#[allow(clippy::expect_used)] // the schemas are constants; a failure is a bug in this file
pub fn oracle_catalog() -> SqlCatalog {
    let mut catalog = SqlCatalog::new(None, None);
    catalog
        .register_batch_source(
            "dataset_items",
            Arc::new(BatchSource::empty(dataset_items_schema())),
        )
        .expect("dataset_items is registered once");
    catalog
        .register_batch_source(
            "experiment_items",
            Arc::new(BatchSource::empty(experiment_items_schema())),
        )
        .expect("experiment_items is registered once");
    catalog
}

/// The schema a filter on `view` is compiled against.
pub fn filter_schema(view: FilterView) -> Arc<Schema> {
    match view {
        FilterView::Traces => traces_view_schema(),
        FilterView::Spans => spans_view_schema(),
        FilterView::Sessions => sessions_view_schema(),
        FilterView::Scores => scores_view_schema(),
    }
}

/// The name of a filter view as the outcome writes it.
pub fn view_name(view: FilterView) -> &'static str {
    match view {
        FilterView::Traces => "traces",
        FilterView::Spans => "spans",
        FilterView::Sessions => "sessions",
        FilterView::Scores => "scores",
    }
}

/// The schema of the `dataset_items` view.
// Copied from `crates/server/src/datasets/sql_views.rs:312-321`.
#[allow(clippy::expect_used)] // the schemas are constants; a failure is a bug in this file
pub fn dataset_items_schema() -> Arc<Schema> {
    Schema::try_new_arc(vec![
        Field::new("dataset_id", DataType::Utf8, false),
        Field::new("dataset_name", DataType::Utf8, false),
        Field::new("dataset_version", DataType::I64, false),
        Field::new("item_id", DataType::Utf8, false),
        Field::new("input", DataType::Utf8, false),
        Field::new("expected_output", DataType::Utf8, true),
        Field::new("metadata", DataType::Utf8, false),
        Field::new("source_trace_id", DataType::Utf8, true),
        Field::new("source_span_id", DataType::Utf8, true),
        Field::new("created_at", DataType::timestamp_utc(), false),
    ])
    .expect("the dataset_items schema is valid")
}

/// The schema of the `experiment_items` view.
// Copied from `crates/server/src/datasets/sql_views.rs:357-369`.
#[allow(clippy::expect_used)] // the schemas are constants; a failure is a bug in this file
pub fn experiment_items_schema() -> Arc<Schema> {
    Schema::try_new_arc(vec![
        Field::new("experiment_id", DataType::Utf8, false),
        Field::new("experiment_name", DataType::Utf8, false),
        Field::new("dataset_id", DataType::Utf8, true),
        Field::new("dataset_version", DataType::I64, false),
        Field::new("dataset_item_id", DataType::Utf8, false),
        Field::new("repetition", DataType::I64, false),
        Field::new("trace_id", DataType::Utf8, true),
        Field::new("input", DataType::Utf8, false),
        Field::new("expected_output", DataType::Utf8, true),
        Field::new("output", DataType::Utf8, true),
        Field::new("error", DataType::Utf8, true),
        Field::new("latency_ns", DataType::I64, true),
        Field::new("created_at", DataType::timestamp_utc(), false),
    ])
    .expect("the experiment_items schema is valid")
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn the_catalog_has_six_tables() {
        let names = oracle_catalog().registered_names();
        let expected: HashSet<String> = [
            "spans",
            "traces",
            "scores",
            "sessions",
            "dataset_items",
            "experiment_items",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(names, expected);
    }

    #[test]
    fn every_filter_view_has_a_schema() {
        for view in FILTER_VIEWS {
            let schema = filter_schema(view);
            assert!(!schema.is_empty(), "{} has no columns", view_name(view));
            assert!(
                schema.index_of("start_time").is_some() || schema.index_of("created_at").is_some(),
                "{} has no time column",
                view_name(view)
            );
        }
    }
}
