//! Errors from parsing identifiers and stored values, and from building columnar batches.
//!
//! Messages name the field and the reason. They never include payload content
//! (prompts, completions, attribute values). Spec README § Cross-cutting conventions.

/// Errors from parsing identifiers and stored values, and from building columnar batches.
///
/// Messages name the field and the reason. They never include payload content
/// (prompts, completions, attribute values). Spec README § Cross-cutting conventions.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    /// A trace id, span id, project id, or org id failed validation.
    #[error("invalid {kind}: {reason}")]
    InvalidId {
        /// Which id failed (`trace_id`, `span_id`, `project_id`, `org_id`).
        kind: &'static str,
        /// Static reason. Never the rejected input.
        reason: &'static str,
    },
    /// Columnar batch or schema construction failed.
    ///
    /// Spec 03 § WAL payload. `ColumnError` messages never include payload content.
    #[error(transparent)]
    Column(#[from] statam_column::ColumnError),
    /// A stored enum string is not one of the canonical spellings.
    ///
    /// `value` is an enum token, truncated to 64 characters.
    #[error("unknown {kind} value: {value:?}")]
    UnknownVariant {
        /// Enum name, for example `span_kind`.
        kind: &'static str,
        /// The rejected token, at most 64 characters.
        value: String,
    },
}

/// An RFC 3339 timestamp could not be parsed into nanoseconds.
///
/// Messages are static and never include the input.
#[derive(Debug, thiserror::Error)]
pub enum TimeError {
    /// The text is not a strict RFC 3339 timestamp.
    #[error("invalid RFC 3339 timestamp")]
    Invalid,
    /// The instant does not fit in `i64` nanoseconds since the Unix epoch.
    #[error("timestamp out of range")]
    OutOfRange,
}

impl CoreError {
    /// Builds [`CoreError::UnknownVariant`], truncating `value` to 64 characters.
    pub(crate) fn unknown_variant(kind: &'static str, value: &str) -> Self {
        const MAX_CHARS: usize = 64;
        let value = if value.chars().count() > MAX_CHARS {
            value.chars().take(MAX_CHARS).collect()
        } else {
            value.to_owned()
        };
        Self::UnknownVariant { kind, value }
    }
}
