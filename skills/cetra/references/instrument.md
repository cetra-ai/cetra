<!-- Generated from website/src/content/docs/docs/get-started/instrument.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Instrument your app

Choose between auto-instrumentation, decorators, manual spans, and plain OpenTelemetry, and handle async, streaming, and errors cleanly.

Most LLM applications combine two layers of tracing: **auto-instrumentation** for model providers and agent frameworks, plus **lightweight spans around your own functions** (tools, retrieval steps, orchestration) so every LLM call nests inside a coherent trace tree.

## Picking the right primitive

| Approach | Use when | What it captures |
|---|---|---|
| **Auto-instrumentation** (`instrument=[…]`) | Calling OpenAI, Anthropic, LangChain, Vercel AI SDK, Bedrock, etc. | Prompts, completions, tool calls, model, tokens, TTFT, and cost automatically. |
| **`@observe` / `observe()`** | Wrapping your own functions, tools, retrievers, or agent entry points. | Arguments as input, return value (or streamed chunks) as output, duration, and errors. Default kind: `chain`. |
| **`cetra.span` / `withSpan()`** | You need explicit control over inputs, outputs, or mid-span metadata inside a block. | Optional initial `input` plus whatever you attach via `set_input` / `set_output` / `set_metadata` (`setInput` / `setOutput` / `setMetadata`). Body return value is not auto-captured. |
| **`cetra.llm_span` / `withLlmSpan()`** | Calling a custom, internal, or uninstrumented model endpoint. | Structured chat messages, system instructions, parameters, token usage, TTFT, and optional cost (`kind="llm"`). |
| **Plain OpenTelemetry** | Your app already has an OTel setup, or runs in Go, Java, Rust, .NET, or Ruby. | Standard OTLP spans normalized automatically from `gen_ai.*`, OpenInference, and other conventions. |

You can freely mix all of these in the same request. Spans created while another span is active automatically become its children.

## Auto-instrumentation

Call `init` once at startup, before creating LLM clients. Pass `instrument` to auto-instrument the providers and frameworks you use so every call through those libraries is traced automatically without changing your application code. Both SDKs read `CETRA_API_KEY` automatically — Cloud keys (`sk-cetra-<cell>-…`) infer `https://<cell>.cetra.sh`, while plain self-hosted keys default to `http://localhost:8080` (override with `CETRA_BASE_URL`).

For most apps, this is all you need. The sections below are optional when you want custom spans or are not using a cetra SDK. *(If you omit `instrument`, `init()` only starts the exporter for manual spans, scores, and prompts.)*

**Python**

```bash
pip install "cetra-sdk[openai,anthropic]"
```

```python
import cetra

cetra.init(
    instrument=["openai", "anthropic"],
    environment="production",
    release="2026.04.1",
)
```

Python supports 20+ optional extras (`openai`, `anthropic`, `langchain`, `llama-index`, `litellm`, `google-genai`, `bedrock`, `openai-agents`, `crewai`, `dspy`, `mcp`, and more). See [Python SDK → Install and configure](https://cetra.sh/docs/reference/python/).

**TypeScript**

```bash
pnpm add @cetra-ai/sdk @arizeai/openinference-instrumentation-openai openai
```

```ts
import { init } from "@cetra-ai/sdk";
import { openai } from "@cetra-ai/sdk/openai";
import OpenAI from "openai";

init({ apiKey: process.env.CETRA_API_KEY, instrument: [openai(OpenAI)] });
```

TypeScript provides helpers for OpenAI (`@cetra-ai/sdk/openai`), Anthropic (`@cetra-ai/sdk/anthropic`), LangChain (`@cetra-ai/sdk/langchain`), and Vercel AI SDK (`aiTelemetry()`). See [TypeScript SDK → Install and configure](https://cetra.sh/docs/reference/typescript/).

## Trace your own functions (optional)

Use `@observe` (Python) or `observe()` (TypeScript) to wrap your entry points, tools, and retrieval steps so auto-instrumented model calls group under a single root trace instead of appearing as disconnected LLM spans.

**Python**

```python
import cetra

cetra.init()

@cetra.observe(kind="retriever", name="fetch_context")
def fetch_context(query: str, top_k: int = 3) -> list[str]:
    return [f"passage-{i} for {query}" for i in range(top_k)]

@cetra.observe(kind="agent", name="support_agent")
def handle_ticket(question: str) -> str:
    passages = fetch_context(question)
    return f"Drafted answer using {len(passages)} passages."

handle_ticket("How do I rotate an API key?")
cetra.flush()
```

**TypeScript**

```ts
import { flush, init, observe } from "@cetra-ai/sdk";

init({ apiKey: process.env.CETRA_API_KEY });

const fetchContext = observe(
  (query: string, topK: number = 3) =>
    Array.from({ length: topK }, (_, i) => `passage-${i} for ${query}`),
  { kind: "retriever", name: "fetch_context" },
);

const handleTicket = observe(
  (question: string) => {
    const passages = fetchContext(question);
    return `Drafted answer using ${passages.length} passages.`;
  },
  { kind: "agent", name: "support_agent" },
);

handleTicket("How do I rotate an API key?");
await flush();
```

## Manual spans and custom LLM calls (optional)

Reach for `cetra.span` / `withSpan` when you want explicit control over inputs, outputs, or metadata on a block of code, and `cetra.llm_span` / `withLlmSpan` when calling a self-hosted or custom model client that has no auto-instrumentation.

**Python**

```python
import cetra

cetra.init()

with cetra.span("rerank_passages", kind="reranker", input={"count": 10}) as s:
    top_docs = ["doc-4", "doc-1"]
    s.set_metadata(reranker="bge-reranker-v2")
    s.set_output(top_docs)

with cetra.llm_span(
    "local_vllm_chat",
    provider="vllm",
    model="llama-3.3-70b",
    input_messages=[{"role": "user", "content": "Summarize doc-4 in one sentence."}],
    params={"temperature": 0.2},
) as llm:
    llm.record_first_token()
    llm.set_output_messages([{"role": "assistant", "content": "doc-4 explains key rotation."}])
    llm.set_usage(input_tokens=180, output_tokens=12)

cetra.flush()
```

**TypeScript**

```ts
import { flush, init, withLlmSpan, withSpan } from "@cetra-ai/sdk";

init({ apiKey: process.env.CETRA_API_KEY });

withSpan("rerank_passages", { kind: "reranker", input: { count: 10 } }, (span) => {
  const topDocs = ["doc-4", "doc-1"];
  span.setMetadata({ reranker: "bge-reranker-v2" });
  span.setOutput(topDocs);
});

withLlmSpan(
  "local_vllm_chat",
  {
    provider: "vllm",
    model: "llama-3.3-70b",
    inputMessages: [{ role: "user", content: "Summarize doc-4 in one sentence." }],
    params: { temperature: 0.2 },
  },
  (span) => {
    span.recordFirstToken();
    span.setOutputMessages([{ role: "assistant", content: "doc-4 explains key rotation." }]);
    span.setUsage({ inputTokens: 180, outputTokens: 12 });
  },
);

await flush();
```

Notice that `withSpan` / `cetra.span` never auto-captures the block's return value; call `set_output` / `setOutput` explicitly when you want output recorded.

## Async, streaming, and error handling

Both SDKs handle modern async and streaming code out of the box, with a few details worth knowing:

- **Async functions & promises:** `@cetra.observe` supports `async def`, and `observe()` / `withSpan()` / `withLlmSpan()` await returned Promises before ending the span. Active span and `context` / `withContext` state propagates automatically across `asyncio` tasks (Python `contextvars`) and `async`/`await` chains (Node `AsyncLocalStorage`).
- **Generators & streaming:** When you decorate a generator or async generator (`yield` / `function*` / `async function*`), the span starts on the first `next()` call and stays open until iteration finishes. If every yielded item is a string, cetra joins them into one output string; otherwise it records the list of items (override this with `reduce_output` / `reduceOutput`). Closing a stream early (`close()` or `break`) ends the span with status `OK` and the chunks yielded so far, and is not treated as an error.
- **Exceptions:** Any uncaught `Exception` (Python) or thrown error (TypeScript) attaches an `exception` span event with type, message, and stack trace, sets the span status to `error`, and re-raises unchanged. Python `BaseException` exits like `KeyboardInterrupt` or `asyncio.CancelledError` end the span without marking it as an application error.
- **Short-lived processes:** Always call `cetra.flush()` (Python) or `await flush()` (TypeScript) before exiting scripts, cron jobs, or serverless functions.

## Sending plain OpenTelemetry

If your service is written in Go, Java, Rust, .NET, or already exports through an OpenTelemetry Collector, send OTLP directly to cetra without a cetra SDK.

| Protocol | Endpoint | Authentication |
|---|---|---|
| OTLP/HTTP | `<CETRA_URL>/v1/traces` (self-hosted also listens on port `4318`) | `Authorization: Bearer sk-cetra-…` |
| OTLP/gRPC | `<HOST>:4317` | Metadata header `authorization: Bearer sk-cetra-…` |

cetra stores traces only (`/v1/logs` and `/v1/metrics` return `200 OK` and drop payloads). See the [OTLP reference](https://cetra.sh/docs/reference/otlp/) for accepted encodings and request limits.

To make raw OpenTelemetry spans render as rich LLM calls (chat bubbles, tokens, and computed cost), set the standard `gen_ai.*` attributes, including `gen_ai.input.messages` and `gen_ai.output.messages`:

**Python**

```bash
pip install opentelemetry-sdk opentelemetry-exporter-otlp-proto-http
export CETRA_API_KEY=sk-cetra-<YOUR_KEY>
export OTEL_EXPORTER_OTLP_ENDPOINT=<CETRA_URL>
```

```python
import json
import os

from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import BatchSpanProcessor

provider = TracerProvider()
provider.add_span_processor(
    BatchSpanProcessor(
        OTLPSpanExporter(headers={"Authorization": f"Bearer {os.environ['CETRA_API_KEY']}"})
    )
)
tracer = provider.get_tracer("my-app")

with tracer.start_as_current_span("chat") as span:
    span.set_attribute("gen_ai.operation.name", "chat")
    span.set_attribute("gen_ai.provider.name", "openai")
    span.set_attribute("gen_ai.request.model", "gpt-4o-mini")
    span.set_attribute(
        "gen_ai.input.messages",
        json.dumps([{"role": "user", "parts": [{"type": "text", "content": "Say hello."}]}]),
    )
    span.set_attribute(
        "gen_ai.output.messages",
        json.dumps([{"role": "assistant", "parts": [{"type": "text", "content": "Hello."}]}]),
    )
    span.set_attribute("gen_ai.usage.input_tokens", 12)
    span.set_attribute("gen_ai.usage.output_tokens", 3)

provider.shutdown()
```

**Node.js**

```bash
pnpm add @opentelemetry/sdk-trace-node @opentelemetry/exporter-trace-otlp-proto
export CETRA_API_KEY=sk-cetra-<YOUR_KEY>
export OTEL_EXPORTER_OTLP_ENDPOINT=<CETRA_URL>
```

```ts
import { OTLPTraceExporter } from "@opentelemetry/exporter-trace-otlp-proto";
import { BatchSpanProcessor, NodeTracerProvider } from "@opentelemetry/sdk-trace-node";

const provider = new NodeTracerProvider({
  spanProcessors: [
    new BatchSpanProcessor(
      new OTLPTraceExporter({
        headers: { Authorization: `Bearer ${process.env.CETRA_API_KEY}` },
      }),
    ),
  ],
});
provider.register();

const tracer = provider.getTracer("my-app");
const span = tracer.startSpan("chat");
span.setAttributes({
  "gen_ai.operation.name": "chat",
  "gen_ai.provider.name": "openai",
  "gen_ai.request.model": "gpt-4o-mini",
  "gen_ai.input.messages": JSON.stringify([
    { role: "user", parts: [{ type: "text", content: "Say hello." }] },
  ]),
  "gen_ai.output.messages": JSON.stringify([
    { role: "assistant", parts: [{ type: "text", content: "Hello." }] },
  ]),
  "gen_ai.usage.input_tokens": 12,
  "gen_ai.usage.output_tokens": 3,
});
span.end();

await provider.shutdown();
```

**Go**

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=<CETRA_URL>
export OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer%20sk-cetra-<YOUR_KEY>"
```

```go
exporter, err := otlptracehttp.New(ctx) // go.opentelemetry.io/otel/exporters/otlp/otlptrace/otlptracehttp
if err != nil {
	log.Fatal(err)
}
provider := sdktrace.NewTracerProvider(sdktrace.WithBatcher(exporter))
defer provider.Shutdown(ctx)
otel.SetTracerProvider(provider)
```

**Java**

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=<CETRA_URL>
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
export OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer%20sk-cetra-<YOUR_KEY>"
java -javaagent:opentelemetry-javaagent.jar -jar app.jar
```

**OTel Collector**

```yaml
exporters:
  otlphttp/cetra:
    endpoint: <CETRA_URL>
    headers:
      Authorization: Bearer ${env:CETRA_API_KEY}

service:
  pipelines:
    traces:
      exporters: [otlphttp/cetra]
```

Replace `<CETRA_URL>` with your cetra URL (for example `https://eu1.cetra.sh` on cetra Cloud or `http://localhost:8080` when self-hosting). See [OpenTelemetry & semantic conventions](https://cetra.sh/docs/concepts/conventions/) for every convention cetra normalizes, and [OTLP endpoint](https://cetra.sh/docs/reference/otlp/) for wire limits and status codes.
