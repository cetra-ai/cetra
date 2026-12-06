"""Base abstractions and shared utilities for platform benchmark adapters."""

from __future__ import annotations

import json
import time
import urllib.error
import urllib.request
from abc import ABC, abstractmethod
from collections.abc import Callable
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

from target import Target


@dataclass(frozen=True)
class IngestConfig:
    endpoint: str
    headers: list[str]
    otlp_dialect: str = "genai"


@dataclass(frozen=True)
class ApiResult:
    status: int
    latency_ms: float
    item_count: int
    trace_ids: list[str]
    error: str | None = None
    meta: dict[str, Any] | None = None


EndpointRunners = tuple[
    dict[str, Callable[[], ApiResult]],
    Callable[[], dict[str, Any]] | None,
]


def utc_window_24h(anchor: datetime | None = None) -> tuple[str, str]:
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


def du_path_bytes(target: Target, path: Path, *, use_sudo: bool) -> int:
    cmd = ["sudo", "du", "-sb", str(path)] if use_sudo else ["du", "-sb", str(path)]
    res = target.run(cmd, check=False)
    if res.returncode == 0 and res.stdout.strip():
        return int(res.stdout.strip().split()[0])
    return 0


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
    def extended_endpoint_runners(self, top_model: str, trace_ids: list[str]) -> EndpointRunners:
        """Return `(endpoint_callables, pagination_callable)` for Suite 3 extended endpoints.

        Precondition: `trace_ids` must be non-empty (`build_endpoint_runners` enforces this).
        """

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
            total += du_path_bytes(self.target, mp, use_sudo=True)
        return total

    def disk_breakdown_bytes(self) -> dict[str, int]:
        breakdown: dict[str, int] = {}
        total = 0
        for name, mp in sorted(self._volume_mountpoints().items()):
            sz = du_path_bytes(self.target, mp, use_sudo=True)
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
