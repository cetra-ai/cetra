//! Pre-encoded OTLP protobuf batch templates with in-place ID and timestamp patching.
//!
//! Each template batch is built from the exact `Workload::build_trace` generator once at
//! startup and serialized to standard `ExportTraceServiceRequest` wire bytes. On send, we
//! clone the pre-encoded buffer and overwrite only the fixed-length fields (`trace_id`,
//! `span_id`, `parent_span_id`, `start_time_unix_nano`, `end_time_unix_nano`), which never
//! change protobuf varint lengths.

use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use prost::Message;

use crate::error::BenchError;
use crate::rng::mix;
use crate::workload::{Workload, span_id_bytes, trace_id_bytes};

/// Non-zero anchor timestamp used when building template batches so proto3 always emits
/// `start_time_unix_nano` and `end_time_unix_nano` fixed64 fields.
const TEMPLATE_BASE_NS: u64 = 1_700_000_000_000_000_000;

#[derive(Debug, Clone)]
pub(crate) struct SpanPatch {
    pub(crate) trace_id_off: usize,
    pub(crate) span_id_off: usize,
    pub(crate) parent_span_id_off: Option<usize>,
    pub(crate) session_id_hex_off: Option<usize>,
    pub(crate) start_ns_off: usize,
    pub(crate) end_ns_off: usize,
    pub(crate) start_delta_ns: u64,
    pub(crate) end_delta_ns: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct TracePatch {
    pub(crate) span_count: usize,
    pub(crate) spans: Vec<SpanPatch>,
}

#[derive(Debug, Clone)]
pub(crate) struct TemplateBatch {
    pub(crate) raw: Vec<u8>,
    pub(crate) batch_traces: u64,
    pub(crate) batch_spans: u64,
    pub(crate) traces: Vec<TracePatch>,
}

impl TemplateBatch {
    /// Clone the pre-encoded protobuf buffer and patch fresh trace/span IDs and timestamps
    /// in place. Returns `(wire_bytes, last_trace_id_bytes, thirty_span_trace_ids)`.
    pub(crate) fn instantiate(
        &self,
        seed: u64,
        first_trace_index: u64,
        ts_ns: u64,
        collect_thirty_span: bool,
    ) -> (Vec<u8>, [u8; 16], Vec<[u8; 16]>) {
        let mut buf = self.raw.clone();
        let mut last_tid = [0_u8; 16];
        let mut thirty = Vec::new();

        for (t_idx, trace) in self.traces.iter().enumerate() {
            let trace_index = first_trace_index.wrapping_add(t_idx as u64);
            let trace_seed = mix(seed ^ mix(trace_index.wrapping_add(1)));
            let trace_id = trace_id_bytes(seed, trace_index);
            let root_id = span_id_bytes(trace_seed, 0);
            last_tid = trace_id;
            if collect_thirty_span && trace.span_count == 30 {
                thirty.push(trace_id);
            }
            let tid_hex = if trace.spans.iter().any(|sp| sp.session_id_hex_off.is_some()) {
                let mut hex_buf = [0_u8; 32];
                // Infallible: a 16-byte trace_id always encodes to exactly 32 lowercase ASCII hex bytes.
                let _ = hex::encode_to_slice(trace_id, &mut hex_buf);
                Some(hex_buf)
            } else {
                None
            };

            for (s_idx, sp) in trace.spans.iter().enumerate() {
                buf[sp.trace_id_off..sp.trace_id_off + 16].copy_from_slice(&trace_id);
                let sid = if s_idx == 0 {
                    root_id
                } else {
                    span_id_bytes(trace_seed, s_idx)
                };
                buf[sp.span_id_off..sp.span_id_off + 8].copy_from_slice(&sid);
                if let Some(poff) = sp.parent_span_id_off {
                    buf[poff..poff + 8].copy_from_slice(&root_id);
                }
                if let (Some(soff), Some(hex_buf)) = (sp.session_id_hex_off, tid_hex.as_ref()) {
                    buf[soff..soff + 32].copy_from_slice(hex_buf);
                }
                let st = ts_ns.saturating_sub(sp.start_delta_ns).max(1);
                let en = ts_ns.saturating_sub(sp.end_delta_ns).max(st);
                buf[sp.start_ns_off..sp.start_ns_off + 8].copy_from_slice(&st.to_le_bytes());
                buf[sp.end_ns_off..sp.end_ns_off + 8].copy_from_slice(&en.to_le_bytes());
            }
        }

        (buf, last_tid, thirty)
    }
}

#[derive(Debug)]
pub(crate) struct TemplatePool {
    pub(crate) batches: Vec<TemplateBatch>,
    pub(crate) prefix_spans: Vec<u64>,
    pub(crate) prefix_traces: Vec<u64>,
    pub(crate) total_spans: u64,
    pub(crate) total_traces: u64,
}

impl TemplatePool {
    /// Pre-encode `pool_batches` distinct batches in parallel.
    pub(crate) fn build(
        workload: &Workload,
        base_offset: u64,
        batch_spans: usize,
        pool_batches: usize,
    ) -> Result<Self, BenchError> {
        let pool_batches = pool_batches.max(1);
        let n_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 4)
            .min(pool_batches);

        // Give each template batch a deterministic disjoint trace-index window.
        let stride_per_batch = (batch_spans as u64).max(1) + 64;
        let results: Vec<Result<TemplateBatch, BenchError>> = std::thread::scope(|s| {
            let chunk = pool_batches.div_ceil(n_threads);
            let mut handles = Vec::with_capacity(n_threads);
            for t in 0..n_threads {
                let start_b = t * chunk;
                let end_b = (start_b + chunk).min(pool_batches);
                if start_b >= end_b {
                    continue;
                }
                handles.push(s.spawn(move || {
                    let mut out = Vec::with_capacity(end_b - start_b);
                    for b in start_b..end_b {
                        let idx0 = base_offset.wrapping_add((b as u64) * stride_per_batch);
                        out.push(build_template_batch(workload, idx0, batch_spans));
                    }
                    out
                }));
            }
            let mut all = Vec::with_capacity(pool_batches);
            for h in handles {
                match h.join() {
                    Ok(v) => all.extend(v),
                    Err(_) => all.push(Err(BenchError::InvalidArg(
                        "template builder thread panicked".to_owned(),
                    ))),
                }
            }
            all
        });

        let mut batches = Vec::with_capacity(pool_batches);
        for r in results {
            batches.push(r?);
        }

        let mut prefix_spans = Vec::with_capacity(batches.len());
        let mut prefix_traces = Vec::with_capacity(batches.len());
        let mut total_spans = 0_u64;
        let mut total_traces = 0_u64;
        for b in &batches {
            prefix_spans.push(total_spans);
            prefix_traces.push(total_traces);
            total_spans += b.batch_spans;
            total_traces += b.batch_traces;
        }

        Ok(Self {
            batches,
            prefix_spans,
            prefix_traces,
            total_spans,
            total_traces,
        })
    }

    /// Resolve global `batch_seq` into `(slot_idx, spans_before, traces_before)`.
    #[inline]
    pub(crate) fn slot_for(&self, batch_seq: u64) -> (usize, u64, u64) {
        let n = self.batches.len() as u64;
        let cycles = batch_seq / n;
        let rem = (batch_seq % n) as usize;
        let spans_before = cycles * self.total_spans + self.prefix_spans[rem];
        let traces_before = cycles * self.total_traces + self.prefix_traces[rem];
        (rem, spans_before, traces_before)
    }
}

fn build_template_batch(
    workload: &Workload,
    mut trace_idx: u64,
    target_batch_spans: usize,
) -> Result<TemplateBatch, BenchError> {
    let mut resource_spans = Vec::new();
    let mut batch_spans: u64 = 0;
    let mut batch_traces: u64 = 0;

    while batch_spans < target_batch_spans as u64 {
        let built = workload.build_trace(trace_idx, TEMPLATE_BASE_NS);
        trace_idx = trace_idx.wrapping_add(1);
        batch_spans += built.span_count as u64;
        batch_traces += 1;
        resource_spans.push(built.resource_spans);
    }

    let req = ExportTraceServiceRequest { resource_spans };
    let raw = req.encode_to_vec();
    let traces = extract_and_verify_patches(&raw, &req)?;

    Ok(TemplateBatch {
        raw,
        batch_traces,
        batch_spans,
        traces,
    })
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64, BenchError> {
    let mut val = 0_u64;
    let mut shift = 0_u32;
    loop {
        if *pos >= buf.len() || shift >= 64 {
            return Err(BenchError::InvalidArg(
                "truncated protobuf varint".to_owned(),
            ));
        }
        let b = buf[*pos];
        *pos += 1;
        val |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Ok(val);
        }
        shift += 7;
    }
}

fn skip_field(buf: &[u8], pos: &mut usize, wire_type: u64) -> Result<(), BenchError> {
    match wire_type {
        0 => {
            let _ = read_varint(buf, pos)?;
            Ok(())
        }
        1 => {
            if *pos + 8 > buf.len() {
                return Err(BenchError::InvalidArg("truncated 64-bit field".to_owned()));
            }
            *pos += 8;
            Ok(())
        }
        2 => {
            let len = read_varint(buf, pos)? as usize;
            if *pos + len > buf.len() {
                return Err(BenchError::InvalidArg(
                    "truncated len-delim field".to_owned(),
                ));
            }
            *pos += len;
            Ok(())
        }
        5 => {
            if *pos + 4 > buf.len() {
                return Err(BenchError::InvalidArg("truncated 32-bit field".to_owned()));
            }
            *pos += 4;
            Ok(())
        }
        other => Err(BenchError::InvalidArg(format!(
            "unexpected protobuf wire type {other}"
        ))),
    }
}

fn scan_span(
    buf: &[u8],
    start: usize,
    end: usize,
    orig: &opentelemetry_proto::tonic::trace::v1::Span,
) -> Result<SpanPatch, BenchError> {
    let mut pos = start;
    let mut trace_id_off = None;
    let mut span_id_off = None;
    let mut parent_span_id_off = None;
    let mut session_id_hex_off = None;
    let mut start_ns_off = None;
    let mut end_ns_off = None;

    while pos < end {
        let tag = read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x7;
        match (field, wire) {
            (1, 2) => {
                let len = read_varint(buf, &mut pos)? as usize;
                if len != 16 || pos + 16 > end {
                    return Err(BenchError::InvalidArg("invalid trace_id len".to_owned()));
                }
                trace_id_off = Some(pos);
                pos += 16;
            }
            (2, 2) => {
                let len = read_varint(buf, &mut pos)? as usize;
                if len != 8 || pos + 8 > end {
                    return Err(BenchError::InvalidArg("invalid span_id len".to_owned()));
                }
                span_id_off = Some(pos);
                pos += 8;
            }
            (4, 2) => {
                let len = read_varint(buf, &mut pos)? as usize;
                if len != 8 || pos + 8 > end {
                    return Err(BenchError::InvalidArg(
                        "invalid parent_span_id len".to_owned(),
                    ));
                }
                parent_span_id_off = Some(pos);
                pos += 8;
            }
            (7, 1) => {
                if pos + 8 > end {
                    return Err(BenchError::InvalidArg("truncated start_time".to_owned()));
                }
                start_ns_off = Some(pos);
                pos += 8;
            }
            (8, 1) => {
                if pos + 8 > end {
                    return Err(BenchError::InvalidArg("truncated end_time".to_owned()));
                }
                end_ns_off = Some(pos);
                pos += 8;
            }
            (9, 2) => {
                let kv_len = read_varint(buf, &mut pos)? as usize;
                if kv_len > end - pos {
                    return Err(BenchError::InvalidArg(
                        "truncated KeyValue attribute".to_owned(),
                    ));
                }
                let kv_end = pos + kv_len;
                let mut kv_pos = pos;
                let mut key_slice: Option<&[u8]> = None;
                let mut val_range: Option<(usize, usize)> = None;
                while kv_pos < kv_end {
                    let kv_tag = read_varint(buf, &mut kv_pos)?;
                    let kv_field = kv_tag >> 3;
                    let kv_wire = kv_tag & 0x7;
                    match (kv_field, kv_wire) {
                        (1, 2) => {
                            let klen = read_varint(buf, &mut kv_pos)? as usize;
                            if klen > kv_end - kv_pos {
                                return Err(BenchError::InvalidArg(
                                    "truncated KeyValue key".to_owned(),
                                ));
                            }
                            key_slice = Some(&buf[kv_pos..kv_pos + klen]);
                            kv_pos += klen;
                        }
                        (2, 2) => {
                            let av_len = read_varint(buf, &mut kv_pos)? as usize;
                            if av_len > kv_end - kv_pos {
                                return Err(BenchError::InvalidArg(
                                    "truncated AnyValue".to_owned(),
                                ));
                            }
                            let av_end = kv_pos + av_len;
                            val_range = Some((kv_pos, av_end));
                            kv_pos = av_end;
                        }
                        _ => skip_field(buf, &mut kv_pos, kv_wire)?,
                    }
                }
                if key_slice == Some(b"traceloop.association.properties.Helicone-Session-Id")
                    && let Some((mut av_pos, av_end)) = val_range
                {
                    while av_pos < av_end {
                        let av_tag = read_varint(buf, &mut av_pos)?;
                        let av_field = av_tag >> 3;
                        let av_wire = av_tag & 0x7;
                        match (av_field, av_wire) {
                            (1, 2) => {
                                let slen = read_varint(buf, &mut av_pos)? as usize;
                                if slen != 32 || 32 > av_end - av_pos {
                                    return Err(BenchError::InvalidArg(
                                        "invalid Helicone-Session-Id len".to_owned(),
                                    ));
                                }
                                let expected_hex = hex::encode(&orig.trace_id);
                                if &buf[av_pos..av_pos + 32] != expected_hex.as_bytes() {
                                    return Err(BenchError::InvalidArg(
                                        "Helicone-Session-Id offset verification failed".to_owned(),
                                    ));
                                }
                                session_id_hex_off = Some(av_pos);
                                av_pos += 32;
                            }
                            _ => skip_field(buf, &mut av_pos, av_wire)?,
                        }
                    }
                }
                pos = kv_end;
            }
            _ => skip_field(buf, &mut pos, wire)?,
        }
    }

    let trace_id_off =
        trace_id_off.ok_or_else(|| BenchError::InvalidArg("missing trace_id offset".to_owned()))?;
    let span_id_off =
        span_id_off.ok_or_else(|| BenchError::InvalidArg("missing span_id offset".to_owned()))?;
    let start_ns_off =
        start_ns_off.ok_or_else(|| BenchError::InvalidArg("missing start_ns offset".to_owned()))?;
    let end_ns_off =
        end_ns_off.ok_or_else(|| BenchError::InvalidArg("missing end_ns offset".to_owned()))?;

    // Verify exact byte-for-byte match against original struct fields.
    if &buf[trace_id_off..trace_id_off + 16] != orig.trace_id.as_slice()
        || &buf[span_id_off..span_id_off + 8] != orig.span_id.as_slice()
    {
        return Err(BenchError::InvalidArg(
            "id offset verification failed".to_owned(),
        ));
    }
    match parent_span_id_off {
        Some(poff) if &buf[poff..poff + 8] == orig.parent_span_id.as_slice() => {}
        None if orig.parent_span_id.is_empty() => {}
        _ => {
            return Err(BenchError::InvalidArg(
                "parent_span_id offset verification failed".to_owned(),
            ));
        }
    }
    let has_session_attr = orig
        .attributes
        .iter()
        .any(|kv| kv.key == "traceloop.association.properties.Helicone-Session-Id");
    if session_id_hex_off.is_some() != has_session_attr {
        return Err(BenchError::InvalidArg(
            "Helicone-Session-Id offset verification failed".to_owned(),
        ));
    }
    let enc_start = u64::from_le_bytes(
        buf[start_ns_off..start_ns_off + 8]
            .try_into()
            .map_err(|_| BenchError::InvalidArg("start_ns slice".to_owned()))?,
    );
    let enc_end = u64::from_le_bytes(
        buf[end_ns_off..end_ns_off + 8]
            .try_into()
            .map_err(|_| BenchError::InvalidArg("end_ns slice".to_owned()))?,
    );
    if enc_start != orig.start_time_unix_nano || enc_end != orig.end_time_unix_nano {
        return Err(BenchError::InvalidArg(
            "timestamp offset verification failed".to_owned(),
        ));
    }

    Ok(SpanPatch {
        trace_id_off,
        span_id_off,
        parent_span_id_off,
        session_id_hex_off,
        start_ns_off,
        end_ns_off,
        start_delta_ns: TEMPLATE_BASE_NS.saturating_sub(orig.start_time_unix_nano),
        end_delta_ns: TEMPLATE_BASE_NS.saturating_sub(orig.end_time_unix_nano),
    })
}

fn extract_and_verify_patches(
    buf: &[u8],
    req: &ExportTraceServiceRequest,
) -> Result<Vec<TracePatch>, BenchError> {
    let mut traces = Vec::with_capacity(req.resource_spans.len());
    let mut pos = 0;
    let mut rs_idx = 0;

    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x7;
        if field == 1 && wire == 2 {
            let rs_len = read_varint(buf, &mut pos)? as usize;
            let rs_end = pos + rs_len;
            if rs_end > buf.len() || rs_idx >= req.resource_spans.len() {
                return Err(BenchError::InvalidArg(
                    "ResourceSpans bounds mismatch".to_owned(),
                ));
            }
            let orig_rs = &req.resource_spans[rs_idx];
            let mut spans_out = Vec::new();
            let mut ss_idx = 0;

            while pos < rs_end {
                let rtag = read_varint(buf, &mut pos)?;
                let rfield = rtag >> 3;
                let rwire = rtag & 0x7;
                if rfield == 2 && rwire == 2 {
                    let ss_len = read_varint(buf, &mut pos)? as usize;
                    let ss_end = pos + ss_len;
                    if ss_end > rs_end || ss_idx >= orig_rs.scope_spans.len() {
                        return Err(BenchError::InvalidArg(
                            "ScopeSpans bounds mismatch".to_owned(),
                        ));
                    }
                    let orig_ss = &orig_rs.scope_spans[ss_idx];
                    let mut sp_idx = 0;

                    while pos < ss_end {
                        let stag = read_varint(buf, &mut pos)?;
                        let sfield = stag >> 3;
                        let swire = stag & 0x7;
                        if sfield == 2 && swire == 2 {
                            let sp_len = read_varint(buf, &mut pos)? as usize;
                            let sp_end = pos + sp_len;
                            if sp_end > ss_end || sp_idx >= orig_ss.spans.len() {
                                return Err(BenchError::InvalidArg(
                                    "Span bounds mismatch".to_owned(),
                                ));
                            }
                            let patch = scan_span(buf, pos, sp_end, &orig_ss.spans[sp_idx])?;
                            spans_out.push(patch);
                            pos = sp_end;
                            sp_idx += 1;
                        } else {
                            skip_field(buf, &mut pos, swire)?;
                        }
                    }
                    if sp_idx != orig_ss.spans.len() {
                        return Err(BenchError::InvalidArg("span count mismatch".to_owned()));
                    }
                    ss_idx += 1;
                } else {
                    skip_field(buf, &mut pos, rwire)?;
                }
            }
            traces.push(TracePatch {
                span_count: spans_out.len(),
                spans: spans_out,
            });
            rs_idx += 1;
        } else {
            skip_field(buf, &mut pos, wire)?;
        }
    }

    if rs_idx != req.resource_spans.len() {
        return Err(BenchError::InvalidArg(
            "ResourceSpans count mismatch".to_owned(),
        ));
    }
    Ok(traces)
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::common::v1::any_value::Value as AnyVal;
    use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};
    use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};

    #[test]
    fn template_patch_roundtrips_through_prost_decode() {
        let orig_tid = trace_id_bytes(1, 0);
        let orig_root = span_id_bytes(10, 0);
        let orig_child = span_id_bytes(10, 1);
        let req = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: None,
                scope_spans: vec![ScopeSpans {
                    scope: None,
                    spans: vec![
                        Span {
                            trace_id: orig_tid.to_vec(),
                            span_id: orig_root.to_vec(),
                            parent_span_id: Vec::new(),
                            name: "root".to_owned(),
                            start_time_unix_nano: TEMPLATE_BASE_NS - 5_000_000,
                            end_time_unix_nano: TEMPLATE_BASE_NS,
                            attributes: vec![KeyValue {
                                key: "gen_ai.input.messages".to_owned(),
                                key_strindex: 0,
                                value: Some(AnyValue {
                                    value: Some(AnyVal::StringValue("hello world".to_owned())),
                                }),
                            }],
                            ..Default::default()
                        },
                        Span {
                            trace_id: orig_tid.to_vec(),
                            span_id: orig_child.to_vec(),
                            parent_span_id: orig_root.to_vec(),
                            name: "llm".to_owned(),
                            start_time_unix_nano: TEMPLATE_BASE_NS - 3_000_000,
                            end_time_unix_nano: TEMPLATE_BASE_NS - 1_000_000,
                            ..Default::default()
                        },
                    ],
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        };

        let raw = req.encode_to_vec();
        let traces = extract_and_verify_patches(&raw, &req).unwrap();
        let tpl = TemplateBatch {
            raw,
            batch_traces: 1,
            batch_spans: 2,
            traces,
        };

        let new_ts = 1_800_000_000_000_000_000_u64;
        let (patched, last_tid, _) = tpl.instantiate(99, 12345, new_ts, false);
        let decoded = ExportTraceServiceRequest::decode(patched.as_slice()).unwrap();

        let expected_tid = trace_id_bytes(99, 12345);
        assert_eq!(last_tid, expected_tid);
        let spans = &decoded.resource_spans[0].scope_spans[0].spans;
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].trace_id, expected_tid);
        assert_eq!(spans[1].trace_id, expected_tid);
        assert!(spans[0].parent_span_id.is_empty());
        assert_eq!(spans[1].parent_span_id, spans[0].span_id);
        assert_ne!(spans[0].span_id, spans[1].span_id);
        assert_eq!(spans[0].start_time_unix_nano, new_ts - 5_000_000);
        assert_eq!(spans[0].end_time_unix_nano, new_ts);
        assert_eq!(spans[1].start_time_unix_nano, new_ts - 3_000_000);
        assert_eq!(spans[1].end_time_unix_nano, new_ts - 1_000_000);
        assert_eq!(spans[0].attributes.len(), 1);
    }

    #[test]
    fn template_pool_build_and_instantiate_roundtrips() {
        use std::collections::HashSet;

        use crate::corpus::Corpus;
        use crate::workload::OtlpDialect;

        let workload = Workload::new(Corpus::synthetic(), 42, OtlpDialect::Genai);
        let pool = TemplatePool::build(&workload, 100, 50, 4).unwrap();
        assert_eq!(pool.batches.len(), 4);

        let mut trace_ids = HashSet::new();
        let mut span_ids = HashSet::new();
        let base_ts = 1_800_000_000_000_000_000_u64;

        for seq in 0..8_u64 {
            let (slot, _, traces_before) = pool.slot_for(seq);
            let tpl = &pool.batches[slot];
            let (wire, last_tid, _) =
                tpl.instantiate(workload.seed(), 100 + traces_before, base_ts + seq, true);
            let decoded = ExportTraceServiceRequest::decode(wire.as_slice()).unwrap();
            assert_eq!(decoded.resource_spans.len() as u64, tpl.batch_traces);
            let mut decoded_spans = 0_u64;
            for rs in &decoded.resource_spans {
                for ss in &rs.scope_spans {
                    for sp in &ss.spans {
                        decoded_spans += 1;
                        assert_eq!(sp.trace_id.len(), 16);
                        assert_eq!(sp.span_id.len(), 8);
                        assert!(span_ids.insert(sp.span_id.clone()));
                    }
                    if let Some(first) = ss.spans.first() {
                        assert!(trace_ids.insert(first.trace_id.clone()));
                    }
                }
            }
            assert_eq!(decoded_spans, tpl.batch_spans);
            assert!(trace_ids.contains(last_tid.as_slice()));
        }
    }

    #[test]
    fn pooled_openllmetry_patches_helicone_session_id_in_place() {
        use crate::corpus::Corpus;
        use crate::workload::OtlpDialect;

        let workload = Workload::new(Corpus::synthetic(), 42, OtlpDialect::Openllmetry);
        let tpl = build_template_batch(&workload, 0, 50).unwrap();
        let orig_decoded = ExportTraceServiceRequest::decode(tpl.raw.as_slice()).unwrap();

        let new_offset = 10_000_u64;
        let base_ts = 1_800_000_000_000_000_000_u64;
        let (wire, _, _) = tpl.instantiate(workload.seed(), new_offset, base_ts, false);
        let decoded = ExportTraceServiceRequest::decode(wire.as_slice()).unwrap();

        assert_eq!(
            decoded.resource_spans.len(),
            orig_decoded.resource_spans.len()
        );
        for (orig_rs, rs) in orig_decoded
            .resource_spans
            .iter()
            .zip(decoded.resource_spans.iter())
        {
            let orig_tid_hex = hex::encode(&orig_rs.scope_spans[0].spans[0].trace_id);
            for sp in &rs.scope_spans[0].spans {
                let expected_tid_hex = hex::encode(&sp.trace_id);
                assert_ne!(expected_tid_hex, orig_tid_hex);
                let session_id = sp
                    .attributes
                    .iter()
                    .find_map(|kv| {
                        if kv.key != "traceloop.association.properties.Helicone-Session-Id" {
                            return None;
                        }
                        match kv.value.as_ref()?.value.as_ref()? {
                            AnyVal::StringValue(s) => Some(s.as_str()),
                            _ => None,
                        }
                    })
                    .expect("missing Helicone-Session-Id");
                assert_eq!(session_id, expected_tid_hex);
            }
        }
    }
}
