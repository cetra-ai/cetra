"""MLflow GenAI (3.x) benchmark adapter."""

from __future__ import annotations

import functools
import re
import time
import urllib.parse
from collections.abc import Callable
from datetime import datetime
from pathlib import Path
from typing import Any

from target import Target

from adapters.base import (
    ApiResult,
    DockerComposeAdapter,
    EndpointRunners,
    IngestConfig,
    http_json,
    utc_window_24h,
)


def mlflow_trace_id(trace_id: str) -> str:
    """Normalize a 32-hex OTLP trace_id or existing `tr-...` ID into MLflow's `tr-<hex>` form."""
    stripped = trace_id.strip()
    return stripped if stripped.startswith("tr-") else f"tr-{stripped}"


def strip_mlflow_trace_prefix(trace_id: str) -> str:
    """Strip MLflow's `tr-` prefix so trace_ids match 32-hex OTLP trace IDs."""
    return trace_id.removeprefix("tr-")


def escape_mlflow_like(term: str) -> str:
    """Escape `%`, `_`, `\\`, and `'` for MLflow SQL-like ILIKE filters."""
    return term.replace("\\", "\\\\").replace("%", "\\%").replace("_", "\\_").replace("'", "''")


def _mlflow_timeseries_1h(ad: MlflowAdapter, timeout: float = 60.0) -> ApiResult:
    from_ms, to_ms = ad._window_ms()
    url = f"http://{ad.target.host}:{ad.PORT}/api/3.0/mlflow/traces/metrics"
    body: dict[str, Any] = {
        "experiment_ids": [ad.EXPERIMENT_ID],
        "view_type": "TRACES",
        "metric_name": "latency",
        "aggregations": [
            {"aggregation_type": "AVG"},
            {"aggregation_type": "PERCENTILE", "percentile_value": 95},
        ],
        "time_interval_seconds": 3600,
        "start_time_ms": from_ms,
        "end_time_ms": to_ms,
    }
    st, ms, data, err = http_json("POST", url, body=body, timeout=timeout)
    pts = data.get("data_points", []) if (st == 200 and isinstance(data, dict)) else []
    return ApiResult(st, ms, len(pts) if isinstance(pts, list) else 0, [], err)


def _mlflow_deep_pagination(ad: MlflowAdapter, pages: int = 10, limit: int = 50) -> dict[str, Any]:
    filter_expr = ad._window_filter()
    page_token: str | None = None
    page_ms: list[float] = []
    page_items: list[int] = []
    for _ in range(pages):
        st, ms, data, err = ad._search_traces_raw(
            filter_expr, limit=limit, page_token=page_token, timeout_secs=60.0
        )
        if st != 200 or not isinstance(data, dict):
            return {"status": st, "error": err, "pages_done": len(page_ms)}
        traces = data.get("traces", [])
        page_ms.append(round(ms, 2))
        page_items.append(len(traces) if isinstance(traces, list) else 0)
        next_tok = data.get("next_page_token")
        page_token = str(next_tok) if next_tok else None
        if not page_token:
            break
    return {
        "status": 200,
        "pages": len(page_ms),
        "p1_ms": page_ms[0] if page_ms else None,
        "p5_ms": page_ms[4] if len(page_ms) >= 5 else None,
        "p10_ms": page_ms[9] if len(page_ms) >= 10 else None,
        "total_ms": round(sum(page_ms), 2),
        "items_per_page": page_items,
    }


class MlflowAdapter(DockerComposeAdapter):
    name = "mlflow"
    documented_min_hardware = "2-4 GiB RAM (FastAPI server + PostgreSQL 17)"
    service_name = "mlflow"
    EXPERIMENT_ID = "0"
    PORT = 5000

    def __init__(
        self,
        target: Target,
        repo_root: Path,
        profile: str = "default",
        *,
        cpus: float | None = None,
        memory: str | None = None,
    ) -> None:
        super().__init__(target, repo_root, profile, cpus=cpus, memory=memory)
        self.compose_dir = repo_root / "tools" / "bench" / "platform" / "setups" / "mlflow"
        self.project_name = "cetra-bench-mlflow"

    def ingest_config(self) -> IngestConfig:
        return IngestConfig(
            endpoint=f"http://{self.target.host}:{self.PORT}/v1/traces",
            headers=[f"x-mlflow-experiment-id: {self.EXPERIMENT_ID}"],
        )

    def wait_ready(self, timeout_secs: float = 180.0) -> float:
        t0 = time.perf_counter()
        deadline = t0 + timeout_secs
        while time.perf_counter() < deadline:
            res = self.list_traces(limit=1)
            if res.status == 200:
                return (time.perf_counter() - t0) * 1000.0
            time.sleep(0.5)
        raise RuntimeError(f"mlflow did not become ready within {timeout_secs}s")

    def _window_ms(self) -> tuple[int, int]:
        from_ts, to_ts = utc_window_24h(self._window_end)
        from_ms = int(datetime.fromisoformat(from_ts).timestamp() * 1000)
        to_ms = int(datetime.fromisoformat(to_ts).timestamp() * 1000)
        return from_ms, to_ms

    def _window_filter(self, *extra: str) -> str:
        from_ms, to_ms = self._window_ms()
        clauses = [f"trace.timestamp_ms >= {from_ms}"]
        if self._window_end is not None and not self._window_include_live_tail:
            clauses.append(f"trace.timestamp_ms <= {to_ms}")
        clauses.extend(extra)
        return " AND ".join(clauses)

    def _search_traces_raw(
        self,
        filter_expr: str,
        *,
        limit: int = 50,
        page_token: str | None = None,
        timeout_secs: float = 60.0,
    ) -> tuple[int, float, Any, str | None]:
        url = f"http://{self.target.host}:{self.PORT}/api/3.0/mlflow/traces/search"
        body: dict[str, Any] = {
            "locations": [
                {
                    "type": "MLFLOW_EXPERIMENT",
                    "mlflow_experiment": {"experiment_id": self.EXPERIMENT_ID},
                }
            ],
            "filter": filter_expr,
            "max_results": limit,
            "order_by": ["timestamp_ms DESC"],
        }
        if page_token is not None:
            body["page_token"] = page_token
        return http_json("POST", url, body=body, timeout=timeout_secs)

    def _search_traces_result(
        self,
        filter_expr: str,
        *,
        limit: int = 50,
        timeout_secs: float = 60.0,
        meta: dict[str, Any] | None = None,
    ) -> ApiResult:
        status, ms, data, err = self._search_traces_raw(
            filter_expr, limit=limit, timeout_secs=timeout_secs
        )
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err, meta)
        traces = data.get("traces", [])
        if not isinstance(traces, list):
            traces = []
        trace_ids = [
            strip_mlflow_trace_prefix(str(t["trace_id"]))
            for t in traces
            if isinstance(t, dict) and t.get("trace_id")
        ]
        return ApiResult(status, ms, len(traces), trace_ids, err, meta)

    def list_traces(self, *, name_filter: str | None = None, limit: int = 50) -> ApiResult:
        if name_filter is not None:
            escaped_name = name_filter.replace("'", "''")
            filter_expr = self._window_filter(f"span.name = '{escaped_name}'")
        else:
            filter_expr = self._window_filter()
        return self._search_traces_result(filter_expr, limit=limit)

    def get_trace(self, trace_id: str) -> ApiResult:
        tid = mlflow_trace_id(trace_id)
        url = (
            f"http://{self.target.host}:{self.PORT}/api/3.0/mlflow/traces/get"
            f"?{urllib.parse.urlencode({'trace_id': tid})}"
        )
        status, ms, data, err = http_json("GET", url)
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err)
        trace_obj = data.get("trace", {})
        spans = trace_obj.get("spans", []) if isinstance(trace_obj, dict) else []
        if not isinstance(spans, list):
            spans = []
        return ApiResult(status, ms, len(spans), [strip_mlflow_trace_prefix(tid)])

    def analytics_by_model(self, *, timeout_secs: float = 60.0) -> ApiResult:
        from_ms, to_ms = self._window_ms()
        url = f"http://{self.target.host}:{self.PORT}/api/3.0/mlflow/traces/metrics"
        body: dict[str, Any] = {
            "experiment_ids": [self.EXPERIMENT_ID],
            "view_type": "SPANS",
            "metric_name": "span_count",
            "aggregations": [{"aggregation_type": "COUNT"}],
            "dimensions": ["span_model_name"],
            "start_time_ms": from_ms,
            "end_time_ms": to_ms,
        }
        status, ms, data, err = http_json("POST", url, body=body, timeout=timeout_secs)
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err, {"grouped_by_model": True})
        pts = data.get("data_points", [])
        if not isinstance(pts, list):
            pts = []
        rows: list[dict[str, Any]] = []
        for p in pts:
            if not isinstance(p, dict):
                continue
            dims = p.get("dimensions", {})
            model = dims.get("span_model_name") if isinstance(dims, dict) else None
            if model:
                values = p.get("values", {})
                rows.append(
                    {
                        "model": str(model),
                        "values": values if isinstance(values, dict) else {},
                    }
                )
        rows.sort(key=lambda r: float(r["values"].get("COUNT", 0.0)), reverse=True)
        return ApiResult(
            status,
            ms,
            len(rows),
            [],
            None,
            {"grouped_by_model": True, "rows": rows[:10]},
        )

    def search_spans(self, term: str, *, limit: int = 50, timeout_secs: float = 120.0) -> ApiResult:
        filter_expr = self._window_filter(f"span.content ILIKE '%{escape_mlflow_like(term)}%'")
        return self._search_traces_result(
            filter_expr,
            limit=limit,
            timeout_secs=timeout_secs,
            meta={"term": term, "limit": limit, "unit": "traces"},
        )

    def extended_endpoint_runners(self, top_model: str, trace_ids: list[str]) -> EndpointRunners:
        ep_fns: dict[str, Callable[[], ApiResult]] = {
            "trace_search_photosynthesis": functools.partial(
                self.search_spans, "photosynthesis", limit=50, timeout_secs=120.0
            ),
            "dashboard_timeseries_1h": functools.partial(_mlflow_timeseries_1h, self),
            "dashboard_by_model": functools.partial(self.analytics_by_model, timeout_secs=60.0),
            "filter_errors": lambda: self._search_traces_result(
                self._window_filter("span.status = 'ERROR'"),
                limit=50,
                timeout_secs=60.0,
            ),
            "filter_model": lambda: self._search_traces_result(
                self._window_filter(
                    f"span.attributes.`gen_ai.request.model` RLIKE '^{re.escape(top_model)}$'"
                ),
                limit=50,
                timeout_secs=60.0,
            ),
            "filter_high_latency_2s": lambda: self._search_traces_result(
                self._window_filter("trace.execution_time_ms > 2000"),
                limit=50,
                timeout_secs=60.0,
            ),
            "filter_user_u42": lambda: self._search_traces_result(
                self._window_filter("span.attributes.`enduser.id` RLIKE '^u-42$'"),
                limit=50,
                timeout_secs=60.0,
            ),
            "list_traces_unfiltered": functools.partial(self.list_traces, limit=50),
            "trace_detail_30_spans": functools.partial(self.get_trace, trace_ids[0]),
        }
        return ep_fns, functools.partial(_mlflow_deep_pagination, self, pages=10, limit=50)

    def settle_compaction(
        self, *, timeout_secs: float = 1500.0, poll_interval_secs: float = 30.0
    ) -> dict[str, Any]:
        """Run PostgreSQL CHECKPOINT + VACUUM ANALYZE and verify stable disk size."""
        t0 = time.perf_counter()
        cid = self._compose(["ps", "-q", "db"], check=False).strip().splitlines()
        checkpoint_info: dict[str, Any] = {"status": "skipped"}
        if cid:
            chk = self.target.run(
                [
                    *self.target.docker_prefix(),
                    "exec",
                    cid[0].strip(),
                    "psql",
                    "-U",
                    "postgres",
                    "-d",
                    "postgres",
                    "-c",
                    "CHECKPOINT;",
                    "-c",
                    "VACUUM ANALYZE;",
                ],
                check=False,
            )
            if chk.returncode == 0:
                checkpoint_info = {"status": "ok", "output": chk.stdout.strip()[:200]}
            else:
                checkpoint_info = {
                    "status": "error",
                    "error": (chk.stderr or chk.stdout).strip()[:200],
                }

        timeline: list[dict[str, Any]] = []
        prev_disk = -1
        settled = False
        step = min(poll_interval_secs, 15.0)
        last_disk = 0
        while True:
            elapsed = time.perf_counter() - t0
            last_disk = self.disk_bytes()
            timeline.append({"elapsed_secs": round(elapsed, 1), "disk_bytes": last_disk})
            if prev_disk > 0 and abs(last_disk - prev_disk) / max(prev_disk, 1) < 0.01:
                settled = True
                break
            if elapsed >= timeout_secs:
                break
            prev_disk = last_disk
            if timeout_secs <= 0:
                break
            time.sleep(min(step, max(timeout_secs - elapsed, 0.0)))

        return {
            "settled": settled,
            "elapsed_secs": round(time.perf_counter() - t0, 1),
            "disk_bytes": last_disk,
            "disk_breakdown_bytes": self.disk_breakdown_bytes(),
            "checkpoint": checkpoint_info,
            "timeline": timeline,
        }

    def footprint(self) -> dict[str, object]:
        images = self._compose_images()
        total_size = sum(int(img.get("Size", 0)) for img in images)
        return {
            "services": 2,
            "containers": 2,
            "image_bytes": total_size,
            "image_mib": round(total_size / (1024**2), 1),
            "documented_min_hardware": self.documented_min_hardware,
        }

    def version_info(self) -> dict[str, object]:
        return {
            "tool": "mlflow",
            "compose_file": str(self.compose_dir / "docker-compose.yml"),
            "images": self._compose_images(),
        }
