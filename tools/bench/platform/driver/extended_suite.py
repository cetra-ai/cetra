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
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from adapters import (
    BENCHMARK_TOOLS,
    ApiResult,
    EndpointRunners,
    ToolAdapter,
    get_tool_spec,
    make_adapter,
)
from target import LocalTarget

DRIVER_DIR = Path(__file__).resolve().parent
REPO_ROOT = DRIVER_DIR.parents[3]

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


def build_endpoint_runners(
    ad: ToolAdapter,
    top_model: str,
    trace_ids: list[str],
) -> EndpointRunners:
    """Return `(endpoint_callables, pagination_callable)` for `ad`."""
    if not trace_ids:
        raise ValueError("trace_ids must be non-empty")
    return ad.extended_endpoint_runners(top_model, trace_ids)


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
    spec = get_tool_spec(tool)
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
        top_model = spec.default_top_model_override or detect_top_model(ad)
        result["top_model"] = top_model
        print(f"[{tool}] top_model={top_model}", flush=True)

        print(f"[{tool}] --- Search Matrix ({len(SEARCH_MATRIX)} queries) ---", flush=True)
        s_timeout = spec.extended_search_timeout_secs
        s_warm = spec.extended_search_warm_iters
        s_budget = spec.extended_search_budget_secs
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
        conc = run_concurrency_test(ad, trace_ids, workers=conc_workers, duration_secs=conc_secs)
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


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(
        description="Extended 1M-span search matrix, UI endpoints, and concurrent load suite."
    )
    ap.add_argument("--tools", default=",".join(BENCHMARK_TOOLS))
    ap.add_argument("--out", default=str(REPO_ROOT / "target/bench-results/extended-1m"))
    ap.add_argument("--snapshots-dir", default=str(REPO_ROOT / "target/bench-snapshots"))
    ap.add_argument("--limit", type=int, default=500)
    ap.add_argument("--conc-workers", type=int, default=4)
    ap.add_argument("--conc-secs", type=float, default=15.0)
    args = ap.parse_args(argv)
    tools = [x.strip() for x in args.tools.split(",") if x.strip()]
    for t in tools:
        get_tool_spec(t)
    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    snapshots_dir = Path(args.snapshots_dir).expanduser().resolve()
    for t in tools:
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
