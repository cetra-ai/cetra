<!-- Generated from website/src/content/docs/docs/integrations/vercel-ai-sdk.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Vercel AI SDK

Trace the Vercel AI SDK with cetra: generateText, streamText, generateObject, tool calls and embeddings, versions 4 to 7.

cetra traces Vercel AI SDK `generateText`, `streamText`, `generateObject`, tool calls, and embeddings — including sessions, users, metadata, base64 images, and Anthropic cache tokens.

## Install

```bash
npm install @cetra-ai/sdk ai @ai-sdk/openai
```

Set `CETRA_API_KEY` (and `CETRA_BASE_URL` on cetra Cloud, e.g. `https://eu1.cetra.sh`) plus your provider key.

## Set up (AI SDK 4 to 6)

Pass `aiTelemetry()` to `experimental_telemetry` to wire cetra's tracer and attach session, user, tags, and metadata:

```ts
import { aiTelemetry, flush, init } from "@cetra-ai/sdk";
import { generateText } from "ai";
import { openai } from "@ai-sdk/openai";

init({ apiKey: process.env.CETRA_API_KEY });

const result = await generateText({
  model: openai("gpt-4o-mini"),
  prompt: "What is the weather in Paris?",
  experimental_telemetry: aiTelemetry({ sessionId: "chat-42", functionId: "chat" }),
});

await flush();
```

## Set up (AI SDK 7)

AI SDK 7 exports spans through `@ai-sdk/otel` on the global OpenTelemetry provider. Register cetra as the global provider with `useGlobalProvider: true`:

```ts
import { init } from "@cetra-ai/sdk";
import { OpenTelemetry } from "@ai-sdk/otel";
import { openai } from "@ai-sdk/openai";
import { generateText } from "ai";

init({ apiKey: process.env.CETRA_API_KEY, useGlobalProvider: true });

await generateText({
  model: openai("gpt-4o-mini"),
  prompt: "What is the weather in Paris?",
  telemetry: { isEnabled: true, integrations: new OpenTelemetry() },
});
```

## What you get

- `chain` span for the outer call (`ai.generateText` / `invoke_agent`), `llm` spans for each model call (`doGenerate` / `doStream` / `chat`, with streaming `TTFT`, tokens, and cost), `tool` spans for tool calls, and `embedding` spans for `embed` / `embedMany`.
- Structured output (`generateObject`) stored as JSON, base64 prompt images extracted as [media](https://cetra.sh/docs/tracing/media/), and Anthropic cache tokens normalized automatically.

## Notes

- With `useGlobalProvider: true`, cetra's default export filter keeps only LLM/GenAI spans from your app's other OpenTelemetry instrumentation. See [OpenTelemetry (TypeScript)](https://cetra.sh/docs/reference/typescript/opentelemetry/).

## Next

- [Inspecting traces](https://cetra.sh/docs/tracing/inspecting-traces/) — explore trace trees, timelines, and transcripts.
- [Cost & tokens](https://cetra.sh/docs/tracing/cost-and-tokens/) — built-in model prices and custom overrides.
- [Online evaluation & issues](https://cetra.sh/docs/evaluation/online-evaluation-and-issues/) — score production traces automatically.
