# 10 — SDKs (Python, TypeScript)

Both SDKs are thin layers over OpenTelemetry: tracing goes out as OTLP/HTTP (protobuf) to `/v1/traces`; everything else is plain JSON over HTTP (`requests` in Python, `fetch` in TypeScript); scores and feedback use small hand-written clients (D-F-1, D-F-16, D-F-17). License: MIT (independent of the server license decision).

## Design rules

1. **Own `TracerProvider` by default.** `init()` creates a dedicated provider + `BatchSpanProcessor` + OTLP exporter and never registers it as the global provider, so we don't hijack the app's existing OTel setup. `cetra.tracer_provider()` (TS `cetra.tracerProvider()`) returns the provider in use (a no-op provider before `init()` or when disabled), for libraries that emit OTel spans themselves and accept a provider or tracer (pydantic-ai, the Vercel AI SDK, …). Spans such libraries send to the global provider reach cetra only with `use_global_provider=True`. With `use_global_provider=True` (TS `useGlobalProvider: true`), Python adds our processor to the global SDK `TracerProvider` when one is set, otherwise registers ours as the global one; TypeScript (OTel JS 2.x providers cannot take processors after construction) registers ours as the global provider when none is set, otherwise logs one warning and stays private. Both SDKs expose `span_processor()` (TS `spanProcessor()`), our processor, for apps that build their own OTel pipeline. The OTel *context* is always the global one, so instrumentor spans nest under ours in both modes. `sample_rate` applies only to our own provider; in global mode with an existing provider a rate below 1 logs one warning and is ignored (D-F-4). With our own provider every span is exported (only our tracer and the instrumentors we bind create spans there). In global mode the default filter exports a span when its instrumentation scope is `cetra` or `ai` or starts with `@voltagent/` (VoltAgent's tool and memory spans carry no LLM attribute), or one of its attribute keys starts with `cetra.`, `gen_ai.`, `llm.`, `openinference.`, `ai.`, `traceloop.`, `langfuse.`, `lmnr.` or `gcp.vertex.agent.`, or is exactly `input.value` or `output.value`. A span without an instrumentation scope counts as not `cetra`. `export_filter=` (TS `exportFilter`) replaces the rule in both modes; it gets the finished span and returns a boolean; if it raises, the span is exported. LLM spans whose parent was filtered out arrive as detached roots, which spec 01 already handles (`has_root = false`) (D-F-5).
2. **No custom instrumentation for frameworks.** Auto-instrumentation reuses OpenInference instrumentors (and OpenLLMetry where OpenInference lacks one), installed as optional extras and activated by `init(instrument=[…])`. Python takes instrumentor names from a fixed registry (§ Instrumentors): an unknown name or a missing package raises `ConfigError` naming the extra to install. TypeScript takes instrumentation objects (anything with `setTracerProvider`, `enable` and `disable` functions); the subpath helpers `cetra/openai`, `cetra/anthropic`, `cetra/langchain` build the OpenInference instrumentor and call `manuallyInstrument(module)`, so ESM works without loader flags. The OpenInference packages are optional peer dependencies (D-F-7). Anthropic's SDKs start a span of their own per API call (`anthropic.messages.create`, on the global provider). OpenInference's Anthropic instrumentor replaces it with a non-recording span while its LLM span is current, so a call traced by the `anthropic` instrumentor or the `cetra/anthropic` helper has one model span; the minimum versions that do this are the floors: `openinference-instrumentation-anthropic>=3.3.0` (§ Instrumentors) and the TypeScript peer `@arizeai/openinference-instrumentation-anthropic` `^1.0.1` (D-IN-32).
3. **Emit the standard.** Our spans use OTel GenAI attributes where a standard exists; `cetra.*` only for what has no standard (kind, input/output for non-LLM spans, tags, metadata, environment, release, experiment linkage).
4. **Never break the app after `init()`.** `init()` raises `ConfigError` for an invalid configuration; a missing API key is not one: with no key given (argument and `CETRA_API_KEY` both unset) `init()` logs one warning (`cetra: no API key; set CETRA_API_KEY, or CETRA_ENABLED=false to silence this; tracing is disabled`) and the SDK runs in no-op mode (D-F-3). Every other invalid value, including a key without the `sk-cetra-` prefix, still raises `ConfigError`: a misconfigured deployment fails at startup, where it is noticed. Use `enabled=false` to run without cetra. Decorators, context managers and `score()` used before `init()` or with `enabled=false` do nothing. After `init()` returns, nothing the SDK does raises into the app: exporter errors are logged at debug level, serialization failures fall back to `repr()`, and full buffers drop data (§ Lifecycle). The SDK has no required dependencies beyond `opentelemetry-sdk`, `opentelemetry-exporter-otlp-proto-http` and an HTTP client. Programming errors raise: an invalid `kind` given to `observe`/`span`, or an invalid `provider`/`model` given to `llm_span`, raises `ValueError` (Python) / `TypeError` (TS) when the API is called (decoration time for `observe`), before the user function runs. These are the only cases where the SDK raises after `init()`: the programming errors above, which include invalid arguments or values given to the prompt API (`ValueError`/`TypeError`), plus `PromptNotAvailable` and `PromptCompileError` from the prompt API (D-V-14). Re-entering an already entered Python `context` object is a no-op logged at debug level.
5. **Same concepts, idiomatic APIs** in both languages.
6. **Init once.** Any `init()` after the first, whatever the first did, logs one warning and changes nothing (D-F-15).

## Configuration

| Option | Env | Default |
|---|---|---|
| `api_key` | `CETRA_API_KEY` | unset → one warning, SDK disabled (D-F-3) |
| `base_url` | `CETRA_BASE_URL` | `https://<cell>.cetra.sh` when `api_key` carries `<cell>`, else `http://localhost:8080` (D199) |
| `environment` | `CETRA_ENVIRONMENT` | unset |
| `release` | `CETRA_RELEASE` | unset (Python: tries `GIT_COMMIT`/`SOURCE_VERSION` env) |
| `capture_content` | `CETRA_CAPTURE_CONTENT` | `true` (set `false` to drop inputs/outputs, keep metrics) |
| `sample_rate` | `CETRA_SAMPLE_RATE` | `1.0` (trace-ID ratio sampler) |
| `use_global_provider` (TS `useGlobalProvider`) | — | `false` |
| `instrument` | — | `[]` |
| `mask` | — | optional callable applied to every input/output/metadata value before export |
| `export_filter` (TS `exportFilter`) | — | none (D-F-5) |
| `enabled` | `CETRA_ENABLED` | `true` (no-op mode when false) |

TypeScript spells the options in camelCase (`apiKey`, `baseUrl`, `captureContent`, `sampleRate`); the env vars are the same.

**Resolution rules (D78).** Both SDKs resolve the configuration the same way:
1. An explicit argument wins over the env var, which wins over the default (`base_url`/`baseUrl` falls back to `https://<cell>.cetra.sh` when `api_key`/`apiKey` is a Cloud cell-encoded `sk-cetra-<cell>-<32 base62>` key, else `http://localhost:8080`, D199). An argument set to `None`/`undefined` counts as not given.
2. Env values are trimmed; an empty value counts as unset.
3. `enabled` is resolved first. When it is false, no other option is read or validated: the config holds the defaults and the SDK runs in no-op mode.
4. Booleans from env accept `true`/`false`, `1`/`0`, `yes`/`no`, `on`/`off`, case-insensitive.
5. `api_key`, when given, must start with `sk-cetra-` (a missing key: rule 11, D-F-3). It never appears in error messages, `repr`/`toString`/`inspect` output, or JSON serialization of the config.
6. `base_url` must be an absolute `http` or `https` URL without query or fragment. A path is allowed (reverse-proxy prefix); trailing slashes are removed. A bracketed host must contain only hex digits, `:` and `.`; brackets anywhere else are rejected.
7. `sample_rate` must be a finite number in `[0, 1]`. From `CETRA_SAMPLE_RATE` it must also be a plain ASCII decimal (`1`, `0.25`, `.5`, `1.`): no sign, exponent, digit separators, hex, or non-ASCII digits.
8. `environment` must not be a reserved environment (`cetra-eval`, D49; `cetra-playground`, D-V-33; `cetra-assistant`, D-AS-11).
9. `release` falls back to `GIT_COMMIT`, then `SOURCE_VERSION` (Python only), when neither the argument nor `CETRA_RELEASE` is set.
10. Python `instrument` must be a list of non-empty strings (a bare string is rejected); names are checked when instrumentation is added. TypeScript `instrument` must be an array of instrumentation objects (each with `setTracerProvider` and `enable` functions). `mask` must be callable. `export_filter` must be callable.
11. An invalid value raises a `ConfigError` naming the option or env var, never its value. Resolution stops at the first problem. A missing API key is not an error: `init()` logs `cetra: no API key; set CETRA_API_KEY, or CETRA_ENABLED=false to silence this; tracing is disabled` and the SDK runs disabled (D-F-3). An unknown or uninstalled Python instrumentor is named in the error (instrumentor names are not secret), together with the extra to install.

## Lifecycle

- **Init once.** A second `init()` logs one warning and changes nothing, whatever the first one did: enabled, disabled, or missing key (D-F-15). Python re-creates the score queue's worker thread in a forked child (`os.register_at_fork`); OTel's batch processor already does the same for spans.
- **Exit.** Python: `init()` registers an `atexit` hook that calls `shutdown()`. TypeScript: where `process` exists, `init()` registers one `process.once("beforeExit", …)` listener that calls `shutdown()`; calling `init()` again does not add a second one. `beforeExit` fires when the event loop empties, not on `process.exit()` or a signal, and the SDK installs no signal handlers: apps that exit that way, and serverless handlers, `await cetra.flush()` (or `shutdown()`) themselves (D80).
- **`flush()`** blocks (Python) or resolves (TS) when pending spans and scores are exported or the export timeout expires. **`shutdown()`** flushes, then stops the exporters; it is idempotent, and spans and scores after it are dropped.
- **Buffers.** Spans go through the OTel `BatchSpanProcessor` with its default queue size; when it is full, new spans are dropped (OTel behaviour). Scores are buffered up to 10 000; when full, new scores are dropped. Dropped score counts are logged at warning level at most once per minute, with counts only; span drops are reported by the OTel batch processor's own logging.
- **Score delivery.** A batch that gets a `2xx` response is done. `429`, any `5xx`, network errors and timeouts (10 s per attempt) retry the same batch up to 3 more times, waiting `Retry-After` when it is a non-negative integer number of seconds (capped at 30), else 1 s, 2 s, 4 s (an HTTP-date `Retry-After` uses the default), then drop with `cetra: score batch failed after retries; dropped <n> scores`. Any other status drops the batch at once with `cetra: score batch rejected with status <code>; dropped <n> scores`.
- **Quota pause.** After a `402`, the exporter and score writes drop data for `Retry-After` seconds, at most one hour at a time, then send again; one warning per pause (D-P-34).
- **Identification.** Spans created by the SDK use the instrumentation scope name `cetra` and the SDK version as scope version (instrumentor spans keep their own scope). The provider's resource carries `telemetry.distro.name = "cetra"` and `telemetry.distro.version = <SDK version>` (OTel semantic conventions), so the server can tell SDK versions apart. Storing the version server-side is not in the MVP; `scope_name` is stored (01).
- **User agent.** Every request the SDK sends with its own HTTP client carries `User-Agent: cetra-sdk-python/<version>` or `cetra-sdk-js/<version>` (the package version): score writes, prompt fetches and `Client` calls, and in TypeScript the trace exporter too (our own `fetch` exporter). Python's trace exporter is OTel's `OTLPSpanExporter`, whose own `User-Agent` the SDK keeps and appends to: `OTel-OTLP-Exporter-Python/<otel version> cetra-sdk-python/<version>`. The browser `feedback()` helper sends the browser's own (a page cannot set it reliably). Nothing else goes into the value: no host name, user or project data. Default library agents (`python-requests/…`) are rejected by some bot checks in front of a server, such as Cloudflare's (error 1010); an explicit agent also tells SDK versions apart in server logs.

## Recorded data

Everything in this section is identical in both SDKs; the conformance fixtures pin it (§ Testing).

### Names

| Constant | Value |
|---|---|
| Instrumentation scope name of our spans | `cetra` |
| Scope version | the SDK version (`__version__` / `VERSION`) |
| Resource attributes we add | `telemetry.distro.name = "cetra"`, `telemetry.distro.version = <SDK version>` |
| `service.name` and other resource attributes | Python: OTel's `Resource.create`, which reads `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES` from `os.environ`. TypeScript: `OTEL_SERVICE_NAME` from the config's env source only (`OTEL_RESOURCE_ATTRIBUTES` is not read). This is a known difference (§ Language differences) |
| OTLP traces URL | `<base_url>/v1/traces`. The server also accepts `/v1/logs` and `/v1/metrics` and drops them (spec 02, D-G-40): GenAI content that an instrumentation sends as log events is not stored, so configure it to capture message content on spans |
| Score URL | `<base_url>/api/v1/scores` |
| Prompt URL (fetch) | `<base_url>/api/v1/projects/current/prompts/{name}/resolve?label=<label>` or `?version=<n>`; sent with `GET`, and `If-None-Match` set to the stored `ETag` on a revalidation (D-V-12). Used by `get_prompt` / `getPrompt` and `client.prompts.get` |
| Feedback URL (browser) | `<baseUrl>/api/public/feedback` (`baseUrl` resolved from `publicKey` when omitted on Cloud, D199) |
| Auth header | `Authorization: Bearer <key>` |
| OTel context key for context values | Python `opentelemetry.context.create_key("cetra.context")`; TS `createContextKey("cetra.context")` |

### Span attributes

| Key | Type | Written by | Value |
|---|---|---|---|
| `cetra.span.kind` | string | `observe`, `span`, `llm_span` | one of `llm`, `embedding`, `tool`, `agent`, `chain`, `retriever`, `reranker`, `guardrail`, `evaluator`, `span`; default `chain`; `llm_span` writes `llm` |
| `cetra.input` / `cetra.output` | string | `observe`, `span` | § Serialization |
| `cetra.input.format` / `cetra.output.format` | string | same | `text` or `json` (never `messages` from the SDK) |
| `cetra.session.id`, `cetra.user.id` | string | context processor | from `context()`, else from baggage |
| `cetra.tags` | string array | context processor | merged tags; omitted when empty |
| `cetra.metadata.<key>` | string, bool, int or double | context processor, `set_metadata` | a `str` stays a string; `bool` → bool; an integer within ±(2^53−1) → int; a finite float → double; anything else → compact JSON string from § Serialization |
| `cetra.environment`, `cetra.release` | string | context processor | from `init()`, when set |
| `cetra.prompt.name` | string | context processor, `compile` | the prompt of `context(prompt=…)` / `withContext({ prompt }, …)`, stamped on every span started inside; `compile` stamps the current recording span (D-V-15). A fallback writes the name only |
| `cetra.prompt.version` | int | same | the registry version of that prompt; omitted for a fallback |
| `gen_ai.*`, `cetra.cost.total`, `cetra.ttft_ns` | see D-F-13 | `llm_span` | § LLM span |

**Programming errors raise.** An invalid `kind` given to `observe`/`span`, or an invalid `provider`/`model` given to `llm_span`, raises `ValueError` (Python) / `TypeError` (TS) when the API is called (decoration time for `observe`), before the user function runs. Invalid arguments or values given to the prompt API (`ValueError`/`TypeError`) raise in the same way. These are the only cases where the SDK raises after `init()`: the programming errors above, which include invalid arguments or values given to the prompt API (`ValueError`/`TypeError`), plus `PromptNotAvailable` and `PromptCompileError` from the prompt API (D-V-14). Re-entering an already entered Python `context` object is a no-op logged at debug level.

**Errors.** When the user function (or the body of `span`/`llm_span`) raises, the SDK adds one event itself (it does not call OTel's `record_exception`/`recordException`, whose `exception.type` differs between languages): name `exception`, attributes `exception.type` (Python `type(e).__name__`; TS `e.name` for an `Error`, else `"Error"`), `exception.message` (Python `str(e)`; TS `e.message` for an `Error`, else `String(e)`), `exception.stacktrace` (Python `"".join(traceback.format_exception(e))`; TS `e.stack ?? ""`). The span status becomes error with message `"<exception.type>: <exception.message>"`. The exception is re-raised unchanged. A `GeneratorExit` (Python) or an early `return()` (TS) is not an error. A Python `BaseException` that is not an `Exception` (`KeyboardInterrupt`, `asyncio.CancelledError`, …) ends the span with the status unset, records no output, and is re-raised — through `observe` (functions, coroutine functions and both generator wrappers) exactly as inside `span()`/`llm_span()`. TypeScript has no equivalent class of exceptions: every throw, an aborted call included, goes through the error rule above.

**Status.** The SDKs leave the status unset on success. The one exception is a generator closed early (§ Python API), which ends with status ok.

`metadata` keys are strings; a key that is empty or contains a character outside `[A-Za-z0-9_.-]` is skipped and logged once at debug level (key length only, never the key).

### Serialization

One function per SDK, `serialize(value) -> (text, format)`, used for every payload and for non-scalar metadata values. Masking (when configured) has already run on the value.

1. A `str` (TS `string`) at the top level → `(value, "text")`. Everything else → compact JSON (no spaces, non-ASCII kept as is) with `"json"`.
2. Inside JSON, by type (Python | TypeScript):
   - `None` → `null` | `null`; `undefined` in an object property is omitted, in an array becomes `null`, at the top level becomes `null`.
   - `bool` → bool | `boolean` → bool.
   - `int` → number | `number` integral → number; `bigint` → decimal string.
   - `float`: finite → number; `NaN`, `inf`, `-inf` → the strings `"NaN"`, `"Infinity"`, `"-Infinity"` | same for `number`.
   - `str` → string.
   - `bytes`, `bytearray`, `memoryview` → `"data:application/octet-stream;base64,<standard base64>"` | `Uint8Array` (any `ArrayBufferView` with `BYTES_PER_ELEMENT === 1`), `ArrayBuffer` → same.
   - `datetime`, `date`, `time` → `isoformat()` | `Date` → `toISOString()`; an invalid `Date` → `null`.
   - `uuid.UUID`, `decimal.Decimal`, `pathlib.PurePath` → `str(value)` | —.
   - `enum.Enum` → its `.value`, serialized recursively | —.
   - dataclass instance → object of its fields in declaration order (`dataclasses.fields`, not `asdict`) | —.
   - object with a callable `model_dump` (pydantic v2) → `model_dump(mode="json")`, then serialized recursively; if it raises, fall through to the last rule | object with a callable `toJSON` → `toJSON()`, serialized recursively.
   - `Mapping` → object; keys converted with `str(key)` | `Map` → object, keys with `String(key)`; any other object (plain or class instance, after the rows above) → own enumerable string keys in insertion order.
   - `list`, `tuple` → array; `set`, `frozenset` → array in iteration order | `Array` → array; `Set` → array; a typed array that is not a byte array (`ArrayBuffer.isView(v)` and `BYTES_PER_ELEMENT > 1`, e.g. `Int16Array`, `Float64Array`) → array of its elements (`bigint` elements → decimal strings); a `DataView` → the byte data URI of its bytes.
   - numpy scalar (type's module is `numpy` and it has `item`) → `value.item()` serialized; numpy array (module `numpy`, has `tolist`) → `value.tolist()` serialized | —.
   - `BaseException` → `{"type": <class name>, "message": str(e)}` | `Error` → `{"type": e.name, "message": e.message}`.
   - functions, classes, modules, generators, coroutines → the last rule (`repr`) | `function` and `symbol`: as an object property → omitted; as an array item → `null`; at the top level → `String(value)` (JSON.stringify semantics).
   - Anything else → `repr(value)` | `String(value)`; if that raises → `"<unserializable TYPE>"` with the type name.
3. **Depth:** the top-level container is at depth 1; a container that would be at depth 33 is replaced by the string `"[cetra: max depth]"`. Containers are: Python `dict`/`Mapping`, `list`, `tuple`, `set`, `frozenset`, dataclass instances, `model_dump` results; TypeScript objects, arrays, `Map`, `Set` and non-byte typed arrays. Scalars never count.
4. **Cycles:** a container that is already on the current path is replaced by `"[cetra: cycle]"` (shared, non-cyclic references are serialized each time).
5. **Lone surrogates:** Python first replaces unpaired surrogate code points in every string with U+FFFD (`s.encode("utf-16", "surrogatepass").decode("utf-16", "replace")`), which is what TypeScript's `TextEncoder` does.
6. **Truncation:** after encoding, if the UTF-8 length of the text exceeds 1 048 576 bytes, cut it at the largest character boundary ≤ 1 048 576 bytes and append `…[cetra: truncated, original N bytes]` (N = the original UTF-8 length, decimal); the format becomes `text`.
7. `serialize` never raises. If an unexpected error escapes the rules above, the result is `("<unserializable TYPE>", "text")`. A conversion failure replaces the failing *value* in place with the `"<unserializable TYPE>"` JSON string — the last row of rule 2 at any depth, and likewise a failing accessor deeper inside a container — so only a failure of the top-level value itself yields the rule-7 tuple.

### LLM span

`llm_span` / `withLlmSpan` options and setters, and what each writes:

| Option / setter | Attribute | Notes |
|---|---|---|
| (always) | `cetra.span.kind = "llm"`, `gen_ai.operation.name = "chat"` | |
| `provider` (required, non-empty string) | `gen_ai.provider.name` | written as given |
| `model` (required, non-empty string) | `gen_ai.request.model` | |
| `params` (mapping of string → scalar) | `gen_ai.request.<key>` | only `str`, `bool`, `int`, finite `float` values; others skipped |
| `input_messages` / `inputMessages`, `set_input_messages` | `gen_ai.input.messages` | messages JSON (below) |
| `system_instructions` / `systemInstructions` (string or list of parts) | `gen_ai.system_instructions` | a string becomes `[{"type":"text","content":s}]`, then JSON |
| `set_output_messages` / `setOutputMessages` | `gen_ai.output.messages` | messages JSON |
| `set_response_model(m)` | `gen_ai.response.model` | |
| `set_usage(input_tokens=, output_tokens=, cache_read_tokens=, cache_write_tokens=, reasoning_tokens=)` | `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`, `gen_ai.usage.cache_read.input_tokens`, `gen_ai.usage.cache_creation.input_tokens`, `gen_ai.usage.reasoning.output_tokens` | ints ≥ 0 only; others skipped; `None` skipped. `input_tokens` includes cache tokens (GenAI semantics) |
| `set_cost(total_usd)` | `cetra.cost.total` | finite float ≥ 0 |
| `record_first_token()` / `recordFirstToken()` | `cetra.ttft_ns` | now − span start, ns, int; only the first call counts |
| `set_metadata(**kv)` | `cetra.metadata.<k>` | as above |

**Messages JSON.** The list is masked, then each message is converted:
- an object with a `parts` key → kept as is;
- an object with `role` and a string `content` → `{"role": role, "parts": [{"type": "text", "content": content}]}`, keeping `name` and `finish_reason` when present (in that order after `role`; `parts` last);
- anything else → kept as is (the server records a conversion error, spec 02).
Then the list goes through § Serialization (always JSON, so `json` format is irrelevant here; the attribute is the JSON text). With `capture_content=false`, none of `gen_ai.input.messages`, `gen_ai.output.messages`, `gen_ai.system_instructions` is written.

**Context managers and `withSpan`.** The value returned by the body of `span`/`llm_span`/`withSpan`/`withLlmSpan` is never recorded; only `set_output`/`setOutput` writes the output.

### Payload keys (export-time masking and `capture_content=false`)

Exact keys: `cetra.input`, `cetra.output`, `gen_ai.input.messages`, `gen_ai.output.messages`, `gen_ai.system_instructions`, `gen_ai.tool.call.arguments`, `gen_ai.tool.call.result`, `input.value`, `output.value`, `traceloop.entity.input`, `traceloop.entity.output`, `ai.prompt`, `ai.prompt.messages`, `ai.response.text`, `ai.response.object`, `ai.response.toolCalls`, `ai.toolCall.args`, `ai.toolCall.result`, `langfuse.observation.input`, `langfuse.observation.output`, `langfuse.trace.input`, `langfuse.trace.output`, `lmnr.span.input`, `lmnr.span.output`.

Prefixes (any key that starts with one): `llm.input_messages.`, `llm.output_messages.`, `gen_ai.prompt.`, `gen_ai.completion.`.

Only string values are masked; a non-string value under a payload key is deleted when masking is on (and when `capture_content=false`). Span attributes and event attributes are both processed. Spans whose scope name is `cetra` are skipped (already masked at capture). With neither `mask` nor `capture_content=false`, the pass is not installed.

### Masking and `capture_content`

`mask` is applied at capture time to every value our SDK records (inputs, outputs, metadata values, LLM messages), before serialization. At export, an extra pass rewrites spans whose scope is **not** `cetra`: for each attribute (span and event attributes) whose key is in the payload key list (§ Payload keys), `mask` gets the decoded value (JSON-parsed when the string is a JSON object or array, else the string) and the result is serialized back. With `capture_content=false`, our spans record no payload attributes and the export pass deletes those keys from other spans; the OpenInference instrumentors we create get their hide-inputs/hide-outputs options too. If `mask` raises, the value becomes `"[cetra: mask failed]"` (fail closed) and one debug line is logged without the value (D-F-6).

### Language differences

Known, accepted differences that the fixtures do not cover. The SDK guides list them ([Python](https://cetra.sh/docs/reference/python/opentelemetry/#known-limits), [TypeScript](https://cetra.sh/docs/reference/typescript/runtimes/#known-limits)).
- **Zero-argument functions and `None`/`undefined`** (§ Testing).
- **Integral floats.** JavaScript has one number type, and OTel JS encodes an integral number as `intValue`. So Python `params={"temperature": 1.0}`, `set_cost(1.0)` or metadata `2.0` give a double, TypeScript gives an int. Python always converts `set_cost`'s argument with `float()`. The server reads both (spec 02 rule 20).
- **Large integers.** Python ints beyond ±(2^53−1) inside JSON payloads are written as JSON numbers; TypeScript `bigint` becomes a decimal string. As attributes (metadata) both write a JSON string.
- **Number text in `compile`.** A non-finite number (NaN, infinity) is a `TypeError` in both SDKs. A whole number with an absolute value up to 2^53 renders without a fraction (`1.0` is `1`). Above that, and for non-integral numbers, each language writes its own shortest form: Python `repr` and TypeScript `String` differ, so `0.00000015` is `1.5e-07` in Python and `1.5e-7` in TypeScript, and `2.0**60` is `1.152921504606847e+18` in Python and `1152921504606847000` in TypeScript. No shared fixture covers it.
- **Usage counts.** TypeScript `setUsage` records only safe integers (`Number.isSafeInteger`, at most 2^53−1); larger values, non-integers and negatives are skipped with a debug line. Python `set_usage` records any non-negative `int` (not `bool`), including values beyond 2^53.
- **Resource attributes:** see § Names.
- **Exporter environment.** Python's `OTLPSpanExporter` also merges `OTEL_EXPORTER_OTLP_HEADERS` / `OTEL_EXPORTER_OTLP_TRACES_HEADERS` from the environment into its request headers, so headers meant for another OTLP backend are sent to cetra too; TypeScript sends only ours. The Python guide warns about it (https://cetra.sh/docs/reference/python/opentelemetry/#known-limits).
- **Abandoned generators.** A half-consumed Python sync generator that is garbage-collected ends its span with status ok; TypeScript (no finalizer) and Python async generators leave it unexported.

## Python API (`pip install cetra-sdk`; Python ≥ 3.11; extras `cetra-sdk[openai]`, `[anthropic]`, `[langchain]`, `[llama-index]`, `[litellm]`, `[google-genai]`, `[bedrock]`, `[openai-agents]`, `[crewai]`, `[dspy]`, `[groq]`, `[mistralai]`, `[cohere]`, `[ollama]`, `[together]`, `[instructor]`, `[agno]`, `[smolagents]`, `[haystack]`, `[beeai]`, `[mcp]`, `[all]`)

```python
import cetra

cetra.init(
    api_key="sk-cetra-…", base_url="https://cetra.acme.com",  # self-hosted or explicit override; Cloud keys infer the URL
    environment="production", release="1.4.2",
    instrument=["openai", "anthropic", "langchain"],
)

# Decorator — sync, async, generators and async generators supported
@cetra.observe(kind="tool", name="search_docs")          # kind default "chain"; name default = qualified fn name
def search_docs(query: str) -> list[str]: ...

# Context manager for manual spans
with cetra.span("rerank", kind="reranker", input=docs) as s:
    ranked = rerank(docs)
    s.set_output(ranked)
    s.set_metadata(model="bge-reranker")

# Manual LLM span (when no instrumentor exists)
with cetra.llm_span("call", provider="acme", model="acme-1", params={"temperature": 0.2},
                     input_messages=[{"role": "user", "content": "hi"}]) as s:
    resp = client.complete(...)
    s.set_output_messages([{"role": "assistant", "content": resp.text}])
    s.set_usage(input_tokens=12, output_tokens=40)

# Context: applied to every span started inside (contextvars), including instrumentor spans.
# propagate=True also sends session/user to downstream services in W3C baggage.
with cetra.context(session_id="chat-42", user_id="u-17", tags=["beta"], metadata={"plan": "pro"}):
    agent.run(...)

# Scores — each call mints a UUIDv7 and returns it; retries resend the same id
trace_id = cetra.current_trace_id()
score_id = cetra.score(trace_id=trace_id, name="user_feedback", value=True, reason="thumbs up")
score_id = cetra.score(span_id=cetra.current_span_id(), trace_id=trace_id, name="accuracy", value=0.8)

# Prompts (D-V-14, D-V-15): fetched by label, cached, with a fallback; compile links the current span
prompt = cetra.get_prompt("support-bot", label="production", fallback="Answer: {{ question }}")
with cetra.context(prompt=prompt):    # every span inside carries cetra.prompt.name / .version
    messages = prompt.compile(question="How do I rotate a key?")   # str, or a message list for chat

client.prompts.get("support-bot", version=3)   # uncached read; also list(), create(), create_version(), set_label()

cetra.flush()      # blocks until spans and scores are exported (shutdown is registered atexit)
cetra.shutdown()
```

Implementation notes:
- `observe` records the bound arguments with defaults applied, the first parameter dropped when it is named `self` or `cls`, `*args` as a list and `**kwargs` as an object under their parameter names; `capture_input` / `capture_output` default to true. A call whose arguments cannot be bound records the fallback input `{"args": […], "kwargs": {…}}` and the call's own error on one span — for a generator function too, where Python raises at call time, before any generator exists (TypeScript checks nothing at call time; the body raises at the first step instead). Generator functions are detected when `observe` wraps the function (`inspect.isgeneratorfunction` / `inspect.isasyncgenfunction`); any other function is traced as a call, even when it returns a generator, an iterator, a stream or an awaitable: that call's output is not recorded when the (awaited) return value is a generator or async generator object, and the returned object is passed through untouched, never consumed (D-F-11).
- Generators and async generators: the span starts when the generator body starts (first `next()` / `__anext__()`), is the current span only while the body runs (the OTel context is attached and detached around each step), and ends when the generator is exhausted, closed or raises. The output is the yielded items: one string when every item is a `str`, otherwise a JSON list; `observe(reduce_output=fn)` records `fn(items)` instead. Closing early (`break`, `close()`, `aclose()`) ends the span with status `ok` and the items yielded so far; an exception sets `error`. Items are kept only while `capture_content` is true, and the 1 MiB truncation applies to the recorded output.
- `context()` stores session id, user id, tags and metadata under one key of the OTel `Context`, so they follow `contextvars` and `copy_context()`; a span processor stamps them in `on_start` on every span of our provider, instrumentor spans included. `context(..., propagate=True)` also writes `session_id` and `user_id` to OTel **baggage** as `cetra.session.id` and `cetra.user.id`, so they cross service boundaries when the app uses W3C propagation. It is opt-in because baggage is sent as an HTTP header on every outgoing request, third-party APIs included (D80). Tags and metadata never go into baggage. The `on_start` hook reads the `Context` first, then those two baggage keys, so a downstream service running the cetra SDK picks them up without calling `context()`; a service on plain OTel adds OTel's baggage span processor (the keys are the attribute names the server reads, 02).
- Scores are buffered (≤ 10 000) and sent in batches (≤ 1000, every 1 s) to `POST /api/v1/scores` on a background thread with client-generated UUIDv7 ids (D-F-1, D-F-2).

### Threads

The SDK does not patch `threading` or executors. The Python guide (https://cetra.sh/docs/reference/python/context/#threads) documents `contextvars.copy_context().run(fn)` and OTel's threading instrumentor (D-F-14).

### Instrumentors

`instrument` names, the extra that installs them, and the class `init` creates (`<Class>().instrument(tracer_provider=<ours>, config=TraceConfig(...))`):

| Name | Extra | Module | Class | Distribution (min version) |
|---|---|---|---|---|
| `openai` | `cetra-sdk[openai]` | `openinference.instrumentation.openai` | `OpenAIInstrumentor` | `openinference-instrumentation-openai>=0.1.69` |
| `anthropic` | `cetra-sdk[anthropic]` | `openinference.instrumentation.anthropic` | `AnthropicInstrumentor` | `openinference-instrumentation-anthropic>=3.3.0` |
| `langchain` | `cetra-sdk[langchain]` | `openinference.instrumentation.langchain` | `LangChainInstrumentor` | `openinference-instrumentation-langchain>=0.1.82` |
| `llama-index` | `cetra-sdk[llama-index]` | `openinference.instrumentation.llama_index` | `LlamaIndexInstrumentor` | `openinference-instrumentation-llama-index>=4.7.1` |
| `litellm` | `cetra-sdk[litellm]` | `openinference.instrumentation.litellm` | `LiteLLMInstrumentor` | `openinference-instrumentation-litellm>=0.1.53` |
| `google-genai` | `cetra-sdk[google-genai]` | `openinference.instrumentation.google_genai` | `GoogleGenAIInstrumentor` | `openinference-instrumentation-google-genai>=1.5.1` |
| `bedrock` | `cetra-sdk[bedrock]` | `openinference.instrumentation.bedrock` | `BedrockInstrumentor` | `openinference-instrumentation-bedrock>=0.1.63` |
| `openai-agents` | `cetra-sdk[openai-agents]` | `openinference.instrumentation.openai_agents` | `OpenAIAgentsInstrumentor` | `openinference-instrumentation-openai-agents>=2.7.1` |
| `crewai` | `cetra-sdk[crewai]` | `openinference.instrumentation.crewai` | `CrewAIInstrumentor` | `openinference-instrumentation-crewai>=1.1.23` |
| `dspy` | `cetra-sdk[dspy]` | `openinference.instrumentation.dspy` | `DSPyInstrumentor` | `openinference-instrumentation-dspy>=0.1.50` |
| `groq` | `cetra-sdk[groq]` | `openinference.instrumentation.groq` | `GroqInstrumentor` | `openinference-instrumentation-groq>=0.1.40` |
| `mistralai` | `cetra-sdk[mistralai]` | `openinference.instrumentation.mistralai` | `MistralAIInstrumentor` | `openinference-instrumentation-mistralai>=2.3.5` |
| `cohere` | `cetra-sdk[cohere]` | `openinference.instrumentation.cohere` | `CohereInstrumentor` | `openinference-instrumentation-cohere>=0.1.22` |
| `ollama` | `cetra-sdk[ollama]` | `openinference.instrumentation.ollama` | `OllamaInstrumentor` | `openinference-instrumentation-ollama>=0.1.20` |
| `together` | `cetra-sdk[together]` | `openinference.instrumentation.together` | `TogetherInstrumentor` | `openinference-instrumentation-together>=0.1.20` |
| `instructor` | `cetra-sdk[instructor]` | `openinference.instrumentation.instructor` | `InstructorInstrumentor` | `openinference-instrumentation-instructor>=0.1.35` (Python < 3.14) |
| `agno` | `cetra-sdk[agno]` | `openinference.instrumentation.agno` | `AgnoInstrumentor` | `openinference-instrumentation-agno>=1.2.0` |
| `smolagents` | `cetra-sdk[smolagents]` | `openinference.instrumentation.smolagents` | `SmolagentsInstrumentor` | `openinference-instrumentation-smolagents>=0.1.50` |
| `haystack` | `cetra-sdk[haystack]` | `openinference.instrumentation.haystack` | `HaystackInstrumentor` | `openinference-instrumentation-haystack>=0.1.53` |
| `beeai` | `cetra-sdk[beeai]` | `openinference.instrumentation.beeai` | `BeeAIInstrumentor` | `openinference-instrumentation-beeai>=0.1.36` (Python < 3.15) |
| `mcp` | `cetra-sdk[mcp]` | `openinference.instrumentation.mcp` | `MCPInstrumentor` | `openinference-instrumentation-mcp>=2.1.5` |
| `autogen-agentchat` | — (install `openinference-instrumentation-autogen-agentchat`) | `openinference.instrumentation.autogen_agentchat` | `AutogenAgentChatInstrumentor` | `openinference-instrumentation-autogen-agentchat>=0.1.29` |

`cetra-sdk[all]` installs every one that has an extra. The `instructor` and `beeai` distributions do not support every Python version: their extras install only where the marker in the table allows. A row without an extra names a distribution that cetra does not depend on: the AutoGen instrumentor pins protobuf below 5.30, which would cap the SDK's own protobuf (D-IN-24). The `mcp` row records no spans of its own: it joins an `mcp<2` server's spans to the client trace, and `mcp>=2` traces natively.

With `openai` named, the SDK also stamps the host of the OpenAI client's base URL (D-IN-18). It wraps the OpenAI resource `create` methods (chat completions, responses and embeddings, sync and async) outermost. A context variable holds the client's base-URL host during the call, and the span processor sets `server.address` on spans that start during it and have none, so the server's endpoint rule (spec 02 § Model, provider, usage) can name OpenRouter, Novita or another provider behind the OpenAI client. Shutdown restores the methods. Other methods (`parse`, `responses.stream`) are not wrapped, so their spans carry no host.

### Datasets and experiments

```python
client = cetra.Client()            # REST client, same config

ds = client.datasets.create("faq-v1", description="FAQ questions")
ds.add_items([{"input": {"q": "…"}, "expected_output": {"a": "…"}, "metadata": {"topic": "billing"}}])
ds = client.datasets.get("faq-v1", version=3)

def task(input: dict) -> str:       # receives item.input; may also accept (input, item)
    return my_app.answer(input["q"])

def exact(output, expected, **_) -> bool:            # scorer: any of (input, output, expected, metadata, trace_id)
    return output.strip() == expected["a"].strip()

def length_ok(output, **_) -> cetra.Score:          # rich return
    return cetra.Score(value=len(output) < 500, reason=f"{len(output)} chars")

result = cetra.evaluate(
    dataset="faq-v1",
    task=task,
    scorers=[exact, length_ok],
    experiment_name="gpt-5-mini prompt v3",
    metadata={"model": "gpt-5-mini", "prompt": "v3"},
    concurrency=8, repetitions=1,
)
print(result.summary())                   # aggregates per score; link to the UI
result.assert_min("exact", 0.8)           # raises for CI gating
```

`evaluate` follows the protocol in 06 §Experiments; async tasks are supported (`await cetra.aevaluate(...)`). Task and scorer exceptions are recorded per item and do not abort the run. `evaluate` needs `cetra.init()` first, and the key needs the `ingest`, `read` and `write` scopes (D-J-5). Rules (D-J-16):
- Each run starts from an empty context: its root span (kind `chain`, named after the experiment, input = the item input, output = the task output) begins a new trace, and every span started inside it carries `cetra.experiment.id`, `cetra.dataset_item.id` and the `experiment` environment, whatever `init` set.
- Python tasks are `task(input)` or `task(input, item)`; TypeScript tasks are `task(input, item)`. Scorers receive any of `input`, `output`, `expected`, `metadata`, `trace_id` by name (Python) or as one object (TypeScript), and return a bool, a number, a string (categorical label), a `Score(value, reason)` or `None`. A scorer's name is its function's name; lambdas and duplicate names are refused.
- Outputs are sent as JSON, cut to 256 KiB; error texts to 4,096 characters. Results go in batches of at most 500 and 32 MiB.
- The client retries only reads, deletes, the results post and finish; creates are sent once. It raises `ApiError` on an error answer. Task and scorer exceptions never raise: they are recorded per run.
- Experiments have no server evaluators: a judge runs inside a scorer (D-J-11). `summary()` prints per-score aggregates and the experiment id; `assert_min(name, threshold)` raises when a score's mean is below the threshold.

### Prompts

Both SDKs follow these rules (D-V-14, D-V-15):
- The cache is per process, keyed by `(base URL, name, label or version)`. A version entry never expires, whatever `cache_ttl_s` is. A label entry is fresh for `cache_ttl_s` (60 s by default; `0` turns the label cache off). Then it is served stale, and one background refresh per key revalidates it with `If-None-Match`. The cache holds at most 1,000 entries and drops the least recently used first.
- The first fetch of a key waits for the server: 5 s per attempt, and 2 retries on network errors, 429 and 5xx. A `Retry-After` header that is digits only replaces the wait, capped at 5 s; otherwise the waits are 0.5 s and then 1 s.
- A failed refresh keeps the stale entry, restarts its age (so a failing server is asked once per TTL, not on every call) and logs one warning a minute, with the prompt name and the status only. A failed fetch of a label that is cached returns the cached prompt, even with `cache_ttl_s` 0. A failed first fetch returns the fallback (a text template or a message list, with no version, and `is_fallback` true in Python or `isFallback` true in TypeScript). With no fallback it raises `PromptNotAvailable`, whose prompt field is `name` in Python and `prompt` in TypeScript (`Error.name` is the class name there), and whose reason is `not found`, `status <code>`, `network`, `invalid response` or `sdk disabled`. A 200 answer that is not a prompt is `invalid response` and is not retried.
- Before `init()`, or with the SDK disabled (no key), a fetch is a failed first fetch with the reason `sdk disabled`. The 402 pause (D-P-34) does not apply to fetches.
- `compile` takes strings, numbers and booleans for variables, and lists of `{role, content}` mappings for placeholders. Any other value is a programming error (`TypeError`). A missing variable or placeholder, or an invalid template (including an invalid fallback, on the fetch), raises `PromptCompileError`, which names the prompt and never quotes the template or the values.
- `client.prompts` is not cached. It uses the client's timeouts and retries: reads retry, writes are sent once.
### Annotation queues

```python
queue = client.annotation_queues.create("Weekly review", target="trace", definition_ids=[d1, d2])
result = client.annotation_queues.add_items(queue.id, trace_ids=["4bf92f3577b34da6a3ce929d0e0e4736"])
items = client.annotation_queues.items(queue.id, status="pending")
```

Rules (D-AQ-8, D-AQ-11):
- `add_items` takes exactly one of `trace_ids`, `spans` or `session_ids`, else `ValueError`; a string for a list argument is a `TypeError`. Every check runs before the first request.
- `add_items` sends batches of 1,000 targets, each a retried `POST`. It sums `added` and `existing`, and shifts each `skipped[].index` by the batch's start, so an index is the position in the caller's list.
- A target already in the queue counts as `existing` and keeps its review state.
- `create`, `update` and `delete` follow the dataset writes: sent once, deletes retried as DELETE requests are. `update` takes the `version` read; a stale one is a 409.
- The reviewer actions (lease, complete, skip, reopen) are web only: they need a person, and the SDK does not expose them.

## TypeScript API (`npm i @cetra-ai/sdk`; ESM only; Node ≥ 22.12, Bun, Deno; edge runtimes via the fetch-based exporter)

```ts
import * as cetra from "@cetra-ai/sdk";
import { openai } from "@cetra-ai/sdk/openai";
import OpenAI from "openai";

cetra.init({
  apiKey: process.env.CETRA_API_KEY,
  baseUrl: "https://cetra.acme.com",  // self-hosted or explicit override; Cloud keys infer the URL
  environment: "production",
  instrument: [openai(OpenAI)],   // instrumentation objects (optional peer deps);
  // useGlobalProvider: true,     // ours becomes the global provider; cetra.spanProcessor() exposes our processor
});

const searchDocs = cetra.observe(async (query: string) => { … }, { kind: "tool", name: "search_docs" });

await cetra.withSpan("rerank", { kind: "reranker", input: docs }, async (span) => {
  const ranked = await rerank(docs);
  span.setOutput(ranked);
  return ranked;
});

// Manual LLM span (when no instrumentor exists)
await cetra.withLlmSpan("call", {
  provider: "acme", model: "acme-1", params: { temperature: 0.2 },
  inputMessages: [{ role: "user", content: "hi" }],
}, (span) => {
  const resp = client.complete(...);
  span.setOutputMessages([{ role: "assistant", content: resp.text }]);
  span.setUsage({ inputTokens: 12, outputTokens: 40 });
});

await cetra.withContext({ sessionId: "chat-42", userId: "u-17", tags: ["beta"] }, async () => {
  await agent.run();
});

// Prompts (D-V-14, D-V-15): the same rules as Python; the prompt goes through withContext
const prompt = await cetra.getPrompt("support-bot", { label: "production", fallback: "Answer: {{ question }}" });
await cetra.withContext({ prompt }, async () => {
  const messages = prompt.compile({ question: "How do I rotate a key?" }); // string, or a message list for chat
});
await client.prompts.get("support-bot", { version: 3 }); // uncached read; also list, create, createVersion, setLabel

const scoreId = cetra.score({ traceId: cetra.currentTraceId(), name: "user_feedback", value: true });
await cetra.flush();
```

- Context propagation uses `AsyncLocalStorage` (Node) via the OTel context manager. The SDK's context manager uses the `async_hooks` and `events` modules; Cloudflare Workers need the `nodejs_compat` flag.
- `withContext({ ..., propagate: true }, fn)` writes baggage with the same rules as Python. `observe` records no input when the function is called with no arguments, the single argument when called with one, and a JSON array of them when called with more (`captureInput` / `captureOutput` default to true). Generator functions are detected when `observe` wraps the function (`Object.prototype.toString.call(fn)` is `"[object GeneratorFunction]"` or `"[object AsyncGeneratorFunction]"`) and follow the Python generator rules (`reduceOutput` option); any other function is traced as a call, even when it returns a generator, an async generator, an iterator, a `ReadableStream` or a promise of one: the call's output is not recorded when the awaited return value is a generator or async generator object, and the returned object is passed through untouched, never consumed (D-F-11).
- **Vercel AI SDK:** no instrumentor needed; the server normalizes `ai.*` attributes (02). The AI SDK sends spans to the global tracer unless it is given one, so `cetra.aiTelemetry({ sessionId, userId, tags })` returns `{ isEnabled: true, tracer, metadata }` with a tracer from the cetra provider, and users pass it as `experimental_telemetry`. With `useGlobalProvider: true`, a plain `experimental_telemetry: { isEnabled: true, metadata: { sessionId, userId } }` works too.
- Transport: one fetch-based exporter on every runtime (D-F-8).
- Browser bundle (`cetra/browser`): only `feedback({ baseUrl?, publicKey, traceId, spanId?, name?, value, comment? })` — no tracing. `baseUrl` is optional for Cloud `pk-cetra-<cell>-<24 base62>` keys (resolving `https://<cell>.cetra.sh`) and required for self-hosted keys (omitting it on a self-hosted key returns `{ ok: false }`). It posts spec 06's end-user feedback body to `POST {baseUrl}/api/public/feedback` with `Authorization: Bearer <pk-cetra-…>`; it imports nothing from OTel and resolves to `{ ok: boolean }`, never throwing (D-F-16, D199).
- Datasets/experiments: `new cetra.Client()`, `client.datasets.*`, `cetra.evaluate({ dataset, task, scorers, experimentName, metadata, concurrency, repetitions })` with the same semantics as Python.
- Annotation queues: `client.annotationQueues.*`, the same methods in camelCase.

## Raw OpenTelemetry (no SDK)

Documented recipe for any language:

```bash
OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=https://cetra.acme.com/v1/traces
OTEL_EXPORTER_OTLP_TRACES_HEADERS="Authorization=Bearer%20sk-cetra-…"
OTEL_EXPORTER_OTLP_TRACES_PROTOCOL=http/protobuf
```

plus any GenAI / OpenInference / OpenLLMetry instrumentation, and the attribute reference for `session.id`, `user.id`, `cetra.tags`, `cetra.metadata.*`, `cetra.environment`.

## Testing

- Unit tests per SDK, against local mock HTTP servers.
- **Conformance fixtures (D-F-9).** Each SDK scenario has a case `fixtures/otlp/cetra/sdk-<scenario>/` whose `input.json` is the canonical OTLP both SDKs must emit and whose `expected.json` is the normalized result. Both SDK test suites run the scenario and compare their canonicalized export with `input.json`; the Rust golden test normalizes the same `input.json` (02 § Testing).
- `just e2e` runs both SDKs against a real `cetra serve`: each sends one traced function and one score, then reads them back through the API (D-G-20).

### Canonical form

`fixtures/otlp/cetra/sdk-<scenario>/input.json` holds the **canonical OTLP** of one scenario. A test converts what the SDK exported into canonical form and compares it, as parsed JSON, with `input.json`.

Canonical form of an `ExportTraceServiceRequest`:
1. **Ids.** Spans are ordered by creation: the tests use a sequential id generator, so sorting by the original span id gives creation order. Trace ids and span ids are then **remapped by rank of first appearance** in that order: the k-th distinct trace id becomes `"%032x" % k`, the k-th span becomes `"%016x" % k` (k from 1). `parentSpanId` uses the same mapping and is omitted for roots (and when the parent is not among the exported spans).
2. **Times.** Span `n` (1-based creation index) gets `startTimeUnixNano = 1767225590000000000 + n·1 000 000` and `endTimeUnixNano = 1767225590000000000 + (1000 − n)·1 000 000`, as decimal strings (2025-12-31T23:59:50Z plus milliseconds). Every event of span `n` gets `timeUnixNano` = that span's end.
3. **Shape.** The whole document is exactly `{"resourceSpans": [{"resource": {"attributes": [...]}, "scopeSpans": [{"scope": {"name": "cetra", "version": "0.0.0"}, "spans": [...]}]}]}` with nothing else at any level (no `schemaUrl`, no dropped counts). `resource.attributes` keep only `service.name` (the tests set `OTEL_SERVICE_NAME=conformance`) and `telemetry.distro.name`; the scope version is replaced by `"0.0.0"`.
4. **Span fields kept:** `traceId`, `spanId`, `parentSpanId` (non-roots), `name`, `kind` (integer; our spans are `1`, INTERNAL), `startTimeUnixNano`, `endTimeUnixNano`, `attributes`, `events` (omitted when empty), `status` (dropped when `code` is absent or 0; `message` dropped when empty or absent; so `{"code": 1}` ok, `{"code": 2, "message": …}` error). Everything else (`flags`, `traceState`, dropped counts, `links` when empty, `schemaUrl`) is removed.
5. **Attributes** (span, event, resource) are sorted by key. `AnyValue`s use the OTLP/JSON encoding: `stringValue`, `boolValue`, `intValue` as a decimal **string** (convert numbers), `doubleValue` as a number, `arrayValue: {"values": [...]}`.
6. **Exception events:** name `exception`; attributes reduced to `exception.message` and `exception.type`. The scenarios raise an error class named `ScenarioError` in both languages.
7. **Spans** are listed in creation order.

The canonicalizer is test code in each SDK; it is described here so both produce the same thing.

### Scenarios

Every scenario runs with `api_key="sk-cetra-test"`, `base_url="http://127.0.0.1:9"` and no environment/release unless the row says otherwise, through the SDK's real pipeline with the inner OTLP exporter replaced by an in-memory one, then `flush()`. The TypeScript calls are spelled out under the table.

| Case `sdk-…` | Calls | Spans (creation order) |
|---|---|---|
| `observe-tool` | `@observe(kind="tool", name="search_docs") def search_docs(query: str, limit: int = 2) -> list[str]` returning `["doc-1", "doc-2"]`, called `search_docs("pricing")`. TS: `observe(({ query, limit = 2 }) => …, { kind: "tool", name: "search_docs" })` called with `{ query: "pricing", limit: 2 }`. | 1 `search_docs`: kind `tool`; input `{"query":"pricing","limit":2}` json; output `["doc-1","doc-2"]` json; status unset |
| `observe-nested` | `@observe(name="answer") def answer(question)` calls `@observe(kind="retriever", name="retrieve") def retrieve(question)` returning `[{"id": "d1"}]`, then returns `"It is 42."`; called with `"why?"` | 1 `answer`: kind `chain`, input `{"question":"why?"}` json, output `It is 42.` text. 2 `retrieve` (parent 1): kind `retriever`, input `{"question":"why?"}` json, output `[{"id":"d1"}]` json |
| `observe-error` | `@observe(name="fails") def fails(x)` raises `ScenarioError("boom")`; called with `1` | 1 `fails`: kind `chain`, input `{"x":1}` json, no output, status `{"code":2,"message":"ScenarioError: boom"}`, one `exception` event (`exception.message = "boom"`, `exception.type = "ScenarioError"`) |
| `generator-text` | `@observe(name="stream") def stream(prompt)` yields `"Hel"`, `"lo"`; called with `"hi"` and fully consumed | 1 `stream`: input `{"prompt":"hi"}` json, output `Hello` text, status unset |
| `generator-json` | `@observe(name="numbers") def numbers()` yields `{"n": 1}`, `{"n": 2}`; fully consumed | 1 `numbers`: input `{}` json, output `[{"n":1},{"n":2}]` json |
| `span-manual` | `with span("rerank", kind="reranker", input=["a", "b"]) as s: s.set_output(["b", "a"]); s.set_metadata(model="bge")` | 1 `rerank`: kind `reranker`, input `["a","b"]` json, output `["b","a"]` json, `cetra.metadata.model = "bge"` |
| `llm-span` | `with llm_span("chat", provider="openai", model="gpt-4o-mini", input_messages=[{"role": "system", "content": "Be brief."}, {"role": "user", "content": "hi"}], params={"temperature": 0.2}) as s: s.set_output_messages([{"role": "assistant", "content": "hello", "finish_reason": "stop"}]); s.set_response_model("gpt-4o-mini-2024-07-18"); s.set_usage(input_tokens=12, output_tokens=3)` | 1 `chat`: kind `llm`, `gen_ai.operation.name = "chat"`, `gen_ai.provider.name = "openai"`, `gen_ai.request.model`, `gen_ai.request.temperature = 0.2` (double), `gen_ai.response.model`, `gen_ai.input.messages`, `gen_ai.output.messages`, `gen_ai.usage.input_tokens = 12`, `gen_ai.usage.output_tokens = 3` |
| `context` | `init(…, environment="staging", release="1.2.3")`; `with context(session_id="chat-42", user_id="u-17", tags=["beta"], metadata={"plan": "pro", "seats": 3}):` call `@observe(name="turn") def turn()` which calls `@observe(name="lookup") def lookup()`; both return `None` | 1 `turn` and 2 `lookup` (parent 1), each with `cetra.session.id`, `cetra.user.id`, `cetra.tags = ["beta"]`, `cetra.metadata.plan = "pro"`, `cetra.metadata.seats = 3` (int), `cetra.environment`, `cetra.release`; input `{}` json; output `null` json |
| `capture-off` | `init(…, capture_content=False)`; `@observe(kind="tool", name="lookup") def lookup(query)` returns `"x"`; called with `"q"` | 1 `lookup`: only `cetra.span.kind = "tool"` |
| `mask` | `init(…, mask=redact)` where `redact` replaces every string equal to `"alice@example.com"` (recursively in dicts/lists) with `"[redacted]"`; `@observe(name="notify") def notify(email)` returns `"sent to alice@example.com"`; called with `"alice@example.com"` | 1 `notify`: input `{"email":"[redacted]"}` json, output `sent to alice@example.com` text (the mask replaces whole equal strings only) |
| `media-bytes` | `@observe(name="upload") def upload(data: bytes)` returns `"ok"`; called with the 70-byte PNG below | 1 `upload`: input `{"data":"data:application/octet-stream;base64,<b64>"}` json, output `ok` text. `case.json` sets `settings.media_min_bytes = 1` so the server extracts it (as `application/octet-stream`: the SDK declares that type and the server sniffs only when none is declared) |

The PNG (70 bytes, 1×1 pixel, SHA-256 `497790947d4666760ce38f3c00e852c71fdb66cae849bae8e9ede352719e1581`), base64: `iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==`.

**TypeScript calls.** Python records `{}` as the input of a zero-argument function and `null` as the output of a function returning `None`; TypeScript records no input for zero arguments and no output for `undefined`. The TypeScript scenarios therefore pass one object argument and return `null` where Python returns `None`, so both languages emit identical spans. Each TS test states this in a comment. The calls, with `observe` options matching the Python row:

| Case | TypeScript |
|---|---|
| `observe-tool` | `observe(({ query, limit = 2 }: { query: string; limit?: number }) => ["doc-1", "doc-2"], { kind: "tool", name: "search_docs" })({ query: "pricing", limit: 2 })` |
| `observe-nested` | `retrieve = observe(({ question }) => [{ id: "d1" }], { kind: "retriever", name: "retrieve" })`; `answer = observe(({ question }) => { retrieve({ question }); return "It is 42."; }, { name: "answer" })`; `answer({ question: "why?" })` |
| `observe-error` | `observe(({ x }) => { throw new ScenarioError("boom"); }, { name: "fails" })({ x: 1 })` inside `expect(...).toThrow` |
| `generator-text` | `observe(function* ({ prompt }) { yield "Hel"; yield "lo"; }, { name: "stream" })({ prompt: "hi" })`, consumed with `[...gen]` |
| `generator-json` | `observe(function* (_: Record<string, never>) { yield { n: 1 }; yield { n: 2 }; }, { name: "numbers" })({})`, consumed |
| `span-manual` | `withSpan("rerank", { kind: "reranker", input: ["a", "b"] }, (s) => { s.setOutput(["b", "a"]); s.setMetadata({ model: "bge" }); })` |
| `llm-span` | `withLlmSpan("chat", { provider: "openai", model: "gpt-4o-mini", inputMessages: [{ role: "system", content: "Be brief." }, { role: "user", content: "hi" }], params: { temperature: 0.2 } }, (s) => { s.setOutputMessages([{ role: "assistant", content: "hello", finish_reason: "stop" }]); s.setResponseModel("gpt-4o-mini-2024-07-18"); s.setUsage({ inputTokens: 12, outputTokens: 3 }); })` |
| `context` | `init` options `environment: "staging", release: "1.2.3"`; `lookup = observe((_: Record<string, never>) => null, { name: "lookup" })`; `turn = observe((_: Record<string, never>) => { lookup({}); return null; }, { name: "turn" })`; `withContext({ sessionId: "chat-42", userId: "u-17", tags: ["beta"], metadata: { plan: "pro", seats: 3 } }, () => turn({}))` |
| `capture-off` | `init` option `captureContent: false`; `observe(({ query }) => "x", { kind: "tool", name: "lookup" })({ query: "q" })` |
| `mask` | `init` option `mask: redact` where `redact` returns a deep copy with every string equal to `"alice@example.com"` replaced by `"[redacted]"` (arrays and plain objects recursed); `observe(({ email }) => "sent to alice@example.com", { name: "notify" })({ email: "alice@example.com" })` |
| `media-bytes` | `observe(({ data }: { data: Uint8Array }) => "ok", { name: "upload" })({ data: <the PNG bytes> })` |

Note for `observe-tool`: the TS input is the argument object as passed, so the test passes `limit: 2` explicitly (TS cannot see destructuring defaults).
