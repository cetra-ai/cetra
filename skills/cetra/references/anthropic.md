<!-- Generated from website/src/content/docs/docs/integrations/anthropic.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Anthropic

Trace Anthropic calls with cetra: messages, streaming, tool use, thinking blocks and cache tokens, from Python and TypeScript.

cetra traces Anthropic messages — including streaming, tool use, thinking blocks, prompt cache read/write tokens, and USD cost.

## Install

**Python**

```bash
pip install "cetra-sdk[anthropic]" anthropic
```

**TypeScript**

```bash
npm install @cetra-ai/sdk @arizeai/openinference-instrumentation-anthropic @anthropic-ai/sdk
```

## Set up

Set `CETRA_API_KEY` (and `CETRA_BASE_URL` on cetra Cloud, e.g. `https://eu1.cetra.sh`) plus `ANTHROPIC_API_KEY`, then initialize cetra once at startup:

**Python**

```python
import cetra
from anthropic import Anthropic

cetra.init(instrument=["anthropic"])

client = Anthropic()
client.messages.create(
    model="claude-sonnet-4-5",
    max_tokens=256,
    messages=[{"role": "user", "content": "What is the weather in Paris?"}],
)

cetra.flush()
```

**TypeScript**

```ts
import { init } from "@cetra-ai/sdk";
import { anthropic } from "@cetra-ai/sdk/anthropic";
import Anthropic from "@anthropic-ai/sdk";

init({ apiKey: process.env.CETRA_API_KEY, instrument: [anthropic(Anthropic)] });

const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-5",
  max_tokens: 256,
  messages: [{ role: "user", content: "What is the weather in Paris?" }],
});
```

## What you get

- `llm` spans with provider `anthropic`, chat messages, tools, thinking blocks, and streamed tool calls in one span.
- Cache read and cache write tokens priced at Anthropic's cache rates (included in `input_tokens`, not double-billed).

## Notes

- **Avoiding duplicate spans with OpenLLMetry:** newer Anthropic SDKs emit their own OpenTelemetry spans (`anthropic.messages.create`). The setup above suppresses duplicates automatically; if you use **OpenLLMetry** instead, set `ANTHROPIC_OPEN_TELEMETRY=false` so calls are not counted twice.

<details>
<summary>Claude Managed Agents (beta) telemetry destination</summary>

For Anthropic's hosted Claude Managed Agents, configure a **Custom** OpenTelemetry destination in the Anthropic Console (or `POST /v1/organizations/telemetry_destinations`):

- **Endpoint:** your public HTTPS hostname on port `443` (Anthropic appends `/v1/traces` automatically and sends gzipped protobuf; must answer within 5 s TLS / 10 s total).
- **Header:** `Authorization: Bearer sk-cetra-…`
- **Content mode:** switch from `metadata_only` (default) to full content to record prompts, messages, and tool arguments.

</details>

## Next

- [Inspecting traces](https://cetra.sh/docs/tracing/inspecting-traces/) — explore trace trees, timelines, and transcripts.
- [Cost & tokens](https://cetra.sh/docs/tracing/cost-and-tokens/) — how cache tokens and prices are computed.
- [Online evaluation & issues](https://cetra.sh/docs/evaluation/online-evaluation-and-issues/) — score production traces automatically.
