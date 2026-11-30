# Track SP — Own SQL parser: design

`cetra-query` parses the SQL console's statements and the filter DSL with `sqlparser` 0.64.0 (`GenericDialect`), then validates and binds the AST with its own code. sqlparser is 77,000 lines for 17 dialects, with 574 AST types that each derive many traits. We use about a tenth of its grammar and none of its visitor.

It is the slowest dependency we compile, and it sits first on the critical path of the test build: every test target of `cetra-query` and `cetra-storage` starts when its code generation ends.

| Cold build (`cargo build --timings`) | sqlparser unit | It ends at | Whole build |
|---|---|---|---|
| Local, 32 cores, test profile | 56 s | 103 s | 285 s |
| `macbook-m4-vm`, 10 cores, test profile | 181 s | 297 s | 574 s |
| Local, dev profile | 49 s | 86 s | 173 s |
| `macbook-m4-vm`, dev profile | 85 s | 178 s | 242 s |

(Measured by the compile-time profiling session on 2026-11-29, at `4eddafa8`. sqlparser also brings `sqlparser_derive`, `recursive`, `stacker` and `psm`; the last two have C build scripts.)

**Goal.** Replace sqlparser with a hand-written tokenizer and parser inside `cetra-query`, for the SQL console and the filter DSL, so that sqlparser and the four crates it brings leave the workspace. The accepted syntax does not change.

**Non-goals.**
- No new syntax and no removed syntax. Nothing in the UI examples, the docs, `skills/cetra/` or saved queries changes.
- No change to the binder's logic, the optimizer, the plans or the results. The binder changes the types it reads, not what it does with them.
- No change to the limits of D95 and D-A2-1, to `{name:Type}` parameters (D99), or to the allow-lists and deny-list (D-QE-4, D-A2-2).
- No interim change to how sqlparser is built (the `visitor` feature, `opt-level`): it goes away.
- No fix to today's hazards outside parsing, except where the new parser removes one by construction (§ Risks, the uncounted `&&` chain).
- The web's client-side filter tokenizer (`web/src/lib/dsl/dsl.ts`) and the placeholder scanners in `web/src/lib/sql/params.ts` and `crates/cli/src/query.rs` are not touched: they mirror lexical rules that stay the same.

**Decisions:** `D-SP-1`–`D-SP-12` below; M3 copies them to `docs/mvp-decisions.md` § Track SP. `D-SP-1` amends `D-QE-1` ("keeping `sqlparser`"). **Plans:** one per milestone in this directory, each written when its milestone starts.

## The user's answers

Recorded from the session that opened this track (2026-11-29).

| # | Question | Answer |
|---|---|---|
| A1 | Which syntax? | **Exactly what is accepted today.** Every query the sandbox accepts keeps parsing and binds to the same plan; every query it rejects is still rejected. Syntax we reject today may fail to parse, instead of parsing and then being rejected by `validate.rs`. Error messages and positions may improve, but each changed one is listed. |
| A2 | Scope? | The filter DSL moves too (`filter.rs`, `bind.rs`, `text.rs`), not only the SQL console. |
| A3 | Process? | The user reviews this document before any plan is written. |
| A4 | Quick fixes first? | No. |
| A5 | Syntax accepted today with no effect (§ Accepted with no effect)? | Keep every form that binds. |
| A6 | Accidents of sqlparser's parser (§ Accidents)? | Drop them, as listed exceptions to A1. |
| A7 | The nesting limit? | Our own count of 50, never stricter than today's (D-SP-6). |
| A8 | Dedicated messages for exotic constructs? | They may become generic syntax errors (tier 3). |
| A9 | The final fuzz run? | 24 CPU-hours with no finding before sqlparser is removed. |
| A10 | The track name? | SP, `docs/plans/sp-sql-parser/`, `D-SP-n`. ("SP" also abbreviates "service provider" inside two SAML decisions; no track has the letters.) |
| A11 | Reviews and plans? | Cold reviews run on Opus and repeat until no blocker or major is left. A milestone's plan is written only when the previous milestone's plan is reviewed and accepted. Implementers never guess: they stop and ask. |
| A12 | Measure compile time before and after? | No (2026-11-30): drop the cold-build baseline and the final measurement; the deliverable is that sqlparser and its four crates leave the workspace. |

## What exists today

Only `crates/query` uses sqlparser. `crates/storage` and the fuzz crate reach it through `cetra-query`.

**The two pipelines.**
- SQL: `text::tokenize` (size and operator limits) → `params::bind_placeholders` (rewrites `{name:Type}` to `$k` on the token list) → `Parser::parse_statement` → `sql::validate` (the sandbox walk) → `sql::binder::bind_statement` → `optimize`.
- Filter: `text::tokenize` → `Parser::parse_expr` → `filter::Walk` (validates, and rewrites casts and score calls in place) → `bind::bind_expr`.

`bind.rs` binds scalar expressions for both; `binder.rs` calls into it through the `ExprResolver` trait.

**What the code takes from sqlparser, beyond the tree.**

1. **Positions.** About 300 error sites report `Spanned::span().start` of a node, computed when the error is raised. That is the smallest start of all the node's parts, not its first token: `-x`, `NOT x`, `(x)` and `CAST(x AS t)` report the column of `x`; `ARRAY['a']` reports the first element; `INTERVAL '1 day'` the string; `EXISTS (SELECT …)` the `SELECT`. Tests pin many of these. Since the binder replaces subtrees by internal identifiers that have no position, a node's position can change after a rewrite.
2. **Output column names.** An unaliased select item that is not a column is named by sqlparser's `Display` of its expression (`default_expr_name`). So `count(*)`, `COUNT(DISTINCT x)`, `CAST(x AS BIGINT)`, `x::BIGINT`, `a <> b` (even when written `a != b`) and `sum(x) FILTER (WHERE y) OVER (PARTITION BY z)` are column names that clients see. `Display` text also appears in about ten error messages (`casts to `INT` are not allowed`).
3. **Syntax error messages.** A parse failure returns sqlparser's own text (`Expected: an expression, found: FROM`), with its `at Line: L, Column: C` suffix turned into a position.
4. **The token list.** The operator count (D95, D-A2-1) and the `{name:Type}` rewrite work on sqlparser tokens, whitespace and comments included.
5. **In-place rewriting.** The binder replaces group keys, aggregates, window calls and `unnest` calls by internal identifiers (`"\0__cetra_agg_3"`), and renames placeholders. About 750 lines of `clone_*` functions clone the sqlparser tree without recursion.
6. **Fields nobody reads.** About twenty parsed fields are ignored, so their syntax is accepted today with no effect: `VALUES ROW(…)`, `OFFSET 5 ROWS`, `GLOBAL JOIN`, `INTERVAL '1' SECOND(3)`, a type on a table alias column, `IS UNKNOWN` (bound as `IS NULL`), and others (§ Accepted with no effect).
7. **Accidents of sqlparser's parser.** A survey of `GenericDialect` against the real crate found behaviour that is nobody's intent: a nesting-limit overflow inside `NOT` or `CASE` that is caught and retried as an identifier, so 47 `NOT`s parse as a column named `NOT` with an alias; `/*! … */` comments spliced in as code; `1abc` read as the number `1` with the alias `abc`; `END` ending a statement. Which of them reach a plan through our pipeline is checked in M1 (§ Accidents).

The survey, the binder inventory and the corpus inventory are working notes outside the repository; M1 and M2's plans carry what they need from them.

**The order of checks**, which decides which error a text with two faults gets: byte length; the whole text is tokenized; operators are counted; placeholder errors; `|>`; empty and NUL identifiers; the whole statement is parsed; a second statement; trailing text; the `validate` walk; the binder.

**What `validate.rs` does.** 1,930 lines: it walks every sqlparser node kind that can hold an expression or a query, including the many we reject, to refuse by name what the sandbox does not allow (`PIVOT`, `MATCH_RECOGNIZE`, table hints, `SELECT INTO`, …), to check identifiers, and to count tables. Most of its bulk exists because sqlparser parses far more than we accept.

## Design

### D-SP-1 — Where the parser lives

A module `crates/query/src/syntax/` in `cetra-query`: the tokenizer, the AST, the expression and query parsers, `Display`, and the error type. It depends on `std` and `thiserror` only.

Rejected: a new crate `cetra-sql`. It would compile in parallel with `cetra-column`, but the parser is expected to be about 5,000 lines with few derives, a few seconds of compile time, and a crate needs a second user to exist. Rejected: a parser generator or combinator library (`lalrpop`, `chumsky`, `winnow`, `nom`): the goal is to own a small, fast-compiling parser with exact control of errors, and each of them adds compile time or generated code.

### D-SP-2 — One grammar, three tiers

There is one grammar, used by both pipelines. The filter DSL parses one expression of it and then applies its own allow-lists (`filter::Walk`), as today; this keeps its pinned messages (`a subquery is not allowed in a filter`, `CASE is not allowed in a filter`, `this expression is not allowed in a filter`).

Every construct sqlparser parses today falls into one tier:

1. **Accepted.** It can reach a plan today. This includes the syntax accepted with no effect (A5).
2. **Refused by name.** It parses today and `validate.rs`, `filter.rs` or the binder refuses it with its own message. **The parser parses it, the AST holds it, and the same code refuses it at the same step as today.** The AST keeps every sub-expression, subquery and identifier of the construct that today's code visits before the refusal (the expressions of `DISTINCT ON (…)`, of `QUALIFY`, of `* REPLACE (…)`, a `FETCH` quantity), because `validate` checks them first: `SELECT DISTINCT ON (repeat(name, 2)) …` reports the denied function today. So for a text that has no tier 3 construct and no non-query statement, the message, the position and which of two errors wins do not change.
3. **Syntax error.** It is not in the grammar. Today it is refused too (by `validate.rs`, by the binder, or by sqlparser), so only the message changes, to the form of D-SP-7. A text with a tier 3 construct and another fault now always reports the syntax error; that change of precedence is an allowed, listed category.

**Appendix A is the decision**: it assigns a tier to every refused construct. It was drawn this way: tier 2 for what the spec or the docs name, and for standard SQL and the PostgreSQL forms people commonly write in a `SELECT`; tier 3 for vendor extensions (ClickHouse, DuckDB, BigQuery, MySQL, SQL Server, Oracle, Snowflake, Hive) and for rare forms. A test that pins the message of a tier 3 construct is changed to expect a syntax error, and Appendix A names those tests.

**The tables of this document that state facts about sqlparser** (the precedence table, the type list, Appendix A's "today's message", the two tables of forms) were read from its source and from a probe of the real crate. M1 runs every row through today's pipeline and records the outcome; for the precedence rows it also records the shape of sqlparser's tree. Where a row is wrong, the pipeline wins: the row is corrected in this document in M1, and a construct that turns out not to parse today is deleted from Appendix A (it is a syntax error before and after). M2's plan is written from the corrected tables.

Rejected: refusing tier 2 inside the parser, at the first refused construct. It is less code, but it changes which error wins whenever a text has two faults (`SELECT 1 INTO t; SELECT 2` reports the second statement today), and `validate`'s walk does not visit a statement left to right.

Rejected: no tier 3 at all (keep every node kind sqlparser has). That is sqlparser's grammar again.

### D-SP-3 — The AST

Our own types in `syntax/ast.rs`, holding tiers 1 and 2.

- **Shaped like the part of sqlparser's AST we use, with the same type, variant and field names wherever `validate.rs` and the binder read them** (`Expr::BinaryOp { left, op, right }`, `Expr::Nested`, `Expr::Between { expr, negated, low, high }`, `Select`, `SetExpr`, `TableFactor`, …). The binder is 13,000 lines that match on these shapes; keeping them makes its move a change of imports, a deletion of dead arms and a short list of rewrite rules, which a reviewer can read as such and which D-SP-8 depends on. Reshaping the tree to suit the binder better is a later, separate change.
- **Flat where sqlparser is flat:** a dotted name is one `CompoundIdentifier(Vec<Ident>)` of any length, a JSON path one list, a subscript chain one access list, the joins of a `FROM` item one list. None of them adds height.
- **Tier 2 is held as a flag** (`With.recursive`, `Join.natural`, `Like.any`), **a variant** (`Expr::Tuple`, `Expr::AtTimeZone`, `Expr::AnyAll`, `SetQuantifier::All`), **or a marker** that carries the kind of the refused clause, the position sqlparser's span gives it, and the children today's code visits (D-SP-2). A marker without children is allowed only where the clause has none that are visited.
- **No field for syntax that is accepted with no effect**, except where its spelling shows in a column name (D-SP-5).
- **Positions are computed as today.** Leaves and keyword-led nodes store a `Pos` (`line`, `column`; 1-based, in characters): identifiers, literals, `*`, the `SELECT`, `CASE`, `END` and `WITH` keywords, a `VALUES` row's `(`. `pos()` of any other node is the smallest position of the parts sqlparser's span covers for that node, computed when asked, and `None` when no part has one. A tier 2 marker stores the start sqlparser's span gives the refused clause's owner. A node built by the binder has no position. This reproduces today's positions, including after the binder's rewrites. Each node's list of parts is a contract of the M2 plan, taken from sqlparser's `Spanned` implementations; for example a function call covers its name, arguments, `FILTER` and `WITHIN GROUP` but not `OVER`; a cast covers its operand only; `INTERVAL` its value only.
- **Names where the grammar has one part are still lists where tier 2 needs them**: a table name and a function name are `Vec<Ident>`, because `a.b` and `ns.f()` are refused by name.
- **Internal references get their own variant**, `Expr::Internal(InternalRef)` (`GroupKey(i)`, `Aggregate(i)`, `Window(i)`, `Unnest(i)`, `Score { index, part }`), instead of quoted identifiers that start with a NUL byte. The parser never produces it; it has no position and prints exactly as today's identifier does (the quoted NUL name for the binder's references, the bare `__score_{i}_{part}` for the filter's). `ExprResolver` gains a method that resolves it. The check that user identifiers hold no NUL byte stays, because the rejection is part of today's behaviour.
- **Placeholders** are `Value::Placeholder(String)`: `$1` from the parameter rewrite, `:name` (refused by the binder), and the binder's own `$pN` keys for values coerced at their use site, as today.
- **Equality ignores positions**, as sqlparser's does for identifiers and values: two trees are equal when they have the same shape and text. Positions are compared separately where they matter (D-SP-9).
- **Derives:** `Clone` everywhere, `PartialEq` everywhere but written by hand on the types that hold a `Pos`; `Debug` derived everywhere except on `Value`, whose `Debug` prints the kind and the length of a string, number or hex literal, never its text (AGENTS.md § Privacy). No `Hash`, `Ord`, `serde` or visitor. The types are `Send + Sync`.
- **Height is bounded, so recursion on the tree is safe.** Invariant: *every token on which the parser loops to extend a tree leftwards or downwards without recursing is an operator token of D95.* Then a chain is at most as long as the operator limit (512), and every other step down the tree passes a counted recursion point (D-SP-6), so a tree is at most `512 + 50 × k` nodes high, where `k` is the largest number of tree levels one recursion level can add (a small constant the M2 plan computes from the grammar). The two tokens that break the invariant today, `&&` and `:=`, are tier 3. A test enumerates the parser's loop tokens against `is_operator`. Derived `Clone` and `Drop`, the recursive `Display` and `pos()` are tested at the worst case on a 2 MiB stack in a debug build. The 750 lines of iterative `clone_*` go away. The binder keeps its iterative walk of operator chains and its own depth limits.

Sketch, to show the shape only; the M2 plan gives the full definitions, including what each marker holds:

```rust
pub struct Pos { pub line: u32, pub column: u32 }
pub struct Ident { pub value: String, pub quote: Option<char>, pub pos: Option<Pos> }

pub enum Statement { Query(Box<Query>), Explain { body: Box<Statement>, plain: bool }, NotAQuery { pos: Pos } }
pub struct Query { pub with: Option<With>, pub body: SetExpr, pub order_by: Vec<OrderByExpr>,
                   pub limit: Option<Expr>, pub offset: Option<Expr>,
                   pub unsupported: Vec<UnsupportedClause> }
pub enum SetExpr { Select(Box<Select>), Query(Box<Query>), Values(Values), NotAQuery { pos: Pos },
                   SetOperation { op: SetOperator, quantifier: SetQuantifier,
                                  left: Box<SetExpr>, right: Box<SetExpr> } }
pub enum TableFactor { Table { name: Vec<Ident>, args: Option<Vec<Expr>>, alias: Option<TableAlias>, refused: Vec<TableRefusal> },
                       Derived { lateral: bool, subquery: Box<Query>, alias: Option<TableAlias>, refused: Vec<TableRefusal> },
                       NestedJoin { table: Box<TableWithJoins>, alias: Option<TableAlias> },
                       Unnest { exprs: Vec<Expr>, alias: Option<TableAlias>, with_offset: bool } }
pub enum Expr { Identifier(Ident), CompoundIdentifier(Vec<Ident>), Value(Value, Option<Pos>), TypedString { .. },
                Interval { .. }, Nested(Box<Expr>), UnaryOp { .. }, BinaryOp { .. },
                IsNull(..), IsNotNull(..), IsTrue(..), /* … */ IsDistinctFrom(..), IsNotDistinctFrom(..),
                Between { .. }, InList { .. }, InSubquery { .. }, Exists { .. }, Subquery(Box<Query>),
                Like { .. }, ILike { .. }, Cast { .. }, Case { .. }, Array { .. },
                CompoundFieldAccess { .. }, JsonAccess { .. }, Extract { .. }, Ceil(..), Floor(..),
                Substring { .. }, Trim { .. }, Position { .. }, Function(Function),
                Tuple(Vec<Expr>), AtTimeZone { .. }, AnyAll { .. },      // tier 2
                Internal(InternalRef) }
```

### D-SP-4 — The tokenizer and the stages before parsing

One pass over the whole text, producing `Token { kind, pos, range }` (`range` is the byte range) without whitespace or comment tokens. It reproduces `GenericDialect`'s lexical rules:

- identifiers: start with a letter (any Unicode letter), `_`, `#` or `@`; continue with letters, ASCII digits, `_`, `$`, `#`, `@`; quoted with `"` or a backtick, a doubled quote standing for one;
- strings: single quotes, `''` for a quote, no backslash escapes; `X'…'` and `0x…` as hex literals; the other prefixed forms (`E'…'`, `N'…'`, `B'…'`, `R'…'`, `U&'…'`, `Q'…'`, with their own quoting rules) and dollar-quoted strings are tokenized as today, because they take the letter away from an identifier, and are tier 2 (`unsupported literal`, `dollar-quoted strings are not allowed`);
- numbers: `1`, `1.`, `.5`, `1.5e9`, `1L`;
- comments: `--` to the end of the line and nested `/* … */`;
- placeholders: `$` followed by letters or digits, a lone `$`, and `?`, all refused by the parameter stage (`write parameters as {name:Type}`); `:name` is two tokens and reaches the binder;
- **every token kind `GenericDialect` produces, with the same longest match, whether the grammar uses it or not** (`|>`, `=>`, `&&`, `:=`, `|/`, `||/`, `!!`, `!`, a lone `@`, …). The operator count and the place where a text stops parsing both depend on it: `a |/ b` counts no operator today. M2's plan carries the token table, taken from sqlparser's tokenizer;
- a character that starts no token is a token of its own, as today, and the parser refuses it as a syntax error; so it does not win over the stages that come before parsing;
- positions: line and column from 1, counted in characters; only `\n` starts a line.

**Keywords are not token kinds.** A word token carries its text and whether it was quoted; the parser asks `word.is("select")` (ASCII case-insensitive) where the grammar expects a keyword, instead of an enum of 800 keywords.

**The stages keep today's order**, each over the whole input (a filter first refuses an empty or blank text, and has no stage 4 or 5: `filter::Walk` refuses its placeholders):

1. byte length (`the query is longer than 65536 bytes`, no position);
2. tokenize the whole text (a tokenizer error wins over the operator count, as today);
3. count operator tokens (D95, D-A2-1): `is_operator` keeps its 45 symbols and 23 words;
4. parameters: `bind_placeholders` keeps its algorithm on our tokens. Today the five tokens of `{name:Type}` must touch because whitespace is a token; with ours, their byte ranges must touch;
5. SQL only: `|>`, then empty quoted identifiers and identifiers with a NUL byte;
6. parse; a second statement; trailing text;
7. `validate`, then the binder (SQL), or `filter::Walk`, then the binder (filter).

### D-SP-5 — The parser, precedence and names

Recursive descent for statements, queries and clauses; precedence climbing for expressions, with sqlparser's binding powers for `GenericDialect`:

| Power | Operators (tier 1) | Tier 2, refused by the binder as `unsupported binary operator` |
|---|---|---|
| 50 | `::` | `^@` |
| 41 | | `AT TIME ZONE` (its own refusal) |
| 40 | `*`, `/`, `%`, `\|\|` | `//` |
| 30 | binary `+`, `-` | |
| 24 | | `XOR` |
| 23 | | `&` |
| 22 | | `^`, `<<`, `>>` |
| 21 | `->`, `->>`, `@>`, `:` (JSON access) | `\|`, `<@`, `#>`, `#>>`, `@@`, `@?`, `#-` (`?` is a placeholder token, refused by the parameter stage) |
| 20 | `=`, `==`, `<>`, `!=`, `<`, `<=`, `>`, `>=`, `[NOT] BETWEEN`, `[NOT] IN` | `<=>`, `~`, `~*`, `!~`, `!~*`, the `~~` family |
| 19 | `[NOT] LIKE`, `[NOT] ILIKE` | |
| 17 | `IS …`, `x NOT NULL` (the same as `IS NOT NULL`) | |
| 15 | prefix `NOT` | |
| 10 | `AND` | |
| 5 | `OR` | |

All binary operators are left-associative. The rules below decide what a text means and are kept exactly:

- Unary `-` and `+` take an operand at power 40, so `-a::int` is `-(a::int)` and `-a * b` is `(-a) * b`. `NOT` takes one at 15, so `NOT a = b` negates the comparison.
- `||` binds as tightly as `*`; `->`, `->>`, `@>` and the JSON `:` bind more loosely than `+`.
- The right side of `LIKE` and `ILIKE` is parsed at 19 and that of `IS [NOT] DISTINCT FROM` at 17, so `a LIKE b = c` is `a LIKE (b = c)`.
- The low bound of `BETWEEN` may end with one comparison (`a BETWEEN b > 1 AND c`).
- `.` (a qualified name or a field) and `[…]` (a subscript) are not operators: they attach only to a primary expression (a name, a call, a parenthesised expression, a literal), so `a IS NULL[1]` is a syntax error. A subscript's index is parsed at 21, so `a[b + c]` parses and `a[b = 1]` is a syntax error.
- `:` is not an operator when a string or a number follows it.

`AT`, `COLLATE`, `RLIKE`, `REGEXP`, `SIMILAR`, `MATCH`, `MEMBER`, `OVERLAPS`, `OPERATOR`, `DIV` and `#` stay operator tokens for the count; in an expression, `AT TIME ZONE` is tier 2 and the others are tier 3 (`DIV` and `#` are not operators in `GenericDialect` today either).

**Words that end an expression are not aliases.** A word that sqlparser reads as an operator or a clause after an expression, but that is tier 3 for us (`COLLATE`, `SIMILAR`, `RLIKE`, `REGEXP`, `GLOB`, `MATCH`, `MEMBER`, `OVERLAPS`, `OPERATOR`, `DIV`, and `TOP` right after `SELECT`), is a syntax error where it stands, never a bare alias: otherwise `SELECT name DIV 2 FROM spans`, refused today, would parse as `name AS DIV`.

**Keyword forms first, then identifiers.** `NULL`, `TRUE` and `FALSE` are always literals. Where a word starts a special form (`CASE`, `CAST`, `TRY_CAST`, `SAFE_CAST`, `EXISTS`, `EXTRACT`, `SUBSTRING`, `SUBSTR`, `TRIM`, `POSITION`, `CEIL`, `FLOOR`, `INTERVAL`, `ARRAY`, `NOT`, a type name before a string), the parser tries the form; any other word, and some of these when the form does not follow, is a column or function name. So no word is reserved in an expression (`WHERE select = 1` parses today). The reserved lists only limit an alias written without `AS`, a table name, and where a select list ends. The M2 plan lists each fallback, from every place where sqlparser tries one parse and then another that the query grammar can reach (`parse_prefix`, a parenthesis in `FROM` that is a derived table or a join, typed literals, …), and its reserved lists, and the differential test (D-SP-9) covers each. A fallback that only exists because sqlparser recovers from an error of its own (§ Accidents) is not reproduced.

**`Display` reproduces today's column names.** `syntax/display.rs` prints an expression exactly as sqlparser 0.64 does for tier 1: the function name as written, keyword forms in upper case, a named window as `OVER w`, `<>` for `!=`, `=` for `==`, canonical type names, sqlparser's quote-escaping rule, the `L` suffix, no parentheses but the ones written. The AST keeps the spellings this needs and the binder ignores: `SUBSTR` or `SUBSTRING`, `FROM` or comma, `ARRAY[…]` or `[…]`, `CAST`, `TRY_CAST`, `SAFE_CAST` or `::`, `count(ALL x)`, `IS UNKNOWN`, `WITHIN GROUP (ORDER BY …)`, `FILTER (WHERE …)`, `OVER (…)`. This is the highest-risk contract of the track: the names are part of query results. Tier 2 operators and types print as today too, since their text is in the refusal message.

**Types.** A type is written in `CAST`, `TRY_CAST`, `SAFE_CAST` and `::`, and before a literal (`DATE '2026-01-01'`).

- **Tier 1 is exactly the set of type texts that `bind_sql_type` accepts today**, with sqlparser's `Display` (`FLOAT32` prints `Float32`, `INT SIGNED` prints `INT`, `MAP(…)` prints `Map(…)`). Its families: `BOOLEAN`, `BOOL`; `BIGINT`, `INT`, `INTEGER`, `SMALLINT`, `TINYINT`, `INT2`, `INT4`, `INT8`, `INT64`; `DOUBLE`, `DOUBLE PRECISION`, `FLOAT`, `FLOAT4`, `FLOAT8`, `FLOAT32`, `FLOAT64`, `REAL`; `DECIMAL`, `NUMERIC`, `DEC`, with `(p)` or `(p, s)`; `VARCHAR`, `CHAR`, `CHARACTER`, `CHARACTER VARYING`, `STRING`, `TEXT`, with a length; `BYTEA`, `BINARY`, `VARBINARY`, `BLOB`, with a length; `DATE`; `TIMESTAMP` and `TIMESTAMPTZ`, with `(9)`, and `WITH` or `WITHOUT TIME ZONE`. M1's record (`design-types`) gives the spellings that bind beyond the plain names: `VARCHAR(MAX)`, `VARCHAR(n CHARACTERS)`, `VARCHAR(n OCTETS)`, `CHAR(n)`, `CHARACTER(n)`, `CHARACTER VARYING(n)`, `STRING(n)`, `BINARY(n)`, `VARBINARY(n)`, `BLOB(n)`, `DECIMAL(p)`, `DECIMAL(p,s)` with any spacing and a negative scale, `TIMESTAMP(9)`, `TIMESTAMPTZ(9)`, `INT SIGNED`. These are refused with `unsupported type`: `INT(n)`, `BIGINT(n)`, `INT UNSIGNED`, `DOUBLE(p,s)`, `FLOAT(n)`, `TIMESTAMP(3)`, `TIME`, `JSON`, `UUID`, `DATETIME`, `INTERVAL`, `UNSIGNED`, an unknown word. `DECIMAL(40,2)` is refused by the column type check (`decimal precision out of range (1..=38)`).
- **Tier 2** (`unsupported type `X``, `casts to `X` are not allowed`): the same names with parameters the binder refuses (`INT(5)`, `TIMESTAMP(3)`), and any other type of this shape: one word, or one of the multi-word names sqlparser knows (`DOUBLE PRECISION`, `CHARACTER VARYING`, `INT UNSIGNED`, …, the M2 plan lists them), with optional `(` unsigned integers `)`. `X` is printed our way (C8): the words in ASCII upper case joined by one space, then `(a,b)` as written without spaces. Only tier 1 types print exactly as sqlparser does, because only they reach a column name.
- **Tier 3** (C6): `ARRAY<T>`, `T[]`, `STRUCT<…>`, `MAP(…)`, `ENUM(…)`, quoted or qualified type names, and free-form modifiers.
- **A typed literal** is a type name sqlparser knows, of tier 1 or 2, followed by a literal (sqlparser has special cases here, such as `XML '…'`; M1 checks each). A value that is not a string is tier 2 (`typed literal value must be a single-quoted string`, which `TIMESTAMP {since:String}` gets today). An unknown word before a string is not a typed literal: `SELECT name 'n'` is a column with an alias, as today.

### D-SP-6 — Nesting depth

Today's limit is sqlparser's recursion counter set to 50. It counts the active calls of six of its functions: statement, sub-expression, query, table factor, interval and type. Every operand also costs one more, transiently, for a type lookup sqlparser tries first, and an overflow inside `NOT`, `CASE` or `CAST` is caught and the word retried as an identifier. Measured (M1, `design-limits`): 46 nested parentheses, function calls, `CAST`s, unary minuses, `IN` lists or arrays pass and 47 fail; 47 parenthesised joins pass and 48 fail; a filter takes 49 parentheses and refuses 50; 47 nested `CASE`s hit the retry accident (`unexpected text after the expression`); 23 nested scalar subqueries pass the parser (the binder refuses them as `unsupported SQL expression`) and 24 fail; 23 nested derived tables are refused by the binder (`the query is nested too deeply`) and 24 by the parser.

**Our rule: the same six counting points, with a limit of 50 active levels, without the speculative type lookup and without the retry.** The parser has one function for each of the six, called at the same places of the grammar as sqlparser's (a parenthesised expression, an argument, an `IN` list element, a `CASE` branch, a `CAST` operand, a parenthesised join, a CTE body, an `OVER` or `FILTER` expression, … all enter "sub-expression", "query" or "table factor"), and each call counts one level. The 51st is refused with today's message (`the expression is nested too deeply`) at the token where it is refused; today's position for this error depends on how sqlparser unwinds, so it may change (C5). A parenthesised query costs a query level only, and an `INTERVAL`'s value is an operand, not a sub-expression, as in sqlparser.

- **Never stricter than today:** each of our levels is one of sqlparser's, and sqlparser adds the type lookup. The M2 plan lists the call sites of the six functions in sqlparser and in our grammar side by side; the differential test checks every nesting construct around the limit.
- **Slightly more lenient:** an operand no longer costs the extra level, so 47 nested parentheses pass instead of 46, and so on. The binder's own limits are unchanged and already stricter for queries (it refuses more than about 20 nested derived tables as `the query is nested too deeply`). These newly accepted texts, and the texts that only parse today through the retry (§ Accidents), are the listed exceptions to A1.
- **Bounded stack:** the parser recurses only through the six functions, so its depth is at most 50 levels of a fixed chain of calls. No `stacker` (sqlparser grows its stack on demand today; ours does not need to): M2 measures the parser's stack use per level in a debug build and tests the deepest accepted inputs on a 2 MiB thread. If 50 levels do not fit with a margin of two, the work stops and the user decides, since A7 fixes the limit.

### D-SP-7 — Errors

`syntax` returns `SyntaxError { kind: SyntaxErrorKind, pos: Option<Pos> }`; `SyntaxErrorKind` is a `thiserror` enum. It is converted to today's `InvalidQuery { message, position }` at the module boundary.

- **Tier 1 and tier 2 errors do not change**: same message, same position, same winner, because the same code raises them in the same order (D-SP-2, D-SP-3, D-SP-4). The exceptions are the listed categories C4, C5 and C7.
- **Syntax errors get one shape:** `expected <what>, found <token>` at the found token, or `expected <what>, found the end of the query` (or `of the filter`) at the end of the text. `<what>` is a short fixed phrase per grammar point (`an expression`, `a table name`, `)`), written by us. Where sqlparser stops after a complete statement and today's error is `unexpected text after the expression`, ours may be an `expected …` message at the same token (C1): `SELECT a b c FROM t` stops at `c` either way. `<token>` is the word or symbol as written, cut to 64 characters; for a literal it is its kind only (`a string`, `a number`), so no payload enters a message (sqlparser's messages quote literals today).
- **Tokenizer errors:** `unterminated string`, `unterminated quoted identifier`, `unterminated comment`, at today's position; the wording is ours (C1).
- Unchanged messages that the stages own: the two limits, the parameter errors, `pipe syntax`, the identifier checks, `only one statement is allowed`, `unexpected text after the expression`, `the expression is nested too deeply`.
- sqlparser's wording differs (`Expected: an expression, found: FROM`), so **every syntax error message changes**, and its position may. Nothing in the web UI, the docs or the SDKs matches on that text; one unit test in `text.rs` does. `split_appended_location` and `parse_failure` go away.

**Every change is listed.** The golden record (D-SP-9) holds today's message and position for every text of the corpus. M3 commits the differences as `docs/plans/sp-sql-parser/error-changes.md`, each under one of these allowed categories:

| Category | What changes |
|---|---|
| C1 | a syntax error's wording or position (sqlparser rejected the text too) |
| C2 | a tier 3 construct: a dedicated refusal becomes a syntax error |
| C3 | precedence: a text with a tier 3 construct and another fault now reports the syntax error |
| C4 | an accident dropped (A6): accepted or misread today; now a syntax error, or accepted with another meaning; `/*! … */` is a comment, so a column name can change, and a text refused today for what the hint holds (a syntax error, or operators past the limit) is accepted |
| C5 | nesting: accepted now, refused by the parser's count today (A7); the reverse through the retry accident; the position of the depth error; a text one level past today's limit that now reports a later error |
| C6 | an exotic type syntax (tier 3): `unsupported type` becomes a syntax error |
| C8 | a type outside tier 1 that the new grammar parses (D-SP-5's tier 2 types): `unsupported type `X`` and the other type messages spell `X` our way (the words in upper case, single spaces, parameters as `(a,b)`), not sqlparser's |
| C7 | a non-query statement or CTE body is recognised by its first word and not parsed: a malformed one, or one followed by another fault, now reports `only SELECT queries are allowed` (or, under `EXPLAIN`, `only plain EXPLAIN of a query is allowed`) |

A difference that fits no category is a bug. The cold review of M3 reads the file.

### D-SP-8 — How the binder, the validator and the filter move

- **`bind.rs`, `binder.rs`, `filter.rs`, `validate.rs`, `params.rs`, `text.rs`** change the types they import and lose the arms for tier 3. Their logic, their order, their messages and their tests stay. `at(node)` becomes `node.pos()`.
- **`validate.rs` loses its tier 3 arms** (the exotic table factors, hints, `SELECT`-clause walkers for clauses no longer parsed) and keeps the rest of its walk: the table count, unknown tables, the CTE scope, identifier checks on aliases, denied and score functions, and the tier 2 refusals it owns. It shrinks by roughly half; the exact figure is not a target.
- **`filter::Walk`** keeps its allow-lists and rewrites, on our types: score calls become `Expr::Internal(Score { .. })`, casts become `TRY_CAST`.
- **The move goes through a bridge, inside the PR.** `lower` converts a sqlparser tree into ours. There is one copy: M2 adds it to `cetra-query` as a public module (the crate still depends on sqlparser then), where the oracle's differential test uses it; M3's last phase moves it to `tools/sql-oracle` when `cetra-query` drops sqlparser. AGENTS.md's rule against two paths applies to the change that reaches `main`, which is the PR; the bridge never reaches `main`. M3 has three steps, each green:
  1. *Scalar:* `bind.rs` and `filter.rs` take our `Expr`, and the filter pipeline parses with our parser. `binder.rs` still holds sqlparser trees and calls `bind.rs` through `lower` at its two call sites; its `ExprResolver` implementation and its call to `bind_sql_type` change to our `Ident` and type.
  2. *Validate:* `validate.rs` takes our `Statement`. The SQL pipeline still parses with sqlparser, lowers the statement for `validate`, and hands the sqlparser tree to the binder.
  3. *Statement:* `binder.rs` and `params.rs` take our types, the SQL pipeline tokenizes and parses with ours, and nothing in `cetra-query` calls `lower`. **This step is one phase that compiles only at its end**: the binder's functions for queries, selects, `FROM` items and subqueries call each other, so their types cannot change one at a time, and converting our tree back to sqlparser's to cut it was rejected (D-SP-9). What makes it a job for one agent is that it is mechanical: the AST has sqlparser's names (D-SP-3), and the M3 plan lists every pattern that differs with its exact replacement, found by compiling the binder against the new types before the plan is written. The arms for variants our AST lacks and the 750 lines of `clone_*` are deleted in this step too (they would not compile), replaced by the derived `Clone`.
- **What `lower` must do**, as a contract for both uses:
  - a quoted identifier that starts with a NUL byte and names an internal reference becomes `Expr::Internal`; a placeholder keeps its string, `$pN` included;
  - positions: leaves and markers get sqlparser's positions, so `pos()` gives sqlparser's span start;
  - a tier 3 construct returns `Err(Unrepresentable { .. })`. In the differential test that means "ours must refuse this text". In steps 1 and 2 it is raised as the old refusal, with today's message and position (`unsupported SQL expression`, `IN UNNEST is not supported`, …); the arms move from `bind.rs` and `validate.rs` into `lower` for that. Since `lower` converts a whole expression or statement before the binder walks it, a text with a tier 3 construct and an earlier fault may already report the tier 3 refusal during M3. That is category C3 arriving early: the golden replay's list of expected changes is updated in each step, and at the end of M3 every such text reports the syntax error.
- **Public API.** `compile_filter`, `prepare_sql_plan`, `sql_check`, `sql_json` and the export functions keep their signatures. `bind_expr`, `parse_filter_ast`, `parse_and_validate_sql` and `bind_statement` take or return our types; nothing outside the crate calls them except `cetra-query`'s fuzz entry points (`fuzz_sql`, `fuzz_query_expr`), which move with them. Storage's `filter_dsl` entry calls `compile_filter` and does not change.
- **Tests that build sqlparser trees by hand** (about ten, for deep chains) build ours. A test of a construct the parser can no longer produce (`ORDER BY … USING`, built by hand in `validate.rs`) is deleted.

### D-SP-9 — Proof of equivalence

Three layers. The first two use sqlparser while it is still in the workspace.

**1. A golden record of today's whole pipeline.** Before anything changes, M1 records what today's code answers for every text of a corpus, and commits it. From then on the same test replays the corpus against the current code and compares. After M3 it is the proof that the pipelines' move changed nothing but the listed errors.

- *What is recorded,* through two functions of `cetra-query` whose signatures do not change: for SQL, `prepare_sql_plan` with the entry's parameter values (the optimised plan and its output column names and types); for a filter, `compile_filter` on each of the four views. An outcome is either that plan or expression, or the error's message and position.
- *The catalog and schemas* are `cetra-query`'s own public ones: `SqlCatalog::new` with the `spans`, `traces`, `scores` and `sessions` views, the four `*_view_schema()` functions for filters, and two batch tables named `experiment_items` and `dataset_items` whose schemas the oracle defines (copied once from `cetra-server`). The record tests `cetra-query`, the only crate that changes; the production schemas of `cetra-storage` and `cetra-server` stay covered by those crates' own tests, which call the same unchanged functions.
- *The dump* is written by the oracle from the public plan and expression types, field by field, literals included (their `Debug` hides literals). 
- *Format:* for the curated corpus, the full outcome as text, one file per corpus file, so a difference is readable. For the generated set, one 64-bit FNV-1a hash of the outcome per text, written in the oracle (no new dependency, and stable across Rust versions, unlike `std`'s hasher); a mismatch is investigated by regenerating that text.
- *Parameters:* every corpus entry carries its parameter values. For harvested and generated texts M1 writes a default value per declared type (as `fuzz_sql` does) into the corpus, using today's `bind_placeholders`.
- *Cost:* the replay runs in `just test` in a debug build. M1 measures it; the curated corpus always runs, and the generated set is sized so that the oracle's tests take at most 30 s there (the full 20,000 run in release by a `just` recipe, part of the heavy checks).
- *After M4* the plan dumps and the hashes of the generated set are deleted: they prove the move, and keeping them would make every later change to the optimiser, the IR or a view schema re-record them. What stays is what the parser owes its callers: for the curated corpus, accepted or refused, the error message and position, and the output column names. From then on only this record and the unit tests pin positions.
- *Rebases:* the record belongs to a base commit. Until M3 starts, a rebase onto `main` re-records it with one command (`just sql-oracle-bless`, which sets `CETRA_SQL_ORACLE_BLESS=1`) and the difference is reviewed (it must come from `main`'s changes). From M3's start to the merge, the branch rebases only if it must; then each changed outcome is checked by hand against the `main` change that caused it.

The corpus, committed as text files:
- the five UI examples, the docs' SQL blocks and filter examples, `skills/cetra/`, `fixtures/api/`, the CLI's default query;
- every text that reaches `tokenize` during `just test` and `just e2e`, harvested once by a recorder that is not committed (about 1,000 distinct texts: test literals are built by helpers and `format!`, so reading the sources would miss them);
- the texts built in code: `eval/stats.rs` and `issues/worker.rs` in the server, and the web's chip, facet and dashboard serializers, produced once by a throwaway script over a matrix of hostile values and committed as text;
- the fuzz corpora and regressions of `sql`, `filter_dsl` and `query_expr`;
- hand-written cases for every tier 1 production (named windows, `MINUS`, `UNION DISTINCT`, `WITHIN GROUP` and the like included), every row of Appendix A, every `GenericDialect` option that is switched on (`/*+ … */` hints, `FROM VALUES`, `FROM a, b ON …`, …), the syntax accepted with no effect, the accidents, the keyword fallbacks, the precedence rules of D-SP-5, and each limit at its boundary (bytes, operators, depth, tables);
- generated statements and filters: a generator in the oracle with its own small seeded random number generator (a library's stream may change between versions, and the record stores hashes), 20,000 texts, written in M1 from spec 05 and the inventory of what binds, over the real view schemas so that most of them bind. One text in ten gets one or two faults injected (a denied function, an unknown column, a tier 2 construct, inside and outside tier 2 clauses), so that which error wins is recorded too. It is the oracle's own statement of tier 1, independent of the parser.

**2. A live differential test of the parser** (M2 onwards). For any text, run sqlparser and `lower`, and run ours; then:
- `lower` succeeds ⇔ ours parses, where "parses" means the whole text on both sides (the statement or expression, an optional `;`, and nothing after), and then the two trees are equal and `Display` of every expression whose subtree is all tier 1 is equal to sqlparser's (a tier 2 node never reaches a column name, and prints only approximately);
- for every pair of corresponding nodes, our `pos()` equals the start of sqlparser's own `span()` of its node (`lower` hands the test that start beside each node it builds). This checks our per-node lists of parts against sqlparser, not against themselves;
- the operator count and the parameter list are equal;
- while today's pipeline exists (M2): if it accepts the text, ours parses it; if `lower` refuses a text, today's pipeline refuses it. This checks `lower`'s idea of tier 3 against the real `validate` and binder;
- the agreed exceptions (categories C4, C5 and C7, and `/*! … */`, whose content is counted and parsed today) are recognised by the test and counted, not skipped silently.

It runs over the corpus in `just test` and as a fuzz target, `sql_differential`, with a dictionary of SQL words (the `just fuzz` recipe gains an optional dictionary). Its corpus and regressions follow AGENTS.md's fuzz rules while it exists; M4 moves its findings into the oracle's corpus and deletes the target. `lower` is written as exhaustive matches over sqlparser's enums, so a construct nobody listed is a compile-time question, not a silent default. It walks operator chains without recursion and refuses `&&` and `:=` at the first one, since sqlparser's tree for them can be thousands of nodes high; it is part of the 2 MiB stack tests. If M1 finds that sqlparser's own tree overflows the stack on such a chain, the fuzz target does not hand sqlparser a text that holds one of the two tokens (ours must refuse it anyway), so the exit gate can be met. The fuzz target is where texts nobody thought of come from, including texts sqlparser rejects only by accident of its error caching; each finding becomes a corpus case, and one that needs a new exception goes to the user.

**3. Properties of the new parser alone**, kept after sqlparser is gone:
- `parse(display(tree))` equals `tree` without positions, for generated trees (proptest; the generator writes `Nested` where precedence needs it and avoids the spellings `Display` normalises);
- the tokenizer and parser never panic and end on any bytes (the fuzz targets `sql`, `filter_dsl` and `query_expr`, now over our parser);
- token positions increase and lie inside the text; a text over a limit is refused before parsing;
- the loop-token invariant of D-SP-3; the deepest and longest accepted inputs parse, clone, print and drop on a 2 MiB stack.

**Where the test code lives.** A crate `tools/sql-oracle`, a workspace member that no shipped crate depends on: the corpus, the golden record, the dump, the generator, the differential test and, from the end of M3, `lower`. It depends on `cetra-query`, `cetra-column` and, until M4, sqlparser. The fuzz crate depends on it by path for `sql_differential`. M4 deletes `lower`, the differential test and fuzz target and the sqlparser dependency; the corpus, the golden record, the generator and the properties stay as a regression suite.

**Fuzz runs.** The track is one PR, so the nightly workflow never sees `sql_differential`. It runs by hand on `macbook-m4-vm`: 8 CPU-hours at the end of M2, 8 at the end of M3, and the exit gate of 24 CPU-hours with no finding before M4 removes sqlparser (A9).

Rejected: keeping a frozen copy of today's binder as the oracle through the binder's move (20,000 lines of duplicate code, or a git dependency of the repository on itself). Rejected: converting our tree to sqlparser's to reuse the old binder as oracle (building sqlparser trees with spans by hand is larger and more fragile than `lower`). Rejected: full plan dumps for the generated set (tens of megabytes in the repository).

### D-SP-10 — Targets, and how they are measured

**Compile time.** The user dropped the compile-time measurement on 2026-11-30 (A12): the track does not measure cold builds before and after. The one compile-time target is structural and checked by command: `sqlparser`, `sqlparser_derive`, `recursive`, `stacker` and `psm` are absent from `cargo tree --workspace` at the end of M4.

**Parse speed.** A bench in `tools/sql-oracle` (release, the corpus plus the worst cases of 64 KiB and 512 operators), both parsers, reported in M2.

| Measure | Target |
|---|---|
| Tokenize and parse, corpus median and worst case | not slower than sqlparser |
| Worst accepted 64 KiB statement | reported |

Parsing is microseconds beside planning and execution; the target is "no regression", not a number to chase.

### D-SP-11 — Documents

- Spec 05 § Grammar and § Sandbox: "parsed with `sqlparser`" becomes the grammar in EBNF, with the precedence table, the lexical rules and the nesting rule. `mvp-decisions.md`: § Track SP, and notes on D95, D99, D-A2-1 and D-QE-1 that the parser is ours.
- `AGENTS.md`: the `sqlparser` pin leaves § Dependencies; `tools/sql-oracle` joins § Layout and § Tests.
- `docs/roadmap.md`: a row for track SP.
- `CHANGELOG.md`: one `Changed` line, for the syntax error wording and the nesting rule.
- No page of the docs site changes.

### D-SP-12 — Who does what

This session coordinates. It writes the plans. A Haiku agent implements each phase, in the worktree, and **never guesses**: when a step is unclear, contradicts the code or cannot be done as written, it stops and reports the question; the coordinator answers from this document, the plan, the spec or the code, updates the plan when the answer changes it, and takes product questions to the user. Cold reviews of this document and of each plan run on Opus and repeat until a round finds no blocker or major (A11). Heavy checks run once per finished plan on `macbook-m4-vm`, in a checkout of this track's own (`~/cetra-own-sql-parser`).

## Accepted with no effect (A5: kept)

These forms are accepted today because sqlparser parses them and nothing reads the field, or because `GenericDialect` enables a variant. Each one that binds stays in tier 1. M1's record settled the rows that were to be checked: `count(*) FILTER (x > 1)` without `WHERE` is refused today (`unexpected text after the expression`), so it is not in the grammar.

| Form | Effect today |
|---|---|
| `VALUES ROW(1, 2)` | same as `VALUES (1, 2)` |
| `OFFSET 5 ROW` / `ROWS`, `OFFSET` before `LIMIT`, `LIMIT ALL` | bound |
| `LIMIT 5, 10` (MySQL: offset, limit) | bound |
| `GLOBAL JOIN` | same as `JOIN` |
| `INTERVAL '1' SECOND(3)`, `INTERVAL 5 DAY` with a number | precision ignored; bound |
| `FROM t AS a (x INT, y TEXT)` (types on alias columns) | types ignored |
| `x IS [NOT] UNKNOWN` | bound as `IS [NOT] NULL` (pinned by a test) |
| `x NOT NULL` | bound as `IS NOT NULL` |
| `SELECT a, b, FROM t` (a trailing comma) | bound |
| `EXTRACT('year' FROM x)`, `EXTRACT(year, x)` | bound |
| `SUBSTR(x FROM 1 FOR 2)`, `TRIM(x, 'a')` | bound |
| `1L` (a number with an `L` suffix), `0xFF` (hex bytes) | bound |
| `SAFE_CAST(x AS t)` | bound as `TRY_CAST` |
| `count(ALL x)` | bound as `count(x)` |
| `WITH x (SELECT 1) …` (a CTE without `AS`) | bound |
| `WITH x (SELECT 1) FROM y …` (a `FROM name` right after a CTE written without `AS`: sqlparser reads it into `Cte.from`, which nothing reads; after `AS (…)` a `FROM` starts a from-first body) | bound, the `FROM name` ignored |
| A type after a column of a table alias (`AS t (x INT[])`), any type | ignored |
| `FROM t SELECT a` (from-first) | bound |
| `FROM t` alone, `SELECT FROM t` (an empty select list) | bound, with no output column |
| `INTERVAL '1' SECOND(3)` | bound; its column name is `… SECOND (3)`, with a space |
| `SELECT 1, values` and the other select-list terminators | see the keyword record |

## Accidents (A6: dropped)

Accepted or misread today through behaviour that looks like a bug in sqlparser. M1 checks which ones reach a plan; `error-changes.md` records each under C4 or C5 with today's outcome, the plan's column names included where there was a plan.

| Accident | Today | New |
|---|---|---|
| A nesting overflow inside `NOT`, `CASE`, `CAST`, `EXTRACT` is retried as an identifier (`NOT` × 47 then `a` parses as a column `NOT` aliased `a`) | parses; binds only if a column of that name exists | refused as too deeply nested |
| `/*! text */` is spliced in as code (`SELECT 1 /*! hint */` gets the alias `hint`; the filter `name = 'a' /*! OR 1 = 1 */` matches every row) | bound | a comment |
| `1abc`, `1_000`, `0b101`, `1e` read as a number and a bare alias | bound, with a surprising column name | syntax error |
| `END` after a complete statement stops the parser | refused already by the trailing-text check | syntax error (C1) |
| `INTERVAL DAY '1'` drops the `DAY` | bound as one second, column `now() - INTERVAL '1'` | syntax error |
| `SELECT interval FROM t` reads `FROM` as the interval's value | `interval values must be string literals` | syntax error |
| `1 && 1`, `a := 1` build an operator chain that the operator limit does not count | `unsupported binary operator `&&``; `a := 1` reaches the binder (`unknown column `a``) | syntax error at the first one |
| `EXPLAIN` with a syntax error in its query: sqlparser discards the error, reads the first word as a table name, and the rest becomes trailing text | `unexpected text after the expression` at the second token, or `only SELECT queries are allowed` when nothing follows the first word | the query's own syntax error (see § `EXPLAIN` below) |
| A text sqlparser refuses only because it caches a failed attempt at a token | refused | found by the differential fuzz target, if any exist; each goes to the user |

### `EXPLAIN`, `DESCRIBE` and `DESC`

sqlparser parses `EXPLAIN [options] <statement>`, and when the statement fails to parse it starts again and reads a table name instead. The new grammar keeps the outcomes and drops the retry:

1. The leading word is `EXPLAIN`, `DESCRIBE` or `DESC`.
2. Options: right after `EXPLAIN` only, a `(` opens an option list, never a query (`EXPLAIN (SELECT 1)` is a syntax error today and stays one); after `DESCRIBE`, `DESC` or a keyword option, a `(` starts a parenthesised query. The keyword options are the ones sqlparser reads for this dialect (`ANALYZE`, `VERBOSE`, `QUERY PLAN`, `ESTIMATE`, `FORMAT …`). `EXTENDED` and `FORMATTED` are read only right before a table name, after any of the three words.
3. Then, by the next word:
   - a word that starts a query (`SELECT`, `WITH`, `VALUES`, `(` where step 2 allows it, and `FROM` if M1 finds that from-first queries bind): a query, parsed as anywhere else, so its syntax errors are its own. Accepted when the leading word is `EXPLAIN` and there is no option; otherwise `only plain EXPLAIN of a query is allowed`.
   - `EXPLAIN`, `DESCRIBE` or `DESC` again: a syntax error. (Today: `Explain must be root of the plan`, at the end of the text, when the inner statement parses; `EXPLAIN EXPLAIN` alone reads the second word as a table name. C1 and C4.)
   - a word that starts another statement: `only plain EXPLAIN of a query is allowed`, and the rest is not parsed (C7).
   - anything else is a table name, with or without options: `only SELECT queries are allowed`. The checks for a second statement and for trailing text still run after the name, so `EXPLAIN spans x` keeps today's message.

M1's record (`design-explain`) confirms this list: options followed by a query give `only plain EXPLAIN of a query is allowed` at 1:1; a table name gives `only SELECT queries are allowed` at 1:1; `EXTENDED` or `FORMATTED` before a query make sqlparser read the query's first word as a table name, so today the query part is trailing text. M1 records the whole cross product (each leading word, each option form, each kind of body, complete and broken), and the list is corrected there like the other tables.

## Milestones

In order. Each depends on the one before, and a milestone's plan is written when the previous plan is reviewed and accepted (A11).

### M1 — Oracle

**Delivers:** `tools/sql-oracle` with the corpus, the dump, the generator, and the golden record of today's pipeline, replayed in `just test`. The answers to every "to be checked" row above.
**Leaves out:** any parser code. `cetra-query` is not touched.
**Done when:** the replay passes on the base commit, and a deliberate change to the binder makes it fail.

### M2 — Tokenizer, AST, parser, `Display`

**Delivers:** `cetra_query::syntax`, complete for tiers 1 and 2, not yet called by the pipelines. `lower` and the live differential test over the corpus; the `sql_differential` fuzz target and its first 8 CPU-hours; the property tests; the parse-speed report.
**Depends on:** M1 (the corpus, and which doubtful forms bind).
**Leaves out:** any change to `bind.rs`, `binder.rs`, `filter.rs`, `validate.rs`. Production still parses with sqlparser.
**Done when:** the differential test passes on the whole corpus and the fuzz run is clean.

### M3 — The pipelines move

**Delivers:** the filter DSL, then the SQL console, parse with `syntax`; `bind.rs`, `filter.rs`, `validate.rs`, `binder.rs`, `params.rs`, `text.rs` and the fuzz entry points use our types; `cetra-query` no longer depends on sqlparser, and `lower` lives in the oracle. `error-changes.md`. Spec 05, the decisions and `CHANGELOG.md` updated. A second fuzz run of 8 CPU-hours.
**Depends on:** M2.
**Leaves out:** removing sqlparser from the workspace: the oracle still uses it.
**Done when:** the golden replay passes with only the listed changes, `just check` passes, and `cargo tree -p cetra-cli` shows no sqlparser.

### M4 — sqlparser leaves

**Delivers:** the exit gate run; `lower`, the differential test and fuzz target deleted; sqlparser out of the root `Cargo.toml`, `Cargo.lock` and `AGENTS.md`; the golden record, corpus, generator and property tests kept; the roadmap row.
**Depends on:** M3.
**Done when:** `cargo tree --workspace` shows none of the five crates, and `just check` passes.

## Risks

| Risk | Answer |
|---|---|
| A text accepted today that the new grammar misses (sqlparser accepts much that nobody listed) | The differential test against the real pipeline in M2, its fuzz target, the generator, the exit gate. A finding adds a corpus case. |
| A column name that differs by a character | `Display` compared with sqlparser's on every expression of the corpus and of the fuzz inputs; the golden record holds every output column name. |
| The pipelines' move changes a plan | The golden record over the corpus and 20,000 generated texts; the existing tests of `cetra-query` and `cetra-storage`, unchanged. |
| A position differs after the binder rewrote the tree | `pos()` is computed like sqlparser's span; the golden record holds the position of every error. |
| A keyword fallback behaves differently (`date`, `left`, `position` as names) | Listed case by case in the M2 plan from sqlparser's source; each has corpus cases. |
| M3's statement step is one large change of `binder.rs` that compiles only at its end | The AST has sqlparser's names, so it is imports and a list of exact rewrite rules that the M3 plan carries; `validate.rs` and the deletions are separate phases. If the agent stops on a case the rules do not cover, the coordinator extends the plan. |
| `lower` shares our misunderstanding of sqlparser | In M2 its verdicts are checked against the real `validate` and binder; the golden record was written by the real pipeline. |
| Today's code overflows the stack on a long `&&` chain | M1 (K7) tests it. If it does, it is reported to the user at once as a bug on `main`; the new tokenizer removes it. |
| Today's binder and optimiser overflow a 2 MiB stack in a debug build on 24 chained `INTERSECT` or `EXCEPT` terms (found by M1; a release build passes at 32, the table cap) | Outside this track: the oracle replays on a 64 MiB stack, and the bug is reported to the user as a follow-up on `main`. |

## Open questions

None. A1–A11 settle the questions this design raised. These decisions were taken while folding the reviews and are worth a look, since they are choices and not facts:
- tier 2 stays in the tree and is refused by today's code in today's order (D-SP-2), instead of being refused by the parser;
- the tier of each refused construct (Appendix A), which puts some ClickHouse, DuckDB and PostgreSQL forms in tier 3 (`PREWHERE`, `LIMIT … BY`, `ASOF JOIN`, `COLLATE`, `SIMILAR TO`, `PIVOT`, …);
- a non-query statement is recognised by its first word and not parsed (C7);
- M3's statement step is one phase that compiles only at its end (D-SP-8);
- an unknown type name in an error message prints as written, and exotic type syntax is a syntax error (D-SP-5).

## Appendix A — Refused constructs and their tier

Semantic refusals (unknown column, type errors, arity) are not listed: they do not depend on the parser. "T" marks a test that pins the message today and changes with tier 3.

Rows that M1 found to be syntax errors today were deleted (they stay syntax errors): `ORDER BY … USING`, `TABLE t` as a query, `SELECT AS VALUE`, time travel (`FOR SYSTEM_TIME AS OF`), index hints (`USE INDEX`), `(expr).*`, `ASOF JOIN` (it needs `MATCH_CONDITION`), `CROSS JOIN … ON` (trailing text), `GLOBAL IN`, `count(SELECT 1)`, `name(+)`, prefix `!!`, `|/`, `||/`, postfix `!`, `DIV` and `#`. Three were not what they seemed: `PRIOR name` and `@x` are identifiers, and `x -> x + 1` is the JSON arrow, not a lambda; they are tier 1 syntax.

**Statements and queries**

| Construct | Today's message | Tier |
|---|---|---|
| A statement that starts with a word on which sqlparser starts a statement other than a query or an `EXPLAIN` (`INSERT`, `UPDATE`, `DELETE`, `CREATE`, `SET`, `SHOW`, …; the M2 plan carries the list) | `only SELECT queries are allowed` | 2, as `Statement::NotAQuery` at its first word. The rest of the text is not parsed (C7) |
| The same wherever sqlparser parses a query: a CTE body, a derived table, a parenthesised query, the main body after `WITH`, `x IN (…)`, `EXISTS (…)` (not as a set operand, and not after `= ANY (`, where sqlparser only looks for `SELECT` or `WITH`) (`WITH x AS (DELETE …)`, `SELECT 1 WHERE 1 IN (DELETE FROM spans)`; T: `validate.rs`) | `only SELECT queries are allowed` | 2, as `SetExpr::NotAQuery`; the parser skips to the matching `)`, or to the end of the text for the main body (C7). Only for `INSERT`, `UPDATE`, `DELETE` and `MERGE`, the four words sqlparser's query parser reads there, and inside parentheses only when the next token can continue that statement (the M2 plan gives the rule), since `x IN (update)` is a list with the column `update` today |
| `EXPLAIN` with options, of a non-query statement, or spelled `DESCRIBE` or `DESC`; a table name after any of them | see § `EXPLAIN` | 2 |
| A second statement; `\|>` | their own | 2 (stages) |
| `WITH RECURSIVE` | `recursive queries are not allowed` | 2 |
| `FETCH FIRST …`, `FOR UPDATE` / `FOR SHARE` | `unsupported query clause` | 2 |
| `SETTINGS`, `FORMAT`, `FOR XML` / `JSON`, `LIMIT … BY` | `unsupported query clause`, `LIMIT ... BY is not supported` | 3 |
| `ORDER BY … WITH FILL`, `INTERPOLATE` | their own | 3 |
| `INTERSECT ALL`, `EXCEPT ALL` | `INTERSECT ALL and EXCEPT ALL are not supported` | 2 |
| `UNION BY NAME` | its own | 3 |
| `SELECT … INTO` | `SELECT INTO is not allowed` | 2 |
| `SELECT DISTINCT ON (…)` | `SELECT DISTINCT ON is not supported` | 2 |
| `QUALIFY` | `unsupported SELECT clause` | 2 |
| `TOP n`, `LATERAL VIEW`, `PREWHERE`, `CONNECT BY`, `CLUSTER BY`, `DISTRIBUTE BY`, `SORT BY` | `unsupported SELECT clause` | 3 |
| `GROUP BY ALL` | `GROUP BY ALL is not supported` | 2 |
| `ROLLUP(…)`, `CUBE(…)`, `GROUPING SETS(…)`, `WITH ROLLUP` / `CUBE` / `TOTALS` | `ROLLUP, CUBE, and GROUPING SETS are not supported` | 2 |
| `* EXCLUDE` / `EXCEPT` / `REPLACE` / `RENAME` / `ILIKE` | `wildcard modifiers (…) are not supported` | 2 |
| `a.b.*` | `qualified wildcard must be `alias.*`` | 2 |
| `expr AS (a, b)` | `multi-alias SELECT items are not supported` | 3 |

**`FROM` and joins**

| Construct | Today's message | Tier |
|---|---|---|
| `schema.table` | `use the view name alone, without catalog or schema` | 2 |
| `f(x)` in `FROM` | `table functions are not allowed` | 2 |
| `LATERAL (…)` | `LATERAL subqueries are not supported` | 2 |
| `TABLESAMPLE`, `SAMPLE` | `TABLESAMPLE is not supported` | 3 (moved from tier 2 when M2's plan was written: its grammar is large and nothing names it) |
| `WITH ORDINALITY`; `UNNEST … WITH OFFSET` | their own | 2 |
| Table hints (`WITH (NOLOCK)`), `PARTITION (…)`, `ONLY t` (T: `validate.rs` "table inheritance") | their own | 3 |
| `TABLE(…)`, `JSON_TABLE`, `OPENJSON`, `XMLTABLE`, `PIVOT`, `UNPIVOT`, `MATCH_RECOGNIZE`, `SEMANTIC_VIEW` (T: `validate.rs`) | `` `X` is not allowed in FROM `` | 3 |
| `NATURAL JOIN` | `NATURAL JOIN is not supported; use ON or USING` | 2 |
| `[LEFT\|RIGHT] SEMI JOIN`, `ANTI JOIN` | `unsupported JOIN type` | 2 |
| `CROSS APPLY`, `OUTER APPLY`, `STRAIGHT_JOIN` | `unsupported JOIN type` | 3 |
| `a ARRAY JOIN b` | parsed as a join; `unknown table` | 3 |
| A join without `ON` or `USING` | `JOIN requires an ON or USING clause` | 2 |
| `JOIN … USING (…) AS a` | its own | 3 |

**Expressions**

| Construct | Today's message | Tier |
|---|---|---|
| A subquery in an expression, `EXISTS`, `IN (SELECT …)` outside the allowed places | their own | 2 |
| `(a, b)` (a tuple), `x AT TIME ZONE z`, `x = ANY (…)` / `ALL (…)` | `unsupported SQL expression` | 2 |
| `COLLATE`, `SIMILAR TO`, `RLIKE` / `REGEXP`, `OVERLAY`, `CONVERT`, `MATCH … AGAINST`, `IS JSON` (T: `validate.rs`, with a denied function), `IS NORMALIZED`, `MEMBER OF`, struct, map and dictionary literals (a filter's `{p:String}` is one: `this expression is not allowed in a filter`, no position) | `unsupported SQL expression` | 3 |
| The counted binary operators that do not bind (the table of D-SP-5) | `unsupported binary operator `X`` | 2 |
| `&&`, `:=`, `OVERLAPS`, `OPERATOR(…)`; prefix `~` | `unsupported binary` / `unary operator`; `a := 1` reaches the binder as a column | 3 |
| `LIKE ANY (…)`, `ILIKE ANY (…)` | their own | 2 |
| `x IN UNNEST(…)`, `x IN t` | their own | 3 |
| `a[1:2]` (a slice), `a[i].f` | `only single-index subscript access is supported` | 2 |
| `a.b.c` (three or more parts) | `qualified column names with more than two parts are not supported` | 2 |
| `CAST(x AS t FORMAT f)`; `CEIL(x TO DAY)`, `FLOOR(x, 2)` | their own | 3 |
| `INTERVAL '1-2' YEAR TO MONTH` | `compound interval qualifiers (TO ...) are not supported` | 2 |
| `E'…'`, `N'…'`, `B'…'`, `R'…'`, `U&'…'`, `Q'…'`; `$$…$$` | `unsupported literal`; `dollar-quoted strings are not allowed` | 2 |
| `$1`, `$name`, `$`, `?` (also between two operands: `'a' ? 'b'`); `:name` | `write parameters as {name:Type}`; `invalid placeholder `:name`` | 2 |
| A type outside tier 1, of the simple shape (D-SP-5); a typed literal whose value is not a string | `unsupported type `X``, `unsupported typed literal `X``, `casts to `X` are not allowed`, `typed literal value must be a single-quoted string` | 2 |
| Exotic type syntax (D-SP-5) | the same | 3 (C6) |

**Function calls**

| Construct | Today's message | Tier |
|---|---|---|
| `ns.f(x)` | `qualified function names are not supported` | 2 |
| `f(x => 1)` (a named argument) | `named arguments are not supported` | 2 |
| `f(x := 1)` | the same | 3 |
| `f(x ORDER BY y)`, `f(x LIMIT n)` (a clause inside the arguments) | `function modifiers and clauses are not supported`, `clauses inside aggregate arguments are not supported` | 2 |
| `f(x) IGNORE NULLS` / `RESPECT NULLS` | their own | 2 |
| `current_date`, `current_timestamp`, `current_time`, `localtime`, `localtimestamp`, `user`, `current_user`, `session_user`, `current_catalog` without parentheses | `function calls require parentheses` | 2 |
| `f(t.*)` | `wildcard arguments are not supported` | 2 |
| `f(a)(b)` (parameters), `{fn f()}` (ODBC, `only plain scalar function calls are supported`), `count(x WHERE y)` (T: `validate.rs`, with a denied function), other clauses inside arguments (`HAVING`, `SEPARATOR`, `ON OVERFLOW`) | their own | 3 |
| `GROUPS` frames; `RANGE` frames with an offset | their own | 2 |
| Denied, unknown and score functions; `FILTER` or `DISTINCT` where not allowed | their own | not syntax: unchanged |
