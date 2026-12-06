#!/usr/bin/env python3
"""Reusable branch-comparison and regression harness for Cetra benchmarks."""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import re
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Mapping, Sequence
from dataclasses import asdict, dataclass, field
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

SUPPORTED_SUITES: tuple[str, ...] = (
    "format-local",
    "format-r2-direct",
    "format-r2-cache",
    "peak-mem",
    "storage",
    "server-1m",
)
FORMAT_SUITES: frozenset[str] = frozenset({"format-local", "format-r2-direct", "format-r2-cache"})
R2_SUITES: frozenset[str] = frozenset({"format-r2-direct", "format-r2-cache"})
FORMAT_BINS: tuple[str, ...] = ("core_bench", "external_bench", "lance_suites_bench")
REQUIRED_S3_ENV: tuple[str, ...] = (
    "AWS_ENDPOINT_URL",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
)
UNSET_NOISY_ENV: tuple[str, ...] = (
    "STATAM_SWE_DIR",
    "STATAM_OASST2",
    "CETRA_PACK_POSTING_MODE",
)
DEFAULT_CORPUS_REL = Path("target") / "bench-corpus" / "oasst2-ready-messages.jsonl.gz"

_INGEST_RE = re.compile(
    r"ingest:\s+(\d+)\s+spans\s+in\s+([0-9.]+)\s+s\s+=\s+([0-9.]+)\s+spans/s,\s+([0-9.]+)\s+MiB/s"
)
_DRAIN_RE = re.compile(r"drain:\s+shutdown flushed in\s+([0-9.]+)\s+s")
_WRITE_AMP_RE = re.compile(r"write amplification:\s+([0-9.]+)")
_PEAK_RSS_RE = re.compile(r"Peak RSS \(VmHWM\):.*\((\d+)\s+bytes\)")
_TRACE_ROW_RE = re.compile(
    r"^\|\s*([^|\s]+)\s*\|\s*([^|\s]+)\s*\|\s*([0-9.]+)\s*\|\s*([0-9.]+)\s*\|\s*"
    r"([0-9.]+)\s*\|\s*([0-9.]+)\s*\|\s*([0-9.]+)\s*\|\s*(pass|miss)\s*\|\s*"
    r"(\d+)\s*\|\s*(\d+)\s*\|",
    re.MULTILINE,
)


@dataclass(frozen=True)
class FormatQueryMetrics:
    workload: str
    query: str
    local_ms: float
    local_p95_ms: float
    s3_ms: float
    s3_gets: int
    s3_bytes: int


@dataclass(frozen=True)
class FormatSummary:
    format: str
    total_stored_bytes: int
    total_write_ms: float
    local_geomean_ms: float
    s3_geomean_ms: float
    total_s3_gets: int
    total_s3_bytes: int
    workload_stored_bytes: dict[str, int]
    queries: dict[str, FormatQueryMetrics]


@dataclass(frozen=True)
class PeakMemSample:
    peak_delta_bytes: int
    peak_live_bytes: int
    allocated_bytes: int


@dataclass(frozen=True)
class PeakMemSummary:
    format: str
    writes: dict[tuple[str, int], PeakMemSample]
    reads: dict[tuple[str, str], PeakMemSample]
    max_write_peak_delta_bytes: int
    max_read_peak_delta_bytes: int


@dataclass(frozen=True)
class TraceQueryRow:
    query: str
    mode: str
    cold_ms: float
    p50_ms: float
    p95_ms: float
    max_ms: float
    target_ms: float
    passed: bool
    rows: int
    differing_ids: int


@dataclass(frozen=True)
class StorageSummary:
    spans: int
    ingest_secs: float
    spans_per_sec: float
    mib_per_sec: float
    drain_secs: float
    write_amplification: float
    peak_rss_bytes: int | None
    queries: dict[str, TraceQueryRow]


@dataclass(frozen=True)
class Server1MSummary:
    settled_mib_per_million_spans: float
    list_unfiltered_warm_p50_ms: float
    trace_detail_30_spans_p50_ms: float
    analytics_by_model_warm_p50_ms: float
    search_selective_warm_p50_ms: float
    m10_visibility_p50_ms: float | None
    search_matrix_p50_ms: dict[str, float]
    deep_pagination_total_ms: float | None
    endpoints_p50_ms: dict[str, float]
    concurrency_rps: float
    concurrency_total_errors: int
    search_timeouts: list[str] = field(default_factory=list)
    endpoint_timeouts: list[str] = field(default_factory=list)


@dataclass(frozen=True)
class RegressionFinding:
    suite: str
    metric: str
    base_value: float
    candidate_value: float
    delta_pct: float
    threshold_pct: float
    ref: str


def geomean(values: Sequence[float]) -> float:
    """Compute geometric mean over strictly positive finite values (0.0 if none)."""
    positive = [v for v in values if v > 0.0 and math.isfinite(v)]
    if not positive:
        return 0.0
    return math.exp(sum(math.log(v) for v in positive) / len(positive))


def _require_schema_v1(data: dict[str, Any], path: Path) -> None:
    if data.get("schema_version") != 1:
        raise ValueError(
            f"{path}: expected schema_version == 1, got {data.get('schema_version')!r}"
        )


def parse_format_json(paths: list[Path], fmt: str) -> FormatSummary:
    """Parse one or more schema_version == 1 format benchmark JSON files for `fmt`."""
    if not paths:
        raise ValueError("parse_format_json requires at least one JSON path")

    total_stored_bytes = 0
    total_write_ms = 0.0
    total_s3_gets = 0
    total_s3_bytes = 0
    workload_stored_bytes: dict[str, int] = {}
    queries: dict[str, FormatQueryMetrics] = {}

    for path in paths:
        data: dict[str, Any] = json.loads(path.read_text(encoding="utf-8"))
        _require_schema_v1(data, path)

        for row in data.get("writes", []):
            if not isinstance(row, dict) or row.get("format") != fmt:
                continue
            workload = str(row["workload"])
            stored = int(row["stored_bytes"])
            write_ms = float(row["write_ms"])
            total_stored_bytes += stored
            total_write_ms += write_ms
            workload_stored_bytes[workload] = workload_stored_bytes.get(workload, 0) + stored

        for row in data.get("queries", []):
            if not isinstance(row, dict) or row.get("format") != fmt:
                continue
            workload = str(row["workload"])
            query = str(row["query"])
            key = f"{workload}/{query}"
            s3_gets = int(row["s3_gets"])
            s3_bytes = int(row["s3_bytes"])
            total_s3_gets += s3_gets
            total_s3_bytes += s3_bytes
            queries[key] = FormatQueryMetrics(
                workload=workload,
                query=query,
                local_ms=float(row["local_ms"]),
                local_p95_ms=float(row["local_p95_ms"]),
                s3_ms=float(row["s3_ms"]),
                s3_gets=s3_gets,
                s3_bytes=s3_bytes,
            )

    local_geomean_ms = geomean([q.local_ms for q in queries.values()])
    s3_geomean_ms = geomean([q.s3_ms for q in queries.values()])
    return FormatSummary(
        format=fmt,
        total_stored_bytes=total_stored_bytes,
        total_write_ms=total_write_ms,
        local_geomean_ms=local_geomean_ms,
        s3_geomean_ms=s3_geomean_ms,
        total_s3_gets=total_s3_gets,
        total_s3_bytes=total_s3_bytes,
        workload_stored_bytes=workload_stored_bytes,
        queries=queries,
    )


def parse_peak_mem_json(path: Path, fmt: str) -> PeakMemSummary:
    """Parse peak_mem_bench schema_version == 1 JSON output for `fmt`."""
    data: dict[str, Any] = json.loads(path.read_text(encoding="utf-8"))
    _require_schema_v1(data, path)

    writes: dict[tuple[str, int], PeakMemSample] = {}
    for row in data.get("writes", []):
        if not isinstance(row, dict) or row.get("format") != fmt:
            continue
        key = (str(row["workload"]), int(row["threads"]))
        writes[key] = PeakMemSample(
            peak_delta_bytes=int(row["peak_delta_bytes"]),
            peak_live_bytes=int(row["peak_live_bytes"]),
            allocated_bytes=int(row["allocated_bytes"]),
        )

    reads: dict[tuple[str, str], PeakMemSample] = {}
    for row in data.get("reads", []):
        if not isinstance(row, dict) or row.get("format") != fmt:
            continue
        key_r = (str(row["workload"]), str(row["query"]))
        reads[key_r] = PeakMemSample(
            peak_delta_bytes=int(row["peak_delta_bytes"]),
            peak_live_bytes=int(row["peak_live_bytes"]),
            allocated_bytes=int(row["allocated_bytes"]),
        )

    max_write = max((s.peak_delta_bytes for s in writes.values()), default=0)
    max_read = max((s.peak_delta_bytes for s in reads.values()), default=0)
    return PeakMemSummary(
        format=fmt,
        writes=writes,
        reads=reads,
        max_write_peak_delta_bytes=max_write,
        max_read_peak_delta_bytes=max_read,
    )


def parse_storage_output(ingest_text: str, trace_text: str) -> StorageSummary:
    """Parse stdout from `ingest_bench` and `trace_bench`."""
    m_ingest = _INGEST_RE.search(ingest_text)
    if m_ingest is None:
        raise ValueError("ingest_bench output missing 'ingest:' throughput line")
    m_drain = _DRAIN_RE.search(ingest_text)
    if m_drain is None:
        raise ValueError("ingest_bench output missing 'drain:' line")
    m_wa = _WRITE_AMP_RE.search(ingest_text)
    if m_wa is None:
        raise ValueError("ingest_bench output missing 'write amplification:' line")

    m_rss = _PEAK_RSS_RE.search(trace_text)
    peak_rss_bytes = int(m_rss.group(1)) if m_rss is not None else None

    queries: dict[str, TraceQueryRow] = {}
    for match in _TRACE_ROW_RE.finditer(trace_text):
        query = match.group(1)
        queries[query] = TraceQueryRow(
            query=query,
            mode=match.group(2),
            cold_ms=float(match.group(3)),
            p50_ms=float(match.group(4)),
            p95_ms=float(match.group(5)),
            max_ms=float(match.group(6)),
            target_ms=float(match.group(7)),
            passed=(match.group(8) == "pass"),
            rows=int(match.group(9)),
            differing_ids=int(match.group(10)),
        )
    if not queries:
        raise ValueError("trace_bench output missing query latency markdown rows")

    return StorageSummary(
        spans=int(m_ingest.group(1)),
        ingest_secs=float(m_ingest.group(2)),
        spans_per_sec=float(m_ingest.group(3)),
        mib_per_sec=float(m_ingest.group(4)),
        drain_secs=float(m_drain.group(1)),
        write_amplification=float(m_wa.group(1)),
        peak_rss_bytes=peak_rss_bytes,
        queries=queries,
    )


def parse_server_1m(wow_json: Path, ext_json: Path) -> Server1MSummary:
    """Parse 1M-span `wow` and `extended_suite` outputs for cetra."""
    wow: dict[str, Any] = json.loads(wow_json.read_text(encoding="utf-8"))
    ext: dict[str, Any] = json.loads(ext_json.read_text(encoding="utf-8"))

    settled_mib = float(wow["m6_disk"]["settled_mib_per_million_spans"])
    m3_m4 = wow["m3_m4_queries"]
    list_unfiltered_ms = float(m3_m4["list_unfiltered"]["warm_p50_ms"])
    trace_detail_ms = float(m3_m4["trace_detail_30_spans"]["p50_ms"])

    m11 = wow["m11_analytics_search"]
    analytics_ms = float(m11["analytics_by_model"]["warm_p50_ms"])
    search_selective_ms = float(m11["search_selective"]["warm_p50_ms"])

    m10_runs = wow.get("m10_mixed", {}).get("runs", [])
    m10_vis_ms: float | None = None
    if isinstance(m10_runs, list) and m10_runs:
        vis_val = m10_runs[0].get("visibility", {}).get("p50_ms")
        if vis_val is not None:
            m10_vis_ms = float(vis_val)

    search_matrix_p50_ms: dict[str, float] = {}
    search_timeouts: list[str] = []
    for key, entry in ext.get("search_matrix", {}).items():
        if not isinstance(entry, dict):
            continue
        if entry.get("warm_p50_ms") is not None and entry.get("status") != "timeout":
            search_matrix_p50_ms[str(key)] = float(entry["warm_p50_ms"])
        else:
            search_timeouts.append(str(key))

    endpoints_raw: dict[str, Any] = ext.get("endpoints", {})
    deep_pag_total_ms: float | None = None
    endpoint_timeouts: list[str] = []
    deep_entry = endpoints_raw.get("deep_pagination_10p")
    if isinstance(deep_entry, dict):
        if deep_entry.get("total_ms") is not None and deep_entry.get("status") != "timeout":
            deep_pag_total_ms = float(deep_entry["total_ms"])
        else:
            endpoint_timeouts.append("deep_pagination_10p")

    endpoints_p50_ms: dict[str, float] = {}
    for key, entry in endpoints_raw.items():
        if key == "deep_pagination_10p" or not isinstance(entry, dict):
            continue
        if entry.get("warm_p50_ms") is not None and entry.get("status") != "timeout":
            endpoints_p50_ms[str(key)] = float(entry["warm_p50_ms"])
        else:
            endpoint_timeouts.append(str(key))

    conc = ext["concurrency"]
    return Server1MSummary(
        settled_mib_per_million_spans=settled_mib,
        list_unfiltered_warm_p50_ms=list_unfiltered_ms,
        trace_detail_30_spans_p50_ms=trace_detail_ms,
        analytics_by_model_warm_p50_ms=analytics_ms,
        search_selective_warm_p50_ms=search_selective_ms,
        m10_visibility_p50_ms=m10_vis_ms,
        search_matrix_p50_ms=search_matrix_p50_ms,
        deep_pagination_total_ms=deep_pag_total_ms,
        endpoints_p50_ms=endpoints_p50_ms,
        concurrency_rps=float(conc["rps"]),
        concurrency_total_errors=int(conc["total_errors"]),
        search_timeouts=search_timeouts,
        endpoint_timeouts=endpoint_timeouts,
    )


def _check_upper_bound(
    findings: list[RegressionFinding],
    *,
    suite: str,
    metric: str,
    ref: str,
    base: float,
    cand: float,
    threshold: float,
    min_base: float = 0.0,
) -> None:
    if base <= 0.0 or base < min_base:
        return
    ratio = (cand - base) / base
    if ratio > threshold:
        findings.append(
            RegressionFinding(
                suite=suite,
                metric=metric,
                base_value=float(base),
                candidate_value=float(cand),
                delta_pct=round(ratio * 100.0, 2),
                threshold_pct=round(threshold * 100.0, 2),
                ref=ref,
            )
        )


def _check_lower_bound(
    findings: list[RegressionFinding],
    *,
    suite: str,
    metric: str,
    ref: str,
    base: float,
    cand: float,
    threshold: float,
) -> None:
    if base <= 0.0:
        return
    ratio = (cand - base) / base
    if ratio < -threshold:
        findings.append(
            RegressionFinding(
                suite=suite,
                metric=metric,
                base_value=float(base),
                candidate_value=float(cand),
                delta_pct=round(ratio * 100.0, 2),
                threshold_pct=round(-threshold * 100.0, 2),
                ref=ref,
            )
        )


def _analyze_format_suite(
    findings: list[RegressionFinding],
    *,
    suite: str,
    ref: str,
    base_fmts: dict[str, FormatSummary],
    cand_fmts: dict[str, FormatSummary],
    regression_threshold: float,
    size_threshold: float,
) -> None:
    for fmt, base in base_fmts.items():
        cand = cand_fmts.get(fmt)
        if cand is None:
            continue
        _check_upper_bound(
            findings,
            suite=suite,
            metric=f"{fmt}.total_stored_bytes",
            ref=ref,
            base=float(base.total_stored_bytes),
            cand=float(cand.total_stored_bytes),
            threshold=size_threshold,
        )
        _check_upper_bound(
            findings,
            suite=suite,
            metric=f"{fmt}.local_geomean_ms",
            ref=ref,
            base=base.local_geomean_ms,
            cand=cand.local_geomean_ms,
            threshold=regression_threshold,
        )
        _check_upper_bound(
            findings,
            suite=suite,
            metric=f"{fmt}.s3_geomean_ms",
            ref=ref,
            base=base.s3_geomean_ms,
            cand=cand.s3_geomean_ms,
            threshold=regression_threshold,
        )
        _check_upper_bound(
            findings,
            suite=suite,
            metric=f"{fmt}.total_s3_gets",
            ref=ref,
            base=float(base.total_s3_gets),
            cand=float(cand.total_s3_gets),
            threshold=regression_threshold,
        )
        for q_key, base_q in base.queries.items():
            cand_q = cand.queries.get(q_key)
            if cand_q is None:
                continue
            _check_upper_bound(
                findings,
                suite=suite,
                metric=f"{fmt}.{q_key}.local_ms",
                ref=ref,
                base=base_q.local_ms,
                cand=cand_q.local_ms,
                threshold=regression_threshold,
                min_base=1.0,
            )
            _check_upper_bound(
                findings,
                suite=suite,
                metric=f"{fmt}.{q_key}.s3_ms",
                ref=ref,
                base=base_q.s3_ms,
                cand=cand_q.s3_ms,
                threshold=regression_threshold,
                min_base=1.0,
            )


def _analyze_peak_mem_suite(
    findings: list[RegressionFinding],
    *,
    ref: str,
    base_fmts: dict[str, PeakMemSummary],
    cand_fmts: dict[str, PeakMemSummary],
    regression_threshold: float,
) -> None:
    for fmt, base in base_fmts.items():
        cand = cand_fmts.get(fmt)
        if cand is None:
            continue
        for (wl, threads), base_w in base.writes.items():
            cand_w = cand.writes.get((wl, threads))
            if cand_w is None:
                continue
            _check_upper_bound(
                findings,
                suite="peak-mem",
                metric=f"{fmt}.write.{wl}/{threads}t.peak_delta_bytes",
                ref=ref,
                base=float(base_w.peak_delta_bytes),
                cand=float(cand_w.peak_delta_bytes),
                threshold=regression_threshold,
            )
        for (wl, query), base_r in base.reads.items():
            cand_r = cand.reads.get((wl, query))
            if cand_r is None:
                continue
            _check_upper_bound(
                findings,
                suite="peak-mem",
                metric=f"{fmt}.read.{wl}/{query}.peak_delta_bytes",
                ref=ref,
                base=float(base_r.peak_delta_bytes),
                cand=float(cand_r.peak_delta_bytes),
                threshold=regression_threshold,
            )


def _analyze_storage_suite(
    findings: list[RegressionFinding],
    *,
    ref: str,
    base: StorageSummary,
    cand: StorageSummary,
    regression_threshold: float,
) -> None:
    _check_lower_bound(
        findings,
        suite="storage",
        metric="ingest.spans_per_sec",
        ref=ref,
        base=base.spans_per_sec,
        cand=cand.spans_per_sec,
        threshold=regression_threshold,
    )
    _check_upper_bound(
        findings,
        suite="storage",
        metric="ingest.write_amplification",
        ref=ref,
        base=base.write_amplification,
        cand=cand.write_amplification,
        threshold=regression_threshold,
    )
    if base.peak_rss_bytes is not None and cand.peak_rss_bytes is not None:
        _check_upper_bound(
            findings,
            suite="storage",
            metric="trace.peak_rss_bytes",
            ref=ref,
            base=float(base.peak_rss_bytes),
            cand=float(cand.peak_rss_bytes),
            threshold=regression_threshold,
        )
    for q_name, cand_q in cand.queries.items():
        if cand_q.differing_ids > 0:
            base_diff = float(base.queries[q_name].differing_ids) if q_name in base.queries else 0.0
            delta = (
                ((cand_q.differing_ids - base_diff) / base_diff * 100.0)
                if base_diff > 0.0
                else 100.0
            )
            findings.append(
                RegressionFinding(
                    suite="storage",
                    metric=f"trace.{q_name}.differing_ids",
                    base_value=base_diff,
                    candidate_value=float(cand_q.differing_ids),
                    delta_pct=round(delta, 2),
                    threshold_pct=0.0,
                    ref=ref,
                )
            )
        if not cand_q.passed:
            base_passed = 1.0 if (q_name in base.queries and base.queries[q_name].passed) else 0.0
            findings.append(
                RegressionFinding(
                    suite="storage",
                    metric=f"trace.{q_name}.passed",
                    base_value=base_passed,
                    candidate_value=0.0,
                    delta_pct=-100.0,
                    threshold_pct=0.0,
                    ref=ref,
                )
            )
        base_q = base.queries.get(q_name)
        if base_q is not None:
            _check_upper_bound(
                findings,
                suite="storage",
                metric=f"trace.{q_name}.p50_ms",
                ref=ref,
                base=base_q.p50_ms,
                cand=cand_q.p50_ms,
                threshold=regression_threshold,
            )


def _analyze_server_1m_suite(
    findings: list[RegressionFinding],
    *,
    ref: str,
    base: Server1MSummary,
    cand: Server1MSummary,
    regression_threshold: float,
    size_threshold: float,
) -> None:
    _check_upper_bound(
        findings,
        suite="server-1m",
        metric="m6_disk.settled_mib_per_million_spans",
        ref=ref,
        base=base.settled_mib_per_million_spans,
        cand=cand.settled_mib_per_million_spans,
        threshold=size_threshold,
    )
    scalar_latencies = (
        (
            "m3_m4.list_unfiltered.warm_p50_ms",
            base.list_unfiltered_warm_p50_ms,
            cand.list_unfiltered_warm_p50_ms,
        ),
        (
            "m3_m4.trace_detail_30_spans.p50_ms",
            base.trace_detail_30_spans_p50_ms,
            cand.trace_detail_30_spans_p50_ms,
        ),
        (
            "m11.analytics_by_model.warm_p50_ms",
            base.analytics_by_model_warm_p50_ms,
            cand.analytics_by_model_warm_p50_ms,
        ),
        (
            "m11.search_selective.warm_p50_ms",
            base.search_selective_warm_p50_ms,
            cand.search_selective_warm_p50_ms,
        ),
    )
    for metric_name, b_val, c_val in scalar_latencies:
        _check_upper_bound(
            findings,
            suite="server-1m",
            metric=metric_name,
            ref=ref,
            base=b_val,
            cand=c_val,
            threshold=regression_threshold,
        )
    if base.m10_visibility_p50_ms is not None and cand.m10_visibility_p50_ms is not None:
        _check_upper_bound(
            findings,
            suite="server-1m",
            metric="m10_mixed.visibility.p50_ms",
            ref=ref,
            base=base.m10_visibility_p50_ms,
            cand=cand.m10_visibility_p50_ms,
            threshold=regression_threshold,
        )
    if base.deep_pagination_total_ms is not None:
        if cand.deep_pagination_total_ms is not None:
            _check_upper_bound(
                findings,
                suite="server-1m",
                metric="endpoints.deep_pagination_10p.total_ms",
                ref=ref,
                base=base.deep_pagination_total_ms,
                cand=cand.deep_pagination_total_ms,
                threshold=regression_threshold,
            )
        elif "deep_pagination_10p" in cand.endpoint_timeouts:
            findings.append(
                RegressionFinding(
                    suite="server-1m",
                    metric="endpoints.deep_pagination_10p.timeout",
                    base_value=0.0,
                    candidate_value=1.0,
                    delta_pct=100.0,
                    threshold_pct=0.0,
                    ref=ref,
                )
            )
    for key, b_val in base.search_matrix_p50_ms.items():
        if key in cand.search_matrix_p50_ms:
            _check_upper_bound(
                findings,
                suite="server-1m",
                metric=f"search_matrix.{key}.warm_p50_ms",
                ref=ref,
                base=b_val,
                cand=cand.search_matrix_p50_ms[key],
                threshold=regression_threshold,
            )
        elif key in cand.search_timeouts:
            findings.append(
                RegressionFinding(
                    suite="server-1m",
                    metric=f"search_matrix.{key}.timeout",
                    base_value=0.0,
                    candidate_value=1.0,
                    delta_pct=100.0,
                    threshold_pct=0.0,
                    ref=ref,
                )
            )
    for key, b_val in base.endpoints_p50_ms.items():
        if key in cand.endpoints_p50_ms:
            _check_upper_bound(
                findings,
                suite="server-1m",
                metric=f"endpoints.{key}.warm_p50_ms",
                ref=ref,
                base=b_val,
                cand=cand.endpoints_p50_ms[key],
                threshold=regression_threshold,
            )
        elif key in cand.endpoint_timeouts:
            findings.append(
                RegressionFinding(
                    suite="server-1m",
                    metric=f"endpoints.{key}.timeout",
                    base_value=0.0,
                    candidate_value=1.0,
                    delta_pct=100.0,
                    threshold_pct=0.0,
                    ref=ref,
                )
            )
    _check_lower_bound(
        findings,
        suite="server-1m",
        metric="concurrency.rps",
        ref=ref,
        base=base.concurrency_rps,
        cand=cand.concurrency_rps,
        threshold=regression_threshold,
    )
    if cand.concurrency_total_errors > 0:
        base_err = float(base.concurrency_total_errors)
        delta = (
            ((cand.concurrency_total_errors - base_err) / base_err * 100.0)
            if base_err > 0.0
            else 100.0
        )
        findings.append(
            RegressionFinding(
                suite="server-1m",
                metric="concurrency.total_errors",
                base_value=base_err,
                candidate_value=float(cand.concurrency_total_errors),
                delta_pct=round(delta, 2),
                threshold_pct=0.0,
                ref=ref,
            )
        )


def analyze_comparison(
    refs: list[str],
    results: dict[str, dict[str, Any]],
    *,
    regression_threshold: float = 0.10,
    size_threshold: float = 0.05,
) -> list[RegressionFinding]:
    """Compare each candidate ref against `refs[0]` and return regression findings."""
    if len(refs) < 2:
        raise ValueError("analyze_comparison requires at least 2 refs")
    base_ref = refs[0]
    base_results = results.get(base_ref, {})
    findings: list[RegressionFinding] = []

    for ref in refs[1:]:
        cand_results = results.get(ref, {})
        for suite in SUPPORTED_SUITES:
            if suite not in base_results or suite not in cand_results:
                continue
            b_val = base_results[suite]
            c_val = cand_results[suite]
            if suite in FORMAT_SUITES:
                _analyze_format_suite(
                    findings,
                    suite=suite,
                    ref=ref,
                    base_fmts=b_val,
                    cand_fmts=c_val,
                    regression_threshold=regression_threshold,
                    size_threshold=size_threshold,
                )
            elif suite == "peak-mem":
                _analyze_peak_mem_suite(
                    findings,
                    ref=ref,
                    base_fmts=b_val,
                    cand_fmts=c_val,
                    regression_threshold=regression_threshold,
                )
            elif suite == "storage":
                _analyze_storage_suite(
                    findings,
                    ref=ref,
                    base=b_val,
                    cand=c_val,
                    regression_threshold=regression_threshold,
                )
            elif suite == "server-1m":
                _analyze_server_1m_suite(
                    findings,
                    ref=ref,
                    base=b_val,
                    cand=c_val,
                    regression_threshold=regression_threshold,
                    size_threshold=size_threshold,
                )

    return findings


def _pct_delta_str(base: float, cand: float) -> str:
    if base <= 0.0:
        return "-"
    return f"{((cand - base) / base) * 100.0:+.2f}%"


def _render_format_markdown(
    lines: list[str],
    suite: str,
    refs: list[str],
    results: dict[str, dict[str, Any]],
) -> None:
    base_ref = refs[0]
    present_refs = [r for r in refs if suite in results.get(r, {})]
    if not present_refs:
        return

    lines.append(f"## Suite: `{suite}`")
    lines.append("")
    formats = sorted({fmt for r in present_refs for fmt in results[r][suite]})
    for fmt in formats:
        lines.append(f"### Format `{fmt}`")
        lines.append("")
        lines.append(
            "| Ref | Stored (B) | Write (ms) | Local Geomean (ms) | "
            "S3 Geomean (ms) | S3 GETs | S3 Bytes |"
        )
        lines.append("|---|---:|---:|---:|---:|---:|---:|")
        base_summary: FormatSummary | None = results.get(base_ref, {}).get(suite, {}).get(fmt)
        for r in present_refs:
            s: FormatSummary | None = results[r][suite].get(fmt)
            if s is None:
                continue
            stored_delta = (
                f" ({_pct_delta_str(base_summary.total_stored_bytes, s.total_stored_bytes)})"
                if base_summary is not None and r != base_ref
                else ""
            )
            local_delta = (
                f" ({_pct_delta_str(base_summary.local_geomean_ms, s.local_geomean_ms)})"
                if base_summary is not None and r != base_ref and base_summary.local_geomean_ms > 0
                else ""
            )
            s3_delta = (
                f" ({_pct_delta_str(base_summary.s3_geomean_ms, s.s3_geomean_ms)})"
                if base_summary is not None and r != base_ref and base_summary.s3_geomean_ms > 0
                else ""
            )
            lines.append(
                f"| `{r}` | {s.total_stored_bytes}{stored_delta} | {s.total_write_ms:.2f} | "
                f"{s.local_geomean_ms:.3f}{local_delta} | {s.s3_geomean_ms:.2f}{s3_delta} | "
                f"{s.total_s3_gets} | {s.total_s3_bytes} |"
            )
        lines.append("")

        query_keys = sorted(
            {
                q_key
                for r in present_refs
                if fmt in results[r][suite]
                for q_key in results[r][suite][fmt].queries
            }
        )
        if query_keys:
            header = ["Workload/Query"]
            align = ["---"]
            for r in present_refs:
                header.extend([f"{r} Local (ms)", f"{r} S3 (ms)", f"{r} GETs"])
                align.extend(["---:", "---:", "---:"])
            lines.append("| " + " | ".join(header) + " |")
            lines.append("|" + "|".join(align) + "|")
            for q_key in query_keys:
                row_cells = [f"`{q_key}`"]
                for r in present_refs:
                    fm = results[r][suite].get(fmt)
                    qm = fm.queries.get(q_key) if fm is not None else None
                    if qm is None:
                        row_cells.extend(["-", "-", "-"])
                    else:
                        row_cells.extend([f"{qm.local_ms:.3f}", f"{qm.s3_ms:.2f}", str(qm.s3_gets)])
                lines.append("| " + " | ".join(row_cells) + " |")
            lines.append("")


def _render_peak_mem_markdown(
    lines: list[str],
    refs: list[str],
    results: dict[str, dict[str, Any]],
) -> None:
    present_refs = [r for r in refs if "peak-mem" in results.get(r, {})]
    if not present_refs:
        return
    lines.append("## Suite: `peak-mem`")
    lines.append("")
    formats = sorted({fmt for r in present_refs for fmt in results[r]["peak-mem"]})
    for fmt in formats:
        lines.append(f"### Format `{fmt}`")
        lines.append("")
        lines.append("| Ref | Max Write Peak Delta (B) | Max Read Peak Delta (B) |")
        lines.append("|---|---:|---:|")
        for r in present_refs:
            pm: PeakMemSummary | None = results[r]["peak-mem"].get(fmt)
            if pm is None:
                continue
            lines.append(
                f"| `{r}` | {pm.max_write_peak_delta_bytes} | {pm.max_read_peak_delta_bytes} |"
            )
        lines.append("")


def _render_storage_markdown(
    lines: list[str],
    refs: list[str],
    results: dict[str, dict[str, Any]],
) -> None:
    present_refs = [r for r in refs if "storage" in results.get(r, {})]
    if not present_refs:
        return
    base_ref = refs[0]
    base_st: StorageSummary | None = results.get(base_ref, {}).get("storage")

    lines.append("## Suite: `storage`")
    lines.append("")
    lines.append("| Ref | Spans/s | MiB/s | Drain (s) | Write Amp | Peak RSS (B) |")
    lines.append("|---|---:|---:|---:|---:|---:|")
    for r in present_refs:
        st: StorageSummary = results[r]["storage"]
        tput_delta = (
            f" ({_pct_delta_str(base_st.spans_per_sec, st.spans_per_sec)})"
            if base_st is not None and r != base_ref
            else ""
        )
        rss_str = str(st.peak_rss_bytes) if st.peak_rss_bytes is not None else "-"
        lines.append(
            f"| `{r}` | {st.spans_per_sec:.0f}{tput_delta} | {st.mib_per_sec:.1f} | "
            f"{st.drain_secs:.2f} | {st.write_amplification:.2f} | {rss_str} |"
        )
    lines.append("")

    q_names = sorted({q for r in present_refs for q in results[r]["storage"].queries})
    if q_names:
        header = ["Query"]
        align = ["---"]
        for r in present_refs:
            header.extend([f"{r} p50 (ms)", f"{r} p95 (ms)", f"{r} Status"])
            align.extend(["---:", "---:", "---"])
        lines.append("| " + " | ".join(header) + " |")
        lines.append("|" + "|".join(align) + "|")
        for q_name in q_names:
            cells = [f"`{q_name}`"]
            for r in present_refs:
                qr = results[r]["storage"].queries.get(q_name)
                if qr is None:
                    cells.extend(["-", "-", "-"])
                else:
                    status = "pass" if (qr.passed and qr.differing_ids == 0) else "FAIL"
                    cells.extend([f"{qr.p50_ms:.1f}", f"{qr.p95_ms:.1f}", status])
            lines.append("| " + " | ".join(cells) + " |")
        lines.append("")


def _render_server_1m_markdown(
    lines: list[str],
    refs: list[str],
    results: dict[str, dict[str, Any]],
) -> None:
    present_refs = [r for r in refs if "server-1m" in results.get(r, {})]
    if not present_refs:
        return
    lines.append("## Suite: `server-1m`")
    lines.append("")
    lines.append(
        "| Ref | Disk (MiB/1M) | List p50 (ms) | Detail p50 (ms) | "
        "Analytics p50 (ms) | Search p50 (ms) | Deep Pag (ms) | Conc RPS | Conc Errs |"
    )
    lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|")
    for r in present_refs:
        s: Server1MSummary = results[r]["server-1m"]
        pag_str = (
            f"{s.deep_pagination_total_ms:.2f}" if s.deep_pagination_total_ms is not None else "-"
        )
        lines.append(
            f"| `{r}` | {s.settled_mib_per_million_spans:.2f} | "
            f"{s.list_unfiltered_warm_p50_ms:.1f} | {s.trace_detail_30_spans_p50_ms:.1f} | "
            f"{s.analytics_by_model_warm_p50_ms:.1f} | {s.search_selective_warm_p50_ms:.1f} | "
            f"{pag_str} | {s.concurrency_rps:.2f} | {s.concurrency_total_errors} |"
        )
    lines.append("")


def render_markdown(
    *,
    timestamp_utc: str,
    refs: list[str],
    suites: list[str],
    binaries: dict[str, dict[str, str]],
    warnings: list[str],
    results: dict[str, dict[str, Any]],
    regressions: list[RegressionFinding],
    regression_threshold: float,
    size_threshold: float,
) -> str:
    """Render human-readable `comparison.md` report."""
    lines: list[str] = [
        "# Cetra Branch Benchmark Comparison",
        "",
        f"- **Timestamp (UTC):** `{timestamp_utc}`",
        f"- **Baseline:** `{refs[0]}`",
        f"- **Candidates:** {', '.join(f'`{r}`' for r in refs[1:])}",
        f"- **Suites:** {', '.join(f'`{s}`' for s in suites)}",
        f"- **Latency/Throughput Threshold:** `{regression_threshold * 100:.1f}%`",
        f"- **Size Threshold:** `{size_threshold * 100:.1f}%`",
        "",
    ]

    if warnings:
        lines.append("## Warnings")
        lines.append("")
        for w in warnings:
            lines.append(f"- {w}")
        lines.append("")

    lines.append("## Binaries (SHA-256)")
    lines.append("")
    lines.append("| Ref | Binary | SHA-256 |")
    lines.append("|---|---|---|")
    for ref in refs:
        ref_bins = binaries.get(ref, {})
        if not ref_bins:
            lines.append(f"| `{ref}` | - | - |")
        else:
            for bin_name, digest in sorted(ref_bins.items()):
                lines.append(f"| `{ref}` | `{bin_name}` | `{digest}` |")
    lines.append("")

    lines.append("## Regressions")
    lines.append("")
    if regressions:
        lines.append("| Ref | Suite | Metric | Base | Candidate | Delta | Threshold |")
        lines.append("|---|---|---|---:|---:|---:|---:|")
        for f in regressions:
            lines.append(
                f"| `{f.ref}` | `{f.suite}` | `{f.metric}` | "
                f"{f.base_value:.4g} | {f.candidate_value:.4g} | "
                f"{f.delta_pct:+.2f}% | {f.threshold_pct:.1f}% |"
            )
    else:
        lines.append("No regressions detected within configured thresholds.")
    lines.append("")

    for suite in suites:
        if suite in FORMAT_SUITES:
            _render_format_markdown(lines, suite, refs, results)
        elif suite == "peak-mem":
            _render_peak_mem_markdown(lines, refs, results)
        elif suite == "storage":
            _render_storage_markdown(lines, refs, results)
        elif suite == "server-1m":
            _render_server_1m_markdown(lines, refs, results)

    return "\n".join(lines).rstrip() + "\n"


def _summary_to_json(val: object) -> object:
    if isinstance(val, FormatSummary):
        return {
            "format": val.format,
            "total_stored_bytes": val.total_stored_bytes,
            "total_write_ms": val.total_write_ms,
            "local_geomean_ms": val.local_geomean_ms,
            "s3_geomean_ms": val.s3_geomean_ms,
            "total_s3_gets": val.total_s3_gets,
            "total_s3_bytes": val.total_s3_bytes,
            "workload_stored_bytes": val.workload_stored_bytes,
            "queries": {k: asdict(q) for k, q in val.queries.items()},
        }
    if isinstance(val, PeakMemSummary):
        return {
            "format": val.format,
            "writes": {f"{wl}/{t}t": asdict(s) for (wl, t), s in val.writes.items()},
            "reads": {f"{wl}/{q}": asdict(s) for (wl, q), s in val.reads.items()},
            "max_write_peak_delta_bytes": val.max_write_peak_delta_bytes,
            "max_read_peak_delta_bytes": val.max_read_peak_delta_bytes,
        }
    if isinstance(val, StorageSummary):
        return {
            "spans": val.spans,
            "ingest_secs": val.ingest_secs,
            "spans_per_sec": val.spans_per_sec,
            "mib_per_sec": val.mib_per_sec,
            "drain_secs": val.drain_secs,
            "write_amplification": val.write_amplification,
            "peak_rss_bytes": val.peak_rss_bytes,
            "queries": {k: asdict(v) for k, v in val.queries.items()},
        }
    if isinstance(val, Server1MSummary):
        return asdict(val)
    if isinstance(val, dict):
        return {str(k): _summary_to_json(v) for k, v in val.items()}
    return val


def build_comparison_payload(
    *,
    timestamp_utc: str,
    refs: list[str],
    suites: list[str],
    binaries: dict[str, dict[str, str]],
    warnings: list[str],
    results: dict[str, dict[str, Any]],
    regressions: list[RegressionFinding],
) -> dict[str, Any]:
    """Build the schema_version == 1 `comparison.json` payload."""
    return {
        "schema_version": 1,
        "timestamp_utc": timestamp_utc,
        "refs": refs,
        "suites": suites,
        "binaries": binaries,
        "warnings": warnings,
        "results": _summary_to_json(results),
        "regressions": [asdict(r) for r in regressions],
    }


def _atomic_write(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(
        dir=path.parent,
        prefix=f".{path.name}.",
        suffix=".tmp",
    )
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(content)
        os.replace(tmp_path, path)
    except Exception:
        tmp_path.unlink(missing_ok=True)
        raise


def sha256_file(path: Path) -> str:
    """Compute hex SHA-256 digest of a file."""
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while chunk := fh.read(65536):
            h.update(chunk)
    return h.hexdigest()


def check_duplicate_binaries(
    commits: dict[str, str],
    binaries: dict[str, dict[str, str]],
) -> list[str]:
    """Warn if any binary has identical sha256 across refs with distinct commit SHAs."""
    warnings: list[str] = []
    seen_refs = list(binaries.keys())
    for i, ref_a in enumerate(seen_refs):
        commit_a = commits.get(ref_a)
        if not commit_a:
            continue
        for ref_b in seen_refs[i + 1 :]:
            commit_b = commits.get(ref_b)
            if not commit_b or commit_a == commit_b:
                continue
            for bin_name, digest_a in binaries[ref_a].items():
                digest_b = binaries[ref_b].get(bin_name)
                if digest_b is not None and digest_a == digest_b:
                    warnings.append(
                        f"identical sha256 ({digest_a[:12]}...) for binary '{bin_name}' "
                        f"across distinct commits {ref_a} ({commit_a[:12]}) "
                        f"and {ref_b} ({commit_b[:12]})"
                    )
    return warnings


def find_repo_root() -> Path:
    """Locate main repository root from `tools/bench/compare.py`."""
    here = Path(__file__).resolve()
    for parent in here.parents:
        if (parent / "Cargo.toml").is_file() and (parent / "justfile").is_file():
            return parent
    raise RuntimeError("could not locate repository root")


def slugify_ref(index: int, ref: str) -> str:
    """Produce a filesystem-safe, collision-free slug for a git ref."""
    cleaned = re.sub(r"[^A-Za-z0-9._-]+", "-", ref).strip("-.")
    if not cleaned:
        cleaned = "ref"
    return f"{index:02d}-{cleaned}"


def build_clean_env(
    base_env: Mapping[str, str],
    *,
    keep_env: bool,
    target_dir: Path,
    scale: str,
    suite: str | None = None,
) -> dict[str, str]:
    """Construct normalized child environment for benchmark builds and runs."""
    env = dict(base_env)
    env["CARGO_TARGET_DIR"] = str(target_dir)
    if not keep_env:
        for key in UNSET_NOISY_ENV:
            env.pop(key, None)

    if suite == "format-local" or suite == "peak-mem":
        env["STATAM_BENCH_SCALE"] = scale
        env.pop("STATAM_REAL_S3", None)
        env.pop("STATAM_S3_ONLY", None)
        env.pop("CETRA_ASYNC_READER", None)
    elif suite == "format-r2-direct":
        env["STATAM_BENCH_SCALE"] = scale
        env["STATAM_REAL_S3"] = "direct"
        env["STATAM_S3_ONLY"] = "1"
        env["CETRA_ASYNC_READER"] = "1"
    elif suite == "format-r2-cache":
        env["STATAM_BENCH_SCALE"] = scale
        env["STATAM_REAL_S3"] = "readcache"
        env["STATAM_S3_ONLY"] = "1"
        env.pop("CETRA_ASYNC_READER", None)

    return env


def resolve_corpus_path(env: Mapping[str, str], main_repo: Path) -> Path:
    """Resolve `CETRA_BENCH_CORPUS` or default corpus under `main_repo`."""
    raw = env.get("CETRA_BENCH_CORPUS")
    if raw:
        return Path(raw).expanduser().resolve()
    return (main_repo / DEFAULT_CORPUS_REL).resolve()


def validate_runtime_preconditions(
    suites: Sequence[str],
    *,
    env: Mapping[str, str],
    main_repo: Path,
) -> Path | None:
    """Fail fast before building if required R2 env vars or corpus file are missing."""
    if any(s in R2_SUITES for s in suites):
        missing = [k for k in REQUIRED_S3_ENV if not env.get(k)]
        if missing:
            raise RuntimeError(f"R2 suite requires S3 environment variables: {', '.join(missing)}")

    corpus_path: Path | None = None
    if "storage" in suites or "server-1m" in suites:
        corpus_path = resolve_corpus_path(env, main_repo)
        if not corpus_path.is_file():
            raise RuntimeError(
                f"benchmark corpus not found at {corpus_path}; "
                "run `just fetch-corpus` or set CETRA_BENCH_CORPUS"
            )
    return corpus_path


def _systemd_scope_available() -> bool:
    if shutil.which("systemd-run") is None:
        return False
    try:
        proc = subprocess.run(
            ["systemd-run", "--user", "--scope", "--quiet", "--", "true"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
            timeout=10,
        )
        return proc.returncode == 0
    except (OSError, subprocess.SubprocessError):
        return False


def wrap_memory_max(
    cmd: list[str],
    *,
    memory_max: str,
    use_systemd: bool,
) -> list[str]:
    """Wrap command in `systemd-run --user --scope -p MemoryMax=<limit>` when active."""
    if memory_max.lower() == "none" or not use_systemd:
        return cmd
    return [
        "systemd-run",
        "--user",
        "--scope",
        "-p",
        f"MemoryMax={memory_max}",
        "--",
        *cmd,
    ]


def _run_checked(
    cmd: list[str],
    *,
    cwd: Path,
    env: Mapping[str, str],
    capture_output: bool = False,
) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(
        cmd,
        cwd=cwd,
        env=dict(env),
        text=True,
        stdout=subprocess.PIPE if capture_output else None,
        stderr=subprocess.STDOUT if capture_output else None,
        check=False,
    )
    if proc.returncode != 0:
        tail = ""
        if capture_output and proc.stdout:
            tail = "\n" + "\n".join(proc.stdout.splitlines()[-40:])
        raise RuntimeError(f"command failed ({proc.returncode}): {' '.join(cmd)}{tail}")
    return proc


def _resolve_format_manifest(worktree: Path) -> Path:
    manifest = worktree / "tools" / "bench" / "format" / "Cargo.toml"
    if manifest.is_file():
        return manifest
    raise RuntimeError(
        "format suites require post-reorg refs with tools/bench/format/Cargo.toml "
        f"(not found in {worktree})"
    )


def _resolve_platform_driver_dir(worktree: Path) -> Path:
    post_reorg = worktree / "tools" / "bench" / "platform" / "driver"
    if post_reorg.is_dir():
        return post_reorg
    pre_reorg = worktree / "tools" / "bench" / "driver"
    if pre_reorg.is_dir():
        return pre_reorg
    raise RuntimeError(f"platform benchmark driver dir not found in {worktree}")


def _build_format_binaries(
    worktree: Path,
    *,
    target_dir: Path,
    env: Mapping[str, str],
    bins: Sequence[str],
    binaries_out: dict[str, str],
) -> None:
    manifest = _resolve_format_manifest(worktree)
    cmd = [
        "cargo",
        "build",
        "--release",
        "--manifest-path",
        str(manifest),
    ]
    for bin_name in bins:
        cmd.extend(["--bin", bin_name])
    _run_checked(cmd, cwd=worktree, env=env)
    for bin_name in bins:
        bin_path = target_dir / "release" / bin_name
        if not bin_path.is_file():
            raise RuntimeError(f"expected format binary missing after build: {bin_path}")
        binaries_out[bin_name] = sha256_file(bin_path)


def _run_format_suite(
    worktree: Path,
    *,
    suite: str,
    slug: str,
    target_dir: Path,
    abs_out: Path,
    formats: list[str],
    scale: str,
    keep_env: bool,
    memory_max: str,
    use_systemd: bool,
    base_env: Mapping[str, str],
    binaries_out: dict[str, str],
) -> dict[str, FormatSummary]:
    env = build_clean_env(
        base_env,
        keep_env=keep_env,
        target_dir=target_dir,
        scale=scale,
        suite=suite,
    )
    missing_bins = [b for b in FORMAT_BINS if b not in binaries_out]
    if missing_bins:
        _build_format_binaries(
            worktree,
            target_dir=target_dir,
            env=env,
            bins=missing_bins,
            binaries_out=binaries_out,
        )

    raw_dir = abs_out / "raw" / slug / suite
    raw_dir.mkdir(parents=True, exist_ok=True)
    formats_csv = ",".join(formats)
    json_paths: list[Path] = []
    for bin_name in FORMAT_BINS:
        json_out = raw_dir / f"{bin_name}.json"
        bin_path = target_dir / "release" / bin_name
        run_env = dict(env)
        run_env["CETRA_BENCH_JSON"] = str(json_out)
        cmd = wrap_memory_max(
            [str(bin_path), "--formats", formats_csv, "--json", str(json_out)],
            memory_max=memory_max,
            use_systemd=use_systemd,
        )
        _run_checked(cmd, cwd=worktree, env=run_env)
        json_paths.append(json_out)

    return {fmt: parse_format_json(json_paths, fmt) for fmt in formats}


def _run_peak_mem_suite(
    worktree: Path,
    *,
    slug: str,
    target_dir: Path,
    abs_out: Path,
    formats: list[str],
    scale: str,
    keep_env: bool,
    memory_max: str,
    use_systemd: bool,
    base_env: Mapping[str, str],
    binaries_out: dict[str, str],
) -> dict[str, PeakMemSummary]:
    env = build_clean_env(
        base_env,
        keep_env=keep_env,
        target_dir=target_dir,
        scale=scale,
        suite="peak-mem",
    )
    if "peak_mem_bench" not in binaries_out:
        _build_format_binaries(
            worktree,
            target_dir=target_dir,
            env=env,
            bins=("peak_mem_bench",),
            binaries_out=binaries_out,
        )

    raw_dir = abs_out / "raw" / slug / "peak-mem"
    raw_dir.mkdir(parents=True, exist_ok=True)
    json_out = raw_dir / "peak_mem_bench.json"
    bin_path = target_dir / "release" / "peak_mem_bench"
    run_env = dict(env)
    run_env["CETRA_BENCH_JSON"] = str(json_out)
    cmd = wrap_memory_max(
        [str(bin_path), "--formats", ",".join(formats), "--json", str(json_out)],
        memory_max=memory_max,
        use_systemd=use_systemd,
    )
    _run_checked(cmd, cwd=worktree, env=run_env)
    return {fmt: parse_peak_mem_json(json_out, fmt) for fmt in formats}


def _compile_storage_test_bins(
    worktree: Path,
    *,
    env: Mapping[str, str],
) -> dict[str, Path]:
    proc = _run_checked(
        [
            "cargo",
            "test",
            "--release",
            "--no-run",
            "-p",
            "cetra-storage",
            "--test",
            "ingest_bench",
            "--test",
            "trace_bench",
            "--message-format=json",
        ],
        cwd=worktree,
        env=env,
        capture_output=True,
    )
    executables: dict[str, Path] = {}
    for line in proc.stdout.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if msg.get("reason") != "compiler-artifact":
            continue
        target_info = msg.get("target")
        exe = msg.get("executable")
        if isinstance(target_info, dict) and isinstance(exe, str):
            name = target_info.get("name")
            if name in {"ingest_bench", "trace_bench"}:
                executables[str(name)] = Path(exe)
    if "ingest_bench" not in executables or "trace_bench" not in executables:
        raise RuntimeError(f"failed to locate compiled storage bench binaries: {executables}")
    return executables


def _run_storage_suite(
    worktree: Path,
    *,
    slug: str,
    target_dir: Path,
    abs_out: Path,
    corpus_path: Path,
    scale: str,
    keep_env: bool,
    memory_max: str,
    use_systemd: bool,
    base_env: Mapping[str, str],
    binaries_out: dict[str, str],
) -> StorageSummary:
    env = build_clean_env(
        base_env,
        keep_env=keep_env,
        target_dir=target_dir,
        scale=scale,
    )
    exes = _compile_storage_test_bins(worktree, env=env)
    for name, exe_path in exes.items():
        binaries_out[name] = sha256_file(exe_path)

    raw_dir = abs_out / "raw" / slug / "storage"
    raw_dir.mkdir(parents=True, exist_ok=True)
    ingest_dir = abs_out / "tmp" / f"{slug}-ingest"
    trace_dir = abs_out / "tmp" / f"{slug}-trace"

    ingest_env = dict(env)
    ingest_env["CETRA_INGEST_BENCH_DIR"] = str(ingest_dir)
    ingest_env["CETRA_INGEST_BENCH_SECS"] = "30"
    ingest_env["CETRA_BENCH_CORPUS"] = str(corpus_path)

    ingest_proc = _run_checked(
        wrap_memory_max(
            [str(exes["ingest_bench"]), "--ignored", "--nocapture"],
            memory_max=memory_max,
            use_systemd=use_systemd,
        ),
        cwd=worktree,
        env=ingest_env,
        capture_output=True,
    )
    (raw_dir / "ingest_bench.log").write_text(ingest_proc.stdout, encoding="utf-8")

    trace_env = dict(env)
    trace_env["CETRA_TRACE_BENCH_DIR"] = str(trace_dir)
    trace_env["CETRA_TRACE_BENCH_TRACES"] = "50000"
    trace_env["CETRA_BENCH_CORPUS"] = str(corpus_path)

    trace_proc = _run_checked(
        wrap_memory_max(
            [str(exes["trace_bench"]), "--ignored", "--nocapture"],
            memory_max=memory_max,
            use_systemd=use_systemd,
        ),
        cwd=worktree,
        env=trace_env,
        capture_output=True,
    )
    (raw_dir / "trace_bench.log").write_text(trace_proc.stdout, encoding="utf-8")

    return parse_storage_output(ingest_proc.stdout, trace_proc.stdout)


def _stage_binary(src: Path, dst_dir: Path) -> None:
    dst_dir.mkdir(parents=True, exist_ok=True)
    dst = dst_dir / src.name
    if dst.exists() or dst.is_symlink():
        dst.unlink()
    try:
        dst.symlink_to(src)
    except OSError:
        shutil.copy2(src, dst)


def _run_server_1m_suite(
    worktree: Path,
    *,
    slug: str,
    target_dir: Path,
    abs_out: Path,
    corpus_path: Path,
    scale: str,
    keep_env: bool,
    memory_max: str,
    use_systemd: bool,
    base_env: Mapping[str, str],
    binaries_out: dict[str, str],
) -> Server1MSummary:
    env = build_clean_env(
        base_env,
        keep_env=keep_env,
        target_dir=target_dir,
        scale=scale,
    )
    _run_checked(
        ["cargo", "build", "--release", "-p", "cetra-cli", "-p", "cetra-bench-gen"],
        cwd=worktree,
        env=env,
    )

    cetra_bin = target_dir / "release" / "cetra"
    gen_bin = target_dir / "release" / "cetra-bench-gen"
    for bin_name, bin_path in (("cetra", cetra_bin), ("cetra-bench-gen", gen_bin)):
        if not bin_path.is_file():
            raise RuntimeError(f"expected server-1m binary missing after build: {bin_path}")
        binaries_out[bin_name] = sha256_file(bin_path)
        _stage_binary(bin_path, worktree / "target" / "release")

    driver_dir = _resolve_platform_driver_dir(worktree)
    raw_dir = abs_out / "raw" / slug / "server-1m"
    wow_out = raw_dir / "wow"
    ext_out = raw_dir / "ext"
    snap_dir = abs_out / "tmp" / f"{slug}-server-snap"
    wow_out.mkdir(parents=True, exist_ok=True)
    ext_out.mkdir(parents=True, exist_ok=True)
    shutil.rmtree(snap_dir, ignore_errors=True)

    run_env = dict(env)
    run_env["CETRA_BENCH_CORPUS"] = str(corpus_path)
    existing_pp = run_env.get("PYTHONPATH")
    run_env["PYTHONPATH"] = (
        f"{driver_dir}{os.pathsep}{existing_pp}" if existing_pp else str(driver_dir)
    )

    try:
        _run_checked(
            wrap_memory_max(
                [
                    sys.executable,
                    str(driver_dir / "bench.py"),
                    "--corpus",
                    str(corpus_path),
                    "--seed",
                    "42",
                    "wow",
                    "cetra",
                    "--out",
                    str(wow_out),
                    "--runs",
                    "1",
                    "--preload-spans",
                    "1000000",
                    "--snapshot-dir",
                    str(snap_dir),
                ],
                memory_max=memory_max,
                use_systemd=use_systemd,
            ),
            cwd=worktree,
            env=run_env,
        )
        _run_checked(
            wrap_memory_max(
                [
                    sys.executable,
                    str(driver_dir / "extended_suite.py"),
                    "--tools",
                    "cetra",
                    "--snapshots-dir",
                    str(snap_dir),
                    "--out",
                    str(ext_out),
                    "--limit",
                    "500",
                ],
                memory_max=memory_max,
                use_systemd=use_systemd,
            ),
            cwd=worktree,
            env=run_env,
        )
    finally:
        shutil.rmtree(snap_dir, ignore_errors=True)

    wow_files = sorted(wow_out.glob("cetra-wow-*.json"))
    if not wow_files:
        raise RuntimeError(f"server-1m wow JSON missing in {wow_out}")
    ext_file = ext_out / "results-cetra.json"
    if not ext_file.is_file():
        raise RuntimeError(f"server-1m extended JSON missing at {ext_file}")
    return parse_server_1m(wow_files[-1], ext_file)


def _cleanup_worktree(main_repo: Path, worktree: Path) -> None:
    if worktree.exists():
        subprocess.run(
            ["git", "-C", str(main_repo), "worktree", "remove", "--force", str(worktree)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
    shutil.rmtree(worktree, ignore_errors=True)
    subprocess.run(
        ["git", "-C", str(main_repo), "worktree", "prune"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )


def _create_worktree(main_repo: Path, worktree: Path, ref: str) -> str:
    _cleanup_worktree(main_repo, worktree)
    worktree.parent.mkdir(parents=True, exist_ok=True)
    _run_checked(
        ["git", "-C", str(main_repo), "worktree", "add", "--detach", str(worktree), ref],
        cwd=main_repo,
        env=os.environ,
    )
    proc = _run_checked(
        ["git", "-C", str(worktree), "rev-parse", "HEAD"],
        cwd=worktree,
        env=os.environ,
        capture_output=True,
    )
    return proc.stdout.strip()


def _parse_csv(raw: str) -> list[str]:
    return [item.strip() for item in raw.split(",") if item.strip()]


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    ap = argparse.ArgumentParser(
        description="Compare Cetra benchmarks across multiple git refs with regression checks."
    )
    ap.add_argument(
        "--refs",
        nargs="+",
        required=True,
        help="Two or more git refs (<base> <head> ...); first ref is the baseline",
    )
    ap.add_argument(
        "--suites",
        default="format-local,storage",
        help=f"Comma-separated suites ({','.join(SUPPORTED_SUITES)})",
    )
    ap.add_argument(
        "--out",
        type=Path,
        default=Path("target/bench-compare"),
        help="Output directory for comparison.json, comparison.md, worktrees, and targets",
    )
    ap.add_argument(
        "--formats",
        default="statam_l1",
        help="Comma-separated format labels for format-* and peak-mem suites",
    )
    ap.add_argument(
        "--scale",
        choices=["full", "quick"],
        default="full",
        help="Format benchmark scale (STATAM_BENCH_SCALE)",
    )
    ap.add_argument(
        "--memory-max",
        default="32G",
        help="systemd-run MemoryMax limit (or 'none' to disable scoping)",
    )
    ap.add_argument(
        "--regression-threshold",
        type=float,
        default=0.10,
        help="Fractional latency/throughput/GET regression threshold (default: 0.10 = 10%%)",
    )
    ap.add_argument(
        "--size-threshold",
        type=float,
        default=0.05,
        help="Fractional stored-size regression threshold (default: 0.05 = 5%%)",
    )
    ap.add_argument(
        "--fail-on-regression",
        action="store_true",
        help="Exit with code 2 when any regression is detected",
    )
    ap.add_argument(
        "--keep-env",
        action="store_true",
        help="Do not unset STATAM_SWE_DIR / STATAM_OASST2 / CETRA_PACK_POSTING_MODE",
    )
    ap.add_argument(
        "--keep-worktrees",
        action="store_true",
        help="Keep isolated worktrees and target directories after run",
    )
    ap.add_argument(
        "--dry-run",
        action="store_true",
        help="Validate options and print execution plan without spawning builds or worktrees",
    )

    args = ap.parse_args(argv)
    if len(args.refs) < 2:
        ap.error("--refs requires at least 2 refs (<base> <head> ...)")
    if len(set(args.refs)) != len(args.refs):
        seen_refs: set[str] = set()
        dup_refs: list[str] = []
        for ref in args.refs:
            if ref in seen_refs and ref not in dup_refs:
                dup_refs.append(ref)
            seen_refs.add(ref)
        ap.error(f"--refs cannot contain duplicate entries: {', '.join(dup_refs)}")

    suites = _parse_csv(args.suites)
    if not suites:
        ap.error("--suites cannot be empty")
    unknown_suites = [s for s in suites if s not in SUPPORTED_SUITES]
    if unknown_suites:
        ap.error(
            f"unknown suite(s): {', '.join(unknown_suites)} "
            f"(supported: {', '.join(SUPPORTED_SUITES)})"
        )
    args.suite_list = suites

    formats = _parse_csv(args.formats)
    if not formats:
        ap.error("--formats cannot be empty")
    args.format_list = formats

    if args.regression_threshold < 0.0:
        ap.error("--regression-threshold must be non-negative")
    if args.size_threshold < 0.0:
        ap.error("--size-threshold must be non-negative")

    return args


def _print_dry_run(
    args: argparse.Namespace,
    *,
    abs_out: Path,
    main_repo: Path,
    env: Mapping[str, str],
) -> None:
    corpus_path = resolve_corpus_path(env, main_repo)
    plan = {
        "dry_run": True,
        "main_repo": str(main_repo),
        "out": str(abs_out),
        "refs": args.refs,
        "suites": args.suite_list,
        "formats": args.format_list,
        "scale": args.scale,
        "memory_max": args.memory_max,
        "regression_threshold": args.regression_threshold,
        "size_threshold": args.size_threshold,
        "fail_on_regression": args.fail_on_regression,
        "keep_env": args.keep_env,
        "keep_worktrees": args.keep_worktrees,
        "corpus": str(corpus_path),
        "worktrees": {
            ref: str(abs_out / "worktrees" / slugify_ref(idx, ref))
            for idx, ref in enumerate(args.refs)
        },
        "targets": {
            ref: str(abs_out / "targets" / slugify_ref(idx, ref))
            for idx, ref in enumerate(args.refs)
        },
    }
    print(json.dumps(plan, indent=2))


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    main_repo = find_repo_root()
    abs_out = Path(args.out).expanduser().resolve()

    if args.dry_run:
        _print_dry_run(args, abs_out=abs_out, main_repo=main_repo, env=os.environ)
        return 0

    try:
        corpus_path = validate_runtime_preconditions(
            args.suite_list,
            env=os.environ,
            main_repo=main_repo,
        )
    except RuntimeError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    use_systemd = args.memory_max.lower() != "none" and _systemd_scope_available()
    abs_out.mkdir(parents=True, exist_ok=True)

    commits: dict[str, str] = {}
    binaries: dict[str, dict[str, str]] = {}
    results: dict[str, dict[str, Any]] = {}
    created_worktrees: list[Path] = []
    created_targets: list[Path] = []
    created_tmp_dirs: list[Path] = []

    try:
        for idx, ref in enumerate(args.refs):
            slug = slugify_ref(idx, ref)
            worktree = abs_out / "worktrees" / slug
            target_dir = abs_out / "targets" / slug
            created_worktrees.append(worktree)
            created_targets.append(target_dir)
            created_tmp_dirs.extend(
                [
                    abs_out / "tmp" / f"{slug}-ingest",
                    abs_out / "tmp" / f"{slug}-trace",
                ]
            )

            commits[ref] = _create_worktree(main_repo, worktree, ref)
            binaries[ref] = {}
            results[ref] = {}

            for suite in args.suite_list:
                if suite in FORMAT_SUITES:
                    results[ref][suite] = _run_format_suite(
                        worktree,
                        suite=suite,
                        slug=slug,
                        target_dir=target_dir,
                        abs_out=abs_out,
                        formats=args.format_list,
                        scale=args.scale,
                        keep_env=args.keep_env,
                        memory_max=args.memory_max,
                        use_systemd=use_systemd,
                        base_env=os.environ,
                        binaries_out=binaries[ref],
                    )
                elif suite == "peak-mem":
                    results[ref][suite] = _run_peak_mem_suite(
                        worktree,
                        slug=slug,
                        target_dir=target_dir,
                        abs_out=abs_out,
                        formats=args.format_list,
                        scale=args.scale,
                        keep_env=args.keep_env,
                        memory_max=args.memory_max,
                        use_systemd=use_systemd,
                        base_env=os.environ,
                        binaries_out=binaries[ref],
                    )
                elif suite == "storage":
                    assert corpus_path is not None
                    results[ref][suite] = _run_storage_suite(
                        worktree,
                        slug=slug,
                        target_dir=target_dir,
                        abs_out=abs_out,
                        corpus_path=corpus_path,
                        scale=args.scale,
                        keep_env=args.keep_env,
                        memory_max=args.memory_max,
                        use_systemd=use_systemd,
                        base_env=os.environ,
                        binaries_out=binaries[ref],
                    )
                elif suite == "server-1m":
                    assert corpus_path is not None
                    results[ref][suite] = _run_server_1m_suite(
                        worktree,
                        slug=slug,
                        target_dir=target_dir,
                        abs_out=abs_out,
                        corpus_path=corpus_path,
                        scale=args.scale,
                        keep_env=args.keep_env,
                        memory_max=args.memory_max,
                        use_systemd=use_systemd,
                        base_env=os.environ,
                        binaries_out=binaries[ref],
                    )
    finally:
        if not args.keep_worktrees:
            for worktree in created_worktrees:
                _cleanup_worktree(main_repo, worktree)
            for target_dir in created_targets:
                shutil.rmtree(target_dir, ignore_errors=True)
            for tmp_dir in created_tmp_dirs:
                shutil.rmtree(tmp_dir, ignore_errors=True)

    warnings = check_duplicate_binaries(commits, binaries)
    for w in warnings:
        print(f"warning: {w}", file=sys.stderr)

    regressions = analyze_comparison(
        args.refs,
        results,
        regression_threshold=args.regression_threshold,
        size_threshold=args.size_threshold,
    )
    timestamp_utc = datetime.now(UTC).isoformat()

    payload = build_comparison_payload(
        timestamp_utc=timestamp_utc,
        refs=args.refs,
        suites=args.suite_list,
        binaries=binaries,
        warnings=warnings,
        results=results,
        regressions=regressions,
    )
    md = render_markdown(
        timestamp_utc=timestamp_utc,
        refs=args.refs,
        suites=args.suite_list,
        binaries=binaries,
        warnings=warnings,
        results=results,
        regressions=regressions,
        regression_threshold=args.regression_threshold,
        size_threshold=args.size_threshold,
    )
    _atomic_write(abs_out / "comparison.json", json.dumps(payload, indent=2) + "\n")
    _atomic_write(abs_out / "comparison.md", md)

    if args.fail_on_regression and regressions:
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
