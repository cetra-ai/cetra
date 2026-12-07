"""Opik (Comet) benchmark adapter."""

from __future__ import annotations

import functools
import hashlib
import json
import re
import threading
import time
import urllib.parse
import urllib.request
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

_OPIK_SENTINEL_MODELS: frozenset[str] = frozenset({"", "Unknown", "__others__"})
_OPIK_INIT_CONTAINERS: frozenset[str] = frozenset({"clickhouse-init", "minio-init", "mc"})


def otel_trace_id_uuidv7_suffix(otel_trace_id_hex: str) -> str:
    """Return the deterministic 23-char suffix `-7xxx-xxxx-xxxxxxxxxxxx` of Opik's UUIDv7."""
    raw = bytes.fromhex(otel_trace_id_hex.strip())
    if len(raw) != 16:
        raise ValueError(f"expected 16-byte OTLP trace_id hex, got {len(raw)} bytes")
    digest = bytearray(hashlib.sha256(raw).digest()[:10])
    digest[0] = (digest[0] & 0x0F) | 0x70  # UUID version 7
    digest[2] = (digest[2] & 0x3F) | 0x80  # RFC 4122 variant 10xx
    return f"-{digest[0]:02x}{digest[1]:02x}-{digest[2]:02x}{digest[3]:02x}-{digest[4:10].hex()}"


def filter_opik_model_rows(results: list[Any]) -> list[dict[str, Any]]:
    """Normalize Opik breakdown results to `rows` for `detect_top_model`, dropping sentinels."""
    rows: list[dict[str, Any]] = []
    for entry in results:
        if not isinstance(entry, dict):
            continue
        model = str(entry.get("name", "")).strip()
        if model in _OPIK_SENTINEL_MODELS:
            continue
        rows.append({"model": model, "data": entry.get("data", [])})
    return rows


def _opik_traces_search(
    ad: OpikAdapter,
    *,
    search: str | None = None,
    filters: list[dict[str, Any]] | None = None,
    limit: int = 50,
    timeout: float = 45.0,
) -> ApiResult:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    params: dict[str, str] = {
        "project_name": ad.PROJECT_NAME,
        "page": "1",
        "size": str(limit),
        "from_time": from_ts,
        "to_time": to_ts,
    }
    if search is not None:
        params["search"] = search
    if filters is not None:
        params["filters"] = json.dumps(filters)
    url = (
        f"http://{ad.target.host}:{ad.BACKEND_PORT}/v1/private/traces"
        f"?{urllib.parse.urlencode(params)}"
    )
    st, ms, data, err = http_json("GET", url, headers=ad._headers(), timeout=timeout)
    items = data.get("content", []) if (st == 200 and isinstance(data, dict)) else []
    return ApiResult(st, ms, len(items) if isinstance(items, list) else 0, [], err)


def _opik_spans_filter(
    ad: OpikAdapter,
    filters: list[dict[str, Any]],
    *,
    limit: int = 50,
    timeout: float = 45.0,
) -> ApiResult:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    params = {
        "project_name": ad.PROJECT_NAME,
        "page": "1",
        "size": str(limit),
        "from_time": from_ts,
        "to_time": to_ts,
        "filters": json.dumps(filters),
    }
    url = (
        f"http://{ad.target.host}:{ad.BACKEND_PORT}/v1/private/spans"
        f"?{urllib.parse.urlencode(params)}"
    )
    st, ms, data, err = http_json("GET", url, headers=ad._headers(), timeout=timeout)
    items = data.get("content", []) if (st == 200 and isinstance(data, dict)) else []
    return ApiResult(st, ms, len(items) if isinstance(items, list) else 0, [], err)


def _opik_timeseries_1h(ad: OpikAdapter, timeout: float = 45.0) -> ApiResult:
    project_id = ad._ensure_project_id()
    from_ts, to_ts = utc_window_24h(ad._window_end)
    url = f"http://{ad.target.host}:{ad.BACKEND_PORT}/v1/private/projects/{project_id}/metrics"
    body = {
        "metric_type": "SPAN_COUNT",
        "interval": "HOURLY",
        "interval_start": from_ts,
        "interval_end": to_ts,
    }
    st, ms, data, err = http_json("POST", url, headers=ad._headers(), body=body, timeout=timeout)
    if st != 200 or not isinstance(data, dict):
        return ApiResult(st, ms, 0, [], err)
    results = data.get("results", [])
    item_count = 0
    if isinstance(results, list) and results and isinstance(results[0], dict):
        series_data = results[0].get("data", [])
        if isinstance(series_data, list):
            item_count = len(series_data)
    return ApiResult(st, ms, item_count, [], err)


def _opik_deep_pagination(ad: OpikAdapter, pages: int = 10, limit: int = 50) -> dict[str, Any]:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    page_ms: list[float] = []
    page_items: list[int] = []
    for page in range(1, pages + 1):
        params = {
            "project_name": ad.PROJECT_NAME,
            "page": str(page),
            "size": str(limit),
            "from_time": from_ts,
            "to_time": to_ts,
        }
        url = (
            f"http://{ad.target.host}:{ad.BACKEND_PORT}/v1/private/traces"
            f"?{urllib.parse.urlencode(params)}"
        )
        st, ms, data, err = http_json("GET", url, headers=ad._headers(), timeout=45.0)
        if st != 200 or not isinstance(data, dict):
            return {"status": st, "error": err, "pages_done": len(page_ms)}
        items = data.get("content", [])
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


class OpikAdapter(DockerComposeAdapter):
    name = "opik"
    documented_min_hardware = (
        "8+ GiB RAM (ClickHouse + MySQL + ZooKeeper + Redis + MinIO + Java/Python)"
    )
    WORKSPACE = "default"
    PROJECT_NAME = "Default Project"
    BACKEND_PORT = 8081

    def __init__(self, target: Target, repo_root: Path, profile: str = "default") -> None:
        super().__init__(target, repo_root, profile)
        self.compose_dir = repo_root / "tools" / "bench" / "platform" / "setups" / "opik"
        self.project_name = "cetra-bench-opik"
        self._project_id: str | None = None
        self._cache_lock = threading.Lock()
        self._otel_hex_to_uuid: dict[str, str] = {}
        self._suffix_to_uuid: dict[str, str] = {}

    def _clear_state(self) -> None:
        self._project_id = None
        with self._cache_lock:
            self._otel_hex_to_uuid.clear()
            self._suffix_to_uuid.clear()

    def reset(self) -> None:
        self._clear_state()
        super().reset()

    def restore_snapshot(self, src_dir: Path) -> None:
        self._clear_state()
        super().restore_snapshot(src_dir)

    def _headers(self) -> dict[str, str]:
        return {"Comet-Workspace": self.WORKSPACE}

    def ingest_config(self) -> IngestConfig:
        return IngestConfig(
            endpoint=f"http://{self.target.host}:{self.BACKEND_PORT}/v1/private/otel/v1/traces",
            headers=[f"Comet-Workspace: {self.WORKSPACE}", f"projectName: {self.PROJECT_NAME}"],
        )

    def wait_ready(self, timeout_secs: float = 300.0) -> float:
        t0 = time.perf_counter()
        deadline = t0 + timeout_secs
        base_url = f"http://{self.target.host}:{self.BACKEND_PORT}"
        while time.perf_counter() < deadline:
            healthy = False
            try:
                req = urllib.request.Request(f"{base_url}/health-check", method="GET")
                with urllib.request.urlopen(req, timeout=5.0) as resp:
                    healthy = resp.status == 200
            except Exception:
                healthy = False

            if healthy:
                st_create, _, _, _ = http_json(
                    "POST",
                    f"{base_url}/v1/private/projects",
                    headers=self._headers(),
                    body={"name": self.PROJECT_NAME},
                    timeout=10.0,
                )
                if st_create in (200, 201, 409):
                    st_ret, _, ret_data, _ = http_json(
                        "POST",
                        f"{base_url}/v1/private/projects/retrieve",
                        headers=self._headers(),
                        body={"name": self.PROJECT_NAME},
                        timeout=10.0,
                    )
                    if st_ret == 200 and isinstance(ret_data, dict) and ret_data.get("id"):
                        self._project_id = str(ret_data["id"])
                        if self.list_traces(limit=1).status == 200:
                            return (time.perf_counter() - t0) * 1000.0
            time.sleep(1.0)
        raise RuntimeError(f"opik did not become ready within {timeout_secs}s")

    def _ensure_project_id(self) -> str:
        if self._project_id is not None:
            return self._project_id
        url = f"http://{self.target.host}:{self.BACKEND_PORT}/v1/private/projects/retrieve"
        st, _, data, err = http_json(
            "POST",
            url,
            headers=self._headers(),
            body={"name": self.PROJECT_NAME},
            timeout=10.0,
        )
        if st == 200 and isinstance(data, dict) and data.get("id"):
            self._project_id = str(data["id"])
            return self._project_id
        raise RuntimeError(
            f"failed to retrieve Opik project '{self.PROJECT_NAME}': status={st} err={err}"
        )

    def _resolve_opik_uuid(self, trace_id: str) -> str | None:
        if len(trace_id) == 36 and "-" in trace_id:
            return trace_id
        with self._cache_lock:
            cached = self._otel_hex_to_uuid.get(trace_id)
        if cached is not None:
            return cached

        try:
            suffix = otel_trace_id_uuidv7_suffix(trace_id)
        except ValueError:
            return None

        with self._cache_lock:
            cached = self._suffix_to_uuid.get(suffix)
            if cached is not None:
                self._otel_hex_to_uuid[trace_id] = cached
                return cached

        params = {
            "project_name": self.PROJECT_NAME,
            "page": "1",
            "size": "1",
            "filters": json.dumps([{"field": "id", "operator": "ends_with", "value": suffix}]),
        }
        url = (
            f"http://{self.target.host}:{self.BACKEND_PORT}/v1/private/traces"
            f"?{urllib.parse.urlencode(params)}"
        )
        st, _, data, _ = http_json("GET", url, headers=self._headers(), timeout=15.0)
        if st == 200 and isinstance(data, dict):
            content = data.get("content", [])
            if isinstance(content, list) and content and isinstance(content[0], dict):
                uid = content[0].get("id")
                if uid:
                    uid_str = str(uid)
                    with self._cache_lock:
                        self._otel_hex_to_uuid[trace_id] = uid_str
                        self._suffix_to_uuid[suffix] = uid_str
                    return uid_str
        return None

    def list_traces(self, *, name_filter: str | None = None, limit: int = 50) -> ApiResult:
        from_ts, to_ts = utc_window_24h(self._window_end)
        params: dict[str, str] = {
            "project_name": self.PROJECT_NAME,
            "page": "1",
            "size": str(limit),
            "from_time": from_ts,
        }
        if self._window_end is not None and not self._window_include_live_tail:
            params["to_time"] = to_ts
        if name_filter is not None:
            params["filters"] = json.dumps(
                [{"field": "name", "operator": "=", "value": name_filter}]
            )
        url = (
            f"http://{self.target.host}:{self.BACKEND_PORT}/v1/private/traces"
            f"?{urllib.parse.urlencode(params)}"
        )
        status, ms, data, err = http_json("GET", url, headers=self._headers())
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err)
        items = data.get("content", [])
        if not isinstance(items, list):
            items = []
        trace_ids: list[str] = []
        new_suffixes: dict[str, str] = {}
        for it in items:
            if isinstance(it, dict) and it.get("id"):
                uid = str(it["id"])
                trace_ids.append(uid)
                if len(uid) == 36:
                    new_suffixes[uid[13:]] = uid
        if new_suffixes:
            with self._cache_lock:
                self._suffix_to_uuid.update(new_suffixes)
        return ApiResult(status, ms, len(items), trace_ids)

    def get_trace(self, trace_id: str) -> ApiResult:
        opik_uuid = self._resolve_opik_uuid(trace_id)
        if opik_uuid is None:
            return ApiResult(404, 0.0, 0, [], "trace_id not found in Opik")
        params = {
            "project_name": self.PROJECT_NAME,
            "trace_id": opik_uuid,
            "page": "1",
            "size": "100",
        }
        url = (
            f"http://{self.target.host}:{self.BACKEND_PORT}/v1/private/spans"
            f"?{urllib.parse.urlencode(params)}"
        )
        status, ms, data, err = http_json("GET", url, headers=self._headers())
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err)
        items = data.get("content", [])
        if not isinstance(items, list):
            items = []
        return ApiResult(status, ms, len(items), [opik_uuid])

    def analytics_by_model(self, *, timeout_secs: float = 60.0) -> ApiResult:
        project_id = self._ensure_project_id()
        from_ts, to_ts = utc_window_24h(self._window_end)
        url = (
            f"http://{self.target.host}:{self.BACKEND_PORT}"
            f"/v1/private/projects/{project_id}/metrics"
        )
        body: dict[str, Any] = {
            "metric_type": "SPAN_COUNT",
            "interval": "TOTAL",
            "interval_start": from_ts,
            "interval_end": to_ts,
            "breakdown": {"field": "model"},
        }
        status, ms, data, err = http_json(
            "POST", url, headers=self._headers(), body=body, timeout=timeout_secs
        )
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err, {"grouped_by_model": True})
        results = data.get("results", [])
        rows = filter_opik_model_rows(results if isinstance(results, list) else [])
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
        params: dict[str, str] = {
            "project_name": self.PROJECT_NAME,
            "page": "1",
            "size": str(limit),
            "from_time": from_ts,
            "search": term,
        }
        if self._window_end is not None and not self._window_include_live_tail:
            params["to_time"] = to_ts
        url = (
            f"http://{self.target.host}:{self.BACKEND_PORT}/v1/private/spans"
            f"?{urllib.parse.urlencode(params)}"
        )
        meta = {"term": term, "limit": limit}
        status, ms, data, err = http_json("GET", url, headers=self._headers(), timeout=timeout_secs)
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err, meta)
        items = data.get("content", [])
        if not isinstance(items, list):
            items = []
        trace_ids = [
            str(it["trace_id"]) for it in items if isinstance(it, dict) and it.get("trace_id")
        ]
        return ApiResult(status, ms, len(items), trace_ids, None, meta)

    def extended_endpoint_runners(self, top_model: str, trace_ids: list[str]) -> EndpointRunners:
        ep_fns: dict[str, Callable[[], ApiResult]] = {
            "trace_search_photosynthesis": functools.partial(
                _opik_traces_search, self, search="photosynthesis"
            ),
            "dashboard_timeseries_1h": functools.partial(_opik_timeseries_1h, self),
            "dashboard_by_model": functools.partial(self.analytics_by_model, timeout_secs=45.0),
            "filter_errors": functools.partial(
                _opik_spans_filter,
                self,
                [{"field": "error_info", "operator": "is_not_empty", "value": ""}],
            ),
            "filter_model": functools.partial(
                _opik_spans_filter,
                self,
                [{"field": "model", "operator": "=", "value": top_model}],
            ),
            "filter_high_latency_2s": functools.partial(
                _opik_spans_filter,
                self,
                [{"field": "duration", "operator": ">", "value": "2000"}],
            ),
            "filter_user_u42": functools.partial(
                _opik_traces_search,
                self,
                filters=[
                    {
                        "field": "input_json",
                        "key": "$['enduser.id']",
                        "operator": "=",
                        "value": "u-42",
                    }
                ],
            ),
            "list_traces_unfiltered": functools.partial(self.list_traces, limit=50),
            "trace_detail_30_spans": functools.partial(self.get_trace, trace_ids[0]),
        }
        return ep_fns, functools.partial(_opik_deep_pagination, self, pages=10, limit=50)

    def _ch_query(self, cid: str, sql: str) -> str:
        res = self.target.run(
            [
                *self.target.docker_prefix(),
                "exec",
                cid,
                "clickhouse-client",
                "--user",
                "opik",
                "--password",
                "opik",
                "--query",
                sql,
            ],
            check=False,
        )
        return res.stdout.strip() if res.returncode == 0 else ""

    def settle_compaction(
        self, *, timeout_secs: float = 1500.0, poll_interval_secs: float = 30.0
    ) -> dict[str, Any]:
        """Trigger ClickHouse OPTIMIZE FINAL on `opik` database and wait for merges to settle."""
        t0 = time.perf_counter()
        cids = self._compose(["ps", "-q", "clickhouse"], check=False).strip().splitlines()
        cid = cids[0].strip() if cids else ""
        optimized_tables: list[str] = []
        if cid:
            raw_tables = self._ch_query(
                cid,
                "SELECT name FROM system.tables "
                "WHERE database = 'opik' AND engine LIKE '%MergeTree%'",
            )
            for table in raw_tables.splitlines():
                tname = table.strip()
                if tname and tname.replace("_", "").isalnum():
                    self._ch_query(cid, f"OPTIMIZE TABLE opik.`{tname}` FINAL")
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
                    "FROM system.parts WHERE database = 'opik' AND active = 0",
                )
                act = self._ch_query(
                    cid,
                    "SELECT coalesce(sum(bytes_on_disk), 0) "
                    "FROM system.parts WHERE database = 'opik' AND active = 1",
                )
                mrg = self._ch_query(
                    cid, "SELECT count() FROM system.merges WHERE database = 'opik'"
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
        seen: set[Any] = set()
        total_size = 0
        for img in images:
            service = str(img.get("Service") or "") or re.sub(
                r"-\d+$",
                "",
                str(img.get("ContainerName", "")).removeprefix(f"{self.project_name}-"),
            )
            if service in _OPIK_INIT_CONTAINERS:
                continue
            dedup_key = img.get("ID") or (img.get("Repository"), img.get("Tag"))
            if dedup_key in seen:
                continue
            seen.add(dedup_key)
            total_size += int(img.get("Size", 0))
        return {
            "services": 8,
            "containers": 8,
            "image_bytes": total_size,
            "image_mib": round(total_size / (1024**2), 1),
            "documented_min_hardware": self.documented_min_hardware,
        }

    def version_info(self) -> dict[str, object]:
        return {
            "tool": "opik",
            "compose_file": str(self.compose_dir / "docker-compose.yml"),
            "images": self._compose_images(),
        }
