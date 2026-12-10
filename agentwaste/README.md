# agentwaste

Local spend and token-waste report for Claude Code, Codex, Gemini CLI, and OpenCode. Runs 100% offline with zero signup and zero runtime dependencies, and never reads prompt or completion text.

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

| Option               | Description                                                               |
| -------------------- | ------------------------------------------------------------------------- |
| `--since <DURATION>` | Window ending now (`30m`, `24h`, `7d`, `30d`, or `all`). Default `7d`.    |
| `--agent <LIST>`     | Comma-separated agents: `claude-code`, `codex`, `gemini-cli`, `opencode`. |
| `--repo <NAME>`      | Filter to one repo name (case-insensitive exact match).                   |
| `--anon`             | Anonymize repo names as `repo-1`, `repo-2`, ...                           |
| `--markdown`         | Render a GitHub/Slack-ready Markdown report.                              |
| `--json`             | Print the `SpendReport` JSON on stdout.                                   |
| `--no-color`         | Disable ANSI colors in terminal output (`NO_COLOR` is also honored).      |
| `--version`          | Print version and exit.                                                   |
| `-h`, `--help`       | Show help.                                                                |

## Where logs are read

All scanning is local and read-only:

- **Claude Code:** `$CLAUDE_CONFIG_DIR/projects`, `~/.claude/projects`, `~/.config/claude/projects`
- **Codex:** `$CODEX_HOME/sessions`, `~/.codex/sessions`
- **Gemini CLI:** `~/.gemini/tmp/*/chats/session-*.json`
- **OpenCode:** `$XDG_DATA_HOME/opencode` (or `~/.local/share/opencode`)

`agentwaste` is also available as `npx @cetra-ai/cli spend`. For team dashboards, live traces, and budget alerts, see [cetra.sh/coding-agents](https://cetra.sh/coding-agents/).

## License

MIT
