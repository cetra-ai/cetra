use std::fmt::Write;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::real_s3::{RealS3Mode, async_reader_mode, s3_only_mode, sim_s3_header_summary};

#[derive(Debug, Clone)]
pub struct WriteBenchRow {
    pub workload: String,
    pub format: String,
    pub raw_bytes: u64,
    pub stored_bytes: u64,
    pub write_ms: f64,
    pub write_mib_s: f64,
}

#[derive(Debug, Clone)]
pub struct QueryBenchRow {
    pub workload: String,
    pub query: String,
    pub format: String,
    pub rows_matched: usize,
    pub local_ms: f64,
    pub local_p95_ms: f64,
    pub s3_ms: f64,
    pub s3_gets: u64,
    pub s3_bytes: u64,
    pub cold_open_gets: Option<u64>,
    pub cold_open_tail_bytes: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct GateCheck {
    pub id: u8,
    pub name: &'static str,
    pub passed: bool,
    pub detail: String,
}

pub fn format_kib(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / 1024.0)
}

#[allow(clippy::too_many_arguments)]
pub fn render_markdown_report(
    scale: &str,
    machine_info: &str,
    statam_write_threads: usize,
    statam_read_threads: usize,
    enabled_formats: &[&str],
    write_rows: &[WriteBenchRow],
    query_rows: &[QueryBenchRow],
    gates: &[GateCheck],
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n# Statam 7-Format Benchmark Report (`scale={scale}`)"
    );
    let _ = writeln!(out, "\n- **Host:** {machine_info}");
    let _ = writeln!(out, "- **Statam Write Threads:** `{statam_write_threads}`");
    let _ = writeln!(out, "- **Statam Read Threads:** `{statam_read_threads}`");
    let _ = writeln!(
        out,
        "- **Statam Pack Posting Mode:** `{}`",
        cetra_format::PackPostingGranularity::env_mode_label()
    );
    if crate::real_s3::async_reader_mode() {
        let _ = writeln!(
            out,
            "- **Cetra Async Reader:** `true` (`CETRA_ASYNC_READER=1`)"
        );
    }
    let _ = writeln!(out, "- **Formats:** `{}`", enabled_formats.join("`, `"));
    let s3_mode = RealS3Mode::from_env();
    if s3_mode.is_real() {
        let _ = writeln!(
            out,
            "- **S3 Mode:** `{}` (real remote S3, `s3_only={}`)",
            s3_mode.label(),
            s3_only_mode()
        );
    } else {
        let _ = writeln!(
            out,
            "- **Simulated S3 Model:** {}",
            sim_s3_header_summary(s3_mode)
        );
    }

    let _ = writeln!(out, "\n## 1. Storage Size & Write Speed");
    let _ = writeln!(
        out,
        "\n| Workload | Format | Stored (KiB) | Raw (KiB) | Ratio | Write (ms) | Write (MiB/s) |"
    );
    let _ = writeln!(out, "|---|---|---:|---:|---:|---:|---:|");
    for r in write_rows {
        let ratio = if r.stored_bytes > 0 {
            r.raw_bytes as f64 / r.stored_bytes as f64
        } else {
            0.0
        };
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {:.2}x | {:.2} | {:.1} |",
            r.workload,
            r.format,
            format_kib(r.stored_bytes),
            format_kib(r.raw_bytes),
            ratio,
            r.write_ms,
            r.write_mib_s
        );
    }

    let s3_heading = if s3_mode.is_real() {
        format!("Real S3: {}", s3_mode.label())
    } else {
        format!("Simulated S3: {}", s3_mode.label())
    };
    let _ = writeln!(out, "\n## 2. Read Latency (Local Warm CPU & {s3_heading})");
    let _ = writeln!(
        out,
        "\n| Workload | Query | Format | Matched | Local Median (ms) | Local p95 (ms) | S3 (ms) | S3 GETs | S3 KiB | Cold-Open GETs |"
    );
    let _ = writeln!(out, "|---|---|---|---:|---:|---:|---:|---:|---:|---:|");
    for r in query_rows {
        let cold = match r.cold_open_gets {
            Some(g) => format!("{g}"),
            None => "-".to_owned(),
        };
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {:.3} | {:.3} | {:.2} | {} | {} | {} |",
            r.workload,
            r.query,
            r.format,
            r.rows_matched,
            r.local_ms,
            r.local_p95_ms,
            r.s3_ms,
            r.s3_gets,
            format_kib(r.s3_bytes),
            cold
        );
    }

    let _ = writeln!(out, "\n## 3. Go/No-Go Scorecard & Cross-Format Parity");
    let _ = writeln!(out, "\n| Gate | Requirement | Status | Observed |");
    let _ = writeln!(out, "|---:|---|---|---|");
    for g in gates {
        let status = if g.passed { "**PASS**" } else { "**FAIL**" };
        let _ = writeln!(out, "| {} | {} | {} | {} |", g.id, g.name, status, g.detail);
    }
    out
}

fn resolve_json_out_with_env(
    cli_json: Option<PathBuf>,
    env_json: Option<String>,
) -> Option<PathBuf> {
    if cli_json.is_some() {
        return cli_json;
    }
    env_json
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn resolve_json_out(cli_json: Option<PathBuf>) -> Option<PathBuf> {
    resolve_json_out_with_env(cli_json, std::env::var("CETRA_BENCH_JSON").ok())
}

pub fn write_json_value_atomic(path: &Path, value: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("report.json");
    let pid = std::process::id();
    let tmp_path = path.with_file_name(format!(".{file_name}.{pid}.tmp"));
    let encoded = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    std::fs::write(&tmp_path, encoded)?;
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn write_json_report(
    path: &Path,
    suite: &str,
    scale: &str,
    machine_info: &str,
    write_threads: usize,
    read_threads: usize,
    enabled_formats: &[&str],
    write_rows: &[WriteBenchRow],
    query_rows: &[QueryBenchRow],
    gates: &[GateCheck],
) -> std::io::Result<()> {
    let s3_mode = RealS3Mode::from_env();
    let writes: Vec<Value> = write_rows
        .iter()
        .map(|r| {
            json!({
                "workload": r.workload,
                "format": r.format,
                "raw_bytes": r.raw_bytes,
                "stored_bytes": r.stored_bytes,
                "write_ms": r.write_ms,
                "write_mib_s": r.write_mib_s,
            })
        })
        .collect();
    let queries: Vec<Value> = query_rows
        .iter()
        .map(|r| {
            json!({
                "workload": r.workload,
                "query": r.query,
                "format": r.format,
                "rows_matched": r.rows_matched,
                "local_ms": r.local_ms,
                "local_p95_ms": r.local_p95_ms,
                "s3_ms": r.s3_ms,
                "s3_gets": r.s3_gets,
                "s3_bytes": r.s3_bytes,
                "cold_open_gets": r.cold_open_gets,
                "cold_open_tail_bytes": r.cold_open_tail_bytes,
            })
        })
        .collect();
    let gate_values: Vec<Value> = gates
        .iter()
        .map(|g| {
            json!({
                "id": g.id,
                "name": g.name,
                "passed": g.passed,
                "detail": g.detail,
            })
        })
        .collect();

    let payload = json!({
        "schema_version": 1,
        "suite": suite,
        "scale": scale,
        "host": machine_info,
        "write_threads": write_threads,
        "read_threads": read_threads,
        "pack_posting_mode": cetra_format::PackPostingGranularity::env_mode_label(),
        "async_reader": async_reader_mode(),
        "s3_mode": s3_mode.label(),
        "s3_only": s3_only_mode(),
        "formats": enabled_formats,
        "writes": writes,
        "queries": queries,
        "gates": gate_values,
    });

    write_json_value_atomic(path, &payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_json_out_prefers_cli_over_env() {
        assert_eq!(
            resolve_json_out_with_env(
                Some(PathBuf::from("/tmp/cli.json")),
                Some("/tmp/env.json".to_owned()),
            ),
            Some(PathBuf::from("/tmp/cli.json"))
        );
        assert_eq!(
            resolve_json_out_with_env(None, Some("  /tmp/env.json  ".to_owned())),
            Some(PathBuf::from("/tmp/env.json"))
        );
        assert_eq!(
            resolve_json_out_with_env(None, Some("   ".to_owned())),
            None
        );
        assert_eq!(resolve_json_out_with_env(None, None), None);
    }

    #[test]
    fn write_json_report_emits_valid_schema_v1() {
        let base_dir = std::env::temp_dir().join(format!(
            "cetra_format_bench_report_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base_dir);
        let out_path = base_dir.join("nested").join("report.json");

        let writes = vec![WriteBenchRow {
            workload: "W1_agents".to_owned(),
            format: "statam_l1".to_owned(),
            raw_bytes: 1024,
            stored_bytes: 512,
            write_ms: 1.5,
            write_mib_s: 0.65,
        }];
        let queries = vec![
            QueryBenchRow {
                workload: "W1_agents".to_owned(),
                query: "cold_open_prune".to_owned(),
                format: "statam_l1".to_owned(),
                rows_matched: 42,
                local_ms: 0.25,
                local_p95_ms: 0.4,
                s3_ms: 25.1,
                s3_gets: 1,
                s3_bytes: 4096,
                cold_open_gets: Some(1),
                cold_open_tail_bytes: Some(4096),
            },
            QueryBenchRow {
                workload: "W1_agents".to_owned(),
                query: "point_lookup_narrow".to_owned(),
                format: "statam_l1".to_owned(),
                rows_matched: 1,
                local_ms: 0.1,
                local_p95_ms: 0.2,
                s3_ms: 25.0,
                s3_gets: 1,
                s3_bytes: 1024,
                cold_open_gets: None,
                cold_open_tail_bytes: None,
            },
        ];
        let gates = vec![GateCheck {
            id: 1,
            name: "Size",
            passed: true,
            detail: "ok".to_owned(),
        }];

        write_json_report(
            &out_path,
            "core",
            "quick",
            "linux/x86_64, 8 logical CPUs, profile=dev",
            1,
            1,
            &["statam_l1"],
            &writes,
            &queries,
            &gates,
        )
        .expect("write_json_report succeeds");

        let raw = std::fs::read_to_string(&out_path).expect("read written json");
        let parsed: Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["suite"], "core");
        assert_eq!(parsed["scale"], "quick");
        assert_eq!(parsed["formats"], json!(["statam_l1"]));
        assert_eq!(parsed["writes"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["queries"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["queries"][0]["cold_open_gets"], 1);
        assert_eq!(parsed["queries"][0]["cold_open_tail_bytes"], 4096);
        assert!(parsed["queries"][1]["cold_open_gets"].is_null());
        assert!(parsed["queries"][1]["cold_open_tail_bytes"].is_null());
        assert_eq!(parsed["gates"][0]["id"], 1);
        assert_eq!(parsed["gates"][0]["passed"], true);

        let _ = std::fs::remove_dir_all(&base_dir);
    }
}
