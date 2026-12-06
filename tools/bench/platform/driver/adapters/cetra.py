"""Cetra benchmark adapters (native binary and Docker Compose)."""

from __future__ import annotations

import functools
import json
import os
import shutil
import sqlite3
import subprocess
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
    ToolAdapter,
    du_path_bytes,
    http_json,
    utc_window_24h,
)

_CETRA_CATALOG_SQL = """
SELECT
  (SELECT COUNT(*) FROM data_files WHERE state = 'obsolete'),
  (SELECT COUNT(*) FROM data_files WHERE state = 'active' AND level = 0),
  (SELECT COALESCE(MAX(cnt), 0) FROM (
      SELECT COUNT(*) AS cnt FROM data_files
      WHERE state = 'active' AND level = 0
      GROUP BY table_name, day
  )),
  (SELECT COALESCE(SUM(size_bytes + COALESCE(pack_size_bytes, 0)), 0)
   FROM data_files WHERE state = 'active'),
  (SELECT COALESCE(SUM(size_bytes + COALESCE(pack_size_bytes, 0)), 0)
   FROM data_files WHERE state = 'obsolete')
"""


def _cetra_catalog_stats(target: Target, catalog_path: Path, *, use_sudo: bool) -> dict[str, Any]:
    """Read-only inspection of cetra's catalog.db to verify compaction + GC completion."""
    if not use_sudo:
        if not catalog_path.is_file():
            return {"error": f"catalog not found: {catalog_path}"}
        try:
            conn = sqlite3.connect(f"file:{catalog_path}?mode=ro", uri=True, timeout=5.0)
            try:
                row = conn.execute(_CETRA_CATALOG_SQL).fetchone()
            finally:
                conn.close()
        except Exception as exc:
            return {"error": str(exc)}
        if not row:
            return {"error": "empty query result"}
        return {
            "obsolete_files": int(row[0]),
            "active_l0": int(row[1]),
            "max_l0_per_day": int(row[2]),
            "catalog_active_bytes": int(row[3]),
            "catalog_obsolete_bytes": int(row[4]),
            "error": None,
        }

    py_snippet = (
        "import json, sqlite3, sys; "
        "c = sqlite3.connect(f'file:{sys.argv[1]}?mode=ro', uri=True, timeout=5.0); "
        f"r = c.execute({json.dumps(_CETRA_CATALOG_SQL)}).fetchone(); "
        "c.close(); "
        "print(json.dumps(list(r)))"
    )
    res = target.run(["sudo", "python3", "-c", py_snippet, str(catalog_path)], check=False)
    if res.returncode != 0 or not res.stdout.strip():
        return {"error": (res.stderr or res.stdout).strip()[:200] or "sudo sqlite query failed"}
    try:
        vals = json.loads(res.stdout.strip())
        return {
            "obsolete_files": int(vals[0]),
            "active_l0": int(vals[1]),
            "max_l0_per_day": int(vals[2]),
            "catalog_active_bytes": int(vals[3]),
            "catalog_obsolete_bytes": int(vals[4]),
            "error": None,
        }
    except Exception as exc:
        return {"error": str(exc)}


def _cetra_dir_breakdown(target: Target, root_dir: Path, *, use_sudo: bool) -> dict[str, int]:
    total = du_path_bytes(target, root_dir, use_sudo=use_sudo)
    objects = du_path_bytes(target, root_dir / "objects", use_sudo=use_sudo)
    wal = du_path_bytes(target, root_dir / "wal", use_sudo=use_sudo)
    catalog_db = sum(
        du_path_bytes(target, root_dir / name, use_sudo=use_sudo)
        for name in ("catalog.db", "catalog.db-wal", "catalog.db-shm")
    )
    meta_db = sum(
        du_path_bytes(target, root_dir / name, use_sudo=use_sudo)
        for name in ("meta.db", "meta.db-wal", "meta.db-shm")
    )
    other = max(total - objects - wal - catalog_db - meta_db, 0)
    return {
        "objects": objects,
        "wal": wal,
        "catalog_db": catalog_db,
        "meta_db": meta_db,
        "other": other,
        "total": total,
    }


def _settle_cetra_compaction(
    adapter: ToolAdapter,
    target: Target,
    root_dir: Path,
    *,
    use_sudo: bool,
    timeout_secs: float,
    poll_interval_secs: float,
) -> dict[str, Any]:
    """Wait until cetra's default background compaction + GC finishes (catalog.db verified)."""
    t0 = time.perf_counter()
    timeline: list[dict[str, Any]] = []
    prev_disk = -1
    stable_polls = 0
    settled = False
    last_cat: dict[str, Any] = {}
    last_breakdown: dict[str, int] = {}
    last_disk = 0

    while True:
        elapsed = time.perf_counter() - t0
        last_disk = adapter.disk_bytes()
        last_breakdown = _cetra_dir_breakdown(target, root_dir, use_sudo=use_sudo)
        last_cat = _cetra_catalog_stats(target, root_dir / "catalog.db", use_sudo=use_sudo)

        entry: dict[str, Any] = {
            "elapsed_secs": round(elapsed, 1),
            "disk_bytes": last_disk,
            "wal_bytes": last_breakdown.get("wal", 0),
            "objects_bytes": last_breakdown.get("objects", 0),
        }
        if last_cat.get("error") is None:
            entry["obsolete_files"] = last_cat["obsolete_files"]
            entry["active_l0"] = last_cat["active_l0"]
            entry["max_l0_per_day"] = last_cat["max_l0_per_day"]
            entry["catalog_active_bytes"] = last_cat["catalog_active_bytes"]
            entry["catalog_obsolete_bytes"] = last_cat["catalog_obsolete_bytes"]
        else:
            entry["catalog_error"] = last_cat["error"]
        timeline.append(entry)

        cat_ok = last_cat.get("error") is None
        obsolete_zero = cat_ok and int(last_cat.get("obsolete_files", 1)) == 0
        l0_settled = cat_ok and int(last_cat.get("max_l0_per_day", 99)) <= 1
        wal_drained = last_breakdown.get("wal", 0) <= 16 * 1024 * 1024
        disk_flat = prev_disk > 0 and abs(last_disk - prev_disk) / max(prev_disk, 1) < 0.01

        if obsolete_zero and l0_settled and wal_drained:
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
        "disk_breakdown_bytes": last_breakdown,
        "catalog": last_cat,
        "timeline": timeline,
    }


def _cetra_analytics_by_model(
    host: str,
    api_key: str,
    *,
    timeout_secs: float = 60.0,
    window_end: datetime | None = None,
) -> ApiResult:
    from_ts, to_ts = utc_window_24h(window_end)
    url = f"http://{host}:8080/api/v1/projects/current/dashboards/query"
    body: dict[str, Any] = {
        "from": from_ts,
        "to": to_ts,
        "shape": "total",
        "query": {
            "source": "spans",
            "measures": [
                {"agg": "count"},
                {"agg": "sum", "field": "cost_total"},
                {"agg": "sum", "field": "total_tokens"},
                {"agg": "p95", "field": "duration_ns"},
            ],
            "breakdown": {"field": "model", "limit": 10, "other": True},
        },
    }
    status, ms, data, err = http_json(
        "POST",
        url,
        headers={"Authorization": f"Bearer {api_key}"},
        body=body,
        timeout=timeout_secs,
    )
    if status != 200 or not isinstance(data, dict):
        return ApiResult(status, ms, 0, [], err, {"grouped_by_model": True})
    rows = data.get("rows", [])
    if not isinstance(rows, list):
        rows = []
    groups = [str(r.get("group", "other")) for r in rows if isinstance(r, dict)]
    return ApiResult(
        status,
        ms,
        len(rows),
        [],
        None,
        {"grouped_by_model": True, "groups": groups, "rows": rows},
    )


def _cetra_search_spans(
    host: str,
    api_key: str,
    term: str,
    *,
    limit: int = 50,
    timeout_secs: float = 120.0,
    window_end: datetime | None = None,
) -> ApiResult:
    from_ts, to_ts = utc_window_24h(window_end)
    params: dict[str, str] = {"from": from_ts, "search": term, "limit": str(limit)}
    if window_end is not None:
        params["to"] = to_ts
    url = f"http://{host}:8080/api/v1/projects/current/spans?{urllib.parse.urlencode(params)}"
    status, ms, data, err = http_json(
        "GET",
        url,
        headers={"Authorization": f"Bearer {api_key}"},
        timeout=timeout_secs,
    )
    meta = {
        "endpoint": "/api/v1/projects/current/spans",
        "columns_searched": ["input", "output", "name", "system_instructions"],
    }
    if status != 200 or not isinstance(data, dict):
        return ApiResult(status, ms, 0, [], err, meta)
    items = data.get("data", data.get("items", []))
    if not isinstance(items, list):
        items = []
    trace_ids = [
        str(it.get("trace_id", "")) for it in items if isinstance(it, dict) and it.get("trace_id")
    ]
    return ApiResult(status, ms, len(items), trace_ids, None, meta)


def _cetra_item_count(st: int, data: object) -> int:
    if st != 200 or not isinstance(data, dict):
        return 0
    items = data.get("data", data.get("items", []))
    return len(items) if isinstance(items, list) else 0


def _cetra_trace_search(
    ad: CetraAdapter | CetraDockerAdapter,
    term: str,
    limit: int = 50,
    timeout: float = 45.0,
) -> ApiResult:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    params = {"from": from_ts, "to": to_ts, "search": term, "limit": str(limit)}
    url = (
        f"http://{ad.target.host}:8080/api/v1/projects/current/traces"
        f"?{urllib.parse.urlencode(params)}"
    )
    st, ms, data, err = http_json(
        "GET", url, headers={"Authorization": f"Bearer {ad.API_KEY}"}, timeout=timeout
    )
    return ApiResult(st, ms, _cetra_item_count(st, data), [], err)


def _cetra_timeseries_1h(ad: CetraAdapter | CetraDockerAdapter, timeout: float = 45.0) -> ApiResult:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    url = f"http://{ad.target.host}:8080/api/v1/projects/current/dashboards/query"
    body = {
        "from": from_ts,
        "to": to_ts,
        "shape": "series",
        "bucket": "1h",
        "query": {
            "source": "spans",
            "measures": [
                {"agg": "count"},
                {"agg": "sum", "field": "cost_total"},
                {"agg": "sum", "field": "total_tokens"},
                {"agg": "p95", "field": "duration_ns"},
            ],
        },
    }
    st, ms, data, err = http_json(
        "POST",
        url,
        headers={"Authorization": f"Bearer {ad.API_KEY}"},
        body=body,
        timeout=timeout,
    )
    pts = data.get("points", data.get("rows", [])) if (st == 200 and isinstance(data, dict)) else []
    return ApiResult(st, ms, len(pts) if isinstance(pts, list) else 0, [], err)


def _cetra_filter_spans(
    ad: CetraAdapter | CetraDockerAdapter,
    expr: str,
    limit: int = 50,
    timeout: float = 45.0,
) -> ApiResult:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    params = {"from": from_ts, "to": to_ts, "filter": expr, "limit": str(limit)}
    url = (
        f"http://{ad.target.host}:8080/api/v1/projects/current/spans"
        f"?{urllib.parse.urlencode(params)}"
    )
    st, ms, data, err = http_json(
        "GET", url, headers={"Authorization": f"Bearer {ad.API_KEY}"}, timeout=timeout
    )
    return ApiResult(st, ms, _cetra_item_count(st, data), [], err)


def _cetra_filter_traces(
    ad: CetraAdapter | CetraDockerAdapter,
    expr: str,
    limit: int = 50,
    timeout: float = 45.0,
) -> ApiResult:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    params = {"from": from_ts, "to": to_ts, "filter": expr, "limit": str(limit)}
    url = (
        f"http://{ad.target.host}:8080/api/v1/projects/current/traces"
        f"?{urllib.parse.urlencode(params)}"
    )
    st, ms, data, err = http_json(
        "GET", url, headers={"Authorization": f"Bearer {ad.API_KEY}"}, timeout=timeout
    )
    return ApiResult(st, ms, _cetra_item_count(st, data), [], err)


def _cetra_deep_pagination(
    ad: CetraAdapter | CetraDockerAdapter, pages: int = 10, limit: int = 50
) -> dict[str, Any]:
    from_ts, to_ts = utc_window_24h(ad._window_end)
    cursor: str | None = None
    page_ms: list[float] = []
    page_items: list[int] = []
    for _ in range(pages):
        params: dict[str, str] = {"from": from_ts, "to": to_ts, "limit": str(limit)}
        if cursor:
            params["cursor"] = cursor
        url = (
            f"http://{ad.target.host}:8080/api/v1/projects/current/traces"
            f"?{urllib.parse.urlencode(params)}"
        )
        st, ms, data, err = http_json(
            "GET", url, headers={"Authorization": f"Bearer {ad.API_KEY}"}, timeout=45.0
        )
        if st != 200 or not isinstance(data, dict):
            return {"status": st, "error": err, "pages_done": len(page_ms)}
        items = data.get("data", data.get("items", []))
        page_ms.append(round(ms, 2))
        page_items.append(len(items) if isinstance(items, list) else 0)
        cursor = data.get("next_cursor")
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


def _cetra_extended_endpoint_runners(
    ad: CetraAdapter | CetraDockerAdapter, top_model: str, trace_ids: list[str]
) -> EndpointRunners:
    ep_fns: dict[str, Callable[[], ApiResult]] = {
        "trace_search_photosynthesis": functools.partial(_cetra_trace_search, ad, "photosynthesis"),
        "dashboard_timeseries_1h": functools.partial(_cetra_timeseries_1h, ad),
        "dashboard_by_model": functools.partial(ad.analytics_by_model, timeout_secs=45.0),
        "filter_errors": functools.partial(_cetra_filter_spans, ad, "status = 'error'"),
        "filter_model": functools.partial(_cetra_filter_spans, ad, f"model = '{top_model}'"),
        "filter_high_latency_2s": functools.partial(
            _cetra_filter_spans, ad, "duration_ns > 2000000000"
        ),
        "filter_user_u42": functools.partial(_cetra_filter_traces, ad, "user_id = 'u-42'"),
        "list_traces_unfiltered": functools.partial(ad.list_traces, limit=50),
        "trace_detail_30_spans": functools.partial(ad.get_trace, trace_ids[0]),
    }
    return ep_fns, functools.partial(_cetra_deep_pagination, ad, pages=10, limit=50)


class CetraAdapter(ToolAdapter):
    name = "cetra"
    documented_min_hardware = "2-4 GiB RAM (small-machine config), 8+ GiB RAM (defaults)"
    API_KEY = "sk-cetra-bench000000000000000000000000000"

    def __init__(self, target: Target, repo_root: Path, profile: str = "default") -> None:
        super().__init__(target, repo_root, profile)
        target_dir = (
            Path(os.environ["CARGO_TARGET_DIR"]).expanduser()
            if os.environ.get("CARGO_TARGET_DIR")
            else repo_root / "target"
        )
        self.binary = target_dir / "release" / "cetra"
        self.data_dir = repo_root / "target" / "bench-data" / "cetra"
        self.log_path = repo_root / "target" / "bench-data" / "cetra.log"
        self._proc: subprocess.Popen[bytes] | None = None

    def ingest_config(self) -> IngestConfig:
        return IngestConfig(
            endpoint=f"http://{self.target.host}:8080/v1/traces",
            headers=[f"Authorization: Bearer {self.API_KEY}"],
        )

    def reset(self) -> None:
        self.stop()
        if self.data_dir.exists():
            shutil.rmtree(self.data_dir)
        self.data_dir.mkdir(parents=True, exist_ok=True)

    def start(self) -> None:
        if not self.binary.is_file():
            raise RuntimeError(f"cetra binary not found at {self.binary}")
        self.data_dir.mkdir(parents=True, exist_ok=True)
        cmd = [str(self.binary), "serve"]
        if self.profile == "small":
            cfg = (
                self.repo_root / "tools" / "bench" / "platform" / "setups" / "cetra" / "small.toml"
            )
            cmd.extend(["--config", str(cfg)])
        env = {
            "CETRA_DATA_DIR": str(self.data_dir),
            "CETRA_PUBLIC_URL": f"http://{self.target.host}:8080",
            "CETRA_INIT_ADMIN_EMAIL": "bench@cetra.local",
            "CETRA_INIT_ADMIN_PASSWORD": "BenchPassword123!",
            "CETRA_INIT_ORG": "bench",
            "CETRA_INIT_PROJECT": "bench",
            "CETRA_INIT_SECRET_KEY": self.API_KEY,
        }
        grpc_port = os.environ.get("BENCH_GRPC_PORT")
        if grpc_port:
            env["CETRA_GRPC_ADDR"] = f"127.0.0.1:{grpc_port}"
        self._proc = self.target.popen(cmd, env=env, stdout_path=self.log_path)

    def stop(self) -> None:
        if self._proc is not None and self._proc.poll() is None:
            self._proc.terminate()
            try:
                self._proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self._proc.kill()
                self._proc.wait(timeout=5)
        self._proc = None

    def wait_ready(self, timeout_secs: float = 60.0) -> float:
        t0 = time.perf_counter()
        deadline = t0 + timeout_secs
        while time.perf_counter() < deadline:
            res = self.list_traces(limit=1)
            if res.status == 200:
                return (time.perf_counter() - t0) * 1000.0
            time.sleep(0.1)
        raise RuntimeError(f"cetra did not become ready within {timeout_secs}s")

    def list_traces(self, *, name_filter: str | None = None, limit: int = 50) -> ApiResult:
        from_ts, to_ts = utc_window_24h(self._window_end)
        params: dict[str, str] = {"from": from_ts, "limit": str(limit)}
        if self._window_end is not None and not self._window_include_live_tail:
            params["to"] = to_ts
        if name_filter is not None:
            params["filter"] = f"name = '{name_filter}'"
        url = f"http://{self.target.host}:8080/api/v1/projects/current/traces?{urllib.parse.urlencode(params)}"
        status, ms, data, err = http_json(
            "GET",
            url,
            headers={"Authorization": f"Bearer {self.API_KEY}"},
        )
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err)
        items = data.get("data", data.get("items", []))
        if not isinstance(items, list):
            items = []
        trace_ids = [
            str(it.get("trace_id", it.get("id", ""))) for it in items if isinstance(it, dict)
        ]
        return ApiResult(status, ms, len(items), trace_ids)

    def get_trace(self, trace_id: str) -> ApiResult:
        url = f"http://{self.target.host}:8080/api/v1/projects/current/traces/{trace_id}"
        status, ms, data, err = http_json(
            "GET",
            url,
            headers={"Authorization": f"Bearer {self.API_KEY}"},
        )
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err)
        spans = data.get("spans", [])
        count = len(spans) if isinstance(spans, list) else 0
        return ApiResult(status, ms, count, [trace_id])

    def analytics_by_model(self, *, timeout_secs: float = 60.0) -> ApiResult:
        return _cetra_analytics_by_model(
            self.target.host,
            self.API_KEY,
            timeout_secs=timeout_secs,
            window_end=self._window_end,
        )

    def search_spans(self, term: str, *, limit: int = 50, timeout_secs: float = 120.0) -> ApiResult:
        return _cetra_search_spans(
            self.target.host,
            self.API_KEY,
            term,
            limit=limit,
            timeout_secs=timeout_secs,
            window_end=self._window_end,
        )

    def extended_endpoint_runners(self, top_model: str, trace_ids: list[str]) -> EndpointRunners:
        return _cetra_extended_endpoint_runners(self, top_model, trace_ids)

    def memory_bytes(self) -> int:
        if self._proc is None or self._proc.poll() is not None:
            return 0
        return self.target.read_proc_rss_bytes(self._proc.pid)

    def disk_bytes(self) -> int:
        return self.target.dir_size_bytes(self.data_dir)

    def disk_breakdown_bytes(self) -> dict[str, int]:
        return _cetra_dir_breakdown(self.target, self.data_dir, use_sudo=False)

    def settle_compaction(
        self, *, timeout_secs: float = 1500.0, poll_interval_secs: float = 30.0
    ) -> dict[str, Any]:
        return _settle_cetra_compaction(
            self,
            self.target,
            self.data_dir,
            use_sudo=False,
            timeout_secs=timeout_secs,
            poll_interval_secs=poll_interval_secs,
        )

    def footprint(self) -> dict[str, object]:
        size = self.binary.stat().st_size if self.binary.exists() else 0
        return {
            "services": 1,
            "containers": 0,
            "binary_bytes": size,
            "binary_mib": round(size / (1024**2), 2),
            "documented_min_hardware": self.documented_min_hardware,
        }

    def version_info(self) -> dict[str, object]:
        res = self.target.run([str(self.binary), "version"], check=False)
        return {
            "tool": "cetra",
            "profile": self.profile,
            "version_output": res.stdout.strip(),
        }

    def save_snapshot(self, dest_dir: Path) -> None:
        self.stop()
        if not self.data_dir.is_dir():
            raise RuntimeError(f"cetra data dir missing: {self.data_dir}")
        dest_dir.mkdir(parents=True, exist_ok=True)
        tmp_data = dest_dir / "data.tmp"
        final_data = dest_dir / "data"
        if tmp_data.exists():
            shutil.rmtree(tmp_data)
        self.target.run(["cp", "-a", "--reflink=auto", str(self.data_dir), str(tmp_data)])
        if final_data.exists():
            shutil.rmtree(final_data)
        tmp_data.rename(final_data)

    def restore_snapshot(self, src_dir: Path) -> None:
        snap_data = src_dir / "data"
        if not snap_data.is_dir():
            raise RuntimeError(f"snapshot data missing: {snap_data}")
        self.stop()
        if self.data_dir.exists():
            shutil.rmtree(self.data_dir)
        self.data_dir.parent.mkdir(parents=True, exist_ok=True)
        self.target.run(["cp", "-a", "--reflink=auto", str(snap_data), str(self.data_dir)])


class CetraDockerAdapter(DockerComposeAdapter):
    name = "cetra-docker"
    documented_min_hardware = "2-4 GiB RAM (small-machine config), 8+ GiB RAM (defaults)"
    API_KEY = CetraAdapter.API_KEY
    service_name = "cetra"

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
        self.compose_dir = repo_root / "tools" / "bench" / "platform" / "setups" / "cetra-docker"
        self.project_name = "cetra-bench-cetra-docker"

    def ingest_config(self) -> IngestConfig:
        return IngestConfig(
            endpoint=f"http://{self.target.host}:8080/v1/traces",
            headers=[f"Authorization: Bearer {self.API_KEY}"],
        )

    def wait_ready(self, timeout_secs: float = 60.0) -> float:
        t0 = time.perf_counter()
        deadline = t0 + timeout_secs
        while time.perf_counter() < deadline:
            res = self.list_traces(limit=1)
            if res.status == 200:
                return (time.perf_counter() - t0) * 1000.0
            time.sleep(0.1)
        raise RuntimeError(f"cetra-docker did not become ready within {timeout_secs}s")

    def list_traces(self, *, name_filter: str | None = None, limit: int = 50) -> ApiResult:
        from_ts, to_ts = utc_window_24h(self._window_end)
        params: dict[str, str] = {"from": from_ts, "limit": str(limit)}
        if self._window_end is not None and not self._window_include_live_tail:
            params["to"] = to_ts
        if name_filter is not None:
            params["filter"] = f"name = '{name_filter}'"
        url = (
            f"http://{self.target.host}:8080/api/v1/projects/current/traces"
            f"?{urllib.parse.urlencode(params)}"
        )
        status, ms, data, err = http_json(
            "GET",
            url,
            headers={"Authorization": f"Bearer {self.API_KEY}"},
        )
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err)
        items = data.get("data", data.get("items", []))
        if not isinstance(items, list):
            items = []
        trace_ids = [
            str(it.get("trace_id", it.get("id", ""))) for it in items if isinstance(it, dict)
        ]
        return ApiResult(status, ms, len(items), trace_ids)

    def get_trace(self, trace_id: str) -> ApiResult:
        url = f"http://{self.target.host}:8080/api/v1/projects/current/traces/{trace_id}"
        status, ms, data, err = http_json(
            "GET",
            url,
            headers={"Authorization": f"Bearer {self.API_KEY}"},
        )
        if status != 200 or not isinstance(data, dict):
            return ApiResult(status, ms, 0, [], err)
        spans = data.get("spans", [])
        count = len(spans) if isinstance(spans, list) else 0
        return ApiResult(status, ms, count, [trace_id])

    def analytics_by_model(self, *, timeout_secs: float = 60.0) -> ApiResult:
        return _cetra_analytics_by_model(
            self.target.host,
            self.API_KEY,
            timeout_secs=timeout_secs,
            window_end=self._window_end,
        )

    def search_spans(self, term: str, *, limit: int = 50, timeout_secs: float = 120.0) -> ApiResult:
        return _cetra_search_spans(
            self.target.host,
            self.API_KEY,
            term,
            limit=limit,
            timeout_secs=timeout_secs,
            window_end=self._window_end,
        )

    def extended_endpoint_runners(self, top_model: str, trace_ids: list[str]) -> EndpointRunners:
        return _cetra_extended_endpoint_runners(self, top_model, trace_ids)

    def _data_mountpoint(self) -> Path | None:
        mps = self._volume_mountpoints()
        if not mps:
            return None
        return mps.get("cetra_data", next(iter(mps.values())))

    def disk_breakdown_bytes(self) -> dict[str, int]:
        mp = self._data_mountpoint()
        if mp is None:
            return super().disk_breakdown_bytes()
        return _cetra_dir_breakdown(self.target, mp, use_sudo=True)

    def settle_compaction(
        self, *, timeout_secs: float = 1500.0, poll_interval_secs: float = 30.0
    ) -> dict[str, Any]:
        mp = self._data_mountpoint()
        if mp is None:
            return {
                "settled": False,
                "elapsed_secs": 0.0,
                "disk_bytes": self.disk_bytes(),
                "disk_breakdown_bytes": {},
                "error": "cetra_data volume mountpoint not found",
                "timeline": [],
            }
        return _settle_cetra_compaction(
            self,
            self.target,
            mp,
            use_sudo=True,
            timeout_secs=timeout_secs,
            poll_interval_secs=poll_interval_secs,
        )

    def footprint(self) -> dict[str, object]:
        images = self._compose_images()
        total_size = sum(int(img.get("Size", 0)) for img in images)
        return {
            "services": 1,
            "containers": 1,
            "image_bytes": total_size,
            "image_mib": round(total_size / (1024**2), 1),
            "documented_min_hardware": self.documented_min_hardware,
        }

    def version_info(self) -> dict[str, object]:
        return {
            "tool": "cetra-docker",
            "profile": self.profile,
            "compose_file": str(self.compose_dir / "docker-compose.yml"),
            "images": self._compose_images(),
        }
