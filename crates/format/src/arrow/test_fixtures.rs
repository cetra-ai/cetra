//! Shared test fixture for the Arrow conversions: one batch with every v1 type, with nulls,
//! wrappers and metadata, and the expected scalar value of every row.

use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::builder::{Int32Builder, ListBuilder, MapBuilder, StringBuilder};
use arrow_array::types::{
    ArrowDictionaryKeyType, Int8Type, Int16Type, Int32Type, Int64Type, IntervalDayTime,
    IntervalMonthDayNano, RunEndIndexType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use arrow_array::{
    Array, ArrayRef, BinaryArray, BinaryViewArray, BooleanArray, Date32Array, Date64Array,
    Decimal32Array, Decimal64Array, Decimal128Array, Decimal256Array, DictionaryArray,
    DurationMicrosecondArray, DurationMillisecondArray, DurationNanosecondArray,
    DurationSecondArray, FixedSizeBinaryArray as FsbArray, FixedSizeListArray, Float32Array,
    Float64Array, Int8Array, Int16Array, Int32Array, Int64Array, IntervalDayTimeArray,
    IntervalMonthDayNanoArray, IntervalYearMonthArray, LargeBinaryArray, LargeListArray,
    LargeStringArray, ListArray, MapArray, NullArray, PrimitiveArray, RecordBatch, RunArray,
    StringArray, StringViewArray, StructArray, Time32MillisecondArray, Time32SecondArray,
    Time64MicrosecondArray, Time64NanosecondArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
    UInt16Array, UInt32Array, UInt64Array,
};
use arrow_buffer::{Buffer, NullBuffer, OffsetBuffer, i256};
use arrow_data::ArrayData;
use arrow_schema::{DataType, Field, Fields, Schema};

use crate::types::{FormatField, Interval, PhysicalType, ScalarMap, ScalarValue, TimeUnit};

pub(super) fn s(v: &str) -> Option<ScalarValue> {
    Some(ScalarValue::Utf8(v.to_owned()))
}

/// Expected rows per column (`None` = null), in schema order.
pub(super) type Expected = Vec<Vec<Option<ScalarValue>>>;

pub(super) fn all_types_batch() -> (Arc<Schema>, RecordBatch, Expected) {
    let mut fields: Vec<Field> = Vec::new();
    let mut columns: Vec<ArrayRef> = Vec::new();
    let mut expected: Expected = Vec::new();
    let mut push = |name: &str, array: ArrayRef, rows: Vec<Option<ScalarValue>>| {
        fields.push(Field::new(name, array.data_type().clone(), true));
        columns.push(array);
        expected.push(rows);
    };
    use ScalarValue as V;

    push("null", Arc::new(NullArray::new(7)), vec![None; 7]);
    push(
        "bool",
        Arc::new(BooleanArray::from(vec![
            Some(true),
            None,
            Some(false),
            Some(true),
            Some(false),
            None,
            Some(true),
        ])),
        vec![
            Some(V::Bool(true)),
            None,
            Some(V::Bool(false)),
            Some(V::Bool(true)),
            Some(V::Bool(false)),
            None,
            Some(V::Bool(true)),
        ],
    );
    push(
        "i8",
        Arc::new(Int8Array::from(vec![
            Some(-1),
            None,
            Some(2),
            Some(3),
            Some(-4),
            Some(5),
            Some(6),
        ])),
        vec![
            Some(V::Int8(-1)),
            None,
            Some(V::Int8(2)),
            Some(V::Int8(3)),
            Some(V::Int8(-4)),
            Some(V::Int8(5)),
            Some(V::Int8(6)),
        ],
    );
    push(
        "i16",
        Arc::new(Int16Array::from(vec![
            Some(-1),
            None,
            Some(2),
            Some(3),
            Some(-4),
            Some(5),
            Some(6),
        ])),
        vec![
            Some(V::Int16(-1)),
            None,
            Some(V::Int16(2)),
            Some(V::Int16(3)),
            Some(V::Int16(-4)),
            Some(V::Int16(5)),
            Some(V::Int16(6)),
        ],
    );
    push(
        "i32",
        Arc::new(Int32Array::from(vec![
            Some(-1),
            None,
            Some(2),
            Some(3),
            Some(-4),
            Some(5),
            Some(6),
        ])),
        vec![
            Some(V::Int32(-1)),
            None,
            Some(V::Int32(2)),
            Some(V::Int32(3)),
            Some(V::Int32(-4)),
            Some(V::Int32(5)),
            Some(V::Int32(6)),
        ],
    );
    push(
        "i64",
        Arc::new(Int64Array::from(vec![
            Some(-1),
            None,
            Some(2),
            Some(3),
            Some(-4),
            Some(5),
            Some(6),
        ])),
        vec![
            Some(V::Int64(-1)),
            None,
            Some(V::Int64(2)),
            Some(V::Int64(3)),
            Some(V::Int64(-4)),
            Some(V::Int64(5)),
            Some(V::Int64(6)),
        ],
    );
    push(
        "u8",
        Arc::new(UInt8Array::from(vec![
            Some(1),
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
        ])),
        vec![
            Some(V::UInt8(1)),
            None,
            Some(V::UInt8(2)),
            Some(V::UInt8(3)),
            Some(V::UInt8(4)),
            Some(V::UInt8(5)),
            Some(V::UInt8(6)),
        ],
    );
    push(
        "u16",
        Arc::new(UInt16Array::from(vec![
            Some(1),
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
        ])),
        vec![
            Some(V::UInt16(1)),
            None,
            Some(V::UInt16(2)),
            Some(V::UInt16(3)),
            Some(V::UInt16(4)),
            Some(V::UInt16(5)),
            Some(V::UInt16(6)),
        ],
    );
    push(
        "u32",
        Arc::new(UInt32Array::from(vec![
            Some(1),
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
        ])),
        vec![
            Some(V::UInt32(1)),
            None,
            Some(V::UInt32(2)),
            Some(V::UInt32(3)),
            Some(V::UInt32(4)),
            Some(V::UInt32(5)),
            Some(V::UInt32(6)),
        ],
    );
    push(
        "u64",
        Arc::new(UInt64Array::from(vec![
            Some(1),
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
        ])),
        vec![
            Some(V::UInt64(1)),
            None,
            Some(V::UInt64(2)),
            Some(V::UInt64(3)),
            Some(V::UInt64(4)),
            Some(V::UInt64(5)),
            Some(V::UInt64(6)),
        ],
    );
    // 1.5 = 0x3E00, 2.0 = 0x4000, -1.0 = 0xBC00 in IEEE-754 binary16.
    let f16_data = ArrayData::builder(DataType::Float16)
        .len(7)
        .add_buffer(Buffer::from_vec(vec![
            0x3E00u16, 0, 0x4000, 0xBC00, 0, 0, 0,
        ]))
        .nulls(Some(NullBuffer::from(vec![
            true, false, true, true, false, true, true,
        ])))
        .build()
        .expect("float16 data");
    push(
        "f16",
        Arc::new(arrow_array::Float16Array::from(f16_data)),
        vec![
            Some(V::Float16(0x3E00)),
            None,
            Some(V::Float16(0x4000)),
            Some(V::Float16(0xBC00)),
            None,
            Some(V::Float16(0)),
            Some(V::Float16(0)),
        ],
    );
    push(
        "f32",
        Arc::new(Float32Array::from(vec![
            Some(1.5f32),
            None,
            Some(2.0),
            Some(-1.0),
            Some(0.0),
            Some(3.25),
            Some(4.0),
        ])),
        vec![
            Some(V::Float32(1.5)),
            None,
            Some(V::Float32(2.0)),
            Some(V::Float32(-1.0)),
            Some(V::Float32(0.0)),
            Some(V::Float32(3.25)),
            Some(V::Float32(4.0)),
        ],
    );
    push(
        "f64",
        Arc::new(Float64Array::from(vec![
            Some(1.5f64),
            None,
            Some(2.0),
            Some(-1.0),
            Some(0.0),
            Some(3.25),
            Some(4.0),
        ])),
        vec![
            Some(V::Float64(1.5)),
            None,
            Some(V::Float64(2.0)),
            Some(V::Float64(-1.0)),
            Some(V::Float64(0.0)),
            Some(V::Float64(3.25)),
            Some(V::Float64(4.0)),
        ],
    );
    let d32 = Decimal32Array::from(vec![
        Some(12345),
        None,
        Some(-1),
        Some(0),
        Some(7),
        Some(8),
        Some(9),
    ])
    .with_precision_and_scale(9, 2)
    .expect("d32");
    push(
        "dec32",
        Arc::new(d32),
        vec![
            Some(V::Decimal128 {
                value: 12345,
                precision: 9,
                scale: 2,
            }),
            None,
            Some(V::Decimal128 {
                value: -1,
                precision: 9,
                scale: 2,
            }),
            Some(V::Decimal128 {
                value: 0,
                precision: 9,
                scale: 2,
            }),
            Some(V::Decimal128 {
                value: 7,
                precision: 9,
                scale: 2,
            }),
            Some(V::Decimal128 {
                value: 8,
                precision: 9,
                scale: 2,
            }),
            Some(V::Decimal128 {
                value: 9,
                precision: 9,
                scale: 2,
            }),
        ],
    );
    let d64 = Decimal64Array::from(vec![
        Some(-5),
        None,
        Some(6),
        Some(0),
        Some(7),
        Some(8),
        Some(9),
    ])
    .with_precision_and_scale(18, 3)
    .expect("d64");
    push(
        "dec64",
        Arc::new(d64),
        vec![
            Some(V::Decimal128 {
                value: -5,
                precision: 18,
                scale: 3,
            }),
            None,
            Some(V::Decimal128 {
                value: 6,
                precision: 18,
                scale: 3,
            }),
            Some(V::Decimal128 {
                value: 0,
                precision: 18,
                scale: 3,
            }),
            Some(V::Decimal128 {
                value: 7,
                precision: 18,
                scale: 3,
            }),
            Some(V::Decimal128 {
                value: 8,
                precision: 18,
                scale: 3,
            }),
            Some(V::Decimal128 {
                value: 9,
                precision: 18,
                scale: 3,
            }),
        ],
    );
    let d128 = Decimal128Array::from(vec![
        Some(10i128),
        None,
        Some(-20),
        Some(0),
        Some(30),
        Some(40),
        Some(50),
    ])
    .with_precision_and_scale(38, 4)
    .expect("d128");
    push(
        "dec128",
        Arc::new(d128),
        vec![
            Some(V::Decimal128 {
                value: 10,
                precision: 38,
                scale: 4,
            }),
            None,
            Some(V::Decimal128 {
                value: -20,
                precision: 38,
                scale: 4,
            }),
            Some(V::Decimal128 {
                value: 0,
                precision: 38,
                scale: 4,
            }),
            Some(V::Decimal128 {
                value: 30,
                precision: 38,
                scale: 4,
            }),
            Some(V::Decimal128 {
                value: 40,
                precision: 38,
                scale: 4,
            }),
            Some(V::Decimal128 {
                value: 50,
                precision: 38,
                scale: 4,
            }),
        ],
    );
    let d256 = Decimal256Array::from(vec![
        Some(i256::from_i128(-7)),
        None,
        Some(i256::from_i128(8)),
        Some(i256::from_i128(0)),
        Some(i256::from_i128(9)),
        Some(i256::from_i128(10)),
        Some(i256::from_i128(11)),
    ])
    .with_precision_and_scale(76, 5)
    .expect("d256");
    let le = |v: i128| i256::from_i128(v).to_le_bytes();
    push(
        "dec256",
        Arc::new(d256),
        vec![
            Some(V::Decimal256 {
                value: le(-7),
                precision: 76,
                scale: 5,
            }),
            None,
            Some(V::Decimal256 {
                value: le(8),
                precision: 76,
                scale: 5,
            }),
            Some(V::Decimal256 {
                value: le(0),
                precision: 76,
                scale: 5,
            }),
            Some(V::Decimal256 {
                value: le(9),
                precision: 76,
                scale: 5,
            }),
            Some(V::Decimal256 {
                value: le(10),
                precision: 76,
                scale: 5,
            }),
            Some(V::Decimal256 {
                value: le(11),
                precision: 76,
                scale: 5,
            }),
        ],
    );
    push(
        "date32",
        Arc::new(Date32Array::from(vec![
            Some(1),
            None,
            Some(-1),
            Some(0),
            Some(2),
            Some(3),
            Some(4),
        ])),
        vec![
            Some(V::Date32(1)),
            None,
            Some(V::Date32(-1)),
            Some(V::Date32(0)),
            Some(V::Date32(2)),
            Some(V::Date32(3)),
            Some(V::Date32(4)),
        ],
    );
    push(
        "date64",
        Arc::new(Date64Array::from(vec![
            Some(1),
            None,
            Some(-1),
            Some(0),
            Some(2),
            Some(3),
            Some(4),
        ])),
        vec![
            Some(V::Date64(1)),
            None,
            Some(V::Date64(-1)),
            Some(V::Date64(0)),
            Some(V::Date64(2)),
            Some(V::Date64(3)),
            Some(V::Date64(4)),
        ],
    );
    push(
        "time32_s",
        Arc::new(Time32SecondArray::from(vec![
            Some(1),
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
        ])),
        vec![
            Some(V::Time32 {
                value: 1,
                unit: TimeUnit::Second,
            }),
            None,
            Some(V::Time32 {
                value: 2,
                unit: TimeUnit::Second,
            }),
            Some(V::Time32 {
                value: 3,
                unit: TimeUnit::Second,
            }),
            Some(V::Time32 {
                value: 4,
                unit: TimeUnit::Second,
            }),
            Some(V::Time32 {
                value: 5,
                unit: TimeUnit::Second,
            }),
            Some(V::Time32 {
                value: 6,
                unit: TimeUnit::Second,
            }),
        ],
    );
    push(
        "time32_ms",
        Arc::new(Time32MillisecondArray::from(vec![
            Some(1),
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
        ])),
        vec![
            Some(V::Time32 {
                value: 1,
                unit: TimeUnit::Millisecond,
            }),
            None,
            Some(V::Time32 {
                value: 2,
                unit: TimeUnit::Millisecond,
            }),
            Some(V::Time32 {
                value: 3,
                unit: TimeUnit::Millisecond,
            }),
            Some(V::Time32 {
                value: 4,
                unit: TimeUnit::Millisecond,
            }),
            Some(V::Time32 {
                value: 5,
                unit: TimeUnit::Millisecond,
            }),
            Some(V::Time32 {
                value: 6,
                unit: TimeUnit::Millisecond,
            }),
        ],
    );
    push(
        "time64_us",
        Arc::new(Time64MicrosecondArray::from(vec![
            Some(1),
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
        ])),
        vec![
            Some(V::Time64 {
                value: 1,
                unit: TimeUnit::Microsecond,
            }),
            None,
            Some(V::Time64 {
                value: 2,
                unit: TimeUnit::Microsecond,
            }),
            Some(V::Time64 {
                value: 3,
                unit: TimeUnit::Microsecond,
            }),
            Some(V::Time64 {
                value: 4,
                unit: TimeUnit::Microsecond,
            }),
            Some(V::Time64 {
                value: 5,
                unit: TimeUnit::Microsecond,
            }),
            Some(V::Time64 {
                value: 6,
                unit: TimeUnit::Microsecond,
            }),
        ],
    );
    push(
        "time64_ns",
        Arc::new(Time64NanosecondArray::from(vec![
            Some(1),
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
        ])),
        vec![
            Some(V::Time64 {
                value: 1,
                unit: TimeUnit::Nanosecond,
            }),
            None,
            Some(V::Time64 {
                value: 2,
                unit: TimeUnit::Nanosecond,
            }),
            Some(V::Time64 {
                value: 3,
                unit: TimeUnit::Nanosecond,
            }),
            Some(V::Time64 {
                value: 4,
                unit: TimeUnit::Nanosecond,
            }),
            Some(V::Time64 {
                value: 5,
                unit: TimeUnit::Nanosecond,
            }),
            Some(V::Time64 {
                value: 6,
                unit: TimeUnit::Nanosecond,
            }),
        ],
    );
    // `Some("")` canonicalizes to a naive timestamp on the way in.
    let ts = TimestampMicrosecondArray::from(vec![
        Some(10),
        None,
        Some(20),
        Some(30),
        Some(40),
        Some(50),
        Some(60),
    ])
    .with_timezone("");
    push(
        "ts_us",
        Arc::new(ts),
        vec![
            Some(V::Timestamp {
                value: 10,
                unit: TimeUnit::Microsecond,
                tz: None,
            }),
            None,
            Some(V::Timestamp {
                value: 20,
                unit: TimeUnit::Microsecond,
                tz: None,
            }),
            Some(V::Timestamp {
                value: 30,
                unit: TimeUnit::Microsecond,
                tz: None,
            }),
            Some(V::Timestamp {
                value: 40,
                unit: TimeUnit::Microsecond,
                tz: None,
            }),
            Some(V::Timestamp {
                value: 50,
                unit: TimeUnit::Microsecond,
                tz: None,
            }),
            Some(V::Timestamp {
                value: 60,
                unit: TimeUnit::Microsecond,
                tz: None,
            }),
        ],
    );
    push(
        "duration_ms",
        Arc::new(DurationMillisecondArray::from(vec![
            Some(1),
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
        ])),
        vec![
            Some(V::Duration {
                value: 1,
                unit: TimeUnit::Millisecond,
            }),
            None,
            Some(V::Duration {
                value: 2,
                unit: TimeUnit::Millisecond,
            }),
            Some(V::Duration {
                value: 3,
                unit: TimeUnit::Millisecond,
            }),
            Some(V::Duration {
                value: 4,
                unit: TimeUnit::Millisecond,
            }),
            Some(V::Duration {
                value: 5,
                unit: TimeUnit::Millisecond,
            }),
            Some(V::Duration {
                value: 6,
                unit: TimeUnit::Millisecond,
            }),
        ],
    );
    push(
        "interval_ym",
        Arc::new(IntervalYearMonthArray::from(vec![
            Some(14),
            None,
            Some(-1),
            Some(0),
            Some(1),
            Some(2),
            Some(3),
        ])),
        vec![
            Some(V::Interval(Interval {
                months: 14,
                days: 0,
                nanos: 0,
            })),
            None,
            Some(V::Interval(Interval {
                months: -1,
                days: 0,
                nanos: 0,
            })),
            Some(V::Interval(Interval {
                months: 0,
                days: 0,
                nanos: 0,
            })),
            Some(V::Interval(Interval {
                months: 1,
                days: 0,
                nanos: 0,
            })),
            Some(V::Interval(Interval {
                months: 2,
                days: 0,
                nanos: 0,
            })),
            Some(V::Interval(Interval {
                months: 3,
                days: 0,
                nanos: 0,
            })),
        ],
    );
    push(
        "interval_dt",
        Arc::new(IntervalDayTimeArray::from(vec![
            Some(IntervalDayTime::new(1, 500)),
            None,
            Some(IntervalDayTime::new(-2, 0)),
            Some(IntervalDayTime::new(0, 0)),
            Some(IntervalDayTime::new(3, 0)),
            Some(IntervalDayTime::new(4, 0)),
            Some(IntervalDayTime::new(5, 0)),
        ])),
        vec![
            Some(V::Interval(Interval {
                months: 0,
                days: 1,
                nanos: 500_000_000,
            })),
            None,
            Some(V::Interval(Interval {
                months: 0,
                days: -2,
                nanos: 0,
            })),
            Some(V::Interval(Interval {
                months: 0,
                days: 0,
                nanos: 0,
            })),
            Some(V::Interval(Interval {
                months: 0,
                days: 3,
                nanos: 0,
            })),
            Some(V::Interval(Interval {
                months: 0,
                days: 4,
                nanos: 0,
            })),
            Some(V::Interval(Interval {
                months: 0,
                days: 5,
                nanos: 0,
            })),
        ],
    );
    push(
        "interval_mdn",
        Arc::new(IntervalMonthDayNanoArray::from(vec![
            Some(IntervalMonthDayNano::new(1, 2, 3)),
            None,
            Some(IntervalMonthDayNano::new(0, 0, 0)),
            Some(IntervalMonthDayNano::new(0, 0, 0)),
            Some(IntervalMonthDayNano::new(0, 0, 0)),
            Some(IntervalMonthDayNano::new(0, 0, 0)),
            Some(IntervalMonthDayNano::new(0, 0, 0)),
        ])),
        vec![
            Some(V::Interval(Interval {
                months: 1,
                days: 2,
                nanos: 3,
            })),
            None,
            Some(V::Interval(Interval {
                months: 0,
                days: 0,
                nanos: 0,
            })),
            Some(V::Interval(Interval {
                months: 0,
                days: 0,
                nanos: 0,
            })),
            Some(V::Interval(Interval {
                months: 0,
                days: 0,
                nanos: 0,
            })),
            Some(V::Interval(Interval {
                months: 0,
                days: 0,
                nanos: 0,
            })),
            Some(V::Interval(Interval {
                months: 0,
                days: 0,
                nanos: 0,
            })),
        ],
    );

    let strings = vec![
        Some("a"),
        Some(""),
        None,
        Some("é"),
        Some("bc"),
        Some(""),
        None,
    ];
    let string_rows = vec![s("a"), s(""), None, s("é"), s("bc"), s(""), None];
    push(
        "utf8",
        Arc::new(StringArray::from(strings.clone())),
        string_rows.clone(),
    );
    push(
        "large_utf8",
        Arc::new(LargeStringArray::from(strings.clone())),
        string_rows.clone(),
    );
    push(
        "utf8_view",
        Arc::new(StringViewArray::from(strings.clone())),
        string_rows,
    );
    let bins: Vec<Option<&[u8]>> = vec![
        Some(b"a"),
        Some(b""),
        None,
        Some(b"\x00\xff"),
        Some(b"bc"),
        Some(b""),
        None,
    ];
    let bin_rows = vec![
        Some(V::Binary(b"a".to_vec())),
        Some(V::Binary(Vec::new())),
        None,
        Some(V::Binary(vec![0, 255])),
        Some(V::Binary(b"bc".to_vec())),
        Some(V::Binary(Vec::new())),
        None,
    ];
    push(
        "binary",
        Arc::new(BinaryArray::from(bins.clone())),
        bin_rows.clone(),
    );
    push(
        "large_binary",
        Arc::new(LargeBinaryArray::from(bins.clone())),
        bin_rows.clone(),
    );
    push(
        "binary_view",
        Arc::new(BinaryViewArray::from(bins.clone())),
        bin_rows,
    );
    let fsb = FsbArray::try_from_sparse_iter_with_size(
        vec![
            Some(vec![1u8, 2]),
            None,
            Some(vec![3, 4]),
            Some(vec![5, 6]),
            Some(vec![7, 8]),
            Some(vec![9, 10]),
            Some(vec![11, 12]),
        ]
        .into_iter(),
        2,
    )
    .expect("fsb");
    push(
        "fixed_binary",
        Arc::new(fsb),
        vec![
            Some(V::FixedSizeBinary(vec![1, 2])),
            None,
            Some(V::FixedSizeBinary(vec![3, 4])),
            Some(V::FixedSizeBinary(vec![5, 6])),
            Some(V::FixedSizeBinary(vec![7, 8])),
            Some(V::FixedSizeBinary(vec![9, 10])),
            Some(V::FixedSizeBinary(vec![11, 12])),
        ],
    );

    let list = ListArray::from_iter_primitive::<Int32Type, _, _>(vec![
        Some(vec![Some(1), Some(2)]),
        None,
        Some(vec![]),
        Some(vec![Some(3)]),
        Some(vec![Some(4), Some(5)]),
        Some(vec![]),
        Some(vec![Some(6)]),
    ]);
    push(
        "list_i32",
        Arc::new(list),
        vec![
            Some(V::List {
                item_type: PhysicalType::Int32,
                values: vec![V::Int32(1), V::Int32(2)],
            }),
            None,
            Some(V::List {
                item_type: PhysicalType::Int32,
                values: vec![],
            }),
            Some(V::List {
                item_type: PhysicalType::Int32,
                values: vec![V::Int32(3)],
            }),
            Some(V::List {
                item_type: PhysicalType::Int32,
                values: vec![V::Int32(4), V::Int32(5)],
            }),
            Some(V::List {
                item_type: PhysicalType::Int32,
                values: vec![],
            }),
            Some(V::List {
                item_type: PhysicalType::Int32,
                values: vec![V::Int32(6)],
            }),
        ],
    );
    let large_child = LargeStringArray::from(vec![Some("x"), None, Some("z")]);
    let large_list = LargeListArray::try_new(
        Arc::new(Field::new("item", DataType::LargeUtf8, true)),
        OffsetBuffer::from_lengths([2usize, 0, 1, 0, 0, 0, 0]),
        Arc::new(large_child),
        Some(NullBuffer::from(vec![
            true, false, true, true, true, true, true,
        ])),
    )
    .expect("large list");
    push(
        "large_list_utf8",
        Arc::new(large_list),
        vec![
            Some(V::List {
                item_type: PhysicalType::Utf8,
                values: vec![V::Utf8("x".into()), V::Null(PhysicalType::Utf8)],
            }),
            None,
            Some(V::List {
                item_type: PhysicalType::Utf8,
                values: vec![V::Utf8("z".into())],
            }),
            Some(V::List {
                item_type: PhysicalType::Utf8,
                values: vec![],
            }),
            Some(V::List {
                item_type: PhysicalType::Utf8,
                values: vec![],
            }),
            Some(V::List {
                item_type: PhysicalType::Utf8,
                values: vec![],
            }),
            Some(V::List {
                item_type: PhysicalType::Utf8,
                values: vec![],
            }),
        ],
    );
    let fsl = FixedSizeListArray::from_iter_primitive::<Int32Type, _, _>(
        vec![
            Some(vec![Some(1), Some(2)]),
            None,
            Some(vec![Some(5), None]),
            Some(vec![Some(7), Some(8)]),
            Some(vec![Some(9), Some(10)]),
            Some(vec![Some(11), Some(12)]),
            Some(vec![Some(13), Some(14)]),
        ],
        2,
    );
    push(
        "fixed_list_i32",
        Arc::new(fsl),
        vec![
            Some(V::FixedSizeList {
                item_type: PhysicalType::Int32,
                len: 2,
                values: vec![V::Int32(1), V::Int32(2)],
            }),
            None,
            Some(V::FixedSizeList {
                item_type: PhysicalType::Int32,
                len: 2,
                values: vec![V::Int32(5), V::Null(PhysicalType::Int32)],
            }),
            Some(V::FixedSizeList {
                item_type: PhysicalType::Int32,
                len: 2,
                values: vec![V::Int32(7), V::Int32(8)],
            }),
            Some(V::FixedSizeList {
                item_type: PhysicalType::Int32,
                len: 2,
                values: vec![V::Int32(9), V::Int32(10)],
            }),
            Some(V::FixedSizeList {
                item_type: PhysicalType::Int32,
                len: 2,
                values: vec![V::Int32(11), V::Int32(12)],
            }),
            Some(V::FixedSizeList {
                item_type: PhysicalType::Int32,
                len: 2,
                values: vec![V::Int32(13), V::Int32(14)],
            }),
        ],
    );

    // Map<Utf8, Utf8, value_nullable = true> (canonical MapUtf8).
    let mut mb = MapBuilder::new(None, StringBuilder::new(), StringBuilder::new());
    mb.keys().append_value("k1");
    mb.values().append_value("v1");
    mb.append(true).expect("map");
    mb.append(false).expect("map null");
    mb.keys().append_value("k2");
    mb.values().append_null();
    mb.keys().append_value("k3");
    mb.values().append_value("");
    mb.append(true).expect("map");
    mb.append(true).expect("map empty");
    mb.append(true).expect("map empty");
    mb.append(true).expect("map empty");
    mb.append(true).expect("map empty");
    let map_utf8 = mb.finish();
    let entry = |k: &str, v: Option<&str>| {
        (
            V::Utf8(k.into()),
            v.map_or(V::Null(PhysicalType::Utf8), |v| V::Utf8(v.into())),
        )
    };
    push(
        "map_utf8",
        Arc::new(map_utf8),
        vec![
            Some(map_value(
                vec![entry("k1", Some("v1"))],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                true,
            )),
            None,
            Some(map_value(
                vec![entry("k2", None), entry("k3", Some(""))],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                true,
            )),
            Some(map_value(
                vec![],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                true,
            )),
            Some(map_value(
                vec![],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                true,
            )),
            Some(map_value(
                vec![],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                true,
            )),
            Some(map_value(
                vec![],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                true,
            )),
        ],
    );

    // Map<Dictionary(Int8, Utf8), RunEndEncoded(Int32, Utf8), nullable>: canonical MapUtf8 too.
    let keys_dict = DictionaryArray::<Int8Type>::try_new(
        Int8Array::from(vec![0i8, 1, 0, 1]),
        Arc::new(StringArray::from(vec!["a", "b"])),
    )
    .expect("dict keys");
    let values_ree = RunArray::<Int32Type>::try_new(
        &Int32Array::from(vec![2, 3, 4]),
        &StringArray::from(vec![Some("x"), None, Some("z")]),
    )
    .expect("ree values");
    let dict_field = Field::new("keys", keys_dict.data_type().clone(), false);
    let ree_field = Field::new("values", values_ree.data_type().clone(), true);
    let entries = StructArray::try_new(
        Fields::from(vec![dict_field, ree_field]),
        vec![Arc::new(keys_dict), Arc::new(values_ree)],
        None,
    )
    .expect("entries");
    let map_dict_ree = MapArray::try_new(
        Arc::new(Field::new("entries", entries.data_type().clone(), false)),
        OffsetBuffer::new(vec![0i32, 2, 2, 4, 4, 4, 4, 4].into()),
        entries,
        Some(NullBuffer::from(vec![
            true, false, true, true, true, true, true,
        ])),
        false,
    )
    .expect("map dict ree");
    push(
        "map_utf8_dict_rle",
        Arc::new(map_dict_ree),
        vec![
            Some(map_value(
                vec![entry("a", Some("x")), entry("b", Some("x"))],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                true,
            )),
            None,
            Some(map_value(
                vec![entry("a", None), entry("b", Some("z"))],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                true,
            )),
            Some(map_value(
                vec![],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                true,
            )),
            Some(map_value(
                vec![],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                true,
            )),
            Some(map_value(
                vec![],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                true,
            )),
            Some(map_value(
                vec![],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                true,
            )),
        ],
    );

    // Map<Utf8, Utf8, value_nullable = false>: plain Map.
    let mut mn = MapBuilder::new(None, StringBuilder::new(), StringBuilder::new())
        .with_values_field(Field::new("values", DataType::Utf8, false));
    for (k, v) in [("p", "q"), ("r", "s")] {
        mn.keys().append_value(k);
        mn.values().append_value(v);
        mn.append(true).expect("map non-null");
    }
    for _ in 0..5 {
        mn.append(true).expect("map non-null empty");
    }
    push(
        "map_non_null",
        Arc::new(mn.finish()),
        vec![
            Some(map_value(
                vec![entry("p", Some("q"))],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                false,
            )),
            Some(map_value(
                vec![entry("r", Some("s"))],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                false,
            )),
            Some(map_value(
                vec![],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                false,
            )),
            Some(map_value(
                vec![],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                false,
            )),
            Some(map_value(
                vec![],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                false,
            )),
            Some(map_value(
                vec![],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                false,
            )),
            Some(map_value(
                vec![],
                PhysicalType::Utf8,
                PhysicalType::Utf8,
                false,
            )),
        ],
    );

    // Map<Int32, List<Utf8>>.
    let mut mi = MapBuilder::new(
        None,
        Int32Builder::new(),
        ListBuilder::new(StringBuilder::new()),
    );
    mi.keys().append_value(1);
    mi.values().values().append_value("a");
    mi.values().append(true);
    mi.append(true).expect("map list");
    for key in 2..8 {
        mi.keys().append_value(key);
        mi.values().append(true);
        mi.append(true).expect("map list row");
    }
    let map_list = mi.finish();
    let list_of_utf8 = |vals: Vec<&str>| V::List {
        item_type: PhysicalType::Utf8,
        values: vals.into_iter().map(|v| V::Utf8(v.into())).collect(),
    };
    let mut rows = vec![Some(map_value(
        vec![(V::Int32(1), list_of_utf8(vec!["a"]))],
        PhysicalType::Int32,
        PhysicalType::List(Box::new(PhysicalType::Utf8)),
        true,
    ))];
    for key in 2..8 {
        rows.push(Some(map_value(
            vec![(V::Int32(key), list_of_utf8(vec![]))],
            PhysicalType::Int32,
            PhysicalType::List(Box::new(PhysicalType::Utf8)),
            true,
        )));
    }
    push("map_int_list", Arc::new(map_list), rows);

    // Dictionary with null key slots.
    let dict_utf8 = DictionaryArray::<Int8Type>::from_iter(vec![
        Some("a"),
        None,
        Some("b"),
        Some("a"),
        None,
        Some("b"),
        Some("a"),
    ]);
    push(
        "dict_i8",
        Arc::new(dict_utf8),
        vec![s("a"), None, s("b"), s("a"), None, s("b"), s("a")],
    );
    let dict_large = DictionaryArray::<Int32Type>::try_new(
        Int32Array::from(vec![
            Some(0),
            None,
            Some(1),
            Some(0),
            None,
            Some(1),
            Some(0),
        ]),
        Arc::new(LargeStringArray::from(vec!["x", "y"])),
    )
    .expect("dict large");
    push(
        "dict_i32_large",
        Arc::new(dict_large),
        vec![s("x"), None, s("y"), s("x"), None, s("y"), s("x")],
    );

    // RunEndEncoded with null runs, for each run-end width.
    push(
        "rle_i16",
        Arc::new(run_array::<Int16Type>(&[2, 3, 7])),
        rle_rows(),
    );
    push(
        "rle_i32",
        Arc::new(run_array::<Int32Type>(&[2, 3, 7])),
        rle_rows(),
    );
    push(
        "rle_i64",
        Arc::new(run_array::<Int64Type>(&[2, 3, 7])),
        rle_rows(),
    );

    // Struct with a nullable parent and a non-nullable child.
    let child = Int32Array::from(vec![1, 2, 3, 4, 5, 6, 7]);
    let struct_fields = Fields::from(vec![Field::new("n", DataType::Int32, false)]);
    let st = StructArray::try_new(
        struct_fields,
        vec![Arc::new(child)],
        Some(NullBuffer::from(vec![
            true, false, true, true, true, true, true,
        ])),
    )
    .expect("struct");
    let format_fields = vec![FormatField::new("n", PhysicalType::Int32, false)];
    push(
        "struct",
        Arc::new(st),
        (1..=7)
            .map(|n| {
                if n == 2 {
                    None
                } else {
                    Some(V::Struct {
                        fields: format_fields.clone(),
                        values: vec![V::Int32(n)],
                    })
                }
            })
            .collect(),
    );

    // Zero-field struct keeps its row count.
    let st0 = StructArray::new_empty_fields(7, None);
    push(
        "struct_empty",
        Arc::new(st0),
        vec![
            Some(V::Struct {
                fields: vec![],
                values: vec![]
            });
            7
        ],
    );

    let schema = Arc::new(Schema::new(fields));
    let batch = RecordBatch::try_new(schema.clone(), columns).expect("record batch");
    (schema, batch, expected)
}

/// A dictionary column keyed by `K` over the values `["low", "high"]`, with a repeated key
/// and a null key. `keys` are dictionary positions.
pub(super) fn dictionary_column<K>(keys: &[Option<i64>]) -> ArrayRef
where
    K: ArrowDictionaryKeyType,
    K::Native: TryFrom<i64>,
{
    let keys: PrimitiveArray<K> = keys
        .iter()
        .map(|k| k.and_then(|k| K::Native::try_from(k).ok()))
        .collect();
    let values = StringArray::from(vec!["low", "high"]);
    Arc::new(DictionaryArray::<K>::try_new(keys, Arc::new(values)).expect("dictionary column"))
}

/// Columns the v1 fixture does not cover: view blocks beyond the inline size, schema and field
/// metadata, a sorted map with custom entry names, a list of structs holding a nested list, a
/// run-end column with custom child names and metadata, every timestamp and duration unit with
/// and without a timezone, and every dictionary key width.
pub(super) fn all_types_extended_batch() -> (Arc<Schema>, RecordBatch) {
    let meta = |k: &str, v: &str| HashMap::from([(k.to_owned(), v.to_owned())]);
    let mut parts: Vec<(Field, ArrayRef)> = Vec::new();
    let mut add = |field: Field, array: ArrayRef| parts.push((field, array));

    // Values longer than the 12-byte inline view limit, ASCII and multibyte.
    add(
        Field::new("view_str", DataType::Utf8View, true).with_metadata(meta("unit", "text")),
        Arc::new(StringViewArray::from(vec![
            Some("a fairly long ascii value beyond twelve bytes"),
            Some("héllo wörld, ünïcode text long enough to spill"),
            None,
        ])),
    );
    add(
        Field::new("view_bin", DataType::BinaryView, true),
        Arc::new(BinaryViewArray::from(vec![
            Some(b"a binary payload longer than twelve bytes".as_slice()),
            None,
            Some(b"tiny".as_slice()),
        ])),
    );

    // Map<Utf8, Utf8> with sorted keys and custom entry, key and value names.
    let kv_fields = Fields::from(vec![
        Field::new("key", DataType::Utf8, false),
        Field::new("value", DataType::Utf8, true),
    ]);
    let kv = StructArray::try_new(
        kv_fields.clone(),
        vec![
            Arc::new(StringArray::from(vec!["a", "b", "c"])) as ArrayRef,
            Arc::new(StringArray::from(vec![Some("x"), None, Some("z")])) as ArrayRef,
        ],
        None,
    )
    .expect("map entries");
    let entries = Field::new("kv", DataType::Struct(kv_fields), false);
    let sorted_map = MapArray::try_new(
        Arc::new(entries),
        OffsetBuffer::new(vec![0_i32, 2, 2, 3].into()),
        kv,
        None,
        true,
    )
    .expect("sorted map");
    add(
        Field::new("map_sorted", sorted_map.data_type().clone(), true),
        Arc::new(sorted_map),
    );

    // List<Struct<a: Int32, inner: List<Utf8>>>.
    let inner_item = Field::new("item", DataType::Utf8, true);
    let inner = ListArray::try_new(
        Arc::new(inner_item),
        OffsetBuffer::new(vec![0_i32, 2, 2, 3].into()),
        Arc::new(StringArray::from(vec!["x", "y", "z"])),
        None,
    )
    .expect("inner list");
    let struct_fields = Fields::from(vec![
        Field::new("a", DataType::Int32, true),
        Field::new("inner", inner.data_type().clone(), true),
    ]);
    let struct_values = StructArray::try_new(
        struct_fields.clone(),
        vec![
            Arc::new(Int32Array::from(vec![1, 2, 3])) as ArrayRef,
            Arc::new(inner) as ArrayRef,
        ],
        None,
    )
    .expect("struct values");
    let nested = ListArray::try_new(
        Arc::new(Field::new("item", DataType::Struct(struct_fields), true)),
        OffsetBuffer::new(vec![0_i32, 2, 2, 3].into()),
        Arc::new(struct_values),
        None,
    )
    .expect("nested list");
    add(
        Field::new("nested_list", nested.data_type().clone(), true),
        Arc::new(nested),
    );

    // RunEndEncoded with custom child names and metadata on the values field.
    let ree_type = DataType::RunEndEncoded(
        Arc::new(Field::new("ends", DataType::Int32, false)),
        Arc::new(Field::new("vals", DataType::Utf8, true).with_metadata(meta("ree", "values"))),
    );
    let ree_data = ArrayData::builder(ree_type.clone())
        .len(3)
        .child_data(vec![
            Int32Array::from(vec![1, 2, 3]).into_data(),
            StringArray::from(vec![Some("p"), None, Some("q")]).into_data(),
        ])
        .build()
        .expect("custom REE");
    add(
        Field::new("ree_custom", ree_type, true),
        Arc::new(RunArray::<Int32Type>::from(ree_data)),
    );

    // Every timestamp unit, without and with a timezone.
    add(
        Field::new(
            "ts_s",
            DataType::Timestamp(arrow_schema::TimeUnit::Second, None),
            true,
        ),
        Arc::new(TimestampSecondArray::from(vec![Some(1), None, Some(-3)])),
    );
    add(
        Field::new(
            "ts_s_utc",
            DataType::Timestamp(arrow_schema::TimeUnit::Second, Some("UTC".into())),
            true,
        ),
        Arc::new(TimestampSecondArray::from(vec![Some(1), None, Some(-3)]).with_timezone("UTC")),
    );
    add(
        Field::new(
            "ts_ms",
            DataType::Timestamp(arrow_schema::TimeUnit::Millisecond, None),
            true,
        ),
        Arc::new(TimestampMillisecondArray::from(vec![
            Some(1),
            None,
            Some(-3),
        ])),
    );
    add(
        Field::new(
            "ts_ms_utc",
            DataType::Timestamp(arrow_schema::TimeUnit::Millisecond, Some("UTC".into())),
            true,
        ),
        Arc::new(
            TimestampMillisecondArray::from(vec![Some(1), None, Some(-3)]).with_timezone("UTC"),
        ),
    );
    add(
        Field::new(
            "ts_us",
            DataType::Timestamp(arrow_schema::TimeUnit::Microsecond, None),
            true,
        ),
        Arc::new(TimestampMicrosecondArray::from(vec![
            Some(1),
            None,
            Some(-3),
        ])),
    );
    add(
        Field::new(
            "ts_us_utc",
            DataType::Timestamp(arrow_schema::TimeUnit::Microsecond, Some("UTC".into())),
            true,
        ),
        Arc::new(
            TimestampMicrosecondArray::from(vec![Some(1), None, Some(-3)]).with_timezone("UTC"),
        ),
    );
    add(
        Field::new(
            "ts_ns",
            DataType::Timestamp(arrow_schema::TimeUnit::Nanosecond, None),
            true,
        ),
        Arc::new(TimestampNanosecondArray::from(vec![
            Some(1),
            None,
            Some(-3),
        ])),
    );
    add(
        Field::new(
            "ts_ns_utc",
            DataType::Timestamp(arrow_schema::TimeUnit::Nanosecond, Some("UTC".into())),
            true,
        ),
        Arc::new(
            TimestampNanosecondArray::from(vec![Some(1), None, Some(-3)]).with_timezone("UTC"),
        ),
    );

    // Every duration unit.
    add(
        Field::new(
            "dur_s",
            DataType::Duration(arrow_schema::TimeUnit::Second),
            true,
        ),
        Arc::new(DurationSecondArray::from(vec![Some(1), None, Some(-3)])),
    );
    add(
        Field::new(
            "dur_ms",
            DataType::Duration(arrow_schema::TimeUnit::Millisecond),
            true,
        ),
        Arc::new(DurationMillisecondArray::from(vec![
            Some(1),
            None,
            Some(-3),
        ])),
    );
    add(
        Field::new(
            "dur_us",
            DataType::Duration(arrow_schema::TimeUnit::Microsecond),
            true,
        ),
        Arc::new(DurationMicrosecondArray::from(vec![
            Some(1),
            None,
            Some(-3),
        ])),
    );
    add(
        Field::new(
            "dur_ns",
            DataType::Duration(arrow_schema::TimeUnit::Nanosecond),
            true,
        ),
        Arc::new(DurationNanosecondArray::from(vec![Some(1), None, Some(-3)])),
    );

    // Every dictionary key width.
    let keys = [Some(0), None, Some(1)];
    add(
        Field::new(
            "dict_i8",
            dictionary_column::<Int8Type>(&keys).data_type().clone(),
            true,
        ),
        dictionary_column::<Int8Type>(&keys),
    );
    add(
        Field::new(
            "dict_i16",
            dictionary_column::<Int16Type>(&keys).data_type().clone(),
            true,
        ),
        dictionary_column::<Int16Type>(&keys),
    );
    add(
        Field::new(
            "dict_i32",
            dictionary_column::<Int32Type>(&keys).data_type().clone(),
            true,
        ),
        dictionary_column::<Int32Type>(&keys),
    );
    add(
        Field::new(
            "dict_i64",
            dictionary_column::<Int64Type>(&keys).data_type().clone(),
            true,
        ),
        dictionary_column::<Int64Type>(&keys),
    );
    add(
        Field::new(
            "dict_u8",
            dictionary_column::<UInt8Type>(&keys).data_type().clone(),
            true,
        ),
        dictionary_column::<UInt8Type>(&keys),
    );
    add(
        Field::new(
            "dict_u16",
            dictionary_column::<UInt16Type>(&keys).data_type().clone(),
            true,
        ),
        dictionary_column::<UInt16Type>(&keys),
    );
    add(
        Field::new(
            "dict_u32",
            dictionary_column::<UInt32Type>(&keys).data_type().clone(),
            true,
        ),
        dictionary_column::<UInt32Type>(&keys),
    );
    add(
        Field::new(
            "dict_u64",
            dictionary_column::<UInt64Type>(&keys).data_type().clone(),
            true,
        ),
        dictionary_column::<UInt64Type>(&keys),
    );

    let (fields, columns): (Vec<Field>, Vec<ArrayRef>) = parts.into_iter().unzip();
    let schema = Arc::new(Schema::new_with_metadata(
        fields,
        meta("source", "extended"),
    ));
    let batch = RecordBatch::try_new(schema.clone(), columns).expect("extended batch");
    (schema, batch)
}

/// A `Map` scalar value for the expected-row table.
pub(super) fn map_value(
    entries: Vec<(ScalarValue, ScalarValue)>,
    key_type: PhysicalType,
    value_type: PhysicalType,
    value_nullable: bool,
) -> ScalarValue {
    ScalarValue::Map(Box::new(ScalarMap {
        key_type,
        value_type,
        value_nullable,
        entries,
    }))
}

pub(super) fn run_array<R: RunEndIndexType>(ends: &[i64]) -> RunArray<R>
where
    R::Native: TryFrom<i64>,
{
    let run_ends: PrimitiveArray<R> = ends.iter().map(|&e| R::Native::try_from(e).ok()).collect();
    let values = StringArray::from(vec![Some("p"), None, Some("q")]);
    RunArray::<R>::try_new(&run_ends, &values).expect("run array")
}

pub(super) fn rle_rows() -> Vec<Option<ScalarValue>> {
    vec![s("p"), s("p"), None, s("q"), s("q"), s("q"), s("q")]
}
