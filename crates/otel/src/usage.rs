//! Token columns and time to first token.
//!
//! Spec 02 § Model, provider, usage, § Token semantics, and rules 3 and 4.
//! Langfuse `usage_details` and Gemini `usage_metadata` inside
//! `gcp.vertex.agent.llm_response` are read after the attribute sources.
//! Anthropic
//! cache write before Vercel v6 is read from `ai.response.providerMetadata`.
//! `gen_ai.usage.*` stays inclusive and relies on the safety net.

use cetra_core::enums::{Convention, SpanKind};
use cetra_core::names::attr;
use cetra_core::time_serde::parse_rfc3339;
use opentelemetry_proto::tonic::common::v1::AnyValue;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use opentelemetry_proto::tonic::trace::v1::span::Event;
use serde_json::Value as Json;

use crate::bag::AttrBag;
use crate::fields::{ResourceView, Source, first_i64, span};
use crate::value::{InvalidNumber, as_f64, as_i64, as_str};
use crate::warn::{Warning, Warnings};

const USAGE_DETAILS: &str = "langfuse.observation.usage_details";
const NO_CACHE_TOKENS: &str = "ai.usage.inputTokenDetails.noCacheTokens";
const INPUT_TOKEN_DETAILS: &str = "ai.usage.inputTokenDetails.";
/// Agent Spec's model-call span name (D-IN-31 item 5). Its spans carry no
/// instrumentation scope, so the `"null"` rule is gated on the span name.
const AGENTSPEC_LLM_SPAN: &str = "LlmGenerationSpan";
/// The token keys Agent Spec writes the string `"null"` into when it does not
/// know the count (D-IN-31 item 5).
const AGENTSPEC_NULL_KEYS: &[&str] = &[
    "llm.token_count.prompt",
    "llm.token_count.completion",
    "llm.token_count.total",
    "llm.token_count.prompt_details.cache_read",
    "llm.token_count.prompt_details.cache_write",
    "llm.token_count.completion_details.reasoning",
];

/// Whether a usage count already contains the related tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Inclusive {
    /// The count already includes the related tokens.
    Yes,
    /// Add the related tokens back. Langfuse `usage_details.input` uses this.
    No,
    /// Exclusive only for a Vercel span with no `inputTokenDetails` and provider `anthropic`.
    VercelLegacy,
}

/// One usage attribute and how its count is defined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UsageSource {
    /// The attribute to read.
    pub source: Source,
    /// Whether an input count from this source includes cache tokens.
    pub input_includes_cache: Inclusive,
    /// Whether an output count from this source includes reasoning tokens.
    pub output_includes_reasoning: Inclusive,
}

const fn count(
    key: &'static str,
    convention: Convention,
    input: Inclusive,
    output: Inclusive,
) -> UsageSource {
    UsageSource {
        source: span(key, convention),
        input_includes_cache: input,
        output_includes_reasoning: output,
    }
}

const INPUT: &[UsageSource] = &[
    count(
        "gen_ai.usage.input_tokens",
        Convention::Genai,
        Inclusive::VercelLegacy,
        Inclusive::Yes,
    ),
    count(
        "llm.token_count.prompt",
        Convention::Openinference,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "gen_ai.usage.prompt_tokens",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "ai.usage.inputTokens",
        Convention::Vercel,
        Inclusive::VercelLegacy,
        Inclusive::Yes,
    ),
    count(
        "ai.usage.promptTokens",
        Convention::Vercel,
        Inclusive::VercelLegacy,
        Inclusive::Yes,
    ),
];

const OUTPUT: &[UsageSource] = &[
    count(
        "gen_ai.usage.output_tokens",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "llm.token_count.completion",
        Convention::Openinference,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "gen_ai.usage.completion_tokens",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "ai.usage.outputTokens",
        Convention::Vercel,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "ai.usage.completionTokens",
        Convention::Vercel,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
];

const CACHE_READ: &[UsageSource] = &[
    count(
        "gen_ai.usage.cache_read.input_tokens",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "llm.token_count.prompt_details.cache_read",
        Convention::Openinference,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "ai.usage.inputTokenDetails.cacheReadTokens",
        Convention::Vercel,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "ai.usage.cachedInputTokens",
        Convention::Vercel,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "gen_ai.usage.cache_read_input_tokens",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "gen_ai.usage.details.cache_read_tokens",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "gen_ai.usage.input_tokens.cached",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
];

const CACHE_WRITE: &[UsageSource] = &[
    count(
        "gen_ai.usage.cache_write.input_tokens",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "gen_ai.usage.cache_creation.input_tokens",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "llm.token_count.prompt_details.cache_write",
        Convention::Openinference,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "ai.usage.inputTokenDetails.cacheWriteTokens",
        Convention::Vercel,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "gen_ai.usage.cache_creation_input_tokens",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "gen_ai.usage.cache_write_input_tokens",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "gen_ai.usage.details.cache_write_tokens",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
];

const REASONING: &[UsageSource] = &[
    count(
        "gen_ai.usage.reasoning.output_tokens",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "llm.token_count.completion_details.reasoning",
        Convention::Openinference,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "ai.usage.outputTokenDetails.reasoningTokens",
        Convention::Vercel,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "ai.usage.reasoningTokens",
        Convention::Vercel,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "gen_ai.usage.reasoning_tokens",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "gen_ai.usage.output_tokens.reasoning",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
];

const EMBEDDING_INPUT: &[UsageSource] = &[count(
    "ai.usage.tokens",
    Convention::Vercel,
    Inclusive::Yes,
    Inclusive::Yes,
)];

const TOTAL: &[UsageSource] = &[
    count(
        "llm.token_count.total",
        Convention::Openinference,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "gen_ai.usage.total_tokens",
        Convention::Genai,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "ai.usage.totalTokens",
        Convention::Vercel,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "ai.usage.tokens",
        Convention::Vercel,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
    count(
        "llm.usage.total_tokens",
        Convention::Openinference,
        Inclusive::Yes,
        Inclusive::Yes,
    ),
];

/// Token columns for one span. Cost is not computed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Usage {
    /// Input tokens, after add-back and the safety net.
    pub input_tokens: Option<i64>,
    /// Output tokens, after reasoning add-back.
    pub output_tokens: Option<i64>,
    /// Cache-read tokens.
    pub cache_read_tokens: Option<i64>,
    /// Cache-write tokens.
    pub cache_write_tokens: Option<i64>,
    /// Reasoning tokens.
    pub reasoning_tokens: Option<i64>,
    /// Reported total, otherwise `input + output` when both are known.
    pub total_tokens: Option<i64>,
}

/// Resolve token columns. On any other kind the usage attributes stay unread.
///
/// `span_name` is the span's name; Agent Spec's `"null"` token counts
/// (D-IN-31 item 5) are gated on it. `scope_name` is the span's instrumentation
/// scope name (`""` when absent); Prompt Flow's counts (R-PF-2) are gated on
/// it. `conventions` is the conventions detected on the span; VoltAgent's
/// counts (V4) are gated on it.
pub(crate) fn usage(
    bag: &mut AttrBag<'_>,
    kind: SpanKind,
    span_name: &str,
    provider: Option<&str>,
    scope_name: &str,
    conventions: &[Convention],
    warnings: &mut Warnings,
) -> Usage {
    if !matches!(kind, SpanKind::Llm | SpanKind::Embedding) {
        return Usage::default();
    }
    // Before the first_count calls, so a consumed "null" is never a candidate.
    let agentspec_null = agentspec_null_tokens(bag, kind, span_name);
    let resource = ResourceView::new(&[]);
    let legacy = vercel_legacy(bag, provider);
    let mut input = first_count(bag, &resource, INPUT, warnings, &agentspec_null);
    if input.is_none() && kind == SpanKind::Embedding {
        // Vercel `embed`/`embedMany` report one count, which is the input (D-B1-6).
        input = first_count(bag, &resource, EMBEDDING_INPUT, warnings, &agentspec_null);
    }
    let output = first_count(bag, &resource, OUTPUT, warnings, &agentspec_null);
    let mut cache_read = match first_count(bag, &resource, CACHE_READ, warnings, &agentspec_null) {
        Some((value, _, _)) => Some(value),
        None => provider_cache_count(bag, ANTHROPIC_CACHE_READ, warnings),
    };
    let mut cache_write = match first_count(bag, &resource, CACHE_WRITE, warnings, &agentspec_null)
    {
        Some((value, _, _)) => Some(value),
        None => provider_cache_count(bag, ANTHROPIC_CACHE_WRITE, warnings),
    };
    let mut reasoning = first_count(bag, &resource, REASONING, warnings, &agentspec_null)
        .map(|(value, _, _)| value);
    let mut reported_total =
        first_count(bag, &resource, TOTAL, warnings, &agentspec_null).map(|(value, _, _)| value);
    let details = langfuse_usage(bag, warnings);
    let mut from_details = false;
    let input = match input {
        Some(found) => Some(found),
        None => details
            .as_ref()
            .and_then(|details| details.input)
            .map(|(value, semantics)| {
                from_details = true;
                (value, semantics, Inclusive::Yes)
            }),
    };
    let output = match output {
        Some(found) => Some(found),
        None => details
            .as_ref()
            .and_then(|details| details.output)
            .map(|value| {
                from_details = true;
                (value, Inclusive::Yes, Inclusive::Yes)
            }),
    };
    fill_detail(
        &mut cache_read,
        details.as_ref().and_then(|details| details.cache_read),
        &mut from_details,
    );
    fill_detail(
        &mut cache_write,
        details.as_ref().and_then(|details| details.cache_write),
        &mut from_details,
    );
    fill_detail(
        &mut reasoning,
        details.as_ref().and_then(|details| details.reasoning),
        &mut from_details,
    );
    fill_detail(
        &mut reported_total,
        details.as_ref().and_then(|details| details.total),
        &mut from_details,
    );
    if from_details {
        bag.take(USAGE_DETAILS);
    }
    let metadata = gemini_usage(bag, warnings);
    let input = match input {
        Some(found) => Some(found),
        None => metadata
            .as_ref()
            .and_then(|metadata| metadata.input)
            .map(|value| (value, Inclusive::Yes, Inclusive::Yes)),
    };
    let output = match output {
        Some(found) => Some(found),
        None => metadata
            .as_ref()
            .and_then(|metadata| metadata.output)
            .map(|value| (value, Inclusive::Yes, Inclusive::No)),
    };
    fill_if_empty(
        &mut cache_read,
        metadata.as_ref().and_then(|metadata| metadata.cache_read),
    );
    fill_if_empty(
        &mut reasoning,
        metadata.as_ref().and_then(|metadata| metadata.reasoning),
    );
    fill_if_empty(
        &mut reported_total,
        metadata.as_ref().and_then(|metadata| metadata.total),
    );

    // V4: VoltAgent's own counts, after the generic extraction (D-IN-6), and
    // Prompt Flow's (R-PF-2). Each key is consumed only when it fills its column.
    let scoped = scoped_usage(bag, kind, scope_name, conventions, warnings);
    let input = match input {
        Some(found) => Some(found),
        None => take_count(bag, scoped.input).map(|value| (value, Inclusive::Yes, Inclusive::Yes)),
    };
    let output = match output {
        Some(found) => Some(found),
        None => take_count(bag, scoped.output).map(|value| (value, Inclusive::Yes, Inclusive::Yes)),
    };
    if cache_read.is_none() {
        cache_read = take_count(bag, scoped.cache_read);
    }
    if reasoning.is_none() {
        reasoning = take_count(bag, scoped.reasoning);
    }

    let mut input_tokens = input.map(|(value, _, _)| value);
    let mut input_inclusive = input
        .map(|(_, semantics, _)| input_is_inclusive(semantics, legacy))
        .unwrap_or(true);
    if input_tokens.is_none()
        && let Some(no_cache) = no_cache_tokens(bag, warnings)
    {
        input_tokens = Some(no_cache.saturating_add(cache_sum(cache_read, cache_write)));
        input_inclusive = true;
        bag.take(NO_CACHE_TOKENS);
    }
    if let Some(value) = input_tokens
        && !input_inclusive
    {
        input_tokens = Some(value.saturating_add(cache_sum(cache_read, cache_write)));
    }
    if let Some(value) = input_tokens {
        let cache = cache_sum(cache_read, cache_write);
        if value < cache {
            input_tokens = Some(value.saturating_add(cache));
            warnings.add(Warning::InputExcludesCache);
        }
    }

    let mut output_tokens = output.map(|(value, _, _)| value);
    let output_inclusive = output
        .map(|(_, _, semantics)| output_is_inclusive(semantics))
        .unwrap_or(true);
    if let (Some(value), Some(reasoning)) = (output_tokens, reasoning)
        && !output_inclusive
    {
        output_tokens = Some(value.saturating_add(reasoning));
    }

    let total_tokens = reported_total.or(match (input_tokens, output_tokens) {
        (Some(input), Some(output)) => Some(input.saturating_add(output)),
        _ => None,
    });
    Usage {
        input_tokens,
        output_tokens,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        reasoning_tokens: reasoning,
        total_tokens,
    }
}

/// D-IN-31 item 5: Agent Spec writes the string `"null"` into every token count
/// it does not know. Its spans have no instrumentation scope, so the rule is
/// gated on its model-call span: kind `Llm` and span name `LlmGenerationSpan`.
/// Each of [`AGENTSPEC_NULL_KEYS`] whose value is exactly `"null"`
/// (case-sensitive) is consumed — no count, no `invalid_number` (an amendment
/// to rule 20) — and returned, so [`first_count`] skips exactly what this rule
/// consumed. Every other span keeps rule 20's behaviour and an empty list.
fn agentspec_null_tokens(
    bag: &mut AttrBag<'_>,
    kind: SpanKind,
    span_name: &str,
) -> Vec<&'static str> {
    if kind != SpanKind::Llm || span_name != AGENTSPEC_LLM_SPAN {
        return Vec::new();
    }
    let mut consumed = Vec::new();
    for &key in AGENTSPEC_NULL_KEYS {
        if bag.get(key).and_then(as_str) == Some("null") {
            bag.take(key);
            consumed.push(key);
        }
    }
    consumed
}

struct GeminiUsage {
    input: Option<i64>,
    output: Option<i64>,
    total: Option<i64>,
    cache_read: Option<i64>,
    reasoning: Option<i64>,
}

/// `usage_metadata` inside `gcp.vertex.agent.llm_response`.
///
/// `candidates_token_count` excludes thoughts. The attribute stays in place:
/// the ADK reader consumes it as the output payload.
fn gemini_usage(bag: &AttrBag<'_>, warnings: &mut Warnings) -> Option<GeminiUsage> {
    let value = bag.get("gcp.vertex.agent.llm_response")?;
    let json = crate::payload::decode_json_text(value, warnings)?;
    let object = json.get("usage_metadata")?.as_object()?;
    Some(GeminiUsage {
        input: detail_count(object, &["prompt_token_count"], warnings),
        output: detail_count(object, &["candidates_token_count"], warnings),
        total: detail_count(object, &["total_token_count"], warnings),
        cache_read: detail_count(object, &["cached_content_token_count"], warnings),
        reasoning: detail_count(object, &["thoughts_token_count"], warnings),
    })
}

/// Scoped counts (V4, R-PF-2), one per column they may fill. Read, not consumed:
/// [`take_count`] consumes the key that fills its column.
#[derive(Debug, Default)]
struct ScopedUsage {
    input: Option<Counted>,
    output: Option<Counted>,
    cache_read: Option<Counted>,
    reasoning: Option<Counted>,
}

/// One count and the key it came from.
#[derive(Debug, Clone, Copy)]
struct Counted {
    key: &'static str,
    value: i64,
}

/// V4 (D-IN-6): `llm.usage.*` on `llm` spans of the `voltagent` convention.
/// R-PF-2: the same keys on `llm` and `embedding` spans of scope `promptflow`,
/// where Prompt Flow writes them (its `llm.usage.total_tokens` is already a
/// TOTAL source).
///
/// Not rows in the tables above: OpenInference and OpenLLMetry use the `llm.`
/// namespace too, so only a `voltagent` or `promptflow` span reads these keys
/// (D-IN-23). The input includes the cache and the output the reasoning, like
/// the GenAI row of the token table, so nothing is added back. The root agent
/// span's `usage.*` (the sum of every step) stay in `attributes`: rule 3.
fn scoped_usage(
    bag: &AttrBag<'_>,
    kind: SpanKind,
    scope_name: &str,
    conventions: &[Convention],
    warnings: &mut Warnings,
) -> ScopedUsage {
    let scoped = match kind {
        SpanKind::Llm => conventions.contains(&Convention::Voltagent) || scope_name == "promptflow",
        SpanKind::Embedding => scope_name == "promptflow",
        _ => false,
    };
    if !scoped {
        return ScopedUsage::default();
    }
    ScopedUsage {
        input: one_count(bag, "llm.usage.prompt_tokens", warnings),
        output: one_count(bag, "llm.usage.completion_tokens", warnings),
        cache_read: one_count(bag, "llm.usage.cached_tokens", warnings),
        reasoning: one_count(bag, "llm.usage.reasoning_tokens", warnings),
    }
}

/// One count from one key, read but not consumed. As for a table source
/// (rule 20): an empty string is absent, and an unusable number is skipped,
/// left unread and warned.
fn one_count(bag: &AttrBag<'_>, key: &'static str, warnings: &mut Warnings) -> Option<Counted> {
    let value = bag.get(key)?;
    if as_str(value).is_some_and(str::is_empty) {
        return None;
    }
    match as_i64(value) {
        Ok(Some(value)) => Some(Counted { key, value }),
        Ok(None) => None,
        Err(InvalidNumber) => {
            warnings.add(Warning::InvalidNumber);
            None
        }
    }
}

/// The value of a count that fills its column, and consumes its key.
fn take_count(bag: &mut AttrBag<'_>, count: Option<Counted>) -> Option<i64> {
    let count = count?;
    bag.take(count.key);
    Some(count.value)
}

/// Time to first token, in nanoseconds, for any span kind.
///
/// `warnings` is not in the plan's sketch; a non-numeric candidate records
/// `invalid_number` and is skipped, matching rule 20.
///
/// `scope_name` is the span's instrumentation scope name (`""` when absent);
/// the Strands row is gated on it. `_conventions` is the conventions detected
/// on the span; no row reads it yet.
pub(crate) fn ttft(
    bag: &mut AttrBag<'_>,
    events: &[Event],
    start_time: i64,
    scope_name: &str,
    _conventions: &[Convention],
    warnings: &mut Warnings,
) -> Option<i64> {
    if let Some(nanos) = take(bag, attr::TTFT_NS, warnings, read_nanos) {
        return Some(nanos);
    }
    if let Some(nanos) = take(
        bag,
        "gen_ai.response.time_to_first_chunk",
        warnings,
        read_seconds,
    ) {
        return Some(nanos);
    }
    if let Some(nanos) = take(
        bag,
        "gen_ai.client.operation.time_to_first_chunk",
        warnings,
        read_seconds,
    ) {
        return Some(nanos);
    }
    // Strands writes milliseconds here (D-IN-5); no other emitter was seen.
    if scope_name.starts_with("strands")
        && let Some(nanos) = take(
            bag,
            "gen_ai.server.time_to_first_token",
            warnings,
            read_millis,
        )
    {
        return Some(nanos);
    }
    if let Some(nanos) = take(bag, "ai.response.msToFirstChunk", warnings, read_millis) {
        return Some(nanos);
    }
    if let Some(nanos) = take(bag, "ai.stream.msToFirstChunk", warnings, read_millis) {
        return Some(nanos);
    }
    if let Some(nanos) = take_instant(
        bag,
        "langfuse.observation.completion_start_time",
        start_time,
        warnings,
    ) {
        return Some(nanos);
    }
    if let Some(nanos) = take_instant(bag, "mastra.completion_start_time", start_time, warnings) {
        return Some(nanos);
    }
    event_ttft(events, start_time)
}

/// OpenInference marks the first token with one event.
const FIRST_TOKEN_EVENT: &str = "First Token Stream Event";
/// OpenLLMetry and Laminar record one event per streamed chunk.
const CHUNK_EVENTS: &[&str] = &[
    "gen_ai.content.completion.chunk",
    "llm.content.completion.chunk",
];

/// Event-based time to first token, after every attribute source (D-B1-4).
///
/// The OpenInference first-token event wins; otherwise the earliest chunk
/// event. Events are kept as they are.
fn event_ttft(events: &[Event], start_time: i64) -> Option<i64> {
    let earliest = |names: &[&str]| {
        events
            .iter()
            .filter(|event| names.contains(&event.name.as_str()))
            .map(|event| event.time_unix_nano)
            .min()
    };
    let time = earliest(&[FIRST_TOKEN_EVENT]).or_else(|| earliest(CHUNK_EVENTS))?;
    let time = i64::try_from(time).ok()?;
    match duration_since(time, start_time) {
        Read::Value(nanos) => Some(nanos),
        Read::Skip | Read::Invalid => None,
    }
}

struct LangfuseUsage {
    /// The input count and whether it already includes cache.
    input: Option<(i64, Inclusive)>,
    output: Option<i64>,
    total: Option<i64>,
    cache_read: Option<i64>,
    cache_write: Option<i64>,
    reasoning: Option<i64>,
}

fn fill_if_empty(slot: &mut Option<i64>, value: Option<i64>) {
    if slot.is_none()
        && let Some(value) = value
    {
        *slot = Some(value);
    }
}

fn fill_detail(slot: &mut Option<i64>, value: Option<i64>, used: &mut bool) {
    if slot.is_none()
        && let Some(value) = value
    {
        *slot = Some(value);
        *used = true;
    }
}

/// Langfuse `usage_details`, after the attribute sources.
///
/// Langfuse keys: `input` excludes cache. The OpenAI usage object that the
/// SDK's OpenAI wrapper copies (`prompt_tokens`, …) is read when `input` is
/// absent: `prompt_tokens` includes cache (D-B1-1). The attribute is consumed
/// only when a column is filled from it.
fn langfuse_usage(bag: &AttrBag<'_>, warnings: &mut Warnings) -> Option<LangfuseUsage> {
    let value = bag.get(USAGE_DETAILS)?;
    let json = crate::payload::decode_json_text(value, warnings)?;
    let object = json.as_object()?;
    let input = match detail_count(object, &["input"], warnings) {
        Some(input) => Some((input, Inclusive::No)),
        None => {
            detail_count(object, &["prompt_tokens"], warnings).map(|input| (input, Inclusive::Yes))
        }
    };
    Some(LangfuseUsage {
        input,
        output: detail_count(object, &["output", "completion_tokens"], warnings),
        total: detail_count(object, &["total", "total_tokens"], warnings),
        cache_read: detail_count(
            object,
            &["input_cached_tokens", "cache_read_input_tokens"],
            warnings,
        )
        .or_else(|| nested_count(object, "prompt_tokens_details", "cached_tokens", warnings)),
        cache_write: detail_count(object, &["cache_creation_input_tokens"], warnings),
        reasoning: detail_count(
            object,
            &["output_reasoning_tokens", "reasoning_tokens"],
            warnings,
        )
        .or_else(|| {
            nested_count(
                object,
                "completion_tokens_details",
                "reasoning_tokens",
                warnings,
            )
        }),
    })
}

/// `object[outer][inner]`, when `outer` is an object.
fn nested_count(
    object: &serde_json::Map<String, Json>,
    outer: &str,
    inner: &str,
    warnings: &mut Warnings,
) -> Option<i64> {
    let details = object.get(outer)?.as_object()?;
    detail_count(details, &[inner], warnings)
}

fn detail_count(
    object: &serde_json::Map<String, Json>,
    keys: &[&str],
    warnings: &mut Warnings,
) -> Option<i64> {
    for key in keys {
        let Some(value) = object.get(*key) else {
            continue;
        };
        return match json_count(Some(value)) {
            Ok(Some(count)) if count >= 0 => Some(count),
            Ok(Some(_)) | Err(InvalidNumber) => {
                warnings.add(Warning::InvalidNumber);
                None
            }
            Ok(None) => None,
        };
    }
    None
}

fn first_count(
    bag: &mut AttrBag<'_>,
    resource: &ResourceView<'_>,
    table: &[UsageSource],
    warnings: &mut Warnings,
    agentspec_null: &[&'static str],
) -> Option<(i64, Inclusive, Inclusive)> {
    for item in table {
        // D-IN-31 item 5: a "null" the Agent Spec rule consumed is absent.
        if agentspec_null.contains(&item.source.key) {
            continue;
        }
        if let Some(resolved) = first_i64(bag, resource, &[item.source], warnings) {
            return Some((
                resolved.value,
                item.input_includes_cache,
                item.output_includes_reasoning,
            ));
        }
    }
    None
}

/// The `anthropic` keys of `ai.response.providerMetadata` for one cache count:
/// the camelCase field, then the raw Anthropic `usage` field.
#[derive(Clone, Copy)]
struct ProviderCacheKeys {
    camel: &'static str,
    usage: &'static str,
}

const ANTHROPIC_CACHE_READ: ProviderCacheKeys = ProviderCacheKeys {
    camel: "cacheReadInputTokens",
    usage: "cache_read_input_tokens",
};

const ANTHROPIC_CACHE_WRITE: ProviderCacheKeys = ProviderCacheKeys {
    camel: "cacheCreationInputTokens",
    usage: "cache_creation_input_tokens",
};

/// Anthropic cache counts recorded only inside `ai.response.providerMetadata`.
///
/// Before Vercel v6 the cache counts are not usage attributes. v5 sends
/// `anthropic.cacheCreationInputTokens` and the raw `anthropic.usage` object
/// (D-B1-2). The attribute stays unread: it also carries provider fields that
/// are not token counts.
fn provider_cache_count(
    bag: &AttrBag<'_>,
    keys: ProviderCacheKeys,
    warnings: &mut Warnings,
) -> Option<i64> {
    let value = bag.get("ai.response.providerMetadata")?;
    let json = crate::payload::decode_json_text(value, warnings)?;
    match anthropic_count(&json, keys) {
        Ok(count) => count,
        Err(InvalidNumber) => {
            warnings.add(Warning::InvalidNumber);
            None
        }
    }
}

fn anthropic_count(json: &Json, keys: ProviderCacheKeys) -> Result<Option<i64>, InvalidNumber> {
    let Some(anthropic) = json.get("anthropic") else {
        return Ok(None);
    };
    if let Some(count) = json_count(anthropic.get(keys.camel))? {
        return Ok(Some(count));
    }
    json_count(
        anthropic
            .get("usage")
            .and_then(|usage| usage.get(keys.usage)),
    )
}

fn json_count(value: Option<&Json>) -> Result<Option<i64>, InvalidNumber> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        Json::Null => Ok(None),
        Json::Number(number) => number_count(number),
        Json::String(text) => as_i64(&AnyValue {
            value: Some(Value::StringValue(text.clone())),
        }),
        _ => Err(InvalidNumber),
    }
}

fn number_count(number: &serde_json::Number) -> Result<Option<i64>, InvalidNumber> {
    if let Some(value) = number.as_i64() {
        return Ok(Some(value));
    }
    let Some(value) = number.as_f64() else {
        return Err(InvalidNumber);
    };
    if !value.is_finite()
        || value.fract() != 0.0
        || value < i64::MIN as f64
        || value >= i64::MAX as f64
    {
        return Err(InvalidNumber);
    }
    Ok(Some(value as i64))
}

fn vercel_legacy(bag: &AttrBag<'_>, provider: Option<&str>) -> bool {
    provider == Some("anthropic")
        && bag.keys_with_prefix("ai.").next().is_some()
        && bag.keys_with_prefix(INPUT_TOKEN_DETAILS).next().is_none()
}

fn input_is_inclusive(semantics: Inclusive, legacy: bool) -> bool {
    match semantics {
        Inclusive::Yes => true,
        Inclusive::No => false,
        Inclusive::VercelLegacy => !legacy,
    }
}

fn output_is_inclusive(semantics: Inclusive) -> bool {
    match semantics {
        Inclusive::Yes | Inclusive::VercelLegacy => true,
        Inclusive::No => false,
    }
}

fn cache_sum(read: Option<i64>, write: Option<i64>) -> i64 {
    read.unwrap_or(0).saturating_add(write.unwrap_or(0))
}

fn no_cache_tokens(bag: &AttrBag<'_>, warnings: &mut Warnings) -> Option<i64> {
    let value = bag.get(NO_CACHE_TOKENS)?;
    match as_i64(value) {
        Ok(Some(number)) => Some(number),
        Ok(None) => None,
        Err(InvalidNumber) => {
            warnings.add(Warning::InvalidNumber);
            None
        }
    }
}

pub(crate) enum Read {
    Value(i64),
    Skip,
    Invalid,
}

pub(crate) fn take(
    bag: &mut AttrBag<'_>,
    key: &str,
    warnings: &mut Warnings,
    read: impl Fn(&AnyValue) -> Read,
) -> Option<i64> {
    let value = bag.get(key)?;
    match read(value) {
        Read::Value(nanos) => {
            bag.take(key);
            Some(nanos)
        }
        Read::Skip => None,
        Read::Invalid => {
            warnings.add(Warning::InvalidNumber);
            None
        }
    }
}

fn take_instant(
    bag: &mut AttrBag<'_>,
    key: &str,
    start_time: i64,
    warnings: &mut Warnings,
) -> Option<i64> {
    let value = bag.get(key)?;
    let read = match as_i64(value) {
        Ok(Some(instant)) => duration_since(instant, start_time),
        Ok(None) => Read::Skip,
        Err(InvalidNumber) => match as_str(value) {
            Some(text) => match parse_rfc3339(&unquoted(text)) {
                Ok(instant) => duration_since(instant, start_time),
                Err(_) => Read::Skip,
            },
            None => Read::Invalid,
        },
    };
    match read {
        Read::Value(nanos) => {
            bag.take(key);
            Some(nanos)
        }
        Read::Skip => None,
        Read::Invalid => {
            warnings.add(Warning::InvalidNumber);
            None
        }
    }
}

/// The Langfuse SDK JSON-encodes its attribute values, so an instant may
/// arrive as a JSON string literal (`"\"2025-01-01T00:00:00Z\""`).
fn unquoted(text: &str) -> std::borrow::Cow<'_, str> {
    if text.starts_with('"')
        && let Ok(inner) = serde_json::from_str::<String>(text)
    {
        return std::borrow::Cow::Owned(inner);
    }
    std::borrow::Cow::Borrowed(text)
}

fn read_nanos(value: &AnyValue) -> Read {
    match as_i64(value) {
        Ok(Some(nanos)) if nanos >= 0 => Read::Value(nanos),
        Ok(_) => Read::Skip,
        Err(InvalidNumber) => Read::Invalid,
    }
}

fn read_seconds(value: &AnyValue) -> Read {
    match as_f64(value) {
        Ok(Some(seconds)) if seconds >= 0.0 => match scale(seconds, 1_000_000_000.0) {
            Some(nanos) => Read::Value(nanos),
            None => Read::Skip,
        },
        Ok(_) => Read::Skip,
        Err(InvalidNumber) => Read::Invalid,
    }
}

pub(crate) fn read_millis(value: &AnyValue) -> Read {
    match as_i64(value) {
        Ok(Some(millis)) if millis >= 0 => match millis.checked_mul(1_000_000) {
            Some(nanos) => Read::Value(nanos),
            None => Read::Skip,
        },
        Ok(_) => Read::Skip,
        Err(InvalidNumber) => match as_f64(value) {
            Ok(Some(millis)) if millis >= 0.0 => match scale(millis, 1_000_000.0) {
                Some(nanos) => Read::Value(nanos),
                None => Read::Skip,
            },
            Ok(_) => Read::Skip,
            Err(InvalidNumber) => Read::Invalid,
        },
    }
}

fn scale(amount: f64, factor: f64) -> Option<i64> {
    let nanos = amount * factor;
    if !nanos.is_finite() {
        return None;
    }
    let rounded = nanos.round();
    if !(0.0..=i64::MAX as f64).contains(&rounded) {
        return None;
    }
    Some(rounded as i64)
}

fn duration_since(instant: i64, start_time: i64) -> Read {
    match instant.checked_sub(start_time) {
        Some(delta) if delta >= 0 => Read::Value(delta),
        _ => Read::Skip,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::common::v1::any_value::Value;
    use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};

    use crate::bag::Use;

    fn string_attr(key: &str, text: &str) -> KeyValue {
        KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(text.to_owned())),
            }),
            ..KeyValue::default()
        }
    }

    fn int_attr(key: &str, number: i64) -> KeyValue {
        KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue {
                value: Some(Value::IntValue(number)),
            }),
            ..KeyValue::default()
        }
    }

    fn double_attr(key: &str, number: f64) -> KeyValue {
        KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue {
                value: Some(Value::DoubleValue(number)),
            }),
            ..KeyValue::default()
        }
    }

    fn counted<'a>(
        attrs: &'a mut [KeyValue],
        kind: SpanKind,
        provider: Option<&str>,
    ) -> (Usage, Warnings, AttrBag<'a>) {
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(attrs, &mut warnings);
        let usage = usage(&mut bag, kind, "generate", provider, "", &[], &mut warnings);
        (usage, warnings, bag)
    }

    #[test]
    fn inclusive_sources_keep_the_reported_counts() {
        let mut attrs = [
            int_attr("llm.token_count.prompt", 9),
            int_attr("gen_ai.usage.input_tokens", 50),
            int_attr("gen_ai.usage.output_tokens", 10),
            int_attr("gen_ai.usage.cache_read.input_tokens", 20),
            int_attr("gen_ai.usage.cache_write.input_tokens", 5),
            int_attr("gen_ai.usage.audio.input_tokens", 4),
        ];
        let (usage, warnings, bag) = counted(&mut attrs, SpanKind::Llm, Some("anthropic"));
        assert_eq!(usage.input_tokens, Some(50));
        assert_eq!(usage.output_tokens, Some(10));
        assert_eq!(usage.cache_read_tokens, Some(20));
        assert_eq!(usage.cache_write_tokens, Some(5));
        assert_eq!(usage.total_tokens, Some(60));
        assert_eq!(warnings.to_attribute(), None);
        assert_eq!(bag.state("gen_ai.usage.input_tokens"), Some(Use::Consumed));
        assert_eq!(bag.state("llm.token_count.prompt"), Some(Use::Unread));
        assert_eq!(
            bag.state("gen_ai.usage.audio.input_tokens"),
            Some(Use::Unread)
        );
    }

    #[test]
    fn langfuse_usage_details_excludes_cache_and_loses_to_an_attribute() {
        let mut attrs = [string_attr(
            "langfuse.observation.usage_details",
            r#"{"input":100,"output":20,"input_cached_tokens":40,"cache_creation_input_tokens":10,"output_reasoning_tokens":5,"total":160}"#,
        )];
        let (usage, warnings, bag) = counted(&mut attrs, SpanKind::Llm, None);
        assert_eq!(usage.input_tokens, Some(150));
        assert_eq!(usage.cache_read_tokens, Some(40));
        assert_eq!(usage.cache_write_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.reasoning_tokens, Some(5));
        assert_eq!(usage.total_tokens, Some(160));
        assert_eq!(warnings.to_attribute(), None);
        assert_eq!(
            bag.state("langfuse.observation.usage_details"),
            Some(Use::Consumed)
        );

        let mut attrs = [string_attr(
            "langfuse.observation.usage_details",
            r#"{"cache_read_input_tokens":7,"reasoning_tokens":3,"output":4}"#,
        )];
        let (usage, _, _) = counted(&mut attrs, SpanKind::Llm, None);
        assert_eq!(usage.cache_read_tokens, Some(7));
        assert_eq!(usage.reasoning_tokens, Some(3));
        assert_eq!(usage.output_tokens, Some(4));
        assert_eq!(usage.input_tokens, None);

        let mut attrs = [
            int_attr("gen_ai.usage.input_tokens", 12),
            string_attr(
                "langfuse.observation.usage_details",
                r#"{"input":100,"output":20}"#,
            ),
        ];
        let (usage, _, bag) = counted(&mut attrs, SpanKind::Llm, None);
        assert_eq!(usage.input_tokens, Some(12));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(
            bag.state("langfuse.observation.usage_details"),
            Some(Use::Consumed)
        );

        let mut attrs = [string_attr(
            "langfuse.observation.usage_details",
            r#"{"input":-3,"input_cached_tokens":null,"cache_read_input_tokens":9}"#,
        )];
        let (usage, warnings, bag) = counted(&mut attrs, SpanKind::Llm, None);
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.cache_read_tokens, None);
        assert_eq!(
            warnings.to_attribute().as_deref(),
            Some("[\"invalid_number\"]")
        );
        assert_eq!(
            bag.state("langfuse.observation.usage_details"),
            Some(Use::Unread)
        );
    }

    #[test]
    fn gemini_usage_metadata_adds_thoughts_unless_gen_ai_already_counted() {
        let response = r#"{"usage_metadata":{"prompt_token_count":100,"candidates_token_count":20,"thoughts_token_count":8,"total_token_count":128}}"#;
        let mut attrs = [string_attr("gcp.vertex.agent.llm_response", response)];
        let (usage, warnings, bag) = counted(&mut attrs, SpanKind::Llm, None);
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(28));
        assert_eq!(usage.reasoning_tokens, Some(8));
        assert_eq!(usage.total_tokens, Some(128));
        assert_eq!(warnings.to_attribute(), None);
        assert_eq!(
            bag.state("gcp.vertex.agent.llm_response"),
            Some(Use::Unread)
        );

        let mut attrs = [
            int_attr("gen_ai.usage.output_tokens", 30),
            int_attr("gen_ai.usage.reasoning.output_tokens", 8),
            string_attr("gcp.vertex.agent.llm_response", response),
        ];
        let (usage, _, _) = counted(&mut attrs, SpanKind::Llm, None);
        assert_eq!(usage.output_tokens, Some(30));
        assert_eq!(usage.reasoning_tokens, Some(8));
        assert_eq!(usage.input_tokens, Some(100));
    }

    #[test]
    fn openinference_counts_are_inclusive() {
        let mut attrs = [
            int_attr("llm.token_count.prompt", 30),
            int_attr("llm.token_count.completion", 8),
            int_attr("llm.token_count.prompt_details.cache_read", 12),
            int_attr("llm.token_count.prompt_details.audio", 3),
        ];
        let (usage, warnings, bag) = counted(&mut attrs, SpanKind::Embedding, None);
        assert_eq!(usage.input_tokens, Some(30));
        assert_eq!(usage.output_tokens, Some(8));
        assert_eq!(usage.cache_read_tokens, Some(12));
        assert_eq!(usage.total_tokens, Some(38));
        assert_eq!(warnings.to_attribute(), None);
        assert_eq!(
            bag.state("llm.token_count.prompt_details.audio"),
            Some(Use::Unread)
        );
    }

    #[test]
    fn vercel_legacy_input_is_exclusive_only_without_token_details() {
        let mut attrs = [
            int_attr("ai.usage.inputTokens", 100),
            int_attr("ai.usage.cachedInputTokens", 40),
            int_attr("ai.usage.outputTokens", 20),
        ];
        let (usage, warnings, _) = counted(&mut attrs, SpanKind::Llm, Some("anthropic"));
        assert_eq!(usage.input_tokens, Some(140));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.cache_read_tokens, Some(40));
        assert_eq!(usage.total_tokens, Some(160));
        assert_eq!(warnings.to_attribute(), None);

        let (usage, warnings, _) = counted(&mut attrs, SpanKind::Llm, Some("openai"));
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(warnings.to_attribute(), None);

        let mut detailed = attrs.to_vec();
        detailed.push(int_attr("ai.usage.inputTokenDetails.cacheReadTokens", 40));
        let (usage, _, _) = counted(&mut detailed, SpanKind::Llm, Some("anthropic"));
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.cache_read_tokens, Some(40));
    }

    #[test]
    fn anthropic_cache_write_comes_from_provider_metadata_when_no_attribute_does() {
        let metadata = r#"{"anthropic":{"cacheCreationInputTokens":20,"usage":{"cache_creation_input_tokens":99}}}"#;
        let mut attrs = [
            string_attr("ai.model.provider", "anthropic"),
            int_attr("ai.usage.inputTokens", 100),
            int_attr("ai.usage.outputTokens", 10),
            string_attr("ai.response.providerMetadata", metadata),
        ];
        let (usage, warnings, bag) = counted(&mut attrs, SpanKind::Llm, Some("anthropic"));
        assert_eq!(usage.cache_write_tokens, Some(20));
        assert_eq!(usage.input_tokens, Some(120));
        assert_eq!(warnings.to_attribute(), None);
        assert_eq!(bag.state("ai.response.providerMetadata"), Some(Use::Unread));

        let nested = r#"{"anthropic":{"usage":{"cache_creation_input_tokens":8}}}"#;
        let mut attrs = [
            int_attr("ai.usage.inputTokens", 100),
            string_attr("ai.response.providerMetadata", nested),
        ];
        let (usage, _, _) = counted(&mut attrs, SpanKind::Llm, Some("anthropic"));
        assert_eq!(usage.cache_write_tokens, Some(8));
        assert_eq!(usage.input_tokens, Some(108));

        let mut with_attribute = attrs.to_vec();
        with_attribute.push(int_attr("ai.usage.inputTokenDetails.cacheWriteTokens", 3));
        let (usage, _, bag) = counted(&mut with_attribute, SpanKind::Llm, Some("anthropic"));
        assert_eq!(usage.cache_write_tokens, Some(3));
        assert_eq!(bag.state("ai.response.providerMetadata"), Some(Use::Unread));
    }

    #[test]
    fn a_vercel_span_adds_cache_back_onto_mirrored_gen_ai_input() {
        let mut attrs = [
            string_attr("ai.model.provider", "anthropic"),
            int_attr("gen_ai.usage.input_tokens", 100),
            int_attr("ai.usage.inputTokens", 100),
            int_attr("ai.usage.cachedInputTokens", 40),
        ];
        let (usage, _, bag) = counted(&mut attrs, SpanKind::Llm, Some("anthropic"));
        assert_eq!(usage.input_tokens, Some(140));
        assert_eq!(bag.state("gen_ai.usage.input_tokens"), Some(Use::Consumed));
        assert_eq!(bag.state("ai.usage.inputTokens"), Some(Use::Unread));
    }

    #[test]
    fn no_cache_tokens_build_an_inclusive_input() {
        let mut attrs = [
            int_attr(NO_CACHE_TOKENS, 100),
            int_attr("ai.usage.inputTokenDetails.cacheReadTokens", 20),
            int_attr("ai.usage.inputTokenDetails.cacheWriteTokens", 10),
            int_attr("ai.usage.outputTokens", 40),
            int_attr("ai.usage.outputTokenDetails.reasoningTokens", 15),
        ];
        let (usage, warnings, bag) = counted(&mut attrs, SpanKind::Llm, Some("anthropic"));
        assert_eq!(usage.input_tokens, Some(130));
        assert_eq!(usage.output_tokens, Some(40));
        assert_eq!(usage.reasoning_tokens, Some(15));
        assert_eq!(usage.total_tokens, Some(170));
        assert_eq!(warnings.to_attribute(), None);
        assert_eq!(bag.state(NO_CACHE_TOKENS), Some(Use::Consumed));

        let mut attrs = [
            int_attr("ai.usage.inputTokens", 130),
            int_attr(NO_CACHE_TOKENS, 100),
            int_attr("ai.usage.inputTokenDetails.cacheReadTokens", 20),
        ];
        let (usage, _, bag) = counted(&mut attrs, SpanKind::Llm, Some("openai"));
        assert_eq!(usage.input_tokens, Some(130));
        assert_eq!(bag.state(NO_CACHE_TOKENS), Some(Use::Unread));
    }

    #[test]
    fn the_safety_net_adds_cache_back_and_keeps_a_reported_total() {
        let mut attrs = [
            int_attr("gen_ai.usage.input_tokens", 10),
            int_attr("gen_ai.usage.cache_read.input_tokens", 40),
            int_attr("gen_ai.usage.cache_write.input_tokens", 10),
            int_attr("gen_ai.usage.output_tokens", 5),
        ];
        let (usage, warnings, _) = counted(&mut attrs, SpanKind::Llm, None);
        assert_eq!(usage.input_tokens, Some(60));
        assert_eq!(usage.output_tokens, Some(5));
        assert_eq!(usage.total_tokens, Some(65));
        assert!(warnings.contains(Warning::InputExcludesCache));

        let mut with_total = attrs.to_vec();
        with_total.push(int_attr("gen_ai.usage.total_tokens", 99));
        let (usage, warnings, _) = counted(&mut with_total, SpanKind::Llm, None);
        assert_eq!(usage.input_tokens, Some(60));
        assert_eq!(usage.total_tokens, Some(99));
        assert!(warnings.contains(Warning::InputExcludesCache));
    }

    #[test]
    fn token_arithmetic_saturates() {
        let mut attrs = [
            int_attr("ai.usage.inputTokens", i64::MAX),
            int_attr("ai.usage.cachedInputTokens", 1),
            int_attr("ai.usage.outputTokens", 1),
        ];
        let (usage, _, _) = counted(&mut attrs, SpanKind::Llm, Some("anthropic"));
        assert_eq!(usage.input_tokens, Some(i64::MAX));
        assert_eq!(usage.total_tokens, Some(i64::MAX));

        let mut attrs = [
            int_attr("gen_ai.usage.input_tokens", 1),
            int_attr("gen_ai.usage.cache_read.input_tokens", i64::MAX),
            int_attr("gen_ai.usage.output_tokens", 1),
        ];
        let (usage, warnings, _) = counted(&mut attrs, SpanKind::Llm, None);
        assert_eq!(usage.input_tokens, Some(i64::MAX));
        assert_eq!(usage.total_tokens, Some(i64::MAX));
        assert!(warnings.contains(Warning::InputExcludesCache));
    }

    #[test]
    fn other_kinds_leave_usage_attributes_unread() {
        let mut attrs = [
            int_attr("gen_ai.usage.input_tokens", 99),
            int_attr("gen_ai.usage.output_tokens", 5),
        ];
        let (usage, _, bag) = counted(&mut attrs, SpanKind::Chain, None);
        assert_eq!(usage, Usage::default());
        assert_eq!(bag.state("gen_ai.usage.input_tokens"), Some(Use::Unread));
        assert_eq!(bag.state("gen_ai.usage.output_tokens"), Some(Use::Unread));
    }

    #[test]
    fn voltagent_counts_fill_their_columns_and_are_consumed() {
        // V4 (D-IN-6): input includes cache, output includes reasoning, so
        // nothing is added back.
        const VOLTAGENT: &[Convention] = &[Convention::Voltagent];
        let mut attrs = [
            int_attr("llm.usage.prompt_tokens", 131),
            int_attr("llm.usage.completion_tokens", 12),
            int_attr("llm.usage.cached_tokens", 64),
            int_attr("llm.usage.reasoning_tokens", 4),
        ];
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        let counts = usage(
            &mut bag,
            SpanKind::Llm,
            "",
            None,
            "@voltagent/core",
            VOLTAGENT,
            &mut warnings,
        );
        assert_eq!(counts.input_tokens, Some(131));
        assert_eq!(counts.output_tokens, Some(12));
        assert_eq!(counts.cache_read_tokens, Some(64));
        assert_eq!(counts.reasoning_tokens, Some(4));
        for key in [
            "llm.usage.prompt_tokens",
            "llm.usage.completion_tokens",
            "llm.usage.cached_tokens",
            "llm.usage.reasoning_tokens",
        ] {
            assert_eq!(bag.state(key), Some(Use::Consumed), "{key}");
        }
    }

    #[test]
    fn a_voltagent_key_that_does_not_fill_its_column_stays_unread() {
        const VOLTAGENT: &[Convention] = &[Convention::Voltagent];
        // The generic `gen_ai.usage.input_tokens` wins the input column, so
        // `llm.usage.prompt_tokens` stays unread.
        let mut attrs = [
            int_attr("gen_ai.usage.input_tokens", 50),
            int_attr("llm.usage.prompt_tokens", 131),
            int_attr("llm.usage.completion_tokens", 12),
        ];
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        let counts = usage(
            &mut bag,
            SpanKind::Llm,
            "",
            None,
            "",
            VOLTAGENT,
            &mut warnings,
        );
        assert_eq!(counts.input_tokens, Some(50));
        assert_eq!(counts.output_tokens, Some(12));
        assert_eq!(bag.state("gen_ai.usage.input_tokens"), Some(Use::Consumed));
        assert_eq!(bag.state("llm.usage.prompt_tokens"), Some(Use::Unread));
        assert_eq!(
            bag.state("llm.usage.completion_tokens"),
            Some(Use::Consumed)
        );
    }

    #[test]
    fn prompt_flow_counts_read_llm_and_embedding_spans() {
        let mut attrs = [int_attr("llm.usage.prompt_tokens", 7)];
        for (kind, scope, filled) in [
            (SpanKind::Llm, "promptflow", true),
            (SpanKind::Embedding, "promptflow", true),
            (SpanKind::Embedding, "", false),
            (SpanKind::Chain, "promptflow", false),
        ] {
            let mut warnings = Warnings::default();
            let mut bag = AttrBag::new(&mut attrs, &mut warnings);
            let counts = usage(&mut bag, kind, "", None, scope, &[], &mut warnings);
            let key = "llm.usage.prompt_tokens";
            if filled {
                assert_eq!(counts.input_tokens, Some(7), "{kind:?} {scope}");
                assert_eq!(bag.state(key), Some(Use::Consumed), "{kind:?} {scope}");
            } else {
                assert_eq!(counts, Usage::default(), "{kind:?} {scope}");
                assert_eq!(bag.state(key), Some(Use::Unread), "{kind:?} {scope}");
            }
        }
    }

    #[test]
    fn voltagent_counts_need_the_convention_and_an_llm_span() {
        // Without `voltagent` the keys are OpenInference's `llm.` namespace
        // and stay unread (D-IN-23).
        let mut attrs = [
            int_attr("llm.usage.prompt_tokens", 131),
            string_attr("llm.usage.completion_tokens", ""),
        ];
        for conventions in [&[][..], &[Convention::Openinference][..]] {
            let mut warnings = Warnings::default();
            let mut bag = AttrBag::new(&mut attrs, &mut warnings);
            let counts = usage(
                &mut bag,
                SpanKind::Llm,
                "",
                None,
                "",
                conventions,
                &mut warnings,
            );
            assert_eq!(counts.input_tokens, None, "{conventions:?}");
            assert_eq!(bag.state("llm.usage.prompt_tokens"), Some(Use::Unread));
        }
        // A VoltAgent agent span reads no counts: its `usage.*` are the sum of
        // every step (rule 3), and it is not `llm`.
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        let counts = usage(
            &mut bag,
            SpanKind::Agent,
            "",
            None,
            "@voltagent/core",
            &[Convention::Voltagent],
            &mut warnings,
        );
        assert_eq!(counts, Usage::default());
        assert_eq!(bag.state("llm.usage.prompt_tokens"), Some(Use::Unread));
        // An empty count is absent.
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        let counts = usage(
            &mut bag,
            SpanKind::Llm,
            "",
            None,
            "@voltagent/core",
            &[Convention::Voltagent],
            &mut warnings,
        );
        assert_eq!(counts.output_tokens, None);
        assert_eq!(bag.state("llm.usage.completion_tokens"), Some(Use::Unread));
    }

    #[test]
    fn ttft_conversions_skip_negative_values() {
        let start = 1_767_225_600_000_000_000;
        let mut attrs = [double_attr("gen_ai.response.time_to_first_chunk", 0.25)];
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        assert_eq!(
            ttft(&mut bag, &[], start, "", &[], &mut warnings),
            Some(250_000_000)
        );
        assert_eq!(
            bag.state("gen_ai.response.time_to_first_chunk"),
            Some(Use::Consumed)
        );

        let mut attrs = [
            int_attr(attr::TTFT_NS, -5),
            double_attr("gen_ai.response.time_to_first_chunk", 1.5),
        ];
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        assert_eq!(
            ttft(&mut bag, &[], start, "", &[], &mut warnings),
            Some(1_500_000_000)
        );
        assert_eq!(bag.state(attr::TTFT_NS), Some(Use::Unread));

        let mut attrs = [int_attr("ai.response.msToFirstChunk", 2)];
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        assert_eq!(
            ttft(&mut bag, &[], start, "", &[], &mut warnings),
            Some(2_000_000)
        );

        let mut attrs = [double_attr("ai.stream.msToFirstChunk", 0.5)];
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        assert_eq!(
            ttft(&mut bag, &[], start, "", &[], &mut warnings),
            Some(500_000)
        );

        let mut attrs = [string_attr(
            "langfuse.observation.completion_start_time",
            "2026-01-01T00:00:00.250000000Z",
        )];
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        assert_eq!(
            ttft(&mut bag, &[], start, "", &[], &mut warnings),
            Some(250_000_000)
        );

        let mut attrs = [int_attr(
            "langfuse.observation.completion_start_time",
            start - 1,
        )];
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        assert_eq!(ttft(&mut bag, &[], start, "", &[], &mut warnings), None);
        assert_eq!(
            bag.state("langfuse.observation.completion_start_time"),
            Some(Use::Unread)
        );
        assert_eq!(warnings.to_attribute(), None);
    }

    #[test]
    fn strands_time_to_first_token_is_milliseconds_under_its_scope() {
        let start = 1_767_225_600_000_000_000;
        let mut attrs = [int_attr("gen_ai.server.time_to_first_token", 350)];
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        assert_eq!(
            ttft(
                &mut bag,
                &[],
                start,
                "strands.telemetry.tracer",
                &[],
                &mut warnings
            ),
            Some(350_000_000)
        );
        assert_eq!(
            bag.state("gen_ai.server.time_to_first_token"),
            Some(Use::Consumed)
        );

        // Another scope leaves the key unread.
        for scope in ["", "semantic_kernel.utils.telemetry.agent_diagnostics"] {
            let mut bag = AttrBag::new(&mut attrs, &mut warnings);
            assert_eq!(
                ttft(&mut bag, &[], start, scope, &[], &mut warnings),
                None,
                "{scope}"
            );
            assert_eq!(
                bag.state("gen_ai.server.time_to_first_token"),
                Some(Use::Unread)
            );
        }
    }

    #[test]
    fn mastra_completion_start_time_is_an_instant() {
        let start = 1_767_225_600_000_000_000;
        let mut attrs = [string_attr(
            "mastra.completion_start_time",
            "2026-01-01T00:00:00.250000000Z",
        )];
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        assert_eq!(
            ttft(&mut bag, &[], start, "", &[], &mut warnings),
            Some(250_000_000)
        );
        assert_eq!(
            bag.state("mastra.completion_start_time"),
            Some(Use::Consumed)
        );

        // An instant before the span start gives no ttft and stays unread.
        let mut attrs = [string_attr(
            "mastra.completion_start_time",
            "2025-12-31T23:59:59.750000000Z",
        )];
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        assert_eq!(ttft(&mut bag, &[], start, "", &[], &mut warnings), None);
        assert_eq!(bag.state("mastra.completion_start_time"), Some(Use::Unread));
        assert_eq!(warnings.to_attribute(), None);
    }

    #[test]
    fn output_without_reasoning_can_be_exclusive() {
        let mut output: Option<i64> = Some(10);
        let reasoning: Option<i64> = Some(7);
        if let (Some(value), Some(extra)) = (output, reasoning)
            && !output_is_inclusive(Inclusive::No)
        {
            output = Some(value.saturating_add(extra));
        }
        assert_eq!(output, Some(17));
        assert!(output_is_inclusive(Inclusive::Yes));
        assert!(!input_is_inclusive(Inclusive::No, false));
        assert!(!input_is_inclusive(Inclusive::VercelLegacy, true));
        assert!(input_is_inclusive(Inclusive::VercelLegacy, false));
    }

    #[test]
    fn the_genai_ttft_wins_over_the_langfuse_completion_start() {
        // A `llm_request`-shaped span: both keys are set, and the GenAI value
        // (seconds) is the one read, in nanoseconds. The Langfuse key stays unread.
        let start = 1_767_225_600_000_000_000;
        let mut attrs = [
            double_attr("gen_ai.response.time_to_first_chunk", 0.25),
            string_attr(
                "langfuse.observation.completion_start_time",
                "2026-01-01T00:00:01Z",
            ),
        ];
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        assert_eq!(
            ttft(&mut bag, &[], start, "livekit-agents", &[], &mut warnings),
            Some(250_000_000)
        );
        assert_eq!(
            bag.state("langfuse.observation.completion_start_time"),
            Some(Use::Unread)
        );
    }

    #[test]
    fn promptflow_llm_counts_fill_their_columns_and_are_consumed() {
        // R-PF-2: the same keys as VoltAgent's, on an `llm` span of scope `promptflow`.
        let mut attrs = [
            int_attr("llm.usage.prompt_tokens", 131),
            int_attr("llm.usage.completion_tokens", 12),
        ];
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        let counts = usage(
            &mut bag,
            SpanKind::Llm,
            "",
            None,
            "promptflow",
            &[],
            &mut warnings,
        );
        assert_eq!(counts.input_tokens, Some(131));
        assert_eq!(counts.output_tokens, Some(12));
        assert_eq!(bag.state("llm.usage.prompt_tokens"), Some(Use::Consumed));
        assert_eq!(
            bag.state("llm.usage.completion_tokens"),
            Some(Use::Consumed)
        );
    }

    #[test]
    fn promptflow_counts_need_an_llm_span_and_its_scope() {
        let mut attrs = [
            int_attr("llm.usage.prompt_tokens", 131),
            int_attr("llm.usage.completion_tokens", 12),
        ];
        // Another scope, and a non-`llm` kind of the same scope, read nothing.
        for (kind, scope) in [
            (SpanKind::Llm, "other.scope"),
            (SpanKind::Span, "promptflow"),
            (SpanKind::Tool, "promptflow"),
        ] {
            let mut warnings = Warnings::default();
            let mut bag = AttrBag::new(&mut attrs, &mut warnings);
            let counts = usage(&mut bag, kind, "", None, scope, &[], &mut warnings);
            assert_eq!(counts.input_tokens, None, "{kind:?} {scope}");
            assert_eq!(counts.output_tokens, None, "{kind:?} {scope}");
            assert_eq!(bag.state("llm.usage.prompt_tokens"), Some(Use::Unread));
        }
    }

    #[test]
    fn agentspec_null_tokens_are_absent_without_warning() {
        // D-IN-31 item 5: Agent Spec's spans have no scope, so the rule is
        // gated on its model-call span name. "null" means absent: consumed,
        // no count, no invalid_number.
        let mut attrs = [
            string_attr("llm.token_count.prompt", "null"),
            string_attr("llm.token_count.completion", "null"),
            string_attr("llm.token_count.total", "null"),
            string_attr("llm.token_count.prompt_details.cache_read", "null"),
            string_attr("llm.token_count.prompt_details.cache_write", "null"),
            string_attr("llm.token_count.completion_details.reasoning", "null"),
        ];
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        let counts = usage(
            &mut bag,
            SpanKind::Llm,
            AGENTSPEC_LLM_SPAN,
            None,
            "",
            &[],
            &mut warnings,
        );
        assert_eq!(counts, Usage::default());
        assert_eq!(warnings.to_attribute(), None);
        for key in AGENTSPEC_NULL_KEYS {
            assert_eq!(bag.state(key), Some(Use::Consumed), "{key}");
        }
    }

    #[test]
    fn agentspec_numeric_tokens_are_read() {
        let mut attrs = [
            int_attr("llm.token_count.prompt", 82),
            int_attr("llm.token_count.completion", 17),
        ];
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        let counts = usage(
            &mut bag,
            SpanKind::Llm,
            AGENTSPEC_LLM_SPAN,
            None,
            "",
            &[],
            &mut warnings,
        );
        assert_eq!(counts.input_tokens, Some(82));
        assert_eq!(counts.output_tokens, Some(17));
        assert_eq!(counts.total_tokens, Some(99));
        assert_eq!(warnings.to_attribute(), None);
    }

    #[test]
    fn null_tokens_on_another_span_still_warn() {
        // `counted` passes the span name `generate`: rule 20 applies, so the
        // values stay unread and invalid_number is recorded.
        let mut attrs = [
            string_attr("llm.token_count.prompt", "null"),
            string_attr("llm.token_count.completion", "null"),
            string_attr("llm.token_count.total", "null"),
            string_attr("llm.token_count.prompt_details.cache_read", "null"),
            string_attr("llm.token_count.prompt_details.cache_write", "null"),
            string_attr("llm.token_count.completion_details.reasoning", "null"),
        ];
        let (counts, warnings, bag) = counted(&mut attrs, SpanKind::Llm, None);
        assert_eq!(counts, Usage::default());
        assert_eq!(
            warnings.to_attribute().as_deref(),
            Some("[\"invalid_number\"]")
        );
        for key in AGENTSPEC_NULL_KEYS {
            assert_eq!(bag.state(key), Some(Use::Unread), "{key}");
        }
    }

    #[test]
    fn null_tokens_consumed_earlier_on_another_span_still_warn() {
        // Another stage consumed `llm.token_count.prompt` before usage ran. The
        // Agent Spec rule does not run on this span, so rule 20 still applies to
        // that key: it is an invalid number, not an absent count.
        let mut attrs = [string_attr("llm.token_count.prompt", "null")];
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&mut attrs, &mut warnings);
        bag.take("llm.token_count.prompt");
        let counts = usage(
            &mut bag,
            SpanKind::Llm,
            "generate",
            None,
            "",
            &[],
            &mut warnings,
        );
        assert_eq!(counts, Usage::default());
        assert_eq!(
            warnings.to_attribute().as_deref(),
            Some("[\"invalid_number\"]")
        );
    }
}
