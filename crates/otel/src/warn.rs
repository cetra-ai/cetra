//! Warning codes stored in `cetra.normalize_warning`.
//!
//! Spec 02 rule 18. The normalizer writes the attribute from N4 on.
#![allow(dead_code)]

/// Recoverable oddity found while normalizing one span.
///
/// Variant order is alphabetical on [`Warning::code`], and `Ord` follows it.
/// [`Warnings::to_attribute`] relies on that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Warning {
    DuplicateKey,
    EndBeforeStart,
    InputExcludesCache,
    InvalidEventTime,
    InvalidNumber,
    InvalidPromptVersion,
    MaxDepth,
    PromptVersionWithoutName,
}

impl Warning {
    const ALL: [Self; 8] = [
        Self::DuplicateKey,
        Self::EndBeforeStart,
        Self::InputExcludesCache,
        Self::InvalidEventTime,
        Self::InvalidNumber,
        Self::InvalidPromptVersion,
        Self::MaxDepth,
        Self::PromptVersionWithoutName,
    ];

    #[inline]
    const fn bit(self) -> u8 {
        match self {
            Self::DuplicateKey => 1 << 0,
            Self::EndBeforeStart => 1 << 1,
            Self::InputExcludesCache => 1 << 2,
            Self::InvalidEventTime => 1 << 3,
            Self::InvalidNumber => 1 << 4,
            Self::InvalidPromptVersion => 1 << 5,
            Self::MaxDepth => 1 << 6,
            Self::PromptVersionWithoutName => 1 << 7,
        }
    }

    /// Snake_case code written into the warning attribute.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::DuplicateKey => "duplicate_key",
            Self::EndBeforeStart => "end_before_start",
            Self::InputExcludesCache => "input_excludes_cache",
            Self::InvalidEventTime => "invalid_event_time",
            Self::InvalidNumber => "invalid_number",
            Self::InvalidPromptVersion => "invalid_prompt_version",
            Self::MaxDepth => "max_depth",
            Self::PromptVersionWithoutName => "prompt_version_without_name",
        }
    }
}

/// Deduplicated warnings for one span, in [`Warning`] order.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Warnings(u8);

impl Warnings {
    #[inline]
    pub(crate) fn add(&mut self, warning: Warning) {
        self.0 |= warning.bit();
    }

    #[inline]
    pub(crate) fn contains(&self, warning: Warning) -> bool {
        (self.0 & warning.bit()) != 0
    }

    #[inline]
    pub(crate) fn append(&mut self, other: Warnings) {
        self.0 |= other.0;
    }

    /// `None` when empty. Otherwise a compact JSON array of codes, sorted.
    pub(crate) fn to_attribute(self) -> Option<String> {
        if self.0 == 0 {
            return None;
        }
        // Codes are snake_case identifiers, so they need no JSON escaping.
        let mut out = String::from("[");
        let mut first = true;
        for warning in Warning::ALL {
            if self.contains(warning) {
                if !first {
                    out.push(',');
                }
                first = false;
                out.push('"');
                out.push_str(warning.code());
                out.push('"');
            }
        }
        out.push(']');
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_order_are_alphabetical() {
        let ordered = [
            Warning::DuplicateKey,
            Warning::EndBeforeStart,
            Warning::InputExcludesCache,
            Warning::InvalidEventTime,
            Warning::InvalidNumber,
            Warning::InvalidPromptVersion,
            Warning::MaxDepth,
            Warning::PromptVersionWithoutName,
        ];
        let mut by_code = ordered;
        by_code.sort_by_key(|warning| warning.code());
        assert_eq!(ordered, by_code);
        let mut by_ord = ordered;
        by_ord.sort();
        assert_eq!(ordered, by_ord);
        assert_eq!(
            ordered.map(Warning::code),
            [
                "duplicate_key",
                "end_before_start",
                "input_excludes_cache",
                "invalid_event_time",
                "invalid_number",
                "invalid_prompt_version",
                "max_depth",
                "prompt_version_without_name",
            ]
        );
    }

    #[test]
    fn to_attribute_is_a_sorted_json_array_without_duplicates() {
        let mut warnings = Warnings::default();
        assert_eq!(warnings.to_attribute(), None);

        warnings.add(Warning::MaxDepth);
        warnings.add(Warning::DuplicateKey);
        warnings.add(Warning::InvalidNumber);
        warnings.add(Warning::DuplicateKey);
        assert_eq!(
            warnings.to_attribute().as_deref(),
            Some("[\"duplicate_key\",\"invalid_number\",\"max_depth\"]")
        );
    }

    #[test]
    fn warnings_u8_bitmask_preserves_order_and_json() {
        let mut all = Warnings::default();
        for warning in Warning::ALL {
            assert!(!all.contains(warning));
            all.add(warning);
            assert!(all.contains(warning));
        }
        assert_eq!(
            all.to_attribute().as_deref(),
            Some(
                "[\"duplicate_key\",\"end_before_start\",\"input_excludes_cache\",\"invalid_event_time\",\"invalid_number\",\"invalid_prompt_version\",\"max_depth\",\"prompt_version_without_name\"]"
            )
        );
        let mut a = Warnings::default();
        a.add(Warning::PromptVersionWithoutName);
        let mut b = Warnings::default();
        b.add(Warning::DuplicateKey);
        b.add(Warning::MaxDepth);
        a.append(b);
        assert_eq!(
            a.to_attribute().as_deref(),
            Some("[\"duplicate_key\",\"max_depth\",\"prompt_version_without_name\"]")
        );
    }
}
