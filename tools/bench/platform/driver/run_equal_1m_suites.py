#!/usr/bin/env python3
"""Run 3x 1M-span settled/mixed suite + 3x 1M-span extended search, UI & concurrency suite."""

from __future__ import annotations

import argparse
import functools
import json
import statistics
import subprocess
import sys
import time
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from adapters import BENCHMARK_TOOLS, get_tool_spec, make_adapter
from extended_suite import (
    SEARCH_MATRIX,
    build_endpoint_runners,
    detect_top_model,
    measure_endpoint,
    run_concurrency_test,
)
from target import LocalTarget

DRIVER_DIR = Path(__file__).resolve().parent
REPO_ROOT = DRIVER_DIR.parents[3]


def spread(vals: list[float]) -> dict[str, float | int]:
    if not vals:
        return {"runs": 0, "median": 0.0, "min": 0.0, "max": 0.0}
    return {
        "runs": len(vals),
        "median": round(statistics.median(vals), 2),
        "min": round(min(vals), 2),
        "max": round(max(vals), 2),
    }


def _snapshot_base_for(
    tool: str,
    snapshots_dir: Path,
    overrides: dict[str, Path],
) -> Path:
    return overrides.get(tool, snapshots_dir)


def run_suite2_wow(
    out_dir: Path,
    *,
    tools: list[str],
    runs: int,
    snapshots_dir: Path,
    snapshot_overrides: dict[str, Path],
) -> None:
    out_dir.mkdir(parents=True, exist_ok=True)
    py = sys.executable
    bench = str(DRIVER_DIR / "bench.py")

    for tool in tools:
        snap_base = _snapshot_base_for(tool, snapshots_dir, snapshot_overrides)
        search_iters = str(get_tool_spec(tool).wow_search_iters)
        print("\n============================================================", flush=True)
        print(
            f"[equal-wow-1m] START {tool} ({runs}x runs, snap={snap_base}) "
            f"at {datetime.now(UTC).isoformat()}",
            flush=True,
        )
        print("============================================================", flush=True)
        cmd = [
            py,
            "-u",
            bench,
            "--seed",
            "42",
            "wow",
            tool,
            "--out",
            str(out_dir),
            "--runs",
            str(runs),
            "--preload-spans",
            "1000000",
            "--query-iters",
            "20",
            "--search-iters",
            search_iters,
            "--mixed-query-iters",
            "30",
            "--m2-probes",
            "8",
            "--snapshot-dir",
            str(snap_base),
        ]
        subprocess.run(cmd, check=True)
        print(f"[equal-wow-1m] DONE {tool} at {datetime.now(UTC).isoformat()}", flush=True)

    subprocess.run(
        [py, "-u", bench, "summarize", str(out_dir), "--cetra-key", "cetra"],
        check=True,
    )
    print(f"[equal-wow-1m] SUMMARIZED -> {out_dir / 'summary.json'}", flush=True)


def run_extended_trial(
    tool: str,
    run_idx: int,
    out_dir: Path,
    *,
    runs: int,
    snapshots_dir: Path,
    snapshot_overrides: dict[str, Path],
    limit: int,
) -> dict[str, Any]:
    spec = get_tool_spec(tool)
    snap_base = _snapshot_base_for(tool, snapshots_dir, snapshot_overrides)
    snap_dir = snap_base / f"{tool}-default"
    snap_meta = json.loads((snap_dir / "snapshot.json").read_text())
    window_end = datetime.fromisoformat(snap_meta["snapshot_end_utc"].replace("Z", "+00:00"))
    trace_ids: list[str] = snap_meta.get("thirty_span_trace_ids", [])

    target = LocalTarget()
    ad = make_adapter(tool, target, REPO_ROOT, profile="default")

    print(
        f"\n=== [ext-1m] {tool.upper()} run {run_idx}/{runs} (limit={limit}) ===",
        flush=True,
    )
    t_boot = time.perf_counter()
    ad.restore_snapshot(snap_dir)
    ad.start()
    ready_ms = ad.wait_ready(timeout_secs=240.0)
    ad.set_query_window(window_end, include_live_tail=False)
    restore_s = round(time.perf_counter() - t_boot, 2)
    idle_rss_mib = round(ad.memory_bytes() / (1024**2), 1)
    print(
        f"[{tool} r{run_idx}] restored + ready in {restore_s}s "
        f"(ready={ready_ms:.0f}ms, rss={idle_rss_mib} MiB)",
        flush=True,
    )

    result: dict[str, Any] = {
        "tool": tool,
        "run_index": run_idx,
        "limit": limit,
        "timestamp_utc": datetime.now(UTC).isoformat(),
        "snapshot_end_utc": snap_meta["snapshot_end_utc"],
        "preload_spans": snap_meta.get("preload_spans"),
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

        # 1. 12-query Search Matrix at uniform limit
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
                f"  search/{key:18} st={m['status']} items={m['items']:3} "
                f"cold={m['cold_ms']}ms p50={m['warm_p50_ms']}ms p95={m['warm_p95_ms']}ms"
                + (f" err={m['error']}" if m.get("error") else ""),
                flush=True,
            )

        # 2. UI / API Endpoints
        ep_fns, pag_fn = build_endpoint_runners(ad, top_model, trace_ids)

        for ep_name, fn in ep_fns.items():
            m = measure_endpoint(fn, warm_iters=7, max_budget_secs=30.0)
            result["endpoints"][ep_name] = m
            print(
                f"  ep/{ep_name:28} st={m['status']} items={m['items']:3} "
                f"p50={m['warm_p50_ms']}ms p95={m['warm_p95_ms']}ms",
                flush=True,
            )

        if pag_fn is not None:
            pag = pag_fn()
            result["endpoints"]["deep_pagination_10p"] = pag
            print(
                f"  ep/deep_pagination_10p          st={pag.get('status')} "
                f"total={pag.get('total_ms')}ms",
                flush=True,
            )

        # 3. 4-User Concurrent Mixed Load (15s)
        conc = run_concurrency_test(ad, trace_ids, workers=4, duration_secs=15.0)
        result["concurrency"] = conc
        print(
            f"  conc(4w/15s): rps={conc['rps']} ok={conc['total_ok']} "
            f"err={conc['total_errors']} peak_rss={conc['peak_rss_mib']} MiB",
            flush=True,
        )
    finally:
        ad.stop()

    out_path = out_dir / f"{tool}-ext-run{run_idx}.json"
    out_path.write_text(json.dumps(result, indent=2) + "\n")
    print(f"[{tool} r{run_idx}] saved {out_path}", flush=True)
    return result


def summarize_extended(out_dir: Path, *, tools: list[str], limit: int) -> None:
    summary: dict[str, Any] = {
        "updated_utc": datetime.now(UTC).isoformat(),
        "limit": limit,
        "tools": {},
    }
    for tool in tools:
        runs = [json.loads(p.read_text()) for p in sorted(out_dir.glob(f"{tool}-ext-run*.json"))]
        if not runs:
            continue
        t_sum: dict[str, Any] = {
            "runs": len(runs),
            "restore_secs": spread([float(r["restore_secs"]) for r in runs]),
            "idle_rss_mib": spread([float(r["idle_rss_mib"]) for r in runs]),
            "search_matrix": {},
            "endpoints": {},
            "concurrency": {
                "rps": spread([float(r["concurrency"]["rps"]) for r in runs]),
                "peak_rss_mib": spread([float(r["concurrency"]["peak_rss_mib"]) for r in runs]),
                "by_kind": {},
            },
        }
        for key in runs[0]["search_matrix"]:
            p50s = [
                float(r["search_matrix"][key]["warm_p50_ms"])
                for r in runs
                if r["search_matrix"][key].get("warm_p50_ms") is not None
            ]
            p95s = [
                float(r["search_matrix"][key]["warm_p95_ms"])
                for r in runs
                if r["search_matrix"][key].get("warm_p95_ms") is not None
            ]
            colds = [
                float(r["search_matrix"][key]["cold_ms"])
                for r in runs
                if r["search_matrix"][key].get("cold_ms") is not None
            ]
            t_sum["search_matrix"][key] = {
                "items": runs[0]["search_matrix"][key]["items"],
                "statuses": [r["search_matrix"][key]["status"] for r in runs],
                "cold_ms": spread(colds),
                "warm_p50_ms": spread(p50s),
                "warm_p95_ms": spread(p95s),
            }
        for ep in runs[0]["endpoints"]:
            if ep == "deep_pagination_10p":
                t_sum["endpoints"][ep] = {
                    "total_ms": spread(
                        [
                            float(r["endpoints"][ep]["total_ms"])
                            for r in runs
                            if r["endpoints"][ep].get("total_ms") is not None
                        ]
                    ),
                    "p1_ms": spread(
                        [
                            float(r["endpoints"][ep]["p1_ms"])
                            for r in runs
                            if r["endpoints"][ep].get("p1_ms") is not None
                        ]
                    ),
                    "p10_ms": spread(
                        [
                            float(r["endpoints"][ep]["p10_ms"])
                            for r in runs
                            if r["endpoints"][ep].get("p10_ms") is not None
                        ]
                    ),
                }
            else:
                t_sum["endpoints"][ep] = {
                    "items": runs[0]["endpoints"][ep]["items"],
                    "statuses": [r["endpoints"][ep]["status"] for r in runs],
                    "warm_p50_ms": spread(
                        [
                            float(r["endpoints"][ep]["warm_p50_ms"])
                            for r in runs
                            if r["endpoints"][ep].get("warm_p50_ms") is not None
                        ]
                    ),
                    "warm_p95_ms": spread(
                        [
                            float(r["endpoints"][ep]["warm_p95_ms"])
                            for r in runs
                            if r["endpoints"][ep].get("warm_p95_ms") is not None
                        ]
                    ),
                }
        for kind in runs[0]["concurrency"].get("by_kind", {}):
            t_sum["concurrency"]["by_kind"][kind] = {
                "p50_ms": spread(
                    [
                        float(r["concurrency"]["by_kind"][kind]["p50_ms"])
                        for r in runs
                        if kind in r["concurrency"].get("by_kind", {})
                        and r["concurrency"]["by_kind"][kind].get("p50_ms") is not None
                    ]
                ),
                "p95_ms": spread(
                    [
                        float(r["concurrency"]["by_kind"][kind]["p95_ms"])
                        for r in runs
                        if kind in r["concurrency"].get("by_kind", {})
                        and r["concurrency"]["by_kind"][kind].get("p95_ms") is not None
                    ]
                ),
            }
        summary["tools"][tool] = t_sum
    (out_dir / "summary-extended.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"[ext-1m] SUMMARIZED -> {out_dir / 'summary-extended.json'}", flush=True)


def _parse_overrides(raw: list[str]) -> dict[str, Path]:
    overrides: dict[str, Path] = {}
    for entry in raw:
        if "=" not in entry:
            raise ValueError(f"invalid --snapshot-override {entry!r}; expected tool=path")
        tool, path = entry.split("=", 1)
        overrides[tool.strip()] = Path(path.strip()).expanduser().resolve()
    return overrides


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(
        description="Run repeated 1M-span settled/mixed + extended search/UI suites."
    )
    ap.add_argument("--tools", default=",".join(BENCHMARK_TOOLS))
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--snapshots-dir", default=str(REPO_ROOT / "target/bench-snapshots"))
    ap.add_argument(
        "--snapshot-override",
        action="append",
        default=[],
        help="Optional per-tool snapshot directory override in tool=path form",
    )
    ap.add_argument("--wow-out", default=str(REPO_ROOT / "target/bench-results/equal-wow-1m"))
    ap.add_argument("--ext-out", default=str(REPO_ROOT / "target/bench-results/equal-extended-1m"))
    ap.add_argument("--limit", type=int, default=500)
    args = ap.parse_args(argv)

    tools = [x.strip() for x in args.tools.split(",") if x.strip()]
    for tool in tools:
        get_tool_spec(tool)
    snapshots_dir = Path(args.snapshots_dir).expanduser().resolve()
    snapshot_overrides = _parse_overrides(args.snapshot_override)
    wow_dir = Path(args.wow_out)
    ext_dir = Path(args.ext_out)
    ext_dir.mkdir(parents=True, exist_ok=True)

    run_suite2_wow(
        wow_dir,
        tools=tools,
        runs=args.runs,
        snapshots_dir=snapshots_dir,
        snapshot_overrides=snapshot_overrides,
    )
    for tool in tools:
        for run_idx in range(1, args.runs + 1):
            run_extended_trial(
                tool,
                run_idx,
                ext_dir,
                runs=args.runs,
                snapshots_dir=snapshots_dir,
                snapshot_overrides=snapshot_overrides,
                limit=args.limit,
            )
    summarize_extended(ext_dir, tools=tools, limit=args.limit)
    print(f"\n[equal-1m] ALL DONE at {datetime.now(UTC).isoformat()}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
