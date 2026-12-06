<!-- Generated from website/src/content/docs/docs/reference/typescript/tracing.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Tracing (TypeScript)

Trace TypeScript functions with observe, write spans by hand with withSpan and record LLM calls with withLlmSpan.

Use `observe`, `withSpan`, and `withLlmSpan` to trace TypeScript code.

## Wrapper rules

`observe(fn, options?)` wraps a sync function, async function, generator, or async generator so each call records one span.

```ts
import { flush, observe } from "@cetra-ai/sdk";

const searchDocs = observe(
  (query: string, topK: number = 3) =>
    Array.from({ length: topK }, (_, i) => `passage-${i} for ${query}`),
  { kind: "tool", name: "search_docs" },
);

const answer = observe(
  (question: string) => {
    const hits = searchDocs(question);
    return `Found ${hits.length} passages.`;
  },
  { kind: "agent", name: "answer_question" },
);

answer("How does caching work?");
await flush();
```

- **Kind:** Defaults to `"chain"`. Valid values are `llm`, `embedding`, `tool`, `agent`, `chain`, `retriever`, `reranker`, `guardrail`, `evaluator`, and `span`. An invalid kind throws `TypeError` at wrap time.
- **Input:** Zero arguments record no input; one argument records that value; multiple arguments record a JSON array. Destructured defaults are invisible to `observe`, so pass fields explicitly if you want them recorded. Set `captureInput: false` to omit input.
- **Output:** Records the return value (or resolved Promise value). Returning `undefined` records no output; return `null` to record JSON `null`. Set `captureOutput: false` to omit output.
- **Generators:** Detected at wrap time. The span starts on the first `next()`. Output is the concatenation of yielded items if every item is a string, otherwise the JSON array (or `reduceOutput(items)` when provided). An early `return()` ends the span with status `ok`. A normal function that *returns* a generator object is traced as a plain call without consuming the generator.
- **Errors:** Thrown errors record an `exception` event, set span status to `error`, and re-throw unchanged.

## Manual spans and `withLlmSpan`

`withSpan(name, options?, fn)` runs `fn(span)` inside a span without capturing its return value. Call `span.setInput`, `span.setOutput`, and `span.setMetadata` on the `SpanHandle` instead.

```ts
import { withSpan } from "@cetra-ai/sdk";

withSpan("rerank", { kind: "reranker", input: ["a", "b"] }, (span) => {
  const ranked = ["b", "a"];
  span.setOutput(ranked);
  span.setMetadata({ model: "bge" });
});
```

`withLlmSpan(name, options, fn)` records GenAI attributes (`gen_ai.*`, `cetra.span.kind = "llm"`) for providers without an instrumentor. `provider` and `model` are required non-empty strings.

```ts
import { withLlmSpan } from "@cetra-ai/sdk";

withLlmSpan(
  "chat",
  {
    provider: "openai",
    model: "gpt-4o-mini",
    inputMessages: [{ role: "user", content: "hi" }],
    params: { temperature: 0.2 },
  },
  (span) => {
    span.setOutputMessages([{ role: "assistant", content: "hello" }]);
    span.setUsage({ inputTokens: 12, outputTokens: 3 });
  },
);
```

Messages accept either the canonical `{ role, parts }` shape or the shorthand `{ role, content: "<text>" }`. On `LlmSpanHandle`:

| Method | Attribute written |
|---|---|
| `setInputMessages(messages)` | `gen_ai.input.messages` |
| `setOutputMessages(messages)` | `gen_ai.output.messages` |
| `setResponseModel(model)` | `gen_ai.response.model` |
| `setUsage(usage)` | `gen_ai.usage.*` (`inputTokens`, `outputTokens`, `cacheReadTokens`, `cacheWriteTokens`, `reasoningTokens`; safe non-negative integers, `inputTokens` includes cached tokens) |
| `setCost(totalUsd)` | `cetra.cost.total` (USD, finite, ≥ 0) |
| `recordFirstToken()` | `cetra.ttft_ns` (first call wins) |
| `setMetadata(values)` | `cetra.metadata.<key>` |
