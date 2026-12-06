//! Zero-copy adapter between `cetra-format` neutral buffers and `cetra-column` batches.

use std::sync::Arc;

use cetra_column::{
    Batch, BinaryData, Bitmap as ColBitmap, CancelToken, Column, ColumnError, DataType, DictColumn,
    EventItem as ColEventItem, EventsData, Field, FixedBytes, FlatColumn, FlatData,
    Interval as ColInterval, LinkItem as ColLinkItem, LinksData, MapData, Reservation, RleColumn,
    ScalarValue as ColScalarValue, Schema, Selection as ColSelection, Utf8Data,
};
use cetra_format::hooks::{CancelFlag, MemoryBudget};
use cetra_format::{
    BinaryBuffer, Bitmap as FormatBitmap, DecodedBatch, DecodedColumn, DecodedDictColumn,
    DecodedFlat, DecodedFlatColumn, DecodedList, DecodedRleColumn, DecodedStruct,
    FixedBinaryBuffer, FormatError, FormatField, FormatSchema, Interval as FormatInterval,
    MapUtf8Buffer, PhysicalType, RawUtf8Buffer, ScalarMap, ScalarValue as FormatScalarValue,
    Selection as FormatSelection, TimeUnit, Utf8Buffer,
};

/// Maps every `cetra_column::ColumnError` variant to its corresponding `cetra_format::FormatError`.
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn column_err_to_format(err: ColumnError) -> FormatError {
    match err {
        ColumnError::InvalidUtf8 => FormatError::InvalidUtf8,
        ColumnError::MemoryLimit { .. } => FormatError::MemoryExceeded,
        ColumnError::Overflow { reason } => FormatError::Overflow { reason },
        ColumnError::InvalidBatch { reason } => FormatError::InvalidBatch { reason },
        ColumnError::InvalidFrame { reason } => FormatError::Corrupt { reason },
    }
}

fn events_struct_fields() -> Vec<FormatField> {
    vec![
        FormatField::new("time", PhysicalType::timestamp_utc(), false),
        FormatField::new("name", PhysicalType::Utf8, false),
        FormatField::new("attributes", PhysicalType::Utf8, true),
    ]
}

fn links_struct_fields() -> Vec<FormatField> {
    vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
        FormatField::new("attributes", PhysicalType::Utf8, true),
    ]
}

fn events_struct_type() -> PhysicalType {
    PhysicalType::Struct(events_struct_fields())
}

fn links_struct_type() -> PhysicalType {
    PhysicalType::Struct(links_struct_fields())
}

fn is_events_struct_fields(fields: &[FormatField]) -> bool {
    fields.len() == 3
        && fields[0].name == "time"
        && !fields[0].nullable
        && matches!(
            &fields[0].data_type,
            PhysicalType::Timestamp {
                unit: TimeUnit::Nanosecond,
                tz,
            } if tz.as_deref() == Some("UTC")
        )
        && fields[1].name == "name"
        && !fields[1].nullable
        && fields[1].data_type == PhysicalType::Utf8
        && fields[2].name == "attributes"
        && fields[2].nullable
        && fields[2].data_type == PhysicalType::Utf8
}

fn is_links_struct_fields(fields: &[FormatField]) -> bool {
    fields.len() == 3
        && fields[0].name == "trace_id"
        && !fields[0].nullable
        && fields[0].data_type == PhysicalType::fixed_bytes16()
        && fields[1].name == "span_id"
        && !fields[1].nullable
        && fields[1].data_type == PhysicalType::fixed_bytes8()
        && fields[2].name == "attributes"
        && fields[2].nullable
        && fields[2].data_type == PhysicalType::Utf8
}

pub(crate) fn to_format_type(dt: &DataType) -> PhysicalType {
    match dt {
        DataType::Null => PhysicalType::Null,
        DataType::Bool => PhysicalType::Bool,
        DataType::I64 => PhysicalType::Int64,
        DataType::F64 => PhysicalType::Float64,
        DataType::Decimal128 { precision, scale } => PhysicalType::Decimal128 {
            precision: *precision,
            scale: *scale,
        },
        DataType::TimestampNs { utc } => PhysicalType::Timestamp {
            unit: TimeUnit::Nanosecond,
            tz: utc.then(|| "UTC".to_owned()),
        },
        DataType::Date => PhysicalType::Date32,
        DataType::Interval => PhysicalType::Interval,
        DataType::Utf8 => PhysicalType::Utf8,
        DataType::Binary => PhysicalType::Binary,
        DataType::FixedBytes8 => PhysicalType::FixedSizeBinary(8),
        DataType::FixedBytes16 => PhysicalType::FixedSizeBinary(16),
        DataType::List(inner) => PhysicalType::List(Box::new(to_format_type(inner))),
        DataType::MapUtf8 => PhysicalType::map_utf8(),
        DataType::Events => PhysicalType::List(Box::new(events_struct_type())),
        DataType::Links => PhysicalType::List(Box::new(links_struct_type())),
    }
}

/// Returns `true` iff `pt` is equivalent to `to_format_type(dt)` without heap allocations.
pub(crate) fn physical_type_matches_data_type(pt: &PhysicalType, dt: &DataType) -> bool {
    match (pt, dt) {
        (PhysicalType::Null, DataType::Null)
        | (PhysicalType::Bool, DataType::Bool)
        | (PhysicalType::Int64, DataType::I64)
        | (PhysicalType::Float64, DataType::F64)
        | (PhysicalType::Date32, DataType::Date)
        | (PhysicalType::Interval, DataType::Interval)
        | (PhysicalType::Utf8, DataType::Utf8)
        | (PhysicalType::Binary, DataType::Binary)
        | (PhysicalType::FixedSizeBinary(8), DataType::FixedBytes8)
        | (PhysicalType::FixedSizeBinary(16), DataType::FixedBytes16) => true,
        (
            PhysicalType::Decimal128 {
                precision: p1,
                scale: s1,
            },
            DataType::Decimal128 {
                precision: p2,
                scale: s2,
            },
        ) => p1 == p2 && s1 == s2,
        (
            PhysicalType::Timestamp {
                unit: TimeUnit::Nanosecond,
                tz,
            },
            DataType::TimestampNs { utc },
        ) => {
            if *utc {
                tz.as_deref() == Some("UTC")
            } else {
                tz.is_none()
            }
        }
        (PhysicalType::List(inner_pt), DataType::List(inner_dt)) => {
            physical_type_matches_data_type(inner_pt, inner_dt)
        }
        (pt, DataType::MapUtf8) => pt.is_map_utf8(),
        (PhysicalType::List(inner_pt), DataType::Events) => {
            matches!(inner_pt.as_ref(), PhysicalType::Struct(fields) if is_events_struct_fields(fields))
        }
        (PhysicalType::List(inner_pt), DataType::Links) => {
            matches!(inner_pt.as_ref(), PhysicalType::Struct(fields) if is_links_struct_fields(fields))
        }
        _ => false,
    }
}

fn from_format_type(pt: &PhysicalType) -> Result<DataType, FormatError> {
    match pt {
        PhysicalType::Null => Ok(DataType::Null),
        PhysicalType::Bool => Ok(DataType::Bool),
        PhysicalType::Int64 => Ok(DataType::I64),
        PhysicalType::Float64 => Ok(DataType::F64),
        PhysicalType::Decimal128 { precision, scale } => Ok(DataType::Decimal128 {
            precision: *precision,
            scale: *scale,
        }),
        PhysicalType::Timestamp {
            unit: TimeUnit::Nanosecond,
            tz,
        } => match tz.as_deref() {
            None => Ok(DataType::TimestampNs { utc: false }),
            Some("UTC") => Ok(DataType::TimestampNs { utc: true }),
            Some(_) => Err(FormatError::SchemaMismatch {
                reason: "unsupported Timestamp timezone for cetra-column",
            }),
        },
        PhysicalType::Date32 => Ok(DataType::Date),
        PhysicalType::Interval => Ok(DataType::Interval),
        PhysicalType::Utf8 => Ok(DataType::Utf8),
        PhysicalType::Binary => Ok(DataType::Binary),
        PhysicalType::FixedSizeBinary(8) => Ok(DataType::FixedBytes8),
        PhysicalType::FixedSizeBinary(16) => Ok(DataType::FixedBytes16),
        PhysicalType::List(inner) if matches!(inner.as_ref(), PhysicalType::Struct(fields) if is_events_struct_fields(fields)) => {
            Ok(DataType::Events)
        }
        PhysicalType::List(inner) if matches!(inner.as_ref(), PhysicalType::Struct(fields) if is_links_struct_fields(fields)) => {
            Ok(DataType::Links)
        }
        PhysicalType::List(inner) => Ok(DataType::List(Box::new(from_format_type(inner)?))),
        pt if pt.is_map_utf8() => Ok(DataType::MapUtf8),
        PhysicalType::Int8
        | PhysicalType::Int16
        | PhysicalType::Int32
        | PhysicalType::UInt8
        | PhysicalType::UInt16
        | PhysicalType::UInt32
        | PhysicalType::UInt64
        | PhysicalType::Float16
        | PhysicalType::Float32
        | PhysicalType::Decimal256 { .. }
        | PhysicalType::Date64
        | PhysicalType::Time32(_)
        | PhysicalType::Time64(_)
        | PhysicalType::Timestamp { .. }
        | PhysicalType::Duration(_)
        | PhysicalType::FixedSizeBinary(_)
        | PhysicalType::FixedSizeList { .. }
        | PhysicalType::Map { .. }
        | PhysicalType::Struct(_) => Err(FormatError::SchemaMismatch {
            reason: "PhysicalType is not representable in cetra-column",
        }),
    }
}

/// Converts a `cetra_column::Schema` to a `cetra_format::FormatSchema`.
pub(crate) fn to_format_schema(schema: &Schema) -> Result<FormatSchema, FormatError> {
    let fields = schema
        .fields()
        .iter()
        .map(|f| FormatField::new(f.name.clone(), to_format_type(&f.data_type), f.nullable))
        .collect();
    FormatSchema::try_new(fields)
}

/// Converts a `cetra_format::FormatSchema` to a `cetra_column::Schema`.
pub(crate) fn from_format_schema(schema: &FormatSchema) -> Result<Schema, FormatError> {
    let fields = schema
        .fields()
        .iter()
        .map(|f| {
            Ok(Field::new(
                f.name.clone(),
                from_format_type(&f.data_type)?,
                f.nullable,
            ))
        })
        .collect::<Result<Vec<_>, FormatError>>()?;
    Schema::try_new(fields).map_err(column_err_to_format)
}

fn to_format_bitmap(b: &ColBitmap) -> Result<FormatBitmap, FormatError> {
    FormatBitmap::from_words(b.words().to_vec(), b.len())
}

/// Moves a `cetra_column::Bitmap` to a `cetra_format::Bitmap` zero-copy via `into_words()`.
pub(crate) fn to_format_bitmap_owned(b: ColBitmap) -> Result<FormatBitmap, FormatError> {
    let len = b.len();
    FormatBitmap::from_words(b.into_words(), len)
}

/// Moves a `cetra_format::Bitmap` to a `cetra_column::Bitmap` zero-copy via `into_words()`.
pub(crate) fn from_format_bitmap(b: FormatBitmap) -> Result<ColBitmap, FormatError> {
    let len = b.len();
    ColBitmap::from_words(b.into_words(), len).map_err(column_err_to_format)
}

fn to_format_interval(iv: ColInterval) -> FormatInterval {
    FormatInterval {
        months: iv.months,
        days: iv.days,
        nanos: iv.nanos,
    }
}

fn from_format_interval(iv: FormatInterval) -> ColInterval {
    ColInterval {
        months: iv.months,
        days: iv.days,
        nanos: iv.nanos,
    }
}

fn to_format_scalar(v: ColScalarValue) -> FormatScalarValue {
    match v {
        ColScalarValue::Null(dt) => FormatScalarValue::Null(to_format_type(&dt)),
        ColScalarValue::Bool(b) => FormatScalarValue::Bool(b),
        ColScalarValue::I64(x) => FormatScalarValue::Int64(x),
        ColScalarValue::F64(x) => FormatScalarValue::Float64(x),
        ColScalarValue::Decimal128 {
            value,
            precision,
            scale,
        } => FormatScalarValue::Decimal128 {
            value,
            precision,
            scale,
        },
        ColScalarValue::TimestampNs { value, utc } => FormatScalarValue::Timestamp {
            value,
            unit: TimeUnit::Nanosecond,
            tz: utc.then(|| "UTC".to_owned()),
        },
        ColScalarValue::Date(x) => FormatScalarValue::Date32(x),
        ColScalarValue::Interval(iv) => FormatScalarValue::Interval(to_format_interval(iv)),
        ColScalarValue::Utf8(s) => FormatScalarValue::Utf8(s),
        ColScalarValue::Binary(b) => FormatScalarValue::Binary(b),
        ColScalarValue::FixedBytes8(b) => FormatScalarValue::FixedSizeBinary(b.to_vec()),
        ColScalarValue::FixedBytes16(b) => FormatScalarValue::FixedSizeBinary(b.to_vec()),
        ColScalarValue::List { item_type, values } => FormatScalarValue::List {
            item_type: to_format_type(&item_type),
            values: values.into_iter().map(to_format_scalar).collect(),
        },
        ColScalarValue::MapUtf8(entries) => FormatScalarValue::Map(Box::new(ScalarMap {
            key_type: PhysicalType::Utf8,
            value_type: PhysicalType::Utf8,
            value_nullable: true,
            entries: entries
                .into_iter()
                .map(|(k, v)| {
                    (
                        FormatScalarValue::Utf8(k),
                        match v {
                            Some(s) => FormatScalarValue::Utf8(s),
                            None => FormatScalarValue::Null(PhysicalType::Utf8),
                        },
                    )
                })
                .collect(),
        })),
        ColScalarValue::Events(evs) => {
            let fields = events_struct_fields();
            let item_type = PhysicalType::Struct(fields.clone());
            let values = evs
                .into_iter()
                .map(|e| FormatScalarValue::Struct {
                    fields: fields.clone(),
                    values: vec![
                        FormatScalarValue::Timestamp {
                            value: e.time,
                            unit: TimeUnit::Nanosecond,
                            tz: Some("UTC".to_owned()),
                        },
                        FormatScalarValue::Utf8(e.name),
                        match e.attributes {
                            Some(a) => FormatScalarValue::Utf8(a),
                            None => FormatScalarValue::Null(PhysicalType::Utf8),
                        },
                    ],
                })
                .collect();
            FormatScalarValue::List { item_type, values }
        }
        ColScalarValue::Links(lks) => {
            let fields = links_struct_fields();
            let item_type = PhysicalType::Struct(fields.clone());
            let values = lks
                .into_iter()
                .map(|l| FormatScalarValue::Struct {
                    fields: fields.clone(),
                    values: vec![
                        FormatScalarValue::FixedSizeBinary(l.trace_id.to_vec()),
                        FormatScalarValue::FixedSizeBinary(l.span_id.to_vec()),
                        match l.attributes {
                            Some(a) => FormatScalarValue::Utf8(a),
                            None => FormatScalarValue::Null(PhysicalType::Utf8),
                        },
                    ],
                })
                .collect();
            FormatScalarValue::List { item_type, values }
        }
    }
}

fn from_format_scalar(v: FormatScalarValue) -> Result<ColScalarValue, FormatError> {
    match v {
        FormatScalarValue::Null(pt) => Ok(ColScalarValue::Null(from_format_type(&pt)?)),
        FormatScalarValue::Bool(b) => Ok(ColScalarValue::Bool(b)),
        FormatScalarValue::Int64(x) => Ok(ColScalarValue::I64(x)),
        FormatScalarValue::Float64(x) => Ok(ColScalarValue::F64(x)),
        FormatScalarValue::Decimal128 {
            value,
            precision,
            scale,
        } => Ok(ColScalarValue::Decimal128 {
            value,
            precision,
            scale,
        }),
        FormatScalarValue::Timestamp {
            value,
            unit: TimeUnit::Nanosecond,
            tz,
        } => match tz.as_deref() {
            None => Ok(ColScalarValue::TimestampNs { value, utc: false }),
            Some("UTC") => Ok(ColScalarValue::TimestampNs { value, utc: true }),
            Some(_) => Err(FormatError::SchemaMismatch {
                reason: "unsupported Timestamp timezone for cetra-column",
            }),
        },
        FormatScalarValue::Date32(x) => Ok(ColScalarValue::Date(x)),
        FormatScalarValue::Interval(iv) => Ok(ColScalarValue::Interval(from_format_interval(iv))),
        FormatScalarValue::Utf8(s) => Ok(ColScalarValue::Utf8(s)),
        FormatScalarValue::Binary(b) => Ok(ColScalarValue::Binary(b)),
        FormatScalarValue::FixedSizeBinary(b) if b.len() == 8 => {
            let arr = <[u8; 8]>::try_from(b.as_slice()).map_err(|_| FormatError::Corrupt {
                reason: "FixedSizeBinary(8) length mismatch",
            })?;
            Ok(ColScalarValue::FixedBytes8(arr))
        }
        FormatScalarValue::FixedSizeBinary(b) if b.len() == 16 => {
            let arr = <[u8; 16]>::try_from(b.as_slice()).map_err(|_| FormatError::Corrupt {
                reason: "FixedSizeBinary(16) length mismatch",
            })?;
            Ok(ColScalarValue::FixedBytes16(arr))
        }
        FormatScalarValue::List {
            item_type: PhysicalType::Struct(fields),
            values,
        } if is_events_struct_fields(&fields) => {
            let mut out = Vec::with_capacity(values.len());
            for elem in values {
                let FormatScalarValue::Struct {
                    fields: ef,
                    values: ev,
                } = elem
                else {
                    return Err(FormatError::Corrupt {
                        reason: "events list element must be non-null Struct",
                    });
                };
                if !is_events_struct_fields(&ef) || ev.len() != 3 {
                    return Err(FormatError::Corrupt {
                        reason: "events struct element shape mismatch",
                    });
                }
                let mut iter = ev.into_iter();
                let (Some(v_time), Some(v_name), Some(v_attrs)) =
                    (iter.next(), iter.next(), iter.next())
                else {
                    return Err(FormatError::Corrupt {
                        reason: "events struct element arity mismatch",
                    });
                };
                let FormatScalarValue::Timestamp {
                    value: time,
                    unit: TimeUnit::Nanosecond,
                    tz: Some(tz),
                } = v_time
                else {
                    return Err(FormatError::Corrupt {
                        reason: "events.time must be non-null UTC nanosecond Timestamp",
                    });
                };
                if tz != "UTC" {
                    return Err(FormatError::Corrupt {
                        reason: "events.time timezone must be UTC",
                    });
                }
                let FormatScalarValue::Utf8(name) = v_name else {
                    return Err(FormatError::Corrupt {
                        reason: "events.name must be non-null Utf8",
                    });
                };
                let attributes = match v_attrs {
                    FormatScalarValue::Utf8(s) => Some(s),
                    FormatScalarValue::Null(PhysicalType::Utf8) => None,
                    _ => {
                        return Err(FormatError::Corrupt {
                            reason: "events.attributes must be Utf8 or Null(Utf8)",
                        });
                    }
                };
                out.push(ColEventItem {
                    time,
                    name,
                    attributes,
                });
            }
            Ok(ColScalarValue::Events(out))
        }
        FormatScalarValue::List {
            item_type: PhysicalType::Struct(fields),
            values,
        } if is_links_struct_fields(&fields) => {
            let mut out = Vec::with_capacity(values.len());
            for elem in values {
                let FormatScalarValue::Struct {
                    fields: lf,
                    values: lv,
                } = elem
                else {
                    return Err(FormatError::Corrupt {
                        reason: "links list element must be non-null Struct",
                    });
                };
                if !is_links_struct_fields(&lf) || lv.len() != 3 {
                    return Err(FormatError::Corrupt {
                        reason: "links struct element shape mismatch",
                    });
                }
                let mut iter = lv.into_iter();
                let (Some(v_tid), Some(v_sid), Some(v_attrs)) =
                    (iter.next(), iter.next(), iter.next())
                else {
                    return Err(FormatError::Corrupt {
                        reason: "links struct element arity mismatch",
                    });
                };
                let FormatScalarValue::FixedSizeBinary(tid_bytes) = v_tid else {
                    return Err(FormatError::Corrupt {
                        reason: "links.trace_id must be non-null FixedSizeBinary(16)",
                    });
                };
                let trace_id = <[u8; 16]>::try_from(tid_bytes.as_slice()).map_err(|_| {
                    FormatError::Corrupt {
                        reason: "links.trace_id width must be 16 bytes",
                    }
                })?;
                let FormatScalarValue::FixedSizeBinary(sid_bytes) = v_sid else {
                    return Err(FormatError::Corrupt {
                        reason: "links.span_id must be non-null FixedSizeBinary(8)",
                    });
                };
                let span_id = <[u8; 8]>::try_from(sid_bytes.as_slice()).map_err(|_| {
                    FormatError::Corrupt {
                        reason: "links.span_id width must be 8 bytes",
                    }
                })?;
                let attributes = match v_attrs {
                    FormatScalarValue::Utf8(s) => Some(s),
                    FormatScalarValue::Null(PhysicalType::Utf8) => None,
                    _ => {
                        return Err(FormatError::Corrupt {
                            reason: "links.attributes must be Utf8 or Null(Utf8)",
                        });
                    }
                };
                out.push(ColLinkItem {
                    trace_id,
                    span_id,
                    attributes,
                });
            }
            Ok(ColScalarValue::Links(out))
        }
        FormatScalarValue::List { item_type, values } => Ok(ColScalarValue::List {
            item_type: from_format_type(&item_type)?,
            values: values
                .into_iter()
                .map(from_format_scalar)
                .collect::<Result<Vec<_>, _>>()?,
        }),
        FormatScalarValue::Map(m)
            if matches!(m.key_type, PhysicalType::Utf8)
                && matches!(m.value_type, PhysicalType::Utf8)
                && m.value_nullable =>
        {
            let mut out = Vec::with_capacity(m.entries.len());
            for (k, v) in m.entries {
                let FormatScalarValue::Utf8(ks) = k else {
                    return Err(FormatError::SchemaMismatch {
                        reason: "Map<Utf8, Utf8, nullable> key is not Utf8",
                    });
                };
                let vs = match v {
                    FormatScalarValue::Utf8(s) => Some(s),
                    FormatScalarValue::Null(PhysicalType::Utf8) => None,
                    _ => {
                        return Err(FormatError::SchemaMismatch {
                            reason: "Map<Utf8, Utf8, nullable> value is not Utf8 or Null(Utf8)",
                        });
                    }
                };
                out.push((ks, vs));
            }
            Ok(ColScalarValue::MapUtf8(out))
        }
        FormatScalarValue::Int8(_)
        | FormatScalarValue::Int16(_)
        | FormatScalarValue::Int32(_)
        | FormatScalarValue::UInt8(_)
        | FormatScalarValue::UInt16(_)
        | FormatScalarValue::UInt32(_)
        | FormatScalarValue::UInt64(_)
        | FormatScalarValue::Float16(_)
        | FormatScalarValue::Float32(_)
        | FormatScalarValue::Decimal256 { .. }
        | FormatScalarValue::Date64(_)
        | FormatScalarValue::Time32 { .. }
        | FormatScalarValue::Time64 { .. }
        | FormatScalarValue::Timestamp { .. }
        | FormatScalarValue::Duration { .. }
        | FormatScalarValue::FixedSizeBinary(_)
        | FormatScalarValue::FixedSizeList { .. }
        | FormatScalarValue::Map(_)
        | FormatScalarValue::Struct { .. } => Err(FormatError::SchemaMismatch {
            reason: "ScalarValue type is not representable in cetra-column",
        }),
    }
}

fn to_format_utf8_ref(u: &Utf8Data) -> Result<Utf8Buffer, FormatError> {
    let s = std::str::from_utf8(u.bytes()).map_err(|_| FormatError::InvalidUtf8)?;
    Utf8Buffer::try_from_string(u.offsets().to_vec(), s.to_owned())
}

fn to_format_raw_utf8_ref(u: &Utf8Data) -> Result<RawUtf8Buffer, FormatError> {
    RawUtf8Buffer::try_new(u.offsets().to_vec(), u.bytes().to_vec())
}

fn to_format_raw_utf8_owned(u: Utf8Data) -> Result<RawUtf8Buffer, FormatError> {
    let (offsets, bytes) = u.into_parts();
    RawUtf8Buffer::try_new(offsets, bytes)
}

fn to_format_flat_owned(fc: FlatColumn) -> Result<DecodedFlatColumn, FormatError> {
    let (data, nulls) = fc.into_parts();
    let fmt_nulls = nulls.map(to_format_bitmap_owned).transpose()?;
    let fmt_data = match data {
        FlatData::Null(n) => DecodedFlat::Null(n),
        FlatData::Bool(bm) => DecodedFlat::Bool(to_format_bitmap_owned(bm)?),
        FlatData::I64(v) => DecodedFlat::Int64(v),
        FlatData::F64(v) => DecodedFlat::Float64(v),
        FlatData::Decimal128 {
            values,
            precision,
            scale,
        } => DecodedFlat::Decimal128 {
            values,
            precision,
            scale,
        },
        FlatData::TimestampNs { values, utc } => DecodedFlat::Timestamp {
            values,
            unit: TimeUnit::Nanosecond,
            tz: utc.then(|| "UTC".to_owned()),
        },
        FlatData::Date(v) => DecodedFlat::Date32(v),
        FlatData::Interval(v) => {
            DecodedFlat::Interval(v.into_iter().map(to_format_interval).collect())
        }
        FlatData::Utf8(u) => {
            let (offsets, bytes) = u.into_string_parts();
            DecodedFlat::Utf8(Utf8Buffer::try_from_string(offsets, bytes)?)
        }
        FlatData::Binary(b) => {
            let (offsets, bytes) = b.into_parts();
            DecodedFlat::Binary(BinaryBuffer::try_new(offsets, bytes)?)
        }
        FlatData::FixedBytes8(fb) => {
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(8, fb.into_bytes())?)
        }
        FlatData::FixedBytes16(fb) => {
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(16, fb.into_bytes())?)
        }
        FlatData::List {
            item_type,
            offsets,
            values,
        } => DecodedFlat::List(Box::new(DecodedList {
            item_type: to_format_type(&item_type),
            offsets,
            values: Box::new(to_format_column_owned(*values)?),
        })),
        FlatData::MapUtf8(m) => {
            let (offsets, keys, values, value_nulls) = m.into_parts();
            let fmt_keys = to_format_raw_utf8_owned(keys)?;
            let fmt_values = to_format_raw_utf8_owned(values)?;
            let fmt_val_nulls = value_nulls.map(to_format_bitmap_owned).transpose()?;
            DecodedFlat::MapUtf8(Box::new(MapUtf8Buffer::try_new(
                offsets,
                fmt_keys,
                fmt_values,
                fmt_val_nulls,
            )?))
        }
        FlatData::Events(e) => {
            let (offsets, times, names, attributes, attribute_nulls) = e.into_parts();
            let event_count = times.len();
            let fmt_names = to_format_raw_utf8_owned(names)?;
            let fmt_attrs = to_format_raw_utf8_owned(attributes)?;
            let fmt_attr_nulls = attribute_nulls.map(to_format_bitmap_owned).transpose()?;
            let fields = events_struct_fields();
            let item_type = PhysicalType::Struct(fields.clone());
            let struct_col = DecodedColumn::Flat(DecodedFlatColumn::try_new(
                DecodedFlat::Struct(Box::new(DecodedStruct {
                    fields,
                    columns: vec![
                        DecodedColumn::Flat(DecodedFlatColumn::try_new(
                            DecodedFlat::Timestamp {
                                values: times,
                                unit: TimeUnit::Nanosecond,
                                tz: Some("UTC".to_owned()),
                            },
                            None,
                        )?),
                        DecodedColumn::Flat(DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8Raw(fmt_names),
                            None,
                        )?),
                        DecodedColumn::Flat(DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8Raw(fmt_attrs),
                            fmt_attr_nulls,
                        )?),
                    ],
                    row_count: event_count,
                })),
                None,
            )?);
            DecodedFlat::List(Box::new(DecodedList {
                item_type,
                offsets,
                values: Box::new(struct_col),
            }))
        }
        FlatData::Links(l) => {
            let (offsets, trace_ids, span_ids, attributes, attribute_nulls) = l.into_parts();
            let link_count = attributes.len();
            let fmt_trace_ids = FixedBinaryBuffer::try_new(16, trace_ids)?;
            let fmt_span_ids = FixedBinaryBuffer::try_new(8, span_ids)?;
            let fmt_attrs = to_format_raw_utf8_owned(attributes)?;
            let fmt_attr_nulls = attribute_nulls.map(to_format_bitmap_owned).transpose()?;
            let fields = links_struct_fields();
            let item_type = PhysicalType::Struct(fields.clone());
            let struct_col = DecodedColumn::Flat(DecodedFlatColumn::try_new(
                DecodedFlat::Struct(Box::new(DecodedStruct {
                    fields,
                    columns: vec![
                        DecodedColumn::Flat(DecodedFlatColumn::try_new(
                            DecodedFlat::FixedSizeBinary(fmt_trace_ids),
                            None,
                        )?),
                        DecodedColumn::Flat(DecodedFlatColumn::try_new(
                            DecodedFlat::FixedSizeBinary(fmt_span_ids),
                            None,
                        )?),
                        DecodedColumn::Flat(DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8Raw(fmt_attrs),
                            fmt_attr_nulls,
                        )?),
                    ],
                    row_count: link_count,
                })),
                None,
            )?);
            DecodedFlat::List(Box::new(DecodedList {
                item_type,
                offsets,
                values: Box::new(struct_col),
            }))
        }
    };
    DecodedFlatColumn::try_new(fmt_data, fmt_nulls)
}

fn to_format_flat_ref(fc: &FlatColumn) -> Result<DecodedFlatColumn, FormatError> {
    let fmt_nulls = fc.nulls().map(to_format_bitmap).transpose()?;
    let fmt_data = match fc.data() {
        FlatData::Null(n) => DecodedFlat::Null(*n),
        FlatData::Bool(bm) => DecodedFlat::Bool(to_format_bitmap(bm)?),
        FlatData::I64(v) => DecodedFlat::Int64(v.clone()),
        FlatData::F64(v) => DecodedFlat::Float64(v.clone()),
        FlatData::Decimal128 {
            values,
            precision,
            scale,
        } => DecodedFlat::Decimal128 {
            values: values.clone(),
            precision: *precision,
            scale: *scale,
        },
        FlatData::TimestampNs { values, utc } => DecodedFlat::Timestamp {
            values: values.clone(),
            unit: TimeUnit::Nanosecond,
            tz: utc.then(|| "UTC".to_owned()),
        },
        FlatData::Date(v) => DecodedFlat::Date32(v.clone()),
        FlatData::Interval(v) => {
            DecodedFlat::Interval(v.iter().copied().map(to_format_interval).collect())
        }
        FlatData::Utf8(u) => DecodedFlat::Utf8(to_format_utf8_ref(u)?),
        FlatData::Binary(b) => DecodedFlat::Binary(BinaryBuffer::try_new(
            b.offsets().to_vec(),
            b.bytes().to_vec(),
        )?),
        FlatData::FixedBytes8(fb) => {
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(8, fb.as_bytes().to_vec())?)
        }
        FlatData::FixedBytes16(fb) => {
            DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(16, fb.as_bytes().to_vec())?)
        }
        FlatData::List {
            item_type,
            offsets,
            values,
        } => DecodedFlat::List(Box::new(DecodedList {
            item_type: to_format_type(item_type),
            offsets: offsets.clone(),
            values: Box::new(to_format_column_ref(values)?),
        })),
        FlatData::MapUtf8(m) => {
            let fmt_keys = to_format_raw_utf8_ref(m.keys())?;
            let fmt_values = to_format_raw_utf8_ref(m.values())?;
            let fmt_val_nulls = m.value_nulls().map(to_format_bitmap).transpose()?;
            DecodedFlat::MapUtf8(Box::new(MapUtf8Buffer::try_new(
                m.offsets().to_vec(),
                fmt_keys,
                fmt_values,
                fmt_val_nulls,
            )?))
        }
        FlatData::Events(e) => {
            let event_count = e.event_count();
            let fmt_names = to_format_raw_utf8_ref(e.names())?;
            let fmt_attrs = to_format_raw_utf8_ref(e.attributes())?;
            let fmt_attr_nulls = e.attribute_nulls().map(to_format_bitmap).transpose()?;
            let fields = events_struct_fields();
            let item_type = PhysicalType::Struct(fields.clone());
            let struct_col = DecodedColumn::Flat(DecodedFlatColumn::try_new(
                DecodedFlat::Struct(Box::new(DecodedStruct {
                    fields,
                    columns: vec![
                        DecodedColumn::Flat(DecodedFlatColumn::try_new(
                            DecodedFlat::Timestamp {
                                values: e.times().to_vec(),
                                unit: TimeUnit::Nanosecond,
                                tz: Some("UTC".to_owned()),
                            },
                            None,
                        )?),
                        DecodedColumn::Flat(DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8Raw(fmt_names),
                            None,
                        )?),
                        DecodedColumn::Flat(DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8Raw(fmt_attrs),
                            fmt_attr_nulls,
                        )?),
                    ],
                    row_count: event_count,
                })),
                None,
            )?);
            DecodedFlat::List(Box::new(DecodedList {
                item_type,
                offsets: e.offsets().to_vec(),
                values: Box::new(struct_col),
            }))
        }
        FlatData::Links(l) => {
            let link_count = l.link_count();
            let fmt_trace_ids =
                FixedBinaryBuffer::try_new(16, l.trace_ids().as_flattened().to_vec())?;
            let fmt_span_ids = FixedBinaryBuffer::try_new(8, l.span_ids().as_flattened().to_vec())?;
            let fmt_attrs = to_format_raw_utf8_ref(l.attributes())?;
            let fmt_attr_nulls = l.attribute_nulls().map(to_format_bitmap).transpose()?;
            let fields = links_struct_fields();
            let item_type = PhysicalType::Struct(fields.clone());
            let struct_col = DecodedColumn::Flat(DecodedFlatColumn::try_new(
                DecodedFlat::Struct(Box::new(DecodedStruct {
                    fields,
                    columns: vec![
                        DecodedColumn::Flat(DecodedFlatColumn::try_new(
                            DecodedFlat::FixedSizeBinary(fmt_trace_ids),
                            None,
                        )?),
                        DecodedColumn::Flat(DecodedFlatColumn::try_new(
                            DecodedFlat::FixedSizeBinary(fmt_span_ids),
                            None,
                        )?),
                        DecodedColumn::Flat(DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8Raw(fmt_attrs),
                            fmt_attr_nulls,
                        )?),
                    ],
                    row_count: link_count,
                })),
                None,
            )?);
            DecodedFlat::List(Box::new(DecodedList {
                item_type,
                offsets: l.offsets().to_vec(),
                values: Box::new(struct_col),
            }))
        }
    };
    DecodedFlatColumn::try_new(fmt_data, fmt_nulls)
}

fn to_format_column_owned(col: Column) -> Result<DecodedColumn, FormatError> {
    match col {
        Column::Flat(fc) => Ok(DecodedColumn::Flat(to_format_flat_owned(fc)?)),
        Column::Const { value, len } => DecodedColumn::try_new_const(to_format_scalar(value), len),
        Column::Dict(d) => {
            let (values, codes, nulls) = d.into_parts();
            let fmt_values = match Arc::try_unwrap(values) {
                Ok(fc) => Arc::new(to_format_flat_owned(fc)?),
                Err(shared) => Arc::new(to_format_flat_ref(&shared)?),
            };
            let fmt_nulls = nulls.map(to_format_bitmap_owned).transpose()?;
            Ok(DecodedColumn::Dict(DecodedDictColumn::try_new(
                fmt_values, codes, fmt_nulls,
            )?))
        }
        Column::Rle(r) => {
            let (values, run_ends) = r.into_parts();
            let fmt_values = match Arc::try_unwrap(values) {
                Ok(fc) => Arc::new(to_format_flat_owned(fc)?),
                Err(shared) => Arc::new(to_format_flat_ref(&shared)?),
            };
            Ok(DecodedColumn::Rle(DecodedRleColumn::try_new(
                fmt_values, run_ends,
            )?))
        }
    }
}

fn to_format_column_ref(col: &Column) -> Result<DecodedColumn, FormatError> {
    match col {
        Column::Flat(fc) => Ok(DecodedColumn::Flat(to_format_flat_ref(fc)?)),
        Column::Const { value, len } => {
            DecodedColumn::try_new_const(to_format_scalar(value.clone()), *len)
        }
        Column::Dict(d) => {
            let fmt_values = Arc::new(to_format_flat_ref(d.values())?);
            let fmt_nulls = d.nulls().map(to_format_bitmap).transpose()?;
            Ok(DecodedColumn::Dict(DecodedDictColumn::try_new(
                fmt_values,
                d.codes().to_vec(),
                fmt_nulls,
            )?))
        }
        Column::Rle(r) => {
            let fmt_values = Arc::new(to_format_flat_ref(r.values())?);
            Ok(DecodedColumn::Rle(DecodedRleColumn::try_new(
                fmt_values,
                r.run_ends().to_vec(),
            )?))
        }
    }
}

/// Converts a `&cetra_column::Batch` to a `cetra_format::DecodedBatch` (test helper).
#[cfg(test)]
pub(crate) fn to_format_batch(batch: &Batch) -> Result<DecodedBatch, FormatError> {
    let fmt_schema = Arc::new(to_format_schema(batch.schema())?);
    let mut fmt_cols = Vec::with_capacity(batch.columns().len());
    for col in batch.columns() {
        fmt_cols.push(Arc::new(to_format_column_ref(col)?));
    }
    let fmt_sel = match batch.selection() {
        ColSelection::All => FormatSelection::All,
        ColSelection::Mask(bm) => FormatSelection::Mask(to_format_bitmap(bm)?),
        ColSelection::Indices(idx) => FormatSelection::Indices(idx.clone()),
    };
    DecodedBatch::try_new_shared(fmt_schema, fmt_cols, batch.raw_len(), fmt_sel)
}

/// Moves a `cetra_column::Batch` into a `cetra_format::DecodedBatch`, moving column buffers
/// zero-copy when `Arc::strong_count == 1` and falling back to cloning only for shared `Arc`s.
pub(crate) fn to_format_batch_owned(batch: Batch) -> Result<DecodedBatch, FormatError> {
    let (schema, columns, raw_len, selection) = batch.into_parts();
    let fmt_schema = Arc::new(to_format_schema(&schema)?);
    let mut fmt_cols = Vec::with_capacity(columns.len());
    for col_arc in columns {
        let fmt_col = match Arc::try_unwrap(col_arc) {
            Ok(col) => to_format_column_owned(col)?,
            Err(shared) => to_format_column_ref(&shared)?,
        };
        fmt_cols.push(Arc::new(fmt_col));
    }
    let fmt_sel = match selection {
        ColSelection::All => FormatSelection::All,
        ColSelection::Mask(bm) => FormatSelection::Mask(to_format_bitmap_owned(bm)?),
        ColSelection::Indices(idx) => FormatSelection::Indices(idx),
    };
    DecodedBatch::try_new_shared(fmt_schema, fmt_cols, raw_len, fmt_sel)
}

fn into_flat_child(col: DecodedColumn) -> Result<DecodedFlatColumn, FormatError> {
    match col {
        DecodedColumn::Flat(fc) => Ok(fc),
        other => other.materialize(),
    }
}

fn utf8_from_format_flat_data(data: DecodedFlat) -> Result<Utf8Data, FormatError> {
    match data {
        DecodedFlat::Utf8Raw(raw) => {
            let (off, bytes) = raw.into_parts();
            Utf8Data::try_new(off, bytes).map_err(column_err_to_format)
        }
        DecodedFlat::Utf8(u) => {
            let (off, bytes) = u.into_string_parts();
            Utf8Data::try_from_string(off, bytes).map_err(column_err_to_format)
        }
        _ => Err(FormatError::Corrupt {
            reason: "expected Utf8 child column in events/links struct",
        }),
    }
}

fn unwrap_struct_list_children(
    values: DecodedColumn,
    expected_events: bool,
) -> Result<Option<[DecodedColumn; 3]>, FormatError> {
    let flat_struct = match values {
        DecodedColumn::Flat(sf) => sf,
        DecodedColumn::Const { value, len } => {
            if value.is_null() {
                if len > 0 {
                    return Err(FormatError::Corrupt {
                        reason: "events/links struct elements cannot be null",
                    });
                }
                return Ok(None);
            }
            if len == 0 {
                return Ok(None);
            }
            DecodedColumn::Const { value, len }.materialize()?
        }
        other => other.materialize()?,
    };
    if flat_struct.has_nulls() {
        return Err(FormatError::Corrupt {
            reason: "events/links struct elements cannot be null",
        });
    }
    let (data, _) = flat_struct.into_parts();
    let DecodedFlat::Struct(s) = data else {
        return Err(FormatError::Corrupt {
            reason: "expected DecodedFlat::Struct in events/links list",
        });
    };
    let DecodedStruct {
        fields,
        columns,
        row_count,
    } = *s;
    let shape_ok = if expected_events {
        is_events_struct_fields(&fields)
    } else {
        is_links_struct_fields(&fields)
    };
    if !shape_ok || columns.len() != 3 {
        return Err(FormatError::Corrupt {
            reason: "events/links struct shape mismatch",
        });
    }
    if row_count == 0 {
        return Ok(None);
    }
    let mut iter = columns.into_iter();
    let (Some(c0), Some(c1), Some(c2)) = (iter.next(), iter.next(), iter.next()) else {
        return Err(FormatError::Corrupt {
            reason: "events/links struct arity mismatch",
        });
    };
    Ok(Some([c0, c1, c2]))
}

fn from_format_flat(fc: DecodedFlatColumn) -> Result<FlatColumn, FormatError> {
    let (data, nulls) = fc.into_parts();
    let col_nulls = nulls.map(from_format_bitmap).transpose()?;
    let col_data = match data {
        DecodedFlat::Null(n) => FlatData::Null(n),
        DecodedFlat::Bool(bm) => FlatData::Bool(from_format_bitmap(bm)?),
        DecodedFlat::Int64(v) => FlatData::I64(v),
        DecodedFlat::Float64(v) => FlatData::F64(v),
        DecodedFlat::Decimal128 {
            values,
            precision,
            scale,
        } => FlatData::Decimal128 {
            values,
            precision,
            scale,
        },
        DecodedFlat::Timestamp {
            values,
            unit: TimeUnit::Nanosecond,
            tz,
        } => match tz.as_deref() {
            None => FlatData::TimestampNs { values, utc: false },
            Some("UTC") => FlatData::TimestampNs { values, utc: true },
            Some(_) => {
                return Err(FormatError::SchemaMismatch {
                    reason: "unsupported Timestamp timezone for cetra-column",
                });
            }
        },
        DecodedFlat::Date32(v) => FlatData::Date(v),
        DecodedFlat::Interval(v) => {
            FlatData::Interval(v.into_iter().map(from_format_interval).collect())
        }
        DecodedFlat::Utf8Raw(raw) => {
            let (offsets, bytes) = raw.into_parts();
            FlatData::Utf8(Utf8Data::try_new(offsets, bytes).map_err(column_err_to_format)?)
        }
        DecodedFlat::Utf8(u) => {
            let (offsets, bytes) = u.into_string_parts();
            FlatData::Utf8(Utf8Data::try_from_string(offsets, bytes).map_err(column_err_to_format)?)
        }
        DecodedFlat::Binary(b) => {
            let (offsets, bytes) = b.into_parts();
            FlatData::Binary(BinaryData::try_new(offsets, bytes).map_err(column_err_to_format)?)
        }
        DecodedFlat::FixedSizeBinary(fb) => match fb.width() {
            8 => FlatData::FixedBytes8(
                FixedBytes::<8>::try_from_bytes(fb.into_bytes()).map_err(column_err_to_format)?,
            ),
            16 => FlatData::FixedBytes16(
                FixedBytes::<16>::try_from_bytes(fb.into_bytes()).map_err(column_err_to_format)?,
            ),
            _ => {
                return Err(FormatError::SchemaMismatch {
                    reason: "unsupported FixedSizeBinary width for cetra-column",
                });
            }
        },
        DecodedFlat::List(list) if matches!(&list.item_type, PhysicalType::Struct(fields) if is_events_struct_fields(fields)) =>
        {
            let DecodedList {
                offsets, values, ..
            } = *list;
            let Some([c0, c1, c2]) = unwrap_struct_list_children(*values, true)? else {
                return FlatColumn::try_new(
                    FlatData::Events(Box::new(
                        EventsData::try_new(
                            offsets,
                            Vec::new(),
                            Utf8Data::empty(),
                            Utf8Data::empty(),
                            None,
                        )
                        .map_err(column_err_to_format)?,
                    )),
                    col_nulls,
                )
                .map_err(column_err_to_format);
            };
            let c0_flat = into_flat_child(c0)?;
            if c0_flat.has_nulls() {
                return Err(FormatError::Corrupt {
                    reason: "events.time cannot contain nulls",
                });
            }
            let (c0_data, _) = c0_flat.into_parts();
            let DecodedFlat::Timestamp {
                values: times,
                unit: TimeUnit::Nanosecond,
                tz: Some(tz),
            } = c0_data
            else {
                return Err(FormatError::Corrupt {
                    reason: "events.time must be UTC nanosecond Timestamp",
                });
            };
            if tz != "UTC" {
                return Err(FormatError::Corrupt {
                    reason: "events.time timezone must be UTC",
                });
            }
            let c1_flat = into_flat_child(c1)?;
            if c1_flat.has_nulls() {
                return Err(FormatError::Corrupt {
                    reason: "events.name cannot contain nulls",
                });
            }
            let (c1_data, _) = c1_flat.into_parts();
            let col_names = utf8_from_format_flat_data(c1_data)?;

            let c2_flat = into_flat_child(c2)?;
            let (c2_data, c2_nulls) = c2_flat.into_parts();
            let col_attrs = utf8_from_format_flat_data(c2_data)?;
            let col_attr_nulls = c2_nulls.map(from_format_bitmap).transpose()?;
            FlatData::Events(Box::new(
                EventsData::try_new(offsets, times, col_names, col_attrs, col_attr_nulls)
                    .map_err(column_err_to_format)?,
            ))
        }
        DecodedFlat::List(list) if matches!(&list.item_type, PhysicalType::Struct(fields) if is_links_struct_fields(fields)) =>
        {
            let DecodedList {
                offsets, values, ..
            } = *list;
            let Some([c0, c1, c2]) = unwrap_struct_list_children(*values, false)? else {
                return FlatColumn::try_new(
                    FlatData::Links(Box::new(
                        LinksData::try_new(
                            offsets,
                            FixedBytes::new(),
                            FixedBytes::new(),
                            Utf8Data::empty(),
                            None,
                        )
                        .map_err(column_err_to_format)?,
                    )),
                    col_nulls,
                )
                .map_err(column_err_to_format);
            };
            let c0_flat = into_flat_child(c0)?;
            if c0_flat.has_nulls() {
                return Err(FormatError::Corrupt {
                    reason: "links.trace_id cannot contain nulls",
                });
            }
            let (c0_data, _) = c0_flat.into_parts();
            let DecodedFlat::FixedSizeBinary(fb_tid) = c0_data else {
                return Err(FormatError::Corrupt {
                    reason: "links.trace_id must be FixedSizeBinary(16)",
                });
            };
            if fb_tid.width() != 16 {
                return Err(FormatError::Corrupt {
                    reason: "links.trace_id width must be 16",
                });
            }
            let col_trace_ids = FixedBytes::<16>::try_from_bytes(fb_tid.into_bytes())
                .map_err(column_err_to_format)?;

            let c1_flat = into_flat_child(c1)?;
            if c1_flat.has_nulls() {
                return Err(FormatError::Corrupt {
                    reason: "links.span_id cannot contain nulls",
                });
            }
            let (c1_data, _) = c1_flat.into_parts();
            let DecodedFlat::FixedSizeBinary(fb_sid) = c1_data else {
                return Err(FormatError::Corrupt {
                    reason: "links.span_id must be FixedSizeBinary(8)",
                });
            };
            if fb_sid.width() != 8 {
                return Err(FormatError::Corrupt {
                    reason: "links.span_id width must be 8",
                });
            }
            let col_span_ids = FixedBytes::<8>::try_from_bytes(fb_sid.into_bytes())
                .map_err(column_err_to_format)?;

            let c2_flat = into_flat_child(c2)?;
            let (c2_data, c2_nulls) = c2_flat.into_parts();
            let col_attrs = utf8_from_format_flat_data(c2_data)?;
            let col_attr_nulls = c2_nulls.map(from_format_bitmap).transpose()?;
            FlatData::Links(Box::new(
                LinksData::try_new(
                    offsets,
                    col_trace_ids,
                    col_span_ids,
                    col_attrs,
                    col_attr_nulls,
                )
                .map_err(column_err_to_format)?,
            ))
        }
        DecodedFlat::List(list) => {
            let DecodedList {
                item_type,
                offsets,
                values,
            } = *list;
            FlatData::List {
                item_type: from_format_type(&item_type)?,
                offsets,
                values: Box::new(from_format_column(*values, None)?),
            }
        }
        DecodedFlat::Int8(_)
        | DecodedFlat::Int16(_)
        | DecodedFlat::Int32(_)
        | DecodedFlat::UInt8(_)
        | DecodedFlat::UInt16(_)
        | DecodedFlat::UInt32(_)
        | DecodedFlat::UInt64(_)
        | DecodedFlat::Float16(_)
        | DecodedFlat::Float32(_)
        | DecodedFlat::Decimal256 { .. }
        | DecodedFlat::Date64(_)
        | DecodedFlat::Time32 { .. }
        | DecodedFlat::Time64 { .. }
        | DecodedFlat::Timestamp { .. }
        | DecodedFlat::Duration { .. }
        | DecodedFlat::FixedSizeList { .. }
        | DecodedFlat::Map(_)
        | DecodedFlat::Struct(_) => {
            return Err(FormatError::SchemaMismatch {
                reason: "DecodedFlat type is not representable in cetra-column",
            });
        }
        DecodedFlat::MapUtf8(m) => {
            let (offsets, keys, values, value_nulls) = m.into_parts();
            let (k_off, k_bytes) = keys.into_parts();
            let (v_off, v_bytes) = values.into_parts();
            let col_keys = Utf8Data::try_new(k_off, k_bytes).map_err(column_err_to_format)?;
            let col_vals = Utf8Data::try_new(v_off, v_bytes).map_err(column_err_to_format)?;
            let col_val_nulls = value_nulls.map(from_format_bitmap).transpose()?;
            FlatData::MapUtf8(Box::new(
                MapData::try_new(offsets, col_keys, col_vals, col_val_nulls)
                    .map_err(column_err_to_format)?,
            ))
        }
    };
    FlatColumn::try_new(col_data, col_nulls).map_err(column_err_to_format)
}

/// Per-scan cache of converted `cetra-column` dictionary value tables, keyed by the source
/// `Arc<DecodedFlatColumn>` pointer address. Retaining the source `Arc` guarantees the
/// address cannot be reused while cached (no ABA).
#[derive(Default)]
pub(crate) struct FormatDictCache {
    entries: Vec<(usize, Arc<DecodedFlatColumn>, Arc<FlatColumn>)>,
}

impl FormatDictCache {
    pub(crate) fn get_or_convert(
        &mut self,
        values: Arc<DecodedFlatColumn>,
    ) -> Result<Arc<FlatColumn>, FormatError> {
        if Arc::strong_count(&values) == 1 {
            let owned = match Arc::try_unwrap(values) {
                Ok(fc) => fc,
                Err(shared) => shared.as_ref().clone(),
            };
            return Ok(Arc::new(from_format_flat(owned)?));
        }
        let key = Arc::as_ptr(&values) as usize;
        if let Some((_, _, converted)) = self.entries.iter().find(|(k, _, _)| *k == key) {
            return Ok(Arc::clone(converted));
        }
        let col_values = Arc::new(from_format_flat(values.as_ref().clone())?);
        if self.entries.len() >= 256 {
            self.entries.clear();
        }
        self.entries.push((key, values, Arc::clone(&col_values)));
        Ok(col_values)
    }
}

fn from_format_column(
    col: DecodedColumn,
    dict_cache: Option<&mut FormatDictCache>,
) -> Result<Column, FormatError> {
    match col {
        DecodedColumn::Flat(fc) => Ok(Column::Flat(from_format_flat(fc)?)),
        DecodedColumn::Const { value, len } => {
            Column::try_new_const(from_format_scalar(value)?, len).map_err(column_err_to_format)
        }
        DecodedColumn::Dict(d) => {
            let (values, codes, nulls) = d.into_parts();
            let col_values = match dict_cache {
                Some(cache) => cache.get_or_convert(values)?,
                None => {
                    let owned_values = match Arc::try_unwrap(values) {
                        Ok(fc) => fc,
                        Err(shared) => shared.as_ref().clone(),
                    };
                    Arc::new(from_format_flat(owned_values)?)
                }
            };
            let col_nulls = nulls.map(from_format_bitmap).transpose()?;
            Ok(Column::Dict(
                DictColumn::try_new_shared(col_values, codes, col_nulls)
                    .map_err(column_err_to_format)?,
            ))
        }
        DecodedColumn::Rle(r) => {
            let (values, run_ends) = r.into_parts();
            let owned_values = match Arc::try_unwrap(values) {
                Ok(fc) => fc,
                Err(shared) => shared.as_ref().clone(),
            };
            let col_values = Arc::new(from_format_flat(owned_values)?);
            Ok(Column::Rle(
                RleColumn::try_new_shared(col_values, run_ends).map_err(column_err_to_format)?,
            ))
        }
    }
}

/// Converts a `cetra_format::DecodedBatch` into a `cetra_column::Batch` using a pre-built
/// `col_schema` (avoiding per-batch `from_format_schema`) and optional dictionary cache.
pub(crate) fn from_format_batch_with_schema(
    batch: DecodedBatch,
    col_schema: Arc<Schema>,
    mut dict_cache: Option<&mut FormatDictCache>,
) -> Result<Batch, FormatError> {
    let (_schema, columns, raw_len, selection) = batch.into_parts();
    let mut col_cols = Vec::with_capacity(columns.len());
    for col_arc in columns {
        let owned = match Arc::try_unwrap(col_arc) {
            Ok(c) => c,
            Err(shared) => shared.as_ref().clone(),
        };
        col_cols.push(Arc::new(from_format_column(
            owned,
            dict_cache.as_deref_mut(),
        )?));
    }
    let col_sel = match selection {
        FormatSelection::All => ColSelection::All,
        FormatSelection::Mask(bm) => ColSelection::Mask(from_format_bitmap(bm)?),
        FormatSelection::Indices(idx) => ColSelection::Indices(idx),
    };
    Batch::try_new_shared(col_schema, col_cols, raw_len, col_sel).map_err(column_err_to_format)
}

/// Converts a `cetra_format::DecodedBatch` into a `cetra_column::Batch`, moving buffers
/// zero-copy (and performing single-pass UTF-8 validation on `Utf8Raw`).
pub(crate) fn from_format_batch(batch: DecodedBatch) -> Result<Batch, FormatError> {
    let col_schema = Arc::new(from_format_schema(batch.schema())?);
    from_format_batch_with_schema(batch, col_schema, None)
}

/// Owned (`'static`) adapter so `Arc<dyn CancelFlag>` can move into parallel worker pools.
pub(crate) struct CancelTokenAdapter(pub(crate) CancelToken);

impl CancelFlag for CancelTokenAdapter {
    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
}

/// Mutable reservation adapter bridging `cetra_column::Reservation` to `cetra_format::MemoryBudget`.
pub(crate) struct ReservationAdapter<'a>(pub(crate) &'a mut Reservation);

impl MemoryBudget for ReservationAdapter<'_> {
    fn try_grow(&mut self, delta: usize) -> Result<(), FormatError> {
        self.0.try_grow(delta).map_err(column_err_to_format)
    }

    fn shrink(&mut self, delta: usize) {
        self.0.shrink(delta);
    }

    fn size(&self) -> usize {
        self.0.size()
    }
}

#[cfg(test)]
mod tests {
    use cetra_column::GlobalPool;

    use super::*;

    #[test]
    fn zero_copy_from_format_batch_preserves_buffer_pointers() {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("i64_col", PhysicalType::Int64, true),
            FormatField::new("f64_col", PhysicalType::Float64, false),
            FormatField::new("fb8_col", PhysicalType::FixedSizeBinary(8), false),
            FormatField::new("fb16_col", PhysicalType::FixedSizeBinary(16), false),
            FormatField::new("bin_col", PhysicalType::Binary, false),
            FormatField::new("utf8_raw_col", PhysicalType::Utf8, false),
            FormatField::new("map_col", PhysicalType::map_utf8(), false),
            FormatField::new(
                "events_col",
                PhysicalType::List(Box::new(events_struct_type())),
                false,
            ),
            FormatField::new(
                "links_col",
                PhysicalType::List(Box::new(links_struct_type())),
                false,
            ),
            FormatField::new("bool_col", PhysicalType::Bool, false),
            FormatField::new(
                "ts_col",
                PhysicalType::Timestamp {
                    unit: TimeUnit::Nanosecond,
                    tz: Some("UTC".to_owned()),
                },
                false,
            ),
        ])
        .unwrap();

        let i64_vec = vec![10i64, 20];
        let i64_ptr = i64_vec.as_ptr();
        let i64_nulls = FormatBitmap::from_bools(&[true, false]);
        let i64_nulls_ptr = i64_nulls.words().as_ptr();

        let f64_vec = vec![1.25f64, 2.5];
        let f64_ptr = f64_vec.as_ptr();

        let fb8_bytes = vec![1u8; 16];
        let fb8_ptr = fb8_bytes.as_ptr();

        let fb16_bytes = vec![2u8; 32];
        let fb16_ptr = fb16_bytes.as_ptr();

        let bin_buf = BinaryBuffer::try_from_slices([b"ab".as_slice(), b"cde".as_slice()]).unwrap();
        let bin_ptr = bin_buf.bytes().as_ptr();

        let raw_buf = RawUtf8Buffer::try_from_slices(["hello", "world"]).unwrap();
        let raw_ptr = raw_buf.bytes().as_ptr();

        let map_keys = RawUtf8Buffer::try_from_slices(["k1"]).unwrap();
        let map_keys_ptr = map_keys.bytes().as_ptr();
        let map_vals = RawUtf8Buffer::try_from_slices(["v1"]).unwrap();
        let map_buf = MapUtf8Buffer::try_new(vec![0, 1, 1], map_keys, map_vals, None).unwrap();

        let ev_offsets = vec![0u32, 1, 1];
        let ev_offsets_ptr = ev_offsets.as_ptr();
        let ev_times = vec![123i64];
        let ev_times_ptr = ev_times.as_ptr();
        let ev_names = RawUtf8Buffer::try_from_slices(["ev1"]).unwrap();
        let ev_names_ptr = ev_names.bytes().as_ptr();
        let ev_attrs = RawUtf8Buffer::try_from_slices(["{}"]).unwrap();
        let ev_struct_col = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Struct(Box::new(DecodedStruct {
                    fields: events_struct_fields(),
                    columns: vec![
                        DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Timestamp {
                                    values: ev_times,
                                    unit: TimeUnit::Nanosecond,
                                    tz: Some("UTC".to_owned()),
                                },
                                None,
                            )
                            .unwrap(),
                        ),
                        DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(ev_names), None)
                                .unwrap(),
                        ),
                        DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(ev_attrs), None)
                                .unwrap(),
                        ),
                    ],
                    row_count: 1,
                })),
                None,
            )
            .unwrap(),
        );

        let lk_offsets = vec![0u32, 1, 1];
        let lk_offsets_ptr = lk_offsets.as_ptr();
        let lk_trace = FixedBinaryBuffer::try_new(16, vec![7u8; 16]).unwrap();
        let lk_trace_ptr = lk_trace.bytes().as_ptr();
        let lk_span = FixedBinaryBuffer::try_new(8, vec![8u8; 8]).unwrap();
        let lk_span_ptr = lk_span.bytes().as_ptr();
        let lk_attrs = RawUtf8Buffer::try_from_slices(["{}"]).unwrap();
        let lk_struct_col = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Struct(Box::new(DecodedStruct {
                    fields: links_struct_fields(),
                    columns: vec![
                        DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::FixedSizeBinary(lk_trace),
                                None,
                            )
                            .unwrap(),
                        ),
                        DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(DecodedFlat::FixedSizeBinary(lk_span), None)
                                .unwrap(),
                        ),
                        DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(lk_attrs), None)
                                .unwrap(),
                        ),
                    ],
                    row_count: 1,
                })),
                None,
            )
            .unwrap(),
        );

        let bool_bm = FormatBitmap::from_bools(&[true, false]);
        let bool_ptr = bool_bm.words().as_ptr();

        let ts_vec = vec![1_000i64, 2_000];
        let ts_ptr = ts_vec.as_ptr();

        let sel_bm = FormatBitmap::from_bools(&[true, true]);
        let sel_ptr = sel_bm.words().as_ptr();

        let batch = DecodedBatch::try_new(
            schema,
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(i64_vec), Some(i64_nulls))
                        .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Float64(f64_vec), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::FixedSizeBinary(
                            FixedBinaryBuffer::try_new(8, fb8_bytes).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::FixedSizeBinary(
                            FixedBinaryBuffer::try_new(16, fb16_bytes).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Binary(bin_buf), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Utf8Raw(raw_buf), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::MapUtf8(Box::new(map_buf)), None)
                        .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::List(Box::new(DecodedList {
                            item_type: events_struct_type(),
                            offsets: ev_offsets,
                            values: Box::new(ev_struct_col),
                        })),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::List(Box::new(DecodedList {
                            item_type: links_struct_type(),
                            offsets: lk_offsets,
                            values: Box::new(lk_struct_col),
                        })),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Bool(bool_bm), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Timestamp {
                            values: ts_vec,
                            unit: TimeUnit::Nanosecond,
                            tz: Some("UTC".to_owned()),
                        },
                        None,
                    )
                    .unwrap(),
                ),
            ],
            2,
            FormatSelection::Mask(sel_bm),
        )
        .unwrap();

        let col_batch = from_format_batch(batch).unwrap();

        let Column::Flat(c0) = col_batch.column(0).unwrap() else {
            panic!("expected Flat");
        };
        let FlatData::I64(c0_vec) = c0.data() else {
            panic!("expected I64");
        };
        assert_eq!(c0_vec.as_ptr(), i64_ptr);
        assert_eq!(c0.nulls().unwrap().words().as_ptr(), i64_nulls_ptr);

        let Column::Flat(c1) = col_batch.column(1).unwrap() else {
            panic!("expected Flat");
        };
        let FlatData::F64(c1_vec) = c1.data() else {
            panic!("expected F64");
        };
        assert_eq!(c1_vec.as_ptr(), f64_ptr);

        let Column::Flat(c2) = col_batch.column(2).unwrap() else {
            panic!("expected Flat");
        };
        let FlatData::FixedBytes8(c2_fb) = c2.data() else {
            panic!("expected FixedBytes8");
        };
        assert_eq!(c2_fb.as_bytes().as_ptr(), fb8_ptr);

        let Column::Flat(c3) = col_batch.column(3).unwrap() else {
            panic!("expected Flat");
        };
        let FlatData::FixedBytes16(c3_fb) = c3.data() else {
            panic!("expected FixedBytes16");
        };
        assert_eq!(c3_fb.as_bytes().as_ptr(), fb16_ptr);

        let Column::Flat(c4) = col_batch.column(4).unwrap() else {
            panic!("expected Flat");
        };
        let FlatData::Binary(c4_bin) = c4.data() else {
            panic!("expected Binary");
        };
        assert_eq!(c4_bin.bytes().as_ptr(), bin_ptr);

        let Column::Flat(c5) = col_batch.column(5).unwrap() else {
            panic!("expected Flat");
        };
        let FlatData::Utf8(c5_utf8) = c5.data() else {
            panic!("expected Utf8");
        };
        assert_eq!(c5_utf8.bytes().as_ptr(), raw_ptr);

        let Column::Flat(c6) = col_batch.column(6).unwrap() else {
            panic!("expected Flat");
        };
        let FlatData::MapUtf8(c6_map) = c6.data() else {
            panic!("expected MapUtf8");
        };
        assert_eq!(c6_map.keys().bytes().as_ptr(), map_keys_ptr);

        let Column::Flat(c7) = col_batch.column(7).unwrap() else {
            panic!("expected Flat");
        };
        let FlatData::Events(c7_ev) = c7.data() else {
            panic!("expected Events");
        };
        assert_eq!(c7_ev.offsets().as_ptr(), ev_offsets_ptr);
        assert_eq!(c7_ev.times().as_ptr(), ev_times_ptr);
        assert_eq!(c7_ev.names().bytes().as_ptr(), ev_names_ptr);

        let Column::Flat(c8) = col_batch.column(8).unwrap() else {
            panic!("expected Flat");
        };
        let FlatData::Links(c8_lk) = c8.data() else {
            panic!("expected Links");
        };
        assert_eq!(c8_lk.offsets().as_ptr(), lk_offsets_ptr);
        assert_eq!(c8_lk.trace_ids().as_flattened().as_ptr(), lk_trace_ptr);
        assert_eq!(c8_lk.span_ids().as_flattened().as_ptr(), lk_span_ptr);

        let Column::Flat(c9) = col_batch.column(9).unwrap() else {
            panic!("expected Flat");
        };
        let FlatData::Bool(c9_bm) = c9.data() else {
            panic!("expected Bool");
        };
        assert_eq!(c9_bm.words().as_ptr(), bool_ptr);

        let Column::Flat(c10) = col_batch.column(10).unwrap() else {
            panic!("expected Flat");
        };
        let FlatData::TimestampNs {
            values: c10_vec,
            utc: true,
        } = c10.data()
        else {
            panic!("expected TimestampNs UTC");
        };
        assert_eq!(c10_vec.as_ptr(), ts_ptr);

        let ColSelection::Mask(col_sel_bm) = col_batch.selection() else {
            panic!("expected Mask");
        };
        assert_eq!(col_sel_bm.words().as_ptr(), sel_ptr);

        // Verify fallible conversion rejects Arrow scalar types not representable in cetra-column.
        for bad_pt in [
            PhysicalType::Int8,
            PhysicalType::Float16,
            PhysicalType::FixedSizeBinary(20),
            PhysicalType::Timestamp {
                unit: TimeUnit::Microsecond,
                tz: None,
            },
            PhysicalType::Timestamp {
                unit: TimeUnit::Nanosecond,
                tz: Some("America/New_York".to_owned()),
            },
        ] {
            let bad_schema =
                FormatSchema::try_new_arc(vec![FormatField::new("x", bad_pt.clone(), true)])
                    .unwrap();
            assert!(matches!(
                from_format_schema(&bad_schema),
                Err(FormatError::SchemaMismatch { .. })
            ));
            let bad_col = DecodedColumn::try_all_nulls(&bad_pt, 1).unwrap();
            let bad_batch = DecodedBatch::try_new_all(bad_schema, vec![bad_col], 1).unwrap();
            assert!(matches!(
                from_format_batch(bad_batch),
                Err(FormatError::SchemaMismatch { .. })
            ));
            assert!(matches!(
                from_format_scalar(FormatScalarValue::Null(bad_pt)),
                Err(FormatError::SchemaMismatch { .. })
            ));
        }
    }

    #[test]
    fn to_format_batch_owned_handles_shared_arc_fallback() {
        let schema = Schema::try_new_arc(vec![Field::new("x", DataType::I64, false)]).unwrap();
        let vals = vec![1i64, 2, 3];
        let vals_ptr = vals.as_ptr();
        let batch = Batch::try_new_all(
            Arc::clone(&schema),
            vec![Column::Flat(
                FlatColumn::try_new(FlatData::I64(vals), None).unwrap(),
            )],
            3,
        )
        .unwrap();

        // Shared Arc (strong_count == 2) falls back safely without losing data
        let cloned = batch.clone();
        let fmt_shared = to_format_batch_owned(cloned).unwrap();
        let DecodedColumn::Flat(fc_shared) = fmt_shared.column(0).unwrap() else {
            panic!("expected Flat");
        };
        let DecodedFlat::Int64(shared_vec) = fc_shared.data() else {
            panic!("expected Int64");
        };
        assert_eq!(shared_vec, &[1, 2, 3]);
        assert_ne!(shared_vec.as_ptr(), vals_ptr);

        // Unique Arc (strong_count == 1) moves buffer zero-copy
        let fmt_owned = to_format_batch_owned(batch).unwrap();
        let DecodedColumn::Flat(fc_owned) = fmt_owned.column(0).unwrap() else {
            panic!("expected Flat");
        };
        let DecodedFlat::Int64(owned_vec) = fc_owned.data() else {
            panic!("expected Int64");
        };
        assert_eq!(owned_vec.as_ptr(), vals_ptr);
    }

    #[test]
    fn dict_rle_const_roundtrip_without_expansion() {
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("c", PhysicalType::Int64, false),
            FormatField::new("d", PhysicalType::Utf8, true),
            FormatField::new("r", PhysicalType::Float64, false),
        ])
        .unwrap();

        let c0 = DecodedColumn::try_new_const(FormatScalarValue::Int64(99), 4).unwrap();
        let dict_vals = Arc::new(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["a", "b"]).unwrap()),
                None,
            )
            .unwrap(),
        );
        let c1 = DecodedColumn::Dict(
            DecodedDictColumn::try_new(
                dict_vals,
                vec![0, 1, 0, 1],
                Some(FormatBitmap::from_bools(&[true, false, true, true])),
            )
            .unwrap(),
        );
        let rle_vals = Arc::new(
            DecodedFlatColumn::try_new(DecodedFlat::Float64(vec![1.5, 2.5]), None).unwrap(),
        );
        let c2 = DecodedColumn::Rle(DecodedRleColumn::try_new(rle_vals, vec![2, 4]).unwrap());

        let fmt_batch = DecodedBatch::try_new_all(schema, vec![c0, c1, c2], 4).unwrap();
        let col_batch = from_format_batch(fmt_batch.clone()).unwrap();
        assert!(matches!(col_batch.column(0).unwrap(), Column::Const { .. }));
        assert!(matches!(col_batch.column(1).unwrap(), Column::Dict(_)));
        assert!(matches!(col_batch.column(2).unwrap(), Column::Rle(_)));

        let roundtrip = to_format_batch(&col_batch).unwrap();
        assert!(matches!(
            roundtrip.column(0).unwrap(),
            DecodedColumn::Const { .. }
        ));
        assert!(matches!(
            roundtrip.column(1).unwrap(),
            DecodedColumn::Dict(_)
        ));
        assert!(matches!(
            roundtrip.column(2).unwrap(),
            DecodedColumn::Rle(_)
        ));
        assert_eq!(roundtrip, fmt_batch);

        let owned_roundtrip = to_format_batch_owned(col_batch).unwrap();
        assert!(matches!(
            owned_roundtrip.column(0).unwrap(),
            DecodedColumn::Const { .. }
        ));
        assert!(matches!(
            owned_roundtrip.column(1).unwrap(),
            DecodedColumn::Dict(_)
        ));
        assert!(matches!(
            owned_roundtrip.column(2).unwrap(),
            DecodedColumn::Rle(_)
        ));
        assert_eq!(owned_roundtrip, fmt_batch);
    }

    #[test]
    fn cancel_and_reservation_adapters_propagate_errors() {
        let token = CancelToken::new();
        let adapter = CancelTokenAdapter(token.clone());
        assert!(!adapter.is_cancelled());
        token.cancel();
        assert!(adapter.is_cancelled());

        let pool = GlobalPool::standalone(64);
        let mut res = pool.register("test", false);
        let mut budget = ReservationAdapter(&mut res);
        budget.try_grow(40).unwrap();
        assert_eq!(budget.size(), 40);
        assert!(matches!(
            budget.try_grow(25),
            Err(FormatError::MemoryExceeded)
        ));
        assert_eq!(budget.size(), 40);
        budget.shrink(15);
        assert_eq!(budget.size(), 25);

        assert!(matches!(
            column_err_to_format(ColumnError::InvalidUtf8),
            FormatError::InvalidUtf8
        ));
        assert!(matches!(
            column_err_to_format(ColumnError::InvalidBatch { reason: "x" }),
            FormatError::InvalidBatch { reason: "x" }
        ));
        assert!(matches!(
            column_err_to_format(ColumnError::Overflow { reason: "y" }),
            FormatError::Overflow { reason: "y" }
        ));
        assert!(matches!(
            column_err_to_format(ColumnError::InvalidFrame { reason: "z" }),
            FormatError::Corrupt { reason: "z" }
        ));
    }

    #[test]
    fn events_and_links_bridge_handles_non_flat_children_empty_and_corrupt() {
        // 1. Owned & ref roundtrip for EventsData and LinksData.
        let ev_data = EventsData::try_new(
            vec![0, 2, 2, 3],
            vec![10, 20, 30],
            Utf8Data::try_from_slices(["start", "end", "err"]).unwrap(),
            Utf8Data::try_from_slices(["{}", "", "{\"ok\":true}"]).unwrap(),
            Some(ColBitmap::from_bools(&[true, false, true])),
        )
        .unwrap();
        let lk_data = LinksData::try_new(
            vec![0, 1, 1, 2],
            FixedBytes::<16>::try_from_bytes(vec![0xAAu8; 32]).unwrap(),
            FixedBytes::<8>::try_from_bytes(vec![0xBBu8; 16]).unwrap(),
            Utf8Data::try_from_slices(["", "{\"kind\":\"parent\"}"]).unwrap(),
            Some(ColBitmap::from_bools(&[false, true])),
        )
        .unwrap();
        let col_schema = Schema::try_new_arc(vec![
            Field::new("events", DataType::Events, false),
            Field::new("links", DataType::Links, true),
        ])
        .unwrap();
        let col_batch = Batch::try_new_all(
            Arc::clone(&col_schema),
            vec![
                Column::Flat(
                    FlatColumn::try_new(FlatData::Events(Box::new(ev_data)), None).unwrap(),
                ),
                Column::Flat(
                    FlatColumn::try_new(
                        FlatData::Links(Box::new(lk_data)),
                        Some(ColBitmap::from_bools(&[true, false, true])),
                    )
                    .unwrap(),
                ),
            ],
            3,
        )
        .unwrap();

        let ref_fmt = to_format_batch(&col_batch).unwrap();
        let ref_back = from_format_batch(ref_fmt).unwrap();
        assert_eq!(ref_back, col_batch);

        let owned_fmt = to_format_batch_owned(col_batch.clone()).unwrap();
        let owned_back = from_format_batch(owned_fmt).unwrap();
        assert_eq!(owned_back, col_batch);

        // 2. Materializing Dict / ConstNull / Rle children inside List<Struct<...>> + Const empty lists.
        let fmt_schema = FormatSchema::try_new_arc(vec![
            FormatField::new(
                "events",
                PhysicalType::List(Box::new(events_struct_type())),
                false,
            ),
            FormatField::new(
                "links",
                PhysicalType::List(Box::new(links_struct_type())),
                true,
            ),
            FormatField::new(
                "const_empty_events",
                PhysicalType::List(Box::new(events_struct_type())),
                false,
            ),
        ])
        .unwrap();

        let dict_names = DecodedColumn::Dict(
            DecodedDictColumn::try_new(
                Arc::new(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8Raw(
                            RawUtf8Buffer::try_from_slices(["evt.a", "evt.b"]).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                vec![0, 1, 0],
                None,
            )
            .unwrap(),
        );
        let rle_times = DecodedColumn::Rle(
            DecodedRleColumn::try_new(
                Arc::new(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Timestamp {
                            values: vec![100, 200],
                            unit: TimeUnit::Nanosecond,
                            tz: Some("UTC".to_owned()),
                        },
                        None,
                    )
                    .unwrap(),
                ),
                vec![2, 3],
            )
            .unwrap(),
        );
        let const_null_attrs =
            DecodedColumn::try_new_const(FormatScalarValue::Null(PhysicalType::Utf8), 3).unwrap();
        let ev_nonflat = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: events_struct_type(),
                    offsets: vec![0, 2, 3],
                    values: Box::new(DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Struct(Box::new(DecodedStruct {
                                fields: events_struct_fields(),
                                columns: vec![rle_times, dict_names, const_null_attrs],
                                row_count: 3,
                            })),
                            None,
                        )
                        .unwrap(),
                    )),
                })),
                None,
            )
            .unwrap(),
        );

        let empty_null_links_values =
            DecodedColumn::try_new_const(FormatScalarValue::Null(links_struct_type()), 0).unwrap();
        let empty_links = DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: links_struct_type(),
                    offsets: vec![0, 0, 0],
                    values: Box::new(empty_null_links_values),
                })),
                Some(FormatBitmap::from_bools(&[true, false])),
            )
            .unwrap(),
        );

        let const_empty_events = DecodedColumn::try_new_const(
            FormatScalarValue::List {
                item_type: events_struct_type(),
                values: Vec::new(),
            },
            2,
        )
        .unwrap();

        let nonflat_batch = DecodedBatch::try_new_all(
            Arc::clone(&fmt_schema),
            vec![ev_nonflat, empty_links, const_empty_events],
            2,
        )
        .unwrap();
        let converted = from_format_batch(nonflat_batch).unwrap();
        assert_eq!(converted.num_rows(), 2);
        assert_eq!(
            converted.column(0).unwrap().get_scalar(0).unwrap(),
            ColScalarValue::Events(vec![
                ColEventItem {
                    time: 100,
                    name: "evt.a".to_owned(),
                    attributes: None,
                },
                ColEventItem {
                    time: 100,
                    name: "evt.b".to_owned(),
                    attributes: None,
                },
            ])
        );
        assert_eq!(
            converted.column(2).unwrap().get_scalar(1).unwrap(),
            ColScalarValue::Events(Vec::new())
        );

        // 3. Const(Struct) values inside List<Struct<...>> (e.g. from uniform elements).
        let const_ev_struct = DecodedColumn::try_new_const(
            FormatScalarValue::Struct {
                fields: events_struct_fields(),
                values: vec![
                    FormatScalarValue::Timestamp {
                        value: 777,
                        unit: TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    FormatScalarValue::Utf8("uniform".to_owned()),
                    FormatScalarValue::Null(PhysicalType::Utf8),
                ],
            },
            2,
        )
        .unwrap();
        let const_ev_flat = DecodedFlatColumn::try_new(
            DecodedFlat::List(Box::new(DecodedList {
                item_type: events_struct_type(),
                offsets: vec![0, 2],
                values: Box::new(const_ev_struct),
            })),
            None,
        )
        .unwrap();
        let converted_const_struct = from_format_flat(const_ev_flat).unwrap();
        assert!(matches!(converted_const_struct.data(), FlatData::Events(_)));

        // 4. Scalar roundtrips including Links and empty Events.
        let s_lk = ColScalarValue::Links(vec![ColLinkItem {
            trace_id: [1u8; 16],
            span_id: [2u8; 8],
            attributes: Some("{\"a\":1}".to_owned()),
        }]);
        let f_lk = to_format_scalar(s_lk.clone());
        assert_eq!(from_format_scalar(f_lk).unwrap(), s_lk);

        let f_empty_ev = to_format_scalar(ColScalarValue::Events(Vec::new()));
        assert_eq!(
            from_format_scalar(f_empty_ev).unwrap(),
            ColScalarValue::Events(Vec::new())
        );

        // 5. Corrupt rejections: Const(Null, len > 0) values and null scalar elements/fields.
        let bad_null_values = DecodedFlatColumn::try_new(
            DecodedFlat::List(Box::new(DecodedList {
                item_type: events_struct_type(),
                offsets: vec![0, 1],
                values: Box::new(
                    DecodedColumn::try_new_const(FormatScalarValue::Null(events_struct_type()), 1)
                        .unwrap(),
                ),
            })),
            None,
        )
        .unwrap();
        assert!(matches!(
            from_format_flat(bad_null_values),
            Err(FormatError::Corrupt { .. })
        ));

        let bad_null_elem_struct = DecodedFlatColumn::try_new(
            DecodedFlat::List(Box::new(DecodedList {
                item_type: links_struct_type(),
                offsets: vec![0, 1],
                values: Box::new(DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Struct(Box::new(DecodedStruct {
                            fields: links_struct_fields(),
                            columns: vec![
                                DecodedColumn::Flat(
                                    DecodedFlatColumn::try_new(
                                        DecodedFlat::FixedSizeBinary(
                                            FixedBinaryBuffer::try_new(16, vec![0u8; 16]).unwrap(),
                                        ),
                                        None,
                                    )
                                    .unwrap(),
                                ),
                                DecodedColumn::Flat(
                                    DecodedFlatColumn::try_new(
                                        DecodedFlat::FixedSizeBinary(
                                            FixedBinaryBuffer::try_new(8, vec![0u8; 8]).unwrap(),
                                        ),
                                        None,
                                    )
                                    .unwrap(),
                                ),
                                DecodedColumn::Flat(
                                    DecodedFlatColumn::try_new(
                                        DecodedFlat::Utf8Raw(
                                            RawUtf8Buffer::try_from_slices([""]).unwrap(),
                                        ),
                                        Some(FormatBitmap::from_bools(&[false])),
                                    )
                                    .unwrap(),
                                ),
                            ],
                            row_count: 1,
                        })),
                        Some(FormatBitmap::from_bools(&[false])),
                    )
                    .unwrap(),
                )),
            })),
            None,
        )
        .unwrap();
        assert!(matches!(
            from_format_flat(bad_null_elem_struct),
            Err(FormatError::Corrupt { .. })
        ));

        let bad_scalar_null = FormatScalarValue::List {
            item_type: events_struct_type(),
            values: vec![FormatScalarValue::Null(events_struct_type())],
        };
        assert!(matches!(
            from_format_scalar(bad_scalar_null),
            Err(FormatError::Corrupt { .. })
        ));

        let bad_scalar_field_null = FormatScalarValue::List {
            item_type: links_struct_type(),
            values: vec![FormatScalarValue::Struct {
                fields: links_struct_fields(),
                values: vec![
                    FormatScalarValue::Null(PhysicalType::fixed_bytes16()),
                    FormatScalarValue::FixedSizeBinary(vec![0u8; 8]),
                    FormatScalarValue::Null(PhysicalType::Utf8),
                ],
            }],
        };
        assert!(matches!(
            from_format_scalar(bad_scalar_field_null),
            Err(FormatError::Corrupt { .. })
        ));
    }

    #[test]
    fn format_dict_cache_reuses_arc_and_unwraps_unique() {
        let fmt_schema =
            FormatSchema::try_new_arc(vec![FormatField::new("s", PhysicalType::Utf8, false)])
                .unwrap();
        let col_schema = Arc::new(from_format_schema(&fmt_schema).unwrap());

        let shared_dict_vals = Arc::new(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["alpha", "beta"]).unwrap()),
                None,
            )
            .unwrap(),
        );
        let b1 = DecodedBatch::try_new_all(
            Arc::clone(&fmt_schema),
            vec![DecodedColumn::Dict(
                DecodedDictColumn::try_new(Arc::clone(&shared_dict_vals), vec![0, 1], None)
                    .unwrap(),
            )],
            2,
        )
        .unwrap();
        let b2 = DecodedBatch::try_new_all(
            Arc::clone(&fmt_schema),
            vec![DecodedColumn::Dict(
                DecodedDictColumn::try_new(Arc::clone(&shared_dict_vals), vec![1, 0], None)
                    .unwrap(),
            )],
            2,
        )
        .unwrap();

        let mut cache = FormatDictCache::default();
        let col_b1 =
            from_format_batch_with_schema(b1, Arc::clone(&col_schema), Some(&mut cache)).unwrap();
        let col_b2 =
            from_format_batch_with_schema(b2, Arc::clone(&col_schema), Some(&mut cache)).unwrap();

        let Column::Dict(d1) = col_b1.column(0).unwrap() else {
            panic!("expected Dict");
        };
        let Column::Dict(d2) = col_b2.column(0).unwrap() else {
            panic!("expected Dict");
        };
        assert!(Arc::ptr_eq(d1.values_arc(), d2.values_arc()));
        assert_eq!(cache.entries.len(), 1);

        // Unique Arc (strong_count == 1) converts directly without populating cache.
        let unique_vals = Arc::new(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["gamma", "delta"]).unwrap()),
                None,
            )
            .unwrap(),
        );
        let unique_bytes_ptr = match unique_vals.data() {
            DecodedFlat::Utf8(u) => u.bytes().as_ptr(),
            _ => panic!("expected Utf8"),
        };
        let b_unique = DecodedBatch::try_new_all(
            Arc::clone(&fmt_schema),
            vec![DecodedColumn::Dict(
                DecodedDictColumn::try_new(unique_vals, vec![0, 1], None).unwrap(),
            )],
            2,
        )
        .unwrap();
        let col_unique =
            from_format_batch_with_schema(b_unique, col_schema, Some(&mut cache)).unwrap();
        let Column::Dict(d_unique) = col_unique.column(0).unwrap() else {
            panic!("expected Dict");
        };
        let FlatData::Utf8(u_data) = d_unique.values().data() else {
            panic!("expected Utf8");
        };
        assert_eq!(u_data.bytes().as_ptr(), unique_bytes_ptr);
        assert_eq!(cache.entries.len(), 1);
    }

    #[test]
    fn physical_type_matches_data_type_covers_all_variants_and_rejects_mismatches() {
        let all_variants = [
            DataType::Null,
            DataType::Bool,
            DataType::I64,
            DataType::F64,
            DataType::Decimal128 {
                precision: 38,
                scale: 18,
            },
            DataType::TimestampNs { utc: true },
            DataType::TimestampNs { utc: false },
            DataType::Date,
            DataType::Interval,
            DataType::Utf8,
            DataType::Binary,
            DataType::FixedBytes8,
            DataType::FixedBytes16,
            DataType::List(Box::new(DataType::Utf8)),
            DataType::List(Box::new(DataType::List(Box::new(DataType::Events)))),
            DataType::MapUtf8,
            DataType::Events,
            DataType::Links,
        ];
        for dt in &all_variants {
            let pt = to_format_type(dt);
            assert!(
                physical_type_matches_data_type(&pt, dt),
                "expected match for {dt:?} and {pt:?}"
            );
        }

        // Mismatches
        assert!(!physical_type_matches_data_type(
            &PhysicalType::Timestamp {
                unit: TimeUnit::Nanosecond,
                tz: None,
            },
            &DataType::TimestampNs { utc: true },
        ));
        assert!(!physical_type_matches_data_type(
            &PhysicalType::timestamp_utc(),
            &DataType::TimestampNs { utc: false },
        ));
        assert!(!physical_type_matches_data_type(
            &PhysicalType::Timestamp {
                unit: TimeUnit::Microsecond,
                tz: Some("UTC".to_owned()),
            },
            &DataType::TimestampNs { utc: true },
        ));
        assert!(!physical_type_matches_data_type(
            &PhysicalType::Timestamp {
                unit: TimeUnit::Nanosecond,
                tz: Some("America/New_York".to_owned()),
            },
            &DataType::TimestampNs { utc: true },
        ));
        assert!(!physical_type_matches_data_type(
            &PhysicalType::FixedSizeBinary(12),
            &DataType::FixedBytes16,
        ));
        assert!(!physical_type_matches_data_type(
            &PhysicalType::FixedSizeBinary(12),
            &DataType::FixedBytes8,
        ));
        assert!(!physical_type_matches_data_type(
            &to_format_type(&DataType::Events),
            &DataType::Links,
        ));
        assert!(!physical_type_matches_data_type(
            &to_format_type(&DataType::Links),
            &DataType::Events,
        ));
        assert!(!physical_type_matches_data_type(
            &PhysicalType::Decimal128 {
                precision: 18,
                scale: 6,
            },
            &DataType::Decimal128 {
                precision: 38,
                scale: 18,
            },
        ));
        assert!(!physical_type_matches_data_type(
            &PhysicalType::Map {
                key_type: Box::new(PhysicalType::Int64),
                value_type: Box::new(PhysicalType::Utf8),
                value_nullable: true,
            },
            &DataType::MapUtf8,
        ));
        assert!(!physical_type_matches_data_type(
            &PhysicalType::List(Box::new(PhysicalType::Int64)),
            &DataType::List(Box::new(DataType::F64)),
        ));
    }
}
