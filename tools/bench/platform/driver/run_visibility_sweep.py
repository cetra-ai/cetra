#!/usr/bin/env python3
"""2-minute equal-rate burst visibility-lag sweep across ingest rates with no visibility timeout.

For each (tool, rate) point:
1. Cleanly resets and starts the tool from an empty state.
2. Drives a 120 s open-loop OTLP burst at `rate` spans/s.
3. Measures time until the final trace becomes visible via the trace API, waiting with no
   timeout by default (`--timeout-secs 0`) so queue backlogs drain completely.
   If the burst incurred HTTP/transport errors (so `last_trace_id` might have been rejected),
   sends a single synchronous marker trace immediately at the end of the burst and times
   send-to-visible for that verified-accepted marker trace.
"""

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

from adapters import BENCHMARK_TOOLS, ToolAdapter, make_adapter
from metrics import GenRunner, MemorySampler, wait_trace_visible
from target import LocalTarget

DRIVER_DIR = Path(__file__).resolve().parent
DEFAULT_REPO_ROOT = DRIVER_DIR.parents[3]

DEFAULT_RATES: list[int] = [100, 200, 500, 1000, 1500, 5000, 20000, 40000]

DEFAULT_HOLD_SECS = 120


def concurrency_for(rate: int) -> int:
    if rate >= 16000:
        return 256
    if rate >= 1000:
        return 64
    return 16


def run_burst_point(
    adapter: ToolAdapter,
    gen_bin: Path,
    probe_runner: GenRunner,
    corpus: Path,
    *,
    rate: int,
    hold_secs: int,
    seed: int,
    offset: int,
    pool_batches: int,
    timeout_secs: float | None,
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
        str(pool_batches),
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
            "target_rate": rate,
            "hold_secs": hold_secs,
            "achieved_spans_per_sec": 0.0,
            "sent_spans": 0,
            "accepted_spans": 0,
            "rejected_spans": 0,
            "http_4xx": 0,
            "http_5xx": 0,
            "transport_errors": 0,
            "errors": 1,
            "visibility_ms": None,
            "visibility_source": "load_failed",
            "rss_median_bytes": sampler.median_bytes(),
            "rss_peak_bytes": sampler.peak_bytes(),
            "peak_disk_bytes": peak_disk[0],
            "elapsed_secs": round(elapsed, 2),
            "stderr": (proc.stderr or "")[:400],
        }

    rep = json.loads(proc.stdout)
    errors = (
        int(rep.get("http_4xx", 0))
        + int(rep.get("http_5xx", 0))
        + int(rep.get("transport_errors", 0))
        + int(rep.get("rejected_spans", 0))
    )

    vis_ms: float | None = None
    vis_source = "last_trace"
    marker_http_status: int | None = None

    if errors == 0 and rep.get("last_trace_id"):
        vis_ms = wait_trace_visible(
            adapter,
            str(rep["last_trace_id"]),
            timeout_secs=timeout_secs,
        )
    else:
        # Errors occurred during the burst, so `last_trace_id` may belong to a rejected batch.
        # Send a fresh single marker trace immediately at the tail of the burst so we only
        # wait on a verified-accepted trace (and detect if the endpoint is refusing spans).
        vis_source = "tail_probe"
        marker_idx = int(rep.get("next_offset", offset + 1_000_000)) + 10_000
        accepted_tid: str | None = None
        probe_t0 = time.perf_counter()
        for attempt in range(3):
            try:
                probe_t0 = time.perf_counter()
                pr = probe_runner.probe(adapter, index=marker_idx + attempt)
                marker_http_status = int(pr.get("http_status", 0))
                if 200 <= marker_http_status < 300:
                    accepted_tid = str(pr["trace_id"])
                    break
            except Exception as exc:
                print(
                    f"  [tail_probe attempt {attempt + 1}/3] failed: {exc}",
                    flush=True,
                )
            time.sleep(1.0)

        if accepted_tid is not None:
            poll_ms = wait_trace_visible(
                adapter,
                accepted_tid,
                timeout_secs=timeout_secs,
            )
            if poll_ms is not None:
                vis_ms = (time.perf_counter() - probe_t0) * 1000.0
        else:
            vis_source = "tail_probe_rejected"

    stop_disk.set()
    disk_thr.join(timeout=2.0)
    sampler.stop()

    achieved = float(rep.get("achieved_spans_per_sec", 0.0))
    lat = rep.get("latency", {}) if isinstance(rep.get("latency"), dict) else {}
    return {
        "target_rate": rate,
        "hold_secs": hold_secs,
        "achieved_spans_per_sec": round(achieved, 2),
        "sent_spans": int(rep.get("sent_spans", 0)),
        "accepted_spans": int(rep.get("accepted_spans", 0)),
        "rejected_spans": int(rep.get("rejected_spans", 0)),
        "http_4xx": int(rep.get("http_4xx", 0)),
        "http_5xx": int(rep.get("http_5xx", 0)),
        "transport_errors": int(rep.get("transport_errors", 0)),
        "errors": errors,
        "visibility_ms": round(vis_ms, 1) if vis_ms is not None else None,
        "visibility_source": vis_source,
        "marker_http_status": marker_http_status,
        "http_p50_ms": round(float(lat.get("p50_ms", 0.0)), 2),
        "http_p95_ms": round(float(lat.get("p95_ms", 0.0)), 2),
        "http_p99_ms": round(float(lat.get("p99_ms", 0.0)), 2),
        "rss_median_bytes": sampler.median_bytes(),
        "rss_peak_bytes": sampler.peak_bytes(),
        "peak_disk_bytes": peak_disk[0],
        "elapsed_secs": round(elapsed, 2),
    }


def run_tool_sweep(
    tool: str,
    *,
    rates: list[int],
    hold_secs: int,
    out_dir: Path,
    repo_root: Path,
    corpus: Path,
    gen_bin: Path,
    probe_bin: Path,
    pool_batches: int,
    timeout_secs: float | None,
) -> dict[str, Any]:
    target = LocalTarget()
    adapter = make_adapter(tool, target, repo_root, profile="default")
    probe_runner = GenRunner(binary=probe_bin, corpus=corpus, seed=42, pool_batches=0)

    print("\n============================================================", flush=True)
    print(f"[visibility-sweep] START {tool} rates={rates} hold={hold_secs}s", flush=True)
    print(f"  timestamp={datetime.now(UTC).isoformat()} timeout={timeout_secs}", flush=True)
    print("============================================================", flush=True)

    points: list[dict[str, Any]] = []
    out_file = out_dir / f"sweep-{tool}.json"

    for idx, rate in enumerate(rates):
        print(f"\n[{tool} {idx + 1}/{len(rates)}] reset + start for {rate}/s...", flush=True)
        try:
            adapter.reset()
            adapter.start()
            ready_ms = adapter.wait_ready()
            print(
                f"[{tool} @ {rate}/s] ready in {ready_ms:.0f} ms; starting {hold_secs}s burst...",
                flush=True,
            )

            pt = run_burst_point(
                adapter,
                gen_bin,
                probe_runner,
                corpus,
                rate=rate,
                hold_secs=hold_secs,
                seed=42 + idx * 100,
                offset=10 + idx * 10_000_000,
                pool_batches=pool_batches,
                timeout_secs=timeout_secs,
            )
            points.append(pt)
            print(
                f"[{tool} @ {rate}/s] DONE -> ach={pt['achieved_spans_per_sec']}/s "
                f"acc={pt['accepted_spans']} errs={pt['errors']} "
                f"vis={pt['visibility_ms']}ms ({pt['visibility_source']}) "
                f"rss_pk={pt['rss_peak_bytes'] / (1024**3):.2f}GiB",
                flush=True,
            )

            payload: dict[str, Any] = {
                "timestamp_utc": datetime.now(UTC).isoformat(),
                "suite": "visibility-sweep-120s",
                "tool": tool,
                "hold_secs": hold_secs,
                "timeout_secs": timeout_secs,
                "machine": target.machine_info(),
                "version": adapter.version_info(),
                "points": points,
            }
            out_file.write_text(json.dumps(payload, indent=2) + "\n")
        finally:
            adapter.stop()

    if out_file.exists():
        loaded: dict[str, Any] = json.loads(out_file.read_text())
        return loaded
    return {"tool": tool, "points": points}


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="2-minute equal-rate visibility-lag sweep across ingest rates."
    )
    p.add_argument(
        "--tools",
        nargs="+",
        default=list(BENCHMARK_TOOLS),
        choices=list(BENCHMARK_TOOLS),
    )
    p.add_argument(
        "--rates",
        nargs="+",
        type=int,
        default=None,
        help="Override rate list (spans/s) for all selected tools.",
    )
    p.add_argument("--hold-secs", type=int, default=DEFAULT_HOLD_SECS)
    p.add_argument(
        "--timeout-secs",
        type=float,
        default=0.0,
        help="Visibility poll timeout in seconds; 0 means no timeout (default: 0).",
    )
    p.add_argument("--pool-batches", type=int, default=512)
    p.add_argument("--repo-root", type=Path, default=DEFAULT_REPO_ROOT)
    p.add_argument("--corpus", type=Path, default=None)
    p.add_argument("--gen-bin", type=Path, default=None)
    p.add_argument("--probe-bin", type=Path, default=None)
    p.add_argument("--out-dir", type=Path, default=None)
    return p.parse_args(argv)


def main() -> None:
    args = parse_args()
    repo_root: Path = args.repo_root.resolve()
    target_dir = (
        Path(os.environ["CARGO_TARGET_DIR"]).expanduser()
        if os.environ.get("CARGO_TARGET_DIR")
        else repo_root / "target"
    )
    corpus: Path = (
        args.corpus.resolve()
        if args.corpus is not None
        else (
            Path(os.environ["CETRA_BENCH_CORPUS"]).expanduser()
            if os.environ.get("CETRA_BENCH_CORPUS")
            else repo_root / "target" / "bench-corpus" / "oasst2-ready-messages.jsonl.gz"
        )
    )
    gen_bin: Path = (
        args.gen_bin.resolve()
        if args.gen_bin is not None
        else target_dir / "release" / "cetra-bench-gen"
    )
    probe_bin: Path = args.probe_bin.resolve() if args.probe_bin is not None else gen_bin
    out_dir: Path = (
        args.out_dir.resolve()
        if args.out_dir is not None
        else repo_root / "target" / "bench-results" / "visibility-sweep-120s"
    )
    out_dir.mkdir(parents=True, exist_ok=True)
    timeout_secs: float | None = None if args.timeout_secs <= 0 else float(args.timeout_secs)

    summary: dict[str, Any] = {
        "timestamp_utc": datetime.now(UTC).isoformat(),
        "suite": "visibility-sweep-120s",
        "hold_secs": args.hold_secs,
        "timeout_secs": timeout_secs,
        "tools": {},
    }

    for tool in args.tools:
        rates = args.rates if args.rates is not None else list(DEFAULT_RATES)
        res = run_tool_sweep(
            tool,
            rates=rates,
            hold_secs=args.hold_secs,
            out_dir=out_dir,
            repo_root=repo_root,
            corpus=corpus,
            gen_bin=gen_bin,
            probe_bin=probe_bin,
            pool_batches=args.pool_batches,
            timeout_secs=timeout_secs,
        )
        summary["tools"][tool] = res["points"]
        (out_dir / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")

    print(f"\n[visibility-sweep] ALL DONE -> {out_dir / 'summary.json'}", flush=True)


if __name__ == "__main__":
    main()
