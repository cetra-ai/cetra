"""Unit tests for the platform benchmark adapters package, registry, and CLI wiring."""

from __future__ import annotations

import contextlib
import io
import tempfile
import unittest
from datetime import UTC, datetime, timedelta
from pathlib import Path
from unittest import mock

import bench
import extended_suite
import run_equal_1m_suites
import run_equal_truemax_600s
import run_visibility_sweep
from adapters import (
    ALL_TOOLS,
    BENCHMARK_TOOLS,
    TOOL_REGISTRY,
    DockerComposeAdapter,
    ToolAdapter,
    get_tool_spec,
    make_adapter,
    parse_docker_mem_bytes,
    utc_window_24h,
)
from target import LocalTarget

REPO_ROOT = Path(__file__).resolve().parents[4]

EXPECTED_STANDARD_ENDPOINTS = {
    "trace_search_photosynthesis",
    "dashboard_timeseries_1h",
    "dashboard_by_model",
    "filter_errors",
    "filter_model",
    "filter_high_latency_2s",
    "filter_user_u42",
    "list_traces_unfiltered",
    "trace_detail_30_spans",
}

EXPECTED_PHOENIX_ENDPOINTS = {
    "dashboard_by_model",
    "list_traces_unfiltered",
    "trace_detail_30_spans",
}


def _make_target() -> LocalTarget:
    with mock.patch.object(LocalTarget, "_detect_sudo_docker", return_value=False):
        return LocalTarget()


class AdaptersTest(unittest.TestCase):
    def test_registry_keys_match_spec_names_and_order(self) -> None:
        self.assertEqual(ALL_TOOLS, tuple(TOOL_REGISTRY.keys()))
        for key, spec in TOOL_REGISTRY.items():
            self.assertEqual(spec.name, key)
        self.assertEqual(BENCHMARK_TOOLS, ("cetra", "langfuse", "laminar", "phoenix"))
        self.assertNotIn("cetra-docker", BENCHMARK_TOOLS)

    def test_every_tool_spec_has_valid_positive_rates_and_budgets(self) -> None:
        for name, spec in TOOL_REGISTRY.items():
            with self.subTest(tool=name):
                self.assertGreater(len(spec.truemax_candidate_rates), 0)
                self.assertTrue(all(r > 0 for r in spec.truemax_candidate_rates))
                self.assertTrue(
                    all(
                        a > b
                        for a, b in zip(
                            spec.truemax_candidate_rates,
                            spec.truemax_candidate_rates[1:],
                            strict=False,
                        )
                    )
                )
                self.assertGreater(spec.default_preload_rate, 0)
                self.assertGreater(len(spec.default_mixed_rates), 0)
                self.assertTrue(all(r > 0 for r in spec.default_mixed_rates))
                self.assertGreater(spec.wow_search_iters, 0)
                self.assertGreater(spec.extended_search_timeout_secs, 0)
                self.assertGreater(spec.extended_search_warm_iters, 0)
                self.assertGreater(spec.extended_search_budget_secs, 0)

    def test_phoenix_spec_preserves_slow_sql_defaults(self) -> None:
        spec = get_tool_spec("phoenix")
        self.assertEqual(spec.wow_search_iters, 3)
        self.assertEqual(spec.extended_search_timeout_secs, 120.0)
        self.assertEqual(spec.extended_search_warm_iters, 2)
        self.assertEqual(spec.extended_search_budget_secs, 130.0)
        self.assertEqual(spec.default_top_model_override, "claude-sonnet-4")
        self.assertEqual(spec.default_preload_rate, 80.0)
        self.assertEqual(spec.default_mixed_rates, (50.0,))

    def test_get_tool_spec_and_make_adapter_reject_unknown_tool(self) -> None:
        target = _make_target()
        with self.assertRaisesRegex(ValueError, "unknown tool"):
            get_tool_spec("nonexistent")
        with self.assertRaisesRegex(ValueError, "unknown tool"):
            make_adapter("nonexistent", target, REPO_ROOT)

    def test_make_adapter_instantiates_all_registered_tools(self) -> None:
        target = _make_target()
        setups_root = REPO_ROOT / "tools" / "bench" / "platform" / "setups"
        for tool in ALL_TOOLS:
            with self.subTest(tool=tool):
                ad = make_adapter(tool, target, REPO_ROOT)
                self.assertIsInstance(ad, ToolAdapter)
                self.assertEqual(ad.name, tool)
                if isinstance(ad, DockerComposeAdapter):
                    self.assertTrue(ad.compose_dir.is_dir())
                    self.assertTrue(ad.compose_dir.is_relative_to(setups_root))

        for docker_tool in ("cetra-docker", "phoenix"):
            limited = make_adapter(docker_tool, target, REPO_ROOT, cpus=2.0, memory="4g")
            self.assertIsInstance(limited, DockerComposeAdapter)
            if isinstance(limited, DockerComposeAdapter):
                self.assertEqual(limited.cpus, 2.0)
                self.assertEqual(limited.memory, "4g")

    def test_extended_endpoint_runners_match_expected_contracts(self) -> None:
        target = _make_target()
        trace_ids = ["0" * 32]
        for tool in ("cetra", "cetra-docker", "langfuse", "laminar"):
            with self.subTest(tool=tool):
                ad = make_adapter(tool, target, REPO_ROOT)
                ep_fns, pag_fn = extended_suite.build_endpoint_runners(ad, "gpt-4o", trace_ids)
                self.assertEqual(set(ep_fns.keys()), EXPECTED_STANDARD_ENDPOINTS)
                self.assertIsNotNone(pag_fn)
                self.assertTrue(callable(pag_fn))

        phoenix = make_adapter("phoenix", target, REPO_ROOT)
        ep_fns, pag_fn = extended_suite.build_endpoint_runners(phoenix, "gpt-4o", trace_ids)
        self.assertEqual(set(ep_fns.keys()), EXPECTED_PHOENIX_ENDPOINTS)
        self.assertIsNone(pag_fn)

    def test_extended_endpoint_runners_rejects_empty_trace_ids(self) -> None:
        target = _make_target()
        for tool in ALL_TOOLS:
            with self.subTest(tool=tool):
                ad = make_adapter(tool, target, REPO_ROOT)
                with self.assertRaisesRegex(ValueError, "trace_ids must be non-empty"):
                    extended_suite.build_endpoint_runners(ad, "gpt-4o", [])

    def test_parse_docker_mem_bytes_units(self) -> None:
        self.assertEqual(parse_docker_mem_bytes("512B"), 512)
        self.assertEqual(parse_docker_mem_bytes("4KiB"), 4 * 1024)
        self.assertEqual(parse_docker_mem_bytes("2MiB"), 2 * 1024**2)
        self.assertEqual(parse_docker_mem_bytes("1.5GiB"), int(1.5 * 1024**3))
        self.assertEqual(parse_docker_mem_bytes("4KB"), 4 * 1000)
        self.assertEqual(parse_docker_mem_bytes("2MB"), 2 * 1000**2)
        self.assertEqual(parse_docker_mem_bytes("3GB"), 3 * 1000**3)
        self.assertEqual(parse_docker_mem_bytes("  64 MiB  "), 64 * 1024**2)
        self.assertEqual(parse_docker_mem_bytes("123.4MiB / 54GiB"), int(123.4 * 1024**2))
        self.assertEqual(parse_docker_mem_bytes(""), 0)
        self.assertEqual(parse_docker_mem_bytes("N/A"), 0)
        self.assertEqual(parse_docker_mem_bytes("123foo"), 0)

    def test_utc_window_24h_anchored_and_live(self) -> None:
        fixed_dt = datetime(2026, 6, 15, 12, 30, 45, tzinfo=UTC)
        for anchor in (None, fixed_dt):
            with self.subTest(anchor=anchor):
                from_ts, to_ts = utc_window_24h(anchor)
                self.assertTrue(from_ts.endswith("Z"))
                self.assertTrue(to_ts.endswith("Z"))
                parsed_from = datetime.fromisoformat(from_ts)
                parsed_to = datetime.fromisoformat(to_ts)
                self.assertEqual(parsed_to - parsed_from, timedelta(hours=24))
                if anchor is not None:
                    self.assertGreaterEqual(parsed_to, anchor)
                    self.assertLess(parsed_to, anchor + timedelta(seconds=1))

    def test_driver_cli_parsers_reflect_registry(self) -> None:
        default_ns = run_visibility_sweep.parse_args([])
        self.assertEqual(default_ns.tools, list(BENCHMARK_TOOLS))

        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as sweep_exc:
                run_visibility_sweep.parse_args(["--tools", "nonexistent"])
            self.assertNotEqual(sweep_exc.exception.code, 0)

            with self.assertRaises(SystemExit) as bench_exc:
                bench.main(["smoke", "nonexistent"])
            self.assertNotEqual(bench_exc.exception.code, 0)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tm_out = root / "truemax-out"
            wow_out = root / "wow-out"
            ext_out = root / "ext-out"
            es_out = root / "es-out"

            with self.assertRaisesRegex(ValueError, "^unknown tool: nonexistent$"):
                run_equal_truemax_600s.main(["--tools", "nonexistent", "--out", str(tm_out)])
            self.assertFalse(tm_out.exists())

            with self.assertRaisesRegex(ValueError, "^unknown tool: nonexistent$"):
                run_equal_1m_suites.main(
                    [
                        "--tools",
                        "nonexistent",
                        "--wow-out",
                        str(wow_out),
                        "--ext-out",
                        str(ext_out),
                    ]
                )
            self.assertFalse(wow_out.exists())
            self.assertFalse(ext_out.exists())

            with self.assertRaisesRegex(ValueError, "^unknown tool: nonexistent$"):
                extended_suite.main(["--tools", "nonexistent", "--out", str(es_out)])
            self.assertFalse(es_out.exists())


if __name__ == "__main__":
    unittest.main()
