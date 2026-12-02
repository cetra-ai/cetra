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

## Competitor benchmarks (`tools/bench/`)

Reproducible OTLP/HTTP protobuf benchmark harness comparing cetra against Langfuse, Laminar, and Arize Phoenix:

- `tools/bench/src/` (`cetra-bench-gen`): deterministic Rust OTLP/HTTP protobuf load generator seeded from the pinned OpenAssistant `oasst2` corpus (`just fetch-corpus`).
- `tools/bench/setups/`: pinned Docker Compose setups and small-machine configuration.
- `tools/bench/driver/`: Python 3.12 drivers (`bench.py`, `run_equal_truemax_600s.py`, `run_equal_1m_suites.py`, `extended_suite.py`).

See [tools/bench/README.md](bench/README.md) for prerequisites and exact commands.
