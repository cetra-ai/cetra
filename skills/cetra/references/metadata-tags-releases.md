<!-- Generated from website/src/content/docs/docs/tracing/metadata-tags-releases.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Metadata, tags & releases

Label traces and spans with environments, releases, tags, and structured metadata so you can filter, compare deployments, and slice dashboards.

Once traffic grows beyond a single prototype, you need to tell staging from production, spot whether yesterday's deployment raised error rates, and isolate a single customer or feature flag. cetra separates this context into four first-class dimensions so each one is fast to filter and group:

| Dimension | Cardinality | Typical use | Where to set it |
|---|---|---|---|
| **Environment** | Low (2–5 values) | `production`, `staging`, `development` | Once at `init()` or `CETRA_ENVIRONMENT` |
| **Release** | Per deployment | Semver tag (`v2.4.1`) or git SHA | Once at `init()` or `CETRA_RELEASE` |
| **Tags** | Low–medium set of strings | Feature flags, routing paths, batch IDs (`rag-v2`, `vip`) | Per request via `context()` / `withContext()` |
| **Metadata** | Arbitrary key-value pairs | Customer ID, index name, document count, `user.*` fields | Per request via `context()` or per span via `span()` / `set_metadata()` |

## Setting environment and release

Configure `environment` and `release` once at startup — either in `init()` or through environment variables (`CETRA_ENVIRONMENT` and `CETRA_RELEASE`). cetra stamps `cetra.environment` and `cetra.release` onto every span created by the process.

Explicit `init()` arguments always override environment variables. Note one small difference between SDKs: the Python SDK also falls back to `GIT_COMMIT` and `SOURCE_VERSION` if neither `release` nor `CETRA_RELEASE` is set, whereas the TypeScript SDK reads `CETRA_RELEASE` only.

**Caution:** Three environment names are reserved by cetra for internal runs: `cetra-eval`, `cetra-playground`, and `cetra-assistant`. The SDKs reject them at startup (`ConfigError`), and the server rewrites them to `*-external` if sent over raw OTLP. Avoid naming your own environments with the `cetra-` prefix.

## Attaching tags and metadata

Use `cetra.context()` (Python) or `withContext()` (TypeScript) to attach `tags` and `metadata` to every span inside a request or workflow, and use `span()` / `set_metadata()` (`withSpan()` / `setMetadata()` in TypeScript) for metadata that belongs to one specific step.

**Python**

```python
import cetra

cetra.init(environment="production", release="2026.12.03")

with cetra.context(
    tags=["support", "rag-v2"],
    metadata={"customer": "acme", "region": "eu-west"},
):
    with cetra.span("retrieve_docs", kind="retriever", input="export traces") as span:
        span.set_metadata(index="docs-en", top_k=5)
        span.set_output(["export-csv.md", "sql-api.md"])

cetra.flush()
```

**TypeScript**

```ts
import { flush, init, withContext, withSpan } from "@cetra-ai/sdk";

init({
  apiKey: process.env.CETRA_API_KEY,
  environment: "production",
  release: "2026.12.03",
});

withContext(
  {
    tags: ["support", "rag-v2"],
    metadata: { customer: "acme", region: "eu-west" },
  },
  () => {
    withSpan("retrieve_docs", { kind: "retriever", input: "export traces" }, (span) => {
      span.setMetadata({ index: "docs-en", top_k: 5 });
      span.setOutput(["export-csv.md", "sql-api.md"]);
    });
  },
);

await flush();
```

`@cetra.observe` and `observe()` intentionally stay focused on function wrapping and do not accept `tags` or `metadata` options directly — wrap the call in `cetra.context()` / `withContext()` instead.

### Nesting and merge rules

- **Nested `tags`:** combined as a deduplicated union (outer tags first, inner tags appended).
- **Nested `metadata`:** shallow-merged by key (inner value wins on conflict).
- **Trace-level roll-up:** a trace's `tags` column is the distinct union of tags across all its spans. Its `metadata` map starts from the root span's metadata and fills in any keys present on child spans that the root did not set.
- **Masking:** every metadata value passes through your `mask` callback (if configured) at capture time. Metadata is still recorded when `capture_content` / `captureContent` is `false`.

## Validation and limits

- **Metadata key syntax:** keys must match `^[A-Za-z0-9_.-]+$` in the SDKs; invalid keys are skipped with a debug log (never logged by value).
- **Value serialization:** strings, booleans, finite floats, and safe integers are stored directly. Nested objects and arrays are JSON-serialized up to a depth of 32 (`[cetra: max depth]`) with cycle detection (`[cetra: cycle]`).
- **Size caps:** the SDKs pre-truncate individual serialized metadata values above 1 MiB, and the server enforces `ingest.max_attribute_bytes` (default 8 MiB) on `environment`, `release`, each tag, and every metadata value (keys are never truncated). There is no separate hard cap on tag count or metadata key count beyond OTel's attribute limit (raised to 10,000 by the cetra SDKs).
- **Empty values:** empty strings in `tags` or `metadata` are dropped at ingest.

## Plain OpenTelemetry and framework conventions

When sending spans without a cetra SDK, cetra reads standard resource and span attributes in precedence order:

| Field | Accepted attributes (in precedence order) |
|---|---|
| `environment` | `cetra.environment` (span), `deployment.environment.name` (resource), `deployment.environment` (resource), `langfuse.environment` (span) |
| `release` | `cetra.release` (span), `service.version` (resource), `langfuse.release` (span), `lmnr.span.release` (span) |
| `tags` | `cetra.tags`, `tag.tags` (OpenInference), `ai.telemetry.metadata.tags` (Vercel), `langfuse.trace.tags`, `lmnr.association.properties.tags` |
| `metadata` | `cetra.metadata.<key>`, JSON `metadata` attribute, `ai.telemetry.metadata.<key>`, `ai.settings.context.<key>`, `traceloop.association.properties.<key>`, `langfuse.trace.metadata.<key>`, `lmnr.association.properties.metadata.<key>` (all sources merged; earlier source wins per key) |

## Filtering and querying

All four dimensions are indexed for filtering, dashboard breakdowns, and SQL:

- **In the UI:** `Env` and `Tags` are visible by default on **Traces**; `Release` is available in the column chooser and facet rail; `Metadata` appears in the facet rail and in each span's **Attributes** tab with one-click `+` filtering.
- **In the Filter DSL:**

```sql
environment = 'production'
  AND release = '2026.12.03'
  AND tags @> ['rag-v2']
  AND metadata['customer'] = 'acme'
```

- **In SQL:** query `environment`, `release`, `tags`, and `metadata['key']` on `traces` and `spans` (`sessions` exposes `tags`).

## Next steps

- [Search, filters & saved views](https://cetra.sh/docs/tracing/search-and-filters/) — combine these fields into reusable views and keyboard-driven workflows.
- [Dashboards](https://cetra.sh/docs/tracing/dashboards/) — break down error rate, latency, and cost by `environment`, `release`, or any `metadata['key']`.
- [Sessions & users](https://cetra.sh/docs/tracing/sessions-and-users/) — use `user.*` metadata keys to enrich end-user profiles.
