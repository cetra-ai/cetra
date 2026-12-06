---
title: "OTel GenAI vs. OpenInference vs. OpenLLMetry"
description: "How OpenTelemetry GenAI, OpenInference and OpenLLMetry represent LLM spans, how cetra normalizes them by precedence, and how to migrate without rewriting SDKs."
date: "2026-12-02"
category: "OpenTelemetry"
author: "cetra team"
ogTagline: "Attribute mapping, normalizer precedence and zero-rewrite OTLP migration from Langfuse or Laminar."
---

Every major LLM framework and observability SDK emits OpenTelemetry spans today, yet almost none of them agree on attribute names. A Python service instrumented with OpenAI's official OTel package writes `gen_ai.usage.input_tokens` and `gen_ai.input.messages`, an Arize OpenInference pipeline writes `llm.token_count.prompt` and `llm.input_messages.0.message.content`, and an OpenLLMetry workflow writes `gen_ai.prompt.0.content` alongside `traceloop.association.properties.session_id`.

If your query layer leaves those conventions unnormalized, a single multi-service trace fragments into incompatible SQL filters and broken token totals. Here is how the three primary OpenTelemetry LLM conventions differ, how `cetra` resolves overlapping attributes at ingest, and how to migrate from Langfuse or Laminar over OTLP without rewriting existing SDK decorators.

## Three OpenTelemetry conventions side by side

| Field | OpenTelemetry GenAI (`gen_ai.*`) | OpenInference (`llm.*`, `openinference.*`) | OpenLLMetry / Traceloop (`traceloop.*`) |
|---|---|---|---|
| **Span kind** | `gen_ai.operation.name` (`chat`, `embeddings`, `execute_tool`, `invoke_agent`, `retrieval`, `invoke_workflow`) | `openinference.span.kind` (`LLM`, `EMBEDDING`, `TOOL`, `AGENT`, `CHAIN`, `RETRIEVER`, `RERANKER`, `GUARDRAIL`, `EVALUATOR`) | `traceloop.span.kind`, `llm.request.type`, plus vector DB scopes (`chromadb`, `qdrant`, `milvus`, `pinecone`, `weaviate`) |
| **Provider & model** | `gen_ai.provider.name`, `gen_ai.request.model`, `gen_ai.response.model` | `llm.provider`, `llm.model_name`, `llm.response.model_name`, `embedding.model_name` | `gen_ai.system`, `gen_ai.request.model`, `gen_ai.response.model` |
| **Messages & I/O** | `gen_ai.input.messages`, `gen_ai.output.messages`, `gen_ai.system_instructions` | Flattened `llm.input_messages.N.message.*`, `llm.output_messages.N.message.*`, `input.value`, `output.value` | Flattened `gen_ai.prompt.N.*`, `gen_ai.completion.N.*`, fallback `traceloop.entity.input` / `output` |
| **Tools** | `gen_ai.tool.definitions`, `gen_ai.tool.call.arguments`, `gen_ai.tool.call.result` | `llm.tools.N.tool.json_schema` | `llm.request.functions.N.*` |
| **Tokens** | `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`, `cache_read.input_tokens`, `reasoning.output_tokens` | `llm.token_count.prompt`, `llm.token_count.completion`, `prompt_details.cache_read`, `completion_details.reasoning` | `gen_ai.usage.*` (Anthropic prompt counts may omit cache; normalized inclusively) |
| **Session & user** | `gen_ai.conversation.id` | `session.id`, `user.id` | `traceloop.association.properties.session_id`, `user_id` |
| **Cost** | `gen_ai.usage.cost`, `gen_ai.cost.total_cost` | `llm.cost.total`, `llm.cost.prompt`, `llm.cost.completion` | Computed at ingest from model catalog unless reported |

Three real-world quirks are worth catching early:

- **OTel GenAI log events vs. span attributes:** Some `gen_ai.*` instrumentations emit prompts and completions as OpenTelemetry log events by default instead of span attributes. Because `cetra` stores traces only (`/v1/logs` and `/v1/metrics` accept requests with `200 OK` and discard payloads), enable the instrumentation option that records message content on spans (see [OTLP endpoint](/docs/reference/otlp/)).
- **OpenInference redaction and embeddings:** OpenInference writes `__REDACTED__` when content capture is disabled — `cetra` treats `__REDACTED__` as uncaptured content rather than literal prompt text, drops raw embedding float vectors while keeping input texts, and converts retriever documents into span output.
- **Inclusive Anthropic token counts in OpenLLMetry:** For Anthropic calls, OpenLLMetry's prompt token attribute can exclude cached tokens. `cetra` normalizes `input_tokens` to always include `cache_read_tokens` and `cache_write_tokens` (and `output_tokens` to include `reasoning_tokens`), while billing cached and reasoning tokens at their separate catalog rates without double-counting (see [Cost and tokens](/docs/tracing/cost-and-tokens/)).

## How `cetra` resolves overlapping conventions

A single span frequently carries attributes from more than one convention — for example, Vercel AI SDK emitting both `ai.*` and `gen_ai.*`, or a service using OpenLLMetry alongside manual `cetra.*` overrides. Rather than rejecting mixed spans or picking one convention for the entire span, `cetra`'s ingest normalizer resolves **each field independently** in strict priority order (first non-empty value wins):

1. **cetra** (`cetra.*`)
2. **OpenTelemetry GenAI** (`gen_ai.*`, excluding legacy `gen_ai.prompt.<N>.*` / `gen_ai.completion.<N>.*`)
3. **VoltAgent** (`voltagent.*` or `@voltagent/` scope)
4. **OpenInference** (`openinference.span.kind`, `input.value`/`output.value`, `llm.*`/`embedding.*`/`retrieval.*`/`tool.*`)
5. **Vercel AI SDK** (`ai.*`)
6. **OpenLLMetry** (`traceloop.*`, `gen_ai.prompt.<N>.*`, `gen_ai.completion.<N>.*`, `llm.request.*`)
7. **Langfuse** (`langfuse.*`)
8. **Laminar** (`lmnr.*`)
9. **Google ADK** (`gcp.vertex.agent.*`)

Framework-specific scopes (`langflow`, `n8n-workflow`, `livekit-agents`, `pipecat`, `openlit.instrumentation.*`, `promptflow`, `promptfoo.providers`) are also normalized when their instrumentation scope matches. Promoted payload attributes are stripped from the raw `attributes` map so they are never stored twice, while custom application attributes (`custom.ticket_id`, `http.route`, etc.) remain queryable in SQL under `attributes['your.key']`. If a payload fails to parse, `cetra` never drops the span — it stores the raw span with a `cetra.normalize_error` attribute so you can inspect it. See [conventions](/docs/concepts/conventions/) and the [span attributes reference](/docs/reference/attributes/).

## Pointing OpenTelemetry packages or Collectors at `cetra`

Because `cetra` speaks standard OTLP/HTTP (`POST /v1/traces` on port `8080` or `4318`, protobuf or strict `lowerCamelCase` JSON with `gzip`, `zstd`, or `deflate`) and OTLP/gRPC (port `4317`), any standard OpenTelemetry SDK or Collector works with one bearer key — no project header required:

```python
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.instrumentation.openai_v2 import OpenAIInstrumentor
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import BatchSpanProcessor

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

Or route an existing OpenTelemetry Collector pipeline in YAML:

```yaml
exporters:
  otlphttp/cetra:
    endpoint: http://localhost:8080
    headers:
      Authorization: Bearer ${env:CETRA_API_KEY}

service:
  pipelines:
    traces:
      exporters: [otlphttp/cetra]
```

See the [OpenTelemetry GenAI](/docs/integrations/opentelemetry-genai/), [OpenInference](/docs/integrations/openinference/), and [OpenLLMetry](/docs/integrations/openllmetry/) guides for language-specific snippets.

## Migrating from Langfuse or Laminar without rewriting SDK calls

If your codebase already uses `@observe` decorators from Langfuse or Laminar, you do not have to rewrite instrumentation across dozens of services before trying or switching to `cetra`. Both SDKs sit on top of OpenTelemetry and export attributes that `cetra` normalizes directly.

### Dual-exporting from the Langfuse Python SDK

The Langfuse Python SDK registers its own `TracerProvider`. Adding an `OTLPSpanExporter` processor right after instantiating `Langfuse()` mirrors every span to `cetra` in parallel:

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

`@observe` spans, `as_type="tool"` (`tool` spans), generations (`llm` spans), `langfuse.session.id`, `langfuse.user.id`, `langfuse.trace.tags`, `langfuse.trace.metadata.*`, `usage_details`, `cost_details` (preserved as `cost_source = 'reported'` unless reported as `0` on a span with tokens), `completion_start_time` (as `ttft_ns`), and `ERROR` status all carry over. Scores and datasets are not OTLP spans, so once your traces are verified in `cetra`, migrate score writes and dataset runs to the `cetra` SDK or REST API ([migrating from Langfuse](/docs/integrations/from-langfuse/)).

### Redirecting the Laminar SDK over OTLP/HTTP

Laminar's Python SDK can export OTLP/HTTP directly to a custom base URL and port with your `sk-cetra-` key as the bearer token:

```python
from lmnr import Laminar

Laminar.initialize(
    project_api_key="<SK_CETRA_KEY>",
    base_url="http://localhost",
    http_port=8080,
    force_http=True,
)
```

`@observe` spans become `chain` spans, LLM spans become `llm` spans with messages, model, cache/reasoning tokens, and cost, and `lmnr.association.properties.*` map to `session_id`, `user_id`, `tags`, and `metadata` ([migrating from Laminar](/docs/integrations/from-laminar/)). Note that `force_http=True` switches Laminar from its default gRPC export to HTTP `/v1/traces`.

Once your existing spans arrive in `cetra` cleanly, you can replace vendor-specific wrappers incrementally with `cetra-sdk` or standard `gen_ai.*` instrumentation — without a flag day across your repositories. Start with the [instrumentation guide](/docs/get-started/instrument/).
