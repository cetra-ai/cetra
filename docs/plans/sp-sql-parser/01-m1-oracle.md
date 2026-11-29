# Track SP, M1 — Oracle

M1 builds `tools/sql-oracle`: a test crate that records what today's SQL console and filter DSL answer for a corpus of texts, and replays the corpus against the current code in `just test`. It is written before any parser code, so that the record comes from the pipeline that still uses `sqlparser`. M1 also checks the design's tables of facts against that pipeline and corrects them.

**Prerequisites:** the design, [`00-design.md`](00-design.md), accepted. Branch `claude/own-sql-parser-175cd4`, worktree `.claude/worktrees/own-sql-parser-175cd4`.

**Read first:**
- `AGENTS.md` (rules, § Dependencies, § Tests).
- `00-design.md`: D-SP-2 (last paragraph), D-SP-9 (layer 1), § Accepted with no effect, § Accidents, Appendix A.
- `crates/query/src/lib.rs` and `crates/query/src/sql/mod.rs` (the public names used below).
- `crates/query/src/sql/logical.rs:106-270` (`LogicalPlan`), `crates/query/src/ir.rs:288-399` (`Expr`, the whole enum), `crates/column/src/types.rs:19-26, 229-257, 268-319` (`Interval`, `EventItem`, `LinkItem`, `ScalarValue`), `crates/query/src/exec/hash_agg.rs:404-473` (`AggFunc`, `AggExpr`), `crates/query/src/exec/sort_key.rs:16-24` (`SortKey`), `crates/query/src/exec/sort_window.rs:1582-1652` (`WindowFunc`, `FrameBound`, `WindowSpec`), `crates/query/src/exec/source.rs:17-115` (the scan hints).

## What it is, and what it is not

When M1 is done:
- `cargo nextest run -p cetra-sql-oracle` replays the curated corpus and a part of the generated set against today's pipeline and passes;
- `just sql-oracle-bless` rewrites the record, and `just sql-oracle-full` replays all 20,000 generated texts in release mode;
- every row of the design's fact tables has a corpus case, and the design is corrected where a row was wrong;
- the compile-time baseline of D-SP-10 is measured and written down.

Out of scope: any change under `crates/` (M2 and M3), `lower` and the differential test (M2), a `sqlparser` dependency of the oracle (M2), the parse-speed bench (M2).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D-SP-2 | The fact tables are checked row by row in M1; the pipeline wins over the document. |
| D-SP-9 | Layer 1: what is recorded, with which catalog, in which format, and the corpus's sources. |
| D-SP-10 | The compile-time baseline: `cargo build --timings`, cold, dev and test profiles, three runs, on `macbook-m4-vm`. |
| D-SP-12 | Haiku implements the phases and never guesses; the coordinator does the steps marked **Coordinator**. |
| A5, A6 | Forms accepted with no effect are kept if they bind; accidents are dropped. M1 finds out which bind. |

**Rule for every implementer (put in every brief).** Follow the phase exactly. Do not guess: if a step is unclear, contradicts the code, or cannot be done as written, stop and report the question; do not improvise. Do not touch a file outside the phase's **Edit** list; report a needed change elsewhere instead. Do not run the whole test suite: run only the commands of **Done when**. Commit once, with the phase's subject, when **Done when** passes. Report what was done, any deviation and why, and anything left undone or unverified.

## Versions

No new dependency. The crate uses `cetra-query`, `cetra-column`, `serde_json` (1.0, with `preserve_order`) and `thiserror`, all already in `[workspace.dependencies]`. It does not depend on `sqlparser` in M1: the one place that needs sqlparser's own tree (the `shape` cases of O2) reaches it through `cetra_query::text`, without naming a sqlparser type.

## Phases

```
O1 crate, catalog, outcome, dump ──► O2 corpus, replay, tools ──► O3 generator, hashes, recipes ──► O4 documents
                                              │
                                              └──► K1–K4 (Coordinator: corpus content) ──► K5 bless ──► K6 fact tables ──► K7 probes, K8 baseline
```

O1, O2 and O3 run in order: each needs the one before, and they share the crate. K1–K4 need O2; K5 needs O3 and K1–K4. O4 is the last step of the plan, after K8.

The check commands name the package (`-p cetra-sql-oracle`). That resolves features apart from the workspace build and compiles the crate's dependencies once more in the shared `target/`; it is accepted, because building every workspace test binary for each phase costs more.

| Phase | Files it touches |
|---|---|
| O1 | `Cargo.toml` (members), `Cargo.lock`, `tools/sql-oracle/Cargo.toml`, `tools/sql-oracle/src/{lib,catalog,fnv,outcome,dump}.rs` |
| O2 | `tools/sql-oracle/src/{lib,corpus,replay,tool}.rs`, `tools/sql-oracle/src/bin/sql-oracle-tool.rs`, `tools/sql-oracle/tests/replay.rs`, `tools/sql-oracle/corpus/seed.jsonl`, `tools/sql-oracle/golden/seed.golden` |
| O3 | `tools/sql-oracle/src/{lib,rng,generate}.rs`, `tools/sql-oracle/tests/generated.rs`, `tools/sql-oracle/golden/generated.hashes`, `justfile` |
| O4 | `AGENTS.md`, `docs/roadmap.md` |

---

### O1 — Crate, catalog, outcome, dump

**Goal:** a crate that turns one SQL text or one filter text into a complete, deterministic outcome string.

**Edit:** `Cargo.toml` (root: the `members` line only), `Cargo.lock` (only what `cargo` writes for the new package), `tools/sql-oracle/Cargo.toml` (new), `tools/sql-oracle/src/lib.rs`, `src/catalog.rs`, `src/fnv.rs`, `src/outcome.rs`, `src/dump.rs` (new).

**Steps**

1. Root `Cargo.toml`, line 3: add `"tools/sql-oracle"` to `members`, after `"tools/license"`.

2. `tools/sql-oracle/Cargo.toml`:

   ```toml
   [package]
   name = "cetra-sql-oracle"
   description = "Golden record of the SQL console and filter DSL (track SP); not shipped"
   version.workspace = true
   edition.workspace = true
   rust-version.workspace = true
   publish = false
   license.workspace = true

   [dependencies]
   cetra-column = { workspace = true }
   cetra-query = { workspace = true }
   serde_json = { workspace = true }
   thiserror = { workspace = true }

   [lints]
   workspace = true
   ```

   If `tools/capture/Cargo.toml` ends with a different `[lints]` form, copy that form instead and report it.

3. `src/lib.rs`: a crate doc comment (`//! Golden record of the SQL console and filter DSL (track SP, docs/plans/sp-sql-parser).`), `#![forbid(unsafe_code)]`, and `pub mod catalog; pub mod dump; pub mod fnv; pub mod outcome;`. Every public item of the crate has a one-line doc comment (the workspace warns on missing docs where a crate asks for it; write them regardless).

   `src/fnv.rs`, in full:

   ```rust
   //! FNV-1a, 64 bits: a hash that is the same on every Rust version.

   /// The FNV-1a hash of `bytes`.
   pub fn fnv1a64(bytes: &[u8]) -> u64 {
       let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
       for byte in bytes {
           hash ^= u64::from(*byte);
           hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
       }
       hash
   }
   ```

4. `src/catalog.rs`:

   ```rust
   /// The catalog every SQL case is planned against: the four views of `SqlCatalog::new(None, None)`
   /// plus the two server views, empty.
   pub fn oracle_catalog() -> SqlCatalog;

   /// The schema a filter on `view` is compiled against.
   pub fn filter_schema(view: FilterView) -> Arc<Schema>;

   /// The four filter views, in the order outcomes are written.
   pub const FILTER_VIEWS: [FilterView; 4] =
       [FilterView::Traces, FilterView::Spans, FilterView::Sessions, FilterView::Scores];

   pub fn view_name(view: FilterView) -> &'static str; // "traces" | "spans" | "sessions" | "scores"

   /// The schema of the `dataset_items` view, copied from `cetra-server`.
   pub fn dataset_items_schema() -> Arc<Schema>;
   /// The schema of the `experiment_items` view, copied from `cetra-server`.
   pub fn experiment_items_schema() -> Arc<Schema>;
   ```

   - `oracle_catalog`: `SqlCatalog::new(None, None)`, then `register_batch_source("dataset_items", …)` and `register_batch_source("experiment_items", …)`, each with `Arc::new(BatchSource::empty(schema))` (`cetra_query::exec::source::BatchSource`). `register_batch_source` and `Schema::try_new_arc` return a `Result` that cannot be an error here: call `.expect("…")` with a fixed message, and put `#[allow(clippy::expect_used)] // the schemas are constants; a failure is a bug in this file` on each of the three functions that does so (`oracle_catalog`, `dataset_items_schema`, `experiment_items_schema`).
   - `dataset_items` schema, in order (name, type, nullable): `dataset_id` Utf8 false; `dataset_name` Utf8 false; `dataset_version` I64 false; `item_id` Utf8 false; `input` Utf8 false; `expected_output` Utf8 true; `metadata` Utf8 false; `source_trace_id` Utf8 true; `source_span_id` Utf8 true; `created_at` `DataType::timestamp_utc()` false.
   - `experiment_items` schema: `experiment_id` Utf8 false; `experiment_name` Utf8 false; `dataset_id` Utf8 true; `dataset_version` I64 false; `dataset_item_id` Utf8 false; `repetition` I64 false; `trace_id` Utf8 true; `input` Utf8 false; `expected_output` Utf8 true; `output` Utf8 true; `error` Utf8 true; `latency_ns` I64 true; `created_at` `DataType::timestamp_utc()` false.
   - Both are copies of `crates/server/src/datasets/sql_views.rs:312-321, 357-369`. Say so in a comment. Build them with `Schema::try_new_arc(vec![Field::new(..), …])`.
   - `filter_schema`: `Traces` → `cetra_query::sql::traces_view_schema()`, `Spans` → `spans_view_schema()`, `Sessions` → `sessions_view_schema()`, `Scores` → `scores_view_schema()`.

5. `src/dump.rs`: complete text dumps of the plan types. `Debug` of `LogicalPlan`, `Expr`, `ScalarValue`, `IdLookupHint`, `SubstringHint`, `EventItem` and `LinkItem` hides values, so none of them may be used, directly or through a type that contains one.

   ```rust
   pub fn dump_plan(plan: &LogicalPlan) -> String;   // several lines, each ending with '\n'
   pub fn dump_expr(expr: &Expr) -> String;          // one line, no '\n'
   pub fn dump_scalar(value: &ScalarValue) -> String; // one line, no '\n'
   pub fn dump_schema(schema: &Schema) -> String;    // one line, no '\n'
   ```

   Rules that hold for every function of this file:
   - **R1, exhaustive.** Every `match` on `LogicalPlan`, `Expr`, `ScalarValue`, `AggFunc`, `WindowFunc` and `IdLookupHint` names every variant and binds every field by name. No `..`, no `_` arm, no `|` that drops a field. Every struct (`AggExpr`, `SortKey`, `WindowSpec`, `SubstringHint`, `EventItem`, `LinkItem`, `Interval`, `TimeRangeHint`) is destructured with all its fields and no `..`. A field added upstream must break the build of this file.
   - **R2, strings.** Every `String`, `&str` and `char` is written with `{:?}` (Rust's escaped form), so an outcome never holds a raw newline.
   - **R3, bytes.** `Vec<u8>`, `[u8; 8]` and `[u8; 16]` are written as lowercase hex, two digits per byte, with the prefix `x`.
   - **R4, floats.** An `f64` is written as `{:?}` followed by `#` and its `to_bits()` as 16 lowercase hex digits (`1.5#3ff8000000000000`).
   - **R5, numbers and lists.** An integer of any width is written with `{}`. A list is `[a, b, c]`; an empty one is `[]`. An `Option` is `none` or `some(…)`. A `bool` is `true` or `false`.
   - **R6, plain types.** `DataType`, `SqlViewKind`, `LogicalJoinKind`, `FrameBound`, `MapProjection`, `UnaryOp`, `BinaryOp`, `ScalarFn` and `CastMode` are written with `{:?}`: their `Debug` is derived and holds no value type. If the compiler shows that one of them contains an `Expr` or a `ScalarValue`, stop and report.
   - **R7, shape.** A value of an enum or struct is `(Name field=value field=value)`, with the fields in declaration order; a tuple variant uses `0=`, `1=`. Unit variants are `(Name)`.
   - **R8, tuples.** A Rust tuple (`(String, Expr)` of `group_by`, `(Expr, Expr)` of `when_then`, `(FrameBound, FrameBound)` of `frame`, `(String, Option<String>)` of `MapUtf8`, a map entry) is `<a, b>`, each part by the rules above.

   `dump_schema`: `[` + for each field `(Field name={name:?} type={data_type:?} nullable={bool})`, joined by `, ` + `]`. `Field` has three public fields (`crates/column/src/types.rs:149-167`); destructure it without `..`, and if it has more, dump them all and report it.

   `dump_scalar`: by R1–R7. `List { item_type, values }` dumps each value recursively. `MapUtf8` is a list of R8 tuples with the value as an `Option`. `Events` and `Links` dump every field of every item.

   `dump_expr`: by R1–R8, children dumped recursively in declaration order. A bound expression can be a chain of 512 operators, so the recursion must be cheap: the four public functions create one `String` and call private functions of the form `fn write_x(out: &mut String, x: &X)` that push into it (`use std::fmt::Write` and `write!(out, …)`, whose `Result` is ignored with `let _ =`, since writing to a `String` cannot fail); no private function returns a `String` or calls `format!` on a child.

   `dump_plan`: a node is one line: the indentation (two spaces per depth), then `(Variant field=value …)` with every field that is not a child plan, expressions through `dump_expr`, schemas through `dump_schema`, `AggExpr`, `SortKey`, `WindowSpec` and the hints by R1–R7; then a newline; then each child plan at depth + 1, in declaration order (`Join`: `left` then `right`; `Union`: `inputs` in order). The root is at depth 0, so its line starts with `(`. `BTreeMap<String, MapProjection>` is a list of R8 tuples in the map's order.

   One exception to "every field in full": `Scan.full_schema` is the view's whole raw schema (56 fields for `spans`), fixed by the catalog and repeated in every scan. Write it as `full_schema=#` + `format!("{:016x}", fnv1a64(dump_schema(full_schema).as_bytes()))` + `/` + the number of fields. Every other schema is written in full.

6. `src/outcome.rs`:

   ```rust
   /// What one SQL text gives today: `OK` and the optimised plan, or `ERR` and the error.
   pub fn sql_outcome(catalog: &SqlCatalog, text: &str, params: &serde_json::Map<String, serde_json::Value>) -> String;

   /// What one filter text gives today on each of the four views, in `FILTER_VIEWS` order.
   pub fn filter_outcome(text: &str) -> String;

   /// Runs `f` on a thread with a 2 MiB stack (a tokio worker's size) and returns its result,
   /// or `"PANIC\n"` when the thread panicked.
   pub fn on_worker_stack(f: impl FnOnce() -> String + Send + 'static) -> String;

   /// `ERR invalid <line>:<column> "<message>"\n`, with `-` for a missing position.
   pub fn invalid_line(error: &InvalidQuery) -> String;
   /// The `ERR …` line of any query error.
   pub fn err_line(error: &QueryError) -> String;
   ```

   - `sql_outcome` calls `cetra_query::sql::prepare_sql_plan(catalog, text, params)`.
     - `Ok(plan)`: `"OK\n"` + `"columns " + dump_schema(plan.schema()) + "\n"` + `dump_plan(&plan)`.
     - `Err(e)`: `err_line(&e)`.
   - `invalid_line(q)`: `"ERR invalid "` + (`"{line}:{column}"` or `"-"` when `q.position` is `None`) + `" "` + `format!("{:?}", q.message)` + `"\n"`.
   - `err_line(e)`: for `QueryError::Invalid(q)`: `invalid_line(q)`. For every other variant: `"ERR "` + the variant's name as written in `crates/query/src/error.rs` (`InvalidRequest`, `Failed`, `TooLarge`, `Cancelled`, `Busy`, `Internal`, `CorruptData`, `StorageIo`, `Column`, and any other the enum has: match exhaustively) + `" "` + `format!("{:?}", e.to_string())` + `"\n"`.
   - `filter_outcome`: for each view of `FILTER_VIEWS`: `"view " + view_name(view) + "\n"`, then `cetra_query::compile_filter(view, &filter_schema(view), text)`:
     - `Ok(c)`: `"OK\n"` + `"expr " + dump_expr(&c.expr) + "\n"` + `"schema " + …` where `…` is `#` + the FNV-1a hash (16 hex digits) of `dump_schema` of the view's base schema (`filter_schema(view)`) + `/` + its number of fields, then for each field of `planning_schema` after the base schema's fields (the score columns), a space and that field as `dump_schema` writes one field; the line ends with `"\n"`. (Added after O2: the base schema is 3 KB and the same for every filter of a view.) + `"references_environment " + bool + "\n"` + `"scores " + format!("{:?}", c.scores) + "\n"`. Destructure `CompiledFilter` with all its fields and no `..`; the `view` field is not written.
     - `Err(q)`: `invalid_line(&q)`.
   - `on_worker_stack`: `std::thread::Builder::new().stack_size(2 * 1024 * 1024).spawn(f)`; a spawn error is `.expect("spawn the worker thread")`, with `#[allow(clippy::expect_used)] // harness setup, not input-dependent` on the function; `join()` → the string, or `"PANIC\n"` on `Err`. Do not catch a stack overflow: it aborts the process, and that is a finding to report.

**Tests** (in the files they test)
- `catalog::tests::the_catalog_has_six_tables`: `registered_names()` is exactly `spans, traces, scores, sessions, dataset_items, experiment_items`.
- `catalog::tests::every_filter_view_has_a_schema`: each of the four schemas is non-empty and has a `start_time` or `created_at` column.
- `dump::tests::a_scalar_dump_shows_the_value`: `dump_scalar(&ScalarValue::Utf8("a\nb".into()))` contains `"a\\nb"`; `I64(42)` contains `42`; `F64(1.5)` contains `1.5#3ff8000000000000`; `Binary(vec![0, 255])` contains `x00ff`.
- `dump::tests::two_plans_that_differ_by_a_literal_dump_differently`: `sql_outcome` of `SELECT 1 FROM spans WHERE name = 'a'` and of the same with `'b'` differ, and each contains its letter in quotes.
- `dump::tests::a_plan_dump_has_one_line_per_node`: for `SELECT name FROM spans ORDER BY name LIMIT 5`, every line of the outcome after the `columns …` line is zero or more spaces followed by `(`, the first of them has no leading space, at least one has two, and no line is empty.
- `dump::tests::a_chain_of_512_operators_dumps_on_a_worker_stack`: the text `SELECT duration_ns` followed by ` + duration_ns` repeated 512 times, ` FROM spans` appended (a column, so the optimiser cannot fold the chain), through `on_worker_stack(|| sql_outcome(…))`, gives an outcome that starts with `OK` or `ERR` (not `PANIC`), and the test process is still alive.
- `dump::tests::a_scan_writes_its_full_schema_as_a_hash`: the outcome of `SELECT name FROM spans` contains `full_schema=#` followed by 16 hex digits and `/`.
- `dump::tests::nested_and_special_values_are_dumped`: `dump_scalar` of a `List` of two `Utf8` contains both strings; of `F64(f64::NAN)` contains `NaN#7ff8000000000000`; of `Null(DataType::I64)` contains `I64`.
- `fnv::tests::known_values`: `fnv1a64(b"")` is `0xcbf29ce484222325`; `fnv1a64(b"a")` is `0xaf63dc4c8601ec8c`.
- `outcome::tests::an_error_carries_its_position`: `sql_outcome` of `SELECT nope FROM spans` starts with `ERR invalid 1:8 ` and contains `unknown column`.
- `outcome::tests::a_non_select_is_refused`: `sql_outcome` of `DELETE FROM spans` is `ERR invalid 1:1 "only SELECT queries are allowed"\n`. If the real output differs, do not change the assertion to match: stop and report the real output.
- `outcome::tests::a_filter_has_four_views`: `filter_outcome("name = 'a'")` contains `view traces`, `view spans`, `view sessions`, `view scores` in that order.
- `outcome::tests::the_outcome_is_deterministic`: `sql_outcome` of `SELECT model, count(*) FROM spans GROUP BY model ORDER BY 2 DESC LIMIT 3` called twice gives the same string.
- `outcome::tests::a_panic_becomes_an_outcome`: `on_worker_stack(|| panic!("x"))` is `"PANIC\n"`.

**Done when**
- `cargo fmt --all -- --check`
- `cargo clippy -p cetra-sql-oracle --all-targets -- -D warnings`
- `cargo nextest run -p cetra-sql-oracle`

**Commit:** `Add the SQL oracle crate: catalog, outcomes and plan dumps`

---

### O2 — Corpus, replay and tools

**Goal:** corpus files, the test that replays them against the record, and the tool that prepares corpus files.

**Edit:** `tools/sql-oracle/src/lib.rs` (add modules); new files `src/corpus.rs`, `src/replay.rs`, `src/tool.rs`, `src/bin/sql-oracle-tool.rs`, `tests/replay.rs`, `corpus/seed.jsonl`, `golden/seed.golden`.

**Contracts**

*A corpus file* is `tools/sql-oracle/corpus/<stem>.jsonl`: UTF-8, one JSON object per line, no blank line.

```json
{"id":"ui-cost-per-model","kind":"sql","text":"SELECT 1","params":{}}
{"id":"docs-filter-3","kind":"filter","text":"status = 'error'"}
```

- `id`: non-empty, of `[a-z0-9-]`, unique in its file.
- `kind`: `"sql"`, `"filter"` or `"shape"`. A `shape` case is one expression whose outcome is the tree sqlparser builds for it (used for the design's precedence rows; M3 deletes these cases with `cetra_query::text::parser`).
- `text`: any string.
- `params`: an object; required for `sql` (may be `{}`), forbidden for the other kinds.
- `note`: an optional string, kept by every tool and not part of the outcome.

*A golden file* is `tools/sql-oracle/golden/<stem>.golden`, for the corpus file of the same stem. For each case, in the corpus file's order: a line `== <id>`, then the outcome (`sql_outcome`, `filter_outcome` or `shape_outcome`), which ends with a newline. No outcome line can start with `== `: outcome lines start with `OK`, `ERR`, `PANIC`, `columns`, `view`, `expr`, `schema`, `references_environment`, `scores`, `tree`, or zero or more spaces and `(`.

```rust
// corpus.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind { Sql, Filter, Shape }
#[derive(Clone, PartialEq)]
pub struct Case { pub id: String, pub kind: Kind, pub text: String,
                  pub params: serde_json::Map<String, serde_json::Value>, // empty unless Sql
                  pub note: Option<String> }
#[derive(Debug, thiserror::Error)]
pub enum CorpusError {
    #[error("{}: {message}", path.display())]
    Io { path: PathBuf, message: String },
    #[error("{}:{line}: {message}", path.display())]
    Line { path: PathBuf, line: usize, message: String },
}
pub fn read_corpus(path: &Path) -> Result<Vec<Case>, CorpusError>;
pub fn write_corpus(path: &Path, cases: &[Case]) -> Result<(), CorpusError>;
pub fn corpus_dir() -> PathBuf;  // Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus")
pub fn golden_dir() -> PathBuf;  // …join("golden")

// replay.rs
pub fn case_outcome(case: &Case) -> String;      // on_worker_stack(sql_outcome | filter_outcome | shape_outcome)
pub fn shape_outcome(text: &str) -> String;
pub fn render_golden(cases: &[Case]) -> String;  // the golden file's full text
pub fn first_difference(expected: &str, actual: &str) -> Option<String>;

// tool.rs — the three subcommands of the binary, as library functions
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error(transparent)]
    Corpus(#[from] CorpusError),
    #[error("{}: {message}", path.display())]
    Io { path: PathBuf, message: String },
    #[error("{0}")]
    Input(String),   // a malformed line of an import-lines input: "<path>:<line>: <what>"
}
pub fn import_dir(dir: &Path, kind: Kind, strip_first_byte: bool, id_prefix: &str, out: &Path) -> Result<(), ToolError>;
pub fn import_lines(input: &Path, id_prefix: &str, out: &Path) -> Result<(), ToolError>;
pub fn fill_params(file: &Path) -> Result<(), ToolError>;

// replay.rs, continued
/// Replays every corpus file of `corpus` against `golden`, or rewrites the golden files when `bless`.
/// Returns the failures, one message each; empty means success.
pub fn compare_dir(corpus: &Path, golden: &Path, bless: bool) -> Vec<String>;
```

`Case` gets a hand-written `Debug` that prints `id`, `kind` and the length of `text`, not the text. `lib.rs` gains `pub mod corpus; pub mod replay; pub mod tool;`.

**Steps**

1. `corpus.rs`:
   - `read_corpus`: read the file; for each line of `str::lines()` (1-based `line`), parse with `serde_json::from_str::<serde_json::Value>`; check it is an object with exactly the keys allowed above; build the `Case`. The checks run in this order, and the first one that fails gives the `Line` message:
     1. `blank line`: the line is empty or only whitespace;
     2. `not a JSON object`: it does not parse as JSON, or it is not an object;
     3. `unknown key "<k>"`: for the first key, in the line's own order, that is not `id`, `kind`, `text`, `params` or `note`;
     4. `missing "<k>"`: for `id`, then `kind`, then `text`;
     5. `"<k>" must be a string`: for `id`, then `kind`, then `text`;
     6. `"id" must match [a-z0-9-]+`;
     7. `duplicate id "<id>"`;
     8. `"kind" must be "sql", "filter" or "shape"`;
     9. `a sql case needs "params"`, then `only a sql case may have "params"`, then `"params" must be an object`;
     10. `"note" must be a string`.
     
     A file that cannot be read is `Io` with the system's error text.
   - `write_corpus`: one line per case; keys in the order `id`, `kind`, `text`, `params` (only for `Sql`), `note` (only when `Some`); built with `serde_json::Map` so the order is kept; `\n` after every line.
2. `replay.rs`:
   - `case_outcome`: builds `oracle_catalog()` inside the worker closure for `Sql` (the catalog is cheap); clones what the closure needs. It runs the closure on a 64 MiB stack (`outcome::on_replay_stack`, `REPLAY_STACK_BYTES`), not on a 2 MiB one: K5 found that today's pipeline overflows 2 MiB in a debug build on valid statements (24 chained `INTERSECT`s), and the record must hold their outcome. `on_worker_stack` (2 MiB) stays for the test that proves the dump fits a worker's stack.
   - `shape_outcome`: `cetra_query::text::tokenize(text, &cetra_query::SQL_LIMITS, cetra_query::TextKind::Sql)`; on `Err(q)` the `ERR invalid …` line of O1. Otherwise `let mut parser = cetra_query::text::parser(tokens);`, `parser.parse_expr()`: on `Err(e)`, the `ERR invalid …` line built from `cetra_query::text::parse_failure(e, &parser, text)`; on `Ok(expr)`, call `cetra_query::text::expect_end(&mut parser, text)`: `Err(q)` → its `ERR invalid …` line; `Ok(())` → `"OK\n" + "tree " + format!("{expr:?}") + "\n"`. Do not add `sqlparser` to `Cargo.toml` and do not name a sqlparser type: the three calls need none. (`Debug` of sqlparser's tree prints literals; a `shape` case is corpus text, not user payload.)
   - `render_golden`: compute `case_outcome` of every case on `std::thread::available_parallelism().map_or(1, std::num::NonZero::get)` threads (`std::thread::scope`, the cases split into contiguous chunks of `max(1, len.div_ceil(threads))` cases, results put back in corpus order; no case gives an empty string; a worker's `join()` that returns `Err(payload)` is passed to `std::panic::resume_unwind(payload)`), then for each case `"== " + id + "\n" + outcome`. The result does not depend on the number of threads.
   - `first_difference`: return `None` when the texts are equal. Otherwise split both into blocks at lines that start with `== ` and compare the blocks by position (first with first, …). For the first position where the blocks differ or one side has none, return `Some` of this message: `case <id>` (the id of the expected block, or of the actual one when the expected side has none), then ` is missing from the record` or ` is missing from the corpus` when one side has no block; else `, line <n>` where `n` is the 1-based number of the first differing line inside the block, the `== ` line being line 1; then a newline, `--- expected` on its own line, the differing line with the two lines before and after it from the expected block, one per line, `--- actual` on its own line, and the same from the actual block. A shown line longer than 400 characters is cut to the 400 characters that start 100 characters before its first differing character (at the line's start when that is less than 100 characters in, for the context lines, and when the other side is `<no line>`). When one block is shorter, its missing lines are shown as `<no line>`.
   - `compare_dir`: (1) list `corpus` for `*.jsonl`, sorted by file name; none → one failure `no corpus file`; (2) for each: `read_corpus` (an error is a failure with its text), `render_golden`; (3) when `bless`: create `golden` with `std::fs::create_dir_all` and write the text to `golden/<stem>.golden` (an error of either is a failure with `<path>: <system error text>`); otherwise read that file (missing → the failure `no golden file for <stem>; run just sql-oracle-bless`) and add the message of `first_difference(&golden_text, &rendered)` (the record is "expected", the current output "actual"), prefixed by `<stem>: `, if any; (4) in both modes, a `*.golden` in `golden` whose stem has no corpus file is the failure `<stem>.golden has no corpus file`. Step (4) runs even when step (1) found no corpus file; a `golden` directory that does not exist has no golden files. Any directory or file that exists but cannot be read is the failure `<path>: <system error text>`.
3. `tests/replay.rs`, one test `the_curated_corpus_matches_the_golden_record`: call `compare_dir(&corpus_dir(), &golden_dir(), bless)` with `bless` true when the environment variable `CETRA_SQL_ORACLE_BLESS` is `1`; if the result is not empty, `panic!` with the messages joined by a blank line. The messages may contain corpus text: the corpus is test data in the repository, not user payload.
4. `src/tool.rs` holds the three functions; `src/bin/sql-oracle-tool.rs` only parses `std::env::args` by hand and calls them. A wrong usage or an `Err` writes one line to stderr with `eprintln!` (put `#[allow(clippy::print_stderr)] // a command-line tool` on `main`) and exits with code 2.
   - `import-dir <dir> <sql|filter|shape> <strip|keep> <id-prefix> <out.jsonl>`: for every regular file of `<dir>`, sorted by file name: read its bytes; with `strip`, drop the first byte (the `filter_dsl` fuzz target's view selector) and skip the file if it is then empty; convert with `String::from_utf8_lossy`; make a case with id `<id-prefix>-<n>` (`n` counts the cases made, from 1; a skipped file takes no number), `params` `{}` for `sql`, no note. A directory or file that cannot be read is `ToolError::Io`. Write with `write_corpus`.
   - `import-lines <in.jsonl> <id-prefix> <out.jsonl>`: the input has one JSON object per line with `kind` (`"sql"` or `"filter"`) and `text` only. Keep the first occurrence of each `(kind, text)` pair, in input order; ids `<id-prefix>-<n>`; `params` `{}` for `sql`. Blank lines are skipped. A line that is not a JSON object with exactly the two keys `kind` (`"sql"` or `"filter"`) and `text` (a string) is `ToolError::Input("<path>:<line>: expected {\"kind\": \"sql\"|\"filter\", \"text\": …}")`. Write with `write_corpus`.
   - `fill-params <file.jsonl>`: for every `sql` case whose `params` is empty (notes are kept, by `write_corpus`): `cetra_query::text::tokenize(&text, &cetra_query::SQL_LIMITS, cetra_query::TextKind::Sql)`, then `cetra_query::sql::bind_placeholders(tokens)`; if either fails, leave the case as it is; otherwise set `params[name]` for each placeholder by its `kind`: `String` → `"llm"`, `Int` → `1`, `Float` → `0.5`, `Bool` → `true`, `Timestamp` → `"2026-01-01T00:00:00Z"`. Rewrite the file with `write_corpus`.
5. `corpus/seed.jsonl`, exactly these seven lines:

   ```json
   {"id":"select-one","kind":"sql","text":"SELECT 1","params":{}}
   {"id":"count-by-model","kind":"sql","text":"SELECT model, count(*) FROM spans GROUP BY model ORDER BY 2 DESC LIMIT 3","params":{}}
   {"id":"param-string","kind":"sql","text":"SELECT name FROM spans WHERE model = {m:String}","params":{"m":"llm"}}
   {"id":"unknown-column","kind":"sql","text":"SELECT nope FROM spans","params":{}}
   {"id":"filter-status","kind":"filter","text":"status = 'error' AND duration_ns > 5e9"}
   {"id":"filter-unknown","kind":"filter","text":"nme = 'a'"}
   {"id":"shape-precedence","kind":"shape","text":"1 + 2 * 3","note":"D-SP-5: * binds tighter than +"}
   ```

6. Create `golden/seed.golden` by running `CETRA_SQL_ORACLE_BLESS=1 cargo nextest run -p cetra-sql-oracle --test replay`, then run the test again without the variable. Read the golden file: `select-one` and `count-by-model` must be `OK`, `param-string` must be `OK` and its dump must contain `"llm"`, `unknown-column` must be `ERR invalid 1:8`, `filter-status` must be `OK` on at least one view, `filter-unknown` must be `ERR` on all four, `shape-precedence` must be `OK` with a `tree` line. If one is not, stop and report the file's content for that case.

**Tests**
- `corpus::tests::a_file_round_trips`: `write_corpus` then `read_corpus` of three cases (one with a text holding `"`, `\n`, `\0` and a non-ASCII character) gives equal cases; use a temporary file as described under `tool::tests` below.
- `corpus::tests::each_malformed_line_has_its_message`: one input per error message of step 1, asserting the message and the line number.
- `replay::tests::a_difference_names_the_case`: `first_difference("== a\nOK\n== b\nOK\n", "== a\nOK\n== b\nERR x\n")` is `Some` and contains `b`, `OK` and `ERR x`; equal texts give `None`; a case missing on one side is reported.
- `replay::tests::the_golden_text_has_one_block_per_case`: `render_golden` of two seed cases has two lines that start with `== `.
- `tool::tests` (in `src/tool.rs`; every test of this phase that needs a file or directory makes it under `std::env::temp_dir()` with a name built from the process id and the test's own name, and removes it at the end): `import_dir_strips_the_first_byte_when_asked` (and keeps it with `keep`), `import_lines_removes_duplicates_and_keeps_order`, `fill_params_gives_each_kind_its_default` (a case `SELECT {a:Int}, {b:String}, {c:Float}, {d:Bool}, {e:Timestamp}` gets the five values; a case with a text that does not tokenize is unchanged; a case with a note keeps its note; a case whose `params` is not empty is unchanged).
- `replay::tests::a_shape_shows_the_grouping`: `shape_outcome("1 + 2 * 3")` starts with `OK\ntree ` and its text has `Multiply` after `Plus`; `shape_outcome("1 +")` starts with `ERR invalid`.
- `replay::tests::the_golden_text_does_not_depend_on_the_thread_count`: `render_golden` of the seven seed cases equals the concatenation of `"== id\n" + case_outcome(case)` computed one by one.
- `replay::tests::a_difference_shows_the_line`: two blocks of 30 lines that differ on line 20 give a message that contains `line 20` and that line from both sides.
- `tests/replay.rs::the_curated_corpus_matches_the_golden_record` passes.
- `replay::tests` for `compare_dir`, on temporary directories as described under `tool::tests`: `a_missing_golden_file_is_a_failure`, `a_golden_file_without_a_corpus_is_a_failure`, `a_changed_outcome_is_a_failure_that_names_the_case`, `bless_writes_the_file`.

**Done when**
- `cargo fmt --all -- --check`
- `cargo clippy -p cetra-sql-oracle --all-targets -- -D warnings`
- `cargo nextest run -p cetra-sql-oracle`
- After the commit, running the tests again leaves `git status --short` empty (the replay does not rewrite the golden file).

**Commit:** `Replay a corpus against the golden record in the SQL oracle`

---

### O3 — Generator, hashes and recipes

**Goal:** 20,000 generated SQL and filter texts, each recorded as one hash, replayed in part by `just test` and in full by a recipe.

**Edit:** `tools/sql-oracle/src/lib.rs` (add modules), `src/rng.rs`, `src/generate.rs`, `tests/generated.rs`, `golden/generated.hashes` (new), `justfile`.

**Contracts**

```rust
// rng.rs — SplitMix64
pub struct Rng(u64);
impl Rng {
    pub fn new(seed: u64) -> Self { Self(seed) }
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// A number in `0..n`. `n` must not be 0.
    pub fn below(&mut self, n: u64) -> u64 { self.next_u64() % n }
    /// True with probability `num / den`.
    pub fn chance(&mut self, num: u64, den: u64) -> bool { self.below(den) < num }
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T { &items[self.below(items.len() as u64) as usize] }
}

// generate.rs
pub const GENERATED_TOTAL: usize = 20_000;
pub const GENERATOR_SEED: u64 = 0x5350_5f4d_315f_3031; // "SP_M1_01"
/// The `index`-th generated case (0-based). Even indexes are SQL, odd indexes are filters.
pub fn generated_case(index: usize) -> Case;
/// The statement shape (1 to 16) the `index`-th case ended with, after the "requires" rule; `None` for a filter.
pub fn generated_shape(index: usize) -> Option<u8>;
```

`pick` indexes a slice that the caller guarantees non-empty; add the comment `// callers pass constant, non-empty tables`. `Rng` derives `Debug`.

*The hash file* `golden/generated.hashes` has `GENERATED_TOTAL` lines; line `i` (0-based) is `format!("{:016x}", fnv1a64(case_outcome(&generated_case(i)).as_bytes()))`.

**The generator.** `generated_case(index)` creates `Rng::new(GENERATOR_SEED ^ (index as u64).wrapping_mul(0x2545_f491_4f6c_dd1d))`, so a case does not depend on the others. Its id is `gen-<index>`, its note is `None`. Every list below is a `const` slice in `generate.rs`, in the order written here.

*Draw rules.* They make the text a function of the index, whoever writes the code:
- **D1.** The text is built left to right by pushing to a `String`. A template is processed token by token in the order written; each `<…>` slot is filled, and its random draws made, when it is reached. Nothing is drawn ahead of time.
- **D2.** "Pick of a list" is one `rng.pick` over that list, in the order written. An alternative list is picked with one `rng.below(n)`, `n` its length; alternative `k` is the `k`-th written (0-based).
- **D3.** `<C col>` (a column of class `C`) is one `rng.pick` over the view's columns of class `C`, in schema order. If the view has none, it is `lit(C)` instead, with `lit`'s draw. `L` and `M` have no fallback of this kind: see D5.
- **D4.** "The same column" in a template means: the slot is filled at its first occurrence and the same text is reused at the later ones, with no new draw. `c1` and `c2` are filled at their first occurrence, each by one `rng.pick` over the view's columns of every class but `X`, in schema order.
- **D5.** In `expr`, an alternative that holds `<L col>` or `<M col>` while the view has no column of that class is replaced by the next alternative of the same list (wrapping to the first), repeated until one fits; no draw is made for this.
- **D6.** Depth. A statement or filter calls `expr` and `sql_expr` with `depth = 0`. Inside an alternative, each `<expr C>` slot calls `expr(C, depth + 1)`. When `depth >= 3`, `expr(C, depth)` makes no draw for the alternative and takes the first alternative marked *leaf* of class `C`.
- **D7.** `sql_expr(C, depth)`: first `rng.chance(1, 2)`; when it is `true`, the result is `expr(C, depth)`; when `false`, one SQL-only alternative of class `C` is picked (D2), and its `<expr C>` slots call `expr(C, depth + 1)`.

*Columns.* Build one table per view from the schemas (`spans_view_schema()`, `traces_view_schema()`, `scores_view_schema()`, `sessions_view_schema()`, and for SQL the two schemas of `catalog.rs`): for each field in schema order, its name and a class from its `DataType`: `Bool` → `B`; `I64` → `I`; `F64` and decimals → `F`; `Utf8` → `S`; a timestamp → `T`; a list of `Utf8` → `L`; `MapUtf8` → `M`; anything else → `X`. Match `DataType` exhaustively. A column name is written as it is in the schema, without quotes.

*Literals* `lit(class)`, one pick each:
- `B`: `true`, `false`.
- `I`: `0`, `1`, `7`, `100`, `1000000`, `9223372036854775807`.
- `F`: `0.5`, `1.0`, `5e9`, `.25`, `1e-3`.
- `S`: `'a'`, `'gpt-5%'`, `''`, `'it''s'`, `'é'`, `'error'`, `'%refund%'`.
- `T`: `now()`, `now() - INTERVAL '1 hour'`, `now() - INTERVAL '7 days'`.
- `L`: `['a']`, `['a', 'b']`.

*Scalar expressions* `expr(class, depth)`. These use only what the filter DSL allows (spec 05 § Grammar), so `expr` serves both kinds.
- `B`: *leaf* `<S col> = <lit S>`; *leaf* `<I col> > <lit I>`; `<expr B> AND <expr B>`; `<expr B> OR <expr B>`; `NOT <expr B>`; `(<expr B>)`; `<S col> IS NULL`; `<S col> IS NOT NULL`; `<S col> LIKE <lit S>`; `<S col> ILIKE <lit S>`; `<S col> NOT LIKE <lit S>`; `<S col> IN (<lit S>, <lit S>)`; `<I col> NOT IN (<lit I>, <lit I>)`; `<expr I> BETWEEN <lit I> AND <lit I>`; `<expr F> >= <lit F>`; `<expr I> <> <lit I>`; `<expr I> != <lit I>`; `<expr T> > <lit T>`; `<L col> @> <lit L>`; `<M col>['k'] = <lit S>`; `<S col> IS DISTINCT FROM <lit S>`; `<S col> IS NOT DISTINCT FROM <lit S>`; `<B col>`; `array_has(<L col>, <lit S>)`.
- `I`: *leaf* `<I col>`; *leaf* `<lit I>`; `<expr I> + <expr I>`; `<expr I> - <expr I>`; `<expr I> * <lit I>`; `<expr I> % <lit I>`; `-(<expr I>)`; `(<expr I>)`; `length(<expr S>)`; `abs(<expr I>)`; `array_length(<L col>)`; `CAST(<expr S> AS BIGINT)`; `<expr S>::BIGINT`; `coalesce(<I col>, <lit I>)`.
- `F`: *leaf* `<F col>`; *leaf* `<lit F>`; `<expr F> / <lit F>`; `<expr I> / <lit F>`; `CAST(<expr I> AS DOUBLE)`; `<expr I>::DOUBLE`; `abs(<expr F>)`.
- `S`: *leaf* `<S col>`; *leaf* `<lit S>`; `lower(<expr S>)`; `upper(<expr S>)`; `coalesce(<S col>, <lit S>)`; `<M col>['k']`; `CAST(<expr I> AS VARCHAR)`; `<expr I>::VARCHAR`.
- `T`: *leaf* `<T col>`; *leaf* `<lit T>`; `date_trunc('day', <T col>)`; `<T col> - INTERVAL '1 hour'`.

`<lit C>` in a template is `lit(C)`. `<B col>` follows D3.

*SQL-only alternatives* of `sql_expr`, by class:
- `B`: `<expr S> || <lit S> = <lit S>`; `starts_with(<expr S>, <lit S>)`; `<expr I> IS NOT NULL`; `CASE WHEN <expr B> THEN <lit B> ELSE <lit B> END`; `<expr T> > TIMESTAMP '2026-01-01T00:00:00Z'`; `<L col> @> ARRAY['beta']` (when `t` has no `L` column: `<expr S> IN (<lit S>)` instead, with no extra draw for the choice).
- `I`: `CASE WHEN <expr B> THEN <expr I> ELSE <lit I> END`; `TRY_CAST(<expr S> AS BIGINT)`; `EXTRACT(hour FROM <T col>)`; `strpos(<expr S>, <lit S>)`.
- `F`: `round(<expr F>, 2)`; `power(<expr F>, 2)`; `TRY_CAST(<expr S> AS DOUBLE)`.
- `S`: `<expr S> || <lit S>`; `substr(<expr S>, 1, 3)`; `SUBSTRING(<expr S> FROM 1 FOR 3)`; `trim(<expr S>)`; `CASE <S col> WHEN <lit S> THEN <lit S> ELSE <lit S> END`; `concat(<expr S>, <lit S>)`; `{p0:String}`.
- `T`: `date_trunc('hour', <T col>)`; `{p1:Timestamp}`; `TIMESTAMP '2026-01-01T00:00:00Z'`.

After the text is complete (faults included), `params` is: `"p0": "llm"` if the text contains `{p0:String}`, and `"p1": "2026-01-01T00:00:00Z"` if it contains `{p1:Timestamp}`, in that order.

*Filters* (odd indexes): the view is `FILTER_VIEWS[(index / 2) % 4]` (only its column table is used; the outcome still covers the four views); the text is `expr(B, 0)`. A filter never calls `sql_expr`.

*SQL statements* (even indexes). First draw: the table `t`, by `rng.below(14)`: `0..3` → `spans`, `3..6` → `traces`, `6..9` → `scores`, `9..12` → `sessions`, `12` → `dataset_items`, `13` → `experiment_items`. Second draw: the shape, `rng.below(16) + 1`. A shape **requires** the classes listed after it; when `t` has no column of a required class, the next shape is used instead (17 wraps to 1), repeated until one fits, with no draw. Slots that are not required follow D3. Then the template is processed by D1.

1. `SELECT <c1>, <c2> FROM <t> WHERE <sql_expr B> ORDER BY <c1> LIMIT <n>`, with `<n>` a pick of `1`, `10`, `100`. Requires nothing.
2. `SELECT * FROM <t> WHERE <sql_expr B> LIMIT 10`. Requires nothing.
3. `SELECT <S col>, count(*) AS n FROM <t> WHERE <sql_expr B> GROUP BY <S col> ORDER BY n DESC LIMIT 5`, the same `S` column twice. Requires `S`.
4. `SELECT <S col>, <agg> FROM <t> GROUP BY 1 HAVING count(*) > <lit I> ORDER BY 2 DESC`, with `<agg>` one alternative of: `sum(<I col>)`; `avg(<I col>)`; `min(<I col>)`; `max(<I col>)`; `count(DISTINCT <S col>)`; `count(*) FILTER (WHERE <expr B>)`; `approx_percentile_cont(<I col>, 0.95)`; `bool_or(<expr B>)`. The `<S col>` inside `<agg>` is a new draw, and the `<expr B>` inside `<agg>` is `expr(B, 1)`. Requires `S`.
5. `SELECT <sql_expr S> AS a, <sql_expr I> AS b, <sql_expr T> AS c FROM <t> ORDER BY b DESC NULLS LAST, a LIMIT 20 OFFSET 5`. Requires nothing.
6. `SELECT <sql_expr I> FROM <t>` (no alias: the column name comes from the expression). Requires nothing.
7. `SELECT <sql_expr S>, <sql_expr F> FROM <t> WHERE <sql_expr B>` (no alias). Requires nothing.
8. `WITH x AS (SELECT <S col> AS k, count(*) AS n FROM <t> GROUP BY 1) SELECT k, n FROM x WHERE n > <lit I> ORDER BY n DESC LIMIT 10`. Requires `S`.
9. `SELECT <c1> FROM <t> WHERE <sql_expr B> UNION ALL SELECT <c1> FROM <t> WHERE <sql_expr B>`, the same `c1`. Requires nothing.
10. `SELECT DISTINCT <S col> FROM <t> ORDER BY 1`. Requires `S`.
11. `SELECT <S col>, row_number() OVER (PARTITION BY <S col> ORDER BY <I col> DESC) AS rn FROM <t>`, the same `S` column twice. Requires `S` and `I`.
12. `SELECT <S col>, sum(<I col>) OVER (PARTITION BY <S col> ORDER BY <T col> ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS s FROM <t>`, the same `S` column twice. Requires `S`, `I` and `T`.
13. `SELECT a.<S col>, b.<S col> FROM <t> AS a JOIN <t> AS b ON a.<S col> = b.<S col> WHERE a.<I col> > <lit I> LIMIT 10`, the same `S` column four times. Requires `S` and `I`.
14. `SELECT <S col> FROM <t> WHERE <S col> IN (SELECT <S col> FROM <t> WHERE <sql_expr B>) LIMIT 10`, the same `S` column three times. Requires `S`.
15. `EXPLAIN SELECT <c1> FROM <t> WHERE <sql_expr B>`. Requires nothing.
16. `SELECT * FROM (SELECT <c1> AS v FROM <t> WHERE <sql_expr B>) AS d LIMIT 3`. Requires nothing.

In every shape, the `<sql_expr …>` slots written in the template are called with `depth = 0`; the only `<expr …>` slots a template reaches outside them are those of `<agg>`, at depth 1 as said in shape 4. Every column slot uses `t`'s table.

*Faults.* After the text is built, draw `rng.chance(1, 10)`. When it is `false`, nothing more is drawn. When it is `true`: pick one fault by `rng.below(8)` (0 → F1 … 7 → F8) and apply it; then draw `rng.chance(1, 4)`, and only when that is `true`, pick a second fault by `rng.below(8)` and apply it to the result. So a text has no fault, one, or two. A fault edits the text; "first" means the leftmost occurrence, matched exactly as written, with its spaces:
- F1: SQL: replace the first ` WHERE ` by ` WHERE nope_col = 1 AND `; if there is no ` WHERE `, append ` WHERE nope_col = 1` when the text contains none of ` GROUP BY`, ` ORDER BY`, ` LIMIT`, ` UNION`, ` HAVING`, and otherwise leave the text unchanged. Filter: prefix with `nope_col = 1 AND `.
- F2: SQL: replace the first `SELECT ` by `SELECT repeat('x', 3), `. Filter: prefix with `repeat('x', 3) = 'x' AND `.
- F3: SQL: prefix with `WITH RECURSIVE r AS (SELECT 1) `. Filter: unchanged.
- F4: SQL: replace the first `SELECT ` by `SELECT DISTINCT ON (repeat('x', 2)) `. Filter: unchanged.
- F5: SQL: append `; SELECT 2`. Filter: append ` extra`.
- F6: both: append ` )`.
- F7: SQL: replace the first ` JOIN ` by ` NATURAL JOIN `; without one, unchanged. Filter: unchanged.
- F8: SQL: replace the first ` FROM ` by ` INTO z FROM `. Filter: unchanged.

**Steps**

1. Write `rng.rs` (as above) and `generate.rs` (as specified); `lib.rs` gains `pub mod generate; pub mod rng;`.
2. `tests/generated.rs`, one test `the_generated_set_matches_its_hashes`:
   1. `count` is the environment variable `CETRA_SQL_ORACLE_GENERATED` parsed as `usize` and capped at `GENERATED_TOTAL`; unset → `2000`; set but not a number → the test fails with `CETRA_SQL_ORACLE_GENERATED must be a number`;
   2. compute the hash line of cases `0..count`, on `std::thread::available_parallelism()` threads (split the range in equal chunks; `std::thread::scope`);
   3. with `CETRA_SQL_ORACLE_BLESS=1`: require `count == GENERATED_TOTAL` (else fail with `bless the generated set with CETRA_SQL_ORACLE_GENERATED=20000`) and write the file;
   4. otherwise read the file, require `GENERATED_TOTAL` lines, and compare lines `0..count`; on mismatches, fail with the first five indexes and, for each, the case's text and its outcome.
3. `justfile`: add after the `model-s3` recipe (find it by name; if absent, add after `model`):

   ```just
   # Rewrite the SQL oracle's golden record from the current build (track SP, D-SP-9)
   sql-oracle-bless:
       CETRA_SQL_ORACLE_BLESS=1 CETRA_SQL_ORACLE_GENERATED=20000 cargo test --release -p cetra-sql-oracle --test replay --test generated

   # Replay the SQL oracle's whole generated set, in release mode (track SP, D-SP-9)
   sql-oracle-full:
       CETRA_SQL_ORACLE_GENERATED=20000 cargo test --release -p cetra-sql-oracle --test replay --test generated
   ```

4. Run `just sql-oracle-bless`, then `just sql-oracle-full`, then `cargo nextest run -p cetra-sql-oracle`. Report the wall time of the last command.
5. Report these counts, computed by a throwaway `#[test] #[ignore]` that you do not commit, or by a shell pipeline over a dump you do not commit: of the 10,000 SQL cases, how many outcomes start with `OK`; of the 10,000 filter cases, how many have at least one view `OK`. Expected: at least 6,000 each. If either is lower, do not change the generator: report the ten most frequent `ERR` messages of that kind.

**Tests**
- `rng::tests::the_stream_is_fixed`: `Rng::new(0).next_u64()` is `0xe220a8397b1dcdaf`; `below(10)` is always below 10 over 1,000 draws.
- `generate::tests::a_case_is_a_function_of_its_index`: `generated_case(7)` twice gives equal text and params; `generated_case(7)` and `generated_case(9)` differ.
- `generate::tests::even_is_sql_and_odd_is_filter`: over `0..200`.
- `generate::tests::every_statement_shape_and_fault_appears`: over `0..20_000` (assert that `generated_shape` takes each value from 1 to 16 for some even index, and is `None` for index 1) and each fault's marker appears (`nope_col`, `repeat('x', 3)`, `WITH RECURSIVE`, `DISTINCT ON`, `; SELECT 2`, ` )`, `NATURAL JOIN`, `INTO z`).
- `generate::tests::a_parameter_case_carries_its_value`: over `0..20_000`, every text that contains `{p0:String}` has `"p0": "llm"` in `params`, every text that contains `{p1:Timestamp}` has `"p1": "2026-01-01T00:00:00Z"`, at least one text of each kind exists, and a text with neither has empty `params`.
- `generate::tests::some_cases_are_pinned`: the texts of these ten indexes equal these constants, which two independent implementations of the rules above gave. If yours gives another text for one of them, do not adjust the code by trial until it matches: re-read the draw rule named beside it, and if you cannot find the difference, stop and report the index and both texts.

  | index | rule it exercises | text |
  |---|---|---|
  | 0 | table and shape draws, D4 | `SELECT a.input, b.input FROM experiment_items AS a JOIN experiment_items AS b ON a.input = b.input WHERE a.dataset_version > 1 LIMIT 10` |
  | 1 | a filter | `release IN ('é', 'a')` |
  | 2 | shape 12 | `SELECT scope_version, sum(duration_ns) OVER (PARTITION BY scope_version ORDER BY ingest_time ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS s FROM spans` |
  | 3 | a filter, fault F3 (no effect) | `coalesce(duration_ns, 7) % 0 BETWEEN 1 AND 7` |
  | 4 | the SQL-only `B` replacement on a table without `L` | `SELECT data_type FROM scores WHERE data_type IN (SELECT data_type FROM scores WHERE '%refund%' IN ('gpt-5%')) LIMIT 10` |
  | 10 | D6, forced leaf | `SELECT expected_output FROM experiment_items WHERE expected_output IN (SELECT expected_output FROM experiment_items WHERE CAST((dataset_version) AS VARCHAR) IN ('it''s')) LIMIT 10` |
  | 15 | two faults (F4, then F1), D3 | `nope_col = 1 AND 1000000 > 100` |
  | 39 | D5, wrap | `metadata['k'] = '%refund%'` |
  | 68 | `{p1:Timestamp}`; `params` is `{"p1": "2026-01-01T00:00:00Z"}` | `SELECT substr(coalesce(input_format, 'it''s'), 1, 3) AS a, EXTRACT(hour FROM ingest_time) AS b, {p1:Timestamp} AS c FROM spans ORDER BY b DESC NULLS LAST, a LIMIT 20 OFFSET 5` |
  | 316 | `<agg>`'s `<expr B>` at depth 1 | `SELECT expected_output, bool_or(dataset_version / 0.5 >= 0.5) FROM dataset_items GROUP BY 1 HAVING count(*) > 1000000 ORDER BY 2 DESC` |
- `tests/generated.rs::the_generated_set_matches_its_hashes` passes with the default count.

**Done when**
- `cargo fmt --all -- --check`
- `cargo clippy -p cetra-sql-oracle --all-targets -- -D warnings`
- `just sql-oracle-full`
- `cargo nextest run -p cetra-sql-oracle`
- After the commit, running the tests again leaves `git status --short` empty.

**Commit:** `Record 20,000 generated texts in the SQL oracle`

---

### K1–K4 — Corpus content (Coordinator)

These are not implementer phases: they write data, and the hand-written cases are the design's tables in executable form. K2 and K3 end with `fill-params` on the imported files (each import writes its own file: `built.jsonl`, `fuzz-sql.jsonl`, `fuzz-filter.jsonl`, `fuzz-expr.jsonl`); K1 and K4 are written by hand with their `params` (a case that tests a missing or unknown parameter keeps the `params` it was written with). Each ends with a bless of the new file by `CETRA_SQL_ORACLE_BLESS=1 cargo nextest run -p cetra-sql-oracle --test replay`, a read of the new golden file, and one commit.

- **K1, shipped texts** → `corpus/shipped.jsonl`: the five UI examples (`web/src/lib/sql/examples.ts`), the docs' SQL blocks and filter examples (`website/src/content/docs/`), the query of `skills/cetra/`, the SQL and filter strings of `fixtures/api/` (a walk of the JSON keys `query` and `filter`), the CLI's default query (`node-cli/`). Commit: `Add shipped queries and filters to the SQL oracle corpus`.
- **K2, harvested texts** → `corpus/harvest.jsonl`: with a patch to `text::tokenize` that is never committed (append `{"kind", "text"}` as one JSON line to the file named by an environment variable, one file per process id), run `just test` and `just e2e` (done on `precision-5770-vm`, the heavy-run host at the time; `just e2e` was stopped before its release build because that machine's disk was full, which loses little: the e2e Rust tests already run in `just test` and the SDK suites send no SQL or filter), concatenate the files, and run `import-lines`. Commit: `Add harvested test texts to the SQL oracle corpus`.
- **K3, texts built in code** → `corpus/built.jsonl`: the three statements of `crates/server/src/eval/stats.rs` and the filter of `crates/server/src/issues/worker.rs`, and the web's serializers (`web/src/lib/dsl/dsl.ts`, `facets.ts`, `session-turns.ts`, `search/users.ts`, `lib/dashboards/`), each called over the values `a`, `it's`, `100%`, `a_b`, `back\slash`, `é`, an empty string, a string with a newline, and `'; DROP`, by a throwaway vitest file and a throwaway Rust test that are not committed. Also the fuzz corpora and regressions, by `import-dir`: `sql` as `sql keep`, `filter_dsl` as `filter strip`, `query_expr` as `filter keep` (that target reads the whole input as an expression). Commit: `Add built and fuzz texts to the SQL oracle corpus`.
- **K4, the design's tables** → `corpus/design-*.jsonl`, one file per table, each case's `note` naming its row:
  - `design-precedence`: `shape` cases, whose outcome is sqlparser's own tree (its `Debug` text, so a sqlparser version bump before M3 needs a re-bless of these files): for each row and each "kept exactly" rule of D-SP-5, an expression that shows the grouping (`1 + 2 * 3`, `-a::int`, `-a * b`, `NOT a = b`, `a LIKE b = c`, `a BETWEEN b > 1 AND c`, `a[b + c]`, `a[b = 1]`, `a IS NULL[1]`, `x NOT NULL`, `a || b * c`, `a -> b + c`, …), and each pair of adjacent rows of the table, tier 2 operators included (they parse, so their tree is visible even though the binder refuses them).
  - `design-keywords`: the keyword fallbacks of D-SP-5, as `sql` and `shape` cases: each special-form word (`case`, `cast`, `exists`, `extract`, `substring`, `trim`, `position`, `ceil`, `floor`, `interval`, `array`, `not`, `date`, `timestamp`, `left`, `right`, `user`, `values`, `end`, `limit`, `top`, `select`, `from`) as a column name in a select list, in `WHERE`, as an alias with and without `AS`, as a table alias, and as a function name.
  - `design-types`: every type name of D-SP-5 in `CAST`, `::`, `TRY_CAST` and as a typed literal, with and without each parameter form sqlparser's type grammar allows for it, and the typed-literal special cases of sqlparser's `parse_prefix` (`XML '…'` and the like).
  - `design-no-effect` and `design-accidents`: every row of the two tables, each "to be checked" row in at least two variants.
  - `design-explain`: every row of § `EXPLAIN`, with each leading word, with and without each option, with a query, a malformed query, a table name, a non-query statement and a nested `EXPLAIN`.
  - `design-appendix-a`: every row of Appendix A, once alone and once with a second fault before it and after it (an unknown column, a denied function).
  - `design-tier1`: one case per production the generator does not cover: named windows, `MINUS`, `INTERSECT`, `EXCEPT`, `UNION DISTINCT`, `WITHIN GROUP`, `VALUES`, `UNNEST` in `FROM` and in the select list, `LEFT`/`RIGHT`/`FULL`/`CROSS JOIN`, `USING`, comma joins, parenthesised joins, derived tables with column aliases, `NOT EXISTS`, `NOT IN (SELECT …)`, `lag`/`lead`/`first_value`/`last_value`, `RANGE` default frames, JSON access (`:`, `->`, `->>`), `EXTRACT`, `POSITION`, `TRIM` forms, `CEIL`/`FLOOR`, `IS [NOT] TRUE`/`FALSE`, hex literals, every score function on every view, quoted identifiers with `"` and with a backtick, comments of both kinds, every `GenericDialect` option that is switched on (`dialect/generic.rs` of sqlparser 0.64.0: one case per `supports_*` method that returns `true`).
  - `design-limits`: each limit at its boundary and one past it: 4,096 and 4,097 bytes (filter), 65,536 and 65,537 (SQL), 128 and 129 operators (filter), 512 and 513 (SQL), 32 and 33 tables, each nesting construct of D-SP-6 at 45, 46, 47, 48, 50 and 51 levels, `NOT` × 47 with and without a CTE column named `not`.
  
  Commit: `Add the design's tables to the SQL oracle corpus`.

### K5 — Bless and budget (Coordinator)

On `macbook-m4-vm` (checkout `~/cetra-own-sql-parser`; the user moved heavy runs there on 2026-11-29): `just sql-oracle-bless`, then `just sql-oracle-full` three times and `cargo nextest run -p cetra-sql-oracle` three times: every run must pass with the same record (no flaky outcome). Run the full generated set once in a debug build too (`CETRA_SQL_ORACLE_GENERATED=20000 cargo nextest run -p cetra-sql-oracle`): a debug and a release build must agree on every hash; a difference is a finding to investigate before going on. Measure `cargo nextest run -p cetra-sql-oracle` on that VM with the default count; if it takes more than 30 s, lower the default of `CETRA_SQL_ORACLE_GENERATED` in `tests/generated.rs` until it does. If the curated corpus alone passes 30 s, or the `golden/` directory passes 25 MB, stop and ask the user: the design says the curated corpus always runs. Report the size of `golden/` and the three timings. Then `just check`. Commit the record: `Bless the SQL oracle's golden record`.

### K6 — The design's fact tables (Coordinator)

Read `golden/design-*.golden` against the design, row by row. For each row that the record contradicts, correct the row in `00-design.md` (D-SP-5's tables, the type list, § Accepted with no effect, § Accidents, Appendix A): fill every "to be checked", delete Appendix A rows that are syntax errors today, move a no-effect form that never binds to tier 3. Write the tier 1 type list in full. A correction that changes a decision (not a row) goes to the user before the commit. Commit: `Correct the SP design's tables from the golden record`.

### K7 — Probes (Coordinator)

1. **The `&&` and `:=` chains.** A throwaway test, not committed, runs `sql_outcome` on `SELECT 1` followed by `&& 1` repeated to 64 KiB, and the same with `:= 1`, each on a 2 MiB thread, in debug and in release. If the process aborts, report it to the user at once as a bug on `main`, with the text's length, and record it in § Risks of the design.
2. **The record detects a change.** In a scratch copy that is never committed, change one binder behaviour (make `count(*)` name its column `count_star`), run `cargo nextest run -p cetra-sql-oracle`, and check that it fails on named cases. Undo it.

### K8 — Compile-time baseline (Coordinator)

On `macbook-m4-vm`, at the commit before O1 (`git merge-base` with `origin/main`), three cold runs of `cargo build --workspace --all-features --timings` (dev profile) and three of `cargo test --workspace --all-features --no-run --timings` (test profile), each in a target directory that is deleted before the run, with the build cache (`kache`, `sccache`) off. The profiling session's scripts (`compile-time-profile-44ccb9/compile-profile/` in the local worktrees) show how the timings HTML is read. Write the median of each measure of D-SP-10 (the `sqlparser` unit time, the `cetra-query` lib unit time, the start time of the test units of `cetra-query` and `cetra-storage`, the wall time) into a new section "Baseline" at the end of this plan, with the commit and the machine. Commit: `Record the SP compile-time baseline`.

---

### O4 — Documents

**Goal:** the repository's documents know the crate.

**Edit:** `AGENTS.md`, `docs/roadmap.md`.

**Steps**

1. `AGENTS.md` § Layout: after the line that starts with `tools/e2e/`, add (keeping the column alignment of the block):

   ```
   tools/sql-oracle/            the golden record of the SQL console and filter DSL: corpus, record, generator (track SP)
   ```

2. `AGENTS.md` § Rules, **Tests**: add this item right before the item that starts with `- A fuzz crash is fixed` (the last item of the list):

   ```
   - `tools/sql-oracle` replays a corpus of SQL and filter texts against a golden record of their plans, errors and column names (track SP, D-SP-9). A change to the binder, the optimiser or a view schema that changes an outcome on purpose runs `just sql-oracle-bless` and commits the record with a note of why; `just sql-oracle-full` replays the whole generated set. `CETRA_SQL_ORACLE_GENERATED=N` sets how many generated texts `just test` replays.
   ```

3. `AGENTS.md` § Commands: add two rows to the table, after the `just model-s3 [cases]` row:

   ```
   | `just sql-oracle-bless` | rewrite the SQL oracle's golden record from the current build (track SP) |
   | `just sql-oracle-full` | replay the SQL oracle's whole generated set, in release mode (track SP) |
   ```

4. `docs/roadmap.md`: add a row at the end of the table that holds the `**QE** Query engine` row, with the same seven columns as that row:

   ```
   | **SP** Own SQL parser | A hand-written tokenizer and parser in `cetra-query` for the SQL console and the filter DSL, replacing `sqlparser` with the same accepted syntax; a golden record and a differential test against sqlparser prove the move | 05 | QE, A2 | [`plans/sp-sql-parser/`](plans/sp-sql-parser/): design doc, then one plan per milestone (M1–M4) | **M1 done** (the oracle and its golden record); M2–M4 not started. | `D-SP-1`–`D-SP-12` |
   ```

   If the QE row does not have seven columns, stop and report its columns.

**Tests:** none (documents).

**Done when**
- `just check-docs` is not needed (no page of the site changes). Run `git diff --stat`: only the two files.

**Commit:** `Document the SQL oracle in AGENTS.md and the roadmap`

## After the phases

A Sonnet code review of O1–O3 runs before K5. The heavy checks (`just check`) run once, in K5. The plan is finished when K5–K8 and O4 are committed; the report to the user lists what was done, every row of the design that K6 corrected, the probes' results, the baseline, and anything left unverified.
