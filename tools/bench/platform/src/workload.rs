//! Deterministic OTLP protobuf trace generator for competitor benchmarks.
//!
//! Workload specification (`docs/plans/benchmarks/00-brief.md` § 4):
//! - Three trace shapes in fixed proportions:
//!   - 40% `chat`: 1 LLM span (root)
//!   - 30% `rag`: 3 spans (`rag` root -> `retriever` + `llm`)
//!   - 30% `agent`: 5..=30 spans (`agent` root -> iterations of `llm`, `tool`, `step`);
//!     1 in 5 agent traces is an exact 30-span trace for M4 trace-detail latency.
//! - LLM spans carry 10–50 KiB of oasst2 corpus text (`gen_ai.input.messages`,
//!   `gen_ai.output.messages`, `gen_ai.system_instructions`).
//! - Non-LLM spans carry < 1 KiB of text/attributes.
//! - Standard OTel GenAI semantic conventions (`gen_ai.*`), understood natively by
//!   cetra, Langfuse, and Phoenix.

use opentelemetry_proto::tonic::common::v1::any_value::Value as AnyVal;
use opentelemetry_proto::tonic::common::v1::{AnyValue, InstrumentationScope, KeyValue};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::span::SpanKind as OtlpSpanKind;
use opentelemetry_proto::tonic::trace::v1::status::StatusCode;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span, Status};
use serde_json::{Value, json};

use crate::corpus::{Corpus, cut};
use crate::rng::{Rng, mix};

pub(crate) const LLM_MIN_BYTES: usize = 10 * 1024;
pub(crate) const LLM_MAX_BYTES: usize = 50 * 1024;

const MODELS: [(&str, &str); 4] = [
    ("openai", "gpt-4o-mini"),
    ("openai", "gpt-4o"),
    ("anthropic", "claude-sonnet-4"),
    ("gcp.gemini", "gemini-2.5-flash"),
];
const TAGS: [&str; 5] = ["beta", "internal", "gpu", "batch", "realtime"];
const STEP_KEYS: [&str; 6] = [
    "http.method",
    "http.route",
    "http.status_code",
    "db.system",
    "langgraph.node",
    "cache.hit",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub(crate) enum OtlpDialect {
    #[default]
    Genai,
    Openllmetry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TraceShape {
    Chat,
    Rag,
    Agent,
}

#[derive(Debug)]
pub(crate) struct BuiltTrace {
    pub(crate) trace_id_hex: String,
    pub(crate) shape: TraceShape,
    pub(crate) span_count: usize,
    pub(crate) resource_spans: ResourceSpans,
}

#[derive(Debug)]
pub(crate) struct Workload {
    corpus: Corpus,
    seed: u64,
    dialect: OtlpDialect,
    system_prompts: Vec<String>,
}

impl Workload {
    pub(crate) fn seed(&self) -> u64 {
        self.seed
    }

    pub(crate) fn new(corpus: Corpus, seed: u64, dialect: OtlpDialect) -> Self {
        let mut rng = Rng::stream(seed, 0x5157);
        let system_prompts = (0..16)
            .map(|_| {
                let target = 1024 + rng.below(3 * 1024);
                let mut out = String::new();
                while out.len() < target {
                    if !out.is_empty() {
                        out.push_str("\n\n");
                    }
                    out.push_str(corpus.text(rng.below(corpus.texts())));
                }
                cut(&out, target).to_owned()
            })
            .collect();
        Self {
            corpus,
            seed,
            dialect,
            system_prompts,
        }
    }

    /// Build trace `index` ending at `end_ns` (Unix epoch nanoseconds).
    pub(crate) fn build_trace(&self, index: u64, end_ns: u64) -> BuiltTrace {
        let trace_seed = mix(self.seed ^ mix(index.wrapping_add(1)));
        let mut rng = Rng::stream(trace_seed, 0x7A);

        let shape_bucket = rng.below(10);
        let shape = if shape_bucket < 4 {
            TraceShape::Chat
        } else if shape_bucket < 7 {
            TraceShape::Rag
        } else {
            TraceShape::Agent
        };

        let trace_id = trace_id_bytes(self.seed, index);
        let trace_id_hex = hex::encode(trace_id);
        let app_idx = (trace_seed % 16) as usize;
        let (provider, model) = MODELS[app_idx % MODELS.len()];
        let service_name = format!("bench-app-{app_idx}");
        let env_name = if rng.below(10) < 9 {
            "production"
        } else {
            "staging"
        };
        let tag = TAGS[rng.below(TAGS.len())];
        let user_id = format!("u-{}", rng.below(20_000));
        let session_id = format!("s-{}", rng.below(50_000));
        let has_error = rng.below(100) < 3;

        let span_count: usize = match shape {
            TraceShape::Chat => 1,
            TraceShape::Rag => 3,
            TraceShape::Agent => {
                // 1 in 5 agent traces is an exact 30-span trace for M4.
                if index.is_multiple_of(15) {
                    30
                } else {
                    5 + rng.below(26) // 5..=30
                }
            }
        };

        let duration_secs = rng.lognormal(1.5, 20.0).clamp(0.05, 120.0);
        let duration_ns = (duration_secs * 1e9) as u64;
        let root_start = end_ns.saturating_sub(duration_ns);
        let slots = (span_count as u64).saturating_add(1);

        let span_times = |i: usize| -> (u64, u64) {
            if i == 0 {
                (root_start, end_ns)
            } else {
                let start = root_start + (i as u64) * duration_ns / slots;
                let end = start + (duration_ns / (2 * slots)).max(1_000_000);
                (start, end.min(end_ns))
            }
        };

        let mut spans = Vec::with_capacity(span_count);
        let root_id = span_id_bytes(trace_seed, 0);

        match shape {
            TraceShape::Chat => {
                let (st, en) = span_times(0);
                let mut attrs = self.llm_attributes(
                    &mut rng,
                    app_idx,
                    provider,
                    model,
                    &user_id,
                    &session_id,
                    tag,
                );
                attrs.push(kv_str("bench.shape", "chat"));
                spans.push(make_span(
                    &trace_id,
                    &root_id,
                    &[],
                    "chat",
                    OtlpSpanKind::Client,
                    st,
                    en,
                    has_error,
                    attrs,
                ));
            }
            TraceShape::Rag => {
                let (st0, en0) = span_times(0);
                let mut root_attrs =
                    self.small_root_attributes(&mut rng, &user_id, &session_id, tag);
                root_attrs.push(kv_str("bench.shape", "rag"));
                spans.push(make_span(
                    &trace_id,
                    &root_id,
                    &[],
                    "rag",
                    OtlpSpanKind::Server,
                    st0,
                    en0,
                    false,
                    root_attrs,
                ));

                let (st1, en1) = span_times(1);
                let ret_id = span_id_bytes(trace_seed, 1);
                let ret_attrs = self.retriever_attributes(&mut rng);
                spans.push(make_span(
                    &trace_id,
                    &ret_id,
                    &root_id,
                    "retriever",
                    OtlpSpanKind::Internal,
                    st1,
                    en1,
                    false,
                    ret_attrs,
                ));

                let (st2, en2) = span_times(2);
                let llm_id = span_id_bytes(trace_seed, 2);
                let llm_attrs = self.llm_attributes(
                    &mut rng,
                    app_idx,
                    provider,
                    model,
                    &user_id,
                    &session_id,
                    tag,
                );
                spans.push(make_span(
                    &trace_id,
                    &llm_id,
                    &root_id,
                    "llm",
                    OtlpSpanKind::Client,
                    st2,
                    en2,
                    has_error,
                    llm_attrs,
                ));
            }
            TraceShape::Agent => {
                let (st0, en0) = span_times(0);
                let mut root_attrs =
                    self.small_root_attributes(&mut rng, &user_id, &session_id, tag);
                root_attrs.push(kv_str("bench.shape", "agent"));
                spans.push(make_span(
                    &trace_id,
                    &root_id,
                    &[],
                    "agent",
                    OtlpSpanKind::Server,
                    st0,
                    en0,
                    false,
                    root_attrs,
                ));

                // Distribute remaining spans: ~2-4 LLM spans, tool spans, and step spans.
                let llm_interval = ((span_count - 1) / 3).max(2);
                for i in 1..span_count {
                    let (st, en) = span_times(i);
                    let sid = span_id_bytes(trace_seed, i);
                    let is_err = has_error && i == span_count - 1;
                    if i == 1 || i.is_multiple_of(llm_interval) {
                        let attrs = self.llm_attributes(
                            &mut rng,
                            app_idx,
                            provider,
                            model,
                            &user_id,
                            &session_id,
                            tag,
                        );
                        spans.push(make_span(
                            &trace_id,
                            &sid,
                            &root_id,
                            "llm",
                            OtlpSpanKind::Client,
                            st,
                            en,
                            is_err,
                            attrs,
                        ));
                    } else if i % 3 == 2 {
                        let attrs = self.tool_attributes(&mut rng, i);
                        spans.push(make_span(
                            &trace_id,
                            &sid,
                            &root_id,
                            "tool",
                            OtlpSpanKind::Internal,
                            st,
                            en,
                            is_err,
                            attrs,
                        ));
                    } else {
                        let attrs = self.step_attributes(&mut rng);
                        spans.push(make_span(
                            &trace_id,
                            &sid,
                            &root_id,
                            "step",
                            OtlpSpanKind::Internal,
                            st,
                            en,
                            is_err,
                            attrs,
                        ));
                    }
                }
            }
        }

        if self.dialect == OtlpDialect::Openllmetry {
            for span in &mut spans {
                span.attributes.push(kv_str(
                    "traceloop.association.properties.Helicone-Session-Id",
                    &trace_id_hex,
                ));
                span.attributes.push(kv_str(
                    "traceloop.association.properties.Helicone-User-Id",
                    &user_id,
                ));
                span.attributes.push(kv_str(
                    "traceloop.association.properties.Helicone-Property-Span-Name",
                    &span.name,
                ));
            }
        }

        let resource_spans = ResourceSpans {
            resource: Some(Resource {
                attributes: vec![
                    kv_str("service.name", &service_name),
                    kv_str("deployment.environment", env_name),
                ],
                dropped_attributes_count: 0,
                entity_refs: Vec::new(),
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: "cetra-bench-gen".to_owned(),
                    version: "0.1.0".to_owned(),
                    attributes: Vec::new(),
                    dropped_attributes_count: 0,
                }),
                spans,
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        };

        BuiltTrace {
            trace_id_hex,
            shape,
            span_count,
            resource_spans,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn llm_attributes(
        &self,
        rng: &mut Rng,
        app_idx: usize,
        provider: &str,
        model: &str,
        user_id: &str,
        session_id: &str,
        tag: &str,
    ) -> Vec<KeyValue> {
        // Log-uniform target between 10 KiB and 50 KiB (same distribution as soak).
        let target_bytes = (LLM_MIN_BYTES as f64 * 5.0_f64.powf(rng.unit())) as usize;
        let target_bytes = target_bytes.clamp(LLM_MIN_BYTES, LLM_MAX_BYTES);

        let system_text = &self.system_prompts[app_idx % self.system_prompts.len()];
        let system_json = serde_json::to_string(&json!([{"type": "text", "content": system_text}]))
            .unwrap_or_default();

        let (final_prompt, final_answer) = self.corpus.turn(rng.below(self.corpus.turns()));
        let output_json = serde_json::to_string(&json!([
            {"role": "assistant", "parts": [{"type": "text", "content": final_answer}]}
        ]))
        .unwrap_or_default();

        let mut history_turns: Vec<(&str, &str)> = Vec::new();
        let mut approx_bytes = system_json.len() + output_json.len() + final_prompt.len() + 64;

        while approx_bytes < target_bytes {
            let (p, a) = self.corpus.turn(rng.below(self.corpus.turns()));
            let remaining = target_bytes.saturating_sub(approx_bytes);
            if p.len() + a.len() + 120 > remaining {
                if remaining > 64 {
                    let p_cut = cut(p, remaining.min(p.len()));
                    history_turns.push(("user", p_cut));
                }
                break;
            }
            history_turns.push(("user", p));
            history_turns.push(("assistant", a));
            approx_bytes += p.len() + a.len() + 120;
        }
        history_turns.push(("user", final_prompt));

        let messages: Vec<Value> = history_turns
            .iter()
            .map(|(role, content)| {
                json!({"role": role, "parts": [{"type": "text", "content": content}]})
            })
            .collect();
        let input_json = serde_json::to_string(&messages).unwrap_or_default();
        let input_tokens = ((input_json.len() + system_json.len()) / 4).max(1) as i64;
        let output_tokens = (output_json.len() / 4).max(1) as i64;

        match self.dialect {
            OtlpDialect::Genai => vec![
                kv_str("gen_ai.operation.name", "chat"),
                kv_str("gen_ai.provider.name", provider),
                kv_str("gen_ai.request.model", model),
                kv_str("gen_ai.response.model", model),
                kv_int("gen_ai.usage.input_tokens", input_tokens),
                kv_int("gen_ai.usage.output_tokens", output_tokens),
                kv_str("gen_ai.system_instructions", &system_json),
                kv_str("gen_ai.input.messages", &input_json),
                kv_str("gen_ai.output.messages", &output_json),
                kv_str("gen_ai.conversation.id", session_id),
                kv_str("enduser.id", user_id),
                kv_str("bench.tag", tag),
            ],
            OtlpDialect::Openllmetry => {
                let mut prompt_turns = Vec::with_capacity(history_turns.len() + 1);
                prompt_turns.push(("system", system_text.as_str()));
                prompt_turns.extend_from_slice(&history_turns);

                let mut attrs = Vec::with_capacity(11 + prompt_turns.len() * 2);
                attrs.push(kv_str("gen_ai.system", provider));
                attrs.push(kv_str("gen_ai.request.model", model));
                attrs.push(kv_str("gen_ai.response.model", model));
                attrs.push(kv_str("llm.request.type", "chat"));
                attrs.push(kv_int("gen_ai.usage.prompt_tokens", input_tokens));
                attrs.push(kv_int("gen_ai.usage.completion_tokens", output_tokens));
                attrs.push(kv_int(
                    "llm.usage.total_tokens",
                    input_tokens + output_tokens,
                ));
                for (i, (role, content)) in prompt_turns.iter().enumerate() {
                    attrs.push(kv_str(&format!("gen_ai.prompt.{i}.role"), role));
                    attrs.push(kv_str(&format!("gen_ai.prompt.{i}.content"), content));
                }
                attrs.push(kv_str("gen_ai.completion.0.role", "assistant"));
                attrs.push(kv_str("gen_ai.completion.0.content", final_answer));
                attrs.push(kv_str("gen_ai.completion.0.finish_reason", "stop"));
                attrs.push(kv_str("bench.tag", tag));
                attrs
            }
        }
    }

    fn small_root_attributes(
        &self,
        rng: &mut Rng,
        user_id: &str,
        session_id: &str,
        tag: &str,
    ) -> Vec<KeyValue> {
        let (prompt, answer) = self.corpus.turn(rng.below(self.corpus.turns()));
        let in_txt = cut(prompt, 256);
        let out_txt = cut(answer, 256);
        vec![
            kv_str("input.value", in_txt),
            kv_str("output.value", out_txt),
            kv_str("gen_ai.conversation.id", session_id),
            kv_str("enduser.id", user_id),
            kv_str("bench.tag", tag),
        ]
    }

    fn retriever_attributes(&self, rng: &mut Rng) -> Vec<KeyValue> {
        let query = cut(self.corpus.text(rng.below(self.corpus.texts())), 180);
        let snippet = cut(self.corpus.text(rng.below(self.corpus.texts())), 240);
        let docs = serde_json::to_string(&json!([
            {"id": "doc-0", "score": 0.92, "snippet": snippet}
        ]))
        .unwrap_or_default();
        vec![
            kv_str("openinference.span.kind", "RETRIEVER"),
            kv_str("input.value", query),
            kv_str("output.value", cut(&docs, 400)),
        ]
    }

    fn tool_attributes(&self, rng: &mut Rng, index: usize) -> Vec<KeyValue> {
        let query = cut(self.corpus.text(rng.below(self.corpus.texts())), 120);
        let resp = cut(self.corpus.text(rng.below(self.corpus.texts())), 240);
        let tool_name = format!("search_tool_{}", index % 4);
        vec![
            kv_str("gen_ai.operation.name", "execute_tool"),
            kv_str("gen_ai.tool.name", &tool_name),
            kv_str("input.value", query),
            kv_str("output.value", resp),
        ]
    }

    fn step_attributes(&self, rng: &mut Rng) -> Vec<KeyValue> {
        let count = 3 + rng.below(4);
        let offset = rng.below(STEP_KEYS.len());
        (0..count)
            .map(|i| {
                let key = STEP_KEYS[(offset + i) % STEP_KEYS.len()];
                let val = match key {
                    "http.method" => ["GET", "POST"][rng.below(2)].to_owned(),
                    "http.route" => format!("/v1/step/{}", rng.below(100)),
                    "http.status_code" => "200".to_owned(),
                    "db.system" => "sqlite".to_owned(),
                    "langgraph.node" => format!("node_{}", rng.below(16)),
                    _ => ["true", "false"][rng.below(2)].to_owned(),
                };
                kv_str(key, &val)
            })
            .collect()
    }
}

#[allow(clippy::too_many_arguments)]
fn make_span(
    trace_id: &[u8; 16],
    span_id: &[u8; 8],
    parent_span_id: &[u8],
    name: &str,
    kind: OtlpSpanKind,
    start_ns: u64,
    end_ns: u64,
    is_error: bool,
    attributes: Vec<KeyValue>,
) -> Span {
    Span {
        trace_id: trace_id.to_vec(),
        span_id: span_id.to_vec(),
        trace_state: String::new(),
        parent_span_id: parent_span_id.to_vec(),
        flags: 0,
        name: name.to_owned(),
        kind: kind as i32,
        start_time_unix_nano: start_ns,
        end_time_unix_nano: end_ns,
        attributes,
        dropped_attributes_count: 0,
        events: Vec::new(),
        dropped_events_count: 0,
        links: Vec::new(),
        dropped_links_count: 0,
        status: Some(Status {
            message: if is_error {
                "synthetic error".to_owned()
            } else {
                String::new()
            },
            code: if is_error {
                StatusCode::Error as i32
            } else {
                StatusCode::Ok as i32
            },
        }),
    }
}

pub(crate) fn trace_id_bytes(seed: u64, index: u64) -> [u8; 16] {
    let hi = mix(seed ^ mix(index.wrapping_add(1)));
    let lo = mix(hi ^ 0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = [0_u8; 16];
    out[..8].copy_from_slice(&hi.to_be_bytes());
    out[8..].copy_from_slice(&lo.to_be_bytes());
    out
}

pub(crate) fn span_id_bytes(trace_seed: u64, span_index: usize) -> [u8; 8] {
    let val = mix(trace_seed ^ ((span_index as u64).wrapping_add(1) << 32)) | 1;
    val.to_be_bytes()
}

fn kv_str(key: &str, value: &str) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        key_strindex: 0,
        value: Some(AnyValue {
            value: Some(AnyVal::StringValue(value.to_owned())),
        }),
    }
}

fn kv_int(key: &str, value: i64) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        key_strindex: 0,
        value: Some(AnyValue {
            value: Some(AnyVal::IntValue(value)),
        }),
    }
}

/// Total attribute payload bytes of a span (used by `inspect` to verify size bounds).
pub(crate) fn span_attr_bytes(span: &Span) -> usize {
    span.attributes
        .iter()
        .map(|kv| {
            let val_len = match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                Some(AnyVal::StringValue(s)) => s.len(),
                Some(AnyVal::IntValue(_)) => 8,
                _ => 0,
            };
            kv.key.len() + val_len
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use prost::Message;

    use super::*;

    #[test]
    fn workload_build_trace_encodes_valid_distinct_otlp_traces() {
        let workload = Workload::new(Corpus::synthetic(), 42, OtlpDialect::Genai);
        let now = 1_800_000_000_000_000_000_u64;
        let mut trace_ids = HashSet::new();
        let mut span_ids = HashSet::new();
        let mut resource_spans = Vec::new();

        for i in 0..20 {
            let built = workload.build_trace(i, now);
            assert!(trace_ids.insert(built.trace_id_hex.clone()));
            assert!(built.span_count >= 1);
            let spans = &built.resource_spans.scope_spans[0].spans;
            assert_eq!(spans.len(), built.span_count);
            for sp in spans {
                assert!(span_ids.insert(sp.span_id.clone()));
            }
            resource_spans.push(built.resource_spans);
        }

        let req = ExportTraceServiceRequest { resource_spans };
        let encoded = req.encode_to_vec();
        let decoded = ExportTraceServiceRequest::decode(encoded.as_slice()).unwrap();
        assert_eq!(decoded.resource_spans.len(), 20);
    }

    fn attr_str<'a>(span: &'a Span, key: &str) -> Option<&'a str> {
        span.attributes.iter().find_map(|kv| {
            if kv.key != key {
                return None;
            }
            match kv.value.as_ref()?.value.as_ref()? {
                AnyVal::StringValue(s) => Some(s.as_str()),
                _ => None,
            }
        })
    }

    fn attr_int(span: &Span, key: &str) -> Option<i64> {
        span.attributes.iter().find_map(|kv| {
            if kv.key != key {
                return None;
            }
            match kv.value.as_ref()?.value.as_ref()? {
                AnyVal::IntValue(v) => Some(*v),
                _ => None,
            }
        })
    }

    #[test]
    fn genai_dialect_matches_existing_trace_ids_and_attributes() {
        let workload = Workload::new(Corpus::synthetic(), 42, OtlpDialect::Genai);
        let now = 1_800_000_000_000_000_000_u64;

        for i in 0..10 {
            let built = workload.build_trace(i, now);
            let spans = &built.resource_spans.scope_spans[0].spans;
            for sp in spans {
                for kv in &sp.attributes {
                    assert!(
                        !kv.key.starts_with("traceloop.association.properties."),
                        "unexpected openllmetry association attr {} under genai",
                        kv.key
                    );
                }
                if sp.name == "chat" || sp.name == "llm" {
                    assert!(attr_str(sp, "gen_ai.input.messages").is_some());
                    assert!(attr_str(sp, "gen_ai.output.messages").is_some());
                    assert!(attr_str(sp, "gen_ai.system_instructions").is_some());
                }
            }
        }
    }

    #[test]
    fn openllmetry_dialect_emits_helicone_attrs_with_same_span_count() {
        let genai = Workload::new(Corpus::synthetic(), 42, OtlpDialect::Genai);
        let ol = Workload::new(Corpus::synthetic(), 42, OtlpDialect::Openllmetry);
        let now = 1_800_000_000_000_000_000_u64;

        for i in 0..20 {
            let g_trace = genai.build_trace(i, now);
            let o_trace = ol.build_trace(i, now);
            assert_eq!(o_trace.trace_id_hex, g_trace.trace_id_hex);
            assert_eq!(o_trace.shape, g_trace.shape);
            assert_eq!(o_trace.span_count, g_trace.span_count);

            let g_spans = &g_trace.resource_spans.scope_spans[0].spans;
            let o_spans = &o_trace.resource_spans.scope_spans[0].spans;
            assert_eq!(o_spans.len(), g_spans.len());

            for (g_sp, o_sp) in g_spans.iter().zip(o_spans.iter()) {
                assert_eq!(o_sp.span_id, g_sp.span_id);
                assert_eq!(o_sp.name, g_sp.name);

                let sess = attr_str(o_sp, "traceloop.association.properties.Helicone-Session-Id")
                    .expect("missing Helicone-Session-Id");
                assert_eq!(sess.len(), 32);
                assert_eq!(sess, o_trace.trace_id_hex);

                let user = attr_str(o_sp, "traceloop.association.properties.Helicone-User-Id")
                    .expect("missing Helicone-User-Id");
                assert!(user.starts_with("u-"));

                let sname = attr_str(
                    o_sp,
                    "traceloop.association.properties.Helicone-Property-Span-Name",
                )
                .expect("missing Helicone-Property-Span-Name");
                assert_eq!(sname, o_sp.name);

                if o_sp.name == "chat" || o_sp.name == "llm" {
                    assert!(attr_str(o_sp, "gen_ai.system").is_some());
                    assert_eq!(attr_str(o_sp, "llm.request.type"), Some("chat"));
                    assert_eq!(attr_str(o_sp, "gen_ai.prompt.0.role"), Some("system"));
                    assert!(attr_str(o_sp, "gen_ai.prompt.0.content").is_some());
                    assert_eq!(
                        attr_str(o_sp, "gen_ai.completion.0.role"),
                        Some("assistant")
                    );
                    assert!(attr_str(o_sp, "gen_ai.completion.0.content").is_some());
                    assert_eq!(
                        attr_str(o_sp, "gen_ai.completion.0.finish_reason"),
                        Some("stop")
                    );

                    let in_tok = attr_int(o_sp, "gen_ai.usage.prompt_tokens").unwrap();
                    let out_tok = attr_int(o_sp, "gen_ai.usage.completion_tokens").unwrap();
                    let tot_tok = attr_int(o_sp, "llm.usage.total_tokens").unwrap();
                    assert_eq!(tot_tok, in_tok + out_tok);
                    assert_eq!(in_tok, attr_int(g_sp, "gen_ai.usage.input_tokens").unwrap());
                    assert_eq!(
                        out_tok,
                        attr_int(g_sp, "gen_ai.usage.output_tokens").unwrap()
                    );

                    let g_bytes = span_attr_bytes(g_sp);
                    let o_bytes = span_attr_bytes(o_sp);
                    assert!(
                        o_bytes.abs_diff(g_bytes) < g_bytes / 2 + 2048,
                        "payload size diverged: genai={g_bytes}, openllmetry={o_bytes}"
                    );
                }
            }
        }
    }
}
