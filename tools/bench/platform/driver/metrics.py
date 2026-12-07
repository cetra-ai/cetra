"""Measurement runners (M1-M11) and memory sampler."""

from __future__ import annotations

import json
import statistics
import subprocess
import tempfile
import threading
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from adapters import ApiResult, ToolAdapter


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = round((len(ordered) - 1) * pct)
    return ordered[min(max(idx, 0), len(ordered) - 1)]


class MemorySampler:
    """Samples resident memory every `interval_secs` in a background thread."""

    def __init__(self, adapter: ToolAdapter, interval_secs: float = 5.0) -> None:
        self._adapter = adapter
        self._interval = interval_secs
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        self.samples: list[dict[str, int]] = []

    def start(self) -> None:
        self._stop.clear()
        self._thread = threading.Thread(target=self._loop, daemon=True)
        self._thread.start()

    def _loop(self) -> None:
        while not self._stop.is_set():
            rss = self._adapter.memory_bytes()
            self.samples.append({"epoch_ms": int(time.time() * 1000), "rss_bytes": rss})
            self._stop.wait(self._interval)

    def stop(self) -> list[dict[str, int]]:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=10)
        return self.samples

    def peak_bytes(self) -> int:
        return max((s["rss_bytes"] for s in self.samples), default=0)

    def median_bytes(self) -> int:
        vals = [s["rss_bytes"] for s in self.samples if s["rss_bytes"] > 0]
        return int(statistics.median(vals)) if vals else 0


@dataclass
class GenRunner:
    binary: Path
    corpus: Path
    seed: int
    pool_batches: int = 0

    def probe(self, adapter: ToolAdapter, index: int) -> dict[str, Any]:
        cfg = adapter.ingest_config()
        cmd = [
            str(self.binary),
            "--corpus",
            str(self.corpus),
            "--seed",
            str(self.seed),
            "--otlp-dialect",
            cfg.otlp_dialect,
            "probe",
            "--endpoint",
            cfg.endpoint,
            "--index",
            str(index),
        ]
        for h in cfg.headers:
            cmd.extend(["--header", h])
        proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
        return dict(json.loads(proc.stdout))

    def load_cmd(
        self,
        adapter: ToolAdapter,
        *,
        offset: int,
        rate: float,
        duration_secs: int | None = None,
        target_spans: int | None = None,
        batch_spans: int = 50,
        concurrency: int = 16,
        spread_hours: float = 0.0,
    ) -> list[str]:
        cfg = adapter.ingest_config()
        cmd = [
            str(self.binary),
            "--corpus",
            str(self.corpus),
            "--seed",
            str(self.seed),
            "--otlp-dialect",
            cfg.otlp_dialect,
            "load",
            "--endpoint",
            cfg.endpoint,
            "--offset",
            str(offset),
            "--rate",
            str(rate),
            "--batch-spans",
            str(batch_spans),
            "--concurrency",
            str(concurrency),
            "--spread-hours",
            str(spread_hours),
        ]
        if duration_secs is not None:
            cmd.extend(["--duration-secs", str(duration_secs)])
        if target_spans is not None:
            cmd.extend(["--target-spans", str(target_spans)])
        if self.pool_batches > 0:
            cmd.extend(["--pool-batches", str(self.pool_batches)])
        for h in cfg.headers:
            cmd.extend(["--header", h])
        return cmd

    def load(
        self,
        adapter: ToolAdapter,
        *,
        offset: int,
        rate: float,
        duration_secs: int | None = None,
        target_spans: int | None = None,
        batch_spans: int = 50,
        concurrency: int = 16,
        spread_hours: float = 0.0,
    ) -> dict[str, Any]:
        cmd = self.load_cmd(
            adapter,
            offset=offset,
            rate=rate,
            duration_secs=duration_secs,
            target_spans=target_spans,
            batch_spans=batch_spans,
            concurrency=concurrency,
            spread_hours=spread_hours,
        )
        proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
        return dict(json.loads(proc.stdout))


def wait_trace_visible(
    adapter: ToolAdapter,
    trace_id: str,
    *,
    timeout_secs: float | None = 60.0,
    progress_interval_secs: float = 30.0,
) -> float | None:
    """Poll trace-list until `trace_id` appears; return elapsed ms or None on timeout.

    Pass `timeout_secs=None` to wait until the trace becomes visible with no timeout.
    """
    t0 = time.perf_counter()
    deadline = None if timeout_secs is None else t0 + timeout_secs
    last_log = t0
    while deadline is None or time.perf_counter() < deadline:
        list_status: int | str = 0
        detail_status: int | str = 0
        detail_items = 0
        try:
            res = adapter.list_traces(limit=100)
            list_status = res.status
            if res.status == 200 and trace_id in res.trace_ids:
                return (time.perf_counter() - t0) * 1000.0
        except Exception as exc:
            list_status = f"err:{type(exc).__name__}"
        try:
            detail = adapter.get_trace(trace_id)
            detail_status = detail.status
            detail_items = detail.item_count
            if detail.status == 200 and detail.item_count > 0:
                return (time.perf_counter() - t0) * 1000.0
        except Exception as exc:
            detail_status = f"err:{type(exc).__name__}"
        elapsed = time.perf_counter() - t0
        if progress_interval_secs > 0 and elapsed - (last_log - t0) >= progress_interval_secs:
            print(
                f"  [wait_trace_visible] {elapsed:.0f}s elapsed for {trace_id[:12]} "
                f"(list={list_status} detail={detail_status}/{detail_items})",
                flush=True,
            )
            last_log = time.perf_counter()
        if elapsed < 2.0:
            time.sleep(0.05)
        elif elapsed < 30.0:
            time.sleep(0.2)
        else:
            time.sleep(1.0)
    return None


def measure_m7_startup(adapter: ToolAdapter, gen: GenRunner) -> dict[str, Any]:
    """M7: time from start command to first successful ingest + first trace-list call."""
    adapter.reset()
    t0 = time.perf_counter()
    adapter.start()
    ready_ms = adapter.wait_ready()
    probe = gen.probe(adapter, index=0)
    list_res = adapter.list_traces(limit=10)
    total_ms = (time.perf_counter() - t0) * 1000.0
    idle_rss = adapter.memory_bytes()
    return {
        "ready_ms": round(ready_ms, 1),
        "total_startup_ms": round(total_ms, 1),
        "probe_http_status": probe["http_status"],
        "list_http_status": list_res.status,
        "idle_rss_bytes": idle_rss,
    }


def measure_m1_sustained(
    adapter: ToolAdapter,
    gen: GenRunner,
    *,
    rates: list[float],
    hold_secs: int,
    offset: int,
    ramp_secs: int = 30,
) -> tuple[dict[str, Any], int]:
    """M1: fast ramp (`ramp_secs`) to find ceiling, then hold winning rate for `hold_secs`."""
    trials: list[dict[str, Any]] = []
    passed_rates: list[float] = []
    cur_offset = offset

    # Phase 1: fast ramp to find candidate ceiling without spending hold_secs on every step.
    effective_ramp = min(ramp_secs, hold_secs)
    for rate in rates:
        sampler = MemorySampler(adapter, interval_secs=5.0)
        sampler.start()
        report = gen.load(
            adapter,
            offset=cur_offset,
            rate=rate,
            duration_secs=effective_ramp,
            concurrency=24 if rate >= 16000 else 16,
        )
        cur_offset = int(report["next_offset"])
        vis_ms = wait_trace_visible(adapter, str(report["last_trace_id"]), timeout_secs=60.0)
        sampler.stop()

        errors = (
            int(report["http_4xx"])
            + int(report["http_5xx"])
            + int(report["transport_errors"])
            + int(report["rejected_spans"])
        )
        achieved = float(report["achieved_spans_per_sec"])
        passed = errors == 0 and vis_ms is not None and achieved >= rate * 0.95
        trials.append(
            {
                "phase": "ramp",
                "duration_secs": effective_ramp,
                "target_rate": rate,
                "achieved_spans_per_sec": round(achieved, 2),
                "accepted_spans": report["accepted_spans"],
                "rejected_spans": report["rejected_spans"],
                "errors": errors,
                "visibility_ms": round(vis_ms, 1) if vis_ms is not None else None,
                "rss_median_bytes": sampler.median_bytes(),
                "rss_peak_bytes": sampler.peak_bytes(),
                "passed": passed,
            }
        )
        if passed:
            passed_rates.append(rate)
        else:
            break

    # Phase 2: full sustained hold (`hold_secs`) on the highest passing rate (step down if needed).
    best_rate = 0.0
    best_rss_median = 0
    best_rss_peak = 0
    if hold_secs <= effective_ramp:
        for tr in reversed(trials):
            if tr["passed"]:
                best_rate = float(tr["target_rate"])
                best_rss_median = int(tr["rss_median_bytes"])
                best_rss_peak = int(tr["rss_peak_bytes"])
                break
    else:
        for rate in reversed(passed_rates):
            adapter.reset()
            adapter.start()
            adapter.wait_ready()
            sampler = MemorySampler(adapter, interval_secs=5.0)
            sampler.start()
            report = gen.load(
                adapter,
                offset=cur_offset,
                rate=rate,
                duration_secs=hold_secs,
                concurrency=24 if rate >= 16000 else 16,
            )
            cur_offset = int(report["next_offset"])
            vis_ms = wait_trace_visible(adapter, str(report["last_trace_id"]), timeout_secs=60.0)
            sampler.stop()

            errors = (
                int(report["http_4xx"])
                + int(report["http_5xx"])
                + int(report["transport_errors"])
                + int(report["rejected_spans"])
            )
            achieved = float(report["achieved_spans_per_sec"])
            passed = errors == 0 and vis_ms is not None and achieved >= rate * 0.95
            trials.append(
                {
                    "phase": "hold",
                    "duration_secs": hold_secs,
                    "target_rate": rate,
                    "achieved_spans_per_sec": round(achieved, 2),
                    "accepted_spans": report["accepted_spans"],
                    "rejected_spans": report["rejected_spans"],
                    "errors": errors,
                    "visibility_ms": round(vis_ms, 1) if vis_ms is not None else None,
                    "rss_median_bytes": sampler.median_bytes(),
                    "rss_peak_bytes": sampler.peak_bytes(),
                    "passed": passed,
                }
            )
            if passed:
                best_rate = rate
                best_rss_median = sampler.median_bytes()
                best_rss_peak = sampler.peak_bytes()
                break

    return {
        "sustained_spans_per_sec": best_rate,
        "hold_secs": hold_secs,
        "ramp_secs": effective_ramp,
        "held_rss_median_bytes": best_rss_median,
        "held_rss_peak_bytes": best_rss_peak,
        "trials": trials,
    }, cur_offset


def measure_m2_visibility(
    adapter: ToolAdapter,
    gen: GenRunner,
    *,
    bg_rate: float,
    probes: int,
    offset: int,
) -> tuple[dict[str, Any], int]:
    """M2: p50/p95 ingest-to-visible latency while running background load at half M1."""
    bg_cmd = gen.load_cmd(
        adapter,
        offset=offset,
        rate=max(bg_rate, 1.0),
        duration_secs=max(probes * 5 + 30, 60),
    )
    bg_proc = subprocess.Popen(bg_cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    latencies: list[float] = []
    timeouts = 0
    probe_offset = offset + 10_000_000
    try:
        time.sleep(2.0)
        for i in range(probes):
            pr = gen.probe(adapter, index=probe_offset + i)
            vis = wait_trace_visible(adapter, str(pr["trace_id"]), timeout_secs=60.0)
            if vis is None:
                timeouts += 1
            else:
                latencies.append(vis)
            time.sleep(1.0)
    finally:
        bg_proc.terminate()
        try:
            bg_proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            bg_proc.kill()
    return {
        "bg_rate_spans_per_sec": bg_rate,
        "probes": probes,
        "timeouts": timeouts,
        "p50_ms": round(percentile(latencies, 0.50), 1),
        "p95_ms": round(percentile(latencies, 0.95), 1),
        "samples_ms": [round(x, 1) for x in latencies],
    }, probe_offset + probes


def measure_m3_m4_queries(
    adapter: ToolAdapter,
    thirty_span_trace_ids: list[str],
    *,
    warm_iterations: int = 20,
) -> dict[str, Any]:
    """M3 (trace list cold/warm, unfiltered + filtered) and M4 (30-span trace detail)."""
    cold_unfiltered = adapter.list_traces(limit=50)
    warm_unfiltered: list[float] = []
    errors = 0
    for _ in range(warm_iterations):
        r = adapter.list_traces(limit=50)
        if r.status == 200:
            warm_unfiltered.append(r.latency_ms)
        else:
            errors += 1

    cold_filtered = adapter.list_traces(name_filter="chat", limit=50)
    warm_filtered: list[float] = []
    for _ in range(warm_iterations):
        r = adapter.list_traces(name_filter="chat", limit=50)
        if r.status == 200:
            warm_filtered.append(r.latency_ms)
        else:
            errors += 1

    detail_lats: list[float] = []
    detail_spans: list[int] = []
    if thirty_span_trace_ids:
        for i in range(warm_iterations):
            tid = thirty_span_trace_ids[i % len(thirty_span_trace_ids)]
            r = adapter.get_trace(tid)
            if r.status == 200:
                detail_lats.append(r.latency_ms)
                detail_spans.append(r.item_count)
            else:
                errors += 1

    return {
        "errors": errors,
        "list_unfiltered": {
            "cold_ms": round(cold_unfiltered.latency_ms, 1),
            "warm_p50_ms": round(percentile(warm_unfiltered, 0.50), 1),
            "warm_p95_ms": round(percentile(warm_unfiltered, 0.95), 1),
            "items": cold_unfiltered.item_count,
        },
        "list_filtered_chat": {
            "cold_ms": round(cold_filtered.latency_ms, 1),
            "warm_p50_ms": round(percentile(warm_filtered, 0.50), 1),
            "warm_p95_ms": round(percentile(warm_filtered, 0.95), 1),
            "items": cold_filtered.item_count,
        },
        "trace_detail_30_spans": {
            "p50_ms": round(percentile(detail_lats, 0.50), 1),
            "p95_ms": round(percentile(detail_lats, 0.95), 1),
            "median_spans_returned": int(statistics.median(detail_spans)) if detail_spans else 0,
        },
    }


def measure_m6b_settled_disk(
    adapter: ToolAdapter,
    stored_spans: int,
    *,
    timeout_secs: float = 1500.0,
    poll_interval_secs: float = 30.0,
) -> dict[str, Any]:
    """M6b: settled post-compaction/GC disk size normalized per 1M spans."""
    accepted = max(stored_spans, 1)
    immediate_bytes = adapter.disk_bytes()
    immediate_breakdown = adapter.disk_breakdown_bytes()

    settle_res = adapter.settle_compaction(
        timeout_secs=timeout_secs, poll_interval_secs=poll_interval_secs
    )
    settled_bytes = int(settle_res.get("disk_bytes", immediate_bytes))

    return {
        "stored_spans": accepted,
        "disk_bytes": immediate_bytes,
        "bytes_per_million_spans": int(immediate_bytes * 1_000_000 / accepted),
        "mib_per_million_spans": round((immediate_bytes * 1_000_000 / accepted) / (1024**2), 2),
        "immediate_breakdown_bytes": immediate_breakdown,
        "settled": bool(settle_res.get("settled", False)),
        "settle_elapsed_secs": float(settle_res.get("elapsed_secs", 0.0)),
        "settled_disk_bytes": settled_bytes,
        "settled_bytes_per_million_spans": int(settled_bytes * 1_000_000 / accepted),
        "settled_mib_per_million_spans": round(
            (settled_bytes * 1_000_000 / accepted) / (1024**2), 2
        ),
        "settled_breakdown_bytes": settle_res.get("disk_breakdown_bytes", {}),
        "settle_details": {
            k: v
            for k, v in settle_res.items()
            if k not in {"disk_bytes", "disk_breakdown_bytes", "settled", "elapsed_secs"}
        },
    }


def _run_cold_warm(
    fn: Callable[[], ApiResult],
    *,
    warm_iterations: int,
) -> dict[str, Any]:
    cold: ApiResult = fn()
    warm_lats: list[float] = []
    errors = 0 if cold.status == 200 else 1
    timeouts = 1 if (cold.status in {0, 408, 422, 504}) else 0
    last_error = cold.error

    for _ in range(warm_iterations):
        r: ApiResult = fn()
        if r.status == 200:
            warm_lats.append(r.latency_ms)
        else:
            errors += 1
            if r.status in {0, 408, 422, 504}:
                timeouts += 1
            last_error = r.error

    return {
        "cold_ms": round(cold.latency_ms, 1),
        "cold_status": cold.status,
        "warm_p50_ms": round(percentile(warm_lats, 0.50), 1),
        "warm_p95_ms": round(percentile(warm_lats, 0.95), 1),
        "warm_max_ms": round(max(warm_lats), 1) if warm_lats else 0.0,
        "warm_samples": len(warm_lats),
        "items": cold.item_count,
        "errors": errors,
        "timeouts": timeouts,
        "last_error": last_error,
        "meta": cold.meta or {},
    }


def measure_m11_analytics_and_search(
    adapter: ToolAdapter,
    *,
    search_term: str,
    rare_term: str,
    dataset_spans: int,
    analytics_iters: int = 20,
    search_iters: int = 10,
) -> dict[str, Any]:
    """M11: 24h dashboard rollup by model + selective & full-scan substring search."""
    analytics = _run_cold_warm(
        lambda: adapter.analytics_by_model(timeout_secs=60.0),
        warm_iterations=analytics_iters,
    )
    search_hit = _run_cold_warm(
        lambda: adapter.search_spans(search_term, limit=50, timeout_secs=120.0),
        warm_iterations=search_iters,
    )
    search_miss = _run_cold_warm(
        lambda: adapter.search_spans(rare_term, limit=50, timeout_secs=120.0),
        warm_iterations=search_iters,
    )
    return {
        "dataset_spans": dataset_spans,
        "grouped_by_model": bool(analytics.get("meta", {}).get("grouped_by_model", False)),
        "search_term": search_term,
        "rare_term": rare_term,
        "analytics_by_model": analytics,
        "search_selective": search_hit,
        "search_miss_full_scan": search_miss,
    }


def measure_m10_mixed(
    adapter: ToolAdapter,
    gen: GenRunner,
    thirty_span_trace_ids: list[str],
    *,
    rates: list[float],
    offset: int,
    warm_iterations: int = 30,
    probes: int = 8,
    max_duration_secs: int = 300,
    starting_spans: int = 0,
) -> tuple[dict[str, Any], int]:
    """M10: M3, M4, and M2 visibility measured while active background OTLP ingest runs."""
    cur_offset = offset
    cur_spans = starting_spans
    probe_offset = offset + 15_000_000
    runs: list[dict[str, Any]] = []

    for idx, rate in enumerate(rates):
        if idx > 0:
            time.sleep(10.0)

        with tempfile.NamedTemporaryFile(prefix="cetra-m10-", suffix=".json", delete=False) as tmp:
            report_path = Path(tmp.name)

        bg_cmd = gen.load_cmd(
            adapter,
            offset=cur_offset,
            rate=max(rate, 1.0),
            duration_secs=max_duration_secs,
            concurrency=24 if rate >= 8000 else 16,
        )
        sampler = MemorySampler(adapter, interval_secs=5.0)
        sampler.start()

        list_lats: list[float] = []
        list_errors = 0
        detail_lats: list[float] = []
        detail_errors = 0
        vis_lats: list[float] = []
        vis_timeouts = 0
        bg_ended_early = False
        bg_report: dict[str, Any] = {}

        with report_path.open("wb") as out_fh:
            bg_proc = subprocess.Popen(bg_cmd, stdout=out_fh, stderr=subprocess.DEVNULL)
            try:
                time.sleep(5.0)
                for _ in range(warm_iterations):
                    if bg_proc.poll() is not None:
                        bg_ended_early = True
                    r = adapter.list_traces(limit=50)
                    if r.status == 200:
                        list_lats.append(r.latency_ms)
                    else:
                        list_errors += 1

                if thirty_span_trace_ids:
                    for i in range(warm_iterations):
                        if bg_proc.poll() is not None:
                            bg_ended_early = True
                        tid = thirty_span_trace_ids[i % len(thirty_span_trace_ids)]
                        r = adapter.get_trace(tid)
                        if r.status == 200:
                            detail_lats.append(r.latency_ms)
                        else:
                            detail_errors += 1

                for i in range(probes):
                    if bg_proc.poll() is not None:
                        bg_ended_early = True
                    pr = gen.probe(adapter, index=probe_offset + i)
                    vis = wait_trace_visible(adapter, str(pr["trace_id"]), timeout_secs=60.0)
                    if vis is None:
                        vis_timeouts += 1
                    else:
                        vis_lats.append(vis)
                    time.sleep(0.5)
                probe_offset += probes
            finally:
                if bg_proc.poll() is None:
                    bg_proc.terminate()
                try:
                    bg_proc.wait(timeout=45)
                except subprocess.TimeoutExpired:
                    bg_proc.kill()
                    bg_proc.wait(timeout=10)
                sampler.stop()

        raw_txt = report_path.read_text(errors="replace").strip()
        report_path.unlink(missing_ok=True)
        if raw_txt:
            try:
                bg_report = dict(json.loads(raw_txt))
            except json.JSONDecodeError:
                bg_report = {"parse_error": raw_txt[:200]}

        accepted_bg = int(bg_report.get("accepted_spans", 0))
        ingest_errors = (
            int(bg_report.get("http_4xx", 0))
            + int(bg_report.get("http_5xx", 0))
            + int(bg_report.get("transport_errors", 0))
            + int(bg_report.get("rejected_spans", 0))
        )
        if "next_offset" in bg_report:
            cur_offset = int(bg_report["next_offset"])
        else:
            cur_offset += 1_000_000

        runs.append(
            {
                "target_rate_spans_per_sec": rate,
                "starting_spans": cur_spans,
                "achieved_spans_per_sec": round(
                    float(bg_report.get("achieved_spans_per_sec", 0.0)), 2
                ),
                "accepted_spans": accepted_bg,
                "ingest_errors": ingest_errors,
                "bg_elapsed_secs": round(float(bg_report.get("elapsed_secs", 0.0)), 2),
                "bg_ended_early": bg_ended_early,
                "list_unfiltered": {
                    "p50_ms": round(percentile(list_lats, 0.50), 1),
                    "p95_ms": round(percentile(list_lats, 0.95), 1),
                    "max_ms": round(max(list_lats), 1) if list_lats else 0.0,
                    "errors": list_errors,
                    "samples": len(list_lats),
                },
                "trace_detail_30_spans": {
                    "p50_ms": round(percentile(detail_lats, 0.50), 1),
                    "p95_ms": round(percentile(detail_lats, 0.95), 1),
                    "max_ms": round(max(detail_lats), 1) if detail_lats else 0.0,
                    "errors": detail_errors,
                    "samples": len(detail_lats),
                },
                "visibility": {
                    "p50_ms": round(percentile(vis_lats, 0.50), 1),
                    "p95_ms": round(percentile(vis_lats, 0.95), 1),
                    "max_ms": round(max(vis_lats), 1) if vis_lats else 0.0,
                    "timeouts": vis_timeouts,
                    "probes": probes,
                },
                "rss_median_bytes": sampler.median_bytes(),
                "rss_peak_bytes": sampler.peak_bytes(),
            }
        )
        cur_spans += accepted_bg

    return {"runs": runs}, cur_offset
