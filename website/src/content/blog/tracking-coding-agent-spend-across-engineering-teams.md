---
title: "Tracking coding-agent spend across engineering teams"
description: "Instrument 10 coding agents with one CLI command, query API-equivalent spend by repo and branch in SQL, and alert on runaways without leaking source code."
date: "2026-12-03"
category: "Engineering"
author: "cetra team"
ogTagline: "Claude Code, Codex, Gemini CLI, Copilot and 6 more agents traced by repo, branch and person."
---

Once an engineering team rolls out AI coding agents alongside API-backed workflows, spend fragments fast. One developer runs Claude Code on a monolith migration, another uses Codex CLI or OpenCode for test generation, and a third uses Gemini CLI or GitHub Copilot in VS Code. At the end of the month you have seat bills, opaque API invoices, and no clear answer to three practical questions: which repositories consume the most tokens, how well prompt caching is working, and which agent loops are burning tokens on failing tool calls.

`cetra` ships native OpenTelemetry setup for **10 coding agents** in the `cetra` CLI, normalizing turns, model calls, tool invocations, tokens, and API-equivalent costs into the same queryable `traces` and `spans` views used for production applications.

## One CLI command across 10 coding agents

After creating an `ingest`-scoped API key in **Project Settings → API keys**, sign in once and run `cetra agents setup`:

```bash
cetra login
export CETRA_INGEST_KEY=<SK_CETRA_KEY>
cetra agents setup claude-code
```

For self-hosted deployments, pass `--url http://localhost:8080` (or your internal HTTPS endpoint; Copilot CLI requires `https://` terminated in front of port `4318`). `cetra agents setup` supports 10 agents out of the box:

| Agent slug | How `cetra agents setup` wires it | Repo, branch & person metadata |
|---|---|---|
| `claude-code` | `~/.claude/settings.json` + `SessionStart`/`UserPromptSubmit`/`CwdChanged` hooks | Yes (`metadata.coding_agent`, `repository`, `branch`, person) |
| `codex` | `~/.codex/config.toml` + `~/.codex/hooks.json` (drops internal plumbing spans) | Yes (tokens, cost, tool names; Codex omits prompt text on spans) |
| `gemini-cli` | `~/.gemini/settings.json`, `~/.gemini/.env`, `SessionStart`/`BeforeAgent` hooks | Yes (model calls and tool batches linked by `session_id`) |
| `copilot` | Prints `COPILOT_OTEL_ENABLED`/`OTEL_*` exports or VS Code `settings.json` | VS Code Chat adds `repository` & `branch`; CLI omits them |
| `qwen-code` | `~/.qwen/settings.json`, `~/.qwen/.env`, `SessionStart`/`UserPromptSubmit` hooks | Yes (`metadata.coding_agent`, `repository`, `branch`, person) |
| `pi` | Writes `~/.pi/agent/extensions/cetra.ts` + prints `OTEL_*` exports | `metadata.coding_agent = "pi"` and `session_id` |
| `openclaw` | Installs `@openclaw/diagnostics-otel`, updates `~/.openclaw/openclaw.json` | `metadata.coding_agent = "openclaw"` (deduplicates wrapper totals) |
| `opencode` | Writes `plugins/cetra-opencode.ts` + `cetra-opencode.json` (1.x & v2) | `metadata.coding_agent = "opencode"` and `session_id` |
| `goose` | Prints `OTEL_*` shell exports (ignores duplicate wrapper token totals) | `metadata.coding_agent = "goose"` and `session_id` |
| `oh-my-pi` | Merges `OTEL_*` into `~/.omp/agent/.env` | `metadata.coding_agent = "oh-my-pi"` and `session_id` |

Every hook-backed integration reads `git config --global user.email` by default (override with `--user <EMAIL>`), stores credentials with `0600` permissions in `agents.toml`, supports `--print` to inspect changes before writing, and reverses cleanly with `cetra agents remove <AGENT>`. See the [Claude Code](/docs/integrations/claude-code/), [Codex CLI](/docs/integrations/codex/), [Gemini CLI](/docs/integrations/gemini-cli/), and [GitHub Copilot](/docs/integrations/copilot/) guides for agent-specific caveats.

## Querying spend by agent, repository, and branch in SQL

Because coding-agent telemetry lands in the standard `traces` and `spans` views, you can inspect sessions in the built-in **Coding agents** [dashboard template](/docs/tracing/dashboards/) or run exact aggregations in [SQL analytics](/docs/tracing/sql-analytics/) and `cetra query`.

Three schema details matter when writing queries (documented in the [SQL schema reference](/docs/reference/sql-schema/)):

1. Cost columns are named `cost_total`, `cost_input`, and `cost_output` (there is no `total_cost` column).
2. Agent, repo, and branch tags live in the `metadata` string map: `metadata['coding_agent']`, `metadata['repository']`, and `metadata['branch']`.
3. `input_tokens` **always includes** `cache_read_tokens` and `cache_write_tokens` (and `output_tokens` includes `reasoning_tokens`), while `cost_total` bills cached and reasoning tokens at their separate rates without double-counting.

**API-equivalent spend and cache hit ratio by coding agent and model (last 7 days):**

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

**Spend and failing tool calls by repository and branch:**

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

Or pull the top-spending developer sessions straight from the CLI and export to Parquet for finance or internal chargeback reports:

```bash
cetra query \
  --project acme/engineering-agents \
  --since 30d \
  --format parquet \
  -o agent-spend-30d.parquet \
  "SELECT user_id, metadata['coding_agent'] AS agent, count(*) AS traces, round(sum(cost_total), 2) AS api_equiv_usd FROM traces WHERE metadata['coding_agent'] IS NOT NULL GROUP BY user_id, agent ORDER BY api_equiv_usd DESC"
```

## API-equivalent pricing vs. seat subscriptions

Be deliberate about what `cost_total` represents. When an engineer runs Claude Code on a Max seat, Codex under a ChatGPT plan, or GitHub Copilot with premium-request multipliers, the vendor does not bill your credit card per token at public API rates.

`cetra` prices every `llm` span using its [built-in catalog of 3,200+ models](/docs/tracing/cost-and-tokens/) (or custom organization/project overrides for negotiated enterprise rates or self-hosted vLLM/Ollama endpoints). Treating `cost_total` as **API-equivalent spend** still solves the decisions engineering leaders care about:

- **Comparing model mixes:** Quantify how much work shifts between frontier reasoning models and faster coding models across tasks.
- **Measuring prompt-cache health:** Spot workflows where frequent context resets drop `cache_read_tokens` and drive up effective input token burn.
- **Catching runaway loops:** Identify branches or sessions burning tens of dollars of API-equivalent tokens on repeated failing `Bash` or `exec_command` tool calls.

## Spend and error-rate alerts

Once traces are flowing, configure project [alerts](/docs/platform/alerts/) over rolling windows (`1m` to `24h`) scoped with a Filter DSL expression such as `metadata['coding_agent'] IS NOT NULL`:

- **`cost` alerts** notify Slack, email, or an HMAC-SHA256 signed webhook (`X-Cetra-Signature`) when rolling 1-hour or 24-hour API-equivalent spend crosses a threshold.
- **`error_rate` alerts** catch broken MCP servers, misconfigured linters, or tool sandboxes causing agents to retry endlessly (`min_count = 20` prevents low-traffic noise).

Rules require two consecutive clear readings before resolving, avoiding alert flap when a bursty coding session wraps up.

## Keeping source code off third-party servers

Sending coding-agent traces outside your company raises an obvious question: what happens to repository snippets, file diffs, and proprietary prompts?

You have two independent controls that compose together:

1. **Metadata-only telemetry (`--no-content`):** Passing `--no-content` to `cetra agents setup` disables prompt, response, and tool input/output capture on agents that support content flags (`claude-code`, `gemini-cli`, `copilot`, `qwen-code`, `pi`, `openclaw`, `opencode`, `goose`, `oh-my-pi`). You still receive model names, inclusive token counts, cache hit breakdowns, tool names, durations, `cost_total`, and `repository`/`branch`/`user_id` attribution — with zero source code or prompt text leaving the workstation.
2. **Self-hosted single binary:** If you want full tool transcripts and prompt debugging without sending code to an external SaaS, run one `cetra` binary inside your own VPC or on a single team server (see [self-hosting](/self-hosting/)). Everything stays in your data directory or S3 bucket under an MIT-licensed core with zero limits on volume, seats, or retention.
