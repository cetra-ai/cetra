//! Limits, denied function list, and tokenization re-exports for caller-written filter and SQL text.

pub use crate::syntax::lexer::tokenize;
pub use crate::syntax::span::end_of;

/// Parser recursion limit. A left-deep operator chain is bounded separately (D95).
pub const PARSER_RECURSION_LIMIT: usize = 50;

/// Scalar functions that are denied to prevent unbounded allocations or internal metadata leaks (D-A2-2).
pub const DENIED_FUNCTIONS: &[&str] = &[
    "range",
    "generate_series",
    "array_repeat",
    "list_repeat",
    "repeat",
    "lpad",
    "rpad",
    "array_resize",
    "list_resize",
    "replace",
    "regexp_replace",
    "array_replace",
    "list_replace",
    "array_replace_n",
    "list_replace_n",
    "array_replace_all",
    "list_replace_all",
    "levenshtein",
    "input_file_name",
    "file_row_index",
];

/// Byte and operator-token caps for one kind of caller text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextLimits {
    /// Maximum text length in UTF-8 bytes.
    pub max_bytes: usize,
    /// Maximum number of operator tokens allowed.
    pub max_operators: usize,
}

/// Limits enforced on caller-written Filter DSL strings (4 KiB, 128 operators).
pub const FILTER_LIMITS: TextLimits = TextLimits {
    max_bytes: 4 * 1024,
    max_operators: 128,
};

/// Limits enforced on caller-written SQL console queries (64 KiB, 512 operators).
pub const SQL_LIMITS: TextLimits = TextLimits {
    max_bytes: 64 * 1024,
    max_operators: 512,
};

/// Which caller text a limit or error message is talking about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextKind {
    /// A filter expression.
    Filter,
    /// A SQL console statement.
    Sql,
}

#[cfg(test)]
mod tests {
    use crate::error::Position;
    use crate::syntax::lexer::is_budget_operator;
    use crate::syntax::{parse_expr, parse_filter_expr};

    use super::*;

    #[test]
    fn limits_operators_and_positions() {
        // 4 KiB filter limit
        assert!(tokenize(&"a".repeat(4096), &FILTER_LIMITS, TextKind::Filter).is_ok());
        let over_filter =
            tokenize(&"a".repeat(4097), &FILTER_LIMITS, TextKind::Filter).expect_err("over 4 KiB");
        assert_eq!(over_filter.message, "the filter is longer than 4096 bytes");
        assert_eq!(over_filter.position, None);

        // 128 operator filter limit
        let ok_ops = format!("{}a", "a OR ".repeat(128));
        assert!(tokenize(&ok_ops, &FILTER_LIMITS, TextKind::Filter).is_ok());
        let over_ops = format!("{}a", "a OR ".repeat(129));
        let err_ops =
            tokenize(&over_ops, &FILTER_LIMITS, TextKind::Filter).expect_err("over 128 ops");
        assert_eq!(err_ops.message, "the filter has more than 128 operators");
        assert_eq!(
            err_ops.position,
            Some(Position {
                line: 1,
                column: 643
            })
        );

        // 64 KiB / 512 ops SQL limit
        assert!(tokenize(&"a".repeat(65536), &SQL_LIMITS, TextKind::Sql).is_ok());
        let over_sql =
            tokenize(&"a".repeat(65537), &SQL_LIMITS, TextKind::Sql).expect_err("over 64 KiB");
        assert_eq!(over_sql.message, "the query is longer than 65536 bytes");
        assert_eq!(over_sql.position, None);

        let ok_sql_ops = format!("{}a", "a OR ".repeat(512));
        assert!(tokenize(&ok_sql_ops, &SQL_LIMITS, TextKind::Sql).is_ok());
        let over_sql_ops = format!("{}a", "a OR ".repeat(513));
        let err_sql_ops =
            tokenize(&over_sql_ops, &SQL_LIMITS, TextKind::Sql).expect_err("over 512 ops");
        assert_eq!(err_sql_ops.message, "the query has more than 512 operators");
        assert!(err_sql_ops.position.is_some());

        // Quoted keyword "union" = 0 ops; tightened grammar-exact operator budget
        let cases = [
            ("SELECT 1 UNION SELECT 1", 1),
            ("SELECT 1 UNION ALL SELECT 1", 1),
            ("SELECT 1 INTERSECT SELECT 1", 1),
            ("SELECT 1 EXCEPT SELECT 1", 1),
            ("SELECT metadata['k'] FROM spans", 1),
            ("SELECT x::BIGINT FROM spans", 1),
            ("SELECT \"union\" FROM spans", 0),
        ];
        for (text, expected) in cases {
            let tokens = tokenize(text, &SQL_LIMITS, TextKind::Sql).expect("tokens");
            let counted = tokens
                .iter()
                .filter(|t| is_budget_operator(&t.kind))
                .count();
            assert_eq!(counted, expected, "{text}");
        }

        // Recursion limit 50
        assert_eq!(PARSER_RECURSION_LIMIT, 50);
        let deep = format!("{}true{}", "(".repeat(60), ")".repeat(60));
        let deep_err = parse_filter_expr(&deep).expect_err("deep");
        assert_eq!(deep_err.message, "the expression is nested too deeply");

        // Trailing text rejected
        let end_err = parse_expr("1 2", &SQL_LIMITS, TextKind::Sql).expect_err("trailing");
        assert_eq!(end_err.message, "unexpected text after the expression");
        assert_eq!(end_err.position, Some(Position { line: 1, column: 3 }));

        // UTF-8 1-based char column position
        let unterminated = tokenize(
            "status = 'é' AND name = 'oops",
            &FILTER_LIMITS,
            TextKind::Filter,
        )
        .expect_err("unterminated");
        assert_eq!(
            unterminated.position,
            Some(Position {
                line: 1,
                column: 25
            })
        );

        // 20 denied functions
        assert_eq!(DENIED_FUNCTIONS.len(), 20);
    }
}
