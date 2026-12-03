<!-- Generated from website/src/content/docs/docs/platform/troubleshooting-and-support.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Troubleshooting & support

Diagnose missing traces, HTTP error codes, health checks, and slow queries, collect redacted debug bundles, and report bugs or security issues.

Start with the symptom below to isolate whether an issue sits in your SDK, network/proxy layer, credentials, or server storage.

## Symptom-first checklist

### Traces are not showing up

1. **Short-lived process exited before flushing:** SDKs batch spans asynchronously. Always call `cetra.flush()` (Python) or `await flush()` (TypeScript) before a script, worker, or serverless invocation exits.
2. **Wrong target URL:** both SDKs default `CETRA_BASE_URL` to `http://localhost:8080`. On cetra Cloud, export your organization's regional cell URL (for example `https://eu1.cetra.sh` or `https://us1.cetra.sh`).
3. **Disabled or sampled out:** verify `CETRA_ENABLED` is not `false` and `CETRA_SAMPLE_RATE` is `1.0` during debugging.
4. **Wrong key or scope:** confirm `CETRA_API_KEY` starts with `sk-cetra-`, includes the `ingest` scope, and belongs to the project open in the UI.
5. **Hidden by default UI exclusions:** if you ran an SDK experiment (traces carrying `metadata['cetra.experiment_id']`) or are looking for `cetra-eval` / `cetra-playground` / `cetra-assistant` spans, toggle **Evaluation traces** or **Experiment traces** in the Traces toolbar **Include** menu.
6. **Dropped by `export_filter` with global provider:** when `use_global_provider=True`, cetra's default export filter drops non-LLM spans unless they carry `cetra.*`, `gen_ai.*`, `llm.*`, `openinference.*`, `ai.*`, or another recognized LLM attribute.

### Missing cost or unexpected token numbers

- **Costs show `—` (`cost_source = "none"`):** check the span header's `model` and `provider`. Built-in pricing uses exact model names (dated snapshots or custom fine-tunes need a [custom model price](https://cetra.sh/docs/tracing/cost-and-tokens/#custom-model-prices)), and a span naming a self-hosted provider like `vllm` will not inherit OpenAI's public rates. Use **Settings → Models → Which price applies?** to test resolution.
- **Historical costs did not change after editing prices:** costs are computed once at ingest and never retroactively rewritten.

### Slow queries or query errors

- **Narrow the time window first:** SQL and search queries scan daily partitions — adding a tighter time range avoids scanning weeks of history.
- **Filter DSL vs. SQL:** subqueries, regex (`regexp_like`), JSON arrows (`->`), and `CASE` belong in the [SQL console](https://cetra.sh/docs/tracing/sql-analytics/), not the Filter DSL. Conversely, `score('name')` and `has_score('name')` belong in the Filter DSL — join the `scores` view in SQL.
- **Memory limit hit (`422 query_too_large`):** raise `storage.query.max_memory` (default `2GiB`) or narrow `GROUP BY` cardinality / time range.

### Locked out by a broken SSO provider (self-hosted)

Instance admins are exempt from org SSO enforcement and can always sign in with a password at `/login?password=1`. To disable a broken org SSO provider directly from the server host:

```bash
cetra admin org-sso disable <ORG_SLUG>
```

A running `cetra serve` process picks up the change within 60 seconds.

## Common HTTP error codes

All API errors return RFC 7807 `application/problem+json` (`{ type, title, status, code, detail?, errors? }`):

| Status | `code` | What caused it & how to fix |
|---|---|---|
| **400** | `bad_request`, `invalid_filter`, `query_failed` | Malformed request, Filter DSL/SQL syntax error (check `errors[].position`), or runtime SQL error (for example division by zero). |
| **401** | `unauthorized` | Missing, expired, or revoked `sk-cetra-…`, `pk-cetra-…`, `pat-cetra-…`, or session cookie. |
| **402** | `quota_exceeded` | Monthly Cloud billable unit cap reached (`Retry-After` gives seconds until `00:00 UTC` on the 1st of next month; gRPC returns `RESOURCE_EXHAUSTED`). Upgrade or raise spend cap. |
| **403** | `forbidden`, `sso_required`, `email_not_verified`, `plan_limit`, `plan_required` | Insufficient role or key scope (`forbidden`); org enforces SSO (`sso_required`); account email not yet verified (`email_not_verified`); plan count limit (`plan_limit`); feature requires a higher plan or licence (`plan_required`). |
| **409** | `conflict`, `scim_managed` | Duplicate name/slug, stale version, deleting a referenced evaluator/connection/price, `PUT /api/v1/admin/license` when `license_key` or `CETRA_LICENSE_KEY` is configured, or editing a SCIM-managed user (`scim_managed`). |
| **413** | `payload_too_large` | Exceeded route body limit (OTLP HTTP default `ingest.max_request_bytes = 10MiB`, 50,000 spans/request; gRPC default `32MiB`; SQL body `256KiB`). |
| **422** | `query_timeout`, `query_too_large`, `too_many_traces`, `too_many_items` | Query timed out (`60s` SQL / `30s` reads) or hit memory cap; filter deletion > 100,000 traces; annotation queue > 100,000 items. |
| **429** | `rate_limited` | Per-user / per-IP limit on login, feedback (`10/s`), connection/evaluator test (`10/m`), MCP (`60/m`), Assistant (`20/m`), or SCIM (`600/m`). *(OTLP ingest never returns `429`.)* |
| **503** | `busy`, `restore_mode` | Server overload (query admission wait exceeded, ingest in-flight > `256MiB`, free disk < `storage.min_free_bytes`, or `/readyz` failing; carries `Retry-After: 1`) or write/outbound feature called in `restore_mode`. |

## Diagnostics, logs, and health endpoints (self-hosted)

### Checking server health

- **`GET /healthz`** (on `:8080`, unauthenticated): liveness probe. Returns `200 {"status":"ok"}`, or `503` **only** on sticky storage failures requiring a restart (low disk and unreachable S3 do not fail `/healthz` so orchestrators do not enter restart loops).
- **`GET /readyz`** (on `:8080`, unauthenticated): readiness probe checking `meta.db`, sticky storage health, free disk above `storage.min_free_bytes` (default `2GiB`), and object-store reachability (cached 10 s). Run `cetra health [--url <URL>]` as a container healthcheck.
- **`GET /metrics`** (separate listener on `CETRA_METRICS_ADDR`, off by default, unauthenticated): Prometheus metrics — bind to loopback or a private network interface (conventionally port `9464`).

### Increasing log verbosity

Control log filtering with **`CETRA_LOG`** (cetra does **not** read `RUST_LOG`; `CETRA_LOG__LEVEL` and `CETRA_LOG__FORMAT`=`pretty|json` are also supported):

```bash
CETRA_LOG=cetra_server=debug,cetra_storage=info cetra serve
```

### Collecting a debug bundle for bug reports

Run `cetra debug-bundle` on the server host to produce a single redacted JSON file (`cetra-debug-<timestamp>.json`, mode `0600`, up to 8 MiB; use `--output -` for stdout):

```bash
cetra debug-bundle --config /etc/cetra/cetra.toml
```

- **Works running or stopped:** talks to a running server over `<data_dir>/admin.sock` to grab uptime, `/readyz` status, catalog counts, storage stats, and up to 2,000 recent log lines — or inspects `meta.db`/`catalog.db`/WAL headers read-only when stopped. It still writes a bundle if your config file fails to parse, and contacts no network.
- **Privacy scrubbing:** every string passes through the scrubber, replacing URL credentials, cetra keys (`sk-cetra-`, `pk-cetra-`, `pat-cetra-`), secrets, and email addresses with `<redacted>`. It never includes trace prompts, completions, or attribute values. Still review the file before posting it publicly.

## Getting support and reporting issues

- **Bug reports & feature requests:** open an issue on [github.com/cetra-ai/cetra/issues](https://github.com/cetra-ai/cetra/issues) and attach your `cetra version` output plus a reviewed `cetra debug-bundle` if self-hosting.
- **cetra Cloud status:** check [status.cetra.sh](https://status.cetra.sh) for live incidents and maintenance windows.
- **Paid & licence support:** email `hello@cetra.sh` (Pro includes priority support; Teams add-on includes a shared Slack or Teams channel; self-hosted enterprise licences include email support with a reply within 2 business days).

**Caution:** **Security vulnerabilities:** do **not** open a public GitHub issue for security bugs. Report vulnerabilities privately to **`security@cetra.sh`** or through [GitHub Security Advisories](https://github.com/cetra-ai/cetra/security/advisories/new).

## Frequently asked questions

**Can I switch between cetra Cloud and self-hosted without changing my app code?**
Yes. Both run the exact same binary, OTLP endpoints, and SDKs — update `CETRA_BASE_URL` and `CETRA_API_KEY` and your instrumentation works unchanged.

**Does cetra phone home when self-hosted?**
Licensing verification is 100% offline with zero network calls. Optional anonymous telemetry can be disabled completely with `CETRA_TELEMETRY=off`, and cetra never fetches external media URLs or remote model price catalogs at runtime.

**Why does my SQL query include evaluation or experiment traces that I do not see in Traces?**
List views, dashboards, and alerts automatically hide reserved environments (`cetra-eval`, `cetra-playground`, `cetra-assistant`) and experiment traces (`metadata['cetra.experiment_id'] IS NOT NULL`). SQL applies no hidden filters so analytical queries always see the full dataset unless you filter in `WHERE`.
