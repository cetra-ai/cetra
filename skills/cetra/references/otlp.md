<!-- Generated from website/src/content/docs/docs/reference/otlp.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# OTLP endpoint

OTLP endpoints, supported encodings, request limits and status codes for sending OpenTelemetry spans to cetra.

cetra ingests spans over OTLP (OpenTelemetry Protocol) from the cetra SDKs or any standard OpenTelemetry exporter.

## Endpoints

| Transport | Endpoint | Encodings |
|---|---|---|
| OTLP/HTTP | `POST /v1/traces` on the main port (default `8080`, or `https://eu1.cetra.sh` on cetra Cloud) and on port `4318` | `application/x-protobuf`, `application/json`; `Content-Encoding`: `gzip`, `zstd`, `deflate`, or none |
| OTLP/gRPC | `opentelemetry.proto.collector.trace.v1.TraceService/Export` on port `4317` | protobuf; `gzip` |

Port `4318` exposes only the OTLP routes and `/v1/agent-context`, for exporters configured with the standard OpenTelemetry HTTP port.

OTLP/JSON follows the OpenTelemetry specification strictly: `lowerCamelCase` field names, hex trace and span IDs, integer enum values, and 64-bit integers as decimal strings or numbers. Requests using enum names or base64 IDs return `400`.

## Authentication

Pass a project API key with the `ingest` scope as a bearer token. The key identifies the project, so no project header is needed.

```bash
# cetra Cloud: https://eu1.cetra.sh; self-hosted: http://localhost:8080
export OTEL_EXPORTER_OTLP_ENDPOINT="<CETRA_URL>"
export OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer%20<API_KEY>"
```

## Limits

| Limit | Default | When exceeded |
|---|---|---|
| HTTP request body, compressed and decompressed (`ingest.max_request_bytes`) | 10 MiB | `413` |
| gRPC message (`ingest.max_grpc_message_bytes`) | 32 MiB | gRPC `OUT_OF_RANGE` |
| Spans per request (`ingest.max_spans_per_request`) | 50,000 | `413` / gRPC `INVALID_ARGUMENT` |
| Single attribute value (`ingest.max_attribute_bytes`) | 8 MiB | Truncated and recorded in `truncated` |
| Total in-flight request bytes (`ingest.max_inflight_bytes`) | 256 MiB | `503` with `Retry-After: 1` |
| OTLP request body, no bytes received (HTTP and gRPC) | 30 s | `408` / gRPC `DEADLINE_EXCEEDED` |
| OTLP request body, received in full (HTTP and gRPC) | 5 min | `408` / gRPC `DEADLINE_EXCEEDED` |
| HTTP request headers (idle keep-alive included) | 620 s | Connection closed |

The OTLP/HTTP ports speak HTTP/1.1; use gRPC on 4317 for HTTP/2.

The limits named by a setting (`ingest.*`) can be changed in [Configure](https://cetra.sh/docs/self-hosting/configure/); the timeouts are fixed.

## Responses

| Status | Meaning |
|---|---|
| `200` | Accepted spans are durable on disk. Body is an OTLP `ExportTraceServiceResponse` in the request's encoding. |
| `400` | Malformed request body. |
| `401` | Missing or invalid API key. |
| `402` | Organization monthly units cap reached. Do not retry; `Retry-After` gives seconds until reset. |
| `403` | Credential lacks the `ingest` scope. |
| `408` | The request body stopped arriving. Retry. |
| `413` | Request exceeds a limit above. |
| `415` | Unsupported `Content-Type` or `Content-Encoding`. |
| `503` | Server overloaded, out of disk space, or shutting down. Retry after `Retry-After`. |

HTTP error responses use `application/problem+json` (see [REST API errors](https://cetra.sh/docs/reference/api/overview/#errors)). gRPC maps errors to `UNAUTHENTICATED`, `PERMISSION_DENIED`, `INVALID_ARGUMENT`, `RESOURCE_EXHAUSTED` (units cap), `DEADLINE_EXCEEDED` (body stopped arriving), and `UNAVAILABLE` (overload). When the units cap is reached, cetra SDKs pause exports until the reset time.

## Partial success

Individual spans are rejected while valid spans in the same batch are accepted when:

- `trace_id` or `span_id` is missing, wrong length, or all zeros;
- start or end time overflows signed 64-bit nanoseconds;
- start time is before `2000-01-01`, older than project retention, or more than 24 hours in the future.

The response is `200` with `partial_success.rejected_spans` and a summary `error_message` (for example `rejected 3 spans: invalid_span_id ×2, start_time_out_of_range ×1`) containing no request payload values.

Recoverable defects are repaired instead of rejected: an invalid or all-zero `parent_span_id` becomes a root span, and an `end_time` earlier than `start_time` is clamped to `start_time` with a normalization warning.

## Logs and metrics

`POST /v1/logs` and `POST /v1/metrics` (and their gRPC equivalents) are accepted with the same auth and limits and discarded. cetra stores spans only. Configure OpenTelemetry GenAI instrumentations to emit prompt and completion content on spans rather than log events.
