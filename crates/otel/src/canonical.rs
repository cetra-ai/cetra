//! Single-pass canonical validator and preview extractor for compact OTel GenAI
//! `gen_ai.input.messages`, `gen_ai.output.messages`, and `gen_ai.system_instructions`.

use crate::payload::PREVIEW_SCALARS;

const ROLE_KEY: &[u8] = b"\"role\":";
const NAME_PREFIX: &[u8] = b",\"name\":";
const PARTS_PREFIX: &[u8] = b",\"parts\":[";
const FINISH_REASON_PREFIX: &[u8] = b",\"finish_reason\":";
const TEXT_PART_PREFIX: &[u8] = b"{\"type\":\"text\",\"content\":";
const REASONING_PART_PREFIX: &[u8] = b"{\"type\":\"reasoning\",\"content\":";
const CONTENT_FIRST_PREFIX: &[u8] = b"{\"content\":";
const CONTENT_FIRST_SUFFIX: &[u8] = b",\"type\":\"text\"}";

/// Exact lower bound on the byte length of any `data:<mime>;base64,<payload>` URI
/// whose decoded body can be at least `media_min_bytes` bytes (empty MIME is allowed).
pub(crate) fn min_data_uri_len(media_min_bytes: usize) -> usize {
    13usize.saturating_add(media_min_bytes.saturating_mul(4).div_ceil(3))
}

fn contains_potential_data_uri(bytes: &[u8], media_min_bytes: usize) -> bool {
    bytes.len() >= min_data_uri_len(media_min_bytes)
        && memchr::memmem::find(bytes, b"data:").is_some()
}

/// Returns a bitmask whose lowest set bit (`trailing_zeros() >> 3`) identifies
/// the first byte `k` in little-endian `word` that is `< 0x20`, `b'"'`, or `b'\\'`.
/// Returns `0` iff no byte in `word` is special.
#[inline]
fn word_has_json_special_mask(word: u64) -> u64 {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    const QUOTE: u64 = LO * (b'"' as u64);
    const BSLASH: u64 = LO * (b'\\' as u64);
    // Byte < 0x20: (word - 0x20*LO) & !word & HI != 0
    let has_ctrl = word.wrapping_sub(LO * 0x20) & !word & HI;
    let q = word ^ QUOTE;
    let has_quote = q.wrapping_sub(LO) & !q & HI;
    let b = word ^ BSLASH;
    let has_bslash = b.wrapping_sub(LO) & !b & HI;
    has_ctrl | has_quote | has_bslash
}

/// Scans a canonical compact JSON string starting at the opening `"` at `pos`.
///
/// Rejects (`None`) any unescaped byte `< 0x20`, and accepts only `\"`, `\\`,
/// `\b`, `\f`, `\n`, `\r`, `\t` escapes (rejecting `\/` and `\uXXXX` so `serde_json`
/// formatting stays 100% byte-identical). Returns the index right after the closing `"`.
fn scan_canonical_json_string(bytes: &[u8], mut pos: usize) -> Option<usize> {
    if bytes.get(pos) != Some(&b'"') {
        return None;
    }
    pos += 1;
    while pos < bytes.len() {
        while let Some(chunk) = bytes.get(pos..pos + 8) {
            let word = u64::from_le_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
            let mask = word_has_json_special_mask(word);
            if mask != 0 {
                pos += (mask.trailing_zeros() as usize) >> 3;
                break;
            }
            pos += 8;
        }
        if pos >= bytes.len() {
            return None;
        }
        let byte = bytes[pos];
        if byte == b'"' {
            return Some(pos + 1);
        }
        if byte < 0x20 {
            return None;
        }
        if byte == b'\\' {
            pos += 1;
            let esc = *bytes.get(pos)?;
            if !matches!(esc, b'"' | b'\\' | b'b' | b'f' | b'n' | b'r' | b't') {
                return None;
            }
        }
        pos += 1;
    }
    None
}

/// Returns the prefix of `text` containing at most `max_scalars` Unicode scalar values.
pub(crate) fn cut_preview_slice(text: &str, max_scalars: usize) -> &str {
    if text.len() <= max_scalars {
        return text;
    }
    if text.as_bytes()[..max_scalars].is_ascii() {
        return &text[..max_scalars];
    }
    let end = text
        .char_indices()
        .nth(max_scalars)
        .map_or(text.len(), |(idx, _)| idx);
    &text[..end]
}

fn unescape_preview(raw_slices: &[&str], max_scalars: usize) -> String {
    if raw_slices.len() == 1 {
        let prefix = cut_preview_slice(raw_slices[0], max_scalars);
        if memchr::memchr(b'\\', prefix.as_bytes()).is_none() {
            return prefix.to_owned();
        }
    }
    let mut out = String::new();
    let mut count = 0usize;
    for (idx, raw) in raw_slices.iter().enumerate() {
        if idx > 0 {
            if count >= max_scalars {
                break;
            }
            out.push('\n');
            count += 1;
        }
        if count >= max_scalars {
            break;
        }
        let bytes = raw.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() && count < max_scalars {
            let byte = bytes[i];
            if byte == b'\\' {
                i += 1;
                let ch = match bytes.get(i).copied() {
                    Some(b'"') => '"',
                    Some(b'\\') => '\\',
                    Some(b'b') => '\x08',
                    Some(b'f') => '\x0C',
                    Some(b'n') => '\n',
                    Some(b'r') => '\r',
                    Some(b't') => '\t',
                    _ => break,
                };
                out.push(ch);
                i += 1;
                count += 1;
            } else if byte < 0x80 {
                out.push(byte as char);
                i += 1;
                count += 1;
            } else {
                let Some(ch) = raw[i..].chars().next() else {
                    break;
                };
                out.push(ch);
                i += ch.len_utf8();
                count += 1;
            }
        }
    }
    out
}

pub(crate) struct CanonicalMessages {
    pub preview: Option<String>,
    pub is_empty_assistant: bool,
    pub has_missing_finish_reason: bool,
}

/// Validates and extracts preview metadata from compact canonical OTel GenAI messages.
pub(crate) fn try_canonical_messages(
    text: &str,
    is_input: bool,
    max_bytes: usize,
    media_min_bytes: usize,
) -> Option<CanonicalMessages> {
    let bytes = text.as_bytes();
    if bytes.len() > max_bytes
        || bytes.len() < 2
        || bytes[0] != b'['
        || bytes[bytes.len() - 1] != b']'
        || contains_potential_data_uri(bytes, media_min_bytes)
    {
        return None;
    }
    if bytes == b"[]" {
        return Some(CanonicalMessages {
            preview: None,
            is_empty_assistant: false,
            has_missing_finish_reason: false,
        });
    }

    let mut pos = 1usize;
    let mut msg_count = 0usize;
    let mut is_empty_assistant;
    let mut has_missing_finish_reason = false;
    let mut saw_user = false;
    let mut last_user_texts: Vec<&str> = Vec::new();
    let mut last_msg_texts: Vec<&str> = Vec::new();
    let mut cur_texts: Vec<&str> = Vec::new();

    loop {
        if bytes.get(pos) != Some(&b'{') {
            return None;
        }
        pos += 1;
        if !bytes[pos..].starts_with(ROLE_KEY) {
            return None;
        }
        pos += ROLE_KEY.len();

        let role: &[u8] = if bytes[pos..].starts_with(b"\"user\"") {
            pos += 6;
            b"user"
        } else if bytes[pos..].starts_with(b"\"assistant\"") {
            pos += 11;
            b"assistant"
        } else if bytes[pos..].starts_with(b"\"system\"") {
            pos += 8;
            b"system"
        } else if bytes[pos..].starts_with(b"\"tool\"") {
            pos += 6;
            b"tool"
        } else {
            return None;
        };

        if bytes[pos..].starts_with(NAME_PREFIX) {
            pos += NAME_PREFIX.len();
            pos = scan_canonical_json_string(bytes, pos)?;
        }

        if !bytes[pos..].starts_with(PARTS_PREFIX) {
            return None;
        }
        pos += PARTS_PREFIX.len();

        let mut cur_parts = 0usize;
        cur_texts.clear();
        if bytes.get(pos) == Some(&b']') {
            pos += 1;
        } else {
            loop {
                if bytes[pos..].starts_with(TEXT_PART_PREFIX) {
                    pos += TEXT_PART_PREFIX.len();
                    let content_start = pos + 1;
                    pos = scan_canonical_json_string(bytes, pos)?;
                    let content_end = pos - 1;
                    cur_texts.push(&text[content_start..content_end]);
                } else if bytes[pos..].starts_with(REASONING_PART_PREFIX) {
                    pos += REASONING_PART_PREFIX.len();
                    pos = scan_canonical_json_string(bytes, pos)?;
                } else {
                    return None;
                }
                if bytes.get(pos) != Some(&b'}') {
                    return None;
                }
                pos += 1;
                cur_parts += 1;
                if bytes.get(pos) == Some(&b']') {
                    pos += 1;
                    break;
                }
                if bytes.get(pos) != Some(&b',') {
                    return None;
                }
                pos += 1;
            }
        }

        if bytes[pos..].starts_with(FINISH_REASON_PREFIX) {
            pos += FINISH_REASON_PREFIX.len();
            pos = scan_canonical_json_string(bytes, pos)?;
        } else {
            has_missing_finish_reason = true;
        }

        if bytes.get(pos) != Some(&b'}') {
            return None;
        }
        pos += 1;

        msg_count += 1;
        is_empty_assistant = msg_count == 1 && role == b"assistant" && cur_parts == 0;
        if is_input && role == b"user" {
            std::mem::swap(&mut last_user_texts, &mut cur_texts);
            saw_user = true;
        } else if !is_input || !saw_user {
            std::mem::swap(&mut last_msg_texts, &mut cur_texts);
        }

        if pos == bytes.len() - 1 {
            break;
        }
        if bytes.get(pos) != Some(&b',') {
            return None;
        }
        pos += 1;
    }

    let slices = if is_input && saw_user {
        &last_user_texts
    } else {
        &last_msg_texts
    };
    let preview = if slices.is_empty() {
        None
    } else {
        Some(unescape_preview(slices, PREVIEW_SCALARS))
    };

    Some(CanonicalMessages {
        preview,
        is_empty_assistant,
        has_missing_finish_reason,
    })
}

/// Validates compact canonical `gen_ai.system_instructions` containing text parts.
///
/// Preserves the exact input key order (`serde_json` uses `preserve_order`).
pub(crate) fn is_canonical_system_instructions(
    text: &str,
    max_bytes: usize,
    media_min_bytes: usize,
) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() > max_bytes
        || bytes.len() < 2
        || bytes[0] != b'['
        || bytes[bytes.len() - 1] != b']'
        || contains_potential_data_uri(bytes, media_min_bytes)
    {
        return false;
    }
    if bytes == b"[]" {
        return true;
    }

    let mut pos = 1usize;
    loop {
        if bytes[pos..].starts_with(TEXT_PART_PREFIX) {
            pos += TEXT_PART_PREFIX.len();
            let Some(next) = scan_canonical_json_string(bytes, pos) else {
                return false;
            };
            pos = next;
            if bytes.get(pos) != Some(&b'}') {
                return false;
            }
            pos += 1;
        } else if bytes[pos..].starts_with(CONTENT_FIRST_PREFIX) {
            pos += CONTENT_FIRST_PREFIX.len();
            let Some(next) = scan_canonical_json_string(bytes, pos) else {
                return false;
            };
            pos = next;
            if !bytes[pos..].starts_with(CONTENT_FIRST_SUFFIX) {
                return false;
            }
            pos += CONTENT_FIRST_SUFFIX.len();
        } else {
            return false;
        }

        if pos == bytes.len() - 1 {
            break;
        }
        if bytes.get(pos) != Some(&b',') {
            return false;
        }
        pos += 1;
    }

    true
}

#[cfg(test)]
mod tests {
    use cetra_core::ids::ProjectId;
    use cetra_core::message::{messages_to_json, parse_messages_checked};
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use opentelemetry_proto::tonic::common::v1::any_value::Value;
    use opentelemetry_proto::tonic::common::v1::{AnyValue, ArrayValue, KeyValue};
    use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span as OtlpSpan};
    use serde_json::Value as Json;

    use super::{
        is_canonical_system_instructions, scan_canonical_json_string, try_canonical_messages,
        word_has_json_special_mask,
    };
    use crate::agents::AgentContexts;
    use crate::bag::AttrBag;
    use crate::conventions::{READERS, REGISTRIES};
    use crate::cost::PriceTable;
    use crate::normalize::{IngestContext, IngestLimits, normalize};
    use crate::payload::{Payload, assemble, preview_input, preview_output, write};
    use crate::warn::Warnings;

    fn slow_path(raw: &str) -> (String, Option<String>, Option<String>) {
        let (messages, _) = parse_messages_checked(raw).expect("valid canonical messages");
        let json = messages_to_json(&messages);
        let payload = Payload::Messages(messages);
        (json, preview_input(&payload), preview_output(&payload))
    }

    #[test]
    fn fast_path_matches_slow_path_byte_for_byte() {
        let boundary_511_clef = format!(
            r#"[{{"role":"user","parts":[{{"type":"text","content":"{}z𝄞"}}]}}]"#,
            "𝄞".repeat(511)
        );
        let boundary_512_exact = format!(
            r#"[{{"role":"user","parts":[{{"type":"text","content":"{}"}},{{"type":"text","content":"after"}}]}}]"#,
            "a".repeat(512)
        );
        let boundary_511_plus_second = format!(
            r#"[{{"role":"user","parts":[{{"type":"text","content":"{}"}},{{"type":"text","content":"xy"}}]}}]"#,
            "𝄞".repeat(511)
        );
        let cases = [
            "[]".to_owned(),
            r#"[{"role":"user","parts":[{"type":"text","content":"hello"}]}]"#.to_owned(),
            r#"[{"role":"system","parts":[{"type":"text","content":"sys"}]},{"role":"user","name":"alice","parts":[{"type":"text","content":"hi \"bob\" \\ \n\r\t\b\f 世界 🚀 𝄞"}]},{"role":"assistant","parts":[{"type":"reasoning","content":"think"},{"type":"text","content":"part1"},{"type":"text","content":"part2"}],"finish_reason":"stop"}]"#.to_owned(),
            r#"[{"role":"user","parts":[{"type":"text","content":""},{"type":"text","content":""}]}]"#.to_owned(),
            r#"[{"role":"assistant","parts":[{"type":"reasoning","content":"hidden"}]}]"#.to_owned(),
            r#"[{"role":"tool","parts":[]}]"#.to_owned(),
            boundary_511_clef,
            boundary_512_exact,
            boundary_511_plus_second,
        ];

        for raw in &cases {
            let (expected_json, expected_in, expected_out) = slow_path(raw);
            let fast_in =
                try_canonical_messages(raw, true, 8 * 1024 * 1024, 4096).expect("fast input");
            let fast_out =
                try_canonical_messages(raw, false, 8 * 1024 * 1024, 4096).expect("fast output");
            assert_eq!(raw, &expected_json, "input json for {raw}");
            assert_eq!(fast_in.preview, expected_in, "input preview for {raw}");
            assert_eq!(fast_out.preview, expected_out, "output preview for {raw}");
        }
    }

    #[test]
    fn fast_path_rejects_non_canonical_inputs_to_slow_path() {
        let cases = [
            r#"[ {"role":"user","parts":[]}]"#,
            "[\n]",
            r#"[{"role":"user","parts":[{"type":"text","content":"a\/b"}]}]"#,
            r#"[{"role":"user","parts":[{"type":"text","content":"\u0041"}]}]"#,
            "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"a\nb\"}]}]",
            r#"[{"parts":[],"role":"user"}]"#,
            r#"[{"role":"user","parts":[],"extra":1}]"#,
            r#"[{"role":"user","name":null,"parts":[]}]"#,
            r#"[{"role":"assistant","parts":[],"finish_reason":null}]"#,
            r#"[{"role":"assistant","parts":[{"type":"tool_call","name":"f"}]}]"#,
            r#"[{"role":"user","parts":[{"type":"uri","uri":"https://example.com/a.png"}]}]"#,
            r#"[{"role":"user","parts":[{"type":"blob","content":"AAAA"}]}]"#,
            r#"[{"role":"user","parts":[{"type":"text","content":"hi"}]}],"#,
        ];
        for raw in cases {
            assert!(
                try_canonical_messages(raw, true, 8 * 1024 * 1024, 4096).is_none(),
                "expected None for {raw}"
            );
        }

        let small = r#"[{"role":"user","parts":[{"type":"text","content":"abc"}]}]"#;
        assert!(try_canonical_messages(small, true, small.len() - 1, 4096).is_none());

        let with_data = format!(
            r#"[{{"role":"user","parts":[{{"type":"text","content":"data:image/png;base64,{}"}}]}}]"#,
            "A".repeat(32)
        );
        assert!(try_canonical_messages(&with_data, true, 8 * 1024 * 1024, 16).is_none());
        assert!(try_canonical_messages(&with_data, true, 8 * 1024 * 1024, 4096).is_some());
    }

    #[test]
    fn system_instructions_matches_compact_json_byte_for_byte() {
        let cases = [
            "[]",
            r#"[{"type":"text","content":"be brief"}]"#,
            r#"[{"content":"be \"brief\"\nline2","type":"text"},{"type":"text","content":"also 𝄞"}]"#,
        ];
        for raw in cases {
            let expected = serde_json::to_string(&serde_json::from_str::<Json>(raw).expect("json"))
                .expect("serialize");
            assert!(is_canonical_system_instructions(raw, 8 * 1024 * 1024, 4096));
            assert_eq!(raw, expected);
        }
        assert!(!is_canonical_system_instructions(
            r#"[{"type":"text","content":"\u0041"}]"#,
            8 * 1024 * 1024,
            4096
        ));
    }

    fn str_kv(key: &str, text: &str) -> KeyValue {
        KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(text.to_owned())),
            }),
            key_strindex: 0,
        }
    }

    #[test]
    fn normalize_with_raw_fast_path_matches_slow_path() {
        let input_json = r#"[{"role":"system","parts":[{"type":"text","content":"s"}]},{"role":"user","parts":[{"type":"text","content":"hello \"world\"\nline 2 𝄞"}]}]"#;
        let output_no_reason = r#"[{"role":"assistant","parts":[{"type":"reasoning","content":"r"},{"type":"text","content":"ok"}]}]"#;
        let output_with_reason = r#"[{"role":"assistant","parts":[{"type":"text","content":"done"}],"finish_reason":"stop"}]"#;
        let sys_json = r#"[{"content":"follow rules","type":"text"}]"#;

        for (out_json, with_finish_reasons) in [
            (output_no_reason, true),
            (output_no_reason, false),
            (output_with_reason, true),
        ] {
            let mut attrs = vec![
                str_kv("gen_ai.operation.name", "chat"),
                str_kv("gen_ai.input.messages", input_json),
                str_kv("gen_ai.output.messages", out_json),
                str_kv("gen_ai.system_instructions", sys_json),
            ];
            if with_finish_reasons {
                attrs.push(KeyValue {
                    key: "gen_ai.response.finish_reasons".to_owned(),
                    value: Some(AnyValue {
                        value: Some(Value::ArrayValue(ArrayValue {
                            values: vec![AnyValue {
                                value: Some(Value::StringValue("length".to_owned())),
                            }],
                        })),
                    }),
                    key_strindex: 0,
                });
            }

            let req = ExportTraceServiceRequest {
                resource_spans: vec![ResourceSpans {
                    resource: None,
                    scope_spans: vec![ScopeSpans {
                        scope: None,
                        spans: vec![OtlpSpan {
                            trace_id: vec![1; 16],
                            span_id: vec![2; 8],
                            name: "chat".to_owned(),
                            start_time_unix_nano: 1_700_000_000_000_000_000,
                            end_time_unix_nano: 1_700_000_000_100_000_000,
                            attributes: attrs.clone(),
                            ..OtlpSpan::default()
                        }],
                        schema_url: String::new(),
                    }],
                    schema_url: String::new(),
                }],
            };
            let ctx = IngestContext {
                project_id: ProjectId::new_v7(),
                ingest_time: 1_700_000_001_000_000_000,
                retention_days: None,
                limits: IngestLimits::default(),
            };
            let prices = PriceTable::new(Vec::new()).expect("empty price table");
            let normalized = normalize(req, &ctx, &prices, &AgentContexts::default());
            assert_eq!(normalized.spans.len(), 1);
            let fast_span = &normalized.spans[0];

            let mut warnings = Warnings::default();
            let mut bag = AttrBag::new(&mut attrs, &mut warnings);
            let assembled = assemble(
                &mut bag,
                &[],
                fast_span.span_kind,
                "",
                &[],
                &mut warnings,
                READERS,
                REGISTRIES,
                None,
            );
            let mut slow_span = fast_span.clone();
            slow_span.input = None;
            slow_span.input_format = None;
            slow_span.input_preview = None;
            slow_span.output = None;
            slow_span.output_format = None;
            slow_span.output_preview = None;
            slow_span.system_instructions = None;
            write(&mut slow_span, assembled.io);

            assert_eq!(fast_span.input, slow_span.input);
            assert_eq!(fast_span.input_format, slow_span.input_format);
            assert_eq!(fast_span.input_preview, slow_span.input_preview);
            assert_eq!(fast_span.output, slow_span.output);
            assert_eq!(fast_span.output_format, slow_span.output_format);
            assert_eq!(fast_span.output_preview, slow_span.output_preview);
            assert_eq!(fast_span.system_instructions, slow_span.system_instructions);
        }
    }

    #[test]
    fn word_has_json_special_is_exact_for_all_256_bytes_and_lanes() {
        let backgrounds = [b'a', 0x20, 0x7F, 0x80, 0xC3, 0xFF];
        for bg in backgrounds {
            for lane in 0..8 {
                for byte in 0u8..=u8::MAX {
                    let mut bytes = [bg; 8];
                    bytes[lane] = byte;
                    let expected = bytes.iter().any(|&b| b < 0x20 || b == b'"' || b == b'\\');
                    let word = u64::from_le_bytes(bytes);
                    let mask = word_has_json_special_mask(word);
                    assert_eq!(
                        mask != 0,
                        expected,
                        "bg={bg:#04x} lane={lane} byte={byte:#04x}"
                    );
                    if expected {
                        assert_eq!(
                            (mask.trailing_zeros() as usize) >> 3,
                            lane,
                            "bg={bg:#04x} lane={lane} byte={byte:#04x}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn scan_canonical_json_string_handles_swar_boundaries_and_utf8() {
        let mut valid_bodies: Vec<Vec<u8>> = Vec::new();
        for len in 0..=24 {
            valid_bodies.push(vec![b'x'; len]);
            let mut with_utf8 = vec![b'x'; len];
            with_utf8.extend_from_slice("é世𝄞".as_bytes());
            valid_bodies.push(with_utf8);
        }
        for esc in *b"\"\\bfnrt" {
            for prefix_len in 0..=17 {
                let mut body = vec![b'a'; prefix_len];
                body.push(b'\\');
                body.push(esc);
                body.extend_from_slice(b"tail");
                valid_bodies.push(body);
            }
        }

        for body in &valid_bodies {
            for align in 0..8 {
                let mut buf = vec![b' '; align];
                buf.push(b'"');
                buf.extend_from_slice(body);
                buf.push(b'"');
                buf.extend_from_slice(b",trailing");
                let expected_end = align + 1 + body.len() + 1;
                assert_eq!(
                    scan_canonical_json_string(&buf, align),
                    Some(expected_end),
                    "align={align} body={body:?}"
                );
            }
        }

        // Control bytes < 0x20, disallowed escapes, trailing backslash, and unclosed strings.
        let mut invalid_bodies: Vec<Vec<u8>> = Vec::new();
        for ctrl in 0u8..0x20 {
            for prefix_len in [0usize, 7, 8, 9, 15, 16] {
                let mut body = vec![b'a'; prefix_len];
                body.push(ctrl);
                body.push(b'z');
                invalid_bodies.push(body);
            }
        }
        for bad_esc in *b"/ux0'" {
            for prefix_len in [0usize, 7, 8, 9] {
                let mut body = vec![b'a'; prefix_len];
                body.push(b'\\');
                body.push(bad_esc);
                invalid_bodies.push(body);
            }
        }
        for body in &invalid_bodies {
            for align in 0..8 {
                let mut buf = vec![b' '; align];
                buf.push(b'"');
                buf.extend_from_slice(body);
                buf.push(b'"');
                assert_eq!(
                    scan_canonical_json_string(&buf, align),
                    None,
                    "expected None for align={align} body={body:?}"
                );
            }
        }

        // Unclosed string and trailing backslash at every alignment and length 0..24.
        for len in 0..=24 {
            for align in 0..8 {
                let mut unclosed = vec![b' '; align];
                unclosed.push(b'"');
                unclosed.extend(std::iter::repeat_n(b'k', len));
                assert_eq!(scan_canonical_json_string(&unclosed, align), None);

                let mut dangling_bslash = unclosed;
                dangling_bslash.push(b'\\');
                assert_eq!(scan_canonical_json_string(&dangling_bslash, align), None);
            }
        }
    }

    #[test]
    fn scan_canonical_json_string_handles_escapes_at_every_word_offset() {
        let valid_snippets = [
            r#""#,
            r#"abc"#,
            r#"hello \"world\""#,
            r#"back\\slash"#,
            r#"line1\nline2"#,
            r#"esc\"and\\and\n"#,
            r#"utf8 é 世 🚀 𝄞 end"#,
            r#"mix \"é\" \\ 𝄞\n!"#,
        ];
        for raw_snippet in valid_snippets {
            let quoted = format!("\"{raw_snippet}\"");
            let expected_decoded: String = serde_json::from_str(&quoted).expect("valid json str");
            for offset in 0..=15 {
                let mut buf = vec![b' '; offset];
                let start = buf.len();
                buf.extend_from_slice(quoted.as_bytes());
                buf.extend_from_slice(b",\"next\":1");
                let end = scan_canonical_json_string(&buf, start).expect("valid scan");
                assert_eq!(end, start + quoted.len(), "offset={offset}");
                let scanned = std::str::from_utf8(&buf[start..end]).expect("utf8");
                let decoded: String = serde_json::from_str(scanned).expect("serde_json");
                assert_eq!(decoded, expected_decoded, "offset={offset}");
            }
        }

        // Quotes, backslashes, \n, \", and UTF-8 placed directly at every prefix length 0..=15.
        for prefix_len in 0..=15 {
            let prefix = "p".repeat(prefix_len);
            for body in [
                format!("{prefix}\\\"tail"),
                format!("{prefix}\\\\tail"),
                format!("{prefix}\\ntail"),
                format!("{prefix}é🚀𝄞tail"),
            ] {
                let quoted = format!("\"{body}\"");
                let expected_decoded: String =
                    serde_json::from_str(&quoted).expect("valid json str");
                for offset in 0..=15 {
                    let mut buf = vec![b' '; offset];
                    let start = buf.len();
                    buf.extend_from_slice(quoted.as_bytes());
                    buf.push(b'}');
                    let end = scan_canonical_json_string(&buf, start).expect("valid scan");
                    assert_eq!(
                        end,
                        start + quoted.len(),
                        "prefix_len={prefix_len} offset={offset}"
                    );
                    let decoded: String =
                        serde_json::from_str(std::str::from_utf8(&buf[start..end]).expect("utf8"))
                            .expect("serde_json");
                    assert_eq!(decoded, expected_decoded);
                }
            }

            // Unescaped control bytes < 0x20 must be rejected at every prefix length and offset.
            for ctrl in [0x00u8, 0x0A, 0x0D, 0x1F] {
                for offset in 0..=15 {
                    let mut buf = vec![b' '; offset];
                    let start = buf.len();
                    buf.push(b'"');
                    buf.extend(std::iter::repeat_n(b'p', prefix_len));
                    buf.push(ctrl);
                    buf.extend_from_slice(b"tail\"");
                    assert!(
                        serde_json::from_slice::<String>(&buf[start..]).is_err(),
                        "serde_json rejects control char"
                    );
                    assert_eq!(
                        scan_canonical_json_string(&buf, start),
                        None,
                        "ctrl={ctrl:#04x} prefix_len={prefix_len} offset={offset}"
                    );
                }
            }
        }
    }
}
