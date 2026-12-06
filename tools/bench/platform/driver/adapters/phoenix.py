"""Arize Phoenix benchmark adapter."""

from __future__ import annotations

import functools
import time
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
        start_iso, end_iso = utc_window_24h(self._window_end)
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
        start_iso, end_iso = utc_window_24h(self._window_end)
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
        start_iso, end_iso = utc_window_24h(self._window_end)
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

    def extended_endpoint_runners(self, top_model: str, trace_ids: list[str]) -> EndpointRunners:
        del top_model
        ep_fns: dict[str, Callable[[], ApiResult]] = {
            "dashboard_by_model": functools.partial(self.analytics_by_model, timeout_secs=60.0),
            "list_traces_unfiltered": functools.partial(self.list_traces, limit=50),
            "trace_detail_30_spans": functools.partial(self.get_trace, trace_ids[0]),
        }
        return ep_fns, None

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
