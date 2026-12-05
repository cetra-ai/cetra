<!-- Generated from website/src/content/docs/docs/tracing/privacy-and-sampling.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Privacy, masking & sampling

Disable prompt capture, redact PII with fail-closed masking callbacks, control trace volume with sampling and export filters, and understand payload truncation.

cetra's privacy controls run in the SDK **before bytes leave your process**: disable prompt/completion capture completely, redact PII with a fail-closed `mask` callback, sample high-volume traffic, or filter out noisy spans.

## Disabling content capture

Turn off content capture to keep operational telemetry (span trees, latency, `TTFT`, models, tokens, cost, errors, sessions, users, tags, and metadata) while exporting zero prompt or completion text:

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

You can also set `CETRA_CAPTURE_CONTENT=false` without code changes. It covers manual cetra spans, OpenInference auto-instrumentors, and third-party OTel spans before export.

## Fail-closed masking

To keep prompts while scrubbing specific PII (emails, tokens, card numbers), pass a `mask` function to `init()`. It runs on both cetra SDK spans (inputs, outputs, messages, system instructions, and metadata) and third-party instrumentor payloads before export:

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

**Fail-closed guarantee:** if `mask` throws on a value, cetra replaces it with `"[cetra: mask failed]"` and never falls back to the unmasked original (if a batch rewrite fails unexpectedly, the whole batch is dropped).

## Trace sampling

Set `sample_rate` (Python), `sampleRate` (TypeScript), or `CETRA_SAMPLE_RATE` between `0.0` and `1.0` (default `1.0`):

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

- Sampling is **deterministic head sampling** (`ParentBased(TraceIdRatioBased)`), so entire traces are kept or dropped together without half-traces.
- Keep `sample_rate=1.0` when running offline experiments (otherwise some experiment items will lack a trace/score).
- cetra does not sample on the server; configure sampling in the SDK or an OpenTelemetry Collector.

## Export filters

Pass `export_filter` (Python) or `exportFilter` (TypeScript) to drop noisy spans such as health checks or non-LLM spans when sharing your global `TracerProvider`:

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

- With `use_global_provider=True` and no custom filter, cetra automatically keeps only LLM/GenAI spans (`cetra.*`, `gen_ai.*`, `llm.*`, `openinference.*`, `ai.*`, `traceloop.*`, `langfuse.*`, `lmnr.*`, or `input.value`/`output.value`).
- Unlike `mask`, `export_filter` is **fail-open** — if your predicate throws, the span is still exported.

**Note:** Need full control over an existing OpenTelemetry pipeline? Wire `cetra.span_processor()` (Python) or `spanProcessor()` (TypeScript) directly into your own `TracerProvider`.

## Payload truncation

Oversized strings are truncated safely on UTF-8 boundaries (never rejected):

- **SDK pre-truncation:** single serialized payloads above **1 MiB** are trimmed before export with `…[cetra: truncated, original <N> bytes]`.
- **Server truncation:** `ingest.max_attribute_bytes` (default **8 MiB**, env `CETRA_INGEST__MAX_ATTRIBUTE_BYTES`, runs *after* [media extraction](https://cetra.sh/docs/tracing/media/)). On long `messages` arrays, cetra keeps `system` messages, the first `user` message, and the most recent turns, replacing dropped middle turns with `[cetra: <K> messages truncated]`.

## Next steps

- [Media](https://cetra.sh/docs/tracing/media/) — how binary images, audio, and PDFs are extracted before text truncation.
- [Data retention & deletion](https://cetra.sh/docs/platform/data-retention-and-deletion/) — retention windows and GDPR user erasure.
