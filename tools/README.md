# Developer tools

Tools that are not part of the product. Benchmark scripts live here too.

## Fixture capture (`tools/capture/`)

`cetra-capture` records the spans a real instrumentation library emits. A short Python or TypeScript program calls a local mock of the OpenAI, Anthropic and Gemini HTTP APIs and exports OTLP to a receiver in the same tool. The tool then writes `fixtures/otlp/<group>/<case>/case.json` and `input.json`.

Scenarios live in `tools/capture/py/scenarios/<group>/<case>/` (uv) and `tools/capture/ts/scenarios/<group>/<case>/` (pnpm). A Python scenario whose packages cannot share `tools/capture/py`'s lock lives under `tools/capture/envs/<env>/scenarios/<group>/<case>/` and runs in that environment. Each directory holds `scenario.json` and the program.

The Python harness that scenarios import is a uv package of its own, `tools/capture/harness` (`cetra-capture-harness`, imported as `capture_py`). `tools/capture/py` and any scenario environment under `tools/capture/envs/<env>/` depend on it by path, so the import path does not change.

The recipes are in the tool; their design is in K9–K10 of [`docs/plans/b2-capture/`](../docs/plans/b2-capture/README.md):

- `just capture <group>/<case>` records one scenario.
- `just capture-all` records every scenario.
- `just check-capture` runs the scenario projects' lint and type checks, then recaptures every scenario and compares it with the committed `input.json` (timing excluded).

A captured `input.json` is never edited by hand. Change the scenario and recapture (D122).

## Benchmarks (`tools/bench/`)

Benchmark harnesses live under `tools/bench/`:

- `tools/bench/platform/`: reproducible OTLP/HTTP protobuf harness comparing `cetra` against Langfuse, Laminar, and Arize Phoenix (`src/` `cetra-bench-gen`, pinned Docker Compose `setups/`, Python 3.12 `driver/` suites, and `export_site.py`).
- `tools/bench/format/`: standalone `cetra-format-bench` Cargo workspace comparing `cetra-format` against Parquet, Vortex, and Lance across local NVMe, simulated/real S3, and peak heap (`core_bench`, `external_bench`, `lance_suites_bench`, `peak_mem_bench`).
- `tools/bench/compare.py`: reusable branch-comparison and regression harness (`just bench-compare <base> <head> [suites]`).

See [tools/bench/README.md](bench/README.md) for prerequisites, `just bench-*` recipes, and exact commands.

## SQL differential harness (`tools/sql-diff/`)

`cetra-sql-diff` and its Python DuckDB runner (`tools/sql-diff/py/`, uv) cross-check `cetra-query` against DuckDB over in-memory `BatchSource` datasets:

- `just sql-diff [cases] [seed]` builds `cetra-sql-diff` in release mode and runs the curated `.slt` corpus plus generated Shape B SQL queries against DuckDB.
- `just check-sql-diff` lints, type-checks, unit-tests, and runs a 50-query + `.slt` smoke diff.

See [`tools/sql-diff/README.md`](sql-diff/README.md) for the wire protocol and documented dialect differences.
