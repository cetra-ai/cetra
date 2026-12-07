---
title: "Tracking coding-agent spend across engineering teams"
description: "Instrument 10 coding agents with one CLI command, query API-equivalent spend by repo and branch in SQL, and alert on runaways without leaking source code."
date: "2026-12-03"
category: "Engineering"
author: "cetra team"
ogTagline: "Claude Code, Codex, Gemini CLI, Copilot and 6 more agents traced by repo, branch and person."
---

Once an engineering team adopts AI coding agents alongside API-backed apps, spend fragments fast. One developer runs Claude Code on a monolith migration, another uses Codex CLI or OpenCode for test generation, and a third uses Gemini CLI or GitHub Copilot in VS Code. At the end of the month you have seat invoices, opaque API bills, and no clear answer to three practical questions: which repositories consume the most tokens, how well prompt caching is holding up, and which sessions are stuck burning tokens on failing tool loops.

Pointing those agents' raw OpenTelemetry exporters at a generic trace collector only gets you halfway there. Each agent emits a different span structure, omits Git repository and branch context, and carries quirks that quietly double-count tokens or break parent-child trees.

`cetra` ships native setup and ingest normalization for **10 coding agents** in the `cetra` CLI, normalizing turns, model calls, tool invocations, inclusive token counts, and API-equivalent costs into the same queryable `traces` and `spans` views used for production applications. You can inspect a live dashboard, Sankey spend flow, and runaway MCP loop trace on the [coding-agent observability page](/coding-agents/).

## Why raw coding-agent OTLP breaks naive dashboards

When we built `crates/otel/src/agents/` and `crates/cli/src/agents/` against real captures from all 10 agents, four problems showed up immediately, none of which show up in vendor quickstarts:

### 1. Coding agents do not attach your Git repo, branch, or engineer to OTLP spans

Claude Code, Codex CLI, Gemini CLI, and Qwen Code emit OTLP spans from the agent binary without knowing which Git repository or branch you are editing, and engineers routinely switch branches or `cd` into another worktree mid-session.

To attribute spend to `metadata['repository']`, `metadata['branch']`, and `user_id`, `cetra agents setup` installs lightweight session hooks (`SessionStart`, `UserPromptSubmit`, `CwdChanged`, or `BeforeAgent`) that invoke `cetra agents hook <agent>`. The hook reads the agent's JSON payload (`session_id`, `cwd`) from stdin, resolves Git repo, branch, and `git user.email`, and posts the mapping to `POST /v1/agent-context` so the ingest normalizer joins it onto incoming spans by `session_id`.

Because a telemetry hook must **never** stall or break a developer's terminal on a flaky VPN or slow network mount, `cetra agents hook` is strictly fail-open (`crates/cli/src/agents/hook.rs`):

- Hard **2-second** total wall-clock budget (`500 ms` stdin cap, `800 ms` `git` cap, `400 ms` reserved for the HTTP POST).
- Writes nothing to `stdout` (diagnostic notes go to `stderr` only).
- Never exits non-zero, even if the server is unreachable.

### 2. Claude Code reports `input_tokens` excluding cached tokens

On `claude_code.llm_request` spans, Claude Code follows Anthropic's raw API semantics: `input_tokens` counts only uncached input tokens, excluding `cache_read` and `cache_creation`. Because coding agents routinely hit 80–95% prompt-cache rates on long sessions, feeding raw Claude Code spans into a backend that expects OTel's inclusive `input_tokens` under-reports total input volume by an order of magnitude and breaks cache-hit calculations (`cache_read / input_tokens > 100%`).

`cetra`'s Claude Code normalizer adds cached tokens back into `input_tokens` at ingest while pricing uncached, cache-read, and cache-write buckets at their separate catalog rates.

### 3. Codex CLI floods internal spans, collides `thread.id`, and disconnects tool calls

Raw Codex CLI OTLP exports include internal Rust tracing spans that drown out real model turns, write an **integer OS thread ID** onto `thread.id` alongside the string conversation `thread.id`, and emit tool dispatches unlinked from the parent `session_task.turn` span.

In `crates/otel/src/agents/codex.rs`, `cetra` discards everything except `session_task.turn` (`llm`) and named `codex.tool.phase = "dispatch"` (`tool`) spans, ignores integer OS `thread.id` values, and deterministically re-links tool spans under their turn using a SHA-256 span ID derived from `turn.id`.

### 4. Goose and OpenClaw double-count token totals if ingested raw

Two agents emit duplicate token summaries on wrapper spans:

- **Goose** writes token counts on a `chat` wrapper span and repeats the exact same counts on its child `stream_response_from_provider` span. `cetra` classifies `chat` as `chain` and `stream_response_from_provider` as `llm` (only `llm` and `embedding` spans contribute usage), counting tokens once.
- **OpenClaw** emits separate `openclaw.model.usage`, `openclaw.diagnostic.phase`, `openclaw.context.assembled`, and `openclaw.gateway.rpc.*` spans alongside model calls. `cetra` drops those redundant diagnostic/usage spans at ingest and converts `openclaw.model_call.time_to_first_byte_ms` into `ttft_ns`.

Without ingest-side deduplication, a team running Goose or OpenClaw sees **2× inflated spend** on every dashboard.

## Rolling out across an engineering team (10 agents)

For a single developer evaluating `cetra`, sign in once and run `cetra agents setup`:

```bash
cetra login
export CETRA_INGEST_KEY=<SK_CETRA_KEY>
cetra agents setup claude-code
```

For a **team-wide rollout** via onboarding scripts, dotfiles, or MDM, developers do not need to run `cetra login` interactively. Passing `--url` (or `CETRA_URL`) together with a shared `ingest`-scoped key configures the agent non-interactively, and `--print` previews every config change before writing:

```bash
export CETRA_URL="https://eu1.cetra.sh"   # or http://cetra.internal:8080 self-hosted
export CETRA_INGEST_KEY="<SK_CETRA_KEY>"

# Audit what will be written before touching local config
cetra agents setup claude-code --no-content --print

# Apply (reads git config --global user.email automatically; override with --user)
cetra agents setup claude-code --no-content
```

> **Note for Copilot CLI:** GitHub Copilot CLI requires an `https://` OTLP endpoint terminated in front of port `4318`. All other agents accept plain `http://` for local or VPC self-hosted servers.

Credentials are stored with `0600` permissions in `agents.toml`, and every change reverses cleanly with `cetra agents remove <AGENT>`.

### Supported coding agents

| Agent slug | How `cetra agents setup` wires it | Attribution in `metadata` |
|---|---|---|
| `claude-code` | `~/.claude/settings.json` + `SessionStart`/`UserPromptSubmit`/`CwdChanged` hooks | `metadata['coding_agent']`, `metadata['repository']`, `metadata['branch']`, `user_id` |
| `codex` | `~/.codex/config.toml` + `~/.codex/hooks.json` (filters internal spans, re-links tools) | `metadata['coding_agent']`, `metadata['repository']`, `metadata['branch']`, `user_id` (Codex omits prompt text on spans) |
| `gemini-cli` | `~/.gemini/settings.json`, `~/.gemini/.env`, `SessionStart`/`BeforeAgent` hooks | `metadata['coding_agent']`, `metadata['repository']`, `metadata['branch']`, `user_id` |
| `qwen-code` | `~/.qwen/settings.json`, `~/.qwen/.env`, `SessionStart`/`UserPromptSubmit` hooks | `metadata['coding_agent']`, `metadata['repository']`, `metadata['branch']`, `user_id` |
| `copilot` | Prints `COPILOT_OTEL_ENABLED`/`OTEL_*` exports or VS Code `settings.json` | VS Code Chat adds `metadata['repository']` & `metadata['branch']`; CLI omits them |
| `pi` | Writes `~/.pi/agent/extensions/cetra.ts` + prints `OTEL_*` exports | `metadata['coding_agent'] = 'pi'`, `session_id` |
| `openclaw` | Installs `@openclaw/diagnostics-otel`, updates `~/.openclaw/openclaw.json` | `metadata['coding_agent'] = 'openclaw'`, `session_id` |
| `opencode` | Writes `plugins/cetra-opencode.ts` + `cetra-opencode.json` (1.x & v2) | `metadata['coding_agent'] = 'opencode'`, `session_id` |
| `goose` | Prints `OTEL_*` shell exports (deduplicates `chat` wrapper tokens) | `metadata['coding_agent'] = 'goose'`, `session_id` |
| `oh-my-pi` | Merges `OTEL_*` into `~/.omp/agent/.env` | `metadata['coding_agent'] = 'oh-my-pi'`, `session_id` |

See the [Claude Code](/docs/integrations/claude-code/), [Codex CLI](/docs/integrations/codex/), [Gemini CLI](/docs/integrations/gemini-cli/), and [GitHub Copilot](/docs/integrations/copilot/) guides for agent-specific caveats.

## API-equivalent pricing vs. seat subscriptions

Be deliberate about what `cost_total` represents. When an engineer runs Claude Code on a Max seat, Codex under a ChatGPT plan, or GitHub Copilot with premium-request multipliers, the vendor does not bill your card per token at public API rates.

`cetra` prices every `llm` span using its [built-in catalog of 3,200+ models](/docs/tracing/cost-and-tokens/), or custom organization/project price overrides for negotiated enterprise discounts and self-hosted vLLM/Ollama models. Treating `cost_total` as **API-equivalent spend** still gives engineering leaders the signal they need:

- **Comparing model mixes:** Measure how much work runs on frontier reasoning models versus faster coding models across teams and repositories.
- **Monitoring prompt-cache efficiency:** Spot workflows where frequent context resets or noisy system prompts drop `cache_read_tokens` and multiply effective input burn.
- **Sizing seat vs. API economics:** Compare per-developer API-equivalent consumption against fixed seat costs before renewing enterprise plans.

## Querying spend, cache health, and runaway loops in SQL

Because coding-agent spans land in the standard `traces` and `spans` tables, you can use the built-in **Coding agents** [dashboard template](/docs/tracing/dashboards/) or run exact queries in [SQL analytics](/docs/tracing/sql-analytics/) and `cetra query`.

Three schema conventions matter when writing queries ([SQL schema reference](/docs/reference/sql-schema/)):

1. Cost columns are `cost_total`, `cost_input`, and `cost_output` (never `total_cost`).
2. Agent, repo, and branch live in the `metadata` map: `metadata['coding_agent']`, `metadata['repository']`, and `metadata['branch']`.
3. `input_tokens` **always includes** `cache_read_tokens` and `cache_write_tokens` (and `output_tokens` includes `reasoning_tokens`), while `cost_total` prices each bucket at its own rate without double-counting.

### 1. API-equivalent spend and cache hit ratio by agent and model (last 7 days)

```sql
SELECT
  metadata['coding_agent'] AS agent,
  model,
  count(*) AS llm_calls,
  sum(input_tokens) AS input_tokens,
  sum(cache_read_tokens) AS cache_read_tokens,
  round(100.0 * sum(coalesce(cache_read_tokens, 0)) / nullif(sum(input_tokens), 0), 1) AS cache_hit_pct,
  round(sum(cost_total), 2) AS api_equiv_usd
FROM spans
WHERE span_kind = 'llm'
  AND metadata['coding_agent'] IS NOT NULL
  AND start_time > now() - INTERVAL '7 days'
GROUP BY agent, model
ORDER BY api_equiv_usd DESC;
```

### 2. Spend and failing tool calls by repository and branch

This covers hook-backed agents (`claude-code`, `codex`, `gemini-cli`, `qwen-code`) and VS Code Copilot, where `metadata['repository']` is attached; agents without Git hooks (`pi`, `openclaw`, `opencode`, `goose`, `oh-my-pi`) appear in Query 1 by `metadata['coding_agent']`:

```sql
SELECT
  metadata['repository'] AS repository,
  metadata['branch'] AS branch,
  count(DISTINCT trace_id) AS turns,
  count(*) FILTER (WHERE span_kind = 'tool' AND status = 'error') AS failed_tools,
  round(sum(cost_total), 2) AS api_equiv_usd
FROM spans
WHERE metadata['coding_agent'] IS NOT NULL
  AND metadata['repository'] IS NOT NULL
  AND start_time > now() - INTERVAL '7 days'
GROUP BY repository, branch
ORDER BY api_equiv_usd DESC
LIMIT 25;
```

### 3. Catching runaway MCP and tool retry loops

A broken local MCP server or failing test runner can make an agent retry the same tool call 3–10 times while context snowballs past 100k tokens. Query `traces` to surface high-cost sessions with repeated span errors:

```sql
SELECT
  session_id,
  user_id,
  metadata['coding_agent'] AS agent,
  metadata['repository'] AS repository,
  count(*) AS turns,
  sum(llm_count) AS llm_calls,
  sum(error_count) AS errors,
  round(sum(cost_total), 2) AS api_equiv_usd
FROM traces
WHERE metadata['coding_agent'] IS NOT NULL
  AND start_time > now() - INTERVAL '24 hours'
GROUP BY session_id, user_id, agent, repository
HAVING sum(error_count) >= 3
ORDER BY api_equiv_usd DESC
LIMIT 20;
```

### Exporting 30-day spend to Parquet for finance or chargeback

Pull team summaries straight from the CLI into a Parquet file for BI tools or internal chargeback notebooks:

```bash
cetra query \
  --project acme/engineering-agents \
  --since 30d \
  --format parquet \
  -o agent-spend-30d.parquet \
  "SELECT user_id, metadata['coding_agent'] AS agent, count(*) AS traces, round(sum(cost_total), 2) AS api_equiv_usd FROM traces WHERE metadata['coding_agent'] IS NOT NULL GROUP BY user_id, agent ORDER BY api_equiv_usd DESC"
```

## Guardrails: alerts and keeping source code off third-party servers

### Rolling spend and error-rate alerts

Configure project [alerts](/docs/platform/alerts/) over rolling windows (`1m` to `24h`) scoped with the Filter DSL expression `metadata['coding_agent'] IS NOT NULL`:

- **`cost` alerts** notify Slack, email, or an HMAC-SHA256 signed webhook (`X-Cetra-Signature`) when rolling 1-hour or 24-hour API-equivalent spend crosses a threshold.
- **`error_rate` alerts** catch broken MCP servers, bad linter hooks, or failing sandboxes before an entire team burns tokens retrying (`min_count = 20` avoids low-volume noise).

Rules require two consecutive clear readings before resolving, preventing alert flap between bursty coding sessions.

### Two composable privacy controls

Sending coding-agent telemetry outside your network raises an obvious security question: what happens to proprietary source code, file diffs, and prompts?

1. **Metadata-only telemetry (`--no-content`):** Passing `--no-content` to `cetra agents setup` disables prompt, response, and tool input/output capture on every agent that exposes content flags (`claude-code`, `gemini-cli`, `copilot`, `qwen-code`, `pi`, `openclaw`, `opencode`, `goose`, `oh-my-pi`; Codex omits prompt text on spans by default). You still get model names, inclusive token counts, cache hit breakdowns, tool names, durations, `cost_total`, and `repository`/`branch`/`user_id` attribution, with zero source code leaving developer laptops.
2. **Self-hosted single binary:** If you want full tool transcripts and prompt inspection without sending code to an external SaaS, run one `cetra` binary inside your own VPC or on a single team server ([self-hosting](/self-hosting/)). Everything stays in your data directory or S3 bucket under an MIT-licensed core with zero limits on volume, seats, or retention.
