//! Recursive-descent Shape B SQL statement and query parser.

use crate::error::InvalidQuery;
use crate::text::{SQL_LIMITS, TextKind};

use super::ast::{
    Cte, Join, JoinConstraint, JoinOp, NamedWindowDef, NamedWindowExpr, Query, Select, SelectItem,
    SetExpr, SetOp, SetOpBranch, SetOpChain, Statement, TableAlias, TableFactor, TableWithJoins,
};
use super::expr::Parser;
use super::lexer::{Keyword, Token, TokenKind, tokenize};
use super::span::Span;

/// Parses a single Shape B SQL statement from pre-tokenized (and placeholder-indexed) tokens.
pub fn parse_sql_tokens(tokens: Vec<Token<'_>>) -> Result<Statement, InvalidQuery> {
    let mut parser = Parser::new(
        tokens,
        TextKind::Sql,
        Some(parse_query),
        Some(parse_query_tail),
    );
    parser.parse_statement()
}

/// Convenience wrapper: tokenizes `text` with `SQL_LIMITS` and parses a single Shape B SQL statement.
pub fn parse_sql(text: &str) -> Result<Statement, InvalidQuery> {
    let tokens = tokenize(text, &SQL_LIMITS, TextKind::Sql)?;
    parse_sql_tokens(tokens)
}

fn parse_query<'a>(parser: &mut Parser<'a>) -> Result<Query, InvalidQuery> {
    parser.parse_query()
}

fn parse_query_tail<'a>(parser: &mut Parser<'a>, subquery: Query) -> Result<Query, InvalidQuery> {
    parser.continue_query_tail(subquery)
}

fn can_start_ident(kind: &TokenKind<'_>) -> bool {
    match kind {
        TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => true,
        TokenKind::Keyword(kw) => !kw.is_reserved(),
        _ => false,
    }
}

fn can_start_bare_select_alias(kind: &TokenKind<'_>) -> bool {
    match kind {
        TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => true,
        TokenKind::Keyword(kw) => kw.can_start_bare_alias(),
        _ => false,
    }
}

fn is_query_start(kind: &TokenKind<'_>) -> bool {
    matches!(
        kind,
        TokenKind::Keyword(Keyword::Select | Keyword::With | Keyword::Values) | TokenKind::LParen
    )
}

fn is_ident_word(kind: &TokenKind<'_>, expected: &str) -> bool {
    matches!(kind, TokenKind::Ident(w) if w.eq_ignore_ascii_case(expected))
}

impl<'a> Parser<'a> {
    fn parse_statement(&mut self) -> Result<Statement, InvalidQuery> {
        let tok = self.peek();
        let stmt = match tok.kind {
            TokenKind::Eof | TokenKind::Semicolon => {
                return Err(self.error_at(tok.span, "only SELECT queries are allowed"));
            }
            TokenKind::Keyword(Keyword::Explain) => {
                let explain_span = self.next().span;
                let valid_target = match self.peek_kind() {
                    TokenKind::LParen => self.looks_like_query_deep(),
                    TokenKind::Keyword(Keyword::Select | Keyword::With | Keyword::Values) => true,
                    _ => false,
                };
                if !valid_target {
                    return Err(
                        self.error_at(explain_span, "only plain EXPLAIN of a query is allowed")
                    );
                }
                Statement::Explain(Box::new(self.parse_query()?))
            }
            TokenKind::Keyword(Keyword::Describe | Keyword::Desc) => {
                return Err(self.error_at(tok.span, "only plain EXPLAIN of a query is allowed"));
            }
            kind if is_query_start(&kind) => Statement::Query(Box::new(self.parse_query()?)),
            _ => {
                return Err(self.error_at(tok.span, "only SELECT queries are allowed"));
            }
        };

        if self.eat(TokenKind::Semicolon) {
            if !self.at_eof() {
                return Err(self.error_at(self.peek().span, "only one statement is allowed"));
            }
        } else if !self.at_eof() {
            return Err(self.error_at(self.peek().span, "unexpected text after the expression"));
        }

        Ok(stmt)
    }

    pub(crate) fn parse_query(&mut self) -> Result<Query, InvalidQuery> {
        self.enter_recursion()?;
        let res = self.parse_query_inner();
        self.leave_recursion();
        res
    }

    fn parse_query_inner(&mut self) -> Result<Query, InvalidQuery> {
        let span = self.peek().span;
        let with = self.parse_optional_with()?;
        let body = self.parse_set_expr()?;
        self.parse_query_tail(with, body, span)
    }

    pub(crate) fn continue_query_tail(&mut self, subquery: Query) -> Result<Query, InvalidQuery> {
        let span = subquery.span;
        let first_term = SetExpr::Query(Box::new(subquery));
        let body = self.parse_intersect_from(first_term)?;
        let body = self.parse_union_except_from(body)?;
        self.parse_query_tail(Vec::new(), body, span)
    }

    fn parse_query_tail(
        &mut self,
        with: Vec<Cte>,
        body: SetExpr,
        span: Span,
    ) -> Result<Query, InvalidQuery> {
        let mut order_by = Vec::new();
        if self.eat_kw(Keyword::Order) {
            self.expect_kw(Keyword::By)?;
            if self.peek_kind() == TokenKind::Keyword(Keyword::All) {
                return Err(self.error_at(self.peek().span, "unsupported query clause"));
            }
            loop {
                order_by.push(self.parse_order_by_item()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
        }

        let mut limit = None;
        let mut offset = None;
        while matches!(
            self.peek_kind(),
            TokenKind::Keyword(Keyword::Limit | Keyword::Offset)
        ) {
            if self.peek_kind() == TokenKind::Keyword(Keyword::Limit) {
                let limit_tok = self.next();
                if limit.is_some() {
                    return Err(self.error_at(limit_tok.span, "duplicate LIMIT clause"));
                }
                if self.peek_kind() == TokenKind::Keyword(Keyword::All) {
                    return Err(self.error_at(self.peek().span, "LIMIT ALL is not supported"));
                }
                let expr = self.parse_expr_bp(0)?;
                if self.peek_kind() == TokenKind::Keyword(Keyword::By) {
                    return Err(self.error_at(self.peek().span, "LIMIT ... BY is not supported"));
                }
                if self.peek_kind() == TokenKind::Comma {
                    return Err(self.error_at(
                        self.peek().span,
                        "LIMIT offset, count is not supported; use LIMIT count OFFSET offset",
                    ));
                }
                limit = Some(expr);
            } else {
                let offset_tok = self.next();
                if offset.is_some() {
                    return Err(self.error_at(offset_tok.span, "duplicate OFFSET clause"));
                }
                let expr = self.parse_expr_bp(0)?;
                let _ = self.eat_kw(Keyword::Row) || self.eat_kw(Keyword::Rows);
                offset = Some(expr);
            }
        }

        if matches!(
            self.peek_kind(),
            TokenKind::Keyword(Keyword::Fetch | Keyword::For | Keyword::Settings | Keyword::Format)
        ) {
            return Err(self.error_at(self.peek().span, "unsupported query clause"));
        }

        Ok(Query {
            with,
            body,
            order_by,
            limit,
            offset,
            span,
        })
    }

    fn parse_optional_with(&mut self) -> Result<Vec<Cte>, InvalidQuery> {
        if self.peek_kind() != TokenKind::Keyword(Keyword::With) {
            return Ok(Vec::new());
        }
        let with_span = self.next().span;
        if self.peek_kind() == TokenKind::Keyword(Keyword::Recursive) {
            return Err(self.error_at(with_span, "recursive queries are not allowed"));
        }
        let mut ctes = Vec::new();
        loop {
            let cte_span = self.peek().span;
            let name = self.parse_ident()?;
            let mut columns = Vec::new();
            if self.eat(TokenKind::LParen) {
                loop {
                    columns.push(self.parse_ident()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::RParen)?;
            }
            self.expect_kw(Keyword::As)?;
            self.expect(TokenKind::LParen)?;
            let query = Box::new(self.parse_query()?);
            self.expect(TokenKind::RParen)?;
            ctes.push(Cte {
                name,
                columns,
                query,
                span: cte_span,
            });
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        Ok(ctes)
    }

    // -----------------------------------------------------------------------
    // Iterative 2-level SetExpr parser (flat SetOpChain)
    // -----------------------------------------------------------------------

    fn parse_set_expr(&mut self) -> Result<SetExpr, InvalidQuery> {
        let first = self.parse_intersect()?;
        self.parse_union_except_from(first)
    }

    fn parse_union_except_from(&mut self, first: SetExpr) -> Result<SetExpr, InvalidQuery> {
        let mut ops = Vec::new();
        while let Some(op) = match self.peek_kind() {
            TokenKind::Keyword(Keyword::Union) => Some(SetOp::Union),
            TokenKind::Keyword(Keyword::Except) => Some(SetOp::Except),
            _ => None,
        } {
            let op_span = self.next().span;
            let all = self.parse_set_quantifier(op, op_span)?;
            let right = self.parse_intersect()?;
            ops.push(SetOpBranch {
                op,
                all,
                right,
                span: op_span,
            });
        }
        Ok(wrap_set_op_chain(first, ops))
    }

    fn parse_intersect(&mut self) -> Result<SetExpr, InvalidQuery> {
        let first = self.parse_set_term()?;
        self.parse_intersect_from(first)
    }

    fn parse_intersect_from(&mut self, first: SetExpr) -> Result<SetExpr, InvalidQuery> {
        let mut ops = Vec::new();
        while self.peek_kind() == TokenKind::Keyword(Keyword::Intersect) {
            let op_span = self.next().span;
            let all = self.parse_set_quantifier(SetOp::Intersect, op_span)?;
            let right = self.parse_set_term()?;
            ops.push(SetOpBranch {
                op: SetOp::Intersect,
                all,
                right,
                span: op_span,
            });
        }
        Ok(wrap_set_op_chain(first, ops))
    }

    fn parse_set_quantifier(&mut self, op: SetOp, op_span: Span) -> Result<bool, InvalidQuery> {
        let all = if self.eat_kw(Keyword::All) {
            true
        } else {
            self.eat_kw(Keyword::Distinct);
            false
        };
        if self.peek_kind() == TokenKind::Keyword(Keyword::By)
            && is_ident_word(&self.peek_nth(1).kind, "NAME")
        {
            return Err(self.error_at(self.peek().span, "BY NAME set operations are not supported"));
        }
        if all && matches!(op, SetOp::Intersect | SetOp::Except) {
            return Err(self.error_at(op_span, "INTERSECT ALL and EXCEPT ALL are not supported"));
        }
        Ok(all)
    }

    fn parse_set_term(&mut self) -> Result<SetExpr, InvalidQuery> {
        match self.peek_kind() {
            TokenKind::Keyword(Keyword::Select) => {
                Ok(SetExpr::Select(Box::new(self.parse_select()?)))
            }
            TokenKind::Keyword(Keyword::Values) => {
                let span = self.next().span;
                let mut rows = Vec::new();
                loop {
                    self.expect(TokenKind::LParen)?;
                    let mut row = Vec::new();
                    if self.peek_kind() == TokenKind::RParen {
                        return Err(self.error_at(self.peek().span, "VALUES row cannot be empty"));
                    }
                    loop {
                        row.push(self.parse_expr_bp(0)?);
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(TokenKind::RParen)?;
                    rows.push(row);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                Ok(SetExpr::Values(rows, span))
            }
            TokenKind::LParen => {
                self.next();
                let q = self.parse_query()?;
                self.expect(TokenKind::RParen)?;
                Ok(SetExpr::Query(Box::new(q)))
            }
            _ => Err(self.error_at(self.peek().span, "expected SELECT, VALUES, or `(`")),
        }
    }

    // -----------------------------------------------------------------------
    // SELECT
    // -----------------------------------------------------------------------

    fn parse_select(&mut self) -> Result<Select, InvalidQuery> {
        let span = self.expect_kw(Keyword::Select)?.span;

        let distinct = if self.eat_kw(Keyword::Distinct) {
            if self.peek_kind() == TokenKind::Keyword(Keyword::On) {
                return Err(self.error_at(self.peek().span, "SELECT DISTINCT ON is not supported"));
            }
            true
        } else {
            self.eat_kw(Keyword::All);
            false
        };

        let mut projection = Vec::new();
        loop {
            projection.push(self.parse_select_item()?);
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }

        if self.peek_kind() == TokenKind::Keyword(Keyword::Into) {
            return Err(self.error_at(self.peek().span, "SELECT INTO is not allowed"));
        }

        let mut from = Vec::new();
        if self.eat_kw(Keyword::From) {
            loop {
                from.push(self.parse_table_with_joins()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
        }

        let selection = if self.eat_kw(Keyword::Where) {
            Some(self.parse_expr_bp(0)?)
        } else {
            None
        };

        let group_by = self.parse_optional_group_by()?;

        let having = if self.eat_kw(Keyword::Having) {
            Some(self.parse_expr_bp(0)?)
        } else {
            None
        };

        let named_windows = self.parse_optional_window_clause()?;

        if matches!(
            self.peek_kind(),
            TokenKind::Keyword(Keyword::Qualify | Keyword::Prewhere | Keyword::Lateral)
        ) || (matches!(
            self.peek_kind(),
            TokenKind::Keyword(Keyword::Cluster | Keyword::Distribute | Keyword::Sort)
        ) && self.peek_nth(1).kind == TokenKind::Keyword(Keyword::By))
        {
            return Err(self.error_at(self.peek().span, "unsupported SELECT clause"));
        }

        Ok(Select {
            distinct,
            projection,
            from,
            selection,
            group_by,
            having,
            named_windows,
            span,
        })
    }

    fn parse_select_item(&mut self) -> Result<SelectItem, InvalidQuery> {
        if self.peek_kind() == TokenKind::Star {
            return Ok(SelectItem::Wildcard(self.next().span));
        }
        if can_start_ident(&self.peek_kind())
            && self.peek_nth(1).kind == TokenKind::Dot
            && self.peek_nth(2).kind == TokenKind::Star
        {
            let ident = self.parse_ident()?;
            let span = ident.span;
            self.next(); // `.`
            self.next(); // `*`
            return Ok(SelectItem::QualifiedWildcard(ident, span));
        }

        let expr = self.parse_expr_bp(0)?;
        let alias = if self.eat_kw(Keyword::As) {
            if self.peek_kind() == TokenKind::LParen {
                return Err(self.error_at(
                    self.peek().span,
                    "column alias lists are not supported in SELECT",
                ));
            }
            Some(self.parse_ident()?)
        } else if can_start_bare_select_alias(&self.peek_kind()) {
            Some(self.parse_ident()?)
        } else {
            None
        };
        Ok(SelectItem::Expr { expr, alias })
    }

    fn parse_optional_group_by(&mut self) -> Result<Vec<crate::syntax::ast::Expr>, InvalidQuery> {
        if !self.eat_kw(Keyword::Group) {
            return Ok(Vec::new());
        }
        self.expect_kw(Keyword::By)?;
        if self.peek_kind() == TokenKind::Keyword(Keyword::All) {
            return Err(self.error_at(self.peek().span, "GROUP BY ALL is not supported"));
        }
        let mut group_by = Vec::new();
        loop {
            if matches!(
                self.peek_kind(),
                TokenKind::Keyword(Keyword::Rollup | Keyword::Cube)
            ) || (self.peek_kind() == TokenKind::Keyword(Keyword::Grouping)
                && self.peek_nth(1).kind == TokenKind::Keyword(Keyword::Sets))
            {
                return Err(self.error_at(
                    self.peek().span,
                    "ROLLUP, CUBE, and GROUPING SETS are not supported",
                ));
            }
            group_by.push(self.parse_expr_bp(0)?);
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        if self.peek_kind() == TokenKind::Keyword(Keyword::With)
            && matches!(
                self.peek_nth(1).kind,
                TokenKind::Keyword(Keyword::Rollup | Keyword::Cube)
            )
        {
            return Err(self.error_at(
                self.peek().span,
                "ROLLUP, CUBE, and GROUPING SETS are not supported",
            ));
        }
        Ok(group_by)
    }

    fn parse_optional_window_clause(&mut self) -> Result<Vec<NamedWindowDef>, InvalidQuery> {
        if !self.eat_kw(Keyword::Window) {
            return Ok(Vec::new());
        }
        let mut defs = Vec::new();
        loop {
            let span = self.peek().span;
            let name = self.parse_ident()?;
            self.expect_kw(Keyword::As)?;
            let expr = if self.eat(TokenKind::LParen) {
                let spec = self.parse_window_spec()?;
                self.expect(TokenKind::RParen)?;
                NamedWindowExpr::Spec(spec)
            } else {
                NamedWindowExpr::Named(self.parse_ident()?)
            };
            defs.push(NamedWindowDef { name, expr, span });
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        Ok(defs)
    }

    // -----------------------------------------------------------------------
    // FROM and JOINs
    // -----------------------------------------------------------------------

    fn parse_table_with_joins(&mut self) -> Result<TableWithJoins, InvalidQuery> {
        let span = self.peek().span;
        let relation = self.parse_table_factor()?;
        let mut joins = Vec::new();

        while let Some((op, join_span)) = self.eat_join_op()? {
            let right = self.parse_table_factor()?;
            let constraint = if op == JoinOp::Cross {
                if matches!(
                    self.peek_kind(),
                    TokenKind::Keyword(Keyword::On | Keyword::Using)
                ) {
                    return Err(self.error_at(
                        self.peek().span,
                        "CROSS JOIN cannot have an ON or USING clause",
                    ));
                }
                JoinConstraint::None
            } else if self.eat_kw(Keyword::On) {
                JoinConstraint::On(self.parse_expr_bp(0)?)
            } else if self.eat_kw(Keyword::Using) {
                self.expect(TokenKind::LParen)?;
                let mut cols = Vec::new();
                loop {
                    cols.push(self.parse_ident()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::RParen)?;
                if self.peek_kind() == TokenKind::Keyword(Keyword::As) {
                    return Err(self.error_at(
                        self.peek().span,
                        "JOIN USING (...) AS alias is not supported",
                    ));
                }
                JoinConstraint::Using(cols)
            } else {
                return Err(self.error_at(self.peek().span, "JOIN requires ON or USING"));
            };

            joins.push(Join {
                relation: right,
                op,
                constraint,
                span: join_span,
            });
        }

        Ok(TableWithJoins {
            relation,
            joins,
            span,
        })
    }

    fn eat_join_op(&mut self) -> Result<Option<(JoinOp, Span)>, InvalidQuery> {
        let tok = self.peek();
        let span = tok.span;
        match tok.kind {
            TokenKind::Keyword(Keyword::Natural) => {
                Err(self.error_at(span, "NATURAL JOIN is not supported; use ON or USING"))
            }
            TokenKind::Keyword(Keyword::Join) => {
                self.next();
                Ok(Some((JoinOp::Inner, span)))
            }
            TokenKind::Keyword(Keyword::Inner) => {
                if self.peek_nth(1).kind == TokenKind::Keyword(Keyword::Array)
                    && self.peek_nth(2).kind == TokenKind::Keyword(Keyword::Join)
                {
                    return Err(self.error_at(span, "unsupported JOIN type"));
                }
                self.next();
                self.expect_kw(Keyword::Join)?;
                Ok(Some((JoinOp::Inner, span)))
            }
            TokenKind::Keyword(Keyword::Left) => {
                if matches!(
                    self.peek_nth(1).kind,
                    TokenKind::Keyword(Keyword::Semi | Keyword::Anti | Keyword::Array)
                ) {
                    return Err(self.error_at(span, "unsupported JOIN type"));
                }
                self.next();
                let _ = self.eat_kw(Keyword::Outer);
                self.expect_kw(Keyword::Join)?;
                Ok(Some((JoinOp::Left, span)))
            }
            TokenKind::Keyword(Keyword::Right) => {
                if matches!(
                    self.peek_nth(1).kind,
                    TokenKind::Keyword(Keyword::Semi | Keyword::Anti)
                ) {
                    return Err(self.error_at(span, "unsupported JOIN type"));
                }
                self.next();
                let _ = self.eat_kw(Keyword::Outer);
                self.expect_kw(Keyword::Join)?;
                Ok(Some((JoinOp::Right, span)))
            }
            TokenKind::Keyword(Keyword::Full) => {
                self.next();
                let _ = self.eat_kw(Keyword::Outer);
                self.expect_kw(Keyword::Join)?;
                Ok(Some((JoinOp::Full, span)))
            }
            TokenKind::Keyword(Keyword::Cross) => {
                if is_ident_word(&self.peek_nth(1).kind, "APPLY") {
                    return Err(self.error_at(span, "unsupported JOIN type"));
                }
                self.next();
                self.expect_kw(Keyword::Join)?;
                Ok(Some((JoinOp::Cross, span)))
            }
            TokenKind::Keyword(Keyword::Outer)
                if is_ident_word(&self.peek_nth(1).kind, "APPLY") =>
            {
                Err(self.error_at(span, "unsupported JOIN type"))
            }
            TokenKind::Keyword(Keyword::Semi | Keyword::Anti) => {
                Err(self.error_at(span, "unsupported JOIN type"))
            }
            TokenKind::Keyword(Keyword::Array)
                if self.peek_nth(1).kind == TokenKind::Keyword(Keyword::Join) =>
            {
                Err(self.error_at(span, "unsupported JOIN type"))
            }
            TokenKind::Ident(w)
                if (w.eq_ignore_ascii_case("ASOF")
                    && self.peek_nth(1).kind == TokenKind::Keyword(Keyword::Join))
                    || w.eq_ignore_ascii_case("STRAIGHT_JOIN") =>
            {
                Err(self.error_at(span, "unsupported JOIN type"))
            }
            _ => Ok(None),
        }
    }

    fn parse_table_factor(&mut self) -> Result<TableFactor, InvalidQuery> {
        let tok = self.peek();
        let span = tok.span;
        match tok.kind {
            TokenKind::Keyword(Keyword::Lateral) => {
                return Err(self.error_at(span, "LATERAL subqueries are not supported"));
            }
            TokenKind::Keyword(Keyword::Only) => {
                return Err(self.error_at(span, "table inheritance qualifiers are not supported"));
            }
            TokenKind::Keyword(Keyword::Table) if self.peek_nth(1).kind == TokenKind::LParen => {
                return Err(self.error_at(span, "`TABLE` is not allowed in FROM"));
            }
            TokenKind::Keyword(Keyword::Pivot) => {
                return Err(self.error_at(span, "`PIVOT` is not allowed in FROM"));
            }
            TokenKind::Keyword(Keyword::Unpivot) => {
                return Err(self.error_at(span, "`UNPIVOT` is not allowed in FROM"));
            }
            TokenKind::Ident(w) if self.peek_nth(1).kind == TokenKind::LParen => {
                for rejected in [
                    "JSON_TABLE",
                    "OPENJSON",
                    "XMLTABLE",
                    "FUNCTION",
                    "SEMANTIC_VIEW",
                    "MATCH_RECOGNIZE",
                ] {
                    if w.eq_ignore_ascii_case(rejected) {
                        return Err(
                            self.error_at(span, format!("`{rejected}` is not allowed in FROM"))
                        );
                    }
                }
            }
            _ => {}
        }

        if self.peek_kind() == TokenKind::LParen {
            if self.is_direct_query_start() {
                self.next(); // `(`
                let subquery = Box::new(self.parse_query()?);
                self.expect(TokenKind::RParen)?;
                let alias = self.parse_optional_table_alias()?;
                self.reject_table_modifiers()?;
                return Ok(TableFactor::Derived {
                    subquery,
                    alias,
                    span,
                });
            }
            return self.parse_nested_join(span);
        }

        if self.peek_kind() == TokenKind::Keyword(Keyword::Unnest)
            && self.peek_nth(1).kind == TokenKind::LParen
        {
            self.next(); // `UNNEST`
            self.next(); // `(`
            if self.peek_kind() == TokenKind::RParen {
                return Err(
                    self.error_at(self.peek().span, "UNNEST requires at least one argument")
                );
            }
            let mut exprs = Vec::new();
            loop {
                exprs.push(self.parse_expr_bp(0)?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::RParen)?;
            if self.peek_kind() == TokenKind::Keyword(Keyword::With)
                && matches!(
                    self.peek_nth(1).kind,
                    TokenKind::Keyword(Keyword::Ordinality | Keyword::Offset)
                )
            {
                return Err(self.error_at(self.peek().span, "WITH ORDINALITY is not supported"));
            }
            let alias = self.parse_optional_table_alias()?;
            self.reject_table_modifiers()?;
            return Ok(TableFactor::Unnest { exprs, alias, span });
        }

        let name = self.parse_ident()?;
        let table_span = name.span;
        if self.peek_kind() == TokenKind::Dot {
            return Err(self.error_at(
                table_span,
                "use the view name alone, without catalog or schema",
            ));
        }
        if self.peek_kind() == TokenKind::LParen {
            return Err(self.error_at(table_span, "table functions are not allowed"));
        }
        let alias = self.parse_optional_table_alias()?;
        self.reject_table_modifiers()?;
        Ok(TableFactor::Table {
            name,
            alias,
            span: table_span,
        })
    }

    fn parse_nested_join(&mut self, span: Span) -> Result<TableFactor, InvalidQuery> {
        self.enter_recursion()?;
        let res = self.parse_nested_join_inner(span);
        self.leave_recursion();
        res
    }

    fn parse_nested_join_inner(&mut self, span: Span) -> Result<TableFactor, InvalidQuery> {
        self.next(); // `(`
        let inner = self.parse_table_with_joins()?;
        let continues_derived_query = is_unaliased_derived(&inner)
            && matches!(
                self.peek_kind(),
                TokenKind::Keyword(
                    Keyword::Union
                        | Keyword::Intersect
                        | Keyword::Except
                        | Keyword::Order
                        | Keyword::Limit
                        | Keyword::Offset
                )
            );

        if continues_derived_query {
            let Some(subquery) = into_unaliased_derived(inner) else {
                return Err(self.error_at(span, "expected derived query"));
            };
            let full_query = self.continue_query_tail(*subquery)?;
            self.expect(TokenKind::RParen)?;
            let alias = self.parse_optional_table_alias()?;
            self.reject_table_modifiers()?;
            return Ok(TableFactor::Derived {
                subquery: Box::new(full_query),
                alias,
                span,
            });
        }

        self.expect(TokenKind::RParen)?;
        let alias = self.parse_optional_table_alias()?;
        self.reject_table_modifiers()?;
        Ok(TableFactor::NestedJoin {
            inner: Box::new(inner),
            alias,
            span,
        })
    }

    fn parse_optional_table_alias(&mut self) -> Result<Option<TableAlias>, InvalidQuery> {
        if self.eat_kw(Keyword::As) {
            let name = self.parse_ident()?;
            let span = name.span;
            let columns = self.parse_optional_alias_columns()?;
            return Ok(Some(TableAlias {
                name,
                columns,
                span,
            }));
        }
        if !self.can_start_bare_table_alias() {
            return Ok(None);
        }
        let name = self.parse_ident()?;
        let span = name.span;
        let columns = self.parse_optional_alias_columns()?;
        Ok(Some(TableAlias {
            name,
            columns,
            span,
        }))
    }

    fn can_start_bare_table_alias(&self) -> bool {
        match self.peek_kind() {
            TokenKind::Ident(word) => {
                if word.eq_ignore_ascii_case("straight_join") {
                    return false;
                }
                if word.eq_ignore_ascii_case("asof")
                    && self.peek_nth(1).kind == TokenKind::Keyword(Keyword::Join)
                {
                    return false;
                }
                if (word.eq_ignore_ascii_case("force") || word.eq_ignore_ascii_case("ignore"))
                    && is_ident_word(&self.peek_nth(1).kind, "index")
                {
                    return false;
                }
                true
            }
            TokenKind::QuotedIdent(_) => true,
            TokenKind::Keyword(kw) => kw.can_start_bare_alias(),
            _ => false,
        }
    }

    fn parse_optional_alias_columns(
        &mut self,
    ) -> Result<Vec<crate::syntax::ast::Ident>, InvalidQuery> {
        let mut columns = Vec::new();
        if self.eat(TokenKind::LParen) {
            loop {
                columns.push(self.parse_ident()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::RParen)?;
        }
        Ok(columns)
    }

    fn reject_table_modifiers(&self) -> Result<(), InvalidQuery> {
        let span = self.peek().span;
        match self.peek_kind() {
            TokenKind::Keyword(Keyword::Tablesample) => {
                Err(self.error_at(span, "TABLESAMPLE is not supported"))
            }
            TokenKind::Keyword(Keyword::With) if self.peek_nth(1).kind == TokenKind::LParen => {
                Err(self.error_at(span, "table hints are not supported"))
            }
            TokenKind::Keyword(Keyword::With)
                if matches!(
                    self.peek_nth(1).kind,
                    TokenKind::Keyword(Keyword::Ordinality | Keyword::Offset)
                ) =>
            {
                Err(self.error_at(span, "WITH ORDINALITY is not supported"))
            }
            TokenKind::Keyword(Keyword::For) => {
                Err(self.error_at(span, "table time-travel qualifiers are not supported"))
            }
            TokenKind::Keyword(Keyword::Partition)
                if self.peek_nth(1).kind == TokenKind::LParen =>
            {
                Err(self.error_at(span, "table partition clauses are not supported"))
            }
            TokenKind::Keyword(Keyword::Use) if is_ident_word(&self.peek_nth(1).kind, "index") => {
                Err(self.error_at(span, "index hints are not supported"))
            }
            TokenKind::Ident(w)
                if (w.eq_ignore_ascii_case("force") || w.eq_ignore_ascii_case("ignore"))
                    && is_ident_word(&self.peek_nth(1).kind, "index") =>
            {
                Err(self.error_at(span, "index hints are not supported"))
            }
            TokenKind::Keyword(Keyword::Pivot) => {
                Err(self.error_at(span, "`PIVOT` is not allowed in FROM"))
            }
            TokenKind::Keyword(Keyword::Unpivot) => {
                Err(self.error_at(span, "`UNPIVOT` is not allowed in FROM"))
            }
            _ => Ok(()),
        }
    }
}

fn is_unaliased_derived(mut twj: &TableWithJoins) -> bool {
    loop {
        if !twj.joins.is_empty() {
            return false;
        }
        match &twj.relation {
            TableFactor::Derived { alias: None, .. } => return true,
            TableFactor::NestedJoin {
                inner, alias: None, ..
            } => twj = inner,
            _ => return false,
        }
    }
}

fn into_unaliased_derived(mut twj: TableWithJoins) -> Option<Box<Query>> {
    loop {
        if !twj.joins.is_empty() {
            return None;
        }
        match twj.relation {
            TableFactor::Derived {
                subquery,
                alias: None,
                ..
            } => return Some(subquery),
            TableFactor::NestedJoin {
                inner, alias: None, ..
            } => twj = *inner,
            _ => return None,
        }
    }
}

fn wrap_set_op_chain(first: SetExpr, ops: Vec<SetOpBranch>) -> SetExpr {
    if ops.is_empty() {
        first
    } else {
        let span = first.span();
        SetExpr::SetOp(SetOpChain {
            first: Box::new(first),
            ops,
            span,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::error::Position;

    use super::*;

    fn ok_sql(sql: &str) -> Statement {
        parse_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    fn err_sql(sql: &str) -> InvalidQuery {
        parse_sql(sql).expect_err(sql)
    }

    #[test]
    fn parses_all_shipped_console_and_eval_queries() {
        // All 5 web UI examples (docs/spec/05-query.md & web/src/lib/sql/examples.ts)
        let web_examples = [
            "SELECT date_trunc('day', start_time) AS day, model, sum(cost_total) AS cost\n\
             FROM spans\n\
             WHERE span_kind = 'llm' AND model IS NOT NULL\n\
             GROUP BY day, model\n\
             ORDER BY day, cost DESC",
            "SELECT model,\n\
               approx_percentile_cont(duration_ms, 0.5) AS p50_ms,\n\
               approx_percentile_cont(duration_ms, 0.95) AS p95_ms,\n\
               approx_percentile_cont(duration_ms, 0.99) AS p99_ms,\n\
               count(*) AS calls\n\
             FROM spans\n\
             WHERE span_kind = 'llm' AND model IS NOT NULL\n\
             GROUP BY model\n\
             ORDER BY calls DESC",
            "SELECT trace_id, count(*) AS tool_calls\n\
             FROM spans\n\
             WHERE span_kind = 'tool'\n\
             GROUP BY trace_id\n\
             ORDER BY tool_calls DESC\n\
             LIMIT 50",
            "SELECT t.release, s.name, avg(s.value_num) AS avg_score, count(*) AS scores\n\
             FROM scores s\n\
             JOIN traces t ON s.trace_id = t.trace_id\n\
             WHERE s.source = 'llm_judge' AND s.value_num IS NOT NULL\n\
             GROUP BY t.release, s.name\n\
             ORDER BY t.release, s.name",
            "SELECT user_id, count(*) AS traces, sum(cost_total) AS cost\n\
             FROM traces\n\
             WHERE user_id IS NOT NULL\n\
             GROUP BY user_id\n\
             ORDER BY cost DESC\n\
             LIMIT 50",
        ];
        for sql in web_examples {
            ok_sql(sql);
        }

        // eval/stats.rs unaliased derived table & parameterized bucket query
        ok_sql(
            "SELECT evaluator_id, value_str, n FROM (\
               SELECT evaluator_id, value_str, n, \
                 row_number() OVER (PARTITION BY evaluator_id ORDER BY n DESC, value_str ASC) AS rn \
               FROM (\
                 SELECT evaluator_id, value_str, count(*) AS n FROM scores \
                 WHERE evaluator_id IS NOT NULL AND deleted = false AND data_type = 'categorical' \
                   AND value_str IS NOT NULL GROUP BY evaluator_id, value_str\
               )\
             ) WHERE rn = 1",
        );
        ok_sql(
            "SELECT evaluator_id, date_trunc('day', created_at) AS bucket, count(*) AS n, \
               count(value_num) AS num_n, sum(value_num) AS num_sum \
             FROM scores WHERE evaluator_id IS NOT NULL AND deleted = false \
               AND evaluator_id IN ({e0:String}) \
             GROUP BY evaluator_id, date_trunc('day', created_at)",
        );

        // sessions query (docs/spec/05-query.md)
        ok_sql(
            "SELECT session_id, min(start_time) AS start_time, max(end_time) AS end_time, \
               count(*) AS trace_count, sum(error_count) AS error_count, \
               sum(total_tokens) AS total_tokens, sum(cost_total) AS cost_total \
             FROM traces WHERE session_id IS NOT NULL GROUP BY session_id",
        );
    }

    #[test]
    fn parses_ctes_joins_unnest_values_windows_and_set_ops() {
        // Multi-CTE with column aliases and CTE named `unnest`
        let Statement::Query(cte_q) = ok_sql(
            "WITH a(x, y) AS (SELECT 1, 2), unnest AS (SELECT x FROM a) SELECT * FROM unnest",
        ) else {
            panic!("expected query");
        };
        assert_eq!(cte_q.with.len(), 2);
        assert_eq!(cte_q.with[0].columns.len(), 2);
        assert_eq!(cte_q.with[1].name.canonical(), "unnest");

        // All join kinds + ON / USING + CROSS JOIN
        ok_sql(
            "SELECT * FROM spans s \
             INNER JOIN traces t ON s.trace_id = t.trace_id \
             LEFT OUTER JOIN scores sc USING (trace_id) \
             RIGHT JOIN traces t2 ON t2.trace_id = t.trace_id \
             FULL OUTER JOIN traces t3 ON t3.trace_id = t.trace_id \
             CROSS JOIN traces t4",
        );

        // Parenthesized join wrapping two derived tables + parenthesized set-op derived table
        let Statement::Query(nested_q) = ok_sql(
            "SELECT * FROM ((SELECT trace_id FROM traces) a \
             JOIN (SELECT trace_id FROM spans) b USING (trace_id)) AS j",
        ) else {
            panic!("expected query");
        };
        let SetExpr::Select(sel) = &nested_q.body else {
            panic!("expected select");
        };
        assert!(matches!(
            sel.from[0].relation,
            TableFactor::NestedJoin { alias: Some(_), .. }
        ));

        let Statement::Query(derived_union) =
            ok_sql("SELECT * FROM ((SELECT 1) UNION (SELECT 2)) t")
        else {
            panic!("expected query");
        };
        let SetExpr::Select(du_sel) = &derived_union.body else {
            panic!("expected select");
        };
        assert!(matches!(
            du_sel.from[0].relation,
            TableFactor::Derived { alias: Some(_), .. }
        ));

        let Statement::Query(double_derived_union) =
            ok_sql("SELECT * FROM (((SELECT 1)) UNION (SELECT 2)) t")
        else {
            panic!("expected query");
        };
        let SetExpr::Select(ddu_sel) = &double_derived_union.body else {
            panic!("expected select");
        };
        assert!(matches!(
            ddu_sel.from[0].relation,
            TableFactor::Derived { alias: Some(_), .. }
        ));

        let Statement::Query(double_derived_order) =
            ok_sql("SELECT * FROM (((SELECT 1)) ORDER BY 1) t")
        else {
            panic!("expected query");
        };
        let SetExpr::Select(ddo_sel) = &double_derived_order.body else {
            panic!("expected select");
        };
        assert!(matches!(
            ddo_sel.from[0].relation,
            TableFactor::Derived { ref subquery, alias: Some(_), .. } if !subquery.order_by.is_empty()
        ));

        // Comma UNNEST + JOIN and CROSS JOIN UNNEST
        ok_sql(
            "SELECT t.trace_id, u.tag FROM traces t, UNNEST(t.tags) AS u(tag) \
             JOIN spans s ON s.trace_id = t.trace_id",
        );
        ok_sql("SELECT * FROM traces CROSS JOIN UNNEST(tags) AS u(tag)");

        // VALUES
        let Statement::Query(val_q) = ok_sql("VALUES (1, 'a'), (2, 'b')") else {
            panic!("expected query");
        };
        assert!(matches!(val_q.body, SetExpr::Values(ref rows, _) if rows.len() == 2));

        // UNION ALL + INTERSECT precedence (INTERSECT binds tighter than UNION)
        let Statement::Query(set_q) =
            ok_sql("SELECT 1 UNION ALL SELECT 2 INTERSECT SELECT 3 EXCEPT SELECT 4")
        else {
            panic!("expected query");
        };
        let SetExpr::SetOp(chain) = &set_q.body else {
            panic!("expected SetOp");
        };
        assert_eq!(chain.ops.len(), 2);
        assert_eq!(chain.ops[0].op, SetOp::Union);
        assert!(chain.ops[0].all);
        assert!(matches!(
            chain.ops[0].right,
            SetExpr::SetOp(ref inner) if inner.ops.len() == 1 && inner.ops[0].op == SetOp::Intersect
        ));
        assert_eq!(chain.ops[1].op, SetOp::Except);

        // EXPLAIN (SELECT 1)
        assert!(matches!(
            ok_sql("EXPLAIN (SELECT 1)"),
            Statement::Explain(_)
        ));

        // Quoted aliases `"A".*`
        let Statement::Query(qw_q) = ok_sql(r#"SELECT "A".* FROM spans "A""#) else {
            panic!("expected query");
        };
        let SetExpr::Select(qw_sel) = &qw_q.body else {
            panic!("expected select");
        };
        assert!(matches!(
            qw_sel.projection[0],
            SelectItem::QualifiedWildcard(ref id, _) if id.quoted && id.value == "A"
        ));

        // Named WINDOW inheritance (inline spec, bare ref, parenthesized base ref)
        ok_sql(
            "SELECT sum(duration_ns) OVER (w3 ORDER BY start_time) \
             FROM spans \
             WINDOW w1 AS (PARTITION BY span_kind), w2 AS w1, w3 AS (w2)",
        );

        // LIMIT/OFFSET in both orders + ROW/ROWS
        let Statement::Query(lim1) = ok_sql("SELECT 1 LIMIT 10 OFFSET 5") else {
            panic!("expected query");
        };
        assert!(lim1.limit.is_some() && lim1.offset.is_some());
        let Statement::Query(lim2) = ok_sql("SELECT 1 OFFSET 5 ROWS LIMIT 10") else {
            panic!("expected query");
        };
        assert!(lim2.limit.is_some() && lim2.offset.is_some());
        ok_sql("SELECT 1 OFFSET 1 ROW");

        // Trailing semicolon, IN ((SELECT 1) UNION (SELECT 2)), and IN ((1 + 2), 3)
        ok_sql("SELECT 1; -- trailing comment");
        ok_sql("SELECT * FROM spans WHERE x IN ((SELECT 1) UNION (SELECT 2))");
        ok_sql("SELECT * FROM spans WHERE x IN ((1 + 2), 3)");
    }

    #[test]
    fn bare_aliases_vs_clause_keywords() {
        let Statement::Query(q1) = ok_sql("SELECT a b, c AS d FROM traces t WHERE t.status = 'ok'")
        else {
            panic!("expected query");
        };
        let SetExpr::Select(s1) = &q1.body else {
            panic!("expected select");
        };
        assert!(matches!(
            s1.projection[0],
            SelectItem::Expr { alias: Some(ref id), .. } if id.canonical() == "b"
        ));
        assert!(matches!(
            s1.projection[1],
            SelectItem::Expr { alias: Some(ref id), .. } if id.canonical() == "d"
        ));
        assert!(matches!(
            s1.from[0].relation,
            TableFactor::Table { alias: Some(ref al), .. } if al.name.canonical() == "t"
        ));

        ok_sql("SELECT * FROM spans LEFT JOIN traces ON spans.trace_id = traces.trace_id");
        ok_sql("SELECT left(name, 2) prefix FROM spans");
        // `asof` not followed by `JOIN` works as a bare alias
        ok_sql("SELECT * FROM spans asof WHERE asof.name = 'x'");
        // `INTERVAL '1' DAY to` keeps `to` as a bare SELECT alias
        let Statement::Query(iv_alias) = ok_sql("SELECT INTERVAL '1' DAY to FROM spans") else {
            panic!("expected query");
        };
        let SetExpr::Select(iv_sel) = &iv_alias.body else {
            panic!("expected select");
        };
        assert!(matches!(
            iv_sel.projection[0],
            SelectItem::Expr { alias: Some(ref id), .. } if id.canonical() == "to"
        ));
    }

    #[test]
    fn rejects_out_of_scope_sql_with_exact_messages_and_positions() {
        let exact = [
            (
                "",
                "only SELECT queries are allowed",
                Position { line: 1, column: 1 },
            ),
            (
                ";",
                "only SELECT queries are allowed",
                Position { line: 1, column: 1 },
            ),
            (
                "INSERT INTO spans VALUES (1)",
                "only SELECT queries are allowed",
                Position { line: 1, column: 1 },
            ),
            (
                "CREATE TABLE t (a INT)",
                "only SELECT queries are allowed",
                Position { line: 1, column: 1 },
            ),
            (
                "DROP TABLE spans",
                "only SELECT queries are allowed",
                Position { line: 1, column: 1 },
            ),
            (
                "SELEC 1",
                "only SELECT queries are allowed",
                Position { line: 1, column: 1 },
            ),
            (
                "EXPLAIN ANALYZE SELECT 1",
                "only plain EXPLAIN of a query is allowed",
                Position { line: 1, column: 1 },
            ),
            (
                "EXPLAIN (ANALYZE) SELECT 1",
                "only plain EXPLAIN of a query is allowed",
                Position { line: 1, column: 1 },
            ),
            (
                "DESCRIBE spans",
                "only plain EXPLAIN of a query is allowed",
                Position { line: 1, column: 1 },
            ),
            (
                "DESC spans",
                "only plain EXPLAIN of a query is allowed",
                Position { line: 1, column: 1 },
            ),
            (
                "SELECT 1; SELECT 2",
                "only one statement is allowed",
                Position {
                    line: 1,
                    column: 11,
                },
            ),
            (
                "WITH RECURSIVE r AS (SELECT 1) SELECT * FROM r",
                "recursive queries are not allowed",
                Position { line: 1, column: 1 },
            ),
            (
                "SELECT * FROM spans, LATERAL (SELECT 1) t",
                "LATERAL subqueries are not supported",
                Position {
                    line: 1,
                    column: 22,
                },
            ),
            (
                "SELECT 1 INTO t",
                "SELECT INTO is not allowed",
                Position {
                    line: 1,
                    column: 10,
                },
            ),
            (
                "SELECT DISTINCT ON (trace_id) trace_id FROM spans",
                "SELECT DISTINCT ON is not supported",
                Position {
                    line: 1,
                    column: 17,
                },
            ),
            (
                "SELECT name FROM spans GROUP BY ALL",
                "GROUP BY ALL is not supported",
                Position {
                    line: 1,
                    column: 33,
                },
            ),
            (
                "SELECT name, count(*) FROM spans GROUP BY ROLLUP(name)",
                "ROLLUP, CUBE, and GROUPING SETS are not supported",
                Position {
                    line: 1,
                    column: 43,
                },
            ),
            (
                "SELECT name, count(*) FROM spans GROUP BY CUBE(name)",
                "ROLLUP, CUBE, and GROUPING SETS are not supported",
                Position {
                    line: 1,
                    column: 43,
                },
            ),
            (
                "SELECT name, count(*) FROM spans GROUP BY GROUPING SETS ((name), ())",
                "ROLLUP, CUBE, and GROUPING SETS are not supported",
                Position {
                    line: 1,
                    column: 43,
                },
            ),
            (
                "SELECT name FROM spans GROUP BY name WITH ROLLUP",
                "ROLLUP, CUBE, and GROUPING SETS are not supported",
                Position {
                    line: 1,
                    column: 38,
                },
            ),
            (
                "SELECT * FROM spans NATURAL JOIN traces",
                "NATURAL JOIN is not supported; use ON or USING",
                Position {
                    line: 1,
                    column: 21,
                },
            ),
            (
                "SELECT * FROM spans ASOF JOIN traces ON spans.trace_id = traces.trace_id",
                "unsupported JOIN type",
                Position {
                    line: 1,
                    column: 21,
                },
            ),
            (
                "SELECT * FROM spans STRAIGHT_JOIN traces ON spans.trace_id = traces.trace_id",
                "unsupported JOIN type",
                Position {
                    line: 1,
                    column: 21,
                },
            ),
            (
                "SELECT * FROM spans ARRAY JOIN tags",
                "unsupported JOIN type",
                Position {
                    line: 1,
                    column: 21,
                },
            ),
            (
                "SELECT 1 INTERSECT ALL SELECT 1",
                "INTERSECT ALL and EXCEPT ALL are not supported",
                Position {
                    line: 1,
                    column: 10,
                },
            ),
            (
                "SELECT 1 EXCEPT ALL SELECT 1",
                "INTERSECT ALL and EXCEPT ALL are not supported",
                Position {
                    line: 1,
                    column: 10,
                },
            ),
            (
                "SELECT 1 UNION BY NAME SELECT 1",
                "BY NAME set operations are not supported",
                Position {
                    line: 1,
                    column: 16,
                },
            ),
            (
                "SELECT sum(duration_ns) OVER (ORDER BY start_time GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM spans",
                "GROUPS window frames are not supported",
                Position {
                    line: 1,
                    column: 51,
                },
            ),
            (
                "SELECT sum(duration_ns) OVER (ORDER BY start_time RANGE BETWEEN 10 PRECEDING AND CURRENT ROW) FROM spans",
                "non-row RANGE window frames are not supported; use ROWS BETWEEN instead",
                Position {
                    line: 1,
                    column: 51,
                },
            ),
            (
                "SELECT * FROM spans TABLESAMPLE BERNOULLI (10)",
                "TABLESAMPLE is not supported",
                Position {
                    line: 1,
                    column: 21,
                },
            ),
            (
                "SELECT * FROM (SELECT * FROM spans) t TABLESAMPLE SYSTEM (10)",
                "TABLESAMPLE is not supported",
                Position {
                    line: 1,
                    column: 39,
                },
            ),
            (
                "SELECT * FROM spans PARTITION (p0)",
                "table partition clauses are not supported",
                Position {
                    line: 1,
                    column: 21,
                },
            ),
            (
                "SELECT * FROM spans USE INDEX (i)",
                "index hints are not supported",
                Position {
                    line: 1,
                    column: 21,
                },
            ),
            (
                "SELECT * FROM spans FORCE INDEX (i)",
                "index hints are not supported",
                Position {
                    line: 1,
                    column: 21,
                },
            ),
            (
                "SELECT * FROM spans IGNORE INDEX (i)",
                "index hints are not supported",
                Position {
                    line: 1,
                    column: 21,
                },
            ),
            (
                "SELECT * FROM ONLY spans",
                "table inheritance qualifiers are not supported",
                Position {
                    line: 1,
                    column: 15,
                },
            ),
            (
                "SELECT * FROM a.b",
                "use the view name alone, without catalog or schema",
                Position {
                    line: 1,
                    column: 15,
                },
            ),
            (
                "SELECT * FROM fn()",
                "table functions are not allowed",
                Position {
                    line: 1,
                    column: 15,
                },
            ),
            (
                "SELECT * FROM spans LIMIT 1, 2",
                "LIMIT offset, count is not supported; use LIMIT count OFFSET offset",
                Position {
                    line: 1,
                    column: 28,
                },
            ),
            (
                "SELECT * FROM spans LIMIT 1 LIMIT 2",
                "duplicate LIMIT clause",
                Position {
                    line: 1,
                    column: 29,
                },
            ),
            (
                "SELECT 1 AS a |> WHERE true",
                "pipe syntax (`|>`) is not allowed",
                Position {
                    line: 1,
                    column: 15,
                },
            ),
            (
                "SELECT * FROM spans JOIN traces USING (trace_id) AS j",
                "JOIN USING (...) AS alias is not supported",
                Position {
                    line: 1,
                    column: 50,
                },
            ),
        ];

        for (sql, msg, pos) in exact {
            let err = err_sql(sql);
            assert_eq!(
                (err.message.as_str(), err.position),
                (msg, Some(pos)),
                "{sql}"
            );
        }

        // Additional rejected forms (exact error message may vary)
        for sql in [
            "SELECT 1 MINUS SELECT 2",
            "SELECT x:foo FROM spans",
            "SELECT a, FROM spans",
            "SELECT * FROM spans QUALIFY row_number() OVER () = 1",
        ] {
            err_sql(sql);
        }
    }

    #[test]
    fn flat_512_union_all_chain_and_deep_nested_join_parens_on_2mib_stack() {
        let handle = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let union_512 = vec!["SELECT 1 AS x"; 512].join(" UNION ALL ");
                let stmt = ok_sql(&union_512);
                let cloned = stmt.clone();
                let Statement::Query(ref q) = cloned else {
                    panic!("expected query");
                };
                assert!(matches!(
                    q.body,
                    SetExpr::SetOp(ref chain) if chain.ops.len() == 511
                ));
                drop(cloned);
                drop(stmt);

                let deep_parens = format!(
                    "SELECT * FROM {}spans{}",
                    "(".repeat(30_000),
                    ")".repeat(30_000)
                );
                let start = Instant::now();
                let err = err_sql(&deep_parens);
                let elapsed = start.elapsed();
                assert_eq!(err.message, "the expression is nested too deeply");
                assert_eq!(err.position, None);
                assert!(elapsed.as_millis() < 50, "took {elapsed:?}");
            })
            .expect("spawn 2 MiB thread");
        handle.join().expect("2 MiB thread join");
    }

    #[test]
    fn in_nested_subquery_list_does_not_backtrack_exponentially() {
        let mut sql = format!("SELECT {}", vec!["1"; 5_000].join(", "));
        for _ in 0..16 {
            sql = format!("SELECT 1 WHERE a IN (({sql}), 2)");
        }
        let start = Instant::now();
        let stmt = ok_sql(&sql);
        let elapsed = start.elapsed();
        assert!(matches!(stmt, Statement::Query(_)));
        assert!(elapsed.as_millis() < 200, "took {elapsed:?}");
    }
}
