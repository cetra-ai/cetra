<!-- Generated from website/src/content/docs/docs/reference/typescript/index.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# TypeScript SDK

Install and configure the cetra TypeScript SDK on Node, Bun, Deno and edge runtimes, and navigate its reference pages.

The TypeScript SDK (`@cetra-ai/sdk`, MIT, ESM only) is a thin layer over OpenTelemetry that runs on Node 22.12+, Bun, Deno, and edge runtimes using one `fetch`-based transport. Spans export as OTLP/HTTP protobuf to `<baseUrl>/v1/traces`, and scores/feedback post over REST.

- [Tracing](https://cetra.sh/docs/reference/typescript/tracing/): `observe`, `withSpan` and `withLlmSpan`.
- [Context](https://cetra.sh/docs/reference/typescript/context/): sessions, users, tags, metadata, prompt linking and W3C baggage.
- [Scores, datasets and experiments](https://cetra.sh/docs/reference/typescript/scores-datasets-experiments/): `score`, `Client`, `evaluate` and prompts.
- [OpenTelemetry](https://cetra.sh/docs/reference/typescript/opentelemetry/): OpenAI/Anthropic/LangChain helpers, Vercel AI SDK, existing OTel setups and masking.
- [Runtimes](https://cetra.sh/docs/reference/typescript/runtimes/): Cloudflare Workers, serverless, browser feedback and known limits.
- [API](https://cetra.sh/docs/reference/typescript/api/): every export across all entry points.

## Install

```sh
npm install @cetra-ai/sdk
# or: pnpm add @cetra-ai/sdk
```

Auto-instrumentation helpers rely on optional OpenInference peer packages:

| Helper subpath | Optional peer package |
|---|---|
| `@cetra-ai/sdk/openai` | `@arizeai/openinference-instrumentation-openai` |
| `@cetra-ai/sdk/anthropic` | `@arizeai/openinference-instrumentation-anthropic` |
| `@cetra-ai/sdk/langchain` | `@arizeai/openinference-instrumentation-langchain` |
| `aiTelemetry()` (Vercel AI SDK) | `ai` (no OpenInference peer needed) |

```sh
npm install @arizeai/openinference-instrumentation-openai openai
```

## Initialize

Call `init()` once at startup. For a full walkthrough, see the [quickstart](https://cetra.sh/docs/get-started/quickstart/).

```ts
import { flush, init, observe } from "@cetra-ai/sdk";

init({ apiKey: process.env.CETRA_API_KEY });
const searchDocs = observe(({ query }: { query: string }) => `results for ${query}`, {
  kind: "tool",
  name: "search_docs",
});
searchDocs({ query: "pricing" });
await flush();
```

Without an API key (neither `apiKey` nor `CETRA_API_KEY`), `init()` logs one warning and runs disabled. Set `CETRA_ENABLED=false` to silence the warning. Any subsequent `init()` call in the same process logs one warning and is ignored.

## Configuration

Precedence is explicit option → environment variable → default (`baseUrl` resolves `https://<cell>.cetra.sh` when `apiKey` is a Cloud `sk-cetra-<cell>-…` key, else `http://localhost:8080`). Env values are trimmed and empty strings count as unset.

| Option | Env | Default |
|---|---|---|
| `apiKey` | `CETRA_API_KEY` | unset (logs one warning, SDK disabled) |
| `baseUrl` | `CETRA_BASE_URL` | `https://<cell>.cetra.sh` from Cloud `apiKey`, else `http://localhost:8080` |
| `environment` | `CETRA_ENVIRONMENT` | unset |
| `release` | `CETRA_RELEASE` | unset (falls back to `GIT_COMMIT`, then `SOURCE_VERSION`) |
| `captureContent` | `CETRA_CAPTURE_CONTENT` | `true` |
| `sampleRate` | `CETRA_SAMPLE_RATE` | `1` (trace-ID ratio sampler) |
| `useGlobalProvider` | — | `false` |
| `instrument` | — | `[]` |
| `mask` | — | none |
| `exportFilter` | — | none |
| `enabled` | `CETRA_ENABLED` | `true` (no-op mode when `false`) |

Validation rules:

- `apiKey` must start with `sk-cetra-`.
- `baseUrl` must be an absolute `http`/`https` URL without query or fragment (path prefixes are supported; trailing slashes are stripped).
- `environment` cannot be a reserved name: `cetra-eval`, `cetra-playground`, or `cetra-assistant`.
- `OTEL_SERVICE_NAME` sets the resource `service.name`.
- Invalid values throw `ConfigError` naming the option, never its value.

## What is never logged

SDK logs and warnings never contain payload content (prompts, completions, attribute values), API keys, or email addresses. They record only IDs, sizes, and counts. API keys are excluded from errors and serialized config.

## User agent

Requests send `User-Agent: cetra-sdk-js/<version>` across trace exports, score writes, prompt fetches, and `Client` calls. Firewalls and proxies can allowlist this value. The browser `feedback()` helper uses the browser's own user agent.
