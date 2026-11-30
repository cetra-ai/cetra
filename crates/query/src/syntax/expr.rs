//! Matklad-style Pratt expression parser and SQL data-type parser.

use crate::error::InvalidQuery;
use crate::text::{FILTER_LIMITS, PARSER_RECURSION_LIMIT, TextKind, TextLimits};

use super::ast::{
    AstBinaryOp, AstUnaryOp, BetweenExpr, CaseExpr, CaseWhen, CastExpr, CastKind,
    DuplicateTreatment, Expr, ExprKind, FunctionArg, FunctionCall, Ident, InListExpr,
    InSubqueryExpr, IntervalExpr, IntervalValue, IsTestKind, LikeExpr, Literal, OrderByExpr,
    ParamExpr, Query, SqlType, SubstringExpr, TrimExpr, TrimKind, TypedStringExpr, WindowFrame,
    WindowFrameBound, WindowFrameUnits, WindowSpec, WindowType,
};
use super::lexer::{
    Keyword, Token, TokenKind, tokenize, unescape_double_quoted, unescape_single_quoted,
};
use super::span::Span;

const EOF_TOKEN: Token<'static> = Token {
    kind: TokenKind::Eof,
    span: Span::new(1, 1),
};

/// Callback signature for parsing a subquery (injected by `sql.rs`).
pub(crate) type ParseQueryFn<'a> = fn(&mut Parser<'a>) -> Result<Query, InvalidQuery>;

/// Callback signature for continuing a parenthesized subquery with trailing set-ops / `ORDER BY` / `LIMIT` / `OFFSET` (injected by `sql.rs`).
pub(crate) type ParseQueryTailFn<'a> = fn(&mut Parser<'a>, Query) -> Result<Query, InvalidQuery>;

/// Internal parser state shared by `expr.rs` and `sql.rs`.
pub(crate) struct Parser<'a> {
    pub(crate) tokens: Vec<Token<'a>>,
    pub(crate) pos: usize,
    pub(crate) depth: usize,
    pub(crate) kind: TextKind,
    /// Query parser callback injected by `sql.rs` (`None` in expression/filter mode).
    pub(crate) parse_query_fn: Option<ParseQueryFn<'a>>,
    /// Trailing query clause callback injected by `sql.rs` (`None` in expression/filter mode).
    pub(crate) parse_query_tail_fn: Option<ParseQueryTailFn<'a>>,
}

/// Parses a single standalone SQL expression (used by tests, `eval.rs`, and fuzzing).
pub fn parse_expr(text: &str, limits: &TextLimits, kind: TextKind) -> Result<Expr, InvalidQuery> {
    let tokens = tokenize(text, limits, kind)?;
    let mut parser = Parser::new(tokens, kind, None, None);
    let expr = parser.parse_expr_bp(0)?;
    parser.expect_end()?;
    Ok(expr)
}

/// Parses a single Filter DSL expression (enforces `FILTER_LIMITS` and rejects trailing text).
pub fn parse_filter_expr(text: &str) -> Result<Expr, InvalidQuery> {
    parse_expr(text, &FILTER_LIMITS, TextKind::Filter)
}

impl<'a> Parser<'a> {
    pub(crate) fn new(
        tokens: Vec<Token<'a>>,
        kind: TextKind,
        parse_query_fn: Option<ParseQueryFn<'a>>,
        parse_query_tail_fn: Option<ParseQueryTailFn<'a>>,
    ) -> Self {
        Self {
            tokens,
            pos: 0,
            depth: 0,
            kind,
            parse_query_fn,
            parse_query_tail_fn,
        }
    }

    // -----------------------------------------------------------------------
    // Cursor and recursion primitives
    // -----------------------------------------------------------------------

    pub(crate) fn peek(&self) -> Token<'a> {
        self.tokens
            .get(self.pos)
            .or_else(|| self.tokens.last())
            .copied()
            .unwrap_or(EOF_TOKEN)
    }

    pub(crate) fn peek_nth(&self, n: usize) -> Token<'a> {
        self.pos
            .checked_add(n)
            .and_then(|idx| self.tokens.get(idx))
            .or_else(|| self.tokens.last())
            .copied()
            .unwrap_or(EOF_TOKEN)
    }

    pub(crate) fn peek_kind(&self) -> TokenKind<'a> {
        self.peek().kind
    }

    pub(crate) fn next(&mut self) -> Token<'a> {
        let tok = self.peek();
        if !matches!(tok.kind, TokenKind::Eof) && self.pos < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    pub(crate) fn at_eof(&self) -> bool {
        matches!(self.peek_kind(), TokenKind::Eof)
    }

    pub(crate) fn eat(&mut self, kind: TokenKind<'_>) -> bool {
        if self.peek_kind() == kind {
            self.next();
            true
        } else {
            false
        }
    }

    pub(crate) fn eat_kw(&mut self, kw: Keyword) -> bool {
        self.eat(TokenKind::Keyword(kw))
    }

    pub(crate) fn expect(&mut self, kind: TokenKind<'_>) -> Result<Token<'a>, InvalidQuery> {
        let tok = self.peek();
        if tok.kind == kind {
            self.next();
            Ok(tok)
        } else {
            Err(self.error_at(tok.span, format!("expected {}", token_kind_label(kind))))
        }
    }

    pub(crate) fn expect_kw(&mut self, kw: Keyword) -> Result<Token<'a>, InvalidQuery> {
        let tok = self.peek();
        if tok.kind == TokenKind::Keyword(kw) {
            self.next();
            Ok(tok)
        } else {
            Err(self.error_at(tok.span, format!("expected `{}`", kw.as_str())))
        }
    }

    pub(crate) fn error_at(&self, span: Span, msg: impl AsRef<str>) -> InvalidQuery {
        InvalidQuery::new(msg, span.position())
    }

    pub(crate) fn enter_recursion(&mut self) -> Result<(), InvalidQuery> {
        if self.depth >= PARSER_RECURSION_LIMIT {
            return Err(InvalidQuery::new(
                "the expression is nested too deeply",
                None,
            ));
        }
        self.depth += 1;
        Ok(())
    }

    pub(crate) fn leave_recursion(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    pub(crate) fn expect_end(&self) -> Result<(), InvalidQuery> {
        if self.at_eof() {
            Ok(())
        } else {
            Err(self.error_at(self.peek().span, "unexpected text after the expression"))
        }
    }

    /// True when current `(` is immediately followed by `SELECT`, `WITH`, or `VALUES`.
    pub(crate) fn is_direct_query_start(&self) -> bool {
        matches!(self.peek_kind(), TokenKind::LParen)
            && matches!(
                self.peek_nth(1).kind,
                TokenKind::Keyword(Keyword::Select | Keyword::With | Keyword::Values)
            )
    }

    /// Bounded lookahead through up to `PARSER_RECURSION_LIMIT + 1` leading `(` tokens
    /// checking whether the first non-`(` token starts a query (`SELECT`, `WITH`, `VALUES`).
    pub(crate) fn looks_like_query_deep(&self) -> bool {
        let mut idx = 0usize;
        while idx <= PARSER_RECURSION_LIMIT && matches!(self.peek_nth(idx).kind, TokenKind::LParen)
        {
            idx += 1;
        }
        idx > 0
            && matches!(
                self.peek_nth(idx).kind,
                TokenKind::Keyword(Keyword::Select | Keyword::With | Keyword::Values)
            )
    }

    pub(crate) fn parse_ident(&mut self) -> Result<Ident, InvalidQuery> {
        let tok = self.peek();
        match tok.kind {
            TokenKind::Ident(s) => {
                self.next();
                Ok(Ident {
                    value: s.to_owned(),
                    quoted: false,
                    span: tok.span,
                })
            }
            TokenKind::QuotedIdent(raw) => {
                self.next();
                Ok(Ident {
                    value: unescape_double_quoted(raw),
                    quoted: true,
                    span: tok.span,
                })
            }
            TokenKind::Keyword(kw) if !kw.is_reserved() => {
                self.next();
                Ok(Ident {
                    value: kw.as_str().to_owned(),
                    quoted: false,
                    span: tok.span,
                })
            }
            _ => Err(self.error_at(tok.span, "expected identifier")),
        }
    }

    // -----------------------------------------------------------------------
    // SQL data type parser
    // -----------------------------------------------------------------------

    pub(crate) fn parse_sql_type(&mut self) -> Result<SqlType, InvalidQuery> {
        let tok = self.peek();
        match tok.kind {
            TokenKind::Keyword(kw) => {
                self.next();
                match kw {
                    Keyword::Boolean => Ok(SqlType::Bool {
                        spelling: "BOOLEAN",
                    }),
                    Keyword::Bool => Ok(SqlType::Bool { spelling: "BOOL" }),
                    Keyword::BigInt
                    | Keyword::Int64
                    | Keyword::Integer
                    | Keyword::Int
                    | Keyword::SmallInt
                    | Keyword::TinyInt
                    | Keyword::Int2
                    | Keyword::Int4
                    | Keyword::Int8 => Ok(SqlType::Int {
                        spelling: kw.as_str(),
                        width: self.parse_optional_u64_param()?,
                    }),
                    Keyword::Double => {
                        if self.eat_kw(Keyword::Precision) {
                            Ok(SqlType::Float {
                                spelling: "DOUBLE PRECISION",
                                precision: None,
                            })
                        } else {
                            Ok(SqlType::Float {
                                spelling: "DOUBLE",
                                precision: self.parse_optional_u64_param()?,
                            })
                        }
                    }
                    Keyword::Float
                    | Keyword::Float64
                    | Keyword::Float32
                    | Keyword::Float4
                    | Keyword::Float8
                    | Keyword::Real => Ok(SqlType::Float {
                        spelling: kw.as_str(),
                        precision: self.parse_optional_u64_param()?,
                    }),
                    Keyword::Decimal | Keyword::Numeric | Keyword::Dec => {
                        let (precision, scale) = self.parse_optional_decimal_params()?;
                        Ok(SqlType::Decimal {
                            spelling: kw.as_str(),
                            precision,
                            scale,
                        })
                    }
                    Keyword::Character => {
                        let spelling = if self.eat_kw(Keyword::Varying) {
                            "CHARACTER VARYING"
                        } else {
                            "CHARACTER"
                        };
                        Ok(SqlType::String {
                            spelling,
                            len: self.parse_optional_u64_param()?,
                        })
                    }
                    Keyword::Varchar | Keyword::Char | Keyword::Text | Keyword::String => {
                        Ok(SqlType::String {
                            spelling: kw.as_str(),
                            len: self.parse_optional_u64_param()?,
                        })
                    }
                    Keyword::Bytea | Keyword::Binary | Keyword::Varbinary | Keyword::Blob => {
                        Ok(SqlType::Binary {
                            spelling: kw.as_str(),
                            len: self.parse_optional_u64_param()?,
                        })
                    }
                    Keyword::Date => Ok(SqlType::Date),
                    Keyword::Timestamp => {
                        let precision = self.parse_optional_u64_param()?;
                        let with_tz = if self.eat_kw(Keyword::With) {
                            self.expect_kw(Keyword::Time)?;
                            self.expect_kw(Keyword::Zone)?;
                            Some(true)
                        } else if self.eat_kw(Keyword::Without) {
                            self.expect_kw(Keyword::Time)?;
                            self.expect_kw(Keyword::Zone)?;
                            Some(false)
                        } else {
                            None
                        };
                        Ok(SqlType::Timestamp { precision, with_tz })
                    }
                    Keyword::Timestamptz => {
                        let precision = self.parse_optional_u64_param()?;
                        Ok(SqlType::Timestamp {
                            precision,
                            with_tz: Some(true),
                        })
                    }
                    other if !other.is_reserved() => Ok(SqlType::Other(other.as_str().to_owned())),
                    _ => Err(self.error_at(tok.span, "expected SQL type")),
                }
            }
            TokenKind::Ident(name) => {
                self.next();
                Ok(SqlType::Other(name.to_ascii_uppercase()))
            }
            TokenKind::QuotedIdent(raw) => {
                self.next();
                Ok(SqlType::Other(unescape_double_quoted(raw)))
            }
            _ => Err(self.error_at(tok.span, "expected SQL type")),
        }
    }

    fn parse_optional_u64_param(&mut self) -> Result<Option<u64>, InvalidQuery> {
        if !self.eat(TokenKind::LParen) {
            return Ok(None);
        }
        let n = self.parse_type_u64()?;
        self.expect(TokenKind::RParen)?;
        Ok(Some(n))
    }

    fn parse_optional_decimal_params(
        &mut self,
    ) -> Result<(Option<u64>, Option<i64>), InvalidQuery> {
        if !self.eat(TokenKind::LParen) {
            return Ok((None, None));
        }
        let precision = self.parse_type_u64()?;
        let scale = if self.eat(TokenKind::Comma) {
            Some(self.parse_type_i64()?)
        } else {
            None
        };
        self.expect(TokenKind::RParen)?;
        Ok((Some(precision), scale))
    }

    fn parse_type_u64(&mut self) -> Result<u64, InvalidQuery> {
        let tok = self.peek();
        match tok.kind {
            TokenKind::Number(s) if s.bytes().all(|b| b.is_ascii_digit()) => {
                self.next();
                s.parse::<u64>()
                    .map_err(|_| self.error_at(tok.span, "type parameter out of range"))
            }
            _ => Err(self.error_at(tok.span, "expected integer type parameter")),
        }
    }

    fn parse_type_i64(&mut self) -> Result<i64, InvalidQuery> {
        let negative = if self.eat(TokenKind::Minus) {
            true
        } else {
            self.eat(TokenKind::Plus);
            false
        };
        let tok = self.peek();
        match tok.kind {
            TokenKind::Number(s) if s.bytes().all(|b| b.is_ascii_digit()) => {
                self.next();
                if negative {
                    format!("-{s}")
                        .parse::<i64>()
                        .map_err(|_| self.error_at(tok.span, "type scale out of range"))
                } else {
                    s.parse::<i64>()
                        .map_err(|_| self.error_at(tok.span, "type scale out of range"))
                }
            }
            _ => Err(self.error_at(tok.span, "expected integer type scale")),
        }
    }

    // -----------------------------------------------------------------------
    // Pratt expression parser
    // -----------------------------------------------------------------------

    pub(crate) fn parse_expr_bp(&mut self, min_bp: u8) -> Result<Expr, InvalidQuery> {
        self.enter_recursion()?;
        let res = self.parse_expr_bp_inner(min_bp);
        self.leave_recursion();
        res
    }

    fn parse_expr_bp_inner(&mut self, min_bp: u8) -> Result<Expr, InvalidQuery> {
        let lhs = self.parse_primary()?;
        self.parse_infix_loop(lhs, min_bp)
    }

    fn parse_infix_loop(&mut self, mut lhs: Expr, min_bp: u8) -> Result<Expr, InvalidQuery> {
        loop {
            let kind = self.peek_kind();

            // Level 11 (postfix, l_bp = 90): `::type` and `[index]`
            if matches!(kind, TokenKind::DoubleColon | TokenKind::LBracket) {
                if 90 < min_bp {
                    break;
                }
                let span = lhs.span;
                if self.eat(TokenKind::DoubleColon) {
                    let ty = self.parse_sql_type()?;
                    lhs = Expr::new(
                        ExprKind::Cast(Box::new(CastExpr {
                            kind: CastKind::DoubleColon,
                            expr: lhs,
                            ty,
                        })),
                        span,
                    );
                } else {
                    self.next(); // consume `[`
                    let index = self.parse_expr_bp(0)?;
                    self.expect(TokenKind::RBracket)?;
                    lhs = Expr::new(
                        ExprKind::Subscript {
                            expr: Box::new(lhs),
                            index: Box::new(index),
                        },
                        span,
                    );
                }
                continue;
            }

            // Level 4 (l_bp = 40): `IS [NOT] NULL|TRUE|FALSE|UNKNOWN|DISTINCT FROM`
            if kind == TokenKind::Keyword(Keyword::Is) {
                if 40 < min_bp {
                    break;
                }
                lhs = self.parse_is_expr(lhs)?;
                continue;
            }

            // Level 4 (l_bp = 40): `GLOBAL [NOT] IN`
            if kind == TokenKind::Keyword(Keyword::Global) && self.is_global_in_ahead() {
                if 40 < min_bp {
                    break;
                }
                let msg = if self.kind == TextKind::Filter {
                    "GLOBAL IN is not allowed in a filter"
                } else {
                    "GLOBAL IN is not supported"
                };
                return Err(self.error_at(lhs.span, msg));
            }

            // Level 4 (l_bp = 40): `[NOT] IN|BETWEEN|LIKE|ILIKE`
            if self.is_predicate_ahead() {
                if 40 < min_bp {
                    break;
                }
                lhs = self.parse_predicate_expr(lhs)?;
                continue;
            }

            // Standard binary infix operators
            let Some((op, l_bp, r_bp)) = infix_bp(kind) else {
                break;
            };
            if l_bp < min_bp {
                break;
            }
            self.next();
            let right = self.parse_expr_bp(r_bp)?;
            let span = lhs.span;
            lhs = Expr::new(
                ExprKind::Binary {
                    left: Box::new(lhs),
                    op,
                    right: Box::new(right),
                },
                span,
            );
        }

        Ok(lhs)
    }

    fn is_global_in_ahead(&self) -> bool {
        match self.peek_nth(1).kind {
            TokenKind::Keyword(Keyword::In) => true,
            TokenKind::Keyword(Keyword::Not) => {
                self.peek_nth(2).kind == TokenKind::Keyword(Keyword::In)
            }
            _ => false,
        }
    }

    fn is_predicate_ahead(&self) -> bool {
        match self.peek_kind() {
            TokenKind::Keyword(Keyword::In | Keyword::Between | Keyword::Like | Keyword::ILike) => {
                true
            }
            TokenKind::Keyword(Keyword::Not) => matches!(
                self.peek_nth(1).kind,
                TokenKind::Keyword(Keyword::In | Keyword::Between | Keyword::Like | Keyword::ILike)
            ),
            _ => false,
        }
    }

    fn parse_is_expr(&mut self, lhs: Expr) -> Result<Expr, InvalidQuery> {
        let span = lhs.span;
        self.next(); // consume `IS`
        let negated = self.eat_kw(Keyword::Not);
        let tok = self.peek();
        match tok.kind {
            TokenKind::Keyword(Keyword::Null) => {
                self.next();
                Ok(Expr::new(
                    ExprKind::IsTest {
                        expr: Box::new(lhs),
                        test: IsTestKind::Null,
                        negated,
                    },
                    span,
                ))
            }
            TokenKind::Keyword(Keyword::True) => {
                self.next();
                Ok(Expr::new(
                    ExprKind::IsTest {
                        expr: Box::new(lhs),
                        test: IsTestKind::True,
                        negated,
                    },
                    span,
                ))
            }
            TokenKind::Keyword(Keyword::False) => {
                self.next();
                Ok(Expr::new(
                    ExprKind::IsTest {
                        expr: Box::new(lhs),
                        test: IsTestKind::False,
                        negated,
                    },
                    span,
                ))
            }
            TokenKind::Keyword(Keyword::Unknown) => {
                self.next();
                Ok(Expr::new(
                    ExprKind::IsTest {
                        expr: Box::new(lhs),
                        test: IsTestKind::Unknown,
                        negated,
                    },
                    span,
                ))
            }
            TokenKind::Keyword(Keyword::Distinct) => {
                self.next();
                self.expect_kw(Keyword::From)?;
                let right = self.parse_expr_bp(41)?;
                Ok(Expr::new(
                    ExprKind::IsDistinctFrom {
                        left: Box::new(lhs),
                        right: Box::new(right),
                        negated,
                    },
                    span,
                ))
            }
            _ => Err(self.error_at(
                tok.span,
                "expected NULL, TRUE, FALSE, UNKNOWN, or DISTINCT FROM after IS",
            )),
        }
    }

    fn parse_predicate_expr(&mut self, lhs: Expr) -> Result<Expr, InvalidQuery> {
        let span = lhs.span;
        let negated = self.eat_kw(Keyword::Not);
        match self.peek_kind() {
            TokenKind::Keyword(Keyword::In) => {
                self.next();
                if self.peek_kind() != TokenKind::LParen {
                    return Err(self.error_at(self.peek().span, "expected `(` after IN"));
                }
                if self.is_direct_query_start() {
                    let subquery = self.parse_subquery_after_lparen(span)?;
                    return Ok(Expr::new(
                        ExprKind::InSubquery(Box::new(InSubqueryExpr {
                            expr: lhs,
                            negated,
                            subquery: Box::new(subquery),
                        })),
                        span,
                    ));
                }
                self.next(); // consume `(`
                if self.eat(TokenKind::RParen) {
                    return Ok(Expr::new(
                        ExprKind::InList(Box::new(InListExpr {
                            expr: lhs,
                            negated,
                            list: Vec::new(),
                        })),
                        span,
                    ));
                }
                let first = self.parse_expr_bp(0)?;
                if let Some(tail_fn) = self.parse_query_tail_fn
                    && is_paren_subquery(&first)
                {
                    let continues_tail = matches!(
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
                    if continues_tail || self.eat(TokenKind::RParen) {
                        let Ok(subq) = unwrap_paren_subquery(first) else {
                            return Err(self.error_at(span, "expected subquery"));
                        };
                        let subquery = if continues_tail {
                            let full_q = tail_fn(self, *subq)?;
                            self.expect(TokenKind::RParen)?;
                            Box::new(full_q)
                        } else {
                            subq
                        };
                        return Ok(Expr::new(
                            ExprKind::InSubquery(Box::new(InSubqueryExpr {
                                expr: lhs,
                                negated,
                                subquery,
                            })),
                            span,
                        ));
                    }
                }
                let mut list = vec![first];
                while self.eat(TokenKind::Comma) {
                    list.push(self.parse_expr_bp(0)?);
                }
                self.expect(TokenKind::RParen)?;
                Ok(Expr::new(
                    ExprKind::InList(Box::new(InListExpr {
                        expr: lhs,
                        negated,
                        list,
                    })),
                    span,
                ))
            }
            TokenKind::Keyword(Keyword::Between) => {
                self.next();
                let low = self.parse_expr_bp(41)?;
                self.expect_kw(Keyword::And)?;
                let high = self.parse_expr_bp(41)?;
                Ok(Expr::new(
                    ExprKind::Between(Box::new(BetweenExpr {
                        expr: lhs,
                        negated,
                        low,
                        high,
                    })),
                    span,
                ))
            }
            TokenKind::Keyword(kw @ (Keyword::Like | Keyword::ILike)) => {
                self.next();
                let case_insensitive = kw == Keyword::ILike;
                if matches!(
                    self.peek_kind(),
                    TokenKind::Keyword(Keyword::Any | Keyword::Some | Keyword::All)
                ) {
                    let op_name = if case_insensitive {
                        "ILIKE ANY"
                    } else {
                        "LIKE ANY"
                    };
                    let msg = if self.kind == TextKind::Filter {
                        format!("{op_name} is not allowed in a filter")
                    } else {
                        format!("{op_name} is not supported")
                    };
                    return Err(self.error_at(span, msg));
                }
                let pattern = self.parse_expr_bp(41)?;
                let escape = if self.eat_kw(Keyword::Escape) {
                    Some(self.parse_expr_bp(41)?)
                } else {
                    None
                };
                Ok(Expr::new(
                    ExprKind::Like(Box::new(LikeExpr {
                        expr: lhs,
                        negated,
                        case_insensitive,
                        pattern,
                        escape,
                    })),
                    span,
                ))
            }
            _ => Err(self.error_at(self.peek().span, "expected IN, BETWEEN, LIKE, or ILIKE")),
        }
    }

    fn parse_subquery_after_lparen(&mut self, err_span: Span) -> Result<Query, InvalidQuery> {
        if self.kind == TextKind::Filter {
            return Err(self.error_at(err_span, "a subquery is not allowed in a filter"));
        }
        let Some(parse_query) = self.parse_query_fn else {
            return Err(self.error_at(err_span, "subqueries are not supported in this context"));
        };
        self.next(); // consume `(`
        let q = parse_query(self)?;
        self.expect(TokenKind::RParen)?;
        Ok(q)
    }

    fn parse_primary(&mut self) -> Result<Expr, InvalidQuery> {
        let tok = self.peek();
        let span = tok.span;
        match tok.kind {
            TokenKind::Number(s) => {
                self.next();
                Ok(Expr::new(
                    ExprKind::Literal(Literal::Number(s.to_owned())),
                    span,
                ))
            }
            TokenKind::String(raw) => {
                self.next();
                Ok(Expr::new(
                    ExprKind::Literal(Literal::String(unescape_single_quoted(raw))),
                    span,
                ))
            }
            TokenKind::HexString(raw) => {
                self.next();
                Ok(Expr::new(
                    ExprKind::Literal(Literal::HexString(raw.to_owned())),
                    span,
                ))
            }
            TokenKind::Keyword(Keyword::True) => {
                self.next();
                Ok(Expr::new(ExprKind::Literal(Literal::Bool(true)), span))
            }
            TokenKind::Keyword(Keyword::False) => {
                self.next();
                Ok(Expr::new(ExprKind::Literal(Literal::Bool(false)), span))
            }
            TokenKind::Keyword(Keyword::Null) => {
                self.next();
                Ok(Expr::new(ExprKind::Literal(Literal::Null), span))
            }
            TokenKind::Param {
                name,
                ty,
                ty_span,
                index,
            } => {
                self.next();
                if self.kind == TextKind::Filter {
                    return Err(self.error_at(span, "a placeholder is not allowed in a filter"));
                }
                Ok(Expr::new(
                    ExprKind::Param(Box::new(ParamExpr {
                        name: name.to_owned(),
                        ty_name: ty.to_owned(),
                        ty_span,
                        index,
                    })),
                    span,
                ))
            }
            TokenKind::RawPlaceholder => {
                self.next();
                let msg = if self.kind == TextKind::Filter {
                    "a placeholder is not allowed in a filter"
                } else {
                    "write parameters as {name:Type}"
                };
                Err(self.error_at(span, msg))
            }
            TokenKind::Keyword(Keyword::Not) => {
                self.next();
                if self.peek_kind() == TokenKind::Keyword(Keyword::Exists)
                    && self.peek_nth(1).kind == TokenKind::LParen
                {
                    self.next(); // consume `EXISTS`
                    let subquery = self.parse_subquery_after_lparen(span)?;
                    return Ok(Expr::new(
                        ExprKind::Exists {
                            subquery: Box::new(subquery),
                            negated: true,
                        },
                        span,
                    ));
                }
                let inner = self.parse_expr_bp(30)?;
                Ok(Expr::new(
                    ExprKind::Unary {
                        op: AstUnaryOp::Not,
                        expr: Box::new(inner),
                    },
                    span,
                ))
            }
            TokenKind::Plus => {
                self.next();
                let inner = self.parse_expr_bp(80)?;
                Ok(Expr::new(
                    ExprKind::Unary {
                        op: AstUnaryOp::Plus,
                        expr: Box::new(inner),
                    },
                    span,
                ))
            }
            TokenKind::Minus => {
                self.next();
                let inner = self.parse_expr_bp(80)?;
                Ok(Expr::new(
                    ExprKind::Unary {
                        op: AstUnaryOp::Minus,
                        expr: Box::new(inner),
                    },
                    span,
                ))
            }
            TokenKind::LParen => {
                if self.is_direct_query_start() {
                    let subquery = self.parse_subquery_after_lparen(span)?;
                    return Ok(Expr::new(ExprKind::Subquery(Box::new(subquery)), span));
                }
                self.next(); // consume `(`
                let inner = self.parse_expr_bp(0)?;
                self.expect(TokenKind::RParen)?;
                Ok(Expr::new(ExprKind::Paren(Box::new(inner)), span))
            }
            TokenKind::LBracket => {
                self.next(); // consume `[`
                self.parse_array_literal(false, span)
            }
            TokenKind::Keyword(Keyword::Array) if self.peek_nth(1).kind == TokenKind::LBracket => {
                self.next(); // consume `ARRAY`
                self.next(); // consume `[`
                self.parse_array_literal(true, span)
            }
            TokenKind::Keyword(Keyword::Case) => self.parse_case_expr(),
            TokenKind::Keyword(Keyword::Cast) => self.parse_cast_expr(CastKind::Cast),
            TokenKind::Keyword(Keyword::TryCast) => self.parse_cast_expr(CastKind::TryCast),
            TokenKind::Keyword(Keyword::SafeCast) => self.parse_cast_expr(CastKind::SafeCast),
            TokenKind::Keyword(Keyword::Exists) => {
                self.next(); // consume `EXISTS`
                if self.peek_kind() != TokenKind::LParen {
                    return Err(self.error_at(self.peek().span, "expected `(` after EXISTS"));
                }
                let subquery = self.parse_subquery_after_lparen(span)?;
                Ok(Expr::new(
                    ExprKind::Exists {
                        subquery: Box::new(subquery),
                        negated: false,
                    },
                    span,
                ))
            }
            TokenKind::Keyword(Keyword::Interval) => self.parse_interval_or_ident(),
            TokenKind::Keyword(Keyword::Date | Keyword::Timestamp | Keyword::Timestamptz) => {
                let saved_pos = self.pos;
                if let Ok(ty) = self.parse_sql_type()
                    && let TokenKind::String(raw) = self.peek_kind()
                {
                    self.next();
                    return Ok(Expr::new(
                        ExprKind::TypedString(Box::new(TypedStringExpr {
                            ty,
                            value: unescape_single_quoted(raw),
                        })),
                        span,
                    ));
                }
                self.pos = saved_pos;
                self.parse_ident_or_call()
            }
            TokenKind::Keyword(Keyword::Extract) if self.peek_nth(1).kind == TokenKind::LParen => {
                self.parse_extract_expr()
            }
            TokenKind::Keyword(Keyword::Substring)
                if self.peek_nth(1).kind == TokenKind::LParen =>
            {
                self.parse_substring_expr()
            }
            TokenKind::Keyword(Keyword::Trim) if self.peek_nth(1).kind == TokenKind::LParen => {
                self.parse_trim_expr()
            }
            TokenKind::Keyword(Keyword::Position) if self.peek_nth(1).kind == TokenKind::LParen => {
                self.parse_position_expr()
            }
            TokenKind::Keyword(kw @ (Keyword::Ceil | Keyword::Floor))
                if self.peek_nth(1).kind == TokenKind::LParen =>
            {
                self.parse_ceil_floor_expr(kw)
            }
            TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => self.parse_ident_or_call(),
            TokenKind::Keyword(kw) if !kw.is_reserved() => self.parse_ident_or_call(),
            TokenKind::Eof => Err(self.error_at(span, "unexpected end of input")),
            _ => Err(self.error_at(span, "expected expression")),
        }
    }

    fn parse_array_literal(&mut self, named: bool, span: Span) -> Result<Expr, InvalidQuery> {
        let mut elements = Vec::new();
        if !self.eat(TokenKind::RBracket) {
            loop {
                elements.push(self.parse_expr_bp(0)?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::RBracket)?;
        }
        Ok(Expr::new(ExprKind::Array { elements, named }, span))
    }

    fn parse_case_expr(&mut self) -> Result<Expr, InvalidQuery> {
        let span = self.next().span; // consume `CASE`
        let operand = if self.peek_kind() != TokenKind::Keyword(Keyword::When) {
            Some(self.parse_expr_bp(0)?)
        } else {
            None
        };
        let mut whens = Vec::new();
        while self.eat_kw(Keyword::When) {
            let condition = self.parse_expr_bp(0)?;
            self.expect_kw(Keyword::Then)?;
            let result = self.parse_expr_bp(0)?;
            whens.push(CaseWhen { condition, result });
        }
        if whens.is_empty() {
            return Err(self.error_at(self.peek().span, "expected WHEN in CASE expression"));
        }
        let else_result = if self.eat_kw(Keyword::Else) {
            Some(self.parse_expr_bp(0)?)
        } else {
            None
        };
        self.expect_kw(Keyword::End)?;
        Ok(Expr::new(
            ExprKind::Case(Box::new(CaseExpr {
                operand,
                whens,
                else_result,
            })),
            span,
        ))
    }

    fn parse_cast_expr(&mut self, kind: CastKind) -> Result<Expr, InvalidQuery> {
        let span = self.next().span; // consume `CAST` / `TRY_CAST` / `SAFE_CAST`
        self.expect(TokenKind::LParen)?;
        let expr = self.parse_expr_bp(0)?;
        self.expect_kw(Keyword::As)?;
        let ty = self.parse_sql_type()?;
        if self.peek_kind() == TokenKind::Keyword(Keyword::Format) {
            let msg = if self.kind == TextKind::Filter {
                "a cast format is not allowed in a filter"
            } else {
                "CAST ... FORMAT is not supported"
            };
            return Err(self.error_at(span, msg));
        }
        self.expect(TokenKind::RParen)?;
        Ok(Expr::new(
            ExprKind::Cast(Box::new(CastExpr { kind, expr, ty })),
            span,
        ))
    }

    fn parse_interval_or_ident(&mut self) -> Result<Expr, InvalidQuery> {
        let span = self.peek().span;
        let next1 = self.peek_nth(1).kind;
        let next2 = self.peek_nth(2).kind;

        let is_signed_number = matches!(next1, TokenKind::Number(_))
            || (matches!(next1, TokenKind::Plus | TokenKind::Minus)
                && matches!(next2, TokenKind::Number(_)));
        let is_string = matches!(next1, TokenKind::String(_));

        if !is_string && !is_signed_number {
            if self.kind == TextKind::Filter && is_filter_interval_expr_start(next1) {
                return Err(self.error_at(span, "interval values must be string literals"));
            }
            return self.parse_ident_or_call();
        }

        self.next(); // consume `INTERVAL`
        let value = match self.peek_kind() {
            TokenKind::String(raw) => {
                self.next();
                IntervalValue::String(unescape_single_quoted(raw))
            }
            TokenKind::Number(s) => {
                self.next();
                if self.kind == TextKind::Filter {
                    return Err(self.error_at(span, "interval values must be string literals"));
                }
                IntervalValue::SignedNumber {
                    text: s.to_owned(),
                    negative: false,
                }
            }
            TokenKind::Plus => {
                self.next();
                let TokenKind::Number(s) = self.peek_kind() else {
                    return Err(self.error_at(span, "expected numeric interval value"));
                };
                self.next();
                if self.kind == TextKind::Filter {
                    return Err(self.error_at(span, "interval values must be string literals"));
                }
                IntervalValue::SignedNumber {
                    text: s.to_owned(),
                    negative: false,
                }
            }
            TokenKind::Minus => {
                self.next();
                let TokenKind::Number(s) = self.peek_kind() else {
                    return Err(self.error_at(span, "expected numeric interval value"));
                };
                self.next();
                if self.kind == TextKind::Filter {
                    return Err(self.error_at(span, "interval values must be string literals"));
                }
                IntervalValue::SignedNumber {
                    text: s.to_owned(),
                    negative: true,
                }
            }
            _ => return Err(self.error_at(span, "expected interval value")),
        };

        let unit = if let TokenKind::Ident(word) = self.peek_kind()
            && is_interval_unit(word)
        {
            self.next();
            Some(word.to_ascii_uppercase())
        } else {
            None
        };

        if self.peek_kind() == TokenKind::Keyword(Keyword::To)
            && matches!(self.peek_nth(1).kind, TokenKind::Ident(word) if is_interval_unit(word))
        {
            return Err(self.error_at(
                span,
                "compound interval qualifiers (TO ...) are not supported",
            ));
        }

        Ok(Expr::new(
            ExprKind::Interval(Box::new(IntervalExpr { value, unit })),
            span,
        ))
    }

    fn should_finish_as_function_call(&self) -> bool {
        matches!(
            self.peek_kind(),
            TokenKind::RParen
                | TokenKind::Star
                | TokenKind::Keyword(Keyword::Distinct | Keyword::All)
        ) || self.is_named_arg_ahead()
    }

    fn parse_extract_expr(&mut self) -> Result<Expr, InvalidQuery> {
        let tok = self.next(); // consume `EXTRACT`
        let span = tok.span;
        self.next(); // consume `(`

        let saved_pos = self.pos;
        if let Ok(field_ident) = self.parse_ident()
            && self.eat_kw(Keyword::From)
        {
            let expr = self.parse_expr_bp(0)?;
            self.expect(TokenKind::RParen)?;
            let field = if field_ident.quoted {
                field_ident.value
            } else {
                field_ident.value.to_ascii_uppercase()
            };
            return Ok(Expr::new(
                ExprKind::Extract {
                    field,
                    expr: Box::new(expr),
                },
                span,
            ));
        }

        self.pos = saved_pos;
        let name = vec![Ident {
            value: Keyword::Extract.as_str().to_owned(),
            quoted: false,
            span,
        }];
        self.finish_function_call(name, span)
    }

    fn parse_substring_expr(&mut self) -> Result<Expr, InvalidQuery> {
        let span = self.next().span; // consume `SUBSTRING`
        self.next(); // consume `(`

        if self.should_finish_as_function_call() {
            let name = vec![Ident {
                value: Keyword::Substring.as_str().to_owned(),
                quoted: false,
                span,
            }];
            return self.finish_function_call(name, span);
        }

        let first = self.parse_expr_bp(0)?;
        if self.eat_kw(Keyword::From) {
            let from = self.parse_expr_bp(0)?;
            let for_len = if self.eat_kw(Keyword::For) {
                Some(self.parse_expr_bp(0)?)
            } else {
                None
            };
            self.expect(TokenKind::RParen)?;
            return Ok(Expr::new(
                ExprKind::Substring(Box::new(SubstringExpr {
                    expr: first,
                    from,
                    for_len,
                })),
                span,
            ));
        }

        let name = vec![Ident {
            value: Keyword::Substring.as_str().to_owned(),
            quoted: false,
            span,
        }];
        self.finish_function_call_with_first_arg(name, FunctionArg::Expr(first), span)
    }

    fn parse_trim_expr(&mut self) -> Result<Expr, InvalidQuery> {
        let span = self.next().span; // consume `TRIM`
        self.next(); // consume `(`

        let trim_kind = match self.peek_kind() {
            TokenKind::Keyword(Keyword::Leading)
                if !matches!(self.peek_nth(1).kind, TokenKind::RParen | TokenKind::Comma) =>
            {
                self.next();
                Some(TrimKind::Leading)
            }
            TokenKind::Keyword(Keyword::Trailing)
                if !matches!(self.peek_nth(1).kind, TokenKind::RParen | TokenKind::Comma) =>
            {
                self.next();
                Some(TrimKind::Trailing)
            }
            TokenKind::Keyword(Keyword::Both)
                if !matches!(self.peek_nth(1).kind, TokenKind::RParen | TokenKind::Comma) =>
            {
                self.next();
                Some(TrimKind::Both)
            }
            _ => None,
        };

        if let Some(kind) = trim_kind {
            let chars = if self.peek_kind() != TokenKind::Keyword(Keyword::From) {
                Some(self.parse_expr_bp(0)?)
            } else {
                None
            };
            self.expect_kw(Keyword::From)?;
            let expr = self.parse_expr_bp(0)?;
            self.expect(TokenKind::RParen)?;
            return Ok(Expr::new(
                ExprKind::Trim(Box::new(TrimExpr { expr, kind, chars })),
                span,
            ));
        }

        if self.eat_kw(Keyword::From) {
            let expr = self.parse_expr_bp(0)?;
            self.expect(TokenKind::RParen)?;
            return Ok(Expr::new(
                ExprKind::Trim(Box::new(TrimExpr {
                    expr,
                    kind: TrimKind::Both,
                    chars: None,
                })),
                span,
            ));
        }

        let first = self.parse_expr_bp(0)?;
        if self.eat_kw(Keyword::From) {
            let expr = self.parse_expr_bp(0)?;
            self.expect(TokenKind::RParen)?;
            return Ok(Expr::new(
                ExprKind::Trim(Box::new(TrimExpr {
                    expr,
                    kind: TrimKind::Both,
                    chars: Some(first),
                })),
                span,
            ));
        }
        if self.eat(TokenKind::Comma) {
            let chars = self.parse_expr_bp(0)?;
            if self.peek_kind() == TokenKind::Comma {
                return Err(self.error_at(span, "TRIM accepts at most one characters argument"));
            }
            self.expect(TokenKind::RParen)?;
            return Ok(Expr::new(
                ExprKind::Trim(Box::new(TrimExpr {
                    expr: first,
                    kind: TrimKind::Both,
                    chars: Some(chars),
                })),
                span,
            ));
        }
        self.expect(TokenKind::RParen)?;
        Ok(Expr::new(
            ExprKind::Trim(Box::new(TrimExpr {
                expr: first,
                kind: TrimKind::Both,
                chars: None,
            })),
            span,
        ))
    }

    fn parse_position_expr(&mut self) -> Result<Expr, InvalidQuery> {
        let span = self.next().span; // consume `POSITION`
        self.next(); // consume `(`

        if self.should_finish_as_function_call() {
            let name = vec![Ident {
                value: Keyword::Position.as_str().to_owned(),
                quoted: false,
                span,
            }];
            return self.finish_function_call(name, span);
        }

        // Parse needle strictly above `IN` (l_bp = 40) so `POSITION('a' || 'b' IN name)`
        // does not treat `IN` as an `InList` infix operator.
        let first = self.parse_expr_bp(41)?;
        if self.eat_kw(Keyword::In) {
            let haystack = self.parse_expr_bp(0)?;
            self.expect(TokenKind::RParen)?;
            return Ok(Expr::new(
                ExprKind::Position {
                    needle: Box::new(first),
                    haystack: Box::new(haystack),
                },
                span,
            ));
        }

        let first = if !matches!(self.peek_kind(), TokenKind::Comma | TokenKind::RParen) {
            self.parse_infix_loop(first, 0)?
        } else {
            first
        };

        let name = vec![Ident {
            value: Keyword::Position.as_str().to_owned(),
            quoted: false,
            span,
        }];
        self.finish_function_call_with_first_arg(name, FunctionArg::Expr(first), span)
    }

    fn parse_ceil_floor_expr(&mut self, kw: Keyword) -> Result<Expr, InvalidQuery> {
        let span = self.next().span; // consume `CEIL` / `FLOOR`
        self.next(); // consume `(`

        let fn_name = match kw {
            Keyword::Ceil => "ceil",
            _ => "floor",
        };
        let name = vec![Ident {
            value: fn_name.to_owned(),
            quoted: false,
            span,
        }];

        if self.should_finish_as_function_call() {
            return self.finish_function_call(name, span);
        }

        let first = self.parse_expr_bp(0)?;
        if self.peek_kind() == TokenKind::Keyword(Keyword::To) {
            let msg = match kw {
                Keyword::Ceil => "CEIL with unit or scale is not supported",
                _ => "FLOOR with unit or scale is not supported",
            };
            return Err(self.error_at(span, msg));
        }

        self.finish_function_call_with_first_arg(name, FunctionArg::Expr(first), span)
    }

    fn parse_ident_or_call(&mut self) -> Result<Expr, InvalidQuery> {
        let first = self.parse_ident()?;
        let span = first.span;
        let mut parts = vec![first];
        while self.eat(TokenKind::Dot) {
            parts.push(self.parse_ident()?);
        }
        if self.eat(TokenKind::LParen) {
            return self.finish_function_call(parts, span);
        }
        let kind = match <[Ident; 1]>::try_from(parts) {
            Ok([only]) => ExprKind::Ident(only),
            Err(many) => ExprKind::QualifiedIdent(many),
        };
        Ok(Expr::new(kind, span))
    }

    fn finish_function_call(&mut self, name: Vec<Ident>, span: Span) -> Result<Expr, InvalidQuery> {
        let duplicate_treatment = if self.eat_kw(Keyword::Distinct) {
            Some(DuplicateTreatment::Distinct)
        } else if self.eat_kw(Keyword::All) {
            Some(DuplicateTreatment::All)
        } else {
            None
        };

        let mut args = Vec::new();
        if !self.eat(TokenKind::RParen) {
            loop {
                args.push(self.parse_function_arg(span)?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::RParen)?;
        }

        self.finish_function_clauses(name, args, duplicate_treatment, span)
    }

    fn finish_function_call_with_first_arg(
        &mut self,
        name: Vec<Ident>,
        first: FunctionArg,
        span: Span,
    ) -> Result<Expr, InvalidQuery> {
        let mut args = vec![first];
        while self.eat(TokenKind::Comma) {
            args.push(self.parse_function_arg(span)?);
        }
        self.expect(TokenKind::RParen)?;
        self.finish_function_clauses(name, args, None, span)
    }

    fn parse_function_arg(&mut self, fn_span: Span) -> Result<FunctionArg, InvalidQuery> {
        if self.is_named_arg_ahead() {
            let msg = if self.kind == TextKind::Filter {
                "a named argument is not allowed in a filter"
            } else {
                "named function arguments are not supported"
            };
            return Err(self.error_at(fn_span, msg));
        }
        if self.peek_kind() == TokenKind::Star {
            let star = self.next();
            Ok(FunctionArg::Wildcard(star.span))
        } else {
            Ok(FunctionArg::Expr(self.parse_expr_bp(0)?))
        }
    }

    fn is_named_arg_ahead(&self) -> bool {
        can_start_ident(&self.peek_kind()) && self.peek_nth(1).kind == TokenKind::FatArrow
    }

    fn finish_function_clauses(
        &mut self,
        name: Vec<Ident>,
        args: Vec<FunctionArg>,
        duplicate_treatment: Option<DuplicateTreatment>,
        span: Span,
    ) -> Result<Expr, InvalidQuery> {
        let mut within_group = Vec::new();
        if self.peek_kind() == TokenKind::Keyword(Keyword::Within)
            && self.peek_nth(1).kind == TokenKind::Keyword(Keyword::Group)
        {
            self.next(); // `WITHIN`
            self.next(); // `GROUP`
            self.expect(TokenKind::LParen)?;
            self.expect_kw(Keyword::Order)?;
            self.expect_kw(Keyword::By)?;
            loop {
                within_group.push(self.parse_order_by_item()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::RParen)?;
        }

        let filter = if self.peek_kind() == TokenKind::Keyword(Keyword::Filter)
            && self.peek_nth(1).kind == TokenKind::LParen
        {
            self.next(); // `FILTER`
            self.next(); // `(`
            self.expect_kw(Keyword::Where)?;
            let pred = self.parse_expr_bp(0)?;
            self.expect(TokenKind::RParen)?;
            Some(Box::new(pred))
        } else {
            None
        };

        let over = if self.peek_kind() == TokenKind::Keyword(Keyword::Over)
            && (self.peek_nth(1).kind == TokenKind::LParen
                || can_start_ident(&self.peek_nth(1).kind))
        {
            self.next(); // `OVER`
            if self.eat(TokenKind::LParen) {
                let spec = self.parse_window_spec()?;
                self.expect(TokenKind::RParen)?;
                Some(WindowType::Spec(spec))
            } else {
                Some(WindowType::Named(self.parse_ident()?))
            }
        } else {
            None
        };

        Ok(Expr::new(
            ExprKind::Function(Box::new(FunctionCall {
                name,
                args,
                duplicate_treatment,
                within_group,
                filter,
                over,
            })),
            span,
        ))
    }

    // -----------------------------------------------------------------------
    // ORDER BY items and WINDOW specifications
    // -----------------------------------------------------------------------

    pub(crate) fn parse_order_by_item(&mut self) -> Result<OrderByExpr, InvalidQuery> {
        let expr = self.parse_expr_bp(0)?;
        let span = expr.span;

        if self.peek_kind() == TokenKind::Keyword(Keyword::Using) {
            return Err(self.error_at(self.peek().span, "ORDER BY ... USING is not supported"));
        }

        let asc = if self.eat_kw(Keyword::Asc) {
            Some(true)
        } else if self.eat_kw(Keyword::Desc) {
            Some(false)
        } else {
            None
        };

        if matches!(
            self.peek_kind(),
            TokenKind::Keyword(Keyword::Asc | Keyword::Desc)
        ) {
            return Err(self.error_at(self.peek().span, "duplicate sort direction in ORDER BY"));
        }

        let nulls_first = if self.eat_kw(Keyword::Nulls) {
            if self.eat_kw(Keyword::First) {
                Some(true)
            } else if self.eat_kw(Keyword::Last) {
                Some(false)
            } else {
                return Err(self.error_at(self.peek().span, "expected FIRST or LAST after NULLS"));
            }
        } else {
            None
        };

        if self.peek_kind() == TokenKind::Keyword(Keyword::Nulls) {
            return Err(self.error_at(self.peek().span, "duplicate NULLS ordering in ORDER BY"));
        }
        if matches!(
            self.peek_kind(),
            TokenKind::Keyword(Keyword::Asc | Keyword::Desc)
        ) {
            return Err(self.error_at(
                self.peek().span,
                "sort direction must precede NULLS FIRST/LAST",
            ));
        }

        Ok(OrderByExpr {
            expr,
            asc,
            nulls_first,
            span,
        })
    }

    pub(crate) fn parse_window_spec(&mut self) -> Result<WindowSpec, InvalidQuery> {
        let span = self.peek().span;

        let base_window = if !matches!(
            self.peek_kind(),
            TokenKind::RParen
                | TokenKind::Keyword(
                    Keyword::Partition
                        | Keyword::Order
                        | Keyword::Rows
                        | Keyword::Range
                        | Keyword::Groups
                )
        ) && can_start_ident(&self.peek_kind())
        {
            Some(self.parse_ident()?)
        } else {
            None
        };

        let mut partition_by = Vec::new();
        if self.eat_kw(Keyword::Partition) {
            self.expect_kw(Keyword::By)?;
            loop {
                partition_by.push(self.parse_expr_bp(0)?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
        }

        let mut order_by = Vec::new();
        if self.eat_kw(Keyword::Order) {
            self.expect_kw(Keyword::By)?;
            loop {
                order_by.push(self.parse_order_by_item()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
        }

        let frame = match self.peek_kind() {
            TokenKind::Keyword(Keyword::Groups) => {
                return Err(
                    self.error_at(self.peek().span, "GROUPS window frames are not supported")
                );
            }
            TokenKind::Keyword(kw @ (Keyword::Rows | Keyword::Range)) => {
                let frame_tok = self.next();
                let units = if kw == Keyword::Rows {
                    WindowFrameUnits::Rows
                } else {
                    WindowFrameUnits::Range
                };
                let (start_bound, end_bound) = if self.eat_kw(Keyword::Between) {
                    let start = self.parse_window_frame_bound()?;
                    self.expect_kw(Keyword::And)?;
                    let end = self.parse_window_frame_bound()?;
                    (start, Some(end))
                } else {
                    (self.parse_window_frame_bound()?, None)
                };

                if units == WindowFrameUnits::Range {
                    let allowed = matches!(
                        (&start_bound, &end_bound),
                        (
                            WindowFrameBound::Preceding(None),
                            None | Some(
                                WindowFrameBound::CurrentRow | WindowFrameBound::Following(None)
                            )
                        )
                    );
                    if !allowed {
                        return Err(self.error_at(
                            frame_tok.span,
                            "non-row RANGE window frames are not supported; use ROWS BETWEEN instead",
                        ));
                    }
                }

                Some(WindowFrame {
                    units,
                    start_bound,
                    end_bound,
                    span: frame_tok.span,
                })
            }
            _ => None,
        };

        Ok(WindowSpec {
            base_window,
            partition_by,
            order_by,
            frame,
            span,
        })
    }

    fn parse_window_frame_bound(&mut self) -> Result<WindowFrameBound, InvalidQuery> {
        if self.eat_kw(Keyword::Current) {
            self.expect_kw(Keyword::Row)?;
            return Ok(WindowFrameBound::CurrentRow);
        }
        if self.eat_kw(Keyword::Unbounded) {
            if self.eat_kw(Keyword::Preceding) {
                return Ok(WindowFrameBound::Preceding(None));
            }
            if self.eat_kw(Keyword::Following) {
                return Ok(WindowFrameBound::Following(None));
            }
            return Err(self.error_at(
                self.peek().span,
                "expected PRECEDING or FOLLOWING after UNBOUNDED",
            ));
        }
        let expr = self.parse_expr_bp(0)?;
        if self.eat_kw(Keyword::Preceding) {
            Ok(WindowFrameBound::Preceding(Some(Box::new(expr))))
        } else if self.eat_kw(Keyword::Following) {
            Ok(WindowFrameBound::Following(Some(Box::new(expr))))
        } else {
            Err(self.error_at(
                self.peek().span,
                "expected PRECEDING or FOLLOWING in window frame bound",
            ))
        }
    }
}

fn is_paren_subquery(mut expr: &Expr) -> bool {
    while let ExprKind::Paren(inner) = &expr.kind {
        expr = inner;
    }
    matches!(expr.kind, ExprKind::Subquery(_))
}

fn unwrap_paren_subquery(mut expr: Expr) -> Result<Box<Query>, Expr> {
    loop {
        let kind = std::mem::replace(&mut expr.kind, ExprKind::Literal(Literal::Null));
        match kind {
            ExprKind::Paren(inner) => expr = *inner,
            ExprKind::Subquery(subq) => return Ok(subq),
            other => {
                expr.kind = other;
                return Err(expr);
            }
        }
    }
}

fn infix_bp(kind: TokenKind<'_>) -> Option<(AstBinaryOp, u8, u8)> {
    Some(match kind {
        TokenKind::Keyword(Keyword::Or) => (AstBinaryOp::Or, 10, 11),
        TokenKind::Keyword(Keyword::And) => (AstBinaryOp::And, 20, 21),
        TokenKind::Eq => (AstBinaryOp::Eq, 40, 41),
        TokenKind::NotEq => (AstBinaryOp::NotEq, 40, 41),
        TokenKind::Lt => (AstBinaryOp::Lt, 40, 41),
        TokenKind::LtEq => (AstBinaryOp::LtEq, 40, 41),
        TokenKind::Gt => (AstBinaryOp::Gt, 40, 41),
        TokenKind::GtEq => (AstBinaryOp::GtEq, 40, 41),
        TokenKind::AtArrow => (AstBinaryOp::AtArrow, 50, 51),
        TokenKind::Concat => (AstBinaryOp::Concat, 55, 56),
        TokenKind::Plus => (AstBinaryOp::Plus, 60, 61),
        TokenKind::Minus => (AstBinaryOp::Minus, 60, 61),
        TokenKind::Star => (AstBinaryOp::Mul, 70, 71),
        TokenKind::Slash => (AstBinaryOp::Div, 70, 71),
        TokenKind::Percent => (AstBinaryOp::Mod, 70, 71),
        TokenKind::Arrow => (AstBinaryOp::JsonGet, 75, 76),
        TokenKind::LongArrow => (AstBinaryOp::JsonGetText, 75, 76),
        _ => return None,
    })
}

fn can_start_ident(kind: &TokenKind<'_>) -> bool {
    match kind {
        TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => true,
        TokenKind::Keyword(kw) => !kw.is_reserved(),
        _ => false,
    }
}

fn is_filter_interval_expr_start(kind: TokenKind<'_>) -> bool {
    matches!(
        kind,
        TokenKind::Ident(_)
            | TokenKind::QuotedIdent(_)
            | TokenKind::HexString(_)
            | TokenKind::Param { .. }
            | TokenKind::RawPlaceholder
            | TokenKind::LParen
            | TokenKind::Keyword(
                Keyword::True
                    | Keyword::False
                    | Keyword::Null
                    | Keyword::Not
                    | Keyword::Case
                    | Keyword::Cast
                    | Keyword::TryCast
                    | Keyword::SafeCast
                    | Keyword::Exists
                    | Keyword::Interval
                    | Keyword::Array
                    | Keyword::Extract
                    | Keyword::Substring
                    | Keyword::Trim
                    | Keyword::Position
                    | Keyword::Ceil
                    | Keyword::Floor
                    | Keyword::Date
                    | Keyword::Timestamp
                    | Keyword::Timestamptz
            )
    )
}

fn is_interval_unit(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "century"
            | "centuries"
            | "decade"
            | "decades"
            | "year"
            | "years"
            | "month"
            | "months"
            | "week"
            | "weeks"
            | "day"
            | "days"
            | "hour"
            | "hours"
            | "minute"
            | "minutes"
            | "second"
            | "seconds"
            | "millisecond"
            | "milliseconds"
            | "microsecond"
            | "microseconds"
            | "nanosecond"
            | "nanoseconds"
    )
}

fn token_kind_label(kind: TokenKind<'_>) -> &'static str {
    match kind {
        TokenKind::LParen => "`(`",
        TokenKind::RParen => "`)`",
        TokenKind::LBracket => "`[`",
        TokenKind::RBracket => "`]`",
        TokenKind::Comma => "`,`",
        TokenKind::Dot => "`.`",
        TokenKind::Semicolon => "`;`",
        TokenKind::Keyword(kw) => kw.as_str(),
        _ => "token",
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::error::Position;
    use crate::text::SQL_LIMITS;

    use super::*;

    fn sql_expr(text: &str) -> Expr {
        parse_expr(text, &SQL_LIMITS, TextKind::Sql).expect(text)
    }

    fn filter_expr(text: &str) -> Expr {
        parse_filter_expr(text).expect(text)
    }

    fn filter_err(text: &str) -> InvalidQuery {
        parse_filter_expr(text).expect_err(text)
    }

    fn sql_err(text: &str) -> InvalidQuery {
        parse_expr(text, &SQL_LIMITS, TextKind::Sql).expect_err(text)
    }

    fn id_at(name: &str, col: u32) -> Expr {
        let span = Span::new(1, col);
        Expr::new(
            ExprKind::Ident(Ident {
                value: name.to_owned(),
                quoted: false,
                span,
            }),
            span,
        )
    }

    #[test]
    fn precedence_and_associativity_table() {
        let e1 = sql_expr("a OR b AND c = d + e * f");
        assert_eq!(
            e1.kind,
            ExprKind::Binary {
                left: Box::new(id_at("a", 1)),
                op: AstBinaryOp::Or,
                right: Box::new(Expr::new(
                    ExprKind::Binary {
                        left: Box::new(id_at("b", 6)),
                        op: AstBinaryOp::And,
                        right: Box::new(Expr::new(
                            ExprKind::Binary {
                                left: Box::new(id_at("c", 12)),
                                op: AstBinaryOp::Eq,
                                right: Box::new(Expr::new(
                                    ExprKind::Binary {
                                        left: Box::new(id_at("d", 16)),
                                        op: AstBinaryOp::Plus,
                                        right: Box::new(Expr::new(
                                            ExprKind::Binary {
                                                left: Box::new(id_at("e", 20)),
                                                op: AstBinaryOp::Mul,
                                                right: Box::new(id_at("f", 24)),
                                            },
                                            Span::new(1, 20),
                                        )),
                                    },
                                    Span::new(1, 16),
                                )),
                            },
                            Span::new(1, 12),
                        )),
                    },
                    Span::new(1, 6),
                )),
            }
        );

        let e2 = sql_expr("NOT a = b");
        assert!(matches!(
            e2.kind,
            ExprKind::Unary {
                op: AstUnaryOp::Not,
                ref expr,
            } if matches!(expr.kind, ExprKind::Binary { op: AstBinaryOp::Eq, .. })
        ));

        let e3 = sql_expr("obj ->> 'k' || '_x'");
        assert!(matches!(
            e3.kind,
            ExprKind::Binary {
                ref left,
                op: AstBinaryOp::Concat,
                ..
            } if matches!(left.kind, ExprKind::Binary { op: AstBinaryOp::JsonGetText, .. })
        ));

        let e4 = sql_expr("'a' || 1 + 2");
        assert!(matches!(
            e4.kind,
            ExprKind::Binary {
                op: AstBinaryOp::Concat,
                ref right,
                ..
            } if matches!(right.kind, ExprKind::Binary { op: AstBinaryOp::Plus, .. })
        ));

        let e5 = sql_expr("obj -> -1");
        assert!(matches!(
            e5.kind,
            ExprKind::Binary {
                op: AstBinaryOp::JsonGet,
                ref right,
                ..
            } if matches!(right.kind, ExprKind::Unary { op: AstUnaryOp::Minus, .. })
        ));

        let e6 = sql_expr("obj -> 'k'::TEXT");
        assert!(matches!(
            e6.kind,
            ExprKind::Binary {
                op: AstBinaryOp::JsonGet,
                ref right,
                ..
            } if matches!(
                right.kind,
                ExprKind::Cast(ref c)
                    if c.kind == CastKind::DoubleColon
                        && matches!(c.ty, SqlType::String { spelling: "TEXT", len: None })
            )
        ));

        let e7 = sql_expr("tags @> ['x'] AND ok");
        assert!(matches!(
            e7.kind,
            ExprKind::Binary {
                ref left,
                op: AstBinaryOp::And,
                ..
            } if matches!(left.kind, ExprKind::Binary { op: AstBinaryOp::AtArrow, .. })
        ));

        let e8 = sql_expr("metadata['k']::BIGINT + 1");
        assert!(matches!(
            e8.kind,
            ExprKind::Binary {
                ref left,
                op: AstBinaryOp::Plus,
                ..
            } if matches!(
                left.kind,
                ExprKind::Cast(ref c)
                    if c.kind == CastKind::DoubleColon
                        && matches!(c.expr.kind, ExprKind::Subscript { .. })
            )
        ));

        let e9 = sql_expr("-a + b");
        assert!(matches!(
            e9.kind,
            ExprKind::Binary {
                ref left,
                op: AstBinaryOp::Plus,
                ..
            } if matches!(left.kind, ExprKind::Unary { op: AstUnaryOp::Minus, .. })
        ));

        let e10 = sql_expr("1 - 2 - 3");
        assert!(matches!(
            e10.kind,
            ExprKind::Binary {
                ref left,
                op: AstBinaryOp::Minus,
                ..
            } if matches!(left.kind, ExprKind::Binary { op: AstBinaryOp::Minus, .. })
        ));
    }

    #[test]
    fn between_in_like_and_is_predicates() {
        let between = sql_expr("x BETWEEN 1 AND 10 AND y = 2");
        assert!(matches!(
            between.kind,
            ExprKind::Binary {
                ref left,
                op: AstBinaryOp::And,
                ref right,
            } if matches!(left.kind, ExprKind::Between(ref b) if !b.negated)
                && matches!(right.kind, ExprKind::Binary { op: AstBinaryOp::Eq, .. })
        ));

        let empty_in = sql_expr("x IN ()");
        assert!(matches!(
            empty_in.kind,
            ExprKind::InList(ref il) if !il.negated && il.list.is_empty()
        ));

        let not_in = sql_expr("x NOT IN (1, 2)");
        assert!(matches!(
            not_in.kind,
            ExprKind::InList(ref il) if il.negated && il.list.len() == 2
        ));

        let like_esc = sql_expr("x LIKE '%a%' ESCAPE '\\'");
        assert!(matches!(
            like_esc.kind,
            ExprKind::Like(ref l)
                if !l.negated
                    && !l.case_insensitive
                    && l.escape.as_ref().is_some_and(|e| matches!(
                        e.kind,
                        ExprKind::Literal(Literal::String(ref s)) if s == "\\"
                    ))
        ));

        let distinct = sql_expr("x IS NOT DISTINCT FROM y");
        assert!(matches!(
            distinct.kind,
            ExprKind::IsDistinctFrom { negated: true, .. }
        ));

        let global_in_filter = filter_err("x GLOBAL IN ('a')");
        assert_eq!(
            global_in_filter.message,
            "GLOBAL IN is not allowed in a filter"
        );
        assert_eq!(
            global_in_filter.position,
            Some(Position { line: 1, column: 1 })
        );

        let global_in_sql = sql_err("x GLOBAL NOT IN ('a')");
        assert_eq!(global_in_sql.message, "GLOBAL IN is not supported");
        assert_eq!(
            global_in_sql.position,
            Some(Position { line: 1, column: 1 })
        );

        let like_any_filter = filter_err("name LIKE ANY ('a%')");
        assert_eq!(
            like_any_filter.message,
            "LIKE ANY is not allowed in a filter"
        );
        assert_eq!(
            like_any_filter.position,
            Some(Position { line: 1, column: 1 })
        );

        let ilike_any_sql = sql_err("name ILIKE ANY ('a%')");
        assert_eq!(ilike_any_sql.message, "ILIKE ANY is not supported");
        assert_eq!(
            ilike_any_sql.position,
            Some(Position { line: 1, column: 1 })
        );
    }

    #[test]
    fn special_sql_forms_both_keyword_and_comma_variants() {
        let ext_kw = sql_expr("EXTRACT(YEAR FROM start_time)");
        assert!(matches!(
            ext_kw.kind,
            ExprKind::Extract { ref field, .. } if field == "YEAR"
        ));
        let ext_fn = sql_expr("extract('year', start_time)");
        assert!(matches!(
            ext_fn.kind,
            ExprKind::Function(ref f)
                if f.name[0].canonical() == "extract" && f.args.len() == 2
        ));

        let sub_kw = sql_expr("SUBSTRING(name FROM 1 FOR 4)");
        assert!(matches!(
            sub_kw.kind,
            ExprKind::Substring(ref s) if s.for_len.is_some()
        ));
        let sub_fn = sql_expr("substring(name, 1, 4)");
        assert!(matches!(
            sub_fn.kind,
            ExprKind::Function(ref f)
                if f.name[0].canonical() == "substring" && f.args.len() == 3
        ));
        assert_eq!(
            sql_err("substring(x => 'a', 1)").message,
            "named function arguments are not supported"
        );
        assert_eq!(
            filter_err("substring(x => 'a', 1)").message,
            "a named argument is not allowed in a filter"
        );

        let trim_from = sql_expr("TRIM(FROM name)");
        assert!(matches!(
            trim_from.kind,
            ExprKind::Trim(ref t)
                if t.kind == TrimKind::Both
                    && t.chars.is_none()
                    && matches!(t.expr.kind, ExprKind::Ident(ref id) if id.canonical() == "name")
        ));
        let trim_leading = sql_expr("TRIM(LEADING 'x' FROM name)");
        assert!(matches!(
            trim_leading.kind,
            ExprKind::Trim(ref t) if t.kind == TrimKind::Leading && t.chars.is_some()
        ));
        let trim_col = sql_expr("TRIM(leading)");
        assert!(matches!(
            trim_col.kind,
            ExprKind::Trim(ref t)
                if t.kind == TrimKind::Both
                    && t.chars.is_none()
                    && matches!(t.expr.kind, ExprKind::Ident(ref id) if id.canonical() == "leading")
        ));
        let trim_comma = sql_expr("TRIM(name, ' ')");
        assert!(matches!(
            trim_comma.kind,
            ExprKind::Trim(ref t) if t.kind == TrimKind::Both && t.chars.is_some()
        ));
        let trim_too_many = sql_err("TRIM(name, 'a', 'b')");
        assert_eq!(
            trim_too_many.message,
            "TRIM accepts at most one characters argument"
        );

        let pos_kw = sql_expr("POSITION('x' IN name)");
        assert!(matches!(pos_kw.kind, ExprKind::Position { .. }));
        let pos_concat = sql_expr("POSITION('a' || 'b' IN name)");
        assert!(matches!(
            pos_concat.kind,
            ExprKind::Position { ref needle, .. }
                if matches!(needle.kind, ExprKind::Binary { op: AstBinaryOp::Concat, .. })
        ));
        let pos_fn = sql_expr("position(name, 'x')");
        assert!(matches!(
            pos_fn.kind,
            ExprKind::Function(ref f)
                if f.name[0].canonical() == "position" && f.args.len() == 2
        ));
        let pos_cmp_fn = sql_expr("position(a = b, c)");
        assert!(matches!(
            pos_cmp_fn.kind,
            ExprKind::Function(ref f)
                if f.name[0].canonical() == "position"
                    && matches!(
                        f.args.as_slice(),
                        [
                            FunctionArg::Expr(Expr {
                                kind: ExprKind::Binary { op: AstBinaryOp::Eq, .. },
                                ..
                            }),
                            FunctionArg::Expr(_)
                        ]
                    )
        ));

        let ceil_e = sql_expr("CEIL(duration_ns)");
        assert!(matches!(
            ceil_e.kind,
            ExprKind::Function(ref f) if f.name[0].value == "ceil" && f.args.len() == 1
        ));
        let floor_e = sql_expr("FLOOR(duration_ns)");
        assert!(matches!(
            floor_e.kind,
            ExprKind::Function(ref f) if f.name[0].value == "floor" && f.args.len() == 1
        ));
        let floor_star = sql_expr("floor(*)");
        assert!(matches!(
            floor_star.kind,
            ExprKind::Function(ref f)
                if f.name[0].value == "floor"
                    && matches!(f.args.as_slice(), [FunctionArg::Wildcard(_)])
        ));
        assert_eq!(
            sql_err("CEIL(ts TO DAY)").message,
            "CEIL with unit or scale is not supported"
        );
        assert_eq!(
            sql_err("FLOOR(ts TO HOUR)").message,
            "FLOOR with unit or scale is not supported"
        );

        let iv_str = filter_expr("INTERVAL '1 hour'");
        assert!(matches!(
            iv_str.kind,
            ExprKind::Interval(ref iv)
                if matches!(iv.value, IntervalValue::String(ref s) if s == "1 hour")
                    && iv.unit.is_none()
        ));
        let iv_neg = sql_expr("INTERVAL -1 DAY");
        assert!(matches!(
            iv_neg.kind,
            ExprKind::Interval(ref iv)
                if matches!(iv.value, IntervalValue::SignedNumber { ref text, negative: true } if text == "1")
                    && iv.unit.as_deref() == Some("DAY")
        ));
        let iv_pos = sql_expr("INTERVAL +5 SECOND");
        assert!(matches!(
            iv_pos.kind,
            ExprKind::Interval(ref iv)
                if matches!(iv.value, IntervalValue::SignedNumber { ref text, negative: false } if text == "5")
                    && iv.unit.as_deref() == Some("SECOND")
        ));
        let iv_col = sql_expr("interval - x");
        assert!(matches!(
            iv_col.kind,
            ExprKind::Binary {
                ref left,
                op: AstBinaryOp::Minus,
                ..
            } if matches!(left.kind, ExprKind::Ident(ref id) if id.canonical() == "interval")
        ));
        assert_eq!(
            sql_err("INTERVAL '1' DAY TO SECOND").message,
            "compound interval qualifiers (TO ...) are not supported"
        );
        let iv_filter_num = filter_err("INTERVAL 1 = start_time");
        assert_eq!(
            iv_filter_num.message,
            "interval values must be string literals"
        );
        assert_eq!(
            iv_filter_num.position,
            Some(Position { line: 1, column: 1 })
        );

        assert!(matches!(
            sql_expr("DATE '2026-01-01'").kind,
            ExprKind::TypedString(ref ts) if ts.ty == SqlType::Date && ts.value == "2026-01-01"
        ));
        assert!(matches!(
            sql_expr("TIMESTAMP '2026-01-01T00:00:00Z'").kind,
            ExprKind::TypedString(ref ts)
                if ts.ty == SqlType::Timestamp { precision: None, with_tz: None }
        ));
        assert!(matches!(
            sql_expr("TIMESTAMP(9) '2026-01-01T00:00:00Z'").kind,
            ExprKind::TypedString(ref ts)
                if ts.ty == SqlType::Timestamp { precision: Some(9), with_tz: None }
        ));
        assert!(matches!(
            sql_expr("TIMESTAMP WITH TIME ZONE '2026-01-01T00:00:00Z'").kind,
            ExprKind::TypedString(ref ts)
                if ts.ty == SqlType::Timestamp { precision: None, with_tz: Some(true) }
        ));
        assert!(matches!(
            sql_expr("date").kind,
            ExprKind::Ident(ref id) if id.canonical() == "date"
        ));
        assert!(matches!(
            sql_expr("timestamp").kind,
            ExprKind::Ident(ref id) if id.canonical() == "timestamp"
        ));

        let case_searched = sql_expr("CASE WHEN a > 1 THEN 'x' ELSE 'y' END");
        assert!(matches!(
            case_searched.kind,
            ExprKind::Case(ref c) if c.operand.is_none() && c.whens.len() == 1 && c.else_result.is_some()
        ));
        let case_simple = sql_expr("CASE kind WHEN 1 THEN 'a' WHEN 2 THEN 'b' END");
        assert!(matches!(
            case_simple.kind,
            ExprKind::Case(ref c) if c.operand.is_some() && c.whens.len() == 2 && c.else_result.is_none()
        ));

        assert!(matches!(
            sql_expr("ARRAY[1, 2]").kind,
            ExprKind::Array { named: true, ref elements } if elements.len() == 2
        ));
        assert!(matches!(
            sql_expr("[1, 2]").kind,
            ExprKind::Array { named: false, ref elements } if elements.len() == 2
        ));

        assert!(matches!(
            sql_expr("CAST(x AS INT)").kind,
            ExprKind::Cast(ref c) if c.kind == CastKind::Cast
        ));
        assert!(matches!(
            sql_expr("TRY_CAST(x AS BIGINT)").kind,
            ExprKind::Cast(ref c) if c.kind == CastKind::TryCast
        ));
        assert!(matches!(
            sql_expr("SAFE_CAST(x AS DOUBLE PRECISION)").kind,
            ExprKind::Cast(ref c) if c.kind == CastKind::SafeCast
        ));
        assert!(matches!(
            sql_expr("x::DECIMAL(10, -2)").kind,
            ExprKind::Cast(ref c)
                if c.kind == CastKind::DoubleColon
                    && matches!(
                        c.ty,
                        SqlType::Decimal { precision: Some(10), scale: Some(-2), .. }
                    )
        ));
    }

    #[test]
    fn non_reserved_keywords_as_idents_and_functions() {
        assert!(matches!(
            sql_expr("left(name, 2)").kind,
            ExprKind::Function(ref f) if f.name[0].canonical() == "left" && f.args.len() == 2
        ));
        assert!(matches!(
            sql_expr("right(name, 1)").kind,
            ExprKind::Function(ref f) if f.name[0].canonical() == "right" && f.args.len() == 2
        ));
        for col in ["status", "filter", "window", "timestamp", "date", "offset"] {
            assert!(matches!(
                sql_expr(col).kind,
                ExprKind::Ident(ref id) if id.canonical() == col
            ));
        }
        assert!(matches!(
            sql_expr("position(a, b)").kind,
            ExprKind::Function(ref f) if f.name[0].canonical() == "position" && f.args.len() == 2
        ));
    }

    #[test]
    fn window_and_aggregate_clauses_on_calls() {
        let cnt = sql_expr("count(*)");
        assert!(matches!(
            cnt.kind,
            ExprKind::Function(ref f)
                if matches!(f.args.as_slice(), [FunctionArg::Wildcard(_)])
        ));

        let flt = sql_expr("count(DISTINCT x) FILTER (WHERE y > 0)");
        assert!(matches!(
            flt.kind,
            ExprKind::Function(ref f)
                if f.duplicate_treatment == Some(DuplicateTreatment::Distinct)
                    && f.filter.is_some()
        ));

        let wg = sql_expr("percentile_cont(0.95) WITHIN GROUP (ORDER BY duration_ms DESC)");
        assert!(matches!(
            wg.kind,
            ExprKind::Function(ref f)
                if f.within_group.len() == 1 && f.within_group[0].asc == Some(false)
        ));

        let win = sql_expr(
            "sum(x) OVER (PARTITION BY a ORDER BY b ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)",
        );
        assert!(matches!(
            win.kind,
            ExprKind::Function(ref f)
                if matches!(
                    f.over,
                    Some(WindowType::Spec(ref spec))
                        if spec.partition_by.len() == 1
                            && spec.order_by.len() == 1
                            && matches!(
                                spec.frame,
                                Some(WindowFrame { units: WindowFrameUnits::Rows, .. })
                            )
                )
        ));

        let named_win = sql_expr("row_number() OVER w");
        assert!(matches!(
            named_win.kind,
            ExprKind::Function(ref f)
                if matches!(f.over, Some(WindowType::Named(ref id)) if id.canonical() == "w")
        ));

        // Allowed RANGE frames succeed
        assert!(
            parse_expr(
                "sum(x) OVER (ORDER BY b RANGE UNBOUNDED PRECEDING)",
                &SQL_LIMITS,
                TextKind::Sql,
            )
            .is_ok()
        );
        assert!(
            parse_expr(
                "sum(x) OVER (ORDER BY b RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)",
                &SQL_LIMITS,
                TextKind::Sql,
            )
            .is_ok()
        );
        assert!(
            parse_expr(
                "sum(x) OVER (ORDER BY b RANGE BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING)",
                &SQL_LIMITS,
                TextKind::Sql,
            )
            .is_ok()
        );

        let groups_err =
            sql_err("sum(x) OVER (ORDER BY b GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW)");
        assert_eq!(groups_err.message, "GROUPS window frames are not supported");

        let range_err =
            sql_err("sum(x) OVER (ORDER BY b RANGE BETWEEN 1 PRECEDING AND CURRENT ROW)");
        assert_eq!(
            range_err.message,
            "non-row RANGE window frames are not supported; use ROWS BETWEEN instead"
        );
    }

    #[test]
    fn recursion_limit_50_and_512_op_iterative_chains_on_2mib_stack() {
        let deep = "(".repeat(60);
        let err = sql_err(&deep);
        assert_eq!(err.message, "the expression is nested too deeply");
        assert_eq!(err.position, None);

        let deep_balanced = format!("{}1{}", "(".repeat(60), ")".repeat(60));
        let err_balanced = sql_err(&deep_balanced);
        assert_eq!(err_balanced.message, "the expression is nested too deeply");

        let handle = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let plus_512 = format!("a{}", " + 1".repeat(512));
                let parsed_plus = parse_expr(&plus_512, &SQL_LIMITS, TextKind::Sql).expect("+ 512");
                let cloned_plus = parsed_plus.clone();
                assert_eq!(parsed_plus.to_string(), cloned_plus.to_string());
                drop(cloned_plus);
                drop(parsed_plus);

                let cast_512 = format!("x{}", "::BIGINT".repeat(512));
                let parsed_cast =
                    parse_expr(&cast_512, &SQL_LIMITS, TextKind::Sql).expect("::BIGINT 512");
                let cloned_cast = parsed_cast.clone();
                assert_eq!(parsed_cast.to_string(), cloned_cast.to_string());
                drop(cloned_cast);
                drop(parsed_cast);

                let sub_512 = format!("x{}", "[1]".repeat(512));
                let parsed_sub = parse_expr(&sub_512, &SQL_LIMITS, TextKind::Sql).expect("[1] 512");
                let cloned_sub = parsed_sub.clone();
                assert_eq!(parsed_sub.to_string(), cloned_sub.to_string());
                drop(cloned_sub);
                drop(parsed_sub);
            })
            .expect("spawn 2 MiB thread");
        handle.join().expect("2 MiB thread join");
    }

    #[test]
    fn pathological_dotted_chain_rejected_in_linear_time() {
        let chain = "a.".repeat(4000);
        let start = Instant::now();
        let err = sql_err(&chain);
        let elapsed = start.elapsed();
        assert_eq!(err.message, "expected identifier");
        assert!(elapsed.as_millis() < 50, "took {elapsed:?}");
    }
}
