# Track QE — Custom Pure-Rust SQL & Filter DSL Parser (Removing `sqlparser`)

## Summary

Replace the `sqlparser` dependency in `cetra-query` with a clean, zero-dependency, pure-Rust lexer, recursive-descent SQL statement parser, and Matklad-style Pratt expression parser (`crates/query/src/syntax/`) tailored strictly to Cetra's Filter DSL and Shape B analytical SQL. When complete, `cetra-query` owns 100% of its frontend and AST, `sqlparser` (along with `sqlparser_derive`, duplicate `syn v3`, `recursive`, `stacker`, `psm`, and its `cc` build pipeline) is removed from the workspace, ~2,200 lines of `sqlparser` rejection boilerplate and manual iterative AST cloning in `validate.rs` and `binder.rs` are deleted, and `docs/spec/05-query.md`, `docs/mvp-decisions.md`, `docs/roadmap.md`, and `AGENTS.md` are updated to reflect the native parser and its tightened grammar and operator budget.

## Prerequisites

- Base branch: `origin/main` (`5c54765`), checked out in a dedicated git worktree `.claude/worktrees/custom-sql-parser` on branch `custom-sql-parser`.
- Track QE M1–M8 complete (`cetra-column` and `cetra-query` live, DataFusion removed).
- Rust toolchain and `just` installed (`cargo nextest`, `cargo clippy`, `cargo deny`).

## Read first

- `docs/spec/05-query.md` § Filter DSL, § SQL console (Sandbox, Parameters), § Errors
- `docs/mvp-decisions.md` entries `D95`, `D97`, `D99`, `D100`, `D-A2-1`, `D-A2-2`, `D-QE-1`, `D-QE-4`
- `crates/query/src/lib.rs` (note `#![forbid(unsafe_code)]` and `#![warn(missing_docs)]`)
- `crates/query/src/text.rs` (limits, `DENIED_FUNCTIONS`, position helpers)
- `crates/query/src/filter.rs` (Filter DSL allow-list, score rewrites, `TRY_CAST` rewrite)
- `crates/query/src/bind.rs` (scalar expression & `SqlType` binding, `ExprResolver`)
- `crates/query/src/sql/params.rs` (`{name:Type}` parameter validation and JSON conversion)
- `crates/query/src/sql/validate.rs` (sandbox table/CTE/function validation)
- `crates/query/src/sql/binder.rs` (Shape B SQL binder, pre-coercion, `default_expr_name`, stack-safety tests)
- `crates/query/src/eval.rs` (around line 5849, `wired_dispatch_and_reservation_postconditions`)
- `crates/query/src/fuzz_entry.rs` (`fuzz_query_expr`, `fuzz_sql`)

## What it is, and what it is not

**What works when done:**
- Complete pure-Rust lexer, AST, Pratt expression parser, and recursive-descent Shape B SQL parser under `crates/query/src/syntax/`.
- All Filter DSL expressions (`traces`, `spans`, `sessions`, `scores`), score functions (`score`, `score_label`, `has_score`), `TRY_CAST` rewrite, and exact 1-based Unicode-char error positions pointing at the offending leading keyword/token.
- All Shape B SQL queries: `SELECT [ALL|DISTINCT]`, `WITH` non-recursive CTEs (with optional column lists), `VALUES`, flat `UNION [ALL|DISTINCT]` / `INTERSECT [DISTINCT]` / `EXCEPT [DISTINCT]`, `FROM` (tables, unaliased/aliased derived tables, parenthesized joins, `UNNEST` in `SELECT`/`FROM`/comma/`CROSS JOIN`), `INNER`/`LEFT`/`RIGHT`/`FULL`/`CROSS` joins (`ON` / `USING`), `WHERE`, `GROUP BY`, `HAVING`, `WINDOW`, `ORDER BY ... [ASC|DESC] [NULLS FIRST|LAST]`, `LIMIT ... OFFSET ...` / `OFFSET ... [ROW|ROWS] LIMIT ...`, plain `EXPLAIN <query>`, optional trailing `;`, native `{name:Type}` placeholders, and all SQL special expression forms (`CASE`, `CAST`/`TRY_CAST`/`SAFE_CAST`/`::`, `EXTRACT`, `SUBSTRING`, `TRIM`, `POSITION`, `CEIL`/`FLOOR`, `INTERVAL`, typed `DATE`/`TIMESTAMP` literals, `->`/`->>`, `[]`, `@>`, `||`, `FILTER (WHERE ...)`, `WITHIN GROUP (ORDER BY ...)`, `OVER (...)`).
- Stack-safe parsing, cloning, displaying, and dropping of 512-operator chains (`+`, `||`, `::`, `[]`, unary, `UNION ALL`) on a 2 MiB thread stack without `stacker`/`psm`.
- Linear-time (`O(n)`) rejection of pathological dotted chains (issue #189) and deeply nested parentheses in `FROM`/`WHERE`.
- Zero `sqlparser` references in `Cargo.toml`, `crates/query/Cargo.toml`, `Cargo.lock`, or source files; all existing Rust, web, SDK, CLI, docs, and fuzz corpus/regression replay tests green.

**What it is not (out of scope):**
- Not a multi-dialect SQL parser: DDL, DML (`INSERT`/`UPDATE`/`DELETE`/`MERGE`), DCL, transactions, stored procedures, triggers, `WITH RECURSIVE`, `LATERAL`, `ROLLUP`/`CUBE`/`GROUPING SETS`, `PIVOT`/`UNPIVOT`, `TABLESAMPLE`, `SELECT INTO`, `DISTINCT ON`, `QUALIFY`, `PREWHERE`, `FETCH FIRST`, `GROUPS`/non-default `RANGE` window frames, pipe syntax (`|>`), and table functions are rejected with clear positioned diagnostics.
- Deliberately dropped undocumented dialect extras (user answer A1): Snowflake `:` JSON path access (`x:foo[0]`), MySQL `LIMIT offset, count`, and Oracle `MINUS` alias for `EXCEPT`.
- No changes to `cetra-query`'s logical IR (`LogicalPlan`), optimizer, executor, encoders, `cetra-column`, `cetra-storage` runtime logic, `cetra-server`, or `web/`.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D95 | Filter limits (4 KiB, 128 ops), SQL limits (64 KiB, 512 ops), parser recursion limit 50. |
| D97 | Filter-only score functions (`score`, `score_label`, `has_score`), max 8 distinct score names per filter. |
| D99 | `{name:Type}` typed parameters (`String`, `Int`, `Float`, `Bool`, `Timestamp`), raw `$1`/`?` rejected. |
| D100 | Filter casts (`CAST(x AS t)` and `x::t`) restricted to 5 types and compiled to `TRY_CAST`. |
| D-A2-1 | `MAX_TABLES = 32` per statement (each `INTERSECT`/`EXCEPT` counts as 1), pipe syntax `|>` rejected. **Amended by D-QE-16:** operator budget tightened to operators that actually exist in our grammar. |
| D-A2-2 | 20 `DENIED_FUNCTIONS` rejected with a dedicated message. |
| D-QE-1 | Pure-Rust `cetra-query` engine. **Amended by D-QE-16:** replace `sqlparser` with our own pure-Rust parser. |
| D-QE-4 | Shape B analytical SQL surface and curated function allow-list. |
| D-QE-16 *(new)* | Replace `sqlparser` with a clean, zero-dependency, hand-written lexer + recursive-descent SQL parser + Pratt expression parser in `cetra-query::syntax`. Drop undocumented extras (`:` JSON paths, `LIMIT offset, count`, `MINUS`), point errors at leading keywords, restrict `{name:Type}` names to ASCII `[A-Za-z_][A-Za-z0-9_]*`, and tighten spec 05's operator budget to our actual grammar. |

**User answers recorded before planning:**
1. **Undocumented dialect extras (A1):** Drop Snowflake `:` JSON paths (`x:foo[0]`), MySQL `LIMIT offset, count`, and Oracle `MINUS`; keep standard `->`/`->>`, `[]`, `LIMIT n OFFSET m`, and `EXCEPT`.
2. **Error positions & operator budget (A2):** Point error positions at leading keywords (updating the 5 `filter.rs` tests and 1 `validate.rs` `SELECT INTO` test that asserted `sqlparser`'s inner-token quirks), and tighten `docs/spec/05-query.md`'s operator budget to the operators in our actual grammar.
3. **Architecture & workflow (A3):** Start from `origin/main`; build a clean implementation from first principles for Cetra's cases only (do not port `sqlparser`'s internals or hacks); write and cold-review the plan before implementing.

## Versions

- **New dependencies:** **None.** Zero crates are added.
- **Removed dependencies:** `sqlparser = "0.64.0"` (features `["visitor", "recursive-protection"]`) from root `Cargo.toml` and `crates/query/Cargo.toml`, which also removes `sqlparser_derive`, duplicate `syn v3`, `recursive`, `recursive-proc-macro-impl`, `stacker`, `psm`, and their build-time `cc` / `ar_archive_writer` / `object` usage from `cetra-query`.

## Architecture notes (clean-slate design)

Inspired by Databend's SQL parser and Matklad's *"Simple but Powerful Pratt Parsing"*:

1. **8-byte `Span` carrying 1-based `Position`:** Nothing in `cetra-query` uses end-offsets; errors only report a 1-based `(line, char_column)` start `Position`. The lexer tracks `(line, column)` in a single pass and attaches an 8-byte `Copy` `Span(line, column)` (`line == 0` for synthetic binder nodes) to every token and AST node. Zero `&str` / `LineIndex` threading in `bind_expr` or `bind_statement`.
2. **Zero-copy `Lexer<'a>`:** Single-pass scanner over `&'a str` producing `Vec<Token<'a>>` (`Copy`, zero allocations for keywords, unquoted idents, numbers, operators, `{name:Type}` params). Enforces byte cap, grammar-exact operator budget, empty/NUL-byte identifier checks, and `|>` rejection upfront in one linear pass.
3. **First-class `{name:Type}` tokens + token-level `bind_placeholders`:** Lexed directly when `{` is immediately followed (no whitespace) by `<ascii_ident>:<ascii_ident>}` as `TokenKind::Param { name, ty, ty_span, index: 0 }`. `params::bind_placeholders(&mut [Token])` validates `ParamKind`, checks conflicting types, rejects `RawPlaceholder`, and stamps 1-based `index` directly on the tokens in exact source order (even for `OFFSET {a:Int} LIMIT {b:Int}`), in O(1) stack with zero `$k` string rewriting.
4. **Compact, owned AST with O(1)-stack `Clone`, `Drop`, and `Display`:**
   - `Statement` has only 2 variants: `Query(Box<Query>)` and `Explain(Box<Query>)`.
   - `SetExpr::SetOp(SetOpChain)` stores `UNION`/`EXCEPT` and `INTERSECT` chains flat in a `Vec<SetOpBranch>` (depth 1 even for 512 `UNION ALL`s).
   - `Expr` (`{ kind: ExprKind, span: Span }`) boxes larger variants (including `Param` and `TypedString`) so `size_of::<Expr>() <= 48` bytes. `Drop` drains **all** child `Expr`s via a `Vec<Expr>` worklist (`std::mem::replace`), and `Clone` and `Display` use an explicit heap task/continuation stack so both left-deep and right-deep 512-op chains of *any* operator (`+`, `||`, `::`, `[]`, unary) run in O(1) call stack on a 2 MiB stack with `#![forbid(unsafe_code)]`, deleting all ~750 lines of manual `clone_*` functions in `binder.rs`.
   - `ExprKind::Subscript { expr, index }` unifies `metadata['k']`, `t.metadata['k']`, `arr[1]`, and `arr[1][2]`, eliminating `CompoundFieldAccess` / `AccessExpr` juggling.
5. **Pratt expression parser + recursive-descent SQL parser:** Precedence is a flat `infix_bp` table; left-associative binary and postfix chains run iteratively in the Pratt loop at depth 1, while recursive descent wrappers (`enter_recursion()` / inner helper / `self.depth -= 1`) enforce `depth <= PARSER_RECURSION_LIMIT (50)` without `&mut self` RAII borrow conflicts. Zero backtracking on dotted chains (`a.b.c` is a single forward loop → linear time on issue #189), and `NestedJoin` calls `enter_recursion()` so `(`.repeat(30_000)` fails in O(1).
6. **Clean separation of syntax vs sandbox:** Out-of-scope SQL forms (`DROP`/`INSERT`/`UPDATE`/`DELETE`/`CREATE`, `EXPLAIN ANALYZE`, `WITH RECURSIVE`, `LATERAL`, `ROLLUP`/`CUBE`/`GROUPING SETS`, `SELECT INTO`, `GROUPS` / non-default `RANGE` frames, `NATURAL JOIN`, etc.) are rejected with crisp positioned messages at parse time. `sql/validate.rs` shrinks from 1,927 lines to ~250 lines handling only semantic sandbox checks (CTE scope, registered views, `MAX_TABLES = 32`, `DENIED_FUNCTIONS`, filter-only score functions, non-default `RANGE` frames, and empty/NUL ident checks for direct `validate_statement` callers).

## Phase dependency graph

Phases run sequentially on branch `custom-sql-parser` in `.claude/worktrees/custom-sql-parser`. Each phase ends with checks green and one commit.

```text
Phase 1: syntax/{mod,span,ast,lexer}.rs (+ lib.rs)
   │     Core AST (all contracts), 8-byte Span, iterative Clone/Drop/Display, Keyword table, Lexer
   ▼
Phase 2: syntax/expr.rs (+ syntax/mod.rs)
   │     Pratt expression parser, SqlType parser, special SQL forms, Filter & Expr entry points
   ▼
Phase 3: syntax/sql.rs (+ syntax/mod.rs)
   │     Shape B SQL statement/query parser, flat SetOpChain, bare aliases, rejected-form diagnostics
   ▼
Phase 4: Atomic cutover of crates/query off sqlparser
   │     text.rs, sql/{mod,params,validate,binder,run}.rs, filter.rs, bind.rs, eval.rs, fuzz_entry.rs,
   │     Cargo.toml, crates/query/Cargo.toml, Cargo.lock
   ▼
Phase 5: Docs, specs, fuzz replay & full workspace verification
         docs/spec/05-query.md, docs/mvp-decisions.md, docs/roadmap.md, AGENTS.md,
         crates/storage/src/sql/mod.rs (comment), fuzz-lock & full `just check` / `just deny`
```

---

## Phase 1 — AST, Span, Iterative Traits, Keyword Table, and Zero-Copy Lexer

- **Goal:** Create `crates/query/src/syntax/` with the 8-byte `Span`, complete Shape B AST types (including iterative `Clone`, `Drop`, and `Display`), complete `Keyword` enum, and single-pass zero-copy lexer enforcing byte caps, operator budgets, and identifier checks.
- **Edit:**
  - `crates/query/src/syntax/mod.rs` (create)
  - `crates/query/src/syntax/span.rs` (create)
  - `crates/query/src/syntax/ast.rs` (create)
  - `crates/query/src/syntax/lexer.rs` (create)
  - `crates/query/src/lib.rs` (add `pub mod syntax;` only)

> **Hygiene note (`crates/query/src/lib.rs:1–2`):** `#![forbid(unsafe_code)]` and `#![warn(missing_docs)]` are active crate-wide (and `clippy -D warnings` treats missing docs as errors). Document every `pub` module, struct, enum, variant, field, and function.

### Contracts

#### `crates/query/src/syntax/span.rs`
```rust
use crate::error::Position;

/// 1-based start position of a token or AST node (`line == 0` marks synthetic nodes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Span {
    /// 1-based line number (`0` when synthetic).
    pub line: u32,
    /// 1-based Unicode scalar column (`0` when synthetic).
    pub column: u32,
}

impl Span {
    /// Synthetic span for compiler-generated AST nodes (yields `None` from [`Self::position`]).
    pub const SYNTHETIC: Self = Self { line: 0, column: 0 };

    /// Creates a span from 1-based `line` and `column`.
    pub const fn new(line: u32, column: u32) -> Self {
        Self { line, column }
    }

    /// Converts to `Some(Position)` when real, or `None` when synthetic.
    pub const fn position(self) -> Option<Position> {
        if self.line == 0 {
            None
        } else {
            Some(Position {
                line: self.line,
                column: self.column,
            })
        }
    }
}

/// Computes the 1-based position immediately past the end of `text` (`(1, 1)` for empty).
/// Matches `text::end_of`: tracks `(last_line, last_column)` of the final char and returns
/// `(last_line, last_column + 1)` (so `"a\n"` returns `(1, 3)`).
pub fn end_of(text: &str) -> Position
```

#### `crates/query/src/syntax/ast.rs`
All AST types (contracts in full):
```rust
use std::fmt;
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
        Self { value: value.into(), quoted: false, span: Span::SYNTHETIC }
    }

    /// Synthetic double-quoted identifier (for `\0`-prefixed binder placeholders).
    pub fn synthetic_quoted(value: impl Into<String>) -> Self {
        Self { value: value.into(), quoted: true, span: Span::SYNTHETIC }
    }

    /// Canonical comparison name: exact if quoted, ASCII-lowercased if unquoted.
    pub fn canonical(&self) -> String {
        if self.quoted { self.value.clone() } else { self.value.to_ascii_lowercase() }
    }

    /// True if this is an internal binder-synthesized identifier (`\0`-prefixed).
    pub fn is_internal(&self) -> bool {
        self.value.starts_with('\0')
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
```

**Exact `Display` contracts (critical for `default_expr_name`, `unique_names`, and error messages):**
- `Ident`: if `quoted`, `"{escaped}"` (doubling internal `"`); else `value`.
- `SqlType`:
  - `Bool { spelling }` → `{spelling}` (`"BOOLEAN"` / `"BOOL"`)
  - `Int { spelling, width }` → `{spelling}` or `{spelling}({w})`
  - `Float { spelling, precision }` → `{spelling}` or `{spelling}({p})`
  - `Decimal { spelling, precision, scale }` → `{spelling}`, `{spelling}({p})`, or `{spelling}({p}, {s})`
  - `String { spelling, len }` / `Binary { spelling, len }` → `{spelling}` or `{spelling}({n})`
  - `Date` → `"DATE"`
  - `Timestamp { precision, with_tz }` → `"TIMESTAMP"`, `"TIMESTAMP(9)"`, plus `" WITH TIME ZONE"` / `" WITHOUT TIME ZONE"` when `with_tz` is `Some(true)` / `Some(false)`
  - `Other(s)` → `{s}`
- `AstUnaryOp`: `Not` → `"NOT"`, `Plus` → `"+"`, `Minus` → `"-"`.
- `AstBinaryOp`: `Or` → `"OR"`, `And` → `"AND"`, `Eq` → `"="`, `NotEq` → `"!="`, `Lt` → `"<"`, `LtEq` → `"<="`, `Gt` → `">"`, `GtEq` → `">="`, `Plus` → `"+"`, `Minus` → `"-"`, `Mul` → `"*"`, `Div` → `"/"`, `Mod` → `"%"`, `Concat` → `"||"`, `AtArrow` → `"@>"`, `JsonGet` → `"->"`, `JsonGetText` → `"->>"`.
- `Expr`:
  - Iterative over `Binary`, `Paren`, `Unary`, `Cast`, `Subscript`, `IsTest`, `IsDistinctFrom` spines (zero stack recursion on 512-op chains!).
  - `Param(p)` → `{{{p.name}:{p.ty_name}}}` (so `SELECT {a:Int}, {b:Int}` produce distinct names `"{a:Int}"` and `"{b:Int}"`).
  - `Function`: renders `{name}({[DISTINCT|ALL ]}{args})` plus ` WITHIN GROUP (ORDER BY ...)` if non-empty, ` FILTER (WHERE ...)` if `Some`, and ` OVER {window}` if `Some` (so two unaliased window calls like `SELECT sum(x) OVER (ORDER BY a), sum(x) OVER (ORDER BY b)` produce distinct names!).
  - `Subquery` / `Exists` / `InSubquery`: renders `(<query>)` / `[NOT ]EXISTS (<query>)` / `{expr} [NOT ]IN (<query>)` using a concise `Display` on `Query` (iterative over `SetOpChain`).

#### `crates/query/src/syntax/lexer.rs`
```rust
use crate::error::InvalidQuery;
use crate::text::{TextKind, TextLimits};
use super::span::Span;

/// Single lexical token referencing the original input `&'a str`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token<'a> {
    /// Token payload.
    pub kind: TokenKind<'a>,
    /// 1-based start position.
    pub span: Span,
}

/// Lean token kinds for Cetra Filter DSL and Shape B SQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind<'a> {
    /// Unquoted identifier.
    Ident(&'a str),
    /// Raw interior slice of a double-quoted `"..."` identifier (before `""` unescaping).
    QuotedIdent(&'a str),
    /// SQL keyword.
    Keyword(Keyword),
    /// Numeric literal text.
    Number(&'a str),
    /// Raw interior slice of a single-quoted `'...'` string (before `''` unescaping).
    String(&'a str),
    /// Raw hex digits of `X'...'`.
    HexString(&'a str),
    /// Native `{name:Type}` parameter placeholder (`index` stamped by `sql::params::bind_placeholders`).
    Param {
        /// Parameter name.
        name: &'a str,
        /// Declared type name as written.
        ty: &'a str,
        /// 1-based start position of `ty`.
        ty_span: Span,
        /// 1-based positional index (`0` until `bind_placeholders` runs).
        index: usize,
    },
    /// Raw `$1` or `?` placeholder (rejected with dedicated message).
    RawPlaceholder,
    // Operators (all counted toward operator budget)
    /// `=`
    Eq,
    /// `!=` or `<>`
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
    Star,
    /// `/`
    Slash,
    /// `%`
    Percent,
    /// `||`
    Concat,
    /// `@>`
    AtArrow,
    /// `->`
    Arrow,
    /// `->>`
    LongArrow,
    /// `::`
    DoubleColon,
    // Delimiters & punctuation
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `[` (counted toward operator budget)
    LBracket,
    /// `]`
    RBracket,
    /// `,`
    Comma,
    /// `.`
    Dot,
    /// `;`
    Semicolon,
    /// `=>` (for detecting named function arguments)
    FatArrow,
    /// End of token stream.
    Eof,
}

/// Complete lean keyword set for Shape B SQL + Filter DSL + friendly rejection diagnostics.
/// Diagnostic-only words not listed here (e.g. `SYSTEM_TIME`, `JSON_TABLE`, `OPENJSON`,
/// `XMLTABLE`, `SEMANTIC_VIEW`, `MATCH_RECOGNIZE`, `STRAIGHT_JOIN`, `ASOF`, `APPLY`,
/// `INDEX`, `FORCE`, `IGNORE`, `BY NAME`'s `NAME`, interval unit words) are matched via
/// ASCII-case-insensitive `Ident` checks in the parser so `Keyword` stays compact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keyword {
    // Clauses & query structure
    Select, From, Where, Group, By, Having, Window, Order, Limit, Offset,
    With, As, Distinct, All, Values, Union, Intersect, Except, Explain,
    // Joins & FROM
    Join, Inner, Left, Right, Full, Outer, Cross, On, Using, Unnest,
    // Ordering & window frames
    Asc, Desc, Nulls, First, Last, Over, Partition, Rows, Range, Groups,
    Unbounded, Preceding, Following, Current, Row, Filter, Within,
    // Expressions & predicates
    And, Or, Not, Is, In, Between, Like, ILike, Escape, Any, Some,
    Case, When, Then, Else, End, Cast, TryCast, SafeCast, Exists,
    True, False, Null, Unknown, Array, Interval,
    // Special SQL expression keywords
    Extract, Substring, Trim, Leading, Trailing, Both, For, Position, Ceil, Floor, To,
    // SQL data type keywords
    Boolean, Bool, BigInt, Int, Integer, SmallInt, TinyInt, Int2, Int4, Int8, Int64,
    Double, Precision, Float, Float4, Float8, Float32, Float64, Real,
    Decimal, Numeric, Dec, Varchar, Char, Character, Varying, Text, String,
    Bytea, Binary, Varbinary, Blob, Date, Timestamp, Timestamptz, Time, Zone, Without,
    // Rejected statement / clause diagnostics
    Insert, Update, Delete, Create, Drop, Alter, Truncate, Merge, Grant, Revoke,
    Set, Show, Use, Begin, Commit, Rollback, Copy, Table, Describe,
    Recursive, Lateral, Natural, Into, Rollup, Cube, Grouping, Sets,
    Only, Tablesample, Ordinality, Pivot, Unpivot, Qualify, Prewhere, Fetch,
    Analyze, Verbose, Query, Plan, Estimate, Format, Global, Settings,
    Cluster, Distribute, Sort, Semi, Anti,
}

impl Keyword {
    /// Looks up an ASCII word case-insensitively.
    pub fn from_word(word: &str) -> Option<Self>

    /// Uppercase canonical spelling (used for `Ident` conversion and errors).
    pub const fn as_str(self) -> &'static str

    /// True if this keyword is reserved and cannot be used as an unquoted identifier.
    /// Reserved set (exact): `Select`, `From`, `Where`, `Group`, `By`, `Having`, `Order`,
    /// `Limit`, `Union`, `Intersect`, `Except`, `With`, `As`, `On`, `Using`, `Join`,
    /// `Inner`, `Cross`, `Full`, `Outer`, `And`, `Or`, `Not`, `Is`, `In`, `Between`,
    /// `Like`, `ILike`, `Case`, `When`, `Then`, `ELSE`, `End`, `Cast`, `TryCast`,
    /// `SafeCast`, `Exists`, `True`, `False`, `Null`, `Distinct`, `All`, `Into`,
    /// `Values`, `Explain`, `Create`, `Drop`, `Insert`, `Update`, `Delete`, `Alter`, `Table`.
    /// Note: `Offset`, `Left`, `Right`, `Filter`, `Window`, `Position`, `Trim`, `Substring`,
    /// `Extract`, `Date`, `Timestamp`, `Interval`, etc. are NON-RESERVED (usable as bare idents).
    pub const fn is_reserved(self) -> bool

    /// True if this unquoted keyword may start a bare alias (without `AS`) in `SELECT` or `FROM`.
    /// False for every `is_reserved()` keyword PLUS: `Offset`, `Window`, `Left`, `Right`,
    /// `Natural`, `Fetch`, `For`, `Set`, `Qualify`, `Prewhere`, `Settings`, `Format`,
    /// `Asc`, `Desc`, `Nulls`, `Lateral`, `Tablesample`, `Pivot`, `Unpivot`, `Semi`, `Anti`,
    /// `Cluster`, `Distribute`, `Sort`, `Partition`, `Use`, `Array`.
    pub const fn can_start_bare_alias(self) -> bool
}

/// Tokenizes `text`, enforcing `limits.max_bytes`, `limits.max_operators`,
/// empty/NUL-byte identifier checks, and `|>` pipe syntax rejection.
pub fn tokenize<'a>(
    text: &'a str,
    limits: &TextLimits,
    kind: TextKind,
) -> Result<Vec<Token<'a>>, InvalidQuery>
```

**Tightened operator budget (`is_budget_operator`):**
- Symbol tokens (17): `Eq`, `NotEq`, `Lt`, `LtEq`, `Gt`, `GtEq`, `Plus`, `Minus`, `Star`, `Slash`, `Percent`, `Concat`, `AtArrow`, `Arrow`, `LongArrow`, `DoubleColon`, `LBracket`.
- Unquoted keyword tokens (11): `And`, `Or`, `Not`, `Is`, `In`, `Between`, `Like`, `ILike`, `Union`, `Intersect`, `Except`.
- Quoted identifiers (e.g. `"union"`) count as **0**.

### Steps

1. Create `crates/query/src/syntax/span.rs` implementing `Span` and `end_of(text)` (matching `text.rs:178–200` exactly: iterate `text.chars()`, track `last_line`/`last_column`, return `(last_line, last_column + 1)`).
2. Create `crates/query/src/syntax/ast.rs` with all AST types above plus:
   - `impl Drop for Expr`: iterative worklist (`Vec<Expr>`) draining **every** child `Expr` via `std::mem::replace` on `ExprKind::Literal(Literal::Null)` — handles 1,000-deep left- or right-deep chains of *any* variant (`Binary`, `Paren`, `Unary`, `Cast`, `Subscript`, `IsTest`, `IsDistinctFrom`, `Case`, `Function`, `Array`, etc.) in O(1) call stack.
   - `impl Clone for Expr`: iterative heap task/continuation stack (e.g. `Visit(&Expr)` + `BuildBinary(op, span)` / `BuildParen(span)` / `BuildUnary(op, span)` / `BuildCast(kind, ty, span)` / `BuildSubscript(span)` / `BuildIsTest(test, negated, span)` / `BuildIsDistinctFrom(negated, span)`) so **both** left-deep and right-deep 1,000-node chains clone in O(1) call stack.
   - `impl fmt::Display` for `Ident`, `SqlType`, `AstUnaryOp`, `AstBinaryOp`, `OrderByExpr`, `WindowFrameBound`, `WindowFrame`, `WindowSpec`, `WindowType`, `Query`, and `Expr` (iterative heap task stack `enum FmtTask<'a> { Expr(&'a Expr), Str(&'static str), ... }` so **both** left-deep and right-deep 1,000-node chains format in O(1) call stack, following the exact `Display` contracts above).
   - Convenience constructors `Expr::new(kind, span)` and span accessors `SetExpr::span(&self) -> Span`, `TableFactor::span(&self) -> Span`.
3. Create `crates/query/src/syntax/lexer.rs`:
   - Enforce `text.len() > limits.max_bytes` → `"the {noun} is longer than {max} bytes"` with `None` (match `TextKind::Filter => "filter" | TextKind::Sql => "query"` directly in `lexer.rs`, since `text::TextKind::noun` is private and `text.rs` is not edited in Phase 1).
   - Maintain `(line: u32, column: u32)` starting at `(1, 1)`, updating on every consumed char (including inside `/* ... */` block comments, `'...'` strings, and `"..."` identifiers!). Handle `\n` by `line += 1; column = 1` (leaving `\r` as a regular char before `\n`, matching `end_of` and `text.rs`).
   - Skip whitespace, `-- ...` line comments, and nested `/* ... */` block comments (unterminated block comment → `"unterminated block comment"` at opening `/*`).
   - Lex `'...'` strings with `''` escape (backslash is literal, NOT an escape; unterminated → `"unterminated string literal"` at opening `'`).
   - Lex `X'...'` / `x'...'` hex strings (only when `X`/`x` is immediately followed by `'`; unterminated → `"unterminated hex string literal"` at `X`).
   - Lex `"..."` double-quoted identifiers with `""` escape; reject empty `""` (`"empty identifier is not allowed"` at opening `"`) and embedded `\0` (`"identifier must not contain NUL byte"` at opening `"`); unterminated → `"unterminated quoted identifier"` at opening `"`.
   - Lex `$$` immediately as an error: `"a dollar-quoted string is not allowed in a filter"` when `kind == TextKind::Filter`, else `"dollar-quoted strings are not allowed"` at opening `$`.
   - Lex `{name:Type}` directly when `{` is immediately followed (zero whitespace) by `[A-Za-z_][A-Za-z0-9_]*`, `:`, `[A-Za-z_][A-Za-z0-9_]*`, `}` → `TokenKind::Param { name, ty, ty_span, index: 0 }`. Otherwise `{` fails with `InvalidQuery::new("unexpected character `{`", Some(pos))`.
   - Lex `$` followed by ASCII digits (`$1`, `$2`, ...) or `?` as `TokenKind::RawPlaceholder`.
   - Lex numbers:
     - Starting with ASCII digit: consume digits; if `.` followed by ASCII digit (or trailing `.` not followed by `.` or ident start — e.g. `1.` is valid numeric `1.`, while `1.foo` leaves `.foo`), consume fractional digits; if `e`/`E` followed by optional `+`/`-` AND at least one ASCII digit, consume exponent (if `e`/`E` is NOT followed by `[+-]?<digit>`, do NOT consume `e`/`+`/`-` so `1e+` doesn't panic or silently swallow `+`!).
     - Starting with `.` followed immediately by ASCII digit (e.g. `.5`): consume fractional + optional exponent.
   - Lex unquoted words (`[A-Za-z_][A-Za-z0-9_]*`; if followed by `\0` reject `"identifier must not contain NUL byte"`): match via `Keyword::from_word`; else `TokenKind::Ident`.
   - Lex multi-char operators longest-match first: `->>`, `->`, `!=`, `<>`, `<=`, `>=`, `||`, `@>`, `::`, `|>`, `=>`, then single-char symbols.
   - Reject `|>` immediately in `tokenize` for BOTH `TextKind::Sql` and `TextKind::Filter` with `"pipe syntax (\`|>\`) is not allowed"` at its exact `pos`.
   - Reject any unknown character with `InvalidQuery::new(format!("unexpected character `{ch}`"), Some(pos))`.
   - Count `is_budget_operator(&tok.kind)`; on exceeding `limits.max_operators`, return `"the {noun} has more than {max} operators"` at that token's `pos`.
   - Append `TokenKind::Eof` at `end_of(text)`.
   - Provide `pub fn unescape_single_quoted(raw: &str) -> String` and `pub fn unescape_double_quoted(raw: &str) -> String`.
4. Create `crates/query/src/syntax/mod.rs` exporting `pub mod ast; pub mod lexer; pub mod span;` and add `pub mod syntax;` to `crates/query/src/lib.rs`.

### Tests (in `crates/query/src/syntax/ast.rs` and `lexer.rs`)
- `lexer_tracks_unicode_char_columns_and_multiline_positions` (including `"status = 'é' AND name = 'oops"` → `(1, 25)`, multiline `/* \n */`, multiline `'a\nb'`).
- `lexer_handles_strings_escapes_backslashes_and_hex_literals` (`'''quarter'''`, `'\'`, `X'deadbeef'`, unterminated `X'abc`).
- `lexer_handles_numbers_decimals_and_incomplete_exponents` (`5e9`, `1.5e-3`, `.5`, `1.`, `1e+` does not panic).
- `lexer_handles_nested_block_comments_and_line_comments` (and unterminated block comment error with start position).
- `lexer_scans_params_without_whitespace_and_rejects_raw_placeholders_and_dollar_quotes` (`{user:String}`, `{a:BadType}` preserves `ty_span`, `$1`, `?`, `$$hi$$`, `{ a : Int }` rejected).
- `lexer_rejects_empty_quoted_ident_nul_byte_and_pipe_syntax`.
- `lexer_enforces_byte_and_operator_budgets_for_filter_and_sql` (4096/4097, 128/129, 65536/65537, 512/513, quoted `"union"` counts as 0).
- `ast_expr_clone_drop_and_display_512_deep_on_2mib_stack` (spawns a 2 MiB thread, constructs 1,000-deep left-deep & right-deep `Binary`, `Paren`, `Cast`, `Subscript`, and `Unary` chains, clones, formats with `Display` — comparing rendered strings, NOT calling recursive `assert_eq!` on 1,000-deep ASTs — and drops without stack overflow).

### Done when
- `cargo test -p cetra-query -- syntax::` passes.
- `cargo clippy -p cetra-query --all-targets -- -D warnings` passes with zero warnings (including `missing_docs`).

### Commit
`query: add pure-Rust syntax AST, span, and zero-copy lexer`

---

## Phase 2 — Pratt Expression & SQL DataType Parser

- **Goal:** Implement `crates/query/src/syntax/expr.rs` providing `parse_expr`, `parse_filter_expr`, a Matklad-style Pratt expression parser, SQL data-type parser, and SQL special expression forms with recursion limit 50 and linear-time dotted-chain handling.
- **Edit:**
  - `crates/query/src/syntax/expr.rs` (create)
  - `crates/query/src/syntax/mod.rs` (add `pub mod expr;`)

### Contracts

#### `crates/query/src/syntax/expr.rs`
```rust
use crate::error::InvalidQuery;
use crate::text::{FILTER_LIMITS, PARSER_RECURSION_LIMIT, TextKind, TextLimits};
use super::ast::*;
use super::lexer::{Keyword, Token, TokenKind, tokenize, unescape_double_quoted, unescape_single_quoted};
use super::span::Span;

/// Internal parser state shared by `expr.rs` and `sql.rs`.
pub(crate) struct Parser<'a> {
    pub(crate) tokens: Vec<Token<'a>>,
    pub(crate) pos: usize,
    pub(crate) depth: usize,
    pub(crate) kind: TextKind,
    /// Query parser callback injected by `sql.rs` (`None` in expression/filter mode).
    pub(crate) parse_query_fn: Option<fn(&mut Parser<'a>) -> Result<Query, InvalidQuery>>,
}

/// Parses a single standalone SQL expression (used by tests, `eval.rs`, and fuzzing).
pub fn parse_expr(text: &str, limits: &TextLimits, kind: TextKind) -> Result<Expr, InvalidQuery>

/// Parses a single Filter DSL expression (enforces `FILTER_LIMITS` and rejects trailing text).
pub fn parse_filter_expr(text: &str) -> Result<Expr, InvalidQuery>
```

**Exact binding power table (`infix_bp`, lowest to highest):**

| Level | `l_bp` | `r_bp` | Operators / Constructs |
|---|---:|---:|---|
| 1 | 10 | 11 | `OR` |
| 2 | 20 | 21 | `AND` |
| 3 | — | 30 | Prefix `NOT` |
| 4 | 40 | 41 | `=`, `!=`/`<>`, `<`, `<=`, `>`, `>=`, `IS [NOT] NULL\|TRUE\|FALSE\|UNKNOWN\|DISTINCT FROM`, `[NOT] IN (...)`, `GLOBAL [NOT] IN (...)`, `[NOT] BETWEEN low AND high`, `[NOT] LIKE\|ILIKE pat [ESCAPE esc]` |
| 5 | 50 | 51 | `@>` |
| 6 | 55 | 56 | `\|\|` |
| 7 | 60 | 61 | `+`, `-` |
| 8 | 70 | 71 | `*`, `/`, `%` |
| 9 | 75 | 76 | `->`, `->>` |
| 10 | — | 80 | Prefix `+`, `-` |
| 11 | 90 | — | Postfix `::type`, `[index]` |

*(Verify interactions: `obj ->> 'k' || '_x'` → `(obj ->> 'k') || '_x'`; `'a' || 1 + 2` → `'a' || (1 + 2)`; `obj -> -1` → `obj -> (-1)`; `obj -> 'k'::TEXT` → `obj -> ('k'::TEXT)`; `metadata['k']::BIGINT` → `(metadata['k'])::BIGINT`; `BETWEEN` parses `low` and `high` at `min_bp = 41` so `AND` stops cleanly.)*

**Exact recursion-depth accounting (`PARSER_RECURSION_LIMIT = 50`):**
- Use the borrow-safe wrapper pattern (`self.enter_recursion()?; let res = self.parse_*_inner(...); self.depth -= 1; res`) so `depth` is always decremented on `?` error paths without `&mut self` RAII borrow conflicts, on:
  1. `parse_expr_bp` (for `(` parens, `[` arrays, `CASE`, `CAST`, `Unary` prefix, `FunctionCall` args, `parse_expr_bp` RHS calls — note: for `1 + 1 + ... + 1`, `parse_expr_bp(r_bp)` enters at depth 1 and immediately exits after 1 atom, so 512 `+` ops only reach depth 1; for `((((...))))`, 51 parens hit depth 51 → `"the expression is nested too deeply"`!).
  2. `parse_query` (in `sql.rs` — 1 unit per query; note `binder.rs:8638` tests 25 nested derived tables, which uses depth 25 ≤ 50 cleanly, while 51 nested derived tables hit the recursion cap!).
  3. `parse_nested_join` (in `sql.rs` when `(` enters `NestedJoin` — 1 unit per nested join paren, NOT double-counted when delegating to `parse_query` for `Derived`!).
- **Parenthesis query lookahead (exact rules — prevents misparsing `NestedJoin` starting with a derived table!):**
  - `is_direct_query_start(&self) -> bool`: checks ONLY `peek_nth(1) ∈ {Keyword::Select, Keyword::With, Keyword::Values}` (used by `parse_primary`, `IN (`, and `parse_table_factor` so `((SELECT ...) a JOIN (SELECT ...) b)` and `((SELECT 1) + 1)` are NEVER misclassified as a single subquery!).
  - `looks_like_query_deep(&self) -> bool`: skips leading `(` up to at most `PARSER_RECURSION_LIMIT + 1` tokens and checks if the first non-`(` token is `Select`/`With`/`Values` (used ONLY for `EXPLAIN (` and `IN (` when checking `IN ((SELECT 1) UNION (SELECT 2))` — wait: in `IN (`, if `peek_nth(1)` is `(`, only treat as subquery if a `(`-wrapped `SetExpr` follows rather than a parenthesized expression, or let `IN (` use `is_direct_query_start()` and in SQL `parse_table_factor` promote an unaliased `Derived` inside `NestedJoin` when `UNION`/`INTERSECT`/`EXCEPT`/`ORDER`/`LIMIT`/`OFFSET` follows!). Specifically:
    - `parse_primary` `(`: uses `is_direct_query_start()` (1-token peek past `(`).
    - `IN (`: uses `is_direct_query_start()` (or if `peek_nth(1)` is `(` and `looks_like_query_deep()`, save `pos`, try parsing `Query` + `)`, and fall back to `InList` if not followed by `)`!).
    - `EXPLAIN (`: uses `looks_like_query_deep()` (bounded to `PARSER_RECURSION_LIMIT + 1`).
    - `parse_table_factor` `(`: uses `is_direct_query_start()`; anything else enters `parse_nested_join` (bounded by `enter_recursion()` so `(`.repeat(30_000)` fails at depth 51 in O(1)!), and if a parenthesized `(SELECT ...)` inside `NestedJoin` is immediately followed by `UNION`/`INTERSECT`/`EXCEPT`/`ORDER`/`LIMIT`/`OFFSET` (e.g. `FROM ((SELECT 1) UNION (SELECT 2)) t`), continue parsing the set-op/query tail and emit `TableFactor::Derived`!

### Steps

1. Implement `Parser<'a>` cursor primitives: `peek()`, `peek_nth(n)`, `peek_kind()`, `next()`, `eat(kind)`, `eat_kw(kw)`, `expect_kw(kw)`, `expect(kind)`, `at_eof()`, `error_at(span, msg)`, `enter_recursion()` / `leave_recursion()` (error message `"the expression is nested too deeply"`, position `None`), `expect_end()` (`"unexpected text after the expression"` at `peek().span`), `looks_like_query()`, `parse_ident()` (accepting `Ident`, `QuotedIdent` via `unescape_double_quoted`, or non-reserved `Keyword` where `!kw.is_reserved()`).
2. Implement `parse_sql_type(&mut self) -> Result<SqlType, InvalidQuery>`:
   - Handles all `SqlType` variants from Phase 1: `BOOLEAN`/`BOOL`, `BIGINT`/`INT64`/`INTEGER`/`INT`/`SMALLINT`/`TINYINT`/`INT2`/`INT4`/`INT8` (+ optional `(n)`), `DOUBLE [PRECISION]`/`FLOAT`/`FLOAT64`/`FLOAT32`/`FLOAT4`/`FLOAT8`/`REAL` (+ optional `(n)`), `DECIMAL`/`NUMERIC`/`DEC` (+ optional `(p[, [+-]s])`), `VARCHAR`/`CHAR`/`CHARACTER [VARYING]`/`TEXT`/`STRING` (+ optional `(n)`), `BYTEA`/`BINARY`/`VARBINARY`/`BLOB` (+ optional `(n)`), `DATE`, `TIMESTAMP[(n)] [WITH|WITHOUT TIME ZONE]`, `TIMESTAMPTZ[(n)]`, and fallback `SqlType::Other(upper_name)` for any unrecognized identifier type (e.g. `UUID`, `JSONB`).
3. Implement `parse_expr_bp(&mut self, min_bp: u8) -> Result<Expr, InvalidQuery>`:
   - **Prefix (`parse_primary`):**
     - Literals (`Number`, `String` via `unescape_single_quoted`, `HexString`, `TRUE`, `FALSE`, `NULL`).
     - `TokenKind::Param { name, ty, ty_span, index }`:
       - If `self.kind == TextKind::Filter` → return `InvalidQuery::new("a placeholder is not allowed in a filter", span.position())`.
       - Else → `ExprKind::Param(Box::new(ParamExpr { name: name.to_owned(), ty_name: ty.to_owned(), ty_span, index }))`.
     - `TokenKind::RawPlaceholder`:
       - If `self.kind == TextKind::Filter` → `"a placeholder is not allowed in a filter"` at `span`.
       - Else → `"write parameters as {name:Type}"` at `span`.
     - Unary `NOT` (bp 30):
       - Special case: if immediately followed by `EXISTS (` → parse `[NOT] EXISTS (...)` directly as `ExprKind::Exists { subquery, negated: true }` with span at `NOT` (in Filter mode → `"a subquery is not allowed in a filter"` at `NOT`).
       - Otherwise `ExprKind::Unary { op: AstUnaryOp::Not, expr: parse_expr_bp(30) }`.
     - Unary `+` / `-` (bp 80).
     - `(`: if `self.is_direct_query_start()`:
       - If `parse_query_fn` is `Some(f)`: consume `(`, call `f(self)`, expect `)` → `ExprKind::Subquery`.
       - Else if `self.kind == TextKind::Filter`: return `"a subquery is not allowed in a filter"` at `(`.
       - Else (standalone `parse_expr` with `TextKind::Sql`): return `"subqueries are not supported in this context"` at `(`.
       - Otherwise: consume `(`, `inner = parse_expr_bp(0)`, expect `)` → `ExprKind::Paren(Box::new(inner))`.
     - `[` → comma-separated exprs, expect `]` → `ExprKind::Array { elements, named: false }`.
     - `ARRAY [` → comma-separated exprs, expect `]` → `ExprKind::Array { elements, named: true }` (span at `ARRAY`).
     - `CASE` → optional operand (when next token is not `WHEN`), 1+ `WHEN <expr> THEN <expr>`, optional `ELSE <expr>`, expect `END` (span at `CASE`).
     - `CAST (` / `TRY_CAST (` / `SAFE_CAST (` → `<expr> AS <sql_type>` (if `FORMAT` follows before `)`, return `"a cast format is not allowed in a filter"` in Filter mode or `"CAST ... FORMAT is not supported"` in SQL at the cast span), expect `)` (span at `CAST`/`TRY_CAST`/`SAFE_CAST`).
     - `EXISTS (` → in Filter mode return `"a subquery is not allowed in a filter"` at `EXISTS`; in standalone `parse_expr` (`parse_query_fn.is_none()`) return `"subqueries are not supported in this context"` at `EXISTS`; in SQL mode consume `(`, call `parse_query_fn`, expect `)` → `ExprKind::Exists { subquery, negated: false }` (span at `EXISTS`).
     - `INTERVAL` (check 2-token lookahead: parse as interval literal when next token is `String`, `Number`, or `(+|-) followed by Number` — so `interval - x` still parses as column `interval` minus `x`! If `self.kind == TextKind::Filter` and next token is an expression-start token that isn't a binary op/EOF/delimiter — e.g. `INTERVAL 1` — reject `"interval values must be string literals"` at `INTERVAL`; otherwise fall through to `Ident("interval")`):
       - Parse `String` → `IntervalValue::String`, or optional `+`/`-` + `Number` → `IntervalValue::SignedNumber`.
       - Optional unit word matching (case-insensitive): `century`/`centuries`, `decade`/`decades`, `year`/`years`, `month`/`months`, `week`/`weeks`, `day`/`days`, `hour`/`hours`, `minute`/`minutes`, `second`/`seconds`, `millisecond`/`milliseconds`, `microsecond`/`microseconds`, `nanosecond`/`nanoseconds`.
       - If followed by `TO` + unit word → `"compound interval qualifiers (TO ...) are not supported"` at `INTERVAL`.
     - Typed strings (`DATE`, `TIMESTAMP`, `TIMESTAMPTZ`): use **speculative save/restore of `self.pos`** to try `parse_sql_type()` followed immediately by `TokenKind::String(raw)`! If it matches, emit `ExprKind::TypedString(Box::new(TypedStringExpr { ty, value: unescape_single_quoted(raw) }))`. Otherwise restore `self.pos` and fall through to normal ident/function parsing (so `TIMESTAMP(9) '2026-01-01T00:00:00Z'`, `TIMESTAMP WITH TIME ZONE '...'`, `DATE '2026-01-01'`, AND column `date` / `timestamp` all work cleanly!).
     - Special SQL functions (only when followed by `(`):
       - `EXTRACT (`: save `pos`; if `<ident_or_unit> FROM` follows, parse `ExprKind::Extract { field, expr }` + `)`; else restore `pos` and parse as normal `FunctionCall` (`extract('year', ts)`).
       - `SUBSTRING (`: parse first expr; if `FROM` follows, parse `from = parse_expr_bp(0)`, optional `FOR <parse_expr_bp(0)>`, `)` → `ExprKind::Substring`; else finish comma arg list as normal `FunctionCall` (`substring(s, 1, 4)`).
       - `TRIM (`:
         - Check if `LEADING`/`TRAILING`/`BOTH` is followed by something other than `)` or `,` (so `TRIM(leading)` treats `leading` as a column name!). If so, consume `TrimKind`, optional `chars` (when next token is not `FROM`), expect `FROM`, parse `expr`, expect `)` → `ExprKind::Trim`.
         - Else parse `first = parse_expr_bp(0)`:
           - If `FROM` follows: `ExprKind::Trim { expr: parse_expr_bp(0), kind: TrimKind::Both, chars: Some(first) }` + `)`.
           - If `,` follows: parse `chars = parse_expr_bp(0)`, expect `)` (reject >2 args with `"TRIM accepts at most one characters argument"`) → `ExprKind::Trim { expr: first, kind: TrimKind::Both, chars: Some(chars) }`.
           - Else expect `)` → `ExprKind::Trim { expr: first, kind: TrimKind::Both, chars: None }`.
       - `POSITION (`: parse first expr at **`min_bp = 41`** (strictly above `IN`'s `l_bp = 40` so `POSITION('x' IN name)` and `POSITION('a' || 'b' IN name)` do NOT let the Pratt loop consume `IN` as an `InList` operator!); if `IN` follows, consume `IN`, parse `haystack = parse_expr_bp(0)`, expect `)` → `ExprKind::Position { needle, haystack }`; else finish comma arg list as normal `FunctionCall` (`position(s, sub)`).
       - `CEIL (` / `FLOOR (`: parse arg; if `TO` follows → return `"CEIL with unit or scale is not supported"` / `"FLOOR with unit or scale is not supported"` at `CEIL`/`FLOOR`; expect `)` → `ExprKind::Function` with name `"ceil"` / `"floor"`.
     - Identifiers, qualified identifiers, and function calls (ZERO backtracking, single forward loop):
       - Parse leading ident (`parse_ident()`) → `parts = vec![first]`.
       - While `eat(Dot)`: parse next ident via `parse_ident()` (fails immediately on missing ident in O(1), fixing issue #189!).
       - If `eat(LParen)`: parse `FunctionCall`:
         - Optional `DISTINCT` (`DuplicateTreatment::Distinct`) or `ALL` (`DuplicateTreatment::All`).
         - Comma-separated args (empty `()` allowed): `*` → `FunctionArg::Wildcard`, or `expr`; if `ident =>` is detected (peek 2 tokens: ident/kw followed by `FatArrow`), return `"a named argument is not allowed in a filter"` in Filter mode or `"named function arguments are not supported"` in SQL mode at the function span!
         - Expect `)`.
         - After `)`:
           - Optional `WITHIN GROUP (ORDER BY <order_by_list>)`.
           - Optional `FILTER (WHERE <expr>)`.
           - Optional `OVER (<ident> | (<window_spec>))`.
       - Else if `parts.len() == 1`: `ExprKind::Ident(parts.pop().unwrap())` (use `let [only] = ...` pattern to avoid `unwrap()`!).
       - Else: `ExprKind::QualifiedIdent(parts)`.
   - **Infix/postfix loop (iterative, zero recursion for left-associative binary & postfix chains!):**
     - `::` (bp 90) → parse `SqlType` → `ExprKind::Cast { kind: CastKind::DoubleColon, expr: lhs, ty }` (span = `lhs.span`).
     - `[` (bp 90) → parse `index = parse_expr_bp(0)`, expect `]` → `ExprKind::Subscript { expr: lhs, index }`.
     - `IS` (bp 40): consume optional `NOT`; match `NULL`/`TRUE`/`FALSE`/`UNKNOWN` → `IsTest`, or `DISTINCT FROM` → parse rhs at bp 41 → `IsDistinctFrom`.
     - `GLOBAL` (bp 40): if followed by `[NOT] IN`, return `"GLOBAL IN is not allowed in a filter"` (Filter) or `"GLOBAL IN is not supported"` (SQL) at `lhs.span`.
     - Optional leading `NOT` before `IN`, `BETWEEN`, `LIKE`, `ILIKE` (only when `40 >= min_bp`!).
     - `IN` (bp 40): expect `(`; if `self.is_direct_query_start()` (or `peek_nth(1) == LParen` and speculative `parse_query` succeeds followed by `)`):
       - In Filter mode → `"a subquery is not allowed in a filter"` at `lhs.span`.
       - In standalone `parse_expr` (`parse_query_fn.is_none()`) → `"subqueries are not supported in this context"` at `lhs.span`.
       - In SQL mode → `InSubquery`.
       - Else parse comma-separated expressions (empty `IN ()` allowed!), expect `)` → `InList`.
     - `BETWEEN` (bp 40): `low = parse_expr_bp(41)`, expect `AND`, `high = parse_expr_bp(41)` → `ExprKind::Between`.
     - `LIKE` / `ILIKE` (bp 40): if next token is `ANY`/`SOME`/`ALL` → return `"LIKE ANY is not allowed in a filter"` / `"ILIKE ANY is not allowed in a filter"` (Filter) or `"LIKE ANY is not supported"` (SQL) at `lhs.span`; else parse `pattern = parse_expr_bp(41)`, optional `ESCAPE <parse_expr_bp(41)>`.
     - Standard binary operators per the binding-power table above.
4. Implement `parse_order_by_item` and `parse_window_spec` as `pub(crate)` methods on `Parser<'a>`:
   - `parse_order_by_item`: `expr`, optional `USING` (reject `"ORDER BY ... USING is not supported"`), optional `ASC`/`DESC` (reject duplicate), optional `NULLS FIRST`/`NULLS LAST` (reject duplicate).
   - `parse_window_spec`: optional base window ident (only when not `PARTITION`/`ORDER`/`ROWS`/`RANGE`/`GROUPS`/`)`), optional `PARTITION BY <exprs>`, optional `ORDER BY <order_items>`, optional frame:
     - `GROUPS` → `"GROUPS window frames are not supported"`.
     - `ROWS` / `RANGE`: parse `BETWEEN <start> AND <end>` or single `<start>` bound (`UNBOUNDED PRECEDING`, `CURRENT ROW`, `UNBOUNDED FOLLOWING`, `<expr> PRECEDING`, `<expr> FOLLOWING`).
     - Validate `RANGE` frames immediately: allow only `RANGE UNBOUNDED PRECEDING`, `RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW`, and `RANGE BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING`; reject all other `RANGE` frames with `"non-row RANGE window frames are not supported; use ROWS BETWEEN instead"`.

### Tests (in `crates/query/src/syntax/expr.rs`)
- `precedence_and_associativity_table` (`a OR b AND c = d + e * f`, `NOT a = b`, `obj ->> 'k' || '_x'`, `'a' || 1 + 2`, `obj -> -1`, `obj -> 'k'::TEXT`, `tags @> ['x'] AND ok`, `metadata['k']::BIGINT + 1`, `-a + b`, `1 - 2 - 3`).
- `between_in_like_and_is_predicates` (`x BETWEEN 1 AND 10 AND y = 2`, `x IN ()`, `x NOT IN (1, 2)`, `x LIKE '%a%' ESCAPE '\'`, `x IS NOT DISTINCT FROM y`, `GLOBAL IN` rejected, `LIKE ANY` rejected).
- `special_sql_forms_both_keyword_and_comma_variants` (`EXTRACT`, `SUBSTRING`, `TRIM` including `TRIM(leading)` column name, `POSITION('x' IN name)` and `POSITION('a' || 'b' IN name)` and `position(name, 'x')`, `CEIL`/`FLOOR`, `INTERVAL` all forms + `interval - x` column expression + rejected `TO`, `DATE`/`TIMESTAMP`/`TIMESTAMP(9)`/`TIMESTAMP WITH TIME ZONE` typed strings + fallback to `date`/`timestamp` column, `CASE` searched & simple, `ARRAY[...]` vs `[...]`, `CAST`/`TRY_CAST`/`SAFE_CAST`/`::`).
- `non_reserved_keywords_as_idents_and_functions` (`left(name, 2)`, `right(name, 1)`, `status`, `filter`, `window`, `timestamp`, `date`, `offset`, `position(a, b)`).
- `window_and_aggregate_clauses_on_calls` (`count(*)`, `count(DISTINCT x) FILTER (WHERE y > 0)`, `percentile_cont(0.95) WITHIN GROUP (ORDER BY duration_ms DESC)`, `sum(x) OVER (PARTITION BY a ORDER BY b ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)`, `row_number() OVER w`, `GROUPS` rejected, non-default `RANGE` rejected).
- `recursion_limit_50_and_512_op_iterative_chains_on_2mib_stack` (`"(".repeat(60)` → `"the expression is nested too deeply"`; 512 `+`, 512 `::BIGINT`, and 512 `[1]` chains succeed on 2 MiB stack).
- `pathological_dotted_chain_rejected_in_linear_time` (`"a.".repeat(4000)` finishes in `< 50 ms`).

### Done when
- `cargo test -p cetra-query -- syntax::` passes.
- `cargo clippy -p cetra-query --all-targets -- -D warnings` passes.

### Commit
`query: add Pratt expression and SQL type parser in syntax::expr`

---

## Phase 3 — Shape B SQL Statement & Query Parser

- **Goal:** Implement `crates/query/src/syntax/sql.rs` providing `parse_sql` and `parse_sql_tokens` covering the complete Shape B SQL grammar, flat `SetOpChain`, bare alias disambiguation, bounded nested-join recursion, and friendly diagnostics for out-of-scope SQL forms.
- **Edit:**
  - `crates/query/src/syntax/sql.rs` (create)
  - `crates/query/src/syntax/mod.rs` (add `pub mod sql;` and re-export `parse_expr`, `parse_filter_expr`, `parse_sql`, `parse_sql_tokens`)

### Contracts

#### `crates/query/src/syntax/sql.rs`
```rust
use crate::error::InvalidQuery;
use crate::text::{SQL_LIMITS, TextKind};
use super::ast::*;
use super::expr::Parser;
use super::lexer::{Keyword, Token, TokenKind, tokenize};

/// Parses a single Shape B SQL statement from pre-tokenized (and placeholder-indexed) tokens.
pub fn parse_sql_tokens(tokens: Vec<Token<'_>>) -> Result<Statement, InvalidQuery>

/// Convenience wrapper: tokenizes `text` with `SQL_LIMITS` and parses a single Shape B SQL statement.
pub fn parse_sql(text: &str) -> Result<Statement, InvalidQuery>
```

### Steps

1. Wire `Parser::parse_query_fn = Some(parse_query)` inside `parse_sql_tokens`.
2. Implement `parse_statement(&mut self) -> Result<Statement, InvalidQuery>`:
   - Check leading token:
     - `TokenKind::Eof | TokenKind::Semicolon`: return `"only SELECT queries are allowed"` at leading token span.
     - `Keyword::Explain`: consume; if next token is `(` check `self.looks_like_query_deep()` (accept `EXPLAIN (SELECT ...)`, reject `EXPLAIN (ANALYZE ...)` as `"only plain EXPLAIN of a query is allowed"`); if next token is `ANALYZE`, `VERBOSE`, `QUERY`, `ESTIMATE`, or anything that cannot start a query (`SELECT`, `WITH`, `VALUES`, `(`), return `"only plain EXPLAIN of a query is allowed"` at `EXPLAIN` span; otherwise parse `Query` and wrap in `Statement::Explain`.
     - `Keyword::Describe | Keyword::Desc`: return `"only plain EXPLAIN of a query is allowed"` at token span.
     - `Keyword::Select | Keyword::With | Keyword::Values | TokenKind::LParen`: parse `Query` and wrap in `Statement::Query`.
     - Any DDL/DML/session keyword (`Insert`, `Update`, `Delete`, `Create`, `Drop`, `Alter`, `Truncate`, `Merge`, `Grant`, `Revoke`, `Set`, `Show`, `Use`, `Begin`, `Commit`, `Rollback`, `Copy`, `Table`) or unknown start word (e.g. `"SELEC 1"`) → `"only SELECT queries are allowed"` at leading token span.
   - Consume at most one trailing `;`:
     - If `;` was consumed and next token is not `Eof` → `"only one statement is allowed"` at next token span.
     - Else if not `Eof` → `"unexpected text after the expression"` at next token span.
3. Implement `parse_query(&mut self) -> Result<Query, InvalidQuery>`:
   - Use borrow-safe recursion wrapper (`self.enter_recursion()?; let res = self.parse_query_inner(); self.depth -= 1; res`).
   - Optional `WITH`: if next token is `RECURSIVE` → `"recursive queries are not allowed"` at `WITH` span; parse comma-separated `name [(col1, ...)] AS (<parse_query>)`.
   - Parse `body = parse_set_expr()`.
   - Optional `ORDER BY`: reject `ORDER BY ALL` (`"unsupported query clause"`); parse non-empty comma-separated `parse_order_by_item()`.
   - Optional `LIMIT` / `OFFSET` in either order (reject duplicate `LIMIT` or duplicate `OFFSET`; reject `LIMIT ALL`; reject `LIMIT ... BY` with `"LIMIT ... BY is not supported"`; reject MySQL `LIMIT m, n` comma after `LIMIT <expr>` with `"LIMIT offset, count is not supported; use LIMIT count OFFSET offset"`; accept optional `ROW` / `ROWS` after `OFFSET <expr>`).
   - Reject trailing `FETCH`, `FOR`, `SETTINGS`, `FORMAT` with `"unsupported query clause"`.
4. Implement **iterative 2-level `parse_set_expr()`** (flat `SetOpChain`, depth 1!):
   - `parse_union_except()`: parse `first = parse_intersect()`; loop on `UNION` / `EXCEPT`:
     - Parse optional `ALL` / `DISTINCT`; if `BY` + ident `"NAME"` (case-insensitive) follows → `"BY NAME set operations are not supported"`.
     - Reject `EXCEPT ALL` → `"INTERSECT ALL and EXCEPT ALL are not supported"`.
     - Push `SetOpBranch { op, all, right: parse_intersect(), span }` into `ops`.
   - `parse_intersect()`: parse `first = parse_set_term()`; loop on `INTERSECT`:
     - Reject `BY NAME` and `INTERSECT ALL` with exact messages above.
     - Push `SetOpBranch` into `ops`.
   - `parse_set_term()`:
     - `SELECT` → `SetExpr::Select(Box::new(parse_select()?))`
     - `VALUES` → `SetExpr::Values(rows, span)` (non-empty comma-separated `(e1, e2, ...)`)
     - `(` → consume `(`, `q = parse_query()?`, expect `)` → `SetExpr::Query(Box::new(q))`.
5. Implement `parse_select(&mut self) -> Result<Select, InvalidQuery>`:
   - Consume `SELECT`.
   - Optional `ALL` or `DISTINCT` (if `DISTINCT ON` → `"SELECT DISTINCT ON is not supported"`).
   - Parse non-empty comma-separated `SelectItem` (reject trailing comma like `SELECT a, FROM spans`!):
     - `*` → `SelectItem::Wildcard`
     - `<ident> . *` (including `QuotedIdent`! peek 3 tokens: ident/non-reserved-kw, `.`, `*`) → `SelectItem::QualifiedWildcard`
     - Else `expr = parse_expr_bp(0)`, then optional `AS <ident>` (reject `AS (...)` multi-alias) or bare `<ident>` when token is `Ident`, `QuotedIdent`, or `Keyword(kw)` with `kw.can_start_bare_alias()`.
   - If `INTO` follows → `"SELECT INTO is not allowed"` at `INTO` span.
   - Optional `FROM`: non-empty comma-separated `parse_table_with_joins()`.
   - Optional `WHERE <expr>`.
   - Optional `GROUP BY`:
     - If `ALL` → `"GROUP BY ALL is not supported"`.
     - Parse comma-separated expressions; if an item starts with `ROLLUP`/`CUBE`/`GROUPING` (for `GROUPING SETS`), return `"ROLLUP, CUBE, and GROUPING SETS are not supported"`.
     - If trailing `WITH ROLLUP` / `WITH CUBE` → `"ROLLUP, CUBE, and GROUPING SETS are not supported"`.
   - Optional `HAVING <expr>`.
   - Optional `WINDOW`: comma-separated `<name> AS ( <named_or_spec> )` or `<name> AS <other_name>`.
   - Reject `QUALIFY` / `PREWHERE` / `CLUSTER BY` / `DISTRIBUTE BY` / `SORT BY` / `LATERAL` with `"unsupported SELECT clause"`.
6. Implement `parse_table_with_joins` and `parse_table_factor`:
   - Reject `LATERAL` (`"LATERAL subqueries are not supported"`), `ONLY` (`"table inheritance qualifiers are not supported"`), `TABLE (` (`"\`TABLE\` is not allowed in FROM"`), `PIVOT`/`UNPIVOT` (`"\`PIVOT\`/\`UNPIVOT\` is not allowed in FROM"`), and case-insensitive `Ident` table-factor forms followed by `(`: `JSON_TABLE`, `OPENJSON`, `XMLTABLE`, `FUNCTION`, `SEMANTIC_VIEW`, `MATCH_RECOGNIZE`.
   - `(`:
     - If `self.is_direct_query_start()`: consume `(`, `q = parse_query()?`, expect `)`, parse optional `TableAlias` → `TableFactor::Derived` (reject trailing `TABLESAMPLE`).
     - Else (`NestedJoin`): use borrow-safe wrapper `parse_nested_join` (`self.enter_recursion()?; ... self.depth -= 1;`)! Consume `(`, `inner = parse_table_with_joins()?`; if `inner` is an unaliased `TableFactor::Derived { subquery, alias: None, .. }` with empty `joins` and next token is `UNION`/`INTERSECT`/`EXCEPT`/`ORDER`/`LIMIT`/`OFFSET`, continue parsing the set-op/query tail (so `FROM ((SELECT 1) UNION (SELECT 2)) t` works!), expect `)`, parse optional `TableAlias` → `TableFactor::Derived`; otherwise expect `)`, parse optional `TableAlias` → `TableFactor::NestedJoin` (so `FROM ((SELECT ...) a JOIN (SELECT ...) b USING (trace_id)) AS j` works cleanly!).
   - `UNNEST` **only when immediately followed by `(`** (so a CTE named `unnest` still works as `TableFactor::Table`!): parse comma-separated exprs, expect `)`; reject `WITH ORDINALITY` / `WITH OFFSET` (`"WITH ORDINALITY is not supported"`); parse optional `TableAlias` → `TableFactor::Unnest`.
   - Table name `<ident>` (recording `ident.span` as `table_span`):
     - If followed by `.` → `"use the view name alone, without catalog or schema"` at `table_span`.
     - If followed by `(` → `"table functions are not allowed"` at `table_span`.
     - Parse optional `TableAlias` (`[[AS] name [(col1, ...)]]`, accepting `Ident`, `QuotedIdent`, or `Keyword(kw)` with `kw.can_start_bare_alias()`; **before accepting a bare `TokenKind::Ident` without `AS`**, check case-insensitively and do NOT consume it as an alias if it is `"straight_join"`, `"asof"` followed by `Keyword::Join`, or `"force"`/`"ignore"` followed by `"index"` so the trailing modifier / join rejection paths below catch them!).
     - Reject trailing `TABLESAMPLE` (`"TABLESAMPLE is not supported"`), `WITH (` hints (`"table hints are not supported"`), `WITH ORDINALITY` (`"WITH ORDINALITY is not supported"`), `FOR` (`"table time-travel qualifiers are not supported"`), `PARTITION (` (`"table partition clauses are not supported"`), `USE` / `"force"` / `"ignore"` + `"index"` (`"index hints are not supported"`), `PIVOT`/`UNPIVOT`.
   - Join loop:
     - Reject `NATURAL` (`"NATURAL JOIN is not supported; use ON or USING"`).
     - Recognize `[INNER] JOIN`, `LEFT [OUTER] JOIN`, `RIGHT [OUTER] JOIN`, `FULL [OUTER] JOIN`, `CROSS JOIN`; reject `SEMI`/`ANTI`/case-insensitive `ASOF`/`STRAIGHT_JOIN`/`APPLY`/`ARRAY JOIN` (`"unsupported JOIN type"`).
     - Parse right `TableFactor`.
     - For `CROSS JOIN`: `JoinConstraint::None` (reject `ON`/`USING` after `CROSS JOIN`).
     - For other joins: require `ON <expr>` or `USING (<ident>, ...)` (reject `USING (...) AS alias` with `"JOIN USING (...) AS alias is not supported"`).

### Tests (in `crates/query/src/syntax/sql.rs`)
- `parses_all_shipped_console_and_eval_queries` (all 5 web UI examples from `docs/spec/05-query.md` + `eval/stats.rs` unaliased derived table + `sessions` query).
- `parses_ctes_joins_unnest_values_windows_and_set_ops` (multi-CTE with column aliases, CTE named `unnest`, `LEFT`/`RIGHT`/`FULL`/`INNER`/`CROSS` joins with `ON`/`USING`, parenthesized joins including `FROM ((SELECT ...) a JOIN (SELECT ...) b USING (trace_id)) AS j` and `FROM ((SELECT 1) UNION (SELECT 2)) t`, `FROM t, UNNEST(t.tags) AS u(tag) JOIN ...`, `CROSS JOIN UNNEST(...)`, `VALUES`, `UNION ALL` + `INTERSECT` precedence, `EXPLAIN (SELECT 1)`, quoted aliases `"A".*`, named `WINDOW` inheritance, `LIMIT`/`OFFSET` both orders).
- `bare_aliases_vs_clause_keywords` (`FROM traces t WHERE ...`, `FROM spans LEFT JOIN traces ON ...`, `SELECT a b, c AS d FROM traces`, `SELECT left(name, 2) prefix FROM spans`).
- `rejects_out_of_scope_sql_with_exact_messages_and_positions` (empty/`""`/`;`, DDL/DML, `EXPLAIN ANALYZE`, `EXPLAIN (ANALYZE) SELECT 1`, `DESCRIBE`, two statements, `WITH RECURSIVE`, `LATERAL`, `SELECT INTO`, `DISTINCT ON`, `GROUP BY ALL`, `ROLLUP`/`CUBE`/`GROUPING SETS`, `NATURAL JOIN`, `ASOF JOIN`, `ARRAY JOIN`, `INTERSECT ALL`, `EXCEPT ALL`, `BY NAME`, `GROUPS` frame, non-default `RANGE` frame, `TABLESAMPLE`, `FROM spans PARTITION (p0)`, `FROM spans USE INDEX (i)`, `FROM ONLY spans`, `FROM a.b` at `(1, 15)`, `FROM fn()` at `(1, 15)`, `LIMIT 1, 2`, `LIMIT 1 LIMIT 2`, `SELECT 1 MINUS SELECT 2`, `x:foo`, `|>`).
- `flat_512_union_all_chain_and_deep_nested_join_parens_on_2mib_stack` (512 `UNION ALL`s parse/clone/drop cleanly on 2 MiB stack; `SELECT * FROM ` + `(`.repeat(30_000) + `spans` + `)`.repeat(30_000) returns `"the expression is nested too deeply"` in `< 50 ms` on 2 MiB stack).

### Done when
- `cargo test -p cetra-query -- syntax::` passes.
- `cargo clippy -p cetra-query --all-targets -- -D warnings` passes.

### Commit
`query: add Shape B SQL statement and query parser in syntax::sql`

---

## Phase 4 — Atomic Cutover of `cetra-query` Off `sqlparser`

- **Goal:** Switch all of `cetra-query` onto `crate::syntax`, delete all `sqlparser` boilerplate and ~750 lines of manual AST cloning in `binder.rs`, and remove `sqlparser` from `Cargo.toml`, `crates/query/Cargo.toml`, and `Cargo.lock`.
- **Edit:**
  - `Cargo.toml` (remove `sqlparser` from `[workspace.dependencies]`)
  - `crates/query/Cargo.toml` (remove `sqlparser.workspace = true`)
  - `Cargo.lock` (regenerated by cargo)
  - `crates/query/src/text.rs`
  - `crates/query/src/sql/params.rs`
  - `crates/query/src/sql/mod.rs`
  - `crates/query/src/filter.rs`
  - `crates/query/src/bind.rs`
  - `crates/query/src/sql/validate.rs`
  - `crates/query/src/sql/binder.rs`
  - `crates/query/src/sql/run.rs`
  - `crates/query/src/eval.rs`
  - `crates/query/src/fuzz_entry.rs`

### Key AST Migration Mapping (exact reference — do not guess)

| Old `sqlparser::ast` | New `crate::syntax::ast` |
|---|---|
| `Statement::Query(q)` / `Statement::Explain { statement, .. }` | `Statement::Query(q)` / `Statement::Explain(q)` |
| `SetExpr::SetOperation { left, op, set_quantifier, right }` | `SetExpr::SetOp(SetOpChain { first, ops })` (iterate `ops` directly!) |
| `Expr::Identifier(i)` / `Expr::CompoundIdentifier(v)` | `ExprKind::Ident(i)` / `ExprKind::QualifiedIdent(v)` |
| `Expr::Value(v)` (`Number`, `SingleQuotedString`, `Boolean`, `Null`, `HexStringLiteral`) | `ExprKind::Literal(Literal::...)` |
| `Expr::Value(Value::Placeholder("$k"))` | `ExprKind::Param(Box<ParamExpr>)` (`index` is 1-based `$k`; `index == 0` for binder prebound `"$p{n}"`) |
| `Expr::Nested(e)` | `ExprKind::Paren(e)` |
| `Expr::IsNull`/`IsNotNull`/`IsTrue`/`IsFalse`/`IsNotTrue`/`IsNotFalse`/`IsUnknown`/`IsNotUnknown` | `ExprKind::IsTest { expr, test, negated }` |
| `Expr::IsDistinctFrom` / `IsNotDistinctFrom` | `ExprKind::IsDistinctFrom { left, right, negated }` |
| `Expr::CompoundFieldAccess { root, access_chain }` | `ExprKind::Subscript { expr, index }` |
| `Expr::JsonAccess` | **Deleted** (dropped per A1) |
| `Expr::In { expr, target: InTarget::List(l), negated }` / `InTarget::Subquery(q)` | `ExprKind::InList(...)` / `ExprKind::InSubquery(...)` |
| `Expr::Array(Array { elem, named })` | `ExprKind::Array { elements, named }` |
| `Expr::Ceil` / `Expr::Floor` | `ExprKind::Function` (`"ceil"` / `"floor"`) |
| `LimitClause::LimitOffset` / `OffsetCommaLimit` | `Query.limit: Option<Expr>`, `Query.offset: Option<Expr>` (`OffsetCommaLimit` dropped per A1) |
| `clone_sql_expr` / `clone_query` / `clone_set_expr` / `clone_select` / ... (~750 lines in `binder.rs`) | **Deleted** — use `.clone()` directly! |

### Steps (follow in compilation order)

1. **`crates/query/src/text.rs`**:
   - Remove all `sqlparser` imports and `parser()`, `parse_failure()`, `expect_end()`, `tokenizer_failure()`, `position_of()`, `split_appended_location()`, `is_operator()`.
   - Keep `PARSER_RECURSION_LIMIT`, `DENIED_FUNCTIONS`, `TextLimits`, `FILTER_LIMITS`, `SQL_LIMITS`, `TextKind`, and re-export `crate::syntax::span::end_of` and `crate::syntax::lexer::tokenize`.
   - Update unit tests in `text.rs` to test the tightened grammar-exact operator budget (drop `MINUS`, `AT`, `COLLATE`, `~~`, `RLIKE`, `{n:Int}` tests; keep byte limits, 128/512 op limits, `UNION`/`INTERSECT`/`EXCEPT`, `[` subscript, quoted `"union"` = 0, recursion limit 50 via `syntax::parse_filter_expr`, UTF-8 char column test).
2. **`crates/query/src/sql/params.rs` & `crates/query/src/sql/mod.rs`**:
   - Update `pub fn bind_placeholders(tokens: &mut [Token<'_>]) -> Result<Vec<Placeholder>, InvalidQuery>` to iterate `&mut [Token<'_>]` in source order (O(1) stack, exact appearance order even for `OFFSET {a:Int} LIMIT {b:Int}`):
     - On `TokenKind::RawPlaceholder` → return `InvalidQuery::new("write parameters as {name:Type}", token.span.position())`.
     - On `TokenKind::Param { name, ty, ty_span, index }`: validate `ParamKind::parse(ty)` (error at `ty_span.position()`), check conflicting types for repeated `name` (error at `ty_span.position()`), assign 1-based `k`, and stamp `*index = k`.
   - Keep `Placeholder`, `ParamKind`, `SqlParamValue`, `parse_param_values`, `coerce_param_value`, and `sql/mod.rs` re-export of `bind_placeholders` intact. Update unit tests in `params.rs` to pass `&mut tokens` from `crate::syntax::lexer::tokenize`.
3. **`crates/query/src/filter.rs`**:
   - Update doc comment on line 40 (no `sqlparser` mention).
   - Switch `ParsedFilter.ast` to `crate::syntax::ast::Expr`; call `crate::syntax::parse_filter_expr(text)?`.
   - Simplify `Walk`:
     - `ExprKind::IsTest { expr, test: IsTestKind::Null, .. }` → walk `expr`; any other `IsTestKind` (`True`/`False`/`Unknown`) → `forbid(pos, "this expression")`.
     - `ExprKind::Param(_)` → `forbid(pos, "a placeholder")` (belt-and-suspenders; parser already rejects in `Filter` mode).
     - `ExprKind::Subscript { expr, index }` → require `expr.kind` is `ExprKind::Ident(ident)` naming a `DataType::MapUtf8` column (else `forbid(pos, "map access")` for non-ident root, `"unknown column"`, or `"`{name}` is not a map column"`) and `index.kind` is `ExprKind::Literal(Literal::String(_))` (else `"map keys must be string literals"` at `index.span`).
     - `cast_allowed(&SqlType)` exact match arms:
       ```rust
       matches!(
           ty,
           SqlType::Bool { .. }
               | SqlType::Int { spelling: "BIGINT", width: None }
               | SqlType::Float { spelling: "DOUBLE" | "DOUBLE PRECISION", precision: None }
               | SqlType::String { spelling: "VARCHAR" | "TEXT" | "STRING", len: None }
               | SqlType::Timestamp { precision: None, with_tz: None | Some(false) }
       )
       ```
       Rewrite allowed casts to `kind = CastKind::TryCast`.
     - `FunctionCall`: preserve `filter.rs:497–524`'s exact check order: reject `duplicate_treatment.is_some()` (`"DISTINCT is not allowed in a filter"`), `over.is_some()`, `filter.is_some()`, `!within_group.is_empty()`, `name.len() != 1` (`"a qualified name is not allowed in a filter"`), then check `allowed_function(&name)` (`"unknown function \`{name}\`"`) **before** checking `FunctionArg::Wildcard` (`"a wildcard is not allowed in a filter"`) so `count(*) > 1` still reports `"unknown function \`count\`"`.
     - `rewrite_score`: replace with `Expr::new(ExprKind::Ident(Ident::synthetic(...)), span)` (and wrap in `ExprKind::IsTest { test: IsTestKind::True, negated: false }` for `has_score`).
   - Update the 5 leading-keyword test assertions in `filter.rs` (per A2):
     - `EXISTS (SELECT 1)` → `at_pos(1, 1)`
     - `CAST(name AS INT) = 1` → `at_pos(1, 1)`
     - `TRY_CAST(name AS BIGINT) = 1` → `at_pos(1, 1)`
     - `tags @> ARRAY['beta']` → `at_pos(1, 9)`
     - `INTERVAL 1 = start_time` → `at_pos(1, 1)`
4. **`crates/query/src/bind.rs`**:
   - Update doc comments (lines 1, 80, 85 — remove `sqlparser` mentions).
   - Switch `bind_expr`, `bind_expr_with`, `bind_sql_type`, and `ExprResolver` to `crate::syntax::ast::{Expr, Ident, SqlType}`.
   - Exact `ExprResolver::resolve_placeholder` contract:
     ```rust
     fn resolve_placeholder(&self, name: &str, index: usize, pos: Option<Position>) -> Result<Expr, InvalidQuery>;
     ```
     (`ExprKind::Param(p)` passes `(&p.name, p.index, pos)` to `resolver.resolve_placeholder`).
   - Replace `bind_compound_access` with concise `bind_subscript(expr, index)` over `ExprKind::Subscript`, delete `bind_json_access` and its `JsonAccess` unit tests (per A1), and handle `ceil`/`floor` inside `bind_function` (already aliases `ceiling` → `ScalarFn::Ceil`).
   - Update `bind_sql_type` to match `crate::syntax::ast::SqlType` (rejecting non-`None` width/precision on `Int`/`Float`, and precision other than `None | Some(9)` on `Timestamp`).
   - Update `bind.rs:3221` (200-deep `ExprKind::Paren`) and `bind.rs:3500` (`expr_resolver_resolves_qualified_idents_map_subscript_and_placeholders`: use `{p:String}` instead of raw `$1`!).
5. **`crates/query/src/sql/validate.rs`**:
   - Update doc comment (line 35 — remove `sqlparser` mention).
   - Rewrite `parse_and_validate_sql(text, registered)`:
     1. `let mut tokens = crate::syntax::lexer::tokenize(text, &SQL_LIMITS, TextKind::Sql)?;`
     2. `let placeholders = bind_placeholders(&mut tokens)?;`
     3. `let stmt = crate::syntax::parse_sql_tokens(tokens)?;`
     4. `validate_statement(&stmt, registered)?;`
     5. Return `Ok((stmt, placeholders))`.
   - Simplify `pub fn validate_statement(statement: &Statement, registered: &HashSet<String>) -> Result<(), InvalidQuery>` (note updated 2-arg signature; update its callers in `validate.rs` tests) as a clean, iterative semantic sandbox pass (~220 lines):
     - Collect CTE names in scope.
     - Validate identifiers non-empty and NUL-free (preserving direct `validate_statement` AST tests at `validate.rs:1831–1852`!).
     - Validate every `TableFactor::Table` is in `registered` or `ctes` (else `"unknown table \`{name}\`"`).
     - Count tables (`TableFactor::Table | Derived | Unnest`, plus each `Intersect | Except` branch in `SetOpChain` passing `branch.right.span()` so error positions match `validate.rs:1698–1702`!) `<= MAX_TABLES (32)`.
     - Validate `WindowFrameUnits::Range` frames (both inline `OVER` and named `WINDOW` defs) so direct `validate_statement` callers also enforce `"non-row RANGE window frames are not supported; use ROWS BETWEEN instead"`.
     - Walk all `ExprKind::Function`: reject `DENIED_FUNCTIONS` (`"function \`{name}\` is not available in the SQL console"`), filter-only score functions (`"score functions are only available in filters; join the scores view instead"`), and qualified function names (`"qualified function names are not supported"`).
   - Update `validate.rs` tests: update `SELECT 1 INTO t` position to `pos(1, 10)` per A2 (`validate.rs:1623`), drop `MINUS` / `JsonAccess` / `sqlparser_064`-only AST tests, and keep all Shape B security, table-cap, RANGE-frame, and issue-#189 tests.
6. **`crates/query/src/sql/binder.rs`**:
   - Update doc comment (line 68 — remove `sqlparser` mention).
   - Switch all `sqlparser::ast::*` imports and matches to `crate::syntax::ast::*`.
   - **Delete the entire ~750-line manual `clone_*` block** (`clone_sql_expr`, `clone_query`, `clone_set_expr`, `clone_select`, `clone_table_factor`, `clone_join`, `clone_window_frame`, etc.) and replace calls with `.clone()`.
   - Wire `alloc_prebound` + `ScopeResolver::resolve_placeholder`:
     - `alloc_prebound` sets `param.name = format!("$p{counter}")` and `param.index = 0` (leaving `ty_name`/`ty_span` intact).
     - `ScopeResolver::resolve_placeholder(&self, name, index, pos)` checks `if index == 0 { self.prebound.get(name) ... } else { params[index - 1] ... }`.
   - Add `("ceil" | "ceiling" | "floor", 0) => Some(DataType::F64)` to `precoerce_function` (fixes `binder.rs:8823`!).
   - Keep `default_expr_name` unwrapping `ExprKind::Paren`, returning `ident.canonical()` for `Ident` and `parts.last().canonical()` for `QualifiedIdent`, and falling back to `expr.to_string()` (replacing `fmt_sql_expr_for_name`!).
   - Simplify `bind_set_operation_chain` to iterate `SetOpChain.ops` directly, and limit/offset binding to read `query.limit`/`query.offset` directly.
   - Delete `JsonAccess` / `MINUS` / `OffsetCommaLimit` arms and drop the `({j:Int}):foo` line at `binder.rs:8827` (per A1).
   - Update the 4 manual-AST tests in `binder.rs` (`512-op` placeholder chain, deep `NestedJoin`, right-deep `Binary`, deep `FROM`).
7. **`crates/query/src/eval.rs`, `crates/query/src/sql/run.rs`, and `crates/query/src/fuzz_entry.rs`**:
   - `eval.rs:5849, 5915–5924`: replace `text::{parser, parse_failure, expect_end, tokenize}` with `crate::syntax::parse_expr(sql, &SQL_LIMITS, TextKind::Sql)`.
   - `sql/run.rs:30`: update doc comment (no `!Send` `sqlparser::Parser`).
   - `fuzz_entry.rs`: switch both `fuzz_query_expr` AND the unit test `valid_seeds_exercise_engines` (`fuzz_entry.rs:1205–1211`) to `crate::syntax::parse_expr` and `crate::syntax::lexer::tokenize`.
8. **`Cargo.toml` & `crates/query/Cargo.toml`**:
   - Delete `sqlparser` from `[workspace.dependencies]` and `crates/query/Cargo.toml` (cargo updates `Cargo.lock`).

### Tests
- Full test suites of `cetra-query`, `cetra-storage` (`sql::` and `reads`), `cetra-server` (`sql`), and `cetra-cli` (`query`).
- Verify `cargo tree -p cetra-query` contains ZERO `sqlparser`, `sqlparser_derive`, `recursive`, `stacker`, `psm`, `cc`, or `syn`.

### Done when
- `cargo test -p cetra-query` passes completely.
- `cargo test -p cetra-storage -- sql::` and `cargo test -p cetra-server -- sql` pass.
- `cargo clippy --workspace --all-targets -- -D warnings` passes.
- `cargo tree -p cetra-query | rg "sqlparser|stacker|psm|recursive|syn"` returns zero matches.

### Commit
`query: cut over Filter DSL and Shape B SQL to native syntax parser and remove sqlparser`

---

## Phase 5 — Docs, Specs, Fuzz Corpus Replay & Full Workspace Verification

- **Goal:** Update specs, decisions, roadmap, `AGENTS.md`, and stale comments for `D-QE-16`, refresh `fuzz/Cargo.lock`, replay all fuzz corpora/regressions, and pass the full repository verification gate.
- **Edit:**
  - `docs/spec/05-query.md`
  - `docs/mvp-decisions.md`
  - `docs/roadmap.md`
  - `AGENTS.md`
  - `crates/storage/src/sql/mod.rs` (line 299 doc comment only)

### Steps

1. Update `docs/spec/05-query.md`:
   - Lines 3 & 62: replace `sqlparser` (`GenericDialect`) with `cetra-query::syntax` (pure-Rust lexer, recursive-descent SQL parser, and Pratt expression parser, `D-QE-16`).
   - Lines 71 & 112: update the operator-token budget to the exact 17 symbol + 11 keyword operators of our grammar (`=`, `!=`/`<>`, `<`, `<=`, `>`, `>=`, `+`, `-`, `*`, `/`, `%`, `||`, `@>`, `->`, `->>`, `::`, `[`; and `AND`, `OR`, `NOT`, `IS`, `IN`, `BETWEEN`, `LIKE`, `ILIKE`, `UNION`, `INTERSECT`, `EXCEPT`), and remove `MINUS` from line 112.
   - Line 123: update `{name:Type}` description (lexed natively as parameter tokens and indexed in place, rather than rewritten to `$n` before parsing; raw `$1`/`?` still rejected with 400).
2. Add `D-QE-16` to `docs/mvp-decisions.md` recording the replacement of `sqlparser`, the dropped undocumented extras (`:` JSON paths, `LIMIT offset, count`, `MINUS`), leading-keyword error positions, ASCII parameter names `[A-Za-z_][A-Za-z0-9_]*`, and the tightened operator budget.
3. Update `docs/roadmap.md` (QE row) and `AGENTS.md` (§ Dependencies — remove `sqlparser` pin mention; § Layout — note native SQL & Filter DSL parser in `crates/query`).
4. Update the stale `sqlparser` `Rc` doc comment in `crates/storage/src/sql/mod.rs:299`.
5. Run `just fuzz-lock` and verify all fuzz corpus & regression replays pass under `just test` (especially `fuzz/corpus/{filter_dsl,query_expr,sql}` and `fuzz/regressions/{filter_dsl,query_expr,sql}`).
6. Run the full workspace gates (`just check-rust`, `just check-docs`, `just deny`).

### Tests
- Full fuzz corpus & regression replay (`filter_dsl`, `query_expr`, `sql`).
- Full `just check-rust` (fmt, clippy, nextest, doctests, ee headers, golden dirs, deny-policy).
- `just check-docs` and `just deny`.

### Done when
- `just check-rust` passes.
- `just check-docs` passes.
- `just deny` passes.
- `rg "sqlparser" Cargo.toml crates/ fuzz/` returns zero matches.

### Commit
`docs: record D-QE-16 native SQL parser and update spec 05`
