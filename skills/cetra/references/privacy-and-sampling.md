<!-- Generated from website/src/content/docs/docs/tracing/privacy-and-sampling.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Privacy, masking & sampling

Disable prompt capture, redact PII with fail-closed masking callbacks, control trace volume with sampling and export filters, and understand payload truncation.

Production LLM payloads often contain customer emails, account numbers, API tokens, or regulated health and financial records. cetra puts privacy controls in the SDK — before bytes ever leave your process — alongside deterministic head sampling, span export filters, and predictable server-side truncation.

## Disabling content capture

If your compliance policy forbids storing prompts and completions altogether, turn off content capture at initialization. You keep full operational visibility — span trees, latency, `TTFT`, models, token counts, USD cost, errors, sessions, users, tags, and metadata — with zero prompt or completion text exported.

**Python**

```python
import cetra

cetra.init(capture_content=False)

with cetra.llm_span(
    "summarize_ticket",
    provider="openai",
    model="gpt-4o-mini",
    input_messages=[{"role": "user", "content": "Confidential customer message"}],
) as span:
    span.set_metadata(queue="billing")
    span.set_output_messages([{"role": "assistant", "content": "Confidential summary"}])
    span.set_usage(input_tokens=120, output_tokens=34)

cetra.flush()
```

**TypeScript**

```ts
import { flush, init, withLlmSpan } from "@cetra-ai/sdk";

init({ apiKey: process.env.CETRA_API_KEY, captureContent: false });

withLlmSpan(
  "summarize_ticket",
  {
    provider: "openai",
    model: "gpt-4o-mini",
    inputMessages: [{ role: "user", content: "Confidential customer message" }],
  },
  (span) => {
    span.setMetadata({ queue: "billing" });
    span.setOutputMessages([{ role: "assistant", content: "Confidential summary" }]);
    span.setUsage({ inputTokens: 120, outputTokens: 34 });
  },
);

await flush();
```

You can also disable content capture without code changes by setting `CETRA_CAPTURE_CONTENT=false` (`false`, `0`, `no`, or `off`).

When disabled:

- Manual cetra spans (`@observe` / `observe`, `span` / `withSpan`, `llm_span` / `withLlmSpan`) skip recording inputs, outputs, messages, and system instructions while preserving metadata, model names, parameters, tokens, and cost.
- OpenInference auto-instrumentors enabled via Python `instrument=[...]` receive `TraceConfig(hide_inputs=True, hide_outputs=True)`.
- cetra's export wrapper drops all 24 known payload attribute keys (plus `llm.input_messages.*`, `llm.output_messages.*`, `gen_ai.prompt.*`, and `gen_ai.completion.*` prefixes) from any third-party instrumentor span or span event before export.

## Fail-closed masking

When you want to keep prompts for debugging while scrubbing specific PII (emails, card numbers, secrets), pass a `mask` function to `init()`.

**Python**

```python
import re
from typing import Any

import cetra

EMAIL = re.compile(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}")

def redact(value: Any) -> Any:
    if isinstance(value, str):
        return EMAIL.sub("[email]", value)
    if isinstance(value, list):
        return [redact(item) for item in value]
    if isinstance(value, dict):
        return {k: redact(v) for k, v in value.items()}
    return value

cetra.init(mask=redact)

@cetra.observe(name="draft_reply")
def draft_reply(prompt: str) -> str:
    return f"Sent receipt to {prompt}"

draft_reply("Contact billing@acme.example for invoice #1042.")
cetra.flush()
```

**TypeScript**

```ts
import { flush, init, observe } from "@cetra-ai/sdk";

const EMAIL = /[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}/gi;

function redact(value: unknown): unknown {
  if (typeof value === "string") {
    return value.replace(EMAIL, "[email]");
  }
  if (Array.isArray(value)) {
    return value.map(redact);
  }
  if (value !== null && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, redact(v)]));
  }
  return value;
}

init({ apiKey: process.env.CETRA_API_KEY, mask: redact });

const draftReply = observe((prompt: string) => `Sent receipt to ${prompt}`, {
  name: "draft_reply",
});

draftReply("Contact billing@acme.example for invoice #1042.");
await flush();
```

### How masking behaves

- **Two-pass coverage:** on cetra SDK spans, `mask` runs at capture time over inputs, outputs, LLM messages, system instructions, and every metadata value. On spans produced by third-party OpenTelemetry or OpenInference instrumentors, cetra's export wrapper parses JSON-encoded payload attributes, passes the structured value to `mask`, and re-encodes the result before sending.
- **Fail-closed on errors:** if your `mask` function throws an exception on a value, cetra **never** falls back to the unmasked original — it replaces the value with `"[cetra: mask failed]"` and logs only the exception type at debug level. If an unexpected error occurs while rewriting an export batch, cetra drops the entire batch and logs only the dropped span count.

## Trace sampling

At high volume, set `sample_rate` (Python), `sampleRate` (TypeScript), or `CETRA_SAMPLE_RATE` to a float between `0.0` and `1.0` (default `1.0`):

**Python**

```python
import cetra

cetra.init(sample_rate=0.1)
```

**TypeScript**

```ts
import { init } from "@cetra-ai/sdk";

init({ apiKey: process.env.CETRA_API_KEY, sampleRate: 0.1 });
```

- **Deterministic head sampling:** both SDKs install OpenTelemetry's `ParentBased(TraceIdRatioBased(rate))` sampler. Decisions are deterministic per trace ID and apply to the whole trace (including downstream services honoring W3C `traceparent`), so you never end up with broken half-traces.
- **Keep `sample_rate=1.0` for experiments:** if you run offline evaluations with `sample_rate < 1.0`, some experiment items will have no trace and no attached score (both SDKs log a warning).
- **Global provider note:** in Python with `use_global_provider=True` on an already-configured `TracerProvider`, `sample_rate` is ignored because the existing provider owns its sampler.
- **No server-side trace sampling:** cetra stores every span accepted by OTLP ingest; configure sampling in the SDK or an OpenTelemetry Collector in front of cetra.

## Export filters

When you want to drop noisy spans selectively — such as health checks, internal utility spans, or non-LLM HTTP spans when sharing your application's global `TracerProvider` — pass an `export_filter` (Python) or `exportFilter` (TypeScript) predicate returning `true` to keep a span or `false` to drop it.

**Python**

```python
import cetra

cetra.init(
    use_global_provider=True,
    export_filter=lambda span: span.name != "GET /healthz",
)

with cetra.span("GET /healthz", kind="chain"):
    pass

with cetra.span("answer_question", kind="agent"):
    pass

cetra.flush()
```

**TypeScript**

```ts
import { flush, init, withSpan } from "@cetra-ai/sdk";

init({
  apiKey: process.env.CETRA_API_KEY,
  useGlobalProvider: true,
  exportFilter: (span) => span.name !== "GET /healthz",
});

withSpan("GET /healthz", { kind: "chain" }, () => "ok");
withSpan("answer_question", { kind: "agent" }, () => "done");
await flush();
```

### Default filter behavior and failure semantics

- **Own provider (`use_global_provider=False`, default):** every span created on cetra's isolated provider is exported unless you set an explicit `export_filter`.
- **Global provider (`use_global_provider=True`):** if you do not pass a custom filter, cetra applies a built-in default filter that keeps only spans from `cetra` / `ai` scopes, spans with LLM/GenAI attribute prefixes (`cetra.`, `gen_ai.`, `llm.`, `openinference.`, `ai.`, `traceloop.`, `langfuse.`, `lmnr.`, `gcp.vertex.agent.`), or spans carrying exact `input.value` / `output.value` attributes. Passing an explicit `export_filter` replaces that default rule.
- **Fail-open on exceptions:** unlike `mask`, if `export_filter` throws an exception, the span **is exported** so a bug in a filter predicate does not silently blind observability.

**Note:** Need full control over an existing OpenTelemetry pipeline? Call `cetra.span_processor()` / `cetra.tracer_provider()` (Python) or `spanProcessor()` / `tracerProvider()` (TypeScript) to wire cetra's processor directly into your own `TracerProvider`.

## Payload truncation

Oversized payloads are truncated gracefully rather than rejected, always cutting on valid UTF-8 character boundaries so stored strings never contain broken characters.

1. **SDK pre-truncation (1 MiB):** before export, the Python and TypeScript SDKs truncate any single serialized span payload (`input`, `output`, or metadata value) larger than **1,048,576 bytes**, appending `…[cetra: truncated, original <N> bytes]`.
2. **Server-side truncation (`ingest.max_attribute_bytes`, default 8 MiB):** runs **after** [media extraction](https://cetra.sh/docs/tracing/media/) (so extracted images/audio/PDFs do not count against the string limit). Configurable from `1 KiB` to `64 MiB` via `CETRA_INGEST__MAX_ATTRIBUTE_BYTES`.
   - **Plain strings, JSON, and columns:** cut at the limit with `…[cetra: truncated, original <N> bytes]` (oversized JSON becomes `text`).
   - **Structured `messages` payloads:** degrade in three stages to keep debugging context intact:
1. Keep all `system` messages, the first `user` message, and the longest recent suffix that fits, replacing removed middle turns with `[cetra: <K> messages truncated]`.
2. If still over the limit, shrink the longest individual text/tool leaves down to a 1,024-byte floor.
3. If still over the limit, fall back to plain-text truncation.
   - **Visibility:** every cut column or map entry is recorded in `spans.truncated` (queryable in SQL) and surfaced in the span header as a `truncated at ingest` badge listing the affected fields on hover.

## Next steps

- [Sessions & users](https://cetra.sh/docs/tracing/sessions-and-users/) — use opaque `user_id` identifiers and trigger GDPR user erasure.
- [Media](https://cetra.sh/docs/tracing/media/) — understand how binary attachments are separated from text attributes before truncation.
- [Instrument your app](https://cetra.sh/docs/get-started/instrument/) — review `use_global_provider`, streaming capture, and custom OTel pipelines.
