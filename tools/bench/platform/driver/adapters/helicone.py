"""Helicone benchmark adapter."""

from __future__ import annotations

import functools
import re
import time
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

_HELICONE_INIT_CONTAINERS: frozenset[str] = frozenset({"minio-setup", "migrations"})
_HELICONE_SENTINEL_MODELS: frozenset[str] = frozenset(
    {"", "unknown", "Unknown", "other", "null", "None"}
)
_HELICONE_USER_ID = "f76629c5-a070-4bbc-9918-64beaea48848"
_HELICONE_ORG_ID = "83635a30-5ba6-41a8-8cc6-fb7df941b24a"
_HELICONE_API_KEY = "sk-helicone-aizk36y-5yue2my-qmy5tza-n7x3aqa"
_HELICONE_API_KEY_HASH = "014c02f17208d4f521b0bad39a1d0174e015e86f925cbbcc25108ffea74fd7f2"

_HELICONE_SEED_SQL = f"""
INSERT INTO auth.users (id, email)
VALUES ('{_HELICONE_USER_ID}'::uuid, 'test@helicone.ai')
ON CONFLICT (id) DO NOTHING;

INSERT INTO public.organization (id, name, owner, has_onboarded, organization_type, tier)
VALUES (
  '{_HELICONE_ORG_ID}', 'Organization for Test', '{_HELICONE_USER_ID}',
  true, 'reseller', 'enterprise'
)
ON CONFLICT (id) DO NOTHING;

INSERT INTO public.organization_member (member, organization, org_role)
SELECT '{_HELICONE_USER_ID}'::uuid, '{_HELICONE_ORG_ID}'::uuid, 'owner'
WHERE NOT EXISTS (
  SELECT 1 FROM public.organization_member
  WHERE member = '{_HELICONE_USER_ID}'::uuid
    AND organization = '{_HELICONE_ORG_ID}'::uuid
);

INSERT INTO public.helicone_api_keys (
  api_key_hash, api_key_name, user_id, organization_id, soft_delete, key_permissions
)
SELECT
  '{_HELICONE_API_KEY_HASH}', 'Bench', '{_HELICONE_USER_ID}',
  '{_HELICONE_ORG_ID}', FALSE, 'rw'
WHERE NOT EXISTS (
  SELECT 1 FROM public.helicone_api_keys
  WHERE api_key_hash = '{_HELICONE_API_KEY_HASH}'
);

INSERT INTO public.feature_flags (org_id, feature)
SELECT '{_HELICONE_ORG_ID}'::uuid, 'hql'
WHERE NOT EXISTS (
  SELECT 1 FROM public.feature_flags
  WHERE org_id = '{_HELICONE_ORG_ID}'::uuid AND feature = 'hql'
);
"""


def filter_helicone_model_rows(rows: list[Any]) -> list[dict[str, Any]]:
    """Normalize `/v1/helicone-sql/execute` rows for `detect_top_model`, dropping sentinels."""
    out: list[dict[str, Any]] = []
    for row in rows:
        if not isinstance(row, dict):
            continue
        model = str(row.get("model", "")).strip()
        if model in _HELICONE_SENTINEL_MODELS:
            continue
        out.append({"model": model, "total_requests": row.get("total_requests", 0)})
    out.sort(key=lambda r: float(r.get("total_requests", 0) or 0), reverse=True)
    return out


def _helicone_timeseries_1h(ad: HeliconeAdapter, timeout_secs: float = 45.0) -> ApiResult:
    from_sql, to_sql = ad._window_sql_bounds()
    url = f"http://{ad.target.host}:{ad.JAWN_PORT}/v1/helicone-sql/execute"
    sql = (
        "SELECT toStartOfHour(request_created_at) AS bucket, count() AS total_requests "
        "FROM request_response_rmt "
        f"WHERE request_created_at >= '{from_sql}' AND request_created_at <= '{to_sql}' "
        "GROUP BY bucket ORDER BY bucket ASC"
    )
    st, ms, data, err = http_json(
        "POST", url, headers=ad._headers(), body={"sql": sql}, timeout=timeout_secs
    )
    if st != 200 or not isinstance(data, dict) or data.get("error"):
        err_msg = err or (str(data.get("error")) if isinstance(data, dict) else "invalid response")
        return ApiResult(st if st != 200 else 500, ms, 0, [], err_msg)
    payload = data.get("data")
    rows = payload.get("rows", []) if isinstance(payload, dict) else []
    item_count = len(rows) if isinstance(rows, list) else 0
    return ApiResult(200, ms, item_count, [], None)


def _helicone_filtered_query(
    ad: HeliconeAdapter,
    rhs_filter: dict[str, Any],
    *,
    limit: int = 50,
    timeout_secs: float = 45.0,
) -> ApiResult:
    filt: dict[str, Any] = {
        "left": ad._time_filter_node(),
        "operator": "and",
        "right": rhs_filter,
    }
    return ad._query_clickhouse(filt, limit=limit, timeout_secs=timeout_secs)


def _helicone_deep_pagination(
    ad: HeliconeAdapter, pages: int = 10, limit: int = 50
) -> dict[str, Any]:
    page_ms: list[float] = []
    page_items: list[int] = []
    filt = ad._time_filter_node()
    for page in range(pages):
        res = ad._query_clickhouse(filt, limit=limit, offset=page * limit, timeout_secs=45.0)
        if res.status != 200:
            return {"status": res.status, "error": res.error, "pages_done": len(page_ms)}
        page_ms.append(round(res.latency_ms, 2))
        page_items.append(res.item_count)
    return {
        "status": 200,
        "pages": len(page_ms),
        "p1_ms": page_ms[0] if page_ms else None,
        "p5_ms": page_ms[4] if len(page_ms) >= 5 else None,
        "p10_ms": page_ms[9] if len(page_ms) >= 10 else None,
        "total_ms": round(sum(page_ms), 2),
        "items_per_page": page_items,
    }


class HeliconeAdapter(DockerComposeAdapter):
    name = "helicone"
    documented_min_hardware = (
        "8+ GiB RAM (Jawn API + Next.js Web + ClickHouse + Postgres + MinIO + Redis + Mailhog)"
    )
    JAWN_PORT = 8585
    API_KEY = _HELICONE_API_KEY
    API_KEY_HASH = _HELICONE_API_KEY_HASH

    def __init__(self, target: Target, repo_root: Path, profile: str = "default") -> None:
        super().__init__(target, repo_root, profile)
        self.compose_dir = repo_root / "tools" / "bench" / "platform" / "setups" / "helicone"
        self.project_name = "cetra-bench-helicone"

    def _headers(self) -> dict[str, str]:
        return {"Authorization": f"Bearer {self.API_KEY}"}

    def ingest_config(self) -> IngestConfig:
        return IngestConfig(
            endpoint=f"http://{self.target.host}:{self.JAWN_PORT}/v1/trace/log-python",
            headers=[f"Authorization: Bearer {self.API_KEY}"],
            otlp_dialect="openllmetry",
        )

    def wait_ready(self, timeout_secs: float = 240.0) -> float:
        t0 = time.perf_counter()
        deadline = t0 + timeout_secs
        base_url = f"http://{self.target.host}:{self.JAWN_PORT}"
        seeded = False
        while time.perf_counter() < deadline:
            healthy = False
            try:
                req = urllib.request.Request(f"{base_url}/healthcheck", method="GET")
                with urllib.request.urlopen(req, timeout=5.0) as resp:
                    healthy = resp.status == 200
            except Exception:
                healthy = False

            if healthy:
                if self.list_traces(limit=1).status == 200:
                    return (time.perf_counter() - t0) * 1000.0
                if not seeded:
                    ps = self._compose(["ps", "-q", "db"], check=False).strip().splitlines()
                    db_cid = ps[0].strip() if ps else ""
                    if db_cid:
                        res = self.target.run(
                            [
                                *self.target.docker_prefix(),
                                "exec",
                                db_cid,
                                "psql",
                                "-v",
                                "ON_ERROR_STOP=1",
                                "-U",
                                "postgres",
                                "-d",
                                "helicone_test",
                                "-c",
                                _HELICONE_SEED_SQL,
                            ],
                            check=False,
                        )
                        if res.returncode == 0:
                            seeded = True
                        if self.list_traces(limit=1).status == 200:
                            return (time.perf_counter() - t0) * 1000.0
            time.sleep(1.0)
        raise RuntimeError(f"helicone did not become ready within {timeout_secs}s")

    def _window_bounds(self) -> tuple[str, str]:
        from_ts, to_ts = utc_window_24h(self._window_end)
        if self._window_end is None or self._window_include_live_tail:
            to_ts = (datetime.now(UTC) + timedelta(minutes=1)).isoformat().replace("+00:00", "Z")
        return from_ts, to_ts

    def _window_ms(self) -> tuple[int, int]:
        from_ts, to_ts = self._window_bounds()
        from_ms = int(datetime.fromisoformat(from_ts).timestamp() * 1000)
        to_ms = int(datetime.fromisoformat(to_ts).timestamp() * 1000)
        return from_ms, to_ms

    def _window_sql_bounds(self) -> tuple[str, str]:
        from_ts, to_ts = self._window_bounds()
        return from_ts.rstrip("Z").replace("T", " "), to_ts.rstrip("Z").replace("T", " ")

    def _time_filter_node(self) -> dict[str, Any]:
        from_ts, to_ts = utc_window_24h(self._window_end)
        if self._window_end is not None and not self._window_include_live_tail:
            return {
                "left": {"request_response_rmt": {"request_created_at": {"gte": from_ts}}},
                "operator": "and",
                "right": {"request_response_rmt": {"request_created_at": {"lte": to_ts}}},
            }
        return {"request_response_rmt": {"request_created_at": {"gte": from_ts}}}

    def _query_clickhouse(
        self,
        filt: dict[str, Any],
        *,
        limit: int = 50,
        offset: int = 0,
        timeout_secs: float = 60.0,
        meta: dict[str, Any] | None = None,
    ) -> ApiResult:
        url = f"http://{self.target.host}:{self.JAWN_PORT}/v1/request/query-clickhouse"
        body: dict[str, Any] = {
            "filter": filt,
            "offset": offset,
            "limit": limit,
            "sort": {"created_at": "desc"},
        }
        st, ms, data, err = http_json(
            "POST", url, headers=self._headers(), body=body, timeout=timeout_secs
        )
        if st == 201:
            st = 200
        if st != 200 or not isinstance(data, dict):
            return ApiResult(st, ms, 0, [], err, meta)
        rows = data.get("data", [])
        if not isinstance(rows, list):
            rows = []
        trace_ids = [
            str(
                (r.get("request_properties") or {}).get("Helicone-Session-Id")
                or r.get("request_id", "")
            )
            for r in rows
            if isinstance(r, dict)
        ]
        return ApiResult(st, ms, len(rows), trace_ids, None, meta)

    def list_traces(self, *, name_filter: str | None = None, limit: int = 50) -> ApiResult:
        if name_filter is not None:
            return _helicone_filtered_query(
                self,
                {"request_response_rmt": {"properties": {"Span-Name": {"equals": name_filter}}}},
                limit=limit,
            )
        from_ms, to_ms = self._window_ms()
        url = f"http://{self.target.host}:{self.JAWN_PORT}/v1/session/query"
        body: dict[str, Any] = {
            "search": "",
            "timeFilter": {"startTimeUnixMs": from_ms, "endTimeUnixMs": to_ms},
            "timezoneDifference": 0,
            "filter": "all",
        }
        st, ms, data, err = http_json("POST", url, headers=self._headers(), body=body)
        if st != 200 or not isinstance(data, dict):
            return ApiResult(st, ms, 0, [], err)
        rows = data.get("data", [])
        if not isinstance(rows, list):
            rows = []
        rows = rows[:limit]
        trace_ids = [
            str(r["session_id"]) for r in rows if isinstance(r, dict) and r.get("session_id")
        ]
        return ApiResult(st, ms, len(rows), trace_ids)

    def get_trace(self, trace_id: str) -> ApiResult:
        return self._query_clickhouse(
            {"request_response_rmt": {"properties": {"Helicone-Session-Id": {"equals": trace_id}}}},
            limit=100,
            timeout_secs=30.0,
        )

    def analytics_by_model(self, *, timeout_secs: float = 60.0) -> ApiResult:
        from_sql, to_sql = self._window_sql_bounds()
        url = f"http://{self.target.host}:{self.JAWN_PORT}/v1/helicone-sql/execute"
        sql = (
            "SELECT model, count() AS total_requests "
            "FROM request_response_rmt "
            f"WHERE request_created_at >= '{from_sql}' AND request_created_at <= '{to_sql}' "
            "AND model != '' "
            "GROUP BY model ORDER BY total_requests DESC LIMIT 20"
        )
        st, ms, data, err = http_json(
            "POST", url, headers=self._headers(), body={"sql": sql}, timeout=timeout_secs
        )
        if st != 200 or not isinstance(data, dict) or data.get("error"):
            err_msg = err or (
                str(data.get("error")) if isinstance(data, dict) else "invalid response"
            )
            return ApiResult(
                st if st != 200 else 500, ms, 0, [], err_msg, {"grouped_by_model": True}
            )
        payload = data.get("data")
        raw_rows = payload.get("rows", []) if isinstance(payload, dict) else []
        rows = filter_helicone_model_rows(raw_rows if isinstance(raw_rows, list) else [])
        return ApiResult(
            200,
            ms,
            len(rows),
            [],
            None,
            {"grouped_by_model": True, "rows": rows[:10]},
        )

    def search_spans(self, term: str, *, limit: int = 50, timeout_secs: float = 120.0) -> ApiResult:
        filt: dict[str, Any] = {
            "left": self._time_filter_node(),
            "operator": "and",
            "right": {
                "left": {"request_response_rmt": {"request_body": {"contains": term}}},
                "operator": "or",
                "right": {"request_response_rmt": {"response_body": {"contains": term}}},
            },
        }
        return self._query_clickhouse(
            filt,
            limit=limit,
            timeout_secs=timeout_secs,
            meta={"term": term, "limit": limit},
        )

    def extended_endpoint_runners(self, top_model: str, trace_ids: list[str]) -> EndpointRunners:
        ep_fns: dict[str, Callable[[], ApiResult]] = {
            "trace_search_photosynthesis": functools.partial(
                self.search_spans, "photosynthesis", limit=50, timeout_secs=45.0
            ),
            "dashboard_timeseries_1h": functools.partial(
                _helicone_timeseries_1h, self, timeout_secs=45.0
            ),
            "dashboard_by_model": functools.partial(self.analytics_by_model, timeout_secs=45.0),
            "filter_model": functools.partial(
                _helicone_filtered_query,
                self,
                {"request_response_rmt": {"model": {"equals": top_model}}},
                limit=50,
                timeout_secs=45.0,
            ),
            "filter_high_latency_2s": functools.partial(
                _helicone_filtered_query,
                self,
                {"request_response_rmt": {"latency": {"gt": 2000}}},
                limit=50,
                timeout_secs=45.0,
            ),
            "filter_user_u42": functools.partial(
                _helicone_filtered_query,
                self,
                {"request_response_rmt": {"user_id": {"equals": "u-42"}}},
                limit=50,
                timeout_secs=45.0,
            ),
            "list_traces_unfiltered": functools.partial(self.list_traces, limit=50),
            "trace_detail_30_spans": functools.partial(self.get_trace, trace_ids[0]),
        }
        return ep_fns, functools.partial(_helicone_deep_pagination, self, pages=10, limit=50)

    def _ch_query(self, cid: str, sql: str) -> str:
        res = self.target.run(
            [
                *self.target.docker_prefix(),
                "exec",
                cid,
                "clickhouse-client",
                "--user",
                "default",
                "--query",
                sql,
            ],
            check=False,
        )
        return res.stdout.strip() if res.returncode == 0 else ""

    def settle_compaction(
        self, *, timeout_secs: float = 1500.0, poll_interval_secs: float = 30.0
    ) -> dict[str, Any]:
        """Trigger ClickHouse OPTIMIZE FINAL on `default` database and wait for merges to settle."""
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
        seen: set[Any] = set()
        total_size = 0
        for img in images:
            service = str(img.get("Service") or "") or re.sub(
                r"-\d+$",
                "",
                str(img.get("ContainerName", "")).removeprefix(f"{self.project_name}-"),
            )
            if service in _HELICONE_INIT_CONTAINERS:
                continue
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
            "tool": "helicone",
            "compose_file": str(self.compose_dir / "docker-compose.yml"),
            "images": self._compose_images(),
        }
