<!-- Generated from website/src/content/docs/docs/integrations/openai.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# OpenAI

Trace OpenAI calls with cetra: chat completions, the Responses API and embeddings, from Python and TypeScript.

cetra traces OpenAI chat completions, Responses API calls, and embeddings — including messages, tool calls, streaming `TTFT`, cached tokens, and USD cost.

## Install

**Python**

```bash
pip install "cetra-sdk[openai]" openai
```

**TypeScript**

```bash
npm install @cetra-ai/sdk @arizeai/openinference-instrumentation-openai openai
```

## Set up

Set `CETRA_API_KEY` (and `CETRA_BASE_URL` on cetra Cloud, e.g. `https://eu1.cetra.sh`) plus `OPENAI_API_KEY`, then initialize cetra once at startup — all OpenAI calls are traced automatically:

**Python**

```python
import cetra
from openai import OpenAI

cetra.init(instrument=["openai"])

client = OpenAI()
client.chat.completions.create(
    model="gpt-4o-mini",
    messages=[{"role": "user", "content": "What is the weather in Paris?"}],
)

cetra.flush()
```

**TypeScript**

```ts
import { init } from "@cetra-ai/sdk";
import { openai } from "@cetra-ai/sdk/openai";
import OpenAI from "openai";

init({ apiKey: process.env.CETRA_API_KEY, instrument: [openai(OpenAI)] });

const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-4o-mini",
  messages: [{ role: "user", content: "What is the weather in Paris?" }],
});
```

Spans nest automatically under your own `@observe` / `span` blocks and inherit the active session, user, tags, and metadata.

## What you get

- **Chat & Responses API:** `llm` spans with provider `openai`, chat messages, tool definitions, tool calls/results, streaming `TTFT`, token counts (including cached input tokens), and computed USD cost.
- **Embeddings:** `embedding` spans with input tokens and cost (raw embedding vectors are not stored).

## Notes

- Pass `capture_content=False` (Python) or `captureContent: false` to both `init()` and `openai()` (TypeScript) to omit prompts and responses.
- Already using another OTel library? See [OpenInference](https://cetra.sh/docs/integrations/openinference/), [OpenLLMetry](https://cetra.sh/docs/integrations/openllmetry/), or [OpenTelemetry GenAI](https://cetra.sh/docs/integrations/opentelemetry-genai/).

## Next

- [Inspecting traces](https://cetra.sh/docs/tracing/inspecting-traces/) — explore trace trees, timelines, and transcripts.
- [Cost & tokens](https://cetra.sh/docs/tracing/cost-and-tokens/) — built-in model prices and custom overrides.
- [Online evaluation & issues](https://cetra.sh/docs/evaluation/online-evaluation-and-issues/) — score production traces automatically.
