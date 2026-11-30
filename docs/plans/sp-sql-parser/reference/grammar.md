# sqlparser 0.64.0 `GenericDialect`: the tokenizer, keyword and parser rules

> Reference for track SP (docs/plans/sp-sql-parser). Facts about sqlparser 0.64.0 with `GenericDialect`, read from its source (Apache-2.0; described, not copied) and checked against the real crate with small probes on 2026-11-29/30. Citations are `file:line` inside the sqlparser 0.64.0 crate. Precedence of sources when they disagree: the golden record (`tools/sql-oracle/golden/`, which today's pipeline wrote) wins over this file; the design (`00-design.md`, tiers, accidents, Appendix A) decides what our parser accepts. This file says what sqlparser does; it does not say what we keep.


Purpose: re-implement a tokenizer and parser that accept exactly the same texts as
`sqlparser::parser::Parser` + `GenericDialect` for our SELECT subset. Rules are described,
not copied. Every rule cites `file:line` in `~/.cargo/registry/src/*/sqlparser-0.64.0/src/`.

Citation prefixes:

| Prefix | File |
|---|---|
| `tok:` | `tokenizer.rs` |
| `par:` | `parser/mod.rs` |
| `dia:` | `dialect/mod.rs` (trait defaults, used when `generic.rs` says nothing) |
| `gen:` | `dialect/generic.rs` (overrides) |
| `kw:` | `keywords.rs` |
| `ast:` | `ast/mod.rs` |
| `val:` | `ast/value.rs` |
| `op:` | `ast/operator.rs` |
| `dt:` | `ast/data_type.rs` |

**Oracle.** Beyond reading the source, I built a differential probe so that every rule
marked (V) was run against the real crate. It is a tiny crate that depends on
`sqlparser = "=0.64.0"` and prints `OK` + the `Display` of the statements, or `ERR` + the
error. It also has an `@@` mode that prints a fully parenthesised tree of each select item.
Location: `<a scratch probe, not kept>`
(`cargo build --offline`; run `./probe/target/debug/probe < file`, queries separated by a
line `----`). It is in the session scratchpad (may be cleaned up); recreate it in a few lines
if you want a differential/fuzz harness. The repo's workspace pins
`sqlparser = { version = "0.64.0", features = ["visitor", "recursive-protection"] }`, and
`crates/query/src/text.rs:10-123` already tokenizes with `Tokenizer::new(&GenericDialect)`
and builds `Parser::new(..).with_tokens_with_locations(..).with_recursion_limit(50)`.

Defaults that matter (par:246-253, par:416-430): `ParserOptions { trailing_commas: false,
unescape: true, require_semicolon_stmt_delimiter: true }`; `trailing_commas` is overridden by
`dialect.supports_trailing_commas()` = false for Generic (dia:752). Recursion depth is 50
(par:196).

---------------------------------------------------------------------------------------------

## 1. Tokenizer

### 1.1 Driver, locations, errors

* Input is walked as Unicode scalar values (`str::chars`), tok:1043-1047. Location starts
  at line 1, column 1 (tok:1045-1046).
* `State::next` (tok:817-830): after consuming `\n`, line += 1 and column = 1; after any
  other char (tab, `\r`, multi-byte chars) column += 1. So columns count scalar values, a tab is
  1 column, `\r` is a column (lone `\r` never starts a line), `\r\n` is: `\r` +1 column then
  `\n` resets. (V: `SELECT 1\rFROM t\r t2 t3` reports Line 1, Column 21.)
* Each token's span = (location before, location after) (tok:1059, 1115). Parse errors
  report `found.span.start` (par:4878-4883). The EOF token has a zero span
  (par:198-203), and `Location::fmt` prints nothing when `line == 0` (tok:567-573), so errors
  at end of input have **no** " at Line..." suffix (V: `Expected: ), found: EOF`).
* Message shape: `Expected: <what>, found: <token Display>` + ` at Line: L, Column: C`
  (par:4878-4883, tok:572). Tokenizer errors: `<message> at Line: L, Column: C`
  (tok:801-805) and the parser wraps both as `sql parser error: <msg>` (par:173-190);
  recursion overflow prints `sql parser error: recursion limit exceeded` (par:187).
* Whitespace and comments are tokens (`Token::Whitespace`) but the parser skips all of them
  everywhere (par:4745-4761, 4822-4833), except two places that look at raw whitespace:
  `parse_value` for `:name`/`@name` placeholders (par:13294) and optimizer-hint comments
  (par:16387-16427, no acceptance effect).

### 1.2 Character classes (Generic)

* Identifier start: `char::is_alphabetic()` or `_` `#` `@` (gen:35-37). Identifier part:
  `is_alphabetic()`, ASCII digit (`is_ascii_digit`, not Unicode digits), `@` `$` `#` `_` (gen:39-46).
  `is_alphabetic` is the Unicode Alphabetic property: letters/CJK yes, combining accents
  (U+0301), digits like U+0661, zero-width space no (V: those give "found: <char>" errors; they
  become `Token::Char`, tok:2122).
* Delimited identifier start: `"` and `` ` `` only (gen:31-33). `[` is **not** an identifier
  quote: it is `LBracket` (tok:1939), so `SELECT [x]` is an array literal (V).
* Whitespace tokens: space, tab, `\n`; `\r` and `\r\n` are one Newline token (tok:1294-1304);
  any other `char::is_whitespace()` (NBSP U+00A0, U+2028, U+3000...) is whitespace via the
  **last** arm (tok:2119-2121). U+200B is not whitespace.
* Custom operators: none (`is_custom_operator_part` false, dia:305), so `start_binop*` always
  returns the default token (tok:2150-2173). Geometric operators are off (dia:1815), so none
  of the `&<`, `<->`, `?|`, `@-@`, `##`-as-operator forms exist.

### 1.3 `next_token` arm order (first match wins; tok:1280-2126)

1. `.` immediately preceded (the previous raw token, whitespace included) by `Period`, and the
   char is ASCII-alphabetic: tokenize as identifier/keyword (Generic has
   `supports_literal_prefix_in_qualified_name`, gen:52, dia:339; tok:1288-1293). So after `a.`
   the letters `b r n q e u x` start a plain word, never a string literal.
2. ` `, `\t`, `\n`, `\r` whitespace (tok:1294-1304).
3. `b`/`B` (tok:1306-1344): next `'` -> byte string; next `"` -> double-quoted byte string
   (so `b"x"` is a **string**, not identifier `b` + quoted ident); otherwise a word.
4. `r`/`R` (tok:1346-1371): next `'` or `"` -> raw string (single/triple rules, 1.5); else word.
5. `n`/`N` (tok:1373-1402): next `'` -> national string; `nq'`/`NQ'` -> quote-delimited
   (gen:284); else word.
6. `q`/`Q` (tok:1403-1412): next `'` -> Oracle-style quote-delimited string; else word.
7. `e`/`E` (tok:1414-1429, gen:244): next `'` -> escaped string; else word.
8. `u`/`U` (tok:1431-1446, gen:48): `u&'` -> unicode string; else word (the `&` is not consumed).
9. `x`/`X` (tok:1449-1463): next `'` -> hex string (note: **with backslash escapes**, 1.5); else word.
10. `'` string (tok:1465-1483).
11. `"` string arm is unreachable (tok:1485-1487 requires not delimited/identifier start).
12. delimited identifier `"`/`` ` `` (tok:1507-1510).
13. digits and `.` (tok:1567-1717), see 1.6.
14. `( ) ,` (tok:1719-1721), then operators/punctuation (1.7).
15. `?` (tok:2106-2110), identifier start (tok:2113-2115), `$` (tok:2116), other whitespace
    (tok:2119), anything else `Token::Char` (tok:2122).

### 1.4 Words and keywords

* A word = start char + greedy identifier-part chars (tok:2355-2361). Case preserved.
* Keyword lookup: the word is ASCII-uppercased and binary-searched in `ALL_KEYWORDS`
  (tok:445-462); any word with a quote style is `NoKeyword`. Non-ASCII letters never match.
  The parser only ever compares `Word.keyword`, so quoted identifiers are never keywords.
* `tokenize_identifier_or_keyword` (tok:1254-1277) has a digits-and-dots special case that is
  unreachable for Generic words except via the `#x`/`@x` path (which always contains the
  `#`/`@`).
* A word's text can contain `@ $ #`: `a$b`, `a@b`, `a#b` are single identifiers (V).

### 1.5 String-like tokens

Plain single-quoted `'...'` (tok:1465-1483, 2528-2632):
* `''` inside is one `'` (tok:2569-2579; with `unescape=true` only one quote is kept).
* Backslash is **not** an escape: `supports_string_literal_backslash_escape` is false
  (dia:323; Generic doesn't override it). `'a\'` is a complete string; `'a\'b'` is a string
  `a\` followed by `b` then an unterminated `'` (V: error "Unterminated string literal").
* Newlines allowed. Error: `Unterminated string literal` located at the **opening quote**
  (tok:2534, 2631; V col 8 for `SELECT 'abc`).
* Triple-quoted strings are not enabled for `'` (dia:735).

Prefixed forms:
* `N'..'` same rules as plain (backslash not special), token `NationalStringLiteral` (tok:1376-1382).
* `B'..'` same rules, byte string (tok:1321-1322); `b".."` same with `"` as the quote char
  (tok:1335-1336).
* `X'..'` uses `backslash_escape = true` (tok:1454): a backslash escapes the next char, so
  `x'ab\'cd'` is one token (V: displays as `X'ab''cd'`). Escape map when `unescape` is on
  (tok:2602-2613): `\0`->NUL, `\a`->0x07, `\b`->0x08, `\f`->0x0C, `\n`, `\r`, `\t`, `\Z`->0x1A,
  any other char -> itself. A trailing lone backslash at EOF -> unterminated error.
* `R'..'` / `R".."` (tok:1346-1371) go through `tokenize_single_or_triple_quoted_string`
  **unconditionally** (tok:2399-2452): count up to 3 opening quote chars: 1 -> normal
  string (backslash literal, `''` collapses), 2 -> empty string, 3 -> triple-quoted ending at
  the next 3 consecutive quote chars with no escapes (tok:2543-2583). Error location for the
  unterminated case is after the opening quote(s) (V: `r'abc` -> column 10, `SELECT r'abc`).
* `E'..'` (tok:2385-2395, 2727-2872): `''` -> `'`; backslash sequences: `\b \f \n \r \t`,
  `\uXXXX` (exactly 4 hex, else error), `\UXXXXXXXX` (exactly 8), `\x` + 1-2 hex digits (no
  digit -> literal `x`), octal 1-3 digits, any other char -> itself. Any failure (bad hex,
  value that is NUL after masking `& 0xFF`, byte > 127, EOF) returns `None` ->
  `Unterminated encoded string literal` at the position of the `E` (V: `E'\xff'`, `E'\0'`,
  `E'\u00'` all error).
* `U&'..'` (tok:2875-2931): `''` -> `'`; `\\` -> `\`; `\+XXXXXX` 6 hex digits; `\XXXX` 4 hex.
  Errors (location = current position): `Invalid hex digit in escaped unicode string: <c>`,
  `Unexpected EOF while parsing hex digit in escaped unicode string.`,
  `Invalid unicode character: <hex>`, `Unterminated unicode encoded string literal` (tok:2905).
  No `UESCAPE`.
* `Q'..'`, `NQ'..'` (tok:2475-2525): char after the opening `'` is the delimiter `d`;
  space/tab/CR/LF/EOF there -> error `Invalid space, tab, newline, or EOF after 'q''`
  (prefix text varies, tok:2488-2494). Closing char is `]` `}` `>` `)` for `[ { < (` else `d`;
  the string ends at closing char immediately followed by `'`. Otherwise
  `Unterminated string literal` at the position of the first `'`.
* Dollar strings: see 1.8.

Quoted identifiers (tok:2364-2382, 2674-2695): `"..."` and `` `...` ``; a doubled closing
quote is one literal quote; **no other escapes**. Empty `""` is allowed. Error
`Expected close delimiter '"' before EOF.` (or `` ` ``) at the opening quote (tok:2369-2380).
Resulting word has `quote_style = Some('"' | '`')`.

### 1.6 Numbers (tok:1567-1717)

Entered on an ASCII digit or `.`. Underscores are **not** supported (dia:614), non-decimal
radix prefixes are off (dia:621), numeric-prefix identifiers off (dia:603), tuple access off
(dia:609). Algorithm:

1. If the first char is `.` and the next is `_`: if the previous non-whitespace token is a
   `Word` -> consume `.` and emit `Period` (this is `a._b`); otherwise error
   `Unexpected character '_'` (tok:1569-1579).
2. `s` = ASCII digits.
3. If `s == "0"` and next char is lowercase `x` (only lowercase): consume it, read ASCII hex
   digits (possibly none), emit `HexStringLiteral(digits)` (tok:1624-1628). So `0X1F` is
   `Number("0")` + word `X1F`; `0b101` is `0` + word `b101`; `0o7`, `1_000`, `1abc`, `1e`
   are number + word (parsed as implicit alias, 5.4) (V).
4. If next is `.`, consume it into `s` (even if followed by letters: `5.x` is `Number("5.")`
   + word `x`; `1._` is `Number("1.")` + word `_`).
5. Read fraction digits. If `s == "."` (no digits at all) -> emit `Period`.
6. Exponent: `e`/`E`, optional `+`/`-`, then at least one ASCII digit, else the `e` is not
   consumed (tok:1656-1687). `1e5e5` = `1e5` + word `e5`.
7. Optional single `L` suffix -> `Number(s, long=true)` (tok:1710-1716).
8. The token text is kept verbatim (no range check anywhere; `9999999999999999999999` is fine).
   `.5`, `5.`, `1.e3`, `007`, `1.5E+3` are all one Number token. `1.2.3` = `1.2` then `.3`.
   `a.5` = word `a` + Number `.5` (so `a.5` is **not** field access; V: error).

### 1.7 Operators and punctuation (exact longest-match per leading char)

Case order inside each leading char matters; later options apply only if earlier fail.

| Lead | Rules in order | Tokens |
|---|---|---|
| `-` (tok:1723-1760) | `--` -> comment; `->>`; `->`; `-` | LongArrow, Arrow, Minus |
| `/` (tok:1761-1782) | `/*` -> block comment; `//` (gen: `dialect_of!(DuckDb\|Generic)`, tok:1776) -> DuckIntDiv; `/` | Div |
| `+` `*` | | Plus, Mul |
| `%` (tok:1785-1794) | always `%` (`is_identifier_start('%')` false) | Mod |
| `\|` (tok:1795-1836) | `\|/` PGSquareRoot; `\|\|/` PGCubeRoot; `\|\|` StringConcat; `\|>` (pipe operator on, gen:84) VerticalBarRightAngleBracket; `\|` | Pipe |
| `=` (tok:1837-1844) | `=>` RArrow; `==` DoubleEq; `=` | Eq |
| `!` (tok:1845-1870) | `!=` Neq; `!!` DoubleExclamationMark; `!~*`; `!~~*`; `!~~`; `!~`; `!` (tilde-like ops on, gen:192) | ... ExclamationMark |
| `<` (tok:1871-1917) | `<=>` Spaceship; `<=` followed by `+`/`-` -> LtEq and the sign stays separate; `<=`; `<>` Neq; `<<`; `<+` -> Lt (plus separate); `<@` ArrowAt; `<` | |
| `>` (tok:1918-1928) | `>=`; `>>`; `>` | |
| `:` (tok:1929-1936) | `::` DoubleColon; `:=` Assignment; `:` Colon | |
| `;` `\` `[` `]` `{` `}` `(` `)` `,` | Semicolon, Backslash, LBracket, RBracket, LBrace, RBrace, LParen, RParen, Comma | |
| `&` (tok:1941-1967) | `&&` Overlap; `&` Ampersand | |
| `^` (tok:1968-1974) | `^@` CaretAt; `^` | Caret |
| `~` (tok:1992-2010) | `~*`; `~~*`; `~~`; `~` | |
| `#` (tok:2011-2033) | `#-` HashMinus; `#>>`; `#>`; `# ` (hash + space) Sharp; then **any other next char** (is_identifier_start('#') is true in Generic) -> a *word* starting with `#` + that char + following identifier parts (so `#1`, `#a`, `##`, `#(` are words, V); end of input -> Sharp | |
| `@` (tok:2034-2077) | `@>` AtArrow; `@?` AtQuestion; `@@` then (space or EOF -> AtAt, else word `@@<ch>...`); `@ ` AtSign; `@'`, `@"`, ``@` `` -> AtSign; any other next char -> word `@<ch>...` (so `@(`, `@-`, `@1`, `@x` are single words); EOF -> AtSign | |
| `?` (tok:2106-2110) | `?` + zero or more `char::is_numeric` -> `Placeholder("?<digits>")` | |
| `$` | see 1.8 | |
| `.` | see 1.6 | |

Consequences (V): `a ?| b`, `a ? b` fail (placeholder token); `a # b` tokenizes to `Sharp`
and then errors (no infix parser); `a @ b` errors; `a !! b` errors; `a ||/ b`, `|/ a` error.

### 1.8 `$` and placeholders (tok:2176-2279)

`supports_dollar_placeholder` is **false** for Generic (dia:1335) but `$digits` still works:
1. `$` consumed. If next is `$`: dollar-quoted string, body up to the next `$$`; EOF ->
   `Unterminated dollar-quoted string` at EOF location (tok:2183-2214). `$$` is never a placeholder here.
2. Else read the tag = chars `is_alphanumeric()` or `_` (Unicode alphanumeric!).
   If the next char is `$` (and not dollar-placeholder dialect): dollar-quoted with that tag
   (empty tag impossible here) ending at the first `$tag$`; EOF ->
   `Unterminated dollar-quoted, expected $` (tok:2237-2269). **Quirk:** `$1$` is the start of a
   dollar-quoted string with tag `1` (V: unterminated error), and `$1$x$1$` is a valid string.
3. Else `Placeholder("$" + tag)`; the tag may be empty (`SELECT $` is a valid placeholder, V).
`Value::Placeholder` also comes from `:name`/`@name` (par:13286-13302): see 5.12.

### 1.9 Comments (tok:1727-1747, 2346-2352, 2634-2672)

* `--` always starts a line comment (`requires_single_line_comment_whitespace` false, dia:1800):
  `a--b` is `a` + comment. Runs to `\n` exclusive; `\r` is **consumed** into the comment
  (only Postgres stops at `\r`, tok:2349).
* `#` is not a comment (dia:1457). `//` is not a comment (it is DuckIntDiv).
* `/* ... */` **nests** (gen:228, tok:2643-2648, 2649-2657). Unterminated:
  `Unexpected EOF while in a multi-line comment` at EOF location (tok:2665-2668).
* `/*! ... */` (MySQL hint): Generic enables hints (gen:232, tok:1088-1095, 1122-1171). The
  text after `!` with leading ASCII digits stripped is **tokenized and spliced into the token
  stream**; empty content -> nothing. (V: `SELECT 1 /*! hint */` = `SELECT 1 AS hint`;
  `SELECT /*! 1 + */ 2` = `SELECT 1 + 2`.) Tokens in the hint start at the comment's start
  position. `/*+ ... */` is just a comment.
* COPY ... FROM STDIN payload capture (gen:236) only triggers after a statement starting
  with COPY (tok:847-920); irrelevant for SELECT.

### 1.10 Token-level error messages (complete for Generic)

`Unterminated string literal` (opening quote; q-strings: first quote);
`Expected close delimiter '"' before EOF.` / `'`'`;
`Unterminated encoded string literal` (at `E`);
`Unterminated unicode encoded string literal`, `Invalid hex digit in escaped unicode string: <c>`,
`Unexpected EOF while parsing hex digit in escaped unicode string.`, `Invalid unicode character: <hex>`;
`Unterminated dollar-quoted string` / `Unterminated dollar-quoted, expected $`;
`Unexpected EOF while in a multi-line comment`;
`Invalid space, tab, newline, or EOF after '<prefix>''`;
`Unexpected character '_'`.

---------------------------------------------------------------------------------------------

## 2. Keywords, identifiers, aliases

### 2.1 The key fact: expression position has no reserved words

`parse_identifier` accepts **any** `Word` (keyword or not) and also `'...'` single-quoted
strings (as an identifier with quote `'`) (par:14744-14756). The expression prefix parser
tries special forms by keyword, and on failure (or when the keyword has no special form)
falls back to a plain identifier / function call (par:1938-1963, 1726-1781). The only words
that cannot fall back are `EXISTS`, `INTERVAL`, `STRUCT`, `TRIM` (`RESERVED_FOR_IDENTIFIER`,
kw:1356-1361, dia:1644-1646). So `SELECT a + from`, `WHERE select = 1`, `ORDER BY end`,
`t.from`, `t.select` all parse (V). The reserved lists below only restrict **bare aliases**,
**table names**, **trailing commas** and **empty-projection detection**.

### 2.2 Lists (kw:1238-1361; `is_column_alias` dia:1714, `is_table_alias` dia:1742, `is_table_factor` dia:1736)

* `RESERVED_FOR_COLUMN_ALIAS` (cannot be a bare select-item alias, kw:1309-1339):
  WITH EXPLAIN ANALYZE SELECT WHERE GROUP SORT HAVING ORDER TOP LATERAL VIEW LIMIT OFFSET
  FETCH UNION EXCEPT EXCLUDE INTERSECT MINUS CLUSTER DISTRIBUTE RETURNING VALUES FROM INTO END.
  (Not reserved: OVER FILTER WINDOW QUALIFY FOR SET PARTITION ROWS RANGE ASC DESC AT NOT TO ON
  USING THEN WHEN ELSE CASE CAST USER INTERVAL DATE... all become aliases: `a asc` = `a AS asc`.)
* `RESERVED_FOR_TABLE_ALIAS` (cannot be a bare table/derived-table/CTE-less alias, kw:1238-1305):
  WITH EXPLAIN ANALYZE SELECT WHERE GROUP SORT HAVING ORDER PIVOT UNPIVOT TOP LATERAL VIEW
  LIMIT OFFSET FETCH UNION EXCEPT INTERSECT MINUS ON JOIN INNER CROSS FULL LEFT RIGHT NATURAL
  USING CLUSTER DISTRIBUTE GLOBAL ANTI SEMI RETURNING OUTPUT ASOF MATCH_CONDITION OUTER SET
  QUALIFY WINDOW END FOR PARTITION ARRAY PREWHERE SETTINGS FORMAT START CONNECT MATCH_RECOGNIZE
  SAMPLE TABLESAMPLE FROM OPEN.
* `RESERVED_FOR_TABLE_FACTOR` (cannot start a table name, kw:1345-1351): INTO LIMIT HAVING
  WHERE ON. Other keywords are fine as table names (`FROM select, order, group` OK, V).
* All checks are bypassed after an explicit `AS`: `AS <any Word>` or `AS '<string>'` (par:14336-14347,
  `explicit || ...` dia:1721-1723, 1749-1751). After `AS` a non-word/non-string -> error
  `Expected: an identifier after AS, found: ...` (par:14366-14367).

### 2.3 Alias grammar (par:14327-14373, 14215-14246)

* Select item: `expr [AS] alias`. Without `AS` the next token is an alias if it is a Word whose
  keyword is **not** in COLUMN_ALIAS list (quoted words have NoKeyword so always allowed), or a
  single-quoted string (`supports_string_literal_column_alias` true, dia:1758). The alias
  `Ident` keeps its quote style (`'x y'`, `"X"`, `` `c` ``).
* `AS (a, b)` multi-column alias is accepted (gen:364, par:20415-20427).
* Table alias: same shape with the TABLE_ALIAS list, optional `(col [type], ...)` column list
  where each column is `identifier [data type]` (par:14225-14246, 14962-14974).
* Implicit-alias side effect: any token sequence `expr word` becomes an alias. Therefore
  `SELECT 1abc`, `SELECT 0b101`, `SELECT 1e`, `SELECT 1 /*! x */`, `SELECT a ISNULL`,
  `SELECT a NOTNULL`, `SELECT interval '1' DAY foo` all succeed with an alias (V).

### 2.4 Specific words

* `user`, `current_user`, `session_user`, `current_catalog`: parsed as a **function call
  without parentheses** (Generic, par:1593-1609). `SELECT user` is fine but
  `user()`/`user(1)` fail (V). `t.user` is a plain identifier. Use `"user"` as a column.
* `timestamp`, `date`, `time`, `text`, `int`, `json`, `uuid`, `bool`...: fine as columns
  (V), **unless** followed by a string literal or the data-type-specific suffixes: the prefix
  parser first tries "data type then literal" (par:1865-1898). `date 'x'`, `timestamp 'x'`,
  `int '1'`, `bool 'true'` are typed strings (V: `date 1` is also `TypedString` with value `1`
  because `parse_value` accepts numbers). `foo 'bar'` is an identifier + alias `'bar'`
  (custom type names need dialect consent, dia:2266, par:1869-1882).
* `value`, `name`, `type`, `key`, `first`, `last`, `count`, `year`...: ordinary identifiers (V).
* **`interval` is broken as a bare column.** The word starts an INTERVAL expression with no
  fallback (par:1865-1867, 1648). `SELECT interval FROM t` parses as `SELECT INTERVAL FROM
  AS t` (interval of the identifier `FROM`, alias `t`, V); `SELECT interval, 1` and
  `SELECT interval` and `WHERE interval > 1` error. `t.interval` and `"interval"` and
  `AS interval` are fine.
* **`end`** is allowed as an expression word (`SELECT end FROM t`, `WHERE end = 1`) but
  (1) never as a bare alias, and (2) at statement level the token `END` after a complete
  statement **terminates parsing and silently ignores everything after it** (par:557-565):
  `SELECT 1 end garbage ((( ;;` is accepted and equals `SELECT 1` (V). After a comma in the
  projection `end` is the trailing-comma terminator and the same rule fires
  (V: `SELECT a, end FROM t` = `SELECT a`). Applies only when a previous statement was
  parsed and no `;` was consumed (`expecting_statement_delimiter`).
* Keyword-named functions (V `SELECT <kw>(1)`): any word directly followed by `(` is a
  function call: `left`, `right`, `date_trunc`, `replace`, `if`, `values`, `select`, `array`,
  `map`, `case`, `cast`, `end`, `in`, `like`, `and`, `or`, `any`, `some`, `filter`, `over`,
  `default`, `set`, `date`, `timestamp`, `int`, `text`, `table`, `with`, `current_date(1)`...
  Special forms (EXTRACT, CAST, TRIM, ...) retry as ordinary calls when the special syntax
  fails (`CAST(a, INT)` is a call named CAST, V), except EXISTS/INTERVAL/STRUCT/TRIM.
  Exceptions: `NOT(1)` -> `NOT (1)` (unary NOT on a parenthesised expr); `ALL(1)`,
  `DISTINCT(1)`, `LIMIT(1)`, `WHERE(1)`: consumed by the select-level grammar (see 5.5; `SELECT limit(1)` = `SELECT LIMIT (1)`);
  `null(`, `true(`, `false(`, `user(`, `window(`, `from(`, `group(`, `order(` error;
  `exists(1)` (not followed by SELECT) errors.
* Special expression-start words (par:1579-1707): TRUE FALSE (boolean literals, dia:1538),
  NULL, CURRENT_CATALOG CURRENT_USER SESSION_USER USER, CURRENT_TIMESTAMP CURRENT_TIME
  CURRENT_DATE LOCALTIME LOCALTIMESTAMP (optional parentheses, par:2739-2755), CASE, CONVERT,
  TRY_CONVERT (gen:176), CAST, TRY_CAST, SAFE_CAST, EXISTS, EXTRACT, CEIL, FLOOR,
  POSITION (only when followed by `(`), SUBSTR/SUBSTRING, OVERLAY, TRIM, INTERVAL,
  `ARRAY[` / `ARRAY(`, NOT, STRUCT (gen:220), `MAP {`, `{` ODBC/dictionary, `[`.

---------------------------------------------------------------------------------------------

## 3. Expression parsing

### 3.1 Pratt loop (par:1464-1499)

`parse_expr = parse_subexpr(0)` (par:1438). `parse_subexpr(p)`:
1. recursion guard (par:1465);
2. `prefix = parse_prefix()`;
3. `expr = parse_compound_expr(prefix)`: consumes any number of `.field` / `[subscript]`
   postfix items (par:2128-2268), **regardless of precedence**;
4. optional **single** `COLLATE name` (par:1474-1479; only here, directly after the
   prefix/compound; `COLLATE` has precedence 0 so a later `a::int COLLATE c` or
   `a IS NULL COLLATE c` is an error, V; `1 + 2 COLLATE c` collates the `2`);
5. loop: `np = next precedence`; if `p >= np` stop; if next token is `.` stop; else
   `expr = parse_infix(expr, np)` (par:1482-1497). Hence everything is **left-associative**
   and the right operand of an operator with precedence `np` is `parse_subexpr(np)`.

### 3.2 Precedence table (`prec_value`, dia:1150-1176; token mapping dia:963-1116)

| Value | Precedence name | Tokens/keywords |
|---|---|---|
| 100 | Period | `.` (never reaches parse_infix; stops the loop) |
| 50 | DoubleColon | `::`, `^@` (CaretAt, dia:1093), `!` (no Generic infix impl -> error), `[` (infix `[` -> error "No infix parser", par:4320-4331; subscripts are consumed earlier by the compound parser) |
| 41 | AtTz | `AT TIME ZONE` (only if the next two words are TIME ZONE; otherwise 0) |
| 40 | MulDivModOp | `*` `/` `//` `%` `||` (string concat!) ; keyword `DIV` has prec but no Generic infix impl -> error |
| 30 | PlusMinus | `+` `-` |
| 24 | Xor | `XOR` |
| 23 | Ampersand | `&` |
| 22 | Caret | `^` `#`(Sharp, error) `<<` `>>` |
| 21 | Pipe / PgOther / Colon | `\|`, `&&`, `@` (AtSign, error) ; `->` `->>` `#>` `#>>` `@>` `<@` `#-` `@?` `@@` `?` custom ops ; `:` JSON path (0 if the token after `:` is a string or number) |
| 20 | Between / Eq | `IN`, `BETWEEN`, `OVERLAPS`, `OPERATOR(...)`, `NOT IN`, `NOT BETWEEN`, `=` `==` `!=` `<>` `<` `<=` `>` `>=` `<=>` `:=` `~` `~*` `!~` `!~*` `~~` `~~*` `!~~` `!~~*` |
| 19 | Like | `LIKE ILIKE RLIKE REGEXP SIMILAR MEMBER MATCH GLOB` and their `NOT` forms |
| 17 | Is | `IS`, and `NOT NULL` (when followed by NULL) |
| 15 | UnaryNot | operand precedence of prefix `NOT` |
| 10 | And | `AND` |
| 5 | Or | `OR` |
| 0 | unknown | everything else (ends the expression) |

Notes:
* `^@` (CaretAt) is in the DoubleColon row in `get_next_precedence` (dia:1093) and is a binary
  op `PGStartsWith` in parse_infix (par:3985); so it binds like `::` (V: `a ^@ b` ok).
  Corollary: `a + b ^@ c` = `a + (b ^@ c)`.
* `Mod` and `StringConcat` are in the MulDiv row (dia:1090), so `a || b + c` = `(a||b)+c`,
  `a || b * c` = `(a||b)*c` (V).
* `->`, `@>` etc. (21) bind **looser** than `+`/`-` and tighter than `=` (V: `a -> b + c` =
  `a -> (b + c)`, `a @> b = c` = `(a @> b) = c`).
* `XOR` (24) binds tighter than `AND` (V: `a XOR b AND c` = `(a XOR b) AND c`).
* Eq/Between are the same level, comparisons chain left: `a < b = c` = `(a<b)=c` (V).
* `GLOB`, `MATCH`, `DIV`, `NOTNULL` have precedence entries but no Generic infix: error / alias.
* `a ISNULL`, `a NOTNULL`: precedence 0 (dia:1019 guarded by `supports_notnull_operator`=false)
  -> alias (V).

### 3.3 `parse_infix` (par:3924-4332)

* Binary operators: `<=>`, `==`/`=`->Eq, `:=`, `!=`/`<>`->NotEq, `> >= < <= + - * % ||`
  (StringConcat), `|`, `^`->BitwiseXor, `&`, `/`, `//` (DuckIntegerDivide), `<<`/`>>` (gen:180),
  `&&` (PGOverlap), `^@`, `~` family, `-> ->> #> #>> @> <@ #- @? @@ ?`, `XOR`, `AND`, `OR`,
  `OVERLAPS`, `OPERATOR(a.b.c)`. Not binary in Generic: `#` (Sharp), `@`, `!`, `|>`, `\`, `||/`.
  Display always prints `<>` for `!=`, `=` for `==`.
* After any *comparison-capable* operator the keywords `ANY`/`ALL`/`SOME` may follow:
  `expr op ANY|ALL|SOME ( expr | subquery )`; allowed ops only `= > < >= <= <> ~ ~* !~ !~* ~~ ~~*
  !~~ !~~*` else error `Expected one of [=, >, <, =>, =<, !=, ...] as comparison operator`
  (par:4082-4121, V: `a + ANY(b)` error).
* `IS`: `NULL | NOT NULL | TRUE | NOT TRUE | FALSE | NOT FALSE | DISTINCT FROM e | NOT DISTINCT
  FROM e | UNKNOWN | NOT UNKNOWN | JSON ... | [form] NORMALIZED` (par:4148-4200). The `DISTINCT
  FROM` right operand is `parse_subexpr(17)` (the IS precedence), so
  `a IS DISTINCT FROM b AND c` = `(a IS DISTINCT FROM b) AND c`, `... FROM b + 1`, `... FROM b = c`
  includes `=` (V: `a IS DISTINCT FROM b = c` = `a DISTINCT FROM (b = c)`).
  `a IS NULL IS NULL` chains (V).
* `AT TIME ZONE rhs` rhs = `parse_subexpr(41)` (par:4202-4207): `a AT TIME ZONE b || c` =
  `(a AT TIME ZONE b) || c`; `a + b AT TIME ZONE 'x'` = `a + (b AT TIME ZONE 'x')` (V).
* `NOT IN / NOT BETWEEN / NOT LIKE / NOT ILIKE / NOT SIMILAR TO / NOT REGEXP|RLIKE / NOT NULL`
  (par:4214-4278): after `NOT`, `x NOT NULL` -> `IS NOT NULL`; anything else after NOT ->
  `Expected: IN or BETWEEN after NOT`. `NOT GLOB`/`NOT MATCH`/`NOT MEMBER` error.
* `LIKE`/`ILIKE [ANY] pattern [ESCAPE esc]`: `pattern = parse_subexpr(19)`, `esc = parse_subexpr(19)`
  (par:4246-4265, 4335-4343). Because 19 < 20, the pattern **absorbs `=`, comparisons,
  BETWEEN/IN and tighter**: `a LIKE b = c` = `a LIKE (b = c)`; `a LIKE b BETWEEN c AND d`
  = `a LIKE (b BETWEEN c AND d)`; but `a LIKE b IS NULL` = `(a LIKE b) IS NULL`, `a = b LIKE c` =
  `(a = b) LIKE c`, `a LIKE b LIKE c` left-chains (V). `SIMILAR TO`, `REGEXP`, `RLIKE` same shape.
* `MEMBER OF (expr)` (par:4282-4294).
* `COLLATE` in infix is unreachable (par:4298).
* `::` -> `Cast{DoubleColon}` with `parse_data_type()` (par:4308-4314).
* `:` JSON access `a:b.c[1]` (par:4321-4324, 4465-4504) when the token after `:` is not a
  string/number (dia:1096-1102). `a:b:c` nests. Not likely wanted; note only to reject/accept
  identically.
* Anything else -> `No infix parser for token <Debug>` at that token (par:4303-4306, 4326-4330).

### 3.4 `IN` (par:4507-4604)

After `[NOT] IN`:
1. `UNNEST ( expr )` -> Unnest target.
2. **Table form** (Generic `supports_in_table_expression`, gen:200): if the next token is a Word
   whose keyword is not in {INTO, LIMIT, HAVING, WHERE, ON} (`is_table_factor`), parse an object
   name and optional `( function args )`: `a IN t`, `a IN s.t`, `a IN f(1)`, `a IN select` all
   parse (V). Everything else (`a IN limit`, `a IN 1`) falls to step 3 and errors on `(`.
3. `( ... )`: first try `parse_query` then `)` -> subquery; else reset and parse a
   comma-separated **non-empty** expression list then `)` (par:4565-4603). `IN ()` and `IN (1,)`
   are errors (dia:540, no trailing comma); `IN ((SELECT 1), 2)` is a list (V); bare
   `IN 1` is an error (dia:546).
Display: `a IN (1, 2)`, `a NOT IN (SELECT 1)`, `a IN t`.

### 3.5 `BETWEEN` (par:4607-4632)

`low = parse_subexpr(20)`; then, because Generic enables `supports_comparison_in_between_low_bound`
(gen:204), if the next token is one of `= == != <> < <= > >= <=>` then **exactly one**
`parse_infix(low, 20)` is applied (so `low` can be `b = c`; `b = c = d` is an error: V);
then `AND` is required (`Expected: AND`); `high = parse_subexpr(20)` (stops before `=`, `AND`,
`LIKE`, `IS`...). V: `a BETWEEN 1 AND 2 AND c`, `a BETWEEN 1 AND 2 = true` =
`(a BETWEEN 1 AND 2) = true`; `a BETWEEN b IS NULL AND c` error; `a = b BETWEEN c AND d` =
`(a = b) BETWEEN c AND d`; `NOT a BETWEEN 1 AND 2` = `NOT (a BETWEEN ...)`.

### 3.6 Prefix operators and NOT

* Unary `-` / `+`: operand `parse_subexpr(40)` (par:1967-1979), so the operand includes
  `::`, `[ ]`, `AT TIME ZONE`, `.field`, but **not** `*`, `/`, `%`, `||`, `+`, `-`, `^`...
  V: `-a::int` = `-(a::int)`; `- a * b` = `(-a) * b`; `-a || b` = `(-a) || b`; `-a ^ b` = `(-a) ^ b`;
  `- a AT TIME ZONE 'x'` = `-(a AT TIME ZONE 'x')`; `a * - b`, `a - - b` fine.
  Display: `-a`, `+a`, `- -a` (a space only when the operand starts with an operator char,
  ast:2017-2025, 8244).
* `~` : operand `parse_subexpr(30)` (par:2008-2011), Display `~ a`.
* `NOT` (par:3385-3405): `NOT EXISTS (subquery)` -> negated Exists; else
  `Not(parse_subexpr(15))`. So `NOT a = b` = `NOT (a=b)`, `NOT a IS NULL` = `NOT (a IS NULL)`,
  `NOT a LIKE b`, `NOT a BETWEEN`, `NOT a::int` all negate the whole predicate; `NOT a AND b`
  = `(NOT a) AND b`; `NOT a OR b` = `(NOT a) OR b` (V). `a = NOT b` is valid.
  `!` is not a prefix operator (dia:1504).
* `SELECT DISTINCT(a)` is DISTINCT applied to the parenthesised expression (5.5), V.

### 3.7 Postfix `.` and `[ ]` (par:2128-2268, 4354-4438)

* `root(.field | [subscript])*` is parsed right after every prefix, so `a.b.c`, `a[1].b[2]`,
  `f(x).b`, `f(x)[1]`, `(a)[1]`, `1[1]`, `'x'[1]`, `ARRAY[1,2][1]`, `m['k']['j']` all work (V).
* After `.`: `*` -> stop and un-consume the `.` (so `t.*` is handled by the select-item
  parser; `(t).*`, `f(x).*` error, V); a single-quoted string -> identifier with quote `'`;
  a `$n` placeholder -> identifier; a Word not followed by `(` -> `parse_identifier` (any
  word incl. keywords); otherwise `parse_prefix` restricted to identifier/value/function
  results (par:2174-2234). `a.b.c.foo(1)` = qualified function name (par:2293-2323).
  Keyword-looking fields (`t.interval`, `t.end`, `t.select`) are plain identifiers (V).
* A `[` always opens a subscript here. Subscript = `[ expr ]` | slice `[lo:hi]`, `[:hi]`, `[lo:]`,
  `[:]`, `[lo:hi:stride]`. **Lower/upper bound = `parse_subexpr(21)`** (par:4360, 4389) so
  they stop at precedence <= 21: `=`, `AND`, `->`, `|`, `@>`, `:` all terminate the bound
  and then `]`/`:` is required (V: `a[x = 1]`, `a[x -> y]`, `a[b | c]`, `a[x AND y]` are
  errors; `a[b + c]`, `a[b ^ c]`, `a[b & c]`, `a[b || c]`, `a[(x = 1)]` fine). Stride is a full
  `parse_expr`. Empty `a[]` errors. Whitespace/newlines before `[` allowed (V).
* A `[` in **infix** position (after e.g. `x IS NULL`) is an error `No infix parser for token LBracket` (V).
* `ARRAY[ e, ... ]` and bare `[ e, ... ]`: `parse_comma_separated0` so empty is OK, no trailing
  comma (par:3258-3262); Display `ARRAY[1, 2]`, `[1, 2]`.

### 3.8 Parenthesised / tuple / subquery / EXISTS

* `(` followed by SELECT or WITH -> scalar subquery `Subquery(query)` (par:2449-2455, 22407-22410);
  `(VALUES ..)` and `(FROM t)` are **not** subqueries in expression position.
* Otherwise `( expr [, expr]* )`: one expr -> `Nested`, several -> `Tuple` (par:2085-2096).
  `()` is an error (V).
* `EXISTS ( query )` (par:3018-3026); `NOT EXISTS (...)`.
* `ROW(a, b)` is just a function named ROW; `(a, b)` is a tuple.

### 3.9 Literals and placeholders

* Value tokens accepted as prefix (par:2047-2067): Number, strings (single/double/triple),
  dollar-quoted, byte/raw strings, N/E/U&/Q/X/hex strings; typed forms `date '...'`.
* `TRUE`/`FALSE` (any case) -> boolean, `NULL`. Display: `true`, `false`, `NULL` (val:280, 297).
* Placeholders: `$1`, `$name`, `$` (token), `?`, `?12`, `:name` / `:1` (a `Colon` token followed
  **immediately** by an unquoted word or number token, no whitespace; par:13286-13302),
  `@name` is already a single word token (so it is an identifier expression `@name`, not a
  placeholder; V `SELECT @a` -> Display `@a`). `@ a` (AtSign then word) errors; `: a` errors.
  `:name` after an expression is JSON access (`a:b`), 3.3.
* `_utf8'x'`, `_foo 'x'`: word starting with `_` followed by string/hex literal -> prefixed
  literal (par:1737-1746); `_foo "x"` is just ident + alias (no `"` string tokens).
* String concatenation of adjacent literals is off (dia:763): `'a' 'b'` = `'a' AS 'b'`.

### 3.10 Recursion counting (so a depth limit of 50 triggers identically)

`RecursionCounter` starts at 50; `try_decrease` fails when the counter is already 0, i.e. on the
**51st simultaneously active guarded call** (par:96-124). A guard is held until the function
returns. Guarded functions (the only ones): `parse_statement` (par:645), `parse_subexpr`
(par:1465), `parse_interval` (par:3498), `parse_data_type_helper` (par:13572), `parse_query`
(par:15459), `parse_table_factor` (par:17395). Not guarded: `parse_prefix`, `parse_infix`,
`parse_function`, `parse_select`, `parse_query_body` (set-op recursion), `parse_cte`,
`parse_window_spec`, `parse_compound_expr`, `parse_in`, `parse_between`, `parse_case_expr`...
(the guarded callee they call is what counts).
Practical accounting (V by bisection):
* Baseline: statement (1) + the first query (1).
* Every `parse_subexpr` costs 1. `a + b + c + ...` left chains stay depth ~2 (loop, not
  recursion) (V: 200 terms fine). `a+(a+(a+...` costs 2 per level (paren expr + rhs subexpr).
* Every leaf **prefix** also calls `parse_data_type` speculatively before anything else
  (par:1865-1866) = +1 transient, so the leaf `1` costs subexpr(1) + data-type(1).
  V: `SELECT ((((1))))` fails when N >= 47 (46 parens OK); `f(f(...1))` N>=47 fails;
  `-` / `CAST(` / `[` / `a IN (` / `INTERVAL` / `ARRAY<` chains N>=47 fail; `a+(`/`a AND (` /
  `(SELECT (SELECT` / `EXISTS (SELECT` / `FROM (SELECT * FROM (` fail at N>=24 (2 per level:
  subexpr+query, or table_factor+query); `WITH a AS (WITH ...` N>=47; `((SELECT 1))` at statement
  level N>=47; `WHERE ((((a))))` N>=47 (V: 46 ok).
* `a::int::int...`, `a[1][1]...`, `x UNION y UNION ...` chains never recurse.
* **Gotcha:** `maybe_parse` propagates `RecursionLimitExceeded` (par:5399-5408) but the
  special-word fallback (par:1951-1962) catches the overflow raised *inside* a CASE/NOT/CAST/
  EXTRACT/CEIL/... arm and re-parses the word as a plain identifier, so a limit overflow can
  turn into a *different error or even success*: V: `SELECT` + `NOT `x47 + `a` = `... NOT AS a`
  (accepted!); with 48 NOTs it errors "found: a"; deep CASE nests error with "Expected: end of
  statement, found: CASE" rather than the recursion message. If you need byte-for-byte
  equivalence at the limit, emulate the fallback: after an overflow in a special-word arm
  (not EXISTS/INTERVAL/STRUCT/TRIM), retry the word as an unreserved prefix.
* `parse_prefix` also memoizes failed positions (par:1815-1828); that is a performance
  device that changes only error text.

---------------------------------------------------------------------------------------------

## 4. Types, INTERVAL, typed literals, CAST

### 4.1 INTERVAL (par:3497-3565, dia:1381-1417)

Entered from the prefix parser: either via the data-type route (word `INTERVAL` is a data type
-> `parse_interval`) or the reserved-word arm (par:1648). Note the data-type route first
consumes `INTERVAL` + optional fields + optional precision as a *type* (gen:280,
par:13823-13834, 14995-15071): `INTERVAL DAY TO SECOND`, `INTERVAL YEAR(3)` etc. are consumed as
type text, then `parse_interval` reads the value (V: `INTERVAL DAY '1'` = `INTERVAL '1'`, the DAY is
dropped).
`parse_interval`:
1. value = **`parse_prefix()`** (not `parse_expr`, `require_interval_qualifier` is false,
   dia:1376): one prefix item only, **no postfix and no infix**: `INTERVAL '1 hour'`,
   `INTERVAL 1 HOUR`, `INTERVAL x DAY`, `INTERVAL -1 HOUR`, `INTERVAL (1+1) HOUR` ok;
   `INTERVAL 1 + 1 HOUR` = `(INTERVAL 1) + 1 AS HOUR`; `INTERVAL x::int DAY` =
   `(INTERVAL x)::INT AS DAY` (V).
2. leading unit: only if the next token is a Word in this set (dia:1381-1417): YEAR(S) MONTH(S)
   WEEK(S) DAY(S) HOUR(S) MINUTE(S) SECOND(S) CENTURY DECADE DOW DOY EPOCH ISODOW ISOYEAR
   JULIAN MICROSECOND(S) MILLENIUM MILLENNIUM MILLISECOND(S) NANOSECOND(S) QUARTER TIMEZONE
   TIMEZONE_HOUR TIMEZONE_MINUTE; `WEEK` followed by `(` consumes `( ident )` in Generic
   (par:3317-3328). Otherwise no unit (`INTERVAL '1 hour'`; `INTERVAL '1' foo` leaves `foo` as alias).
3. If the unit is `SECOND`: optional `( p [, s] )` (par:3541). Otherwise optional `( p )`
   precision, then optional `TO <unit>` (any DateTimeField from the same parse routine,
   par:3309-3380) and, if that unit is SECOND, an optional `( s )` (par:3544-3555).
4. The `INTERVAL` value is also used by window bounds starting with a string (par:2797-2799).
Display (ast:560-598): `INTERVAL '1 hour'`, `INTERVAL '1' HOUR`, `INTERVAL 1 DAY`,
`INTERVAL '1' DAY TO SECOND`, `INTERVAL '1' SECOND (3)`, `INTERVAL '1.5' SECOND (3, 2)`.
Precedence side effect: `INTERVAL '1 day' > INTERVAL '1 hour'` and `now() - INTERVAL '1 hour'` parse
as expected (V).

### 4.2 Typed string literals (par:1865-1898)

`<datatype> <literal>` where the literal is any `parse_value` token (string, number, boolean,
NULL, placeholder, ...): `DATE '..'`, `TIME`, `TIMESTAMP [(p)] [WITH|WITHOUT TIME ZONE] '..'`,
`TIMESTAMPTZ`, `INT '1'`, `BOOL 'true'`, `TEXT`, `JSON`, `UUID`, `DECIMAL(10,2) '1'` (V). A data
type followed by `(` is **not** typed (`DATE('x')`, `INT(1)`, `timestamp(3)` are calls, V).
Unknown (custom) type names are never typed strings (dia:2266).
Display: `TIMESTAMP '2024-01-01'`, `DATE '..'`, `TIMESTAMP WITH TIME ZONE '..'`.

### 4.3 CAST family (par:2996-3015, 4308-4314)

`CAST(expr AS type [FORMAT 'x'])`, `TRY_CAST(..)`, `SAFE_CAST(..)`, and postfix `expr::type`
(`::` has precedence 50, left-assoc: `a::int::text`). `CAST(a INT)` / `CAST(a AS)` error;
`CAST(a, INT)` is a plain call (fallback). `CONVERT(expr, type [CHARACTER SET x])`,
`CONVERT(expr USING cs)`, `TRY_CONVERT` (gen:176). Display: `CAST(x AS BIGINT)`,
`TRY_CAST(x AS DOUBLE PRECISION)`, `x::BIGINT` (data type keywords upper-cased, source case
of the *type name* lost, custom names preserved, V).

### 4.4 Data type grammar (par:13556-14088, 14977-15233)

`parse_data_type` = first word decides; **any unknown word is a custom type**: an object name
`a.b.c` (identifiers/quoted) followed by optional `( modifiers )` (par:14044-14052,
15206-15233; modifiers = loop of Word | Number | 'string' | `,`, until `)`; `(,,)` and
`(a b 1 'x',,)` are accepted, V). So `CAST(a AS foo)`, `a::"My Type"`, `a::foo.bar(1, 2)` all parse.
Known keyword forms (each optional parts in brackets):
* BOOLEAN BOOL; FLOAT[(p[,s])] [UNSIGNED]; REAL; FLOAT4/8/32/64; DOUBLE [PRECISION] [(p[,s])]
  [UNSIGNED]; TINYINT/SMALLINT/MEDIUMINT/INT/INTEGER/BIGINT `[(n)] [UNSIGNED | SIGNED]`
  (a trailing SIGNED is swallowed, gen:272, V `BIGINT SIGNED` -> `BIGINT`); INT2/4/8 (+UNSIGNED),
  INT16/32/64/128/256, UINT*, HUGEINT, UBIGINT, USMALLINT, UTINYINT, UHUGEINT; `ZEROFILL` suffix
  on integer/decimal/float types (gen:276, par:14062).
* VARCHAR(n|MAX [CHARACTERS|OCTETS]) NVARCHAR CHAR/CHARACTER [VARYING | LARGE OBJECT] `[(n)]`
  CLOB BINARY VARBINARY BLOB BYTES BIT [VARYING] VARBIT STRING TEXT TINYTEXT MEDIUMTEXT LONGTEXT
  BYTEA UUID JSON JSONB REGCLASS, TEXT may have modifiers `TEXT(1)` -> custom TEXT.
* NUMERIC DECIMAL DEC BIGNUMERIC BIGDECIMAL with `[(p[, [-]s])]`.
* DATE DATE32 DATETIME[(p)] DATETIME64(p[,'tz']) TIMESTAMP[(p)][WITH|WITHOUT TIME ZONE]
  TIMESTAMPTZ TIMESTAMP_NTZ TIME[(p)][WITH|WITHOUT TIME ZONE] TIMETZ INTERVAL[fields][(p)].
* ENUM('a',..) SET('a',..), ARRAY<type> (the *only* ARRAY syntax: `a::ARRAY` errors,
  `ARRAY(INT)` errors), OBJECT(...), STRUCT<...> (gen:220), MAP(k, v) (gen:27), UNION(...),
  NULLABLE(t), LOWCARDINALITY(t), NESTED(...), TUPLE(...), TABLE[(cols)], SIGNED/UNSIGNED [INTEGER],
  TSVECTOR, TSQUERY, `ANY TYPE`.
* Suffixes applied to **every** type (par:14066-14086): any number of `[ [n] ]` (gen:248):
  `int[]`, `int[3]`, `int[][]`; then a single `ARRAY [ [n] ]` qualifier: `int ARRAY`, `int ARRAY[3]`.
  (V: all display as written, e.g. `INT[][]`, `INT ARRAY`, `ARRAY<INT>`.)
* Recursion: each nested type consumes one depth unit (par:13572).
Display (dt:535+): upper-case keywords (`INT`, `BIGINT`, `DOUBLE PRECISION`, `TIMESTAMP(3) WITH
TIME ZONE`, `NUMERIC(10,2)` without a space after the comma, `VARCHAR(5)`, `TEXT`, `INTERVAL DAY TO
SECOND(3)`), custom names as written.

---------------------------------------------------------------------------------------------

## 5. Statement / query grammar

### 5.1 Statements and delimiters (par:544-577, 644-800)

* `parse_statements`: skip any number of leading `;`; EOF ends; after a statement, if no `;` was
  consumed the next token must be EOF or `END` (otherwise `Expected: end of statement, found: ...`).
  `END` (any case, unquoted) ends parsing **silently** (see 2.4). Empty input / only
  comments / `;;;` -> zero statements (V). Multiple statements allowed with `;`.
* Statement start: `SELECT | WITH | VALUES | FROM` or `(` -> query (par:677-680, 795-798);
  `EXPLAIN | DESC | DESCRIBE`; plus many non-query statements we do not need (INSERT,
  CREATE, SET, SHOW, ...). `TABLE t` is not a statement start (only as a set-operation operand).

### 5.2 EXPLAIN (par:15383-15451, 2426-2447)

* Options: `EXPLAIN ( opt [value-expr], ... )` (gen:148; `opt` = any identifier, value = full
  expr; `()` empty is an error); else `QUERY PLAN`; else `ESTIMATE`; else `[ANALYZE] [VERBOSE]
  [FORMAT [=] TEXT|GRAPHVIZ|JSON|TREE]` in exactly that order (`VERBOSE ANALYZE` errors, V).
* Then `maybe_parse(parse_statement)` (par:15413): **all parse errors are swallowed** (except
  recursion), the cursor rewinds, and the fallback is `EXPLAIN [EXTENDED|FORMATTED] <object name>`
  (par:15427-15449). So `EXPLAIN select`, `EXPLAIN foo`, `EXPLAIN foo.bar` are *accepted*
  (as describing a table named `select`/`foo`), while `EXPLAIN SELECT 1 FROM` fails later with
  `Expected: end of statement` (V). A nested `EXPLAIN EXPLAIN ..` -> `Explain must be root of the plan`
  (par:15414-15416). `EXPLAIN (SELECT 1)` / `EXPLAIN ()` errors. `EXPLAIN` alone errors.
  `DESC`/`DESCRIBE` share the code.
* Display: `EXPLAIN ANALYZE SELECT 1`, `EXPLAIN FORMAT JSON ...`, `EXPLAIN (ANALYZE, VERBOSE) ...`.

### 5.3 Query (par:15458-15593)

```
query = [WITH [RECURSIVE] cte {, cte}]  query_body
        [ORDER BY ...] [limit clause] [SETTINGS k = e, ...] [FETCH ...]
        {FOR (XML|JSON ...| UPDATE|SHARE [OF name] [NOWAIT|SKIP LOCKED])}
        [limit clause again if none yet] [FORMAT (NULL|ident)] {|> pipe-op}
```
* After `WITH ... ` the body may be INSERT/UPDATE/DELETE/MERGE (not our subset).
* CTE (par:15933-16007): `name [(cols)] [AS] ( query )` with `AS` **optional** (gen:360):
  `WITH x (SELECT 1) SELECT ...`, `WITH x(a,b) (SELECT 1,2) ...` (V). `AS MATERIALIZED`
  is an error (dia:451). Column list items = `ident [type]`. CTE body is a full query.
* `WITH` inside a set-operation right operand (`... UNION WITH y AS ..`) errors (V).
* The pipe operator `|>` (gen:84; par:15573-15812) is accepted after any query: `SELECT 1 |> WHERE ..`
  (operators SELECT EXTEND SET DROP AS WHERE LIMIT AGGREGATE ORDER TABLESAMPLE RENAME UNION
  INTERSECT EXCEPT CALL PIVOT UNPIVOT JOIN INNER LEFT RIGHT FULL CROSS).
* `SETTINGS`, `FORMAT` (dia:2183, 2222) are ClickHouse leftovers still accepted (V).

### 5.4 Query body and set operations (par:16017-16124)

Body = `SELECT ...` | `FROM tbl [SELECT ...]` (from-first, gen:164) | `( query )` | `VALUES ...` | `TABLE name`
(VALUE (singular) only via `VALUE` keyword in body, gen:184: V: `VALUE (1)` as a *statement* is
rejected because statement start lacks VALUE, but `SELECT 1 UNION VALUE (1)` is accepted).
Set operators: `UNION`, `EXCEPT`, `MINUS` (precedence 10, left-assoc), `INTERSECT` (20); loop
`while next_prec > current` with right operand `parse_query_body(next_prec)` (par:16057-16081).
So `A UNION B INTERSECT C` = `A UNION (B INTERSECT C)`, `A INTERSECT B UNION C` =
`(A INTERSECT B) UNION C`, `A UNION B EXCEPT C UNION D` left-to-right (V via Display only; tree
shape follows the loop). Quantifier after the operator: `DISTINCT BY NAME | BY NAME | ALL [BY NAME] |
DISTINCT | (none)` (par:16098-16124). ORDER BY / LIMIT / FETCH apply to the **whole** set
expression; `SELECT 1 ORDER BY 1 UNION SELECT 2` errors; parenthesised operands may carry their
own ORDER BY/LIMIT (V).

### 5.5 SELECT (par:16127-16352)

Clause order is fixed: `[FROM-first] SELECT [hints] [ALL|DISTINCT [ON (e,..)]] [TOP n|(e) [PERCENT] [WITH TIES]]
projection [INTO ..] [FROM tables] [LATERAL VIEW ..] [PREWHERE e] [WHERE e] [CONNECT BY ..|START WITH ..]
[GROUP BY ..] [CLUSTER BY ..] [DISTRIBUTE BY ..] [SORT BY ..] [HAVING e] [WINDOW ..| QUALIFY e (either order)]`.
* `ALL DISTINCT` / `DISTINCT ALL` -> errors "Cannot specify ALL then DISTINCT" (par:5428-5441).
  `DISTINCT ON (a, b)` (the paren list is parsed as DISTINCT's ON clause).
* `TOP` comes **after** DISTINCT (par:16188); `SELECT TOP 5 a`.
* **Empty projection** (gen:224): if the first token after SELECT/DISTINCT/TOP is EOF, `;`, `)` or one of
  INTO FROM WHERE GROUP HAVING WINDOW ORDER LIMIT OFFSET FETCH FOR UNION INTERSECT EXCEPT,
  the projection is empty (par:16192-16197, 16355-16377). V: `SELECT`, `SELECT ;`, `SELECT FROM t`
  are valid; `SELECT limit(1)` = `SELECT LIMIT (1)` (empty projection + LIMIT clause), `SELECT where(1)` likewise;
  `SELECT group` errors ("end of statement, found: group").
* **Projection list** (par:5141-5155, 5222-5247) is the only list with trailing commas
  (gen:168): after a `,`, if the next token is a Word in RESERVED_FOR_COLUMN_ALIAS, or `)` `;`
  EOF `]` `}`, the list ends (the comma is dropped). So `SELECT a, FROM t`, `SELECT a, b, WHERE x`,
  `SELECT *,`; but also `SELECT 1, values`, `SELECT 1, top`, `SELECT 1, limit` end the list (V:
  `SELECT 1, values FROM t` -> error "end of statement, found: values"). Words like `over`,
  `window`, `rows` after a comma are columns. FROM/GROUP BY/ORDER BY/function args/IN lists/VALUES
  have **no** trailing comma (V).
* **Select item** (par:20359-20438): `[qualifier.]*` with options (below), else
  `expr [[AS] alias | AS (a, b)]`. A projection expression that is the bare word `from`
  (unquoted) is rejected `Expected an expression, found: from`. `SELECT a, FROM t`: see above.
  Wildcard forms: `*`, `t.*`, `a.b.*`, `'x'.*`, `(*)`; `(t).*`, `f(x).*` are errors.
  After a wildcard, **in this order**, optional: `ILIKE 'pat'`; `EXCLUDE col | (cols)`; `EXCEPT col | (cols)`
  (a bare identifier after EXCEPT is accepted: `SELECT * EXCEPT a`); `REPLACE (expr AS col, ..)`;
  `RENAME a AS b | (a AS b, ..)` (gen:108, 268, 288-296, par:20443-20489). Edge (V): `SELECT * EXCEPT SELECT 1` errors because `EXCEPT` right after `*` is taken as the
  wildcard option and `SELECT` as its identifier; `SELECT * FROM t EXCEPT SELECT * FROM u` is fine.
* **FROM** (par:5182-5214, 17172-17376): comma-separated table-with-joins (no trailing comma);
  Generic also accepts `a, b ON cond` / `USING (..)` after a comma-joined table (gen:188): V `FROM a, b ON 1=1`.
  Each item: factor + joins.
* Table factors (par:17394-17792):
  - `LATERAL ( query ) alias` | `LATERAL f(args) [WITH ORDINALITY] alias`;
  - `TABLE ( expr ) [alias]`;
  - `( ... )`: first try a derived table `( query ) [alias] [tablesample]`; else a nested join
    `( a JOIN b ... )` or, in Generic, **any parenthesised table factor** (gen:132): `FROM (a)`, `FROM ((a))`,
    `FROM (a) AS x` (alias after the parens moves onto the table) (V);
  - `VALUES (..),(..) [alias]` as a bare table factor when followed by `(` (gen:136);
  - `UNNEST(e, ..) [WITH ORDINALITY] [alias] [WITH OFFSET [alias]]`; `JSON_TABLE(`, `OPENJSON(`, `XMLTABLE(`;
  - otherwise an object name `a[.b...]` (each part any Word or `'str'`, `"quoted"`; first part's
    keyword must not be in RESERVED_FOR_TABLE_FACTOR) with optional `PARTITION (..)` (gen:332),
    optional `( table-function args )`, `WITH ORDINALITY`, alias, **`WITH ( expr, .. )` MSSQL hints**
    (`FROM t WITH (NOLOCK)`; a `WITH` not followed by `(` is left for the caller),
    `TABLESAMPLE|SAMPLE ..`, then `PIVOT(..)`/`UNPIVOT(..)` and `MATCH_RECOGNIZE(..)` suffixes.
  - Not table names: numbers (`FROM 1` errors), `$1`, `:x`, `?`, `[x]`; allowed: `'x'`, `"x"`, `` `x` ``,
    `@x` (word) (V).
* Joins (par:17181-17376): loop; an optional leading `GLOBAL` keyword is consumed before each join
  (and silently eaten if no join follows). Join forms: `CROSS JOIN|APPLY`, `OUTER APPLY`,
  `ASOF JOIN t MATCH_CONDITION (e) [ON|USING]`, ClickHouse `[INNER|LEFT] ARRAY JOIN`, and
  `[NATURAL] [INNER|LEFT [OUTER|SEMI|ANTI]|RIGHT [OUTER|SEMI|ANTI]|FULL [OUTER]|SEMI|ANTI|STRAIGHT_JOIN] JOIN`.
  Constraint (par:18694-18714): `NATURAL` -> none; else `ON expr` | `USING (qualified names) [AS alias]`
  | **nothing** (a join without ON/USING is accepted for every join type: `a JOIN b`, V).
  `CROSS JOIN b ON 1` and `NATURAL JOIN b ON 1` leave `ON` unconsumed -> error.
  Joins are left-assoc and flattened (gen: `supports_left_associative_joins_without_parens`, dia:502).
* **GROUP BY** (par:14376-14430): `GROUP BY ALL` or comma list where each item may be
  `ROLLUP(..) | CUBE(..) | GROUPING SETS ((..),..) | () | expr` (gen:64), followed by any number of
  `WITH ROLLUP|CUBE|TOTALS` (gen:68) and `GROUPING SETS (...)`.
* **HAVING / WHERE / QUALIFY / PREWHERE** take a full `parse_expr`.
* **WINDOW** (par:21858-21871): `WINDOW name AS ( spec ) | name AS other_name {, ...}` (gen:100).
* **ORDER BY** (par:14433-14457, 20645-20738): comma list of `expr [ASC|DESC] [NULLS FIRST|LAST]
  [WITH FILL [FROM e] [TO e] [STEP e]]`, optional `INTERPOLATE [(..)]` after the list. `ORDER BY ALL`
  is not special (dia:1835 false): `ALL` parses as an ordinary identifier expression (V: `ORDER BY ALL DESC` ok).
  `ASC DESC` together errors; `USING <op>` errors (dia:1843).
* **LIMIT/OFFSET** (par:14460-14510, 20825-20844): `[OFFSET e [ROW|ROWS]] [LIMIT (ALL|e) [, e2] [BY e,..]] [OFFSET e [ROW|ROWS]]`
  with at most one OFFSET. `LIMIT a, b` = limit b offset a (gen:156); `LIMIT ALL` -> no limit
  (the whole clause disappears if no offset; Display drops it); expressions are full `parse_expr`
  (`LIMIT 1 + 1`, `LIMIT -1`, `LIMIT $1` ok); `OFFSET 2 LIMIT 1` accepted; duplicates error;
  `LIMIT 1 ORDER BY a` errors (ORDER BY must come first).
  A second attempt to read LIMIT/OFFSET runs after FETCH/FOR (par:15557).
* **FETCH** (par:20847-20873): `FETCH [FIRST|NEXT] (ROW|ROWS | <literal value> [PERCENT] [ROW|ROWS]) [ONLY | WITH TIES]`;
  the quantity is a **literal only** (`parse_value`, so `FETCH FIRST 1+1 ROWS ONLY` errors; `$1` ok);
  `FETCH 3` alone is valid.
* **VALUES** (par:20964-20990): `VALUES [ROW] (e, ..) {, [ROW] (e, ..)}` rows must be non-empty
  and have no trailing comma; allowed as statement, body, subquery, bare table factor.
* **Named windows / OVER**: see 5.7.

### 5.6 Function calls (par:2613-2720, 20068-20322)

Name = `word` or `a.b.c` (compound qualifies). Call grammar after `(`:
`[ABSENT|NULL ON NULL] [RETURNING type]` (empty-list clauses), `)` for empty; else
`[ALL|DISTINCT] args [WHERE e] [IGNORE|RESPECT NULLS] [ORDER BY ..] [LIMIT e] [HAVING MIN|MAX e]
[SEPARATOR 'x'] [ON OVERFLOW ..] [json null/returning clauses] )`.
* Args = comma list (no trailing comma, no empty arg). `f(ORDER BY x)` allowed with empty args (gen:196).
  `f(DISTINCT)` errors. Each arg: `*` | `t.*` (with wildcard options) | `name => e` | `name := e` (gen:216)
  | `name VALUE e` | `e [AS alias]` (gen:372). `name = e` is a **comparison** expression, not named arg.
  Subquery as bare arg (`f(SELECT 1)`) errors; `f((SELECT 1))` fine.
* After `)`: another `( args )` -> ClickHouse parametric call `f(a)(b)` (par:2643-2648, V ok);
  `WITHIN GROUP (ORDER BY ..)`; `FILTER (WHERE e)`; null treatment `IGNORE|RESPECT NULLS`;
  `OVER (spec) | OVER name` (name = any identifier; `OVER` alone errors).
  **Quirk:** `FILTER` is consumed even when not followed by `(WHERE` (par:2660-2668): `count(*) filter`
  = `count(*)`; `count(*) FILTER (a)` -> error (V).
* `OVER (spec)` window spec (par:21902-21943): optional window name (any word except
  PARTITION ORDER ROWS RANGE GROUPS), `PARTITION BY e,..`, `ORDER BY ..`, frame
  `ROWS|RANGE|GROUPS [BETWEEN b AND b | b]` with bounds `CURRENT ROW | UNBOUNDED|<expr> PRECEDING|FOLLOWING`
  (a leading string literal bound is read as INTERVAL, par:2797). No `EXCLUDE` (error, V).
  `OVER ()` ok. Display: `OVER (PARTITION BY a ORDER BY b ROWS BETWEEN 1 PRECEDING AND UNBOUNDED FOLLOWING)`.
* `EXTRACT(field FROM e)` / `EXTRACT(field, e)` (gen:124-128): field = YEAR MONTH WEEK[(day)] DAY ... as
  par:3309-3380, **or any identifier or 'string'** (gen:116, 120): `EXTRACT(foo FROM ts)`; no `FROM`/`,` ->
  error "Expected 'FROM' or ','". Display `EXTRACT(EPOCH FROM ts)` (known fields upper-cased,
  custom as written).
* `SUBSTRING|SUBSTR(e [, a | FROM a] [FOR b | , b])` (par:3123-3152), commas flagged "special"; Display
  keeps `SUBSTRING(a, 1, 2)` vs `SUBSTRING(a FROM 1 FOR 2)`; `SUBSTR` stays `SUBSTR`; lone
  `FOR` w/o FROM allowed; `FOR .. FROM` errors.
* `POSITION(a IN b)` with `a = parse_subexpr(20)`; on failure it is an ordinary call (`POSITION(a, b)`, V).
* `TRIM([BOTH|LEADING|TRAILING] [chars FROM] e [, chars])` (par:3185-3237; comma form gen:356;
  `TRIM(FROM e, c)`): `TRIM()` errors; no fallback to ordinary call (TRIM is reserved for identifiers).
  Display: `TRIM(BOTH 'x' FROM a)`, `TRIM(a, 'x')`; `TRIM(both from a)` -> `TRIM(BOTH a)`.
* `OVERLAY(e PLACING e FROM e [FOR e])`; `CEIL|FLOOR(e [TO field | , number])`.
* `CASE [operand] WHEN e THEN e {WHEN ..} [ELSE e] END` (par:2879-2909); The special form fails for
  `CASE END`, the word falls back to the identifier `CASE`, and the trailing `END` then terminates the statement:
  V `SELECT CASE END` is accepted and equals `SELECT CASE` (see 2.4).
* `{ fn name(args) }`, `{ d 'x' | t 'x' | ts 'x' }` ODBC; `{ k: v, .. }` dictionary (gen:96); `MAP { k: v }`
  (gen:112); `STRUCT(..)`, `STRUCT<a INT>(..)`.

### 5.7 Misc parsing facts used by 5.x

* Statement-level subquery parentheses: `((SELECT 1))`, `(SELECT 1) ORDER BY 1` ok.
* `x BETWEEN`, `IN`, etc. handled in expressions (section 3).
* The `peek_sub_query` test (SELECT or WITH right after `(`) is used for expressions, `ANY/ALL (..)`.

---------------------------------------------------------------------------------------------

## 6. `Display` (what `Expr::to_string()` / `Statement::to_string()` print)

Non-alternate (`{}`) mode: single spaces, no newlines (SpaceOrNewline/Indent only break with `{:#}`).

* Identifiers (ast:398-411, val:600-610): value printed as written (case preserved), quoted
  identifiers re-quoted with their quote char and the quote doubled: `"a""b"`, `` `c``d` ``,
  alias strings stay `'str'`. `[x]` style never occurs for Generic words (Some('[') branch unused).
  Compound: parts joined with `.`.
* Function call (ast:8397-8431): `name(args)` where name is **as written** (`Count(*)`, `cOuNt(*)`
  -> `cOuNt(*)`; no space before `(`), `DISTINCT ` prefix when present, args joined with `, `,
  clauses space-separated; then ` WITHIN GROUP (ORDER BY ..)`, ` FILTER (WHERE ..)`, ` IGNORE NULLS`,
  ` OVER (...)` / ` OVER w`. `COUNT(DISTINCT X)`: the `DISTINCT` is normalised to upper case; `ALL` likewise.
  `count(*)`, `count(t.*)`. Time functions without parens print without parens (`current_timestamp`).
  `user` prints `user` as written.
* Special-form functions are re-spelled in upper case: `CAST(x AS BIGINT)`, `TRY_CAST(..)`,
  `EXTRACT(EPOCH FROM ts)`, `SUBSTRING(..)`, `POSITION('a' IN b)`, `TRIM(..)`, `OVERLAY(..)`,
  `CEIL/FLOOR(..)`, `UNNEST(..)` (even if source was lower case). `NOT(a)` -> `NOT (a)`.
* `x::INT`, `x::INT[]`, `x::VARCHAR(5)`, `x::NUMERIC(10,2)` (no space after comma), type keywords upper case.
* Operators: `a + b`, `a AND b`, `NOT a`, `-a`, `+a`, `~ a`, `a IS NULL`, `a IS NOT DISTINCT FROM b`,
  `a NOT BETWEEN 1 AND 2`, `a NOT IN (1, 2)`, `a LIKE 'x' ESCAPE '!'`, `a AT TIME ZONE 'UTC'`,
  `a COLLATE c`, `m['k']`, `a[1:2]`, `f(x).b`, `(a)` (Nested keeps its parens, and only explicit
  parens are printed: the printer does **not** add parentheses for precedence).
  `!=` and `<>` both print `<>`; `==` prints `=`.
* Literals (val:261-300): numbers verbatim (`1.50`, `1e3`, `007`, `1L`); strings re-escaped
  `'it''s'`; `E'..'` re-escaped with backslashes; `N'x'`, `X'1f'` (hex digits as written), `B'1'`,
  `R'..'`, `Q'[..]'` (q/Q normalised to `Q`), `U&'..'`; dollar strings `$$x$$` / `$tag$x$tag$`;
  `true`/`false` **lower case**; `NULL`; placeholders as written.
* `CASE WHEN a THEN b END` upper-case keywords, single spaces; `INTERVAL '1' HOUR` (4.1);
  `TIMESTAMP '..'`; `ARRAY[1, 2]`, `[1, 2]`, `(a, b)`, `ROW(a, b)` (a plain call).
* Aliases print with `AS` always (`a AS b`, `a AS "B"`, `a AS 'str'`); table aliases print without
  `AS` if written without (`a x`), with `AS` if explicit. Statement keywords are normalised to upper
  case (`SELECT`, `FROM`, `EXPLAIN`), the `LIMIT a, b` form is kept.
* Redundant things are normalised: `ISNULL` alias, `FETCH NEXT` -> `FETCH FIRST`, `FETCH 3` ->
  `FETCH FIRST 3 ROWS ONLY`, `EXPLAIN ... FORMAT = TEXT` -> `FORMAT=TEXT`, `a != b` -> `a <> b`.
* If our code derives output column names from Display, remember: case of identifiers/function
  names preserved; keywords inside special forms upper-cased; data types upper-cased; booleans
  lower-cased.

---------------------------------------------------------------------------------------------

## 7. Surprises worth a test each (all verified with the probe unless marked)

1. `END` after a complete statement stops parsing and ignores the rest: `SELECT 1 end garbage ((( ;;` OK.
2. `SELECT interval FROM t` -> `SELECT INTERVAL FROM AS t`; bare `interval` elsewhere errors.
3. `user`/`current_user` are parenless functions; `user()` fails.
4. `EXPLAIN select` / `EXPLAIN foo` are valid (table-name fallback); `EXPLAIN SELECT 1 FROM` is not.
5. `'a\'b'` is NOT an escape; but `x'ab\'cd'` and `E'..\'..'` are; `b"x"`/`r"x"` are strings;
   `r'''x'''` triple; `q'[..]'` Oracle strings; `U&'..'`.
6. `#`/`@` followed by any char start identifiers: `#1`, `@x`, `@(`, `@-`, `##` are words; `a # b`, `a @ b`
   error. `--` is always a comment (`a--b`); `/* */` nests; `/*! x */` is spliced in as code.
7. `$1$` starts a dollar-quoted string; `$` alone is a placeholder; `?`/`?1` placeholders.
8. Numbers: `1abc`, `0b101`, `0X1F`, `1e`, `1_000`, `5.x`, `1._` are number + implicit alias; `0x1F` is a hex
   string `X'1F'`; `a.5` fails; `1.2.3` fails.
9. Trailing comma in projection only; `SELECT 1, values`/`top`/`limit`/`end` after a comma terminate the list.
10. Any word is an expression word: `SELECT a + from`, `WHERE select = 1` parse. `SELECT where(1)`/`limit(1)` = empty projection + clause.
11. Unary minus binds tighter than `*` and `||` but looser than `::`/`AT TIME ZONE`/`[ ]`.
12. `||` has multiplication precedence; `->`/`@>`/`|` (21) are looser than `+` and tighter than `=`; `XOR` tighter than `AND`.
13. `LIKE`'s pattern swallows `=`/`BETWEEN`/`IN`: `a LIKE b = c` = `a LIKE (b = c)`; `a = b LIKE c` = `(a = b) LIKE c`.
14. `BETWEEN` low bound may contain one comparison (`b = c AND d`); `IS DISTINCT FROM` rhs includes `=`.
15. `COLLATE` only directly after a prefix (`a::int COLLATE c` errors); infix `[` errors; subscripts use precedence 21
    bounds (`a[x = 1]` errors).
16. `IN t`, `IN s.t`, `IN f(1)`, `IN select` valid; `IN ()` and `IN (1,)` invalid.
17. `INTERVAL` value is one prefix: `INTERVAL 1 + 1 HOUR` = `(INTERVAL 1) + 1 AS HOUR`; `INTERVAL '1' WEEK(MONDAY)`.
18. Data types: any unknown word is a custom type with free-form modifiers; `ARRAY` only as `ARRAY<T>`; `T[]`, `T ARRAY[n]`.
19. Joins without `ON`/`USING` are valid; `FROM a, b ON c`; `FROM (a)`; `FROM 'x'`; `FROM t WITH (hint)`.
20. `LIMIT a, b`, `LIMIT ALL`, `OFFSET before LIMIT`, `LIMIT .. BY e`, `FETCH 3`, `SETTINGS`, `FORMAT`,
    `|>` pipes, `FROM t SELECT ..` (from-first), `SELECT * EXCEPT/EXCLUDE/REPLACE/RENAME/ILIKE`, `GROUP BY ALL/ROLLUP/CUBE/GROUPING SETS`,
    `QUALIFY` are all accepted.
21. `WITH x (SELECT 1) ...` (no `AS`) valid; `AS MATERIALIZED` invalid.
22. Recursion limit: 51st active guarded call fails; leaf costs +1 (data-type probe); special-word fallback can turn an
    overflow into success/another error (e.g. `NOT`x47 `a`).
