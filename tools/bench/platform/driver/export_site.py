#!/usr/bin/env python3
"""Export raw platform benchmark runs into validated website/src/marketing/data/benchmarks.json."""

from __future__ import annotations

import argparse
import copy
import json
import math
import os
import re
import statistics
import sys
import tempfile
from collections.abc import Callable
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from typing import Any, Literal

from adapters.registry import TOOL_REGISTRY, get_tool_spec

MIB = 1024 * 1024
DEFAULT_TIMEOUT_SECS = 120
DEFAULT_MANIFEST_PATH = Path(__file__).resolve().parent / "site_manifest.json"
_DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
_LOAD_METRIC_IDS = frozenset({"load-list", "load-detail", "load-visibility", "load-memory"})

SourceKind = Literal["truemax", "wow", "extended"]


@dataclass(frozen=True)
class MetricSpec:
    metric_id: str
    source: SourceKind
    decimals: int | None
    extract_value: Callable[[dict[str, Any]], float | None]
    extract_p95: Callable[[dict[str, Any]], float | None] | None = None
    extract_hits: Callable[[dict[str, Any]], int | None] | None = None
    has_min_max: bool = True
    is_search: bool = False
    search_key: str | None = None
    is_present: Callable[[dict[str, Any]], bool] | None = None


def _dig(obj: object, *keys: str | int) -> object:
    cur: object = obj
    for key in keys:
        if isinstance(key, int):
            if not isinstance(cur, list) or key >= len(cur):
                return None
            cur = cur[key]
        else:
            if not isinstance(cur, dict) or key not in cur:
                return None
            cur = cur[key]
    return cur


def _as_float(val: object) -> float | None:
    if isinstance(val, bool) or val is None:
        return None
    if isinstance(val, (int, float)):
        f = float(val)
        return f if math.isfinite(f) else None
    return None


def _as_int(val: object) -> int | None:
    if isinstance(val, bool) or val is None:
        return None
    if isinstance(val, int):
        return val
    if isinstance(val, float):
        return int(val)
    return None


def _endpoint_spec(metric_id: str, ep_key: str, *, with_hits: bool = False) -> MetricSpec:
    return MetricSpec(
        metric_id=metric_id,
        source="extended",
        decimals=2,
        extract_value=lambda r: _as_float(_dig(r, "endpoints", ep_key, "warm_p50_ms")),
        extract_hits=(lambda r: _as_int(_dig(r, "endpoints", ep_key, "items")))
        if with_hits
        else None,
        is_present=lambda r: isinstance(_dig(r, "endpoints", ep_key), dict),
    )


def _search_spec(metric_id: str, search_key: str) -> MetricSpec:
    return MetricSpec(
        metric_id=metric_id,
        source="extended",
        decimals=2,
        extract_value=lambda r: _as_float(_dig(r, "search_matrix", search_key, "warm_p50_ms")),
        extract_hits=lambda r: _as_int(_dig(r, "search_matrix", search_key, "items")),
        is_search=True,
        search_key=search_key,
        is_present=lambda r: isinstance(_dig(r, "search_matrix", search_key), dict),
    )


METRIC_SPECS: tuple[MetricSpec, ...] = (
    # truemax
    MetricSpec(
        metric_id="ingest-rate",
        source="truemax",
        decimals=1,
        extract_value=lambda r: _as_float(_dig(r, "m1_sustained_ingest", "achieved_spans_per_sec")),
        is_present=lambda r: isinstance(_dig(r, "m1_sustained_ingest"), dict),
    ),
    MetricSpec(
        metric_id="visibility-lag",
        source="truemax",
        decimals=1,
        extract_value=lambda r: _as_float(_dig(r, "m2_visibility", "p50_ms")),
        extract_p95=lambda r: _as_float(_dig(r, "m2_visibility", "p95_ms")),
        is_present=lambda r: isinstance(_dig(r, "m2_visibility"), dict),
    ),
    MetricSpec(
        metric_id="post-hold-visibility",
        source="truemax",
        decimals=1,
        extract_value=lambda r: _as_float(_dig(r, "m1_sustained_ingest", "visibility_ms")),
        is_present=lambda r: (
            isinstance((m1 := _dig(r, "m1_sustained_ingest")), dict) and "visibility_ms" in m1
        ),
    ),
    MetricSpec(
        metric_id="idle-memory",
        source="truemax",
        decimals=1,
        extract_value=lambda r: (
            v / MIB
            if (v := _as_float(_dig(r, "m5_memory", "idle_rss_bytes"))) is not None
            else None
        ),
        is_present=lambda r: _dig(r, "m5_memory", "idle_rss_bytes") is not None,
    ),
    MetricSpec(
        metric_id="cold-start",
        source="truemax",
        decimals=2,
        extract_value=lambda r: (
            v / 1000.0
            if (v := _as_float(_dig(r, "m7_startup", "total_startup_ms"))) is not None
            else None
        ),
        is_present=lambda r: _dig(r, "m7_startup", "total_startup_ms") is not None,
    ),
    MetricSpec(
        metric_id="services",
        source="truemax",
        decimals=None,
        extract_value=lambda r: _as_float(_dig(r, "footprint", "services")),
        has_min_max=False,
        is_present=lambda r: _dig(r, "footprint", "services") is not None,
    ),
    # wow
    MetricSpec(
        metric_id="trace-list",
        source="wow",
        decimals=1,
        extract_value=lambda r: _as_float(
            _dig(r, "m3_m4_queries", "list_unfiltered", "warm_p50_ms")
        ),
        extract_p95=lambda r: _as_float(_dig(r, "m3_m4_queries", "list_unfiltered", "warm_p95_ms")),
        is_present=lambda r: isinstance(_dig(r, "m3_m4_queries", "list_unfiltered"), dict),
    ),
    MetricSpec(
        metric_id="trace-list-filtered",
        source="wow",
        decimals=1,
        extract_value=lambda r: _as_float(
            _dig(r, "m3_m4_queries", "list_filtered_chat", "warm_p50_ms")
        ),
        extract_p95=lambda r: _as_float(
            _dig(r, "m3_m4_queries", "list_filtered_chat", "warm_p95_ms")
        ),
        is_present=lambda r: isinstance(_dig(r, "m3_m4_queries", "list_filtered_chat"), dict),
    ),
    MetricSpec(
        metric_id="trace-detail",
        source="wow",
        decimals=1,
        extract_value=lambda r: _as_float(
            _dig(r, "m3_m4_queries", "trace_detail_30_spans", "p50_ms")
        ),
        extract_p95=lambda r: _as_float(
            _dig(r, "m3_m4_queries", "trace_detail_30_spans", "p95_ms")
        ),
        is_present=lambda r: isinstance(_dig(r, "m3_m4_queries", "trace_detail_30_spans"), dict),
    ),
    MetricSpec(
        metric_id="load-list",
        source="wow",
        decimals=1,
        extract_value=lambda r: _as_float(
            _dig(r, "m10_mixed", "runs", 0, "list_unfiltered", "p50_ms")
        ),
        extract_p95=lambda r: _as_float(
            _dig(r, "m10_mixed", "runs", 0, "list_unfiltered", "p95_ms")
        ),
        is_present=lambda r: isinstance(_dig(r, "m10_mixed", "runs", 0, "list_unfiltered"), dict),
    ),
    MetricSpec(
        metric_id="load-detail",
        source="wow",
        decimals=1,
        extract_value=lambda r: _as_float(
            _dig(r, "m10_mixed", "runs", 0, "trace_detail_30_spans", "p50_ms")
        ),
        extract_p95=lambda r: _as_float(
            _dig(r, "m10_mixed", "runs", 0, "trace_detail_30_spans", "p95_ms")
        ),
        is_present=lambda r: isinstance(
            _dig(r, "m10_mixed", "runs", 0, "trace_detail_30_spans"), dict
        ),
    ),
    MetricSpec(
        metric_id="load-visibility",
        source="wow",
        decimals=1,
        extract_value=lambda r: _as_float(_dig(r, "m10_mixed", "runs", 0, "visibility", "p50_ms")),
        extract_p95=lambda r: _as_float(_dig(r, "m10_mixed", "runs", 0, "visibility", "p95_ms")),
        is_present=lambda r: isinstance(_dig(r, "m10_mixed", "runs", 0, "visibility"), dict),
    ),
    MetricSpec(
        metric_id="load-memory",
        source="wow",
        decimals=1,
        extract_value=lambda r: (
            v / MIB
            if (v := _as_float(_dig(r, "m10_mixed", "runs", 0, "rss_median_bytes"))) is not None
            else None
        ),
        is_present=lambda r: _dig(r, "m10_mixed", "runs", 0, "rss_median_bytes") is not None,
    ),
    MetricSpec(
        metric_id="settled-memory",
        source="wow",
        decimals=1,
        extract_value=lambda r: (
            v / MIB
            if (v := _as_float(_dig(r, "m5_memory", "post_settle_rss_bytes"))) is not None
            else None
        ),
        is_present=lambda r: _dig(r, "m5_memory", "post_settle_rss_bytes") is not None,
    ),
    MetricSpec(
        metric_id="disk",
        source="wow",
        decimals=2,
        extract_value=lambda r: _as_float(_dig(r, "m6_disk", "settled_mib_per_million_spans")),
        has_min_max=False,
        is_present=lambda r: _dig(r, "m6_disk", "settled_mib_per_million_spans") is not None,
    ),
    # extended
    _endpoint_spec("filter-errors", "filter_errors", with_hits=True),
    _endpoint_spec("filter-model", "filter_model", with_hits=True),
    _endpoint_spec("filter-slow", "filter_high_latency_2s", with_hits=True),
    _endpoint_spec("filter-user", "filter_user_u42", with_hits=True),
    MetricSpec(
        metric_id="pagination",
        source="extended",
        decimals=2,
        extract_value=lambda r: _as_float(_dig(r, "endpoints", "deep_pagination_10p", "total_ms")),
        is_present=lambda r: isinstance(_dig(r, "endpoints", "deep_pagination_10p"), dict),
    ),
    _endpoint_spec("dashboard-timeseries", "dashboard_timeseries_1h"),
    _endpoint_spec("dashboard-by-model", "dashboard_by_model"),
    MetricSpec(
        metric_id="concurrent-throughput",
        source="extended",
        decimals=2,
        extract_value=lambda r: _as_float(_dig(r, "concurrency", "rps")),
        is_present=lambda r: _dig(r, "concurrency", "rps") is not None,
    ),
    MetricSpec(
        metric_id="concurrent-memory",
        source="extended",
        decimals=1,
        extract_value=lambda r: _as_float(_dig(r, "concurrency", "peak_rss_mib")),
        is_present=lambda r: _dig(r, "concurrency", "peak_rss_mib") is not None,
    ),
    _search_spec("search-rare", "selective_ascii"),
    _search_spec("search-python", "common_python"),
    _search_spec("search-error", "common_error"),
    _search_spec("search-phrase", "multiword_phrase"),
    _search_spec("search-long", "long_phrase_75b"),
    _search_spec("search-short", "short_2char"),
    _search_spec("search-spanish", "accented_es"),
    _search_spec("search-russian", "cyrillic_ru"),
    _search_spec("search-chinese", "cjk_zh"),
    _search_spec("search-miss", "miss_ascii"),
    _search_spec("search-miss-chinese", "miss_cjk"),
    _search_spec("search-miss-long", "miss_long_84b"),
    MetricSpec(
        metric_id="restore",
        source="extended",
        decimals=2,
        extract_value=lambda r: _as_float(_dig(r, "restore_secs")),
        is_present=lambda r: r.get("restore_secs") is not None,
    ),
)

_SPECS_BY_ID: dict[str, MetricSpec] = {s.metric_id: s for s in METRIC_SPECS}


def _load_runs_by_tool(directory: Path, pattern: str) -> dict[str, list[dict[str, Any]]]:
    if not directory.is_dir():
        raise FileNotFoundError(f"results directory not found: {directory}")
    grouped: dict[str, list[dict[str, Any]]] = {}
    for path in sorted(directory.glob(pattern)):
        if path.name.startswith("summary"):
            continue
        raw = json.loads(path.read_text(encoding="utf-8"))
        if not isinstance(raw, dict):
            continue
        tool = raw.get("tool")
        if not isinstance(tool, str) or not tool:
            continue
        grouped.setdefault(tool, []).append(raw)
    return grouped


def _load_extended_runs(directory: Path) -> dict[str, list[dict[str, Any]]]:
    grouped = _load_runs_by_tool(directory, "*-ext-run*.json")
    for path in sorted(directory.glob("results-*.json")):
        raw = json.loads(path.read_text(encoding="utf-8"))
        if not isinstance(raw, dict):
            continue
        tool = raw.get("tool")
        if not isinstance(tool, str) or not tool:
            continue
        if tool not in grouped:
            grouped[tool] = [raw]
    return grouped


def _is_search_timeout_entry(entry: dict[str, Any]) -> bool:
    status: int | str | None = entry.get("status")
    return entry.get("warm_p50_ms") is None or status == "timeout"


def _search_timeout_secs(tool: str) -> int:
    if tool in TOOL_REGISTRY:
        return round(get_tool_spec(tool).extended_search_timeout_secs)
    return DEFAULT_TIMEOUT_SECS


def _parse_version_overrides(raw: list[str]) -> dict[str, str]:
    """Parse `--version tool=version` entries; raise ValueError on bad format or empty parts."""
    overrides: dict[str, str] = {}
    for item in raw:
        if "=" not in item:
            raise ValueError(f"version override must be tool=version (got {item!r})")
        tool, ver = item.split("=", 1)
        tool_id = tool.strip()
        version = ver.strip()
        if not tool_id or not version:
            raise ValueError(
                f"version override must have non-empty tool and version (got {item!r})"
            )
        overrides[tool_id] = version
    return overrides


def _load_manifest(manifest_path: Path | None) -> dict[str, Any]:
    path = manifest_path if manifest_path is not None else DEFAULT_MANIFEST_PATH
    if not path.is_file():
        if manifest_path is not None:
            raise FileNotFoundError(f"manifest not found: {manifest_path}")
        return {}
    raw = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError("manifest JSON must be an object")
    return raw


def _aggregate_metric_for_tool(
    spec: MetricSpec,
    tool: str,
    runs: list[dict[str, Any]],
    existing: dict[str, Any] | None,
) -> dict[str, Any] | None:
    present_runs = [r for r in runs if spec.is_present is None or spec.is_present(r)]
    if not present_runs:
        return None

    if spec.is_search and spec.search_key is not None:
        entries: list[dict[str, Any]] = []
        for r in present_runs:
            sm = _dig(r, "search_matrix", spec.search_key)
            if isinstance(sm, dict):
                entries.append(sm)
        if tool == "cetra" and any(_is_search_timeout_entry(e) for e in entries):
            raise ValueError(f"{spec.metric_id}: cetra cannot time out")
        if entries and all(_is_search_timeout_entry(e) for e in entries):
            return {"timeoutSecs": _search_timeout_secs(tool)}
        valid_runs = [
            r
            for r in present_runs
            if isinstance((sm := _dig(r, "search_matrix", spec.search_key)), dict)
            and not _is_search_timeout_entry(sm)
        ]
    else:
        valid_runs = present_runs

    vals: list[float] = []
    p95s: list[float] = []
    hits_list: list[int] = []
    for r in valid_runs:
        v = spec.extract_value(r)
        if v is not None:
            vals.append(v)
        if spec.extract_p95 is not None:
            p95_v = spec.extract_p95(r)
            if p95_v is not None:
                p95s.append(p95_v)
        if spec.extract_hits is not None:
            h_v = spec.extract_hits(r)
            if h_v is not None:
                hits_list.append(h_v)

    if not vals:
        raise ValueError(f"{spec.metric_id}.{tool}: no valid numeric samples")

    med = statistics.median(vals)
    value: int | float = round(med) if spec.decimals is None else round(med, spec.decimals)

    if value <= 0:
        raise ValueError(f"{spec.metric_id}.{tool}: value must be above 0 (got {value})")

    out: dict[str, Any] = {"value": value}

    if spec.has_min_max and spec.decimals is not None:
        min_val = round(min(vals), spec.decimals)
        max_val = round(max(vals), spec.decimals)
        if min_val <= 0 or not (min_val <= value <= max_val):
            raise ValueError(
                f"{spec.metric_id}.{tool}: min ({min_val}) and max ({max_val}) "
                f"must bound value ({value}) above 0"
            )
        out["min"] = min_val
        out["max"] = max_val

    derived_note: str | None = None
    if spec.metric_id in _LOAD_METRIC_IDS:
        if existing is not None and isinstance(existing.get("note"), str):
            derived_note = existing["note"]
        else:
            target_rates = [
                tr
                for r in valid_runs
                if (tr := _as_float(_dig(r, "m10_mixed", "runs", 0, "target_rate_spans_per_sec")))
                is not None
                and tr > 0
            ]
            if target_rates:
                med_rate = statistics.median(target_rates)
                if med_rate < 1000.0:
                    derived_note = f"at {round(med_rate):,} spans/s"

    has_note = (existing is not None and "note" in existing) or derived_note is not None
    if spec.extract_p95 is not None and spec.decimals is not None and p95s and not has_note:
        p95_val = round(statistics.median(p95s), spec.decimals)
        if p95_val < value:
            raise ValueError(
                f"{spec.metric_id}.{tool}: p95 ({p95_val}) must be at least value ({value})"
            )
        out["p95"] = p95_val

    if spec.extract_hits is not None and hits_list:
        out["hits"] = round(statistics.median(hits_list))

    if spec.metric_id == "visibility-lag":
        bg_rates = [
            br
            for r in valid_runs
            if (br := _as_float(_dig(r, "m2_visibility", "bg_rate_spans_per_sec"))) is not None
            and br > 0
        ]
        if bg_rates:
            out["context"] = f"at {round(statistics.median(bg_rates)):,}/s"
        elif existing is not None and "context" in existing:
            out["context"] = existing["context"]
    elif existing is not None and "context" in existing:
        out["context"] = existing["context"]

    if derived_note is not None:
        out["note"] = derived_note
    elif existing is not None and "note" in existing:
        out["note"] = existing["note"]

    return out


def _translate_sweep_point(tool: str, pt: dict[str, Any]) -> dict[str, Any]:
    rate_raw = pt.get("target_rate")
    if isinstance(rate_raw, bool) or not isinstance(rate_raw, (int, float)):
        raise ValueError(f"visibilitySweep.series.{tool}: missing numeric target_rate")
    rate: int | float = int(rate_raw) if isinstance(rate_raw, int) else float(rate_raw)

    achieved_raw = _as_float(pt.get("achieved_spans_per_sec"))
    if achieved_raw is None or achieved_raw < 0:
        raise ValueError(f"visibilitySweep.series.{tool}@{rate}: invalid achieved_spans_per_sec")
    achieved = round(achieved_raw, 1)

    errors_raw = _as_int(pt.get("errors"))
    if errors_raw is None or errors_raw < 0:
        raise ValueError(f"visibilitySweep.series.{tool}@{rate}: invalid errors count")

    vis_ms = _as_float(pt.get("visibility_ms"))
    vis_source = pt.get("visibility_source")
    if vis_ms is None or vis_source == "tail_probe_rejected":
        if tool == "cetra":
            raise ValueError(f"visibilitySweep.series.cetra@{rate}: cetra cannot be rejected")
        return {
            "rate": rate,
            "achieved": achieved,
            "rejected": True,
            "errors": errors_raw,
        }

    ms_val = round(vis_ms, 1)
    if ms_val <= 0:
        raise ValueError(f"visibilitySweep.series.{tool}@{rate}: ms must be above 0 (got {ms_val})")
    return {
        "rate": rate,
        "achieved": achieved,
        "ms": ms_val,
        "errors": errors_raw,
    }


def _parse_sweep_file(
    sweep_path: Path, allowed_products: set[str]
) -> tuple[dict[str, Any], dict[str, list[dict[str, Any]]]]:
    if not sweep_path.is_file():
        raise FileNotFoundError(f"sweep JSON not found: {sweep_path}")
    sweep_raw = json.loads(sweep_path.read_text(encoding="utf-8"))
    if not isinstance(sweep_raw, dict):
        raise ValueError("sweep JSON must be an object")

    tools_points: dict[str, list[dict[str, Any]]]
    if isinstance(sweep_raw.get("tools"), dict):
        tools_points = {str(t): list(pts) for t, pts in sweep_raw["tools"].items()}
    elif isinstance(sweep_raw.get("tool"), str) and isinstance(sweep_raw.get("points"), list):
        tools_points = {str(sweep_raw["tool"]): list(sweep_raw["points"])}
    else:
        raise ValueError("sweep JSON must contain either 'tools' or ('tool', 'points')")

    for tool in tools_points:
        if tool not in allowed_products:
            raise ValueError(f"unknown visibilitySweep tool: {tool}")

    return sweep_raw, tools_points


def _apply_visibility_sweep(
    data: dict[str, Any], sweep_path: Path, allowed_products: set[str]
) -> None:
    sweep_raw, tools_points = _parse_sweep_file(sweep_path, allowed_products)

    sw = data.get("visibilitySweep")
    if not isinstance(sw, dict):
        raise ValueError("template missing visibilitySweep")
    series = sw.get("series")
    if not isinstance(series, dict):
        raise ValueError("template missing visibilitySweep.series")

    for tool in tools_points:
        if tool not in allowed_products:
            raise ValueError(f"unknown visibilitySweep tool: {tool}")

    if "hold_secs" in sweep_raw and sweep_raw["hold_secs"] is not None:
        hold_secs = _as_int(sweep_raw["hold_secs"])
        if hold_secs is None or hold_secs < 1:
            raise ValueError("visibilitySweep.holdSecs must be a positive integer")
        sw["holdSecs"] = hold_secs

    template_rates = list(sw.get("rates", []))
    translated_by_tool: dict[str, list[dict[str, Any]]] = {}
    rates_by_tool: dict[str, list[int | float]] = {}

    for tool, raw_points in tools_points.items():
        translated = [_translate_sweep_point(tool, pt) for pt in raw_points]
        translated_by_tool[tool] = translated
        rates_by_tool[tool] = [pt["rate"] for pt in translated]

    all_match_template = all(r == template_rates for r in rates_by_tool.values())
    if not all_match_template:
        series_tools = set(series.keys())
        unique_rate_lists = {tuple(r) for r in rates_by_tool.values()}
        if not series_tools.issubset(tools_points.keys()) or len(unique_rate_lists) != 1:
            raise ValueError(
                "visibilitySweep point rates must match template rates unless all tools "
                "in visibilitySweep.series are supplied with a uniform rate list"
            )
        new_rates = list(next(iter(unique_rate_lists)))
        if len(new_rates) < 2 or any(
            r <= 0 or (i > 0 and r <= new_rates[i - 1]) for i, r in enumerate(new_rates)
        ):
            raise ValueError("visibilitySweep.rates must be a strictly increasing list of rates")
        if sw.get("defaultRate") not in new_rates:
            raise ValueError("visibilitySweep.defaultRate must be one of visibilitySweep.rates")
        sw["rates"] = new_rates

    for tool, translated in translated_by_tool.items():
        series[tool] = translated


def _derive_disk_breakdown(runs: list[dict[str, Any]]) -> list[dict[str, Any]]:
    by_component: dict[str, list[float]] = {}
    for run in runs:
        bd = _dig(run, "m6_disk", "settled_breakdown_bytes")
        if not isinstance(bd, dict):
            continue
        for key, raw_val in bd.items():
            if not isinstance(key, str) or key == "total" or not key.strip():
                continue
            val = _as_float(raw_val)
            if val is None or val < 0:
                continue
            by_component.setdefault(key, []).append(val)
    scored = [
        (round(statistics.median(vals) / MIB, 1), label)
        for label, vals in by_component.items()
        if vals
    ]
    scored.sort(key=lambda pair: (-pair[0], pair[1]))
    return [{"label": label, "mib": mib} for mib, label in scored]


def _format_probe_rates(rates: list[int]) -> str:
    formatted = [f"{r:,}" for r in rates]
    if len(formatted) == 1:
        return f"{formatted[0]} spans/s"
    if len(formatted) == 2:
        return f"{formatted[0]} and {formatted[1]} spans/s"
    return f"{', '.join(formatted[:-1])}, and {formatted[-1]} spans/s"


def _format_probe_outcome(trial: dict[str, Any]) -> str:
    errors = _as_int(trial.get("errors")) or 0
    ach = _as_float(trial.get("achieved_spans_per_sec")) or 0.0
    vis_ms = _as_float(trial.get("visibility_ms"))
    if errors > 0 and vis_ms is None:
        return f"{errors:,} errors and visibility timed out (achieved {ach:.1f}/s)"
    if errors > 0:
        return f"{errors:,} errors (achieved {ach:.1f}/s)"
    if vis_ms is None:
        return f"visibility timed out (achieved {ach:.1f}/s)"
    return f"achieved {ach:.1f}/s (below target)"


def _derive_failed_probe_entry(
    tool: str,
    product_name: str,
    probe_path: Path,
    truemax_runs: list[dict[str, Any]],
    ingest_values: dict[str, Any],
) -> dict[str, str] | None:
    if not probe_path.is_file():
        return None
    raw = json.loads(probe_path.read_text(encoding="utf-8"))
    if not isinstance(raw, list) or not raw:
        return None
    trials = [t for t in raw if isinstance(t, dict) and _as_float(t.get("target_rate")) is not None]
    if not trials:
        return None

    target_rates = [
        tr
        for r in truemax_runs
        if (tr := _as_float(_dig(r, "m1_sustained_ingest", "target_rate_spans_per_sec")))
        is not None
        and tr > 0
    ]
    win_rate: float | None = statistics.median(target_rates) if target_rates else None
    if win_rate is None:
        win_rate = _as_float(_dig(ingest_values, tool, "value"))
    if win_rate is None:
        return None

    unique_rates = sorted(
        {round(r) for t in trials if (r := _as_float(t.get("target_rate"))) is not None}
    )
    lowest_trial = min(
        trials,
        key=lambda t: float(_as_float(t.get("target_rate")) or 0.0),
    )

    return {
        "product": product_name,
        "target": f"{round(win_rate):,} spans/s",
        "probe": _format_probe_rates(unique_rates),
        "outcome": _format_probe_outcome(lowest_trial),
    }


def _write_json_atomic(out_path: Path, data: dict[str, Any]) -> None:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(
        dir=out_path.parent,
        prefix=f".{out_path.name}.",
        suffix=".tmp",
    )
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(json.dumps(data, indent=2, ensure_ascii=False) + "\n")
        os.replace(tmp_path, out_path)
    except Exception:
        tmp_path.unlink(missing_ok=True)
        raise


def export_benchmarks_json(
    *,
    template_path: Path,
    truemax_dir: Path | None = None,
    wow_dir: Path | None = None,
    extended_dir: Path | None = None,
    sweep_paths: list[Path] | None = None,
    out_path: Path,
    manifest_path: Path | None = None,
    date: str | None = None,
    version_overrides: dict[str, str] | None = None,
) -> dict[str, Any]:
    if not template_path.is_file():
        raise FileNotFoundError(f"template not found: {template_path}")

    data: dict[str, Any] = copy.deepcopy(json.loads(template_path.read_text(encoding="utf-8")))

    if (
        truemax_dir is None
        and wow_dir is None
        and extended_dir is None
        and not sweep_paths
        and date is None
        and not version_overrides
    ):
        _write_json_atomic(out_path, data)
        return data

    manifest = _load_manifest(manifest_path)
    manifest_products_raw = manifest.get("products", [])
    manifest_products: dict[str, dict[str, Any]] = {}
    manifest_order: dict[str, int] = {}
    if isinstance(manifest_products_raw, list):
        for idx, item in enumerate(manifest_products_raw):
            if isinstance(item, dict) and isinstance(item.get("id"), str):
                pid = item["id"]
                manifest_products[pid] = item
                manifest_order[pid] = idx

    known_products: set[str] = {
        p["id"]
        for p in data.get("products", [])
        if isinstance(p, dict) and isinstance(p.get("id"), str)
    }
    allowed_products = known_products | set(manifest_products.keys())

    sweep_tools: set[str] = set()
    for sweep_path in sweep_paths or ():
        _, tools_points = _parse_sweep_file(sweep_path, allowed_products)
        sweep_tools.update(tools_points.keys())

    runs_by_source: dict[SourceKind, dict[str, list[dict[str, Any]]]] = {}
    if truemax_dir is not None:
        runs_by_source["truemax"] = {
            t: runs
            for t, runs in _load_runs_by_tool(truemax_dir, "*-run*.json").items()
            if t in allowed_products
        }
    if wow_dir is not None:
        runs_by_source["wow"] = {
            t: runs
            for t, runs in _load_runs_by_tool(wow_dir, "*-wow-*.json").items()
            if t in allowed_products
        }
    if extended_dir is not None:
        runs_by_source["extended"] = {
            t: runs
            for t, runs in _load_extended_runs(extended_dir).items()
            if t in allowed_products
        }

    # 1. Discover tools across runs and sweeps
    discovered_tools: set[str] = set(sweep_tools)
    for source_runs in runs_by_source.values():
        discovered_tools.update(source_runs.keys())

    # 2. Upsert newly discovered manifest products and sort canonically
    products_list = data.setdefault("products", [])
    upserted = False
    for tid in sorted(discovered_tools):
        if tid in manifest_products and tid not in known_products:
            m = manifest_products[tid]
            products_list.append(
                {
                    "id": tid,
                    "name": m["name"],
                    "version": m["defaultVersion"],
                    "setup": m["setup"],
                    "color": m["color"],
                }
            )
            known_products.add(tid)
            upserted = True

    if upserted:
        for prod in products_list:
            if (
                isinstance(prod, dict)
                and isinstance(prod.get("id"), str)
                and "color" not in prod
                and prod["id"] in manifest_products
                and isinstance(manifest_products[prod["id"]].get("color"), str)
            ):
                prod["color"] = manifest_products[prod["id"]]["color"]
        products_list.sort(
            key=lambda p: manifest_order.get(
                p.get("id", "") if isinstance(p, dict) else "",
                len(manifest_order),
            )
        )

    # 3. Apply date and version_overrides after upsert
    if date is not None:
        if not _DATE_RE.match(date):
            raise ValueError(f"date must be YYYY-MM-DD (got {date!r})")
        datetime.strptime(date, "%Y-%m-%d")
        data["date"] = date

    for tid, ver in (version_overrides or {}).items():
        if not ver.strip():
            raise ValueError("version must be non-empty")
        target_prod = next(
            (p for p in products_list if isinstance(p, dict) and p.get("id") == tid),
            None,
        )
        if target_prod is None:
            raise ValueError(f"unknown product in version_overrides: {tid}")
        target_prod["version"] = ver

    # 4. Update manifest-derived top-level fields when new products were upserted
    if upserted:
        if isinstance(manifest.get("reproduce"), str):
            data["reproduce"] = manifest["reproduce"]
        if isinstance(manifest.get("exclusions"), list):
            data["exclusions"] = copy.deepcopy(manifest["exclusions"])
        featured_raw = manifest.get("featuredProducts")
        if isinstance(featured_raw, list) and all(
            isinstance(fid, str) and fid in known_products for fid in featured_raw
        ):
            data["featuredProducts"] = list(featured_raw)

    # 5. Aggregate metrics, apply sweeps, and derive diskBreakdown & failedProbes
    for result in data.get("results", []):
        if not isinstance(result, dict):
            continue
        metric_id = result.get("id")
        if not isinstance(metric_id, str) or metric_id not in _SPECS_BY_ID:
            continue
        spec = _SPECS_BY_ID[metric_id]
        spec_runs = runs_by_source.get(spec.source)
        if not spec_runs:
            continue
        values = result.setdefault("values", {})
        for tool, runs in spec_runs.items():
            existing = values.get(tool)
            updated = _aggregate_metric_for_tool(
                spec, tool, runs, existing if isinstance(existing, dict) else None
            )
            if updated is not None:
                values[tool] = updated

    for sweep_path in sweep_paths or ():
        _apply_visibility_sweep(data, sweep_path, allowed_products)

    for tool, runs in runs_by_source.get("wow", {}).items():
        items = _derive_disk_breakdown(runs)
        if items:
            disk_breakdown = data.setdefault("diskBreakdown", {})
            if isinstance(disk_breakdown, dict):
                disk_breakdown[tool] = items

    if truemax_dir is not None:
        ingest_result = next(
            (
                r
                for r in data.get("results", [])
                if isinstance(r, dict) and r.get("id") == "ingest-rate"
            ),
            None,
        )
        ingest_values = (
            ingest_result.get("values", {})
            if isinstance(ingest_result, dict) and isinstance(ingest_result.get("values"), dict)
            else {}
        )
        truemax_runs_map = runs_by_source.get("truemax", {})
        for prod in products_list:
            if not isinstance(prod, dict):
                continue
            prod_id = prod.get("id")
            name = prod.get("name")
            if not isinstance(prod_id, str) or not isinstance(name, str):
                continue
            probe_path = truemax_dir / "probes" / f"{prod_id}-failed-600s.json"
            entry = _derive_failed_probe_entry(
                prod_id,
                name,
                probe_path,
                truemax_runs_map.get(prod_id, []),
                ingest_values,
            )
            if entry is not None:
                failed_list = data.setdefault("failedProbes", [])
                if isinstance(failed_list, list):
                    existing_idx = next(
                        (
                            i
                            for i, item in enumerate(failed_list)
                            if isinstance(item, dict) and item.get("product") == name
                        ),
                        None,
                    )
                    if existing_idx is not None:
                        failed_list[existing_idx] = entry
                    else:
                        failed_list.append(entry)

    # 6. Write atomically
    _write_json_atomic(out_path, data)
    return data


def _parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    ap = argparse.ArgumentParser(
        description="Export platform benchmark runs into website benchmarks.json."
    )
    ap.add_argument(
        "--template", type=Path, required=True, help="Existing benchmarks.json template"
    )
    ap.add_argument("--out", type=Path, required=True, help="Output JSON path")
    ap.add_argument("--truemax-dir", type=Path, default=None, help="Suite 1 raw runs directory")
    ap.add_argument("--wow-dir", type=Path, default=None, help="Suite 2 wow raw runs directory")
    ap.add_argument(
        "--extended-dir", type=Path, default=None, help="Suite 3 extended raw runs directory"
    )
    ap.add_argument(
        "--sweep-json",
        type=Path,
        action="append",
        default=[],
        help="Visibility sweep summary.json or sweep-<tool>.json (repeatable)",
    )
    ap.add_argument(
        "--manifest",
        type=Path,
        default=None,
        help="Product manifest JSON (defaults to site_manifest.json alongside this script)",
    )
    ap.add_argument("--date", default=None, help="Override top-level date (YYYY-MM-DD)")
    ap.add_argument(
        "--version",
        action="append",
        default=[],
        help="Override product version as tool=version (repeatable)",
    )
    return ap.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = _parse_args(argv)
    version_overrides = _parse_version_overrides(args.version) if args.version else None
    export_benchmarks_json(
        template_path=args.template,
        truemax_dir=args.truemax_dir,
        wow_dir=args.wow_dir,
        extended_dir=args.extended_dir,
        sweep_paths=args.sweep_json or None,
        out_path=args.out,
        manifest_path=args.manifest,
        date=args.date,
        version_overrides=version_overrides,
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
