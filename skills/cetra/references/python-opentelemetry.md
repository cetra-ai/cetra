<!-- Generated from website/src/content/docs/docs/reference/python/opentelemetry.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# OpenTelemetry (Python)

Enable instrumentors, integrate with an existing OpenTelemetry setup, mask payloads, flush in serverless and review known limits.

Configure auto-instrumentation, integrate with existing OpenTelemetry pipelines, and redact sensitive payloads before spans leave your process.

## Instrumentation

`init(instrument=[...])` enables [OpenInference](https://github.com/Arize-ai/openinference) instrumentors from the [install table](https://cetra.sh/docs/reference/python/#install):

```python
cetra.init(api_key="sk-cetra-test", instrument=["openai", "anthropic"])
```

- Unknown names or missing extras raise `ConfigError` from `init()` before any instrumentor is enabled.
- Instrumentors bind to cetra's tracer provider so their spans nest under `@observe` and inherit `context()`. Libraries you already instrumented yourself are left untouched.
- `shutdown()` uninstruments everything the SDK enabled. The provider raises OTel's attribute limit to 10,000 so flattened message lists are not clipped.
- With `instrument=["openai"]`, cetra records the base URL's host as `server.address` on `create` calls (chat completions, responses, embeddings) so OpenAI-compatible providers like OpenRouter or Together show their real provider name.

## Existing OpenTelemetry setups

By default, `init()` creates a private `TracerProvider` and never registers it globally, leaving your existing OpenTelemetry setup untouched. OpenTelemetry *context* is always global, so spans still nest across both providers.

With `use_global_provider=True`:

- If your app already registered an OTel SDK `TracerProvider`, cetra attaches its span processor to it (keeping your app's sampler; `sample_rate < 1` logs one warning and is ignored).
- If no global provider is registered yet, cetra registers its own globally.
- If a non-SDK global provider is registered, cetra logs one warning and falls back to its private provider.

In global mode, the default export filter keeps only LLM spans (scope `cetra` or `ai` or starting with `@voltagent/`, attribute prefixes `cetra.`, `gen_ai.`, `llm.`, `openinference.`, `ai.`, `traceloop.`, `langfuse.`, `lmnr.`, `gcp.vertex.agent.`, or `input.value` / `output.value`). Pass `export_filter=fn` to replace that rule in either mode; if `fn(span)` raises, the span is exported.

For custom OTel pipelines, `cetra.span_processor()` returns the SDK's span processor and `cetra.tracer_provider()` returns the active provider (a no-op provider before `init()`, when disabled, or after `shutdown()`).

## Masking and `capture_content`

`mask` runs on every value captured by the SDK (inputs, outputs, metadata, LLM messages) before serialization, and again at export time on payload attributes of external instrumentor spans:

```python
def redact(value):
    return value.replace("sk-live-", "[REDACTED]") if isinstance(value, str) else value

cetra.init(api_key="sk-cetra-test", mask=redact)
```

At export time, JSON object/array strings under payload keys (see [Span attributes](https://cetra.sh/docs/reference/attributes/)) are decoded, passed to `mask`, and re-serialized; non-string values under payload keys are removed. Masking fails closed: if `mask` raises, the value becomes `[cetra: mask failed]`, and a batch that cannot be rewritten is dropped rather than exported unmasked.

`capture_content=False` omits all payloads on `cetra` spans, strips payload keys from instrumentor spans, and configures OpenInference instrumentors with their hide-inputs/hide-outputs options, while keeping models, parameters, token counts, and costs.

## Serverless

`atexit` hooks do not run when a serverless platform freezes or kills an invocation. Call `cetra.flush()` before returning (or `cetra.shutdown()` if the process will not be reused) so queued spans and scores are exported.

## Known limits

- **Abandoned async generators are never exported.** Python cannot close an async generator from a finalizer; call `await gen.aclose()` if you stop iterating early.
- **Pre-wrapped generator functions:** `@observe` checks `inspect.isgeneratorfunction` / `isasyncgenfunction` at decoration time. Decorating an already-wrapped generator traces it as a regular call without capturing yielded items.
- **Global provider mode stamps `cetra.*` on all spans:** When attached to your global provider, cetra's span processor adds `cetra.session.id`, `cetra.user.id`, `cetra.tags`, `cetra.metadata.*`, `cetra.environment`, and `cetra.release` to every span on that provider, which other exporters will also see.
- **`OTEL_EXPORTER_OTLP_HEADERS` applies to cetra too:** OpenTelemetry's HTTP exporter merges `OTEL_EXPORTER_OTLP_HEADERS` and `OTEL_EXPORTER_OTLP_TRACES_HEADERS` into outgoing requests. Unset them if they carry credentials for another backend.
- **`KeyboardInterrupt` and `asyncio.CancelledError` are not marked as errors:** Only `Exception` subclasses set span status to `error`. Other `BaseException`s end the span with status `unset` and re-raise unchanged.
- **Threads and serverless:** Copy context across threads with `contextvars.copy_context()` (see [Threads](https://cetra.sh/docs/reference/python/context/#threads)) and call `flush()` in serverless handlers (see [Serverless](#serverless)).
