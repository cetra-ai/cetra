//! Neutral physical types, schemas, and scalar values for `cetra-format`.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use crate::FormatError;
use crate::format::MAX_PHYSICAL_COLUMNS;

/// Maximum precision for `PhysicalType::Decimal128`.
pub const MAX_DECIMAL128_PRECISION: u8 = 38;
/// Maximum precision for `PhysicalType::Decimal256`.
pub const MAX_DECIMAL256_PRECISION: u8 = 76;
/// Maximum byte width for `PhysicalType::FixedSizeBinary`.
pub const MAX_FIXED_BINARY_WIDTH: u32 = 65_536;
/// Maximum element count per row for `PhysicalType::FixedSizeList`.
pub const MAX_FIXED_LIST_LEN: u32 = 65_536;
/// Maximum UTF-8 byte length for a `PhysicalType::Timestamp` timezone string.
pub const MAX_TZ_BYTES: usize = 256;

/// Maximum allowed recursive `PhysicalType::List` nesting depth (`Utf8` = 0, `List(Utf8)` = 1).
pub const MAX_NESTING_DEPTH: usize = 8;

/// Temporal unit for `Time32`, `Time64`, `Timestamp`, and `Duration`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TimeUnit {
    /// Seconds.
    Second = 0,
    /// Milliseconds.
    Millisecond = 1,
    /// Microseconds.
    Microsecond = 2,
    /// Nanoseconds.
    Nanosecond = 3,
}

impl TimeUnit {
    /// Decodes a wire byte into a [`TimeUnit`].
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Second),
            1 => Some(Self::Millisecond),
            2 => Some(Self::Microsecond),
            3 => Some(Self::Nanosecond),
            _ => None,
        }
    }
}

/// Returns `true` if IEEE-754 half-precision `bits` is NaN.
#[inline]
pub const fn f16_is_nan(bits: u16) -> bool {
    (bits & 0x7FFF) > 0x7C00
}

/// Canonicalizes IEEE-754 half-precision `-0.0` (`0x8000`) to `+0.0` (`0x0000`).
#[inline]
pub const fn f16_canonical_zero(bits: u16) -> u16 {
    if (bits & 0x7FFF) == 0 { 0 } else { bits }
}

/// Converts IEEE-754 half-precision `bits` to `f32`, preserving the sign bit on `-0.0`.
#[inline]
pub const fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = (bits >> 10) & 0x1F;
    let mant = (bits & 0x03FF) as u32;
    let f32_bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut m = mant;
            let mut e: u32 = 127 - 14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | (e << 23) | ((m & 0x03FF) << 13)
        }
    } else if exp == 31 {
        if mant == 0 {
            sign | 0x7F80_0000
        } else {
            sign | 0x7FC0_0000 | (mant << 13)
        }
    } else {
        let e = (exp as u32) + (127 - 15);
        sign | (e << 23) | (mant << 13)
    };
    f32::from_bits(f32_bits)
}

/// Total order on IEEE-754 half-precision `u16` matching SQL `f64_total_cmp`:
/// all NaNs equal each other and sort strictly greater than `+inf`, and `-0.0 == +0.0`.
#[inline]
pub fn f16_total_cmp(a: u16, b: u16) -> Ordering {
    match (f16_is_nan(a), f16_is_nan(b)) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            let fa = f16_to_f32(f16_canonical_zero(a));
            let fb = f16_to_f32(f16_canonical_zero(b));
            fa.total_cmp(&fb)
        }
    }
}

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
    /// Signed 8-bit integer.
    Int8,
    /// Signed 16-bit integer.
    Int16,
    /// Signed 32-bit integer.
    Int32,
    /// Signed 64-bit integer.
    Int64,
    /// Unsigned 8-bit integer.
    UInt8,
    /// Unsigned 16-bit integer.
    UInt16,
    /// Unsigned 32-bit integer.
    UInt32,
    /// Unsigned 64-bit integer.
    UInt64,
    /// IEEE-754 16-bit float stored as raw `u16` bit patterns.
    Float16,
    /// IEEE-754 32-bit float.
    Float32,
    /// IEEE-754 64-bit float.
    Float64,
    /// Fixed-precision 128-bit decimal (`1 <= precision <= 38`, `-precision <= scale <= precision`).
    Decimal128 {
        /// Total decimal digits (`1..=38`).
        precision: u8,
        /// Fractional digits.
        scale: i8,
    },
    /// Fixed-precision 256-bit decimal (`1 <= precision <= 76`, `-precision <= scale <= precision`).
    Decimal256 {
        /// Total decimal digits (`1..=76`).
        precision: u8,
        /// Fractional digits.
        scale: i8,
    },
    /// Days since Unix epoch (1970-01-01) as `i32`.
    Date32,
    /// Milliseconds since Unix epoch as `i64`.
    Date64,
    /// Time of day as `i32` (`Second` or `Millisecond`).
    Time32(TimeUnit),
    /// Time of day as `i64` (`Microsecond` or `Nanosecond`).
    Time64(TimeUnit),
    /// Timestamp since Unix epoch in `unit`, with optional timezone name.
    Timestamp {
        /// Time unit.
        unit: TimeUnit,
        /// Optional timezone string (non-empty, `<= MAX_TZ_BYTES`).
        tz: Option<String>,
    },
    /// Elapsed duration in `unit` as `i64`.
    Duration(TimeUnit),
    /// Calendar interval (`months, days, nanos`).
    Interval,
    /// UTF-8 string.
    Utf8,
    /// Variable-length binary bytes.
    Binary,
    /// Fixed-width binary (`1..=MAX_FIXED_BINARY_WIDTH` bytes).
    FixedSizeBinary(u32),
    /// Homogeneous list of elements.
    List(Box<PhysicalType>),
    /// Fixed-length homogeneous list (`1..=MAX_FIXED_LIST_LEN` elements per row).
    FixedSizeList {
        /// Element type.
        item_type: Box<PhysicalType>,
        /// Fixed number of elements per non-null row.
        len: u32,
    },
    /// Map of non-null `key_type` keys to `value_type` values.
    Map {
        /// Key type (keys in entries are always non-null).
        key_type: Box<PhysicalType>,
        /// Value type.
        value_type: Box<PhysicalType>,
        /// Whether map entry values may be null.
        value_nullable: bool,
    },
    /// Ordered named fields (zero or more fields; unique, non-empty names).
    Struct(Vec<FormatField>),
}

impl PhysicalType {
    /// Canonical `Map<Utf8, Utf8, value_nullable = true>` type used by shredded maps.
    pub fn map_utf8() -> Self {
        Self::Map {
            key_type: Box::new(Self::Utf8),
            value_type: Box::new(Self::Utf8),
            value_nullable: true,
        }
    }

    /// True if `self` is `Map { key_type: Utf8, value_type: Utf8, value_nullable: true }`.
    pub fn is_map_utf8(&self) -> bool {
        matches!(
            self,
            Self::Map {
                key_type,
                value_type,
                value_nullable: true,
            } if matches!(key_type.as_ref(), Self::Utf8)
                && matches!(value_type.as_ref(), Self::Utf8)
        )
    }

    /// UTC nanosecond timestamp (`Timestamp { unit: Nanosecond, tz: Some("UTC") }`).
    pub fn timestamp_utc() -> Self {
        Self::Timestamp {
            unit: TimeUnit::Nanosecond,
            tz: Some("UTC".to_owned()),
        }
    }

    /// Naive nanosecond timestamp (`Timestamp { unit: Nanosecond, tz: None }`).
    pub fn timestamp_naive_ns() -> Self {
        Self::Timestamp {
            unit: TimeUnit::Nanosecond,
            tz: None,
        }
    }

    /// 8-byte fixed binary (`FixedSizeBinary(8)`).
    pub const fn fixed_bytes8() -> Self {
        Self::FixedSizeBinary(8)
    }

    /// 16-byte fixed binary (`FixedSizeBinary(16)`).
    pub const fn fixed_bytes16() -> Self {
        Self::FixedSizeBinary(16)
    }

    /// Validates decimal precision/scale, `Time32`/`Time64` units, `Timestamp` timezone,
    /// `FixedSizeBinary` width, and recursive `List`/`Struct`/`Map` depth `<= max_depth`.
    pub fn validate(&self, max_depth: usize) -> Result<(), FormatError> {
        let mut remaining_nodes = MAX_PHYSICAL_COLUMNS;
        self.validate_with_budget(max_depth, &mut remaining_nodes)
    }

    pub(crate) fn validate_with_budget(
        &self,
        max_depth: usize,
        remaining_nodes: &mut usize,
    ) -> Result<(), FormatError> {
        if *remaining_nodes == 0 {
            return Err(FormatError::BoundsExceeded {
                reason: "schema type node count exceeds MAX_PHYSICAL_COLUMNS",
            });
        }
        *remaining_nodes -= 1;
        match self {
            Self::Decimal128 { precision, scale } => {
                if *precision == 0 || *precision > MAX_DECIMAL128_PRECISION {
                    return Err(FormatError::InvalidBatch {
                        reason: "decimal128 precision out of range (1..=38)",
                    });
                }
                if *scale < -(*precision as i8) || *scale > *precision as i8 {
                    return Err(FormatError::InvalidBatch {
                        reason: "decimal128 scale out of valid range for precision",
                    });
                }
            }
            Self::Decimal256 { precision, scale } => {
                if *precision == 0 || *precision > MAX_DECIMAL256_PRECISION {
                    return Err(FormatError::InvalidBatch {
                        reason: "decimal256 precision out of range (1..=76)",
                    });
                }
                if *scale < -(*precision as i8) || *scale > *precision as i8 {
                    return Err(FormatError::InvalidBatch {
                        reason: "decimal256 scale out of valid range for precision",
                    });
                }
            }
            Self::Time32(unit) => {
                if !matches!(unit, TimeUnit::Second | TimeUnit::Millisecond) {
                    return Err(FormatError::InvalidBatch {
                        reason: "Time32 unit must be Second or Millisecond",
                    });
                }
            }
            Self::Time64(unit) => {
                if !matches!(unit, TimeUnit::Microsecond | TimeUnit::Nanosecond) {
                    return Err(FormatError::InvalidBatch {
                        reason: "Time64 unit must be Microsecond or Nanosecond",
                    });
                }
            }
            Self::Timestamp { tz: Some(tz), .. } => {
                if tz.is_empty() || tz.len() > MAX_TZ_BYTES {
                    return Err(FormatError::InvalidBatch {
                        reason: "timestamp timezone must be 1..=256 UTF-8 bytes",
                    });
                }
            }
            Self::FixedSizeBinary(width) => {
                if *width == 0 || *width > MAX_FIXED_BINARY_WIDTH {
                    return Err(FormatError::InvalidBatch {
                        reason: "FixedSizeBinary width out of range (1..=65536)",
                    });
                }
            }
            Self::List(inner) => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                inner.validate_with_budget(max_depth - 1, remaining_nodes)?;
            }
            Self::FixedSizeList { item_type, len } => {
                if *len == 0 || *len > MAX_FIXED_LIST_LEN {
                    return Err(FormatError::InvalidBatch {
                        reason: "FixedSizeList length out of range (1..=65536)",
                    });
                }
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                item_type.validate_with_budget(max_depth - 1, remaining_nodes)?;
            }
            Self::Map {
                key_type,
                value_type,
                ..
            } => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                key_type.validate_with_budget(max_depth - 1, remaining_nodes)?;
                value_type.validate_with_budget(max_depth - 1, remaining_nodes)?;
            }
            Self::Struct(fields) => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                let mut seen_names = HashSet::with_capacity(fields.len());
                for f in fields {
                    if f.name.is_empty() {
                        return Err(FormatError::InvalidBatch {
                            reason: "struct field name cannot be empty",
                        });
                    }
                    if !seen_names.insert(f.name.as_str()) {
                        return Err(FormatError::InvalidBatch {
                            reason: "duplicate struct field name",
                        });
                    }
                    f.data_type
                        .validate_with_budget(max_depth - 1, remaining_nodes)?;
                }
            }
            Self::Null
            | Self::Bool
            | Self::Int8
            | Self::Int16
            | Self::Int32
            | Self::Int64
            | Self::UInt8
            | Self::UInt16
            | Self::UInt32
            | Self::UInt64
            | Self::Float16
            | Self::Float32
            | Self::Float64
            | Self::Date32
            | Self::Date64
            | Self::Timestamp { tz: None, .. }
            | Self::Duration(_)
            | Self::Interval
            | Self::Utf8
            | Self::Binary => {}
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
        let mut remaining_nodes = MAX_PHYSICAL_COLUMNS;
        for f in &fields {
            if f.name.is_empty() {
                return Err(FormatError::InvalidBatch {
                    reason: "field name cannot be empty",
                });
            }
            f.data_type
                .validate_with_budget(MAX_NESTING_DEPTH, &mut remaining_nodes)?;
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

/// Boxed payload for [`ScalarValue::Map`].
///
/// Privacy-safe `Debug` never prints map key or value payloads.
#[derive(Clone, PartialEq)]
pub struct ScalarMap {
    /// Key type.
    pub key_type: PhysicalType,
    /// Value type.
    pub value_type: PhysicalType,
    /// Whether map entry values may be null.
    pub value_nullable: bool,
    /// Key-value entries (null values represented as `ScalarValue::Null(value_type)`).
    pub entries: Vec<(ScalarValue, ScalarValue)>,
}

impl fmt::Debug for ScalarMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScalarMap")
            .field("key_type", &self.key_type)
            .field("value_type", &self.value_type)
            .field("value_nullable", &self.value_nullable)
            .field("entries_len", &self.entries.len())
            .finish()
    }
}

/// Neutral scalar value for `DecodedColumn::Const`.
///
/// Privacy-safe `Debug` never prints `Utf8`, `Binary`, `FixedSizeBinary`, `Decimal256`,
/// `List`, `FixedSizeList`, `Map`, or `Struct` payload content.
#[derive(Clone, PartialEq)]
pub enum ScalarValue {
    /// Typed or untyped null.
    Null(PhysicalType),
    /// Boolean.
    Bool(bool),
    /// Signed 8-bit integer.
    Int8(i8),
    /// Signed 16-bit integer.
    Int16(i16),
    /// Signed 32-bit integer.
    Int32(i32),
    /// Signed 64-bit integer.
    Int64(i64),
    /// Unsigned 8-bit integer.
    UInt8(u8),
    /// Unsigned 16-bit integer.
    UInt16(u16),
    /// Unsigned 32-bit integer.
    UInt32(u32),
    /// Unsigned 64-bit integer.
    UInt64(u64),
    /// IEEE-754 16-bit float stored as raw `u16` bit pattern.
    Float16(u16),
    /// IEEE-754 32-bit float.
    Float32(f32),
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
    /// Fixed-precision 256-bit decimal (little-endian two's complement).
    Decimal256 {
        /// Unscaled 256-bit integer bytes (little-endian).
        value: [u8; 32],
        /// Precision (`1..=76`).
        precision: u8,
        /// Scale.
        scale: i8,
    },
    /// Days since Unix epoch.
    Date32(i32),
    /// Milliseconds since Unix epoch.
    Date64(i64),
    /// Time of day (`Second` or `Millisecond`).
    Time32 {
        /// Value in `unit`.
        value: i32,
        /// Time unit.
        unit: TimeUnit,
    },
    /// Time of day (`Microsecond` or `Nanosecond`).
    Time64 {
        /// Value in `unit`.
        value: i64,
        /// Time unit.
        unit: TimeUnit,
    },
    /// Timestamp since Unix epoch.
    Timestamp {
        /// Value in `unit`.
        value: i64,
        /// Time unit.
        unit: TimeUnit,
        /// Optional timezone string.
        tz: Option<String>,
    },
    /// Elapsed duration.
    Duration {
        /// Value in `unit`.
        value: i64,
        /// Time unit.
        unit: TimeUnit,
    },
    /// Calendar interval.
    Interval(Interval),
    /// UTF-8 string.
    Utf8(String),
    /// Variable-width binary.
    Binary(Vec<u8>),
    /// Fixed-width binary (`1..=MAX_FIXED_BINARY_WIDTH` bytes).
    FixedSizeBinary(Vec<u8>),
    /// Homogeneous list scalar.
    List {
        /// Element type.
        item_type: PhysicalType,
        /// List elements.
        values: Vec<ScalarValue>,
    },
    /// Fixed-length homogeneous list scalar (`values.len() == len as usize`).
    FixedSizeList {
        /// Element type.
        item_type: PhysicalType,
        /// Fixed number of elements.
        len: u32,
        /// List elements.
        values: Vec<ScalarValue>,
    },
    /// Map scalar of non-null `key_type` keys to `value_type` values.
    Map(Box<ScalarMap>),
    /// Struct scalar (`values.len() == fields.len()`).
    Struct {
        /// Field definitions.
        fields: Vec<FormatField>,
        /// Field values (`values.len() == fields.len()`).
        values: Vec<ScalarValue>,
    },
}

const _: () = assert!(size_of::<ScalarValue>() <= 72);

impl fmt::Debug for ScalarValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null(dt) => f.debug_tuple("Null").field(dt).finish(),
            Self::Bool(v) => f.debug_tuple("Bool").field(v).finish(),
            Self::Int8(v) => f.debug_tuple("Int8").field(v).finish(),
            Self::Int16(v) => f.debug_tuple("Int16").field(v).finish(),
            Self::Int32(v) => f.debug_tuple("Int32").field(v).finish(),
            Self::Int64(v) => f.debug_tuple("Int64").field(v).finish(),
            Self::UInt8(v) => f.debug_tuple("UInt8").field(v).finish(),
            Self::UInt16(v) => f.debug_tuple("UInt16").field(v).finish(),
            Self::UInt32(v) => f.debug_tuple("UInt32").field(v).finish(),
            Self::UInt64(v) => f.debug_tuple("UInt64").field(v).finish(),
            Self::Float16(v) => f.debug_tuple("Float16").field(v).finish(),
            Self::Float32(v) => f.debug_tuple("Float32").field(v).finish(),
            Self::Float64(v) => f.debug_tuple("Float64").field(v).finish(),
            Self::Decimal128 {
                precision, scale, ..
            } => f
                .debug_struct("Decimal128")
                .field("precision", precision)
                .field("scale", scale)
                .finish(),
            Self::Decimal256 {
                precision, scale, ..
            } => f
                .debug_struct("Decimal256")
                .field("precision", precision)
                .field("scale", scale)
                .finish(),
            Self::Date32(v) => f.debug_tuple("Date32").field(v).finish(),
            Self::Date64(v) => f.debug_tuple("Date64").field(v).finish(),
            Self::Time32 { unit, .. } => f.debug_struct("Time32").field("unit", unit).finish(),
            Self::Time64 { unit, .. } => f.debug_struct("Time64").field("unit", unit).finish(),
            Self::Timestamp { unit, tz, .. } => f
                .debug_struct("Timestamp")
                .field("unit", unit)
                .field("tz", tz)
                .finish(),
            Self::Duration { unit, .. } => f.debug_struct("Duration").field("unit", unit).finish(),
            Self::Interval(i) => f.debug_tuple("Interval").field(i).finish(),
            Self::Utf8(s) => f.debug_struct("Utf8").field("len", &s.len()).finish(),
            Self::Binary(b) => f.debug_struct("Binary").field("len", &b.len()).finish(),
            Self::FixedSizeBinary(b) => f
                .debug_struct("FixedSizeBinary")
                .field("len", &b.len())
                .finish(),
            Self::List { item_type, values } => f
                .debug_struct("List")
                .field("item_type", item_type)
                .field("len", &values.len())
                .finish(),
            Self::FixedSizeList {
                item_type,
                len,
                values,
            } => f
                .debug_struct("FixedSizeList")
                .field("item_type", item_type)
                .field("len", len)
                .field("values_len", &values.len())
                .finish(),
            Self::Map(m) => f.debug_tuple("Map").field(m).finish(),
            Self::Struct { fields, .. } => f
                .debug_struct("Struct")
                .field("fields_len", &fields.len())
                .finish(),
        }
    }
}

impl ScalarValue {
    /// Concrete [`PhysicalType`] of this scalar.
    pub fn data_type(&self) -> PhysicalType {
        match self {
            Self::Null(dt) => dt.clone(),
            Self::Bool(_) => PhysicalType::Bool,
            Self::Int8(_) => PhysicalType::Int8,
            Self::Int16(_) => PhysicalType::Int16,
            Self::Int32(_) => PhysicalType::Int32,
            Self::Int64(_) => PhysicalType::Int64,
            Self::UInt8(_) => PhysicalType::UInt8,
            Self::UInt16(_) => PhysicalType::UInt16,
            Self::UInt32(_) => PhysicalType::UInt32,
            Self::UInt64(_) => PhysicalType::UInt64,
            Self::Float16(_) => PhysicalType::Float16,
            Self::Float32(_) => PhysicalType::Float32,
            Self::Float64(_) => PhysicalType::Float64,
            Self::Decimal128 {
                precision, scale, ..
            } => PhysicalType::Decimal128 {
                precision: *precision,
                scale: *scale,
            },
            Self::Decimal256 {
                precision, scale, ..
            } => PhysicalType::Decimal256 {
                precision: *precision,
                scale: *scale,
            },
            Self::Date32(_) => PhysicalType::Date32,
            Self::Date64(_) => PhysicalType::Date64,
            Self::Time32 { unit, .. } => PhysicalType::Time32(*unit),
            Self::Time64 { unit, .. } => PhysicalType::Time64(*unit),
            Self::Timestamp { unit, tz, .. } => PhysicalType::Timestamp {
                unit: *unit,
                tz: tz.clone(),
            },
            Self::Duration { unit, .. } => PhysicalType::Duration(*unit),
            Self::Interval(_) => PhysicalType::Interval,
            Self::Utf8(_) => PhysicalType::Utf8,
            Self::Binary(_) => PhysicalType::Binary,
            Self::FixedSizeBinary(b) => {
                PhysicalType::FixedSizeBinary(u32::try_from(b.len()).unwrap_or(u32::MAX))
            }
            Self::List { item_type, .. } => PhysicalType::List(Box::new(item_type.clone())),
            Self::FixedSizeList { item_type, len, .. } => PhysicalType::FixedSizeList {
                item_type: Box::new(item_type.clone()),
                len: *len,
            },
            Self::Map(m) => PhysicalType::Map {
                key_type: Box::new(m.key_type.clone()),
                value_type: Box::new(m.value_type.clone()),
                value_nullable: m.value_nullable,
            },
            Self::Struct { fields, .. } => PhysicalType::Struct(fields.clone()),
        }
    }

    /// Returns `true` if this scalar has physical type `expected`, without heap allocations.
    pub fn matches_type(&self, expected: &PhysicalType) -> bool {
        match (self, expected) {
            (Self::Null(dt), exp) => dt == exp,
            (Self::Bool(_), PhysicalType::Bool)
            | (Self::Int8(_), PhysicalType::Int8)
            | (Self::Int16(_), PhysicalType::Int16)
            | (Self::Int32(_), PhysicalType::Int32)
            | (Self::Int64(_), PhysicalType::Int64)
            | (Self::UInt8(_), PhysicalType::UInt8)
            | (Self::UInt16(_), PhysicalType::UInt16)
            | (Self::UInt32(_), PhysicalType::UInt32)
            | (Self::UInt64(_), PhysicalType::UInt64)
            | (Self::Float16(_), PhysicalType::Float16)
            | (Self::Float32(_), PhysicalType::Float32)
            | (Self::Float64(_), PhysicalType::Float64)
            | (Self::Date32(_), PhysicalType::Date32)
            | (Self::Date64(_), PhysicalType::Date64)
            | (Self::Interval(_), PhysicalType::Interval)
            | (Self::Utf8(_), PhysicalType::Utf8)
            | (Self::Binary(_), PhysicalType::Binary) => true,
            (
                Self::Decimal128 {
                    precision: p1,
                    scale: s1,
                    ..
                },
                PhysicalType::Decimal128 {
                    precision: p2,
                    scale: s2,
                },
            )
            | (
                Self::Decimal256 {
                    precision: p1,
                    scale: s1,
                    ..
                },
                PhysicalType::Decimal256 {
                    precision: p2,
                    scale: s2,
                },
            ) => p1 == p2 && s1 == s2,
            (Self::Time32 { unit: u1, .. }, PhysicalType::Time32(u2))
            | (Self::Time64 { unit: u1, .. }, PhysicalType::Time64(u2))
            | (Self::Duration { unit: u1, .. }, PhysicalType::Duration(u2)) => u1 == u2,
            (
                Self::Timestamp {
                    unit: u1, tz: tz1, ..
                },
                PhysicalType::Timestamp { unit: u2, tz: tz2 },
            ) => u1 == u2 && tz1 == tz2,
            (Self::FixedSizeBinary(b), PhysicalType::FixedSizeBinary(w)) => {
                u32::try_from(b.len()).unwrap_or(u32::MAX) == *w
            }
            (Self::List { item_type, .. }, PhysicalType::List(exp_item)) => {
                item_type == exp_item.as_ref()
            }
            (
                Self::FixedSizeList { item_type, len, .. },
                PhysicalType::FixedSizeList {
                    item_type: exp_item,
                    len: exp_len,
                },
            ) => len == exp_len && item_type == exp_item.as_ref(),
            (
                Self::Map(m),
                PhysicalType::Map {
                    key_type: exp_k,
                    value_type: exp_v,
                    value_nullable: exp_n,
                },
            ) => {
                m.value_nullable == *exp_n
                    && m.key_type == *exp_k.as_ref()
                    && m.value_type == *exp_v.as_ref()
            }
            (Self::Struct { fields, .. }, PhysicalType::Struct(exp_fields)) => fields == exp_fields,
            _ => false,
        }
    }

    /// True if `self` is [`ScalarValue::Null`].
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null(_))
    }

    /// Validates nested `PhysicalType` bounds, decimals, temporal units/tz, `FixedSizeBinary`, and `List`/`Struct` element types.
    pub(crate) fn validate(&self, max_depth: usize) -> Result<(), FormatError> {
        let mut remaining_nodes = MAX_PHYSICAL_COLUMNS;
        self.validate_with_budget(max_depth, &mut remaining_nodes)
    }

    pub(crate) fn validate_with_budget(
        &self,
        max_depth: usize,
        remaining_nodes: &mut usize,
    ) -> Result<(), FormatError> {
        if *remaining_nodes == 0 {
            return Err(FormatError::BoundsExceeded {
                reason: "schema type node count exceeds MAX_PHYSICAL_COLUMNS",
            });
        }
        *remaining_nodes -= 1;
        match self {
            Self::Null(dt) => dt.validate_with_budget(max_depth, remaining_nodes),
            Self::Decimal128 {
                precision, scale, ..
            } => PhysicalType::Decimal128 {
                precision: *precision,
                scale: *scale,
            }
            .validate(max_depth),
            Self::Decimal256 {
                precision, scale, ..
            } => PhysicalType::Decimal256 {
                precision: *precision,
                scale: *scale,
            }
            .validate(max_depth),
            Self::Time32 { unit, .. } => PhysicalType::Time32(*unit).validate(max_depth),
            Self::Time64 { unit, .. } => PhysicalType::Time64(*unit).validate(max_depth),
            Self::Timestamp { tz: Some(tz), .. } => {
                if tz.is_empty() || tz.len() > MAX_TZ_BYTES {
                    return Err(FormatError::InvalidBatch {
                        reason: "timestamp timezone must be 1..=256 UTF-8 bytes",
                    });
                }
                Ok(())
            }
            Self::Timestamp { tz: None, .. } => Ok(()),
            Self::FixedSizeBinary(b) => {
                let width = u32::try_from(b.len()).map_err(|_| FormatError::InvalidBatch {
                    reason: "FixedSizeBinary width out of range (1..=65536)",
                })?;
                if width == 0 || width > MAX_FIXED_BINARY_WIDTH {
                    return Err(FormatError::InvalidBatch {
                        reason: "FixedSizeBinary width out of range (1..=65536)",
                    });
                }
                Ok(())
            }
            Self::List { item_type, values } => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                item_type.validate_with_budget(max_depth - 1, remaining_nodes)?;
                for v in values {
                    v.validate(max_depth - 1)?;
                    if !v.matches_type(item_type) {
                        return Err(FormatError::InvalidBatch {
                            reason: "list scalar element type does not match item_type",
                        });
                    }
                }
                Ok(())
            }
            Self::FixedSizeList {
                item_type,
                len,
                values,
            } => {
                if *len == 0 || *len > MAX_FIXED_LIST_LEN {
                    return Err(FormatError::InvalidBatch {
                        reason: "FixedSizeList length out of range (1..=65536)",
                    });
                }
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                item_type.validate_with_budget(max_depth - 1, remaining_nodes)?;
                if values.len() != *len as usize {
                    return Err(FormatError::InvalidBatch {
                        reason: "FixedSizeList scalar values length does not match len",
                    });
                }
                for v in values {
                    v.validate(max_depth - 1)?;
                    if !v.matches_type(item_type) {
                        return Err(FormatError::InvalidBatch {
                            reason: "FixedSizeList scalar element type does not match item_type",
                        });
                    }
                }
                Ok(())
            }
            Self::Map(m) => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                m.key_type
                    .validate_with_budget(max_depth - 1, remaining_nodes)?;
                m.value_type
                    .validate_with_budget(max_depth - 1, remaining_nodes)?;
                for (k, v) in &m.entries {
                    if k.is_null() {
                        return Err(FormatError::InvalidBatch {
                            reason: "map scalar key cannot be null",
                        });
                    }
                    if k.data_type() != m.key_type {
                        return Err(FormatError::InvalidBatch {
                            reason: "map scalar key type does not match key_type",
                        });
                    }
                    k.validate(max_depth - 1)?;
                    if !m.value_nullable && v.is_null() {
                        return Err(FormatError::InvalidBatch {
                            reason: "non-nullable map scalar has null value",
                        });
                    }
                    if v.data_type() != m.value_type {
                        return Err(FormatError::InvalidBatch {
                            reason: "map scalar value type does not match value_type",
                        });
                    }
                    v.validate(max_depth - 1)?;
                }
                Ok(())
            }
            Self::Struct { fields, values } => {
                if max_depth == 0 {
                    return Err(FormatError::InvalidBatch {
                        reason: "exceeded maximum nesting depth",
                    });
                }
                if values.len() != fields.len() {
                    return Err(FormatError::InvalidBatch {
                        reason: "struct scalar values length does not match fields length",
                    });
                }
                let mut seen_names = HashSet::with_capacity(fields.len());
                for (f, v) in fields.iter().zip(values) {
                    if f.name.is_empty() {
                        return Err(FormatError::InvalidBatch {
                            reason: "struct field name cannot be empty",
                        });
                    }
                    if !seen_names.insert(f.name.as_str()) {
                        return Err(FormatError::InvalidBatch {
                            reason: "duplicate struct field name",
                        });
                    }
                    if !f.nullable && v.is_null() {
                        return Err(FormatError::InvalidBatch {
                            reason: "non-nullable struct scalar field cannot be null",
                        });
                    }
                    if v.data_type() != f.data_type {
                        return Err(FormatError::InvalidBatch {
                            reason: "struct scalar field value type does not match field data_type",
                        });
                    }
                    v.validate_with_budget(max_depth - 1, remaining_nodes)?;
                }
                Ok(())
            }
            Self::Bool(_)
            | Self::Int8(_)
            | Self::Int16(_)
            | Self::Int32(_)
            | Self::Int64(_)
            | Self::UInt8(_)
            | Self::UInt16(_)
            | Self::UInt32(_)
            | Self::UInt64(_)
            | Self::Float16(_)
            | Self::Float32(_)
            | Self::Float64(_)
            | Self::Date32(_)
            | Self::Date64(_)
            | Self::Duration { .. }
            | Self::Interval(_)
            | Self::Utf8(_)
            | Self::Binary(_) => Ok(()),
        }
    }

    /// Value equality with `NaN == NaN` and `-0.0 == +0.0` semantics.
    pub fn semantic_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null(a), Self::Null(b)) => a == b,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Int8(a), Self::Int8(b)) => a == b,
            (Self::Int16(a), Self::Int16(b)) => a == b,
            (Self::Int32(a), Self::Int32(b)) => a == b,
            (Self::Int64(a), Self::Int64(b)) => a == b,
            (Self::UInt8(a), Self::UInt8(b)) => a == b,
            (Self::UInt16(a), Self::UInt16(b)) => a == b,
            (Self::UInt32(a), Self::UInt32(b)) => a == b,
            (Self::UInt64(a), Self::UInt64(b)) => a == b,
            (Self::Float16(a), Self::Float16(b)) => f16_total_cmp(*a, *b) == Ordering::Equal,
            (Self::Float32(a), Self::Float32(b)) => (a.is_nan() && b.is_nan()) || a == b,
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
                Self::Decimal256 {
                    value: v1,
                    precision: p1,
                    scale: s1,
                },
                Self::Decimal256 {
                    value: v2,
                    precision: p2,
                    scale: s2,
                },
            ) => v1 == v2 && p1 == p2 && s1 == s2,
            (Self::Date32(a), Self::Date32(b)) => a == b,
            (Self::Date64(a), Self::Date64(b)) => a == b,
            (
                Self::Time32 {
                    value: v1,
                    unit: u1,
                },
                Self::Time32 {
                    value: v2,
                    unit: u2,
                },
            ) => v1 == v2 && u1 == u2,
            (
                Self::Time64 {
                    value: v1,
                    unit: u1,
                },
                Self::Time64 {
                    value: v2,
                    unit: u2,
                },
            ) => v1 == v2 && u1 == u2,
            (
                Self::Timestamp {
                    value: v1,
                    unit: u1,
                    tz: tz1,
                },
                Self::Timestamp {
                    value: v2,
                    unit: u2,
                    tz: tz2,
                },
            ) => v1 == v2 && u1 == u2 && tz1 == tz2,
            (
                Self::Duration {
                    value: v1,
                    unit: u1,
                },
                Self::Duration {
                    value: v2,
                    unit: u2,
                },
            ) => v1 == v2 && u1 == u2,
            (Self::Interval(a), Self::Interval(b)) => a == b,
            (Self::Utf8(a), Self::Utf8(b)) => a == b,
            (Self::Binary(a), Self::Binary(b)) => a == b,
            (Self::FixedSizeBinary(a), Self::FixedSizeBinary(b)) => a == b,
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
            (
                Self::FixedSizeList {
                    item_type: it1,
                    len: l1,
                    values: v1,
                },
                Self::FixedSizeList {
                    item_type: it2,
                    len: l2,
                    values: v2,
                },
            ) => {
                it1 == it2
                    && l1 == l2
                    && v1.len() == v2.len()
                    && v1.iter().zip(v2).all(|(a, b)| a.semantic_eq(b))
            }
            (Self::Map(m1), Self::Map(m2)) => {
                m1.key_type == m2.key_type
                    && m1.value_type == m2.value_type
                    && m1.value_nullable == m2.value_nullable
                    && m1.entries.len() == m2.entries.len()
                    && m1
                        .entries
                        .iter()
                        .zip(&m2.entries)
                        .all(|((k1, v1), (k2, v2))| k1.semantic_eq(k2) && v1.semantic_eq(v2))
            }
            (
                Self::Struct {
                    fields: f1,
                    values: v1,
                },
                Self::Struct {
                    fields: f2,
                    values: v2,
                },
            ) => {
                f1 == f2 && v1.len() == v2.len() && v1.iter().zip(v2).all(|(a, b)| a.semantic_eq(b))
            }
            _ => false,
        }
    }

    /// Deterministic owned logical heap bytes.
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            Self::Timestamp { tz, .. } => tz.as_ref().map_or(0, String::len),
            Self::Utf8(s) => s.len(),
            Self::Binary(b) | Self::FixedSizeBinary(b) => b.len(),
            Self::List { values, .. } | Self::FixedSizeList { values, .. } => {
                values.len() * size_of::<ScalarValue>()
                    + values.iter().map(Self::heap_bytes).sum::<usize>()
            }
            Self::Map(m) => {
                m.entries.len() * size_of::<(ScalarValue, ScalarValue)>()
                    + m.entries
                        .iter()
                        .map(|(k, v)| k.heap_bytes() + v.heap_bytes())
                        .sum::<usize>()
            }
            Self::Struct { fields, values } => {
                fields.len() * size_of::<FormatField>()
                    + fields.iter().map(|f| f.name.len()).sum::<usize>()
                    + values.len() * size_of::<ScalarValue>()
                    + values.iter().map(Self::heap_bytes).sum::<usize>()
            }
            Self::Null(_)
            | Self::Bool(_)
            | Self::Int8(_)
            | Self::Int16(_)
            | Self::Int32(_)
            | Self::Int64(_)
            | Self::UInt8(_)
            | Self::UInt16(_)
            | Self::UInt32(_)
            | Self::UInt64(_)
            | Self::Float16(_)
            | Self::Float32(_)
            | Self::Float64(_)
            | Self::Decimal128 { .. }
            | Self::Decimal256 { .. }
            | Self::Date32(_)
            | Self::Date64(_)
            | Self::Time32 { .. }
            | Self::Time64 { .. }
            | Self::Duration { .. }
            | Self::Interval(_) => 0,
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
            ScalarValue::FixedSizeBinary(b"secret8!".to_vec()),
            ScalarValue::FixedSizeBinary(b"secret16_marker!".to_vec()),
            ScalarValue::Decimal256 {
                value: *b"secret32_payload_marker_bytes_!!",
                precision: 76,
                scale: 10,
            },
            ScalarValue::Map(Box::new(ScalarMap {
                key_type: PhysicalType::Utf8,
                value_type: PhysicalType::Utf8,
                value_nullable: true,
                entries: vec![(
                    ScalarValue::Utf8("secret_key".into()),
                    ScalarValue::Utf8("secret_payload_marker".into()),
                )],
            })),
            ScalarValue::FixedSizeList {
                item_type: PhysicalType::Utf8,
                len: 1,
                values: vec![ScalarValue::Utf8("secret_payload_marker".into())],
            },
            ScalarValue::Struct {
                fields: vec![FormatField::new("secret_field", PhysicalType::Utf8, false)],
                values: vec![ScalarValue::Utf8("secret_payload_marker".into())],
            },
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

    #[test]
    fn all_canonical_arrow_scalar_types_validate_and_float16_nan_semantic_eq() {
        let valid_types = [
            PhysicalType::Null,
            PhysicalType::Bool,
            PhysicalType::Int8,
            PhysicalType::Int16,
            PhysicalType::Int32,
            PhysicalType::Int64,
            PhysicalType::UInt8,
            PhysicalType::UInt16,
            PhysicalType::UInt32,
            PhysicalType::UInt64,
            PhysicalType::Float16,
            PhysicalType::Float32,
            PhysicalType::Float64,
            PhysicalType::Decimal128 {
                precision: 38,
                scale: -38,
            },
            PhysicalType::Decimal256 {
                precision: 76,
                scale: 76,
            },
            PhysicalType::Date32,
            PhysicalType::Date64,
            PhysicalType::Time32(TimeUnit::Second),
            PhysicalType::Time32(TimeUnit::Millisecond),
            PhysicalType::Time64(TimeUnit::Microsecond),
            PhysicalType::Time64(TimeUnit::Nanosecond),
            PhysicalType::Timestamp {
                unit: TimeUnit::Second,
                tz: None,
            },
            PhysicalType::Timestamp {
                unit: TimeUnit::Nanosecond,
                tz: Some("America/New_York".into()),
            },
            PhysicalType::Duration(TimeUnit::Millisecond),
            PhysicalType::Interval,
            PhysicalType::Utf8,
            PhysicalType::Binary,
            PhysicalType::FixedSizeBinary(1),
            PhysicalType::FixedSizeBinary(MAX_FIXED_BINARY_WIDTH),
        ];
        for dt in &valid_types {
            assert!(dt.validate(MAX_NESTING_DEPTH).is_ok(), "{dt:?}");
        }

        let invalid_types = [
            PhysicalType::Decimal128 {
                precision: 0,
                scale: 0,
            },
            PhysicalType::Decimal128 {
                precision: 39,
                scale: 0,
            },
            PhysicalType::Decimal256 {
                precision: 0,
                scale: 0,
            },
            PhysicalType::Decimal256 {
                precision: 77,
                scale: 0,
            },
            PhysicalType::Decimal256 {
                precision: 10,
                scale: 11,
            },
            PhysicalType::Decimal256 {
                precision: 10,
                scale: -11,
            },
            PhysicalType::Time32(TimeUnit::Microsecond),
            PhysicalType::Time32(TimeUnit::Nanosecond),
            PhysicalType::Time64(TimeUnit::Second),
            PhysicalType::Time64(TimeUnit::Millisecond),
            PhysicalType::Timestamp {
                unit: TimeUnit::Nanosecond,
                tz: Some(String::new()),
            },
            PhysicalType::Timestamp {
                unit: TimeUnit::Nanosecond,
                tz: Some("x".repeat(MAX_TZ_BYTES + 1)),
            },
            PhysicalType::FixedSizeBinary(0),
            PhysicalType::FixedSizeBinary(MAX_FIXED_BINARY_WIDTH + 1),
        ];
        for dt in &invalid_types {
            assert!(dt.validate(MAX_NESTING_DEPTH).is_err(), "{dt:?}");
        }

        // Float16 helpers: -0.0 sign preservation in f16_to_f32, total_cmp, and NaN semantic_eq.
        assert_eq!(f16_to_f32(0x8000).to_bits(), (-0.0_f32).to_bits());
        assert_eq!(f16_to_f32(0x0000).to_bits(), (0.0_f32).to_bits());
        assert_eq!(f16_to_f32(0x3C00), 1.0_f32);
        assert_eq!(f16_to_f32(0xBC00), -1.0_f32);
        assert_eq!(f16_to_f32(0x7C00), f32::INFINITY);
        assert_eq!(f16_to_f32(0xFC00), f32::NEG_INFINITY);
        assert!(f16_to_f32(0x7E00).is_nan());
        // Subnormal: 0x0001 = 2^-24
        assert_eq!(f16_to_f32(0x0001), f32::from_bits(103 << 23));

        assert_eq!(f16_total_cmp(0x8000, 0x0000), Ordering::Equal);
        assert_eq!(f16_total_cmp(0x7E00, 0xFE01), Ordering::Equal);
        assert_eq!(f16_total_cmp(0x7E00, 0x7C00), Ordering::Greater);
        assert_eq!(f16_total_cmp(0xFC00, 0x0000), Ordering::Less);

        assert!(ScalarValue::Float16(0x7E00).semantic_eq(&ScalarValue::Float16(0xFE01)));
        assert!(ScalarValue::Float16(0x8000).semantic_eq(&ScalarValue::Float16(0x0000)));
        assert!(ScalarValue::Float32(f32::NAN).semantic_eq(&ScalarValue::Float32(f32::NAN)));
        assert!(ScalarValue::Float32(-0.0).semantic_eq(&ScalarValue::Float32(0.0)));

        let ts = ScalarValue::Timestamp {
            value: 123,
            unit: TimeUnit::Microsecond,
            tz: Some("Europe/Paris".into()),
        };
        assert_eq!(ts.heap_bytes(), "Europe/Paris".len());
        assert!(ts.validate(MAX_NESTING_DEPTH).is_ok());
        assert_eq!(ScalarValue::FixedSizeBinary(vec![1, 2, 3]).heap_bytes(), 3);
        assert!(
            ScalarValue::FixedSizeBinary(vec![])
                .validate(MAX_NESTING_DEPTH)
                .is_err()
        );
    }
}
