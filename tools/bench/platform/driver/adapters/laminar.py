"""Laminar benchmark adapter."""

from __future__ import annotations

import functools
import json
import time
import urllib.parse
import urllib.request
import uuid
from collections.abc import Callable
from datetime import UTC, datetime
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


def _laminar_trace_search(
    ad: LaminarAdapter, term: str, limit: int = 50, timeout: float = 45.0
) -> ApiResult:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    params = {
        "pageNumber": "0",
        "pageSize": str(limit),
        "startDate": from_ts,
        "endDate": to_ts,
        "search": term,
    }
    url = (
        f"http://{ad.target.host}:5667/api/projects/{ad._project_id}/traces"
        f"?{urllib.parse.urlencode(params)}"
    )
    st, ms, data, err = http_json("GET", url, headers=ad._auth_headers(), timeout=timeout)
    items = data.get("items", []) if (st == 200 and isinstance(data, dict)) else []
    return ApiResult(st, ms, len(items) if isinstance(items, list) else 0, [], err)


def _laminar_timeseries_1h(ad: LaminarAdapter, timeout: float = 45.0) -> ApiResult:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    query = (
        "SELECT toStartOfHour(start_time) AS bucket, count(span_id) AS span_count, "
        "sum(total_cost) AS total_cost, sum(total_tokens) AS total_tokens, "
        "quantile(0.95)(duration) AS p95_duration "
        "FROM spans "
        "WHERE start_time >= {start_time:DateTime64} AND start_time <= {end_time:DateTime64} "
        "GROUP BY bucket ORDER BY bucket ASC"
    )
    url = f"http://{ad.target.host}:5667/api/projects/{ad._project_id}/sql"
    st, ms, data, err = http_json(
        "POST",
        url,
        headers=ad._auth_headers(),
        body={
            "query": query,
            "parameters": {"start_time": from_ts.rstrip("Z"), "end_time": to_ts.rstrip("Z")},
        },
        timeout=timeout,
    )
    return ApiResult(st, ms, len(data) if (st == 200 and isinstance(data, list)) else 0, [], err)


def _laminar_filter_endpoint(
    ad: LaminarAdapter,
    kind: str,
    col: str,
    op: str,
    val: str,
    limit: int = 50,
    timeout: float = 45.0,
) -> ApiResult:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    params = [
        ("pageNumber", "0"),
        ("pageSize", str(limit)),
        ("startDate", from_ts),
        ("endDate", to_ts),
        ("filter", json.dumps({"column": col, "operator": op, "value": val})),
    ]
    url = (
        f"http://{ad.target.host}:5667/api/projects/{ad._project_id}/{kind}"
        f"?{urllib.parse.urlencode(params)}"
    )
    st, ms, data, err = http_json("GET", url, headers=ad._auth_headers(), timeout=timeout)
    items = data.get("items", []) if (st == 200 and isinstance(data, dict)) else []
    return ApiResult(st, ms, len(items) if isinstance(items, list) else 0, [], err)


def _laminar_deep_pagination(
    ad: LaminarAdapter, pages: int = 10, limit: int = 50
) -> dict[str, Any]:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    page_ms: list[float] = []
    page_items: list[int] = []
    for p in range(pages):
        params = {
            "pageNumber": str(p),
            "pageSize": str(limit),
            "startDate": from_ts,
            "endDate": to_ts,
        }
        url = (
            f"http://{ad.target.host}:5667/api/projects/{ad._project_id}/traces"
            f"?{urllib.parse.urlencode(params)}"
        )
        st, ms, data, err = http_json("GET", url, headers=ad._auth_headers(), timeout=45.0)
        if st != 200 or not isinstance(data, dict):
            return {"status": st, "error": err, "pages_done": len(page_ms)}
        items = data.get("items", [])
        page_ms.append(round(ms, 2))
        page_items.append(len(items) if isinstance(items, list) else 0)
    return {
        "status": 200,
        "pages": len(page_ms),
        "p1_ms": page_ms[0] if page_ms else None,
        "p5_ms": page_ms[4] if len(page_ms) >= 5 else None,
        "p10_ms": page_ms[9] if len(page_ms) >= 10 else None,
        "total_ms": round(sum(page_ms), 2),
        "items_per_page": page_items,
    }


class LaminarAdapter(DockerComposeAdapter):
    name = "laminar"
    documented_min_hardware = (
        "7 containers (app-server, frontend, ClickHouse, Postgres, Quickwit, RabbitMQ, Valkey)"
    )

    def __init__(self, target: Target, repo_root: Path, profile: str = "default") -> None:
        super().__init__(target, repo_root, profile)
        self.compose_dir = repo_root / "tools" / "bench" / "platform" / "setups" / "laminar"
        self.project_name = "cetra-bench-laminar"
        self._session_token: str = ""
        self._project_id: str = ""
        self._project_api_key: str = ""

    def reset(self) -> None:
        self._session_token = ""
        self._project_id = ""
        self._project_api_key = ""
        super().reset()

    def restore_snapshot(self, src_dir: Path) -> None:
        self._session_token = ""
        self._project_id = ""
        self._project_api_key = ""
        super().restore_snapshot(src_dir)

    def ingest_config(self) -> IngestConfig:
        if not self._project_api_key:
            raise RuntimeError("laminar project API key not initialized (call wait_ready first)")
        return IngestConfig(
            endpoint=f"http://{self.target.host}:8000/v1/traces",
            headers=[f"Authorization: Bearer {self._project_api_key}"],
        )

    def _auth_headers(self) -> dict[str, str]:
        return {"Authorization": f"Bearer {self._session_token}"}

    def _bootstrap_auth_and_project(self) -> bool:
        # 1. Sign in with passwordless local-email (idempotent across fresh boot and snapshot).
        st, _, data, _ = http_json(
            "POST",
            f"http://{self.target.host}:5667/api/auth/sign-in/local-email",
            body={"email": "bench@laminar.local", "name": "Bench"},
            timeout=10.0,
        )
        if st != 200 or not isinstance(data, dict) or not data.get("token"):
            return False
        self._session_token = str(data["token"])

        # 2. Reuse existing workspace/project if present (snapshot restore), else create one.
        st_ws, _, ws_list, _ = http_json(
            "GET",
            f"http://{self.target.host}:5667/api/workspaces",
            headers=self._auth_headers(),
            timeout=10.0,
        )
        project_id = ""
        if st_ws == 200 and isinstance(ws_list, list) and ws_list:
            ws_id = str(ws_list[0].get("id", ""))
            if ws_id:
                st_pr, _, pr_list, _ = http_json(
                    "GET",
                    f"http://{self.target.host}:5667/api/workspaces/{ws_id}/projects",
                    headers=self._auth_headers(),
                    timeout=10.0,
                )
                if st_pr == 200 and isinstance(pr_list, list) and pr_list:
                    project_id = str(pr_list[0].get("id", ""))
                elif st_pr == 200:
                    st_cp, _, cp_data, _ = http_json(
                        "POST",
                        f"http://{self.target.host}:5667/api/workspaces/{ws_id}/projects",
                        headers=self._auth_headers(),
                        body={"name": "bench"},
                        timeout=10.0,
                    )
                    if st_cp == 200 and isinstance(cp_data, dict):
                        project_id = str(cp_data.get("id", ""))
        else:
            st_cw, _, cw_data, _ = http_json(
                "POST",
                f"http://{self.target.host}:5667/api/workspaces",
                headers=self._auth_headers(),
                body={"name": "bench", "projectName": "bench"},
                timeout=15.0,
            )
            if st_cw == 200 and isinstance(cw_data, dict):
                project_id = str(cw_data.get("projectId", ""))
                if not project_id and cw_data.get("id"):
                    ws_id = str(cw_data["id"])
                    st_cp, _, cp_data, _ = http_json(
                        "POST",
                        f"http://{self.target.host}:5667/api/workspaces/{ws_id}/projects",
                        headers=self._auth_headers(),
                        body={"name": "bench"},
                        timeout=10.0,
                    )
                    if st_cp == 200 and isinstance(cp_data, dict):
                        project_id = str(cp_data.get("id", ""))

        if not project_id:
            return False
        self._project_id = project_id

        # 3. Mint a project API key for OTLP ingestion.
        st_k, _, k_data, _ = http_json(
            "POST",
            f"http://{self.target.host}:5667/api/projects/{project_id}/api-keys",
            headers=self._auth_headers(),
            body={"name": "bench", "isIngestOnly": False},
            timeout=10.0,
        )
        if st_k != 200 or not isinstance(k_data, dict) or not k_data.get("value"):
            return False
        self._project_api_key = str(k_data["value"])
        return True

    def wait_ready(self, timeout_secs: float = 240.0) -> float:
        t0 = time.perf_counter()
        deadline = t0 + timeout_secs
        while time.perf_counter() < deadline:
            try:
                req = urllib.request.Request(f"http://{self.target.host}:8000/ready", method="GET")
                with urllib.request.urlopen(req, timeout=5.0) as resp:
                    app_ready = resp.status == 200
            except Exception:
                app_ready = False
            if app_ready and (self._project_api_key or self._bootstrap_auth_and_project()):
                res = self.list_traces(limit=1)
                if res.status == 200:
                    return (time.perf_counter() - t0) * 1000.0
            time.sleep(1.0)
        raise RuntimeError(f"laminar did not become ready within {timeout_secs}s")

    def list_traces(self, *, name_filter: str | None = None, limit: int = 50) -> ApiResult:
        from_ts, to_ts = utc_window_24h(self._window_end)
        end_ts = (
            datetime.now(UTC).isoformat().replace("+00:00", "Z")
            if self._window_end is not None and self._window_include_live_tail
            else to_ts
        )
        params: list[tuple[str, str]] = [
            ("pageNumber", "0"),
            ("pageSize", str(limit)),
            ("startDate", from_ts),
            ("endDate", end_ts),
        ]
        if name_filter is not None:
            params.append(
                (
                    "filter",
                    json.dumps({"column": "top_span_name", "operator": "eq", "value": name_filter}),
                )
            )
        url = (
            f"http://{self.target.host}:5667/api/projects/{self._project_id}/traces"
            f"?{urllib.parse.urlencode(params)}"
        )
        status, ms, data, err = http_json("GET", url, headers=self._auth_headers())
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err)
        items = data.get("items", [])
        if not isinstance(items, list):
            items = []
        trace_ids = [
            str(it.get("id", "")).replace("-", "").lower()
            for it in items
            if isinstance(it, dict) and it.get("id")
        ]
        return ApiResult(status, ms, len(items), trace_ids)

    def get_trace(self, trace_id: str) -> ApiResult:
        try:
            formatted_id = str(uuid.UUID(trace_id))
        except ValueError:
            formatted_id = trace_id
        url = (
            f"http://{self.target.host}:5667/api/projects/{self._project_id}"
            f"/traces/{formatted_id}/spans"
        )
        status, ms, data, err = http_json("GET", url, headers=self._auth_headers())
        if status != 200 or not isinstance(data, list):
            return ApiResult(status, ms, 0, [], err)
        return ApiResult(status, ms, len(data), [trace_id])

    def analytics_by_model(self, *, timeout_secs: float = 60.0) -> ApiResult:
        from_ts, to_ts = utc_window_24h(self._window_end)
        query = (
            "SELECT model, count(span_id) AS span_count, sum(total_cost) AS total_cost, "
            "sum(total_tokens) AS total_tokens, quantile(0.95)(duration) AS p95_duration "
            "FROM spans "
            "WHERE start_time >= {start_time:DateTime64} AND start_time <= {end_time:DateTime64} "
            "GROUP BY model ORDER BY span_count DESC LIMIT 10"
        )
        url = f"http://{self.target.host}:5667/api/projects/{self._project_id}/sql"
        status, ms, data, err = http_json(
            "POST",
            url,
            headers=self._auth_headers(),
            body={
                "query": query,
                "parameters": {
                    "start_time": from_ts.rstrip("Z"),
                    "end_time": to_ts.rstrip("Z"),
                },
            },
            timeout=timeout_secs,
        )
        if status != 200 or not isinstance(data, list):
            return ApiResult(status, ms, 0, [], err, {"grouped_by_model": True})
        return ApiResult(
            status,
            ms,
            len(data),
            [],
            None,
            {"grouped_by_model": True, "rows": data[:10]},
        )

    def search_spans(self, term: str, *, limit: int = 50, timeout_secs: float = 120.0) -> ApiResult:
        from_ts, to_ts = utc_window_24h(self._window_end)
        end_ts = (
            datetime.now(UTC).isoformat().replace("+00:00", "Z")
            if self._window_end is not None and self._window_include_live_tail
            else to_ts
        )
        params: dict[str, str] = {
            "pageNumber": "0",
            "pageSize": str(limit),
            "startDate": from_ts,
            "endDate": end_ts,
            "search": term,
        }
        url = (
            f"http://{self.target.host}:5667/api/projects/{self._project_id}/spans"
            f"?{urllib.parse.urlencode(params)}"
        )
        meta = {
            "endpoint": "/api/projects/{projectId}/spans (Quickwit + ClickHouse)",
            "columns_searched": ["input", "output", "attributes"],
        }
        status, ms, data, err = http_json(
            "GET",
            url,
            headers=self._auth_headers(),
            timeout=timeout_secs,
        )
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err, meta)
        items = data.get("items", [])
        if not isinstance(items, list):
            items = []
        trace_ids = [
            str(it.get("traceId", it.get("trace_id", ""))).replace("-", "").lower()
            for it in items
            if isinstance(it, dict) and (it.get("traceId") or it.get("trace_id"))
        ]
        return ApiResult(status, ms, len(items), trace_ids, None, meta)

    def extended_endpoint_runners(self, top_model: str, trace_ids: list[str]) -> EndpointRunners:
        ep_fns: dict[str, Callable[[], ApiResult]] = {
            "trace_search_photosynthesis": functools.partial(
                _laminar_trace_search, self, "photosynthesis"
            ),
            "dashboard_timeseries_1h": functools.partial(_laminar_timeseries_1h, self),
            "dashboard_by_model": functools.partial(self.analytics_by_model, timeout_secs=45.0),
            "filter_errors": functools.partial(
                _laminar_filter_endpoint, self, "spans", "status", "eq", "error"
            ),
            "filter_model": functools.partial(
                _laminar_filter_endpoint, self, "spans", "model", "eq", top_model
            ),
            "filter_high_latency_2s": functools.partial(
                _laminar_filter_endpoint, self, "spans", "duration", "gt", "2.0"
            ),
            "filter_user_u42": functools.partial(
                _laminar_filter_endpoint, self, "traces", "user_id", "eq", "u-42"
            ),
            "list_traces_unfiltered": functools.partial(self.list_traces, limit=50),
            "trace_detail_30_spans": functools.partial(self.get_trace, trace_ids[0]),
        }
        return ep_fns, functools.partial(_laminar_deep_pagination, self, pages=10, limit=50)

    def _ch_query(self, cid: str, sql: str) -> str:
        res = self.target.run(
            [
                *self.target.docker_prefix(),
                "exec",
                cid,
                "clickhouse-client",
                "--user",
                "ch_user",
                "--password",
                "ch_passwd",
                "--query",
                sql,
            ],
            check=False,
        )
        return res.stdout.strip() if res.returncode == 0 else ""

    def settle_compaction(
        self, *, timeout_secs: float = 1500.0, poll_interval_secs: float = 30.0
    ) -> dict[str, Any]:
        """Trigger ClickHouse OPTIMIZE FINAL and wait for old_parts_lifetime + Quickwit settle."""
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
            "tool": "laminar",
            "compose_file": str(self.compose_dir / "docker-compose.yml"),
            "images": self._compose_images(),
        }
