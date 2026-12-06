<!-- Generated from website/src/content/docs/docs/tracing/metadata-tags-releases.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Metadata, tags & releases

Label traces and spans with environments, releases, tags, and structured metadata to filter, compare deployments, and slice dashboards.

cetra provides four indexed dimensions for slicing production traffic, comparing deployments, and attributing spend:

| Dimension | Typical use | Where to set it |
|---|---|---|
| **Environment** | `production`, `staging`, `development` | `init()` or `CETRA_ENVIRONMENT` |
| **Release** | Semver (`v2.4.1`) or git SHA | `init()` or `CETRA_RELEASE` (Python also checks `GIT_COMMIT`, `SOURCE_VERSION`) |
| **Tags** | Feature flags, routing paths (`rag-v2`, `vip`) | Per request via `context()` / `withContext()` |
| **Metadata** | Customer ID, index name, `user.*` fields | Per request via `context()` or per span via `set_metadata()` |

## Setting environment, release, tags, and metadata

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

- **Nesting & roll-up:** nested `tags` union together; nested `metadata` shallow-merges (inner wins). On a trace, `tags` is the union across all spans, and `metadata` starts from the root span and fills missing keys from child spans.
- **With `@observe` / `observe()`:** wrap the function call in `cetra.context()` / `withContext()` to attach tags or metadata.
- **Masking:** metadata values pass through your `mask` callback and are still kept when `capture_content=False`. Keys must match `^[A-Za-z0-9_.-]+$`.

**Caution:** Avoid naming your environments `cetra-eval`, `cetra-playground`, or `cetra-assistant`. Those names are reserved for internal runs (SDKs reject them; raw OTLP rewrites them to `*-external`).

## Filtering and querying

Use all four fields in the **Filters** rail, dashboard breakdowns, Filter DSL, or SQL (`traces` and `spans`):

```sql
environment = 'production'
  AND release = '2026.12.03'
  AND tags @> ['rag-v2']
  AND metadata['customer'] = 'acme'
```

<details>
<summary>Plain OpenTelemetry & framework attribute aliases</summary>

When sending spans without a cetra SDK, cetra recognizes these attributes in precedence order:

- **`environment`:** `cetra.environment` (span), `deployment.environment.name` (resource), `deployment.environment` (resource), `langfuse.environment`
- **`release`:** `cetra.release` (span), `service.version` (resource), `langfuse.release`, `lmnr.span.release`
- **`tags`:** `cetra.tags`, `tag.tags`, `ai.telemetry.metadata.tags`, `langfuse.trace.tags`, `lmnr.association.properties.tags`
- **`metadata`:** `cetra.metadata.<key>`, JSON `metadata`, `ai.telemetry.metadata.<key>`, `ai.settings.context.<key>`, `traceloop.association.properties.<key>`, `langfuse.trace.metadata.<key>`, `lmnr.association.properties.metadata.<key>`

</details>

## Next steps

- [Search, filters & saved views](https://cetra.sh/docs/tracing/search-and-filters/): combine these fields into shareable saved views.
- [Dashboards](https://cetra.sh/docs/tracing/dashboards/): slice error rate, latency, and spend by `environment`, `release`, or `metadata['key']`.
- [Sessions & users](https://cetra.sh/docs/tracing/sessions-and-users/): use `user.*` metadata keys to enrich end-user profiles.
