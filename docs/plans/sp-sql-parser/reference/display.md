# sqlparser 0.64.0 `GenericDialect`: how each node prints (Display)

> Reference for track SP (docs/plans/sp-sql-parser). Facts about sqlparser 0.64.0 with `GenericDialect`, read from its source (Apache-2.0; described, not copied) and checked against the real crate with small probes on 2026-11-29/30. Citations are `file:line` inside the sqlparser 0.64.0 crate. Precedence of sources when they disagree: the golden record (`tools/sql-oracle/golden/`, which today's pipeline wrote) wins over this file; the design (`00-design.md`, tiers, accidents, Appendix A) decides what our parser accepts. This file says what sqlparser does; it does not say what we keep.


Source: `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/sqlparser-0.64.0/src/`. Paths below are relative to `src/` (`ast/mod.rs` = `ast/mod.rs`).
Cargo features in this repo: `visitor`, `recursive-protection` only. No `bigdecimal`, so `Value::Number` holds the source text as a `String`.
Examples marked `=>` were run against a scratch build of sqlparser 0.64.0 with `GenericDialect` (`Parser::parse_expr`), so they are real output, not predictions.

General: everything is plain `write!`; no extra spaces anywhere beyond what is written. `SpaceOrNewline` is a single space and `NewLine` is empty in `{}` mode (`display_utils.rs:57-77`). So `Indent(x)` is just `x`.
`display_comma_separated` joins with `", "` (comma + one space) (`display_utils.rs:82-96`). `display_separated(list, sep)` joins with `sep` verbatim.
Keywords are emitted upper-case as written in the source of Display; identifiers, function names, custom type names and Custom DateTimeField keep the case the user wrote.

## 1. Expr variants (`ast/mod.rs:1794-2128`, the `impl Display for Expr`)

### Ident and Identifier
- `Expr::Identifier(i)` = Ident display. `Expr::CompoundIdentifier(v)` = idents joined by `"."` (`mod.rs:1798,1800`). `Expr::Wildcard` = `*`; `QualifiedWildcard(prefix)` = `{prefix}.*` (ObjectName joined by `.`).
- Ident (`mod.rs:398-411`, `fmt_ident`):
  - quote_style None: value verbatim, no checks.
  - quote_style `Some('[')`: `[` + value + `]`, **no escaping** at all.
  - quote_style `Some(q)` (`"`, `` ` ``, `'`): `q` + escape_quoted_string(value, q) + `q`.
  - `"a""b"` => `"a""b"`, `` `a``b` `` => `` `a``b` ``, `[a].b` => `[a].b`. The Ident value is stored unescaped (the tokenizer collapses `""` to `"`), and Display re-doubles it.
- `escape_quoted_string(s, quote)` (`ast/value.rs:540-600`). Not "double every quote". Algorithm: walk the chars with `previous_char` (initially NUL) and a pending slice start `start_idx = 0`.
  - For a char equal to `quote`:
    1. If `previous_char == '\\'`: skip it (it stays as is). `previous_char` is NOT updated (the `continue` happens before the update), so it stays `'\\'`; a second quote right after is also skipped.
    2. Else consume it and peek the next char. If the next char is also `quote`: consume it too (the pair stays as is), then `previous_char = quote`.
    3. Else (a lone quote): write `s[start_idx..idx+len(quote)]`, then set `start_idx = idx`. That emits this quote once now and once more at the next write, so it is doubled. Then `previous_char = quote`.
  - Any other char: consume, `previous_char = ch`.
  - Finally write `s[start_idx..]`.
  - Consequences: a run of n quotes is kept as is when n is even and becomes n+1 when n is odd (pairs are skipped left to right, the last lone one is doubled). A quote directly preceded by any `\` (however many backslashes) is left alone. The `previous_char` rule works on the last examined char, so `\''` leaves both quotes untouched.
  - Examples (value => output of the single-quoted string, quote `'`): `it's` => `'it''s'`; `a''b` (2 quotes in the value) => `'a''b'` (kept, NOT re-doubled; so source `'a''''b'` prints as `'a''b'`); `'x` => `'''x'`; `'` => `''''`; `'''` => `''''`; `a\'b` => `'a\'b'`; `a\''b` => `'a\''b'`; `a\\'b` => `'a\\'b'` (quote after a backslash char, skipped); `x'` => `'x'''`.
  - Multi-byte quote chars use `len_utf8` (irrelevant for us).

### Value (`ast/value.rs:296-387`)
`Expr::Value(v)` prints v (spans ignored).
- `Number(s, long)`: `s` verbatim + `L` if long. `1.50` => `1.50`, `.5` => `.5`, `5.` => `5.`, `1e-3` => `1e-3`, `1E+3` => `1E+3` (case and form preserved), `1L` => `1L`. Negative numbers do not exist as literals: `-1` is `UnaryOp(Minus, 1)`.
- `SingleQuotedString(v)`: `'` + escape_quoted_string(v,'\'') + `'`. `DoubleQuotedString(v)`: `"` + escape(v,'"') + `"`.
- `Boolean(b)`: lowercase `true` / `false` (Rust bool Display), whatever the source case (`TRUE` => `true`). `Null`: `NULL`. `Placeholder(s)`: `s` verbatim (`$1`, `?`, `:x`, `@x`).
- `HexStringLiteral(v)`: `X'` + escape_single_quote(v) + `'`. The value keeps the source case; `0xff` and `x'ff'` both give `X'ff'`.
- `NationalStringLiteral(v)`: `N'` + escape_single + `'`.
- `EscapedStringLiteral(v)` (`E'..'`): `E'` + re-escape + `'`, where re-escape maps char by char: `'` => `\'`, `\` => `\\`, newline => `\n`, tab => `\t`, CR => `\r`, anything else unchanged. Source `E'a\nb''c'` (value: a, newline, b, quote, c) => `E'a\nb\'c'`.
- `UnicodeStringLiteral(v)` (`U&'..'`): `U&'` + escape + `'`; chars: `'` => `''`, `\` => `\\`, ASCII unchanged, non-ASCII with codepoint <= 0xFFFF => `\` + 4 upper-hex digits (`\00E9`), above => `\+` + 6 upper-hex digits (`\+01F600`).
- `QuoteDelimitedStringLiteral(q)`: `Q'` + start_quote + value + end_quote + `'` (no escaping). `NationalQuoteDelimitedStringLiteral`: `N` + that (`NQ'[abc]'`).
- `DollarQuotedString`: tag None => `$$` + value + `$$`; tag Some(t) => `$t$` + value + `$t$`.
- Byte strings: `B'` + escape_single(v) + `'`; double-quoted `B"` + escape_double + `"`. Raw strings: same with `R`. Triple-quoted (no escaping): `'''v'''`, `"""v"""`, `B'''v'''`, `B"""v"""`, `R'''v'''`, `R"""v"""`. Generic dialect tokenizes `b'01'` as `B'01'` (note the upper-case `B`).

### TypedString (`mod.rs:8323-8346`)
`{data_type} {value}` e.g. `DATE '2020-01-01'`, `TIMESTAMP WITH TIME ZONE '2020-01-01'`, `DATE "x"`. If `uses_odbc_syntax`: `{` + prefix + ` ` + value + `}` with prefix `d` (Date), `t` (Time), `ts` (Timestamp), else `?`; e.g. `{d '2020-01-01'}`. (Quirk: `a[1]:b` parses as TypedString `a[1] :b`.)

### Interval (`mod.rs:560-596`)
Struct: value, leading_field, leading_precision, fractional_seconds_precision, last_field.
- Special case: leading_field == `Some(Second)` AND leading_precision Some(p) AND fractional_seconds_precision Some(f): `INTERVAL {value} SECOND ({p}, {f})` (comma + space).
- Otherwise: `INTERVAL {value}` then in this order, each only if present: ` {leading_field}`, ` ({leading_precision})`, ` TO {last_field}`, ` ({fractional_seconds_precision})`. A space always precedes each `(`.
- `INTERVAL '1' DAY` => same; `INTERVAL '1' DAY TO SECOND`; `INTERVAL '1' SECOND(3,2)` => `INTERVAL '1' SECOND (3, 2)`; `INTERVAL '1' SECOND(3)` => `INTERVAL '1' SECOND (3)`; `INTERVAL '1' HOUR(3) TO SECOND(2)` => `INTERVAL '1' HOUR (3) TO SECOND (2)`; `INTERVAL '1' MINUTE TO SECOND(3)` => `INTERVAL '1' MINUTE TO SECOND (3)`; `INTERVAL '1 day'` => `INTERVAL '1 day'`; no field at all => `INTERVAL {value}`.
- Leading field and last field print via DateTimeField (see Extract below).

### Nested, Tuple, Subquery, Exists
- `Nested(e)`: `({e})`. `Tuple(v)`: `({comma list})` e.g. `(1, 2)`. `Subquery(q)`: `({q})`. `Exists`: `EXISTS ({q})` or `NOT EXISTS ({q})` (note the space before `(`).

### UnaryOp (`mod.rs:1951-2037`; operator text `ast/operator.rs:67-85`)
Operator text: `Plus` `+`, `Minus` `-`, `Not` `NOT`, `BitwiseNot` `~`, `BangNot` `!`, `PGAbs` `@`, `PGSquareRoot` `|/`, `PGCubeRoot` `||/`, `PGPostfixFactorial` `!`, `PGPrefixFactorial` `!!`, `AtDashAt` `@-@`, `DoubleAt` `@@`, `Hash` `#`, `QuestionDash` `?-`, `QuestionPipe` `?|`.
Layout by operator:
- `Not`, `BitwiseNot`, `Hash`, `AtDashAt`, `DoubleAt`, `PGAbs`, `QuestionDash`, `QuestionPipe`, `PGSquareRoot`, `PGCubeRoot`: `{op} {expr}` (always one space). So `~1` prints `~ 1`, and `- ~1` prints `- ~ 1`.
- `Minus` and `BangNot`: write the op, then insert one space iff the first char of the rendered operand is in `+-*/<>=~!@%#^&|` (`OPERATOR_CHARS`, `tokenizer.rs:52`), then the operand. The first char is that of the operand's own Display (so a nested unary shows its operator char: `- -1`, `- +1`, `- ~ 1`, `- @x`). Operand starting with a letter, digit, quote, `(`, `$`, `:`, `?`, `.`, `[`, backtick, etc. gets no space: `-a`, `-1`, `-(a)`, `-"x"`, `-:x`, `-?`, `-$1`, `-NOT a` (starts with `N`), `-(SELECT 1)`, `-'x'`.
- `Plus` and `PGPrefixFactorial`: `{op}{expr}` always with no space, even before another operator char: `+-1` stays `+-1`; `-+1` => `- +1`.
- `PGPostfixFactorial`: `{expr}{op}` (`5!`), but if the operand is itself a PGPostfixFactorial UnaryOp: `{expr} {op}` (`5! !`). (GenericDialect does not parse any of PG prefix/postfix ops (`!!`, `|/`, `||/`, `@`, `!`), nor `#` infix; they are reachable only from other dialects.)
- Negative number display: `-1::int` => `-1::INT`; `a - -b` => `a - -b`.

### BinaryOp (`ast/mod.rs:1938`; text `ast/operator.rs:290-420`)
`{left} {op} {right}` with single spaces. Operator text: `+ - * / %`, `||` (StringConcat), `> < >= <=`, `<=>` (Spaceship), `=` (Eq), `<>` (NotEq; `!=` also prints `<>`), `AND OR XOR`, `|` (BitwiseOr), `&` (BitwiseAnd), `^` (BitwiseXor and also PGExp), `//` (DuckIntegerDivide), `DIV` (MyIntegerDivide), `MATCH`, `REGEXP`, `GLOB`, `Custom(s)` => `s` verbatim, `#` (PGBitwiseXor), `<<` `>>`, `&&` (PGOverlap), `~` `~*` `!~` `!~*` (PGRegexMatch/IMatch/NotMatch/NotIMatch), `~~` `~~*` `!~~` `!~~*` (PGLike/ILike/NotLike/NotILike), `^@` (PGStartsWith), `->` `->>` `#>` `#>>` (Arrow, LongArrow, HashArrow, HashLongArrow), `@@` (AtAt), `@>` (AtArrow), `<@` (ArrowAt), `#-` (HashMinus), `@?` (AtQuestion), `?` (Question), `?&` (QuestionAnd), `?|` (QuestionPipe), `OVERLAPS`, `##` (DoubleHash), `<->` (LtDashGt), `&<` `&>` (AndLt, AndGt), `<<|` (LtLtPipe), `|>>` (PipeGtGt), `&<|` (AndLtPipe), `|&>` (PipeAndGt), `<^` (LtCaret), `>^` (GtCaret), `?#` (QuestionHash), `?-` (QuestionDash), `?-|` (QuestionDashPipe), `?||` (QuestionDoublePipe), `@` (At), `~=` (TildeEq), `:=` (Assignment), `IS` (Is), `IS NOT` (IsNot).
- `PGCustomBinaryOperator(parts)`: `OPERATOR(` + parts joined by `.` + `)`: `a OPERATOR(pg_catalog.+) b`, `a OPERATOR(+) b`, `a OPERATOR(s.t.+) b` (the parts are raw strings, no quoting). Text is exactly `OPERATOR(...)`, so the full BinaryOp is `a OPERATOR(pg_catalog.+) b`.
- NOT is not a binary operator: `NOT a` => `NOT a` (UnaryOp), `a AND NOT b` => `a AND NOT b`, `NOT NOT a` => `NOT NOT a`.
- There is no parenthesisation by precedence: Display just concatenates; parens exist only where an Expr::Nested node exists.

### IS family and distinct (`mod.rs:1829-1858,2096`)
`{e} IS TRUE`, `IS NOT TRUE`, `IS FALSE`, `IS NOT FALSE`, `IS NULL`, `IS NOT NULL`, `IS UNKNOWN`, `IS NOT UNKNOWN`.
`IsJson`: `{e} IS ` + (`NOT ` if negated) + `JSON` + (` {kind}` if Some: `VALUE`/`SCALAR`/`ARRAY`/`OBJECT`) + (` {uniq}` if Some: `WITH UNIQUE KEYS` / `WITHOUT UNIQUE KEYS`). `a IS NOT JSON ARRAY WITHOUT UNIQUE KEYS`.
`IsNormalized`: `{e} IS {NOT }{form }NORMALIZED`, form in `NFC NFD NFKC NFKD`: `a IS NFC NORMALIZED`, `a IS NOT NORMALIZED`.
`IsDistinctFrom`: `{a} IS DISTINCT FROM {b}`; `IsNotDistinctFrom`: `{a} IS NOT DISTINCT FROM {b}`.

### Between, In
- `Between`: `{e} {NOT }BETWEEN {low} AND {high}`.
- `In`: `{e} {GLOBAL }{NOT }IN {target}`. Target (`mod.rs:895-927`, `InTarget`): `List` => `({comma list})`; `Subquery` => `({q})`; `Unnest(e)` => `UNNEST({e})`; `Table{name,args}` => name, then if args Some `({comma list})`. `a NOT IN (1,2)` => `a NOT IN (1, 2)`; `a IN UNNEST(b)`; `a IN tbl`. (The AST has no separate InList/InSubquery/InUnnest; it is `Expr::In` + `InTarget`.)

### Like / ILike / SimilarTo / RLike (`mod.rs:1887-1976`)
- `Like`: `{e} {NOT }LIKE {ANY }{pattern}` then ` ESCAPE {ch}` if escape. `{ch}` is the Display of a Value (`'!'`).
- `ILike` without escape: identical shape with `ILIKE`. **Bug to reproduce**: ILIKE *with* ESCAPE writes the any flag as `ANY` with NO trailing space: `a NOT ILIKE ANY'x' ESCAPE '!'`. (LIKE with ESCAPE and ANY has the space: `ANY 'x'`.) Without ANY there is no difference.
- `SimilarTo`: `{e} {NOT }SIMILAR TO {pattern}` + optional ` ESCAPE {ch}`.
- `RLike`: `{e} {NOT }{RLIKE|REGEXP} {pattern}` (REGEXP iff `regexp` flag).
- `a LIKE ANY ('x')` => `a LIKE ANY ('x')` (the pattern there is a parenthesised expression).

### AnyOp / AllOp (`mod.rs:1976-2008`)
AnyOp: `{left} {cmp_op} {ANY|SOME}` + `(` + `{right}` + `)`; parens omitted when `right` is an `Expr::Subquery` (whose own Display adds parens). `a = ANY(b)`, `a = SOME(b)`, `a = ANY(SELECT 1)`. AllOp: `{left} {op} ALL(...)` same rule: `a > ALL(b)`. No space between ANY/ALL and `(`.

### Cast and ::, Convert (`mod.rs:2040-2079`)
- `CastKind::Cast`: `CAST({e} AS {type}` + (` FORMAT {fmt}` if format) + `)`. If the type is `DataType::Unspecified` the `{type}` and its space are dropped: `CAST({e} AS)`.
- `TryCast`: `TRY_CAST({e} AS {type})` or with ` FORMAT {fmt}` before `)`. `SafeCast`: `SAFE_CAST(...)` same. `DoubleColon`: `{e}::{type}` (no spaces). `a::int[]` => `a::INT[]`; `'x'::int` => `'x'::INT`.
- CastFormat: `Value(v)` => `{v}`; `ValueAtTimeZone(v, tz)` => `{v} AT TIME ZONE {tz}`. `CAST(a AS date FORMAT 'x')` => `CAST(a AS DATE FORMAT 'x')`.
- Convert: `[TRY_]CONVERT(` then, with a data_type: charset => `{e}, {type} CHARACTER SET {cs}`; else `target_before_value` => `{type}, {e}`; else `{e}, {type}`; without a data_type but with charset: `{e} USING {cs}`; then `, {styles comma list}` if any; `)`.

### Case (`mod.rs:2092-2116`, `CaseWhen` `mod.rs:880-890`)
`CASE` + (` {operand}` if any) + for each when ` WHEN {cond} THEN {result}` + (` ELSE {else}` if any) + ` END`. All single spaces. `CASE a WHEN 1 THEN 2 WHEN 3 THEN 4 ELSE 5 END`, `CASE WHEN a THEN b END`.

### Array, access (`mod.rs:523-531,1497-1550,1799-1813`)
- `Array`: `ARRAY` if named else empty, then `[` + comma list + `]`: `ARRAY[1, 2]`, `[1, 2]`.
- `CompoundFieldAccess { root, access_chain }`: `{root}` then per element:
  - `Subscript(Index{index})` => `[{index}]`.
  - `Subscript(Slice{lower, upper, stride})` => `[` + lower if Some + `:` + upper if Some + (`:` + stride if stride Some; the `:` is only written when stride is Some) + `]`. `a[1:2]`, `a[:2]`, `a[1:]`, `a[:]`, `a[1:2:3]`. The stride slot never prints an empty `::`.
  - `Dot(expr)` => `.{expr}`, except the " . " rule: if the previous thing is a number literal then ` . {expr}` (space dot space). "Previous is a number": initially `is_number_expr(root)` (root is `Expr::Value` whose value is `Value::Number`); after each element, it is true iff that element was a `Dot(expr)` with a Number expr. (Display of `AccessExpr::Dot` on its own: if the dot's own expr is a Number it prints ` . {n}` too.) So dot after a numeric root, or following a numeric Dot: ` . x`; a numeric Dot is always preceded by ` . `.
  - Examples: `a.b[1].c`, `a[1][2]`, `(a).b[1]`, `f(x)[1]`. Root `1` + Dot `a` => `1 . a`.
- `JsonAccess { value, path }` = `{value}{path}`. JsonPath: for each element: `Dot{key, quoted}`: first element writes `:`, later ones `.`, then `"` + escape_double_quote(key) + `"` if quoted else key; `Bracket{key}` => `[{key}]`; `ColonBracket{key}` => `:[{key}]` (i.e. the colon always comes with ColonBracket, regardless of index). `a:b` => `a:b`; `a:b.c` => `a:b.c`; `a:"b"` => `a:"b"`; `a:['x']` => `a:['x']`.

### Extract, Ceil, Floor (`mod.rs:2080-2096`)
- `Extract`: syntax From => `EXTRACT({field} FROM {e})`; Comma => `EXTRACT({field}, {e})`.
- `Ceil`/`Floor`: `CeilFloorKind::DateTimeField(NoDateTime)` => `CEIL({e})`; `DateTimeField(f)` => `CEIL({e} TO {f})`; `Scale(s)` => `CEIL({e}, {s})` (`s` is a Value). Same for `FLOOR`. `CEIL(a TO day)` => `CEIL(a TO DAY)`; `CEIL(a, 2)`.
- DateTimeField Display (`ast/value.rs:391-465`), upper-case text, one per variant: `YEAR YEARS MONTH MONTHS`, `Week(None)` => `WEEK`, `Week(Some(ident))` => `WEEK(` + ident + `)` (ident printed as written, e.g. `WEEK(monday)`), `WEEKS DAY DAYOFWEEK DAYOFYEAR DAYS DATE DATETIME HOUR HOURS MINUTE MINUTES SECOND SECONDS CENTURY DECADE DOW DOY EPOCH ISODOW ISOYEAR`, `IsoWeek` => `ISOWEEK`, `JULIAN MICROSECOND MICROSECONDS`, `Millenium` => `MILLENIUM` (one n, kept as a separate variant), `Millennium` => `MILLENNIUM`, `MILLISECOND MILLISECONDS NANOSECOND NANOSECONDS QUARTER TIME TIMEZONE TIMEZONE_ABBR TIMEZONE_HOUR TIMEZONE_MINUTE TIMEZONE_REGION`, `NoDateTime` => `NODATETIME` (never shown in Ceil/Floor since handled; in Extract it can't be produced), `Custom(ident)` => the ident Display (so `foo` stays `foo`; `'year'` single-quoted stays `'year'`; `"x"` stays `"x"`). Case is not preserved for the known fields: `year` => `YEAR`, `isoweek` => `ISOWEEK`.

### Substring, Trim, Position, Overlay, Collate, AtTimeZone (`mod.rs:2224-2307`)
- `Substring`: `SUBSTR` + `ING` unless `shorthand`; `({e}`; if from: special => `, {from}` else ` FROM {from}`; if for: special => `, {for}` else ` FOR {for}`; `)`. `SUBSTRING(a FROM 1 FOR 2)`, `SUBSTRING(a, 1, 2)`, `SUBSTR(a, 1)`, `SUBSTRING(a FOR 2)`.
- `Trim`: `TRIM(` + (`{where} ` if trim_where: `BOTH`/`LEADING`/`TRAILING`) + (`{what} FROM {e}` if trim_what else `{e}`) + (`, {chars comma list}` if trim_characters) + `)`. `TRIM(a)`, `TRIM(BOTH 'x' FROM a)`, `TRIM(LEADING FROM a)` => **`TRIM(LEADING a)`** (no FROM when no what), `TRIM(a, 'x')`.
- `Position`: `POSITION({expr} IN {in})`.
- `Overlay`: `OVERLAY({e} PLACING {what} FROM {from}` + (` FOR {n}`) + `)`.
- `Collate`: `{e} COLLATE {name}` (name = ObjectName `.`-joined; `a COLLATE "C"`, `a COLLATE c.d`).
- `AtTimeZone`: `{ts} AT TIME ZONE {tz}`; chains left to right: `a AT TIME ZONE 'x' AT TIME ZONE 'y'`.
- `MemberOf`: `{value} MEMBER OF({array})`.
- `OuterJoin`: `{e} (+)`; `Prior`: `PRIOR {e}`; `Named`: `{e} AS {name}`; `Struct`: `STRUCT<{fields}>({values})` or `STRUCT({values})`.

### Function (`mod.rs:8397-8447`, 8450-8600, 8146-8260)
Layout: [`{fn ` if ODBC] + `{name}{parameters}{args}` + (` WITHIN GROUP (ORDER BY {comma list})`) + (` FILTER (WHERE {cond})`) + (` {IGNORE NULLS|RESPECT NULLS}` for the post-args null_treatment) + (` OVER {window}`) + [`}` if ODBC].
- name = ObjectName: parts joined by `.`, each a quoted/unquoted ident as written (case preserved: `count(*)`, `t.f(t.*)`, `f.g(1)`).
- `FunctionArguments`: `None` => nothing (no parens at all; used for niladic like `CURRENT_DATE`); `Subquery(q)` => `({q})`; `List(l)` => `({l})`. `f()` has `List` with empty args => `f()`. `parameters` (ClickHouse `f(1)(x)`) prints the same way before args.
- `FunctionArgumentList` (`mod.rs:8473`): (`DISTINCT ` or `ALL ` if duplicate_treatment) + args comma list + (if clauses nonempty: a space only if args nonempty, then clauses joined by single spaces). `count(DISTINCT a)`, `count(ALL a, b)`.
- Clauses (`mod.rs:8545`): `IgnoreOrRespectNulls` => `IGNORE NULLS`/`RESPECT NULLS`; `Where(e)` => `WHERE {e}`; `OrderBy(list)` => `ORDER BY {comma list}`; `Limit(e)` => `LIMIT {e}`; `OnOverflow` => `ON OVERFLOW ERROR` or `ON OVERFLOW TRUNCATE` + (` {filler}`) + (` WITH COUNT` | ` WITHOUT COUNT`); `Having` => `HAVING MIN {e}` / `HAVING MAX {e}`; `Separator(v)` => `SEPARATOR {v}`; `JsonNullClause` => `NULL ON NULL` / `ABSENT ON NULL`; `JsonReturningClause` => `RETURNING {type}`. `f(a ORDER BY b DESC LIMIT 3)`, `f(a SEPARATOR ',')`, `f(a IGNORE NULLS)` (inside) vs `f(a) IGNORE NULLS OVER (...)` (outside).
- `FunctionArg`:
  - `Unnamed(arg)` => `{arg}`.
  - `Named{name: Ident, arg, operator}` and `ExprNamed{name: Expr, ..}`: operator `Space` => `{name} {arg}` (single space, nothing for the operator); otherwise `{name} {op} {arg}` with spaces around the op: Equals `=`, RightArrow `=>`, Assignment `:=`, Colon `:`, Value `VALUE`. `f(a => 1)`, `f(a = 1)`, `f(a := 1)`, `f(a VALUE 1)`, `f("x" => 1)`, `f('a' = 1)` (a Value name, hence ExprNamed). (In GenericDialect `:` and Space forms do not parse.)
- `FunctionArgExpr`: `Expr(e)` => `{e}`; `Wildcard` => `*`; `QualifiedWildcard(name)` => `{name}.*`; `WildcardWithOptions(o)` => `*` + options (each prefixed with a space: ilike, exclude, except, replace, rename, ` AS {alias}`), e.g. `f(* EXCLUDE (a))`.
- Window (`mod.rs:2149-2160` + `1999-2058`): `OVER ` + either `{ident}` (named window, `sum(a) OVER w`) or `(` + spec + `)` (`sum(a) OVER ()`).
- Odbc `{fn name(args)}` prefix is `{fn ` and suffix `}`.

### AnyOp etc. covered above. Misc
`Expr::Prefixed`: `{prefix} {value}`. `Dictionary`: `{` + fields + `}`. `Lambda` `{params} -> {body}` (`LambdaSyntax::Arrow`); `lambda x : body` for the keyword form.

## 2. Window pieces
- `WindowSpec` (`mod.rs:2186-2230`): parts, each written only when present, separated by a single space, in order: `{window_name}`, `PARTITION BY {comma list}`, `ORDER BY {comma list}`, then the frame: with end bound `{units} BETWEEN {start} AND {end}`; without `{units} {start}`. An empty spec prints nothing, so `OVER ()`. Example `OVER (w PARTITION BY b ORDER BY c ASC NULLS FIRST, d DESC NULLS LAST ROWS BETWEEN 1 PRECEDING AND UNBOUNDED FOLLOWING)`.
- `WindowFrameUnits`: `ROWS`, `RANGE`, `GROUPS`. `WindowFrameBound` (`mod.rs:2513`): `CURRENT ROW`; `Preceding(None)` `UNBOUNDED PRECEDING`; `Following(None)` `UNBOUNDED FOLLOWING`; `Preceding(Some(n))` `{n} PRECEDING`; `Following(Some(n))` `{n} FOLLOWING`. Shorthand `ROWS 1 PRECEDING` has no end bound.
- `NamedWindowExpr` (`query.rs:721-733`): `NamedWindow(ident)` => `{ident}`; `WindowSpec(s)` => `({s})`. `NamedWindowDefinition` => `{name} AS {expr}` (`query.rs:741`).
- `OrderByExpr` (`query.rs:3032-3066`): `{expr}` + options + (` {with_fill}`). Options (`query.rs:3146`): sort `Asc` => ` ASC`, `Desc` => ` DESC`, `Using(op)` => ` USING {op}` or, if the name has more than one part, ` USING OPERATOR({op})`; then `nulls_first` Some(true) => ` NULLS FIRST`, Some(false) => ` NULLS LAST`; each with its leading space; nothing when None. `WithFill`: `WITH FILL` + (` FROM {e}`) + (` TO {e}`) + (` STEP {e}`).

## 3. DataType Display (`ast/data_type.rs:535-840`, helpers `842-940`, `1000-1190`)
Helpers:
- `opt_len(name, Option<u64>, unsigned)`: `NAME` + (`(n)` if Some) + (` UNSIGNED` if unsigned). Used for TINYINT, INT2, SMALLINT, MEDIUMINT, INT, INT4, INT8, INTEGER, BIGINT (+ unsigned forms), CLOB, CHARACTER LARGE OBJECT, CHAR LARGE OBJECT, BINARY, BLOB, BYTES, DATETIME, TIMESTAMP_NTZ, STRING, BIT, BIT VARYING, VARBIT. The paren content has no spaces.
- `ExactNumberInfo`: None `` (empty), `Precision(p)` `(p)`, `PrecisionAndScale(p,s)` `(p,s)` (NO space after the comma; scale is i64 and may be negative: `DEC(5,-2)`).
- `CharacterLength`: `IntegerLength{length, unit}` => `n` + (` CHARACTERS` | ` OCTETS`); `Max` => `MAX`. Wrapped in `(...)` for CHARACTER, CHAR, CHARACTER VARYING, CHAR VARYING, VARCHAR, NVARCHAR: `VARCHAR(MAX)`, `VARCHAR(10 CHARACTERS)`, `CHAR VARYING(5)`. `BinaryLength` (VARBINARY): `n` or `MAX`, in parens: `VARBINARY(MAX)`. BINARY(n)/BLOB(n)/CLOB(n) use plain u64 (no MAX).
- Time types (`format_datetime_precision_and_tz`): `TIME`/`TIMESTAMP` + (precision `(n)`) + tz text; EXCEPT for `TimezoneInfo::Tz`, where `TZ` comes BEFORE the precision. TimezoneInfo text: None ``, `WithTimeZone` ` WITH TIME ZONE`, `WithoutTimeZone` ` WITHOUT TIME ZONE`, `Tz` `TZ`.
  - `TIMESTAMP` / `TIMESTAMP(3)` / `TIMESTAMP(3) WITH TIME ZONE` / `TIME(2) WITHOUT TIME ZONE`; `TIMESTAMPTZ(3)`, `TIMETZ`. (`TIMESTAMPTZ` and `TIMETZ` parse to `Timestamp/Time(prec, Tz)` and print back as `TIMESTAMPTZ`/`TIMETZ`; `TIMESTAMP WITH TIME ZONE` stays spelled out.)
- `Interval{fields, precision}`: `INTERVAL` + (` {fields}`) + (`({precision})`, **no space** before the paren, unlike the Interval expression). IntervalFields: `YEAR MONTH DAY HOUR MINUTE SECOND`, `YEAR TO MONTH`, `DAY TO HOUR`, `DAY TO MINUTE`, `DAY TO SECOND`, `HOUR TO MINUTE`, `HOUR TO SECOND`, `MINUTE TO SECOND`. `INTERVAL`, `INTERVAL DAY TO SECOND(3)`, `INTERVAL(3)`. (GenericDialect has interval options on.)

Variants and exact text (what GenericDialect's `parse_data_type` produces; keyword matching is case-insensitive, output is as below):
| Source | Output |
|---|---|
| BOOLEAN / BOOL | `BOOLEAN` / `BOOL` |
| INT / INTEGER / BIGINT / SMALLINT / TINYINT / MEDIUMINT | `INT`, `INTEGER`, `BIGINT`, `SMALLINT`, `TINYINT`, `MEDIUMINT`, each with optional `(n)` and then optional ` UNSIGNED` (`INT(5) UNSIGNED`, `BIGINT(5) UNSIGNED ZEROFILL`) |
| INT2 / INT4 / INT8 | `INT2` / `INT4` / `INT8` (+ `(n)`, ` UNSIGNED`) |
| INT16 INT32 INT64 INT128 INT256 | `Int16` `Int32` **`INT64`** `Int128` `Int256` |
| UINT8..UINT256 | `UInt8` `UInt16` `UInt32` `UInt64` `UInt128` `UInt256` |
| HUGEINT UBIGINT UHUGEINT USMALLINT UTINYINT | `HUGEINT UBIGINT UHUGEINT USMALLINT UTINYINT` |
| SIGNED / SIGNED INTEGER / UNSIGNED / UNSIGNED INTEGER (bare types, e.g. `CAST(x AS SIGNED)`) | `SIGNED`, `SIGNED INTEGER`, `UNSIGNED`, `UNSIGNED INTEGER` |
| `INT SIGNED`, `BIGINT SIGNED`, `SMALLINT SIGNED`, `TINYINT SIGNED`, `MEDIUMINT SIGNED`, `INTEGER SIGNED` | the trailing `SIGNED` is parsed and DROPPED (generic dialect): `INT` |
| FLOAT[(p[,s])] [UNSIGNED] | `FLOAT`, `FLOAT(8)`, `FLOAT(8,2)`, `FLOAT(8) UNSIGNED` |
| REAL [UNSIGNED] | `REAL`, `REAL UNSIGNED` |
| FLOAT4 / FLOAT8 / FLOAT32 / FLOAT64 | `FLOAT4` / `FLOAT8` / **`Float32`** / `FLOAT64` |
| DOUBLE[(p,s)] [UNSIGNED] | `DOUBLE`, `DOUBLE(5,2)`, `DOUBLE(5,2) UNSIGNED` |
| DOUBLE PRECISION [UNSIGNED] | `DOUBLE PRECISION`, `DOUBLE PRECISION UNSIGNED` |
| NUMERIC[(p,s)] | `NUMERIC`, `NUMERIC(10,2)` (no UNSIGNED) |
| DECIMAL / DEC [(p,s)] [UNSIGNED] | `DECIMAL(10,2)`, `DEC(5,-2)`, `DECIMAL UNSIGNED`, `DECIMAL(10,2) UNSIGNED`, `DEC UNSIGNED` |
| BIGNUMERIC / BIGDECIMAL | `BIGNUMERIC(p,s)` / `BIGDECIMAL(p,s)` |
| ZEROFILL suffix (allowed after TINYINT SMALLINT MEDIUMINT INT INTEGER BIGINT INT2 INT4 INT8 DECIMAL DEC NUMERIC FLOAT FLOAT4 FLOAT8 DOUBLE REAL) | `{inner} ZEROFILL` (after any UNSIGNED) |
| VARCHAR / NVARCHAR / CHAR / CHARACTER | `VARCHAR`, `VARCHAR(n)`, `VARCHAR(MAX)`, `VARCHAR(10 CHARACTERS)`, `NVARCHAR(3)`, `CHAR(3)`, `CHARACTER` |
| CHARACTER VARYING / CHAR VARYING | `CHARACTER VARYING(n)` / `CHAR VARYING(n)` |
| CHARACTER LARGE OBJECT / CHAR LARGE OBJECT / CLOB | `CHARACTER LARGE OBJECT(5)`, `CHAR LARGE OBJECT(5)`, `CLOB(5)` |
| STRING[(n)] | `STRING`, `STRING(5)` |
| TEXT | `TEXT`; but `TEXT(3)` is `Custom("TEXT", [3])` => `TEXT(3)` (name always upper-case) |
| TINYTEXT MEDIUMTEXT LONGTEXT | same, upper-case |
| BYTEA | `BYTEA` |
| BINARY[(n)] | `BINARY`, `BINARY(5)` |
| VARBINARY[(n|MAX)] | `VARBINARY`, `VARBINARY(5)`, `VARBINARY(MAX)` |
| BLOB[(n)], TINYBLOB, MEDIUMBLOB, LONGBLOB, BYTES[(n)] | `BLOB(5)` `TINYBLOB` `MEDIUMBLOB` `LONGBLOB` `BYTES(5)` |
| BIT / BIT VARYING / VARBIT | `BIT(n)` `BIT VARYING(n)` `VARBIT(n)` |
| DATE / DATE32 | `DATE` / `Date32` |
| TIME / TIMETZ | see time rules; `TIME`, `TIME(3)`, `TIMETZ` |
| TIMESTAMP / TIMESTAMPTZ | see time rules |
| DATETIME[(n)] | `DATETIME`, `DATETIME(3)` |
| DATETIME64(p[,'tz']) | `DateTime64(3)`, `DateTime64(3, 'UTC')` (comma+space; tz in single quotes, NOT escaped) |
| TIMESTAMP_NTZ[(n)] | `TIMESTAMP_NTZ(3)` |
| INTERVAL ... | see above |
| JSON / JSONB / UUID / REGCLASS | `JSON` `JSONB` `UUID` `REGCLASS` |
| ENUM('a','b') / ENUM8 / ENUM16 | `ENUM('a', 'b')`, `ENUM8('a')`, `ENUM16(...)`; names escaped with escape_single_quote; `'name' = value` for named values |
| SET('a','b') | `SET('a', 'b')` |
| MAP(k, v) | **`Map(K, V)`** (mixed case `Map`, comma+space, generic uses the parenthesised form). `MAP<..>` form is not reachable in generic (angle brackets for MAP disabled); `MAP(K, V NOT NULL)` form needs a dialect flag that is off |
| ARRAY<T> | `ARRAY<T>`. `ARRAY` alone or `ARRAY(T)` are NOT accepted by generic |
| T[] / T[n] (bracket suffix, repeatable) | `T[]`, `T[3]`, `T[][3]` (the `[..]` suffix is appended to the inner type's Display; nested = repeated) |
| T ARRAY / T ARRAY[n] | `INT ARRAY`, `INT ARRAY[3]` |
| STRUCT<a T, b U> | `STRUCT<a INT, b TEXT>` (field: `{name} {type}` or `{type}`; plus ` OPTIONS(...)`); empty fields => `STRUCT` |
| UNION(a T, b U) | `UNION(a INT, b TEXT)` |
| NULLABLE(T) / LOWCARDINALITY(T) | `Nullable(T)` / `LowCardinality(T)` |
| FIXEDSTRING(n) | `FixedString(n)` |
| TUPLE(...) / NESTED(...) | `Tuple(INT, a TEXT)` / `Nested(a INT)` (comma+space) |
| OBJECT(...) | `OBJECT(...)` |
| TSVECTOR / TSQUERY | `TSVECTOR` / `TSQUERY` |
| TRIGGER / ANY TYPE | `TRIGGER` / `ANY TYPE` |
| TABLE / TABLE(cols) | `TABLE` / `TABLE(...)` |
| Custom (any other name, e.g. `foo`, `"Foo"."Bar"(1,'x',z)`, `LONG`, `NCHAR`, `VARCHAR2`) | ObjectName display (ident case and quoting preserved; `long` stays `long`) + (`(` + modifiers comma list + `)` if modifiers non-empty). Modifier: Identifier => ident display; Number => `n` + `L` if long; String => `'` + escape_single_quote + `'`. `"Foo"."Bar"(1, 'x', z)`. Note `foo()` with empty parens keeps no parens (modifiers empty). `LONG` is NOT BIGINT in generic |
| Unspecified | empty string (only used by `CAST(x AS)`) |
Notes: modifiers only apply to unknown names and TEXT. `DataType::Collate(t, c)` => `{t} COLLATE {c}` (only for dialects supporting it; not generic). Geometric types (lowercase `point`, `lseg`...) are not produced by generic.
Non-obvious spellings: `Int16 Int32 INT64 Int128 Int256`, `UInt8..UInt256`, `Float32` vs `FLOAT64`, `Date32`, `DateTime64`, `Map`, `Nullable`, `LowCardinality`, `FixedString`, `Tuple`, `Nested`.

## 4. Other display facts you may need
- ObjectName: parts joined by `.`; each part an Ident display (or function form `name(args)`).
- Error messages that quote an operator or data type use exactly these Display strings (`{op}`, `{data_type}`).
