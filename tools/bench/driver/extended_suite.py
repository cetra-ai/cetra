#!/usr/bin/env python3
"""Extended competitor benchmark suite (Search matrix + UI endpoints + 4-user concurrency)."""

from __future__ import annotations

import argparse
import functools
import json
import math
import statistics
import threading
import time
import urllib.parse
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from adapters import (
    ApiResult,
    CetraAdapter,
    LaminarAdapter,
    LangfuseAdapter,
    PhoenixAdapter,
    ToolAdapter,
    _utc_window_24h,
    http_json,
    make_adapter,
)
from target import LocalTarget

DRIVER_DIR = Path(__file__).resolve().parent
REPO_ROOT = DRIVER_DIR.parents[2]

SEARCH_MATRIX: list[tuple[str, str, str]] = [
    ("selective_ascii", "photosynthesis", "0.04% selective ASCII"),
    ("common_python", "python", "2.9% common ASCII"),
    ("common_error", "error", "1.4% common ASCII"),
    ("multiword_phrase", "machine learning", "0.6% 2-word ASCII phrase"),
    (
        "long_phrase_75b",
        "As a machine learning model, I do not have personal opinions or preferences",
        "75B >64B long phrase (bypasses Cetra bloom)",
    ),
    ("short_2char", "ai", "2-char ASCII (0 trigrams)"),
    ("accented_es", "programación", "Spanish accented (>=3B ASCII run)"),
    ("cyrillic_ru", "привет", "Pure Cyrillic (cased non-ASCII)"),
    ("cjk_zh", "人工智能", "Pure CJK (caseless non-ASCII)"),
    ("miss_ascii", "cetra_nonexistent_needle_9x7z", "Absent ASCII miss"),
    ("miss_cjk", "不存在的测试查询词九七", "Absent CJK miss"),
    (
        "miss_long_84b",
        "NullPointerException: cannot dereference widget_factory_v7 at line 48291 in shard_09",
        "84B >64B absent error paste",
    ),
]


def percentile(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = (len(s) - 1) * p / 100.0
    lo = math.floor(idx)
    hi = math.ceil(idx)
    if lo == hi:
        return round(s[lo], 2)
    return round(s[lo] + (s[hi] - s[lo]) * (idx - lo), 2)


def measure_endpoint(
    fn: Callable[[], ApiResult],
    *,
    warm_iters: int = 5,
    max_budget_secs: float = 25.0,
) -> dict[str, Any]:
    cold = fn()
    if cold.status != 200:
        return {
            "status": cold.status,
            "error": cold.error,
            "cold_ms": round(cold.latency_ms, 2),
            "items": cold.item_count,
            "warm_p50_ms": None,
            "warm_p95_ms": None,
            "warm_samples": [],
            "meta": cold.meta,
        }
    effective_iters = warm_iters
    if cold.latency_ms > 10000.0:
        effective_iters = 1
    elif cold.latency_ms > 3000.0:
        effective_iters = min(warm_iters, 2)
    elif cold.latency_ms > 1000.0:
        effective_iters = min(warm_iters, 3)

    samples: list[float] = []
    errors = 0
    last_err: str | None = None
    items = cold.item_count
    t_start = time.perf_counter()
    for _ in range(effective_iters):
        if samples and (time.perf_counter() - t_start) > max_budget_secs:
            break
        r = fn()
        if r.status == 200:
            samples.append(round(r.latency_ms, 2))
            items = r.item_count
        else:
            errors += 1
            last_err = r.error or f"HTTP {r.status}"
    return {
        "status": 200 if errors == 0 else 500,
        "errors": errors,
        "error": last_err,
        "cold_ms": round(cold.latency_ms, 2),
        "warm_p50_ms": round(statistics.median(samples), 2) if samples else None,
        "warm_p95_ms": percentile(samples, 95) if samples else None,
        "warm_samples": samples,
        "items": items,
        "meta": cold.meta,
    }


def _cetra_item_count(st: int, data: object) -> int:
    if st != 200 or not isinstance(data, dict):
        return 0
    items = data.get("data", data.get("items", []))
    return len(items) if isinstance(items, list) else 0


def cetra_trace_search(
    ad: CetraAdapter, term: str, limit: int = 50, timeout: float = 45.0
) -> ApiResult:
    from_ts, to_ts = _utc_window_24h(ad._window_end)
    params = {"from": from_ts, "to": to_ts, "search": term, "limit": str(limit)}
    url = (
        f"http://{ad.target.host}:8080/api/v1/projects/current/traces"
        f"?{urllib.parse.urlencode(params)}"
    )
    st, ms, data, err = http_json(
        "GET", url, headers={"Authorization": f"Bearer {ad.API_KEY}"}, timeout=timeout
    )
    return ApiResult(st, ms, _cetra_item_count(st, data), [], err)


def cetra_timeseries_1h(ad: CetraAdapter, timeout: float = 45.0) -> ApiResult:
    from_ts, to_ts = _utc_window_24h(ad._window_end)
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


def cetra_filter_spans(
    ad: CetraAdapter, expr: str, limit: int = 50, timeout: float = 45.0
) -> ApiResult:
    from_ts, to_ts = _utc_window_24h(ad._window_end)
    params = {"from": from_ts, "to": to_ts, "filter": expr, "limit": str(limit)}
    url = (
        f"http://{ad.target.host}:8080/api/v1/projects/current/spans"
        f"?{urllib.parse.urlencode(params)}"
    )
    st, ms, data, err = http_json(
        "GET", url, headers={"Authorization": f"Bearer {ad.API_KEY}"}, timeout=timeout
    )
    return ApiResult(st, ms, _cetra_item_count(st, data), [], err)


def cetra_filter_traces(
    ad: CetraAdapter, expr: str, limit: int = 50, timeout: float = 45.0
) -> ApiResult:
    from_ts, to_ts = _utc_window_24h(ad._window_end)
    params = {"from": from_ts, "to": to_ts, "filter": expr, "limit": str(limit)}
    url = (
        f"http://{ad.target.host}:8080/api/v1/projects/current/traces"
        f"?{urllib.parse.urlencode(params)}"
    )
    st, ms, data, err = http_json(
        "GET", url, headers={"Authorization": f"Bearer {ad.API_KEY}"}, timeout=timeout
    )
    return ApiResult(st, ms, _cetra_item_count(st, data), [], err)


def cetra_deep_pagination(ad: CetraAdapter, pages: int = 10, limit: int = 50) -> dict[str, Any]:
    from_ts, to_ts = _utc_window_24h(ad._window_end)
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


def laminar_trace_search(
    ad: LaminarAdapter, term: str, limit: int = 50, timeout: float = 45.0
) -> ApiResult:
    from_ts, to_ts = _utc_window_24h(ad._window_end)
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


def laminar_timeseries_1h(ad: LaminarAdapter, timeout: float = 45.0) -> ApiResult:
    from_ts, to_ts = _utc_window_24h(ad._window_end)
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


def laminar_filter_endpoint(
    ad: LaminarAdapter,
    kind: str,
    col: str,
    op: str,
    val: str,
    limit: int = 50,
    timeout: float = 45.0,
) -> ApiResult:
    from_ts, to_ts = _utc_window_24h(ad._window_end)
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


def laminar_deep_pagination(ad: LaminarAdapter, pages: int = 10, limit: int = 50) -> dict[str, Any]:
    from_ts, to_ts = _utc_window_24h(ad._window_end)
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


def langfuse_trace_search(
    ad: LangfuseAdapter, term: str, limit: int = 50, timeout: float = 45.0
) -> ApiResult:
    from_ts, to_ts = _utc_window_24h(ad._window_end)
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
        f"http://{ad.target.host}:3000/api/public/v2/observations"
        f"?{urllib.parse.urlencode(params)}"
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


def langfuse_timeseries_1h(ad: LangfuseAdapter, timeout: float = 45.0) -> ApiResult:
    from_ts, to_ts = _utc_window_24h(ad._window_end)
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


def langfuse_obs_query(
    ad: LangfuseAdapter, extra: dict[str, str], limit: int = 50, timeout: float = 45.0
) -> ApiResult:
    from_ts, to_ts = _utc_window_24h(ad._window_end)
    params = {
        "fromStartTime": from_ts,
        "toStartTime": to_ts,
        "limit": str(limit),
        "fields": "core,basic",
    }
    params.update(extra)
    url = (
        f"http://{ad.target.host}:3000/api/public/v2/observations"
        f"?{urllib.parse.urlencode(params)}"
    )
    st, ms, data, err = http_json(
        "GET", url, headers={"Authorization": ad._auth_header}, timeout=timeout
    )
    items = data.get("data", []) if (st == 200 and isinstance(data, dict)) else []
    return ApiResult(st, ms, len(items) if isinstance(items, list) else 0, [], err)


def langfuse_deep_pagination(
    ad: LangfuseAdapter, pages: int = 10, limit: int = 50
) -> dict[str, Any]:
    from_ts, to_ts = _utc_window_24h(ad._window_end)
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


def build_endpoint_runners(
    ad: ToolAdapter,
    top_model: str,
    trace_ids: list[str],
) -> tuple[dict[str, Callable[[], ApiResult]], Callable[[], dict[str, Any]] | None]:
    """Return `(endpoint_callables, pagination_callable)` for `ad`."""
    if isinstance(ad, CetraAdapter):
        ep_fns: dict[str, Callable[[], ApiResult]] = {
            "trace_search_photosynthesis": functools.partial(
                cetra_trace_search, ad, "photosynthesis"
            ),
            "dashboard_timeseries_1h": functools.partial(cetra_timeseries_1h, ad),
            "dashboard_by_model": functools.partial(ad.analytics_by_model, timeout_secs=45.0),
            "filter_errors": functools.partial(cetra_filter_spans, ad, "status = 'error'"),
            "filter_model": functools.partial(cetra_filter_spans, ad, f"model = '{top_model}'"),
            "filter_high_latency_2s": functools.partial(
                cetra_filter_spans, ad, "duration_ns > 2000000000"
            ),
            "filter_user_u42": functools.partial(cetra_filter_traces, ad, "user_id = 'u-42'"),
            "list_traces_unfiltered": functools.partial(ad.list_traces, limit=50),
            "trace_detail_30_spans": functools.partial(ad.get_trace, trace_ids[0]),
        }
        return ep_fns, functools.partial(cetra_deep_pagination, ad, pages=10, limit=50)

    if isinstance(ad, LaminarAdapter):
        ep_fns = {
            "trace_search_photosynthesis": functools.partial(
                laminar_trace_search, ad, "photosynthesis"
            ),
            "dashboard_timeseries_1h": functools.partial(laminar_timeseries_1h, ad),
            "dashboard_by_model": functools.partial(ad.analytics_by_model, timeout_secs=45.0),
            "filter_errors": functools.partial(
                laminar_filter_endpoint, ad, "spans", "status", "eq", "error"
            ),
            "filter_model": functools.partial(
                laminar_filter_endpoint, ad, "spans", "model", "eq", top_model
            ),
            "filter_high_latency_2s": functools.partial(
                laminar_filter_endpoint, ad, "spans", "duration", "gt", "2.0"
            ),
            "filter_user_u42": functools.partial(
                laminar_filter_endpoint, ad, "traces", "user_id", "eq", "u-42"
            ),
            "list_traces_unfiltered": functools.partial(ad.list_traces, limit=50),
            "trace_detail_30_spans": functools.partial(ad.get_trace, trace_ids[0]),
        }
        return ep_fns, functools.partial(laminar_deep_pagination, ad, pages=10, limit=50)

    if isinstance(ad, LangfuseAdapter):
        ep_fns = {
            "trace_search_photosynthesis": functools.partial(
                langfuse_trace_search, ad, "photosynthesis"
            ),
            "dashboard_timeseries_1h": functools.partial(langfuse_timeseries_1h, ad),
            "dashboard_by_model": functools.partial(ad.analytics_by_model, timeout_secs=45.0),
            "filter_errors": functools.partial(langfuse_obs_query, ad, {"level": "ERROR"}),
            "filter_model": functools.partial(
                langfuse_obs_query,
                ad,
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
                langfuse_obs_query,
                ad,
                {
                    "filter": json.dumps(
                        [{"type": "number", "column": "latency", "operator": ">", "value": 2.0}]
                    )
                },
            ),
            "filter_user_u42": functools.partial(
                langfuse_obs_query, ad, {"isRootObservation": "true", "userId": "u-42"}
            ),
            "list_traces_unfiltered": functools.partial(ad.list_traces, limit=50),
            "trace_detail_30_spans": functools.partial(ad.get_trace, trace_ids[0]),
        }
        return ep_fns, functools.partial(langfuse_deep_pagination, ad, pages=10, limit=50)

    if isinstance(ad, PhoenixAdapter):
        ep_fns = {
            "dashboard_by_model": functools.partial(ad.analytics_by_model, timeout_secs=60.0),
            "list_traces_unfiltered": functools.partial(ad.list_traces, limit=50),
            "trace_detail_30_spans": functools.partial(ad.get_trace, trace_ids[0]),
        }
        return ep_fns, None

    raise ValueError(f"unsupported adapter: {type(ad).__name__}")


def run_concurrency_test(
    ad: ToolAdapter,
    trace_ids: list[str],
    *,
    workers: int = 4,
    duration_secs: float = 15.0,
) -> dict[str, Any]:
    stop_at = time.perf_counter() + duration_secs
    lock = threading.Lock()
    latencies: dict[str, list[float]] = {"list": [], "detail": [], "analytics": [], "search": []}
    errors: dict[str, int] = {"list": 0, "detail": 0, "analytics": 0, "search": 0}
    peak_rss = [ad.memory_bytes()]

    schedule = ["list"] * 8 + ["detail"] * 6 + ["analytics"] * 3 + ["search"] * 3

    def worker_fn(wid: int) -> None:
        step = wid * 5
        while time.perf_counter() < stop_at:
            kind = schedule[step % len(schedule)]
            step += 1
            if kind == "list":
                r = ad.list_traces(limit=50)
            elif kind == "detail":
                tid = trace_ids[step % len(trace_ids)]
                r = ad.get_trace(tid)
            elif kind == "analytics":
                r = ad.analytics_by_model(timeout_secs=30.0)
            else:
                r = ad.search_spans("photosynthesis", limit=50, timeout_secs=30.0)
            with lock:
                if r.status == 200:
                    latencies[kind].append(r.latency_ms)
                else:
                    errors[kind] += 1

    def rss_sampler() -> None:
        while time.perf_counter() < stop_at:
            rss = ad.memory_bytes()
            if rss > peak_rss[0]:
                peak_rss[0] = rss
            time.sleep(1.0)

    t0 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=workers + 1) as pool:
        futs = [pool.submit(worker_fn, i) for i in range(workers)]
        futs.append(pool.submit(rss_sampler))
        for f in futs:
            f.result()
    elapsed = time.perf_counter() - t0
    total_ok = sum(len(v) for v in latencies.values())
    total_err = sum(errors.values())
    by_kind = {}
    for k, vals in latencies.items():
        by_kind[k] = {
            "count": len(vals),
            "errors": errors[k],
            "p50_ms": round(statistics.median(vals), 2) if vals else None,
            "p95_ms": percentile(vals, 95) if vals else None,
        }
    return {
        "workers": workers,
        "duration_secs": round(elapsed, 2),
        "total_ok": total_ok,
        "total_errors": total_err,
        "rps": round(total_ok / elapsed, 2) if elapsed > 0 else 0.0,
        "peak_rss_mib": round(peak_rss[0] / (1024**2), 1),
        "by_kind": by_kind,
    }


def detect_top_model(ad: ToolAdapter) -> str:
    res = ad.analytics_by_model(timeout_secs=45.0)
    if res.status == 200 and isinstance(res.meta, dict):
        rows = res.meta.get("rows", [])
        if isinstance(rows, list):
            for r in rows:
                if isinstance(r, dict):
                    for key in ("group", "model", "providedModelName"):
                        v = r.get(key)
                        if isinstance(v, str) and v and v not in ("other", "null", "None"):
                            return v
    return "gpt-4o"


def run_tool(
    tool: str,
    out_dir: Path,
    *,
    snapshots_dir: Path,
    limit: int = 500,
    conc_workers: int = 4,
    conc_secs: float = 15.0,
) -> dict[str, Any]:
    snap_dir = snapshots_dir / f"{tool}-default"
    snap_meta = json.loads((snap_dir / "snapshot.json").read_text())
    window_end = datetime.fromisoformat(snap_meta["snapshot_end_utc"].replace("Z", "+00:00"))
    trace_ids: list[str] = snap_meta.get("thirty_span_trace_ids", [])

    target = LocalTarget()
    ad = make_adapter(tool, target, REPO_ROOT, profile="default")

    print(f"\n==================== {tool.upper()} ====================", flush=True)
    t_boot = time.perf_counter()
    ad.restore_snapshot(snap_dir)
    ad.start()
    ready_ms = ad.wait_ready(timeout_secs=240.0)
    ad.set_query_window(window_end, include_live_tail=False)
    restore_s = round(time.perf_counter() - t_boot, 2)
    idle_rss_mib = round(ad.memory_bytes() / (1024**2), 1)
    print(
        f"[{tool}] restored + ready in {restore_s}s "
        f"(ready={ready_ms:.0f}ms, rss={idle_rss_mib} MiB)",
        flush=True,
    )

    result: dict[str, Any] = {
        "tool": tool,
        "timestamp_utc": datetime.now(UTC).isoformat(),
        "limit": limit,
        "restore_secs": restore_s,
        "ready_ms": round(ready_ms, 1),
        "idle_rss_mib": idle_rss_mib,
        "search_matrix": {},
        "endpoints": {},
        "concurrency": {},
    }

    try:
        top_model = "claude-sonnet-4" if tool == "phoenix" else detect_top_model(ad)
        result["top_model"] = top_model
        print(f"[{tool}] top_model={top_model}", flush=True)

        print(f"[{tool}] --- Search Matrix ({len(SEARCH_MATRIX)} queries) ---", flush=True)
        s_timeout = 120.0 if tool == "phoenix" else 45.0
        s_warm = 2 if tool == "phoenix" else 5
        s_budget = 130.0 if tool == "phoenix" else 25.0
        for key, term, desc in SEARCH_MATRIX:
            m = measure_endpoint(
                functools.partial(ad.search_spans, term, limit=limit, timeout_secs=s_timeout),
                warm_iters=s_warm,
                max_budget_secs=s_budget,
            )
            m["term"] = term
            m["desc"] = desc
            result["search_matrix"][key] = m
            print(
                f"  search/{key:18} status={m['status']} items={m['items']:3} "
                f"cold={m['cold_ms']}ms p50={m['warm_p50_ms']}ms p95={m['warm_p95_ms']}ms"
                + (f" err={m['error']}" if m.get("error") else ""),
                flush=True,
            )

        print(f"[{tool}] --- Additional UI / API Endpoints ---", flush=True)
        ep_fns, pag_fn = build_endpoint_runners(ad, top_model, trace_ids)

        for ep_name, fn in ep_fns.items():
            m = measure_endpoint(fn, warm_iters=7, max_budget_secs=25.0)
            result["endpoints"][ep_name] = m
            print(
                f"  ep/{ep_name:28} status={m['status']} items={m['items']:3} "
                f"cold={m['cold_ms']}ms p50={m['warm_p50_ms']}ms p95={m['warm_p95_ms']}ms"
                + (f" err={m['error']}" if m.get("error") else ""),
                flush=True,
            )

        if pag_fn is not None:
            pag = pag_fn()
            result["endpoints"]["deep_pagination_10p"] = pag
            print(
                f"  ep/deep_pagination_10p          status={pag.get('status')} "
                f"p1={pag.get('p1_ms')}ms p5={pag.get('p5_ms')}ms "
                f"p10={pag.get('p10_ms')}ms total={pag.get('total_ms')}ms",
                flush=True,
            )

        print(
            f"[{tool}] --- {conc_workers}-User Concurrent Mixed Load ({conc_secs:.0f}s) ---",
            flush=True,
        )
        conc = run_concurrency_test(
            ad, trace_ids, workers=conc_workers, duration_secs=conc_secs
        )
        result["concurrency"] = conc
        print(
            f"  conc({conc_workers}w/{conc_secs:.0f}s): rps={conc['rps']} "
            f"ok={conc['total_ok']} err={conc['total_errors']} "
            f"peak_rss={conc['peak_rss_mib']} MiB | "
            + ", ".join(
                f"{k}={v['p50_ms']}/{v['p95_ms']}ms(n={v['count']})"
                for k, v in conc["by_kind"].items()
            ),
            flush=True,
        )
    finally:
        ad.stop()

    out_path = out_dir / f"results-{tool}.json"
    out_path.write_text(json.dumps(result, indent=2))
    print(f"[{tool}] saved {out_path}", flush=True)
    return result


def main() -> int:
    ap = argparse.ArgumentParser(
        description="Extended 1M-span search matrix, UI endpoints, and concurrent load suite."
    )
    ap.add_argument("--tools", default="cetra,laminar,langfuse")
    ap.add_argument("--out", default=str(REPO_ROOT / "target/bench-results/extended-1m"))
    ap.add_argument("--snapshots-dir", default=str(REPO_ROOT / "target/bench-snapshots"))
    ap.add_argument("--limit", type=int, default=500)
    ap.add_argument("--conc-workers", type=int, default=4)
    ap.add_argument("--conc-secs", type=float, default=15.0)
    args = ap.parse_args()
    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    snapshots_dir = Path(args.snapshots_dir).expanduser().resolve()
    for t in [x.strip() for x in args.tools.split(",") if x.strip()]:
        run_tool(
            t,
            out_dir,
            snapshots_dir=snapshots_dir,
            limit=args.limit,
            conc_workers=args.conc_workers,
            conc_secs=args.conc_secs,
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
