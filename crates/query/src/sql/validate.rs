//! SQL console parser and sandbox validator.
//!
//! Enforces single-statement read-only Shape B SQL over the registered views,
//! matching `crates/storage/src/sql/validate.rs` limits, error strings, and positions.

use std::collections::HashSet;

use crate::error::InvalidQuery;
use crate::syntax::ast::{
    Expr, ExprKind, FunctionArg, Ident, Join, JoinConstraint, NamedWindowExpr, OrderByExpr, Query,
    Select, SelectItem, SetExpr, SetOp, Statement, TableAlias, TableFactor, WindowFrame,
    WindowFrameBound, WindowFrameUnits, WindowSpec, WindowType,
};
use crate::syntax::lexer::tokenize;
use crate::syntax::parse_sql_tokens;
use crate::syntax::span::Span;
use crate::text::{DENIED_FUNCTIONS, SQL_LIMITS, TextKind};

use super::params::{Placeholder, bind_placeholders};

/// Maximum tables one statement may read (D-A2-1). Each `INTERSECT` or `EXCEPT`
/// counts as one more; `UNION` / `UNION ALL` do not.
pub const MAX_TABLES: usize = 32;

/// Tokenizes, indexes `{name:Type}` placeholders, parses a single statement, and validates it
/// against the Shape B SQL sandbox and `registered` view names.
pub fn parse_and_validate_sql(
    text: &str,
    registered: &HashSet<String>,
) -> Result<(Statement, Vec<Placeholder>), InvalidQuery> {
    let mut tokens = tokenize(text, &SQL_LIMITS, TextKind::Sql)?;
    let placeholders = bind_placeholders(&mut tokens)?;
    let statement = parse_sql_tokens(tokens)?;
    validate_statement(&statement, registered)?;
    Ok((statement, placeholders))
}

/// Validates an already-parsed `Statement` against the Shape B SQL sandbox and `registered` views.
pub fn validate_statement(
    statement: &Statement,
    registered: &HashSet<String>,
) -> Result<(), InvalidQuery> {
    let query = match statement {
        Statement::Query(query) | Statement::Explain(query) => query,
    };
    let ctes = collect_ctes(query);
    let mut walk = Walk {
        registered,
        ctes,
        tables: 0,
    };
    walk.run(query)
}

#[derive(Default)]
struct CteNames {
    folded: HashSet<String>,
    exact: HashSet<String>,
}

impl CteNames {
    fn insert(&mut self, ident: &Ident) {
        if ident.quoted {
            self.exact.insert(ident.value.clone());
        } else {
            self.folded.insert(ident.value.to_ascii_lowercase());
        }
    }

    fn contains(&self, ident: &Ident) -> bool {
        if ident.quoted {
            self.exact.contains(&ident.value)
        } else {
            self.folded.contains(&ident.value.to_ascii_lowercase())
        }
    }
}

enum WorkItem<'a> {
    Query(&'a Query),
    SetExpr(&'a SetExpr),
    CountTable(Span),
    Select(&'a Select),
    TableFactor(&'a TableFactor),
    Join(&'a Join),
    Expr(&'a Expr),
    OrderByExpr(&'a OrderByExpr),
    WindowSpec(&'a WindowSpec),
}

fn collect_ctes(query: &Query) -> CteNames {
    let mut names = CteNames::default();
    let mut stack = vec![WorkItem::Query(query)];
    while let Some(item) = stack.pop() {
        match item {
            WorkItem::Query(q) => {
                for cte in &q.with {
                    names.insert(&cte.name);
                }
                push_query_children(q, &mut stack);
            }
            WorkItem::SetExpr(body) => push_set_expr_children(body, &mut stack),
            WorkItem::CountTable(_) => {}
            WorkItem::Select(s) => push_select_children(s, &mut stack),
            WorkItem::TableFactor(tf) => push_table_factor_children(tf, &mut stack),
            WorkItem::Join(j) => push_join_children(j, &mut stack),
            WorkItem::Expr(e) => push_expr_children(e, &mut stack),
            WorkItem::OrderByExpr(obe) => stack.push(WorkItem::Expr(&obe.expr)),
            WorkItem::WindowSpec(ws) => push_window_spec_children(ws, &mut stack),
        }
    }
    names
}

struct Walk<'a> {
    registered: &'a HashSet<String>,
    ctes: CteNames,
    tables: usize,
}

impl<'a> Walk<'a> {
    fn count_table(&mut self, span: Span) -> Result<(), InvalidQuery> {
        self.tables += 1;
        if self.tables > MAX_TABLES {
            return Err(InvalidQuery::new(
                format!(
                    "the query reads more than {MAX_TABLES} tables (each INTERSECT or EXCEPT counts as one)"
                ),
                span.position(),
            ));
        }
        Ok(())
    }

    fn run(&mut self, root: &'a Query) -> Result<(), InvalidQuery> {
        let mut stack = vec![WorkItem::Query(root)];
        while let Some(item) = stack.pop() {
            match item {
                WorkItem::Query(query) => self.visit_query(query, &mut stack)?,
                WorkItem::SetExpr(body) => self.visit_set_expr(body, &mut stack),
                WorkItem::CountTable(span) => self.count_table(span)?,
                WorkItem::Select(select) => self.visit_select(select, &mut stack)?,
                WorkItem::TableFactor(factor) => self.visit_table_factor(factor, &mut stack)?,
                WorkItem::Join(join) => self.visit_join(join, &mut stack)?,
                WorkItem::Expr(expr) => self.visit_expr(expr, &mut stack)?,
                WorkItem::OrderByExpr(obe) => stack.push(WorkItem::Expr(&obe.expr)),
                WorkItem::WindowSpec(ws) => {
                    if let Some(wn) = &ws.base_window {
                        validate_ident(wn)?;
                    }
                    if let Some(frame) = &ws.frame {
                        validate_window_frame(frame)?;
                    }
                    push_window_spec_children(ws, &mut stack);
                }
            }
        }
        Ok(())
    }

    fn visit_query(
        &mut self,
        query: &'a Query,
        stack: &mut Vec<WorkItem<'a>>,
    ) -> Result<(), InvalidQuery> {
        for cte in &query.with {
            validate_ident(&cte.name)?;
            for col in &cte.columns {
                validate_ident(col)?;
            }
        }
        push_query_children(query, stack);
        Ok(())
    }

    fn visit_set_expr(&self, body: &'a SetExpr, stack: &mut Vec<WorkItem<'a>>) {
        match body {
            SetExpr::Select(select) => stack.push(WorkItem::Select(select)),
            SetExpr::Values(rows, _) => {
                for row in rows.iter().rev() {
                    for expr in row.iter().rev() {
                        stack.push(WorkItem::Expr(expr));
                    }
                }
            }
            SetExpr::Query(query) => stack.push(WorkItem::Query(query)),
            SetExpr::SetOp(chain) => {
                for branch in chain.ops.iter().rev() {
                    stack.push(WorkItem::SetExpr(&branch.right));
                    if matches!(branch.op, SetOp::Intersect | SetOp::Except) {
                        stack.push(WorkItem::CountTable(branch.right.span()));
                    }
                }
                stack.push(WorkItem::SetExpr(&chain.first));
            }
        }
    }

    fn visit_select(
        &mut self,
        select: &'a Select,
        stack: &mut Vec<WorkItem<'a>>,
    ) -> Result<(), InvalidQuery> {
        for item in &select.projection {
            match item {
                SelectItem::Wildcard(_) => {}
                SelectItem::QualifiedWildcard(ident, _) => validate_ident(ident)?,
                SelectItem::Expr { alias, .. } => {
                    if let Some(a) = alias {
                        validate_ident(a)?;
                    }
                }
            }
        }
        for def in &select.named_windows {
            validate_ident(&def.name)?;
            if let NamedWindowExpr::Named(ref_ident) = &def.expr {
                validate_ident(ref_ident)?;
            }
        }
        push_select_children(select, stack);
        Ok(())
    }

    fn visit_join(
        &mut self,
        join: &'a Join,
        stack: &mut Vec<WorkItem<'a>>,
    ) -> Result<(), InvalidQuery> {
        if let JoinConstraint::Using(cols) = &join.constraint {
            for col in cols {
                validate_ident(col)?;
            }
        }
        push_join_children(join, stack);
        Ok(())
    }

    fn visit_table_factor(
        &mut self,
        factor: &'a TableFactor,
        stack: &mut Vec<WorkItem<'a>>,
    ) -> Result<(), InvalidQuery> {
        if !matches!(factor, TableFactor::NestedJoin { .. }) {
            self.count_table(factor.span())?;
        }
        match factor {
            TableFactor::Table { name, alias, .. } => {
                validate_table_alias(alias.as_ref())?;
                self.relation(name)
            }
            TableFactor::Derived { alias, .. }
            | TableFactor::NestedJoin { alias, .. }
            | TableFactor::Unnest { alias, .. } => {
                validate_table_alias(alias.as_ref())?;
                push_table_factor_children(factor, stack);
                Ok(())
            }
        }
    }

    fn visit_expr(
        &mut self,
        expr: &'a Expr,
        stack: &mut Vec<WorkItem<'a>>,
    ) -> Result<(), InvalidQuery> {
        match &expr.kind {
            ExprKind::Ident(ident) => validate_ident(ident)?,
            ExprKind::QualifiedIdent(parts) => {
                for ident in parts {
                    validate_ident(ident)?;
                }
            }
            ExprKind::Function(function) => {
                for part in &function.name {
                    validate_ident(part)?;
                }
                let [ident] = function.name.as_slice() else {
                    return Err(InvalidQuery::new(
                        "qualified function names are not supported",
                        expr.span.position(),
                    ));
                };
                let name = ident.value.to_ascii_lowercase();
                if DENIED_FUNCTIONS.contains(&name.as_str()) {
                    return Err(InvalidQuery::new(
                        format!("function `{name}` is not available in the SQL console"),
                        expr.span.position(),
                    ));
                }
                if matches!(name.as_str(), "score" | "score_label" | "has_score") {
                    return Err(InvalidQuery::new(
                        "score functions are only available in filters; join the scores view instead",
                        expr.span.position(),
                    ));
                }
                if let Some(WindowType::Named(ident)) = &function.over {
                    validate_ident(ident)?;
                }
            }
            _ => {}
        }
        push_expr_children(expr, stack);
        Ok(())
    }

    fn relation(&self, name: &Ident) -> Result<(), InvalidQuery> {
        validate_ident(name)?;
        let known = if name.quoted {
            self.registered.contains(&name.value) || self.ctes.contains(name)
        } else {
            let folded = name.value.to_ascii_lowercase();
            self.registered.contains(&folded) || self.ctes.contains(name)
        };
        if known {
            Ok(())
        } else {
            Err(InvalidQuery::new(
                format!("unknown table `{}`", name.value),
                name.span.position(),
            ))
        }
    }
}

fn push_query_children<'a>(query: &'a Query, stack: &mut Vec<WorkItem<'a>>) {
    if let Some(offset) = &query.offset {
        stack.push(WorkItem::Expr(offset));
    }
    if let Some(limit) = &query.limit {
        stack.push(WorkItem::Expr(limit));
    }
    for obe in query.order_by.iter().rev() {
        stack.push(WorkItem::OrderByExpr(obe));
    }
    stack.push(WorkItem::SetExpr(&query.body));
    for cte in query.with.iter().rev() {
        stack.push(WorkItem::Query(&cte.query));
    }
}

fn push_set_expr_children<'a>(body: &'a SetExpr, stack: &mut Vec<WorkItem<'a>>) {
    match body {
        SetExpr::Select(select) => stack.push(WorkItem::Select(select)),
        SetExpr::Values(rows, _) => {
            for row in rows.iter().rev() {
                for expr in row.iter().rev() {
                    stack.push(WorkItem::Expr(expr));
                }
            }
        }
        SetExpr::Query(query) => stack.push(WorkItem::Query(query)),
        SetExpr::SetOp(chain) => {
            for branch in chain.ops.iter().rev() {
                stack.push(WorkItem::SetExpr(&branch.right));
            }
            stack.push(WorkItem::SetExpr(&chain.first));
        }
    }
}

fn push_select_children<'a>(select: &'a Select, stack: &mut Vec<WorkItem<'a>>) {
    for def in select.named_windows.iter().rev() {
        if let NamedWindowExpr::Spec(spec) = &def.expr {
            stack.push(WorkItem::WindowSpec(spec));
        }
    }
    if let Some(having) = &select.having {
        stack.push(WorkItem::Expr(having));
    }
    for expr in select.group_by.iter().rev() {
        stack.push(WorkItem::Expr(expr));
    }
    if let Some(sel) = &select.selection {
        stack.push(WorkItem::Expr(sel));
    }
    for twj in select.from.iter().rev() {
        for j in twj.joins.iter().rev() {
            stack.push(WorkItem::Join(j));
        }
        stack.push(WorkItem::TableFactor(&twj.relation));
    }
    for item in select.projection.iter().rev() {
        if let SelectItem::Expr { expr, .. } = item {
            stack.push(WorkItem::Expr(expr));
        }
    }
}

fn push_table_factor_children<'a>(factor: &'a TableFactor, stack: &mut Vec<WorkItem<'a>>) {
    match factor {
        TableFactor::Table { .. } => {}
        TableFactor::Derived { subquery, .. } => {
            stack.push(WorkItem::Query(subquery));
        }
        TableFactor::NestedJoin { inner, .. } => {
            for j in inner.joins.iter().rev() {
                stack.push(WorkItem::Join(j));
            }
            stack.push(WorkItem::TableFactor(&inner.relation));
        }
        TableFactor::Unnest { exprs, .. } => {
            for e in exprs.iter().rev() {
                stack.push(WorkItem::Expr(e));
            }
        }
    }
}

fn push_join_children<'a>(join: &'a Join, stack: &mut Vec<WorkItem<'a>>) {
    if let JoinConstraint::On(expr) = &join.constraint {
        stack.push(WorkItem::Expr(expr));
    }
    stack.push(WorkItem::TableFactor(&join.relation));
}

fn push_window_spec_children<'a>(spec: &'a WindowSpec, stack: &mut Vec<WorkItem<'a>>) {
    if let Some(frame) = &spec.frame {
        if let Some(WindowFrameBound::Preceding(Some(e)) | WindowFrameBound::Following(Some(e))) =
            &frame.end_bound
        {
            stack.push(WorkItem::Expr(e));
        }
        if let WindowFrameBound::Preceding(Some(e)) | WindowFrameBound::Following(Some(e)) =
            &frame.start_bound
        {
            stack.push(WorkItem::Expr(e));
        }
    }
    for obe in spec.order_by.iter().rev() {
        stack.push(WorkItem::OrderByExpr(obe));
    }
    for e in spec.partition_by.iter().rev() {
        stack.push(WorkItem::Expr(e));
    }
}

fn push_expr_children<'a>(expr: &'a Expr, stack: &mut Vec<WorkItem<'a>>) {
    match &expr.kind {
        ExprKind::Ident(_)
        | ExprKind::QualifiedIdent(_)
        | ExprKind::Literal(_)
        | ExprKind::Param(_)
        | ExprKind::Interval(_)
        | ExprKind::TypedString(_) => {}
        ExprKind::Paren(inner)
        | ExprKind::Unary { expr: inner, .. }
        | ExprKind::IsTest { expr: inner, .. }
        | ExprKind::Extract { expr: inner, .. } => {
            stack.push(WorkItem::Expr(inner));
        }
        ExprKind::Binary { left, right, .. } | ExprKind::IsDistinctFrom { left, right, .. } => {
            stack.push(WorkItem::Expr(right));
            stack.push(WorkItem::Expr(left));
        }
        ExprKind::Subscript { expr: base, index } => {
            stack.push(WorkItem::Expr(index));
            stack.push(WorkItem::Expr(base));
        }
        ExprKind::Position { needle, haystack } => {
            stack.push(WorkItem::Expr(haystack));
            stack.push(WorkItem::Expr(needle));
        }
        ExprKind::Between(b) => {
            stack.push(WorkItem::Expr(&b.high));
            stack.push(WorkItem::Expr(&b.low));
            stack.push(WorkItem::Expr(&b.expr));
        }
        ExprKind::InList(b) => {
            for item in b.list.iter().rev() {
                stack.push(WorkItem::Expr(item));
            }
            stack.push(WorkItem::Expr(&b.expr));
        }
        ExprKind::InSubquery(b) => {
            stack.push(WorkItem::Query(&b.subquery));
            stack.push(WorkItem::Expr(&b.expr));
        }
        ExprKind::Like(b) => {
            if let Some(esc) = &b.escape {
                stack.push(WorkItem::Expr(esc));
            }
            stack.push(WorkItem::Expr(&b.pattern));
            stack.push(WorkItem::Expr(&b.expr));
        }
        ExprKind::Cast(c) => {
            stack.push(WorkItem::Expr(&c.expr));
        }
        ExprKind::Case(c) => {
            if let Some(el) = &c.else_result {
                stack.push(WorkItem::Expr(el));
            }
            for w in c.whens.iter().rev() {
                stack.push(WorkItem::Expr(&w.result));
                stack.push(WorkItem::Expr(&w.condition));
            }
            if let Some(op) = &c.operand {
                stack.push(WorkItem::Expr(op));
            }
        }
        ExprKind::Array { elements, .. } => {
            for el in elements.iter().rev() {
                stack.push(WorkItem::Expr(el));
            }
        }
        ExprKind::Substring(s) => {
            if let Some(len) = &s.for_len {
                stack.push(WorkItem::Expr(len));
            }
            stack.push(WorkItem::Expr(&s.from));
            stack.push(WorkItem::Expr(&s.expr));
        }
        ExprKind::Trim(t) => {
            if let Some(ch) = &t.chars {
                stack.push(WorkItem::Expr(ch));
            }
            stack.push(WorkItem::Expr(&t.expr));
        }
        ExprKind::Function(f) => {
            if let Some(WindowType::Spec(spec)) = &f.over {
                stack.push(WorkItem::WindowSpec(spec));
            }
            if let Some(filter) = &f.filter {
                stack.push(WorkItem::Expr(filter));
            }
            for obe in f.within_group.iter().rev() {
                stack.push(WorkItem::OrderByExpr(obe));
            }
            for arg in f.args.iter().rev() {
                if let FunctionArg::Expr(e) = arg {
                    stack.push(WorkItem::Expr(e));
                }
            }
        }
        ExprKind::Exists { subquery, .. } | ExprKind::Subquery(subquery) => {
            stack.push(WorkItem::Query(subquery));
        }
    }
}

fn validate_ident(ident: &Ident) -> Result<(), InvalidQuery> {
    if ident.value.is_empty() {
        return Err(InvalidQuery::new(
            "empty identifier is not allowed",
            ident.span.position(),
        ));
    }
    if ident.value.contains('\0') {
        return Err(InvalidQuery::new(
            "identifier must not contain NUL byte",
            ident.span.position(),
        ));
    }
    Ok(())
}

fn validate_table_alias(alias: Option<&TableAlias>) -> Result<(), InvalidQuery> {
    if let Some(ta) = alias {
        validate_ident(&ta.name)?;
        for col in &ta.columns {
            validate_ident(col)?;
        }
    }
    Ok(())
}

fn validate_window_frame(frame: &WindowFrame) -> Result<(), InvalidQuery> {
    match frame.units {
        WindowFrameUnits::Rows => Ok(()),
        WindowFrameUnits::Range => {
            let is_default_range = matches!(
                (&frame.start_bound, &frame.end_bound),
                (
                    WindowFrameBound::Preceding(None),
                    None | Some(WindowFrameBound::CurrentRow | WindowFrameBound::Following(None))
                )
            );
            if !is_default_range {
                Err(InvalidQuery::new(
                    "non-row RANGE window frames are not supported; use ROWS BETWEEN instead",
                    frame.span.position(),
                ))
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::error::Position;
    use crate::syntax::parse_sql;

    use super::*;

    fn registered() -> HashSet<String> {
        ["spans", "traces", "scores", "sessions"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn pos(line: u32, column: u32) -> Option<Position> {
        Some(Position { line, column })
    }

    #[test]
    fn valid_queries_and_limits_match_parity() {
        let reg = registered();
        let ok = [
            "SELECT * FROM spans",
            "WITH s AS (SELECT span_id FROM spans) SELECT * FROM s UNION ALL SELECT * FROM s",
            "VALUES (1), (2)",
            "SELECT * FROM (SELECT span_id FROM spans)",
            "SELECT row_number() OVER (PARTITION BY trace_id ORDER BY start_time) FROM spans",
            "SELECT sum(duration_ns) OVER (ORDER BY start_time ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM spans",
            "SELECT sum(duration_ns) OVER (ORDER BY start_time RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM spans",
            "SELECT unnest(tags) FROM traces",
            "EXPLAIN SELECT name FROM spans",
        ];
        for sql in ok {
            parse_and_validate_sql(sql, &reg).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }

        // 512 operators allowed, 513 rejected
        let mut ops = String::from("SELECT name FROM spans WHERE true");
        for _ in 0..512 {
            ops.push_str(" OR true");
        }
        parse_and_validate_sql(&ops, &reg).unwrap();
        let col = ops.len() as u32 + 2;
        ops.push_str(" OR true");
        let err = parse_and_validate_sql(&ops, &reg).unwrap_err();
        assert_eq!(err.message, "the query has more than 512 operators");
        assert_eq!(err.position, pos(1, col));
    }

    #[test]
    fn sandbox_rejections_match_exact_messages_and_positions() {
        let reg = registered();
        let cases = [
            (
                "INSERT INTO spans VALUES (1)",
                "only SELECT queries are allowed",
                pos(1, 1),
            ),
            (
                "CREATE TABLE t (a INT)",
                "only SELECT queries are allowed",
                pos(1, 1),
            ),
            (
                "DROP TABLE spans",
                "only SELECT queries are allowed",
                pos(1, 1),
            ),
            (
                "EXPLAIN ANALYZE SELECT 1",
                "only plain EXPLAIN of a query is allowed",
                pos(1, 1),
            ),
            (
                "EXPLAIN VERBOSE SELECT 1",
                "only plain EXPLAIN of a query is allowed",
                pos(1, 1),
            ),
            (
                "SELECT 1; SELECT 2",
                "only one statement is allowed",
                pos(1, 11),
            ),
            (
                "SELECT 1 AS a |> WHERE true",
                "pipe syntax (`|>`) is not allowed",
                pos(1, 15),
            ),
            (
                "SELECT * FROM raw_spans",
                "unknown table `raw_spans`",
                pos(1, 15),
            ),
            (
                "SELECT * FROM datafusion.public.spans",
                "use the view name alone, without catalog or schema",
                pos(1, 15),
            ),
            (
                "SELECT * FROM generate_series(1, 3)",
                "table functions are not allowed",
                pos(1, 15),
            ),
            (
                "WITH RECURSIVE r AS (SELECT 1) SELECT * FROM r",
                "recursive queries are not allowed",
                pos(1, 1),
            ),
            (
                "SELECT score('x') FROM traces",
                "score functions are only available in filters; join the scores view instead",
                pos(1, 8),
            ),
            ("SELECT 1 INTO t", "SELECT INTO is not allowed", pos(1, 10)),
            (
                "SELECT repeat('x', 3) AS a",
                "function `repeat` is not available in the SQL console",
                pos(1, 8),
            ),
            (
                "SELECT 1 AS a WHERE levenshtein('a', 'b') > 0",
                "function `levenshtein` is not available in the SQL console",
                pos(1, 21),
            ),
        ];

        for (sql, message, position) in cases {
            let err = parse_and_validate_sql(sql, &reg).expect_err(sql);
            assert_eq!(
                (err.message.as_str(), err.position),
                (message, position),
                "{sql}"
            );
        }

        // All 20 DENIED_FUNCTIONS are rejected.
        for name in DENIED_FUNCTIONS {
            let sql = format!("SELECT {name}(1)");
            let err = parse_and_validate_sql(&sql, &reg).expect_err(name);
            assert_eq!(
                err.message,
                format!("function `{name}` is not available in the SQL console")
            );
        }

        // Shape B out-of-scope constructs rejected cleanly.
        let shape_b_rejects = [
            "SELECT * FROM spans, LATERAL (SELECT 1) t",
            "SELECT name, count(*) FROM spans GROUP BY ROLLUP(name)",
            "SELECT name, count(*) FROM spans GROUP BY CUBE(name)",
            "SELECT name, count(*) FROM spans GROUP BY GROUPING SETS ((name), ())",
            "SELECT sum(duration_ns) OVER (ORDER BY start_time GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM spans",
            "SELECT sum(duration_ns) OVER (ORDER BY start_time RANGE BETWEEN 10 PRECEDING AND CURRENT ROW) FROM spans",
            "SELECT sum(duration_ns) OVER w FROM spans WINDOW w AS (ORDER BY start_time GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW)",
            "SELECT sum(duration_ns) OVER w FROM spans WINDOW w AS (ORDER BY start_time RANGE BETWEEN 10 PRECEDING AND CURRENT ROW)",
            "SELECT 1 INTERSECT ALL SELECT 1",
            "SELECT 1 EXCEPT ALL SELECT 1",
        ];
        for sql in shape_b_rejects {
            parse_and_validate_sql(sql, &reg).expect_err(sql);
        }
    }

    #[test]
    fn table_cap_counts_intersect_except_and_not_union() {
        let reg = registered();
        let tables_msg =
            "the query reads more than 32 tables (each INTERSECT or EXCEPT counts as one)";

        // 32 tables ok, 33 rejected
        let mut sql = String::from("SELECT 1 AS a FROM scores s0");
        for i in 1..32 {
            sql.push_str(&format!(" CROSS JOIN scores s{i}"));
        }
        parse_and_validate_sql(&sql, &reg).unwrap();
        let col = sql.len() as u32 + 13;
        sql.push_str(" CROSS JOIN scores s32");
        let err = parse_and_validate_sql(&sql, &reg).unwrap_err();
        assert_eq!(err.message, tables_msg);
        assert_eq!(err.position, pos(1, col));

        // 32 INTERSECT / EXCEPT ok, 33 rejected
        for op in ["INTERSECT", "EXCEPT"] {
            let mut s = String::from("SELECT 1 AS a");
            for _ in 0..32 {
                s.push_str(&format!(" {op} SELECT 1"));
            }
            parse_and_validate_sql(&s, &reg).unwrap();
            let c = (s.len() + op.len()) as u32 + 3;
            s.push_str(&format!(" {op} SELECT 1"));
            let e = parse_and_validate_sql(&s, &reg).unwrap_err();
            assert_eq!(e.message, tables_msg, "{op}");
            assert_eq!(e.position, pos(1, c), "{op}");
        }

        // 100 UNIONs allowed (do not count toward MAX_TABLES)
        let mut union_sql = String::from("SELECT 1 AS a");
        for _ in 0..100 {
            union_sql.push_str(" UNION SELECT 1");
        }
        parse_and_validate_sql(&union_sql, &reg).unwrap();
    }

    #[test]
    fn exhaustive_nested_containers_table_modifiers_and_qualified_fns_rejected() {
        let reg = registered();
        let nested_rejects = [
            // Unknown table inside CTE, subquery, CASE, FILTER, OVER
            "WITH bad AS (SELECT * FROM secret_tbl) SELECT * FROM spans",
            "SELECT (SELECT count(*) FROM secret_tbl) FROM spans",
            "SELECT * FROM spans WHERE trace_id IN (SELECT trace_id FROM secret_tbl)",
            "SELECT * FROM spans WHERE EXISTS (SELECT 1 FROM secret_tbl)",
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM secret_tbl) THEN 1 ELSE 0 END FROM spans",
            "SELECT count(*) FILTER (WHERE EXISTS (SELECT 1 FROM secret_tbl)) FROM spans",
            "SELECT sum(duration_ns) OVER (PARTITION BY (SELECT 1 FROM secret_tbl)) FROM spans",
            // Denied functions inside CTE, CASE, FILTER, OVER, JOIN ON
            "WITH c AS (SELECT repeat('a', 2) AS x FROM spans) SELECT x FROM c",
            "SELECT CASE WHEN true THEN levenshtein('a', 'b') ELSE 0 END FROM spans",
            "SELECT count(*) FILTER (WHERE repeat('x', 2) = 'y') FROM spans",
            "SELECT sum(duration_ns) OVER (ORDER BY length(repeat('a', 2))) FROM spans",
            "SELECT * FROM spans a JOIN spans b ON repeat(a.name, 2) = b.name",
            // score* functions inside nested positions
            "WITH c AS (SELECT score('x') AS s FROM traces) SELECT s FROM c",
            "SELECT CASE WHEN score('x') > 0.5 THEN 1 ELSE 0 END FROM traces",
            "SELECT count(*) FILTER (WHERE has_score('x')) FROM traces",
            "SELECT count(*) OVER (ORDER BY score_label('x')) FROM traces",
            // RANGE / GROUPS window frames in OVER and named WINDOW
            "SELECT sum(duration_ns) OVER (ORDER BY start_time RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM spans",
            "SELECT sum(duration_ns) OVER (ORDER BY start_time GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM spans",
            // Window frame bound expressions (subquery / denied function)
            "SELECT sum(duration_ns) OVER (ORDER BY start_time ROWS BETWEEN (SELECT count(*) FROM secret_tbl) PRECEDING AND CURRENT ROW) FROM spans",
            "SELECT sum(duration_ns) OVER (ORDER BY start_time ROWS BETWEEN repeat('a', 2) PRECEDING AND CURRENT ROW) FROM spans",
            // Non-SELECT SetExpr (TABLE / DML in CTE)
            "TABLE secret_tbl",
            "WITH c AS (DELETE FROM secret_tbl RETURNING *) SELECT 1",
            // MAX_TABLES exceeded across CTE + subqueries + joins
            &format!(
                "WITH c AS (SELECT 1 FROM {}) SELECT * FROM c CROSS JOIN spans",
                vec!["spans"; 32].join(" CROSS JOIN ")
            ),
            // Qualified function names
            "SELECT public.lower(name) FROM spans",
            "SELECT pg_catalog.count(*) FROM spans",
            "SELECT sum(pg_catalog.abs(duration_ns)) OVER () FROM spans",
            // TableFactor::Table and Derived modifiers
            "SELECT * FROM spans TABLESAMPLE BERNOULLI (10)",
            "SELECT * FROM (SELECT * FROM spans) t TABLESAMPLE SYSTEM (10)",
            "SELECT * FROM spans WITH (NOLOCK)",
            "SELECT * FROM spans PARTITION (p0)",
            "SELECT * FROM spans USE INDEX (idx_name)",
            "SELECT * FROM spans FOR SYSTEM_TIME AS OF '2026-01-01'",
        ];
        for sql in nested_rejects {
            parse_and_validate_sql(sql, &reg).expect_err(sql);
        }

        let err = parse_and_validate_sql("SELECT public.lower(name) FROM spans", &reg).unwrap_err();
        assert_eq!(err.message, "qualified function names are not supported");
    }

    #[test]
    fn validates_512_op_binary_and_512_way_union_all_on_2mib_stack() {
        let reg = registered();
        let handle = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let expr_512 = format!("SELECT {} FROM spans", vec!["1"; 513].join(" + "));
                parse_and_validate_sql(&expr_512, &reg).unwrap();

                let union_512 = vec!["SELECT 1 AS x"; 512].join(" UNION ALL ");
                parse_and_validate_sql(&union_512, &reg).unwrap();
            })
            .unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn rejects_empty_and_nul_identifiers_in_parser_and_ast_validator() {
        let reg = registered();
        let empty_cases = [
            r#"SELECT 1 AS """#,
            r#"WITH "" AS (SELECT 1 AS x) SELECT * FROM spans"#,
            r#"WITH c("") AS (SELECT 1 AS x) SELECT * FROM c"#,
            r#"SELECT * FROM spans AS """#,
            r#"SELECT * FROM (SELECT 1 AS x) AS t("")"#,
            r#"SELECT * FROM spans a JOIN traces b USING ("")"#,
            r#"SELECT row_number() OVER "" FROM spans WINDOW "" AS (ORDER BY start_time)"#,
            r#"SELECT "" FROM spans"#,
            r#"SELECT spans."" FROM spans"#,
            r#"SELECT ""(name) FROM spans"#,
        ];
        for sql in empty_cases {
            let err = parse_and_validate_sql(sql, &reg).expect_err(sql);
            assert!(
                err.message.contains("empty identifier"),
                "expected empty identifier error for `{sql}`, got: {}",
                err.message
            );
        }

        let nul_cases = [
            "SELECT 1 AS \"a\0b\"",
            "WITH \"a\0b\" AS (SELECT 1 AS x) SELECT * FROM spans",
            "WITH c(\"a\0b\") AS (SELECT 1 AS x) SELECT * FROM c",
            "SELECT * FROM spans AS \"a\0b\"",
            "SELECT * FROM (SELECT 1 AS x) AS t(\"a\0b\")",
            "SELECT * FROM spans a JOIN traces b USING (\"a\0b\")",
            "SELECT row_number() OVER \"a\0b\" FROM spans WINDOW \"a\0b\" AS (ORDER BY start_time)",
            "SELECT \"a\0b\" FROM spans",
            "SELECT spans.\"a\0b\" FROM spans",
            "SELECT \"a\0b\"(name) FROM spans",
        ];
        for sql in nul_cases {
            let err = parse_and_validate_sql(sql, &reg).expect_err(sql);
            assert!(
                err.message.contains("NUL byte"),
                "expected NUL byte error for `{sql}`, got: {}",
                err.message
            );
        }

        // Direct `validate_statement` path (bypassing lexer pre-check) also rejects empty & NUL idents.
        let mut stmt = parse_sql("SELECT 1 AS a FROM spans").unwrap();
        if let Statement::Query(ref mut q) = stmt
            && let SetExpr::Select(ref mut sel) = q.body
            && let Some(SelectItem::Expr { alias, .. }) = sel.projection.first_mut()
        {
            *alias = Some(Ident::synthetic_quoted(""));
        }
        let err = validate_statement(&stmt, &reg).unwrap_err();
        assert_eq!(err.message, "empty identifier is not allowed");

        if let Statement::Query(ref mut q) = stmt
            && let SetExpr::Select(ref mut sel) = q.body
            && let Some(SelectItem::Expr { alias, .. }) = sel.projection.first_mut()
        {
            *alias = Some(Ident::synthetic_quoted("\0__cetra_agg_0"));
        }
        let err = validate_statement(&stmt, &reg).unwrap_err();
        assert_eq!(err.message, "identifier must not contain NUL byte");
    }

    #[test]
    fn enforces_sandbox_on_edge_constructs_and_direct_range_frames() {
        let reg = registered();
        let reject_cases = [
            // Denied function inside LIKE ESCAPE expression
            (
                "SELECT name FROM spans WHERE name LIKE '%a%' ESCAPE repeat('x', 1)",
                "not available",
            ),
            // Table inheritance marker (ONLY)
            ("SELECT name FROM ONLY spans", "table inheritance"),
            // ClickHouse GLOBAL IN
            (
                "SELECT name FROM spans WHERE name GLOBAL IN ('a')",
                "GLOBAL IN",
            ),
            // ORDER BY ... USING <op>
            (
                "SELECT name FROM spans ORDER BY name USING <",
                "ORDER BY ... USING",
            ),
            // Table IN / inline aggregate WHERE / IS JSON rejected
            ("SELECT name FROM spans WHERE name IN traces", ""),
            (
                "SELECT count(name WHERE repeat('x', 1) = 'x') FROM spans",
                "",
            ),
            ("SELECT repeat('x', 1) IS JSON FROM spans", ""),
        ];
        for (sql, expected) in reject_cases {
            let err = parse_and_validate_sql(sql, &reg).expect_err(sql);
            if !expected.is_empty() {
                assert!(
                    err.message.contains(expected),
                    "expected `{expected}` for `{sql}`, got: {}",
                    err.message
                );
            }
        }

        // Direct `validate_statement` also rejects non-default RANGE window frames if constructed manually.
        let mut stmt =
            parse_sql("SELECT sum(duration_ns) OVER (ORDER BY start_time) FROM spans").unwrap();
        if let Statement::Query(ref mut q) = stmt
            && let SetExpr::Select(ref mut sel) = q.body
            && let Some(SelectItem::Expr { expr, .. }) = sel.projection.first_mut()
            && let ExprKind::Function(ref mut f) = expr.kind
            && let Some(WindowType::Spec(ref mut spec)) = f.over
        {
            spec.frame = Some(WindowFrame {
                units: WindowFrameUnits::Range,
                start_bound: WindowFrameBound::CurrentRow,
                end_bound: None,
                span: Span::SYNTHETIC,
            });
        }
        let err = validate_statement(&stmt, &reg).unwrap_err();
        assert_eq!(
            err.message,
            "non-row RANGE window frames are not supported; use ROWS BETWEEN instead"
        );
    }

    /// A long dotted name that never completes (issue #189) is rejected in linear time.
    #[test]
    fn a_dotted_chain_that_never_completes_is_rejected_quickly() {
        let sql = format!("SELECT {}", "a.".repeat(4000));
        let started = std::time::Instant::now();
        parse_and_validate_sql(&sql, &registered()).unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
}
