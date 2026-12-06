"""Langfuse benchmark adapter."""

from __future__ import annotations

import base64
import functools
import json
import time
import urllib.parse
from collections.abc import Callable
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


def _langfuse_trace_search(
    ad: LangfuseAdapter, term: str, limit: int = 50, timeout: float = 45.0
) -> ApiResult:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    filt = [{"type": "string", "column": "input", "operator": "matches", "value": term}]
    params = {
        "isRootObservation": "true",
        "fromStartTime": from_ts,
        "toStartTime": to_ts,
        "limit": str(limit),
        "fields": "core,basic",
        "filter": json.dumps(filt),
    }
    url = (
        f"http://{ad.target.host}:3000/api/public/v2/observations?{urllib.parse.urlencode(params)}"
    )
    st, ms, data, err = http_json(
        "GET", url, headers={"Authorization": ad._auth_header}, timeout=timeout
    )
    items = data.get("data", []) if (st == 200 and isinstance(data, dict)) else []
    return ApiResult(
        st,
        ms,
        len(items) if isinstance(items, list) else 0,
        [],
        err,
        {"note": "v2 root observations input filter"},
    )


def _langfuse_timeseries_1h(ad: LangfuseAdapter, timeout: float = 45.0) -> ApiResult:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    query_obj = {
        "view": "observations",
        "metrics": [
            {"measure": "count", "aggregation": "count"},
            {"measure": "totalCost", "aggregation": "sum"},
            {"measure": "totalTokens", "aggregation": "sum"},
            {"measure": "latency", "aggregation": "p95"},
        ],
        "timeDimension": {"granularity": "hour"},
        "fromTimestamp": from_ts,
        "toTimestamp": to_ts,
    }
    url = (
        f"http://{ad.target.host}:3000/api/public/v2/metrics"
        f"?{urllib.parse.urlencode({'query': json.dumps(query_obj)})}"
    )
    st, ms, data, err = http_json(
        "GET", url, headers={"Authorization": ad._auth_header}, timeout=timeout
    )
    rows = data.get("data", []) if (st == 200 and isinstance(data, dict)) else []
    return ApiResult(st, ms, len(rows) if isinstance(rows, list) else 0, [], err)


def _langfuse_obs_query(
    ad: LangfuseAdapter, extra: dict[str, str], limit: int = 50, timeout: float = 45.0
) -> ApiResult:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    params = {
        "fromStartTime": from_ts,
        "toStartTime": to_ts,
        "limit": str(limit),
        "fields": "core,basic",
    }
    params.update(extra)
    url = (
        f"http://{ad.target.host}:3000/api/public/v2/observations?{urllib.parse.urlencode(params)}"
    )
    st, ms, data, err = http_json(
        "GET", url, headers={"Authorization": ad._auth_header}, timeout=timeout
    )
    items = data.get("data", []) if (st == 200 and isinstance(data, dict)) else []
    return ApiResult(st, ms, len(items) if isinstance(items, list) else 0, [], err)


def _langfuse_deep_pagination(
    ad: LangfuseAdapter, pages: int = 10, limit: int = 50
) -> dict[str, Any]:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    cursor: str | None = None
    page_ms: list[float] = []
    page_items: list[int] = []
    for _ in range(pages):
        params: dict[str, str] = {
            "isRootObservation": "true",
            "fromStartTime": from_ts,
            "toStartTime": to_ts,
            "limit": str(limit),
            "fields": "core,basic",
        }
        if cursor:
            params["cursor"] = cursor
        url = (
            f"http://{ad.target.host}:3000/api/public/v2/observations"
            f"?{urllib.parse.urlencode(params)}"
        )
        st, ms, data, err = http_json(
            "GET", url, headers={"Authorization": ad._auth_header}, timeout=45.0
        )
        if st != 200 or not isinstance(data, dict):
            return {"status": st, "error": err, "pages_done": len(page_ms)}
        items = data.get("data", [])
        page_ms.append(round(ms, 2))
        page_items.append(len(items) if isinstance(items, list) else 0)
        meta = data.get("meta")
        cursor = meta.get("cursor") if isinstance(meta, dict) else None
        if not cursor:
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


class LangfuseAdapter(DockerComposeAdapter):
    name = "langfuse"
    documented_min_hardware = "4+ vCPU, 16 GiB RAM recommended (6-7 containers incl. ClickHouse)"
    PUBLIC_KEY = "pk-lf-bench000000000000000000000000"
    SECRET_KEY = "sk-lf-bench000000000000000000000000"

    def __init__(self, target: Target, repo_root: Path, profile: str = "default") -> None:
        super().__init__(target, repo_root, profile)
        self.compose_dir = repo_root / "tools" / "bench" / "platform" / "setups" / "langfuse"
        self.project_name = "cetra-bench-langfuse"
        token = base64.b64encode(f"{self.PUBLIC_KEY}:{self.SECRET_KEY}".encode()).decode()
        self._auth_header = f"Basic {token}"

    def ingest_config(self) -> IngestConfig:
        return IngestConfig(
            endpoint=f"http://{self.target.host}:3000/api/public/otel/v1/traces",
            headers=[f"Authorization: {self._auth_header}"],
        )

    def wait_ready(self, timeout_secs: float = 240.0) -> float:
        t0 = time.perf_counter()
        deadline = t0 + timeout_secs
        while time.perf_counter() < deadline:
            status, _, _, _ = http_json(
                "GET",
                f"http://{self.target.host}:3000/api/public/health",
                timeout=5.0,
            )
            if status == 200:
                res = self.list_traces(limit=1)
                if res.status == 200:
                    return (time.perf_counter() - t0) * 1000.0
            time.sleep(1.0)
        raise RuntimeError(f"langfuse did not become ready within {timeout_secs}s")

    def list_traces(self, *, name_filter: str | None = None, limit: int = 50) -> ApiResult:
        from_ts, to_ts = utc_window_24h(self._window_end)
        params: dict[str, str] = {
            "isRootObservation": "true",
            "fromStartTime": from_ts,
            "limit": str(limit),
            "fields": "core,basic",
        }
        if self._window_end is not None and not self._window_include_live_tail:
            params["toStartTime"] = to_ts
        if name_filter is not None:
            params["name"] = name_filter
        url = (
            f"http://{self.target.host}:3000/api/public/v2/observations"
            f"?{urllib.parse.urlencode(params)}"
        )
        status, ms, data, err = http_json(
            "GET",
            url,
            headers={"Authorization": self._auth_header},
        )
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err)
        items = data.get("data", [])
        if not isinstance(items, list):
            items = []
        trace_ids = [
            str(it.get("traceId", it.get("id", ""))) for it in items if isinstance(it, dict)
        ]
        return ApiResult(status, ms, len(items), trace_ids)

    def get_trace(self, trace_id: str) -> ApiResult:
        params = {
            "traceId": trace_id,
            "limit": "100",
            "fields": "core,basic,io,usage",
        }
        url = (
            f"http://{self.target.host}:3000/api/public/v2/observations"
            f"?{urllib.parse.urlencode(params)}"
        )
        status, ms, data, err = http_json(
            "GET",
            url,
            headers={"Authorization": self._auth_header},
        )
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err)
        obs = data.get("data", [])
        count = len(obs) if isinstance(obs, list) else 0
        return ApiResult(status, ms, count, [trace_id])

    def analytics_by_model(self, *, timeout_secs: float = 60.0) -> ApiResult:
        from_ts, to_ts = utc_window_24h(self._window_end)
        query_obj: dict[str, Any] = {
            "view": "observations",
            "dimensions": [{"field": "providedModelName"}],
            "metrics": [
                {"measure": "count", "aggregation": "count"},
                {"measure": "totalCost", "aggregation": "sum"},
                {"measure": "totalTokens", "aggregation": "sum"},
                {"measure": "latency", "aggregation": "p95"},
            ],
            "fromTimestamp": from_ts,
            "toTimestamp": to_ts,
        }
        url = (
            f"http://{self.target.host}:3000/api/public/v2/metrics"
            f"?{urllib.parse.urlencode({'query': json.dumps(query_obj)})}"
        )
        status, ms, data, err = http_json(
            "GET",
            url,
            headers={"Authorization": self._auth_header},
            timeout=timeout_secs,
        )
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err, {"grouped_by_model": True})
        rows = data.get("data", [])
        if not isinstance(rows, list):
            rows = []
        return ApiResult(
            status,
            ms,
            len(rows),
            [],
            None,
            {"grouped_by_model": True, "rows": rows[:10]},
        )

    def search_spans(self, term: str, *, limit: int = 50, timeout_secs: float = 120.0) -> ApiResult:
        from_ts, to_ts = utc_window_24h(self._window_end)
        filt = [{"type": "string", "column": "input", "operator": "matches", "value": term}]
        params: dict[str, str] = {
            "fromStartTime": from_ts,
            "limit": str(limit),
            "fields": "core,basic",
            "filter": json.dumps(filt),
        }
        if self._window_end is not None and not self._window_include_live_tail:
            params["toStartTime"] = to_ts
        url = (
            f"http://{self.target.host}:3000/api/public/v2/observations"
            f"?{urllib.parse.urlencode(params)}"
        )
        meta = {
            "endpoint": "/api/public/v2/observations",
            "columns_searched": ["input"],
        }
        status, ms, data, err = http_json(
            "GET",
            url,
            headers={"Authorization": self._auth_header},
            timeout=timeout_secs,
        )
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err, meta)
        items = data.get("data", [])
        if not isinstance(items, list):
            items = []
        trace_ids = [
            str(it.get("traceId", it.get("id", ""))) for it in items if isinstance(it, dict)
        ]
        return ApiResult(status, ms, len(items), trace_ids, None, meta)

    def extended_endpoint_runners(self, top_model: str, trace_ids: list[str]) -> EndpointRunners:
        ep_fns: dict[str, Callable[[], ApiResult]] = {
            "trace_search_photosynthesis": functools.partial(
                _langfuse_trace_search, self, "photosynthesis"
            ),
            "dashboard_timeseries_1h": functools.partial(_langfuse_timeseries_1h, self),
            "dashboard_by_model": functools.partial(self.analytics_by_model, timeout_secs=45.0),
            "filter_errors": functools.partial(_langfuse_obs_query, self, {"level": "ERROR"}),
            "filter_model": functools.partial(
                _langfuse_obs_query,
                self,
                {
                    "filter": json.dumps(
                        [
                            {
                                "type": "string",
                                "column": "providedModelName",
                                "operator": "=",
                                "value": top_model,
                            }
                        ]
                    )
                },
            ),
            "filter_high_latency_2s": functools.partial(
                _langfuse_obs_query,
                self,
                {
                    "filter": json.dumps(
                        [{"type": "number", "column": "latency", "operator": ">", "value": 2.0}]
                    )
                },
            ),
            "filter_user_u42": functools.partial(
                _langfuse_obs_query, self, {"isRootObservation": "true", "userId": "u-42"}
            ),
            "list_traces_unfiltered": functools.partial(self.list_traces, limit=50),
            "trace_detail_30_spans": functools.partial(self.get_trace, trace_ids[0]),
        }
        return ep_fns, functools.partial(_langfuse_deep_pagination, self, pages=10, limit=50)

    def _ch_query(self, cid: str, sql: str) -> str:
        res = self.target.run(
            [
                *self.target.docker_prefix(),
                "exec",
                cid,
                "clickhouse-client",
                "--user",
                "clickhouse",
                "--password",
                "clickhouse",
                "--query",
                sql,
            ],
            check=False,
        )
        return res.stdout.strip() if res.returncode == 0 else ""

    def settle_compaction(
        self, *, timeout_secs: float = 1500.0, poll_interval_secs: float = 30.0
    ) -> dict[str, Any]:
        """Trigger ClickHouse OPTIMIZE FINAL and wait for old_parts_lifetime (~480s) cleanup."""
        t0 = time.perf_counter()
        cids = self._compose(["ps", "-q", "clickhouse"], check=False).strip().splitlines()
        cid = cids[0].strip() if cids else ""
        optimized_tables: list[str] = []
        if cid:
            raw_tables = self._ch_query(
                cid,
                "SELECT name FROM system.tables "
                "WHERE database = 'default' AND engine LIKE '%MergeTree%'",
            )
            for table in raw_tables.splitlines():
                tname = table.strip()
                if tname and tname.replace("_", "").isalnum():
                    self._ch_query(cid, f"OPTIMIZE TABLE default.`{tname}` FINAL")
                    optimized_tables.append(tname)

        timeline: list[dict[str, Any]] = []
        prev_disk = -1
        stable_polls = 0
        settled = False
        last_disk = 0
        inactive_parts = 0
        inactive_bytes = 0
        active_bytes = 0

        while True:
            elapsed = time.perf_counter() - t0
            last_disk = self.disk_bytes()
            merges = 0
            if cid:
                inact = self._ch_query(
                    cid,
                    "SELECT count(), coalesce(sum(bytes_on_disk), 0) "
                    "FROM system.parts WHERE database = 'default' AND active = 0",
                )
                act = self._ch_query(
                    cid,
                    "SELECT coalesce(sum(bytes_on_disk), 0) "
                    "FROM system.parts WHERE database = 'default' AND active = 1",
                )
                mrg = self._ch_query(
                    cid, "SELECT count() FROM system.merges WHERE database = 'default'"
                )
                if inact:
                    parts = inact.split()
                    if len(parts) >= 2:
                        inactive_parts = int(parts[0])
                        inactive_bytes = int(parts[1])
                if act:
                    active_bytes = int(act.split()[0])
                if mrg:
                    merges = int(mrg.split()[0])

            timeline.append(
                {
                    "elapsed_secs": round(elapsed, 1),
                    "disk_bytes": last_disk,
                    "clickhouse_active_parts_bytes": active_bytes,
                    "clickhouse_inactive_parts": inactive_parts,
                    "clickhouse_inactive_bytes": inactive_bytes,
                    "clickhouse_active_merges": merges,
                }
            )
            disk_flat = prev_disk > 0 and abs(last_disk - prev_disk) / max(prev_disk, 1) < 0.01
            if inactive_parts == 0 and merges == 0:
                if disk_flat or len(timeline) == 1:
                    stable_polls += 1
                else:
                    stable_polls = 1
                if stable_polls >= 2:
                    settled = True
                    break
            else:
                stable_polls = 0

            if elapsed >= timeout_secs:
                break
            prev_disk = last_disk
            sleep_for = min(poll_interval_secs, max(timeout_secs - elapsed, 0.0))
            if sleep_for <= 0.0:
                break
            time.sleep(sleep_for)

        return {
            "settled": settled,
            "elapsed_secs": round(time.perf_counter() - t0, 1),
            "disk_bytes": last_disk,
            "disk_breakdown_bytes": self.disk_breakdown_bytes(),
            "optimized_tables": optimized_tables,
            "clickhouse_active_parts_bytes": active_bytes,
            "clickhouse_inactive_parts": inactive_parts,
            "clickhouse_inactive_bytes": inactive_bytes,
            "timeline": timeline,
        }

    def footprint(self) -> dict[str, object]:
        images = self._compose_images()
        total_size = sum(int(img.get("Size", 0)) for img in images)
        return {
            "services": 7,
            "containers": 7,
            "image_bytes": total_size,
            "image_mib": round(total_size / (1024**2), 1),
            "documented_min_hardware": self.documented_min_hardware,
        }

    def version_info(self) -> dict[str, object]:
        return {
            "tool": "langfuse",
            "compose_file": str(self.compose_dir / "docker-compose.yml"),
            "images": self._compose_images(),
        }
