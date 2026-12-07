<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/brand/cetra-logo-on-dark.svg">
  <img alt="cetra" src="assets/brand/cetra-logo.svg" height="64">
</picture>

### Open-source LLM & AI agent observability in one Rust binary.

40k spans/s ingest · 13.5 ms search on 1M spans · 87 MiB idle RAM · zero ClickHouse

**[Start free](https://app.cetra.sh/signup?ref=github-readme)** · **[Live interactive demo](https://cetra.sh/)** · [Self-host](https://cetra.sh/self-hosting/) · [Docs](https://cetra.sh/docs/) · [Benchmarks](https://cetra.sh/benchmarks/) · [Compare](https://cetra.sh/compare/)

[![Release](https://img.shields.io/github/v/release/cetra-ai/cetra?label=release)](https://github.com/cetra-ai/cetra/releases)
[![PyPI](https://img.shields.io/pypi/v/cetra-sdk?label=pypi%20cetra-sdk)](https://pypi.org/project/cetra-sdk/)
[![npm](https://img.shields.io/npm/v/@cetra-ai/sdk?label=npm%20%40cetra-ai%2Fsdk)](https://www.npmjs.com/package/@cetra-ai/sdk)
[![Licence: MIT core](https://img.shields.io/badge/licence-MIT%20core-blue)](LICENSE)

<br>

<a href="https://cetra.sh/">
  <img src="assets/readme/hero-trace.png" alt="cetra timeline waterfall showing a support-agent trace with an Anthropic 429 rate-limit error, GPT-4.1 fallback, span costs, scores and message inspector." width="900">
</a>

<sub>Try the live interactive demo directly on <a href="https://cetra.sh/">cetra.sh</a>, no signup required.</sub>

</div>

## Why cetra

- **Single Rust binary.** Ingestion, columnar storage, SQL engine, evals, alerts, MCP and UI in one process. Local disk or S3.
- **OpenTelemetry native.** OTLP/HTTP and gRPC, normalizing `gen_ai.*`, OpenInference, OpenLLMetry and 80+ SDKs automatically.
- **AI agents & coding agents.** Nested agent/tool timelines, plus `cetra agents setup` for 10 coding agents (with `--no-content` privacy).
- **Evals, issues & SQL built in.** Online LLM judges, experiment diffs, regression clustering, SQL console, alerts and read-only MCP.

## Benchmarks (1M spans)

Same 6-core Linux VM (94 GiB RAM, SSD), 1M realistic spans (7.4 KiB/span from `oasst2`, median of 3 runs, 2026-12-02). Harness: [`tools/bench/platform`](tools/bench/platform).

| Metric | **cetra** | Langfuse 4.86 | Laminar 2026-11-28 | Phoenix 22.0.1 |
|---|---|---|---|---|
| Self-hosted footprint | **1 process** | 7 containers | 7 containers | 2 containers |
| Sustained ingest (600 s) | **40,281 spans/s** | 1,000 spans/s | 500 spans/s | 150 spans/s |
| Live visibility lag (at half top rate) | **16.7 ms** (21k/s) | 1,111 ms (500/s) | 522 ms (250/s) | 326 ms (75/s) |
| Full-text search (`"machine learning"`) | **13.5 ms** | 541 ms | 353 ms | Timed out (> 120 s) |
| Unspaced CJK search (`"人工智能"`) | **52.0 ms** (299 hits) | 19.6 ms (0 hits) | 17.4 ms (0 hits) | Timed out (> 120 s) |
| 4-user mixed concurrency | **179 req/s** | 10.9 req/s | 11.1 req/s | 1.03 req/s |
| Idle memory (cold start) | **86.7 MiB** | 2.9 GiB | 835 MiB | 525 MiB |
| Disk on 1M spans (settled) | **870 MiB** | 10.7 GiB | 24.0 GiB | 8.6 GiB |
| Restart with 1M spans | **0.5 s** | 47.3 s | 49.5 s | 31.9 s |

Full methodology and charts: [cetra.sh/benchmarks](https://cetra.sh/benchmarks/) · [1M-span benchmark writeup](https://cetra.sh/blog/1m-span-llm-observability-benchmark/).

## Inside cetra

<table>
  <tr>
    <td width="50%"><b>Coding-agent spend by repo and model</b><br>Track 10 coding agents with one CLI command and optional <code>--no-content</code> privacy.<br><br><a href="https://cetra.sh/coding-agents/"><img src="assets/readme/coding-agents.png" alt="Coding agents dashboard showing 7-day cost per repository and cost by model donut chart."></a></td>
    <td width="50%"><b>Vectorized SQL over every trace and span</b><br>Query tokens, costs, scores and metadata from the UI, REST API, Parquet export or MCP.<br><br><a href="https://cetra.sh/opentelemetry/"><img src="assets/readme/sql-console.png" alt="cetra SQL console querying trace correctness and cost per answer across releases."></a></td>
  </tr>
  <tr>
    <td><b>Side-by-side experiment comparison</b><br>Compare prompt and model runs against datasets with score deltas and item-level diffs.<br><br><a href="https://cetra.sh/llm-evaluation/"><img src="assets/readme/experiments.png" alt="Experiment comparison showing improved score deltas and item-by-item pass/fail diffs."></a></td>
    <td><b>Automatic issue clustering and regressions</b><br>Group errors and low eval scores into triaged issues with affected users and regression markers.<br><br><a href="https://cetra.sh/ai-agents/"><img src="assets/readme/issues.png" alt="Issue detail view showing 14-day occurrences chart with Resolved and Regressed markers and failing examples."></a></td>
  </tr>
</table>

Also built in: prompt versioning & playground, budgeted online LLM judges, annotation queues, Slack/email/HMAC alerts, in-app AI assistant, GDPR erasure and Enterprise SSO/SCIM.

## Get started

### 1. cetra Cloud

[Sign up free](https://app.cetra.sh/signup?ref=github-readme-start) in EU or US. Free plan includes 100k spans + scores/month, no credit card required; paid plans start at $30/month with unlimited seats ([pricing](https://cetra.sh/pricing/)).

### 2. Self-host in one command

```bash
curl -fsSL https://cetra.sh/install.sh | sh
cetra serve
```

Or with Docker:

```bash
docker run -p 8080:8080 -p 4318:4318 -v cetra-data:/data \
  -e CETRA_PUBLIC_URL=http://localhost:8080 \
  ghcr.io/cetra-ai/cetra:latest
```

Open the setup link logged at startup. Listens on `:8080` (UI, API, OTLP/HTTP), `:4318` (OTLP/HTTP) and `:4317` (OTLP/gRPC). For Kubernetes, S3 and backups, see the [self-hosting guide](https://cetra.sh/docs/self-hosting/deploy/).

> Release builds send one anonymous daily heartbeat (`CETRA_TELEMETRY=off` to disable; fields documented in [Telemetry](https://cetra.sh/docs/self-hosting/security-and-telemetry/#telemetry-and-crash-reports)).

### 3. Instrument an app or coding agent

**Guided setup:**

```bash
npx @cetra-ai/cli@latest init
```

**Python SDK** (TypeScript, OpenTelemetry, LangChain, Vercel AI SDK, LiteLLM and 80+ more in [integrations](https://cetra.sh/integrations/)):

```bash
pip install cetra-sdk
```

```python
import cetra

cetra.init()  # reads CETRA_API_KEY and CETRA_BASE_URL


@cetra.observe()
def answer(question: str) -> str:
    return llm(question)
```

**Coding agents** (Claude Code, Codex CLI, Gemini CLI, Copilot, Qwen Code, OpenCode, Goose and more):

```bash
export CETRA_INGEST_KEY="<SK_CETRA_KEY>"
cetra agents setup claude-code          # pass --no-content for metadata-only telemetry
```

## How cetra compares

| | **cetra** | Langfuse | Laminar | Phoenix | LangSmith | Opik |
|---|---|---|---|---|---|---|
| Self-hosted stack | **1 Rust binary** | 7 containers | 7 containers | 2 containers | Enterprise add-on | 8 containers |
| Self-hosted licence | **MIT core** | MIT (`ee/` commercial) | Apache-2.0 (Signals need licence) | Elastic 2.0 | Proprietary | Apache-2.0 |
| OpenTelemetry | **HTTP & gRPC** | HTTP only | HTTP & gRPC | HTTP & gRPC | HTTP only | HTTP only |
| Built-in SQL console | **Yes** | No | Yes | No | No | No |
| Coding-agent CLI setup | **10 agents (`--no-content`)** | Manual | Manual | Manual | Manual | Manual |
| Issue clustering | **Yes (MIT)** | No | Signals (licence self-hosted) | No | Plus and up | No |
| Alerts | **Slack, email, webhook** | Slack, PagerDuty, webhook | Email, Slack (Signals) | Arize AX only | Slack, PagerDuty | Slack, PagerDuty, webhook |
| Free cloud tier | **100k units/mo** | 50k units/mo | 1 GB, 7-day retention | Free tier | 5k traces/mo | 25k spans/mo |

<sub>Full feature matrices and cited sources: [cetra.sh/compare](https://cetra.sh/compare/).</sub>

## Engineering deep dives

- [Benchmarking LLM observability at 1M spans](https://cetra.sh/blog/1m-span-llm-observability-benchmark/)
- [Replacing seven containers with one Rust binary](https://cetra.sh/blog/replacing-seven-containers-with-one-rust-binary/)
- [OTel GenAI vs. OpenInference vs. OpenLLMetry](https://cetra.sh/blog/opentelemetry-genai-openinference-openllmetry-guide/)
- [Tracking coding-agent spend across engineering teams](https://cetra.sh/blog/tracking-coding-agent-spend-across-engineering-teams/)

## Licence

Core platform: [MIT licence](LICENSE) (self-host free with no limits on volume, seats or retention). Enterprise access controls (`crates/server/src/ee/`, `crates/token/`, `crates/saml/`, `web/src/ee/`, `tools/license/`): Elastic License 2.0. [cetra Cloud](https://cetra.sh/pricing/) funds development.

## Links

[Docs](https://cetra.sh/docs/) · [API reference](https://cetra.sh/docs/reference/api/overview/) · [Issues](https://github.com/cetra-ai/cetra/issues) · [Status](https://status.cetra.sh) · [Contributing (`AGENTS.md`)](AGENTS.md) · [hello@cetra.sh](mailto:hello@cetra.sh)
