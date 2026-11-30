# sqlparser 0.64.0 `GenericDialect`: which source positions each node's span covers

> Reference for track SP (docs/plans/sp-sql-parser). Facts about sqlparser 0.64.0 with `GenericDialect`, read from its source (Apache-2.0; described, not copied) and checked against the real crate with small probes on 2026-11-29/30. Citations are `file:line` inside the sqlparser 0.64.0 crate. Precedence of sources when they disagree: the golden record (`tools/sql-oracle/golden/`, which today's pipeline wrote) wins over this file; the design (`00-design.md`, tiers, accidents, Appendix A) decides what our parser accepts. This file says what sqlparser does; it does not say what we keep.


Files: S = `src/ast/spans.rs`, T = `src/tokenizer.rs`, P = `src/parser/mod.rs`, A = `src/ast/mod.rs`.
Verified by running a probe crate against 0.64.0 (Generic and PostgreSql dialects): every "start" below matches observed output unless marked (read-only).

## 0. Primitives

- `Location {line, column}`, 1-based, derives Ord (line first, then column) (T:553-556). Line 0 / column 0 means "empty" (T:556-566).
- `Span {start, end}` (T:619). `Span::EMPTY` = `(0,0)->(0,0)` exactly (T:635, T:646-651).
- `Span::union(a, b)` (T:668-679): if `a == EMPTY` return `b`; else if `b == EMPTY` return `a`; else `start = min(a.start, b.start)`, `end = max(a.end, b.end)`. Pattern match is on the WHOLE span equal to EMPTY, so a span with start (0,0) and a non-zero end is not empty. Because of min, the ORDER of the unions never changes `.start`; `.start` = the smallest real location among all non-empty parts.
- `union_opt(a, None)` = a; `union_opt(a, Some(b))` = `a.union(b)` (T:684-689).
- `Span::union_iter` (T:708-712): `reduce(union)`, empty iterator -> `Span::empty()`. If every part is EMPTY, `reduce` unions EMPTY with EMPTY = EMPTY (first arm returns `other`, which is EMPTY). So an all-empty (or no) parts node is EMPTY = "no position".
- `union_spans` helper in S:55-57 just calls `union_iter`.
- A node without position has span `(0,0)->(0,0)`; its `.start` is `Location(0,0)`, whose `Display` prints nothing (T:569-575).
- `Ident::new`, `Ident::with_quote` -> `Span::empty()` (A:337-360). `with_span`/`with_quote_and_span`/`Word::into_ident(span)` carry the token span (quoted identifiers: span covers the quote characters since it is the token span).
- `AttachedToken` (a wrapped `TokenWithSpan`): `AttachedToken::empty()` is an EOF token with an empty span (attached_token.rs:85-90). Parser-built nodes use real tokens.
- `Value::with_span(span)`; `ValueWithSpan.span` is the span of the token that produced it (P:13196-13200: `let span = next_token.span`).
- `Ident`, `ValueWithSpan` carry spans in a field, `Spanned for ValueWithSpan` returns `self.span` (S:2402-2406).

## (a) EOF

- The tokenizer never emits an EOF token (grep: only `TokenWithSpan::new_eof()` T:768-771, which is `wrap(Token::EOF)` = empty span).
- The parser synthesizes EOF when it runs past the token vec: `EOF_TOKEN` const, span `(0,0)->(0,0)` (P:198-204), used by `token_at`, `peek_*`, etc. (P:4649-4652, 4735, 4756, 4783).
- So an error "found: EOF" has `Location(0,0)`, and `Display for Location` prints nothing for line 0 (T:569-575). The message then has no " at Line: .., Column: ..". For our parser: error at EOF = position none / (0,0), not "end of input".

## 1. Expr variants (S:1642-1852, `impl Spanned for Expr`)

| Node | Parts unioned (in code order) | .start | file:line | Notes |
|---|---|---|---|---|
| Identifier | `ident.span` | the identifier token (incl. opening quote) | S:1645 | Idents built with `Ident::new`/`with_quote` have empty span. |
| CompoundIdentifier | union of each `ident.span` | first part (min) | S:1646 | If an ident part has EMPTY span it is skipped; e.g. parts created by `Ident::with_quote` (single-quoted idents in `parse_wildcard_expr`, P:1383-1384,1393-1396) are empty. Dots are not included. Parser-built via `build_compound_expr` (P:2276) from root + dot chain. |
| Value | `ValueWithSpan.span` | the literal token | S:1734, S:2402 | Placeholder `:p` / `@p` is the union of the colon token and the name token (P:13300-13301), so `:p` start = the colon. `$1` and `?` are one token. TRUE/FALSE/NULL are one token. Quoted string span includes quotes. |
| TypedString | `value.span()` only | the string literal, NOT the type keyword (`DATE`) | S:1735 | `DATE '2020-01-01'` start = col of `'`. Type name/`uses_odbc_syntax` not included. |
| Interval | `interval.value.span()` only | the value expression (usually the string literal) | S:1837 | Not the `INTERVAL` keyword, not the unit (`DAY`), not precision. Parser: value = `parse_prefix()` in dialects that do not require a qualifier (P:3497-3510), `parse_expr()` otherwise. |
| Nested | `expr.span()` | the inner expression | S:1733 | Parens excluded (P:2093: `Expr::Nested` built from the inner expr; `(`/`)` consumed and dropped). `(a)` starts at `a`. |
| Tuple | union of element spans | first element | S:1742 | Parens excluded. `()` empty -> EMPTY. |
| UnaryOp | `expr.span()` | the OPERAND (op token not included) | S:1757 | `-1` starts at `1`; `NOT a` starts at `a`; `NOT EXISTS (..)` = `Exists{negated}` = query start; postfix `!` also just the operand. Verified. |
| BinaryOp | `left.span()` then `right.span()` | left's start | S:1690 | Operator token not included. |
| IsNull / IsNotNull / IsTrue / IsNotTrue / IsFalse / IsNotFalse / IsUnknown / IsNotUnknown | `expr.span()` | operand start | S:1650-1657 | IS/NULL keywords not included. `x NOTNULL`/`x NOT NULL` (-> IsNotNull) same. IsJson (S:1658), IsNormalized (S:1715ish) also operand only. |
| IsDistinctFrom / IsNotDistinctFrom | `lhs`, `rhs` | lhs start | S:1664-1665 | |
| Between | `expr`, `low`, `high` | expr start | S:1683-1689 | `negated` ignored. |
| InList (`Expr::In` + `InTarget::List`) | `expr.span()`, then each list item | expr start | S:1666-1672 | Parens not included. `x IN ()` = just expr. |
| InSubquery (`InTarget::Subquery`) | `expr`, `subquery.span()` | expr start | S:1673-1675 | Query span, no parens. |
| InUnnest (`InTarget::Unnest`) | `expr`, `array_expr` | expr start | S:1676 | `UNNEST` keyword not included. |
| In ... Table{name,args} | expr, name parts, args | expr start | S:1677-1681 | Dialect-specific (Generic/SQLite). |
| Exists | `subquery.span()` | the Query start (its WITH token or SELECT token) | S:1831 | `EXISTS` keyword, parens, `negated` not included. `EXISTS (SELECT 1)` start = the `SELECT`. |
| Subquery (`Expr::Subquery`) | `query.span()` | Query start (WITH/SELECT/VALUES paren) | S:1832 | `(SELECT 1)` start = `SELECT` (paren excluded). |
| Like / ILike / SimilarTo | `expr.span()`, `pattern.span()` | expr start | S:1691-1714 | `escape_char`, `any`, `negated` ignored. |
| RLike | ALWAYS `Span::empty()` | none | S:1705 (`Expr::RLike { .. } => Span::empty()`) | Also covers REGEXP. Verified: `SELECT x RLIKE 'a'` item span = (0,0). The enclosing Select/Query/Statement still gets its start from the SELECT token. |
| Cast (CAST, TRY_CAST, SAFE_CAST, `::`) | `expr.span()` only | the OPERAND | S:1770-1775 | `kind`, data type, FORMAT not included. `CAST(a AS int)` start = `a` (col 13, after `CAST(`). `a::int` start = `a`. Verified. |
| Convert | expr, charset, styles | operand | S:1758-1769 | (not requested; for completeness) |
| Case | `case_token.span`, then (operand, each `condition`, each `result`, else_result), then `end_token.span` | the CASE token | S:1811-1830 | Only expression with both keyword tokens attached. WHEN/THEN/ELSE keywords not included individually (irrelevant: inside the range). |
| Array (`[..]` and `ARRAY[..]`) | union of element spans | first element | S:1743, S:1904-1912 | Brackets and `ARRAY` keyword not included. `[]` -> EMPTY. `ARRAY[1]` start = the `1`. |
| CompoundFieldAccess | `root.span()`, then each `access_chain` item span | root start (if root non-empty) | S:1647-1649 | Dot(expr) = expr span; Subscript Index = index expr span only (no brackets); Slice = union of lower/upper/stride present, `[:]` -> EMPTY (S:1854-1873, S:1875-1882). Dots not included. `a[1]` starts at `a`. For `(x).y` root = Nested = inner `x`. |
| JsonAccess | `value.span()`, `path.span()` | value start | S:1745 | `JsonPath` span = union of elem spans (S:1989-1999); `JsonPathElem::Dot` is ALWAYS empty; Bracket/ColonBracket = key Expr span (S:2001-2009). |
| Extract | `expr.span()` only | the operand | S:1780-1784 | `EXTRACT(YEAR FROM d)` start = `d`. Field not included. |
| Ceil / Floor | `expr.span()` only | operand | S:1717-1718 | `CeilFloorKind::Scale(value)` and datetime field NOT included. |
| Substring | `expr`, `substring_from`, `substring_for` | min of those = `expr` start | S:1785-1795 | Includes SUBSTR shorthand. |
| Trim | `expr`, `trim_what`, each of `trim_characters` | MIN of them | S:1796-1809 | `TRIM('x' FROM y)`: expr=y, trim_what='x'; union by min gives `'x'`. BOTH/LEADING/TRAILING not included. |
| Position | `expr`, `in` | expr start (the needle) | S:1719-1720 | `POSITION('a' IN b)` start = `'a'`. If parse falls back to function call form (no IN), it is a `Function`. |
| Overlay | expr, what, from, for | expr start | S:1721-1729 | not requested |
| Collate | `expr.span()`, then union of `collation` ObjectName part spans | expr start | S:1730-1732 | COLLATE keyword not included. Parser attaches COLLATE in `parse_subexpr` right after prefix+compound (P:1469-1477) and also in `parse_infix` (P:4316+). |
| AtTimeZone | `timestamp`, `time_zone` | timestamp start | S:1776-1779 | |
| AnyOp / AllOp | `left`, `right` | left start | S:1746-1756 | Parser strips `ANY(`/`)` parens; right is the inner expr (or subquery expr incl. paren handling, see P:4034). |
| Function | see section 2 | name's first non-empty part | S:1736, S:1915-1941 | |
| Wildcard (`Expr::Wildcard`) | `token.0.span` (the `*` token) | the `*` | S:1838 | `(*)` form keeps the `*` token only (P:1424-1427). |
| QualifiedWildcard (`Expr::QualifiedWildcard`) | each `ObjectNamePart.span()` of the name, then `token.0.span` (the `*`) | first name part with a span | S:1839-1846 | If first part has empty span (single-quoted idents in `parse_wildcard_expr`), start = next part, or the `*`. |
| Prefixed | `value.span()` | value | S:1810 | prefix ident not included (e.g. `_utf8'x'`). |
| OuterJoin / Prior | inner expr | inner | S:1847-1848 | |
| MemberOf | value, array | value | S:1851 | |

Always-EMPTY Expr kinds: `RLike`, `MatchAgainst`, `Struct`, `Named`, `Dictionary`, `Map`, `Lambda` (S:1705, 1744, 1833-1836, 1850).

## 2. Function and arguments (S:1915-2000, 2342-2376, parser P:2609-2800)

`Function.span()` (S:1915-1941) unions, in order:
1. each `ObjectNamePart.span()` of `name.0` (Identifier -> `ident.span`; `ObjectNamePart::Function` -> `func.name.span` union its args, S:1892-1902);
2. `args.span()`;
3. `parameters.span()`;
4. `filter` expr span (if any);
5. each `within_group` `OrderByExpr.span()`.

NOT included: `over` (comment "todo", S:1927 / destructured `over: _`), `null_treatment`, `uses_odbc_syntax`, the parentheses, `DISTINCT`/`ALL`.

- `FunctionArguments::None` -> EMPTY; `Subquery(q)` -> `q.span()`; `List(l)` -> `l.span()` (S:1943-1951).
- `FunctionArgumentList.span()` (S:1953-1968): each arg's span, then each clause's span. `duplicate_treatment` is NOT included ("todo"). `count(DISTINCT x)` start = `count` anyway; the span `end` stops at `x`.
- `FunctionArgumentClause` (S:1970-1987): `IgnoreOrRespectNulls`, `OnOverflow`, `JsonNullClause`, `JsonReturningClause` -> EMPTY; `Where(e)`, `Limit(e)`, `Separator(v)`, `Having(_, e)` -> that expr/value; `OrderBy(vec)` -> union of `i.expr.span()` (WITH FILL / options not included).
- Start of a Function = the min over the parts, in practice the first name part. For a multi-part name `a.b.f(x)`: parser flattens (P:2300-2325, `build_compound_expr`) into `name = [a, b, f]` with each part's own ident span, so the FIRST part (`a`) starts the span (min). If the first parts' idents were empty-span, the first non-empty wins.
- `now()`, `count(*)`, `f()`: args is `List` with no args -> EMPTY; still name span applies. `count(*)` : `FunctionArgExpr::Wildcard` is EMPTY (see below) but name provides start.
- Time functions without parens (`CURRENT_TIMESTAMP`) and `CURRENT_USER` etc. (P:1642ff): `args = None`, name span only.
- `OVER (...)` excluded: `sum(x) OVER (PARTITION BY y)` span ends at `)` of args (verified end col 13 for `sum(x)`... start unaffected).
- `FunctionArg` (S:2342-2363): `Named{name, arg}` -> `name.span` union `arg.span()`; `Unnamed(arg)` -> `arg.span()`; `ExprNamed{name, arg}` -> both.
- `FunctionArgExpr` (S:2365-2376): `Expr(e)` -> `e.span()`; `QualifiedWildcard(objname)` -> union of name part spans (the trailing `*` is dropped: `From<Expr>` A:8136-8143 discards the token); `Wildcard` -> EMPTY; `WildcardWithOptions(_)` -> EMPTY.
- `maybe_parse_aliased_function_arg` yields `Expr::Named` which is EMPTY (only dialects with aliased fn args).

## 3. Window / ordering (S:1433-1449, 2317-2340)

- `WindowSpec`, `WindowFrame`, `WindowFrameBound`, `WindowType`: NO `Spanned` impl at all. They are only reachable via `Function.over` (ignored) and `NamedWindowDefinition` (second field ignored). Never contribute.
- `NamedWindowDefinition(ident, _)` (S:2555-2564): `ident.span` only (window name, not `AS (...)`).
- `OrderByExpr` (S:2317-2327): `expr.span()` union `with_fill.span()` (WithFill = union of from/to/step, S:2329-2340). ASC/DESC/NULLS ignored.
- `OrderBy` (S:1433-1445): `OrderByKind::Expressions` -> union of each `OrderByExpr.span()` plus `interpolate` spans; `OrderByKind::All(_)` -> EMPTY. The `ORDER BY` keywords not included.

## 4. Query level (S:118-260)

| Node | Parts unioned in order | .start | file:line | Notes |
|---|---|---|---|---|
| Query | `with.span()`, `body.span()`, `order_by.span()`, `limit_clause.span()`, `fetch.span()` | WITH token if present, else body start | S:118-142 | `locks`, `for_clause`, `settings`, `format_clause`, `pipe_operators` ignored. Parenthesized body: no parens. |
| With | `with_token.0.span`, then each `Cte.span()` | the WITH token | S:186-198 | `RECURSIVE` not included separately. Parser P:15461-15465 attaches the real token. |
| Cte | `alias.span()` (TableAlias), `query.span()`, `from` ident span, `closing_paren_token.0.span` | the CTE name | S:200-220 | `AS`, `MATERIALIZED`, opening paren not included (inside range anyway). The closing `)` IS included -> extends `end`. |
| SetExpr::Select | `select.span()` | the SELECT token (see Select) | S:222-231 | |
| SetExpr::Query (parenthesized) | `query.span()` | the inner query start (paren excluded) | S:224 | `(SELECT 1)` statement starts at col 2. Verified. |
| SetExpr::SetOperation | `left.span()`, `right.span()` | left start | S:225-230 | Operator/quantifier not included. |
| SetExpr::Values | `Values.span()` | the OPENING PAREN of the first row | S:243-256 | `rows: Vec<Parens<Vec<Expr>>>` (query.rs:3779); `Parens.span()` = `opening_token.span` union `closing_token.span` (S:112-116). Rows: `[]`->EMPTY, `[f]`->f, `[f,..,l]`-> f union l. `VALUES (1),(2)` starts at the first `(` (col 8), NOT at `VALUES` (verified). `ROW` keyword (MySQL explicit_row) not included. |
| SetExpr::Table | EMPTY | none | S:232 | `TABLE t` form. |
| SetExpr::Insert/Update/Delete/Merge | statement spans | n/a | S:230-239 | not requested |
| LimitClause::LimitOffset | `limit.span()` (Option<Expr>), `offset.span()`, each `limit_by` expr | first of them | S:144-157 | `LIMIT` keyword not included; `LIMIT ALL` -> `limit: None`. |
| LimitClause::OffsetCommaLimit | `offset.span()`, `limit.span()` | offset | S:158-160 | MySQL `LIMIT o, n` |
| Offset | `value.span()` | the value | S:163-172 | `OFFSET`, `ROWS` not included. |
| Fetch | `quantity.span()` (an `Expr::Value` number) or EMPTY | the number | S:174-184 | `FETCH FIRST ROWS ONLY` (no quantity) -> EMPTY. `percent`, `with_ties`, keywords not included. Quantity is always `Expr::Value(parse_value())` (P:20847-20870). |
| GroupByExpr | `Expressions(exprs, modifiers)` -> union of expr spans (modifiers ignored); `All(_)` -> EMPTY | first expr | S:1451-1460 | `GROUP BY` keywords not included. `Select` always unions `group_by.span()` (even empty vec -> EMPTY). |

## 5. Select (S:2487-2534)

Union order (S:2517-2533): `select_token.0.span`; each projection `SelectItem.span()`; `into`; each `from` TableWithJoins; each `lateral_views`; `prewhere`; `selection`; each `connect_by`; `group_by.span()`; `cluster_by`; `distribute_by`; `sort_by` (each element is an Expr / OrderByExpr by their own span); `having`; each `named_window`; `qualify`.

Ignored (destructured as `_`): `optimizer_hints`, `distinct` ("todo"), `select_modifiers`, `top` ("todo, mysql"), `exclude`, `window_before_qualify`, `value_table_mode`, `top_before_distinct`, `flavor`.

- `.start` = SELECT token start in the normal case (select_token is the first token and everything else follows). `DISTINCT`, `TOP n`, `ALL` do not matter.
- SURPRISE (from-first dialects: Generic, DuckDB, BigQuery, ClickHouse, Databricks `supports_from_first_select`): `FROM t SELECT 1` -> `select_token` is the SELECT token (P:16164) but `from` precedes it in the source, so min start = the TABLE NAME `t` (col 6), not the `FROM` keyword (verified: stmt starts (1,6)). If no SELECT follows (`FROM t`), `select_token` = the FROM token (P:16135) -> start = `FROM`. For PostgreSql dialect from-first is a parse error.
- `SelectInto` (S:2583-2594): union of `targets` ObjectName spans; `INTO` not included.
- `LateralView` (S:2566-2581): `lateral_view` expr span, `lateral_view_name` ObjectName, `lateral_col_alias` idents.
- `ConnectByKind` (S:2536-2553): `ConnectBy`: `connect_token` span union ONLY THE LAST relationship expr (`relationships.last()`); `StartWith`: `start_token` span union `condition`.
- `NamedWindowDefinition`: ident only (see section 3).
- Projection items: see 6. `FROM` item: TableWithJoins, see 7.

## 6. SelectItem and wildcard options (S:2020-2124)

| Node | Parts unioned | .start | line | Notes |
|---|---|---|---|---|
| SelectItem::UnnamedExpr | `expr.span()` | expr start | S:2022 | |
| SelectItem::ExprWithAlias | `expr.span()`, `alias.span` | expr start | S:2023 | `AS` not included; alias ident included. If expr is EMPTY (e.g. RLike) the alias gives the start. |
| SelectItem::ExprWithAliases | expr, each alias | expr start | S:2024-2026 | |
| SelectItem::QualifiedWildcard(kind, opts) | `kind.span()` (ObjectName part spans, or the Expr), then `opts.span()` | first name part (e.g. `t`) | S:2027-2032 | `opts.span()` always contains the `*` token. `t.*` starts at `t`, ends at `*` (verified cols 8-11). |
| SelectItem::Wildcard(opts) | `opts.span()` | the `*` token | S:2033 | Includes `wildcard_token`. |
| WildcardAdditionalOptions | `wildcard_token.0.span`, then ilike, exclude, rename, replace, except, alias | the `*` | S:2038-2061 | Order in code: ilike, exclude, rename, replace, except, alias (rename before replace before except). |
| IlikeSelectItem | EMPTY | none | S:2063-2067 | |
| ExcludeSelectItem | Single(ident) / Multiple(idents) union | first | S:2069-2076 | |
| RenameSelectItem | `ident.span` union `alias.span` each | first | S:2078-2087 | |
| ExceptSelectItem | first_element + additional idents | first | S:2089-2100 | |
| ReplaceSelectItem/Element | `expr.span()` union `column_name.span` | expr | S:2102-2124 | |

The parser path for projection items: `parse_select_item` -> `parse_wildcard_expr` (P:1373-1434, P:20350s) -> for `a.b.*` builds `Expr::QualifiedWildcard`, converts to `SelectItem::QualifiedWildcard(ObjectName(kind), opts(token))`. `Expr::Wildcard` -> `SelectItem::Wildcard`.

## 7. FROM / tables (S:2126-2275, 2378-2482)

| Node | Parts unioned | .start | line | Notes |
|---|---|---|---|---|
| TableWithJoins | `relation.span()`, then each `Join.span()` | relation start | S:2479-2485 | |
| Join | `relation.span()`, `join_operator.span()` | relation start | S:2408-2424 | Keywords (`JOIN`, `LEFT`, `LATERAL`, `GLOBAL`) never included. |
| JoinOperator | Join/Inner/Left/LeftOuter/Right/RightOuter/FullOuter/CrossJoin/LeftSemi/RightSemi/LeftAnti/RightAnti/Anti/Semi/StraightJoin: `constraint.span()`; AsOf: `match_condition` then `constraint`; CrossApply, OuterApply, ArrayJoin, LeftArrayJoin, InnerArrayJoin: EMPTY | constraint start | S:2426-2460 | The doc comment lists CrossJoin as missing but the code (S:2438) returns its constraint span (usually `JoinConstraint::None` -> EMPTY). |
| JoinConstraint | `On(expr)` -> expr span (ON not included); `Using(vec)` -> union of ObjectName spans (S:2462-2477); `UsingAlias(cols, alias)` -> cols + alias ident; `Natural` and `None` -> EMPTY | expr start | S:2462-2477 | |
| TableFactor::Table | union of each `name` part span, then alias: union of `alias.name.span` and each column def name span | first name part | S:2128-2152 | `args`, `with_hints`, `version`, `partitions`, `sample`, `json_path`, `with_ordinality`, `index_directives`, `inheritance` ignored. Alias `AS` not included. NB: `alias.at` ignored here (only in TableAlias::span). |
| TableFactor::Derived | `subquery.span()` then `alias.span()` | the subquery start (SELECT/WITH token) | S:2153-2161 | Parens and `LATERAL` not included. `FROM (SELECT 1) t` start = `SELECT`. |
| TableFactor::NestedJoin | `table_with_joins.span()` then `alias.span()` | start of inner relation | S:2178-2185 | Parens excluded. |
| TableFactor::UNNEST | each `alias.span()` (alias iter first), each `array_exprs` span, `with_offset_alias.span` | MIN of alias and array exprs (the array expr, since alias follows) | S:2162-2177 | `UNNEST` keyword not included; `WITH OFFSET`/`ORDINALITY` flags ignored. `unnest(a)` start = `a`. |
| TableFactor::TableFunction (`TABLE(expr)`) | `expr.span()`, `alias.span()` | expr | S:2161-2165 | `TABLE` keyword excluded. |
| TableFactor::Function | each `name` part span, each `args` FunctionArg span, `alias.span()` | name | S:2186-2199 | `LATERAL`, `WITH ORDINALITY` excluded. `FROM f(1) t` start = `f`. |
| TableFactor::JsonTable / XmlTable / OpenJsonTable | EMPTY | none | S:2200-2201, 2271 | |
| TableFactor::Pivot / Unpivot / MatchRecognize / SemanticView / UnpivotExpr | see S:2202-2270 | n/a | | not requested |
| TableAlias | `name.span`, each column-def `name.span` (`data_type` ignored), `at` ident span | alias name | S:2378-2392 | `AS` not included (explicit flag ignored). |
| TableAliasColumnDef | `name.span` | | S:2394-2400 | |

## 8. Statement and names

| Node | Parts | .start | line | Notes |
|---|---|---|---|---|
| Statement::Query | `query.span()` | Query start | S:333 | No wrapper: for `WITH ...` WITH token; for `(SELECT 1)` the inner SELECT (col 2). |
| Statement::Explain | ALWAYS `Span::empty()` | none | S:475 (`Statement::Explain { .. } => Span::empty()`; also in the "missing" doc list S:314) | `EXPLAIN SELECT 1` -> stmt span (0,0)->(0,0), verified. The inner statement is NOT spanned. Same for ExplainTable (S:474). |
| Ident | `.span` field | token start incl. quote | A:267-276 | Not a `Spanned` impl; `Ident` has the field. Quoted ident span includes quotes. |
| ObjectName | union of each `ObjectNamePart.span()` | first part (min) | S:1884-1890 | `ObjectNamePart::Identifier(i)` -> `i.span`; `Function(f)` -> `f.name.span` union its args (S:1892-1902). Dots not included. Double-dot placeholder part (`Ident::new("")`, P:14564) is EMPTY. |

## (b) Multi-part names: which part starts?

- Union takes the minimum location, so the span starts at the first part that HAS a span; for `a.b.f(x)` that is `a`. Parts with empty spans (idents from `Ident::new`/`with_quote`, e.g. single-quoted segments in the wildcard path P:1393-1396, double-dot empty part) are skipped by `union`.
- Function name `a.b.f`: parser flattens the compound access chain into `ObjectName([a, b, f])` keeping each ident's own span (P:2297-2330). Start = `a`.
- CompoundFieldAccess: start = `root.span().start` since the chain always comes after root in source; if the root span is EMPTY (e.g. `[].x`, an empty array literal root), the first non-empty chain item gives the start. Note root may be `Nested` (inner expr, paren excluded) so `(x).y` starts at `x`.
- `t.col` CompoundIdentifier: `t`.

## (c) Nodes whose span is ALWAYS empty (relevant to our subset)

Expr: `RLike` (incl. REGEXP), `Struct`, `Named`, `Dictionary`, `Map`, `Lambda`, `MatchAgainst`. `FunctionArgExpr::Wildcard` and `WildcardWithOptions`. `FunctionArgumentClause::{IgnoreOrRespectNulls, OnOverflow, JsonNullClause, JsonReturningClause}`. `IlikeSelectItem`. `MatchRecognizePattern`. `JsonPathElem::Dot`. `OrderByKind::All`, `GroupByExpr::All`. `JoinConstraint::{Natural, None}`; `JoinOperator::{CrossApply, OuterApply, ArrayJoin, LeftArrayJoin, InnerArrayJoin}`. `SetExpr::Table`. `TableFactor::{JsonTable, XmlTable, OpenJsonTable}`. `Statement::Explain`, `ExplainTable` (and ~60 other DDL/utility statements, S:291-326). `FunctionArguments::None`. Empty containers (`[]`, `()`, `f()`, `[:]`, `FETCH ... ROWS ONLY`) union to EMPTY.
No Spanned impl (never contributes): `WindowSpec`, `WindowFrame`, `WindowFrameBound`, `WindowType`, data types, `DuplicateTreatment`, `NullTreatment`, `Interval` leading_field/precision, `CastKind`, `CeilFloorKind`, `DateTimeField`, `Top`, `Distinct`, `OffsetRows`.

## Behaviours worth encoding in our own parser

1. Keywords are almost never in a span. Only these keyword tokens count: SELECT (`select_token`; FROM when from-first-no-select), WITH (`with_token`), CASE and END (`case_token`, `end_token`), the `*` of wildcards, the parens of VALUES rows, the closing `)` of a CTE, CONNECT/START tokens.
2. Operand-only spans: UnaryOp, Cast, Extract, Ceil/Floor, Interval (value), TypedString (literal), Nested, Exists, Subquery, all IS predicates.
3. Everything uses min, so on a tie-free input "start" = leftmost non-empty child location.
4. EMPTY children are ignored; a node whose children are all EMPTY has no position and its parent skips it too (e.g. `x RLIKE 'a'` as a projection: item span = (0,0), Select start still SELECT).
