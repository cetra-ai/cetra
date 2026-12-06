<!-- Generated from website/src/content/docs/docs/reference/python/context.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Context (Python)

Attach sessions, users, tags, metadata and prompts to spans, propagate them as W3C baggage and carry them across threads.

Use `cetra.context` to attach trace-level attributes to every span started inside a block.

## Context and baggage

`cetra.context(session_id=..., user_id=..., tags=[...], metadata={...}, prompt=..., propagate=...)` is a sync and async context manager. Values live in OpenTelemetry context (`contextvars`), so they propagate into async tasks automatically and apply to both `cetra` spans and auto-instrumented library spans.

```python
import cetra

cetra.init(api_key="sk-cetra-test", environment="production", release="1.4.2")

@cetra.observe(name="turn")
def turn() -> None: ...

with cetra.context(session_id="chat-42", user_id="u-17", tags=["beta"], metadata={"plan": "pro"}):
    turn()

cetra.flush()
```

- **Merging:** Nested blocks merge — inner `session_id`, `user_id`, and `prompt` win when set; `tags` are deduplicated in outer-first order; `metadata` merges by key with inner values winning.
- **Metadata keys:** Must match `[A-Za-z0-9_.-]+` (invalid keys are skipped and logged at debug level). Values are passed through `mask` when the block is entered.
- **Prompts:** Passing `prompt=` (a `Prompt` from `get_prompt`) stamps `cetra.prompt.name` and `cetra.prompt.version` on every span in the block (fallback prompts stamp only the name). See [Prompts & Playground](https://cetra.sh/docs/evaluation/prompts-and-playground/).
- **W3C baggage (`propagate=True`):** Also writes `cetra.session.id` and `cetra.user.id` to W3C baggage so downstream services running the cetra SDK pick them up automatically. Opt-in because baggage travels as HTTP headers on every outgoing request, including third-party APIs. Tags and metadata are never put in baggage.

## Threads

The SDK does not monkey-patch `threading`. Copy the current context explicitly when spawning worker threads so child spans stay attached to the active trace and context:

```python
import threading
from contextvars import copy_context

import cetra

cetra.init(api_key="sk-cetra-test")

@cetra.observe(name="lookup")
def lookup(key: str) -> str:
    return "found"

def work() -> None:
    lookup("pricing")

with cetra.span("request", input="why?"):
    ctx = copy_context()
    worker = threading.Thread(target=ctx.run, args=(work,))
    worker.start()

worker.join()
cetra.flush()
```

For thread pools (`ThreadPoolExecutor`), install [opentelemetry-instrumentation-threading](https://pypi.org/project/opentelemetry-instrumentation-threading/) to propagate context across submitted tasks automatically.
