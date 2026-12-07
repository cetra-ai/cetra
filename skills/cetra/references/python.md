<!-- Generated from website/src/content/docs/docs/reference/python/index.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Python SDK

Install and configure the cetra Python SDK, and navigate its tracing, context, scoring and API reference pages.

The Python SDK (`cetra-sdk`, Python 3.11+, MIT) is a thin layer over OpenTelemetry: spans export over OTLP/HTTP protobuf to `<base_url>/v1/traces`, and scores post to `<base_url>/api/v1/scores`.

- [Tracing](https://cetra.sh/docs/reference/python/tracing/): `@observe`, manual spans (`span`) and `llm_span`.
- [Context](https://cetra.sh/docs/reference/python/context/): sessions, users, tags, metadata, prompt linking, W3C baggage and threads.
- [Scores, datasets and experiments](https://cetra.sh/docs/reference/python/scores-datasets-experiments/): `score`, `Client`, `evaluate` and prompts.
- [OpenTelemetry](https://cetra.sh/docs/reference/python/opentelemetry/): instrumentors, existing OTel setups, masking, serverless and known limits.
- [API](https://cetra.sh/docs/reference/python/api/): every public function, class and error in `cetra.__all__`.

## Install

```bash
pip install cetra-sdk
```

Auto-instrumentation extras are optional, one per library (`cetra-sdk[all]` installs every extra):

| `instrument` name | Extra |
|---|---|
| `openai` | `cetra-sdk[openai]` |
| `anthropic` | `cetra-sdk[anthropic]` |
| `langchain` | `cetra-sdk[langchain]` |
| `llama-index` | `cetra-sdk[llama-index]` |
| `litellm` | `cetra-sdk[litellm]` |
| `google-genai` | `cetra-sdk[google-genai]` |
| `bedrock` | `cetra-sdk[bedrock]` |
| `openai-agents` | `cetra-sdk[openai-agents]` |
| `crewai` | `cetra-sdk[crewai]` |
| `dspy` | `cetra-sdk[dspy]` |
| `groq` | `cetra-sdk[groq]` |
| `mistralai` | `cetra-sdk[mistralai]` |
| `cohere` | `cetra-sdk[cohere]` |
| `ollama` | `cetra-sdk[ollama]` |
| `together` | `cetra-sdk[together]` |
| `instructor` | `cetra-sdk[instructor]` (Python ≤ 3.13) |
| `agno` | `cetra-sdk[agno]` |
| `smolagents` | `cetra-sdk[smolagents]` |
| `haystack` | `cetra-sdk[haystack]` |
| `beeai` | `cetra-sdk[beeai]` (Python ≤ 3.14) |
| `mcp` | `cetra-sdk[mcp]` |
| `autogen-agentchat` | `pip install openinference-instrumentation-autogen-agentchat` |

The core package depends only on `opentelemetry-api`, `opentelemetry-sdk`, `opentelemetry-exporter-otlp-proto-http` and `requests`.

## Initialize

Call `init()` once at startup. It registers an `atexit` hook that calls `shutdown()` (flush, then stop). For short-lived or serverless processes, call `flush()` explicitly (see [Serverless](https://cetra.sh/docs/reference/python/opentelemetry/#serverless)). For a walkthrough, see the [quickstart](https://cetra.sh/docs/get-started/quickstart/).

```python
import cetra

cetra.init(
    api_key="sk-cetra-test",
    base_url="http://localhost:8080",  # only needed when self-hosting; Cloud keys infer the URL
    environment="production",
)

@cetra.observe(name="hello")
def hello(name: str) -> str:
    return f"hi {name}"

hello("world")
cetra.flush()
```

Without an API key (neither argument nor `CETRA_API_KEY`), `init()` logs one warning and runs as a no-op: nothing raises and nothing is sent. Set `CETRA_ENABLED=false` to silence the warning. Any subsequent `init()` call in the same process logs one warning and is ignored.

## Configuration

Precedence is explicit argument → environment variable → default (`base_url` resolves `https://<cell>.cetra.sh` when `api_key` is a Cloud `sk-cetra-<cell>-…` key, else `http://localhost:8080`). `None` counts as omitted; env values are trimmed and empty strings count as unset.

| Option | Env | Default |
|---|---|---|
| `api_key` | `CETRA_API_KEY` | unset (logs one warning, SDK disabled) |
| `base_url` | `CETRA_BASE_URL` | `https://<cell>.cetra.sh` from Cloud `api_key`, else `http://localhost:8080` |
| `environment` | `CETRA_ENVIRONMENT` | unset |
| `release` | `CETRA_RELEASE` | unset (falls back to `GIT_COMMIT`, then `SOURCE_VERSION`) |
| `capture_content` | `CETRA_CAPTURE_CONTENT` | `true` |
| `sample_rate` | `CETRA_SAMPLE_RATE` | `1.0` |
| `instrument` | — | `[]` |
| `mask` | — | `None` |
| `export_filter` | — | `None` |
| `use_global_provider` | — | `False` |
| `enabled` | `CETRA_ENABLED` | `true` (no-op mode when false) |

Validation rules:

- `enabled` is resolved first; when false, no other option is read or validated.
- Env booleans accept `true`/`false`, `1`/`0`, `yes`/`no`, `on`/`off` (case-insensitive).
- `api_key` must start with `sk-cetra-`.
- `base_url` must be an absolute `http`/`https` URL without query or fragment (path prefixes for reverse proxies are supported; trailing slashes are stripped).
- `environment` cannot be a reserved name: `cetra-eval`, `cetra-playground`, or `cetra-assistant`.
- `sample_rate` must be finite in `[0, 1]` (applied via `ParentBased(TraceIdRatioBased)`). Env values must be plain decimals (`1`, `0.25`, `.5`).
- Invalid values raise `ConfigError` (a `ValueError` subclass) naming the option or env var, never its value.

## What is never logged

SDK logs and errors never include payload content (prompts, completions, attribute values), secrets, API keys, or email addresses. They record only IDs, sizes, counts, and exception type names. Logs go to the standard `cetra` logger (no handlers attached by default).

## User agent

Requests send `User-Agent: cetra-sdk-python/<version>` (trace exports append it to OpenTelemetry's header: `OTel-OTLP-Exporter-Python/<otel version> cetra-sdk-python/<version>`). Firewalls and proxies can allowlist this value.

:::note
cetra stores traces only. If an external OpenTelemetry GenAI instrumentation emits prompts and completions as log events (`/v1/logs`), they are dropped. Configure it to attach message content to spans instead.
:::
