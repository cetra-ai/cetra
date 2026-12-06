//! Cetra-specific `.cetra` physical layout, tiering, bloom, and payload presets.

use cetra_format::{LayoutHints, WriteOptions, WriteProfile};

use crate::catalog::FileTable;

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|&s| s.to_owned()).collect()
}

fn cetra_layout_hints() -> LayoutHints {
    LayoutHints {
        core_col_tiers: vec![
            strings(&[
                "status",
                "span_kind",
                "model",
                "name",
                "data_type",
                "value_num",
                "value_str",
            ]),
            strings(&["start_time", "created_at"]),
            strings(&["trace_id"]),
            strings(&["cost_total", "total_tokens"]),
            strings(&[
                "span_id",
                "score_id",
                "parent_span_id",
                "user_id",
                "session_id",
                "end_time",
                "ingest_time",
            ]),
            strings(&[
                "duration_ns",
                "environment",
                "provider",
                "service_name",
                "release",
            ]),
        ],
        hot_shredded_map_cols: strings(&["metadata"]),
        hot_shredded_after_tier: Some(1),
        wide_cols: strings(&[
            "input_preview",
            "output_preview",
            "status_message",
            "request_params",
            "attributes",
            "resource_attributes",
            "metadata",
            "events",
            "links",
            "tags",
            "media_refs",
            "truncated",
            "conventions",
            "reason",
        ]),
        dict_hint_cols: strings(&[
            "name",
            "kind",
            "status",
            "status_code",
            "target",
            "model",
            "request_model",
            "response_model",
            "provider",
            "operation",
            "finish_reason",
            "service_name",
            "span_kind",
            "environment",
            "release",
            "session_id",
            "user_id",
            "prompt_name",
            "prompt_version",
            "deployment",
            "framework",
            "sdk_name",
            "data_type",
            "source",
            "cost_source",
            "input_format",
            "output_format",
            "scope_name",
            "scope_version",
        ]),
        l0_dict_exclude_cols: strings(&["session_id", "user_id"]),
        high_cardinality_cols: strings(&["trace_id", "span_id", "parent_span_id", "score_id"]),
        unique_bloom_cols: strings(&["span_id", "score_id"]),
        auto_promote_wide_utf8: false,
    }
}

/// Builds Cetra's [`WriteOptions`] for a catalog [`FileTable`] and [`WriteProfile`].
pub(crate) fn write_options_for_table(table: FileTable, profile: WriteProfile) -> WriteOptions {
    let mut opts = WriteOptions::new(profile);
    opts.layout = cetra_layout_hints();
    opts.hot_bloom_col = Some("trace_id".to_owned());
    opts.bloom_cols = match (table, profile) {
        (FileTable::Spans, WriteProfile::L0Fast) => strings(&["trace_id", "session_id", "user_id"]),
        (FileTable::Spans, WriteProfile::L1Compact) => {
            strings(&["trace_id", "span_id", "session_id", "user_id"])
        }
        (FileTable::Traces, _) => strings(&["trace_id", "session_id", "user_id"]),
        (FileTable::Scores, _) => strings(&["trace_id", "score_id"]),
    };
    opts.payload_cols = match table {
        FileTable::Spans => {
            strings(&["input", "output", "system_instructions", "tool_definitions"])
        }
        FileTable::Traces | FileTable::Scores => Vec::new(),
    };
    opts.narrow_trigram_cols = match (table, profile) {
        (FileTable::Spans, WriteProfile::L1Compact) => {
            strings(&["name", "input", "output", "system_instructions"])
        }
        _ => Vec::new(),
    };
    opts
}
