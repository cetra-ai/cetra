//! Span attributes with consumption tracking.
//!
//! Spec 02 rule 2. The normalizer reads the bag from N4 on. Indexed conventions
//! use [`AttrBag::indexed`], never a raw prefix (OpenObserve #16271).
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::collections::hash_map::Entry as MapEntry;

use foldhash::{HashMap, HashMapExt};
use opentelemetry_proto::tonic::common::v1::any_value::Value as OtlpValue;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};

use crate::value::to_map_string;
use crate::warn::{Warning, Warnings};

/// Encoded map values at most this many bytes stay in `attributes` when consumed.
pub(crate) const SMALL_ATTRIBUTE_BYTES: usize = 256;

const EMPTY: AnyValue = AnyValue { value: None };

/// Prefix bitmask constants used to skip absent-convention lookups and scans.
pub(crate) mod prefix_bit {
    pub(crate) const CETRA: u32 = 1 << 0;
    pub(crate) const GEN_AI_PROMPT: u32 = 1 << 1;
    pub(crate) const GEN_AI_COMPLETION: u32 = 1 << 2;
    pub(crate) const GEN_AI_REQUEST: u32 = 1 << 3;
    pub(crate) const OPENINFERENCE: u32 = 1 << 4;
    pub(crate) const VERCEL: u32 = 1 << 5;
    pub(crate) const TRACELOOP: u32 = 1 << 6;
    pub(crate) const LANGFUSE: u32 = 1 << 7;
    pub(crate) const LAMINAR: u32 = 1 << 8;
    pub(crate) const GOOGLE_ADK: u32 = 1 << 9;
    pub(crate) const LLM: u32 = 1 << 10;
    pub(crate) const AI_SETTINGS: u32 = 1 << 11;
}

fn prefix_bits_for_key(key: &str) -> u32 {
    let mut bits = 0u32;
    if key.starts_with("cetra.") {
        bits |= prefix_bit::CETRA;
    }
    if key.starts_with("gen_ai.prompt.") {
        bits |= prefix_bit::GEN_AI_PROMPT;
    }
    if key.starts_with("gen_ai.completion.") {
        bits |= prefix_bit::GEN_AI_COMPLETION;
    }
    if key.starts_with("gen_ai.request.") {
        bits |= prefix_bit::GEN_AI_REQUEST;
    }
    if key.starts_with("llm.") {
        bits |= prefix_bit::LLM;
    }
    if key == "openinference.span.kind"
        || key.starts_with("llm.")
        || key == "input.value"
        || key == "output.value"
        || key.starts_with("embedding.")
        || key.starts_with("retrieval.")
        || key.starts_with("tool.")
    {
        bits |= prefix_bit::OPENINFERENCE;
    }
    if key.starts_with("ai.") {
        bits |= prefix_bit::VERCEL;
    }
    if key.starts_with("ai.settings.") {
        bits |= prefix_bit::AI_SETTINGS;
    }
    if key.starts_with("traceloop.") {
        bits |= prefix_bit::TRACELOOP;
    }
    if key.starts_with("langfuse.") {
        bits |= prefix_bit::LANGFUSE;
    }
    if key.starts_with("lmnr.") {
        bits |= prefix_bit::LAMINAR;
    }
    if key.starts_with("gcp.vertex.agent.") {
        bits |= prefix_bit::GOOGLE_ADK;
    }
    bits
}

fn prefix_bit_for_query(prefix: &str) -> Option<u32> {
    if prefix.starts_with("ai.settings.") {
        Some(prefix_bit::AI_SETTINGS)
    } else if prefix.starts_with("ai.") {
        Some(prefix_bit::VERCEL)
    } else if prefix.starts_with("cetra.") {
        Some(prefix_bit::CETRA)
    } else if prefix.starts_with("gen_ai.prompt.") {
        Some(prefix_bit::GEN_AI_PROMPT)
    } else if prefix.starts_with("gen_ai.completion.") {
        Some(prefix_bit::GEN_AI_COMPLETION)
    } else if prefix.starts_with("gen_ai.request.") {
        Some(prefix_bit::GEN_AI_REQUEST)
    } else if prefix.starts_with("llm.") {
        Some(prefix_bit::LLM)
    } else if prefix.starts_with("embedding.")
        || prefix.starts_with("retrieval.")
        || prefix.starts_with("tool.")
    {
        Some(prefix_bit::OPENINFERENCE)
    } else if prefix.starts_with("traceloop.") {
        Some(prefix_bit::TRACELOOP)
    } else if prefix.starts_with("langfuse.") {
        Some(prefix_bit::LANGFUSE)
    } else if prefix.starts_with("lmnr.") {
        Some(prefix_bit::LAMINAR)
    } else if prefix.starts_with("gcp.vertex.agent.") {
        Some(prefix_bit::GOOGLE_ADK)
    } else {
        None
    }
}

/// How a key was used. `Payload` is never downgraded to `Consumed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Use {
    Unread,
    Consumed,
    Payload,
}

struct Entry<'a> {
    key: &'a str,
    value: &'a AnyValue,
    state: Use,
}

/// Request attributes in first-seen order. Duplicate keys keep the last value.
pub(crate) struct AttrBag<'a> {
    entries: Vec<Entry<'a>>,
    index: HashMap<&'a str, usize>,
    prefixes: u32,
}

impl<'a> AttrBag<'a> {
    /// Last duplicate wins, and `duplicate_key` is recorded.
    pub(crate) fn new(attrs: &'a [KeyValue], warnings: &mut Warnings) -> Self {
        let mut entries: Vec<Entry<'a>> = Vec::with_capacity(attrs.len());
        let mut index: HashMap<&'a str, usize> = HashMap::with_capacity(attrs.len());
        let mut prefixes = 0u32;
        for attr in attrs {
            let key = attr.key.as_str();
            let value: &'a AnyValue = attr.value.as_ref().unwrap_or(&EMPTY);
            match index.entry(key) {
                MapEntry::Occupied(occ) => {
                    warnings.add(Warning::DuplicateKey);
                    if let Some(entry) = entries.get_mut(*occ.get()) {
                        entry.value = value;
                    }
                }
                MapEntry::Vacant(vac) => {
                    vac.insert(entries.len());
                    prefixes |= prefix_bits_for_key(key);
                    entries.push(Entry {
                        key,
                        value,
                        state: Use::Unread,
                    });
                }
            }
        }
        Self {
            entries,
            index,
            prefixes,
        }
    }

    #[inline]
    pub(crate) fn has_any_prefix(&self, mask: u32) -> bool {
        (self.prefixes & mask) != 0
    }

    /// How `key` has been used, if the bag has it.
    pub(crate) fn state(&self, key: &str) -> Option<Use> {
        let &slot = self.index.get(key)?;
        self.entries.get(slot).map(|entry| entry.state)
    }

    /// Peek. Does not change [`Use`].
    pub(crate) fn get(&self, key: &str) -> Option<&'a AnyValue> {
        let &slot = self.index.get(key)?;
        self.entries.get(slot).map(|entry| entry.value)
    }

    /// Mark `Consumed` unless the key is already `Payload`.
    pub(crate) fn take(&mut self, key: &str) -> Option<&'a AnyValue> {
        let &slot = self.index.get(key)?;
        let entry = self.entries.get_mut(slot)?;
        if entry.state != Use::Payload {
            entry.state = Use::Consumed;
        }
        Some(entry.value)
    }

    /// Mark `Payload`.
    pub(crate) fn take_payload(&mut self, key: &str) -> Option<&'a AnyValue> {
        self.mark_payload(key)
    }

    /// Mark `Payload` without reading. Missing keys are ignored.
    pub(crate) fn drop_payload(&mut self, key: &str) {
        self.mark_payload(key);
    }

    /// Every key, in first-seen order.
    pub(crate) fn keys(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.entries.iter().map(|entry| entry.key)
    }

    /// Keys that start with `prefix`, in first-seen order.
    ///
    /// For sweeps such as `ai.settings.` and `metadata.`. Numbered keys use
    /// [`Self::indexed`].
    pub(crate) fn keys_with_prefix<'b>(
        &'b self,
        prefix: &'b str,
    ) -> impl Iterator<Item = &'a str> + 'b {
        let slice: &[Entry<'a>] =
            if prefix_bit_for_query(prefix).is_some_and(|bit| !self.has_any_prefix(bit)) {
                &[]
            } else {
                &self.entries
            };
        slice
            .iter()
            .filter(move |entry| entry.key.starts_with(prefix))
            .map(|entry| entry.key)
    }

    /// `prefix` + decimal index + `.` + rest, grouped by index.
    ///
    /// `0` is an index. `01` and `name` are not. The rest keeps later dots,
    /// so `tool_calls.0.function.name` stays intact. Keys inside one index
    /// keep request order.
    pub(crate) fn indexed(&self, prefix: &str) -> BTreeMap<usize, Vec<(&'a str, &'a AnyValue)>> {
        if prefix_bit_for_query(prefix).is_some_and(|bit| !self.has_any_prefix(bit)) {
            return BTreeMap::new();
        }
        let mut grouped = BTreeMap::new();
        for entry in &self.entries {
            let Some(rest) = entry.key.strip_prefix(prefix) else {
                continue;
            };
            let Some((index_text, after)) = rest.split_once('.') else {
                continue;
            };
            if !is_decimal_index(index_text) {
                continue;
            }
            let Ok(index) = index_text.parse() else {
                continue;
            };
            grouped
                .entry(index)
                .or_insert_with(Vec::new)
                .push((after, entry.value));
        }
        grouped
    }

    /// Rule 2. Unread values are kept. Consumed values are kept when their
    /// rule 1 map string is at most [`SMALL_ATTRIBUTE_BYTES`]. Payload values
    /// are removed. Encoding still records warnings, and a value past the
    /// depth limit adds its key to `truncated`.
    pub(crate) fn into_attributes(
        self,
        warnings: &mut Warnings,
        truncated: &mut Vec<String>,
    ) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for entry in self.entries {
            if entry.state == Use::Payload && is_warning_free_payload_value(entry.value) {
                continue;
            }
            let mut local = Warnings::default();
            let text = to_map_string(entry.value, &mut local);
            if local.contains(Warning::MaxDepth) {
                truncated.push(entry.key.to_owned());
            }
            let keep = match entry.state {
                Use::Unread => true,
                Use::Consumed => text.len() <= SMALL_ATTRIBUTE_BYTES,
                Use::Payload => false,
            };
            if keep {
                out.insert(entry.key.to_owned(), text);
            }
            warnings.append(local);
        }
        out
    }

    fn mark_payload(&mut self, key: &str) -> Option<&'a AnyValue> {
        let &slot = self.index.get(key)?;
        let entry = self.entries.get_mut(slot)?;
        entry.state = Use::Payload;
        Some(entry.value)
    }
}

fn is_warning_free_payload_value(value: &AnyValue) -> bool {
    match &value.value {
        None
        | Some(
            OtlpValue::StringValue(_)
            | OtlpValue::IntValue(_)
            | OtlpValue::BoolValue(_)
            | OtlpValue::BytesValue(_)
            | OtlpValue::StringValueStrindex(_),
        ) => true,
        Some(OtlpValue::DoubleValue(n)) => n.is_finite(),
        Some(OtlpValue::ArrayValue(_) | OtlpValue::KvlistValue(_)) => false,
    }
}

/// `0`, or a decimal that does not start with `0`.
pub(crate) fn is_decimal_index(text: &str) -> bool {
    let mut bytes = text.bytes();
    match bytes.next() {
        Some(b'0') => bytes.next().is_none(),
        Some(byte) if byte.is_ascii_digit() => bytes.all(|byte| byte.is_ascii_digit()),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::common::v1::any_value::Value;

    fn string_attr(key: &str, text: &str) -> KeyValue {
        KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(text.to_owned())),
            }),
            key_strindex: 0,
        }
    }

    fn string_value(text: &str) -> AnyValue {
        AnyValue {
            value: Some(Value::StringValue(text.to_owned())),
        }
    }

    #[test]
    fn duplicate_keys_keep_the_last_value_and_warn_once() {
        let attrs = [
            string_attr("model", "first"),
            string_attr("model", "second"),
            string_attr("model", "last"),
            string_attr("other", "kept"),
        ];
        let mut warnings = Warnings::default();
        let bag = AttrBag::new(&attrs, &mut warnings);
        assert_eq!(bag.get("model"), Some(&string_value("last")));
        assert_eq!(bag.get("missing"), None);
        assert_eq!(
            warnings.to_attribute().as_deref(),
            Some("[\"duplicate_key\"]")
        );
        let map = bag.into_attributes(&mut warnings, &mut Vec::new());
        assert_eq!(map.get("model").map(String::as_str), Some("last"));
        assert_eq!(map.get("other").map(String::as_str), Some("kept"));
    }

    #[test]
    fn rule_2_keeps_small_consumed_and_unread_values_only() {
        let small = "x".repeat(SMALL_ATTRIBUTE_BYTES);
        let big = "y".repeat(SMALL_ATTRIBUTE_BYTES + 1);
        let attrs = [
            string_attr("small", &small),
            string_attr("big", &big),
            string_attr("payload", "x"),
            string_attr("unread", &big),
        ];
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&attrs, &mut warnings);
        bag.take("small");
        bag.take("big");
        bag.take_payload("payload");
        let map = bag.into_attributes(&mut warnings, &mut Vec::new());
        assert_eq!(map.get("small").map(String::as_str), Some(small.as_str()));
        assert!(!map.contains_key("big"));
        assert!(!map.contains_key("payload"));
        assert_eq!(map.get("unread").map(String::as_str), Some(big.as_str()));
        assert!(warnings.to_attribute().is_none());
    }

    #[test]
    fn payload_is_not_downgraded_and_drop_marks_unread_keys() {
        let attrs = [string_attr("body", "x"), string_attr("other", "y")];
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&attrs, &mut warnings);
        assert!(bag.take_payload("body").is_some());
        assert!(bag.take("body").is_some());
        bag.drop_payload("other");
        bag.drop_payload("missing");
        assert!(bag.get("other").is_some());
        let map = bag.into_attributes(&mut warnings, &mut Vec::new());
        assert!(map.is_empty());
    }

    #[test]
    fn get_does_not_consume() {
        let big = "z".repeat(SMALL_ATTRIBUTE_BYTES + 1);
        let attrs = [string_attr("big", &big)];
        let mut warnings = Warnings::default();
        let bag = AttrBag::new(&attrs, &mut warnings);
        assert_eq!(bag.get("big"), Some(&string_value(&big)));
        let map = bag.into_attributes(&mut warnings, &mut Vec::new());
        assert_eq!(map.get("big").map(String::as_str), Some(big.as_str()));
    }

    #[test]
    fn prefix_sweep_does_not_parse_indexes() {
        let attrs = [
            string_attr("ai.settings.maxRetries", "2"),
            string_attr("ai.settings", "no"),
            string_attr("ai.settingsExtra", "no"),
        ];
        let mut warnings = Warnings::default();
        let bag = AttrBag::new(&attrs, &mut warnings);
        let keys: Vec<&str> = bag.keys_with_prefix("ai.settings.").collect();
        assert_eq!(keys, ["ai.settings.maxRetries"]);
    }

    #[test]
    fn indexed_keys_require_a_decimal_index() {
        let attrs = [
            string_attr("gen_ai.prompt.0.role", "user"),
            string_attr("gen_ai.prompt.2.content", "later"),
            string_attr("gen_ai.prompt.name", "ignored"),
            string_attr("gen_ai.prompt.01.role", "ignored"),
            string_attr("gen_ai.prompt.0", "ignored"),
            string_attr("gen_ai.prompt.0.tool_calls.0.function.name", "lookup"),
        ];
        let mut warnings = Warnings::default();
        let bag = AttrBag::new(&attrs, &mut warnings);
        let grouped = bag.indexed("gen_ai.prompt.");
        assert_eq!(grouped.keys().copied().collect::<Vec<_>>(), [0, 2]);
        let zero = &grouped[&0];
        assert_eq!(zero.len(), 2);
        assert_eq!(zero[0].0, "role");
        assert_eq!(as_text(zero[0].1), "user");
        assert_eq!(zero[1].0, "tool_calls.0.function.name");
        assert_eq!(as_text(zero[1].1), "lookup");
        assert_eq!(grouped[&2][0].0, "content");
        assert!(!grouped.contains_key(&1));
    }

    #[test]
    fn into_attributes_reports_depth_and_invalid_numbers() {
        let deep = nest(33);
        let attrs = [
            KeyValue {
                key: "nan".to_owned(),
                value: Some(AnyValue {
                    value: Some(Value::DoubleValue(f64::NAN)),
                }),
                key_strindex: 0,
            },
            KeyValue {
                key: "deep".to_owned(),
                value: Some(deep),
                key_strindex: 0,
            },
        ];
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&attrs, &mut warnings);
        // A removed payload is still encoded, so its name is still truncated.
        bag.drop_payload("deep");
        let mut truncated = Vec::new();
        let map = bag.into_attributes(&mut warnings, &mut truncated);
        assert_eq!(map.get("nan").map(String::as_str), Some("null"));
        assert!(!map.contains_key("deep"));
        assert_eq!(truncated, ["deep"]);
        assert_eq!(
            warnings.to_attribute().as_deref(),
            Some("[\"invalid_number\",\"max_depth\"]")
        );
    }

    #[test]
    fn payload_warning_free_skip_preserves_warnings_for_nested_and_non_finite() {
        let deep_kv = nest_kv(33);
        let attrs = [
            string_attr("skipped_str", "hello world"),
            KeyValue {
                key: "payload_nan".to_owned(),
                value: Some(AnyValue {
                    value: Some(Value::DoubleValue(f64::NAN)),
                }),
                key_strindex: 0,
            },
            KeyValue {
                key: "payload_deep_kv".to_owned(),
                value: Some(deep_kv),
                key_strindex: 0,
            },
        ];
        let mut warnings = Warnings::default();
        let mut bag = AttrBag::new(&attrs, &mut warnings);
        bag.take_payload("skipped_str");
        bag.take_payload("payload_nan");
        bag.drop_payload("payload_deep_kv");
        let mut truncated = Vec::new();
        let map = bag.into_attributes(&mut warnings, &mut truncated);
        assert!(map.is_empty());
        assert_eq!(truncated, ["payload_deep_kv"]);
        assert_eq!(
            warnings.to_attribute().as_deref(),
            Some("[\"invalid_number\",\"max_depth\"]")
        );
    }

    fn nest_kv(levels: usize) -> AnyValue {
        let mut value = AnyValue {
            value: Some(Value::StringValue("leaf".to_owned())),
        };
        for _ in 0..levels {
            value = AnyValue {
                value: Some(Value::KvlistValue(
                    opentelemetry_proto::tonic::common::v1::KeyValueList {
                        values: vec![KeyValue {
                            key: "k".to_owned(),
                            value: Some(value),
                            key_strindex: 0,
                        }],
                    },
                )),
            };
        }
        value
    }

    fn nest(levels: usize) -> AnyValue {
        let mut value = AnyValue {
            value: Some(Value::StringValue("leaf".to_owned())),
        };
        for _ in 0..levels {
            value = AnyValue {
                value: Some(Value::ArrayValue(
                    opentelemetry_proto::tonic::common::v1::ArrayValue {
                        values: vec![value],
                    },
                )),
            };
        }
        value
    }

    fn as_text(value: &AnyValue) -> &str {
        match &value.value {
            Some(Value::StringValue(text)) => text.as_str(),
            other => panic!("expected a string, got {other:?}"),
        }
    }
}
