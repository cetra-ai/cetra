"""CLI entrypoint for the competitor benchmark suite (docs/plans/benchmarks/00-brief.md)."""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from adapters import make_adapter
from metrics import (
    GenRunner,
    measure_m1_sustained,
    measure_m2_visibility,
    measure_m3_m4_queries,
    measure_m6b_settled_disk,
    measure_m7_startup,
    measure_m10_mixed,
    measure_m11_analytics_and_search,
    wait_trace_visible,
)
from summarize import summarize_directory
from target import LocalTarget


def find_repo_root() -> Path:
    here = Path(__file__).resolve()
    for parent in here.parents:
        if (parent / "Cargo.toml").is_file() and (parent / "justfile").is_file():
            return parent
    raise RuntimeError("could not locate repository root")


def _default_target_dir(repo_root: Path) -> Path:
    raw = os.environ.get("CARGO_TARGET_DIR")
    return Path(raw).expanduser() if raw else repo_root / "target"


def _default_corpus(repo_root: Path) -> Path:
    raw = os.environ.get("CETRA_BENCH_CORPUS")
    if raw:
        return Path(raw).expanduser()
    return repo_root / "target" / "bench-corpus" / "oasst2-ready-messages.jsonl.gz"


def cmd_smoke(args: argparse.Namespace, repo_root: Path) -> int:
    target = LocalTarget(host=args.host)
    adapter = make_adapter(
        args.tool,
        target,
        repo_root,
        profile=args.profile,
        cpus=args.cpus,
        memory=args.memory,
    )
    gen = GenRunner(
        binary=_default_target_dir(repo_root) / "release" / "cetra-bench-gen",
        corpus=Path(args.corpus),
        seed=args.seed,
    )
    print(f"[smoke] starting {args.tool} (profile={args.profile})...")
    try:
        m7 = measure_m7_startup(adapter, gen)
        print(f"[smoke] M7 startup: {json.dumps(m7)}")
        load = gen.load(adapter, offset=1, rate=100.0, target_spans=args.spans)
        vis = wait_trace_visible(adapter, str(load["last_trace_id"]), timeout_secs=60.0)
        listed = adapter.list_traces(limit=50)
        filtered = adapter.list_traces(name_filter="chat", limit=50)
        detail_spans = 0
        if listed.trace_ids:
            det = adapter.get_trace(listed.trace_ids[0])
            detail_spans = det.item_count
        analytics = adapter.analytics_by_model(timeout_secs=30.0)
        search_hit = adapter.search_spans(args.search_term, limit=50, timeout_secs=60.0)
        search_miss = adapter.search_spans(args.rare_term, limit=50, timeout_secs=60.0)
        result = {
            "tool": args.tool,
            "startup": m7,
            "load": {
                "sent_spans": load["sent_spans"],
                "accepted_spans": load["accepted_spans"],
                "rejected_spans": load["rejected_spans"],
                "visibility_ms": vis,
            },
            "list_count": listed.item_count,
            "list_error": listed.error,
            "filtered_chat_count": filtered.item_count,
            "filtered_error": filtered.error,
            "detail_span_count": detail_spans,
            "analytics": {
                "status": analytics.status,
                "latency_ms": round(analytics.latency_ms, 1),
                "items": analytics.item_count,
                "error": analytics.error,
                "meta": analytics.meta,
            },
            "search_hit": {
                "term": args.search_term,
                "status": search_hit.status,
                "latency_ms": round(search_hit.latency_ms, 1),
                "items": search_hit.item_count,
                "error": search_hit.error,
                "meta": search_hit.meta,
            },
            "search_miss": {
                "term": args.rare_term,
                "status": search_miss.status,
                "latency_ms": round(search_miss.latency_ms, 1),
                "items": search_miss.item_count,
                "error": search_miss.error,
            },
            "memory_bytes": adapter.memory_bytes(),
            "disk_bytes": adapter.disk_bytes(),
            "disk_breakdown_bytes": adapter.disk_breakdown_bytes(),
            "footprint": adapter.footprint(),
        }
        print(json.dumps(result, indent=2))
    finally:
        if not args.keep_running:
            adapter.stop()
    return 0


def _write_run_manifest(
    out_dir: Path,
    tool: str,
    config: dict[str, Any],
    machine: dict[str, object],
    version: dict[str, object],
) -> None:
    manifest_path = out_dir / "run.json"
    manifest: dict[str, Any] = (
        json.loads(manifest_path.read_text()) if manifest_path.is_file() else {}
    )
    manifest["updated_utc"] = datetime.now(UTC).isoformat()
    manifest["machine"] = machine
    manifest.setdefault("tools", {})[tool] = {
        **config,
        "command": sys.argv,
        "version": version,
    }
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")


def cmd_run(args: argparse.Namespace, repo_root: Path) -> int:
    target = LocalTarget(host=args.host)
    adapter = make_adapter(
        args.tool,
        target,
        repo_root,
        profile=args.profile,
        cpus=args.cpus,
        memory=args.memory,
    )
    gen = GenRunner(
        binary=_default_target_dir(repo_root) / "release" / "cetra-bench-gen",
        corpus=Path(args.corpus),
        seed=args.seed,
    )
    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    rates = [float(x) for x in args.m1_rates.split(",") if x.strip()]

    for run_idx in range(1, args.runs + 1):
        print(f"[run {run_idx}/{args.runs}] {args.tool} -> {out_dir}")
        try:
            m7 = measure_m7_startup(adapter, gen)
            print(f"[run] M7 startup={m7['total_startup_ms']}ms idle_rss={m7['idle_rss_bytes']}")

            m1, offset = measure_m1_sustained(
                adapter,
                gen,
                rates=rates,
                hold_secs=args.m1_hold_secs,
                ramp_secs=args.m1_ramp_secs,
                offset=10,
            )
            sustained = float(m1["sustained_spans_per_sec"])
            print(f"[run] M1 sustained={sustained} spans/s")

            # Reset between M1 and M2 so failed M1 trials do not leave backlog that pollutes M2.
            adapter.reset()
            adapter.start()
            adapter.wait_ready()

            m2, offset = measure_m2_visibility(
                adapter,
                gen,
                bg_rate=max(sustained / 2.0, 10.0),
                probes=args.m2_probes,
                offset=offset,
            )
            print(f"[run] M2 p50={m2['p50_ms']}ms p95={m2['p95_ms']}ms")

            # Reset and pre-load for clean M3/M4/M6 measurements.
            # Throttle preload to 0.8 * M1 when --preload-rate is 0 so slower tools don't drop.
            adapter.reset()
            adapter.start()
            adapter.wait_ready()
            preload_spans = args.preload_spans
            effective_preload_rate = (
                args.preload_rate if args.preload_rate > 0.0 else max(sustained * 0.8, 50.0)
            )
            print(
                f"[run] preloading {preload_spans} spans at {effective_preload_rate:.0f} spans/s "
                "for M3/M4/M6..."
            )
            preload = gen.load(
                adapter,
                offset=1_000_000,
                rate=effective_preload_rate,
                target_spans=preload_spans,
                spread_hours=20.0,
            )
            wait_trace_visible(adapter, str(preload["last_trace_id"]), timeout_secs=120.0)
            adapter.settle()
            disk_bytes = adapter.disk_bytes()
            accepted = max(int(preload["accepted_spans"]), 1)
            m6 = {
                "stored_spans": accepted,
                "disk_bytes": disk_bytes,
                "bytes_per_million_spans": int(disk_bytes * 1_000_000 / accepted),
                "mib_per_million_spans": round((disk_bytes * 1_000_000 / accepted) / (1024**2), 2),
            }
            print(f"[run] M6 disk={m6['mib_per_million_spans']} MiB / 1M spans")

            thirty_ids = list(preload.get("thirty_span_trace_ids", []))
            m3_m4 = measure_m3_m4_queries(adapter, thirty_ids, warm_iterations=args.query_iters)
            print(f"[run] M3/M4: {json.dumps(m3_m4)}")

            machine = target.machine_info()
            version = adapter.version_info()
            _write_run_manifest(
                out_dir,
                args.tool,
                {
                    "suite": "run",
                    "profile": args.profile,
                    "cpus": args.cpus,
                    "memory": args.memory,
                    "seed": args.seed,
                    "m1_rates": args.m1_rates,
                    "m1_hold_secs": args.m1_hold_secs,
                    "m2_probes": args.m2_probes,
                    "preload_spans": args.preload_spans,
                    "query_iters": args.query_iters,
                    "runs": args.runs,
                },
                machine,
                version,
            )

            payload: dict[str, Any] = {
                "timestamp_utc": datetime.now(UTC).isoformat(),
                "tool": args.tool,
                "run_index": run_idx,
                "profile": args.profile,
                "limits": {"cpus": args.cpus, "memory": args.memory},
                "machine": machine,
                "version": version,
                "footprint": adapter.footprint(),
                "m1_sustained_ingest": m1,
                "m2_visibility": m2,
                "m3_m4_queries": m3_m4,
                "m5_memory": {
                    "idle_rss_bytes": m7["idle_rss_bytes"],
                    "held_rss_median_bytes": m1["held_rss_median_bytes"],
                    "held_rss_peak_bytes": m1["held_rss_peak_bytes"],
                    "post_preload_rss_bytes": adapter.memory_bytes(),
                },
                "m6_disk": m6,
                "m7_startup": m7,
                "preload": {
                    "sent_spans": preload["sent_spans"],
                    "accepted_spans": preload["accepted_spans"],
                    "rejected_spans": preload["rejected_spans"],
                    "elapsed_secs": round(float(preload["elapsed_secs"]), 2),
                },
            }
            out_file = out_dir / f"{args.tool}-run{run_idx}-{int(time.time())}.json"
            out_file.write_text(json.dumps(payload, indent=2) + "\n")
            print(f"[run] wrote {out_file}")
        finally:
            if not args.keep_running:
                adapter.stop()
    return 0


def _default_mixed_rates(tool: str) -> list[float]:
    if tool in {"cetra", "cetra-docker"}:
        return [1000.0, 4000.0]
    if tool in {"langfuse", "laminar"}:
        return [1000.0]
    return [50.0]


def _default_preload_rate(tool: str) -> float:
    if tool in {"cetra", "cetra-docker"}:
        return 10000.0
    if tool == "langfuse":
        return 1500.0
    if tool == "laminar":
        return 1000.0
    return 80.0


_SNAPSHOT_VERSION = 1


def _snapshot_dir_for(base_dir: Path, tool: str, profile: str) -> Path:
    return base_dir / f"{tool}-{profile}"


def _load_snapshot_meta(
    snap_dir: Path,
    *,
    tool: str,
    profile: str,
    seed: int,
    preload_spans: int,
) -> dict[str, Any]:
    meta_path = snap_dir / "snapshot.json"
    meta: dict[str, Any] = json.loads(meta_path.read_text())
    expected = {
        "version": _SNAPSHOT_VERSION,
        "tool": tool,
        "profile": profile,
        "seed": seed,
        "preload_spans": preload_spans,
    }
    mismatches = [
        f"{k}: snapshot={meta.get(k)!r} vs requested={v!r}"
        for k, v in expected.items()
        if meta.get(k) != v
    ]
    if mismatches:
        raise RuntimeError(
            f"snapshot at {snap_dir} does not match requested parameters "
            f"({'; '.join(mismatches)}); pass --rebuild-snapshot to recreate it"
        )
    return meta


def _write_snapshot_meta(snap_dir: Path, meta: dict[str, Any]) -> None:
    snap_dir.mkdir(parents=True, exist_ok=True)
    tmp_path = snap_dir / "snapshot.json.tmp"
    final_path = snap_dir / "snapshot.json"
    tmp_path.write_text(json.dumps(meta, indent=2) + "\n")
    tmp_path.replace(final_path)


def cmd_wow(args: argparse.Namespace, repo_root: Path) -> int:
    """Run M6b (settled disk), M11 (analytics & search), and M10 (mixed read+write)."""
    target = LocalTarget(host=args.host)
    adapter = make_adapter(
        args.tool,
        target,
        repo_root,
        profile=args.profile,
        cpus=args.cpus,
        memory=args.memory,
    )
    gen = GenRunner(
        binary=_default_target_dir(repo_root) / "release" / "cetra-bench-gen",
        corpus=Path(args.corpus),
        seed=args.seed,
    )
    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    mixed_rates = (
        [float(x) for x in args.mixed_rates.split(",") if x.strip()]
        if args.mixed_rates
        else _default_mixed_rates(args.tool)
    )
    preload_rate = (
        args.preload_rate if args.preload_rate > 0.0 else _default_preload_rate(args.tool)
    )
    snap_base = Path(args.snapshot_dir).expanduser().resolve() if args.snapshot_dir else None
    snap_dir = _snapshot_dir_for(snap_base, args.tool, args.profile) if snap_base else None

    for run_idx in range(1, args.runs + 1):
        print(
            f"[wow {run_idx}/{args.runs}] {args.tool} "
            f"(preload={args.preload_spans} @ {preload_rate:.0f}/s, mixed={mixed_rates})"
        )
        try:
            use_existing_snapshot = (
                snap_dir is not None
                and (snap_dir / "snapshot.json").is_file()
                and not (args.rebuild_snapshot and run_idx == 1)
            )
            from_snapshot = False
            snapshot_end_dt: datetime | None = None

            if use_existing_snapshot and snap_dir is not None:
                snap_meta = _load_snapshot_meta(
                    snap_dir,
                    tool=args.tool,
                    profile=args.profile,
                    seed=args.seed,
                    preload_spans=args.preload_spans,
                )
                t_restore = time.perf_counter()
                adapter.restore_snapshot(snap_dir)
                adapter.start()
                ready_ms = adapter.wait_ready()
                restore_secs = round(time.perf_counter() - t_restore, 2)
                idle_rss = int(snap_meta["idle_rss_bytes"])
                post_settle_rss = adapter.memory_bytes()
                m6 = dict(snap_meta["m6_disk"])
                preload_summary = dict(snap_meta["preload"])
                accepted = max(int(snap_meta["accepted_spans"]), 1)
                thirty_ids = list(snap_meta["thirty_span_trace_ids"])
                snapshot_end_dt = datetime.fromisoformat(str(snap_meta["snapshot_end_utc"]))
                from_snapshot = True
                print(
                    f"[wow] restored snapshot {snap_dir} in {restore_secs}s "
                    f"(ready={ready_ms:.0f}ms, rss={post_settle_rss / (1024**2):.1f} MiB, "
                    f"spans={accepted}, window_end={snapshot_end_dt.isoformat()})"
                )
            else:
                adapter.reset()
                adapter.start()
                adapter.wait_ready()
                idle_rss = adapter.memory_bytes()
                print(f"[wow] ready, idle_rss={idle_rss / (1024**2):.1f} MiB")

                preload = gen.load(
                    adapter,
                    offset=1_000_000,
                    rate=preload_rate,
                    target_spans=args.preload_spans,
                    spread_hours=20.0,
                )
                vis = wait_trace_visible(adapter, str(preload["last_trace_id"]), timeout_secs=180.0)
                adapter.settle()
                accepted = max(int(preload["accepted_spans"]), 1)
                print(
                    f"[wow] preloaded {accepted} spans in {preload['elapsed_secs']:.1f}s "
                    f"(vis={vis}ms, rejected={preload['rejected_spans']})"
                )

                m6 = measure_m6b_settled_disk(
                    adapter,
                    accepted,
                    timeout_secs=args.settle_timeout_secs,
                    poll_interval_secs=args.settle_poll_secs,
                )
                post_settle_rss = adapter.memory_bytes()
                print(
                    f"[wow] M6 immediate={m6['mib_per_million_spans']} MiB/1M -> "
                    f"M6b settled={m6['settled_mib_per_million_spans']} MiB/1M "
                    f"(settled={m6['settled']} in {m6['settle_elapsed_secs']}s)"
                )

                thirty_ids = list(preload.get("thirty_span_trace_ids", []))
                preload_summary = {
                    "sent_spans": preload["sent_spans"],
                    "accepted_spans": preload["accepted_spans"],
                    "rejected_spans": preload["rejected_spans"],
                    "elapsed_secs": round(float(preload["elapsed_secs"]), 2),
                }

                if snap_dir is not None:
                    snapshot_end_dt = datetime.now(UTC)
                    t_snap = time.perf_counter()
                    adapter.save_snapshot(snap_dir)
                    _write_snapshot_meta(
                        snap_dir,
                        {
                            "version": _SNAPSHOT_VERSION,
                            "tool": args.tool,
                            "profile": args.profile,
                            "seed": args.seed,
                            "preload_spans": args.preload_spans,
                            "corpus": Path(args.corpus).name,
                            "snapshot_end_utc": snapshot_end_dt.isoformat(),
                            "created_utc": datetime.now(UTC).isoformat(),
                            "idle_rss_bytes": idle_rss,
                            "post_settle_rss_bytes": post_settle_rss,
                            "accepted_spans": accepted,
                            "thirty_span_trace_ids": thirty_ids,
                            "preload": preload_summary,
                            "m6_disk": m6,
                        },
                    )
                    snap_secs = round(time.perf_counter() - t_snap, 2)
                    print(
                        f"[wow] saved settled snapshot to {snap_dir} in {snap_secs}s "
                        f"(window_end={snapshot_end_dt.isoformat()})"
                    )
                    adapter.start()
                    adapter.wait_ready()
                    post_settle_rss = adapter.memory_bytes()

            if snapshot_end_dt is not None:
                adapter.set_query_window(snapshot_end_dt, include_live_tail=False)

            m3_m4 = measure_m3_m4_queries(adapter, thirty_ids, warm_iterations=args.query_iters)
            print(f"[wow] M3/M4 idle: {json.dumps(m3_m4)}")

            m11 = measure_m11_analytics_and_search(
                adapter,
                search_term=args.search_term,
                rare_term=args.rare_term,
                dataset_spans=accepted,
                analytics_iters=args.query_iters,
                search_iters=args.search_iters,
            )
            print(
                f"[wow] M11 analytics p50={m11['analytics_by_model']['warm_p50_ms']}ms "
                f"items={m11['analytics_by_model']['items']} | "
                f"search({args.search_term}) p50={m11['search_selective']['warm_p50_ms']}ms "
                f"items={m11['search_selective']['items']} | "
                f"search(miss) p50={m11['search_miss_full_scan']['warm_p50_ms']}ms"
            )

            if args.skip_m10:
                m10: dict[str, Any] = {"runs": [], "skipped": True}
                print("[wow] M10 mixed: skipped (--skip-m10)")
            else:
                if snapshot_end_dt is not None:
                    adapter.set_query_window(snapshot_end_dt, include_live_tail=True)
                else:
                    adapter.set_query_window(None)
                m10, _ = measure_m10_mixed(
                    adapter,
                    gen,
                    thirty_ids,
                    rates=mixed_rates,
                    offset=5_000_000,
                    warm_iterations=args.mixed_query_iters,
                    probes=args.m2_probes,
                    max_duration_secs=args.mixed_max_secs,
                    starting_spans=accepted,
                )
                print(f"[wow] M10 mixed: {json.dumps(m10)}")

            machine = target.machine_info()
            version = adapter.version_info()
            _write_run_manifest(
                out_dir,
                args.tool,
                {
                    "suite": "wow",
                    "profile": args.profile,
                    "cpus": args.cpus,
                    "memory": args.memory,
                    "seed": args.seed,
                    "preload_spans": args.preload_spans,
                    "preload_rate": preload_rate,
                    "settle_timeout_secs": args.settle_timeout_secs,
                    "mixed_rates": mixed_rates,
                    "skip_m10": args.skip_m10,
                    "snapshot_dir": str(snap_dir) if snap_dir else None,
                    "from_snapshot": from_snapshot,
                    "search_term": args.search_term,
                    "rare_term": args.rare_term,
                    "query_iters": args.query_iters,
                    "search_iters": args.search_iters,
                    "mixed_query_iters": args.mixed_query_iters,
                    "m2_probes": args.m2_probes,
                    "runs": args.runs,
                },
                machine,
                version,
            )

            payload: dict[str, Any] = {
                "timestamp_utc": datetime.now(UTC).isoformat(),
                "suite": "wow",
                "tool": args.tool,
                "run_index": run_idx,
                "profile": args.profile,
                "limits": {"cpus": args.cpus, "memory": args.memory},
                "machine": machine,
                "version": version,
                "footprint": adapter.footprint(),
                "m3_m4_queries": m3_m4,
                "m5_memory": {
                    "idle_rss_bytes": idle_rss,
                    "post_settle_rss_bytes": post_settle_rss,
                },
                "m6_disk": m6,
                "m10_mixed": m10,
                "m11_analytics_search": m11,
                "preload": preload_summary,
            }
            if snap_dir is not None:
                payload["snapshot"] = {
                    "dir": str(snap_dir),
                    "from_snapshot": from_snapshot,
                    "window_end_utc": snapshot_end_dt.isoformat() if snapshot_end_dt else None,
                }
            out_file = out_dir / f"{args.tool}-wow-run{run_idx}-{int(time.time())}.json"
            out_file.write_text(json.dumps(payload, indent=2) + "\n")
            print(f"[wow] wrote {out_file}")
        finally:
            adapter.set_query_window(None)
            if not args.keep_running:
                adapter.stop()
    return 0


def cmd_summarize(args: argparse.Namespace) -> int:
    results_dir = Path(args.dir)
    out = summarize_directory(results_dir, cetra_key=args.cetra_key)
    print(f"wrote {results_dir / 'summary.json'} and {results_dir / 'homepage.json'}")
    print("top ratios:", json.dumps(out["homepage"]["top_ratios"], indent=2))
    return 0


def main() -> int:
    repo_root = find_repo_root()
    parser = argparse.ArgumentParser(description="cetra competitor benchmark driver")
    parser.add_argument("--host", default="127.0.0.1", help="Target host (local for now)")
    parser.add_argument(
        "--corpus",
        default=str(_default_corpus(repo_root)),
    )
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--profile", default="default", choices=["default", "small"])
    parser.add_argument("--cpus", type=float, default=None, help="Optional Docker CPU limit")
    parser.add_argument("--memory", default=None, help="Optional Docker memory limit (e.g. 4g)")
    parser.add_argument("--keep-running", action="store_true")

    sub = parser.add_subparsers(dest="cmd", required=True)

    p_smoke = sub.add_parser(
        "smoke", help="Start tool, send spans, verify list, detail, analytics & search"
    )
    p_smoke.add_argument(
        "tool", choices=["cetra", "cetra-docker", "phoenix", "langfuse", "laminar"]
    )
    p_smoke.add_argument("--spans", type=int, default=200)
    p_smoke.add_argument("--search-term", default="photosynthesis")
    p_smoke.add_argument("--rare-term", default="cetra_nonexistent_needle_9x7z")

    p_run = sub.add_parser("run", help="Run M1-M8 on one tool")
    p_run.add_argument("tool", choices=["cetra", "cetra-docker", "phoenix", "langfuse", "laminar"])
    p_run.add_argument("--out", required=True, help="Output directory for raw JSON results")
    p_run.add_argument("--runs", type=int, default=1, help="Number of repeated runs (brief uses 3)")
    p_run.add_argument("--m1-rates", default="50,100,250,500,1000,2000,4000,8000,16000")
    p_run.add_argument("--m1-ramp-secs", type=int, default=30)
    p_run.add_argument("--m1-hold-secs", type=int, default=600)
    p_run.add_argument("--m2-probes", type=int, default=10)
    p_run.add_argument("--preload-spans", type=int, default=50_000)
    p_run.add_argument("--preload-rate", type=float, default=0.0)
    p_run.add_argument("--query-iters", type=int, default=20)

    p_wow = sub.add_parser(
        "wow", help="Run M6b (settled disk), M11 (analytics & search), and M10 (mixed read+write)"
    )
    p_wow.add_argument("tool", choices=["cetra", "cetra-docker", "phoenix", "langfuse", "laminar"])
    p_wow.add_argument("--out", required=True, help="Output directory for raw JSON results")
    p_wow.add_argument("--runs", type=int, default=1)
    p_wow.add_argument("--preload-spans", type=int, default=1_000_000)
    p_wow.add_argument("--preload-rate", type=float, default=0.0)
    p_wow.add_argument("--settle-timeout-secs", type=float, default=1500.0)
    p_wow.add_argument("--settle-poll-secs", type=float, default=30.0)
    p_wow.add_argument("--mixed-rates", default="", help="Comma-separated M10 background rates")
    p_wow.add_argument("--mixed-query-iters", type=int, default=30)
    p_wow.add_argument("--mixed-max-secs", type=int, default=300)
    p_wow.add_argument("--m2-probes", type=int, default=8)
    p_wow.add_argument("--query-iters", type=int, default=20)
    p_wow.add_argument("--search-iters", type=int, default=10)
    p_wow.add_argument("--search-term", default="photosynthesis")
    p_wow.add_argument("--rare-term", default="cetra_nonexistent_needle_9x7z")
    p_wow.add_argument(
        "--snapshot-dir",
        default=None,
        help="Directory to save/restore settled preload snapshots (<dir>/<tool>-<profile>)",
    )
    p_wow.add_argument(
        "--rebuild-snapshot",
        action="store_true",
        help="Force rebuilding the snapshot in --snapshot-dir even if one already exists",
    )
    p_wow.add_argument(
        "--skip-m10",
        action="store_true",
        help="Skip M10 mixed read+write (fast M3/M4/M11 iteration against a snapshot)",
    )

    p_sum = sub.add_parser(
        "summarize", help="Generate summary.json and homepage.json from raw runs"
    )
    p_sum.add_argument("dir", help="Results directory containing raw <tool>-*.json files")
    p_sum.add_argument(
        "--cetra-key",
        default="cetra-docker",
        choices=["cetra", "cetra-docker"],
        help="Which cetra variant to use as primary for homepage ratios",
    )

    args = parser.parse_args()
    if args.cmd == "smoke":
        return cmd_smoke(args, repo_root)
    if args.cmd == "wow":
        return cmd_wow(args, repo_root)
    if args.cmd == "summarize":
        return cmd_summarize(args)
    return cmd_run(args, repo_root)


if __name__ == "__main__":
    sys.exit(main())
