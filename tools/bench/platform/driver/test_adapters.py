"""Unit tests for the platform benchmark adapters package, registry, and CLI wiring."""

from __future__ import annotations

import contextlib
import hashlib
import io
import subprocess
import tempfile
import time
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
    HeliconeAdapter,
    IngestConfig,
    LangWatchAdapter,
    MlflowAdapter,
    OpikAdapter,
    ToolAdapter,
    get_tool_spec,
    make_adapter,
    parse_docker_mem_bytes,
    utc_window_24h,
)
from adapters.helicone import filter_helicone_model_rows
from adapters.langwatch import parse_langwatch_model_rows, quote_langwatch_term
from adapters.mlflow import escape_mlflow_like, mlflow_trace_id, strip_mlflow_trace_prefix
from adapters.opik import filter_opik_model_rows, otel_trace_id_uuidv7_suffix
from metrics import GenRunner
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

EXPECTED_HELICONE_ENDPOINTS = EXPECTED_STANDARD_ENDPOINTS - {"filter_errors"}


def _make_target() -> LocalTarget:
    with mock.patch.object(LocalTarget, "_detect_sudo_docker", return_value=False):
        return LocalTarget()


class AdaptersTest(unittest.TestCase):
    def test_registry_keys_match_spec_names_and_order(self) -> None:
        self.assertEqual(ALL_TOOLS, tuple(TOOL_REGISTRY.keys()))
        for key, spec in TOOL_REGISTRY.items():
            self.assertEqual(spec.name, key)
        self.assertEqual(
            BENCHMARK_TOOLS,
            (
                "cetra",
                "langfuse",
                "laminar",
                "phoenix",
                "opik",
                "mlflow",
                "langwatch",
                "helicone",
            ),
        )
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

        for docker_tool in ("cetra-docker", "phoenix", "mlflow"):
            limited = make_adapter(docker_tool, target, REPO_ROOT, cpus=2.0, memory="4g")
            self.assertIsInstance(limited, DockerComposeAdapter)
            if isinstance(limited, DockerComposeAdapter):
                self.assertEqual(limited.cpus, 2.0)
                self.assertEqual(limited.memory, "4g")

    def test_extended_endpoint_runners_match_expected_contracts(self) -> None:
        target = _make_target()
        trace_ids = ["0" * 32]
        for tool in ("cetra", "cetra-docker", "langfuse", "laminar", "opik", "mlflow", "langwatch"):
            with self.subTest(tool=tool):
                ad = make_adapter(tool, target, REPO_ROOT)
                ep_fns, pag_fn = extended_suite.build_endpoint_runners(ad, "gpt-4o", trace_ids)
                self.assertEqual(set(ep_fns.keys()), EXPECTED_STANDARD_ENDPOINTS)
                self.assertIsNotNone(pag_fn)
                self.assertTrue(callable(pag_fn))

        helicone = make_adapter("helicone", target, REPO_ROOT)
        ep_fns, pag_fn = extended_suite.build_endpoint_runners(helicone, "gpt-4o", trace_ids)
        self.assertEqual(set(ep_fns.keys()), EXPECTED_HELICONE_ENDPOINTS)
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

    def test_opik_uuidv7_suffix_is_deterministic_and_rfc4122_v7(self) -> None:
        otel_hex = "0123456789abcdef0123456789abcdef"
        suffix = otel_trace_id_uuidv7_suffix(otel_hex)
        self.assertEqual(len(suffix), 23)
        self.assertRegex(suffix, r"^-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
        self.assertEqual(suffix[1], "7")
        self.assertIn(suffix[6], {"8", "9", "a", "b"})

        digest = bytearray(hashlib.sha256(bytes.fromhex(otel_hex)).digest()[:10])
        digest[0] = (digest[0] & 0x0F) | 0x70
        digest[2] = (digest[2] & 0x3F) | 0x80
        expected = (
            f"-{digest[0]:02x}{digest[1]:02x}-{digest[2]:02x}{digest[3]:02x}-{digest[4:10].hex()}"
        )
        self.assertEqual(suffix, expected)
        self.assertEqual(otel_trace_id_uuidv7_suffix(f"  {otel_hex.upper()}  "), expected)

        for bad in ("", "abcd", "0" * 30, "0" * 34):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                otel_trace_id_uuidv7_suffix(bad)

    def test_opik_filter_model_rows_drops_sentinels(self) -> None:
        raw_results = [
            {"name": "Unknown", "data": []},
            {"name": "__others__", "data": []},
            {"name": "", "data": []},
            {"name": "gpt-4o", "data": [{"value": 10}]},
        ]
        self.assertEqual(
            filter_opik_model_rows(raw_results),
            [{"model": "gpt-4o", "data": [{"value": 10}]}],
        )

    def test_opik_and_mlflow_ingest_configs(self) -> None:
        target = _make_target()
        opik = OpikAdapter(target, REPO_ROOT)
        opik_cfg = opik.ingest_config()
        self.assertEqual(
            opik_cfg.endpoint,
            f"http://{target.host}:8081/v1/private/otel/v1/traces",
        )
        self.assertEqual(
            opik_cfg.headers,
            ["Comet-Workspace: default", "projectName: Default Project"],
        )

        mlflow = MlflowAdapter(target, REPO_ROOT)
        mlflow_cfg = mlflow.ingest_config()
        self.assertEqual(mlflow_cfg.endpoint, f"http://{target.host}:5000/v1/traces")
        self.assertEqual(mlflow_cfg.headers, ["x-mlflow-experiment-id: 0"])

    def test_mlflow_trace_id_and_like_escaping(self) -> None:
        raw = "0123456789abcdef0123456789abcdef"
        prefixed = f"tr-{raw}"
        self.assertEqual(mlflow_trace_id(raw), prefixed)
        self.assertEqual(mlflow_trace_id(f"  {prefixed} "), prefixed)
        self.assertEqual(strip_mlflow_trace_prefix(prefixed), raw)
        self.assertEqual(strip_mlflow_trace_prefix(raw), raw)
        self.assertEqual(
            escape_mlflow_like(r"a\b%c_d'e"),
            r"a\\b\%c\_d''e",
        )

    def test_opik_and_mlflow_specs_in_registry(self) -> None:
        self.assertIn("opik", BENCHMARK_TOOLS)
        self.assertIn("mlflow", BENCHMARK_TOOLS)

        opik_spec = get_tool_spec("opik")
        self.assertEqual(opik_spec.truemax_candidate_rates, (250, 200, 150, 100, 50))
        self.assertEqual(opik_spec.default_preload_rate, 80.0)
        self.assertEqual(opik_spec.default_mixed_rates, (50.0,))
        self.assertEqual(opik_spec.wow_search_iters, 10)
        self.assertEqual(opik_spec.extended_search_timeout_secs, 45.0)
        self.assertEqual(opik_spec.extended_search_warm_iters, 5)
        self.assertEqual(opik_spec.extended_search_budget_secs, 25.0)
        self.assertIsNone(opik_spec.default_top_model_override)

        mlflow_spec = get_tool_spec("mlflow")
        self.assertEqual(mlflow_spec.truemax_candidate_rates, (1500, 1250, 1000, 750, 500))
        self.assertEqual(mlflow_spec.default_preload_rate, 750.0)
        self.assertEqual(mlflow_spec.default_mixed_rates, (1000.0,))
        self.assertEqual(mlflow_spec.wow_search_iters, 3)
        self.assertEqual(mlflow_spec.extended_search_timeout_secs, 120.0)
        self.assertEqual(mlflow_spec.extended_search_warm_iters, 2)
        self.assertEqual(mlflow_spec.extended_search_budget_secs, 130.0)
        self.assertIsNone(mlflow_spec.default_top_model_override)

    def test_opik_footprint_excludes_init_containers_and_deduplicates_images(self) -> None:
        opik = OpikAdapter(_make_target(), REPO_ROOT)
        mock_rows = [
            {
                "ContainerName": "cetra-bench-opik-clickhouse-init-1",
                "ID": "sha256:alpine321",
                "Repository": "docker.io/library/alpine",
                "Tag": "3.21",
                "Size": 8_000_000,
            },
            {
                "ContainerName": "cetra-bench-opik-minio-init-1",
                "ID": "sha256:minioimg",
                "Repository": "docker.io/cloudpirates/image-minio",
                "Tag": "RELEASE.2025-10-15T17-29-55Z-hardened",
                "Size": 150_000_000,
            },
            {
                "ContainerName": "cetra-bench-opik-mc-1",
                "ID": "sha256:minioimg",
                "Repository": "docker.io/cloudpirates/image-minio",
                "Tag": "RELEASE.2025-10-15T17-29-55Z-hardened",
                "Size": 150_000_000,
            },
            {
                "ContainerName": "cetra-bench-opik-minio-1",
                "ID": "sha256:minioimg",
                "Repository": "docker.io/cloudpirates/image-minio",
                "Tag": "RELEASE.2025-10-15T17-29-55Z-hardened",
                "Size": 150_000_000,
            },
            {
                "ContainerName": "cetra-bench-opik-backend-1",
                "ID": "sha256:opikbackend",
                "Repository": "ghcr.io/comet-ml/opik/opik-backend",
                "Tag": "2.4.7",
                "Size": 500_000_000,
            },
        ]
        with mock.patch.object(OpikAdapter, "_compose_images", return_value=mock_rows):
            fp = opik.footprint()
        self.assertEqual(fp["services"], 8)
        self.assertEqual(fp["containers"], 8)
        self.assertEqual(fp["image_bytes"], 650_000_000)

    def test_ingest_config_otlp_dialect_propagates_to_gen_runner(self) -> None:
        default_cfg = IngestConfig(endpoint="http://127.0.0.1:4318/v1/traces", headers=[])
        self.assertEqual(default_cfg.otlp_dialect, "genai")

        openllmetry_cfg = IngestConfig(
            endpoint="http://127.0.0.1:8585/v1/trace/log-python",
            headers=["Authorization: Bearer test"],
            otlp_dialect="openllmetry",
        )
        fake_adapter = mock.create_autospec(ToolAdapter, instance=True)
        fake_adapter.ingest_config.return_value = openllmetry_cfg
        fake_adapter.memory_bytes.return_value = 0
        fake_adapter.disk_bytes.return_value = 0

        runner = GenRunner(
            binary=Path("/bin/cetra-bench-gen"),
            corpus=Path("/tmp/corpus.gz"),
            seed=42,
        )
        cmd = runner.load_cmd(fake_adapter, offset=0, rate=100.0, duration_secs=10)
        load_idx = cmd.index("load")
        self.assertEqual(cmd[load_idx - 2 : load_idx], ["--otlp-dialect", "openllmetry"])

        seen_cmds: list[list[str]] = []

        def _fake_run(argv: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
            seen_cmds.append(argv)
            return subprocess.CompletedProcess(
                argv,
                0,
                stdout='{"trace_id": "abc", "http_status": 200}',
                stderr="",
            )

        with mock.patch("metrics.subprocess.run", side_effect=_fake_run):
            runner.probe(fake_adapter, index=7)
        self.assertEqual(len(seen_cmds), 1)
        probe_idx = seen_cmds[0].index("probe")
        self.assertEqual(
            seen_cmds[0][probe_idx - 2 : probe_idx],
            ["--otlp-dialect", "openllmetry"],
        )

        def _fake_fail_run(argv: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
            seen_cmds.append(argv)
            return subprocess.CompletedProcess(argv, 1, stdout="", stderr="stopped")

        seen_cmds.clear()
        with mock.patch("run_equal_truemax_600s.subprocess.run", side_effect=_fake_fail_run):
            run_equal_truemax_600s.run_hold_trial(
                fake_adapter,
                Path("/bin/cetra-bench-gen"),
                Path("/tmp/corpus.gz"),
                rate=100,
                hold_secs=10,
                seed=42,
                offset=0,
            )
        self.assertEqual(len(seen_cmds), 1)
        hold_idx = seen_cmds[0].index("load")
        self.assertEqual(
            seen_cmds[0][hold_idx - 2 : hold_idx],
            ["--otlp-dialect", "openllmetry"],
        )

        seen_cmds.clear()
        with mock.patch("run_visibility_sweep.subprocess.run", side_effect=_fake_fail_run):
            run_visibility_sweep.run_burst_point(
                fake_adapter,
                Path("/bin/cetra-bench-gen"),
                runner,
                Path("/tmp/corpus.gz"),
                rate=100,
                hold_secs=10,
                seed=42,
                offset=0,
                pool_batches=512,
                timeout_secs=10.0,
            )
        self.assertEqual(len(seen_cmds), 1)
        sweep_idx = seen_cmds[0].index("load")
        self.assertEqual(
            seen_cmds[0][sweep_idx - 2 : sweep_idx],
            ["--otlp-dialect", "openllmetry"],
        )

    def test_langwatch_and_helicone_ingest_configs(self) -> None:
        target = _make_target()
        lw = LangWatchAdapter(target, REPO_ROOT)
        lw_cfg = lw.ingest_config()
        self.assertEqual(lw_cfg.endpoint, f"http://{target.host}:5560/api/otel/v1/traces")
        self.assertEqual(lw_cfg.otlp_dialect, "genai")
        self.assertEqual(
            lw_cfg.headers,
            [
                f"X-Auth-Token: {LangWatchAdapter.API_KEY}",
                f"X-Project-Id: {LangWatchAdapter.PROJECT_SLUG}",
            ],
        )

        hc = HeliconeAdapter(target, REPO_ROOT)
        hc_cfg = hc.ingest_config()
        self.assertEqual(hc_cfg.endpoint, f"http://{target.host}:8585/v1/trace/log-python")
        self.assertEqual(hc_cfg.otlp_dialect, "openllmetry")
        self.assertEqual(hc_cfg.headers, [f"Authorization: Bearer {HeliconeAdapter.API_KEY}"])
        self.assertTrue(HeliconeAdapter.API_KEY.startswith("sk-helicone-"))

    def test_langwatch_term_quoting_and_model_parsing(self) -> None:
        self.assertEqual(quote_langwatch_term("photosynthesis"), '"photosynthesis"')
        self.assertEqual(quote_langwatch_term(r'foo\bar"baz'), r'"foo\\bar\"baz"')

        sample = {
            "currentPeriod": [
                {
                    "metadata.model": {
                        "unknown": {"metadata.trace_id": 500},
                        "": {"metadata.trace_id": 100},
                        "gpt-4o-mini": {"is_enabled": True, "metadata.trace_id": 120},
                        "claude-sonnet-4": {"metadata.trace_id": 340},
                    }
                }
            ]
        }
        self.assertEqual(
            parse_langwatch_model_rows(sample),
            [
                {"model": "claude-sonnet-4", "count": 340.0},
                {"model": "gpt-4o-mini", "count": 120.0},
            ],
        )
        self.assertEqual(parse_langwatch_model_rows({}), [])

    def test_helicone_api_key_hash_and_model_filtering(self) -> None:
        expected_hash = hashlib.sha256(f"Bearer {HeliconeAdapter.API_KEY}".encode()).hexdigest()
        self.assertEqual(expected_hash, HeliconeAdapter.API_KEY_HASH)

        raw_rows = [
            {"model": "unknown", "total_requests": 999},
            {"model": "", "total_requests": 100},
            {"model": "gpt-4o-mini", "total_requests": 150},
            {"model": "claude-sonnet-4", "total_requests": 400},
        ]
        self.assertEqual(
            filter_helicone_model_rows(raw_rows),
            [
                {"model": "claude-sonnet-4", "total_requests": 400},
                {"model": "gpt-4o-mini", "total_requests": 150},
            ],
        )

    def test_helicone_and_langwatch_footprints_deduplicate_and_exclude_inits(self) -> None:
        target = _make_target()
        hc = HeliconeAdapter(target, REPO_ROOT)
        hc_rows = [
            {
                "ContainerName": "cetra-bench-helicone-minio-setup-1",
                "ID": "sha256:mc",
                "Repository": "docker.io/pgsty/mc",
                "Tag": "RELEASE",
                "Size": 50_000_000,
            },
            {
                "ContainerName": "cetra-bench-helicone-migrations-1",
                "ID": "sha256:migrations",
                "Repository": "docker.io/helicone/migrations",
                "Tag": "latest",
                "Size": 200_000_000,
            },
            {
                "ContainerName": "cetra-bench-helicone-jawn-1",
                "ID": "sha256:jawn",
                "Repository": "docker.io/helicone/jawn",
                "Tag": "latest",
                "Size": 600_000_000,
            },
            {
                "ContainerName": "cetra-bench-helicone-web-1",
                "ID": "sha256:web",
                "Repository": "docker.io/helicone/web",
                "Tag": "latest",
                "Size": 400_000_000,
            },
        ]
        with mock.patch.object(HeliconeAdapter, "_compose_images", return_value=hc_rows):
            hc_fp = hc.footprint()
        self.assertEqual(hc_fp["services"], 7)
        self.assertEqual(hc_fp["containers"], 7)
        self.assertEqual(hc_fp["image_bytes"], 1_000_000_000)

        lw = LangWatchAdapter(target, REPO_ROOT)
        lw_rows = [
            {
                "ContainerName": "cetra-bench-langwatch-app-1",
                "ID": "sha256:lwapp",
                "Repository": "docker.io/langwatch/langwatch",
                "Tag": "latest",
                "Size": 700_000_000,
            },
            {
                "ContainerName": "cetra-bench-langwatch-workers-1",
                "ID": "sha256:lwapp",
                "Repository": "docker.io/langwatch/langwatch",
                "Tag": "latest",
                "Size": 700_000_000,
            },
            {
                "ContainerName": "cetra-bench-langwatch-postgres-1",
                "ID": "sha256:pg16",
                "Repository": "docker.io/library/postgres",
                "Tag": "16",
                "Size": 300_000_000,
            },
        ]
        with mock.patch.object(LangWatchAdapter, "_compose_images", return_value=lw_rows):
            lw_fp = lw.footprint()
        self.assertEqual(lw_fp["services"], 7)
        self.assertEqual(lw_fp["containers"], 7)
        self.assertEqual(lw_fp["image_bytes"], 1_000_000_000)

    def test_helicone_query_clickhouse_normalizes_201_to_200(self) -> None:
        hc = HeliconeAdapter(_make_target(), REPO_ROOT)
        payload = {
            "data": [
                {
                    "request_id": "req-1",
                    "request_properties": {"Helicone-Session-Id": "a" * 32},
                },
                {
                    "request_id": "req-2",
                    "request_properties": None,
                },
            ]
        }
        with mock.patch(
            "adapters.helicone.http_json",
            return_value=(201, 12.5, payload, None),
        ):
            trace_res = hc.get_trace("a" * 32)
            search_res = hc.search_spans("photosynthesis")
        self.assertEqual(trace_res.status, 200)
        self.assertEqual(trace_res.item_count, 2)
        self.assertEqual(trace_res.trace_ids, ["a" * 32, "req-2"])
        self.assertEqual(search_res.status, 200)
        self.assertEqual(search_res.item_count, 2)
        self.assertEqual(search_res.trace_ids, ["a" * 32, "req-2"])
        self.assertEqual(search_res.meta, {"term": "photosynthesis", "limit": 50})

    def test_helicone_live_window_ms_buffers_upper_bound(self) -> None:
        hc = HeliconeAdapter(_make_target(), REPO_ROOT)
        now_ms = int(time.time() * 1000)
        from_ms, to_ms = hc._window_ms()
        self.assertLess(from_ms, now_ms)
        self.assertGreater(to_ms, now_ms)

        anchor = datetime(2026, 6, 15, 12, 0, 0, tzinfo=UTC)
        anchor_ms = int(anchor.timestamp() * 1000)
        hc.set_query_window(anchor, include_live_tail=False)
        anchored_from_ms, anchored_to_ms = hc._window_ms()
        self.assertGreaterEqual(anchored_to_ms, anchor_ms)
        self.assertLess(anchored_to_ms, anchor_ms + 1000)
        self.assertLess(anchored_from_ms, anchored_to_ms)

        hc.set_query_window(anchor, include_live_tail=True)
        tail_from_ms, tail_to_ms = hc._window_ms()
        self.assertLess(tail_from_ms, anchor_ms)
        self.assertGreater(tail_to_ms, int(time.time() * 1000))

    def test_langwatch_and_helicone_specs_and_skip_preload_cli(self) -> None:
        lw_spec = get_tool_spec("langwatch")
        self.assertEqual(lw_spec.truemax_candidate_rates, (100, 50, 25, 10))
        self.assertLessEqual(lw_spec.default_preload_rate, 10.0)
        self.assertTrue(all(r <= 10.0 for r in lw_spec.default_mixed_rates))

        hc_spec = get_tool_spec("helicone")
        self.assertEqual(hc_spec.truemax_candidate_rates, (15, 10, 5, 2))
        self.assertLessEqual(hc_spec.default_preload_rate, 10.0)
        self.assertTrue(all(r <= 10.0 for r in hc_spec.default_mixed_rates))

        with (
            tempfile.TemporaryDirectory() as tmp,
            mock.patch.object(run_equal_truemax_600s, "run_tool") as mock_run_tool,
            mock.patch.object(run_equal_truemax_600s, "summarize_directory"),
        ):
            rc = run_equal_truemax_600s.main(
                ["--tools", "helicone", "--runs", "1", "--skip-preload", "--out", tmp]
            )
            self.assertEqual(rc, 0)
            self.assertTrue(mock_run_tool.call_args.kwargs["skip_preload"])

    def test_helicone_hql_analytics_timeseries_filters_and_sql_bounds(self) -> None:
        hc = HeliconeAdapter(_make_target(), REPO_ROOT)
        anchor = datetime(2026, 6, 15, 12, 0, 0, 123456, tzinfo=UTC)
        hc.set_query_window(anchor, include_live_tail=False)
        from_sql, to_sql = hc._window_sql_bounds()
        self.assertIn(".", from_sql)
        self.assertIn(".", to_sql)
        self.assertNotIn("Z", from_sql)
        self.assertNotIn("T", to_sql)

        hql_rows = {
            "data": {
                "rows": [
                    {"model": "unknown", "total_requests": 50},
                    {"model": "gpt-4o-mini", "total_requests": 120},
                ]
            }
        }
        with mock.patch("adapters.helicone.http_json", return_value=(200, 9.5, hql_rows, None)):
            res = hc.analytics_by_model()
        self.assertEqual(res.status, 200)
        self.assertEqual(res.item_count, 1)
        self.assertEqual(
            res.meta,
            {"grouped_by_model": True, "rows": [{"model": "gpt-4o-mini", "total_requests": 120}]},
        )

        with mock.patch(
            "adapters.helicone.http_json",
            return_value=(200, 4.0, {"error": "hql disabled"}, None),
        ):
            err_res = hc.analytics_by_model()
            ep_fns, _ = hc.extended_endpoint_runners(top_model="gpt-4o-mini", trace_ids=["a" * 32])
            ts_err = ep_fns["dashboard_timeseries_1h"]()
        self.assertEqual(err_res.status, 500)
        self.assertEqual(ts_err.status, 500)

        captured: list[dict[str, object]] = []

        def fake_http(
            _method: str,
            url: str,
            *,
            headers: dict[str, str] | None = None,
            body: object = None,
            timeout: float = 30.0,
        ) -> tuple[int, float, object, str | None]:
            captured.append({"url": url, "body": body})
            return 200, 5.0, {"data": [{"session_id": "s1"}]}, None

        with mock.patch("adapters.helicone.http_json", side_effect=fake_http):
            hc.list_traces(limit=10)
            hc.list_traces(limit=10, name_filter="chat")
            hc.search_spans("photosynthesis", limit=25)
        self.assertTrue(str(captured[0]["url"]).endswith("/v1/session/query"))
        self.assertTrue(str(captured[1]["url"]).endswith("/v1/request/query-clickhouse"))
        self.assertIn("contains", str(captured[2]["body"]))


if __name__ == "__main__":
    unittest.main()
