"""Per-tool adapters for cetra, Phoenix, and Langfuse."""

from __future__ import annotations

import base64
import json
import os
import shutil
import sqlite3
import subprocess
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from abc import ABC, abstractmethod
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

from target import Target


@dataclass(frozen=True)
class IngestConfig:
    endpoint: str
    headers: list[str]


@dataclass(frozen=True)
class ApiResult:
    status: int
    latency_ms: float
    item_count: int
    trace_ids: list[str]
    error: str | None = None
    meta: dict[str, Any] | None = None


def _utc_window_24h(anchor: datetime | None = None) -> tuple[str, str]:
    """Fresh microsecond-precision 24h UTC window (prevents hitting server query caches)."""
    if anchor is None:
        end = datetime.now(UTC)
    else:
        jitter_us = time.perf_counter_ns() % 1_000_000
        end = anchor + timedelta(microseconds=jitter_us)
    from_ts = (end - timedelta(hours=24)).isoformat().replace("+00:00", "Z")
    to_ts = end.isoformat().replace("+00:00", "Z")
    return from_ts, to_ts


def http_json(
    method: str,
    url: str,
    *,
    headers: dict[str, str] | None = None,
    body: dict[str, Any] | None = None,
    timeout: float = 30.0,
) -> tuple[int, float, Any, str | None]:
    req_headers = {"Accept": "application/json"}
    if headers:
        req_headers.update(headers)
    data: bytes | None = None
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        req_headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    t0 = time.perf_counter()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read()
            ms = (time.perf_counter() - t0) * 1000.0
            parsed = json.loads(raw.decode("utf-8")) if raw else {}
            return resp.status, ms, parsed, None
    except urllib.error.HTTPError as exc:
        ms = (time.perf_counter() - t0) * 1000.0
        detail = exc.read().decode("utf-8", errors="replace")[:300]
        return exc.code, ms, None, f"HTTP {exc.code}: {detail}"
    except Exception as exc:
        ms = (time.perf_counter() - t0) * 1000.0
        return 0, ms, None, str(exc)


def parse_docker_mem_bytes(text: str) -> int:
    """Parse docker stats MemUsage left side like '123.4MiB / 54GiB'."""
    used = text.split("/")[0].strip()
    units = [
        ("GiB", 1024**3),
        ("MiB", 1024**2),
        ("KiB", 1024),
        ("GB", 1000**3),
        ("MB", 1000**2),
        ("KB", 1000),
        ("B", 1),
    ]
    for suffix, mult in units:
        if used.endswith(suffix):
            return int(float(used[: -len(suffix)].strip()) * mult)
    return 0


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


def _du_path_bytes(target: Target, path: Path, *, use_sudo: bool) -> int:
    cmd = ["sudo", "du", "-sb", str(path)] if use_sudo else ["du", "-sb", str(path)]
    res = target.run(cmd, check=False)
    if res.returncode == 0 and res.stdout.strip():
        return int(res.stdout.strip().split()[0])
    return 0


def _cetra_dir_breakdown(target: Target, root_dir: Path, *, use_sudo: bool) -> dict[str, int]:
    total = _du_path_bytes(target, root_dir, use_sudo=use_sudo)
    objects = _du_path_bytes(target, root_dir / "objects", use_sudo=use_sudo)
    wal = _du_path_bytes(target, root_dir / "wal", use_sudo=use_sudo)
    catalog_db = sum(
        _du_path_bytes(target, root_dir / name, use_sudo=use_sudo)
        for name in ("catalog.db", "catalog.db-wal", "catalog.db-shm")
    )
    meta_db = sum(
        _du_path_bytes(target, root_dir / name, use_sudo=use_sudo)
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
    from_ts, to_ts = _utc_window_24h(window_end)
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
    from_ts, to_ts = _utc_window_24h(window_end)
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


class ToolAdapter(ABC):
    name: str
    documented_min_hardware: str

    def __init__(self, target: Target, repo_root: Path, profile: str = "default") -> None:
        self.target = target
        self.repo_root = repo_root
        self.profile = profile
        self._window_end: datetime | None = None
        self._window_include_live_tail: bool = False

    def set_query_window(self, end: datetime | None, *, include_live_tail: bool = False) -> None:
        """Anchor 24h read/search/analytics windows to `end` (or live wall-clock when None).

        When `include_live_tail` is True, `from` stays anchored to `end - 24h` while `to` is left
        open so mixed read+write runs (M10) still see both the snapshot and newly ingested spans.
        """
        self._window_end = end
        self._window_include_live_tail = include_live_tail

    @abstractmethod
    def ingest_config(self) -> IngestConfig: ...

    @abstractmethod
    def reset(self) -> None: ...

    @abstractmethod
    def start(self) -> None: ...

    @abstractmethod
    def stop(self) -> None: ...

    @abstractmethod
    def wait_ready(self, timeout_secs: float = 180.0) -> float: ...

    @abstractmethod
    def list_traces(self, *, name_filter: str | None = None, limit: int = 50) -> ApiResult: ...

    @abstractmethod
    def get_trace(self, trace_id: str) -> ApiResult: ...

    @abstractmethod
    def analytics_by_model(self, *, timeout_secs: float = 60.0) -> ApiResult: ...

    @abstractmethod
    def search_spans(
        self, term: str, *, limit: int = 50, timeout_secs: float = 120.0
    ) -> ApiResult: ...

    @abstractmethod
    def memory_bytes(self) -> int: ...

    @abstractmethod
    def disk_bytes(self) -> int: ...

    @abstractmethod
    def disk_breakdown_bytes(self) -> dict[str, int]: ...

    @abstractmethod
    def settle_compaction(
        self, *, timeout_secs: float = 1500.0, poll_interval_secs: float = 30.0
    ) -> dict[str, Any]: ...

    @abstractmethod
    def footprint(self) -> dict[str, object]: ...

    @abstractmethod
    def version_info(self) -> dict[str, object]: ...

    @abstractmethod
    def save_snapshot(self, dest_dir: Path) -> None:
        """Stop the tool and copy its settled on-disk state into `dest_dir`."""

    @abstractmethod
    def restore_snapshot(self, src_dir: Path) -> None:
        """Reset the tool and restore its on-disk state from `src_dir` (left stopped)."""

    def settle(self) -> None:
        """Short settle step before measuring immediate disk usage (M6)."""
        time.sleep(5)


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
        from_ts, to_ts = _utc_window_24h(self._window_end)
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


class DockerComposeAdapter(ToolAdapter):
    compose_dir: Path
    project_name: str
    service_name: str | None = None

    def __init__(
        self,
        target: Target,
        repo_root: Path,
        profile: str = "default",
        *,
        cpus: float | None = None,
        memory: str | None = None,
    ) -> None:
        super().__init__(target, repo_root, profile)
        self.cpus = cpus
        self.memory = memory

    def _override_file(self) -> Path | None:
        needs_small = self.name == "cetra-docker" and self.profile == "small"
        if (
            self.cpus is None and self.memory is None and not needs_small
        ) or self.service_name is None:
            return None
        override = Path(f"/tmp/{self.project_name}-limits.yml")
        lines = ["services:", f"  {self.service_name}:"]
        if self.cpus is not None:
            lines.append(f"    cpus: {self.cpus}")
        if self.memory is not None:
            lines.append(f'    mem_limit: "{self.memory}"')
        if needs_small:
            small_toml = (
                self.repo_root / "tools" / "bench" / "platform" / "setups" / "cetra" / "small.toml"
            )
            lines.append("    volumes:")
            lines.append(f"      - {small_toml}:/etc/cetra/small.toml:ro")
            lines.append('    command: ["serve", "--config", "/etc/cetra/small.toml"]')
        override.write_text("\n".join(lines) + "\n")
        return override

    def _compose(self, args: list[str], *, check: bool = True) -> str:
        cmd = [
            *self.target.docker_prefix(),
            "compose",
            "-p",
            self.project_name,
            "-f",
            str(self.compose_dir / "docker-compose.yml"),
        ]
        override = self._override_file()
        if override is not None:
            cmd.extend(["-f", str(override)])
        cmd.extend(args)
        return self.target.run(cmd, cwd=self.compose_dir, check=check).stdout

    def reset(self) -> None:
        self._compose(["down", "-v", "--remove-orphans"], check=False)

    def start(self) -> None:
        self._compose(["up", "-d"])

    def stop(self) -> None:
        self._compose(["down", "--remove-orphans"], check=False)

    def memory_bytes(self) -> int:
        ps = self._compose(["ps", "-q"], check=False).strip().splitlines()
        cids = [c.strip() for c in ps if c.strip()]
        if not cids:
            return 0
        res = self.target.run(
            [
                *self.target.docker_prefix(),
                "stats",
                "--no-stream",
                "--format",
                "{{.MemUsage}}",
                *cids,
            ],
            check=False,
        )
        total = 0
        for line in res.stdout.splitlines():
            if line.strip():
                total += parse_docker_mem_bytes(line)
        return total

    def _volume_mountpoints(self) -> dict[str, Path]:
        res = self.target.run(
            [
                *self.target.docker_prefix(),
                "volume",
                "ls",
                "-q",
                "--filter",
                f"label=com.docker.compose.project={self.project_name}",
            ],
            check=False,
        )
        out: dict[str, Path] = {}
        for vol in res.stdout.splitlines():
            vol = vol.strip()
            if not vol:
                continue
            mp = self.target.run(
                [
                    *self.target.docker_prefix(),
                    "volume",
                    "inspect",
                    "-f",
                    "{{.Mountpoint}}",
                    vol,
                ],
                check=False,
            ).stdout.strip()
            if mp:
                short = vol.removeprefix(f"{self.project_name}_")
                out[short] = Path(mp)
        return out

    def disk_bytes(self) -> int:
        total = 0
        for mp in self._volume_mountpoints().values():
            total += _du_path_bytes(self.target, mp, use_sudo=True)
        return total

    def disk_breakdown_bytes(self) -> dict[str, int]:
        breakdown: dict[str, int] = {}
        total = 0
        for name, mp in sorted(self._volume_mountpoints().items()):
            sz = _du_path_bytes(self.target, mp, use_sudo=True)
            breakdown[name] = sz
            total += sz
        breakdown["total"] = total
        return breakdown

    def _compose_images(self) -> list[dict[str, Any]]:
        raw = self._compose(["images", "--format", "json"], check=False).strip()
        if not raw:
            return []
        images: list[dict[str, Any]] = []
        if raw.startswith("["):
            parsed = json.loads(raw)
            if isinstance(parsed, list):
                images = parsed
        else:
            for line in raw.splitlines():
                if line.strip():
                    images.append(json.loads(line))
        return images

    def save_snapshot(self, dest_dir: Path) -> None:
        self.stop()
        volumes = self._volume_mountpoints()
        if not volumes:
            raise RuntimeError(f"no docker volumes found for {self.project_name}")
        dest_dir.mkdir(parents=True, exist_ok=True)
        tmp_vols = dest_dir / "volumes.tmp"
        final_vols = dest_dir / "volumes"
        self.target.run(["sudo", "rm", "-rf", str(tmp_vols)])
        tmp_vols.mkdir(parents=True, exist_ok=True)
        for short_name, mp in sorted(volumes.items()):
            self.target.run(
                ["sudo", "cp", "-a", "--reflink=auto", str(mp), str(tmp_vols / short_name)]
            )
        self.target.run(["sudo", "rm", "-rf", str(final_vols)])
        self.target.run(["sudo", "mv", str(tmp_vols), str(final_vols)])

    def restore_snapshot(self, src_dir: Path) -> None:
        vols_src = src_dir / "volumes"
        if not vols_src.is_dir():
            raise RuntimeError(f"snapshot volumes missing: {vols_src}")
        self.reset()
        self._compose(["up", "--no-start"])
        volumes = self._volume_mountpoints()
        if not volumes:
            raise RuntimeError(f"compose did not create volumes for {self.project_name}")
        for short_name, mp in sorted(volumes.items()):
            src_vol = vols_src / short_name
            chk = self.target.run(["sudo", "test", "-d", str(src_vol)], check=False)
            if chk.returncode != 0:
                raise RuntimeError(f"snapshot missing volume '{short_name}' in {vols_src}")
            self.target.run(
                [
                    "sudo",
                    "sh",
                    "-c",
                    'rm -rf "$2"/* "$2"/.[!.]* "$2"/..?* && cp -a --reflink=auto "$1"/. "$2"/',
                    "--",
                    str(src_vol),
                    str(mp),
                ]
            )


class PhoenixAdapter(DockerComposeAdapter):
    name = "phoenix"
    documented_min_hardware = (
        "2 containers (Phoenix + PostgreSQL 14+); no formal minimum documented"
    )
    ADMIN_SECRET = "phoenixbenchadminsecret00000000001"
    service_name = "phoenix"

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
        self.compose_dir = repo_root / "tools" / "bench" / "platform" / "setups" / "phoenix"
        self.project_name = "cetra-bench-phoenix"

    def ingest_config(self) -> IngestConfig:
        return IngestConfig(
            endpoint=f"http://{self.target.host}:6006/v1/traces",
            headers=[f"Authorization: Bearer {self.ADMIN_SECRET}"],
        )

    def wait_ready(self, timeout_secs: float = 120.0) -> float:
        t0 = time.perf_counter()
        deadline = t0 + timeout_secs
        while time.perf_counter() < deadline:
            res = self.list_traces(limit=1)
            if res.status == 200:
                return (time.perf_counter() - t0) * 1000.0
            time.sleep(0.25)
        raise RuntimeError(f"phoenix did not become ready within {timeout_secs}s")

    def list_traces(self, *, name_filter: str | None = None, limit: int = 50) -> ApiResult:
        start_iso, end_iso = _utc_window_24h(self._window_end)
        filter_cond = (
            f"parent_id is None and name == '{name_filter}'" if name_filter else "parent_id is None"
        )
        query = """
        query BenchTraces($first: Int!, $timeRange: TimeRange, $filterCondition: String) {
          projects(first: 1) {
            edges {
              node {
                spans(
                  first: $first
                  sort: { col: startTime, dir: desc }
                  timeRange: $timeRange
                  filterCondition: $filterCondition
                ) {
                  edges {
                    node {
                      context { traceId spanId }
                      name
                      startTime
                      endTime
                    }
                  }
                }
              }
            }
          }
        }
        """
        time_range: dict[str, str] = {"start": start_iso}
        if self._window_end is not None and not self._window_include_live_tail:
            time_range["end"] = end_iso
        variables: dict[str, Any] = {
            "first": limit,
            "timeRange": time_range,
            "filterCondition": filter_cond,
        }
        status, ms, data, err = http_json(
            "POST",
            f"http://{self.target.host}:6006/graphql",
            headers={"Authorization": f"Bearer {self.ADMIN_SECRET}"},
            body={"query": query, "variables": variables},
        )
        if status != 200 or not isinstance(data, dict) or data.get("errors"):
            return ApiResult(status, ms, 0, [], err or str(data.get("errors") if data else ""))
        projects = data.get("data", {}).get("projects", {}).get("edges", [])
        if not projects:
            return ApiResult(status, ms, 0, [])
        edges = projects[0].get("node", {}).get("spans", {}).get("edges", [])
        trace_ids = [
            str(e["node"]["context"]["traceId"])
            for e in edges
            if isinstance(e, dict) and "node" in e
        ]
        return ApiResult(status, ms, len(edges), trace_ids)

    def get_trace(self, trace_id: str) -> ApiResult:
        query = """
        query BenchTraceDetail($traceId: ID!) {
          projects(first: 1) {
            edges {
              node {
                trace(traceId: $traceId) {
                  traceId
                  spans(first: 100) {
                    edges {
                      node {
                        name
                        context { spanId }
                        parentId
                        startTime
                        endTime
                        attributes
                      }
                    }
                  }
                }
              }
            }
          }
        }
        """
        status, ms, data, err = http_json(
            "POST",
            f"http://{self.target.host}:6006/graphql",
            headers={"Authorization": f"Bearer {self.ADMIN_SECRET}"},
            body={"query": query, "variables": {"traceId": trace_id}},
        )
        if status != 200 or not isinstance(data, dict) or data.get("errors"):
            return ApiResult(status, ms, 0, [], err or str(data.get("errors") if data else ""))
        projects = data.get("data", {}).get("projects", {}).get("edges", [])
        if not projects:
            return ApiResult(status, ms, 0, [])
        trace = projects[0].get("node", {}).get("trace")
        if not trace:
            return ApiResult(404, ms, 0, [], "trace not found")
        edges = trace.get("spans", {}).get("edges", [])
        return ApiResult(status, ms, len(edges), [trace_id])

    def analytics_by_model(self, *, timeout_secs: float = 60.0) -> ApiResult:
        """Phoenix v22 GraphQL dashboard rollup (project-level; no native GROUP BY model)."""
        start_iso, end_iso = _utc_window_24h(self._window_end)
        query = """
        query BenchProjectAnalytics($timeRange: TimeRange) {
          projects(first: 1) {
            edges {
              node {
                recordCount(timeRange: $timeRange)
                traceCount(timeRange: $timeRange)
                tokenCountTotal(timeRange: $timeRange)
                costSummary(timeRange: $timeRange) {
                  total { tokens cost }
                }
                spanLatencyMsQuantile(probability: 0.95, timeRange: $timeRange)
              }
            }
          }
        }
        """
        variables = {"timeRange": {"start": start_iso, "end": end_iso}}
        status, ms, data, err = http_json(
            "POST",
            f"http://{self.target.host}:6006/graphql",
            headers={"Authorization": f"Bearer {self.ADMIN_SECRET}"},
            body={"query": query, "variables": variables},
            timeout=timeout_secs,
        )
        if status != 200 or not isinstance(data, dict) or data.get("errors"):
            return ApiResult(
                status,
                ms,
                0,
                [],
                err or str(data.get("errors") if data else ""),
                {"grouped_by_model": False},
            )
        projects = data.get("data", {}).get("projects", {}).get("edges", [])
        if not projects:
            return ApiResult(status, ms, 0, [], None, {"grouped_by_model": False})
        node = projects[0].get("node", {})
        rec_count = int(node.get("recordCount") or 0)
        return ApiResult(
            status,
            ms,
            1 if rec_count > 0 else 0,
            [],
            None,
            {"grouped_by_model": False, "summary": node},
        )

    def search_spans(self, term: str, *, limit: int = 50, timeout_secs: float = 120.0) -> ApiResult:
        start_iso, end_iso = _utc_window_24h(self._window_end)
        escaped = term.replace("\\", "\\\\").replace("'", "\\'")
        filter_cond = (
            f"'{escaped}' in input.value or '{escaped}' in output.value "
            f"or '{escaped}' in llm.input_messages"
        )
        query = """
        query BenchSpanSearch($first: Int!, $timeRange: TimeRange, $filterCondition: String) {
          projects(first: 1) {
            edges {
              node {
                spans(
                  first: $first
                  sort: { col: startTime, dir: desc }
                  timeRange: $timeRange
                  filterCondition: $filterCondition
                ) {
                  edges {
                    node {
                      context { traceId spanId }
                      name
                      startTime
                    }
                  }
                }
              }
            }
          }
        }
        """
        time_range: dict[str, str] = {"start": start_iso}
        if self._window_end is not None and not self._window_include_live_tail:
            time_range["end"] = end_iso
        variables: dict[str, Any] = {
            "first": limit,
            "timeRange": time_range,
            "filterCondition": filter_cond,
        }
        meta = {
            "endpoint": "/graphql (Project.spans)",
            "columns_searched": ["input.value", "output.value", "llm.input_messages"],
            "filter_condition": filter_cond,
        }
        status, ms, data, err = http_json(
            "POST",
            f"http://{self.target.host}:6006/graphql",
            headers={"Authorization": f"Bearer {self.ADMIN_SECRET}"},
            body={"query": query, "variables": variables},
            timeout=timeout_secs,
        )
        if status != 200 or not isinstance(data, dict) or data.get("errors"):
            return ApiResult(
                status, ms, 0, [], err or str(data.get("errors") if data else ""), meta
            )
        projects = data.get("data", {}).get("projects", {}).get("edges", [])
        if not projects:
            return ApiResult(status, ms, 0, [], None, meta)
        edges = projects[0].get("node", {}).get("spans", {}).get("edges", [])
        trace_ids = [
            str(e["node"]["context"]["traceId"])
            for e in edges
            if isinstance(e, dict) and "node" in e
        ]
        return ApiResult(status, ms, len(edges), trace_ids, None, meta)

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
            "tool": "phoenix",
            "compose_file": str(self.compose_dir / "docker-compose.yml"),
            "images": self._compose_images(),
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
        from_ts, to_ts = _utc_window_24h(self._window_end)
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
        from_ts, to_ts = _utc_window_24h(self._window_end)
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
        from_ts, to_ts = _utc_window_24h(self._window_end)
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
        from_ts, to_ts = _utc_window_24h(self._window_end)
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
        from_ts, to_ts = _utc_window_24h(self._window_end)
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
        from_ts, to_ts = _utc_window_24h(self._window_end)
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
        from_ts, to_ts = _utc_window_24h(self._window_end)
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


def make_adapter(
    name: str,
    target: Target,
    repo_root: Path,
    profile: str = "default",
    *,
    cpus: float | None = None,
    memory: str | None = None,
) -> ToolAdapter:
    if name == "cetra":
        return CetraAdapter(target, repo_root, profile)
    if name == "cetra-docker":
        return CetraDockerAdapter(target, repo_root, profile, cpus=cpus, memory=memory)
    if name == "phoenix":
        return PhoenixAdapter(target, repo_root, profile, cpus=cpus, memory=memory)
    if name == "langfuse":
        return LangfuseAdapter(target, repo_root, profile)
    if name == "laminar":
        return LaminarAdapter(target, repo_root, profile)
    raise ValueError(f"unknown tool: {name}")
