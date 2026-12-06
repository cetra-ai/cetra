<!-- Generated from website/src/content/docs/docs/reference/typescript/context.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Context (TypeScript)

Attach sessions, users, tags, metadata and prompts to every span and propagate them downstream as W3C baggage.

Use `withContext` to attach trace-level attributes to every span started inside a synchronous or async callback.

## Context and baggage

```ts
import { observe, withContext } from "@cetra-ai/sdk";

const turn = observe(({ question }: { question: string }) => `answered: ${question}`, {
  name: "turn",
});
withContext({ sessionId: "chat-42", userId: "u-17", tags: ["beta"] }, () =>
  turn({ question: "why?" }),
);
```

- **Propagation:** Values live in OpenTelemetry context (`AsyncLocalStorage`), so they follow Promises and concurrent async flows automatically and apply to both SDK spans and auto-instrumented library spans.
- **Merging:** Nested `withContext` calls merge — inner `sessionId`, `userId`, and `prompt` win when set; `tags` are unioned; `metadata` merges by key with inner values winning.
- **Prompts:** Passing `prompt` (a `Prompt` from `getPrompt()`) stamps `cetra.prompt.name` and `cetra.prompt.version` on every span in the block (fallback prompts stamp only the name). See [Prompts & Playground](https://cetra.sh/docs/evaluation/prompts-and-playground/).
- **W3C baggage (`propagate: true`):** Also writes `cetra.session.id` and `cetra.user.id` to W3C baggage so downstream services running the cetra SDK pick them up automatically. Opt-in because baggage is sent as HTTP headers on outgoing requests.
- **Privacy:** Metadata values are stored for querying; keep personal data out of metadata or redact it with `mask` (see [Masking](https://cetra.sh/docs/reference/typescript/opentelemetry/#masking-and-capturecontent)).
