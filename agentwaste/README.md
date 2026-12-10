# agentwaste

Local spend and token-waste report across 16 coding agents (Claude Code, Codex, Gemini CLI, OpenCode, Antigravity, Pi, Oh My Pi, OpenClaw, Qwen Code, Cline, Roo Code, Kilo Code, Copilot CLI, Goose, Kimi CLI, and Factory Droid). Runs 100% offline with zero signup and zero runtime dependencies, and never reads prompt or completion text.

```sh
npx agentwaste
npx agentwaste --since 30d --anon --markdown
npx agentwaste --agent claude-code,codex --repo my-app --json
```

## What it reports

- **Daily trend and totals:** USD spend, sessions, turns, token breakdown, and cache hit rate.
- **Breakdowns:** Spend, share, turns, and cache hit rate by agent, repository, and model.
- **Waste signals:**
  - Anthropic 5m and 1h cache-TTL rebuild drops (>5m or >60m main-thread gaps followed by >=10k cache writes)
  - Top 3 runaway sessions and subagent burn share
  - Context re-read ratio
  - Unpriced models excluded from USD totals

## Options

| Option               | Description                                                                                                                                                                                                        |
| -------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `--since <DURATION>` | Window ending now (`30m`, `24h`, `7d`, `30d`, or `all`). Default `7d`.                                                                                                                                             |
| `--agent <LIST>`     | Comma-separated agents: `claude-code`, `codex`, `gemini-cli`, `opencode`, `antigravity`, `pi`, `oh-my-pi`, `openclaw`, `qwen-code`, `cline`, `roo-code`, `kilo-code`, `copilot`, `goose`, `kimi`, `factory-droid`. |
| `--repo <NAME>`      | Filter to one repo name (case-insensitive exact match).                                                                                                                                                            |
| `--anon`             | Anonymize repo names as `repo-1`, `repo-2`, ...                                                                                                                                                                    |
| `--markdown`         | Render a GitHub/Slack-ready Markdown report.                                                                                                                                                                       |
| `--json`             | Print the `SpendReport` JSON on stdout.                                                                                                                                                                            |
| `--no-color`         | Disable ANSI colors in terminal output (`NO_COLOR` is also honored).                                                                                                                                               |
| `--version`          | Print version and exit.                                                                                                                                                                                            |
| `-h`, `--help`       | Show help.                                                                                                                                                                                                         |

## Where logs are read

All scanning is local and read-only:

- **Claude Code (`claude-code`):** `$CLAUDE_CONFIG_DIR/projects`, `~/.claude/projects`, `~/.config/claude/projects`
- **Codex (`codex`):** `$CODEX_HOME/sessions`, `~/.codex/sessions`
- **Gemini CLI (`gemini-cli`):** `~/.gemini/tmp/*/chats/session-*.json`
- **OpenCode (`opencode`):** `$XDG_DATA_HOME/opencode` (or `~/.local/share/opencode`)
- **Antigravity (`antigravity`):** `$ANTIGRAVITY_HOME/brain/*/.system_generated/logs/transcript.jsonl` (or `~/.gemini/antigravity/brain/*/.system_generated/logs/transcript.jsonl`), plus `conversation_summaries.db` when Node SQLite is available
- **Pi (`pi`):** `$PI_CODING_AGENT_SESSION_DIR`, `$PI_CODING_AGENT_DIR/sessions`, or `~/.pi/agent/sessions`
- **Oh My Pi (`oh-my-pi`):** `~/.omp/agent/sessions`
- **OpenClaw (`openclaw`):** `$OPENCLAW_STATE_DIR/agents/*/sessions`, `~/.openclaw/agents/*/sessions` (plus `~/.clawdbot`, `~/.moltbot`, `~/.moldbot`)
- **Qwen Code (`qwen-code`):** `~/.qwen/projects`
- **Cline (`cline`):** VS Code/editor `User/globalStorage/saoudrizwan.claude-dev/tasks` (`$XDG_CONFIG_HOME` / `~/.config`, `~/Library/Application Support`, `%APPDATA%`), `$CLINE_DATA_DIR/data/tasks`, `$CLINE_DATA_DIR/tasks`, `~/.cline/data/tasks`
- **Roo Code (`roo-code`):** VS Code/editor `User/globalStorage/rooveterinaryinc.roo-cline/tasks`
- **Kilo Code (`kilo-code`):** VS Code/editor `User/globalStorage/kilocode.kilo-code/tasks`
- **Copilot CLI (`copilot`):** `$COPILOT_HOME/session-state/*/events.jsonl` (or `~/.copilot/session-state`)
- **Goose (`goose`):** `$GOOSE_PATH_ROOT/data/sessions/sessions.db`, `$XDG_DATA_HOME/goose/sessions/sessions.db` (or `~/.local/share/goose/sessions/sessions.db`), `%APPDATA%/Block/goose/data/sessions/sessions.db` (requires Node SQLite)
- **Kimi CLI (`kimi`):** `$KIMI_DATA_DIR/sessions`, `~/.kimi/sessions`, `$KIMI_CODE_HOME/sessions`, `~/.kimi-code/sessions`
- **Factory Droid (`factory-droid`):** `~/.factory/sessions/**/*.settings.json`

`agentwaste` is also available as `npx @cetra-ai/cli spend`. For team dashboards, live traces, and budget alerts, see [cetra.sh/coding-agents](https://cetra.sh/coding-agents/).

## License

MIT
