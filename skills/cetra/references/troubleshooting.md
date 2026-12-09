<!-- Generated from website/src/content/docs/docs/platform/troubleshooting-and-support.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Troubleshooting & support

Diagnose missing traces, missing costs, HTTP error codes, health checks, and slow queries, collect redacted debug bundles, and report bugs or security issues.

## Common issues

### Traces are not showing up

1. **Process exited before flushing:** call `cetra.flush()` (Python) or `await flush()` (TypeScript) before scripts, workers, or serverless functions exit.
2. **Wrong URL:** Cloud keys (`sk-cetra-<cell>-…`) route to `https://<cell>.cetra.sh` automatically. Self-hosted keys default to `http://localhost:8080`; set `CETRA_BASE_URL` to override the target URL.
3. **Key or flags:** confirm `CETRA_API_KEY` starts with `sk-cetra-` with `ingest` scope for the right project, `CETRA_ENABLED` isn't `false`, and `CETRA_SAMPLE_RATE=1.0`.
4. **Hidden by default filters:** evaluation (`cetra-eval`), Playground (`cetra-playground`), Assistant (`cetra-assistant`), and experiment traces are hidden unless toggled in the **Include** menu.
5. **Dropped by global provider filter:** with `use_global_provider=True`, non-LLM spans are dropped by default unless they carry recognized LLM/GenAI attributes or a custom `export_filter`.

### Missing cost or unexpected queries

- **Costs show a dash:** built-in pricing uses exact model names (add a [custom model price](https://cetra.sh/docs/tracing/cost-and-tokens/#custom-model-prices) for fine-tunes, new snapshots, or self-hosted providers like `vllm`), and costs are computed once at ingest (never retroactively). Test resolution in **Settings → Models → Which price applies?**.
- **Slow queries / `422 query_too_large`:** narrow the time window first (scans daily partitions), or raise `storage.query.max_memory` (default `2GiB`). Note that `score('name')` is Filter-DSL only (`JOIN scores` in SQL), while SQL includes all environments unless filtered in `WHERE`.
- **Locked out by broken org SSO (self-hosted):** instance admins can always sign in with a password at `/login?password=1`, or run `cetra admin org-sso disable <ORG_SLUG>` on the host (applied within 60 s).

## Common HTTP error codes

| Status | `code` | Cause & fix |
|---|---|---|
| **400** | `bad_request`, `invalid_filter`, `query_failed` | Malformed request or Filter/SQL error (check `errors[].position`). |
| **401** | `unauthorized` | Missing, expired, or revoked key, PAT, or session. |
| **402** | `quota_exceeded` | Monthly Cloud unit cap reached (`Retry-After` gives seconds until next UTC month; gRPC returns `RESOURCE_EXHAUSTED`). |
| **403** | `forbidden`, `sso_required`, `plan_limit`, `plan_required` | Insufficient role/scope, org SSO enforced, or feature/limit needs a higher plan or licence. |
| **409** | `conflict`, `scim_managed` | Duplicate name/slug, referenced resource still in use, or editing a SCIM-managed user. |
| **413** | `payload_too_large` | Body cap exceeded (`ingest.max_request_bytes` default `10MiB`, gRPC `32MiB`, SQL `256KiB`). |
| **422** | `query_timeout`, `query_too_large`, `too_many_traces` | Query timed out (`60s` SQL / `30s` reads), exceeded memory cap, or filter delete > 100k traces. |
| **429** | `rate_limited` | Per-user/IP limit on login, feedback, MCP, Assistant, or SCIM (OTLP ingest never returns `429`). |
| **503** | `busy`, `restore_mode` | Server overloaded / low free disk (`Retry-After: 1`), or write called in `restore_mode`. |

## Self-hosted diagnostics

- **Health checks:** `GET /healthz` (liveness; `503` only on sticky storage failure), `GET /readyz` (readiness: `meta.db`, free disk, S3), or run `cetra health`. Optional Prometheus metrics on `CETRA_METRICS_ADDR` (off by default).
- **Debug logs:** set `CETRA_LOG` (cetra does **not** read `RUST_LOG`):
  ```bash
  CETRA_LOG=cetra_server=debug,cetra_storage=info cetra serve
  ```
- **Debug bundle:** collect a single redacted JSON diagnostic file (works whether `cetra serve` is running or stopped; strips secrets, keys, emails, and never includes trace payloads):
  ```bash
  cetra debug-bundle --config /etc/cetra/cetra.toml
  ```
  The Docker image and the Helm chart run with a read-only root file system, so write the bundle to standard output (`--output -`) and save it on your machine:
  ```bash
  docker compose exec -T cetra cetra debug-bundle --output - > cetra-debug.json
  kubectl exec statefulset/cetra -- cetra debug-bundle --output - > cetra-debug.json
  ```

## Getting support

- **Bugs & feature requests:** [github.com/cetra-ai/cetra/issues](https://github.com/cetra-ai/cetra/issues) (include `cetra version` and a reviewed `cetra debug-bundle` if self-hosting).
- **Cloud status:** [status.cetra.sh](https://status.cetra.sh) · **Paid / licence support:** `hello@cetra.sh`.

**Caution:** **Security vulnerabilities:** do **not** open a public GitHub issue. Report privately to **`security@cetra.sh`** or via [GitHub Security Advisories](https://github.com/cetra-ai/cetra/security/advisories/new).
