---
title: "OTel GenAI vs. OpenInference vs. OpenLLMetry"
description: "How OTel GenAI, OpenInference and OpenLLMetry encode the same LLM call, which convention to pick, real normalization traps, and zero-rewrite OTLP migration."
date: "2026-12-02"
category: "OpenTelemetry"
author: "cetra team"
ogTagline: "Attribute mapping, normalizer precedence and zero-rewrite OTLP migration from Langfuse or Laminar."
---

Every major LLM framework and observability SDK emits OpenTelemetry spans now, yet almost none of them agree on what goes inside those spans. Unlike HTTP tracing (where `http.request.method` and `http.response.status_code` settled years ago), LLM spans carry nested message arrays, tool schemas, cache token buckets, reasoning counts, and provider cost math.

Leave those conventions unnormalized and a single polyglot trace splits in half: your Python OpenTelemetry GenAI service writes `gen_ai.usage.input_tokens`, your LangChain worker using OpenInference writes `llm.token_count.prompt`, and an older OpenLLMetry workflow writes `gen_ai.prompt.0.content` alongside `traceloop.association.properties.session_id`. Every dashboard and SQL query turns into a pile of `COALESCE` branches, and still gets token totals and costs wrong on edge cases.

We built `cetra`'s ingest normalizer (`crates/otel`) against real captured OTLP payloads from more than 80 frameworks and SDKs in `fixtures/otlp/`. Here is what the three major conventions actually put on the wire for the exact same LLM call, which convention to pick for a new service, four normalization traps we hit in real captures, and how to migrate from Langfuse or Laminar over OTLP without rewriting decorators.

## One LLM call, three different spans

Consider the exact same single-turn OpenAI call captured in our fixture suite: `gpt-4o-mini-2024-07-18` with a system prompt (`"You are a weather assistant."`), a user turn (`"What's the weather in Paris?"`), one tool definition (`get_weather`), returning a `tool_calls` response with `82` input tokens and `17` output tokens.

### 1. OpenTelemetry GenAI (`opentelemetry-instrumentation-openai-v2`)

OpenTelemetry Python Contrib's GenAI instrumentor encodes messages and tool calls as structured JSON arrays with typed `parts`:

```json
{
  "name": "chat gpt-4o-mini-2024-07-18",
  "attributes": {
    "gen_ai.operation.name": "chat",
    "gen_ai.provider.name": "openai",
    "gen_ai.request.model": "gpt-4o-mini-2024-07-18",
    "gen_ai.response.model": "gpt-4o-mini-2024-07-18",
    "gen_ai.response.finish_reasons": ["tool_calls"],
    "gen_ai.usage.input_tokens": 82,
    "gen_ai.usage.output_tokens": 17,
    "gen_ai.input.messages": [
      {"role": "system", "parts": [{"type": "text", "content": "You are a weather assistant."}]},
      {"role": "user", "parts": [{"type": "text", "content": "What's the weather in Paris?"}]}
    ],
    "gen_ai.output.messages": [
      {
        "role": "assistant",
        "finish_reason": "tool_calls",
        "parts": [{"type": "tool_call", "id": "call_weather_1", "name": "get_weather", "arguments": {"city": "Paris"}}]
      }
    ]
  }
}
```

Compact, self-describing, and cheap on attribute count: about a dozen attributes total. Note that the JSON arrays are serialized as JSON strings on the wire in OTLP.

### 2. OpenInference (`openinference-instrumentation-openai`)

Arize's OpenInference convention takes the opposite approach: it flattens every message, content part, tool schema, and tool call into dot-indexed scalar attributes, and also copies the full raw request and response JSON into `input.value` and `output.value`:

```json
{
  "name": "ChatCompletion",
  "attributes": {
    "openinference.span.kind": "LLM",
    "llm.system": "openai",
    "llm.model_name": "gpt-4o-mini-2024-07-18",
    "llm.finish_reason": "tool_calls",
    "llm.token_count.prompt": 82,
    "llm.token_count.completion": 17,
    "llm.token_count.total": 99,
    "llm.token_count.prompt_details.cache_read": 0,
    "llm.token_count.completion_details.reasoning": 0,
    "llm.tools.0.tool.json_schema": "{\"type\":\"function\",\"function\":{\"name\":\"get_weather\",...}}",
    "llm.input_messages.0.message.role": "system",
    "llm.input_messages.0.message.content": "You are a weather assistant.",
    "llm.input_messages.1.message.role": "user",
    "llm.input_messages.1.message.content": "What's the weather in Paris?",
    "llm.output_messages.0.message.role": "assistant",
    "llm.output_messages.0.message.tool_calls.0.tool_call.id": "call_weather_1",
    "llm.output_messages.0.message.tool_calls.0.tool_call.function.name": "get_weather",
    "llm.output_messages.0.message.tool_calls.0.tool_call.function.arguments": "{\"city\":\"Paris\"}",
    "input.value": "{\"model\":\"gpt-4o-mini-2024-07-18\",\"messages\":[...],\"tools\":[...]}",
    "output.value": "{\"id\":\"chatcmpl-capture-1\",\"choices\":[...],\"usage\":{...}}"
  }
}
```

For a 10-turn agent conversation with 15 tools, OpenInference can emit 100+ indexed attributes per span plus duplicate raw request/response blobs. In return, its span taxonomy (`RETRIEVER`, `RERANKER`, `GUARDRAIL`, `EVALUATOR`) is richer than current OTel GenAI.

### 3. OpenLLMetry (`traceloop-sdk` / `opentelemetry-instrumentation-openai`)

OpenLLMetry exists in **two eras in the wild**, which catches many teams off guard:

- **Legacy releases** flattened messages onto `gen_ai.prompt.<N>.role`, `gen_ai.prompt.<N>.content`, `gen_ai.completion.<N>.*`, and tools onto `llm.request.functions.<N>.*`, with `gen_ai.system` for provider.
- **Current releases** adopted `gen_ai.input.messages`, `gen_ai.output.messages`, `gen_ai.tool.definitions`, and `gen_ai.provider.name`, yet still diverge subtly from upstream OTel GenAI on the wire:

```json
{
  "name": "openai.chat",
  "attributes": {
    "gen_ai.operation.name": "chat",
    "gen_ai.provider.name": "openai",
    "gen_ai.openai.api_base": "https://api.openai.com/v1/",
    "gen_ai.request.model": "gpt-4o-mini-2024-07-18",
    "gen_ai.response.finish_reasons": ["tool_call"],
    "gen_ai.usage.input_tokens": 82,
    "gen_ai.usage.output_tokens": 17,
    "gen_ai.usage.cache_read.input_tokens": 0,
    "gen_ai.usage.reasoning_tokens": 0,
    "gen_ai.tool.definitions": "[{\"type\":\"function\",\"name\":\"get_weather\",...}]",
    "gen_ai.input.messages": "[{\"role\":\"system\",\"parts\":[...]}]",
    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"tool_call\",...}],\"finish_reason\":\"tool_call\"}]"
  }
}
```

Look closely at the subtle differences even in the newer capture: `finish_reasons` is `["tool_call"]` (singular) instead of `["tool_calls"]`, reasoning tokens land on `gen_ai.usage.reasoning_tokens` instead of `gen_ai.usage.reasoning.output_tokens`, Anthropic cache writes land on `gen_ai.usage.cache_creation.input_tokens`, and workflow/task spans still carry `traceloop.span.kind`, `traceloop.entity.input` / `traceloop.entity.output`, and `traceloop.association.properties.*`.

### Attribute reference side by side

| Field | OpenTelemetry GenAI (`gen_ai.*`) | OpenInference (`openinference.*`, `llm.*`) | OpenLLMetry (`traceloop.*` + `gen_ai.*`) |
|---|---|---|---|
| **Span kind** | `gen_ai.operation.name` (`chat`, `generate_content`, `embeddings`, `execute_tool`, `invoke_agent`, `retrieval`, `invoke_workflow`) | `openinference.span.kind` (`LLM`, `EMBEDDING`, `TOOL`, `AGENT`, `CHAIN`, `RETRIEVER`, `RERANKER`, `GUARDRAIL`, `EVALUATOR`) | `gen_ai.operation.name`, `traceloop.span.kind`, `llm.request.type`, plus vector DB scopes (`chromadb`, `qdrant`, `milvus`, `pinecone`, `weaviate`) |
| **Provider & model** | `gen_ai.provider.name` (legacy `gen_ai.system`), `gen_ai.request.model`, `gen_ai.response.model` | `llm.provider`, `llm.system`, `llm.model_name`, `llm.request.model_name`, `embedding.model_name` | `gen_ai.provider.name` (legacy `gen_ai.system`), `gen_ai.request.model`, `gen_ai.response.model` |
| **Messages & I/O** | `gen_ai.input.messages`, `gen_ai.output.messages`, `gen_ai.system_instructions` | `llm.input_messages.<N>.message.*`, `llm.output_messages.<N>.message.*`, `input.value`, `output.value` | `gen_ai.input.messages` / `gen_ai.output.messages` (legacy `gen_ai.prompt.<N>.*`, `gen_ai.completion.<N>.*`), `traceloop.entity.input`, `traceloop.entity.output` |
| **Tools** | `gen_ai.tool.definitions`, `gen_ai.tool.call.arguments`, `gen_ai.tool.call.result` | `llm.tools.<N>.tool.json_schema`, `llm.output_messages.<N>.message.tool_calls.<M>.tool_call.*` | `gen_ai.tool.definitions` (legacy `llm.request.functions.<N>.*`) |
| **Tokens** | `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`, `gen_ai.usage.cache_read.input_tokens`, `gen_ai.usage.cache_creation.input_tokens`, `gen_ai.usage.reasoning.output_tokens` | `llm.token_count.prompt`, `llm.token_count.completion`, `llm.token_count.prompt_details.cache_read`, `llm.token_count.prompt_details.cache_write`, `llm.token_count.completion_details.reasoning` | `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`, `gen_ai.usage.cache_read.input_tokens`, `gen_ai.usage.cache_creation.input_tokens`, `gen_ai.usage.reasoning_tokens` |
| **Session & user** | `gen_ai.conversation.id` | `session.id`, `user.id` | `traceloop.association.properties.session_id`, `traceloop.association.properties.user_id` |
| **Cost** | `gen_ai.usage.cost`, `gen_ai.cost.total_cost` | `llm.cost.total`, `llm.cost.prompt`, `llm.cost.completion` | Computed from model price table unless reported |

## Which convention should you choose today?

If you are choosing instrumentation for a team (not writing a normalizer), here is the honest trade-off:

- **Starting a new service (especially polyglot Python / TypeScript / Java / .NET / Go): choose OpenTelemetry GenAI (`gen_ai.*`).** It is the upstream standard that Pydantic AI, Spring AI, LangChain4j, Microsoft Agent Framework, Strands Agents, and Google's Gen AI SDK are converging on. Its payloads are compact and vendor-neutral. The trade-off is that the spec is still marked `experimental`: minor attribute names are still settling, and you must explicitly opt into span-level message capture (see Trap 3 below).
- **Heavy Python RAG pipelines (LangChain, LlamaIndex, DSPy, Agno, AWS Bedrock): OpenInference is often more complete today.** Its instrumentors cover retrievers, rerankers, guardrails, and Anthropic cache/thinking tokens cleanly right out of the box, with built-in content redaction controls. The trade-off is attribute bloat (`25–100+` keys per span plus duplicated `input.value`/`output.value` JSON) and tighter coupling to Arize's schema.
- **Drop-in workflow decorators plus vector database tracing: OpenLLMetry.** If you want `@workflow` / `@task` decorators alongside auto-instrumentation for Qdrant, Pinecone, Chroma, Milvus, or Weaviate, OpenLLMetry gets you running fast, and its LLM spans are steadily moving toward `gen_ai.*`. The trade-off is version drift between legacy `gen_ai.prompt.<N>.*` and current `gen_ai.input.messages` packages.

> **The practical takeaway:** you rarely get to standardize a growing engineering org on a single convention. A TypeScript frontend on Vercel AI SDK, a Python RAG worker on OpenInference, and a Java Spring AI service on OTel GenAI will end up in the same trace. Pick the best instrumentor for each framework, and normalize at ingest.

## Four normalization traps we hit in real captures

The spec tables look tidy until you run real SDK captures through a normalizer. These four edge cases broke token counts, provider attribution, or prompt capture in real traces from `fixtures/otlp/`.

### 1. `gen_ai.provider.name` often names a framework, or says `"openai"` for DeepSeek

Seven frameworks we captured (`autogen`, `browser_use`, `gcp.vertex.agent`, `koog`, `microsoft.agent_framework`, `spring_ai`, and `strands-agents`) write their **framework name** into `gen_ai.provider.name` or `gen_ai.system` instead of the model provider.

On top of that, every OpenAI-compatible gateway or provider (OpenRouter, Groq, DeepSeek, xAI, Fireworks, Together, Azure AI Foundry, Cloudflare AI Gateway) frequently arrives with `gen_ai.provider.name = "openai"` because the app used the OpenAI SDK with a custom `base_url`. If your backend trusts `gen_ai.provider.name` blindly, it either fails to price the call or prices a DeepSeek or OpenRouter model against OpenAI's catalog.

In `cetra`, we strip known framework names from provider lookup and inspect endpoint host attributes (`server.address`, `url.full`, `gen_ai.openai.api_base`) to infer the actual provider host (`api.deepseek.com` → `deepseek`, `openrouter.ai` → `openrouter`, `*.openai.azure.com` → `azure.ai.openai`, and ~40 other endpoints) before looking up model prices.

### 2. Inclusive vs. exclusive cache and reasoning token math

Anthropic's Messages API returns `input_tokens` *excluding* `cache_read_input_tokens` and `cache_creation_input_tokens`, whereas OpenAI's API returns `prompt_tokens` *including* `cached_tokens`. Downstream SDKs do not agree on which convention to follow:

- OTel GenAI and OpenInference define `input_tokens` / `llm.token_count.prompt` as **inclusive** of cached tokens.
- Langfuse `usage_details.input` and older Vercel AI SDK v5 spans on Anthropic emit **exclusive** `input_tokens` (uncached tokens only).

If your backend mixes both without normalizing semantics, half your traces under-report total input tokens. Worse, subtracting `cache_read_tokens` from an already-exclusive `input_tokens` produces negative uncached tokens during cost calculation.

`cetra` normalizes `input_tokens` to **always include** `cache_read_tokens` and `cache_write_tokens` (and `output_tokens` to always include `reasoning_tokens`), with an invariant safety net: even on `gen_ai.usage.input_tokens`, if a span arrives with `input_tokens < cache_read + cache_write`, the normalizer knows the source emitted an exclusive count and adds the cache buckets back before pricing each bucket at its own rate ([Cost and tokens](/docs/tracing/cost-and-tokens/)).

### 3. OTel GenAI log events silently dropping your prompts

By default, several OpenTelemetry GenAI instrumentors emit prompt and completion bodies as **OTLP log records** (`gen_ai.user.message`, `gen_ai.choice`) on `/v1/logs` rather than as span attributes on `/v1/traces`. If your trace backend only indexes spans, your traces arrive with timings and token counts, but empty inputs and outputs.

For `opentelemetry-instrumentation-openai-v2` and `opentelemetry-instrumentation-google-genai`, opt into span-level content capture explicitly:

```bash
export OTEL_SEMCONV_STABILITY_OPT_IN=gen_ai_latest_experimental
export OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=span_only
```

Because silent drops are miserable to debug, `cetra`'s `/v1/logs` endpoint does not blindly discard payloads: it decodes incoming OTLP log requests, counts records with `gen_ai.*` event names or attributes per project (`crates/otel/src/logs.rs`), and surfaces a warning in the UI telling you prompts were sent as logs rather than spans ([OTLP endpoint](/docs/reference/otlp/)).

### 4. Sentinel values that corrupt analytics (`"__REDACTED__"`, `"null"`, and `$0.00` cost)

Real instrumentations emit sentinel values that naive normalizers treat as real data:

- **OpenInference `"__REDACTED__"`:** When privacy redaction is enabled, OpenInference writes the literal string `"__REDACTED__"` into message attributes. Treat it as uncaptured content, not a prompt containing the word `__REDACTED__`.
- **Agent Spec literal `"null"` strings:** Oracle Agent Spec's `LlmGenerationSpan` writes the string `"null"` into `llm.token_count.*` attributes when a count is unavailable; parsing must treat `"null"` as absent rather than a malformed integer error.
- **Raw embedding float vectors:** OpenInference embedding spans can attach 1,536-element float arrays per chunk. Drop raw embedding vectors at ingest while keeping the input texts so trace storage does not blow up.
- **Authoritative `$0.00` costs:** Some proxies and Langfuse spans emit `gen_ai.usage.cost = 0` or `cost_details.total = 0` when a model is missing from their local price list. If a span has non-zero tokens and reported cost is exactly `0`, fall back to the server's price catalog instead of recording `$0.00`.

## How `cetra` normalizes mixed spans into one SQL schema

A single span often carries attributes from more than one convention, such as Vercel AI SDK emitting both `ai.*` and `gen_ai.*`, or an OpenInference Google ADK span carrying both `gcp.vertex.agent.*` and `llm.*`. Rather than classifying the whole span into one convention and ignoring the rest, `cetra` resolves **each field independently** in strict precedence order (first non-empty value wins):

1. **cetra** (`cetra.*`)
2. **OpenTelemetry GenAI** (`gen_ai.*`, excluding legacy numbered `gen_ai.prompt.<N>.*` / `gen_ai.completion.<N>.*`)
3. **VoltAgent** (`voltagent.*` or `@voltagent/` scope)
4. **OpenInference** (`openinference.span.kind`, `input.value`/`output.value`, `llm.*`/`embedding.*`/`retrieval.*`/`tool.*`)
5. **Vercel AI SDK** (`ai.*`)
6. **OpenLLMetry** (`traceloop.*`, legacy `gen_ai.prompt.<N>.*` / `gen_ai.completion.<N>.*`, `llm.request.*`)
7. **Langfuse** (`langfuse.*`)
8. **Laminar** (`lmnr.*`)
9. **Google ADK** (`gcp.vertex.agent.*`)

Framework-specific scopes (`langflow`, `n8n-workflow`, `livekit-agents`, `pipecat`, `openlit.instrumentation.*`, `promptflow`, `promptfoo.providers`) are normalized when their instrumentation scope matches. Promoted payload attributes are stripped from the raw `attributes` map so they are never stored twice, while custom application attributes remain queryable under `attributes['your.key']`. If a payload fails to parse, `cetra` never drops the span: it stores the raw span with a `cetra.normalize_error` attribute so you can inspect it ([conventions](/docs/concepts/conventions/), [span attributes reference](/docs/reference/attributes/)).

The payoff is that one SQL query works unchanged across Python OTel GenAI, LangChain OpenInference, OpenLLMetry, and TypeScript Vercel AI SDK services:

```sql
SELECT
  provider,
  model,
  count(*) AS calls,
  sum(input_tokens) AS input_tokens,
  sum(cache_read_tokens) AS cached_tokens,
  round(approx_percentile_cont(duration_ms, 0.95), 0) AS p95_ms,
  round(sum(cost_total), 2) AS cost_usd
FROM spans
WHERE span_kind = 'llm'
  AND start_time > now() - INTERVAL '7 days'
GROUP BY provider, model
ORDER BY cost_usd DESC;
```

You can inspect a live normalized trace and run SQL over mixed-convention spans on the [OpenTelemetry overview page](/opentelemetry/).

## Sending OTLP to `cetra`

`cetra` speaks standard OTLP/HTTP (`POST /v1/traces` on port `8080` or `4318`, protobuf or strict `lowerCamelCase` JSON with `gzip`, `zstd`, or `deflate`) and OTLP/gRPC (port `4317`). One bearer key identifies the project, with no extra project header required:

```python
import os
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.instrumentation.openai_v2 import OpenAIInstrumentor
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import BatchSpanProcessor

# Record prompts and completions on spans (rather than OTLP log events).
os.environ.setdefault("OTEL_SEMCONV_STABILITY_OPT_IN", "gen_ai_latest_experimental")
os.environ.setdefault("OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT", "span_only")

provider = TracerProvider()
provider.add_span_processor(
    BatchSpanProcessor(
        OTLPSpanExporter(
            endpoint="<CETRA_URL>/v1/traces",
            headers={"Authorization": "Bearer <SK_CETRA_KEY>"},
        )
    )
)
OpenAIInstrumentor().instrument(tracer_provider=provider)
```

Or add `cetra` as an exporter in an existing OpenTelemetry Collector pipeline:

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

See the [OpenTelemetry GenAI](/docs/integrations/opentelemetry-genai/), [OpenInference](/docs/integrations/openinference/), and [OpenLLMetry](/docs/integrations/openllmetry/) docs for language-specific setups.

## Migrating from Langfuse or Laminar without rewriting decorators

If your codebase already uses `@observe` decorators from Langfuse or Laminar, you do not need a flag-day rewrite to test or switch to `cetra`. Both SDKs sit on top of OpenTelemetry and emit attributes that `cetra` normalizes directly.

### Dual-exporting from the Langfuse Python SDK

`Langfuse()` registers its own `TracerProvider`. Attaching an `OTLPSpanExporter` right after instantiation mirrors every span to `cetra` in parallel:

```python
from langfuse import Langfuse
from opentelemetry import trace
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.sdk.trace.export import BatchSpanProcessor

langfuse = Langfuse()

trace.get_tracer_provider().add_span_processor(
    BatchSpanProcessor(
        OTLPSpanExporter(
            endpoint="<CETRA_URL>/v1/traces",
            headers={"Authorization": "Bearer <SK_CETRA_KEY>"},
        )
    )
)
```

`@observe` spans, `as_type="tool"`, generations, `langfuse.session.id`, `langfuse.user.id`, `langfuse.trace.tags`, `langfuse.trace.metadata.*`, `usage_details`, `cost_details` (kept as `cost_source = 'reported'` unless `0` on a span with tokens), `completion_start_time` (as `ttft_ns`), and `ERROR` status carry over automatically. Because scores and datasets are not OTLP spans, move those calls to the `cetra` SDK or REST API once your traces match ([migrating from Langfuse](/docs/integrations/from-langfuse/)).

### Redirecting the Laminar SDK over OTLP/HTTP

Laminar's Python SDK can export OTLP/HTTP directly to a custom host and port using your `sk-cetra-` key as the bearer token (`http_port=8080` for local self-hosted, or `base_url="https://eu1.cetra.sh"` with `http_port=443` on Cloud):

```python
from lmnr import Laminar

Laminar.initialize(
    project_api_key="<SK_CETRA_KEY>",
    base_url="http://localhost",  # or "https://eu1.cetra.sh" with http_port=443
    http_port=8080,
    force_http=True,
)
```

`@observe` spans map to `chain`, LLM spans carry messages, model, cache/reasoning tokens, and cost, and `lmnr.association.properties.*` map to `session_id`, `user_id`, `tags`, and `metadata` ([migrating from Laminar](/docs/integrations/from-laminar/)). Once spans arrive cleanly, you can replace vendor wrappers incrementally with standard `gen_ai.*` instrumentation or `cetra-sdk` ([instrumentation guide](/docs/get-started/instrument/)).
