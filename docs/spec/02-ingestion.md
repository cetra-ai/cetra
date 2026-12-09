# 02 — Ingestion

## Endpoints

| Transport | Endpoint | Encodings |
|---|---|---|
| OTLP/HTTP | `POST /v1/traces` on the main HTTP port (default 8080) and on the standard OTLP/HTTP port 4318 | `application/x-protobuf`, `application/json`; `Content-Encoding: gzip` \| `zstd` \| `deflate` \| identity |
| OTLP/gRPC | `opentelemetry.proto.collector.trace.v1.TraceService/Export` on port 4317 | protobuf; gzip |

`POST /v1/logs` and `POST /v1/metrics` (HTTP) and `LogsService/Export` and `MetricsService/Export` (gRPC) are accepted on the same ports and checked like traces (credential, `ingest` scope, units cap, `Content-Type`, `Content-Encoding`, body cap and in-flight budget), then **dropped**: the answer is an empty OTLP success and nothing is stored (D-G-40). The traces rate limit does not apply, as there are no spans. Metrics are not decoded. Logs are decoded (a malformed body is `400`) and the records that look like GenAI content events (`event_name` or an `event.name` attribute starting with `gen_ai.`, or any attribute key starting with `gen_ai.`) are counted per project and day (`usage_daily.genai_log_events`). `GET /api/v1/projects/{project}` shows the total as `genai_log_events` (and `last_ingest_at`, the time the server last committed an OTLP batch with spans for the project, kept in memory: absent until the first batch after a start, D-C-20), and the UI tells the user once that content sent as log events was dropped and that the instrumentation should capture it on spans. Some GenAI instrumentations send prompts and completions this way (their message-content capture setting chooses between span attributes, log events or both).

OTLP/JSON follows the OTLP specification strictly (D108): lowerCamelCase fields, hex trace and span IDs, enums as integers, 64-bit integers as decimal strings or numbers. Enum names and base64 IDs fail decoding, and the request gets `400`. Unknown fields are ignored: `opentelemetry-proto` 0.33.1 `with-serde` does not set `deny_unknown_fields`.

Authentication: `Authorization: Bearer <sk-…>` (project secret key with `ingest` scope). For OTel exporters that only support custom headers this is set via `OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer%20sk-…"`. The key determines the project; there is no project header.

Responses follow OTLP: `200` with `ExportTraceServiceResponse` in the request's encoding (with `partial_success.rejected_spans` and an error message when some spans were dropped), `400` malformed, `401` no or bad key, `403` a credential that is not a key with the `ingest` scope, `413` too large, `415` unknown `Content-Type` (parameters such as `charset` are ignored) or `Content-Encoding`, `408` with `Connection: close` when the body did not arrive in time (D-RL-1; exporters retry it), `402` the org's monthly units cap (`quota_exceeded`, no retry; track P, D-P-17) (no per-org rate limit, D-P-78); the `402` carries `Retry-After` = seconds until the cap resets (D-P-37), `503` with `Retry-After: 1` when the server is overloaded (memtable at its hard limit, in-flight budget full), the WAL has failed, the disk is full or the server is shutting down (D-G-3). Error bodies are the API's problem+json, not a `google.rpc.Status` (D-G-6). gRPC uses `UNAUTHENTICATED`, `PERMISSION_DENIED`, `INVALID_ARGUMENT`, `RESOURCE_EXHAUSTED` (the units cap without `RetryInfo`), `OUT_OF_RANGE` (message size), `DEADLINE_EXCEEDED` (the body did not arrive in time, D-RL-1), `UNAVAILABLE` (overload, and the per-org rate limit, D-P-35) and `UNAVAILABLE` (overload) the same way.

gRPC authenticates before it decodes (G-1, D-G-29). A tower layer around the service checks the credential, the key's `ingest` scope, the project, the org's units cap, and reserves `ingest.max_grpc_message_bytes` of the in-flight budget, all before the request body is read. A refused request is answered without decoding anything, and the budget it holds is that reservation only. The server accepts at most 100 concurrent HTTP/2 streams per connection (`max_concurrent_streams`) and runs at most 32 requests per connection at once (`concurrency_limit_per_connection`; the rest wait). After decoding, the reservation shrinks to the decoded message's size. Each admitted export reserves `max_grpc_message_bytes` until it is decoded: at the defaults (256 MiB in-flight, 32 MiB per message) 8 gRPC exports decode at once, and further ones get `UNAVAILABLE` (exporters retry). An admitted request's body is read under the OTLP body timeouts, the same for gRPC and OTLP/HTTP (D-RL-1): it fails when no bytes arrive for 30 s (the timer restarts on every chunk), or when the read has lasted 5 minutes, so a slow but moving upload is read to the end while a stalled one is cut and its reservation goes with it. gRPC answers `DEADLINE_EXCEEDED`, OTLP/HTTP `408` with `Connection: close`; both are retryable for OTLP exporters. Every HTTP listener speaks HTTP/1.1 and drops a connection that sends no complete request headers within 620 s, idle keep-alive time included (D-RL-1).

**Durability contract:** a `200` means every accepted span is in the fsynced WAL.

### Limits

| Limit | Default | On violation |
|---|---|---|
| HTTP request body, before and after decompression (`ingest.max_request_bytes`); decompression stops at the limit | 10 MiB | 413 |
| gRPC message (`ingest.max_grpc_message_bytes`); reserved against the in-flight budget before the body is read, after authentication (G-1) | 32 MiB | `OUT_OF_RANGE` |
| Single attribute value | 8 MiB | truncated (below) |
| Spans per request, counted after decoding (`ingest.max_spans_per_request`) | 50 000 | 413 (gRPC `INVALID_ARGUMENT`) |
| Request bytes held at once, all requests: raw bodies reserved before reading, decompressed output reserved per 64 KiB (`ingest.max_inflight_bytes`, D-G-5) | 256 MiB | 503, `Retry-After: 1`, no waiting |
| Time to send a request's headers, idle keep-alive time included, on every HTTP listener (not configurable, D-RL-1) | 620 s | connection closed |
| Time without a byte while reading an OTLP request body, HTTP or gRPC; restarted by every chunk (not configurable, D-RL-1) | 30 s | 408 `request_timeout` "the request body did not arrive in time" with `Connection: close` (gRPC `DEADLINE_EXCEEDED`); the reservation is released |
| Time to read a whole OTLP request body, HTTP or gRPC, from the start of the read (not configurable, D-RL-1) | 5 min | as above |
| Per-org monthly units | the org's `units_cap` entitlement (12, D-P-17), checked before decoding | 402 |

## Pipeline

```
authenticate ─► units cap (402, track P) ─► read body (capped) ─► in-flight budget
accept:  decompress (capped) ─► decode ─► count spans ─► normalize (for each span: detect conventions ─►
         normalize ─► extract media ─► truncate ─► compute cost) ─► rewrite reserved environment
rate limit (429, track P, on the accepted span count)
commit:  store media ─► build batch ─► append batch to WAL (group commit, fsync) ─► insert into memtable
         ─► publish to live bus ─► count usage and month units ─► enqueue online-eval triggers (track I)
─► respond 200
```

The server runs this per request, with no queue between the request and storage; decoding and normalization run on a blocking thread (D-G-2). `accept` exists only for OTLP. `commit` is the in-process entry point: track I commits judge traces with it, so they skip the environment rewrite (D-G-8).

Normalization is a pure function in `cetra-otel`: `normalize(request, ingest_context, price_table, agent_contexts) -> Normalized { spans, media, rejections, discarded }` (D102, D103, D105). `agent_contexts` is the coding-agents lookup (§ Coding agents); `discarded` counts spans dropped on purpose (§ Coding agents). It does no I/O. The server stores each returned media blob through `cetra-storage` before the WAL append. Re-sends are safe because blobs are content-addressed. `ingest_context` carries the project ID, the ingest time, the project's `retention_days` (capped by the org's retention cap from track P's M4, D-P-22) and the limits.

Scalar fields (model, provider, tokens, context, parameters, reported cost) come from precedence tables. Span kind, payloads and time-to-first-token come from one function per convention, called in the order below. There is no per-convention type (D102). The result is a `Vec<Span>` (D105); the server converts it with `cetra_core::batch` before `append_spans`.

## Convention detection

A span may carry several conventions at once (e.g. Vercel AI SDK emits both `ai.*` and `gen_ai.*`). Detection is per attribute-prefix presence; **extraction precedence** per field is:

`cetra.*` > OTel GenAI (`gen_ai.*` current) > VoltAgent > OpenInference > Vercel AI SDK (`ai.*`) > OpenLLMetry (`gen_ai.prompt.N.*`, `traceloop.*`) > Langfuse (`langfuse.*`) > Laminar (`lmnr.*`) > Google ADK (`gcp.vertex.agent.*`) > generic fallbacks.

The first convention that yields a non-empty value for a field wins. Attributes used to build a normalized field are removed from `attributes` (to avoid storing payloads twice) **except** small attributes (encoded value ≤ 256 bytes, see rule 2 below), which are kept for SQL access.

Within one field, the first convention that yields a value wins as a whole. Message lists from two conventions are never merged (D102). Numbered attributes (`gen_ai.prompt.N.*`, `llm.input_messages.N.*`, …) are parsed by index, never matched by a raw key prefix: `gen_ai.prompt.name` is not part of `gen_ai.prompt.N`.

A convention is listed in `conventions` when the span has at least one attribute or event matching it.

| Convention | Present when |
|---|---|
| `cetra` | any `cetra.*` attribute |
| `genai` | any `gen_ai.*` attribute except the OpenLLMetry ones below, or an event named `gen_ai.*` |
| `voltagent` | any `voltagent.*` attribute, or an instrumentation scope name starting with `@voltagent/` (VoltAgent names its scope `@voltagent/core`; the scope marks every VoltAgent span, and `voltagent.*` only the root and workflow spans, D-IN-23 item 9). The rules that name the `voltagent` convention read the VoltAgent keys only on such spans: `llm.*` and `ai.*` keys on a VoltAgent span keep their `openinference` and `vercel` rules |
| `openinference` | `openinference.span.kind`, or any `llm.*`, `input.value`, `output.value`, `embedding.*`, `retrieval.*`, `tool.*` attribute |
| `vercel` | any `ai.*` attribute |
| `openllmetry` | any `traceloop.*` attribute, or `gen_ai.prompt.N.*` / `gen_ai.completion.N.*` (N a decimal index), or `llm.request.type`, or `llm.request.functions.N.*` |
| `langfuse` | any `langfuse.*` attribute |
| `laminar` | any `lmnr.*` attribute |
| `google_adk` | any `gcp.vertex.agent.*` attribute |

`llm.request.type` and `llm.request.functions.*` count for both `openinference` (prefix `llm.`) and `openllmetry`. That is harmless: `conventions` is a debug aid.

## Mapping tables

### Span kind

| Source | Value → `span_kind` |
|---|---|
| `cetra.span.kind` | any valid kind, verbatim |
| LiveKit Agents (scope `livekit-agents`, span name) | `llm_node` → `chain`; `llm_request_run` and `start_agent_activity` → `span`. Consumes nothing, so `gen_ai.operation.name` still fills the operation column; `llm_request` is decided by its `chat` operation (`llm`) (R-LK-2, D-IN-5) |
| `gen_ai.operation.name` | `chat`, `text_completion`, `text_completions`, `generate_content`, `response`, `call_llm` → `llm`; `embeddings`, `embedding`, `aembedding` → `embedding`; `execute_tool` → `tool`; `invoke_agent`, `create_agent` → `agent`; `retrieval` → `retriever`; `invoke_workflow`, `invoke_runner`, `plan`, `execute_event_loop_cycle` → `chain`; `tts`, `stt` → `span` (Pipecat's speech spans, R-PC-2). Any other value does not decide the kind |
| VoltAgent (`voltagent` convention, after `gen_ai.operation.name`) | `span.type` `llm` → `llm`, `tool` → `tool`; any other `span.type` (`memory`, `guardrail`, `workflow-step`, …) decides nothing and does not fall to `entity.type`. Without `span.type`, `entity.type` `agent` → `agent`. Only the values a capture covers are mapped (D-IN-6, IN4.7) |
| `mastra.span.type` | `model_generation`, `model_step`, `processor_run`, `workflow_step` → `chain` (Mastra's steps around a model call, D-IN-5); `generic`, `model_chunk` and any other value do not decide the kind |
| `openinference.span.kind` | `LLM` → `llm`, `EMBEDDING` → `embedding`, `TOOL` → `tool`, `AGENT` → `agent`, `CHAIN` → `chain`, `RETRIEVER` → `retriever`, `RERANKER` → `reranker`, `GUARDRAIL` → `guardrail`, `EVALUATOR` → `evaluator` |
| `ai.operationId` (Vercel) | `*.doGenerate`, `*.doStream` → `llm`; `ai.generateText`, `ai.streamText`, `ai.generateObject`, `ai.streamObject` → `chain`; `ai.toolCall` → `tool`; `*.doEmbed` → `embedding`; `ai.embed`, `ai.embedMany` → `chain` (D-B1-6) |
| `traceloop.span.kind` | `workflow`, `task` → `chain`; `agent` → `agent`; `tool` → `tool` |
| `llm.request.type` (OpenLLMetry) | `chat`, `completion` → `llm`; `embedding` → `embedding` |
| `langfuse.observation.type` | `generation` → `llm`, `embedding`, `tool`, `retriever`, `agent`, `chain`, `evaluator`, `guardrail` verbatim; `span`, `event` → `span` |
| `lmnr.span.type` | `LLM`, `CACHED` → `llm` only when the span also has a model or a token count: `gen_ai.request.model`, `gen_ai.response.model` or `llm.model_name` as a non-empty string, or `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`, `gen_ai.usage.prompt_tokens`, `gen_ai.usage.completion_tokens`, `llm.token_count.prompt` or `llm.token_count.completion` as a non-zero integer. Without one, `LLM` and `CACHED` are `chain`: OpenHands wraps each model call in such a span, which repeats its child's cost (D-IN-23). Those keys are peeked, not consumed. `TOOL` → `tool`; `EXECUTOR` → `agent`; `EVALUATOR`, `EVALUATION`, `HUMAN_EVALUATOR` → `evaluator`; others → `chain` |
| fallback | `gcp.vertex.agent.llm_request` present without `gen_ai.tool.name` → `chain` (Google ADK `call_llm`, D-B1-8); else `gen_ai.tool.name` or `gen_ai.tool.call.id` present → `tool`, checked before the rows below |
| Agent Framework keys (scope `agent_framework`) | On a span whose instrumentation scope name is `agent_framework` and that has no `gen_ai.operation.name`: `executor.id`, `edge_group.id` or `workflow.id` present → `chain` (Microsoft Agent Framework's executors, edge groups and `workflow.build`, D-IN-5). The keys are peeked, not consumed. On any other scope they decide nothing |
| `mirascope.type` (scope starting with `mirascope`) | On a span whose instrumentation scope name starts with `mirascope`: `trace`, `response_resume` → `chain` (Mirascope's `@ops.trace` spans, D-IN-23). Any other value, and any other scope, does not decide the kind |
| Bifrost (scope `bifrost`) | On a span whose instrumentation scope name is `bifrost` and that has no `gen_ai.operation.name`: `gen_ai.request.model` or `gen_ai.response.model` present → `chain` (Bifrost's server root span repeats its `chat` child's model and content, D-IN-25). Any other span, and any other scope, does not decide the kind |
| Pipecat turns (scope `pipecat.turn`) | On a span of scope `pipecat.turn` whose span name is `conversation` or `turn` → `chain` (R-PC-3, D-IN-5). The same names on another scope decide nothing |
| Prompt Flow `span_type` (scope `promptflow`) | `LLM` → `llm`, `Embedding` → `embedding`, `Retrieval` → `retriever`, `Flow` and `LangChain` → `chain`, `Function` → `span` (R-PF-1, D-IN-5). Any other value decides nothing. The same value on another scope decides nothing |
| Langflow (scope `langflow`) | `trace_type` `agent` → `agent`, `tool` → `tool`, `retriever` → `retriever`, `embedding` → `embedding`, any other value (`llm`, `prompt`, `chain`, …) → `chain`, because the model call is a separate trace (R-LF-1, D-IN-5). Without `trace_type`, `flow_id` present (the flow root) → `chain`. Nothing else on this scope decides the kind |
| n8n (scope `n8n-workflow`) | `workflow.execute` → `chain`; `node.execute` with no `gen_ai.operation.name` → `span` (R-N8N-2, R-N8N-3, D-IN-5). A `node.execute` with an operation is decided by the GenAI rules above. The stored span name is not changed |
| OpenLIT (scope starting `openlit.instrumentation.`) | On such a span, when `gen_ai.operation.name` did not decide: `gen_ai.operation.type` `invoke_agent` → `agent`, `execute_task` → `chain` (Browser Use 0.x's agent and step spans, R-OL-1, D-IN-26). Any other value decides nothing. Unit-tested only |
| OpenLIT vector databases (scope starting `openlit.instrumentation.`, `gen_ai.operation.name` `vectordb`) | A read is `retriever`: `db.operation.name`, lowercased, is `get`, `query` or `search` (Chroma writes `GET`, `INSERT`, `DELETE` in caps; a span with no `db.operation.name` is `span`). Any other value, and a missing key, is `span`: writes stay plain spans (Q1 (a), D-IN-26). The keys are peeked, not consumed; `db.operation.name` stays in `attributes` |
| OpenLLMetry vector databases (scopes `opentelemetry.instrumentation.{chromadb,qdrant,milvus,pinecone,weaviate}`, span name) | The read operations give `retriever`, a fixed table: Chroma `chroma.query`, `chroma.get`; Qdrant `qdrant.query_points`, `qdrant.search`, `qdrant.scroll`; Milvus `milvus.search`, `milvus.query`, `milvus.get`; Pinecone `pinecone.query`, `pinecone.fetch`; Weaviate span names starting `db.weaviate.collections.query.` or `db.weaviate.gql.query.`. Qdrant and Pinecone write no `db.operation`, so the span name is the only key. Every other name decides nothing and the span is `span` by the fallback: writes stay plain spans (Q1 (a), D-IN-26). Consumes nothing. The Pinecone and Weaviate rows are unit-tested only (D-IN-26 item 11) |
| Promptfoo grader (scope `promptfoo.providers`) | A span with `gen_ai.evaluation.name` → `evaluator` (R4, D-IN-26). The key is peeked, not consumed. The grader's model call is its own `chat` span and keeps its tokens |
| model fallback | `gen_ai.request.model` or `llm.model_name` present → `llm`; else `span` |

Note: Vercel's outer `ai.generateText` is `chain` (not `llm`) so tokens/cost are not double-counted with its `doGenerate` child; the outer `ai.embed` / `ai.embedMany` are `chain` against their `doEmbed` child for the same reason. Google ADK 2.x sends `call_llm` without `gen_ai.operation.name`, and its child `generate_content` repeats the usage, so that `call_llm` is `chain` (D-B1-8). Cost is only computed on `llm`/`embedding` spans. `call_llm` is the Google ADK legacy LLM operation. Current adk-python names that span `call_llm`. The operation values it sets are `generate_content`, `execute_tool`, and `invoke_agent`. A span that sends `gen_ai.operation.name = call_llm` is `llm`.

`status` is the OTLP status code: 1 → `ok`, 2 → `error`, otherwise `unset`. `status_message` is the OTLP status message when it is non-empty. When the OTLP status is unset and `langfuse.observation.level` is `ERROR`, `status` is `error`. When the OTLP status message is empty, `langfuse.observation.status_message` fills `status_message`. An attribute is consumed when it fills a column.

### Input / output

| Convention | Input | Output |
|---|---|---|
| cetra | `cetra.input` (+ `cetra.input.format`) | `cetra.output` |
| GenAI | `gen_ai.input.messages` (messages; an array where no element has `parts` and each has a `role` is OpenAI chat format, D-B1-3), `gen_ai.system_instructions`, `gen_ai.tool.definitions`; when a span attribute is absent, the same key on the first `gen_ai.client.inference.operation.details` event that carries it, not the first event of that name (Strands writes one key per event, D-IN-23); tool spans: `gen_ai.tool.call.arguments` (json). In OpenAI chat format, a `tool_calls` element whose `type` is absent or `function`, with `name` and `args` and no `function` object, is a tool call (a Responses-style `{"type": "function_call", …}` element is not), and `content: ""` beside tool calls adds no text part (Bifrost, D-IN-25). On a span whose instrumentation scope name is `bifrost`, a `gen_ai.input.messages` or `gen_ai.output.messages` value that is not a JSON array whose every element is an object is the field's plain value (rule 10), with no conversion failure: Bifrost's server root span repeats its `chat` child's content as a bare string, in input and output alike (D-IN-25). A value of `gen_ai.input.messages`, `gen_ai.output.messages` or `gen_ai.system_instructions` that starts with `HIDDEN:` is masked content, not captured content (Koog's non-verbose mode, D-IN-30): the key is consumed, the field stays empty, no later source is read and no error is recorded. On a span whose instrumentation scope name is `ai` (Cloudflare AI Gateway's OTLP export, span `cf.aig.request`), a `gen_ai.input.messages` value that is a JSON object is the request body: its `messages` array is read as above, and any other body (`{text}` for embeddings) is its plain value (rule 10), with no conversion failure; when `gen_ai.input.messages` is absent, `gen_ai.prompt_json` (the key Cloudflare's docs list) is read the same way, and as messages when it is not an object (D-IN-34). On another scope these rules do not apply, and `gen_ai.prompt_json` is not read | `gen_ai.output.messages`, span attribute else the same key on that event, the same way; an OpenAI `choices` element `{message, finish_reason}` is that message (its null fields dropped) with its finish reason (D-B1-3), with the same Bifrost rules for tool calls and empty content; when the output is one assistant message with no parts and the span has `gen_ai.completion.0.function_call.name`, that key and `gen_ai.completion.0.function_call.arguments` become one tool call of that message, marked payload whatever the detected conventions (LiteLLM, D-IN-25); on scope `ai`, a `gen_ai.output.messages` value that is a JSON object, else `gen_ai.completion_json` the same way, is the upstream's native response, taken from its `result` when that is an object (`{state, result}`): its `choices` are read as above, an Anthropic message (a string `role` and a `content` array) is one message, its `role` and `content` only, whose finish reason is a string `stop_reason`, and any other body (`{data, shape}` for embeddings) is its plain value, the whole object (rule 10), with no conversion failure (D-IN-34); tool spans: `gen_ai.tool.call.result` |
| GenAI framework attributes | After the GenAI sources above and before the legacy events, each gated rule fills a field nothing higher filled, and consumes its key only when it fires: on a `pydantic-ai`-scoped `invoke_agent` span, `pydantic_ai.all_messages` (canonical messages, the whole conversation) → input and `final_result` → output (rule 10) (D-IN-23); on a span whose scope name starts with `mirascope`, `mirascope.trace.arg_values` → input and `mirascope.trace.output` → output (rule 10) (D-IN-23); on a span with `mastra.span.type = T` (`T` matching `[a-z_]+`), `mastra.<T>.input` → input and `mastra.<T>.output` → output (rule 10) (D-IN-23). When a higher source fills the field, the rule's key is not consumed and stays in `attributes` | the same |
| GenAI legacy events | events `gen_ai.system.message`, `gen_ai.user.message`, `gen_ai.assistant.message`, `gen_ai.tool.message` → messages. These are log records in the semconv; on spans they appear only through bridges such as Strands and Logfire. A `tool_call_response` part that has `result` and no `response` (Pydantic AI) is renamed before conversion (D-IN-23). An event with a `gen_ai.event.content` attribute whose string value is a JSON object: that object is the event's message, its null-valued keys dropped and its `role` lowercased (Semantic Kernel writes `Assistant`); the event's other attributes (such as `gen_ai.system`) are not merged in (Semantic Kernel .NET, D-IN-30). A `gen_ai.event.content` string that is not a JSON object is not Semantic Kernel's: the event is read from its own attributes as though the attribute were absent | event `gen_ai.choice` → messages. With a `gen_ai.event.content` JSON object, the object's `message` object is the message, with the choice's top-level `finish_reason` when that is a string, lowercased as the role is (Semantic Kernel writes `Stop`; Semantic Kernel .NET, D-IN-30) |
| Strands legacy events (scope starting with `strands`) | On a span whose instrumentation scope name starts with `strands`, the legacy events carry Bedrock Converse blocks and are read per the span's `gen_ai.operation.name` (D-IN-23): on `chat` and `execute_event_loop_cycle`, each `gen_ai.system.message`, `gen_ai.user.message`, `gen_ai.assistant.message` and `gen_ai.tool.message` event's `content` (a JSON array of Converse blocks) is one message with the role of its event, each part's id being the `toolUseId` of its `toolResult` block. On `invoke_agent` the same events are the input, read the same way (its output stays the plain-string choice below). The generic legacy path above does not run for these spans, and an event this table does not place on the span is not read | on `chat` and `execute_event_loop_cycle`, `gen_ai.choice`'s `message` (Converse blocks) is the assistant output message with the event's `finish_reason` (its `tool.result` is ignored); on `execute_tool`, `gen_ai.tool.message`'s `content` is the span's input (json, not a message) and `gen_ai.choice`'s text blocks joined with `\n` are its output (text); on `invoke_agent`, `gen_ai.choice`'s plain-string `message` is the span's output (text), as is |
| OpenInference | `llm.input_messages.{i}.message.*` (flattened → messages); a message with role `function`, no `message.content` and `llm.input_messages.{i}.function.{m}` JSON objects `{name, content, call_id, is_error}` is one `tool` message with one `tool_call_response` part `{id: call_id, response: content}` per object, `name` and `is_error` kept as extras (AutoGen, D-IN-23); else `input.value` (format from `input.mime_type`: `application/json` → json when the value parses as JSON, otherwise text, as any other label is — Agno labels its plain-text agent output `application/json`, D-IN-23). `__REDACTED__`, the value OpenInference writes for hidden content, is not captured content: as `input.value` it leaves `input` empty, and as a message's text it is dropped while the role and tool calls stay (D-B1-10) | `llm.output_messages.{i}.message.*`, with the same `function` rule; else `output.value`, with the same `__REDACTED__` and mime rules |
| Vercel | `ai.prompt.messages` (JSON, converted) or `ai.prompt`; tool: `ai.toolCall.args`. Part shapes below | On `llm` spans: `ai.response.text` + `ai.response.toolCalls` → one assistant message (finish reason: rule 16). On other kinds: `ai.response.text`, else `ai.response.object`, as a non-message value (rule 10). Tool: `ai.toolCall.result` |
| VoltAgent (`voltagent` convention; plain `input` and `output` are read on every VoltAgent span and are in no static registry, so other conventions' rules never drop them) | `llm.messages` on `llm` spans (a JSON array of AI SDK `{role, content}` messages, converted by the Vercel converter, D-IN-6); else plain `input` (rule 10). A value that does not convert stores its raw JSON, or text, and records `messages:voltagent:input` | plain `output` (rule 10). `llm` spans have no output of their own |
| OpenLLMetry | `gen_ai.prompt.{i}.role/content` (+ `tool_calls`) → messages; else `traceloop.entity.input` | `gen_ai.completion.{i}.*`; else `traceloop.entity.output`. A completion message without `role` is an assistant message, and its `function_call.{name,arguments}` object becomes one tool-call part after any text part (LiteLLM, D-IN-25); a `function_call` value that is not an object, and an object without a string `name`, stay on the message, and the raw value stored on a conversion failure is the client's |
| Langfuse | `langfuse.observation.input`, else `langfuse.trace.input`. An OpenAI message array or one message object becomes messages; any other value follows rule 10 | `langfuse.observation.output`, else `langfuse.trace.output`, the same way |
| Laminar | `lmnr.span.input`. Canonical messages (objects with `parts`) or an OpenAI message array or one message object; any other value follows rule 10 | `lmnr.span.output`, the same way |
| Scoped content (D-IN-6, D-IN-26 item 9; scope `pipecat*` and `livekit-agents`, read only where the rows above left the field empty, and no convention ranks it) | Pipecat (scope starting with `pipecat`): plain `input`; a JSON array that converts as OpenAI chat messages is messages, else rule 10 (a failed conversion adds no error code). LiveKit (scope `livekit-agents`): `lk.pii.user_input`, else `lk.pii.chat_ctx` (LiveKit's JSON, stored as JSON), else `lk.pii.function_tool.arguments` | Pipecat: plain `output` (rule 10). LiveKit: `lk.pii.response.text`, else `lk.pii.function_tool.output`. A key is consumed only when it fills the field; an empty string is absent |
| Scoped content, Prompt Flow and Langflow (scope `promptflow` and `langflow`, R-PF-3, R-LF-2) | Prompt Flow: `inputs`; on an `llm` span, when its `messages` array converts as OpenAI messages, messages, else rule 10. Langflow: `inputs`, rule 10 (JSON text is stored as JSON) | Prompt Flow: `output`; on an `llm` span, `choices[0].message` as one message when it converts, else rule 10. Langflow: `outputs`, rule 10 |
| Scoped content, Quarkus LangChain4j (scope `io.quarkus.opentelemetry`, D-IN-30; read only where the rows above left the field empty) | `gen_ai.prompt`, rule 10 | `gen_ai.completion`, rule 10 |
| Google ADK | `gcp.vertex.agent.llm_request`: Gemini `contents` become messages, `config.system_instruction` becomes system instructions, and `config.tools` becomes tool definitions. On a tool span, `gcp.vertex.agent.tool_call_args` is JSON. An object without `contents` stays in `attributes` | `gcp.vertex.agent.llm_response`: `content` becomes one message and `finish_reason` is copied onto it. On a tool span, `gcp.vertex.agent.tool_response` is JSON |

Message conversion: each converter (OpenAI chat format, Anthropic content blocks, Gemini `parts`, OpenInference flattened, Vercel `CoreMessage`, Bedrock Converse blocks) maps into the canonical format of 01. In the OpenAI chat converter, a `tool_calls` element whose `type` is absent or `function`, with `name` and `args` and no `function` object, is a tool call (`args` parsed as `function.arguments` is; Bifrost, D-IN-25; a Responses-style `{"type": "function_call", …}` element stays unmodelled), and `content: ""` beside a non-empty `tool_calls` array adds no text part. A Converse `{"text": s}` block is a text part, `{"toolUse": {toolUseId, name, input}}` a tool call whose arguments are `input`, and `{"toolResult": {toolUseId, content, status}}` a tool response whose value is the joined text of its text blocks, else the JSON of `content`, with `status` as an extra, and its joined text then goes through rule 6, so JSON text becomes a JSON value; non-text blocks beside a text block in `content` are dropped from the response. A block none of these matches is a conversion failure. If a convention recognizes its source but cannot convert it, the raw value is stored with `format = json` and `attributes` gains `cetra.normalize_error`. Each failure is a code `messages:<convention>:<field>`, where `<convention>` is the convention's stored name (`cetra`, `genai`, `openinference`, `vercel`, `openllmetry`, `langfuse`, `laminar`, `google_adk`) and `<field>` is `input`, `output`, `system_instructions` or `tool_definitions`. Several failures are joined with `,` and no spaces, for example `messages:genai:input,messages:genai:output`. The attribute replaces a client-sent value with the same key. The code never contains payload text.

**Tool definitions** are normalized to one element per tool (rule 7), from the first source that yields any:

- `gen_ai.tool.definitions`;
- OpenInference `llm.tools.N.tool.json_schema`;
- Vercel `ai.prompt.tools` (an array of JSON strings);
- OpenLLMetry `llm.request.functions.N.{name,description,parameters}`;
- Google ADK `gcp.vertex.agent.llm_request` `config.tools`. Each `function_declarations` entry becomes one `{type, name, description, parameters}` object. Any other tool object is kept as one element.

Vercel tool-call parts use `args` (v4) or `input` (v5+). Tool-result parts use `result` (v4) or `output`, where v5+ sends `{type, value}` and the converter takes `value`. `image` and `file` parts carry raw base64 in `image` or `data`, with `mimeType` or `mediaType`, and become `blob` parts.

**Payload encodings.** A message- or JSON-bearing attribute may arrive as a JSON string, as a string containing a JSON string that itself contains JSON (decoded at most twice), or as a structured `arrayValue` or `kvlistValue` converted to JSON with rule 1's encoding.

### Model, provider, usage

| Field | Sources (in precedence order) |
|---|---|
| `request_model` | `gen_ai.request.model`, `llm.model_name`, `embedding.model_name`, `ai.model.id`, `langfuse.observation.model.name`. On a span whose instrumentation scope name starts with `mirascope`, a model that starts with `<provider>/` — `<provider>` the raw lowercased `gen_ai.provider.name`, read before rule 12 aliases it — is stored without that prefix (D-IN-23); a prefix that differs from the provider is not stripped . On a span of the `voltagent` convention, when the sources above leave it empty: `llm.model` (the `llm` span), then `ai.model.name` (the agent span); neither is a response model (D-IN-6, D-IN-23). On scope `promptflow`, on a span whose `span_type` is `LLM` or `Embedding`: an empty request model is the `model` field of the `inputs` JSON (not consumed), and an empty response model is `llm.response.model` (R-PF-2) |
| `response_model` | `gen_ai.response.model`, `ai.response.model`, `llm.response.model_name` (D-B1-9), with the same Mirascope prefix rule as `request_model`; on scope `promptflow` (see `request_model`), `llm.response.model` when those are empty |
| `provider` | `gen_ai.provider.name`, `gen_ai.system`, `gen_ai.model.provider` (Cloudflare AI Gateway's documented key, D-IN-34), `llm.provider`, `llm.system`, `ai.model.provider` (rule 12), then the endpoint (§ Provider from the endpoint), else inferred from model name via price table. A `gen_ai.provider.name` or `gen_ai.system` value in rule 12's framework-name table is skipped and stays unread (D-B1-8, D-IN-15, D-IN-23). On scope `livekit-agents`, a `gen_ai.provider.name` is a host, consumed, when it contains `:`, parses as an IP address, or the endpoint table maps it (`api.openai.com` gives `openai`). A mapped host gives its provider, and an unmapped host or IP no provider, with no later source read. Any other value (`azure.ai.openai`, `gcp.vertex_ai`) is not a host: the key is left alone and the normal provider rules read it (R-LK-1, D-IN-5). The endpoint table does not change |
| `operation` | `gen_ai.operation.name` |
| `input_tokens` | `gen_ai.usage.input_tokens`, `llm.token_count.prompt`, `gen_ai.usage.prompt_tokens`, `ai.usage.inputTokens`, `ai.usage.promptTokens`; on `embedding` spans only, `ai.usage.tokens` (Vercel embed's one count, D-B1-6) |
| `output_tokens` | `gen_ai.usage.output_tokens`, `llm.token_count.completion`, `gen_ai.usage.completion_tokens`, `ai.usage.outputTokens`, `ai.usage.completionTokens` |
| `cache_read_tokens` | `gen_ai.usage.cache_read.input_tokens`, `llm.token_count.prompt_details.cache_read`, `ai.usage.inputTokenDetails.cacheReadTokens`, `ai.usage.cachedInputTokens`, `gen_ai.usage.cache_read_input_tokens`, `gen_ai.usage.details.cache_read_tokens`, `gen_ai.usage.input_tokens.cached`. When none of those is present, `ai.response.providerMetadata` (JSON) supplies `anthropic.cacheReadInputTokens`, otherwise `anthropic.usage.cache_read_input_tokens` (D-B1-2). That attribute stays in `attributes` |
| `cache_write_tokens` | `gen_ai.usage.cache_write.input_tokens`, `gen_ai.usage.cache_creation.input_tokens`, `llm.token_count.prompt_details.cache_write`, `ai.usage.inputTokenDetails.cacheWriteTokens`, `gen_ai.usage.cache_creation_input_tokens`, `gen_ai.usage.cache_write_input_tokens`, `gen_ai.usage.details.cache_write_tokens`. When none of those is present, `ai.response.providerMetadata` (JSON) supplies `anthropic.cacheCreationInputTokens`, otherwise `anthropic.usage.cache_creation_input_tokens`. That attribute stays in `attributes` |
| `reasoning_tokens` | `gen_ai.usage.reasoning.output_tokens`, `llm.token_count.completion_details.reasoning`, `ai.usage.outputTokenDetails.reasoningTokens`, `ai.usage.reasoningTokens`, `gen_ai.usage.reasoning_tokens`, `gen_ai.usage.output_tokens.reasoning` |
| `total_tokens` | `llm.token_count.total`, `gen_ai.usage.total_tokens`, `ai.usage.totalTokens`, `ai.usage.tokens`, `llm.usage.total_tokens`, else rule 4 |
| `ttft_ns` | `cetra.ttft_ns` (nanoseconds); `gen_ai.response.time_to_first_chunk` (seconds, ×1e9); `gen_ai.client.operation.time_to_first_chunk` (seconds, ×1e9; Vercel v7); `gen_ai.server.time_to_first_token` (milliseconds, ×1e6; read only on a span whose instrumentation scope name starts with `strands`, where Strands writes it, D-IN-5); `ai.response.msToFirstChunk`, then `ai.stream.msToFirstChunk` (milliseconds, ×1e6); `langfuse.observation.completion_start_time`, then `mastra.completion_start_time` (an instant: epoch nanoseconds or RFC 3339, also as a JSON string literal; `ttft = instant − start_time`, null when negative). When no attribute gives it, events: the OpenInference event `First Token Stream Event`, else the earliest `gen_ai.content.completion.chunk` or `llm.content.completion.chunk` event (OpenLLMetry, Laminar); `ttft = event time − start_time`, null when negative. The events stay in `events` (D-B1-4) |
| `request_params` | every `gen_ai.request.*` except `gen_ai.request.model`, then `llm.invocation_parameters`, `ai.settings.*`, `langfuse.observation.model.parameters` (rule 8) |

`langfuse.observation.usage_details` is a JSON object, read after the attribute sources above and only for a column those sources left empty. `input`, `output`, and `total` fill those columns. `input_cached_tokens`, else `cache_read_input_tokens`, fills cache read. `cache_creation_input_tokens` fills cache write. `output_reasoning_tokens`, else `reasoning_tokens`, fills reasoning. The `input` count excludes cache (see the token table). The SDK's OpenAI wrapper copies the OpenAI usage object instead (D-B1-1): each OpenAI key is read when its Langfuse key is absent. `prompt_tokens` fills input and includes cache, `completion_tokens` fills output, `total_tokens` fills total, `prompt_tokens_details.cached_tokens` fills cache read, and `completion_tokens_details.reasoning_tokens` fills reasoning. The attribute is consumed when it fills a column. A value that is not a JSON object stays in `attributes`.

`gcp.vertex.agent.llm_response` may carry `usage_metadata`. It is read after the attribute sources and after `usage_details`, and only for a column those left empty. `prompt_token_count` fills input, `candidates_token_count` fills output, `thoughts_token_count` fills reasoning, `cached_content_token_count` fills cache read, and `total_token_count` fills total. `candidates_token_count` excludes thoughts, so reasoning is added to the output (see the token table). The attribute is the response payload and is not consumed by this read. `gen_ai.usage.*` on the same span stays inclusive (D113).

### Provider from the endpoint

When the provider is still empty after the sources above, or is `openai`, and the span is an `llm` or `embedding` span, the endpoint names the provider (D-IN-2). The host comes from the keys `server.address`, `url.full` and `gen_ai.openai.api_base`, tried in that order: the first one whose value yields a host (a non-empty string from which a host can be read) decides, and a key with an empty or unparsable value is skipped. A URL is reduced to its host: scheme, user-info, port, path, query, fragment and a trailing dot are dropped, and the host is lowercased. If the host is in the table below, it is the provider; a `*.` entry matches a host that ends with the rest after a dot. The first matching entry wins. A provider that another source named (other than `openai`) is kept. The three host keys stay in `attributes`.

| Host | Provider |
|---|---|
| `openrouter.ai` | `openrouter` |
| `api.groq.com` | `groq` |
| `api.x.ai` | `x_ai` |
| `api.deepseek.com` | `deepseek` |
| `api.fireworks.ai` | `fireworks_ai` |
| `api.together.xyz` | `together_ai` |
| `api-inference.together.ai` | `together_ai` |
| `api.together.ai` | `together_ai` |
| `api.novita.ai` | `novita` |
| `dashscope.aliyuncs.com` | `dashscope` |
| `dashscope-intl.aliyuncs.com` | `dashscope` |
| `*.maas.aliyuncs.com` | `dashscope` |
| `router.huggingface.co` | `huggingface` |
| `api.cloudflare.com` | `cloudflare` |
| `*.cloud.databricks.com` | `databricks` |
| `*.azuredatabricks.net` | `databricks` |
| `*.gcp.databricks.com` | `databricks` |
| `api.cerebras.ai` | `cerebras` |
| `api.perplexity.ai` | `perplexity` |
| `api.moonshot.ai` | `moonshot` |
| `api.moonshot.cn` | `moonshot` |
| `api.z.ai` | `zai` |
| `open.bigmodel.cn` | `zai` |
| `api.sambanova.ai` | `sambanova` |
| `api.studio.nebius.com` | `nebius` |
| `api.tokenfactory.nebius.com` | `nebius` |
| `api.mistral.ai` | `mistral_ai` |
| `*.openai.azure.com` | `azure.ai.openai` |
| `*.services.ai.azure.com` | `azure.ai.inference` |
| `*.cognitiveservices.azure.com` | `azure.ai.openai` |
| `api.deepinfra.com` | `deepinfra` |
| `inference.baseten.co` | `baseten` |
| `*.api.baseten.co` | `baseten` |
| `api.hyperbolic.xyz` | `hyperbolic` |
| `integrate.api.nvidia.com` | `nvidia_nim` |
| `api.minimax.io` | `minimax` |
| `api.minimaxi.com` | `minimax` |
| `api.cohere.com` | `cohere` |
| `api.cohere.ai` | `cohere` |
| `ollama.com` | `ollama` |
| `aiplatform.googleapis.com` | `gcp.vertex_ai` |
| `ark.cn-beijing.volces.com` | `volcengine` |
| `ark.ap-southeast.bytepluses.com` | `byteplus` |
| `api.sarvam.ai` | `sarvam` |
| `qianfan.baidubce.com` | `qianfan` |
| `api.cometapi.com` | `cometapi` |
| `api.doubleword.ai` | `doubleword` |
| `ai-gateway.vercel.sh` | `vercel_ai_gateway` |
| `oai.helicone.ai` | `helicone` |
| `ai-gateway.helicone.ai` | `helicone` |
| `api.portkey.ai` | `portkey` |
| `aigw.portkey.ai` | `portkey` |
| `gateway.ai.cloudflare.com` | `cloudflare_ai_gateway` |

### Token semantics

Every usage source declares whether its input count includes cache tokens and whether its output count includes reasoning tokens (D110). Exclusive sources are added back. Safety net: if `input_tokens < cache_read + cache_write` after resolution, the input is treated as exclusive, the cache is added back, and the warning `input_excludes_cache` is recorded.

| Source | Input includes cache | Output includes reasoning |
|---|---|---|
| GenAI `gen_ai.usage.*` | yes (semconv) | yes |
| OpenInference `llm.token_count.*` | yes | yes |
| VoltAgent `llm.usage.*` (`llm` spans of the `voltagent` convention, read after every source above and consumed only when they fill their column) | yes (`llm.usage.prompt_tokens` 131 with 64 `cached_tokens`) | yes (`llm.usage.completion_tokens` 12 with 4 `reasoning_tokens`) |
| Prompt Flow `llm.usage.*` (`llm` and `embedding` spans of scope `promptflow`, the same keys and rules as VoltAgent's; R-PF-2) | yes (`llm.usage.prompt_tokens`) | yes (`llm.usage.completion_tokens`); `llm.usage.total_tokens` is a total source as above |
| Vercel v6 (`inputTokenDetails` present) | yes (`noCacheTokens` + cache) | yes |
| Vercel ≤ v5 + provider `anthropic` | **no** (`vercel/v5-anthropic-cache`, D113) | yes |
| Vercel other | yes | yes |
| OpenLLMetry Anthropic | yes (`openllmetry/anthropic-cache-tokens`: input 2100 = raw 100 + cache 1800 + 200, D113) | yes |
| Gemini-native `usage_metadata` (`thoughts_token_count`) | yes | **no**: thoughts are outside the output, so add `reasoning` to the output |
| `gen_ai.usage.*` on an ADK span | unverified (D113): no ADK capture has cache tokens; treat as yes | yes (`google_adk/agent-thoughts`: output 20 = candidates 14 + thoughts 6) |
| Langfuse `usage_details` | the `input` key excludes `input_cached_tokens` / `cache_read_input_tokens`; the OpenAI `prompt_tokens` key includes cache (D-B1-1) | yes |

The Vercel ≤ v5 + Anthropic rule keys on the span's `ai.*` attributes plus the normalized provider. It applies even when the count was read from `gen_ai.usage.input_tokens` on that same span, because Vercel mirrors its own count there.

Per-modality counts (`gen_ai.usage.{audio,image,text}.*`, `llm.token_count.*_details.audio`) are subsets. They never add to any column and stay in `attributes` as unconsumed attributes.

### Context fields

| Field | Sources |
|---|---|
| `session_id` | `cetra.session.id`, `session.id`, `gen_ai.conversation.id`, `traceloop.association.properties.session_id`, `ai.telemetry.metadata.sessionId`, `ai.settings.context.sessionId` (Vercel v7, D-B1-5), `langfuse.session.id`, `lmnr.association.properties.session_id`, `gcp.vertex.agent.session_id` (D-B1-8), `mirascope.ops.session.id` (last; on every Mirascope span, D-IN-5), `conversation.id` (last; on a span of scope `pipecat.turn` only, R-PC-3)  On a span of the `voltagent` convention, when those are empty: `conversation.id`, else `voltagent.conversation_id` (D-IN-6) |
| `user_id` | `cetra.user.id`, `user.id`, `enduser.id`, `traceloop.association.properties.user_id`, `ai.telemetry.metadata.userId`, `ai.settings.context.userId` (D-B1-5), `langfuse.user.id`, `lmnr.association.properties.user_id`, `enduser.pseudo.id` (last; § Coding agents) |
| `tags` | `cetra.tags`, `tag.tags`, `ai.telemetry.metadata.tags`, `langfuse.trace.tags`, `lmnr.association.properties.tags`. Each source is a string array or a string containing a JSON array of strings. Any other form, such as a comma-separated list, is not a tag source: it is consumed and stays in `attributes` (rule 2) |
| `metadata` | `cetra.metadata.*` (one attribute per key), `metadata` (OI, JSON object string), `ai.telemetry.metadata.*`, `ai.settings.context.*` (Vercel v7's `context` option, D-B1-5), `ai.telemetry.functionId` (stored as `functionId`), `traceloop.association.properties.*`, `traceloop.workflow.name` (stored as `workflow`), `langfuse.trace.metadata.*`, `lmnr.association.properties.metadata.*` |
| `environment` | `cetra.environment`, resource `deployment.environment.name`, `deployment.environment`, `langfuse.environment`. A reserved value received over OTLP (`cetra-eval`, `cetra-playground` or `cetra-assistant`; D-V-33, D-AS-11) is rewritten to its `-external` alias (`cetra-eval-external`, `cetra-playground-external`, `cetra-assistant-external`) by the OTLP handler after normalization, and the warning code `reserved_environment` is added to `cetra.normalize_warning` (rule 18; D161, D-G-7). `normalize` itself does not rewrite it, so in-process evaluation spans keep the name |
| `release` | `cetra.release`, resource `service.version`, `langfuse.release`, `lmnr.span.release` (span) |
| `prompt_name`, `prompt_version` | Span attributes only (D-V-16). Pairs in precedence order: `cetra.prompt.name` with `cetra.prompt.version`, then `langfuse.observation.prompt.name` with `langfuse.observation.prompt.version`. The first name that is not blank (after trimming) wins, and it is stored as read. The version is read only from the pair of the winning name. The other pair's keys are never read and stay in `attributes`. A version must be an integer ≥ 1, given as an integer, a string holding one, or a whole double (rule 20). Any other value, such as `0`, `-1`, `1.5`, `"x"` or a boolean, leaves the version empty, keeps the key in `attributes` and records `invalid_prompt_version`; the name is still stored. A version whose pair has no name leaves its keys in `attributes` and records `prompt_version_without_name`. A blank or missing name means no prompt. The prompt is not checked against the registry |
| `service_name` | resource `service.name` |
| experiment linkage | `cetra.experiment.id`, `cetra.dataset_item.id` → stored in `metadata` under the reserved keys `cetra.experiment_id`, `cetra.dataset_item_id` (06) |

Span-level context fields are copied to the trace partial; the SDK sets them on every span inside a context block so traces are consistent even without the root.

## Normalization rules (clarifications)

These rules resolve ambiguities in the tables above. They were fixed while writing the first hand-written fixtures (D68); `fixtures/otlp/` pins them.

1. **Map values** (`attributes`, `resource_attributes`, `metadata`): OTLP `stringValue` is stored verbatim (no JSON quotes). Every other `AnyValue` is stored as its compact JSON encoding: int → `1200`, double → `0.2`, bool → `true`, array → `["stop"]`, kvlist → JSON object, bytes → base64 JSON string. A metadata source that is a JSON object string (OpenInference `metadata`) is expanded into one entry per key, using the same rule for each value.
2. **Consumed attributes:**
   - *Payload* attributes are always removed from `attributes` once consumed. These are every attribute that feeds `input`, `output`, `system_instructions` or `tool_definitions`, including flattened `llm.input_messages.*`, `llm.output_messages.*`, `llm.tools.*` and `gen_ai.prompt.*`/`gen_ai.completion.*`.
   - Payload attributes of **lower-precedence** conventions for a field that a higher-precedence source already filled are removed too, for example OpenInference `input.value` when `llm.input_messages.*` exist. Events consumed as payload sources are removed from `events`. That covers `gen_ai.client.inference.operation.details`, the legacy `gen_ai.*.message` events and `gen_ai.choice`.
   - Every other consumed attribute is kept in `attributes` if its encoded value is at most 256 bytes; otherwise it is removed.
   - *Format hints* (`input.mime_type`, `output.mime_type`) are not payload attributes. They are consumed attributes and follow the previous bullet, even when the payload they describe was dropped.
3. **Tokens and cost** are normalized only on `llm` and `embedding` spans. On other kinds the usage attributes stay in `attributes`, and the token and cost columns are null. This prevents double counting with child LLM spans (Vercel `ai.generateText`). `provider`, `request_model`, `response_model`, `operation` and `request_params` are normalized on every kind.
4. **`total_tokens`**: taken from a total attribute if present, else `input_tokens + output_tokens` when both are known, else null.
5. **System messages:** system messages that arrive *inside* a message list (OpenInference, OpenLLMetry, Vercel) stay in `input` as `role: system` messages. `system_instructions` is filled only from dedicated sources (`gen_ai.system_instructions`).
6. **Tool calls:** a tool call's `arguments` (and a tool response's `response`) is parsed into a JSON value when it is a string containing valid JSON; otherwise it is kept as a JSON string.
7. **`tool_definitions`**: a JSON array, with one element per tool (parsed JSON schema objects), in index order.
8. **`request_params`**: a compact JSON object with keys sorted alphabetically. Null when there are no parameters. Sources, in precedence order: every `gen_ai.request.*` attribute except `gen_ai.request.model` (the key is the suffix), `llm.invocation_parameters` (a JSON object string, expanded), `ai.settings.*` except `ai.settings.context.*` (D-B1-5) (the suffix, with no case conversion: `ai.settings.maxRetries` → `maxRetries`; `intValue` → JSON number), and `langfuse.observation.model.parameters` (a JSON object string, expanded). A parameters value that is not a JSON object is ignored and the attribute stays. On a duplicate key the higher-precedence source wins. The source attributes are consumed attributes (rule 2).
9. **Previews** (max 512 Unicode scalar values, cut with no ellipsis):
   - `messages` input: text parts of the last `user` message, joined with `\n`. If there is no user message, use the last message's text parts. If that message has no text part, the non-empty `transcript`s of its `uri` and `blob` parts, joined with `\n`.
   - `messages` output: text parts of the last message, joined with `\n`. If that message has no text part, the non-empty `transcript`s of its `uri` and `blob` parts, joined with `\n`. Null if it has none of these.
   - `json`: the compact JSON.
   - `text`: the text.
10. **Payload format for non-message values:** a value that parses as a JSON object or array is `json`; any other string is `text`. So Vercel `ai.prompt` (JSON object string) is `json`, and `ai.response.text` on a non-`llm` span is `text`.
11. **Context fields consumed from metadata-like sources** (`ai.telemetry.metadata.sessionId`/`userId`, `traceloop.association.properties.session_id`/`user_id`, …) fill `session_id`/`user_id` and are **not** duplicated in the `metadata` map. Their sibling keys do go to `metadata`, with the source prefix stripped (`ai.telemetry.metadata.feature` → `feature`).
12. **`provider`** is lowercased, then mapped through an alias table owned by `cetra-otel`. Exact keys are applied first. Unknown values are kept lowercased.
    - Exact: `openai.chat`, `openai.responses`, `openai:completions`, `openai:responses` → `openai` (the `openai:` pair is Mirascope's, D-IN-23); `open_ai` → `openai` (Quarkus LangChain4j, D-IN-30); `anthropic.messages` → `anthropic`; `xai` → `x_ai`; `gemini` → `gcp.gemini`; `google` → `gcp.gen_ai`; `vertexai`, `vertex_ai` → `gcp.vertex_ai`, and any value that starts with `vertex_ai-` (LiteLLM's `vertex_ai-anthropic_models`) → `gcp.vertex_ai`; `azure`, `az.ai.openai` → `azure.ai.openai`; `az.ai.inference` → `azure.ai.inference`; `mistralai`, `mistral` → `mistral_ai`; `aws`, `bedrock` → `aws.bedrock`; `fireworks` → `fireworks_ai`; `together`, `togetherai` → `together_ai`; `watsonx`, `ibm` → `ibm.watsonx.ai`; `oracle` → `oci`; `azure_ai` → `azure.ai.inference`; `ollama_chat` → `ollama`; `cohere_chat` → `cohere`; `text-completion-openai` → `openai`; `clf_ai_gateway` → `cloudflare_ai_gateway` (D-IN-15); `internal-workers-ai` → `cloudflare` (Workers AI in Cloudflare AI Gateway's export, D-IN-34). These are the names instrumentations write (Google ADK and the Google GenAI SDK, OpenInference, Azure and AWS). They are checked before the well-known list.
    - Framework names, never providers: `autogen`, `browser_use` (R-OL-3), `gcp.vertex.agent`, `koog` (D-IN-30), `microsoft.agent_framework`, `spring_ai`, `strands-agents`. A `gen_ai.provider.name` or `gen_ai.system` value in this list (compared lowercased) is skipped and stays unread, so the next source or the endpoint decides (D-IN-15, D-B1-8, D-IN-23).
    - Semconv well-known values are kept as they are: `aws.bedrock`, `azure.ai.openai`, `azure.ai.inference`, `gcp.vertex_ai`, `gcp.gemini`, `gcp.gen_ai`, `x_ai`, `ibm.watsonx.ai`, `mistral_ai`, `groq`, `deepseek`, `perplexity`, `cohere`, `anthropic`, `openai`.
    - Vercel ids, applied only to a value read from `ai.model.provider`: `google.generative-ai` → `gcp.gemini`; `google.vertex.*` → `gcp.vertex_ai`; `amazon-bedrock` → `aws.bedrock`; `azure.*` → `azure.ai.openai`; `xai.*` → `x_ai`; `mistral.*` → `mistral_ai`; otherwise `<name>.<anything>` → `<name>`. A semconv value such as `aws.bedrock` is not passed through these rules.
13. **`conventions`** are listed in precedence order (§ Convention detection), without duplicates.
14. **Truncation of strings:** cut at the largest UTF-8 character boundary ≤ the limit, then append the marker. The stored value is therefore slightly longer than the limit. Payloads are measured **after** media extraction.
15. **Rejected spans:** a span is rejected (counted in `partial_success.rejected_spans`; the reason codes are rule 21) when:
    - its trace ID or span ID is missing, of the wrong length or all zeros;
    - `start_time_unix_nano` or `end_time_unix_nano` is above `i64::MAX` (rule 17);
    - its `start_time` is before 2000-01-01T00:00:00Z, before `ingest_time − retention_days` of its project (when the project has a retention), or more than 1 day after `ingest_time` (D85). The ingest context carries the project's `retention_days`.

    The other spans of the request are still accepted. An all-zero `parentSpanId`, or one whose length is not 8 bytes, is treated as absent. `partial_success.error_message` is rule 21.
16. **Finish reasons.** In a GenAI output message list, each message keeps its own `finish_reason`. A missing one is filled from `gen_ai.response.finish_reasons[i]`. For OpenLLMetry, `gen_ai.completion.N.finish_reason` goes on message N. For OpenInference, `llm.output_messages.N.message.finish_reason` goes on message N when present. For a message built from flat attributes (Vercel `doGenerate`/`doStream`): the first element of `gen_ai.response.finish_reasons` when present, else `ai.response.finishReason`. GenAI wins by the precedence of § Convention detection. The flat-attribute source attributes are consumed attributes (rule 2).
17. **Timestamps** (D106). `start_time_unix_nano` and `end_time_unix_nano` above `i64::MAX` reject the span. `end < start` sets `end_time = start_time` and records the warning `end_before_start`. A zero `end_time_unix_nano` (an unended span) counts as `end < start`.
18. **Warnings.** Recoverable oddities are recorded as warning codes in the attribute `cetra.normalize_warning`: a JSON array of strings, sorted, without duplicates. The normalizer writes this attribute and replaces a client-sent value with the same key. Codes: `duplicate_key`, `end_before_start`, `input_excludes_cache`, `invalid_event_time`, `invalid_number`, `invalid_prompt_version`, `max_depth`, `prompt_version_without_name`, and `reserved_environment`, which only the server's OTLP handler writes (D-G-7). The set is closed. Adding a code means updating this rule.
19. **AnyValue limits** (D107). Nesting deeper than 32 levels (array or kvlist inside array or kvlist) is replaced at depth 33 by the string `[cetra: max depth]`. The attribute name goes into `truncated`, and the `max_depth` warning is recorded. Duplicate keys in one key-value list: the last one wins, and `duplicate_key` is recorded. This applies to attributes, resource attributes, event and link attributes, and nested kvlists.
20. **Numbers.** A field typed as an integer accepts `intValue`, a `doubleValue` with no fractional part, or a string holding a decimal integer. A field typed as a float accepts `intValue`, `doubleValue` or a numeric string. Anything else does not fill the field. The attribute stays in `attributes`, unconsumed, and `invalid_number` is recorded. Negative token counts are invalid numbers. One exception (D-IN-31 item 5): Agent Spec writes the string `null` for every token count it does not know. On its model-call span `LlmGenerationSpan` (its spans carry no instrumentation scope, so the span name is the gate), each of `llm.token_count.prompt`, `llm.token_count.completion`, `llm.token_count.total`, `llm.token_count.prompt_details.cache_read`, `llm.token_count.prompt_details.cache_write` and `llm.token_count.completion_details.reasoning` whose value is exactly `null` is consumed, fills nothing and records no warning. On any other span name the string keeps the behaviour above.
21. **Rejection reasons** (D111). The rejection reasons are `invalid_trace_id`, `invalid_span_id`, `timestamp_overflow` and `start_time_out_of_range`. `partial_success.error_message` lists at most 4 of them with counts, sorted by count descending then by code, for example `rejected 3 spans: invalid_span_id ×2, start_time_out_of_range ×1`. When more than 4 exist, the rest are `, … ×{rest}`. The word is `span` when the total is 1. The message never contains a value from the request.

## Coding agents

Claude Code, Codex CLI, Gemini CLI, GitHub Copilot, Qwen Code, Pi, OpenClaw, OpenCode, Goose, Oh My Pi and Hermes Agent write their spans in their own conventions. `normalize` recognizes them and fills the same columns as every other span (D-CA-3). Their rules run after the generic extraction and before cost. Each rule replaces a generic result only where it states one; a span the agent has no rule for keeps the generic result. The code is `crates/otel/src/agents/` (D-CA-3); `AgentContexts` and `canonical_repository` are its public items.

**Detection.** The first rule that matches wins. It reads the raw attributes, before any convention:

1. A resource `service.name` that is `qwen-code` is Qwen Code. This rule comes first: Qwen Code is a Gemini CLI fork and may carry Gemini's `gen_ai.agent.name`.
2. A span name that starts with `claude_code.` is Claude Code.
3. A resource `service.name` that is `codex`, or starts with `codex_`, is Codex.
4. `gen_ai.agent.name` equal to `gemini-cli`, or a `service.name` of `gemini-cli`, is Gemini CLI.
5. A scope name that starts with `github.copilot` or `copilot`, a `service.name` of `github-copilot` or `copilot-chat`, or any attribute key that starts with `github.copilot.`, is Copilot.
6. A scope name of `cetra-pi` is Pi. That is the scope of cetra's own pi extension (D-IN-27 item 2).
7. A scope name of `openclaw` is OpenClaw. OpenClaw's service name is configurable, so the scope is the key.
8. A scope name of `cetra-opencode` is OpenCode. That is the scope of cetra's own OpenCode plugin, which `cetra agents setup opencode` installs; OpenCode's spans come from that plugin, not from either build's own exporter (D-IN-29 item 1).
9. A scope name of `goose` is Goose.
10. A scope name of `@oh-my-pi/pi-agent-core` is Oh My Pi.
11. A scope name of `hermes-otel-plugin` is Hermes Agent. Its telemetry is the community plugin `hermes-otel`.
12. Otherwise the span is not a coding-agent span, and no rule below applies.

**Codex discard.** Codex exports every internal `tracing` span of the process, about 700 for a one-tool prompt. A Codex span is kept only when it is `session_task.turn`, or when `codex.tool.phase` is `dispatch` and `tool_name` is a non-empty string. Every other Codex span is discarded before the id and time checks, so it is never counted as rejected. `normalize` counts it in `Normalized.discarded`. It is neither stored nor rejected, it does not appear in `partial_success`, and it is not a unit.

**Other discards.** The same rules apply, with the same counting, to these spans:
- Qwen Code: `qwen-code.hook`, and any span whose scope name starts with `@opentelemetry/instrumentation-`.
- OpenClaw: `openclaw.model.usage` (a per-turn total of its `openclaw.model.call` spans, which it would double count), `openclaw.diagnostic.phase`, `openclaw.context.assembled`, and any name that starts with `openclaw.gateway.rpc.`.

A span with one of these names under another service or scope is kept. Pi, OpenCode, Oh My Pi, Goose and Hermes discard nothing. Vercel's Workflow SDK, which eve runs on, is not a coding agent but uses the same mechanism (D-IN-31 item 5): a span whose scope name is exactly `workflow` and whose name starts with `workflow.`, `step.` or `queue.` is discarded and counted in `discarded` the same way — unless the span carries model or convention attributes (any `gen_ai.*` or `llm.*` key, or `openinference.span.kind`), because a tracer named `workflow` in a user's own app may write model spans named `step.*`, and those must never be dropped.

**Re-link.** Codex's kept spans lose their real parents, so they are re-linked by rule (D-CA-6). `relink(turn id)` is the first 8 bytes of SHA-256(`cetra.codex.turn` ‖ turn id), and when that is all zeros, its last byte is set to 1. The turn id is `turn.id`, else `turn_id`. With a turn id, the turn span takes `relink(turn id)` as its `span_id` and has no parent, and a kept dispatch takes `relink(turn id)` as its parent. Without a turn id, nothing is re-linked: the ids and parents are kept. A kept dispatch takes its tool name in every case, with or without a turn id (§ Names).

**Span kinds.** When an agent decides the kind, the generic `cetra.span.kind` is not read on that span. A span name the agent does not list uses the generic mapping.

| Agent | Span | Kind |
|---|---|---|
| Claude Code | `claude_code.interaction` | `agent` |
| Claude Code | `claude_code.llm_request` | `llm` |
| Claude Code | `claude_code.tool` | `tool` |
| Claude Code | any other `claude_code.*` | `span` |
| Codex | `session_task.turn` | `llm` |
| Codex | a kept dispatch | `tool` |
| Gemini CLI | `llm_call` | `llm` |
| Gemini CLI | `tool_call` | `tool` |
| Gemini CLI | `schedule_tool_calls` | `chain` |
| Gemini CLI | `user_prompt`, `agent_call` | `agent` |
| Copilot | none | generic |
| Qwen Code | `qwen-code.interaction` | `agent` |
| Qwen Code | any other span | generic |
| Pi | none | generic |
| OpenClaw | `openclaw.run` | `agent` |
| OpenClaw | `openclaw.harness.run` | `chain` |
| OpenClaw | any other span | generic |
| OpenCode | none | generic |
| Goose | `reply` | `agent` |
| Goose | `chat` | `chain` |
| Goose | `stream_response_from_provider` | `llm` |
| Goose | any other span | generic |
| Oh My Pi | none | generic |
| Hermes Agent | `agent` | `agent` |
| Hermes Agent | a name starting `llm.` | `chain` |
| Hermes Agent | a name starting `api.` | `llm` |
| Hermes Agent | a name starting `tool.` | `tool` |
| Hermes Agent | any other name | generic |

A wrapper span is `chain`, not dropped, so its children keep their parent: Goose's `chat` repeats its child `stream_response_from_provider`'s tokens, and Hermes Agent's `llm.*` wrapper carries no tokens and parents the `api.*` calls and the tool.

**Tokens.** The usage columns are read from the agent's own names, on `llm` spans only (rule 3). A count that is negative or not numeric is an invalid number (rule 20): it stays in `attributes` and `invalid_number` is recorded. When an agent gives no count on the span, the generic rules apply.

| Agent | Source | Rule |
|---|---|---|
| Claude Code | `claude_code.llm_request`: `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_creation_tokens` | `input_tokens` excludes the cache, so the input is `input_tokens + cache_read_tokens + cache_creation_tokens` (D110). Total is input plus output. The usage is `None` when neither `input_tokens` nor `output_tokens` is present. |
| Codex | `session_task.turn`: `codex.turn.token_usage.input_tokens`, `cached_input_tokens`, `cache_write_input_tokens`, `output_tokens`, `reasoning_output_tokens`, `total_tokens` | `input_tokens` and `output_tokens` already include the cache and the reasoning, so nothing is added back. The total is `total_tokens`, else input plus output. The usage is `None` when neither input nor output is present. |
| Gemini CLI, Copilot, Qwen Code, Pi, OpenClaw, OpenCode, Goose, Oh My Pi, Hermes Agent | none | generic |

**Time to first token.** On Claude Code spans, `ttft_ms` in milliseconds gives `ttft_ns`, when the generic rule gives none. On OpenClaw spans, `openclaw.model_call.time_to_first_byte_ms` in milliseconds gives `ttft_ns` by the same rule, on any OpenClaw span. The value is multiplied by 1 000 000; a value that overflows gives no `ttft_ns` and records `invalid_number`. A value that is not an integer is ignored and records `invalid_number`.

**Payloads.**

| Agent | Span | Input | Output |
|---|---|---|---|
| Claude Code | `claude_code.interaction` | `user_prompt` as text, unless it is empty or redacted. The attribute is removed in every case. | none |
| Claude Code | `claude_code.tool` | A JSON object of the detail attributes `full_command`, `file_path`, `skill_name` and `subagent_type` that are present, when at least one is a non-empty string. | The `output` of the first `tool.output` event, else its `diff`, else its `content`, as text, unless it is empty or redacted. The event is removed from `events` in every case. |
| Gemini CLI | `llm_call` | `gen_ai.input.messages` (an array) converted to canonical messages, when at least one message results. | `gen_ai.output.messages`, an object wrapped in an array first, converted the same way. |
| Gemini CLI | `llm_call` | `gen_ai.tool.definitions`: the `functionDeclarations` of each element, flattened, become `tool_definitions`. `gen_ai.system_instructions` becomes `system_instructions`. | |
| Gemini CLI | `tool_call`, `schedule_tool_calls` | `gen_ai.input.messages` as JSON, or as text when it is not JSON (rule 10). | `gen_ai.output.messages`, the same way. |

On a Claude Code tool span, the agent's input and output replace the generic ones only when they are set, and the input and output errors of the convention that read them are removed. A Gemini conversion that fails leaves the generic result. Codex and Copilot spans have no payload rule. Codex spans carry no content, and Copilot's spans take the generic payload rules. Qwen Code, Pi, OpenClaw, OpenCode, Goose, Oh My Pi and Hermes Agent spans have no payload rule of their own either: the generic payload rules apply to them.

Redacted content is no content. The placeholders `<REDACTED>` and `[REDACTED]` in Claude Code's `user_prompt` and tool output text mean that the agent did not capture the text, so no input or output is set from them.

**Names.** A tool span takes the tool's name: Claude Code `gen_ai.tool.name`, else `tool_name`; Gemini CLI `tool_call`, Copilot tool spans, Qwen Code `qwen-code.tool`, Pi, OpenCode and Oh My Pi `execute_tool *`, Goose `execute_tool`, OpenClaw `openclaw.tool.execution` and Hermes Agent `tool.*` take `gen_ai.tool.name`; Codex a kept dispatch `tool_name`. The name is then `tool_name`, and the original name moves to `attributes['cetra.span_name']`. `cetra.span_name` is written only when a rename changes the name. A Claude Code span whose name is not `claude_code.tool` keeps its name. The call id of Gemini (`gen_ai.tool.call_id`) and Codex (`call_id`) is not read: it stays in `attributes`.

**Person (D-CA-5).** `user_id` takes the first of these that has a value:

1. Claude Code: `user.email`, lowercased, then the session context's user, then `user.account_uuid`, then `user.account_id`.
2. Codex, Gemini CLI and Qwen Code: the session context's user.
3. Every agent: the generic `user_id` sources (the `enduser.pseudo.id` source below counts last).

Copilot has no session context. Its `enduser.pseudo.id` is the last source in the generic `user_id` list (§ Context fields), so it fills `user_id` when no other source does.

**Session ids.** A Codex span, the turn or any other kept span, takes `conversation.id`, else its first non-empty string `thread.id`. An integer `thread.id` is the OS thread and is ignored. Gemini CLI, Qwen Code and Claude Code use the generic `session_id` sources. The Codex request model is `model`, when no other source gives one.

**Metadata (D-CA-4).** Each coding-agent span gets `coding_agent`, one of `claude-code`, `codex`, `gemini-cli`, `copilot`, `qwen-code`, `pi`, `openclaw`, `opencode`, `goose`, `oh-my-pi` or `hermes-agent`. It also gets, when there is a value:

- `repository`, in canonical form. The canonical form is `canonical_repository` of the URL: trimmed, lowercased, with the scheme, user-info and any port removed, `.git` and trailing slashes removed, and `host/seg1/…/segN`. It is `None` when the host is empty or there are fewer than two path segments. The source is the session context's repository, else Claude Code's `vcs.repository.url.full`, else Copilot's `github.copilot.git.repository`, else its `copilot_chat.repo.remote_url`.
- `branch`: the session context's branch, else Copilot's `github.copilot.git.branch`, else its `copilot_chat.repo.head_branch_name`.

The agent's own value replaces a client value (`cetra.metadata.*`) only when the agent has one. A client value stays when the agent has none.

**Session context (D-CA-9).** `normalize` takes an `AgentContexts` lookup, keyed by agent name and session id, which the server fills. The lookup is read-only. When the span's session id has a stored context of the same agent, that context's repository and branch replace the span's own values, and its user takes the person's rank in the list above. Nothing is removed when the context has no value. The server passes an empty lookup until the coding-agent store is in place (track CA M3).

**Settled rules.** These also hold:

- Discards are counted, so that `spans + rejections + discarded` equals the input span count. The server ignores `discarded`.
- Codex's kept spans are re-linked, so the fixtures for group `codex` do not require their expected ids to appear in `input.json`.

## Media extraction

Applied to `input`, `output`, `system_instructions` after message conversion and to raw `json` payloads.

1. Find candidates:
   - canonical `blob` parts;
   - data URIs `data:<mime>;base64,<…>` anywhere in string values;
   - provider shapes that survived as raw JSON: OpenAI `image_url.url` data URI, `input_audio.data`, Anthropic `source: {type: base64, media_type, data}`, Gemini `inline_data` / `inlineData {mime_type, data}`;
   - OpenAI chat output `message.audio` with a string `data`, which the OpenAI converter turns into an audio `blob` part carrying its `transcript` (the format is not in the response, so the type is sniffed);
   - Vercel `image` and `file` parts (raw base64 in `image` or `data`). The Vercel converter turns them into `blob` parts.
2. Skip if decoded size < `media.min_bytes` (default 4 KiB) — tiny blobs stay inline.
3. Decode base64 and compute SHA-256. The MIME type is resolved in this order:
   - a declared type that is valid is used: `type/subtype`, where each part is one or more ASCII letters, digits, `+`, `-`, `.` or `_`, and the whole value is at most 255 bytes (storage keeps 1 to 255 bytes);
   - otherwise the blob is sniffed with a fixed magic-byte table: PNG, JPEG, GIF, WebP, PDF, WAV, MP3, OGG, FLAC, MP4/M4A, WebM;
   - otherwise the type is `application/octet-stream`.

   A declared type that is invalid is ignored and never fails the request, and a valid declared type is not sniffed.
4. The server stores the blob through `cetra-storage` (03 §9): it writes `media/<project_id>/<sha256>` durably if absent and records the `media` row in its catalog (normalization returns the blob; D103).
5. Replace with `{"type":"uri","modality":…,"mime_type":…,"uri":"media://<sha256>"}` (or for raw JSON shapes, replace the base64 string by `media://<sha256>`).
6. Append the hash to `media_refs`.

Max per blob: `media.max_bytes` (default 32 MiB); larger blobs are dropped and replaced by `{"type":"uri","uri":"cetra:dropped","reason":"too_large","size":…}`.

## Truncation

After media extraction, these strings are checked against `ingest.max_attribute_bytes` (8 MiB): `input`, `output`, `system_instructions`, `tool_definitions`, every value in `attributes`, `resource_attributes` and `metadata`, each element of `tags`, `name`, `status_message`, each event's `name` and `attributes` JSON, each link's `attributes` JSON, and the promoted string columns `service_name`, `session_id`, `user_id`, `environment`, `release`, `provider`, `request_model`, `response_model`, `operation`, `request_params`, `scope_name` and `scope_version`. Map keys are not cut. `input_preview` and `output_preview` are derived from the cut payloads, so they need no check of their own. `media_refs` (hashes) and `conventions` (enums) are not strings to cut.

- **Messages.** The candidate list is measured by its serialized length.
  1. Keep every system message, the first user message, and the longest suffix that still fits. Where a contiguous run of messages was removed, insert one placeholder `{"role":"system","parts":[{"type":"text","content":"[cetra: K messages truncated]"}]}`. `K` is the number removed in that run.
  2. If the kept list still exceeds the limit, cut the longest string leaf with the string rule: text or reasoning `content`, a media part's `transcript`, or tool `arguments` / `response` when that value is a JSON string. Cut it to the length that makes the list fit, or to 1 KiB when a shorter cut would be required. Repeat, longest first, until the list fits or no leaf is longer than 1 KiB.
  3. If it still does not fit, store the serialized messages cut with the string rule and set the format to `text`. `attributes` gains `cetra.normalize_error` code `truncate:<field>`, where `<field>` is `input` or `output`.
- **JSON payloads.** `input` or `output` whose format is `json` is cut as one string. The format becomes `text`, because the cut text is no longer valid JSON.
- **Other strings.** Cut at the largest UTF-8 character boundary ≤ the limit, then append `…[cetra: truncated, original N bytes]`. The stored value is slightly longer than the limit. A value whose length equals the limit is kept.

`truncated` lists the column name (`input`, `output`, `system_instructions`, `tool_definitions`, `name`, `status_message`, `service_name`, `session_id`, and the other promoted columns above), the attribute key, `metadata.<key>` for a metadata value, `tags` for a tag, `events[<i>].name`, `events[<i>].attributes`, or `links[<i>].attributes`. The list is sorted and has no duplicates. Spans are never rejected for size alone (only the request).

## Cost computation

Price table (04 § Pricing) rows: `match_pattern` (regex, anchored, case-insensitive; the pattern must be a complete regex on its own, validated before it is anchored), optional `provider`, `valid_from`, unit prices in USD per 1M tokens: `input`, `output`, `cache_read`, `cache_write`, `reasoning` (null ⇒ use `output`), plus optional tiers `[{min_input_tokens, prices…}]` for long-context pricing.

Project P's table is the built-in snapshot, the custom rows of P's org (`org` scope) and P's own rows (`project` scope); another org's or project's rows never apply. The server compiles the built-in rows once and layers each org's and project's rows on top (`PriceTable::layered`, D-T-3, D-T-9).

Resolution for span with `model` m, `provider` p, at `start_time` t, in project P:
1. Reported cost (D109), on `llm` and `embedding` spans only. Any of these keys sets `cost_source = reported`, and the price table is not used. `cetra.cost.total`, `llm.cost.total`, `gen_ai.usage.cost`, `gen_ai.usage.total_cost` and `gen_ai.cost.total_cost` fill `cost_total` (first numeric value). `llm.cost.prompt`, `gen_ai.usage.input_cost`, `gen_ai.cost.input_cost` and `bifrost.cost.input` fill `cost_input`; the same for output: `llm.cost.completion`, `gen_ai.usage.output_cost`, `gen_ai.cost.output_cost` and `bifrost.cost.output` fill `cost_output`. LiteLLM's `input_cost` and `output_cost` are the raw token costs, before its discount and margin, so the parts need not add up to the total; the total is the reported total (D-IN-16). When none of those keys is present, `langfuse.observation.cost_details` (a JSON object with `input`, `output`, and `total`) fills the same columns. A non-numeric value does not fill its column and stays in `attributes` (rule 20); the key still counts. A `cost_details` value that is not a JSON object fills nothing and stays in `attributes`. A JSON object is consumed. Reported parts fill their columns and missing parts stay null. `cost_total` is the reported total, else the sum when both parts are present, else null. A reported cost of exactly 0 is no report when the span counts tokens: on a span whose `input_tokens` or `output_tokens` is above 0, a `cost_total` of 0 — the reported total, or the sum of zero input and output parts — counts as no report for every source, the keys are consumed as today and their values ignored, and step 2 prices the span (D-IN-26 item 14; OpenLIT writes `gen_ai.usage.cost = 0` when its price table has no row, so a free-looking call hides the computed price). Without tokens, a zero cost stays `reported`. On any other span kind, rule 3 leaves the cost columns null and these keys stay in `attributes`.
2. Otherwise, on an `llm` or `embedding` span with a model (`coalesce(response_model, request_model)`), candidates are the rows whose pattern matches, whose `valid_from` is at or before `start_time`, and whose provider matches. A row with a provider matches when the span's provider equals it, or when the span has no provider and the row's model name has no `/`. A span whose provider is `gcp.gen_ai` (any Google GenAI endpoint, Gemini API or Vertex AI) also matches rows with provider `gcp.gemini` or `gcp.vertex_ai`. There is no other fallback: a row never prices a span of another provider, so a self-hosted or proxied model is priced only by a custom row, or not at all. A row with a provider and a `/` in its model name (a reseller's or gateway's `vendor/model` row) prices only spans of that provider (D-IN-14). Gateways are the exception (D-IN-13). When no row matches a span whose provider is `cloudflare_ai_gateway`, `helicone`, `openrouter`, `portkey` or `vercel_ai_gateway`, and its model is `vendor/name` with `vendor` in this table (`anthropic` → `anthropic`, `cohere` → `cohere`, `deepseek` → `deepseek`, `google` → `gcp.gemini`, `mistralai` → `mistral_ai`, `openai` → `openai`, `x-ai` → `x_ai`), the lookup is repeated for that publisher's provider with `name` cut at its first `:`, then with `.` replaced by `-`. A model ending in `:free` is not priced this way. A gateway model without a `vendor/` prefix (OpenLLMetry strips it for OpenRouter) is looked up, by name, among the rows of each publisher of the table in the table's order (`anthropic`, `cohere`, `deepseek`, `google`, `mistralai`, `openai`, `x-ai`); the first publisher with a row wins. The span keeps its gateway provider. A row with no provider matches any span. Pick by scope priority project > org > built-in, then the latest `valid_from`, then the longest `match_pattern`, then the lowest row index. When the span has no provider and the chosen row has one, `provider` becomes that row's provider, including when the computed cost is null. A span with no model is a miss. On any other kind the cost columns stay null (rule 3). When that model finds no row and the response model equals the request model with its `vendor/` prefix removed, the lookup is repeated with the request model (D-IN-20): OpenLLMetry strips the prefix from the response model but not from the request model. Any other response model, or none, is not retried. When no row matches a model `prefix/name`, after the gateway fallback, the prefix is mapped through rule 12 and the lookup is repeated for `name` with that provider, when the span has no provider or the same one (`gcp.gen_ai` is the same as `gcp.gemini` and `gcp.vertex_ai`): LiteLLM-style and OpenRouter-style clients send `openai/gpt-4o-mini`. A span of another provider is never priced this way, so a reseller's or gateway's own `vendor/model` rows are never bypassed, and an unknown prefix (`meta-llama/`) finds no row. The model is cut at its first `/` (D-IN-33).
3. The tier with the greatest `min_input_tokens` that is still ≤ `input_tokens` (the input column, cache included) supplies the unit prices. A null price on that tier uses the row's base price. When no tier qualifies, the base prices are used.
4. `uncached_input = input_tokens − cache_read − cache_write`, `non_reasoning_output = output_tokens − reasoning` (floored at 0).
5. `cost_input = uncached_input·input + cache_read·cache_read_price + cache_write·cache_write_price`; `cost_output = non_reasoning_output·output + reasoning·reasoning_price`; all /1e6. A term whose token count is 0 or absent contributes 0, even if its unit price is null. A term whose token count is greater than 0 and whose unit price is null (after `reasoning` → `output`) makes its part null; nothing else falls back. `cost_total = cost_input + cost_output`, null if either is null. `cost_source` stays `computed` (D82).
6. No match ⇒ costs null, `cost_source = none` (UI shows "—", never $0). A match on a span whose `input_tokens` and `output_tokens` are both null is unknown usage: costs stay null and `cost_source = none`, while step 2 still sets the provider (D-B1-7).

Built-in prices: a snapshot of LiteLLM's `model_prices_and_context_window.json`, converted to our format and committed as `crates/otel/prices/builtin.json`. The snapshot has one row per (model, provider) pair. The provider is the semconv name of the LiteLLM `litellm_provider` (`openai`, `anthropic`, `gcp.gemini`, `gcp.vertex_ai`, `aws.bedrock`, `azure.ai.openai`, `azure.ai.inference`, `mistral_ai`, `x_ai`, `cohere`, …). A LiteLLM provider with no mapping keeps its own name, and a missing one is null. The model name is the LiteLLM key without its `<litellm_provider>/` prefix; a name that still contains `/` keeps it (`openai/gpt-oss-120b` on Groq, the id the client sends), except on a cloud platform, where the prefix is a region or a deployment and the nested key is skipped (D-IN-14). `clf_ai_gateway` becomes `cloudflare_ai_gateway`, and every snapshot provider is a fixed point of rule 12. Rows are grouped by model name compared case-insensitively, the same way the lookup matches names, so case variants of one model are adjacent. Within a group the rows are sorted publisher first (`openai`, `anthropic`, `gcp.gemini`, `x_ai`, `mistral_ai`, `deepseek`, `cohere`), then cloud platforms, then other providers, then null, so a span with no provider takes the publisher's row. The snapshot is converted by `just prices-update` and is never fetched at build time or at runtime (D104). It is refreshed by hand each release, and the diff is reviewed. The snapshot's source commit is recorded in the commit message of each refresh. Costs are computed once at ingest and **not** recomputed when prices change (documented; a recompute job is post-MVP). A custom price applies to spans accepted after it is written, and only to spans that started at or after its `valid_from` (D-T-5). The MVP's "LiteLLM import" is this snapshot; there is no upload of a LiteLLM file (D-T-10).

Embedding spans use the `input` price only: `cost_output` is null and `cost_total = cost_input` (D82).

## Live bus

After `append_spans` returns (the batch is in the WAL and the memtable), `commit` publishes it on an in-process `tokio::sync::broadcast` channel as events with a monotonic id, the project id and the spans' light columns (at most 500 per event; nothing is built when no stream is open, D-G-32), whatever the source (OTLP/HTTP, gRPC, judge traces). SSE handlers subscribe and filter by project / trace. Nothing is replayed: a subscriber that lags, or a client that reconnects with `Last-Event-ID`, is sent a `resync` event and refetches (D-G-12).

## Online-eval triggers

After each append, `commit` records the trace in the online-rule trigger's in-memory map when its project has an enabled, unpaused rule: first and last ingest time, earliest span start, and whether a root span was seen (D-I-8). Evaluation and experiment spans are never recorded (D-I-17). Nothing on the ingest path touches `meta.db`: a flusher writes the changed entries every 5 s. Rules are matched later, when the trace completes (06 § Online rules › Triggering, D-I-7).

## Testing

The fixture format is defined in `fixtures/otlp/README.md` (D66). Each case is a directory `fixtures/otlp/<group>/<case>/` with `case.json` (metadata, settings), `input.json` (OTLP/JSON `ExportTraceServiceRequest`) and `expected.json` (normalized spans in `cetra_core::Span` JSON, extracted media, rejected count). Fixtures use the fixed test price table `fixtures/otlp/prices.json`, not the embedded LiteLLM snapshot (D67).

- Hand-written cases pin this spec's rules (Phase 0 step 3).
- Captured cases are recorded by `tools/capture` against a local mock of the provider HTTP APIs (D114, D115). A turn may name a real host, such as `openrouter.ai`; the harness routes the request to the mock under that host, and the client keeps its real base URL (D-IN-3). The mock matches routes by path suffix (D-IN-4). The `cetra` group is not captured: the SDK conformance cases `cetra/sdk-*` are the SDKs' expected output (spec 10 § Testing, D-F-9).

| Convention or library | OpenAI | Anthropic | Gemini | Frameworks and own spans |
|---|---|---|---|---|
| Official OTel GenAI | v2 client | — | `google-genai` client | — |
| OpenInference | client | client | client | LangChain, LangGraph, OpenAI Agents SDK, Google ADK |
| OpenLLMetry | client | client | client, where a current instrumentation exists | LangChain, LangGraph, OpenAI Agents SDK, where an instrumentation exists; Traceloop SDK |
| Vercel AI SDK v5, v6 and v7 | client | client | — | the SDK's own spans (TypeScript) |
| Langfuse SDK (Python, 5.x) | drop-in client | — | — | the SDK's own observations |
| Laminar (Python) | client | — | — | the SDK's own spans |
| Google ADK | — | — | native model calls | native agent spans |
| Coding agents (§ Coding agents) | Codex CLI (captured), Qwen Code (captured), Pi (captured), OpenClaw (captured), OpenCode (captured), Goose (captured), Oh My Pi (captured), Hermes Agent (captured) | Claude Code (captured) | Gemini CLI (captured) | Copilot (hand-written) |

OpenAI client to OpenRouter and Novita: OpenInference through cetra's SDK, and OpenLLMetry (D-IN-19).

A captured case may be committed before its `expected.json`. The golden test skips it until bless mode writes that file, which is then reviewed ([`fixtures/otlp/README.md` § Workflows](../../fixtures/otlp/README.md#workflows), D118).

- Golden test (`cetra-otel`): normalize every `input.json` that has an `expected.json` and compare them. Costs are compared with a `1e-12` tolerance; everything else exactly. A case without `expected.json` is listed as awaiting bless.
- Property tests: normalization never panics on arbitrary attribute maps (proptest, in `just test`). There is no cargo-fuzz (D112).
