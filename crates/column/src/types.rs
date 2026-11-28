//! Types and schema module for `statam-column`.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::Arc;

use crate::ColumnError;

/// Precision of `Decimal128` used for deterministic cost sums (D-A2-4).
pub const COST_DECIMAL_PRECISION: u8 = 38;
/// Scale of `Decimal128` used for deterministic cost sums (D-A2-4).
pub const COST_DECIMAL_SCALE: i8 = 18;
/// Maximum allowed `Decimal128` precision.
pub const MAX_DECIMAL_PRECISION: u8 = 38;
/// Maximum allowed recursive `DataType::List` nesting depth (`Utf8` = 0, `List(Utf8)` = 1).
pub const MAX_NESTING_DEPTH: usize = 8;
/// Maximum key-value entries allowed in a single schema or field metadata map.
pub const MAX_METADATA_ENTRIES: usize = 1_024;
/// Maximum UTF-8 byte length of a single metadata key.
pub const MAX_METADATA_KEY_BYTES: usize = 256;
/// Maximum UTF-8 byte length of a single metadata value.
pub const MAX_METADATA_VALUE_BYTES: usize = 65_536;
/// Maximum cumulative UTF-8 bytes across all keys and values in a schema (file + all fields).
pub const MAX_TOTAL_METADATA_BYTES: usize = 1_048_576;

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
    /// Canonical nanosecond key (`30` days per month, `86_400_000_000_000` ns per day)
    /// for Postgres/DataFusion-compatible interval comparison and hashing while preserving
    /// exact `(months, days, nanos)` fields for serialization and calendar arithmetic.
    pub const fn canonical_key(&self) -> i128 {
        self.months as i128 * 30 * 86_400_000_000_000
            + self.days as i128 * 86_400_000_000_000
            + self.nanos as i128
    }
}

/// Concrete data types supported by `statam-column`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DataType {
    /// Untyped SQL `NULL`.
    Null,
    /// Boolean.
    Bool,
    /// Signed 64-bit integer.
    I64,
    /// IEEE-754 64-bit float.
    F64,
    /// Fixed-precision 128-bit decimal (`1 <= precision <= 38`, `-precision <= scale <= precision`).
    Decimal128 {
        /// Total decimal digits (`1..=38`).
        precision: u8,
        /// Fractional digits.
        scale: i8,
    },
    /// Nanoseconds since Unix epoch (`utc = true` for stored/zoned timestamps, `false` for naive).
    TimestampNs {
        /// Whether the instant is UTC-zoned.
        utc: bool,
    },
    /// Days since Unix epoch (1970-01-01).
    Date,
    /// Calendar interval (`months, days, nanos`).
    Interval,
    /// UTF-8 string.
    Utf8,
    /// Variable-length binary bytes.
    Binary,
    /// Fixed 8-byte binary (`SpanId`).
    FixedBytes8,
    /// Fixed 16-byte binary (`TraceId`).
    FixedBytes16,
    /// Homogeneous list of elements.
    List(Box<DataType>),
    /// Map of non-null UTF-8 keys to nullable UTF-8 values.
    MapUtf8,
    /// Typed list of span events.
    Events,
    /// Typed list of span links.
    Links,
}

impl DataType {
    /// `Decimal128(38, 18)` used for deterministic cost sums.
    pub const fn cost_decimal() -> Self {
        Self::Decimal128 {
            precision: COST_DECIMAL_PRECISION,
            scale: COST_DECIMAL_SCALE,
        }
    }

    /// UTC nanosecond timestamp (`TimestampNs { utc: true }`).
    pub const fn timestamp_utc() -> Self {
        Self::TimestampNs { utc: true }
    }

    /// Validates `Decimal128` precision/scale bounds and recursive `List` nesting depth.
    pub fn validate(&self, max_depth: usize) -> Result<(), ColumnError> {
        match self {
            Self::Decimal128 { precision, scale } => {
                if *precision == 0 || *precision > MAX_DECIMAL_PRECISION {
                    return Err(ColumnError::InvalidBatch {
                        reason: "decimal precision out of range (1..=38)",
                    });
                }
                if *scale < -(*precision as i8) || *scale > *precision as i8 {
                    return Err(ColumnError::InvalidBatch {
                        reason: "decimal scale out of valid range for precision",
                    });
                }
            }
            Self::List(inner) => {
                if max_depth == 0 {
                    return Err(ColumnError::InvalidBatch {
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

/// One column in a [`Schema`].
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Field {
    /// Globally unique, non-zero schema tree identifier (`0` requests auto-assignment in [`Schema::try_new`]).
    pub field_id: u32,
    /// Column name.
    pub name: String,
    /// Column data type.
    pub data_type: DataType,
    /// Whether rows in this column may be null.
    pub nullable: bool,
    /// Optional key-value metadata (never printed in `Debug`).
    pub metadata: BTreeMap<String, String>,
}

impl fmt::Debug for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let meta_bytes: usize = self.metadata.iter().map(|(k, v)| k.len() + v.len()).sum();
        f.debug_struct("Field")
            .field("field_id", &self.field_id)
            .field("name", &self.name)
            .field("data_type", &self.data_type)
            .field("nullable", &self.nullable)
            .field("metadata_entries", &self.metadata.len())
            .field("metadata_bytes", &meta_bytes)
            .finish()
    }
}

impl Field {
    /// Creates a new field with `field_id = 0` (auto-assigned by [`Schema::try_new`]) and empty metadata.
    pub fn new(name: impl Into<String>, data_type: DataType, nullable: bool) -> Self {
        Self {
            field_id: 0,
            name: name.into(),
            data_type,
            nullable,
            metadata: BTreeMap::new(),
        }
    }

    /// Sets an explicit non-zero schema tree identifier.
    pub fn with_field_id(mut self, field_id: u32) -> Self {
        self.field_id = field_id;
        self
    }

    /// Replaces the field's key-value metadata map.
    pub fn with_metadata(mut self, metadata: BTreeMap<String, String>) -> Self {
        self.metadata = metadata;
        self
    }

    /// Inserts one key-value entry into the field's metadata map.
    pub fn with_metadata_entry(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// Compares column structure (`name`, `data_type`, `nullable`), ignoring `field_id` and `metadata`.
    pub fn structural_eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.data_type == other.data_type
            && self.nullable == other.nullable
    }
}

/// Ordered list of fields describing a batch, with optional file-level KV metadata.
#[derive(Clone, PartialEq, Eq)]
pub struct Schema {
    fields: Vec<Field>,
    metadata: BTreeMap<String, String>,
}

impl fmt::Debug for Schema {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let meta_bytes: usize = self.metadata.iter().map(|(k, v)| k.len() + v.len()).sum();
        f.debug_struct("Schema")
            .field("fields", &self.fields)
            .field("metadata_entries", &self.metadata.len())
            .field("metadata_bytes", &meta_bytes)
            .finish()
    }
}

impl Schema {
    /// Validates one KV metadata map and accumulates UTF-8 byte totals against [`MAX_TOTAL_METADATA_BYTES`].
    pub fn validate_metadata_map(
        map: &BTreeMap<String, String>,
        total_bytes: &mut usize,
    ) -> Result<(), ColumnError> {
        if map.len() > MAX_METADATA_ENTRIES {
            return Err(ColumnError::InvalidBatch {
                reason: "metadata entry count exceeds MAX_METADATA_ENTRIES",
            });
        }
        for (k, v) in map {
            if k.len() > MAX_METADATA_KEY_BYTES {
                return Err(ColumnError::InvalidBatch {
                    reason: "metadata key exceeds MAX_METADATA_KEY_BYTES",
                });
            }
            if v.len() > MAX_METADATA_VALUE_BYTES {
                return Err(ColumnError::InvalidBatch {
                    reason: "metadata value exceeds MAX_METADATA_VALUE_BYTES",
                });
            }
            let entry_bytes = k.len().checked_add(v.len()).ok_or(ColumnError::Overflow {
                reason: "metadata byte count overflow",
            })?;
            *total_bytes = total_bytes
                .checked_add(entry_bytes)
                .ok_or(ColumnError::Overflow {
                    reason: "metadata byte count overflow",
                })?;
            if *total_bytes > MAX_TOTAL_METADATA_BYTES {
                return Err(ColumnError::InvalidBatch {
                    reason: "total metadata bytes exceed MAX_TOTAL_METADATA_BYTES",
                });
            }
        }
        Ok(())
    }

    /// Builds a schema with empty file metadata; auto-assigns `field_id == 0` and rejects empty field names, invalid data types, or duplicate explicit IDs.
    pub fn try_new(fields: Vec<Field>) -> Result<Self, ColumnError> {
        Self::try_new_with_metadata(fields, BTreeMap::new())
    }

    /// Builds a schema with empty file metadata wrapped in `Arc`.
    pub fn try_new_arc(fields: Vec<Field>) -> Result<Arc<Self>, ColumnError> {
        Ok(Arc::new(Self::try_new(fields)?))
    }

    /// Builds a schema with file-level KV metadata; validates all bounds and auto-assigns `field_id == 0`.
    pub fn try_new_with_metadata(
        mut fields: Vec<Field>,
        metadata: BTreeMap<String, String>,
    ) -> Result<Self, ColumnError> {
        let mut total_bytes = 0usize;
        Self::validate_metadata_map(&metadata, &mut total_bytes)?;
        let mut seen_ids = HashSet::with_capacity(fields.len());
        for f in &fields {
            if f.name.is_empty() {
                return Err(ColumnError::InvalidBatch {
                    reason: "field name cannot be empty",
                });
            }
            f.data_type.validate(MAX_NESTING_DEPTH)?;
            Self::validate_metadata_map(&f.metadata, &mut total_bytes)?;
            if f.field_id != 0 && !seen_ids.insert(f.field_id) {
                return Err(ColumnError::InvalidBatch {
                    reason: "duplicate field_id in schema",
                });
            }
        }
        let mut next_id: u64 = 1;
        for f in &mut fields {
            if f.field_id == 0 {
                while next_id <= u64::from(u32::MAX) && seen_ids.contains(&(next_id as u32)) {
                    next_id += 1;
                }
                if next_id > u64::from(u32::MAX) {
                    return Err(ColumnError::Overflow {
                        reason: "field_id overflow",
                    });
                }
                let id = next_id as u32;
                f.field_id = id;
                seen_ids.insert(id);
                next_id += 1;
            }
        }
        Ok(Self { fields, metadata })
    }

    /// Builds a schema with file-level KV metadata wrapped in `Arc`.
    pub fn try_new_with_metadata_arc(
        fields: Vec<Field>,
        metadata: BTreeMap<String, String>,
    ) -> Result<Arc<Self>, ColumnError> {
        Ok(Arc::new(Self::try_new_with_metadata(fields, metadata)?))
    }

    /// Fields in column order.
    pub fn fields(&self) -> &[Field] {
        &self.fields
    }

    /// File-level key-value metadata.
    pub fn metadata(&self) -> &BTreeMap<String, String> {
        &self.metadata
    }

    /// Returns a copy of this schema with replaced file-level metadata, validating cumulative byte bounds.
    pub fn with_metadata(&self, metadata: BTreeMap<String, String>) -> Result<Self, ColumnError> {
        Self::try_new_with_metadata(self.fields.clone(), metadata)
    }

    /// Compares schema structure (`name`, `data_type`, `nullable` for each field in order), ignoring `field_id` and all KV metadata.
    pub fn structural_eq(&self, other: &Self) -> bool {
        self.fields.len() == other.fields.len()
            && self
                .fields
                .iter()
                .zip(&other.fields)
                .all(|(a, b)| a.structural_eq(b))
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

    /// Projects columns by index, preserving field metadata and file-level metadata.
    pub fn project(&self, indices: &[usize]) -> Result<Self, ColumnError> {
        let mut proj = Vec::with_capacity(indices.len());
        let mut seen_projected_ids = HashSet::with_capacity(indices.len());
        for &idx in indices {
            let mut field = self
                .fields
                .get(idx)
                .ok_or(ColumnError::InvalidBatch {
                    reason: "projection index out of bounds",
                })?
                .clone();
            if field.field_id != 0 && !seen_projected_ids.insert(field.field_id) {
                field.field_id = 0;
            }
            proj.push(field);
        }
        Self::try_new_with_metadata(proj, self.metadata.clone())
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

/// Single scalar value used by `Column::Const` and literals.
#[derive(Clone, PartialEq)]
pub enum ScalarValue {
    /// Typed or untyped null.
    Null(DataType),
    /// Boolean.
    Bool(bool),
    /// Signed 64-bit integer.
    I64(i64),
    /// IEEE-754 64-bit float.
    F64(f64),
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
    Date(i32),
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
        item_type: DataType,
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
            Self::I64(v) => f.debug_tuple("I64").field(v).finish(),
            Self::F64(v) => f.debug_tuple("F64").field(v).finish(),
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
            Self::Date(v) => f.debug_tuple("Date").field(v).finish(),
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
    /// Concrete [`DataType`] of this scalar.
    pub fn data_type(&self) -> DataType {
        match self {
            Self::Null(dt) => dt.clone(),
            Self::Bool(_) => DataType::Bool,
            Self::I64(_) => DataType::I64,
            Self::F64(_) => DataType::F64,
            Self::Decimal128 {
                precision, scale, ..
            } => DataType::Decimal128 {
                precision: *precision,
                scale: *scale,
            },
            Self::TimestampNs { utc, .. } => DataType::TimestampNs { utc: *utc },
            Self::Date(_) => DataType::Date,
            Self::Interval(_) => DataType::Interval,
            Self::Utf8(_) => DataType::Utf8,
            Self::Binary(_) => DataType::Binary,
            Self::FixedBytes8(_) => DataType::FixedBytes8,
            Self::FixedBytes16(_) => DataType::FixedBytes16,
            Self::List { item_type, .. } => DataType::List(Box::new(item_type.clone())),
            Self::MapUtf8(_) => DataType::MapUtf8,
            Self::Events(_) => DataType::Events,
            Self::Links(_) => DataType::Links,
        }
    }

    /// True if `self` is [`ScalarValue::Null`].
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null(_))
    }

    /// Validates nested `DataType` bounds, `Decimal128` precision/scale, and `List` element types.
    pub fn validate(&self, max_depth: usize) -> Result<(), ColumnError> {
        match self {
            Self::Null(dt) => dt.validate(max_depth),
            Self::Decimal128 {
                precision, scale, ..
            } => {
                let dt = DataType::Decimal128 {
                    precision: *precision,
                    scale: *scale,
                };
                dt.validate(max_depth)
            }
            Self::List { item_type, values } => {
                if max_depth == 0 {
                    return Err(ColumnError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                item_type.validate(max_depth - 1)?;
                for v in values {
                    v.validate(max_depth - 1)?;
                    if v.data_type() != *item_type {
                        return Err(ColumnError::InvalidBatch {
                            reason: "list scalar element type does not match item_type",
                        });
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// NaN-aware semantic equality.
    pub fn semantic_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null(a), Self::Null(b)) => a == b,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::I64(a), Self::I64(b)) => a == b,
            (Self::F64(a), Self::F64(b)) => (a.is_nan() && b.is_nan()) || a == b,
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
            (Self::Date(a), Self::Date(b)) => a == b,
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
    pub fn heap_bytes(&self) -> usize {
        match self {
            Self::Utf8(s) => s.len(),
            Self::Binary(b) => b.len(),
            Self::List { values, .. } => {
                values.len() * size_of::<ScalarValue>()
                    + values.iter().map(|v| v.heap_bytes()).sum::<usize>()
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
    fn schema_auto_assigns_unique_field_ids_and_rejects_duplicates() {
        let s = Schema::try_new(vec![
            Field::new("a", DataType::I64, false),
            Field::new("b", DataType::Utf8, true),
        ])
        .unwrap();
        assert_eq!(s.fields()[0].field_id, 1);
        assert_eq!(s.fields()[1].field_id, 2);

        let mixed = Schema::try_new(vec![
            Field::new("a", DataType::I64, false).with_field_id(2),
            Field::new("b", DataType::I64, false),
            Field::new("c", DataType::I64, false).with_field_id(u32::MAX),
            Field::new("d", DataType::I64, false),
        ])
        .unwrap();
        assert_eq!(mixed.fields()[0].field_id, 2);
        assert_eq!(mixed.fields()[1].field_id, 1);
        assert_eq!(mixed.fields()[2].field_id, u32::MAX);
        assert_eq!(mixed.fields()[3].field_id, 3);

        let dup = Schema::try_new(vec![
            Field::new("a", DataType::I64, false).with_field_id(7),
            Field::new("b", DataType::I64, false).with_field_id(7),
        ]);
        assert_eq!(
            dup.unwrap_err(),
            ColumnError::InvalidBatch {
                reason: "duplicate field_id in schema",
            }
        );

        let with_meta = Schema::try_new_with_metadata(
            vec![
                Field::new("a", DataType::I64, false).with_metadata_entry("k", "v"),
                Field::new("b", DataType::Utf8, true),
            ],
            BTreeMap::from([("file_k".to_owned(), "file_v".to_owned())]),
        )
        .unwrap();
        let proj = with_meta.project(&[0, 0, 1]).unwrap();
        assert_eq!(proj.fields()[0].field_id, 1);
        assert_eq!(proj.fields()[1].field_id, 3);
        assert_eq!(proj.fields()[2].field_id, 2);
        assert_eq!(
            proj.fields()[0].metadata.get("k").map(String::as_str),
            Some("v")
        );
        assert_eq!(
            proj.fields()[1].metadata.get("k").map(String::as_str),
            Some("v")
        );
        assert_eq!(
            proj.metadata().get("file_k").map(String::as_str),
            Some("file_v")
        );
    }

    #[test]
    fn schema_and_field_metadata_bounds_and_privacy_safe_debug() {
        let too_many_entries: BTreeMap<String, String> = (0..=MAX_METADATA_ENTRIES)
            .map(|i| (format!("k{i}"), "v".to_owned()))
            .collect();
        assert!(
            Schema::try_new_with_metadata(
                vec![Field::new("a", DataType::I64, false)],
                too_many_entries.clone(),
            )
            .is_err()
        );
        assert!(
            Schema::try_new(vec![
                Field::new("a", DataType::I64, false).with_metadata(too_many_entries),
            ])
            .is_err()
        );

        let long_key = "k".repeat(MAX_METADATA_KEY_BYTES + 1);
        assert!(
            Schema::try_new_with_metadata(
                vec![Field::new("a", DataType::I64, false)],
                BTreeMap::from([(long_key, "v".to_owned())]),
            )
            .is_err()
        );

        let long_val = "v".repeat(MAX_METADATA_VALUE_BYTES + 1);
        assert!(
            Schema::try_new(vec![
                Field::new("a", DataType::I64, false).with_metadata_entry("k", long_val),
            ])
            .is_err()
        );

        // 16 entries * 65_536 B values already reach MAX_TOTAL_METADATA_BYTES (plus keys exceed it).
        let big_val = "x".repeat(MAX_METADATA_VALUE_BYTES);
        let half_map: BTreeMap<String, String> = (0..10)
            .map(|i| (format!("f{i}"), big_val.clone()))
            .collect();
        let file_overflow_map: BTreeMap<String, String> =
            (0..7).map(|i| (format!("s{i}"), big_val.clone())).collect();
        let base = Schema::try_new(vec![
            Field::new("a", DataType::I64, false).with_metadata(half_map),
        ])
        .unwrap();
        assert!(base.with_metadata(file_overflow_map).is_err());

        let secret_schema = Schema::try_new_with_metadata(
            vec![
                Field::new("a", DataType::I64, false)
                    .with_metadata_entry("secret_field_key", "secret_field_val"),
            ],
            BTreeMap::from([("secret_file_key".to_owned(), "secret_file_val".to_owned())]),
        )
        .unwrap();
        let field_dbg = format!("{:?}", secret_schema.fields()[0]);
        let schema_dbg = format!("{secret_schema:?}");
        assert!(!field_dbg.contains("secret"), "leaked in {field_dbg}");
        assert!(!schema_dbg.contains("secret"), "leaked in {schema_dbg}");
        assert!(field_dbg.contains("metadata_entries: 1"));
        assert!(field_dbg.contains("metadata_bytes: 32"));
        assert!(schema_dbg.contains("metadata_entries: 1"));
        assert!(schema_dbg.contains("metadata_bytes: 30"));
    }

    #[test]
    fn schema_structural_eq_ignores_field_id_and_metadata() {
        let s1 = Schema::try_new_with_metadata(
            vec![
                Field::new("id", DataType::I64, false)
                    .with_field_id(10)
                    .with_metadata_entry("k1", "v1"),
                Field::new("name", DataType::Utf8, true).with_field_id(20),
            ],
            BTreeMap::from([("cetra.table".to_owned(), "spans".to_owned())]),
        )
        .unwrap();
        let s2 = Schema::try_new(vec![
            Field::new("id", DataType::I64, false),
            Field::new("name", DataType::Utf8, true),
        ])
        .unwrap();
        assert_ne!(s1, s2);
        assert!(s1.structural_eq(&s2));
        assert!(s1.fields()[0].structural_eq(&s2.fields()[0]));

        let s_diff_null = Schema::try_new(vec![
            Field::new("id", DataType::I64, true),
            Field::new("name", DataType::Utf8, true),
        ])
        .unwrap();
        assert!(!s1.structural_eq(&s_diff_null));

        let s_diff_name = Schema::try_new(vec![
            Field::new("id2", DataType::I64, false),
            Field::new("name", DataType::Utf8, true),
        ])
        .unwrap();
        assert!(!s1.structural_eq(&s_diff_name));
    }

    #[test]
    fn decimal_validation_rejects_bad_precision_and_scale() {
        assert!(
            DataType::Decimal128 {
                precision: 0,
                scale: 0
            }
            .validate(8)
            .is_err()
        );
        assert!(
            DataType::Decimal128 {
                precision: 39,
                scale: 0
            }
            .validate(8)
            .is_err()
        );
        assert!(
            DataType::Decimal128 {
                precision: 10,
                scale: 11
            }
            .validate(8)
            .is_err()
        );
        assert!(
            DataType::Decimal128 {
                precision: 10,
                scale: -11
            }
            .validate(8)
            .is_err()
        );
        assert!(
            DataType::Decimal128 {
                precision: 10,
                scale: 2
            }
            .validate(8)
            .is_ok()
        );
    }

    #[test]
    fn list_depth_validation_rejects_excessive_nesting() {
        let mut dt = DataType::Utf8;
        for _ in 0..8 {
            dt = DataType::List(Box::new(dt));
        }
        assert!(dt.validate(8).is_ok());

        let mut dt2 = DataType::Utf8;
        for _ in 0..9 {
            dt2 = DataType::List(Box::new(dt2));
        }
        assert!(dt2.validate(8).is_err());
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

        let nan1 = ScalarValue::F64(f64::NAN);
        let nan2 = ScalarValue::F64(f64::NAN);
        assert!(nan1.semantic_eq(&nan2));

        let bad_list = ScalarValue::List {
            item_type: DataType::I64,
            values: vec![ScalarValue::Utf8("wrong".into())],
        };
        assert!(bad_list.validate(MAX_NESTING_DEPTH).is_err());
    }

    #[test]
    fn interval_canonical_key_matches_equivalent_durations() {
        let one_day = Interval {
            months: 0,
            days: 1,
            nanos: 0,
        };
        let day_nanos = Interval {
            months: 0,
            days: 0,
            nanos: 86_400_000_000_000,
        };
        assert_eq!(one_day.canonical_key(), day_nanos.canonical_key());

        let one_month = Interval {
            months: 1,
            days: 0,
            nanos: 0,
        };
        let thirty_days = Interval {
            months: 0,
            days: 30,
            nanos: 0,
        };
        assert_eq!(one_month.canonical_key(), thirty_days.canonical_key());

        let min_iv = Interval {
            months: i32::MIN,
            days: i32::MIN,
            nanos: i64::MIN,
        };
        let max_iv = Interval {
            months: i32::MAX,
            days: i32::MAX,
            nanos: i64::MAX,
        };
        let expected_min = (i32::MIN as i128) * 30 * 86_400_000_000_000
            + (i32::MIN as i128) * 86_400_000_000_000
            + (i64::MIN as i128);
        let expected_max = (i32::MAX as i128) * 30 * 86_400_000_000_000
            + (i32::MAX as i128) * 86_400_000_000_000
            + (i64::MAX as i128);
        assert_eq!(min_iv.canonical_key(), expected_min);
        assert_eq!(max_iv.canonical_key(), expected_max);
        assert!(min_iv.canonical_key() < 0);
        assert!(max_iv.canonical_key() > 0);
    }
}
