# @cetra-ai/cli

`@cetra-ai/cli` (MIT) sets up [cetra](https://cetra.sh) tracing in an app with one command.
It signs you in, writes `.env` and `.cetra/project.json`, installs the cetra skill for your
coding agent, and prints the prompt to paste into that agent.

```sh
npx @cetra-ai/cli@latest init
```

- `cetra-cli init` signs in, picks a project, writes the keys and installs the skill.
- `cetra-cli query` runs a SQL query on the linked project.
- `cetra-cli login` signs in again and saves a new token.
- `cetra-cli spend` summarizes local coding-agent spend and token waste offline.

## Local spend & waste analysis (`cetra-cli spend`)

Scan local session logs across 16 coding agents (Claude Code, Codex, Gemini CLI, OpenCode, Antigravity, Pi, Oh My Pi, OpenClaw, Qwen Code, Cline, Roo Code, Kilo Code, Copilot CLI, Goose, Kimi CLI, and Factory Droid) completely offline (no network calls, no prompt/completion content read):

```sh
npx @cetra-ai/cli spend
npx @cetra-ai/cli spend --since 30d --anon --markdown
npx @cetra-ai/cli spend --agent claude-code,codex --repo my-app --json
```

Read the full guide at [cetra.sh/docs/get-started/quickstart](https://cetra.sh/docs/get-started/quickstart/).
