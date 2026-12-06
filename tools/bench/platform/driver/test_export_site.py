"""Unit tests for export_site.py."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path
from typing import Any

from export_site import METRIC_SPECS, export_benchmarks_json, main

REPO_ROOT = Path(__file__).resolve().parents[4]
TEMPLATE_PATH = REPO_ROOT / "website" / "src" / "marketing" / "data" / "benchmarks.json"
MIB = 1024 * 1024


def _make_truemax_run(tool: str, idx: int, scale: float) -> dict[str, Any]:
    return {
        "tool": tool,
        "run_index": idx,
        "footprint": {"services": 1 if tool == "cetra" else 7},
        "m1_sustained_ingest": {
            "achieved_spans_per_sec": 42000.0 * scale,
            "visibility_ms": 50.0 * scale,
        },
        "m2_visibility": {
            "p50_ms": 14.0 * scale,
            "p95_ms": 24.0 * scale,
        },
        "m5_memory": {
            "idle_rss_bytes": int(80.0 * scale * MIB),
        },
        "m7_startup": {
            "total_startup_ms": 2100.0 * scale,
        },
    }


def _make_wow_run(tool: str, idx: int, scale: float) -> dict[str, Any]:
    return {
        "tool": tool,
        "run_index": idx,
        "m3_m4_queries": {
            "list_unfiltered": {"warm_p50_ms": 5.0 * scale, "warm_p95_ms": 6.0 * scale},
            "list_filtered_chat": {"warm_p50_ms": 5.5 * scale, "warm_p95_ms": 6.2 * scale},
            "trace_detail_30_spans": {"p50_ms": 3.5 * scale, "p95_ms": 4.2 * scale},
        },
        "m5_memory": {
            "post_settle_rss_bytes": int(140.0 * scale * MIB),
        },
        "m6_disk": {
            "settled_mib_per_million_spans": 820.0 * scale,
        },
        "m10_mixed": {
            "runs": [
                {
                    "list_unfiltered": {"p50_ms": 5.2 * scale, "p95_ms": 11.0 * scale},
                    "trace_detail_30_spans": {"p50_ms": 4.0 * scale, "p95_ms": 4.8 * scale},
                    "visibility": {"p50_ms": 8.0 * scale, "p95_ms": 15.0 * scale},
                    "rss_median_bytes": int(520.0 * scale * MIB),
                }
            ]
        },
    }


def _make_extended_run(tool: str, idx: int, scale: float) -> dict[str, Any]:
    ep_keys = [
        ("filter_errors", 50),
        ("filter_model", 50),
        ("filter_high_latency_2s", 50),
        ("filter_user_u42", 7),
        ("dashboard_timeseries_1h", 24),
        ("dashboard_by_model", 10),
    ]
    endpoints: dict[str, Any] = {
        key: {
            "status": 200,
            "warm_p50_ms": 10.0 * scale,
            "items": items,
        }
        for key, items in ep_keys
    }
    endpoints["filter_high_latency_2s"]["warm_p50_ms"] = 2.5 * scale
    endpoints["deep_pagination_10p"] = {"status": 200, "total_ms": 35.0 * scale}

    search_keys = [
        ("selective_ascii", 500),
        ("common_python", 500),
        ("common_error", 500),
        ("multiword_phrase", 500),
        ("long_phrase_75b", 168),
        ("short_2char", 500),
        ("accented_es", 161),
        ("cyrillic_ru", 169),
        ("cjk_zh", 299),
        ("miss_ascii", 0),
        ("miss_cjk", 0),
        ("miss_long_84b", 0),
    ]
    search_matrix = {
        key: {
            "status": 200,
            "warm_p50_ms": 12.0 * scale,
            "items": items,
        }
        for key, items in search_keys
    }
    return {
        "tool": tool,
        "run_index": idx,
        "restore_secs": 0.4 * scale,
        "endpoints": endpoints,
        "concurrency": {
            "rps": 200.0 * scale,
            "peak_rss_mib": 1000.0 * scale,
        },
        "search_matrix": search_matrix,
    }


class ExportSiteTest(unittest.TestCase):
    def test_all_37_template_metrics_are_mapped(self) -> None:
        template = json.loads(TEMPLATE_PATH.read_text(encoding="utf-8"))
        template_ids = [r["id"] for r in template["results"]]
        spec_ids = [s.metric_id for s in METRIC_SPECS]
        self.assertEqual(len(template_ids), 37)
        self.assertEqual(set(spec_ids), set(template_ids))

    def test_noop_preserves_existing_benchmarks_json(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_path = Path(tmp) / "benchmarks.json"
            rc = main(["--template", str(TEMPLATE_PATH), "--out", str(out_path)])
            self.assertEqual(rc, 0)
            self.assertEqual(
                json.loads(out_path.read_text(encoding="utf-8")),
                json.loads(TEMPLATE_PATH.read_text(encoding="utf-8")),
            )

    def test_updates_truemax_wow_and_extended_metrics(self) -> None:
        template = json.loads(TEMPLATE_PATH.read_text(encoding="utf-8"))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tm_dir = root / "truemax"
            wow_dir = root / "wow"
            ext_dir = root / "ext"
            tm_dir.mkdir()
            wow_dir.mkdir()
            ext_dir.mkdir()

            scales = [0.9, 1.0, 1.2]
            for i, sc in enumerate(scales, start=1):
                (tm_dir / f"cetra-run{i}-100{i}.json").write_text(
                    json.dumps(_make_truemax_run("cetra", i, sc)), encoding="utf-8"
                )
                (wow_dir / f"cetra-wow-run{i}-200{i}.json").write_text(
                    json.dumps(_make_wow_run("cetra", i, sc)), encoding="utf-8"
                )
                (ext_dir / f"cetra-ext-run{i}.json").write_text(
                    json.dumps(_make_extended_run("cetra", i, sc)), encoding="utf-8"
                )

            # Summary files must be ignored during discovery
            (tm_dir / "summary.json").write_text("{}", encoding="utf-8")
            (wow_dir / "summary.json").write_text("{}", encoding="utf-8")

            out_path = root / "out" / "benchmarks.json"
            data = export_benchmarks_json(
                template_path=TEMPLATE_PATH,
                truemax_dir=tm_dir,
                wow_dir=wow_dir,
                extended_dir=ext_dir,
                sweep_path=None,
                out_path=out_path,
                date="2026-12-06",
                cetra_version="main at deadbeef, release build",
            )
            self.assertEqual(data["date"], "2026-12-06")
            self.assertEqual(data["products"][0]["version"], "main at deadbeef, release build")

            by_id = {r["id"]: r["values"] for r in data["results"]}
            orig_by_id = {r["id"]: r["values"] for r in template["results"]}

            self.assertEqual(
                by_id["ingest-rate"]["cetra"],
                {"value": 42000.0, "min": 37800.0, "max": 50400.0},
            )
            self.assertEqual(
                by_id["post-hold-visibility"]["cetra"],
                {"value": 50.0, "min": 45.0, "max": 60.0},
            )
            self.assertEqual(
                by_id["visibility-lag"]["cetra"],
                {
                    "value": 14.0,
                    "min": 12.6,
                    "max": 16.8,
                    "p95": 24.0,
                    "context": "at 21,000/s",
                },
            )
            self.assertEqual(
                by_id["cold-start"]["cetra"],
                {"value": 2.1, "min": 1.89, "max": 2.52},
            )
            self.assertEqual(
                by_id["idle-memory"]["cetra"],
                {"value": 80.0, "min": 72.0, "max": 96.0},
            )
            self.assertEqual(
                by_id["settled-memory"]["cetra"],
                {"value": 140.0, "min": 126.0, "max": 168.0},
            )
            self.assertEqual(
                by_id["load-memory"]["cetra"],
                {"value": 520.0, "min": 468.0, "max": 624.0},
            )
            self.assertEqual(by_id["disk"]["cetra"], {"value": 820.0})
            self.assertEqual(by_id["services"]["cetra"], {"value": 1})
            self.assertEqual(
                by_id["search-phrase"]["cetra"],
                {"value": 12.0, "min": 10.8, "max": 14.4, "hits": 500},
            )
            self.assertEqual(
                by_id["filter-slow"]["cetra"],
                {"value": 2.5, "min": 2.25, "max": 3.0, "hits": 50},
            )
            self.assertEqual(
                by_id["pagination"]["cetra"],
                {"value": 35.0, "min": 31.5, "max": 42.0},
            )
            self.assertEqual(
                by_id["restore"]["cetra"],
                {"value": 0.4, "min": 0.36, "max": 0.48},
            )

            # Competitor rows were not in the input dirs and must remain untouched
            for metric_id, orig_vals in orig_by_id.items():
                for comp in ("langfuse", "laminar", "phoenix"):
                    if comp in orig_vals:
                        self.assertEqual(by_id[metric_id][comp], orig_vals[comp])

            # Also verify note preservation on phoenix load-list (p95 omitted when note present)
            (wow_dir / "phoenix-wow-run1-3001.json").write_text(
                json.dumps(_make_wow_run("phoenix", 1, 2.0)), encoding="utf-8"
            )
            data2 = export_benchmarks_json(
                template_path=TEMPLATE_PATH,
                truemax_dir=None,
                wow_dir=wow_dir,
                extended_dir=None,
                sweep_path=None,
                out_path=out_path,
            )
            by_id2 = {r["id"]: r["values"] for r in data2["results"]}
            self.assertEqual(
                by_id2["load-list"]["phoenix"],
                {"value": 10.4, "min": 10.4, "max": 10.4, "note": "at 50 spans/s"},
            )
            self.assertNotIn("p95", by_id2["load-list"]["phoenix"])

    def test_search_timeout_emits_timeout_secs_only_and_rejects_cetra_timeout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ext_dir = Path(tmp) / "ext"
            ext_dir.mkdir()
            ph_run = _make_extended_run("phoenix", 1, 1.0)
            ph_run["search_matrix"]["selective_ascii"] = {
                "status": 0,
                "error": "timed out",
                "cold_ms": 120001.0,
                "items": 0,
                "warm_p50_ms": None,
                "warm_p95_ms": None,
                "warm_samples": [],
            }
            ph_run["search_matrix"]["common_python"] = {
                "status": "timeout",
                "warm_p50_ms": 120000.0,
                "items": 0,
            }
            # Exercise single-run results-<tool>.json fallback
            (ext_dir / "results-phoenix.json").write_text(json.dumps(ph_run), encoding="utf-8")

            out_path = Path(tmp) / "benchmarks.json"
            data = export_benchmarks_json(
                template_path=TEMPLATE_PATH,
                truemax_dir=None,
                wow_dir=None,
                extended_dir=ext_dir,
                sweep_path=None,
                out_path=out_path,
            )
            by_id = {r["id"]: r["values"] for r in data["results"]}
            self.assertEqual(by_id["search-rare"]["phoenix"], {"timeoutSecs": 120})
            self.assertEqual(by_id["search-python"]["phoenix"], {"timeoutSecs": 120})

            cetra_run = _make_extended_run("cetra", 1, 1.0)
            cetra_run["search_matrix"]["selective_ascii"]["warm_p50_ms"] = None
            cetra_run["search_matrix"]["selective_ascii"]["status"] = 0
            (ext_dir / "cetra-ext-run1.json").write_text(json.dumps(cetra_run), encoding="utf-8")
            with self.assertRaises(ValueError):
                export_benchmarks_json(
                    template_path=TEMPLATE_PATH,
                    truemax_dir=None,
                    wow_dir=None,
                    extended_dir=ext_dir,
                    sweep_path=None,
                    out_path=out_path,
                )

    def test_cetra_partial_search_timeout_raises_value_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ext_dir = Path(tmp) / "ext"
            ext_dir.mkdir()
            ok_run = _make_extended_run("cetra", 1, 1.0)
            timeout_run = _make_extended_run("cetra", 2, 1.0)
            timeout_run["search_matrix"]["selective_ascii"] = {
                "status": "timeout",
                "warm_p50_ms": 120000.0,
                "items": 0,
            }
            (ext_dir / "cetra-ext-run1.json").write_text(json.dumps(ok_run), encoding="utf-8")
            (ext_dir / "cetra-ext-run2.json").write_text(json.dumps(timeout_run), encoding="utf-8")
            with self.assertRaises(ValueError):
                export_benchmarks_json(
                    template_path=TEMPLATE_PATH,
                    truemax_dir=None,
                    wow_dir=None,
                    extended_dir=ext_dir,
                    sweep_path=None,
                    out_path=Path(tmp) / "benchmarks.json",
                )

    def test_ignores_unknown_tools_like_cetra_docker(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tm_dir = root / "truemax"
            wow_dir = root / "wow"
            ext_dir = root / "ext"
            tm_dir.mkdir()
            wow_dir.mkdir()
            ext_dir.mkdir()
            (tm_dir / "cetra-docker-run1-1001.json").write_text(
                json.dumps(_make_truemax_run("cetra-docker", 1, 1.0)), encoding="utf-8"
            )
            (wow_dir / "cetra-docker-wow-run1-2001.json").write_text(
                json.dumps(_make_wow_run("cetra-docker", 1, 1.0)), encoding="utf-8"
            )
            (ext_dir / "cetra-docker-ext-run1.json").write_text(
                json.dumps(_make_extended_run("cetra-docker", 1, 1.0)), encoding="utf-8"
            )
            # Also verify non-dict m1_sustained_ingest is safely ignored for post-hold-visibility
            bad_m1_run = _make_truemax_run("cetra", 1, 1.0)
            bad_m1_run["m1_sustained_ingest"] = "unexpected"
            bad_m1_run.pop("m2_visibility", None)
            bad_m1_run.pop("m5_memory", None)
            bad_m1_run.pop("m7_startup", None)
            bad_m1_run.pop("footprint", None)
            (tm_dir / "cetra-run1-1001.json").write_text(json.dumps(bad_m1_run), encoding="utf-8")

            out_path = root / "benchmarks.json"
            data = export_benchmarks_json(
                template_path=TEMPLATE_PATH,
                truemax_dir=tm_dir,
                wow_dir=wow_dir,
                extended_dir=ext_dir,
                sweep_path=None,
                out_path=out_path,
            )
            for result in data["results"]:
                self.assertNotIn("cetra-docker", result["values"])

    def test_updates_visibility_sweep_summary_and_single_tool_with_rejected(self) -> None:
        rates = [100, 200, 500, 1000, 1500, 5000, 20000, 40000]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            out_path = root / "benchmarks.json"

            # 1. summary.json with phoenix rejected above 1000/s
            summary_payload = {
                "hold_secs": 90,
                "tools": {
                    "cetra": [
                        {
                            "target_rate": r,
                            "achieved_spans_per_sec": float(r),
                            "visibility_ms": 11.2,
                            "visibility_source": "last_trace",
                            "errors": 0,
                        }
                        for r in rates
                    ],
                    "phoenix": [
                        {
                            "target_rate": r,
                            "achieved_spans_per_sec": 300.0,
                            "visibility_ms": None if r >= 1500 else 450.0,
                            "visibility_source": (
                                "tail_probe_rejected" if r >= 1500 else "last_trace"
                            ),
                            "errors": 1000 if r >= 1500 else 0,
                        }
                        for r in rates
                    ],
                },
            }
            summary_path = root / "summary.json"
            summary_path.write_text(json.dumps(summary_payload), encoding="utf-8")

            data = export_benchmarks_json(
                template_path=TEMPLATE_PATH,
                truemax_dir=None,
                wow_dir=None,
                extended_dir=None,
                sweep_path=summary_path,
                out_path=out_path,
            )
            sw = data["visibilitySweep"]
            self.assertEqual(sw["holdSecs"], 90)
            self.assertEqual(sw["series"]["cetra"][0]["ms"], 11.2)
            self.assertEqual(
                sw["series"]["phoenix"][4],
                {"rate": 1500, "achieved": 300.0, "rejected": True, "errors": 1000},
            )
            self.assertNotIn("ms", sw["series"]["phoenix"][4])

            # 2. Single-tool sweep-<tool>.json
            single_path = root / "sweep-laminar.json"
            single_path.write_text(
                json.dumps(
                    {
                        "tool": "laminar",
                        "hold_secs": 120,
                        "points": [
                            {
                                "target_rate": r,
                                "achieved_spans_per_sec": min(float(r), 4500.0),
                                "visibility_ms": 500.0,
                                "visibility_source": "last_trace",
                                "errors": 0,
                            }
                            for r in rates
                        ],
                    }
                ),
                encoding="utf-8",
            )
            data_single = export_benchmarks_json(
                template_path=TEMPLATE_PATH,
                truemax_dir=None,
                wow_dir=None,
                extended_dir=None,
                sweep_path=single_path,
                out_path=out_path,
            )
            self.assertEqual(data_single["visibilitySweep"]["series"]["laminar"][0]["ms"], 500.0)

            # 3. Cetra rejection must raise ValueError
            bad_cetra_path = root / "sweep-cetra-bad.json"
            bad_cetra_path.write_text(
                json.dumps(
                    {
                        "tool": "cetra",
                        "points": [
                            {
                                "target_rate": r,
                                "achieved_spans_per_sec": 100.0,
                                "visibility_ms": None if r == 40000 else 15.0,
                                "visibility_source": (
                                    "tail_probe_rejected" if r == 40000 else "last_trace"
                                ),
                                "errors": 0,
                            }
                            for r in rates
                        ],
                    }
                ),
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                export_benchmarks_json(
                    template_path=TEMPLATE_PATH,
                    truemax_dir=None,
                    wow_dir=None,
                    extended_dir=None,
                    sweep_path=bad_cetra_path,
                    out_path=out_path,
                )

            # 4. Partial mismatched rates must raise ValueError
            mismatch_path = root / "sweep-mismatch.json"
            mismatch_path.write_text(
                json.dumps(
                    {
                        "tool": "laminar",
                        "points": [
                            {
                                "target_rate": r,
                                "achieved_spans_per_sec": 100.0,
                                "visibility_ms": 100.0,
                                "errors": 0,
                            }
                            for r in [100, 200]
                        ],
                    }
                ),
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                export_benchmarks_json(
                    template_path=TEMPLATE_PATH,
                    truemax_dir=None,
                    wow_dir=None,
                    extended_dir=None,
                    sweep_path=mismatch_path,
                    out_path=out_path,
                )

    def test_rejects_missing_template(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, self.assertRaises(FileNotFoundError):
            export_benchmarks_json(
                template_path=Path(tmp) / "does-not-exist.json",
                truemax_dir=None,
                wow_dir=None,
                extended_dir=None,
                sweep_path=None,
                out_path=Path(tmp) / "out.json",
            )


if __name__ == "__main__":
    unittest.main()
