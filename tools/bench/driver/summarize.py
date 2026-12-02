"""Aggregate raw benchmark runs into summary.json and homepage.json (00-brief.md § 7)."""

from __future__ import annotations

import json
import statistics
from pathlib import Path
from typing import Any


def _spread(values: list[float]) -> dict[str, float | int]:
    if not values:
        return {"runs": 0, "median": 0.0, "min": 0.0, "max": 0.0}
    return {
        "runs": len(values),
        "median": round(statistics.median(values), 2),
        "min": round(min(values), 2),
        "max": round(max(values), 2),
    }


def _mib(num_bytes: float) -> float:
    return num_bytes / (1024.0 * 1024.0)


def _extract_run_metrics(raw: dict[str, Any]) -> dict[str, float]:
    out: dict[str, float] = {}

    m1 = raw.get("m1_sustained_ingest")
    if isinstance(m1, dict) and "sustained_spans_per_sec" in m1:
        out["m1_sustained_spans_per_sec"] = float(m1["sustained_spans_per_sec"])

    m2 = raw.get("m2_visibility")
    if isinstance(m2, dict) and "p50_ms" in m2:
        out["m2_visibility_p50_ms"] = float(m2["p50_ms"])
        out["m2_visibility_p95_ms"] = float(m2.get("p95_ms", 0.0))

    m34 = raw.get("m3_m4_queries")
    if isinstance(m34, dict):
        if isinstance(m34.get("list_unfiltered"), dict):
            lu = m34["list_unfiltered"]
            out["m3_list_cold_ms"] = float(lu.get("cold_ms", 0.0))
            out["m3_list_warm_p50_ms"] = float(lu.get("warm_p50_ms", 0.0))
            out["m3_list_warm_p95_ms"] = float(lu.get("warm_p95_ms", 0.0))
        if isinstance(m34.get("list_filtered_chat"), dict):
            lf = m34["list_filtered_chat"]
            out["m3_filtered_warm_p50_ms"] = float(lf.get("warm_p50_ms", 0.0))
            out["m3_filtered_warm_p95_ms"] = float(lf.get("warm_p95_ms", 0.0))
        if isinstance(m34.get("trace_detail_30_spans"), dict):
            td = m34["trace_detail_30_spans"]
            out["m4_detail_30_p50_ms"] = float(td.get("p50_ms", 0.0))
            out["m4_detail_30_p95_ms"] = float(td.get("p95_ms", 0.0))

    m5 = raw.get("m5_memory")
    if isinstance(m5, dict):
        if "idle_rss_bytes" in m5:
            out["m5_idle_mib"] = _mib(float(m5["idle_rss_bytes"]))
        if "held_rss_median_bytes" in m5:
            out["m5_held_median_mib"] = _mib(float(m5["held_rss_median_bytes"]))
        if "held_rss_peak_bytes" in m5:
            out["m5_held_peak_mib"] = _mib(float(m5["held_rss_peak_bytes"]))
        if "post_settle_rss_bytes" in m5:
            out["m5_post_settle_mib"] = _mib(float(m5["post_settle_rss_bytes"]))

    m6 = raw.get("m6_disk")
    if isinstance(m6, dict):
        if "mib_per_million_spans" in m6:
            out["m6_disk_mib_per_1m_spans"] = float(m6["mib_per_million_spans"])
        if "settled_mib_per_million_spans" in m6:
            out["m6b_settled_disk_mib_per_1m_spans"] = float(m6["settled_mib_per_million_spans"])

    m7 = raw.get("m7_startup")
    if isinstance(m7, dict) and "total_startup_ms" in m7:
        out["m7_startup_ms"] = float(m7["total_startup_ms"])
        out["m7_ready_ms"] = float(m7.get("ready_ms", 0.0))

    fp = raw.get("footprint")
    if isinstance(fp, dict):
        if "services" in fp:
            out["m8_services"] = float(fp["services"])
        if "containers" in fp:
            out["m8_containers"] = float(fp["containers"])

    m10 = raw.get("m10_mixed")
    if isinstance(m10, dict) and isinstance(m10.get("runs"), list) and m10["runs"]:
        # Primary mixed run (first rate, e.g. 1000/s for cetra & langfuse, 50/s for phoenix).
        primary = m10["runs"][0]
        if isinstance(primary, dict):
            out["m10_mixed_rate_spans_per_sec"] = float(
                primary.get("target_rate_spans_per_sec", 0.0)
            )
            out["m10_list_p50_ms"] = float(primary.get("list_unfiltered", {}).get("p50_ms", 0.0))
            out["m10_list_p95_ms"] = float(primary.get("list_unfiltered", {}).get("p95_ms", 0.0))
            out["m10_detail_p50_ms"] = float(
                primary.get("trace_detail_30_spans", {}).get("p50_ms", 0.0)
            )
            out["m10_detail_p95_ms"] = float(
                primary.get("trace_detail_30_spans", {}).get("p95_ms", 0.0)
            )
            out["m10_vis_p50_ms"] = float(primary.get("visibility", {}).get("p50_ms", 0.0))
            out["m10_vis_p95_ms"] = float(primary.get("visibility", {}).get("p95_ms", 0.0))
        for entry in m10["runs"]:
            if not isinstance(entry, dict):
                continue
            rate_int = round(float(entry.get("target_rate_spans_per_sec", 0.0)))
            prefix = f"m10_r{rate_int}"
            out[f"{prefix}_list_p50_ms"] = float(
                entry.get("list_unfiltered", {}).get("p50_ms", 0.0)
            )
            out[f"{prefix}_list_p95_ms"] = float(
                entry.get("list_unfiltered", {}).get("p95_ms", 0.0)
            )
            out[f"{prefix}_detail_p50_ms"] = float(
                entry.get("trace_detail_30_spans", {}).get("p50_ms", 0.0)
            )
            out[f"{prefix}_detail_p95_ms"] = float(
                entry.get("trace_detail_30_spans", {}).get("p95_ms", 0.0)
            )
            out[f"{prefix}_vis_p50_ms"] = float(entry.get("visibility", {}).get("p50_ms", 0.0))

    m11 = raw.get("m11_analytics_search")
    if isinstance(m11, dict):
        ana = m11.get("analytics_by_model")
        if isinstance(ana, dict):
            out["m11_analytics_cold_ms"] = float(ana.get("cold_ms", 0.0))
            out["m11_analytics_warm_p50_ms"] = float(ana.get("warm_p50_ms", 0.0))
            out["m11_analytics_warm_p95_ms"] = float(ana.get("warm_p95_ms", 0.0))
        hit = m11.get("search_selective")
        if isinstance(hit, dict):
            out["m11_search_hit_cold_ms"] = float(hit.get("cold_ms", 0.0))
            out["m11_search_hit_warm_p50_ms"] = float(hit.get("warm_p50_ms", 0.0))
            out["m11_search_hit_warm_p95_ms"] = float(hit.get("warm_p95_ms", 0.0))
        miss = m11.get("search_miss_full_scan")
        if isinstance(miss, dict):
            out["m11_search_miss_cold_ms"] = float(miss.get("cold_ms", 0.0))
            out["m11_search_miss_warm_p50_ms"] = float(miss.get("warm_p50_ms", 0.0))
            out["m11_search_miss_warm_p95_ms"] = float(miss.get("warm_p95_ms", 0.0))

    return out


def summarize_directory(results_dir: Path, *, cetra_key: str = "cetra-docker") -> dict[str, Any]:
    """Read all raw run JSONs in `results_dir`, write summary.json & homepage.json."""
    by_tool: dict[str, list[dict[str, Any]]] = {}
    for path in sorted(results_dir.glob("*.json")):
        if path.name in {"run.json", "summary.json", "homepage.json"}:
            continue
        data = json.loads(path.read_text())
        tool = str(data.get("tool", ""))
        if not tool:
            continue
        by_tool.setdefault(tool, []).append(data)

    if not by_tool:
        raise RuntimeError(f"no raw tool result files found in {results_dir}")

    summary_tools: dict[str, dict[str, Any]] = {}
    machine_info: dict[str, Any] = {}
    versions: dict[str, Any] = {}

    for tool, runs in sorted(by_tool.items()):
        if not machine_info and isinstance(runs[0].get("machine"), dict):
            machine_info = runs[0]["machine"]
        versions[tool] = runs[0].get("version", {})
        extracted = [_extract_run_metrics(r) for r in runs]
        metric_names: list[str] = []
        seen: set[str] = set()
        for row in extracted:
            for k in row:
                if k not in seen:
                    seen.add(k)
                    metric_names.append(k)
        summary_tools[tool] = {
            name: _spread([row[name] for row in extracted if name in row]) for name in metric_names
        }
        summary_tools[tool]["footprint"] = runs[0].get("footprint", {})

    summary: dict[str, Any] = {
        "results_dir": str(results_dir),
        "machine": machine_info,
        "versions": versions,
        "tools": summary_tools,
    }
    (results_dir / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")

    # Build homepage.json (00-brief.md § 7.5).
    primary_cetra = cetra_key if cetra_key in summary_tools else "cetra"
    tab_specs = [
        ("ingest", "m1_sustained_spans_per_sec", "spans/s", "higher_is_better"),
        ("query_latency", "m4_detail_30_p50_ms", "ms", "lower_is_better"),
        ("trace_list_latency", "m3_list_warm_p50_ms", "ms", "lower_is_better"),
        ("memory", "m5_idle_mib", "MiB", "lower_is_better"),
        ("startup", "m7_startup_ms", "ms", "lower_is_better"),
        ("disk", "m6_disk_mib_per_1m_spans", "MiB / 1M spans", "lower_is_better"),
        ("settled_disk", "m6b_settled_disk_mib_per_1m_spans", "MiB / 1M spans", "lower_is_better"),
        ("mixed_detail_latency", "m10_detail_p50_ms", "ms", "lower_is_better"),
        ("analytics_latency", "m11_analytics_warm_p50_ms", "ms", "lower_is_better"),
        ("search_latency", "m11_search_hit_warm_p50_ms", "ms", "lower_is_better"),
    ]
    tabs: dict[str, dict[str, Any]] = {}
    ratios: list[dict[str, Any]] = []

    for tab_name, metric_key, unit, direction in tab_specs:
        entries: list[dict[str, Any]] = []
        for tool, metrics in summary_tools.items():
            stat = metrics.get(metric_key)
            if not isinstance(stat, dict) or int(stat.get("runs", 0)) == 0:
                continue
            val = float(stat["median"])
            entries.append({"tool": tool, "value": val, "unit": unit})
        if not entries:
            continue
        tabs[tab_name] = {"unit": unit, "direction": direction, "bars": entries}

        c_stat = summary_tools.get(primary_cetra, {}).get(metric_key)
        if isinstance(c_stat, dict) and int(c_stat.get("runs", 0)) > 0:
            c_val = float(c_stat["median"])
            for tool, metrics in summary_tools.items():
                if tool in {"cetra", "cetra-docker"}:
                    continue
                o_stat = metrics.get(metric_key)
                if not isinstance(o_stat, dict) or int(o_stat.get("runs", 0)) == 0:
                    continue
                o_val = float(o_stat["median"])
                if c_val <= 0 or o_val <= 0:
                    continue
                ratio = (c_val / o_val) if direction == "higher_is_better" else (o_val / c_val)
                if ratio > 1.0:
                    ratios.append(
                        {
                            "tab": tab_name,
                            "metric": metric_key,
                            "cetra_tool": primary_cetra,
                            "competitor": tool,
                            "ratio": round(ratio, 2),
                            "cetra_value": c_val,
                            "competitor_value": o_val,
                            "unit": unit,
                            "direction": direction,
                        }
                    )

    ratios.sort(key=lambda r: float(r["ratio"]), reverse=True)
    homepage: dict[str, Any] = {
        "machine": machine_info,
        "primary_cetra": primary_cetra,
        "tabs": tabs,
        "top_ratios": ratios[:3],
        "all_ratios": ratios,
    }
    (results_dir / "homepage.json").write_text(json.dumps(homepage, indent=2) + "\n")
    return {"summary": summary, "homepage": homepage}
