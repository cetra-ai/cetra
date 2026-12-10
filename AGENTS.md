# AGENTS.md

Instructions for any agent (Claude, Cursor, Codex, …) working in this repository. `CLAUDE.md` is a symlink to this file.

## Project

**cetra** (cetra.sh) is an open-source LLM observability and evaluation platform, written in Rust. It competes with Langfuse, Phoenix, Opik, LangWatch, Helicone, Laminar and MLflow GenAI.

What sets it apart is that it runs as **one binary on one machine**, while staying fast at volume:
- OTLP ingestion;
- a custom in-memory columnar format (`cetra-column`), native storage format (`cetra-format`: `.cetra`/`.ctpk` files), storage engine (WAL → memtable → `.cetra`/`.ctpk` files with `.parquet` SQL export), and pure-Rust analytical query engine (`cetra-query`);
- a SQLite metadata DB;
- a React UI embedded in the binary;
- Python and TypeScript SDKs built on OpenTelemetry.

The project is unreleased. There are no users, no stored data and no API clients to keep compatible.

## Source of truth

Read these before writing code, and follow them:

| Document | What it is |
|---|---|
| `docs/mvp-decisions.md` | Every product/technical decision (D1, D2, …) and the MVP scope summary |
| `docs/spec/README.md` → `docs/spec/01…12-*.md` | The technical specification: data model, ingestion, storage, metadata DB, query, evaluation, alerts, auth, API, SDK, UI, operations |
| `docs/roadmap.md` | Phases, waves and tracks: each track's plan, status, PRs and decision IDs |
| `docs/plans/` | Step-by-step implementation plans; do the sub-phase you were given, nothing more |
| `docs/research/competitors.md` | Why the decisions were made (competitor features and code-level findings) |
| `website/` | The user documentation site (cetra.sh/docs), including the self-hosting guides: what users read. `website/STYLE.md` is its style guide |

If the code has to deviate from the spec, update the spec **in the same change**, and add a decision to `docs/mvp-decisions.md` if the change is not a detail. A track's decisions are named `D-<track>-<n>` (e.g. `D-G-1`) and go in that track's section; only the coordinating session adds plain-numbered decisions (`docs/roadmap.md` § Decision IDs). If the spec is ambiguous or contradicts itself, stop and ask instead of guessing.

## Rules

**No compatibility layers.** When a type, function, format, config key or protocol field changes, update every caller and delete the old path in the same change. No shims, aliases, `#[deprecated]` wrappers, versioned codecs, feature flags or dual read/write paths. Entitlement checks (what a plan or licence allows, D179) are product behaviour, not feature flags.

**No unnecessary abstractions.**
- Prefer concrete types and plain functions.
- A trait needs at least two implementations (test doubles don't count unless the test truly can't use the real type).
- No wrapper whose only job is to forward to the type it holds.
- Add a generic, newtype or module split only when it removes real duplication or enforces a real invariant.

**No placeholders.** Don't add stub modules, empty types, `todo!()` functions or CLI subcommands for future work. Code is added together with its implementation and tests.

**Dependencies.**
- Every version is declared once in the root `Cargo.toml` `[workspace.dependencies]`; crates use `dep = { workspace = true }`.
- `arrow`, `parquet` and `object_store` are a pinned family (`cetra-storage` uses `object_store` and `parquet` without `arrow`; `arrow` and `parquet` with `arrow` are dev-dependencies of `cetra-format` benchmarks only): never bump one family crate without the others. Dependabot moves the `arrow-parquet-family` group together. `cargo deny` fails on two versions of a family crate.
- Look up real versions (`cargo search`, `cargo info`); never guess one.
- JS packages use exact versions and respect `minimumReleaseAge`; Python dev tools are pinned by `uv.lock`.
- `typescript` stays on 5.x while `openapi-typescript` requires it (`.github/dependabot.yml` ignores TypeScript majors).
- `fuzz/` is a cargo-fuzz crate outside the workspace (D-R-7). It pins its one fuzz-only crate, `libfuzzer-sys`, exactly in `fuzz/Cargo.toml`, and gets everything else through path dependencies on the workspace crates. Storage takes `arbitrary` from the root `[workspace.dependencies]` as usual. `fuzz/Cargo.lock` is not committed: `just fuzz-lock` generates it from the root lock (the fuzz recipes and `just deny` run it first), so the fuzzed versions are the shipped ones. `just deny` checks both graphs.

**Errors.** Each library crate defines its own error enum(s) with `thiserror`. `anyhow` is only allowed in `cetra-cli`.

**Safety and robustness.**
- `unsafe` is forbidden workspace-wide, except controlled, documented SIMD intrinsics inside `crates/format/src/simd/` (`crates/format` sets `unsafe_code = "deny"`).
- No `unwrap()` / `expect()` outside tests, unless a comment next to it states the invariant that makes it infallible.
- Never panic on input coming from the network or from disk; return an error.

**Data conventions** (spec README § Cross-cutting conventions):
- Time is `i64` nanoseconds since the Unix epoch, UTC.
- Entity IDs are UUIDv7.
- Trace IDs are 16 bytes and span IDs 8 bytes, written as lowercase hex in JSON.
- Money is USD as `f64`.

**Privacy.** Logs and error messages never contain payload content (prompts, completions, attribute values), secrets, API keys or email addresses. Log IDs and sizes instead.

**User documentation (`website/src/content/docs/`).** User docs are not `docs/spec/`. Write for someone trying to accomplish a task, not an implementer reading acceptance criteria:
- Aim for ~300–600 words of visible prose per guide, 1–3 sentences per paragraph, leading with code, commands, tables, or screenshots.
- Never document self-evident UI layout, ephemeral onboarding toasts, internal tie-breaking/retry mechanics, or API field validation bounds in guides (those belong in `docs/spec/` and `reference/api/`).
- Keep genuinely useful debugging details or rare edge cases collapsed in `<details>` rather than bloating the main flow.

**Tests.**
- Every behaviour change comes with tests.
- Normalization uses golden fixtures in `fixtures/otlp/`.
- Storage needs crash-recovery and concurrency tests.
- `CETRA_BLESS_SCHEMA=1` makes `catalog::db::tests::the_schema_matches_the_committed_dump` rewrite `crates/storage/src/catalog/schema.txt` instead of comparing it; then update spec 03 § 4 by hand (R M8).
- `CETRA_DOCS_WRITE=1` makes `cli_reference_is_up_to_date` rewrite the site's CLI reference, and `sql_schema_reference_is_up_to_date` its SQL schema reference (`just docs-gen` runs both); a CLI or schema change commits the regenerated page.
- `skills/cetra/references/` is generated from the docs pages that `skills/references.json` lists. A docs change that touches one of them runs `just docs-gen` and commits the result; `just check-docs` fails otherwise (`skill-references.mjs`). `check-skill.mjs` checks `SKILL.md`'s frontmatter, links and `cetra` subcommands.
- `golden_tests` checks the golden data directories against the current build (R M8): the fresh directory is built once per test process by `golden_tests::fresh_golden_dir()`, and every golden test and `read_cache::tests::the_golden_cache_entry_is_served` uses it; `golden_tests::write_golden_dir` (ignored; `just golden-dir <name>`) writes one into `CETRA_GOLDEN_OUT`.
- The server's `golden_tests` (SF6, D-R-38) builds a scenario server's backup once per process (`golden_tests::fresh_golden_dir()`) and `golden_tests::write_server_golden_dir` (ignored; `just golden-dir <name>`) writes one into `CETRA_SERVER_GOLDEN_OUT`; a `meta.db` format change (spec 04 § Format versions) bumps `META_FORMAT_VERSION`, and from the first public release the golden backups under `fixtures/server/golden/` must keep restoring.
- A format change (spec 03 § 12) bumps `FORMAT_VERSION`; from the first public release the golden directories under `fixtures/storage/golden/` must keep opening; `just golden-dir <name>` writes one.
- `CETRA_CRASH_ITERATIONS=N just test` runs the storage crash harness longer (default 25).
- `CETRA_CONCURRENT_CASES=N just test` runs more cases of the storage's concurrent model test (default 4 or less, set by measurement). `just stress [secs]` runs its stress test; `CETRA_STRESS_LANES`, `_READERS`, `_WORKERS`, `_REMOTE` and `_SEED` tune it, and the seed is printed so a run's op lists can be repeated (not its interleavings).
- `CETRA_LOSSY_SEEDS=N just test` runs each lossy crash point with N seeds (default 1).
- `just lazyfs` runs the crash children and a short ingest on a LazyFS mount, and drops unsynced data at each crash (D-R-5). It needs FUSE 3 and `user_allow_other` (`tools/lazyfs/README.md`).
- `CETRA_HOOK_CRASH_CASES=N just test` runs N model cases that crash inside their last operation (default 25; the last of the 26 pairs is not in the default run).
- `CETRA_MODEL_CASES=N` sets the case count of the storage model test (`model_tests::storage_matches_the_model`, default 8); `just model N` runs it in release mode. `model_tests::storage_matches_the_model_in_interval_mode` (the `wal.sync` interval variant) runs `max(N/2, 2)` cases, and `just model` matches it too, since the filter is a substring. It is separate from `CETRA_PROPTEST_CASES`, which sets the count of the cheap property tests of otel and eval: one model case costs about a second, so one variable for both would make a high count unusable.
- `CETRA_MODEL_S3_CASES=N` sets the case count of the S3-mode model test (`model_tests::storage_matches_the_model_on_s3`, default 8: six debug runs took 11 s to 32 s); `just model-s3 N` runs it in release mode with the statistics on.
- `CETRA_METAMORPHIC_CASES=N` sets the case count of `cetra-query`'s metamorphic equivalence and SQLancer TLP harness (`crates/query/tests/verify/`, default 64; optional `CETRA_METAMORPHIC_SEED`); `just metamorphic N` runs it in release mode (track QE M9).
- `cetra-query`'s verification integration tests live in one binary, `crates/query/tests/verify/`: `slt` runs the curated `sqllogictest` corpus in `crates/query/tests/slt/`, and `metamorphic` the equivalence and TLP harness.
- Storage's integration tests that `cargo test` runs are modules of one binary, `crates/storage/tests/it/` (one relink per storage edit, not one per file); add new ones there, and select one with `--test it -- <module>::`. The benchmarks and S3 probes (`ingest_bench`, `trace_bench`, `s3_chaos`, `s3_probe`) are `test = false` targets: they build only when named with `--test`, and `just lint` names them because `--all-targets` skips them.
- `CETRA_TEST_S3_ENDPOINT` (with `CETRA_TEST_S3_BUCKET` and the `AWS_*` credentials) runs the storage S3 test against a real S3-compatible server; `crates/storage/tests/it/s3.rs` shows how to start one (D119).
- `CETRA_TEST_S3_REGION` and `CETRA_TEST_S3_PATH_STYLE` adapt it to a remote provider (R M4).
- `CETRA_MODEL_S3_REMOTE=1` runs the S3-mode model test against the `CETRA_TEST_S3_*` bucket, in a prefix of its own, and deletes the prefix's objects after each case (`just model-s3 N` with it; R M4).
- `crates/storage/tests/s3_probe.rs` probes what our S3 code relies on against a real provider. Its tests are `#[ignore]`d and skip without `CETRA_TEST_S3_ENDPOINT`: `cargo test --release -p cetra-storage --all-features --test s3_probe -- --ignored --nocapture` (R M4).
- `CETRA_TEST_TOXIPROXY` (with `CETRA_TEST_S3_*` and optionally `CETRA_TEST_TOXIPROXY_TOKEN`) runs `just s3-chaos`; `crates/storage/tests/s3_chaos.rs` shows how to start toxiproxy and Versity Gateway.
- `CETRA_BENCH_CORPUS` overrides the benchmark corpus path. `CETRA_TEST_S3_REGION` and `CETRA_TEST_S3_PATH_STYLE` also configure the benches and the soak. `CETRA_SOAK_*` configure the soak (`crates/storage/tests/it/soak.rs`).
- New configuration keys should be documented in `website/src/content/docs/docs/self-hosting/configure.mdx` in the same PR.
- The docs checks run in `just check-docs` (`website/scripts/`, plain Node, unit tests by `node --test`): `check-terms.mjs` (banned terms, description length), `check-samples.mjs` (every code block tested or marked untested), `check-env-vars.mjs` (every `CETRA_*` name exists), `check-integrations.mjs` (every integration page has a row in the index), `check-screenshots.mjs` (shots and PNGs match), and `starlight-links-validator` (internal links and anchors, during the build). The generated pages are the API reference (from `openapi.json`), the changelog (from `CHANGELOG.md`, git-ignored) and, from Rust tests, the CLI and SQL schema references.
- Python samples of the site run in `sdks/python/tests/test_examples.py` and TypeScript samples in `sdks/typescript/src/examples.test.ts`; the SDK reference pages are checked against the exports by `just check-py` and `just check-ts`.
- Tests cover the current behaviour only.
- UI tests use the MSW mocks from `fixtures/api/`; a page test overrides an endpoint with `server.use` instead of mocking modules.
- Captured OTLP fixtures are recorded with `just capture` (tools/capture) and never edited by hand; `just check-capture` before committing one. Every capture runs in a network namespace with only loopback (`unshare --user --net`, D-IN-26 item 11), so no scenario reaches the internet; the capture needs unprivileged user namespaces, `ip` (iproute2) and a tmpfs mount on `/root`, and captures are not run in CI. A capture scenario whose packages cannot share `tools/capture/py`'s lock lives under `tools/capture/envs/<env>/scenarios/` (D-IN-26). A scenario that tolerates a provider probe (`GET /responses`, `POST /api/show`, `GET /models/<id>`) lists it in `tolerated_probes`; otherwise the mock counts the probe as an error.
- A fuzz crash is fixed with its input in `fuzz/regressions/<target>/` and a named unit test. `just test` replays every corpus and regression on stable. Regressions are never passed to libFuzzer, and a crashing input never goes into `fuzz/corpus/`.

**Reference implementations.** The competitors' source code is checked out in `/home/sebastien/github/{lmnr,phoenix,langfuse,langwatch,helicone,opik,mlflow}`. Read it to compare designs and learn from their mistakes. Never copy code from it.

## Layout

```
crates/
  column/    cetra-column   pure-Rust columnar in-memory batches, encodings, memory pool,
                             and binary framing                                       (track QE)
  core/      cetra-core     shared contracts: IDs, enums, names, messages, Span/Score,
                             cetra-column schemas + batch conversion, OpenAPI schemas,
                             no config (D59)                                          (spec 01)
  otel/      cetra-otel     OTLP decode, normalization, media, truncation, cost      (spec 02)
  eval/      cetra-eval     evaluator execution: checks, mapping, templates, judges,
                             webhooks, judge traces                                   (spec 06)
  query/     cetra-query    pure-Rust SQL & Filter DSL parser, vectorized expressions,
                             Shape B SQL planner, and push-pipeline executor          (specs 03, 05)
  format/    cetra-format   pure-Rust columnar storage format (.cetra files, .ctpk chunk
                             packs, Apache-2.0, publish = true, MSRV 1.88, D-CF-3)    (spec 03)
  storage/   cetra-storage  WAL, memtable, .cetra/.ctpk files (.parquet SQL export),
                             catalog (catalog.db), compaction, deletion, ScanSource
                             adapters, product reads, SQL execution                 (specs 03, 05)
  token/     cetra-token    signed licence, org and control-plane tokens (Elastic-2.0, D-P-26)
  saml/      cetra-saml     SAML 2.0 SP: IdP metadata, AuthnRequest, response validation (Elastic-2.0, D-SA-14)
  server/    cetra-server   API, auth, metadata DB, evaluation, alerts, email, MCP   (specs 04, 06–09)
  cli/       cetra-cli      the `cetra` binary                                       (spec 09 § CLI)
  ui/        cetra-ui       the web UI embedded at build time (D-G-18, D-G-35)
web/                         React UI (Vite, TanStack, shadcn/ui, pnpm)               (spec 11)
website/                     docs site and landing page (Astro, Starlight)            (docs/plans/docs-site)
sdks/python/                 Python SDK (uv)                                           (spec 10)
sdks/typescript/             TypeScript SDK (pnpm)                                     (spec 10)
node-cli/                     the cetra-cli package (npx @cetra-ai/cli): init, query, login, spend (D-AO-2)
agentwaste/                    the standalone agentwaste package (npx agentwaste): offline local spend and waste analyzer sharing node-cli's spend engine
skills/                      the cetra agent skill (skills/cetra/), its reference list and plugin manifests; mirrored to cetra-ai/skills (D-AO-9)
fixtures/otlp/               OTLP fixtures shared by Rust golden tests and SDK tests  (spec 02 § Testing)
fixtures/storage/golden/     golden data directories, written from the first stable release on (track R M8, spec 03 § 12)
fixtures/server/golden/      golden server backups (meta.db, catalog.db, secret.key, manifest, socket lines), written
                             from the first stable release on (SF6, D-R-38, spec 04 § Format versions)
fixtures/api/                example API responses (UI mocks), checked against the server types (spec 09)
fixtures/saml/               test IdP keys and certificates for cetra-saml (track SA)
fixtures/scim/               SCIM requests in the shape Okta and Entra ID send, replayed in tests (track EA M6; written from the vendors' documentation, not validator runs)
tools/                       dev tools (fixture capture, benchmarks); not shipped
tools/bench/                 benchmark harnesses: `platform/` (`cetra-bench-gen`, setups, driver), `format/` (standalone `cetra-format-bench`), and `compare.py`
tools/soak/                  soak plots (uv)
tools/sql-diff/              DuckDB differential SQL harness (`cetra-sql-diff` + Python runner, uv, track QE M9)
tools/capture/               fixture capture: mock provider, OTLP receiver, scenarios (B2); `harness/` (the Python harness package), `envs/<env>/` (scenario environments), the Java scenario reactor `java/` and .NET projects `dotnet/` (M8), and the tool projects `litellm-proxy/`, `langflow/`, `n8n/`, `promptfoo/` (D-IN-26)
tools/e2e/                   run.sh for just e2e: a real cetra serve and both SDK suites (D-G-20)
fuzz/                        cargo-fuzz targets (nightly only), committed corpus and regressions (track R M3)
docs/                        decisions, specs, benchmarks, plans, research
```

**Crate dependency graph (enforced):**
- `column` depends on no workspace crate.
- `format` depends on no workspace crate.
- `core` depends only on `column`.
- `query` depends only on `column`.
- `otel` depends only on `core`; `storage` depends on `core`, `column`, `query` and `format`. **They never depend on each other**, so they can be built in parallel; `server` connects them.
- `eval` depends on `core` and `otel`.
- `token` depends on no workspace crate. `server` and `tools/license` use it, and so does the control plane (by git commit).
- `saml` depends on no workspace crate. `server` uses it from track SA's M2, and so does the control plane (by git commit).
- `server` depends on `core`, `column`, `otel`, `storage`, `eval`, `token` and `saml`; `cli` depends on `server`, `core` and `ui`.
- `ui` depends on no workspace crate.
- A `tools/` crate is never a dependency of a shipped crate. It may be a dev-dependency, for tests only: `cetra-cli`'s end-to-end test uses `cetra-capture`'s mock provider (D-I-43).

## Parallel work and ownership

Several sessions may work at the same time, each in its own git worktree and branch.

- **Only edit the directories your brief names.** If you need a change elsewhere, say so in your report instead of making it.
- **`cetra-core` is a shared contract.** Don't change its public types unless your brief allows it. Request the change, and the coordinating session makes it.
- The same goes for the root `Cargo.toml`: add a dependency only when your work needs it. Never change existing pins unless your brief says so.
- Keep changes on your own branch; don't merge other branches into it.
- A PR that changes a track's status updates its row in `docs/roadmap.md`.

## Commands

Run everything through `just`:

| Command | What it does |
|---|---|
| `just check` | Rust, web, Python SDK, TypeScript SDK, cetra-cli and the docs site (D79); **must pass before every commit** |
| `just check-rust` | format check, clippy (`-D warnings`), tests, `ee` licence headers, format boundary, golden directories, cargo-deny's bans, licences and sources (D196) |
| `just check-web` | web lint, types, tests, production build |
| `just check-web-static` · `just test-web-shard <k> <n>` | `check-web` without the tests (CI's `web` job) · shard `k` of `n` of the web tests (CI's `web-test` matrix) |
| `just check-docs` | docs site: lint, script tests, types, content checks, build with link validation |
| `just check-release` | build-release, then check the UI is embedded |
| `just check-py` | Python SDK format, lint, types, tests |
| `just check-ts` | TypeScript SDK lint, types, tests, package exports |
| `just check-cli-js` | cetra-cli: lint, types, build, tests, package lint |
| `just check-agentwaste` | agentwaste: lint, types, build, tests, package lint |
| `just cli-smoke <tarball>` | install a packed cetra-cli and run --version |
| `just agentwaste-smoke <tarball>` | install a packed agentwaste and verify --version, --help, and empty --json |
| `just fmt` | format Rust, the web and TypeScript SDK (Biome), and the Python SDK (ruff) |
| `just lint` | clippy, warnings as errors |
| `just test` | all Rust tests: cargo-nextest for the unit and integration tests and the crash harness, `cargo test --doc` for the doctests |
| `just test-shard <k> <n>` | shard `k` of `n` of the nextest tests (`slice:` partition), the last with the crash harness; CI's `rust-test` matrix runs one per job, and `rust-lint` runs `just test-doc` |
| `just model [cases]` | the storage model test with more cases, in release mode (D-R-14) |
| `just model-s3 [cases]` | the storage model test on a remote store with injected S3 faults, in release mode (R M4) |
| `just s3-chaos` | the S3 fault tests through toxiproxy in front of an S3 endpoint (R M4) |
| `just lazyfs` | the storage crash tests and a short ingest on a LazyFS mount, which drops unsynced data at each crash (R2.12, D-R-5); needs FUSE 3 (`tools/lazyfs/README.md`) |
| `just eval-live` | opt-in live provider tests; ignored by `just check` (D167) |
| `just stress [secs]` | the storage's concurrent model stress test, release mode (track R M6) |
| `just golden-dir <name>` | write a golden data directory from the current build into `fixtures/storage/golden/<name>` (track R M8, D-R-29) and a golden server backup into `fixtures/server/golden/<name>` (SF6, D-R-38); `scratch` for a look, a version at a release |
| `just check-golden` | fail a branch that deletes a released golden directory or a `RELEASES` line, against `origin/main` (spec 03 § 12, D-R-30); skipped without `origin/main`; in `check-rust` |
| `just deny` | supply-chain checks (advisories, bans, licences, sources; D-P-3); the release workflow runs it before publishing (D196) |
| `just deny-policy` | cargo-deny's bans, licences and sources only; in `just check-rust` and CI (D196) |
| `just check-ee` | the `ee` licence files and SPDX headers (D-P-2) |
| `just check-format-boundary` | verify `cetra-format`'s `Apache-2.0` boundary, zero workspace deps, and zero `arrow` in default-feature `cetra-cli` (D-CF-3, D-ST-1) |
| `just format-msrv-toolchain` · `just check-format-msrv` | install Rust `1.88.0` and check `cetra-format` compiles on its published MSRV |
| `just deny-advisories` | RustSec advisories only; CI's nightly `advisories` job (D196) |
| `just assert-clean` | fail if the working tree changed; CI runs it after each job |
| `just ts-smoke <tarball>` | load a packed TS SDK from ESM and CommonJS |
| `just check-workflows` | lint and audit GitHub Actions workflows (actionlint, zizmor) |
| `just openapi` | regenerate `crates/server/openapi.json` and `web/src/api/schema.gen.ts` |
| `just docs-gen` | regenerate the site's generated pages (the CLI reference, D-W-7) and the skill references (D-AO-8) |
| `just skills-mirror <dir> [--push]` | copy the agent skill and its manifests into a checkout of cetra-ai/skills; `--push` commits and pushes (D-AO-9) |
| `just web-dev` | web dev server with the API mocked from `fixtures/api` |
| `just web-dev-server` | web dev server proxied at the real API |
| `just docs-dev` | docs site dev server on http://localhost:4321 |
| `just docs-deploy <branch>` | build the site and deploy it to Cloudflare Workers (D-W-3): production for `main`, a Preview for `pr-<number>`; CI does it |
| `just docs-screenshots [names]` | rewrite the docs' UI screenshots from the web UI on its mocks (D-W-12); needs Chromium |
| `just docs-links` | check the docs site's external links with lychee (D-W-13); the weekly `links` job runs it |
| `just run <args>` | run the `cetra` binary |
| `just fuzz <target> [secs]` · `just fuzz-all [secs]` | fuzz one target, or every target in turn, growing its committed corpus (track R M3) |
| `just fuzz-seed` | write the fuzz seed files from the test fixtures (track R M3) |
| `just fuzz-cmin` | minimize every corpus, then fit the size and file-count budgets |
| `just fuzz-lock` · `just fuzz-tools` | write `fuzz/Cargo.lock` from the root lock · install the fuzz toolchain and cargo-fuzz |
| `just capture <group>/<case>` | record an OTLP fixture from a scenario, in a loopback-only network namespace (D-IN-26 item 11), e.g. `just capture openinference/openai-chat-tool` |
| `just capture-all` | recapture every scenario, in the loopback-only namespace |
| `just check-capture` | lint and type-check the capture scenarios, then recapture every scenario in the loopback-only namespace and compare (timing excluded) |
| `just capture-tools` | download the pinned gateway binaries and install the LiteLLM Proxy, Langflow, n8n and Promptfoo tools and the scenario environments into `target/capture-tools` (checksummed; Linux x86_64) |
| `just fetch-corpus` | download the pinned benchmark corpus (OpenAssistant oasst2, Apache-2.0) into `target/bench-corpus` |
| `just bench-format [suite] [mode]` | run columnar format benchmarks (`suite`: `core`, `external`, `lance`, `peak_mem`, `all`; `mode`: `local`, `r2-direct`, `r2-cache`) |
| `just bench-storage [which]` | run `cetra-storage` benchmarks (`ingest`, `trace`, `all`) in release mode |
| `just bench-platform-smoke [spans]` | run a fast local `cetra serve` benchmark smoke test |
| `just bench-compare <base> <head> [suites]` | compare two git refs across benchmark suites (`tools/bench/compare.py`) |
| `just check-bench` | lint, type-check, and unit-test benchmark tooling (manual, like `check-soak-plot`, outside `just check`) |
| `just soak` | the storage soak (D-R-11), configured by `CETRA_SOAK_*` |
| `just soak-plot <out>` | plots and a summary table of a soak run |
| `just check-soak-plot` | lint and type-check `tools/soak` |
| `just metamorphic [cases]` | `cetra-query` metamorphic equivalence and SQLancer TLP sweep, release mode (track QE M9) |
| `just sql-diff [cases] [seed]` | differential SQL campaign of `cetra-query` against DuckDB (`tools/sql-diff/`, track QE M9) |
| `just check-sql-diff` | build `cetra-sql-diff`, lint, type-check and unit-test `tools/sql-diff/py`, and run a 50-query + `.slt` smoke diff (outside `just check`) |
| `just e2e` | build the web, run the Rust e2e tests with the UI embedded, then the Python and TypeScript SDK suites against a real `cetra serve` |
| `just dist <target>` | release archive of one target into `target/dist` (and the image context on Linux) |
| `just image [tag]` · `just image-smoke [tag]` | build and smoke-test the Docker image from `target/dist` |
| `just compose-smoke [tag] [s3]` · `just helm-check` · `just helm-smoke [tag]` · `just install-smoke` | packaging smoke tests (D-N-13) |
| `just versions-check` | the chart and compose files carry the workspace version |
| `just release-prep <version>` | set a release version everywhere and date the changelog (D-N-5) |
| `just check-packaging-lint` | cheap packaging checks (versions, chart, compose files, Biome); CI's `packaging` job (D-N-13) |
| `just check-packaging` | full packaging checks on x86_64 Linux (archive, image, compose, chart, install script); `packaging.yml` on main and weekly (D-N-13) |

Required tools:
- `rustup` (the toolchain is pinned in `rust-toolchain.toml`)
- `just`
- `cargo-deny` (`cargo install cargo-deny --locked`)
- `cargo-nextest` 0.9.127 or later (`cargo install cargo-nextest --locked`); `just test` runs the tests with it
- Node (version in `.node-version`)
- `pnpm` (version in the root `package.json` `packageManager`)
- `uv`
- `actionlint` and `zizmor` (only when editing `.github/`)
- for fuzzing: the nightly toolchain and cargo-fuzz 0.13.2 (`just fuzz-tools`)
- for captures, `just capture-tools` downloads Temporal CLI, Bifrost, aigw and Envoy into `target/capture-tools` (pinned, checksummed), installs the LiteLLM Proxy environment (`tools/capture/litellm-proxy`, locked), Langflow (`tools/capture/langflow`), the n8n and Promptfoo tools (`tools/capture/{n8n,promptfoo}`, pnpm-locked) and the Python environments under `tools/capture/envs/` (uv-locked); it also fetches the pinned JDK, Maven and .NET SDK and builds the Java and .NET capture scenarios with them (`build-jvm-dotnet.sh`)
- for packaging (`just dist`, `just check-packaging`): `musl-tools` (Linux), `cargo-auditable` 0.7.7, `cargo-about` 0.9.3 (`--features cli`), Docker Engine 25+ with Compose 2.24+, helm 4.3.1, kubeconform 0.8.0; kind 0.33.0 and kubectl for `just helm-smoke`

## CI

`.github/workflows/ci.yml` runs on every pull request and every push to `main`. `ci-ok` is the required status.

CI runs the `just` recipes from the table. A branch that passes `just check` locally and leaves a clean tree passes CI, except for the runtime matrix (Python 3.15, Node 22.12). The `packaging` job runs `just check-packaging-lint`; the full `just check-packaging` runs in `packaging.yml` on pushes to `main` and weekly, outside `ci-ok` (D-N-13).

`.github/workflows/nightly.yml` runs nightly and on demand, outside `ci-ok`: each fuzz target for 10 minutes, the docs site's external links and the RustSec advisories (D196). A failed run opens or updates one issue labelled `nightly` (track R M3). The model, stress and LazyFS jobs join it when their recipes land.

Actions are pinned by commit SHA with the tag in a comment; Dependabot updates them. Never use a tag or branch reference.

Workflow `run:` steps call `just` recipes. New checks go into the `justfile` first.

Updated by hand: `rust-toolchain.toml`, `.node-version`, `packageManager`.

## Naming

Crates are prefixed `cetra-`. The binary is `cetra`, env vars use the `CETRA_` prefix, and span attributes use the `cetra.*` namespace. API keys are `sk-cetra-…`, `pk-cetra-…`, `pat-cetra-…` and `scim-cetra-…`.

The product was renamed from the working name `llmobs` to `cetra` mechanically (D46). Keep the name in as few places as practical, e.g. one constant for the attribute prefix.

## Commits and reports

- Small commits with a short imperative subject (e.g. `Add WAL group commit`). One sub-phase gives one commit unless the plan says otherwise.
- Don't commit generated artifacts (`target/`, `node_modules/`, `dist/`, `.venv/`).
- A user-visible change adds a line to `CHANGELOG.md` § `[Unreleased]` (`Added`, `Changed`, `Fixed`, `Removed`); one that needs action on upgrade goes under `### Upgrade notes` (D-N-5).
- A user-visible change updates its page under `website/src/content/docs/docs/` in the same PR.
- When you finish, report:
  - what was done;
  - any deviation from the plan or spec, and why;
  - the exact versions you chose for any new dependency;
  - anything left undone or unverified.
