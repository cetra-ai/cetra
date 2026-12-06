<!-- Generated from website/src/content/docs/docs/reference/attributes.md by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Span attributes

Every cetra attribute and semantic convention attribute cetra reads from OpenTelemetry spans, with types and mapped fields.

Look up which span attribute populates each normalized field in cetra. For precedence rules across conventions, see [OpenTelemetry & semantic conventions](https://cetra.sh/docs/concepts/conventions/).

## cetra attributes

Set by the cetra SDKs, or manually on any OpenTelemetry span. cetra reads these ahead of every other convention.

| Attribute | Type | Set by | Meaning |
|---|---|---|---|
| `cetra.span.kind` | string | `observe`, `span`, `llm_span` | Span kind: `llm`, `embedding`, `tool`, `agent`, `chain`, `retriever`, `reranker`, `guardrail`, `evaluator`, or `span`. |
| `cetra.input` | string | `observe`, `span` | Span input: plain text, JSON, or a list of chat messages. |
| `cetra.input.format` | string | `observe`, `span` | Input format hint: `messages`, `json`, or `text`. |
| `cetra.output` | string | `observe`, `span` | Span output, in the same formats as input. |
| `cetra.output.format` | string | `observe`, `span` | Output format hint: `messages`, `json`, or `text`. |
| `cetra.session.id` | string | `context` / `withContext` | Session ID for the span's trace. |
| `cetra.user.id` | string | `context` / `withContext` | End-user ID for the span's trace. |
| `cetra.tags` | string list | `context` / `withContext` | Trace tags (string array or JSON-encoded array of strings). |
| `cetra.metadata.<key>` | string | `context` / `withContext`, `set_metadata` | Metadata entry. Keys use letters, digits, `_`, `.`, and `-`. |
| `cetra.environment` | string | `init` | Deployment environment (for example `production`). |
| `cetra.release` | string | `init` | Release version or Git SHA. |
| `cetra.ttft_ns` | integer | `record_first_token` | Time to first token, in nanoseconds. |
| `cetra.cost.total` | float | `set_cost` | Caller-reported total cost in USD (skips automatic pricing). |
| `cetra.experiment.id` | string | `evaluate` | Experiment ID for experiment runs. |
| `cetra.dataset_item.id` | string | `evaluate` | Dataset item ID for experiment runs. |
| `cetra.prompt.name` | string | `context` / `compile` | Registry prompt name used by the span. |
| `cetra.prompt.version` | integer | `context` / `compile` | Registry prompt version (≥ 1). |

## Server-managed attributes

Written by cetra during ingestion or on server-generated traces (evaluators, playground, assistant). Values sent by clients under these names are overwritten.

| Attribute | Type | Meaning |
|---|---|---|
| `cetra.experiment_id` | string | Experiment ID copied into trace metadata from `cetra.experiment.id`. |
| `cetra.dataset_item_id` | string | Dataset item ID copied into trace metadata from `cetra.dataset_item.id`. |
| `cetra.eval.target_trace_id` | string | Evaluator trace: target trace ID being scored. |
| `cetra.eval.target_span_id` | string | Evaluator trace: target span ID (when scoring a span). |
| `cetra.eval.rule_id` | string | Evaluator trace: online evaluation rule ID. |
| `cetra.eval.experiment_id` | string | Evaluator trace: experiment ID being scored. |
| `cetra.eval.evaluator_id` | string | Evaluator trace: evaluator ID. |
| `cetra.assistant.user` | string | Assistant trace: user who initiated the turn. |
| `cetra.assistant.conversation_id` | string | Assistant trace: conversation ID. |
| `cetra.assistant.prompt_version` | string | Assistant trace: built-in system prompt version. |
| `cetra.playground.run_by` | string | Playground trace: user who triggered the run. |
| `cetra.playground.source` | string | Playground trace: source prompt (`prompt:<name>@<version>`) or span (`span:<trace>:<span>`). |
| `cetra.normalize_warning` | string list | Recoverable normalization warning codes (such as `end_before_start`). |
| `cetra.normalize_error` | string | Normalization error codes when a recognized payload could not be converted (raw value is kept). |

## Conventions cetra reads

When no explicit cetra attribute sets a field, cetra reads the first matching convention in priority order (see [OpenTelemetry & semantic conventions](https://cetra.sh/docs/concepts/conventions/)).

### OpenTelemetry GenAI

| Attribute | Feeds |
|---|---|
| `gen_ai.operation.name` | Span kind and operation (`embeddings`, `embedding`, `aembedding` → `embedding`; `tts`, `stt` → `span`) |
| `gen_ai.provider.name`, `gen_ai.system` | Provider |
| `gen_ai.request.model`, `gen_ai.response.model` | Request and response model |
| `gen_ai.request.*` | Request parameters |
| `gen_ai.input.messages`, `gen_ai.output.messages` | Input and output messages |
| `gen_ai.system_instructions` | System instructions |
| `gen_ai.tool.definitions` | Tool definitions |
| `gen_ai.tool.call.arguments`, `gen_ai.tool.call.result` | Tool span input and output |
| `gen_ai.response.finish_reasons` | Output message finish reason |
| `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`, `gen_ai.usage.total_tokens` | Token counts |
| `gen_ai.usage.cache_read.input_tokens`, `gen_ai.usage.cache_creation.input_tokens` | Cache token counts |
| `gen_ai.usage.reasoning.output_tokens` | Reasoning token count |
| `gen_ai.usage.cost`, `gen_ai.usage.total_cost`, `gen_ai.usage.input_cost`, `gen_ai.usage.output_cost`, `gen_ai.cost.total_cost`, `gen_ai.cost.input_cost`, `gen_ai.cost.output_cost`, `bifrost.cost.input`, `bifrost.cost.output` | Reported cost |
| `gen_ai.response.time_to_first_chunk` | Time to first token |
| `gen_ai.conversation.id` | Session |

### OpenInference

| Attribute | Feeds |
|---|---|
| `openinference.span.kind` | Span kind |
| `llm.model_name`, `embedding.model_name`, `llm.response.model_name` | Request and response model |
| `llm.provider`, `llm.system` | Provider |
| `llm.input_messages.N.message.*`, `input.value` | Input |
| `llm.output_messages.N.message.*`, `output.value` | Output |
| `input.mime_type`, `output.mime_type` | Format of `input.value` and `output.value` |
| `llm.tools.N.tool.json_schema` | Tool definitions |
| `llm.invocation_parameters` | Request parameters |
| `llm.token_count.prompt`, `llm.token_count.completion`, `llm.token_count.total` | Token counts |
| `llm.token_count.prompt_details.cache_read`, `llm.token_count.prompt_details.cache_write` | Cache token counts |
| `llm.token_count.completion_details.reasoning` | Reasoning token count |
| `llm.cost.total`, `llm.cost.prompt`, `llm.cost.completion` | Reported cost |
| `session.id`, `user.id` | Session and user |
| `metadata`, `tag.tags` | Metadata and tags |

### OpenLLMetry

| Attribute | Feeds |
|---|---|
| `traceloop.span.kind`, `llm.request.type` | Span kind |
| Vector DB span names (scopes `opentelemetry.instrumentation.{chromadb,qdrant,milvus,pinecone,weaviate}`) | `retriever` for read operations (`query`, `search`, `get`, `fetch`, `scroll`, `query_points`); `span` otherwise |
| `gen_ai.prompt.N.*`, `gen_ai.completion.N.*` | Input and output messages |
| `traceloop.entity.input`, `traceloop.entity.output` | Input and output when no messages are present |
| `llm.request.functions.N.*` | Tool definitions |
| `traceloop.association.properties.session_id`, `traceloop.association.properties.user_id` | Session and user |
| `traceloop.association.properties.*` | Metadata |
| `traceloop.workflow.name` | Metadata key `workflow` |

### Vercel AI SDK

| Attribute | Feeds |
|---|---|
| `ai.operationId` | Span kind |
| `ai.model.id`, `ai.response.model`, `ai.model.provider` | Models and provider |
| `ai.prompt.messages`, `ai.prompt` | Input |
| `ai.response.text`, `ai.response.toolCalls`, `ai.response.object` | Output |
| `ai.toolCall.args`, `ai.toolCall.result` | Tool span input and output |
| `ai.prompt.tools` | Tool definitions |
| `ai.usage.inputTokens`, `ai.usage.outputTokens`, `ai.usage.totalTokens` | Token counts |
| `ai.usage.inputTokenDetails.cacheReadTokens`, `ai.usage.inputTokenDetails.cacheWriteTokens` | Cache token counts |
| `ai.usage.outputTokenDetails.reasoningTokens` | Reasoning token count |
| `ai.response.msToFirstChunk` | Time to first token |
| `ai.settings.*` | Request parameters |
| `ai.telemetry.metadata.sessionId`, `ai.telemetry.metadata.userId`, `ai.telemetry.metadata.tags` | Session, user, and tags |
| `ai.telemetry.metadata.*`, `ai.telemetry.functionId` | Metadata |

### Langfuse

| Attribute | Feeds |
|---|---|
| `langfuse.observation.type` | Span kind |
| `langfuse.observation.input`, `langfuse.trace.input` | Input |
| `langfuse.observation.output`, `langfuse.trace.output` | Output |
| `langfuse.observation.model.name`, `langfuse.observation.model.parameters` | Request model and parameters |
| `langfuse.observation.usage_details`, `langfuse.observation.cost_details` | Token counts and reported cost |
| `langfuse.observation.completion_start_time` | Time to first token |
| `langfuse.observation.level`, `langfuse.observation.status_message` | Status and status message |
| `langfuse.session.id`, `langfuse.user.id`, `langfuse.trace.tags`, `langfuse.trace.metadata.*` | Session, user, tags, and metadata |
| `langfuse.environment`, `langfuse.release` | Environment and release |

### Laminar

| Attribute | Feeds |
|---|---|
| `lmnr.span.type` | Span kind |
| `lmnr.span.input`, `lmnr.span.output` | Input and output |
| `lmnr.association.properties.session_id`, `lmnr.association.properties.user_id`, `lmnr.association.properties.tags`, `lmnr.association.properties.metadata.*` | Session, user, tags, and metadata |
| `lmnr.span.release` | Release |

### Google ADK

| Attribute | Feeds |
|---|---|
| `gcp.vertex.agent.llm_request` | Input messages, system instructions, and tool definitions |
| `gcp.vertex.agent.llm_response` | Output message, finish reason, and token counts |
| `gcp.vertex.agent.tool_call_args`, `gcp.vertex.agent.tool_response` | Tool span input and output |
| `gcp.vertex.agent.session_id` | Session |

### VoltAgent

Read on spans carrying `voltagent.*` attributes or an instrumentation scope starting with `@voltagent/`.

| Attribute | Feeds |
|---|---|
| `span.type`, `entity.type` | Span kind (`llm`, `tool`, or `agent`) |
| `llm.model`, `ai.model.name` | Request model (fallback after `gen_ai.request.model`) |
| `llm.usage.prompt_tokens`, `llm.usage.completion_tokens`, `llm.usage.cached_tokens`, `llm.usage.reasoning_tokens` | Token counts on `llm` spans |
| `llm.messages`, `input`, `output` | Input and output |
| `conversation.id`, `voltagent.conversation_id` | Session |

### Framework-specific conventions

| Framework / scope | Attributes | Feeds |
|---|---|---|
| **Endpoint inference** (any `llm` / `embedding` span when provider is missing or `openai`) | `server.address`, `url.full`, `gen_ai.openai.api_base` | Provider inferred from endpoint host (for example `openrouter.ai` → `openrouter`) |
| **Prompt Flow** (`promptflow`) | `span_type`, `inputs`, `output`, `llm.response.model`, `llm.usage.{prompt,completion,total}_tokens` | Span kind, input/output, model, and token counts |
| **Langflow** (`langflow`) | `trace_type`, `flow_id`, `inputs`, `outputs` | Span kind (`agent`, `tool`, `retriever`, `embedding`, else `chain`) and JSON input/output |
| **n8n** (`n8n-workflow`) | Span names `workflow.execute`, `node.execute` | Span kind (`chain` for workflow; `span` for node unless `gen_ai.operation.name` is set) |
| **LiveKit Agents** (`livekit-agents`) | `lk.pii.user_input`, `lk.pii.chat_ctx`, `lk.pii.function_tool.arguments`, `lk.pii.response.text`, `lk.pii.function_tool.output`, `gen_ai.provider.name` | Input/output fallback and provider host normalization |
| **Pipecat** (`pipecat*`) | `input`, `output`, `conversation.id` (on `pipecat.turn`) | Input (OpenAI message list or text), text output, and session |
| **OpenLIT** (`openlit.instrumentation.*`) | `gen_ai.operation.type`, `db.operation.name` | Span kind (`invoke_agent` → `agent`, `execute_task` → `chain`; vector `get`/`query`/`search` → `retriever`). Ignores `browser_use` as a provider name |
| **Promptfoo** (`promptfoo.providers`) | `gen_ai.evaluation.name` | Span kind `evaluator` on grader spans |

### Resource attributes

| Attribute | Feeds |
|---|---|
| `service.name` | Service name |
| `service.version` | Release |
| `deployment.environment.name`, `deployment.environment` | Environment |
