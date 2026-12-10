<!-- Generated from website/src/content/docs/docs/reference/typescript/opentelemetry.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# OpenTelemetry (TypeScript)

Instrument OpenAI, Anthropic, LangChain and the Vercel AI SDK, integrate with existing OpenTelemetry setups and mask payloads.

Configure auto-instrumentation, integrate with existing OpenTelemetry pipelines, and redact sensitive payloads before spans leave your process.

## Instrumentation (OpenAI, Anthropic, LangChain)

`init({ instrument: [...] })` accepts any instrumentation implementing `{ setTracerProvider, enable, disable }`. Subpath helpers construct the OpenInference instrumentation and patch the imported module directly so ESM works without loader flags:

```ts
import { init } from "@cetra-ai/sdk";
import { openai } from "@cetra-ai/sdk/openai";
import OpenAI from "openai";

init({ apiKey: process.env.CETRA_API_KEY, instrument: [openai(OpenAI)] });
```

Use the same pattern for `@cetra-ai/sdk/anthropic` (pass `Anthropic` from `@anthropic-ai/sdk`) and `@cetra-ai/sdk/langchain` (pass the callback manager module from `@langchain/core/callbacks/manager`). Pass the same `captureContent` option to the helper as to `init()`.

## Vercel AI SDK

Pass `aiTelemetry()` as `experimental_telemetry` on AI SDK calls (`generateText`, `streamText`, etc.) to bind cetra's tracer (`ai` scope) and attach context values:

```ts
import { aiTelemetry } from "@cetra-ai/sdk";
import { generateText } from "ai";

const result = await generateText({
  model: myModel,
  experimental_telemetry: aiTelemetry({ sessionId: "chat-42", functionId: "chat" }),
});
```

## Existing OpenTelemetry setups

By default, `init()` uses a private `TracerProvider` and never registers it globally, leaving your existing OpenTelemetry setup untouched. OpenTelemetry *context* is always global, so spans still nest across providers.

- `useGlobalProvider: true`: registers cetra's provider globally when none is set. OpenTelemetry JS 2.x providers cannot add processors after construction, so if a global provider already exists, cetra logs one warning and keeps its private provider.
- `spanProcessor()`: returns cetra's span processor to pass into your own `NodeTracerProvider({ spanProcessors: [...] })`.
- `exportFilter(span)`: replaces the default global-mode filter (which keeps spans with scope `cetra`/`ai`, VoltAgent's `@voltagent/…` scopes, or known LLM attribute prefixes).
- `tracerProvider()`: returns the active `TracerProvider`.

## Masking and `captureContent`

`mask(value)` runs before serialization on all SDK-captured values (inputs, outputs, metadata, LLM messages) and again at export time on payload keys of instrumentor spans. Return the redacted value; if `mask` throws, the value is replaced with `"[cetra: mask failed]"` (fail closed).

`captureContent: false` drops all payloads on SDK and instrumentor spans while preserving token counts, models, and costs.

```ts
import { init } from "@cetra-ai/sdk";

init({
  apiKey: process.env.CETRA_API_KEY,
  mask: (value) => (typeof value === "string" ? value.replaceAll("sk-live-", "[key]") : value),
});
```
