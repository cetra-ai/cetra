"""Unit tests for tools/bench/compare.py."""

from __future__ import annotations

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest import mock

import compare


def _write_json(path: Path, payload: dict[str, Any]) -> Path:
    path.write_text(json.dumps(payload, indent=2), encoding="utf-8")
    return path


def _make_format_payload(
    *,
    suite: str,
    fmt: str = "statam_l1",
    stored_bytes: int = 100_000,
    write_ms: float = 12.5,
    queries: list[dict[str, Any]] | None = None,
    schema_version: int = 1,
) -> dict[str, Any]:
    return {
        "schema_version": schema_version,
        "suite": suite,
        "scale": "full",
        "host": "linux/x86_64",
        "write_threads": 1,
        "read_threads": 1,
        "pack_posting_mode": "frame16",
        "async_reader": True,
        "s3_mode": "real-s3-direct",
        "s3_only": False,
        "formats": [fmt],
        "writes": [
            {
                "workload": f"{suite}_wl",
                "format": fmt,
                "raw_bytes": stored_bytes * 2,
                "stored_bytes": stored_bytes,
                "write_ms": write_ms,
                "write_mib_s": 100.0,
            },
            {
                "workload": f"{suite}_wl",
                "format": "pq_cetra",
                "raw_bytes": stored_bytes * 2,
                "stored_bytes": stored_bytes * 3,
                "write_ms": write_ms * 2,
                "write_mib_s": 50.0,
            },
        ],
        "queries": queries
        if queries is not None
        else [
            {
                "workload": f"{suite}_wl",
                "query": "q_fast",
                "format": fmt,
                "rows_matched": 42,
                "local_ms": 0.5,
                "local_p95_ms": 0.8,
                "s3_ms": 20.0,
                "s3_gets": 2,
                "s3_bytes": 4096,
                "cold_open_gets": 1,
                "cold_open_tail_bytes": 1024,
            },
            {
                "workload": f"{suite}_wl",
                "query": "q_slow",
                "format": fmt,
                "rows_matched": 100,
                "local_ms": 8.0,
                "local_p95_ms": 10.0,
                "s3_ms": 80.0,
                "s3_gets": 4,
                "s3_bytes": 16384,
                "cold_open_gets": None,
                "cold_open_tail_bytes": None,
            },
        ],
        "gates": [],
    }


def _make_peak_mem_payload(
    *,
    fmt: str = "statam_l1",
    write_peak_1t: int = 10_000_000,
    write_peak_8t: int = 25_000_000,
    read_peak_scan: int = 12_000_000,
    read_peak_lookup: int = 4_000_000,
) -> dict[str, Any]:
    return {
        "schema_version": 1,
        "suite": "peak_mem",
        "scale": "full",
        "writes": [
            {
                "workload": "W3_spans",
                "format": fmt,
                "threads": 1,
                "stored_bytes": 500_000,
                "elapsed_ms": 10.0,
                "peak_live_bytes": write_peak_1t + 1000,
                "peak_delta_bytes": write_peak_1t,
                "allocated_bytes": write_peak_1t * 2,
            },
            {
                "workload": "W3_spans",
                "format": fmt,
                "threads": 8,
                "stored_bytes": 500_000,
                "elapsed_ms": 6.0,
                "peak_live_bytes": write_peak_8t + 1000,
                "peak_delta_bytes": write_peak_8t,
                "allocated_bytes": write_peak_8t * 2,
            },
            {
                "workload": "W3_spans",
                "format": "pq_cetra",
                "threads": 1,
                "stored_bytes": 700_000,
                "elapsed_ms": 20.0,
                "peak_live_bytes": 99_000_000,
                "peak_delta_bytes": 99_000_000,
                "allocated_bytes": 199_000_000,
            },
        ],
        "reads": [
            {
                "workload": "W3_spans",
                "query": "full_scan",
                "format": fmt,
                "matched": 100_000,
                "elapsed_ms": 15.0,
                "peak_live_bytes": read_peak_scan + 500,
                "peak_delta_bytes": read_peak_scan,
                "allocated_bytes": read_peak_scan * 2,
            },
            {
                "workload": "W3_spans",
                "query": "point_lookup",
                "format": fmt,
                "matched": 1,
                "elapsed_ms": 1.2,
                "peak_live_bytes": read_peak_lookup + 500,
                "peak_delta_bytes": read_peak_lookup,
                "allocated_bytes": read_peak_lookup * 2,
            },
        ],
    }


def _sample_ingest_text(
    *,
    spans_per_sec: float = 250000.0,
    write_amp: float = 1.42,
) -> str:
    return (
        "running 1 test\n"
        f"ingest: 7500000 spans in 30.0 s = {spans_per_sec:.0f} spans/s, "
        "412.5 MiB/s Arrow, 1730 Arrow bytes per span, 0 backpressure retries\n"
        "payload: 1200 payload bytes per span, 14.0% LLM spans, generation 12.0% of writer time\n"
        "drain: shutdown flushed in 1.25 s; flushed object bytes 1000000000\n"
        "compaction: 2 passes, 4 jobs, 0 failed, 3.1 s, input 400000000 bytes (123.0 MiB/s), "
        "output 420000000 bytes\n"
        f"write amplification: {write_amp:.2f} = (flush 1000000000 + compaction output 420000000) "
        "/ flush 1000000000\n"
        "test ingest_benchmark ... ok\n"
    )


def _sample_trace_text(
    *,
    q1_p50: float = 12.4,
    q1_pass: str = "pass",
    q1_diff: int = 0,
    rss_bytes: int = 536870912,
) -> str:
    return (
        "Dataset: 50000 traces, 1000000 spans\n"
        f"Peak RSS (VmHWM): 512.0 MiB ({rss_bytes} bytes)\n\n"
        "| query | mode | cold | p50 | p95 | max | target | pass | rows | differing ids |\n"
        "|---|---|---:|---:|---:|---:|---:|---|---:|---:|\n"
        f"| Q1 | list | 25.1 | {q1_p50:.1f} | 18.2 | 22.0 | 200 | {q1_pass} | 50 | {q1_diff} |\n"
        "| Q4a | lookup | 8.2 | 4.0 | 6.5 | 9.1 | 100 | pass | 20 | 0 |\n"
        "| Q5 | sql | 45.0 | 32.5 | 40.0 | 55.0 | 2000 | pass | 24 | 0 |\n"
    )


def _make_wow_payload(*, settled_mib: float = 810.5, vis_p50: float = 9.0) -> dict[str, Any]:
    return {
        "m6_disk": {"settled_mib_per_million_spans": settled_mib},
        "m3_m4_queries": {
            "list_unfiltered": {"warm_p50_ms": 4.2, "warm_p95_ms": 5.8},
            "trace_detail_30_spans": {"p50_ms": 3.1, "p95_ms": 4.0},
        },
        "m11_analytics_search": {
            "analytics_by_model": {"warm_p50_ms": 6.4},
            "search_selective": {"warm_p50_ms": 11.2},
        },
        "m10_mixed": {
            "runs": [
                {
                    "visibility": {"p50_ms": vis_p50, "p95_ms": vis_p50 * 1.5},
                }
            ]
        },
    }


def _make_ext_payload(
    *,
    rps: float = 215.4,
    total_errors: int = 0,
    deep_pag_total: float = 94.2,
    filter_errors_p50: float = 5.1,
) -> dict[str, Any]:
    return {
        "search_matrix": {
            "selective_ascii": {"status": 200, "warm_p50_ms": 11.5},
            "cjk_zh": {"status": 0, "warm_p50_ms": None},
        },
        "endpoints": {
            "filter_errors": {"status": 200, "warm_p50_ms": filter_errors_p50},
            "filter_model": {"status": 504, "warm_p50_ms": None},
            "deep_pagination_10p": {"status": 200, "total_ms": deep_pag_total},
        },
        "concurrency": {
            "rps": rps,
            "total_errors": total_errors,
        },
    }


class TestCompareHarness(unittest.TestCase):
    def test_geomean_ignores_non_positive(self) -> None:
        self.assertAlmostEqual(compare.geomean([2.0, 8.0, 0.0, -5.0]), 4.0, places=9)
        self.assertEqual(compare.geomean([0.0, -1.0, float("nan"), float("inf")]), 0.0)
        self.assertEqual(compare.geomean([]), 0.0)

    def test_parse_format_json_aggregates_size_local_r2_and_gets(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            p1 = _write_json(
                root / "core.json",
                _make_format_payload(suite="core", stored_bytes=100_000, write_ms=10.0),
            )
            p2 = _write_json(
                root / "ext.json",
                _make_format_payload(
                    suite="external",
                    stored_bytes=200_000,
                    write_ms=25.0,
                    queries=[
                        {
                            "workload": "clickbench_100k",
                            "query": "q_agg",
                            "format": "statam_l1",
                            "rows_matched": 10,
                            "local_ms": 2.0,
                            "local_p95_ms": 3.0,
                            "s3_ms": 40.0,
                            "s3_gets": 3,
                            "s3_bytes": 8192,
                            "cold_open_gets": 1,
                            "cold_open_tail_bytes": 512,
                        }
                    ],
                ),
            )

            summary = compare.parse_format_json([p1, p2], "statam_l1")
            self.assertEqual(summary.total_stored_bytes, 300_000)
            self.assertAlmostEqual(summary.total_write_ms, 35.0)
            self.assertEqual(summary.total_s3_gets, 9)
            self.assertEqual(summary.total_s3_bytes, 28672)
            self.assertEqual(
                summary.workload_stored_bytes,
                {"core_wl": 100_000, "external_wl": 200_000},
            )
            # local: (0.5 * 8.0 * 2.0)^(1/3) = 2.0
            self.assertAlmostEqual(summary.local_geomean_ms, 2.0, places=6)
            # s3: (20.0 * 80.0 * 40.0)^(1/3) = 40.0
            self.assertAlmostEqual(summary.s3_geomean_ms, 40.0, places=6)
            self.assertIn("core_wl/q_fast", summary.queries)
            self.assertIn("clickbench_100k/q_agg", summary.queries)

            bad = _write_json(
                root / "bad.json",
                _make_format_payload(suite="core", schema_version=2),
            )
            with self.assertRaises(ValueError):
                compare.parse_format_json([bad], "statam_l1")

    def test_parse_peak_mem_json_extracts_write_and_read_peaks(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = _write_json(Path(tmp) / "peak.json", _make_peak_mem_payload())
            summary = compare.parse_peak_mem_json(p, "statam_l1")
            self.assertEqual(summary.max_write_peak_delta_bytes, 25_000_000)
            self.assertEqual(summary.max_read_peak_delta_bytes, 12_000_000)
            self.assertEqual(summary.writes[("W3_spans", 1)].peak_delta_bytes, 10_000_000)
            self.assertEqual(summary.writes[("W3_spans", 8)].peak_live_bytes, 25_001_000)
            self.assertEqual(summary.reads[("W3_spans", "point_lookup")].allocated_bytes, 8_000_000)

    def test_parse_storage_output_extracts_ingest_and_trace_latencies(self) -> None:
        summary = compare.parse_storage_output(_sample_ingest_text(), _sample_trace_text())
        self.assertEqual(summary.spans, 7_500_000)
        self.assertAlmostEqual(summary.ingest_secs, 30.0)
        self.assertAlmostEqual(summary.spans_per_sec, 250_000.0)
        self.assertAlmostEqual(summary.mib_per_sec, 412.5)
        self.assertAlmostEqual(summary.drain_secs, 1.25)
        self.assertAlmostEqual(summary.write_amplification, 1.42)
        self.assertEqual(summary.peak_rss_bytes, 536_870_912)
        self.assertEqual(set(summary.queries.keys()), {"Q1", "Q4a", "Q5"})
        self.assertAlmostEqual(summary.queries["Q1"].cold_ms, 25.1)
        self.assertAlmostEqual(summary.queries["Q1"].p50_ms, 12.4)
        self.assertAlmostEqual(summary.queries["Q1"].p95_ms, 18.2)
        self.assertAlmostEqual(summary.queries["Q1"].max_ms, 22.0)
        self.assertTrue(summary.queries["Q1"].passed)
        self.assertEqual(summary.queries["Q1"].differing_ids, 0)

        with self.assertRaises(ValueError):
            compare.parse_storage_output("missing ingest", _sample_trace_text())
        with self.assertRaises(ValueError):
            compare.parse_storage_output(_sample_ingest_text(), "no table rows")

    def test_parse_server_1m_extracts_wow_search_endpoints_deep_pagination_and_concurrency(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            wow = _write_json(root / "wow.json", _make_wow_payload())
            ext = _write_json(root / "ext.json", _make_ext_payload())
            s = compare.parse_server_1m(wow, ext)

            self.assertAlmostEqual(s.settled_mib_per_million_spans, 810.5)
            self.assertAlmostEqual(s.list_unfiltered_warm_p50_ms, 4.2)
            self.assertAlmostEqual(s.trace_detail_30_spans_p50_ms, 3.1)
            self.assertAlmostEqual(s.analytics_by_model_warm_p50_ms, 6.4)
            self.assertAlmostEqual(s.search_selective_warm_p50_ms, 11.2)
            self.assertAlmostEqual(s.m10_visibility_p50_ms or 0.0, 9.0)
            self.assertEqual(s.search_matrix_p50_ms, {"selective_ascii": 11.5})
            self.assertEqual(s.search_timeouts, ["cjk_zh"])
            self.assertAlmostEqual(s.deep_pagination_total_ms or 0.0, 94.2)
            self.assertEqual(s.endpoints_p50_ms, {"filter_errors": 5.1})
            self.assertEqual(s.endpoint_timeouts, ["filter_model"])
            self.assertAlmostEqual(s.concurrency_rps, 215.4)
            self.assertEqual(s.concurrency_total_errors, 0)

    def test_analyze_comparison_flags_latency_throughput_size_get_and_error_regressions(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            base_fmt_p = _write_json(
                root / "base_fmt.json",
                _make_format_payload(suite="core", stored_bytes=100_000),
            )
            cand_fmt_p = _write_json(
                root / "cand_fmt.json",
                _make_format_payload(
                    suite="core",
                    stored_bytes=108_000,  # +8% > 5% size threshold
                    queries=[
                        {
                            "workload": "core_wl",
                            "query": "q_fast",
                            "format": "statam_l1",
                            "rows_matched": 42,
                            "local_ms": 0.9,  # +80% but base 0.5 < 1.0 ms -> skipped per-query
                            "local_p95_ms": 1.2,
                            "s3_ms": 20.0,
                            "s3_gets": 5,  # total gets 6 -> 10 (+66.7%)
                            "s3_bytes": 4096,
                        },
                        {
                            "workload": "core_wl",
                            "query": "q_slow",
                            "format": "statam_l1",
                            "rows_matched": 100,
                            "local_ms": 12.0,  # +50% on >= 1.0 ms query -> flagged
                            "local_p95_ms": 14.0,
                            "s3_ms": 100.0,  # +25% -> flagged
                            "s3_gets": 5,
                            "s3_bytes": 16384,
                        },
                    ],
                ),
            )
            base_pm_p = _write_json(root / "base_pm.json", _make_peak_mem_payload())
            cand_pm_p = _write_json(
                root / "cand_pm.json",
                _make_peak_mem_payload(write_peak_8t=30_000_000),  # +20%
            )
            base_wow = _write_json(root / "base_wow.json", _make_wow_payload())
            cand_wow = _write_json(root / "cand_wow.json", _make_wow_payload(settled_mib=900.0))
            base_ext = _write_json(root / "base_ext.json", _make_ext_payload())
            cand_ext = _write_json(
                root / "cand_ext.json",
                _make_ext_payload(rps=150.0, total_errors=3, deep_pag_total=120.0),
            )

            results: dict[str, dict[str, Any]] = {
                "base": {
                    "format-r2-direct": {
                        "statam_l1": compare.parse_format_json([base_fmt_p], "statam_l1")
                    },
                    "peak-mem": {"statam_l1": compare.parse_peak_mem_json(base_pm_p, "statam_l1")},
                    "storage": compare.parse_storage_output(
                        _sample_ingest_text(), _sample_trace_text()
                    ),
                    "server-1m": compare.parse_server_1m(base_wow, base_ext),
                },
                "head": {
                    "format-r2-direct": {
                        "statam_l1": compare.parse_format_json([cand_fmt_p], "statam_l1")
                    },
                    "peak-mem": {"statam_l1": compare.parse_peak_mem_json(cand_pm_p, "statam_l1")},
                    "storage": compare.parse_storage_output(
                        _sample_ingest_text(spans_per_sec=200_000.0, write_amp=1.80),
                        _sample_trace_text(q1_p50=16.0, q1_pass="miss", q1_diff=2),
                    ),
                    "server-1m": compare.parse_server_1m(cand_wow, cand_ext),
                },
            }

            findings = compare.analyze_comparison(
                ["base", "head"],
                results,
                regression_threshold=0.10,
                size_threshold=0.05,
            )
            metrics = {(f.suite, f.metric): f for f in findings}

            # Format size, latency, S3 GETs; sub-1ms per-query local_ms skipped
            self.assertIn(("format-r2-direct", "statam_l1.total_stored_bytes"), metrics)
            self.assertIn(("format-r2-direct", "statam_l1.total_s3_gets"), metrics)
            self.assertIn(("format-r2-direct", "statam_l1.local_geomean_ms"), metrics)
            self.assertIn(("format-r2-direct", "statam_l1.core_wl/q_slow.local_ms"), metrics)
            self.assertIn(("format-r2-direct", "statam_l1.core_wl/q_slow.s3_ms"), metrics)
            self.assertNotIn(("format-r2-direct", "statam_l1.core_wl/q_fast.local_ms"), metrics)

            # Peak memory
            self.assertIn(("peak-mem", "statam_l1.write.W3_spans/8t.peak_delta_bytes"), metrics)

            # Storage throughput, write_amp, latency, and threshold=0 correctness gates
            self.assertIn(("storage", "ingest.spans_per_sec"), metrics)
            self.assertIn(("storage", "ingest.write_amplification"), metrics)
            self.assertIn(("storage", "trace.Q1.p50_ms"), metrics)
            self.assertEqual(metrics[("storage", "trace.Q1.differing_ids")].threshold_pct, 0.0)
            self.assertEqual(metrics[("storage", "trace.Q1.passed")].threshold_pct, 0.0)

            # Server-1M size, latency, throughput, and error gate
            self.assertIn(("server-1m", "m6_disk.settled_mib_per_million_spans"), metrics)
            self.assertIn(("server-1m", "endpoints.deep_pagination_10p.total_ms"), metrics)
            self.assertIn(("server-1m", "concurrency.rps"), metrics)
            self.assertEqual(metrics[("server-1m", "concurrency.total_errors")].threshold_pct, 0.0)

    def test_analyze_comparison_passes_when_within_threshold(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            p1 = _write_json(
                root / "f1.json",
                _make_format_payload(suite="core", stored_bytes=100_000),
            )
            p2 = _write_json(
                root / "f2.json",
                _make_format_payload(
                    suite="core",
                    stored_bytes=103_000,  # +3% <= 5%
                    queries=[
                        {
                            "workload": "core_wl",
                            "query": "q_fast",
                            "format": "statam_l1",
                            "rows_matched": 42,
                            "local_ms": 0.54,
                            "local_p95_ms": 0.85,
                            "s3_ms": 21.0,
                            "s3_gets": 2,
                            "s3_bytes": 4096,
                        },
                        {
                            "workload": "core_wl",
                            "query": "q_slow",
                            "format": "statam_l1",
                            "rows_matched": 100,
                            "local_ms": 8.5,  # +6.25% <= 10%
                            "local_p95_ms": 10.5,
                            "s3_ms": 84.0,  # +5% <= 10%
                            "s3_gets": 4,
                            "s3_bytes": 16384,
                        },
                    ],
                ),
            )
            results: dict[str, dict[str, Any]] = {
                "base": {
                    "format-local": {"statam_l1": compare.parse_format_json([p1], "statam_l1")},
                    "storage": compare.parse_storage_output(
                        _sample_ingest_text(), _sample_trace_text()
                    ),
                },
                "head": {
                    "format-local": {"statam_l1": compare.parse_format_json([p2], "statam_l1")},
                    "storage": compare.parse_storage_output(
                        _sample_ingest_text(spans_per_sec=240_000.0, write_amp=1.45),
                        _sample_trace_text(q1_p50=13.0),
                    ),
                },
            }
            findings = compare.analyze_comparison(
                ["base", "head"],
                results,
                regression_threshold=0.10,
                size_threshold=0.05,
            )
            self.assertEqual(findings, [])

    def test_render_markdown_includes_sha256_and_all_sections(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fmt_p = _write_json(root / "f.json", _make_format_payload(suite="core"))
            pm_p = _write_json(root / "pm.json", _make_peak_mem_payload())
            wow_p = _write_json(root / "wow.json", _make_wow_payload())
            ext_p = _write_json(root / "ext.json", _make_ext_payload())
            results: dict[str, dict[str, Any]] = {
                "base": {
                    "format-local": {"statam_l1": compare.parse_format_json([fmt_p], "statam_l1")},
                    "peak-mem": {"statam_l1": compare.parse_peak_mem_json(pm_p, "statam_l1")},
                    "storage": compare.parse_storage_output(
                        _sample_ingest_text(), _sample_trace_text()
                    ),
                    "server-1m": compare.parse_server_1m(wow_p, ext_p),
                },
                "head": {
                    "format-local": {"statam_l1": compare.parse_format_json([fmt_p], "statam_l1")},
                    "peak-mem": {"statam_l1": compare.parse_peak_mem_json(pm_p, "statam_l1")},
                    "storage": compare.parse_storage_output(
                        _sample_ingest_text(), _sample_trace_text()
                    ),
                    "server-1m": compare.parse_server_1m(wow_p, ext_p),
                },
            }
            digest_base = "a" * 64
            digest_head = "b" * 64
            md = compare.render_markdown(
                timestamp_utc="2026-12-06T00:00:00+00:00",
                refs=["base", "head"],
                suites=["format-local", "peak-mem", "storage", "server-1m"],
                binaries={
                    "base": {"core_bench": digest_base},
                    "head": {"core_bench": digest_head},
                },
                warnings=["sample warning"],
                results=results,
                regressions=[
                    compare.RegressionFinding(
                        suite="storage",
                        metric="trace.Q1.p50_ms",
                        base_value=10.0,
                        candidate_value=15.0,
                        delta_pct=50.0,
                        threshold_pct=10.0,
                        ref="head",
                    )
                ],
                regression_threshold=0.10,
                size_threshold=0.05,
            )
            self.assertIn(digest_base, md)
            self.assertIn(digest_head, md)
            self.assertIn("## Warnings", md)
            self.assertIn("## Binaries (SHA-256)", md)
            self.assertIn("## Regressions", md)
            self.assertIn("## Suite: `format-local`", md)
            self.assertIn("## Suite: `peak-mem`", md)
            self.assertIn("## Suite: `storage`", md)
            self.assertIn("## Suite: `server-1m`", md)

    def test_dry_run_validates_args_without_spawning_builds(self) -> None:
        with (
            mock.patch.object(subprocess, "run") as run_mock,
            mock.patch("builtins.print") as print_mock,
        ):
            rc = compare.main(
                [
                    "--refs",
                    "origin/main",
                    "HEAD",
                    "--suites",
                    "format-local,storage",
                    "--formats",
                    "statam_l0,statam_l1",
                    "--scale",
                    "quick",
                    "--dry-run",
                ]
            )
            self.assertEqual(rc, 0)
            run_mock.assert_not_called()
            printed = "\n".join(str(c.args[0]) for c in print_mock.call_args_list)
            plan = json.loads(printed)
            self.assertTrue(plan["dry_run"])
            self.assertEqual(plan["refs"], ["origin/main", "HEAD"])
            self.assertEqual(plan["formats"], ["statam_l0", "statam_l1"])

        with self.assertRaises(SystemExit):
            compare.parse_args(["--refs", "only-one", "--dry-run"])
        with self.assertRaises(SystemExit):
            compare.parse_args(["--refs", "main", "main", "--dry-run"])
        with self.assertRaises(SystemExit):
            compare.parse_args(["--refs", "main", "HEAD", "main", "--dry-run"])
        with self.assertRaises(SystemExit):
            compare.parse_args(["--refs", "a", "b", "--suites", "nonexistent", "--dry-run"])

    def test_server_1m_query_timeout_regression_flagged(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            wow_p = _write_json(root / "wow.json", _make_wow_payload())
            base_ext_p = _write_json(root / "base_ext.json", _make_ext_payload())
            cand_ext_payload = _make_ext_payload()
            cand_ext_payload["search_matrix"]["selective_ascii"] = {
                "status": 0,
                "warm_p50_ms": None,
            }
            cand_ext_payload["endpoints"]["filter_errors"] = {
                "status": "timeout",
                "warm_p50_ms": 45000.0,
            }
            cand_ext_payload["endpoints"]["deep_pagination_10p"] = {
                "status": 504,
                "total_ms": None,
            }
            cand_ext_p = _write_json(root / "cand_ext.json", cand_ext_payload)

            results: dict[str, dict[str, Any]] = {
                "base": {"server-1m": compare.parse_server_1m(wow_p, base_ext_p)},
                "head": {"server-1m": compare.parse_server_1m(wow_p, cand_ext_p)},
            }
            findings = compare.analyze_comparison(["base", "head"], results)
            by_metric = {f.metric: f for f in findings}
            self.assertIn("search_matrix.selective_ascii.timeout", by_metric)
            self.assertEqual(by_metric["search_matrix.selective_ascii.timeout"].threshold_pct, 0.0)
            self.assertIn("endpoints.filter_errors.timeout", by_metric)
            self.assertEqual(by_metric["endpoints.filter_errors.timeout"].threshold_pct, 0.0)
            self.assertIn("endpoints.deep_pagination_10p.timeout", by_metric)
            self.assertEqual(by_metric["endpoints.deep_pagination_10p.timeout"].threshold_pct, 0.0)

    def test_r2_suite_fails_fast_without_s3_env(self) -> None:
        clean_env = {k: v for k, v in os.environ.items() if k not in compare.REQUIRED_S3_ENV}
        with (
            mock.patch.dict(os.environ, clean_env, clear=True),
            mock.patch.object(subprocess, "run") as run_mock,
        ):
            rc = compare.main(["--refs", "base", "head", "--suites", "format-r2-direct"])
            self.assertEqual(rc, 1)
            run_mock.assert_not_called()

        with mock.patch.dict(
            os.environ,
            {
                "AWS_ENDPOINT_URL": "https://r2.example",
                "AWS_ACCESS_KEY_ID": "key",
            },
            clear=True,
        ):
            with self.assertRaises(RuntimeError) as ctx:
                compare.validate_runtime_preconditions(
                    ["format-r2-cache"],
                    env=os.environ,
                    main_repo=Path("."),
                )
            self.assertIn("AWS_SECRET_ACCESS_KEY", str(ctx.exception))

    def test_duplicate_binary_warning_and_env_normalization(self) -> None:
        warnings = compare.check_duplicate_binaries(
            {"base": "111111111111", "head": "222222222222"},
            {
                "base": {"core_bench": "deadbeef" * 8},
                "head": {"core_bench": "deadbeef" * 8},
            },
        )
        self.assertEqual(len(warnings), 1)
        self.assertIn("core_bench", warnings[0])

        same_commit_warnings = compare.check_duplicate_binaries(
            {"base": "111111111111", "head": "111111111111"},
            {
                "base": {"core_bench": "deadbeef" * 8},
                "head": {"core_bench": "deadbeef" * 8},
            },
        )
        self.assertEqual(same_commit_warnings, [])

        base_env = {
            "PATH": "/usr/bin",
            "STATAM_SWE_DIR": "/tmp/swe",
            "STATAM_OASST2": "/tmp/oasst",
            "CETRA_PACK_POSTING_MODE": "row",
            "STATAM_REAL_S3": "direct",
            "STATAM_S3_ONLY": "1",
            "CETRA_ASYNC_READER": "1",
        }
        norm_local = compare.build_clean_env(
            base_env,
            keep_env=False,
            target_dir=Path("/tmp/target"),
            scale="quick",
            suite="format-local",
        )
        self.assertEqual(norm_local["CARGO_TARGET_DIR"], "/tmp/target")
        self.assertEqual(norm_local["STATAM_BENCH_SCALE"], "quick")
        for key in compare.UNSET_NOISY_ENV:
            self.assertNotIn(key, norm_local)
        self.assertNotIn("STATAM_REAL_S3", norm_local)
        self.assertNotIn("STATAM_S3_ONLY", norm_local)
        self.assertNotIn("CETRA_ASYNC_READER", norm_local)

        kept_cache = compare.build_clean_env(
            base_env,
            keep_env=True,
            target_dir=Path("/tmp/target"),
            scale="full",
            suite="format-r2-cache",
        )
        self.assertEqual(kept_cache["STATAM_SWE_DIR"], "/tmp/swe")
        self.assertEqual(kept_cache["STATAM_REAL_S3"], "readcache")
        self.assertEqual(kept_cache["STATAM_S3_ONLY"], "1")
        self.assertNotIn("CETRA_ASYNC_READER", kept_cache)

    def test_wrap_memory_max_and_json_payload_schema(self) -> None:
        cmd = ["/bin/echo", "hi"]
        self.assertEqual(
            compare.wrap_memory_max(cmd, memory_max="32G", use_systemd=True),
            ["systemd-run", "--user", "--scope", "-p", "MemoryMax=32G", "--", "/bin/echo", "hi"],
        )
        self.assertEqual(
            compare.wrap_memory_max(cmd, memory_max="none", use_systemd=True),
            cmd,
        )
        self.assertEqual(
            compare.wrap_memory_max(cmd, memory_max="32G", use_systemd=False),
            cmd,
        )

        with tempfile.TemporaryDirectory() as tmp:
            pm_p = _write_json(Path(tmp) / "pm.json", _make_peak_mem_payload())
            payload = compare.build_comparison_payload(
                timestamp_utc="2026-12-06T00:00:00+00:00",
                refs=["base", "head"],
                suites=["peak-mem"],
                binaries={"base": {}, "head": {}},
                warnings=[],
                results={
                    "base": {
                        "peak-mem": {"statam_l1": compare.parse_peak_mem_json(pm_p, "statam_l1")}
                    },
                    "head": {
                        "peak-mem": {"statam_l1": compare.parse_peak_mem_json(pm_p, "statam_l1")}
                    },
                },
                regressions=[],
            )
            encoded = json.dumps(payload)
            decoded = json.loads(encoded)
            self.assertEqual(decoded["schema_version"], 1)
            self.assertIn(
                "W3_spans/1t", decoded["results"]["base"]["peak-mem"]["statam_l1"]["writes"]
            )

    def test_main_fail_on_regression_returns_exit_code_2_and_writes_artifacts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            out_dir = root / "out"
            corpus = root / "corpus.jsonl.gz"
            corpus.write_bytes(b"")

            ingest_map = {
                "base": _sample_ingest_text(spans_per_sec=250_000.0),
                "head": _sample_ingest_text(spans_per_sec=150_000.0),
            }
            trace_map = {
                "base": _sample_trace_text(q1_p50=10.0),
                "head": _sample_trace_text(q1_p50=20.0),
            }

            def fake_create_wt(_main: Path, wt: Path, ref: str) -> str:
                wt.mkdir(parents=True, exist_ok=True)
                return f"commit-{ref}"

            def fake_storage(
                _wt: Path,
                *,
                slug: str,
                binaries_out: dict[str, str],
                **_: object,
            ) -> compare.StorageSummary:
                ref = "base" if slug.startswith("00-") else "head"
                binaries_out["ingest_bench"] = "1" * 64 if ref == "base" else "2" * 64
                binaries_out["trace_bench"] = "3" * 64 if ref == "base" else "4" * 64
                return compare.parse_storage_output(ingest_map[ref], trace_map[ref])

            with (
                mock.patch.dict(os.environ, {"CETRA_BENCH_CORPUS": str(corpus)}),
                mock.patch.object(compare, "_systemd_scope_available", return_value=False),
                mock.patch.object(compare, "_create_worktree", side_effect=fake_create_wt),
                mock.patch.object(compare, "_cleanup_worktree"),
                mock.patch.object(compare, "_run_storage_suite", side_effect=fake_storage),
            ):
                rc = compare.main(
                    [
                        "--refs",
                        "base",
                        "head",
                        "--suites",
                        "storage",
                        "--out",
                        str(out_dir),
                        "--fail-on-regression",
                    ]
                )

            self.assertEqual(rc, 2)
            comp_json = json.loads((out_dir / "comparison.json").read_text(encoding="utf-8"))
            self.assertEqual(comp_json["schema_version"], 1)
            self.assertEqual(comp_json["refs"], ["base", "head"])
            self.assertGreaterEqual(len(comp_json["regressions"]), 2)
            comp_md = (out_dir / "comparison.md").read_text(encoding="utf-8")
            self.assertIn("1" * 64, comp_md)
            self.assertIn("trace.Q1.p50_ms", comp_md)


if __name__ == "__main__":
    unittest.main()
