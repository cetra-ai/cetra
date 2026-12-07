#!/usr/bin/env python3
"""3x repeated 600s true-max M1 hold + M2-M7 equal-runs suite across registered platforms."""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import subprocess
import threading
import time
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from adapters import BENCHMARK_TOOLS, ToolAdapter, get_tool_spec, make_adapter
from metrics import (
    GenRunner,
    MemorySampler,
    measure_m2_visibility,
    measure_m3_m4_queries,
    measure_m7_startup,
    wait_trace_visible,
)
from summarize import summarize_directory
from target import LocalTarget

DRIVER_DIR = Path(__file__).resolve().parent
REPO_ROOT = DRIVER_DIR.parents[3]
_TARGET_DIR = (
    Path(os.environ["CARGO_TARGET_DIR"]).expanduser()
    if os.environ.get("CARGO_TARGET_DIR")
    else REPO_ROOT / "target"
)
GEN_BIN = _TARGET_DIR / "release" / "cetra-bench-gen"
DEFAULT_CORPUS = (
    Path(os.environ["CETRA_BENCH_CORPUS"]).expanduser()
    if os.environ.get("CETRA_BENCH_CORPUS")
    else REPO_ROOT / "target" / "bench-corpus" / "oasst2-ready-messages.jsonl.gz"
)

HOLD_SECS = 600
PRELOAD_SPANS = 50_000
QUERY_ITERS = 20
M2_PROBES = 10


def concurrency_for(rate: int) -> int:
    if rate >= 16000:
        return 256
    if rate >= 1000:
        return 64
    return 16


def run_hold_trial(
    adapter: ToolAdapter,
    gen_bin: Path,
    corpus: Path,
    *,
    rate: int,
    hold_secs: int,
    seed: int,
    offset: int,
) -> dict[str, Any]:
    cfg = adapter.ingest_config()
    cmd = [
        str(gen_bin),
        "--corpus",
        str(corpus),
        "--seed",
        str(seed),
        "--threads",
        "2",
        "--otlp-dialect",
        cfg.otlp_dialect,
        "load",
        "--endpoint",
        cfg.endpoint,
        "--offset",
        str(offset),
        "--rate",
        str(rate),
        "--duration-secs",
        str(hold_secs),
        "--batch-spans",
        "50",
        "--concurrency",
        str(concurrency_for(rate)),
        "--pool-batches",
        "512",
    ]
    for h in cfg.headers:
        cmd.extend(["--header", h])

    sampler = MemorySampler(adapter, interval_secs=5.0)
    peak_disk = [0]
    stop_disk = threading.Event()

    def _disk_loop() -> None:
        while not stop_disk.is_set():
            with contextlib.suppress(Exception):
                d = adapter.disk_bytes()
                if d > peak_disk[0]:
                    peak_disk[0] = d
            stop_disk.wait(15.0)

    disk_thr = threading.Thread(target=_disk_loop, daemon=True)
    sampler.start()
    disk_thr.start()

    t0 = time.perf_counter()
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    elapsed = time.perf_counter() - t0
    if proc.returncode != 0 or not proc.stdout.strip():
        stop_disk.set()
        disk_thr.join(timeout=2.0)
        sampler.stop()
        return {
            "phase": "hold",
            "duration_secs": hold_secs,
            "target_rate": float(rate),
            "achieved_spans_per_sec": 0.0,
            "accepted_spans": 0,
            "rejected_spans": 0,
            "errors": 1,
            "visibility_ms": None,
            "rss_median_bytes": sampler.median_bytes(),
            "rss_peak_bytes": sampler.peak_bytes(),
            "peak_disk_bytes": peak_disk[0],
            "passed": False,
            "stderr": (proc.stderr or "")[:400],
            "elapsed_secs": round(elapsed, 2),
        }

    rep = json.loads(proc.stdout)
    vis_ms = wait_trace_visible(adapter, str(rep["last_trace_id"]), timeout_secs=60.0)
    stop_disk.set()
    disk_thr.join(timeout=2.0)
    sampler.stop()

    errors = (
        int(rep.get("http_4xx", 0))
        + int(rep.get("http_5xx", 0))
        + int(rep.get("transport_errors", 0))
        + int(rep.get("rejected_spans", 0))
    )
    achieved = float(rep.get("achieved_spans_per_sec", 0.0))
    passed = errors == 0 and vis_ms is not None and achieved >= rate * 0.95
    lat = rep.get("latency", {}) if isinstance(rep.get("latency"), dict) else {}
    return {
        "phase": "hold",
        "duration_secs": hold_secs,
        "target_rate": float(rate),
        "achieved_spans_per_sec": round(achieved, 2),
        "accepted_spans": int(rep.get("accepted_spans", 0)),
        "rejected_spans": int(rep.get("rejected_spans", 0)),
        "http_4xx": int(rep.get("http_4xx", 0)),
        "http_5xx": int(rep.get("http_5xx", 0)),
        "transport_errors": int(rep.get("transport_errors", 0)),
        "errors": errors,
        "visibility_ms": round(vis_ms, 1) if vis_ms is not None else None,
        "http_p50_ms": round(float(lat.get("p50_ms", 0.0)), 2),
        "http_p95_ms": round(float(lat.get("p95_ms", 0.0)), 2),
        "http_p99_ms": round(float(lat.get("p99_ms", 0.0)), 2),
        "rss_median_bytes": sampler.median_bytes(),
        "rss_peak_bytes": sampler.peak_bytes(),
        "peak_disk_bytes": peak_disk[0],
        "next_offset": int(rep.get("next_offset", offset)),
        "passed": passed,
    }


def run_tool(
    tool: str,
    *,
    runs: int,
    out_dir: Path,
    corpus: Path,
    gen_bin: Path,
    skip_preload: bool = False,
) -> None:
    candidate_rates = get_tool_spec(tool).truemax_candidate_rates
    target = LocalTarget()
    adapter = make_adapter(tool, target, REPO_ROOT, profile="default")
    gen_fast = GenRunner(binary=gen_bin, corpus=corpus, seed=42, pool_batches=512)
    gen_orig = GenRunner(binary=gen_bin, corpus=corpus, seed=42, pool_batches=0)

    print("\n============================================================", flush=True)
    print(f"[truemax-600s] START {tool} at {datetime.now(UTC).isoformat()}", flush=True)
    print(subprocess.check_output(["df", "-h", "/"], text=True).splitlines()[-1], flush=True)
    print("============================================================", flush=True)

    winning_rate: int | None = None
    failed_probes: list[dict[str, Any]] = []

    for run_idx in range(1, runs + 1):
        print(f"\n[{tool} run {run_idx}/{runs}] starting...", flush=True)
        try:
            m7 = measure_m7_startup(adapter, gen_orig)
            print(
                f"[{tool} run {run_idx}] M7 startup={m7['total_startup_ms']}ms "
                f"idle_rss={m7['idle_rss_bytes'] / (1024**2):.1f} MiB",
                flush=True,
            )

            # Find true max 600s hold on run 1, then repeat at winning_rate.
            trials: list[dict[str, Any]] = []
            offset = 10 + (run_idx - 1) * 50_000_000
            if winning_rate is None:
                for cand in candidate_rates:
                    if trials:
                        adapter.reset()
                        adapter.start()
                        adapter.wait_ready()
                    print(f"[{tool} run {run_idx}] testing 600s hold @ {cand}/s...", flush=True)
                    tr = run_hold_trial(
                        adapter,
                        gen_bin,
                        corpus,
                        rate=cand,
                        hold_secs=HOLD_SECS,
                        seed=42 + run_idx * 1000,
                        offset=offset,
                    )
                    trials.append(tr)
                    print(
                        f"[{tool} run {run_idx}] 600s @ {cand}/s -> passed={tr['passed']} "
                        f"ach={tr['achieved_spans_per_sec']}/s acc={tr['accepted_spans']} "
                        f"errs={tr['errors']} vis={tr['visibility_ms']}ms "
                        f"p50/p95={tr.get('http_p50_ms')}/{tr.get('http_p95_ms')}ms "
                        f"rss_pk={tr['rss_peak_bytes'] / (1024**3):.2f}GiB "
                        f"disk_pk={tr['peak_disk_bytes'] / (1024**3):.2f}GiB",
                        flush=True,
                    )
                    if tr["passed"]:
                        winning_rate = cand
                        break
                    failed_probes.append({"run": run_idx, **tr})
                if winning_rate is None:
                    winning_rate = candidate_rates[-1]
                    print(
                        f"[{tool}] WARNING: no candidate passed 600s; "
                        f"falling back to {winning_rate}/s",
                        flush=True,
                    )
                best_tr = trials[-1]
            else:
                print(
                    f"[{tool} run {run_idx}] running 600s hold @ {winning_rate}/s...",
                    flush=True,
                )
                tr = run_hold_trial(
                    adapter,
                    gen_bin,
                    corpus,
                    rate=winning_rate,
                    hold_secs=HOLD_SECS,
                    seed=42 + run_idx * 1000,
                    offset=offset,
                )
                trials.append(tr)
                best_tr = tr
                print(
                    f"[{tool} run {run_idx}] 600s @ {winning_rate}/s -> passed={tr['passed']} "
                    f"ach={tr['achieved_spans_per_sec']}/s acc={tr['accepted_spans']} "
                    f"errs={tr['errors']} vis={tr['visibility_ms']}ms "
                    f"p50/p95={tr.get('http_p50_ms')}/{tr.get('http_p95_ms')}ms "
                    f"rss_pk={tr['rss_peak_bytes'] / (1024**3):.2f}GiB "
                    f"disk_pk={tr['peak_disk_bytes'] / (1024**3):.2f}GiB",
                    flush=True,
                )

            sustained = float(winning_rate) if best_tr["passed"] else 0.0
            m1 = {
                "sustained_spans_per_sec": sustained,
                "target_rate_spans_per_sec": float(winning_rate),
                "achieved_spans_per_sec": best_tr["achieved_spans_per_sec"],
                "passed": best_tr["passed"],
                "hold_secs": HOLD_SECS,
                "ramp_secs": 0,
                "held_rss_median_bytes": best_tr["rss_median_bytes"],
                "held_rss_peak_bytes": best_tr["rss_peak_bytes"],
                "peak_disk_bytes": best_tr["peak_disk_bytes"],
                "visibility_ms": best_tr["visibility_ms"],
                "http_p50_ms": best_tr.get("http_p50_ms"),
                "http_p95_ms": best_tr.get("http_p95_ms"),
                "trials": trials,
            }

            # Reset before M2 so 600s hold backlog/disk doesn't pollute M2.
            adapter.reset()
            adapter.start()
            adapter.wait_ready()

            m2_rate = max(float(winning_rate) / 2.0, 1.0)
            m2, _ = measure_m2_visibility(
                adapter,
                gen_fast,
                bg_rate=m2_rate,
                probes=M2_PROBES,
                offset=offset + 40_000_000,
            )
            print(
                f"[{tool} run {run_idx}] M2 @ {m2_rate:.0f}/s "
                f"p50={m2['p50_ms']}ms p95={m2['p95_ms']}ms",
                flush=True,
            )

            m3_m4: dict[str, Any] | None = None
            m6: dict[str, Any] | None = None
            preload_summary: dict[str, Any] | None = None
            post_preload_rss: int | None = None
            if not skip_preload:
                # Reset and preload 50k unique spans for M3/M4/M6.
                adapter.reset()
                adapter.start()
                adapter.wait_ready()
                preload_rate = min(max(float(winning_rate) * 0.8, 1.0), 15000.0)
                preload = gen_orig.load(
                    adapter,
                    offset=1_000_000,
                    rate=preload_rate,
                    target_spans=PRELOAD_SPANS,
                    spread_hours=10.0,
                )
                wait_trace_visible(adapter, str(preload["last_trace_id"]), timeout_secs=180.0)
                adapter.settle()
                disk_bytes = adapter.disk_bytes()
                accepted = max(int(preload["accepted_spans"]), 1)
                m6 = {
                    "stored_spans": accepted,
                    "disk_bytes": disk_bytes,
                    "bytes_per_million_spans": int(disk_bytes * 1_000_000 / accepted),
                    "mib_per_million_spans": round(
                        (disk_bytes * 1_000_000 / accepted) / (1024**2), 2
                    ),
                }
                thirty_ids = list(preload.get("thirty_span_trace_ids", []))
                m3_m4 = measure_m3_m4_queries(adapter, thirty_ids, warm_iterations=QUERY_ITERS)
                lu = m3_m4["list_unfiltered"]
                lf = m3_m4["list_filtered_chat"]
                td = m3_m4["trace_detail_30_spans"]
                post_preload_rss = adapter.memory_bytes()
                preload_summary = {
                    "sent_spans": preload["sent_spans"],
                    "accepted_spans": preload["accepted_spans"],
                    "rejected_spans": preload["rejected_spans"],
                    "elapsed_secs": round(float(preload["elapsed_secs"]), 2),
                }
                print(
                    f"[{tool} run {run_idx}] M3 list={lu['warm_p50_ms']}/{lu['warm_p95_ms']}ms "
                    f"chat={lf['warm_p50_ms']}/{lf['warm_p95_ms']}ms "
                    f"M4 detail={td['p50_ms']}/{td['p95_ms']}ms "
                    f"M6={m6['mib_per_million_spans']} MiB/1M",
                    flush=True,
                )

            payload: dict[str, Any] = {
                "timestamp_utc": datetime.now(UTC).isoformat(),
                "suite": "truemax-600s",
                "tool": tool,
                "run_index": run_idx,
                "profile": "default",
                "machine": target.machine_info(),
                "version": adapter.version_info(),
                "footprint": adapter.footprint(),
                "m1_sustained_ingest": m1,
                "m2_visibility": m2,
                "m5_memory": {
                    "idle_rss_bytes": m7["idle_rss_bytes"],
                    "held_rss_median_bytes": m1["held_rss_median_bytes"],
                    "held_rss_peak_bytes": m1["held_rss_peak_bytes"],
                    **(
                        {"post_preload_rss_bytes": post_preload_rss}
                        if post_preload_rss is not None
                        else {}
                    ),
                },
                "m7_startup": m7,
            }
            if m3_m4 is not None:
                payload["m3_m4_queries"] = m3_m4
            if m6 is not None:
                payload["m6_disk"] = m6
            if preload_summary is not None:
                payload["preload"] = preload_summary
            out_file = out_dir / f"{tool}-run{run_idx}-{int(time.time())}.json"
            out_file.write_text(json.dumps(payload, indent=2) + "\n")
            print(f"[{tool} run {run_idx}] wrote {out_file}", flush=True)
        finally:
            adapter.stop()

    if failed_probes:
        probes_dir = out_dir / "probes"
        probes_dir.mkdir(parents=True, exist_ok=True)
        (probes_dir / f"{tool}-failed-600s.json").write_text(
            json.dumps(failed_probes, indent=2) + "\n"
        )


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(
        description="3x repeated 600s sustained ingest ceiling + 50k core suite."
    )
    ap.add_argument("--tools", default=",".join(BENCHMARK_TOOLS))
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--out", default=str(REPO_ROOT / "target/bench-results/equal-truemax-600s"))
    ap.add_argument(
        "--corpus",
        default=str(DEFAULT_CORPUS),
    )
    ap.add_argument("--gen-bin", default=str(GEN_BIN))
    ap.add_argument(
        "--skip-preload",
        action="store_true",
        help="Skip the 50k-span preload (M3/M4/M6) for ultra-low-throughput targets",
    )
    args = ap.parse_args(argv)

    tools = [x.strip() for x in args.tools.split(",") if x.strip()]
    for tool in tools:
        get_tool_spec(tool)

    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    corpus = Path(args.corpus).expanduser().resolve()
    gen_bin = Path(args.gen_bin).expanduser().resolve()

    for tool in tools:
        run_tool(
            tool,
            runs=args.runs,
            out_dir=out_dir,
            corpus=corpus,
            gen_bin=gen_bin,
            skip_preload=args.skip_preload,
        )
    summarize_directory(out_dir, cetra_key="cetra")
    print(f"\n[truemax-600s] ALL DONE, summarized -> {out_dir / 'summary.json'}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
