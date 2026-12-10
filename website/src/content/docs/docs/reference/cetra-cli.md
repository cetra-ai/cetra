---
title: cetra-cli
description: Every cetra-cli (@cetra-ai/cli) command, option, exit code, file path and environment variable.
---

`cetra-cli` (`@cetra-ai/cli`, Node.js 22.12+) is the lightweight setup and query CLI. Run it with `npx @cetra-ai/cli <command>` or install globally and run `cetra-cli <command>`.

Human messages go to stderr. With `--json`, structured output goes to stdout and never includes keys or tokens.

## Commands

### `cetra-cli init`

Signs in, selects a project, writes `.env`, `.cetra/project.json`, and the cetra agent skill, and prints a setup prompt for your coding agent. When `--url` points to a local port with no running server, it offers to start one. See [Quickstart](/docs/get-started/quickstart/).

```bash
npx @cetra-ai/cli@latest init [--url <URL>] [--project <org/project>] [--dir <PATH>]
```

| Option | Description |
|---|---|
| `--url <URL>` | Server URL. Precedence: `--url` → `CETRA_URL` → `.cetra/project.json` → `https://app.cetra.sh` (redirects to your org's region). Use `http://localhost:<port>` for a local server. |
| `--project <org/project>` | Preselects the project on the browser approval page (ignored when starting a fresh local server). |
| `--dir <PATH>` | Target project directory (must exist; defaults to current directory). |
| `--env-file <PATH>` | Env file path relative to `--dir` (default `.env`). |
| `--agents <LIST>` | Skill destinations: `claude`, `agents`, or `claude,agents` (default). |
| `--no-skill` | Skip installing the agent skill (cannot combine with `--agents`). |
| `--no-browser` | Print the sign-in URL instead of opening a browser. |
| `--yes` | Non-interactive: start a local server without prompting, use `admin@cetra.local` on first start, and replace an existing `CETRA_API_KEY`. |
| `--json` | Emit one JSON object on stdout: `{server, project, env_file, link_file, skills, prompt, traces_url}`. |
| `-h`, `--help` | Show help. |

If `.env` already contains `CETRA_API_KEY`, `init` prompts before replacing it (or preserves it in non-interactive runs without `--yes`). On first start of a local server in a terminal, `init` prints the generated admin password to stderr; otherwise reset it with `cetra admin reset-password <EMAIL>`.

### `cetra-cli query`

Runs one SQL statement against the linked project and prints the rows.

```bash
npx @cetra-ai/cli query "SELECT trace_id, name, start_time, span_count, llm_count, error_count FROM traces ORDER BY start_time DESC LIMIT 5" --since 15m --json
```

Server precedence: `--url` → `CETRA_URL` → the Cloud cell encoded in `CETRA_TOKEN` → `.cetra/project.json` → sole saved server in `credentials.toml`. Project precedence: `--project` → `CETRA_PROJECT` → `.cetra/project.json`. `CETRA_TOKEN` is used when `--url`, `CETRA_URL`, or a cell-encoded `CETRA_TOKEN` selects the server (never sent to `.cetra/project.json` or `credentials.toml`); otherwise the saved token for that server is used.

| Option | Description |
|---|---|
| `--since <DURATION>` | Relative window ending now (`s`, `m`, `h`, `d`; default `24h`). |
| `--from <TIME>` | Window start, RFC 3339 (requires `--to`, conflicts with `--since`). |
| `--to <TIME>` | Window end, exclusive, RFC 3339 (requires `--from`). |
| `--limit <N>` | Maximum rows (`1`–`10000`, default `100`). |
| `--json` | Emit `{"columns": [...], "rows": [...], "truncated": false}` on stdout (unlike Rust `cetra query`, which outputs a bare array of row objects). |
| `--url <URL>` | Server URL. |
| `--project <org/project>` | Target project. |
| `-h`, `--help` | Show help. |

Because JavaScript parses JSON numbers as 64-bit floats, integers above 2^53 (9,007,199,254,740,992) lose precision in both table and `--json` output (timestamps are RFC 3339 strings and unaffected). Cast large integers to `VARCHAR` in SQL (`CAST(counter AS VARCHAR)`) to keep exact digits.

### `cetra-cli login`

Signs in via device flow and saves a 90-day personal access token without touching project files. Re-run when `query` exits with code `4`.

```bash
npx @cetra-ai/cli login [--url <URL>]
```

Server precedence: `--url` → `CETRA_URL` → sole saved server in `credentials.toml` → `https://app.cetra.sh`. Pass `--url` when multiple servers are saved.

| Option | Description |
|---|---|
| `--url <URL>` | Server URL. |
| `--no-browser` | Print the sign-in URL instead of opening a browser. |
| `--json` | Emit `{"server": "<URL>"}` on stdout. |
| `-h`, `--help` | Show help. |

### `cetra-cli spend`

Summarizes local coding-agent spend and token waste across 16 local coding agents (Claude Code, Codex, Gemini CLI, OpenCode, Antigravity, Pi, Oh My Pi, OpenClaw, Qwen Code, Cline, Roo Code, Kilo Code, Copilot CLI, Goose, Kimi CLI, and Factory Droid) completely offline without reading prompt or completion text. Also published as the standalone zero-dependency package `npx agentwaste`.

```bash
npx @cetra-ai/cli spend [--since 7d] [--agent claude-code,codex] [--repo <NAME>]
```

| Option | Description |
|---|---|
| `--since <DURATION>` | Relative window ending now (`30m`, `24h`, `7d`, `30d`, or `all`; default `7d`). |
| `--agent <LIST>` | Comma-separated agents to scan: `claude-code`, `codex`, `gemini-cli`, `opencode`, `antigravity`, `pi`, `oh-my-pi`, `openclaw`, `qwen-code`, `cline`, `roo-code`, `kilo-code`, `copilot`, `goose`, `kimi`, `factory-droid`. |
| `--repo <NAME>` | Filter to one repository name (case-insensitive exact match). |
| `--anon` | Anonymize repository names as `repo-1`, `repo-2`, ... |
| `--markdown` | Render a GitHub/Slack-ready Markdown report. |
| `--json` | Emit the `SpendReport` JSON on stdout. |
| `--no-color` | Disable ANSI colors in terminal output. |
| `-h`, `--help` | Show help. |

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success. |
| `1` | General error (unreadable/invalid credentials or project link). |
| `2` | Usage error (unknown flag, invalid value, missing server or project). |
| `3` | Server unreachable or failed to start locally. |
| `4` | Authentication failed (expired/denied device flow, missing/rejected token, or `401` on `query`). |
| `5` | File write failed (`.env`, `.gitignore`, `.cetra/project.json`, or `credentials.toml`). |
| `6` | Query failed (SQL error, timeout, or server refusal). |

## Files

### Written by `init`

| File | Purpose |
|---|---|
| `.env` (or `--env-file`) | Updates `CETRA_API_KEY` (and `CETRA_BASE_URL` when self-hosting or using a custom URL; strips stale `CETRA_BASE_URL` on Cloud) in place (mode `0600`). |
| `.gitignore` | Appends the env file path when inside a git repo and not already ignored. |
| `.cetra/project.json` | Project link (`server`, `org`, `project`, `project_id`); contains no secrets and is safe to commit. |
| `credentials.toml` | Personal access token under `[servers."<URL>"]` (mode `0600`, shared with the Rust `cetra` CLI). |
| `.claude/skills/cetra/` & `.agents/skills/cetra/` | Agent skill directories at the git repo root (or `--dir`). Existing directories without a `.cetra-skill` marker are left untouched with a warning. |

When `init` starts a local server via `cetra serve`, it stores `local.toml`, `server.log`, `server.pid`, and data under `$XDG_DATA_HOME/cetra` (default `~/.local/share/cetra` on Linux); via Docker, it uses the `cetra-local` container and volume.

### Credentials path by platform

| Platform | Path |
|---|---|
| Linux | `$XDG_CONFIG_HOME/cetra/credentials.toml` (when absolute), else `~/.config/cetra/credentials.toml` |
| macOS | `~/Library/Application Support/cetra/credentials.toml` |
| Windows | `%APPDATA%\cetra\credentials.toml` |

## Environment variables

| Variable | Used by | Description |
|---|---|---|
| `CETRA_URL` | `init`, `query`, `login` | Server URL when `--url` is omitted. |
| `CETRA_PROJECT` | `query` | Project (`org/project`) when `--project` is omitted. |
| `CETRA_TOKEN` | `query` | Personal access token (resolves `https://<cell>.cetra.sh` from a Cloud `pat-cetra-<cell>-…` token when `--url`/`CETRA_URL` are unset; non-cell tokens require `--url` or `CETRA_URL` and are never sent for `.cetra/project.json`). |
| `XDG_CONFIG_HOME` | `init`, `query`, `login`, `spend` | Base config directory on Linux (`init`/`query`/`login` credentials, plus VS Code/editor `globalStorage` for `spend`). |
| `XDG_DATA_HOME` | `init`, `spend` | Local server data directory on Linux (`init`), and OpenCode and Goose log directories (`spend`). |
| `CLAUDE_CONFIG_DIR` | `spend` | Override Claude Code config directory (`projects/`). |
| `CODEX_HOME` | `spend` | Override Codex home directory (`sessions/`). |
| `ANTIGRAVITY_HOME` | `spend` | Override Antigravity home directory (`brain/` and `conversation_summaries.db`). |
| `PI_CODING_AGENT_DIR` | `spend` | Override Pi agent directory (`sessions/`). |
| `PI_CODING_AGENT_SESSION_DIR` | `spend` | Override Pi session directory directly. |
| `OPENCLAW_STATE_DIR` | `spend` | Override OpenClaw state directory (`agents/*/sessions/`). |
| `CLINE_DATA_DIR` | `spend` | Override standalone Cline CLI data directory (`data/tasks/` or `tasks/`). |
| `COPILOT_HOME` | `spend` | Override GitHub Copilot CLI home directory (`session-state/`). |
| `GOOSE_PATH_ROOT` | `spend` | Override Goose root directory (`data/sessions/sessions.db`). |
| `KIMI_DATA_DIR` | `spend` | Override Kimi CLI data directory (`sessions/` and `kimi.json`). |
| `KIMI_CODE_HOME` | `spend` | Override Kimi Code home directory (`sessions/`). |
| `NO_COLOR` | `spend` | Disable ANSI colors in terminal output when non-empty. |
