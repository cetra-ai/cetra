<!-- Generated from website/src/content/docs/docs/reference/python/tracing.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Tracing (Python)

Trace Python functions with observe, write spans by hand with span and record LLM calls with llm_span.

Use `@cetra.observe`, `cetra.span`, and `cetra.llm_span` to trace Python code.

## Decorator rules

`@cetra.observe` traces a sync function, coroutine function, generator, or async generator as one span. Use it bare (`@cetra.observe`) or with options (`name`, `kind`, `capture_input`, `capture_output`, `reduce_output`). Functions decorated before `init()` are traced as soon as the SDK starts.

```python
import cetra

cetra.init(api_key="sk-cetra-test")

@cetra.observe(kind="tool")
def search_docs(query: str, top_k: int = 3) -> list[str]:
    return [f"passage-{i} for {query}" for i in range(top_k)]

@cetra.observe(name="answer_question", kind="agent")
def answer(question: str) -> str:
    hits = search_docs(question)
    return f"Found {len(hits)} passages."

answer("How does caching work?")
cetra.flush()
```

- **Name & kind:** `name` defaults to the function's qualified name; `kind` defaults to `"chain"` and must be one of `llm`, `embedding`, `tool`, `agent`, `chain`, `retriever`, `reranker`, `guardrail`, `evaluator`, or `span`. Invalid kinds raise `ValueError` at decoration time.
- **Input:** Bound arguments (with defaults applied) are serialized as a JSON object keyed by parameter name. A leading `self` or `cls` is dropped; `*args` becomes a list and `**kwargs` an object. Pass `capture_input=False` to omit input.
- **Output:** `str` returns are stored as text; everything else is serialized to compact JSON (supports dataclasses, Pydantic v2 models, enums, UUIDs, datetimes, `bytes` as base64 data URIs, mappings and sequences, with cycle and depth guards). Payloads over 1 MiB are truncated with `…[cetra: truncated, original N bytes]`. Pass `capture_output=False` to omit output.
- **Async:** Coroutine spans start when first awaited, not when the coroutine object is created.
- **Generators:** Detected at decoration time. The span starts on the first step and stays active only while the body runs. On exhaustion, yielded items are joined if all are `str`, stored as a JSON list otherwise, or passed to `reduce_output(items)`. Early close (`break`, `close()`, `aclose()`) ends the span with status `ok` and the items yielded so far. Always `aclose()` an async generator if you stop early (see [Known limits](https://cetra.sh/docs/reference/python/opentelemetry/#known-limits)). A plain function that *returns* a generator object is traced as a normal call and the generator is never consumed.
- **Errors:** An `Exception` records an `exception` event (`exception.type`, `exception.message`, `exception.stacktrace`), sets span status to `error` (`"<type>: <message>"`), and re-raises unchanged. `GeneratorExit` is not treated as an error.

## Manual spans and `llm_span`

`cetra.span(name, kind=..., input=..., metadata=...)` is a sync and async context manager. The block's return value is not captured automatically; use the `cetra.Span` handle setters instead.

```python
import cetra

cetra.init(api_key="sk-cetra-test")

with cetra.span("rerank", kind="reranker", input=["a", "b"]) as s:
    ranked = ["b", "a"]
    s.set_output(ranked)
    s.set_metadata(model="bge")

cetra.flush()
```

`cetra.Span` exposes `set_input(value)`, `set_output(value)`, `set_metadata(**values)`, and the read-only `trace_id` / `span_id` properties (32 and 16 lowercase hex chars). Setters are silent no-ops after the span ends.

`cetra.llm_span(name, provider=..., model=...)` records GenAI attributes for LLM providers without an instrumentor. `provider` and `model` must be non-empty strings (`ValueError` otherwise).

```python
import cetra

cetra.init(api_key="sk-cetra-test")

with cetra.llm_span(
    "chat",
    provider="acme",
    model="acme-1",
    params={"temperature": 0.2},
    input_messages=[{"role": "user", "content": "hi"}],
) as s:
    s.set_output_messages([{"role": "assistant", "content": "hello"}])
    s.set_response_model("acme-1-2026-01")
    s.set_usage(input_tokens=12, output_tokens=3)
    s.set_cost(total_usd=0.0004)
    s.record_first_token()

cetra.flush()
```

Messages accept either the canonical `{"role", "parts"}` shape or the shorthand `{"role", "content": "<text>"}`. On `cetra.LlmSpan`:

| Setter | Attribute written |
|---|---|
| `set_input_messages(messages)` | `gen_ai.input.messages` |
| `set_output_messages(messages)` | `gen_ai.output.messages` |
| `set_response_model(m)` | `gen_ai.response.model` |
| `set_usage(...)` | `gen_ai.usage.*` (`input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_write_tokens`, `reasoning_tokens`; non-negative ints, `input_tokens` includes cached tokens) |
| `set_cost(total_usd)` | `cetra.cost.total` (USD, finite, ≥ 0) |
| `record_first_token()` | `cetra.ttft_ns` (only the first call counts) |
| `set_metadata(**values)` | `cetra.metadata.<key>` |

Inherited `set_input` / `set_output` remain available for non-chat payloads. With `capture_content=False`, models, params, usage, cost, and metadata are kept while messages, system instructions, and payloads are dropped.
