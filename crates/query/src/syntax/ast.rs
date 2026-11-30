//! Pure-Rust AST definitions for Shape B SQL and Cetra Filter DSL.

use std::fmt::{self, Write as _};

use super::span::Span;

/// A SQL identifier (unquoted or double-quoted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ident {
    /// Unescaped identifier text.
    pub value: String,
    /// True if written with double quotes (`"..."`).
    pub quoted: bool,
    /// Start position in source text (or `Span::SYNTHETIC`).
    pub span: Span,
}

impl Ident {
    /// Synthetic unquoted identifier (for filter score rewrites and internal binder names).
    pub fn synthetic(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            quoted: false,
            span: Span::SYNTHETIC,
        }
    }

    /// Synthetic double-quoted identifier (for `\0`-prefixed binder placeholders).
    pub fn synthetic_quoted(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            quoted: true,
            span: Span::SYNTHETIC,
        }
    }

    /// Canonical comparison name: exact if quoted, ASCII-lowercased if unquoted.
    pub fn canonical(&self) -> String {
        if self.quoted {
            self.value.clone()
        } else {
            self.value.to_ascii_lowercase()
        }
    }

    /// True if this is an internal binder-synthesized identifier (`\0`-prefixed).
    pub fn is_internal(&self) -> bool {
        self.value.starts_with('\0')
    }
}

impl fmt::Display for Ident {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.quoted {
            f.write_char('"')?;
            for ch in self.value.chars() {
                if ch == '"' {
                    f.write_str("\"\"")?;
                } else {
                    f.write_char(ch)?;
                }
            }
            f.write_char('"')
        } else {
            f.write_str(&self.value)
        }
    }
}

/// Top-level Shape B SQL statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    /// `SELECT` / `WITH` / `VALUES` / set-op query.
    Query(Box<Query>),
    /// Plain `EXPLAIN <query>`.
    Explain(Box<Query>),
}

/// A SQL query with optional CTEs, body, ordering, and row limits.
#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    /// Non-recursive `WITH` CTEs in declaration order.
    pub with: Vec<Cte>,
    /// Query body (`SELECT`, `VALUES`, parenthesized query, or flat set operation).
    pub body: SetExpr,
    /// Outer `ORDER BY` items.
    pub order_by: Vec<OrderByExpr>,
    /// Optional `LIMIT <expr>`.
    pub limit: Option<Expr>,
    /// Optional `OFFSET <expr>`.
    pub offset: Option<Expr>,
    /// Start position of the query.
    pub span: Span,
}

/// One CTE in a `WITH` clause: `name [(col1, col2)] AS (query)`.
#[derive(Debug, Clone, PartialEq)]
pub struct Cte {
    /// CTE name.
    pub name: Ident,
    /// Optional explicit output column names.
    pub columns: Vec<Ident>,
    /// CTE body query.
    pub query: Box<Query>,
    /// Start position of the CTE.
    pub span: Span,
}

/// Set-level query body.
#[derive(Debug, Clone, PartialEq)]
pub enum SetExpr {
    /// A `SELECT` clause block.
    Select(Box<Select>),
    /// A `VALUES (...), (...)` table constructor.
    Values(Vec<Vec<Expr>>, Span),
    /// A parenthesized query `(SELECT ... ORDER BY ... LIMIT ...)`.
    Query(Box<Query>),
    /// Flat left-associative chain of set operations (depth 1 for any length).
    SetOp(SetOpChain),
}

impl SetExpr {
    /// Start position of this set-level query body.
    pub fn span(&self) -> Span {
        match self {
            Self::Select(s) => s.span,
            Self::Values(_, span) => *span,
            Self::Query(q) => q.span,
            Self::SetOp(chain) => chain.span,
        }
    }
}

/// Flat chain of same-precedence set operations (`UNION`/`EXCEPT`, or inner `INTERSECT`).
#[derive(Debug, Clone, PartialEq)]
pub struct SetOpChain {
    /// Leftmost term.
    pub first: Box<SetExpr>,
    /// Subsequent branches evaluated left-to-right.
    pub ops: Vec<SetOpBranch>,
    /// Start position of the chain.
    pub span: Span,
}

/// One branch in a [`SetOpChain`].
#[derive(Debug, Clone, PartialEq)]
pub struct SetOpBranch {
    /// `UNION`, `INTERSECT`, or `EXCEPT`.
    pub op: SetOp,
    /// True for `UNION ALL`; always false for `INTERSECT`/`EXCEPT` (their `ALL` is rejected).
    pub all: bool,
    /// Right-hand operand.
    pub right: SetExpr,
    /// Start position of the set operator keyword.
    pub span: Span,
}

/// Set operation kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOp {
    /// `UNION`
    Union,
    /// `INTERSECT`
    Intersect,
    /// `EXCEPT`
    Except,
}

/// One `SELECT` block.
#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    /// True if `SELECT DISTINCT`.
    pub distinct: bool,
    /// Select projection list (non-empty).
    pub projection: Vec<SelectItem>,
    /// Comma-separated `FROM` items.
    pub from: Vec<TableWithJoins>,
    /// Optional `WHERE` predicate.
    pub selection: Option<Expr>,
    /// `GROUP BY` expressions.
    pub group_by: Vec<Expr>,
    /// Optional `HAVING` predicate.
    pub having: Option<Expr>,
    /// Named `WINDOW` definitions.
    pub named_windows: Vec<NamedWindowDef>,
    /// Start position of `SELECT`.
    pub span: Span,
}

/// One item in a `SELECT` projection list.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    /// `*`
    Wildcard(Span),
    /// `alias.*`
    QualifiedWildcard(Ident, Span),
    /// `expr [[AS] alias]`
    Expr {
        /// Projected expression.
        expr: Expr,
        /// Optional output alias.
        alias: Option<Ident>,
    },
}

/// A base relation with zero or more chained `JOIN`s.
#[derive(Debug, Clone, PartialEq)]
pub struct TableWithJoins {
    /// Base table factor.
    pub relation: TableFactor,
    /// Chained joins evaluated left-to-right.
    pub joins: Vec<Join>,
    /// Start position.
    pub span: Span,
}

/// Optional table alias `[[AS] name [(c1, c2, ...)]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableAlias {
    /// Relation alias name.
    pub name: Ident,
    /// Optional column alias list.
    pub columns: Vec<Ident>,
    /// Start position.
    pub span: Span,
}

/// A relation appearing in `FROM` or `JOIN`.
#[derive(Debug, Clone, PartialEq)]
pub enum TableFactor {
    /// Unqualified view or CTE name.
    Table {
        /// Relation identifier.
        name: Ident,
        /// Optional alias.
        alias: Option<TableAlias>,
        /// Start position.
        span: Span,
    },
    /// Derived table `(SELECT ...) [[AS] alias]`.
    Derived {
        /// Subquery.
        subquery: Box<Query>,
        /// Optional alias (unaliased derived tables are allowed).
        alias: Option<TableAlias>,
        /// Start position.
        span: Span,
    },
    /// Parenthesized join `(t1 JOIN t2 ON ...) [[AS] alias]`.
    NestedJoin {
        /// Inner join tree.
        inner: Box<TableWithJoins>,
        /// Optional alias.
        alias: Option<TableAlias>,
        /// Start position.
        span: Span,
    },
    /// `UNNEST(expr1, ...) [[AS] alias [(c1, ...)]]`.
    Unnest {
        /// Array expressions to unnest.
        exprs: Vec<Expr>,
        /// Optional alias.
        alias: Option<TableAlias>,
        /// Start position.
        span: Span,
    },
}

impl TableFactor {
    /// Start position of this relation factor.
    pub fn span(&self) -> Span {
        match self {
            Self::Table { span, .. }
            | Self::Derived { span, .. }
            | Self::NestedJoin { span, .. }
            | Self::Unnest { span, .. } => *span,
        }
    }
}

/// One `JOIN` step.
#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    /// Right-hand relation.
    pub relation: TableFactor,
    /// Join kind.
    pub op: JoinOp,
    /// `ON`, `USING`, or `None` (for `CROSS JOIN`).
    pub constraint: JoinConstraint,
    /// Start position of the join keyword.
    pub span: Span,
}

/// Supported SQL join kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinOp {
    /// `[INNER] JOIN`
    Inner,
    /// `LEFT [OUTER] JOIN`
    Left,
    /// `RIGHT [OUTER] JOIN`
    Right,
    /// `FULL [OUTER] JOIN`
    Full,
    /// `CROSS JOIN`
    Cross,
}

/// Join condition.
#[derive(Debug, Clone, PartialEq)]
pub enum JoinConstraint {
    /// `CROSS JOIN` (no condition).
    None,
    /// `ON <expr>`
    On(Expr),
    /// `USING (col1, col2, ...)`
    Using(Vec<Ident>),
}

/// One `ORDER BY` item.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderByExpr {
    /// Sort key expression.
    pub expr: Expr,
    /// `Some(true)` = `ASC`, `Some(false)` = `DESC`, `None` = default (`ASC`).
    pub asc: Option<bool>,
    /// `Some(true)` = `NULLS FIRST`, `Some(false)` = `NULLS LAST`, `None` = PostgreSQL default.
    pub nulls_first: Option<bool>,
    /// Start position.
    pub span: Span,
}

/// Named window definition in a `WINDOW` clause: `name AS (spec | ref)`.
#[derive(Debug, Clone, PartialEq)]
pub struct NamedWindowDef {
    /// Window name.
    pub name: Ident,
    /// Definition body.
    pub expr: NamedWindowExpr,
    /// Start position.
    pub span: Span,
}

/// Body of a `WINDOW` clause entry.
#[derive(Debug, Clone, PartialEq)]
pub enum NamedWindowExpr {
    /// Alias to another named window (`WINDOW w2 AS (w1)` or `WINDOW w2 AS w1`).
    Named(Ident),
    /// Inline window specification.
    Spec(WindowSpec),
}

/// Window reference on `OVER`.
#[derive(Debug, Clone, PartialEq)]
pub enum WindowType {
    /// `OVER window_name`
    Named(Ident),
    /// `OVER (...)`
    Spec(WindowSpec),
}

/// Window specification inside `OVER (...)` or `WINDOW w AS (...)`.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowSpec {
    /// Optional inherited base window name (`OVER (w ORDER BY ...)`).
    pub base_window: Option<Ident>,
    /// `PARTITION BY` expressions.
    pub partition_by: Vec<Expr>,
    /// `ORDER BY` items.
    pub order_by: Vec<OrderByExpr>,
    /// Optional `ROWS` / `RANGE` frame.
    pub frame: Option<WindowFrame>,
    /// Start position.
    pub span: Span,
}

/// Window frame clause.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowFrame {
    /// `ROWS` or `RANGE` (`GROUPS` is rejected at parse time).
    pub units: WindowFrameUnits,
    /// Start bound.
    pub start_bound: WindowFrameBound,
    /// Optional end bound (`None` for single-bound syntax like `ROWS UNBOUNDED PRECEDING`).
    pub end_bound: Option<WindowFrameBound>,
    /// Start position.
    pub span: Span,
}

/// Window frame units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowFrameUnits {
    /// `ROWS`
    Rows,
    /// `RANGE`
    Range,
}

/// One bound of a window frame.
#[derive(Debug, Clone, PartialEq)]
pub enum WindowFrameBound {
    /// `CURRENT ROW`
    CurrentRow,
    /// `UNBOUNDED PRECEDING` (`None`) or `<expr> PRECEDING` (`Some(expr)`).
    Preceding(Option<Box<Expr>>),
    /// `UNBOUNDED FOLLOWING` (`None`) or `<expr> FOLLOWING` (`Some(expr)`).
    Following(Option<Box<Expr>>),
}

/// Parsed SQL data type for `CAST`/`TRY_CAST`/`SAFE_CAST`/`::` and typed literals.
///
/// Preserves exact spellings needed for Filter DSL allow-list checks and error messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlType {
    /// `BOOLEAN` or `BOOL`.
    Bool {
        /// Exact uppercase spelling (`"BOOLEAN"` or `"BOOL"`).
        spelling: &'static str,
    },
    /// Integer family: `BIGINT`, `INT64`, `INTEGER`, `INT`, `SMALLINT`, `TINYINT`, `INT2`, `INT4`, `INT8`.
    Int {
        /// Exact uppercase spelling (e.g. `"BIGINT"`, `"INT"`).
        spelling: &'static str,
        /// Optional display width (rejected by binder & Filter DSL).
        width: Option<u64>,
    },
    /// Floating-point family: `DOUBLE`, `DOUBLE PRECISION`, `FLOAT`, `FLOAT64`, `FLOAT32`, `FLOAT4`, `FLOAT8`, `REAL`.
    Float {
        /// Exact uppercase spelling.
        spelling: &'static str,
        /// Optional precision (rejected by binder & Filter DSL).
        precision: Option<u64>,
    },
    /// `DECIMAL`, `NUMERIC`, `DEC` with optional `(precision[, scale])`.
    Decimal {
        /// Exact uppercase spelling (`"DECIMAL"`, `"NUMERIC"`, or `"DEC"`).
        spelling: &'static str,
        /// Optional precision.
        precision: Option<u64>,
        /// Optional scale (may be negative).
        scale: Option<i64>,
    },
    /// String family: `VARCHAR`, `CHAR`, `CHARACTER`, `CHARACTER VARYING`, `TEXT`, `STRING`.
    String {
        /// Exact uppercase spelling.
        spelling: &'static str,
        /// Optional length parameter.
        len: Option<u64>,
    },
    /// Binary family: `BYTEA`, `BINARY`, `VARBINARY`, `BLOB`.
    Binary {
        /// Exact uppercase spelling.
        spelling: &'static str,
        /// Optional length parameter.
        len: Option<u64>,
    },
    /// `DATE`.
    Date,
    /// `TIMESTAMP[(p)] [WITH | WITHOUT TIME ZONE]` or `TIMESTAMPTZ[(p)]`.
    Timestamp {
        /// Optional fractional precision (only `None` or `Some(9)` accepted in SQL; only `None` in Filter DSL).
        precision: Option<u64>,
        /// `None` = bare `TIMESTAMP`, `Some(false)` = `WITHOUT TIME ZONE`, `Some(true)` = `WITH TIME ZONE` / `TIMESTAMPTZ`.
        with_tz: Option<bool>,
    },
    /// Any other unrecognized type name (e.g. `UUID`, `JSONB`), preserved for clear error reporting.
    Other(String),
}

impl fmt::Display for SqlType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool { spelling } => f.write_str(spelling),
            Self::Int { spelling, width } => match width {
                Some(w) => write!(f, "{spelling}({w})"),
                None => f.write_str(spelling),
            },
            Self::Float {
                spelling,
                precision,
            } => match precision {
                Some(p) => write!(f, "{spelling}({p})"),
                None => f.write_str(spelling),
            },
            Self::Decimal {
                spelling,
                precision,
                scale,
            } => match (precision, scale) {
                (Some(p), Some(s)) => write!(f, "{spelling}({p}, {s})"),
                (Some(p), None) => write!(f, "{spelling}({p})"),
                (None, _) => f.write_str(spelling),
            },
            Self::String { spelling, len } | Self::Binary { spelling, len } => match len {
                Some(n) => write!(f, "{spelling}({n})"),
                None => f.write_str(spelling),
            },
            Self::Date => f.write_str("DATE"),
            Self::Timestamp { precision, with_tz } => {
                f.write_str("TIMESTAMP")?;
                if let Some(p) = precision {
                    write!(f, "({p})")?;
                }
                match with_tz {
                    Some(true) => f.write_str(" WITH TIME ZONE"),
                    Some(false) => f.write_str(" WITHOUT TIME ZONE"),
                    None => Ok(()),
                }
            }
            Self::Other(s) => f.write_str(s),
        }
    }
}

/// Scalar/SQL expression node with start [`Span`].
///
/// Implements manual iterative [`Clone`] and [`Drop`] so 512-operator chains of any
/// operator (`+`, `||`, `::`, `[]`, unary) never overflow a 2 MiB stack.
/// Note: `PartialEq` is derived and only used on small ASTs in unit tests; never call
/// `==` on 512-deep AST `Expr`s.
#[derive(Debug, PartialEq)]
pub struct Expr {
    /// Expression variant.
    pub kind: ExprKind,
    /// Start position in source text (always the leading keyword/token).
    pub span: Span,
}

impl Expr {
    /// Constructs an [`Expr`] node from its kind and start span.
    pub const fn new(kind: ExprKind, span: Span) -> Self {
        Self { kind, span }
    }
}

/// Expression variants (large variants boxed so `size_of::<Expr>() <= 48` bytes).
#[derive(Debug, PartialEq)]
pub enum ExprKind {
    /// Bare column identifier (`name`, `"Name"`).
    Ident(Ident),
    /// Qualified identifier with 2+ parts (`t.name`; >2 parts rejected by binder).
    QualifiedIdent(Vec<Ident>),
    /// Literal value.
    Literal(Literal),
    /// `{name:Type}` parameter placeholder (validated & indexed by `sql::params::bind_placeholders`).
    Param(Box<ParamExpr>),
    /// Parenthesized expression `(expr)`.
    Paren(Box<Expr>),
    /// Unary operator (`+`, `-`, `NOT`).
    Unary {
        /// Operator.
        op: AstUnaryOp,
        /// Operand.
        expr: Box<Expr>,
    },
    /// Binary operator.
    Binary {
        /// Left operand.
        left: Box<Expr>,
        /// Operator.
        op: AstBinaryOp,
        /// Right operand.
        right: Box<Expr>,
    },
    /// `expr IS [NOT] NULL | TRUE | FALSE | UNKNOWN`.
    IsTest {
        /// Tested expression.
        expr: Box<Expr>,
        /// Predicate kind.
        test: IsTestKind,
        /// True when `IS NOT ...`.
        negated: bool,
    },
    /// `left IS [NOT] DISTINCT FROM right`.
    IsDistinctFrom {
        /// Left operand.
        left: Box<Expr>,
        /// Right operand.
        right: Box<Expr>,
        /// True for `IS NOT DISTINCT FROM`.
        negated: bool,
    },
    /// `expr [NOT] BETWEEN low AND high`.
    Between(Box<BetweenExpr>),
    /// `expr [NOT] IN (e1, e2, ...)`.
    InList(Box<InListExpr>),
    /// `expr [NOT] IN (SELECT ...)`.
    InSubquery(Box<InSubqueryExpr>),
    /// `expr [NOT] LIKE|ILIKE pattern [ESCAPE escape]`.
    Like(Box<LikeExpr>),
    /// `CAST(x AS T)`, `TRY_CAST(x AS T)`, `SAFE_CAST(x AS T)`, or `x::T`.
    Cast(Box<CastExpr>),
    /// `CASE [operand] WHEN ... THEN ... [ELSE ...] END`.
    Case(Box<CaseExpr>),
    /// `[e1, e2]` (`named: false`) or `ARRAY[e1, e2]` (`named: true`).
    Array {
        /// Element expressions.
        elements: Vec<Expr>,
        /// True if written with leading `ARRAY` keyword.
        named: bool,
    },
    /// `expr[index]` (map access `metadata['k']`, `t.metadata['k']`, or array element `arr[1]`).
    Subscript {
        /// Target expression.
        expr: Box<Expr>,
        /// Index/key expression.
        index: Box<Expr>,
    },
    /// `INTERVAL <value> [unit]`.
    Interval(Box<IntervalExpr>),
    /// `DATE '...'`, `TIMESTAMP '...'`, etc.
    TypedString(Box<TypedStringExpr>),
    /// `EXTRACT(field FROM expr)`.
    Extract {
        /// Field name (e.g. `"YEAR"`, `"EPOCH"`).
        field: String,
        /// Temporal expression.
        expr: Box<Expr>,
    },
    /// `SUBSTRING(expr FROM start [FOR length])`.
    Substring(Box<SubstringExpr>),
    /// `TRIM([LEADING|TRAILING|BOTH] [chars] FROM expr)` or `TRIM(expr[, chars])`.
    Trim(Box<TrimExpr>),
    /// `POSITION(needle IN haystack)`.
    Position {
        /// Substring to search for.
        needle: Box<Expr>,
        /// Target string.
        haystack: Box<Expr>,
    },
    /// Function, aggregate, or window call.
    Function(Box<FunctionCall>),
    /// `[NOT] EXISTS (SELECT ...)`.
    Exists {
        /// Subquery.
        subquery: Box<Query>,
        /// True when `NOT EXISTS`.
        negated: bool,
    },
    /// Scalar subquery `(SELECT ...)` (rejected in Filter DSL and scalar positions by binder).
    Subquery(Box<Query>),
}

/// `{name:Type}` parameter placeholder payload (boxed in `ExprKind::Param`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamExpr {
    /// Parameter name (or `"$p{n}"` after binder pre-coercion when `index == 0`).
    pub name: String,
    /// Declared type name as written (e.g. `"Int"`, `"String"`).
    pub ty_name: String,
    /// Position of the type name inside `{name:Type}`.
    pub ty_span: Span,
    /// 1-based positional index assigned by `bind_placeholders` (`0` for prebound sites).
    pub index: usize,
}

/// Typed string literal payload (`DATE '...'`, `TIMESTAMP '...'`; boxed in `ExprKind::TypedString`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypedStringExpr {
    /// Target SQL type.
    pub ty: SqlType,
    /// Unescaped string value.
    pub value: String,
}

/// Literal value.
///
/// Implements a manual privacy-safe [`fmt::Debug`] that redacts string and hex
/// literal payloads (`AGENTS.md` § Privacy).
#[derive(Clone, PartialEq, Eq)]
pub enum Literal {
    /// Unsigned numeric text (e.g. `"42"`, `"5e9"`, `"1.5"`).
    Number(String),
    /// Unescaped single-quoted string.
    String(String),
    /// Raw hex digits from `X'...'`.
    HexString(String),
    /// `TRUE` / `FALSE`.
    Bool(bool),
    /// `NULL`.
    Null,
}

impl fmt::Debug for Literal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(s) => f.debug_tuple("Number").field(s).finish(),
            Self::String(s) => write!(f, "String(<{} bytes>)", s.len()),
            Self::HexString(h) => write!(f, "HexString(<{} chars>)", h.len()),
            Self::Bool(b) => f.debug_tuple("Bool").field(b).finish(),
            Self::Null => f.write_str("Null"),
        }
    }
}

/// Unary prefix operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AstUnaryOp {
    /// `NOT`
    Not,
    /// `+`
    Plus,
    /// `-`
    Minus,
}

impl fmt::Display for AstUnaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Not => "NOT",
            Self::Plus => "+",
            Self::Minus => "-",
        })
    }
}

/// Binary infix operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AstBinaryOp {
    /// `OR`
    Or,
    /// `AND`
    And,
    /// `=`
    Eq,
    /// `!=` / `<>`
    NotEq,
    /// `<`
    Lt,
    /// `<=`
    LtEq,
    /// `>`
    Gt,
    /// `>=`
    GtEq,
    /// `+`
    Plus,
    /// `-`
    Minus,
    /// `*`
    Mul,
    /// `/`
    Div,
    /// `%`
    Mod,
    /// `||`
    Concat,
    /// `@>`
    AtArrow,
    /// `->`
    JsonGet,
    /// `->>`
    JsonGetText,
}

impl fmt::Display for AstBinaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Or => "OR",
            Self::And => "AND",
            Self::Eq => "=",
            Self::NotEq => "!=",
            Self::Lt => "<",
            Self::LtEq => "<=",
            Self::Gt => ">",
            Self::GtEq => ">=",
            Self::Plus => "+",
            Self::Minus => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Mod => "%",
            Self::Concat => "||",
            Self::AtArrow => "@>",
            Self::JsonGet => "->",
            Self::JsonGetText => "->>",
        })
    }
}

/// `IS [NOT] ...` predicate kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsTestKind {
    /// `NULL`
    Null,
    /// `TRUE`
    True,
    /// `FALSE`
    False,
    /// `UNKNOWN`
    Unknown,
}

/// `expr [NOT] BETWEEN low AND high`.
#[derive(Debug, Clone, PartialEq)]
pub struct BetweenExpr {
    /// Tested expression.
    pub expr: Expr,
    /// True when `NOT BETWEEN`.
    pub negated: bool,
    /// Lower bound.
    pub low: Expr,
    /// Upper bound.
    pub high: Expr,
}

/// `expr [NOT] IN (e1, e2, ...)`.
#[derive(Debug, Clone, PartialEq)]
pub struct InListExpr {
    /// Tested expression.
    pub expr: Expr,
    /// True when `NOT IN`.
    pub negated: bool,
    /// List elements (empty `IN ()` allowed).
    pub list: Vec<Expr>,
}

/// `expr [NOT] IN (SELECT ...)`.
#[derive(Debug, Clone, PartialEq)]
pub struct InSubqueryExpr {
    /// Tested expression.
    pub expr: Expr,
    /// True when `NOT IN`.
    pub negated: bool,
    /// Subquery.
    pub subquery: Box<Query>,
}

/// `expr [NOT] LIKE|ILIKE pattern [ESCAPE escape]`.
#[derive(Debug, Clone, PartialEq)]
pub struct LikeExpr {
    /// Subject expression.
    pub expr: Expr,
    /// True when `NOT LIKE` / `NOT ILIKE`.
    pub negated: bool,
    /// True for `ILIKE`, false for `LIKE`.
    pub case_insensitive: bool,
    /// Pattern expression.
    pub pattern: Expr,
    /// Optional `ESCAPE` expression.
    pub escape: Option<Expr>,
}

/// Cast syntax variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastKind {
    /// `CAST(x AS T)`
    Cast,
    /// `TRY_CAST(x AS T)`
    TryCast,
    /// `SAFE_CAST(x AS T)`
    SafeCast,
    /// `x::T`
    DoubleColon,
}

/// Cast expression.
#[derive(Debug, Clone, PartialEq)]
pub struct CastExpr {
    /// Cast form.
    pub kind: CastKind,
    /// Input expression.
    pub expr: Expr,
    /// Target SQL type.
    pub ty: SqlType,
}

/// `CASE [operand] WHEN ... THEN ... [ELSE ...] END`.
#[derive(Debug, Clone, PartialEq)]
pub struct CaseExpr {
    /// Optional simple-CASE operand.
    pub operand: Option<Expr>,
    /// `WHEN cond THEN result` arms (non-empty).
    pub whens: Vec<CaseWhen>,
    /// Optional `ELSE` expression.
    pub else_result: Option<Expr>,
}

/// Single `WHEN condition THEN result` arm.
#[derive(Debug, Clone, PartialEq)]
pub struct CaseWhen {
    /// Arm condition.
    pub condition: Expr,
    /// Arm result.
    pub result: Expr,
}

/// `INTERVAL <value> [unit]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntervalExpr {
    /// Literal value.
    pub value: IntervalValue,
    /// Optional trailing unit keyword (e.g. `"DAY"`, `"MINUTE"`).
    pub unit: Option<String>,
}

/// Value part of an `INTERVAL` literal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntervalValue {
    /// Single-quoted string (`INTERVAL '1 hour'`, `INTERVAL '5' MINUTE`).
    String(String),
    /// Signed numeric literal (`INTERVAL -1 DAY`, `INTERVAL +1 HOUR`, `INTERVAL 5 SECOND`).
    /// Rejected in Filter DSL with `"interval values must be string literals"`.
    SignedNumber {
        /// Unsigned numeric text.
        text: String,
        /// True when preceded by unary `-`.
        negative: bool,
    },
}

/// `SUBSTRING(expr FROM start [FOR length])`.
#[derive(Debug, Clone, PartialEq)]
pub struct SubstringExpr {
    /// Input string expression.
    pub expr: Expr,
    /// Start position expression.
    pub from: Expr,
    /// Optional length expression.
    pub for_len: Option<Expr>,
}

/// `TRIM` direction qualifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimKind {
    /// `BOTH` (or omitted).
    Both,
    /// `LEADING`.
    Leading,
    /// `TRAILING`.
    Trailing,
}

/// `TRIM([LEADING|TRAILING|BOTH] [chars] FROM expr)` or `TRIM(expr[, chars])`.
#[derive(Debug, Clone, PartialEq)]
pub struct TrimExpr {
    /// Target string expression.
    pub expr: Expr,
    /// Trim side.
    pub kind: TrimKind,
    /// Optional characters to trim.
    pub chars: Option<Expr>,
}

/// Duplicate treatment modifier inside a function call (`DISTINCT` or `ALL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicateTreatment {
    /// `ALL`
    All,
    /// `DISTINCT`
    Distinct,
}

/// Function, aggregate, or window call.
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionCall {
    /// 1-part bare name normally; 2+ parts preserved so `filter.rs`/`validate.rs` emit exact qualified-name errors.
    pub name: Vec<Ident>,
    /// Positional arguments (`*` or `Expr`).
    pub args: Vec<FunctionArg>,
    /// Optional `DISTINCT` / `ALL` modifier.
    pub duplicate_treatment: Option<DuplicateTreatment>,
    /// `WITHIN GROUP (ORDER BY ...)` items (for `percentile_cont`).
    pub within_group: Vec<OrderByExpr>,
    /// Optional `FILTER (WHERE <expr>)` predicate.
    pub filter: Option<Box<Expr>>,
    /// Optional `OVER (...)` window specification.
    pub over: Option<WindowType>,
}

/// Single argument inside a [`FunctionCall`].
#[derive(Debug, Clone, PartialEq)]
pub enum FunctionArg {
    /// `*` (e.g. `count(*)`).
    Wildcard(Span),
    /// Regular expression argument.
    Expr(Expr),
}

// ---------------------------------------------------------------------------
// Iterative Drop for Expr
// ---------------------------------------------------------------------------

impl ExprKind {
    fn has_child_exprs(&self) -> bool {
        !matches!(
            self,
            Self::Ident(_)
                | Self::QualifiedIdent(_)
                | Self::Literal(_)
                | Self::Param(_)
                | Self::Interval(_)
                | Self::TypedString(_)
                | Self::Exists { .. }
                | Self::Subquery(_)
        )
    }

    fn drain_children(&mut self, stack: &mut Vec<Expr>) {
        if !self.has_child_exprs() {
            return;
        }
        let kind = std::mem::replace(self, Self::Literal(Literal::Null));
        match kind {
            Self::Ident(_)
            | Self::QualifiedIdent(_)
            | Self::Literal(_)
            | Self::Param(_)
            | Self::Interval(_)
            | Self::TypedString(_)
            | Self::Exists { .. }
            | Self::Subquery(_) => {}
            Self::Paren(inner)
            | Self::Unary { expr: inner, .. }
            | Self::IsTest { expr: inner, .. }
            | Self::Extract { expr: inner, .. } => {
                stack.push(*inner);
            }
            Self::Binary { left, right, .. } | Self::IsDistinctFrom { left, right, .. } => {
                stack.push(*left);
                stack.push(*right);
            }
            Self::Subscript { expr, index } => {
                stack.push(*expr);
                stack.push(*index);
            }
            Self::Position { needle, haystack } => {
                stack.push(*needle);
                stack.push(*haystack);
            }
            Self::Between(b) => {
                stack.push(b.expr);
                stack.push(b.low);
                stack.push(b.high);
            }
            Self::InList(b) => {
                stack.push(b.expr);
                stack.extend(b.list);
            }
            Self::InSubquery(b) => {
                stack.push(b.expr);
            }
            Self::Like(b) => {
                stack.push(b.expr);
                stack.push(b.pattern);
                if let Some(esc) = b.escape {
                    stack.push(esc);
                }
            }
            Self::Cast(c) => {
                stack.push(c.expr);
            }
            Self::Case(c) => {
                if let Some(op) = c.operand {
                    stack.push(op);
                }
                for w in c.whens {
                    stack.push(w.condition);
                    stack.push(w.result);
                }
                if let Some(el) = c.else_result {
                    stack.push(el);
                }
            }
            Self::Array { elements, .. } => {
                stack.extend(elements);
            }
            Self::Substring(s) => {
                stack.push(s.expr);
                stack.push(s.from);
                if let Some(len) = s.for_len {
                    stack.push(len);
                }
            }
            Self::Trim(t) => {
                stack.push(t.expr);
                if let Some(ch) = t.chars {
                    stack.push(ch);
                }
            }
            Self::Function(f) => {
                for arg in f.args {
                    if let FunctionArg::Expr(e) = arg {
                        stack.push(e);
                    }
                }
                for ob in f.within_group {
                    stack.push(ob.expr);
                }
                if let Some(flt) = f.filter {
                    stack.push(*flt);
                }
                if let Some(WindowType::Spec(spec)) = f.over {
                    stack.extend(spec.partition_by);
                    for ob in spec.order_by {
                        stack.push(ob.expr);
                    }
                    if let Some(frame) = spec.frame {
                        drain_frame_bound(frame.start_bound, stack);
                        if let Some(end) = frame.end_bound {
                            drain_frame_bound(end, stack);
                        }
                    }
                }
            }
        }
    }
}

fn drain_frame_bound(bound: WindowFrameBound, stack: &mut Vec<Expr>) {
    match bound {
        WindowFrameBound::CurrentRow => {}
        WindowFrameBound::Preceding(Some(e)) | WindowFrameBound::Following(Some(e)) => {
            stack.push(*e);
        }
        WindowFrameBound::Preceding(None) | WindowFrameBound::Following(None) => {}
    }
}

impl Drop for Expr {
    fn drop(&mut self) {
        if !self.kind.has_child_exprs() {
            return;
        }
        let mut stack = Vec::new();
        self.kind.drain_children(&mut stack);
        while let Some(mut expr) = stack.pop() {
            expr.kind.drain_children(&mut stack);
        }
    }
}

// ---------------------------------------------------------------------------
// Iterative Clone for Expr
// ---------------------------------------------------------------------------

enum CloneTask<'a> {
    Visit(&'a Expr),
    BuildParen(Span),
    BuildUnary(AstUnaryOp, Span),
    BuildBinary(AstBinaryOp, Span),
    BuildIsTest(IsTestKind, bool, Span),
    BuildIsDistinctFrom(bool, Span),
    BuildBetween(bool, Span),
    BuildInList(bool, usize, Span),
    BuildInSubquery(bool, &'a Query, Span),
    BuildLike(bool, bool, bool, Span),
    BuildCast(CastKind, &'a SqlType, Span),
    BuildCase {
        has_operand: bool,
        when_count: usize,
        has_else: bool,
        span: Span,
    },
    BuildArray(usize, bool, Span),
    BuildSubscript(Span),
    BuildExtract(&'a str, Span),
    BuildSubstring(bool, Span),
    BuildTrim(TrimKind, bool, Span),
    BuildPosition(Span),
    BuildFunction(&'a FunctionCall, usize, Span),
}

fn push_frame_bound_clone<'a>(bound: &'a WindowFrameBound, pushed: &mut Vec<&'a Expr>) {
    match bound {
        WindowFrameBound::CurrentRow
        | WindowFrameBound::Preceding(None)
        | WindowFrameBound::Following(None) => {}
        WindowFrameBound::Preceding(Some(e)) | WindowFrameBound::Following(Some(e)) => {
            pushed.push(e);
        }
    }
}

fn rebuild_frame_bound(
    bound: &WindowFrameBound,
    drained: &mut std::vec::Drain<'_, Expr>,
) -> WindowFrameBound {
    match bound {
        WindowFrameBound::CurrentRow => WindowFrameBound::CurrentRow,
        WindowFrameBound::Preceding(None) => WindowFrameBound::Preceding(None),
        WindowFrameBound::Preceding(Some(_)) => {
            WindowFrameBound::Preceding(drained.next().map(Box::new))
        }
        WindowFrameBound::Following(None) => WindowFrameBound::Following(None),
        WindowFrameBound::Following(Some(_)) => {
            WindowFrameBound::Following(drained.next().map(Box::new))
        }
    }
}

fn pop_expr(results: &mut Vec<Expr>) -> Expr {
    results
        .pop()
        .unwrap_or_else(|| Expr::new(ExprKind::Literal(Literal::Null), Span::SYNTHETIC))
}

fn next_expr(drained: &mut std::vec::Drain<'_, Expr>) -> Expr {
    drained
        .next()
        .unwrap_or_else(|| Expr::new(ExprKind::Literal(Literal::Null), Span::SYNTHETIC))
}

impl Clone for Expr {
    fn clone(&self) -> Self {
        let mut tasks = vec![CloneTask::Visit(self)];
        let mut results: Vec<Expr> = Vec::new();

        while let Some(task) = tasks.pop() {
            match task {
                CloneTask::Visit(expr) => {
                    let span = expr.span;
                    match &expr.kind {
                        ExprKind::Ident(id) => {
                            results.push(Self::new(ExprKind::Ident(id.clone()), span));
                        }
                        ExprKind::QualifiedIdent(parts) => {
                            results.push(Self::new(ExprKind::QualifiedIdent(parts.clone()), span));
                        }
                        ExprKind::Literal(lit) => {
                            results.push(Self::new(ExprKind::Literal(lit.clone()), span));
                        }
                        ExprKind::Param(p) => {
                            results.push(Self::new(ExprKind::Param(p.clone()), span));
                        }
                        ExprKind::Interval(iv) => {
                            results.push(Self::new(ExprKind::Interval(iv.clone()), span));
                        }
                        ExprKind::TypedString(ts) => {
                            results.push(Self::new(ExprKind::TypedString(ts.clone()), span));
                        }
                        ExprKind::Exists { subquery, negated } => {
                            results.push(Self::new(
                                ExprKind::Exists {
                                    subquery: subquery.clone(),
                                    negated: *negated,
                                },
                                span,
                            ));
                        }
                        ExprKind::Subquery(q) => {
                            results.push(Self::new(ExprKind::Subquery(q.clone()), span));
                        }
                        ExprKind::Paren(inner) => {
                            tasks.push(CloneTask::BuildParen(span));
                            tasks.push(CloneTask::Visit(inner));
                        }
                        ExprKind::Unary { op, expr: inner } => {
                            tasks.push(CloneTask::BuildUnary(*op, span));
                            tasks.push(CloneTask::Visit(inner));
                        }
                        ExprKind::Binary { left, op, right } => {
                            tasks.push(CloneTask::BuildBinary(*op, span));
                            tasks.push(CloneTask::Visit(right));
                            tasks.push(CloneTask::Visit(left));
                        }
                        ExprKind::IsTest {
                            expr: inner,
                            test,
                            negated,
                        } => {
                            tasks.push(CloneTask::BuildIsTest(*test, *negated, span));
                            tasks.push(CloneTask::Visit(inner));
                        }
                        ExprKind::IsDistinctFrom {
                            left,
                            right,
                            negated,
                        } => {
                            tasks.push(CloneTask::BuildIsDistinctFrom(*negated, span));
                            tasks.push(CloneTask::Visit(right));
                            tasks.push(CloneTask::Visit(left));
                        }
                        ExprKind::Between(b) => {
                            tasks.push(CloneTask::BuildBetween(b.negated, span));
                            tasks.push(CloneTask::Visit(&b.high));
                            tasks.push(CloneTask::Visit(&b.low));
                            tasks.push(CloneTask::Visit(&b.expr));
                        }
                        ExprKind::InList(b) => {
                            tasks.push(CloneTask::BuildInList(b.negated, b.list.len(), span));
                            for item in b.list.iter().rev() {
                                tasks.push(CloneTask::Visit(item));
                            }
                            tasks.push(CloneTask::Visit(&b.expr));
                        }
                        ExprKind::InSubquery(b) => {
                            tasks.push(CloneTask::BuildInSubquery(b.negated, &b.subquery, span));
                            tasks.push(CloneTask::Visit(&b.expr));
                        }
                        ExprKind::Like(b) => {
                            tasks.push(CloneTask::BuildLike(
                                b.negated,
                                b.case_insensitive,
                                b.escape.is_some(),
                                span,
                            ));
                            if let Some(esc) = &b.escape {
                                tasks.push(CloneTask::Visit(esc));
                            }
                            tasks.push(CloneTask::Visit(&b.pattern));
                            tasks.push(CloneTask::Visit(&b.expr));
                        }
                        ExprKind::Cast(c) => {
                            tasks.push(CloneTask::BuildCast(c.kind, &c.ty, span));
                            tasks.push(CloneTask::Visit(&c.expr));
                        }
                        ExprKind::Case(c) => {
                            tasks.push(CloneTask::BuildCase {
                                has_operand: c.operand.is_some(),
                                when_count: c.whens.len(),
                                has_else: c.else_result.is_some(),
                                span,
                            });
                            if let Some(el) = &c.else_result {
                                tasks.push(CloneTask::Visit(el));
                            }
                            for w in c.whens.iter().rev() {
                                tasks.push(CloneTask::Visit(&w.result));
                                tasks.push(CloneTask::Visit(&w.condition));
                            }
                            if let Some(op) = &c.operand {
                                tasks.push(CloneTask::Visit(op));
                            }
                        }
                        ExprKind::Array { elements, named } => {
                            tasks.push(CloneTask::BuildArray(elements.len(), *named, span));
                            for el in elements.iter().rev() {
                                tasks.push(CloneTask::Visit(el));
                            }
                        }
                        ExprKind::Subscript { expr: base, index } => {
                            tasks.push(CloneTask::BuildSubscript(span));
                            tasks.push(CloneTask::Visit(index));
                            tasks.push(CloneTask::Visit(base));
                        }
                        ExprKind::Extract { field, expr: inner } => {
                            tasks.push(CloneTask::BuildExtract(field, span));
                            tasks.push(CloneTask::Visit(inner));
                        }
                        ExprKind::Substring(s) => {
                            tasks.push(CloneTask::BuildSubstring(s.for_len.is_some(), span));
                            if let Some(len) = &s.for_len {
                                tasks.push(CloneTask::Visit(len));
                            }
                            tasks.push(CloneTask::Visit(&s.from));
                            tasks.push(CloneTask::Visit(&s.expr));
                        }
                        ExprKind::Trim(t) => {
                            tasks.push(CloneTask::BuildTrim(t.kind, t.chars.is_some(), span));
                            if let Some(ch) = &t.chars {
                                tasks.push(CloneTask::Visit(ch));
                            }
                            tasks.push(CloneTask::Visit(&t.expr));
                        }
                        ExprKind::Position { needle, haystack } => {
                            tasks.push(CloneTask::BuildPosition(span));
                            tasks.push(CloneTask::Visit(haystack));
                            tasks.push(CloneTask::Visit(needle));
                        }
                        ExprKind::Function(f) => {
                            let mut children = Vec::new();
                            for arg in &f.args {
                                if let FunctionArg::Expr(e) = arg {
                                    children.push(e);
                                }
                            }
                            for ob in &f.within_group {
                                children.push(&ob.expr);
                            }
                            if let Some(flt) = &f.filter {
                                children.push(flt);
                            }
                            if let Some(WindowType::Spec(spec)) = &f.over {
                                for e in &spec.partition_by {
                                    children.push(e);
                                }
                                for ob in &spec.order_by {
                                    children.push(&ob.expr);
                                }
                                if let Some(frame) = &spec.frame {
                                    push_frame_bound_clone(&frame.start_bound, &mut children);
                                    if let Some(end) = &frame.end_bound {
                                        push_frame_bound_clone(end, &mut children);
                                    }
                                }
                            }
                            let count = children.len();
                            tasks.push(CloneTask::BuildFunction(f, count, span));
                            for child in children.into_iter().rev() {
                                tasks.push(CloneTask::Visit(child));
                            }
                        }
                    }
                }
                CloneTask::BuildParen(span) => {
                    let inner = pop_expr(&mut results);
                    results.push(Self::new(ExprKind::Paren(Box::new(inner)), span));
                }
                CloneTask::BuildUnary(op, span) => {
                    let inner = pop_expr(&mut results);
                    results.push(Self::new(
                        ExprKind::Unary {
                            op,
                            expr: Box::new(inner),
                        },
                        span,
                    ));
                }
                CloneTask::BuildBinary(op, span) => {
                    let right = pop_expr(&mut results);
                    let left = pop_expr(&mut results);
                    results.push(Self::new(
                        ExprKind::Binary {
                            left: Box::new(left),
                            op,
                            right: Box::new(right),
                        },
                        span,
                    ));
                }
                CloneTask::BuildIsTest(test, negated, span) => {
                    let inner = pop_expr(&mut results);
                    results.push(Self::new(
                        ExprKind::IsTest {
                            expr: Box::new(inner),
                            test,
                            negated,
                        },
                        span,
                    ));
                }
                CloneTask::BuildIsDistinctFrom(negated, span) => {
                    let right = pop_expr(&mut results);
                    let left = pop_expr(&mut results);
                    results.push(Self::new(
                        ExprKind::IsDistinctFrom {
                            left: Box::new(left),
                            right: Box::new(right),
                            negated,
                        },
                        span,
                    ));
                }
                CloneTask::BuildBetween(negated, span) => {
                    let high = pop_expr(&mut results);
                    let low = pop_expr(&mut results);
                    let expr = pop_expr(&mut results);
                    results.push(Self::new(
                        ExprKind::Between(Box::new(BetweenExpr {
                            expr,
                            negated,
                            low,
                            high,
                        })),
                        span,
                    ));
                }
                CloneTask::BuildInList(negated, list_len, span) => {
                    let start = results.len().saturating_sub(list_len + 1);
                    let mut drained = results.drain(start..);
                    let expr = next_expr(&mut drained);
                    let list: Vec<Expr> = drained.collect();
                    results.push(Self::new(
                        ExprKind::InList(Box::new(InListExpr {
                            expr,
                            negated,
                            list,
                        })),
                        span,
                    ));
                }
                CloneTask::BuildInSubquery(negated, subquery, span) => {
                    let expr = pop_expr(&mut results);
                    results.push(Self::new(
                        ExprKind::InSubquery(Box::new(InSubqueryExpr {
                            expr,
                            negated,
                            subquery: Box::new(subquery.clone()),
                        })),
                        span,
                    ));
                }
                CloneTask::BuildLike(negated, case_insensitive, has_escape, span) => {
                    let escape = if has_escape {
                        Some(pop_expr(&mut results))
                    } else {
                        None
                    };
                    let pattern = pop_expr(&mut results);
                    let expr = pop_expr(&mut results);
                    results.push(Self::new(
                        ExprKind::Like(Box::new(LikeExpr {
                            expr,
                            negated,
                            case_insensitive,
                            pattern,
                            escape,
                        })),
                        span,
                    ));
                }
                CloneTask::BuildCast(kind, ty, span) => {
                    let expr = pop_expr(&mut results);
                    results.push(Self::new(
                        ExprKind::Cast(Box::new(CastExpr {
                            kind,
                            expr,
                            ty: ty.clone(),
                        })),
                        span,
                    ));
                }
                CloneTask::BuildCase {
                    has_operand,
                    when_count,
                    has_else,
                    span,
                } => {
                    let total = usize::from(has_operand) + when_count * 2 + usize::from(has_else);
                    let start = results.len().saturating_sub(total);
                    let mut drained = results.drain(start..);
                    let operand = if has_operand {
                        Some(next_expr(&mut drained))
                    } else {
                        None
                    };
                    let mut whens = Vec::with_capacity(when_count);
                    for _ in 0..when_count {
                        let condition = next_expr(&mut drained);
                        let result = next_expr(&mut drained);
                        whens.push(CaseWhen { condition, result });
                    }
                    let else_result = if has_else {
                        Some(next_expr(&mut drained))
                    } else {
                        None
                    };
                    drop(drained);
                    results.push(Self::new(
                        ExprKind::Case(Box::new(CaseExpr {
                            operand,
                            whens,
                            else_result,
                        })),
                        span,
                    ));
                }
                CloneTask::BuildArray(len, named, span) => {
                    let start = results.len().saturating_sub(len);
                    let elements: Vec<Expr> = results.drain(start..).collect();
                    results.push(Self::new(ExprKind::Array { elements, named }, span));
                }
                CloneTask::BuildSubscript(span) => {
                    let index = pop_expr(&mut results);
                    let expr = pop_expr(&mut results);
                    results.push(Self::new(
                        ExprKind::Subscript {
                            expr: Box::new(expr),
                            index: Box::new(index),
                        },
                        span,
                    ));
                }
                CloneTask::BuildExtract(field, span) => {
                    let expr = pop_expr(&mut results);
                    results.push(Self::new(
                        ExprKind::Extract {
                            field: field.to_owned(),
                            expr: Box::new(expr),
                        },
                        span,
                    ));
                }
                CloneTask::BuildSubstring(has_for, span) => {
                    let for_len = if has_for {
                        Some(pop_expr(&mut results))
                    } else {
                        None
                    };
                    let from = pop_expr(&mut results);
                    let expr = pop_expr(&mut results);
                    results.push(Self::new(
                        ExprKind::Substring(Box::new(SubstringExpr {
                            expr,
                            from,
                            for_len,
                        })),
                        span,
                    ));
                }
                CloneTask::BuildTrim(kind, has_chars, span) => {
                    let chars = if has_chars {
                        Some(pop_expr(&mut results))
                    } else {
                        None
                    };
                    let expr = pop_expr(&mut results);
                    results.push(Self::new(
                        ExprKind::Trim(Box::new(TrimExpr { expr, kind, chars })),
                        span,
                    ));
                }
                CloneTask::BuildPosition(span) => {
                    let haystack = pop_expr(&mut results);
                    let needle = pop_expr(&mut results);
                    results.push(Self::new(
                        ExprKind::Position {
                            needle: Box::new(needle),
                            haystack: Box::new(haystack),
                        },
                        span,
                    ));
                }
                CloneTask::BuildFunction(f, count, span) => {
                    let start = results.len().saturating_sub(count);
                    let mut drained = results.drain(start..);
                    let mut args = Vec::with_capacity(f.args.len());
                    for arg in &f.args {
                        match arg {
                            FunctionArg::Wildcard(s) => args.push(FunctionArg::Wildcard(*s)),
                            FunctionArg::Expr(_) => {
                                args.push(FunctionArg::Expr(next_expr(&mut drained)));
                            }
                        }
                    }
                    let mut within_group = Vec::with_capacity(f.within_group.len());
                    for ob in &f.within_group {
                        within_group.push(OrderByExpr {
                            expr: next_expr(&mut drained),
                            asc: ob.asc,
                            nulls_first: ob.nulls_first,
                            span: ob.span,
                        });
                    }
                    let filter = f.filter.as_ref().map(|_| Box::new(next_expr(&mut drained)));
                    let over = match &f.over {
                        None => None,
                        Some(WindowType::Named(id)) => Some(WindowType::Named(id.clone())),
                        Some(WindowType::Spec(spec)) => {
                            let mut partition_by = Vec::with_capacity(spec.partition_by.len());
                            for _ in &spec.partition_by {
                                partition_by.push(next_expr(&mut drained));
                            }
                            let mut order_by = Vec::with_capacity(spec.order_by.len());
                            for ob in &spec.order_by {
                                order_by.push(OrderByExpr {
                                    expr: next_expr(&mut drained),
                                    asc: ob.asc,
                                    nulls_first: ob.nulls_first,
                                    span: ob.span,
                                });
                            }
                            let frame = spec.frame.as_ref().map(|fr| {
                                let start_bound =
                                    rebuild_frame_bound(&fr.start_bound, &mut drained);
                                let end_bound = fr
                                    .end_bound
                                    .as_ref()
                                    .map(|eb| rebuild_frame_bound(eb, &mut drained));
                                WindowFrame {
                                    units: fr.units,
                                    start_bound,
                                    end_bound,
                                    span: fr.span,
                                }
                            });
                            Some(WindowType::Spec(WindowSpec {
                                base_window: spec.base_window.clone(),
                                partition_by,
                                order_by,
                                frame,
                                span: spec.span,
                            }))
                        }
                    };
                    drop(drained);
                    results.push(Self::new(
                        ExprKind::Function(Box::new(FunctionCall {
                            name: f.name.clone(),
                            args,
                            duplicate_treatment: f.duplicate_treatment,
                            within_group,
                            filter,
                            over,
                        })),
                        span,
                    ));
                }
            }
        }

        pop_expr(&mut results)
    }
}

// ---------------------------------------------------------------------------
// Iterative Display for Expr, Query, Window types, OrderByExpr
// ---------------------------------------------------------------------------

enum FmtTask<'a> {
    Expr(&'a Expr),
    Query(&'a Query),
    SetExpr(&'a SetExpr),
    Select(&'a Select),
    SelectItem(&'a SelectItem),
    TableWithJoins(&'a TableWithJoins),
    TableFactor(&'a TableFactor),
    TableAlias(&'a TableAlias),
    Join(&'a Join),
    Cte(&'a Cte),
    NamedWindowDef(&'a NamedWindowDef),
    OrderBy(&'a OrderByExpr),
    WindowType(&'a WindowType),
    WindowSpec(&'a WindowSpec),
    WindowFrame(&'a WindowFrame),
    FrameBound(&'a WindowFrameBound),
    Ident(&'a Ident),
    SqlType(&'a SqlType),
    UnaryOp(AstUnaryOp),
    BinaryOp(AstBinaryOp),
    SingleQuoted(&'a str),
    Str(&'static str),
    Owned(&'a str),
}

fn push_comma_sep<'a, T>(
    tasks: &mut Vec<FmtTask<'a>>,
    items: &'a [T],
    make: impl Fn(&'a T) -> FmtTask<'a>,
) {
    for (i, item) in items.iter().enumerate().rev() {
        tasks.push(make(item));
        if i > 0 {
            tasks.push(FmtTask::Str(", "));
        }
    }
}

fn write_single_quoted(f: &mut fmt::Formatter<'_>, s: &str) -> fmt::Result {
    f.write_char('\'')?;
    for ch in s.chars() {
        if ch == '\'' {
            f.write_str("''")?;
        } else {
            f.write_char(ch)?;
        }
    }
    f.write_char('\'')
}

fn run_fmt_tasks<'a>(f: &mut fmt::Formatter<'_>, initial: FmtTask<'a>) -> fmt::Result {
    let mut tasks = vec![initial];
    while let Some(task) = tasks.pop() {
        match task {
            FmtTask::Str(s) => f.write_str(s)?,
            FmtTask::Owned(s) => f.write_str(s)?,
            FmtTask::SingleQuoted(s) => write_single_quoted(f, s)?,
            FmtTask::Ident(id) => fmt::Display::fmt(id, f)?,
            FmtTask::SqlType(ty) => fmt::Display::fmt(ty, f)?,
            FmtTask::UnaryOp(op) => fmt::Display::fmt(&op, f)?,
            FmtTask::BinaryOp(op) => fmt::Display::fmt(&op, f)?,
            FmtTask::OrderBy(ob) => {
                match ob.nulls_first {
                    Some(true) => tasks.push(FmtTask::Str(" NULLS FIRST")),
                    Some(false) => tasks.push(FmtTask::Str(" NULLS LAST")),
                    None => {}
                }
                match ob.asc {
                    Some(true) => tasks.push(FmtTask::Str(" ASC")),
                    Some(false) => tasks.push(FmtTask::Str(" DESC")),
                    None => {}
                }
                tasks.push(FmtTask::Expr(&ob.expr));
            }
            FmtTask::FrameBound(bound) => match bound {
                WindowFrameBound::CurrentRow => f.write_str("CURRENT ROW")?,
                WindowFrameBound::Preceding(None) => f.write_str("UNBOUNDED PRECEDING")?,
                WindowFrameBound::Preceding(Some(e)) => {
                    tasks.push(FmtTask::Str(" PRECEDING"));
                    tasks.push(FmtTask::Expr(e));
                }
                WindowFrameBound::Following(None) => f.write_str("UNBOUNDED FOLLOWING")?,
                WindowFrameBound::Following(Some(e)) => {
                    tasks.push(FmtTask::Str(" FOLLOWING"));
                    tasks.push(FmtTask::Expr(e));
                }
            },
            FmtTask::WindowFrame(frame) => {
                if let Some(end) = &frame.end_bound {
                    tasks.push(FmtTask::FrameBound(end));
                    tasks.push(FmtTask::Str(" AND "));
                    tasks.push(FmtTask::FrameBound(&frame.start_bound));
                    tasks.push(FmtTask::Str(" BETWEEN "));
                } else {
                    tasks.push(FmtTask::FrameBound(&frame.start_bound));
                    tasks.push(FmtTask::Str(" "));
                }
                tasks.push(FmtTask::Str(match frame.units {
                    WindowFrameUnits::Rows => "ROWS",
                    WindowFrameUnits::Range => "RANGE",
                }));
            }
            FmtTask::WindowSpec(spec) => {
                tasks.push(FmtTask::Str(")"));
                let mut need_space = false;
                let mut push_space_if_needed = |tasks: &mut Vec<FmtTask<'a>>| {
                    if need_space {
                        tasks.push(FmtTask::Str(" "));
                    }
                    need_space = true;
                };
                if let Some(frame) = &spec.frame {
                    push_space_if_needed(&mut tasks);
                    tasks.push(FmtTask::WindowFrame(frame));
                }
                if !spec.order_by.is_empty() {
                    push_space_if_needed(&mut tasks);
                    push_comma_sep(&mut tasks, &spec.order_by, FmtTask::OrderBy);
                    tasks.push(FmtTask::Str("ORDER BY "));
                }
                if !spec.partition_by.is_empty() {
                    push_space_if_needed(&mut tasks);
                    push_comma_sep(&mut tasks, &spec.partition_by, FmtTask::Expr);
                    tasks.push(FmtTask::Str("PARTITION BY "));
                }
                if let Some(base) = &spec.base_window {
                    push_space_if_needed(&mut tasks);
                    tasks.push(FmtTask::Ident(base));
                }
                tasks.push(FmtTask::Str("("));
            }
            FmtTask::WindowType(wt) => match wt {
                WindowType::Named(id) => tasks.push(FmtTask::Ident(id)),
                WindowType::Spec(spec) => tasks.push(FmtTask::WindowSpec(spec)),
            },
            FmtTask::Query(q) => {
                if let Some(offset) = &q.offset {
                    tasks.push(FmtTask::Expr(offset));
                    tasks.push(FmtTask::Str(" OFFSET "));
                }
                if let Some(limit) = &q.limit {
                    tasks.push(FmtTask::Expr(limit));
                    tasks.push(FmtTask::Str(" LIMIT "));
                }
                if !q.order_by.is_empty() {
                    push_comma_sep(&mut tasks, &q.order_by, FmtTask::OrderBy);
                    tasks.push(FmtTask::Str(" ORDER BY "));
                }
                tasks.push(FmtTask::SetExpr(&q.body));
                if !q.with.is_empty() {
                    tasks.push(FmtTask::Str(" "));
                    push_comma_sep(&mut tasks, &q.with, FmtTask::Cte);
                    tasks.push(FmtTask::Str("WITH "));
                }
            }
            FmtTask::Cte(cte) => {
                tasks.push(FmtTask::Str(")"));
                tasks.push(FmtTask::Query(&cte.query));
                tasks.push(FmtTask::Str(" AS ("));
                if !cte.columns.is_empty() {
                    tasks.push(FmtTask::Str(")"));
                    push_comma_sep(&mut tasks, &cte.columns, FmtTask::Ident);
                    tasks.push(FmtTask::Str(" ("));
                }
                tasks.push(FmtTask::Ident(&cte.name));
            }
            FmtTask::SetExpr(se) => match se {
                SetExpr::Select(sel) => tasks.push(FmtTask::Select(sel)),
                SetExpr::Values(rows, _) => {
                    for (i, row) in rows.iter().enumerate().rev() {
                        tasks.push(FmtTask::Str(")"));
                        push_comma_sep(&mut tasks, row, FmtTask::Expr);
                        tasks.push(FmtTask::Str("("));
                        if i > 0 {
                            tasks.push(FmtTask::Str(", "));
                        }
                    }
                    tasks.push(FmtTask::Str("VALUES "));
                }
                SetExpr::Query(q) => {
                    tasks.push(FmtTask::Str(")"));
                    tasks.push(FmtTask::Query(q));
                    tasks.push(FmtTask::Str("("));
                }
                SetExpr::SetOp(chain) => {
                    for branch in chain.ops.iter().rev() {
                        tasks.push(FmtTask::SetExpr(&branch.right));
                        let op_str = match (branch.op, branch.all) {
                            (SetOp::Union, true) => " UNION ALL ",
                            (SetOp::Union, false) => " UNION ",
                            (SetOp::Intersect, _) => " INTERSECT ",
                            (SetOp::Except, _) => " EXCEPT ",
                        };
                        tasks.push(FmtTask::Str(op_str));
                    }
                    tasks.push(FmtTask::SetExpr(&chain.first));
                }
            },
            FmtTask::Select(sel) => {
                if !sel.named_windows.is_empty() {
                    push_comma_sep(&mut tasks, &sel.named_windows, FmtTask::NamedWindowDef);
                    tasks.push(FmtTask::Str(" WINDOW "));
                }
                if let Some(having) = &sel.having {
                    tasks.push(FmtTask::Expr(having));
                    tasks.push(FmtTask::Str(" HAVING "));
                }
                if !sel.group_by.is_empty() {
                    push_comma_sep(&mut tasks, &sel.group_by, FmtTask::Expr);
                    tasks.push(FmtTask::Str(" GROUP BY "));
                }
                if let Some(where_clause) = &sel.selection {
                    tasks.push(FmtTask::Expr(where_clause));
                    tasks.push(FmtTask::Str(" WHERE "));
                }
                if !sel.from.is_empty() {
                    push_comma_sep(&mut tasks, &sel.from, FmtTask::TableWithJoins);
                    tasks.push(FmtTask::Str(" FROM "));
                }
                push_comma_sep(&mut tasks, &sel.projection, FmtTask::SelectItem);
                tasks.push(FmtTask::Str(if sel.distinct {
                    "SELECT DISTINCT "
                } else {
                    "SELECT "
                }));
            }
            FmtTask::SelectItem(item) => match item {
                SelectItem::Wildcard(_) => f.write_str("*")?,
                SelectItem::QualifiedWildcard(id, _) => {
                    tasks.push(FmtTask::Str(".*"));
                    tasks.push(FmtTask::Ident(id));
                }
                SelectItem::Expr { expr, alias } => {
                    if let Some(al) = alias {
                        tasks.push(FmtTask::Ident(al));
                        tasks.push(FmtTask::Str(" AS "));
                    }
                    tasks.push(FmtTask::Expr(expr));
                }
            },
            FmtTask::TableWithJoins(twj) => {
                for j in twj.joins.iter().rev() {
                    tasks.push(FmtTask::Join(j));
                    tasks.push(FmtTask::Str(" "));
                }
                tasks.push(FmtTask::TableFactor(&twj.relation));
            }
            FmtTask::TableAlias(al) => {
                if !al.columns.is_empty() {
                    tasks.push(FmtTask::Str(")"));
                    push_comma_sep(&mut tasks, &al.columns, FmtTask::Ident);
                    tasks.push(FmtTask::Str(" ("));
                }
                tasks.push(FmtTask::Ident(&al.name));
                tasks.push(FmtTask::Str(" AS "));
            }
            FmtTask::TableFactor(tf) => match tf {
                TableFactor::Table { name, alias, .. } => {
                    if let Some(al) = alias {
                        tasks.push(FmtTask::TableAlias(al));
                    }
                    tasks.push(FmtTask::Ident(name));
                }
                TableFactor::Derived {
                    subquery, alias, ..
                } => {
                    if let Some(al) = alias {
                        tasks.push(FmtTask::TableAlias(al));
                    }
                    tasks.push(FmtTask::Str(")"));
                    tasks.push(FmtTask::Query(subquery));
                    tasks.push(FmtTask::Str("("));
                }
                TableFactor::NestedJoin { inner, alias, .. } => {
                    if let Some(al) = alias {
                        tasks.push(FmtTask::TableAlias(al));
                    }
                    tasks.push(FmtTask::Str(")"));
                    tasks.push(FmtTask::TableWithJoins(inner));
                    tasks.push(FmtTask::Str("("));
                }
                TableFactor::Unnest { exprs, alias, .. } => {
                    if let Some(al) = alias {
                        tasks.push(FmtTask::TableAlias(al));
                    }
                    tasks.push(FmtTask::Str(")"));
                    push_comma_sep(&mut tasks, exprs, FmtTask::Expr);
                    tasks.push(FmtTask::Str("UNNEST("));
                }
            },
            FmtTask::Join(j) => {
                match &j.constraint {
                    JoinConstraint::None => {}
                    JoinConstraint::On(e) => {
                        tasks.push(FmtTask::Expr(e));
                        tasks.push(FmtTask::Str(" ON "));
                    }
                    JoinConstraint::Using(cols) => {
                        tasks.push(FmtTask::Str(")"));
                        push_comma_sep(&mut tasks, cols, FmtTask::Ident);
                        tasks.push(FmtTask::Str(" USING ("));
                    }
                }
                tasks.push(FmtTask::TableFactor(&j.relation));
                tasks.push(FmtTask::Str(match j.op {
                    JoinOp::Inner => "JOIN ",
                    JoinOp::Left => "LEFT JOIN ",
                    JoinOp::Right => "RIGHT JOIN ",
                    JoinOp::Full => "FULL JOIN ",
                    JoinOp::Cross => "CROSS JOIN ",
                }));
            }
            FmtTask::NamedWindowDef(def) => {
                match &def.expr {
                    NamedWindowExpr::Named(id) => tasks.push(FmtTask::Ident(id)),
                    NamedWindowExpr::Spec(spec) => tasks.push(FmtTask::WindowSpec(spec)),
                }
                tasks.push(FmtTask::Str(" AS "));
                tasks.push(FmtTask::Ident(&def.name));
            }
            FmtTask::Expr(expr) => match &expr.kind {
                ExprKind::Ident(id) => tasks.push(FmtTask::Ident(id)),
                ExprKind::QualifiedIdent(parts) => {
                    for (i, part) in parts.iter().enumerate().rev() {
                        tasks.push(FmtTask::Ident(part));
                        if i > 0 {
                            tasks.push(FmtTask::Str("."));
                        }
                    }
                }
                ExprKind::Literal(lit) => match lit {
                    Literal::Number(s) => f.write_str(s)?,
                    Literal::String(s) => write_single_quoted(f, s)?,
                    Literal::HexString(s) => {
                        f.write_str("X'")?;
                        f.write_str(s)?;
                        f.write_char('\'')?;
                    }
                    Literal::Bool(true) => f.write_str("true")?,
                    Literal::Bool(false) => f.write_str("false")?,
                    Literal::Null => f.write_str("NULL")?,
                },
                ExprKind::Param(p) => {
                    write!(f, "{{{}:{}}}", p.name, p.ty_name)?;
                }
                ExprKind::Paren(inner) => {
                    tasks.push(FmtTask::Str(")"));
                    tasks.push(FmtTask::Expr(inner));
                    tasks.push(FmtTask::Str("("));
                }
                ExprKind::Unary { op, expr: inner } => {
                    tasks.push(FmtTask::Expr(inner));
                    if matches!(op, AstUnaryOp::Not) {
                        tasks.push(FmtTask::Str(" "));
                    }
                    tasks.push(FmtTask::UnaryOp(*op));
                }
                ExprKind::Binary { left, op, right } => {
                    tasks.push(FmtTask::Expr(right));
                    tasks.push(FmtTask::Str(" "));
                    tasks.push(FmtTask::BinaryOp(*op));
                    tasks.push(FmtTask::Str(" "));
                    tasks.push(FmtTask::Expr(left));
                }
                ExprKind::IsTest {
                    expr: inner,
                    test,
                    negated,
                } => {
                    tasks.push(FmtTask::Str(match test {
                        IsTestKind::Null => "NULL",
                        IsTestKind::True => "TRUE",
                        IsTestKind::False => "FALSE",
                        IsTestKind::Unknown => "UNKNOWN",
                    }));
                    if *negated {
                        tasks.push(FmtTask::Str("NOT "));
                    }
                    tasks.push(FmtTask::Str(" IS "));
                    tasks.push(FmtTask::Expr(inner));
                }
                ExprKind::IsDistinctFrom {
                    left,
                    right,
                    negated,
                } => {
                    tasks.push(FmtTask::Expr(right));
                    tasks.push(FmtTask::Str(if *negated {
                        " IS NOT DISTINCT FROM "
                    } else {
                        " IS DISTINCT FROM "
                    }));
                    tasks.push(FmtTask::Expr(left));
                }
                ExprKind::Between(b) => {
                    tasks.push(FmtTask::Expr(&b.high));
                    tasks.push(FmtTask::Str(" AND "));
                    tasks.push(FmtTask::Expr(&b.low));
                    tasks.push(FmtTask::Str(if b.negated {
                        " NOT BETWEEN "
                    } else {
                        " BETWEEN "
                    }));
                    tasks.push(FmtTask::Expr(&b.expr));
                }
                ExprKind::InList(b) => {
                    tasks.push(FmtTask::Str(")"));
                    push_comma_sep(&mut tasks, &b.list, FmtTask::Expr);
                    tasks.push(FmtTask::Str(if b.negated { " NOT IN (" } else { " IN (" }));
                    tasks.push(FmtTask::Expr(&b.expr));
                }
                ExprKind::InSubquery(b) => {
                    tasks.push(FmtTask::Str(")"));
                    tasks.push(FmtTask::Query(&b.subquery));
                    tasks.push(FmtTask::Str(if b.negated { " NOT IN (" } else { " IN (" }));
                    tasks.push(FmtTask::Expr(&b.expr));
                }
                ExprKind::Like(b) => {
                    if let Some(esc) = &b.escape {
                        tasks.push(FmtTask::Expr(esc));
                        tasks.push(FmtTask::Str(" ESCAPE "));
                    }
                    tasks.push(FmtTask::Expr(&b.pattern));
                    tasks.push(FmtTask::Str(match (b.negated, b.case_insensitive) {
                        (false, false) => " LIKE ",
                        (true, false) => " NOT LIKE ",
                        (false, true) => " ILIKE ",
                        (true, true) => " NOT ILIKE ",
                    }));
                    tasks.push(FmtTask::Expr(&b.expr));
                }
                ExprKind::Cast(c) => match c.kind {
                    CastKind::DoubleColon => {
                        tasks.push(FmtTask::SqlType(&c.ty));
                        tasks.push(FmtTask::Str("::"));
                        tasks.push(FmtTask::Expr(&c.expr));
                    }
                    CastKind::Cast | CastKind::TryCast | CastKind::SafeCast => {
                        tasks.push(FmtTask::Str(")"));
                        tasks.push(FmtTask::SqlType(&c.ty));
                        tasks.push(FmtTask::Str(" AS "));
                        tasks.push(FmtTask::Expr(&c.expr));
                        tasks.push(FmtTask::Str(match c.kind {
                            CastKind::Cast => "CAST(",
                            CastKind::TryCast => "TRY_CAST(",
                            CastKind::SafeCast => "SAFE_CAST(",
                            CastKind::DoubleColon => "",
                        }));
                    }
                },
                ExprKind::Case(c) => {
                    tasks.push(FmtTask::Str(" END"));
                    if let Some(el) = &c.else_result {
                        tasks.push(FmtTask::Expr(el));
                        tasks.push(FmtTask::Str(" ELSE "));
                    }
                    for w in c.whens.iter().rev() {
                        tasks.push(FmtTask::Expr(&w.result));
                        tasks.push(FmtTask::Str(" THEN "));
                        tasks.push(FmtTask::Expr(&w.condition));
                        tasks.push(FmtTask::Str(" WHEN "));
                    }
                    if let Some(op) = &c.operand {
                        tasks.push(FmtTask::Expr(op));
                        tasks.push(FmtTask::Str(" "));
                    }
                    tasks.push(FmtTask::Str("CASE"));
                }
                ExprKind::Array { elements, named } => {
                    tasks.push(FmtTask::Str("]"));
                    push_comma_sep(&mut tasks, elements, FmtTask::Expr);
                    tasks.push(FmtTask::Str(if *named { "ARRAY[" } else { "[" }));
                }
                ExprKind::Subscript { expr: base, index } => {
                    tasks.push(FmtTask::Str("]"));
                    tasks.push(FmtTask::Expr(index));
                    tasks.push(FmtTask::Str("["));
                    tasks.push(FmtTask::Expr(base));
                }
                ExprKind::Interval(iv) => {
                    if let Some(unit) = &iv.unit {
                        tasks.push(FmtTask::Owned(unit));
                        tasks.push(FmtTask::Str(" "));
                    }
                    match &iv.value {
                        IntervalValue::String(s) => tasks.push(FmtTask::SingleQuoted(s)),
                        IntervalValue::SignedNumber { text, negative } => {
                            tasks.push(FmtTask::Owned(text));
                            if *negative {
                                tasks.push(FmtTask::Str("-"));
                            }
                        }
                    }
                    tasks.push(FmtTask::Str("INTERVAL "));
                }
                ExprKind::TypedString(ts) => {
                    tasks.push(FmtTask::SingleQuoted(&ts.value));
                    tasks.push(FmtTask::Str(" "));
                    tasks.push(FmtTask::SqlType(&ts.ty));
                }
                ExprKind::Extract { field, expr: inner } => {
                    tasks.push(FmtTask::Str(")"));
                    tasks.push(FmtTask::Expr(inner));
                    tasks.push(FmtTask::Str(" FROM "));
                    tasks.push(FmtTask::Owned(field));
                    tasks.push(FmtTask::Str("EXTRACT("));
                }
                ExprKind::Substring(s) => {
                    tasks.push(FmtTask::Str(")"));
                    if let Some(len) = &s.for_len {
                        tasks.push(FmtTask::Expr(len));
                        tasks.push(FmtTask::Str(" FOR "));
                    }
                    tasks.push(FmtTask::Expr(&s.from));
                    tasks.push(FmtTask::Str(" FROM "));
                    tasks.push(FmtTask::Expr(&s.expr));
                    tasks.push(FmtTask::Str("SUBSTRING("));
                }
                ExprKind::Trim(t) => {
                    tasks.push(FmtTask::Str(")"));
                    tasks.push(FmtTask::Expr(&t.expr));
                    match (t.kind, &t.chars) {
                        (TrimKind::Both, None) => {}
                        (TrimKind::Both, Some(ch)) => {
                            tasks.push(FmtTask::Str(" FROM "));
                            tasks.push(FmtTask::Expr(ch));
                        }
                        (TrimKind::Leading, None) => {
                            tasks.push(FmtTask::Str("LEADING FROM "));
                        }
                        (TrimKind::Leading, Some(ch)) => {
                            tasks.push(FmtTask::Str(" FROM "));
                            tasks.push(FmtTask::Expr(ch));
                            tasks.push(FmtTask::Str("LEADING "));
                        }
                        (TrimKind::Trailing, None) => {
                            tasks.push(FmtTask::Str("TRAILING FROM "));
                        }
                        (TrimKind::Trailing, Some(ch)) => {
                            tasks.push(FmtTask::Str(" FROM "));
                            tasks.push(FmtTask::Expr(ch));
                            tasks.push(FmtTask::Str("TRAILING "));
                        }
                    }
                    tasks.push(FmtTask::Str("TRIM("));
                }
                ExprKind::Position { needle, haystack } => {
                    tasks.push(FmtTask::Str(")"));
                    tasks.push(FmtTask::Expr(haystack));
                    tasks.push(FmtTask::Str(" IN "));
                    tasks.push(FmtTask::Expr(needle));
                    tasks.push(FmtTask::Str("POSITION("));
                }
                ExprKind::Function(func) => {
                    if let Some(over) = &func.over {
                        tasks.push(FmtTask::WindowType(over));
                        tasks.push(FmtTask::Str(" OVER "));
                    }
                    if let Some(flt) = &func.filter {
                        tasks.push(FmtTask::Str(")"));
                        tasks.push(FmtTask::Expr(flt));
                        tasks.push(FmtTask::Str(" FILTER (WHERE "));
                    }
                    if !func.within_group.is_empty() {
                        tasks.push(FmtTask::Str(")"));
                        push_comma_sep(&mut tasks, &func.within_group, FmtTask::OrderBy);
                        tasks.push(FmtTask::Str(" WITHIN GROUP (ORDER BY "));
                    }
                    tasks.push(FmtTask::Str(")"));
                    for (i, arg) in func.args.iter().enumerate().rev() {
                        match arg {
                            FunctionArg::Wildcard(_) => tasks.push(FmtTask::Str("*")),
                            FunctionArg::Expr(e) => tasks.push(FmtTask::Expr(e)),
                        }
                        if i > 0 {
                            tasks.push(FmtTask::Str(", "));
                        }
                    }
                    match func.duplicate_treatment {
                        Some(DuplicateTreatment::Distinct) => tasks.push(FmtTask::Str("DISTINCT ")),
                        Some(DuplicateTreatment::All) => tasks.push(FmtTask::Str("ALL ")),
                        None => {}
                    }
                    tasks.push(FmtTask::Str("("));
                    for (i, part) in func.name.iter().enumerate().rev() {
                        tasks.push(FmtTask::Ident(part));
                        if i > 0 {
                            tasks.push(FmtTask::Str("."));
                        }
                    }
                }
                ExprKind::Exists { subquery, negated } => {
                    tasks.push(FmtTask::Str(")"));
                    tasks.push(FmtTask::Query(subquery));
                    tasks.push(FmtTask::Str(if *negated {
                        "NOT EXISTS ("
                    } else {
                        "EXISTS ("
                    }));
                }
                ExprKind::Subquery(q) => {
                    tasks.push(FmtTask::Str(")"));
                    tasks.push(FmtTask::Query(q));
                    tasks.push(FmtTask::Str("("));
                }
            },
        }
    }
    Ok(())
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        run_fmt_tasks(f, FmtTask::Expr(self))
    }
}

impl fmt::Display for OrderByExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        run_fmt_tasks(f, FmtTask::OrderBy(self))
    }
}

impl fmt::Display for WindowFrameBound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        run_fmt_tasks(f, FmtTask::FrameBound(self))
    }
}

impl fmt::Display for WindowFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        run_fmt_tasks(f, FmtTask::WindowFrame(self))
    }
}

impl fmt::Display for WindowSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        run_fmt_tasks(f, FmtTask::WindowSpec(self))
    }
}

impl fmt::Display for WindowType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        run_fmt_tasks(f, FmtTask::WindowType(self))
    }
}

impl fmt::Display for Query {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        run_fmt_tasks(f, FmtTask::Query(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const _: () = assert!(size_of::<Expr>() <= 48);

    #[test]
    fn ident_canonical_and_display() {
        let unquoted = Ident {
            value: "TraceId".to_owned(),
            quoted: false,
            span: Span::new(1, 1),
        };
        assert_eq!(unquoted.canonical(), "traceid");
        assert_eq!(unquoted.to_string(), "TraceId");

        let quoted = Ident {
            value: "a\"b".to_owned(),
            quoted: true,
            span: Span::new(1, 1),
        };
        assert_eq!(quoted.canonical(), "a\"b");
        assert_eq!(quoted.to_string(), "\"a\"\"b\"");
        assert!(Ident::synthetic_quoted("\0x").is_internal());
    }

    #[test]
    fn display_contracts_for_types_params_and_windows() {
        assert_eq!(
            SqlType::Decimal {
                spelling: "DECIMAL",
                precision: Some(10),
                scale: Some(2),
            }
            .to_string(),
            "DECIMAL(10, 2)"
        );
        assert_eq!(
            SqlType::Timestamp {
                precision: Some(9),
                with_tz: Some(true),
            }
            .to_string(),
            "TIMESTAMP(9) WITH TIME ZONE"
        );

        let p = Expr::new(
            ExprKind::Param(Box::new(ParamExpr {
                name: "limit".to_owned(),
                ty_name: "Int".to_owned(),
                ty_span: Span::new(1, 8),
                index: 1,
            })),
            Span::new(1, 1),
        );
        assert_eq!(p.to_string(), "{limit:Int}");

        let w = Expr::new(
            ExprKind::Function(Box::new(FunctionCall {
                name: vec![Ident::synthetic("sum")],
                args: vec![FunctionArg::Expr(Expr::new(
                    ExprKind::Ident(Ident::synthetic("x")),
                    Span::SYNTHETIC,
                ))],
                duplicate_treatment: None,
                within_group: Vec::new(),
                filter: None,
                over: Some(WindowType::Spec(WindowSpec {
                    base_window: None,
                    partition_by: vec![],
                    order_by: vec![OrderByExpr {
                        expr: Expr::new(ExprKind::Ident(Ident::synthetic("a")), Span::SYNTHETIC),
                        asc: Some(false),
                        nulls_first: None,
                        span: Span::SYNTHETIC,
                    }],
                    frame: Some(WindowFrame {
                        units: WindowFrameUnits::Rows,
                        start_bound: WindowFrameBound::Preceding(None),
                        end_bound: Some(WindowFrameBound::CurrentRow),
                        span: Span::SYNTHETIC,
                    }),
                    span: Span::SYNTHETIC,
                })),
            })),
            Span::SYNTHETIC,
        );
        assert_eq!(
            w.to_string(),
            "sum(x) OVER (ORDER BY a DESC ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)"
        );
    }

    #[test]
    fn ast_expr_clone_drop_and_display_512_deep_on_2mib_stack() {
        let handle = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let leaf = || {
                    Expr::new(
                        ExprKind::Literal(Literal::Number("1".to_owned())),
                        Span::new(1, 1),
                    )
                };
                let depth = 1_000;

                // 1. Left-deep Binary
                let mut left_bin = leaf();
                for _ in 0..depth {
                    left_bin = Expr::new(
                        ExprKind::Binary {
                            left: Box::new(left_bin),
                            op: AstBinaryOp::Plus,
                            right: Box::new(leaf()),
                        },
                        Span::new(1, 1),
                    );
                }
                let left_bin_cloned = left_bin.clone();
                let s1 = left_bin.to_string();
                let s2 = left_bin_cloned.to_string();
                assert_eq!(s1, s2);
                assert_eq!(s1.matches(" + ").count(), depth);
                drop(left_bin_cloned);
                drop(left_bin);

                // 2. Right-deep Binary
                let mut right_bin = leaf();
                for _ in 0..depth {
                    right_bin = Expr::new(
                        ExprKind::Binary {
                            left: Box::new(leaf()),
                            op: AstBinaryOp::Concat,
                            right: Box::new(right_bin),
                        },
                        Span::new(1, 1),
                    );
                }
                let right_bin_cloned = right_bin.clone();
                assert_eq!(right_bin.to_string(), right_bin_cloned.to_string());
                drop(right_bin_cloned);
                drop(right_bin);

                // 3. Deep Paren
                let mut paren = leaf();
                for _ in 0..depth {
                    paren = Expr::new(ExprKind::Paren(Box::new(paren)), Span::new(1, 1));
                }
                let paren_cloned = paren.clone();
                assert_eq!(paren.to_string(), paren_cloned.to_string());
                drop(paren_cloned);
                drop(paren);

                // 4. Deep Cast
                let mut cast = leaf();
                for _ in 0..depth {
                    cast = Expr::new(
                        ExprKind::Cast(Box::new(CastExpr {
                            kind: CastKind::DoubleColon,
                            expr: cast,
                            ty: SqlType::Int {
                                spelling: "BIGINT",
                                width: None,
                            },
                        })),
                        Span::new(1, 1),
                    );
                }
                let cast_cloned = cast.clone();
                assert_eq!(cast.to_string(), cast_cloned.to_string());
                drop(cast_cloned);
                drop(cast);

                // 5. Left-deep and Right-deep Subscript
                let mut left_sub = leaf();
                for _ in 0..depth {
                    left_sub = Expr::new(
                        ExprKind::Subscript {
                            expr: Box::new(left_sub),
                            index: Box::new(leaf()),
                        },
                        Span::new(1, 1),
                    );
                }
                let left_sub_cloned = left_sub.clone();
                assert_eq!(left_sub.to_string(), left_sub_cloned.to_string());
                drop(left_sub_cloned);
                drop(left_sub);

                let mut right_sub = leaf();
                for _ in 0..depth {
                    right_sub = Expr::new(
                        ExprKind::Subscript {
                            expr: Box::new(leaf()),
                            index: Box::new(right_sub),
                        },
                        Span::new(1, 1),
                    );
                }
                let right_sub_cloned = right_sub.clone();
                assert_eq!(right_sub.to_string(), right_sub_cloned.to_string());
                drop(right_sub_cloned);
                drop(right_sub);

                // 6. Deep Unary
                let mut unary = leaf();
                for _ in 0..depth {
                    unary = Expr::new(
                        ExprKind::Unary {
                            op: AstUnaryOp::Minus,
                            expr: Box::new(unary),
                        },
                        Span::new(1, 1),
                    );
                }
                let unary_cloned = unary.clone();
                assert_eq!(unary.to_string(), unary_cloned.to_string());
                drop(unary_cloned);
                drop(unary);
            })
            .expect("spawn 2 MiB thread");

        handle
            .join()
            .expect("2 MiB thread completed without overflow");
    }

    #[test]
    fn literal_debug_redacts_string_and_hex_payloads() {
        let s = Literal::String("secret-prompt".to_owned());
        let s_dbg = format!("{s:?}");
        assert_eq!(s_dbg, "String(<13 bytes>)");
        assert!(!s_dbg.contains("secret-prompt"));

        let h = Literal::HexString("deadbeef".to_owned());
        let h_dbg = format!("{h:?}");
        assert_eq!(h_dbg, "HexString(<8 chars>)");
        assert!(!h_dbg.contains("deadbeef"));

        assert_eq!(
            format!("{:?}", Literal::Number("42".to_owned())),
            r#"Number("42")"#
        );
        assert_eq!(format!("{:?}", Literal::Bool(true)), "Bool(true)");
        assert_eq!(format!("{:?}", Literal::Null), "Null");
    }
}
