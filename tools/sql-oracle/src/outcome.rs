//! What one SQL text or one filter text gives today, as one deterministic string.

use cetra_query::bind::CompiledFilter;
use cetra_query::compile_filter;
use cetra_query::error::{InvalidQuery, Position, QueryError};
use cetra_query::sql::{SqlCatalog, prepare_sql_plan};

use crate::catalog::{FILTER_VIEWS, filter_schema, view_name};
use crate::dump::{dump_expr, dump_field, dump_plan, dump_schema};
use crate::fnv::fnv1a64;

/// What one SQL text gives today: `OK` and the optimised plan, or `ERR` and the error.
pub fn sql_outcome(
    catalog: &SqlCatalog,
    text: &str,
    params: &serde_json::Map<String, serde_json::Value>,
) -> String {
    match prepare_sql_plan(catalog, text, params) {
        Ok(plan) => {
            let mut out = String::from("OK\n");
            out.push_str("columns ");
            out.push_str(&dump_schema(plan.schema()));
            out.push('\n');
            out.push_str(&dump_plan(&plan));
            out
        }
        Err(error) => err_line(&error),
    }
}

/// What one filter text gives today on each of the four views, in `FILTER_VIEWS` order.
pub fn filter_outcome(text: &str) -> String {
    let mut out = String::new();
    for view in FILTER_VIEWS {
        out.push_str("view ");
        out.push_str(view_name(view));
        out.push('\n');
        let schema = filter_schema(view);
        match compile_filter(view, &schema, text) {
            Ok(CompiledFilter {
                view: _,
                expr,
                planning_schema,
                references_environment,
                scores,
            }) => {
                out.push_str("OK\n");
                out.push_str("expr ");
                out.push_str(&dump_expr(&expr));
                out.push('\n');
                // The base schema is hashed, so a filter outcome stays short; only the score
                // columns, which the filter adds, are written out.
                out.push_str("schema #");
                out.push_str(&format!(
                    "{:016x}",
                    fnv1a64(dump_schema(&schema).as_bytes())
                ));
                out.push('/');
                out.push_str(&schema.len().to_string());
                for field_def in planning_schema.fields().iter().skip(schema.len()) {
                    out.push(' ');
                    out.push_str(&dump_field(field_def));
                }
                out.push('\n');
                out.push_str(&format!(
                    "references_environment {references_environment}\n"
                ));
                out.push_str(&format!("scores {scores:?}\n"));
            }
            Err(error) => out.push_str(&invalid_line(&error)),
        }
    }
    out
}

/// Runs `f` on a thread with a 2 MiB stack (a tokio worker's size) and returns its result,
/// or `"PANIC\n"` when the thread panicked.
#[allow(clippy::expect_used)] // harness setup, not input-dependent
pub fn on_worker_stack(f: impl FnOnce() -> String + Send + 'static) -> String {
    let handle = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(f)
        .expect("spawn the worker thread");
    match handle.join() {
        Ok(outcome) => outcome,
        Err(_) => "PANIC\n".to_owned(),
    }
}

/// The stack of the thread that computes a case's outcome during a replay: today's pipeline
/// needs more than a tokio worker's 2 MiB in a debug build for some valid statements (a chain
/// of 24 `INTERSECT`s), and the record must hold their outcome, not a crash.
pub const REPLAY_STACK_BYTES: usize = 64 * 1024 * 1024;

/// Runs `f` on a thread with a [`REPLAY_STACK_BYTES`] stack and returns its result, or
/// `"PANIC\n"` when the thread panicked.
#[allow(clippy::expect_used)] // harness setup, not input-dependent
pub fn on_replay_stack(f: impl FnOnce() -> String + Send + 'static) -> String {
    let handle = std::thread::Builder::new()
        .stack_size(REPLAY_STACK_BYTES)
        .spawn(f)
        .expect("spawn the worker thread");
    match handle.join() {
        Ok(outcome) => outcome,
        Err(_) => "PANIC\n".to_owned(),
    }
}

/// `ERR invalid <line>:<column> "<message>"\n`, with `-` for a missing position.
pub fn invalid_line(error: &InvalidQuery) -> String {
    let InvalidQuery { message, position } = error;
    let position = match position {
        Some(Position { line, column }) => format!("{line}:{column}"),
        None => "-".to_owned(),
    };
    format!("ERR invalid {position} {message:?}\n")
}

/// The `ERR …` line of any query error.
pub fn err_line(error: &QueryError) -> String {
    match error {
        QueryError::Invalid(invalid) => invalid_line(invalid),
        QueryError::InvalidRequest(_) => error_line("InvalidRequest", error),
        QueryError::Failed(_) => error_line("Failed", error),
        QueryError::TooLarge => error_line("TooLarge", error),
        QueryError::Cancelled => error_line("Cancelled", error),
        QueryError::Busy => error_line("Busy", error),
        QueryError::Internal(_) => error_line("Internal", error),
        QueryError::CorruptData(_) => error_line("CorruptData", error),
        QueryError::StorageIo(_) => error_line("StorageIo", error),
        QueryError::Column(_) => error_line("Column", error),
    }
}

fn error_line(name: &str, error: &QueryError) -> String {
    format!("ERR {name} {:?}\n", error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sql(text: &str) -> String {
        sql_outcome(
            &crate::catalog::oracle_catalog(),
            text,
            &serde_json::Map::new(),
        )
    }

    #[test]
    fn an_error_carries_its_position() {
        let outcome = sql("SELECT nope FROM spans");
        assert!(outcome.starts_with("ERR invalid 1:8 "), "{outcome}");
        assert!(outcome.contains("unknown column"), "{outcome}");
    }

    #[test]
    fn a_non_select_is_refused() {
        assert_eq!(
            sql("DELETE FROM spans"),
            "ERR invalid 1:1 \"only SELECT queries are allowed\"\n"
        );
    }

    #[test]
    fn a_filter_has_four_views() {
        let outcome = filter_outcome("name = 'a'");
        let mut position = 0;
        for view in ["traces", "spans", "sessions", "scores"] {
            let header = format!("view {view}\n");
            let found = outcome[position..]
                .find(&header)
                .unwrap_or_else(|| panic!("no `{header}` after byte {position}"));
            position += found + header.len();
        }
    }

    #[test]
    fn the_outcome_is_deterministic() {
        let text = "SELECT model, count(*) FROM spans GROUP BY model ORDER BY 2 DESC LIMIT 3";
        assert_eq!(sql(text), sql(text));
    }

    #[test]
    fn a_panic_becomes_an_outcome() {
        assert_eq!(on_worker_stack(|| panic!("x")), "PANIC\n");
    }

    #[test]
    fn a_long_intersect_chain_has_an_outcome() {
        let mut text = "SELECT 1 AS a".to_owned();
        for _ in 0..32 {
            text.push_str(" INTERSECT SELECT 1");
        }
        let outcome = on_replay_stack(move || {
            sql_outcome(
                &crate::catalog::oracle_catalog(),
                &text,
                &serde_json::Map::new(),
            )
        });
        assert!(outcome.starts_with("OK"), "{outcome}");
    }

    #[test]
    fn a_filter_schema_line_is_short() {
        let outcome = filter_outcome("name = 'a'");
        let schema_lines: Vec<&str> = outcome
            .lines()
            .filter(|line| line.starts_with("schema "))
            .collect();
        assert!(!schema_lines.is_empty(), "{outcome}");
        for line in schema_lines {
            assert!(line.starts_with("schema #"), "{line}");
            assert!(line.len() < 40, "{line}");
        }

        let scored = filter_outcome("score('a') > 0.5");
        let mut in_traces = false;
        let schema_line = scored
            .lines()
            .find(|line| {
                if let Some(view) = line.strip_prefix("view ") {
                    in_traces = view == "traces";
                }
                in_traces && line.starts_with("schema ")
            })
            .expect("the traces view has a schema line");
        assert!(schema_line.contains("__score_0_num"), "{schema_line}");
    }
}
