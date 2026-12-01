//! Neutral physical types, schemas, and scalar values for `cetra-format`.

use std::fmt;
use std::sync::Arc;

use crate::FormatError;

const MAX_DECIMAL_PRECISION: u8 = 38;

/// Maximum allowed recursive `PhysicalType::List` nesting depth (`Utf8` = 0, `List(Utf8)` = 1).
pub const MAX_NESTING_DEPTH: usize = 8;

/// Calendar-aware SQL interval (`months`, `days`, `nanos`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Interval {
    /// Whole calendar months (may be negative).
    pub months: i32,
    /// Whole calendar days (may be negative).
    pub days: i32,
    /// Nanoseconds within a day (may be negative).
    pub nanos: i64,
}

impl Interval {
    /// Canonical nanosecond key (`30` days per month, `86_400_000_000_000` ns per day).
    pub const fn canonical_key(&self) -> i128 {
        self.months as i128 * 30 * 86_400_000_000_000
            + self.days as i128 * 86_400_000_000_000
            + self.nanos as i128
    }
}

/// Physical data types supported by `cetra-format`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PhysicalType {
    /// Untyped null column.
    Null,
    /// Boolean.
    Bool,
    /// Signed 64-bit integer.
    Int64,
    /// IEEE-754 64-bit float.
    Float64,
    /// Fixed-precision 128-bit decimal (`1 <= precision <= 38`, `-precision <= scale <= precision`).
    Decimal128 {
        /// Total decimal digits (`1..=38`).
        precision: u8,
        /// Fractional digits.
        scale: i8,
    },
    /// Nanoseconds since Unix epoch (`utc = true` for UTC-zoned timestamps, `false` for naive).
    TimestampNs {
        /// Whether the instant is UTC-zoned.
        utc: bool,
    },
    /// Days since Unix epoch (1970-01-01).
    Date32,
    /// Calendar interval (`months, days, nanos`).
    Interval,
    /// UTF-8 string.
    Utf8,
    /// Variable-length binary bytes.
    Binary,
    /// Fixed 8-byte binary.
    FixedBytes8,
    /// Fixed 16-byte binary.
    FixedBytes16,
    /// Homogeneous list of elements.
    List(Box<PhysicalType>),
    /// Map of non-null UTF-8 keys to nullable UTF-8 values.
    MapUtf8,
    /// Typed list of span events.
    Events,
    /// Typed list of span links.
    Links,
}

impl PhysicalType {
    /// UTC nanosecond timestamp (`TimestampNs { utc: true }`).
    pub const fn timestamp_utc() -> Self {
        Self::TimestampNs { utc: true }
    }

    /// Validates `Decimal128` (`precision in 1..=38`, `-precision <= scale <= precision`) and
    /// recursive `List` depth `<= max_depth` (`FormatError::InvalidBatch`).
    pub fn validate(&self, max_depth: usize) -> Result<(), FormatError> {
        match self {
            Self::Decimal128 { precision, scale } => {
                if *precision == 0 || *precision > MAX_DECIMAL_PRECISION {
                    return Err(FormatError::InvalidBatch {
                        reason: "decimal precision out of range (1..=38)",
                    });
                }
                if *scale < -(*precision as i8) || *scale > *precision as i8 {
                    return Err(FormatError::InvalidBatch {
                        reason: "decimal scale out of valid range for precision",
                    });
                }
            }
            Self::List(inner) => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                inner.validate(max_depth - 1)?;
            }
            _ => {}
        }
        Ok(())
    }
}

/// One column in a [`FormatSchema`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FormatField {
    /// Column name.
    pub name: String,
    /// Column physical type.
    pub data_type: PhysicalType,
    /// Whether rows in this column may be null.
    pub nullable: bool,
}

impl FormatField {
    /// Creates a new field.
    pub fn new(name: impl Into<String>, data_type: PhysicalType, nullable: bool) -> Self {
        Self {
            name: name.into(),
            data_type,
            nullable,
        }
    }
}

/// Ordered list of fields describing a batch or file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatSchema {
    fields: Vec<FormatField>,
}

impl FormatSchema {
    /// Rejects empty field names or invalid `data_type` (`FormatError::InvalidBatch`).
    pub fn try_new(fields: Vec<FormatField>) -> Result<Self, FormatError> {
        for f in &fields {
            if f.name.is_empty() {
                return Err(FormatError::InvalidBatch {
                    reason: "field name cannot be empty",
                });
            }
            f.data_type.validate(MAX_NESTING_DEPTH)?;
        }
        Ok(Self { fields })
    }

    /// Builds a schema wrapped in `Arc`.
    pub fn try_new_arc(fields: Vec<FormatField>) -> Result<Arc<Self>, FormatError> {
        Ok(Arc::new(Self::try_new(fields)?))
    }

    /// Fields in column order.
    pub fn fields(&self) -> &[FormatField] {
        &self.fields
    }

    /// Number of columns.
    pub fn len(&self) -> usize {
        self.fields.len()
    }

    /// True when the schema has zero columns.
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// First column index with exact name `name`.
    pub fn index_of(&self, name: &str) -> Option<usize> {
        self.fields.iter().position(|f| f.name == name)
    }

    /// Projects columns by index.
    pub fn project(&self, indices: &[usize]) -> Result<Self, FormatError> {
        let mut proj = Vec::with_capacity(indices.len());
        for &idx in indices {
            let field = self.fields.get(idx).ok_or(FormatError::InvalidBatch {
                reason: "projection index out of bounds",
            })?;
            proj.push(field.clone());
        }
        Self::try_new(proj)
    }
}

/// One typed span event item.
#[derive(Clone, PartialEq, Eq)]
pub struct EventItem {
    /// Event timestamp in UTC nanoseconds.
    pub time: i64,
    /// Event name.
    pub name: String,
    /// Optional JSON attributes string.
    pub attributes: Option<String>,
}

impl fmt::Debug for EventItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventItem")
            .field("time", &self.time)
            .field("name_len", &self.name.len())
            .field("attributes_len", &self.attributes.as_ref().map(String::len))
            .finish()
    }
}

/// One typed span link item.
#[derive(Clone, PartialEq, Eq)]
pub struct LinkItem {
    /// Linked 16-byte trace id.
    pub trace_id: [u8; 16],
    /// Linked 8-byte span id.
    pub span_id: [u8; 8],
    /// Optional JSON attributes string.
    pub attributes: Option<String>,
}

impl fmt::Debug for LinkItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkItem")
            .field("attributes_len", &self.attributes.as_ref().map(String::len))
            .finish()
    }
}

/// Neutral scalar value for `DecodedColumn::Const`.
///
/// Privacy-safe `Debug` never prints `Utf8`, `Binary`, `FixedBytes`, `MapUtf8`,
/// `Events`, or `Links` payload content.
#[derive(Clone, PartialEq)]
pub enum ScalarValue {
    /// Typed or untyped null.
    Null(PhysicalType),
    /// Boolean.
    Bool(bool),
    /// Signed 64-bit integer.
    Int64(i64),
    /// IEEE-754 64-bit float.
    Float64(f64),
    /// Fixed-precision 128-bit decimal.
    Decimal128 {
        /// Unscaled integer value.
        value: i128,
        /// Precision (`1..=38`).
        precision: u8,
        /// Scale.
        scale: i8,
    },
    /// Nanosecond timestamp.
    TimestampNs {
        /// Nanoseconds since epoch.
        value: i64,
        /// True when UTC-zoned.
        utc: bool,
    },
    /// Days since Unix epoch.
    Date32(i32),
    /// Calendar interval.
    Interval(Interval),
    /// UTF-8 string.
    Utf8(String),
    /// Variable-width binary.
    Binary(Vec<u8>),
    /// 8-byte fixed binary.
    FixedBytes8([u8; 8]),
    /// 16-byte fixed binary.
    FixedBytes16([u8; 16]),
    /// Homogeneous list scalar.
    List {
        /// Element type.
        item_type: PhysicalType,
        /// List elements.
        values: Vec<ScalarValue>,
    },
    /// String-to-nullable-string map scalar.
    MapUtf8(Vec<(String, Option<String>)>),
    /// Events list scalar.
    Events(Vec<EventItem>),
    /// Links list scalar.
    Links(Vec<LinkItem>),
}

impl fmt::Debug for ScalarValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null(dt) => f.debug_tuple("Null").field(dt).finish(),
            Self::Bool(v) => f.debug_tuple("Bool").field(v).finish(),
            Self::Int64(v) => f.debug_tuple("Int64").field(v).finish(),
            Self::Float64(v) => f.debug_tuple("Float64").field(v).finish(),
            Self::Decimal128 {
                precision, scale, ..
            } => f
                .debug_struct("Decimal128")
                .field("precision", precision)
                .field("scale", scale)
                .finish(),
            Self::TimestampNs { utc, .. } => {
                f.debug_struct("TimestampNs").field("utc", utc).finish()
            }
            Self::Date32(v) => f.debug_tuple("Date32").field(v).finish(),
            Self::Interval(i) => f.debug_tuple("Interval").field(i).finish(),
            Self::Utf8(s) => f.debug_struct("Utf8").field("len", &s.len()).finish(),
            Self::Binary(b) => f.debug_struct("Binary").field("len", &b.len()).finish(),
            Self::FixedBytes8(_) => f.write_str("FixedBytes8"),
            Self::FixedBytes16(_) => f.write_str("FixedBytes16"),
            Self::List { item_type, values } => f
                .debug_struct("List")
                .field("item_type", item_type)
                .field("len", &values.len())
                .finish(),
            Self::MapUtf8(m) => f
                .debug_struct("MapUtf8")
                .field("entries", &m.len())
                .finish(),
            Self::Events(e) => f.debug_struct("Events").field("len", &e.len()).finish(),
            Self::Links(l) => f.debug_struct("Links").field("len", &l.len()).finish(),
        }
    }
}

impl ScalarValue {
    /// Concrete [`PhysicalType`] of this scalar.
    pub fn data_type(&self) -> PhysicalType {
        match self {
            Self::Null(dt) => dt.clone(),
            Self::Bool(_) => PhysicalType::Bool,
            Self::Int64(_) => PhysicalType::Int64,
            Self::Float64(_) => PhysicalType::Float64,
            Self::Decimal128 {
                precision, scale, ..
            } => PhysicalType::Decimal128 {
                precision: *precision,
                scale: *scale,
            },
            Self::TimestampNs { utc, .. } => PhysicalType::TimestampNs { utc: *utc },
            Self::Date32(_) => PhysicalType::Date32,
            Self::Interval(_) => PhysicalType::Interval,
            Self::Utf8(_) => PhysicalType::Utf8,
            Self::Binary(_) => PhysicalType::Binary,
            Self::FixedBytes8(_) => PhysicalType::FixedBytes8,
            Self::FixedBytes16(_) => PhysicalType::FixedBytes16,
            Self::List { item_type, .. } => PhysicalType::List(Box::new(item_type.clone())),
            Self::MapUtf8(_) => PhysicalType::MapUtf8,
            Self::Events(_) => PhysicalType::Events,
            Self::Links(_) => PhysicalType::Links,
        }
    }

    /// True if `self` is [`ScalarValue::Null`].
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null(_))
    }

    /// Validates nested `PhysicalType` bounds, `Decimal128` precision/scale, and `List` element types.
    pub(crate) fn validate(&self, max_depth: usize) -> Result<(), FormatError> {
        match self {
            Self::Null(dt) => dt.validate(max_depth),
            Self::Decimal128 {
                precision, scale, ..
            } => PhysicalType::Decimal128 {
                precision: *precision,
                scale: *scale,
            }
            .validate(max_depth),
            Self::List { item_type, values } => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                item_type.validate(max_depth - 1)?;
                for v in values {
                    v.validate(max_depth - 1)?;
                    if v.data_type() != *item_type {
                        return Err(FormatError::InvalidBatch {
                            reason: "list scalar element type does not match item_type",
                        });
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Value equality with `NaN == NaN` and `-0.0 == +0.0` semantics.
    pub fn semantic_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null(a), Self::Null(b)) => a == b,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Int64(a), Self::Int64(b)) => a == b,
            (Self::Float64(a), Self::Float64(b)) => (a.is_nan() && b.is_nan()) || a == b,
            (
                Self::Decimal128 {
                    value: v1,
                    precision: p1,
                    scale: s1,
                },
                Self::Decimal128 {
                    value: v2,
                    precision: p2,
                    scale: s2,
                },
            ) => v1 == v2 && p1 == p2 && s1 == s2,
            (
                Self::TimestampNs { value: v1, utc: u1 },
                Self::TimestampNs { value: v2, utc: u2 },
            ) => v1 == v2 && u1 == u2,
            (Self::Date32(a), Self::Date32(b)) => a == b,
            (Self::Interval(a), Self::Interval(b)) => a == b,
            (Self::Utf8(a), Self::Utf8(b)) => a == b,
            (Self::Binary(a), Self::Binary(b)) => a == b,
            (Self::FixedBytes8(a), Self::FixedBytes8(b)) => a == b,
            (Self::FixedBytes16(a), Self::FixedBytes16(b)) => a == b,
            (
                Self::List {
                    item_type: it1,
                    values: v1,
                },
                Self::List {
                    item_type: it2,
                    values: v2,
                },
            ) => {
                it1 == it2
                    && v1.len() == v2.len()
                    && v1.iter().zip(v2).all(|(a, b)| a.semantic_eq(b))
            }
            (Self::MapUtf8(a), Self::MapUtf8(b)) => a == b,
            (Self::Events(a), Self::Events(b)) => a == b,
            (Self::Links(a), Self::Links(b)) => a == b,
            _ => false,
        }
    }

    /// Deterministic owned logical heap bytes.
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            Self::Utf8(s) => s.len(),
            Self::Binary(b) => b.len(),
            Self::List { values, .. } => {
                values.len() * size_of::<ScalarValue>()
                    + values.iter().map(Self::heap_bytes).sum::<usize>()
            }
            Self::MapUtf8(m) => {
                m.len() * size_of::<(String, Option<String>)>()
                    + m.iter()
                        .map(|(k, v)| k.len() + v.as_ref().map_or(0, String::len))
                        .sum::<usize>()
            }
            Self::Events(e) => {
                e.len() * size_of::<EventItem>()
                    + e.iter()
                        .map(|ev| ev.name.len() + ev.attributes.as_ref().map_or(0, String::len))
                        .sum::<usize>()
            }
            Self::Links(l) => {
                l.len() * size_of::<LinkItem>()
                    + l.iter()
                        .map(|lk| lk.attributes.as_ref().map_or(0, String::len))
                        .sum::<usize>()
            }
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_validation_and_projection() {
        assert!(
            FormatSchema::try_new(vec![FormatField::new("", PhysicalType::Int64, false)]).is_err()
        );

        let mut deep = PhysicalType::Utf8;
        for _ in 0..8 {
            deep = PhysicalType::List(Box::new(deep));
        }
        assert!(deep.validate(MAX_NESTING_DEPTH).is_ok());

        let too_deep = PhysicalType::List(Box::new(deep));
        assert!(too_deep.validate(MAX_NESTING_DEPTH).is_err());

        let schema = FormatSchema::try_new(vec![
            FormatField::new("a", PhysicalType::Int64, false),
            FormatField::new("b", PhysicalType::timestamp_utc(), true),
        ])
        .unwrap();
        assert_eq!(schema.len(), 2);
        assert_eq!(schema.index_of("b"), Some(1));
        let proj = schema.project(&[1]).unwrap();
        assert_eq!(proj.fields()[0].name, "b");
        assert!(schema.project(&[2]).is_err());
    }

    #[test]
    fn scalar_debug_redacts_payloads_and_semantic_eq_handles_nan() {
        let cases = [
            ScalarValue::Utf8("secret_payload_marker".into()),
            ScalarValue::Binary(b"secret_payload_marker".to_vec()),
            ScalarValue::FixedBytes8(*b"secret8!"),
            ScalarValue::FixedBytes16(*b"secret16_marker!"),
            ScalarValue::MapUtf8(vec![(
                "secret_key".into(),
                Some("secret_payload_marker".into()),
            )]),
            ScalarValue::Events(vec![EventItem {
                time: 42,
                name: "secret_event".into(),
                attributes: Some("secret_payload_marker".into()),
            }]),
            ScalarValue::Links(vec![LinkItem {
                trace_id: *b"secret16_marker!",
                span_id: *b"secret8!",
                attributes: Some("secret_payload_marker".into()),
            }]),
        ];
        for scalar in &cases {
            let dbg = format!("{scalar:?}");
            assert!(!dbg.contains("secret"), "leaked in {dbg}");
        }

        let nan1 = ScalarValue::Float64(f64::NAN);
        let nan2 = ScalarValue::Float64(f64::NAN);
        assert!(nan1.semantic_eq(&nan2));
        assert!(ScalarValue::Float64(-0.0).semantic_eq(&ScalarValue::Float64(0.0)));
    }
}
