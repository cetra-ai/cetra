---
title: "Monitoring"
description: "Check cetra's health, scrape its Prometheus metrics, export its logs and traces over OTLP and set up alerts."
---

cetra has two health endpoints on the HTTP port (8080), and an optional Prometheus endpoint on its
own port. cetra can also export its own logs and traces to an OTLP endpoint when you configure one. All three are
described here.

## Health endpoints

| Endpoint | Answers 200 when | Use it for |
|---|---|---|
| `/healthz` | the process is alive and no storage failure that only a restart clears is set | liveness |
| `/readyz` | every readiness check passes (see below) | readiness |

Both answer 503 with a `busy` problem when they fail. The detail names the failed checks and never a
key, a path or an error text. `/healthz` never does I/O, so it stays fast.

**`/healthz` (liveness).** It fails only on the sticky storage failures: `spans WAL`, `scores WAL`,
`spans flush`, `scores flush`, `object fsync` and `catalog`. Each of them stays set until the process
restarts, so the detail reads `restart needed: <checks>`. A restart is the remedy: the WAL is replayed
and the catalog reconnects. A writer panic shows as both the WAL and the flush failure.
Under Kubernetes a failing `/healthz` restarts the pod. Under Docker, the `cetra health` healthcheck
reads `/readyz`, not `/healthz`, so a failing liveness check does not restart a container by itself.

**Exit on a fatal failure.** cetra also exits on these failures, and when one of its four listeners
(HTTP, OTLP/HTTP, OTLP/gRPC or metrics) stops. It shuts down as it does on SIGTERM and exits with code 1,
and the error on stderr names the failed component. Something must start cetra again. Compose's
`restart: unless-stopped` does that, as does systemd's `Restart=on-failure`. Kubernetes restarts the
pod in either case. A stopped listener shows only in the exit, not in `/healthz`.

**`/readyz` (readiness).** The checks run in this order. Each failure adds its name to the detail:

| Check | Fails when |
|---|---|
| `meta.db` | the metadata database does not answer |
| `spans WAL`, `scores WAL` | a WAL write failed (sticky) |
| `spans flush`, `scores flush` | a flush task panicked, or a writer panic left the memtable half-updated (sticky) |
| `object fsync` | a local object fsync failed (sticky) |
| `catalog` | a catalog commit failed with an I/O error (sticky) |
| `free disk` | free space is below `storage.min_free_bytes`, so ingestion is refused |
| `object store` | the object store did not answer a probe within 2 s, and the result is cached 10 s |

The object-store check reads a marker object, `_probe/readyz`, in the bucket: it sends a HEAD and, if
that fails, a PUT of an empty object. The marker is written on the first check. It needs no permission
beyond the server's own.

A readiness failure does not restart anything. What it does depends on where cetra runs:

- **Kubernetes.** A full disk or an unreachable bucket takes the pod out of the Service until it
  recovers. With the single replica, the UI is then unreachable through the Service. Free space with
  `kubectl exec` or a bigger volume, and alert on `cetra_storage_disk_free_bytes` before the disk
  fills (see the examples below).
- **Docker and compose.** The container shows `unhealthy` and keeps running.

A healthy server with restore mode on also shows `"restore_mode": true` in its `/readyz` answer (see
[Backup and restore](/docs/self-hosting/backup/#restore-mode-restore-drills)).

## Prometheus metrics

Metrics are off by default. Turn them on with `metrics_addr` (TOML), `CETRA_METRICS_ADDR`, or the
Helm chart's `metrics.enabled`:

```bash
# The environment, for example in cetra.env or a container
CETRA_METRICS_ADDR=127.0.0.1:9464
```

- The endpoint is a separate listener, `GET /metrics`, in OpenMetrics text. Anything else answers 404.
  If the encoding fails, it answers 500 with an empty body.
- **It has no authentication.** Bind it to a private address (`127.0.0.1`, a private network, or a
  cluster-internal address) and never to a public interface. It must differ from the HTTP, OTLP/HTTP
  and gRPC addresses.
- **Docker.** The image exposes port 9464, which is used only when `CETRA_METRICS_ADDR` is set:

  ```bash
  docker run ... -e CETRA_METRICS_ADDR=0.0.0.0:9464 -p 127.0.0.1:9464:9464 ghcr.io/cetra-ai/cetra:<version>
  ```

- **docker-compose.** Set `CETRA_METRICS_ADDR=0.0.0.0:9464` in `cetra.env`. The compose file publishes
  no metrics port by default: add one, bound to `127.0.0.1`, in a `compose.override.yaml`.
- **Helm.** `metrics.enabled: true` sets `CETRA_METRICS_ADDR=0.0.0.0:9464`, adds a `metrics` container
  port, and adds the scrape annotations `prometheus.io/scrape`, `prometheus.io/port` (9464) and
  `prometheus.io/path` (`/metrics`) to the pod. The chart creates no Service port and no
  `ServiceMonitor`: Prometheus scrapes the pod (for example through pod discovery, or
  `kubectl port-forward` for a quick look).

**The label rule.** Labels take values from fixed sets in the code only (a route template, a method,
a status class, a table, an outcome, a channel kind). No metric carries an org, project, user, API key,
email address, model, URL, host or evaluator name, so per-tenant numbers stay in the usage API.

Counter names end in `_total`. Durations are histograms in seconds.

### The metrics

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `cetra_build_info` | gauge (always 1) | `version` | the server's version |
| `cetra_restore_mode` | gauge | | 1 when the server runs in restore mode |
| `cetra_http_requests_total` | counter | `route`, `method`, `status` (`2xx`…`5xx`) | responses sent, by route template; `route="other"` for unmatched paths and the UI assets |
| `cetra_http_request_duration_seconds` | histogram | `route`, `method` | request duration; the query endpoints' latency is their route here |
| `cetra_ingest_requests_total` | counter | `protocol` (`otlp_http`, `otlp_grpc`), `outcome` (`ok`, `invalid`, `unauthorized`, `too_large`, `rate_limited`, `quota`, `unavailable`, `disk_full`) | OTLP ingest requests and their outcome |
| `cetra_ingest_spans_total` | counter | `protocol` | spans accepted by OTLP ingest |
| `cetra_ingest_bytes_total` | counter | `protocol` | body bytes of accepted OTLP requests |
| `cetra_storage_memtable_bytes` | gauge | | accounted bytes of the memtables |
| `cetra_storage_memtable_hard_limit_bytes` | gauge | | the memtable hard limit; ingestion stops at it |
| `cetra_storage_failed` | gauge (0/1) | `check` (`spans_wal`, `scores_wal`, `spans_flush`, `scores_flush`, `objects_sync`, `catalog`) | a sticky storage failure is set (a restart clears it) |
| `cetra_storage_disk_free_bytes` | gauge | | least free bytes of the data directory and the local object root, at the last measurement |
| `cetra_storage_disk_min_free_bytes` | gauge | | the free-space floor below which ingestion is refused |
| `cetra_storage_wal_bytes` | gauge | `table` (`spans`, `scores`) | WAL segment bytes on disk |
| `cetra_storage_flushes_total` | counter | `table`, `outcome` (`ok`, `failed`) | memtable flushes |
| `cetra_storage_flush_seconds_total` | counter | `table` | wall time of committed flushes; divide the rate by the flush rate for the mean |
| `cetra_storage_compactions_total` | counter | `outcome` (`ok`, `failed`, `deferred`, `conflict`) | compaction jobs |
| `cetra_storage_compaction_bytes_written_total` | counter | | Parquet bytes written by committed compactions |
| `cetra_storage_gc_objects_deleted_total` | counter | | obsolete data files and staged objects (including staged media uploads); media blobs collected by media GC are not counted |
| `cetra_storage_read_cache_hits_total`, `cetra_storage_read_cache_misses_total` | counter | | S3 read cache blocks served from disk or fetched; stay at 0 in local mode |
| `cetra_storage_read_cache_bytes` | gauge | | bytes of the read cache on disk |
| `cetra_eval_jobs` | gauge | `status` (`queued`, `running`) | evaluation jobs in `meta.db`, refreshed at most every 10 s |
| `cetra_eval_jobs_finished_total` | counter | `outcome` (`done`, `failed`, `skipped`) | evaluation jobs that reached a final status |
| `cetra_eval_run_duration_seconds` | histogram | `kind` (`llm_judge`, `webhook`, `check`) | duration of one evaluator run |
| `cetra_alert_evaluations_total` | counter | `outcome` (`ok`, `failed`) | alert rules evaluated in each pass |
| `cetra_alert_deliveries_total` | counter | `channel` (`email`, `webhook`, `slack`), `outcome` (`sent`, `failed`) | alert delivery attempts |
| `cetra_emails_total` | counter | `outcome` (`sent`, `failed`, `refused`) | emails by the mailer; `refused` is restore mode |
| `cetra_task_restarts_total` | counter | `task` | a background loop restarted after a panic. `task` is one of `prune`, `session_purge`, `last_used`, `deletions`, `retention`, `usage`, `usage_prune`, `notices`, `org_sso`, `org_sso_recheck`, `org_sso_saml_refresh`, `audit_purge`, `audit_stream`, `assistant_expiry`, `agent_context_sweep`, `alert_evaluation`, `alert_delivery`, `alert_history_prune`, `eval_dispatcher`, `eval_janitor`, `eval_prune`, `eval_flusher`, `eval_sweeper`, `eval_backfills`, `issue_workers`, `issue_refits`, `eval_budget`, `compaction`, `gc` or `disk_monitor`. The storage tasks (`compaction`, `gc`, `disk_monitor`) have their series from the first scrape, at 0. The others appear after their first restart. |
| `process_resident_memory_bytes`, `process_open_fds`, `process_start_time_seconds` | gauge | | the server process (Linux; no `cetra_` prefix) |

Two things to know when reading them:

- HTTP metrics count only the final response of a request (2xx to 5xx).
- HTTP ingest answers 401 and 403 are counted in `cetra_http_requests_total`, not in
  `cetra_ingest_requests_total`. The `unauthorized` ingest outcome is for gRPC.

## Export logs over OTLP

cetra can send its own log events (warnings and errors by default) to an OTLP/HTTP endpoint you
choose: Sentry, Grafana Cloud, an OpenTelemetry Collector, or any backend that accepts OTLP logs
over HTTP. It is off until you set `self_monitoring.otlp_endpoint`.

```toml
[self_monitoring]
otlp_endpoint = "https://otlp.example.com/otlp"   # cetra posts to <endpoint>/v1/logs
otlp_headers = "authorization=Bearer <token>"     # a secret; name=value pairs, comma-separated
level = "warn"                                    # which events are exported
resource = "deployment.environment=prod"          # extra resource attributes
```

The environment form of each key is `CETRA_SELF_MONITORING__` followed by the key in upper case,
for example `CETRA_SELF_MONITORING__OTLP_ENDPOINT`. Every key is in the
[configuration reference](/docs/self-hosting/configuration-reference/#self_monitoring).

- **What is sent.** One OTLP log record per event that passes `level`: the message, the event's
  fields, its level, its target (as the scope name) and its event name (`event <file>:<line>`
  of cetra's source). The resource holds `service.name = "cetra"`,
  `service.version`, `service.instance.id` (new at each start), `host.arch`, `os.type`, and the
  attributes of `resource`, which replace cetra's own on the same key. The records carry what the
  server's stdout carries, and stdout never carries prompts, completions, attribute values,
  secrets, API keys or email addresses. `rmcp` events are capped at `warn`, as for stdout.
- **How.** Protobuf, gzip-compressed, `POST <otlp_endpoint>/v1/logs`, batched every second, with
  the headers of `otlp_headers`. Redirects are not followed; a request times out after 10 s. A
  failed export prints one warning on stdout at most once a minute and is not retried.
- **Panics** also appear as an ERROR event `panic` with the code location. The panic message
  stays on stderr only.
- **At shutdown**, cetra flushes what is queued for at most 2 s, also when it fails to start (the
  start-up error is exported as `cetra serve failed`).
- **Restore mode** does not stop the export: it goes to your own endpoint.
- **No `OTEL_*` variable is read.** Variables such as `OTEL_EXPORTER_OTLP_HEADERS` set for other
  programs on the host change nothing.
- **Another cetra instance is not a destination for these logs**: cetra drops the OTLP logs it
  receives. Send them to a logs backend, or through a Collector.

### Sentry

In Sentry, open your project's settings, then **Client Keys (DSN)**. The DSN looks like
`https://<public key>@o<org id>.ingest.<region>sentry.io/<project id>`; organizations in the EU
have `ingest.de.sentry.io`. Use its parts:

```bash
CETRA_SELF_MONITORING__OTLP_ENDPOINT=https://o<org id>.ingest.de.sentry.io/api/<project id>/integration/otlp
CETRA_SELF_MONITORING__OTLP_HEADERS="x-sentry-auth=sentry sentry_key=<public key>"
```

The records should arrive as Sentry logs (check in your project).

### Grafana Cloud

In your Grafana Cloud stack, open **Connections**, then **OpenTelemetry (OTLP)**. It shows the OTLP
endpoint of your stack's region and generates a token. The header is `Authorization: Basic` with
the base64 of `<instance id>:<token>`; the `%20` form that Grafana's snippet shows works too:

```bash
CETRA_SELF_MONITORING__OTLP_ENDPOINT=https://otlp-gateway-<region>.grafana.net/otlp
CETRA_SELF_MONITORING__OTLP_HEADERS="Authorization=Basic%20<base64 of instance id:token>"
```

### OpenTelemetry Collector

Point cetra at the Collector's OTLP/HTTP receiver (port 4318) and let the Collector add
authentication, filter or forward to several backends:

```bash
CETRA_SELF_MONITORING__OTLP_ENDPOINT=http://otel-collector:4318
```

```yaml
receivers:
  otlp:
    protocols:
      http:
        endpoint: 0.0.0.0:4318
exporters:
  debug: {}
service:
  pipelines:
    logs:
      receivers: [otlp]
      exporters: [debug]
    traces:
      receivers: [otlp]
      exporters: [debug]
```

Replace the `debug` exporter with your backend's. The endpoint may be a private address:
self-monitoring is operator configuration and skips the private-network egress guard.

## Export traces over OTLP

With `self_monitoring.otlp_endpoint` set, cetra also sends spans of its own work to
`<otlp_endpoint>/v1/traces`: HTTP requests, OTLP ingest, SQL console and MCP queries, and
background work. A traces backend then shows where time goes and which requests fail. The
request is the same as for logs: protobuf, gzip-compressed, the headers of `otlp_headers`,
batched every second.

```toml
[self_monitoring]
otlp_endpoint = "https://otlp.example.com/otlp"
traces = true              # the default
trace_sample_ratio = 0.1   # the default: about one trace in ten
```

- **Sampling.** Each root span (an HTTP request, a gRPC export, a background job) is kept
  with the probability `trace_sample_ratio`, and its child spans follow it, so a kept trace
  is whole. `1.0` keeps every trace; `0.0` keeps none.
- **Errors.** A span is marked failed when an error event is logged inside it, and an HTTP
  request span also when the response is a 5xx. The events inside a span that pass
  `self_monitoring.level` are recorded on it with their fields, as in the log records.
- **What a span carries.** Ids, counts and fixed values only: never a URL, a query string, a
  request body, SQL text, a name or an email address. The route is the route template, such as
  `/api/v1/projects/{project}/traces`. Spans of the libraries cetra uses are not exported.
- **Incoming `traceparent` headers are ignored.** A request always starts a new trace: a
  caller cannot attach cetra's spans to its own trace.
- **The health probes** `/healthz` and `/readyz`, and the UI's usage beacon `POST /api/v1/analytics/events`, get no span.
- **No `OTEL_*` variable is read**, as for logs.
- **Another cetra instance** can receive these traces: it stores OTLP traces (not logs).
  Point it at a different instance. An instance that receives its own export creates one
  more trace for each export batch it receives, at the same ratio.

### The spans

| Span | Covers | Attributes |
|---|---|---|
| `http.request` | One HTTP request, up to the response head | `http.request.method`, `http.route` (template), `http.response.status_code` |
| `otlp.export` | One OTLP **trace** export, over HTTP (inside `http.request`) or gRPC. OTLP logs and metrics, which cetra drops, get no `otlp.export` span (over HTTP, only their `http.request`) | `protocol`, `project_id`, `spans`, `rejected`, `bytes`, `outcome` |
| `query` | One SQL console query (`kind` `sql` or `sql_export`) or MCP tool call (`kind` `mcp`) | `kind`, `project_id`, `tool`, `rows`, `outcome` |
| `eval.job` | One evaluation job | `job_id`, `project_id`, `evaluator_id`, `kind`, `outcome` |
| `alerts.evaluate` | One alert rule's evaluation | `rule_id`, `project_id`, `outcome` |
| `alerts.deliver` | One alert delivery attempt | `delivery_id`, `channel_id`, `kind`, `attempt`, `outcome` |
| `deletion.apply` | One step of one deletion request | `deletion_id`, `kind`, `outcome` |
| `retention.pass` | The hourly retention pass | `projects`, `files`, `failures`, `outcome` |
| `issues.candidate` | One issue-detection candidate | `candidate_id`, `source_id`, `outcome` |
| `backup` | One online backup | `mode`, `objects`, `bytes`, `outcome` |
| `storage.flush` | One flush of the write-ahead log to Parquet files | `table`, `partitions`, `files`, `bytes`, `outcome` |
| `storage.compaction` | One compaction job | `table`, `project_id`, `kind`, `files`, `bytes`, `outcome` |
| `storage.gc` | One garbage collection pass, every 10 minutes | `files`, `bytes`, `outcome` |

`outcome` is `ok` or a fixed word for what went wrong, such as `invalid`, `timeout` or
`write_failed`. For `eval.job` and `issues.candidate` it says whether the run's result
was saved: `recorded` (the job or candidate finished, as done, failed or skipped, and its
result is in the database), `record_failed` (the result could not be saved; the job is
retried later) or `panicked`. The evaluation's own result is in the UI, not on the span.
With `self_monitoring.level = "info"`, each `http.request` span also carries the request
line as an event.

## Alert examples

These are examples for Prometheus or Alertmanager. Tune the thresholds to your load.

```promql
# Storage failure: a restart is needed (cetra_storage_failed is 1 for the failed check)
cetra_storage_failed == 1

# Free disk is below twice the ingestion floor: act before ingestion stops
cetra_storage_disk_free_bytes < 2 * cetra_storage_disk_min_free_bytes

# Flushes are failing
rate(cetra_storage_flushes_total{outcome="failed"}[10m]) > 0

# A background loop panicked and was restarted
increase(cetra_task_restarts_total[15m]) > 0

# The evaluation queue is backing up
cetra_eval_jobs{status="queued"} > 1000

# More than 5 % of requests end in a server error
sum(rate(cetra_http_requests_total{status="5xx"}[5m])) / sum(rate(cetra_http_requests_total[5m])) > 0.05
```

Alert on `/healthz` and `/readyz` from outside too, with the probes of your platform or any HTTP
checker. A `/readyz` failure does not show in these metrics: `cetra_storage_disk_free_bytes` covers the
disk, and a bucket outage shows as failed flushes.
