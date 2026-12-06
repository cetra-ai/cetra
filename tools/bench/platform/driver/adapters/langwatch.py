"""LangWatch benchmark adapter."""

from __future__ import annotations

import functools
import time
import urllib.parse
import urllib.request
from collections.abc import Callable
from datetime import UTC, datetime, timedelta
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

_LANGWATCH_SENTINEL_MODELS: frozenset[str] = frozenset(
    {"", "unknown", "Unknown", "other", "null", "None"}
)


def quote_langwatch_term(term: str) -> str:
    """Wrap a search term in a liqe-safe quoted phrase."""
    escaped = term.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def parse_langwatch_model_rows(data: object) -> list[dict[str, Any]]:
    """Extract sorted `[{"model": ..., "count": ...}]` rows from `/api/analytics/timeseries`."""
    if not isinstance(data, dict):
        return []
    period = data.get("currentPeriod")
    if not isinstance(period, list) or not period or not isinstance(period[0], dict):
        return []
    grouped = period[0].get("metadata.model")
    if not isinstance(grouped, dict):
        return []
    rows: list[dict[str, Any]] = []
    for model, metrics in grouped.items():
        name = str(model).strip()
        if name in _LANGWATCH_SENTINEL_MODELS or not isinstance(metrics, dict):
            continue
        count = 0.0
        for v in metrics.values():
            if isinstance(v, (int, float)) and not isinstance(v, bool):
                count = float(v)
                break
        rows.append({"model": name, "count": count})
    rows.sort(key=lambda r: float(r["count"]), reverse=True)
    return rows


def _langwatch_timeseries_1h(ad: LangWatchAdapter, timeout_secs: float = 45.0) -> ApiResult:
    from_ts, to_ts = ad._window_bounds()
    url = f"http://{ad.target.host}:{ad.PORT}/api/analytics/timeseries"
    body: dict[str, Any] = {
        "startDate": from_ts,
        "endDate": to_ts,
        "series": [{"metric": "metadata.trace_id", "aggregation": "cardinality"}],
        "timeScale": 60,
        "timeZone": "UTC",
        "shouldSkipPreviousPeriod": True,
    }
    st, ms, data, err = http_json(
        "POST", url, headers=ad._headers(), body=body, timeout=timeout_secs
    )
    if st != 200 or not isinstance(data, dict):
        return ApiResult(st, ms, 0, [], err)
    period = data.get("currentPeriod", [])
    item_count = len(period) if isinstance(period, list) else 0
    return ApiResult(st, ms, item_count, [], err)


def _langwatch_deep_pagination(
    ad: LangWatchAdapter, pages: int = 10, limit: int = 50
) -> dict[str, Any]:
    scroll_id: str | None = None
    page_ms: list[float] = []
    page_items: list[int] = []
    for _ in range(pages):
        st, ms, data, err = ad._search_traces_raw(
            None, limit=limit, scroll_id=scroll_id, timeout_secs=45.0
        )
        if st != 200 or not isinstance(data, dict):
            return {"status": st, "error": err, "pages_done": len(page_ms)}
        traces = data.get("traces", [])
        page_ms.append(round(ms, 2))
        page_items.append(len(traces) if isinstance(traces, list) else 0)
        pagination = data.get("pagination")
        raw_scroll = pagination.get("scrollId") if isinstance(pagination, dict) else None
        scroll_id = str(raw_scroll) if raw_scroll else None
        if not scroll_id:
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


class LangWatchAdapter(DockerComposeAdapter):
    name = "langwatch"
    documented_min_hardware = (
        "8+ GiB RAM (Node + Workers + Go NLP + Python LangEvals + ClickHouse + Postgres + Redis)"
    )
    PORT = 5560
    API_KEY = "sk-lw-LocalDevPrivate1_LocalDevPrivateAccessTokenSecretFixedValue000000"
    PROJECT_SLUG = "local-dev-project"

    def __init__(self, target: Target, repo_root: Path, profile: str = "default") -> None:
        super().__init__(target, repo_root, profile)
        self.compose_dir = repo_root / "tools" / "bench" / "platform" / "setups" / "langwatch"
        self.project_name = "cetra-bench-langwatch"

    def _headers(self) -> dict[str, str]:
        return {
            "X-Auth-Token": self.API_KEY,
            "X-Project-Id": self.PROJECT_SLUG,
        }

    def ingest_config(self) -> IngestConfig:
        return IngestConfig(
            endpoint=f"http://{self.target.host}:{self.PORT}/api/otel/v1/traces",
            headers=[
                f"X-Auth-Token: {self.API_KEY}",
                f"X-Project-Id: {self.PROJECT_SLUG}",
            ],
            otlp_dialect="genai",
        )

    def wait_ready(self, timeout_secs: float = 300.0) -> float:
        t0 = time.perf_counter()
        deadline = t0 + timeout_secs
        base_url = f"http://{self.target.host}:{self.PORT}"
        seeded = False
        while time.perf_counter() < deadline:
            healthy = False
            try:
                req = urllib.request.Request(f"{base_url}/readyz", method="GET")
                with urllib.request.urlopen(req, timeout=5.0) as resp:
                    healthy = resp.status == 200
            except Exception:
                healthy = False

            if healthy:
                if self.list_traces(limit=1).status == 200:
                    return (time.perf_counter() - t0) * 1000.0
                if not seeded:
                    ps = self._compose(["ps", "-q", "app"], check=False).strip().splitlines()
                    app_cid = ps[0].strip() if ps else ""
                    if app_cid:
                        res = self.target.run(
                            [
                                *self.target.docker_prefix(),
                                "exec",
                                app_cid,
                                "sh",
                                "-c",
                                "cd /app/apps/tasks && pnpm --silent task storage-seed",
                            ],
                            check=False,
                        )
                        if res.returncode == 0:
                            seeded = True
                        if self.list_traces(limit=1).status == 200:
                            return (time.perf_counter() - t0) * 1000.0
            time.sleep(1.0)
        raise RuntimeError(f"langwatch did not become ready within {timeout_secs}s")

    def _window_bounds(self) -> tuple[str, str]:
        from_ts, to_ts = utc_window_24h(self._window_end)
        if self._window_end is not None and self._window_include_live_tail:
            to_ts = (datetime.now(UTC) + timedelta(minutes=1)).isoformat().replace("+00:00", "Z")
        return from_ts, to_ts

    def _search_traces_raw(
        self,
        filter_expr: str | None,
        *,
        limit: int = 50,
        scroll_id: str | None = None,
        timeout_secs: float = 60.0,
    ) -> tuple[int, float, Any, str | None]:
        from_ts, to_ts = self._window_bounds()
        body: dict[str, Any] = {
            "startDate": from_ts,
            "endDate": to_ts,
            "pageSize": limit,
        }
        if filter_expr is not None:
            body["filter"] = filter_expr
        if scroll_id is not None:
            body["scrollId"] = scroll_id
        url = f"http://{self.target.host}:{self.PORT}/api/traces/search"
        return http_json("POST", url, headers=self._headers(), body=body, timeout=timeout_secs)

    def _search_traces_result(
        self,
        filter_expr: str | None,
        *,
        limit: int = 50,
        timeout_secs: float = 60.0,
        meta: dict[str, Any] | None = None,
    ) -> ApiResult:
        st, ms, data, err = self._search_traces_raw(
            filter_expr, limit=limit, timeout_secs=timeout_secs
        )
        if st != 200 or not isinstance(data, dict):
            return ApiResult(st, ms, 0, [], err, meta)
        traces = data.get("traces", [])
        if not isinstance(traces, list):
            traces = []
        trace_ids = [
            str(t.get("trace_id", "")) for t in traces if isinstance(t, dict) and t.get("trace_id")
        ]
        return ApiResult(st, ms, len(traces), trace_ids, None, meta)

    def list_traces(self, *, name_filter: str | None = None, limit: int = 50) -> ApiResult:
        filter_expr = (
            f"traceName:{quote_langwatch_term(name_filter)}" if name_filter is not None else None
        )
        return self._search_traces_result(filter_expr, limit=limit)

    def get_trace(self, trace_id: str) -> ApiResult:
        quoted_id = urllib.parse.quote(trace_id, safe="")
        url = f"http://{self.target.host}:{self.PORT}/api/traces/{quoted_id}"
        st, ms, data, err = http_json("GET", url, headers=self._headers())
        if st != 200 or not isinstance(data, dict):
            return ApiResult(st, ms, 0, [], err)
        spans = data.get("spans", [])
        count = len(spans) if isinstance(spans, list) else 0
        return ApiResult(st, ms, count, [trace_id])

    def analytics_by_model(self, *, timeout_secs: float = 60.0) -> ApiResult:
        from_ts, to_ts = self._window_bounds()
        url = f"http://{self.target.host}:{self.PORT}/api/analytics/timeseries"
        body: dict[str, Any] = {
            "startDate": from_ts,
            "endDate": to_ts,
            "series": [{"metric": "metadata.trace_id", "aggregation": "cardinality"}],
            "groupBy": "metadata.model",
            "timeScale": "full",
            "timeZone": "UTC",
            "shouldSkipPreviousPeriod": True,
        }
        st, ms, data, err = http_json(
            "POST", url, headers=self._headers(), body=body, timeout=timeout_secs
        )
        if st != 200 or not isinstance(data, dict):
            return ApiResult(st, ms, 0, [], err, {"grouped_by_model": True})
        rows = parse_langwatch_model_rows(data)
        return ApiResult(
            st,
            ms,
            len(rows),
            [],
            None,
            {"grouped_by_model": True, "rows": rows[:10]},
        )

    def search_spans(self, term: str, *, limit: int = 50, timeout_secs: float = 120.0) -> ApiResult:
        return self._search_traces_result(
            quote_langwatch_term(term),
            limit=limit,
            timeout_secs=timeout_secs,
            meta={"term": term, "limit": limit, "unit": "traces"},
        )

    def extended_endpoint_runners(self, top_model: str, trace_ids: list[str]) -> EndpointRunners:
        ep_fns: dict[str, Callable[[], ApiResult]] = {
            "trace_search_photosynthesis": functools.partial(
                self.search_spans, "photosynthesis", limit=50, timeout_secs=45.0
            ),
            "dashboard_timeseries_1h": functools.partial(
                _langwatch_timeseries_1h, self, timeout_secs=45.0
            ),
            "dashboard_by_model": functools.partial(self.analytics_by_model, timeout_secs=45.0),
            "filter_errors": functools.partial(
                self._search_traces_result, "status:error", limit=50, timeout_secs=45.0
            ),
            "filter_model": functools.partial(
                self._search_traces_result,
                f"model:{quote_langwatch_term(top_model)}",
                limit=50,
                timeout_secs=45.0,
            ),
            "filter_high_latency_2s": functools.partial(
                self._search_traces_result, "duration:>2000", limit=50, timeout_secs=45.0
            ),
            "filter_user_u42": functools.partial(
                self._search_traces_result,
                'span.attribute.enduser.id:"u-42"',
                limit=50,
                timeout_secs=45.0,
            ),
            "list_traces_unfiltered": functools.partial(self.list_traces, limit=50),
            "trace_detail_30_spans": functools.partial(self.get_trace, trace_ids[0]),
        }
        return ep_fns, functools.partial(_langwatch_deep_pagination, self, pages=10, limit=50)

    def _ch_query(self, cid: str, sql: str) -> str:
        res = self.target.run(
            [
                *self.target.docker_prefix(),
                "exec",
                cid,
                "clickhouse-client",
                "--user",
                "default",
                "--password",
                "langwatch",
                "--query",
                sql,
            ],
            check=False,
        )
        return res.stdout.strip() if res.returncode == 0 else ""

    def settle_compaction(
        self, *, timeout_secs: float = 1500.0, poll_interval_secs: float = 30.0
    ) -> dict[str, Any]:
        """Trigger ClickHouse OPTIMIZE FINAL on `langwatch` and wait for merges to settle."""
        t0 = time.perf_counter()
        cids = self._compose(["ps", "-q", "clickhouse"], check=False).strip().splitlines()
        cid = cids[0].strip() if cids else ""
        optimized_tables: list[str] = []
        if cid:
            raw_tables = self._ch_query(
                cid,
                "SELECT name FROM system.tables "
                "WHERE database = 'langwatch' AND engine LIKE '%MergeTree%'",
            )
            for table in raw_tables.splitlines():
                tname = table.strip()
                if tname and tname.replace("_", "").isalnum():
                    self._ch_query(cid, f"OPTIMIZE TABLE langwatch.`{tname}` FINAL")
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
                    "FROM system.parts WHERE database = 'langwatch' AND active = 0",
                )
                act = self._ch_query(
                    cid,
                    "SELECT coalesce(sum(bytes_on_disk), 0) "
                    "FROM system.parts WHERE database = 'langwatch' AND active = 1",
                )
                mrg = self._ch_query(
                    cid, "SELECT count() FROM system.merges WHERE database = 'langwatch'"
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
            dedup_key = img.get("ID") or (img.get("Repository"), img.get("Tag"))
            if dedup_key in seen:
                continue
            seen.add(dedup_key)
            total_size += int(img.get("Size", 0))
        return {
            "services": 7,
            "containers": 7,
            "image_bytes": total_size,
            "image_mib": round(total_size / (1024**2), 1),
            "documented_min_hardware": self.documented_min_hardware,
        }

    def version_info(self) -> dict[str, object]:
        return {
            "tool": "langwatch",
            "compose_file": str(self.compose_dir / "docker-compose.yml"),
            "images": self._compose_images(),
        }
