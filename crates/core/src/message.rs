//! Canonical GenAI message format stored in `input` / `output` when the format is `messages`.
//!
//! Spec 01 § Canonical message format. Unknown part types and unmodelled fields round-trip
//! unchanged (D65).

use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

/// One message in a conversation.
///
/// JSON field order is `role`, `name`, `parts`, `finish_reason`, then [`Message::extra`].
/// `name`, `finish_reason`, and an empty `extra` are omitted. Spec 01 § Canonical message format.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    /// Who produced the message.
    pub role: Role,
    /// Optional speaker name. Omitted from JSON when absent.
    pub name: Option<String>,
    /// Message parts. Missing JSON `parts` deserializes as an empty list.
    pub parts: Vec<Part>,
    /// Why generation stopped. Output messages only; omitted from JSON when absent.
    pub finish_reason: Option<String>,
    /// Fields this crate does not model, in their original order. Omitted from JSON when empty.
    pub extra: Map<String, Value>,
}

/// Speaker of a [`Message`].
///
/// Known roles serialize as lowercase strings. Any other string is [`Role::Other`] and
/// round-trips unchanged. Spec 01 § Canonical message format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// System instructions.
    System,
    /// A person or client.
    User,
    /// The model.
    Assistant,
    /// A tool result.
    Tool,
    /// A role string outside the four above, kept verbatim.
    Other(String),
}

impl Role {
    /// The role string written to JSON.
    pub fn as_str(&self) -> &str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
            Self::Other(role) => role,
        }
    }

    fn from_owned(role: String) -> Self {
        match role.as_str() {
            "system" => Self::System,
            "user" => Self::User,
            "assistant" => Self::Assistant,
            "tool" => Self::Tool,
            _ => Self::Other(role),
        }
    }
}

impl From<&str> for Role {
    fn from(role: &str) -> Self {
        match role {
            "system" => Self::System,
            "user" => Self::User,
            "assistant" => Self::Assistant,
            "tool" => Self::Tool,
            other => Self::Other(other.to_owned()),
        }
    }
}

impl Serialize for Role {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Role {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RoleVisitor;

        impl serde::de::Visitor<'_> for RoleVisitor {
            type Value = Role;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a role string")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Role::from(v))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(Role::from_owned(v))
            }
        }

        deserializer.deserialize_str(RoleVisitor)
    }
}

/// Kind of media referenced by a [`Part::Uri`] or [`Part::Blob`].
///
/// Spec 01 § Canonical message format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Modality {
    /// An image.
    Image,
    /// A video.
    Video,
    /// Audio.
    Audio,
    /// A modality string outside the three above, kept verbatim.
    Other(String),
}

impl Modality {
    /// The modality string written to JSON.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Other(modality) => modality,
        }
    }

    fn from_owned(modality: String) -> Self {
        match modality.as_str() {
            "image" => Self::Image,
            "video" => Self::Video,
            "audio" => Self::Audio,
            _ => Self::Other(modality),
        }
    }
}

impl From<&str> for Modality {
    fn from(modality: &str) -> Self {
        match modality {
            "image" => Self::Image,
            "video" => Self::Video,
            "audio" => Self::Audio,
            other => Self::Other(other.to_owned()),
        }
    }
}

impl Serialize for Modality {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Modality {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ModalityVisitor;

        impl serde::de::Visitor<'_> for ModalityVisitor {
            type Value = Modality;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a modality string")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Modality::from(v))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(Modality::from_owned(v))
            }
        }

        deserializer.deserialize_str(ModalityVisitor)
    }
}

/// One part of a [`Message`].
///
/// Tagged in JSON by `type`. A known type with extra fields stays typed; those fields live in
/// `extra` and are written back after the modelled fields (D65). [`Part::Unknown`] is only for
/// a missing or unknown `type`, or a known type whose modelled fields are missing or the wrong type.
/// Spec 01 § Canonical message format.
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    /// Plain text.
    Text {
        /// The text.
        content: String,
        /// Unmodelled fields.
        extra: Map<String, Value>,
    },
    /// Model reasoning, separate from the user-visible text.
    Reasoning {
        /// The reasoning text.
        content: String,
        /// Unmodelled fields.
        extra: Map<String, Value>,
    },
    /// A tool or function call requested by the model.
    ToolCall {
        /// Provider call id, when the source has one.
        id: Option<String>,
        /// Tool name.
        name: String,
        /// Arguments, as JSON. A JSON string is kept as a string when it is not an object.
        /// `None` when the source has no `arguments` key (a call without arguments); an
        /// explicit JSON `null` is `Some(Value::Null)`.
        arguments: Option<Value>,
        /// Unmodelled fields.
        extra: Map<String, Value>,
    },
    /// The result of a tool call.
    ToolCallResponse {
        /// Provider call id, when the source has one.
        id: Option<String>,
        /// Tool result, as JSON.
        response: Value,
        /// Unmodelled fields.
        extra: Map<String, Value>,
    },
    /// Media addressed by a URI, including `media://` after extraction.
    Uri {
        /// Media kind, when known.
        modality: Option<Modality>,
        /// MIME type, when known.
        mime_type: Option<String>,
        /// Spoken text of the media (an audio part's transcript), when known.
        transcript: Option<String>,
        /// The URI.
        uri: String,
        /// Unmodelled fields.
        extra: Map<String, Value>,
    },
    /// Inline base64 media, before extraction replaces it with a URI.
    Blob {
        /// Media kind, when known.
        modality: Option<Modality>,
        /// MIME type, when known.
        mime_type: Option<String>,
        /// Spoken text of the media (an audio part's transcript), when known.
        transcript: Option<String>,
        /// Base64 payload.
        content: String,
        /// Unmodelled fields.
        extra: Map<String, Value>,
    },
    /// A part whose `type` is unknown or whose modelled fields failed to parse. Kept verbatim.
    Unknown(Value),
}

impl Part {
    /// Reports whether this part is inline or URI media.
    ///
    /// Spec 02 § Media extraction looks for [`Part::Uri`] and [`Part::Blob`].
    pub fn is_media(&self) -> bool {
        matches!(self, Self::Uri { .. } | Self::Blob { .. })
    }
}

impl Serialize for Part {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text { content, extra } => {
                serialize_content_part(serializer, "text", content, extra)
            }
            Self::Reasoning { content, extra } => {
                serialize_content_part(serializer, "reasoning", content, extra)
            }
            Self::ToolCall {
                id,
                name,
                arguments,
                extra,
            } => {
                let mut map = serializer.serialize_map(None)?;
                map.serialize_entry("type", "tool_call")?;
                if let Some(id) = id {
                    map.serialize_entry("id", id)?;
                }
                map.serialize_entry("name", name)?;
                if let Some(arguments) = arguments {
                    map.serialize_entry("arguments", arguments)?;
                }
                serialize_extra(&mut map, extra, |key| {
                    key == "type"
                        || key == "name"
                        || (key == "id" && id.is_some())
                        || (key == "arguments" && arguments.is_some())
                })?;
                map.end()
            }
            Self::ToolCallResponse {
                id,
                response,
                extra,
            } => {
                let mut map = serializer.serialize_map(None)?;
                map.serialize_entry("type", "tool_call_response")?;
                if let Some(id) = id {
                    map.serialize_entry("id", id)?;
                }
                map.serialize_entry("response", response)?;
                serialize_extra(&mut map, extra, |key| {
                    key == "type" || key == "response" || (key == "id" && id.is_some())
                })?;
                map.end()
            }
            Self::Uri {
                modality,
                mime_type,
                transcript,
                uri,
                extra,
            } => {
                let mut map = serializer.serialize_map(None)?;
                serialize_media_prefix(&mut map, "uri", modality, mime_type, transcript)?;
                map.serialize_entry("uri", uri)?;
                serialize_extra(&mut map, extra, |key| {
                    skip_media_extra(key, "uri", modality, mime_type, transcript)
                })?;
                map.end()
            }
            Self::Blob {
                modality,
                mime_type,
                transcript,
                content,
                extra,
            } => {
                let mut map = serializer.serialize_map(None)?;
                serialize_media_prefix(&mut map, "blob", modality, mime_type, transcript)?;
                map.serialize_entry("content", content)?;
                serialize_extra(&mut map, extra, |key| {
                    skip_media_extra(key, "content", modality, mime_type, transcript)
                })?;
                map.end()
            }
            Self::Unknown(value) => value.serialize(serializer),
        }
    }
}

fn serialize_content_part<S: Serializer>(
    serializer: S,
    part_type: &'static str,
    content: &str,
    extra: &Map<String, Value>,
) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(None)?;
    map.serialize_entry("type", part_type)?;
    map.serialize_entry("content", content)?;
    serialize_extra(&mut map, extra, |key| key == "type" || key == "content")?;
    map.end()
}

fn serialize_media_prefix<M: SerializeMap>(
    map: &mut M,
    part_type: &'static str,
    modality: &Option<Modality>,
    mime_type: &Option<String>,
    transcript: &Option<String>,
) -> Result<(), M::Error> {
    map.serialize_entry("type", part_type)?;
    if let Some(modality) = modality {
        map.serialize_entry("modality", modality.as_str())?;
    }
    if let Some(mime_type) = mime_type {
        map.serialize_entry("mime_type", mime_type)?;
    }
    if let Some(transcript) = transcript {
        map.serialize_entry("transcript", transcript)?;
    }
    Ok(())
}

fn skip_media_extra(
    key: &str,
    payload_key: &str,
    modality: &Option<Modality>,
    mime_type: &Option<String>,
    transcript: &Option<String>,
) -> bool {
    key == "type"
        || key == payload_key
        || (key == "modality" && modality.is_some())
        || (key == "mime_type" && mime_type.is_some())
        || (key == "transcript" && transcript.is_some())
}

fn serialize_extra<M: SerializeMap>(
    map: &mut M,
    extra: &Map<String, Value>,
    skip: impl Fn(&str) -> bool,
) -> Result<(), M::Error> {
    for (key, value) in extra {
        if !skip(key) {
            map.serialize_entry(key, value)?;
        }
    }
    Ok(())
}

impl<'de> Deserialize<'de> for Part {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(PartVisitor)
    }
}

impl Serialize for Message {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("role", self.role.as_str())?;
        if let Some(name) = &self.name {
            map.serialize_entry("name", name)?;
        }
        map.serialize_entry("parts", &self.parts)?;
        if let Some(finish_reason) = &self.finish_reason {
            map.serialize_entry("finish_reason", finish_reason)?;
        }
        serialize_extra(&mut map, &self.extra, |key| {
            key == "role"
                || key == "parts"
                || (key == "name" && self.name.is_some())
                || (key == "finish_reason" && self.finish_reason.is_some())
        })?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        MessageWithPresence::deserialize(deserializer).map(|m| m.message)
    }
}

/// Parses a JSON array of canonical messages.
///
/// Spec 01 § Canonical message format.
///
/// # Errors
///
/// Returns the serde error when `json` is not an array of message objects.
pub fn parse_messages(json: &str) -> Result<Vec<Message>, serde_json::Error> {
    serde_json::from_str(json)
}

/// Parses a JSON array of canonical messages and reports whether at least one element
/// explicitly carried a `"parts"` key.
///
/// Used by `cetra-otel`'s GenAI convention reader to distinguish canonical GenAI messages
/// from OpenAI-shaped arrays (which omit `"parts"`) in a single streaming JSON pass.
///
/// # Errors
///
/// Returns the serde error when `json` is not an array of message objects.
pub fn parse_messages_checked(json: &str) -> Result<(Vec<Message>, bool), serde_json::Error> {
    let checked: MessagesChecked = serde_json::from_str(json)?;
    Ok((checked.messages, checked.any_has_parts))
}

/// Converts an already-decoded JSON array value into canonical messages without
/// re-serializing to a string.
///
/// # Errors
///
/// Returns a static error string when `value` is not an array of message objects.
pub fn messages_from_value(value: Value) -> Result<Vec<Message>, &'static str> {
    let Value::Array(items) = value else {
        return Err("messages must be a JSON array");
    };
    items.into_iter().map(message_from_value).collect()
}

/// Serializes messages as compact JSON for `Span.input` / `Span.output`.
///
/// Spec 01 § Payloads. The types contain only JSON values, so serialization cannot fail;
/// the impossible error path returns `[]`.
pub fn messages_to_json(messages: &[Message]) -> String {
    let cap = estimate_messages_json_capacity(messages);
    let mut buf = Vec::with_capacity(cap);
    if serde_json::to_writer(&mut buf, messages).is_err() {
        return "[]".to_owned();
    }
    String::from_utf8(buf).unwrap_or_else(|_| "[]".to_owned())
}

fn estimate_messages_json_capacity(messages: &[Message]) -> usize {
    const MAX_CAP: usize = 16 * 1024 * 1024;
    let mut total = 2usize;
    for msg in messages {
        total = total
            .saturating_add(64)
            .saturating_add(msg.role.as_str().len())
            .saturating_add(msg.name.as_ref().map_or(0, String::len))
            .saturating_add(msg.finish_reason.as_ref().map_or(0, String::len))
            .saturating_add(msg.extra.len().saturating_mul(24));
        for part in &msg.parts {
            total = total.saturating_add(48).saturating_add(match part {
                Part::Text { content, extra } | Part::Reasoning { content, extra } => {
                    content.len().saturating_add(extra.len().saturating_mul(24))
                }
                Part::ToolCall {
                    id,
                    name,
                    arguments,
                    extra,
                } => name
                    .len()
                    .saturating_add(id.as_ref().map_or(0, String::len))
                    .saturating_add(arguments.as_ref().map_or(0, estimate_value_capacity))
                    .saturating_add(extra.len().saturating_mul(24)),
                Part::ToolCallResponse {
                    id,
                    response,
                    extra,
                } => id
                    .as_ref()
                    .map_or(0, String::len)
                    .saturating_add(estimate_value_capacity(response))
                    .saturating_add(extra.len().saturating_mul(24)),
                Part::Uri {
                    modality,
                    mime_type,
                    transcript,
                    uri,
                    extra,
                } => uri
                    .len()
                    .saturating_add(modality.as_ref().map_or(0, |m| m.as_str().len()))
                    .saturating_add(mime_type.as_ref().map_or(0, String::len))
                    .saturating_add(transcript.as_ref().map_or(0, String::len))
                    .saturating_add(extra.len().saturating_mul(24)),
                Part::Blob {
                    modality,
                    mime_type,
                    transcript,
                    content,
                    extra,
                } => content
                    .len()
                    .saturating_add(modality.as_ref().map_or(0, |m| m.as_str().len()))
                    .saturating_add(mime_type.as_ref().map_or(0, String::len))
                    .saturating_add(transcript.as_ref().map_or(0, String::len))
                    .saturating_add(extra.len().saturating_mul(24)),
                Part::Unknown(value) => estimate_value_capacity(value),
            });
            if total >= MAX_CAP {
                return MAX_CAP;
            }
        }
        if total >= MAX_CAP {
            return MAX_CAP;
        }
    }
    total.min(MAX_CAP)
}

fn estimate_value_capacity(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => 8,
        Value::String(s) => s.len().saturating_add(2),
        Value::Array(items) => items.iter().fold(2usize, |acc, item| {
            acc.saturating_add(estimate_value_capacity(item))
                .saturating_add(1)
        }),
        Value::Object(map) => map.iter().fold(2usize, |acc, (k, v)| {
            acc.saturating_add(k.len())
                .saturating_add(estimate_value_capacity(v))
                .saturating_add(4)
        }),
    }
}

enum PartKey {
    Type,
    Content,
    Other(String),
}

impl PartKey {
    fn into_string(self) -> String {
        match self {
            Self::Type => "type".to_owned(),
            Self::Content => "content".to_owned(),
            Self::Other(s) => s,
        }
    }
}

impl<'de> Deserialize<'de> for PartKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = PartKey;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a part field name")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(match v {
                    "type" => PartKey::Type,
                    "content" => PartKey::Content,
                    other => PartKey::Other(other.to_owned()),
                })
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(match v.as_str() {
                    "type" => PartKey::Type,
                    "content" => PartKey::Content,
                    _ => PartKey::Other(v),
                })
            }
        }

        deserializer.deserialize_str(Visitor)
    }
}

fn f64_to_value(v: f64) -> Value {
    serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number)
}

fn drain_seq_to_value<'de, A: serde::de::SeqAccess<'de>>(mut seq: A) -> Result<Value, A::Error> {
    let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0));
    while let Some(item) = seq.next_element::<Value>()? {
        items.push(item);
    }
    Ok(Value::Array(items))
}

fn drain_map_to_value<'de, A: serde::de::MapAccess<'de>>(mut map: A) -> Result<Value, A::Error> {
    let mut obj = Map::new();
    while let Some((k, v)) = map.next_entry::<String, Value>()? {
        obj.insert(k, v);
    }
    Ok(Value::Object(obj))
}

macro_rules! impl_value_visits {
    ($wrap:expr) => {
        fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
            Ok($wrap(Value::Bool(v)))
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok($wrap(Value::Number(v.into())))
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok($wrap(Value::Number(v.into())))
        }

        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
            Ok($wrap(f64_to_value(v)))
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok($wrap(Value::Null))
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok($wrap(Value::Null))
        }

        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            Value::deserialize(deserializer).map($wrap)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
            drain_seq_to_value(seq).map($wrap)
        }
    };
}

enum PartTypeOrValue {
    Text,
    Reasoning,
    Other(Value),
}

impl PartTypeOrValue {
    fn into_value(self) -> Value {
        match self {
            Self::Text => Value::String("text".to_owned()),
            Self::Reasoning => Value::String("reasoning".to_owned()),
            Self::Other(val) => val,
        }
    }
}

impl<'de> Deserialize<'de> for PartTypeOrValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = PartTypeOrValue;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a part type or JSON value")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(match v {
                    "text" => PartTypeOrValue::Text,
                    "reasoning" => PartTypeOrValue::Reasoning,
                    other => PartTypeOrValue::Other(Value::String(other.to_owned())),
                })
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(match v.as_str() {
                    "text" => PartTypeOrValue::Text,
                    "reasoning" => PartTypeOrValue::Reasoning,
                    _ => PartTypeOrValue::Other(Value::String(v)),
                })
            }

            impl_value_visits!(PartTypeOrValue::Other);

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                drain_map_to_value(map).map(PartTypeOrValue::Other)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

enum StringOrValue {
    Str(String),
    Other(Value),
}

impl<'de> Deserialize<'de> for StringOrValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = StringOrValue;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string or JSON value")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StringOrValue::Str(v.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(StringOrValue::Str(v))
            }

            impl_value_visits!(StringOrValue::Other);

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                drain_map_to_value(map).map(StringOrValue::Other)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

struct PartVisitor;

impl<'de> serde::de::Visitor<'de> for PartVisitor {
    type Value = Part;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a message part")
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok(Part::Unknown(Value::String(v.to_owned())))
    }

    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
        Ok(Part::Unknown(Value::String(v)))
    }

    impl_value_visits!(Part::Unknown);

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let Some(k1) = map.next_key::<PartKey>()? else {
            return Ok(Part::Unknown(Value::Object(Map::new())));
        };
        let mut obj = Map::new();
        match k1 {
            PartKey::Type => {
                let v1 = map.next_value::<PartTypeOrValue>()?;
                match v1 {
                    PartTypeOrValue::Text | PartTypeOrValue::Reasoning => {
                        match map.next_key::<PartKey>()? {
                            Some(PartKey::Content) => match map.next_value::<StringOrValue>()? {
                                StringOrValue::Str(content) => match map.next_key::<PartKey>()? {
                                    None => {
                                        return Ok(match v1 {
                                            PartTypeOrValue::Text => Part::Text {
                                                content,
                                                extra: obj,
                                            },
                                            PartTypeOrValue::Reasoning => Part::Reasoning {
                                                content,
                                                extra: obj,
                                            },
                                            PartTypeOrValue::Other(_) => {
                                                Part::Unknown(Value::Object(obj))
                                            }
                                        });
                                    }
                                    Some(k3) => {
                                        obj.insert("type".to_owned(), v1.into_value());
                                        obj.insert("content".to_owned(), Value::String(content));
                                        obj.insert(k3.into_string(), map.next_value::<Value>()?);
                                    }
                                },
                                StringOrValue::Other(val) => {
                                    obj.insert("type".to_owned(), v1.into_value());
                                    obj.insert("content".to_owned(), val);
                                }
                            },
                            None => {
                                obj.insert("type".to_owned(), v1.into_value());
                                return Ok(Part::Unknown(Value::Object(obj)));
                            }
                            Some(k2) => {
                                obj.insert("type".to_owned(), v1.into_value());
                                obj.insert(k2.into_string(), map.next_value::<Value>()?);
                            }
                        }
                    }
                    PartTypeOrValue::Other(val) => {
                        obj.insert("type".to_owned(), val);
                    }
                }
            }
            other_key => {
                obj.insert(other_key.into_string(), map.next_value::<Value>()?);
            }
        }
        while let Some((k, v)) = map.next_entry::<String, Value>()? {
            obj.insert(k, v);
        }
        Ok(part_from_map(obj))
    }
}

fn part_from_value(value: Value) -> Part {
    match value {
        Value::Object(map) => part_from_map(map),
        other => Part::Unknown(other),
    }
}

fn part_from_map(mut map: Map<String, Value>) -> Part {
    let Some(Value::String(part_type)) = map.get("type") else {
        return Part::Unknown(Value::Object(map));
    };
    let valid = match part_type.as_str() {
        "text" | "reasoning" => is_string(&map, "content"),
        "tool_call" => is_optional_string(&map, "id") && is_string(&map, "name"),
        "tool_call_response" => is_optional_string(&map, "id") && map.contains_key("response"),
        "uri" => {
            is_optional_string(&map, "modality")
                && is_optional_string(&map, "mime_type")
                && is_optional_string(&map, "transcript")
                && is_string(&map, "uri")
        }
        "blob" => {
            is_optional_string(&map, "modality")
                && is_optional_string(&map, "mime_type")
                && is_optional_string(&map, "transcript")
                && is_string(&map, "content")
        }
        _ => false,
    };
    if !valid {
        return Part::Unknown(Value::Object(map));
    }
    let part_type = take_string(&mut map, "type");
    match part_type.as_str() {
        "text" => Part::Text {
            content: take_string(&mut map, "content"),
            extra: map,
        },
        "reasoning" => Part::Reasoning {
            content: take_string(&mut map, "content"),
            extra: map,
        },
        "tool_call" => Part::ToolCall {
            id: take_optional_string(&mut map, "id"),
            name: take_string(&mut map, "name"),
            arguments: map.shift_remove("arguments"),
            extra: map,
        },
        "tool_call_response" => Part::ToolCallResponse {
            id: take_optional_string(&mut map, "id"),
            response: map.shift_remove("response").unwrap_or(Value::Null),
            extra: map,
        },
        "uri" => Part::Uri {
            modality: take_optional_modality(&mut map, "modality"),
            mime_type: take_optional_string(&mut map, "mime_type"),
            transcript: take_optional_string(&mut map, "transcript"),
            uri: take_string(&mut map, "uri"),
            extra: map,
        },
        "blob" => Part::Blob {
            modality: take_optional_modality(&mut map, "modality"),
            mime_type: take_optional_string(&mut map, "mime_type"),
            transcript: take_optional_string(&mut map, "transcript"),
            content: take_string(&mut map, "content"),
            extra: map,
        },
        _ => Part::Unknown(Value::Object(map)),
    }
}

fn is_string(map: &Map<String, Value>, key: &str) -> bool {
    matches!(map.get(key), Some(Value::String(_)))
}

fn is_optional_string(map: &Map<String, Value>, key: &str) -> bool {
    matches!(map.get(key), None | Some(Value::Null | Value::String(_)))
}

fn take_string(map: &mut Map<String, Value>, key: &str) -> String {
    match map.shift_remove(key) {
        Some(Value::String(s)) => s,
        _ => String::new(),
    }
}

/// Removes and returns a string field, leaving explicit JSON `null` in `map` (D65).
fn take_optional_string(map: &mut Map<String, Value>, key: &str) -> Option<String> {
    if matches!(map.get(key), Some(Value::String(_))) {
        match map.shift_remove(key) {
            Some(Value::String(s)) => Some(s),
            _ => None,
        }
    } else {
        None
    }
}

fn take_optional_modality(map: &mut Map<String, Value>, key: &str) -> Option<Modality> {
    take_optional_string(map, key).map(Modality::from_owned)
}

enum MessageKey {
    Role,
    Name,
    Parts,
    FinishReason,
    Extra(String),
}

impl<'de> Deserialize<'de> for MessageKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = MessageKey;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a message field name")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(match v {
                    "role" => MessageKey::Role,
                    "name" => MessageKey::Name,
                    "parts" => MessageKey::Parts,
                    "finish_reason" => MessageKey::FinishReason,
                    other => MessageKey::Extra(other.to_owned()),
                })
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(match v.as_str() {
                    "role" => MessageKey::Role,
                    "name" => MessageKey::Name,
                    "parts" => MessageKey::Parts,
                    "finish_reason" => MessageKey::FinishReason,
                    _ => MessageKey::Extra(v),
                })
            }
        }

        deserializer.deserialize_str(Visitor)
    }
}

fn drain_seq_ignored<'de, A: serde::de::SeqAccess<'de>>(mut seq: A) -> Result<(), A::Error> {
    while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
    Ok(())
}

fn drain_map_ignored<'de, A: serde::de::MapAccess<'de>>(mut map: A) -> Result<(), A::Error> {
    while map
        .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
        .is_some()
    {}
    Ok(())
}

macro_rules! impl_ignored_visits {
    ($invalid:expr) => {
        fn visit_bool<E: serde::de::Error>(self, _v: bool) -> Result<Self::Value, E> {
            Ok($invalid)
        }

        fn visit_i64<E: serde::de::Error>(self, _v: i64) -> Result<Self::Value, E> {
            Ok($invalid)
        }

        fn visit_u64<E: serde::de::Error>(self, _v: u64) -> Result<Self::Value, E> {
            Ok($invalid)
        }

        fn visit_f64<E: serde::de::Error>(self, _v: f64) -> Result<Self::Value, E> {
            Ok($invalid)
        }

        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            serde::de::IgnoredAny::deserialize(deserializer)?;
            Ok($invalid)
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            drain_map_ignored(map)?;
            Ok($invalid)
        }
    };
}

enum RoleOrInvalid {
    Role(Role),
    Invalid,
}

impl<'de> Deserialize<'de> for RoleOrInvalid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = RoleOrInvalid;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a message role")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(RoleOrInvalid::Role(Role::from(v)))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(RoleOrInvalid::Role(Role::from_owned(v)))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(RoleOrInvalid::Invalid)
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(RoleOrInvalid::Invalid)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<Self::Value, A::Error> {
                drain_seq_ignored(seq)?;
                Ok(RoleOrInvalid::Invalid)
            }

            impl_ignored_visits!(RoleOrInvalid::Invalid);
        }

        deserializer.deserialize_any(Visitor)
    }
}

enum NullableStringOrInvalid {
    Null,
    Str(String),
    Invalid,
}

impl<'de> Deserialize<'de> for NullableStringOrInvalid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = NullableStringOrInvalid;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an optional string")
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(NullableStringOrInvalid::Null)
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(NullableStringOrInvalid::Null)
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(NullableStringOrInvalid::Str(v.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(NullableStringOrInvalid::Str(v))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<Self::Value, A::Error> {
                drain_seq_ignored(seq)?;
                Ok(NullableStringOrInvalid::Invalid)
            }

            impl_ignored_visits!(NullableStringOrInvalid::Invalid);
        }

        deserializer.deserialize_any(Visitor)
    }
}

enum PartsOrInvalid {
    Parts(Vec<Part>),
    Invalid,
}

impl<'de> Deserialize<'de> for PartsOrInvalid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = PartsOrInvalid;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a parts array")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(part) = seq.next_element::<Part>()? {
                    out.push(part);
                }
                Ok(PartsOrInvalid::Parts(out))
            }

            fn visit_str<E: serde::de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(PartsOrInvalid::Invalid)
            }

            fn visit_string<E: serde::de::Error>(self, _v: String) -> Result<Self::Value, E> {
                Ok(PartsOrInvalid::Invalid)
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(PartsOrInvalid::Invalid)
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(PartsOrInvalid::Invalid)
            }

            impl_ignored_visits!(PartsOrInvalid::Invalid);
        }

        deserializer.deserialize_any(Visitor)
    }
}

struct MessageWithPresence {
    message: Message,
    has_parts: bool,
}

impl<'de> Deserialize<'de> for MessageWithPresence {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MessageVisitor;

        impl<'de> serde::de::Visitor<'de> for MessageVisitor {
            type Value = MessageWithPresence;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a message object")
            }

            fn visit_bool<E: serde::de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Err(E::custom("message must be a JSON object"))
            }

            fn visit_i64<E: serde::de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Err(E::custom("message must be a JSON object"))
            }

            fn visit_u64<E: serde::de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Err(E::custom("message must be a JSON object"))
            }

            fn visit_f64<E: serde::de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Err(E::custom("message must be a JSON object"))
            }

            fn visit_str<E: serde::de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Err(E::custom("message must be a JSON object"))
            }

            fn visit_string<E: serde::de::Error>(self, _v: String) -> Result<Self::Value, E> {
                Err(E::custom("message must be a JSON object"))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Err(E::custom("message must be a JSON object"))
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Err(E::custom("message must be a JSON object"))
            }

            fn visit_some<D: Deserializer<'de>>(
                self,
                _deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                Err(serde::de::Error::custom("message must be a JSON object"))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                _seq: A,
            ) -> Result<Self::Value, A::Error> {
                Err(serde::de::Error::custom("message must be a JSON object"))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut role: Option<RoleOrInvalid> = None;
                let mut name: Option<Result<String, ()>> = None;
                let mut finish_reason: Option<Result<String, ()>> = None;
                let mut parts: Option<PartsOrInvalid> = None;
                let mut has_parts = false;
                let mut extra = Map::new();

                while let Some(key) = map.next_key::<MessageKey>()? {
                    match key {
                        MessageKey::Role => {
                            role = Some(map.next_value::<RoleOrInvalid>()?);
                        }
                        MessageKey::Name => match map.next_value::<NullableStringOrInvalid>()? {
                            NullableStringOrInvalid::Str(s) => {
                                name = Some(Ok(s));
                                extra.shift_remove("name");
                            }
                            NullableStringOrInvalid::Null => {
                                name = None;
                                extra.insert("name".to_owned(), Value::Null);
                            }
                            NullableStringOrInvalid::Invalid => {
                                name = Some(Err(()));
                            }
                        },
                        MessageKey::FinishReason => {
                            match map.next_value::<NullableStringOrInvalid>()? {
                                NullableStringOrInvalid::Str(s) => {
                                    finish_reason = Some(Ok(s));
                                    extra.shift_remove("finish_reason");
                                }
                                NullableStringOrInvalid::Null => {
                                    finish_reason = None;
                                    extra.insert("finish_reason".to_owned(), Value::Null);
                                }
                                NullableStringOrInvalid::Invalid => {
                                    finish_reason = Some(Err(()));
                                }
                            }
                        }
                        MessageKey::Parts => {
                            has_parts = true;
                            parts = Some(map.next_value::<PartsOrInvalid>()?);
                        }
                        MessageKey::Extra(k) => {
                            extra.insert(k, map.next_value::<Value>()?);
                        }
                    }
                }

                let Some(RoleOrInvalid::Role(role)) = role else {
                    return Err(serde::de::Error::custom("message role must be a string"));
                };
                let name = match name {
                    None => None,
                    Some(Ok(s)) => Some(s),
                    Some(Err(())) => {
                        return Err(serde::de::Error::custom("message name must be a string"));
                    }
                };
                let finish_reason = match finish_reason {
                    None => None,
                    Some(Ok(s)) => Some(s),
                    Some(Err(())) => {
                        return Err(serde::de::Error::custom(
                            "message finish_reason must be a string",
                        ));
                    }
                };
                let parts = match parts {
                    None => Vec::new(),
                    Some(PartsOrInvalid::Parts(p)) => p,
                    Some(PartsOrInvalid::Invalid) => {
                        return Err(serde::de::Error::custom("message parts must be an array"));
                    }
                };

                Ok(MessageWithPresence {
                    message: Message {
                        role,
                        name,
                        parts,
                        finish_reason,
                        extra,
                    },
                    has_parts,
                })
            }
        }

        deserializer.deserialize_any(MessageVisitor)
    }
}

struct MessagesChecked {
    messages: Vec<Message>,
    any_has_parts: bool,
}

impl<'de> Deserialize<'de> for MessagesChecked {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MessagesCheckedVisitor;

        impl<'de> serde::de::Visitor<'de> for MessagesCheckedVisitor {
            type Value = MessagesChecked;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON array of messages")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut messages = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                let mut any_has_parts = false;
                while let Some(item) = seq.next_element::<MessageWithPresence>()? {
                    any_has_parts |= item.has_parts;
                    messages.push(item.message);
                }
                Ok(MessagesChecked {
                    messages,
                    any_has_parts,
                })
            }
        }

        deserializer.deserialize_seq(MessagesCheckedVisitor)
    }
}

fn message_from_value(value: Value) -> Result<Message, &'static str> {
    let Value::Object(mut map) = value else {
        return Err("message must be a JSON object");
    };
    let Some(Value::String(_)) = map.get("role") else {
        return Err("message role must be a string");
    };
    if !is_optional_string(&map, "name") {
        return Err("message name must be a string");
    }
    if !is_optional_string(&map, "finish_reason") {
        return Err("message finish_reason must be a string");
    }
    if !matches!(map.get("parts"), None | Some(Value::Array(_))) {
        return Err("message parts must be an array");
    }
    let role = Role::from_owned(take_string(&mut map, "role"));
    let name = take_optional_string(&mut map, "name");
    let finish_reason = take_optional_string(&mut map, "finish_reason");
    let parts = match map.shift_remove("parts") {
        Some(Value::Array(items)) => items.into_iter().map(part_from_value).collect(),
        _ => Vec::new(),
    };
    Ok(Message {
        role,
        name,
        parts,
        finish_reason,
        extra: map,
    })
}

fn string_schema(description: &'static str) -> utoipa::openapi::schema::ObjectBuilder {
    utoipa::openapi::schema::ObjectBuilder::new()
        .schema_type(utoipa::openapi::schema::Type::String)
        .description(Some(description))
}

const EXPLICIT_NULL: &str =
    " Omitted when absent. An explicit `null` from the source is kept (D65).";

fn nullable_string(description: &str) -> SchemaRef {
    utoipa::openapi::schema::ObjectBuilder::new()
        .schema_type(utoipa::openapi::schema::SchemaType::from_iter([
            utoipa::openapi::schema::Type::String,
            utoipa::openapi::schema::Type::Null,
        ]))
        .description(Some(format!("{description}{EXPLICIT_NULL}")))
        .into()
}

fn nullable_modality(description: &str) -> SchemaRef {
    utoipa::openapi::schema::OneOfBuilder::new()
        .description(Some(format!("{description}{EXPLICIT_NULL}")))
        .item(modality_schema())
        .item(
            utoipa::openapi::schema::ObjectBuilder::new()
                .schema_type(utoipa::openapi::schema::Type::Null),
        )
        .into()
}

fn any_schema(description: &'static str) -> utoipa::openapi::schema::ObjectBuilder {
    utoipa::openapi::schema::ObjectBuilder::new()
        .schema_type(utoipa::openapi::schema::SchemaType::AnyValue)
        .description(Some(description))
}

fn open_string_schema(
    description: &'static str,
) -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
    string_schema(description).into()
}

/// Object that keeps unmodelled fields (D65 `extra`).
fn open_object(description: &'static str) -> utoipa::openapi::schema::ObjectBuilder {
    utoipa::openapi::schema::ObjectBuilder::new()
        .description(Some(description))
        .additional_properties(Some(
            utoipa::openapi::schema::AdditionalProperties::FreeForm(true),
        ))
}

fn type_property(part_type: &'static str) -> utoipa::openapi::schema::ObjectBuilder {
    string_schema("Part type.").enum_values(Some([Value::from(part_type)]))
}

type SchemaRef = utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>;

/// Matches any `type` except the modelled part types (ECMA-262 regex, as JSON Schema uses).
/// Keeps `UnknownPart` disjoint from the known parts, so `Part`'s `oneOf` has one match.
const UNKNOWN_PART_TYPE_PATTERN: &str =
    "^(?!(text|reasoning|tool_call|tool_call_response|uri|blob)$)";

fn known_part(
    description: &'static str,
    part_type: &'static str,
    fields: Vec<(&'static str, SchemaRef, bool)>,
) -> SchemaRef {
    let mut builder = open_object(description)
        .property("type", type_property(part_type))
        .required("type");
    for (name, schema, required) in fields {
        builder = builder.property(name, schema);
        if required {
            builder = builder.required(name);
        }
    }
    builder.into()
}

fn modality_schema() -> SchemaRef {
    utoipa::openapi::Ref::from_schema_name(<Modality as utoipa::ToSchema>::name()).into()
}

/// The seven part components, in canonical order.
fn part_components() -> [(&'static str, SchemaRef); 7] {
    [
        (
            "TextPart",
            known_part(
                "Plain text.",
                "text",
                vec![("content", string_schema("The text.").into(), true)],
            ),
        ),
        (
            "ReasoningPart",
            known_part(
                "Model reasoning, separate from the user-visible text.",
                "reasoning",
                vec![("content", string_schema("The reasoning text.").into(), true)],
            ),
        ),
        (
            "ToolCallPart",
            known_part(
                "A tool or function call requested by the model.",
                "tool_call",
                vec![
                    (
                        "id",
                        nullable_string("Provider call id, when the source has one."),
                        false,
                    ),
                    ("name", string_schema("Tool name.").into(), true),
                    (
                        "arguments",
                        any_schema("Arguments, as JSON. Absent for a call without arguments.")
                            .into(),
                        false,
                    ),
                ],
            ),
        ),
        (
            "ToolCallResponsePart",
            known_part(
                "The result of a tool call.",
                "tool_call_response",
                vec![
                    (
                        "id",
                        nullable_string("Provider call id, when the source has one."),
                        false,
                    ),
                    ("response", any_schema("Tool result, as JSON.").into(), true),
                ],
            ),
        ),
        (
            "UriPart",
            known_part(
                "Media addressed by a URI, including `media://` after extraction.",
                "uri",
                vec![
                    (
                        "modality",
                        nullable_modality("Media kind, when known."),
                        false,
                    ),
                    (
                        "mime_type",
                        nullable_string("MIME type, when known."),
                        false,
                    ),
                    (
                        "transcript",
                        nullable_string(
                            "Spoken text of the media (an audio part's transcript), when known.",
                        ),
                        false,
                    ),
                    ("uri", string_schema("The URI.").into(), true),
                ],
            ),
        ),
        (
            "BlobPart",
            known_part(
                "Inline base64 media, before extraction replaces it with a URI.",
                "blob",
                vec![
                    (
                        "modality",
                        nullable_modality("Media kind, when known."),
                        false,
                    ),
                    (
                        "mime_type",
                        nullable_string("MIME type, when known."),
                        false,
                    ),
                    (
                        "transcript",
                        nullable_string(
                            "Spoken text of the media (an audio part's transcript), when known.",
                        ),
                        false,
                    ),
                    ("content", string_schema("Base64 payload.").into(), true),
                ],
            ),
        ),
        (
            "UnknownPart",
            open_object(
                "A part type this version does not model; render as JSON. Its `type` is never one \
                 of the modelled types, so exactly one `Part` branch matches a valid part. Parts \
                 that are not objects, or modelled types missing a required field, are kept \
                 verbatim by the server but are outside this schema.",
            )
            .property(
                "type",
                string_schema("Part type, when the payload has one.")
                    .pattern(Some(UNKNOWN_PART_TYPE_PATTERN)),
            )
            .into(),
        ),
    ]
}

/// Names of the seven part components, in canonical order.
pub fn part_component_names() -> [&'static str; 7] {
    part_components().map(|(name, _)| name)
}

impl utoipa::PartialSchema for Role {
    fn schema() -> SchemaRef {
        open_string_schema(
            "Message speaker. Known values are `system`, `user`, `assistant`, and `tool`. Any other string is kept.",
        )
    }
}

impl utoipa::ToSchema for Role {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("MessageRole")
    }
}

impl utoipa::PartialSchema for Modality {
    fn schema() -> SchemaRef {
        open_string_schema(
            "Media kind. Known values are `image`, `video`, and `audio`. Any other string is kept.",
        )
    }
}

impl utoipa::ToSchema for Modality {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("Modality")
    }
}

impl utoipa::PartialSchema for Part {
    fn schema() -> SchemaRef {
        let mut one_of = utoipa::openapi::schema::OneOfBuilder::new().description(Some(
            "One part of a canonical message. Spec 01 § Canonical message format.",
        ));
        for (name, _) in part_components() {
            one_of = one_of.item(utoipa::openapi::Ref::from_schema_name(name));
        }
        one_of.into()
    }
}

impl utoipa::ToSchema for Part {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("Part")
    }

    fn schemas(schemas: &mut Vec<(String, SchemaRef)>) {
        for (name, schema) in part_components() {
            schemas.push((name.to_owned(), schema));
        }
        schemas.push((
            <Modality as utoipa::ToSchema>::name().into(),
            <Modality as utoipa::PartialSchema>::schema(),
        ));
        <Modality as utoipa::ToSchema>::schemas(schemas);
    }
}

impl utoipa::PartialSchema for Message {
    fn schema() -> SchemaRef {
        utoipa::openapi::schema::ObjectBuilder::new()
            .description(Some(
                "One message in a conversation. Spec 01 § Canonical message format.",
            ))
            .additional_properties(Some(
                utoipa::openapi::schema::AdditionalProperties::FreeForm(true),
            ))
            .property(
                "role",
                utoipa::openapi::Ref::from_schema_name(<Role as utoipa::ToSchema>::name()),
            )
            .required("role")
            .property("name", nullable_string("Optional speaker name."))
            .property(
                "parts",
                utoipa::openapi::schema::ArrayBuilder::new()
                    .description(Some(
                        "Message parts. Always present; empty when the message has none.",
                    ))
                    .items(utoipa::openapi::Ref::from_schema_name(
                        <Part as utoipa::ToSchema>::name(),
                    )),
            )
            .required("parts")
            .property("finish_reason", nullable_string("Why generation stopped."))
            .into()
    }
}

impl utoipa::ToSchema for Message {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("Message")
    }

    fn schemas(schemas: &mut Vec<(String, SchemaRef)>) {
        schemas.push((
            <Role as utoipa::ToSchema>::name().into(),
            <Role as utoipa::PartialSchema>::schema(),
        ));
        <Role as utoipa::ToSchema>::schemas(schemas);
        schemas.push((
            <Part as utoipa::ToSchema>::name().into(),
            <Part as utoipa::PartialSchema>::schema(),
        ));
        <Part as utoipa::ToSchema>::schemas(schemas);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(value: &str) -> Value {
        serde_json::from_str(value).unwrap()
    }

    fn round_trip_part(input: &str) -> Part {
        let value = json(input);
        let part: Part = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(&part).unwrap(), value);
        part
    }

    #[test]
    fn each_part_type_round_trips() {
        assert!(matches!(
            round_trip_part(r#"{"type":"text","content":"hi"}"#),
            Part::Text { .. }
        ));
        assert!(matches!(
            round_trip_part(r#"{"type":"reasoning","content":"because"}"#),
            Part::Reasoning { .. }
        ));
        assert!(matches!(
            round_trip_part(r#"{"type":"tool_call","name":"lookup","arguments":{"q":"x"}}"#),
            Part::ToolCall { id: None, .. }
        ));
        assert!(matches!(
            round_trip_part(r#"{"type":"tool_call","id":"c1","name":"lookup","arguments":[1]}"#),
            Part::ToolCall { id: Some(_), .. }
        ));
        assert!(matches!(
            round_trip_part(r#"{"type":"tool_call_response","response":"ok"}"#),
            Part::ToolCallResponse { .. }
        ));
        let uri = round_trip_part(
            r#"{"type":"uri","modality":"image","mime_type":"image/png","uri":"https://example.com/a.png"}"#,
        );
        assert!(uri.is_media());
        let blob = round_trip_part(r#"{"type":"blob","modality":"audio","content":"AAAA"}"#);
        assert!(blob.is_media());
        assert!(!round_trip_part(r#"{"type":"text","content":"hi"}"#).is_media());
    }

    #[test]
    fn unknown_part_type_is_preserved() {
        let input =
            json(r#"{"type":"image_url","image_url":{"url":"https://example.com/a.png"},"z":1}"#);
        let part: Part = serde_json::from_value(input.clone()).unwrap();
        assert!(matches!(part, Part::Unknown(_)));
        assert_eq!(serde_json::to_value(&part).unwrap(), input);
    }

    #[test]
    fn missing_required_field_becomes_unknown() {
        let input = json(r#"{"type":"text","cache_control":{"type":"ephemeral"}}"#);
        let part: Part = serde_json::from_value(input.clone()).unwrap();
        assert!(matches!(part, Part::Unknown(_)));
        assert_eq!(serde_json::to_value(&part).unwrap(), input);

        let wrong = json(r#"{"type":"tool_call","name":"lookup","arguments":1,"id":7}"#);
        let part: Part = serde_json::from_value(wrong.clone()).unwrap();
        assert!(matches!(part, Part::Unknown(_)));
        assert_eq!(serde_json::to_value(&part).unwrap(), wrong);
    }

    #[test]
    fn extra_fields_stay_on_the_typed_part_and_round_trip() {
        let input = json(
            r#"{"type":"text","content":"hi","cache_control":{"type":"ephemeral"},"z":true,"a":1}"#,
        );
        let part: Part = serde_json::from_value(input.clone()).unwrap();
        match &part {
            Part::Text { content, extra } => {
                assert_eq!(content, "hi");
                let keys: Vec<_> = extra.keys().cloned().collect();
                assert_eq!(keys, ["cache_control", "z", "a"]);
            }
            other => panic!("expected text, got {other:?}"),
        }
        assert_eq!(serde_json::to_value(&part).unwrap(), input);
    }

    #[test]
    fn message_extra_fields_round_trip_after_known_fields() {
        let input = json(
            r#"{"role":"user","name":"ada","parts":[{"type":"text","content":"hi","cache_control":{"type":"ephemeral"}}],"finish_reason":"stop","z":1,"a":2}"#,
        );
        let message: Message = serde_json::from_value(input.clone()).unwrap();
        assert_eq!(message.role, Role::User);
        assert!(matches!(message.parts.as_slice(), [Part::Text { .. }]));
        let keys: Vec<_> = message.extra.keys().cloned().collect();
        assert_eq!(keys, ["z", "a"]);
        assert_eq!(serde_json::to_value(&message).unwrap(), input);
    }

    #[test]
    fn other_role_and_modality_round_trip() {
        let message: Message = serde_json::from_str(r#"{"role":"developer","parts":[]}"#).unwrap();
        assert_eq!(message.role, Role::Other("developer".to_owned()));
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#"{"role":"developer","parts":[]}"#
        );

        let part = round_trip_part(r#"{"type":"uri","modality":"hologram","uri":"media://abc"}"#);
        match part {
            Part::Uri { modality, .. } => {
                assert_eq!(modality, Some(Modality::Other("hologram".to_owned())));
            }
            other => panic!("expected uri, got {other:?}"),
        }
    }

    #[test]
    fn missing_parts_defaults_to_empty_and_is_written_back() {
        let message: Message = serde_json::from_str(r#"{"role":"system"}"#).unwrap();
        assert!(message.parts.is_empty());
        assert_eq!(
            messages_to_json(&[message]),
            r#"[{"role":"system","parts":[]}]"#
        );
    }

    #[test]
    fn tool_call_without_arguments_stays_typed() {
        let part = round_trip_part(r#"{"type":"tool_call","id":"c1","name":"get_time"}"#);
        assert!(matches!(
            part,
            Part::ToolCall {
                arguments: None,
                ..
            }
        ));

        let part = round_trip_part(r#"{"type":"tool_call","name":"get_time","arguments":null}"#);
        assert!(matches!(
            part,
            Part::ToolCall {
                arguments: Some(Value::Null),
                ..
            }
        ));
    }

    #[test]
    fn a_blob_transcript_round_trips() {
        let input = r#"{"type":"blob","modality":"audio","mime_type":"audio/wav","transcript":"hi","content":"QQ=="}"#;
        let part: Part = serde_json::from_str(input).unwrap();
        assert!(matches!(
            &part,
            Part::Blob { transcript: Some(text), extra, .. } if text == "hi" && extra.is_empty()
        ));
        assert_eq!(serde_json::to_string(&part).unwrap(), input);
    }

    #[test]
    fn a_uri_transcript_round_trips() {
        let input = r#"{"type":"uri","modality":"audio","mime_type":"audio/wav","transcript":"What's my balance?","uri":"media://abc"}"#;
        let part: Part = serde_json::from_str(input).unwrap();
        assert!(matches!(
            &part,
            Part::Uri { transcript: Some(text), extra, .. } if text == "What's my balance?" && extra.is_empty()
        ));
        assert_eq!(serde_json::to_string(&part).unwrap(), input);
    }

    #[test]
    fn a_null_transcript_is_preserved() {
        let input = r#"{"type":"uri","uri":"https://example.com/a.wav","transcript":null}"#;
        let part: Part = serde_json::from_str(input).unwrap();
        assert!(matches!(
            &part,
            Part::Uri { transcript: None, extra, .. } if extra.get("transcript") == Some(&Value::Null)
        ));
        assert_eq!(serde_json::to_string(&part).unwrap(), input);
    }

    #[test]
    fn a_non_string_transcript_makes_the_part_unknown() {
        let input = r#"{"type":"blob","modality":"audio","transcript":3,"content":"QQ=="}"#;
        let part: Part = serde_json::from_str(input).unwrap();
        assert_eq!(part, Part::Unknown(json(input)));
        assert_eq!(serde_json::to_string(&part).unwrap(), input);
    }

    #[test]
    fn a_part_without_transcript_writes_no_key() {
        let input =
            r#"{"type":"blob","modality":"audio","mime_type":"audio/wav","content":"QQ=="}"#;
        let part: Part = serde_json::from_str(input).unwrap();
        assert!(matches!(
            &part,
            Part::Blob {
                transcript: None,
                ..
            }
        ));
        assert_eq!(serde_json::to_string(&part).unwrap(), input);
    }

    #[test]
    fn explicit_nulls_round_trip() {
        let input = json(
            r#"{"role":"assistant","name":null,"parts":[{"type":"tool_call","id":null,"name":"f","arguments":{}},{"type":"uri","modality":null,"mime_type":null,"uri":"https://example.com/a.png"}],"finish_reason":null}"#,
        );
        let message: Message = serde_json::from_value(input.clone()).unwrap();
        assert_eq!(message.name, None);
        assert_eq!(message.finish_reason, None);
        assert!(matches!(message.parts[0], Part::ToolCall { id: None, .. }));
        assert!(matches!(
            message.parts[1],
            Part::Uri {
                modality: None,
                mime_type: None,
                ..
            }
        ));
        assert_eq!(serde_json::to_value(&message).unwrap(), input);
    }

    #[test]
    fn typed_name_wins_over_null_in_extra() {
        let mut message: Message =
            serde_json::from_str(r#"{"role":"user","name":null,"parts":[]}"#).unwrap();
        message.name = Some("x".to_owned());
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#"{"role":"user","name":"x","parts":[]}"#
        );
    }

    #[test]
    fn typed_part_fields_win_over_extra() {
        let mut extra = Map::new();
        extra.insert("type".to_owned(), Value::String("blob".to_owned()));
        extra.insert("modality".to_owned(), Value::Null);
        let part = Part::Uri {
            modality: Some(Modality::Image),
            mime_type: None,
            transcript: None,
            uri: "media://abc".to_owned(),
            extra,
        };
        let value = serde_json::to_value(&part).unwrap();
        let object = value.as_object().unwrap();
        assert_eq!(object.get("type").and_then(Value::as_str), Some("uri"));
        assert_eq!(
            object.get("modality").and_then(Value::as_str),
            Some("image")
        );
        assert_eq!(object.keys().filter(|key| *key == "type").count(), 1);
        assert_eq!(object.keys().filter(|key| *key == "modality").count(), 1);
    }

    #[test]
    fn role_and_modality_deserialize_from_owned_and_escaped_strings() {
        let role: Role = serde_json::from_value(Value::String("user".to_owned())).unwrap();
        assert_eq!(role, Role::User);
        let role: Role = serde_json::from_str(r#""us\u0065r""#).unwrap();
        assert_eq!(role, Role::User);
        let modality: Modality = serde_json::from_value(Value::String("image".to_owned())).unwrap();
        assert_eq!(modality, Modality::Image);
    }

    #[test]
    fn spec_example_parses_and_snapshots() {
        let raw = include_str!("../tests/data/genai_messages.json");
        let messages = parse_messages(raw).unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[0].role, Role::System);
        assert!(messages[1].parts.iter().any(Part::is_media));
        assert_eq!(messages[4].finish_reason.as_deref(), Some("stop"));
        assert_eq!(
            messages,
            parse_messages(&messages_to_json(&messages)).unwrap()
        );

        insta::with_settings!({
            snapshot_path => "../tests/snapshots",
            prepend_module_to_snapshot => false,
        }, {
            insta::assert_snapshot!("messages", serde_json::to_string_pretty(&messages).unwrap());
        });
    }

    #[test]
    fn non_object_part_is_unknown() {
        let part: Part = serde_json::from_str(r#""bare""#).unwrap();
        assert_eq!(part, Part::Unknown(Value::String("bare".to_owned())));
    }

    fn schema_pretty<T: utoipa::PartialSchema>() -> String {
        serde_json::to_string_pretty(&T::schema()).unwrap()
    }

    #[test]
    fn message_schemas_snapshot() {
        assert_eq!(
            <Role as utoipa::ToSchema>::name(),
            std::borrow::Cow::Borrowed("MessageRole")
        );
        let mut registered = Vec::new();
        <Part as utoipa::ToSchema>::schemas(&mut registered);
        let mut components = Map::new();
        for (name, schema) in registered {
            components.insert(name, serde_json::to_value(schema).unwrap());
        }
        let part = serde_json::json!({
            "schema": serde_json::to_value(<Part as utoipa::PartialSchema>::schema()).unwrap(),
            "components": Value::Object(components),
        });

        insta::with_settings!({
            snapshot_path => "../tests/snapshots",
            prepend_module_to_snapshot => false,
        }, {
            insta::assert_snapshot!("role_schema", schema_pretty::<Role>());
            insta::assert_snapshot!("modality_schema", schema_pretty::<Modality>());
            insta::assert_snapshot!("part_schema", serde_json::to_string_pretty(&part).unwrap());
            insta::assert_snapshot!("message_schema", schema_pretty::<Message>());
        });
    }

    #[test]
    fn parse_messages_checked_tracks_parts_key_presence() {
        let (empty, has_parts) = parse_messages_checked("[]").unwrap();
        assert!(empty.is_empty());
        assert!(!has_parts);

        let (one_with_parts, has_parts) =
            parse_messages_checked(r#"[{"role":"user","parts":[{"type":"text","content":"hi"}]}]"#)
                .unwrap();
        assert_eq!(one_with_parts.len(), 1);
        assert!(has_parts);

        let (one_without_parts, has_parts) =
            parse_messages_checked(r#"[{"role":"user","content":"hi"}]"#).unwrap();
        assert_eq!(one_without_parts.len(), 1);
        assert!(!has_parts);

        let (mixed, has_parts) = parse_messages_checked(
            r#"[{"role":"user","content":"hi"},{"role":"assistant","parts":[]}]"#,
        )
        .unwrap();
        assert_eq!(mixed.len(), 2);
        assert!(has_parts);

        assert!(parse_messages_checked("[] trailing").is_err());
    }

    #[test]
    fn part_fast_path_and_extra_fields_round_trip_identically() {
        for (raw, expected_round_trip) in [
            (r#"{"type":"text","content":"hi"}"#, None),
            (r#"{"type":"reasoning","content":"why"}"#, None),
            (r#"{"type":"text","content":"hi","z":1,"a":2}"#, None),
            (
                r#"{"content":"x","type":"text"}"#,
                Some(r#"{"type":"text","content":"x"}"#),
            ),
            (r#"{"type":"text","content":42}"#, None),
            ("123", None),
            ("null", None),
            ("true", None),
            ("[]", None),
            (r#""hi""#, None),
        ] {
            let part: Part = serde_json::from_str(raw).unwrap();
            let round_trip = serde_json::to_string(&part).unwrap();
            assert_eq!(round_trip, expected_round_trip.unwrap_or(raw));
        }
    }

    #[test]
    fn messages_from_value_matches_parse_messages() {
        let samples = [
            "[]",
            include_str!("../tests/data/genai_messages.json"),
            r#"[{"role":"assistant","name":null,"parts":[{"type":"tool_call","id":null,"name":"f","arguments":{}},{"type":"tool_call_response","id":"c1","response":{"ok":true},"extra":1},{"type":"uri","modality":"image","mime_type":null,"transcript":"cap","uri":"media://1","z":9},{"type":"blob","modality":null,"mime_type":"audio/wav","transcript":null,"content":"QQ=="},{"type":"custom","foo":"bar"}],"finish_reason":null,"tail":true}]"#,
        ];
        for raw in samples {
            let expected = parse_messages(raw).unwrap();
            let actual = messages_from_value(json(raw)).unwrap();
            assert_eq!(actual, expected);
            assert_eq!(messages_to_json(&actual), messages_to_json(&expected));
        }

        assert_eq!(
            messages_from_value(json("{}")).unwrap_err(),
            "messages must be a JSON array"
        );
        assert_eq!(
            messages_from_value(json("[123]")).unwrap_err(),
            "message must be a JSON object"
        );
        assert_eq!(
            messages_from_value(json("[{}]")).unwrap_err(),
            "message role must be a string"
        );
        assert_eq!(
            messages_from_value(json(r#"[{"role":"user","name":1}]"#)).unwrap_err(),
            "message name must be a string"
        );
        assert_eq!(
            messages_from_value(json(r#"[{"role":"user","finish_reason":1}]"#)).unwrap_err(),
            "message finish_reason must be a string"
        );
        assert_eq!(
            messages_from_value(json(r#"[{"role":"user","parts":null}]"#)).unwrap_err(),
            "message parts must be an array"
        );
    }

    #[test]
    fn message_deserialize_errors_preserve_precedence_and_hide_payload() {
        let err = serde_json::from_str::<Message>(r#""secret-payload-xyz""#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("message must be a JSON object"), "{err}");
        assert!(!err.contains("secret-payload-xyz"), "{err}");

        for (raw, expected) in [
            (
                r#"{"role":{},"z":"secret-xyz"}"#,
                "message role must be a string",
            ),
            (
                r#"{"role":"user","name":["secret-xyz"]}"#,
                "message name must be a string",
            ),
            (
                r#"{"role":"user","finish_reason":{"secret":"xyz"}}"#,
                "message finish_reason must be a string",
            ),
            (
                r#"{"role":"user","parts":{"secret":"xyz"}}"#,
                "message parts must be an array",
            ),
            (r#"{"parts":1,"role":2}"#, "message role must be a string"),
            (
                r#"{"parts":[{"type":"text","content":"hi"}],"role":2}"#,
                "message role must be a string",
            ),
        ] {
            let err = serde_json::from_str::<Message>(raw)
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected), "{raw} -> {err}");
            assert!(!err.contains("secret"), "{raw} -> {err}");
        }
    }

    #[test]
    fn one_key_text_and_reasoning_parts_become_unknown() {
        for (raw, expected_type) in [
            (r#"{"type":"text"}"#, "text"),
            (r#"{"type":"reasoning"}"#, "reasoning"),
        ] {
            let part: Part = serde_json::from_str(raw).unwrap();
            assert_eq!(
                part,
                Part::Unknown(serde_json::json!({ "type": expected_type }))
            );
            assert_eq!(serde_json::to_string(&part).unwrap(), raw);
        }
    }

    #[test]
    fn duplicate_keys_in_message_and_part_follow_last_write_wins() {
        let msg: Message =
            serde_json::from_str(r#"{"role":"user","name":null,"name":"ada"}"#).unwrap();
        assert_eq!(msg.name.as_deref(), Some("ada"));
        assert!(!msg.extra.contains_key("name"));

        let msg: Message =
            serde_json::from_str(r#"{"role":"user","name":123,"name":null}"#).unwrap();
        assert_eq!(msg.name, None);
        assert_eq!(msg.extra.get("name"), Some(&Value::Null));

        let (msgs, has_parts) =
            parse_messages_checked(r#"[{"role":"user","parts":null,"parts":[]}]"#).unwrap();
        assert!(has_parts);
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].parts.is_empty());

        let part: Part =
            serde_json::from_str(r#"{"type":"text","content":"a","content":"b"}"#).unwrap();
        assert_eq!(
            part,
            Part::Text {
                content: "b".to_owned(),
                extra: Map::new(),
            }
        );

        let part: Part =
            serde_json::from_str(r#"{"type":"text","content":"a","type":"unknown"}"#).unwrap();
        assert_eq!(
            part,
            Part::Unknown(serde_json::json!({ "type": "unknown", "content": "a" }))
        );
    }
}
