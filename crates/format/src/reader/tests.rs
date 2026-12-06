use std::ops::Range;

use crate::bitmap::Bitmap;
use crate::column::{
    BinaryBuffer, DecodedBatch, DecodedColumn, DecodedDictColumn, DecodedFlat, DecodedFlatColumn,
    DecodedList, DecodedRleColumn, DecodedStruct, FixedBinaryBuffer, MapUtf8Buffer, RawUtf8Buffer,
    Selection, Utf8Buffer,
};
use crate::types::{FormatField, FormatSchema, Interval, PhysicalType};
use crate::types::{ScalarMap, ScalarValue};

struct Utf8ColView<'a>(&'a [u32], &'a [u8]);

impl<'a> Utf8ColView<'a> {
    fn get(&self, row: usize) -> Option<&'a str> {
        let slice = crate::codec::utf8_bytes_at(self.0, self.1, row)?;
        Some(std::str::from_utf8(slice).expect("valid UTF-8"))
    }
}

fn as_utf8_view(col: &DecodedFlatColumn) -> Utf8ColView<'_> {
    let (offs, bytes) = col
        .data()
        .as_utf8_raw_parts()
        .expect("expected Utf8 or Utf8Raw");
    Utf8ColView(offs, bytes)
}

use super::eval::eval_dict_pred;
use super::plan::ResolvedSubTarget;
use super::*;
use crate::WriteProfile;
use crate::codec::ZoneValue;
use crate::format::{
    BLOCK_FLAG_CONST_EMPTY_COLLECTION, COL_FLAG_BLOOM_IN_HOT_TAIL, COLUMN_DIR_ENTRY_LEN, ChunkLoc,
    Codec, ColumnDirEntry, FLAG_HOT_TAIL_LZ4, FLAG_HOT_TAIL_ZSTD, LAZY_INDEX_ENTRY_LEN,
    LazyIndexEntry, LazyIndexKind, MAX_BATCH_DECODED_BYTES, POSTSCRIPT_LEN, Postscript,
    decode_block_dir_soa, decode_rg_dir_soa, encode_block_dir_soa, encode_rg_dir_soa,
};
use crate::io::{SimulatedS3Config, SimulatedS3Reader, SliceReader};
use crate::payload::pack::{ChunkPackBuilder, PackWriteOptions};
use crate::payload::{FlatPayloadRefs, PayloadRefRow, decode_payload_refs_flat};
use crate::writer::{
    CetraWriter, L0_PAYLOAD_DIR_MAGIC, WriteOptions, test_scores_write_options,
    test_spans_write_options, test_traces_write_options,
};

fn test_pack_opts() -> PackWriteOptions {
    PackWriteOptions {
        #[cfg(miri)]
        codec: Codec::Lz4,
        #[cfg(not(miri))]
        codec: Codec::Zstd,
        zstd_level: 3,
        target_frame_raw_bytes: 16 * 1024,
        enable_trigram_skip: true,
        compress_toc_lz4: true,
        write_threads: 1,
        ..PackWriteOptions::default()
    }
}

fn make_spans_schema() -> Arc<FormatSchema> {
    FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
        FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
        FormatField::new("name", PhysicalType::Utf8, false),
        FormatField::new("status_code", PhysicalType::Utf8, false),
        FormatField::new("model", PhysicalType::Utf8, true),
        FormatField::new("session_id", PhysicalType::Utf8, true),
        FormatField::new("user_id", PhysicalType::Utf8, true),
        FormatField::new(
            "cost_usd",
            PhysicalType::Decimal128 {
                precision: 38,
                scale: 18,
            },
            true,
        ),
        FormatField::new("latency_ms", PhysicalType::Float64, true),
        FormatField::new("is_error", PhysicalType::Bool, false),
        FormatField::new(
            "tags",
            PhysicalType::List(Box::new(PhysicalType::Utf8)),
            true,
        ),
        FormatField::new("attributes", PhysicalType::map_utf8(), true),
        FormatField::new(
            "events",
            PhysicalType::List(Box::new(PhysicalType::Struct(vec![
                FormatField::new("time", PhysicalType::timestamp_utc(), false),
                FormatField::new("name", PhysicalType::Utf8, false),
                FormatField::new("attributes", PhysicalType::Utf8, true),
            ]))),
            true,
        ),
        FormatField::new(
            "links",
            PhysicalType::List(Box::new(PhysicalType::Struct(vec![
                FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
                FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
                FormatField::new("attributes", PhysicalType::Utf8, true),
            ]))),
            true,
        ),
        FormatField::new("input", PhysicalType::Utf8, true),
        FormatField::new("output", PhysicalType::Utf8, true),
    ])
    .unwrap()
}

fn make_spans_batch(schema: &Arc<FormatSchema>, start_row: usize, count: usize) -> DecodedBatch {
    let mut trace_ids = Vec::with_capacity(count);
    let mut span_ids = Vec::with_capacity(count);
    let mut start_times = Vec::with_capacity(count);
    let mut names = Vec::with_capacity(count);
    let mut status_codes = Vec::with_capacity(count);
    let mut models = Vec::with_capacity(count);
    let mut session_ids = Vec::with_capacity(count);
    let mut user_ids = Vec::with_capacity(count);
    let mut costs = Vec::with_capacity(count);
    let mut latencies = Vec::with_capacity(count);
    let mut is_errors = Vec::with_capacity(count);

    let mut tag_offsets = vec![0u32];
    let mut tag_items = Vec::new();
    let mut map_offsets = vec![0u32];
    let mut map_keys = Vec::new();
    let mut map_vals = Vec::new();
    let mut map_val_valid = Vec::new();
    let mut ev_offsets = vec![0u32];
    let mut ev_times = Vec::new();
    let mut ev_names = Vec::new();
    let mut ev_attrs = Vec::new();
    let mut lk_offsets = vec![0u32];
    let mut lk_tids = Vec::new();
    let mut lk_sids = Vec::new();
    let mut lk_attrs = Vec::new();
    let mut inputs = Vec::with_capacity(count);
    let mut outputs = Vec::with_capacity(count);

    for i in 0..count {
        let r = start_row + i;
        let mut tid = [0u8; 16];
        tid[0..8].copy_from_slice(&((r / 4) as u64).to_be_bytes());
        tid[15] = 0xAA;
        trace_ids.push(tid);

        let mut sid = [0u8; 8];
        sid.copy_from_slice(&(r as u64).to_be_bytes());
        span_ids.push(sid);

        start_times.push(1_700_000_000_000_000_000i64 + (r as i64) * 1_000_000);
        names.push(if r.is_multiple_of(10) {
            "llm.completion".to_owned()
        } else if r.is_multiple_of(3) {
            "tool.execute".to_owned()
        } else {
            "agent.step".to_owned()
        });
        status_codes.push(if r.is_multiple_of(7) { "ERROR" } else { "OK" });
        models.push(if r.is_multiple_of(2) {
            "gpt-4o"
        } else {
            "claude-3-5-sonnet"
        });
        session_ids.push(format!("sess_{}", r / 8));
        user_ids.push(format!("user_{}", r % 5));
        costs.push((r as i128 + 1) * 25_000_000_000_000);
        latencies.push(if r.is_multiple_of(29) {
            f64::NAN
        } else if r.is_multiple_of(17) {
            -0.0
        } else {
            (r % 500) as f64 * 1.25
        });
        is_errors.push(r.is_multiple_of(7));

        tag_items.push("prod");
        if r.is_multiple_of(2) {
            tag_items.push("streaming");
        }
        tag_offsets.push(tag_items.len() as u32);

        // Shredded hot keys (> 50% presence) + rare key.
        map_keys.push("customer_id".to_owned());
        map_vals.push(format!("cust_{}", r % 12));
        map_val_valid.push(true);
        map_keys.push("env".to_owned());
        map_vals.push("production".to_owned());
        map_val_valid.push(true);
        if r.is_multiple_of(50) {
            map_keys.push(format!("rare_{r}"));
            map_vals.push("v".to_owned());
            map_val_valid.push(true);
        }
        map_offsets.push(map_keys.len() as u32);

        if r.is_multiple_of(3) {
            ev_times.push(1_700_000_000_000_000_000i64 + r as i64);
            ev_names.push("token");
            ev_attrs.push("{\"count\":1}");
        }
        ev_offsets.push(ev_times.len() as u32);

        if r.is_multiple_of(5) {
            lk_tids.push(tid);
            lk_sids.push(sid);
            lk_attrs.push("{\"rel\":\"parent\"}");
        }
        lk_offsets.push(lk_tids.len() as u32);

        if r.is_multiple_of(4) {
            inputs.push(format!("short prompt {r}"));
        } else {
            let p0 = format!(
                "{{\"role\":\"system\",\"content\":\"{}\"}}",
                "S".repeat(280)
            );
            let p1 = format!(
                "{{\"role\":\"user\",\"content\":\"row {r} {}\"}}",
                "U".repeat(300)
            );
            inputs.push(format!("[{p0},{p1}]"));
        }
        outputs.push(format!(
            "{{\"answer\":\"response for row {r} {}\"}}",
            "R".repeat(300)
        ));
    }

    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let sess_refs: Vec<&str> = session_ids.iter().map(String::as_str).collect();
    let user_refs: Vec<&str> = user_ids.iter().map(String::as_str).collect();
    let mk_refs: Vec<&str> = map_keys.iter().map(String::as_str).collect();
    let mv_refs: Vec<&str> = map_vals.iter().map(String::as_str).collect();
    let in_refs: Vec<&str> = inputs.iter().map(String::as_str).collect();
    let out_refs: Vec<&str> = outputs.iter().map(String::as_str).collect();

    let cols = vec![
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::FixedSizeBinary(
                    FixedBinaryBuffer::try_new(16, trace_ids.into_flattened()).unwrap(),
                ),
                None,
            )
            .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::FixedSizeBinary(
                    FixedBinaryBuffer::try_new(8, span_ids.into_flattened()).unwrap(),
                ),
                None,
            )
            .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Timestamp {
                    values: start_times,
                    unit: crate::types::TimeUnit::Nanosecond,
                    tz: Some("UTC".to_owned()),
                },
                None,
            )
            .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(name_refs).unwrap()),
                None,
            )
            .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(status_codes).unwrap()),
                None,
            )
            .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(models).unwrap()),
                None,
            )
            .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(sess_refs).unwrap()),
                None,
            )
            .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(user_refs).unwrap()),
                None,
            )
            .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Decimal128 {
                    values: costs,
                    precision: 38,
                    scale: 18,
                },
                None,
            )
            .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::Float64(latencies), None).unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::Bool(Bitmap::from_bools(&is_errors)), None)
                .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: PhysicalType::Utf8,
                    offsets: tag_offsets,
                    values: Box::new(DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(tag_items).unwrap()),
                            None,
                        )
                        .unwrap(),
                    )),
                })),
                None,
            )
            .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::MapUtf8(Box::new(
                    MapUtf8Buffer::try_new(
                        map_offsets,
                        RawUtf8Buffer::try_from_slices(mk_refs).unwrap(),
                        RawUtf8Buffer::try_from_slices(mv_refs).unwrap(),
                        None,
                    )
                    .unwrap(),
                )),
                None,
            )
            .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: PhysicalType::Struct(vec![
                        FormatField::new("time", PhysicalType::timestamp_utc(), false),
                        FormatField::new("name", PhysicalType::Utf8, false),
                        FormatField::new("attributes", PhysicalType::Utf8, true),
                    ]),
                    offsets: ev_offsets,
                    values: Box::new(DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Struct(Box::new(DecodedStruct {
                                fields: vec![
                                    FormatField::new("time", PhysicalType::timestamp_utc(), false),
                                    FormatField::new("name", PhysicalType::Utf8, false),
                                    FormatField::new("attributes", PhysicalType::Utf8, true),
                                ],
                                row_count: ev_times.len(),
                                columns: vec![
                                    DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::Timestamp {
                                                values: ev_times,
                                                unit: crate::types::TimeUnit::Nanosecond,
                                                tz: Some("UTC".to_owned()),
                                            },
                                            None,
                                        )
                                        .unwrap(),
                                    ),
                                    DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::Utf8Raw(
                                                RawUtf8Buffer::try_from_slices(ev_names).unwrap(),
                                            ),
                                            None,
                                        )
                                        .unwrap(),
                                    ),
                                    DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::Utf8Raw(
                                                RawUtf8Buffer::try_from_slices(ev_attrs).unwrap(),
                                            ),
                                            None,
                                        )
                                        .unwrap(),
                                    ),
                                ],
                            })),
                            None,
                        )
                        .unwrap(),
                    )),
                })),
                None,
            )
            .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::List(Box::new(DecodedList {
                    item_type: PhysicalType::Struct(vec![
                        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
                        FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
                        FormatField::new("attributes", PhysicalType::Utf8, true),
                    ]),
                    offsets: lk_offsets,
                    values: Box::new(DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Struct(Box::new(DecodedStruct {
                                fields: vec![
                                    FormatField::new(
                                        "trace_id",
                                        PhysicalType::fixed_bytes16(),
                                        false,
                                    ),
                                    FormatField::new(
                                        "span_id",
                                        PhysicalType::fixed_bytes8(),
                                        false,
                                    ),
                                    FormatField::new("attributes", PhysicalType::Utf8, true),
                                ],
                                row_count: lk_attrs.len(),
                                columns: vec![
                                    DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::FixedSizeBinary(
                                                FixedBinaryBuffer::try_new(
                                                    16,
                                                    lk_tids.into_flattened(),
                                                )
                                                .unwrap(),
                                            ),
                                            None,
                                        )
                                        .unwrap(),
                                    ),
                                    DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::FixedSizeBinary(
                                                FixedBinaryBuffer::try_new(
                                                    8,
                                                    lk_sids.into_flattened(),
                                                )
                                                .unwrap(),
                                            ),
                                            None,
                                        )
                                        .unwrap(),
                                    ),
                                    DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::Utf8Raw(
                                                RawUtf8Buffer::try_from_slices(lk_attrs).unwrap(),
                                            ),
                                            None,
                                        )
                                        .unwrap(),
                                    ),
                                ],
                            })),
                            None,
                        )
                        .unwrap(),
                    )),
                })),
                None,
            )
            .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(in_refs).unwrap()),
                None,
            )
            .unwrap(),
        ),
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(out_refs).unwrap()),
                None,
            )
            .unwrap(),
        ),
    ];

    DecodedBatch::try_new_all(Arc::clone(schema), cols, count).unwrap()
}

fn concat_scanned_batches(schema: &Arc<FormatSchema>, batches: &[DecodedBatch]) -> DecodedBatch {
    if batches.is_empty() {
        return DecodedBatch::empty(Arc::clone(schema));
    }
    let refs: Vec<&DecodedBatch> = batches.iter().collect();
    DecodedBatch::concat(Arc::clone(schema), &refs).unwrap()
}

#[test]
fn end_to_end_roundtrip_spans_traces_scores_l0_and_l1() {
    // 1. Spans (multi-batch, L0Fast & L1Compact with small RG/MB sizes to exercise multi-RG streaming).
    let spans_schema = make_spans_schema();
    let b0 = make_spans_batch(&spans_schema, 0, 140);
    let b1 = make_spans_batch(&spans_schema, 140, 110);
    let expected_spans = DecodedBatch::concat(Arc::clone(&spans_schema), &[&b0, &b1]).unwrap();

    for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
        let mut opts = test_spans_write_options(profile);
        opts.sort_cols = vec![2, 0];
        opts.row_group_size = 128;
        opts.mini_block_size = 64;

        let mut resolver = InMemoryPackResolver::new();
        let mut file_bytes = Vec::new();
        let stats = if profile == WriteProfile::L1Compact {
            let pack_id = [0x11u8; 16];
            opts.pack_id = Some(pack_id);
            let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
            let mut writer = CetraWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&spans_schema),
                opts,
                Some(&mut pb),
            )
            .unwrap();
            writer.write_batch(&b0).unwrap();
            writer.write_batch(&b1).unwrap();
            let stats = writer.finish().unwrap();
            let mut pack_bytes = Vec::new();
            pb.finish(&mut pack_bytes).unwrap();
            resolver.insert_bytes(pack_id, pack_bytes).unwrap();
            stats
        } else {
            let mut writer = CetraWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&spans_schema),
                opts,
                None,
            )
            .unwrap();
            writer.write_batch(&b0).unwrap();
            writer.write_batch(&b1).unwrap();
            writer.finish().unwrap()
        };

        assert_eq!(stats.row_count, 250);
        assert_eq!(stats.num_row_groups, 2);

        let reader = CetraReader::open(
            Arc::new(SliceReader::new(file_bytes)),
            Some(Arc::new(resolver)),
        )
        .unwrap();
        reader.verify_full().unwrap();

        let got = reader.scan(&ScanRequest::default()).unwrap();
        let actual = concat_scanned_batches(&spans_schema, &got);
        assert_eq!(actual.num_rows(), expected_spans.num_rows());
        for c in 0..spans_schema.len() {
            assert!(
                actual
                    .column(c)
                    .unwrap()
                    .semantic_eq(expected_spans.column(c).unwrap()),
                "spans roundtrip mismatch at col {c} ({}) for {profile:?}",
                spans_schema.fields()[c].name
            );
        }
    }

    // 2. Traces table roundtrip (L0Fast & L1Compact).
    let traces_schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("session_id", PhysicalType::Utf8, true),
        FormatField::new("user_id", PhysicalType::Utf8, true),
        FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
        FormatField::new("duration_ns", PhysicalType::Int64, false),
        FormatField::new(
            "total_cost",
            PhysicalType::Decimal128 {
                precision: 38,
                scale: 18,
            },
            true,
        ),
        FormatField::new("metadata", PhysicalType::map_utf8(), true),
    ])
    .unwrap();
    let n = 64;
    let tids: Vec<[u8; 16]> = (0..n).map(|i| [i as u8; 16]).collect();
    let sess: Vec<&str> = (0..n)
        .map(|i| if i % 2 == 0 { "s0" } else { "s1" })
        .collect();
    let users: Vec<&str> = (0..n)
        .map(|i| if i % 3 == 0 { "u0" } else { "u1" })
        .collect();
    let ts: Vec<i64> = (0..n).map(|i| 1_000_000 + i as i64 * 10).collect();
    let dur: Vec<i64> = (0..n).map(|i| 500 + i as i64).collect();
    let cost: Vec<i128> = (0..n).map(|i| 1000 + i as i128).collect();
    let trace_batch = DecodedBatch::try_new_all(
        Arc::clone(&traces_schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, tids.into_flattened()).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(sess).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(users).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: ts,
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(dur), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Decimal128 {
                        values: cost,
                        precision: 38,
                        scale: 18,
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::try_new_const(
                ScalarValue::Map(Box::new(ScalarMap {
                    key_type: PhysicalType::Utf8,
                    value_type: PhysicalType::Utf8,
                    value_nullable: true,
                    entries: Vec::new(),
                })),
                n,
            )
            .unwrap(),
        ],
        n,
    )
    .unwrap();

    for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
        let opts = test_traces_write_options(profile);
        let mut buf = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut buf),
            Arc::clone(&traces_schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&trace_batch).unwrap();
        w.finish().unwrap();
        let r = CetraReader::open(Arc::new(SliceReader::new(buf)), None).unwrap();
        r.verify_full().unwrap();
        let got = concat_scanned_batches(&traces_schema, &r.scan(&ScanRequest::default()).unwrap());
        for c in 0..traces_schema.len() {
            assert!(
                got.column(c)
                    .unwrap()
                    .semantic_eq(trace_batch.column(c).unwrap())
            );
        }
    }

    // 3. Scores table roundtrip (L0Fast & L1Compact).
    let scores_schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("score_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("timestamp", PhysicalType::timestamp_utc(), false),
        FormatField::new("name", PhysicalType::Utf8, false),
        FormatField::new("value", PhysicalType::Float64, false),
        FormatField::new("date", PhysicalType::Date32, false),
        FormatField::new("window", PhysicalType::Interval, true),
        FormatField::new("raw_bytes", PhysicalType::Binary, true),
    ])
    .unwrap();
    let sc_tids: Vec<[u8; 16]> = (0..n).map(|i| [i as u8; 16]).collect();
    let sc_ids: Vec<[u8; 16]> = (0..n).map(|i| [(i + 100) as u8; 16]).collect();
    let sc_ts: Vec<i64> = (0..n).map(|i| 5_000_000 + i as i64).collect();
    let sc_names = vec!["faithfulness"; n];
    let sc_vals: Vec<f64> = (0..n).map(|i| (i as f64) * 0.01).collect();
    let sc_dates: Vec<i32> = vec![19_800; n];
    let sc_ivs: Vec<Interval> = vec![
        Interval {
            months: 0,
            days: 1,
            nanos: 100,
        };
        n
    ];
    let sc_bins: Vec<&[u8]> = vec![b"\x01\x02\x03"; n];
    let scores_batch = DecodedBatch::try_new_all(
        Arc::clone(&scores_schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, sc_tids.into_flattened()).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, sc_ids.into_flattened()).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: sc_ts,
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(sc_names).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Float64(sc_vals), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Date32(sc_dates), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Interval(sc_ivs), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(BinaryBuffer::try_from_slices(sc_bins).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
        let opts = test_scores_write_options(profile);
        let mut buf = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut buf),
            Arc::clone(&scores_schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&scores_batch).unwrap();
        w.finish().unwrap();
        let r = CetraReader::open(Arc::new(SliceReader::new(buf)), None).unwrap();
        r.verify_full().unwrap();
        let got = concat_scanned_batches(&scores_schema, &r.scan(&ScanRequest::default()).unwrap());
        for c in 0..scores_schema.len() {
            assert!(
                got.column(c)
                    .unwrap()
                    .semantic_eq(scores_batch.column(c).unwrap())
            );
        }
    }
}

#[test]
fn cold_open_is_1_get_and_point_lookup_is_le_2_gets_on_simulated_s3() {
    // Build a > 2 MiB L0Fast file across multiple RGs using incompressible ASCII payloads
    // so byte 0 and the Hot Tail lie in separate 1 MiB S3 ReadCache blocks!
    let schema = make_spans_schema();
    let mut opts = test_spans_write_options(WriteProfile::L0Fast);
    opts.sort_cols = vec![2, 0];
    opts.row_group_size = 512;
    opts.mini_block_size = 256;

    let mut base_b0 = make_spans_batch(&schema, 0, 1024);
    let mut base_b1 = make_spans_batch(&schema, 1024, 1024);

    let make_incompressible_col = |seed_base: u64, count: usize| -> DecodedColumn {
        let mut rng = seed_base;
        let mut vals = Vec::with_capacity(count);
        for _ in 0..count {
            let mut s = String::with_capacity(1400);
            for _ in 0..1400 {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                s.push((b'!' + ((rng >> 56) as u8 % 90)) as char);
            }
            vals.push(s);
        }
        let refs: Vec<&str> = vals.iter().map(String::as_str).collect();
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(refs).unwrap()),
                None,
            )
            .unwrap(),
        )
    };
    let replace_input = |batch: DecodedBatch, seed: u64| -> DecodedBatch {
        let (sc, mut cols, raw_len, sel) = batch.into_parts();
        cols[15] = Arc::new(make_incompressible_col(seed, raw_len));
        DecodedBatch::try_new_shared(sc, cols, raw_len, sel).unwrap()
    };
    base_b0 = replace_input(base_b0, 0x1111_2222_3333_4444);
    base_b1 = replace_input(base_b1, 0x5555_6666_7777_8888);

    let mut file_bytes = Vec::new();
    let mut writer = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    writer.write_batch(&base_b0).unwrap();
    writer.write_batch(&base_b1).unwrap();
    writer.finish().unwrap();
    assert!(
        file_bytes.len() > 2 * 1024 * 1024,
        "expected > 2 MiB file, got {}",
        file_bytes.len()
    );

    let s3 = Arc::new(
        SimulatedS3Reader::from_bytes(file_bytes, SimulatedS3Config::default())
            .with_remote_hint(true),
    );

    // 1. Cold open must be strictly 1 GET!
    let reader = CetraReader::open(s3.clone(), None).unwrap();
    assert_eq!(s3.counters().gets, 1, "cold open must take exactly 1 GET");
    assert!(
        (reader.meta().col_dir[0].col_flags & COL_FLAG_BLOOM_IN_HOT_TAIL) != 0,
        "trace_id bloom must reside in Hot Tail"
    );

    // 2. Absent trace_id lookup must prune via Hot Bloom with 0 extra GETs!
    let absent_tid = [0xFFu8; 16];
    let absent_res = reader
        .scan(&ScanRequest {
            id_lookups: vec![IdLookup::eq("trace_id", absent_tid)],
            ..ScanRequest::default()
        })
        .unwrap();
    assert!(absent_res.is_empty());
    assert_eq!(
        s3.counters().gets,
        1,
        "absent trace_id must use 0 extra GETs"
    );

    // 3. Present trace_id point lookup (full SELECT * on L0Fast) -> total GETs <= 2!
    let target_row = 1200usize;
    let mut target_tid = [0u8; 16];
    target_tid[0..8].copy_from_slice(&((target_row / 4) as u64).to_be_bytes());
    target_tid[15] = 0xAA;

    let res = reader
        .scan(&ScanRequest {
            id_lookups: vec![IdLookup::eq("trace_id", target_tid)],
            coalesce_mode: CoalesceMode::Auto,
            ..ScanRequest::default()
        })
        .unwrap();
    let total_gets = s3.counters().gets;
    assert!(
        total_gets <= 2,
        "cold open + point lookup must be <= 2 GETs, got {total_gets}"
    );
    let out = concat_scanned_batches(&schema, &res);
    assert_eq!(out.num_rows(), 4);
}

#[test]
fn late_materialization_skips_wide_columns_on_empty_filter() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
        FormatField::new("status_code", PhysicalType::Utf8, false),
        FormatField::new("attributes", PhysicalType::map_utf8(), true),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let mut opts = test_spans_write_options(WriteProfile::L0Fast);
    opts.payload_cols = vec!["input".to_owned()];
    opts.row_group_size = 4096;
    opts.mini_block_size = 2048;

    let n = 4096usize;
    let tids: Vec<[u8; 16]> = (0..n).map(|i| [(i & 0xFF) as u8; 16]).collect();
    let ts: Vec<i64> = (0..n).map(|i| 1_000_000 + i as i64).collect();
    let status: Vec<&str> = (0..n)
        .map(|i| if i % 2 == 0 { "OK" } else { "ERR" })
        .collect();
    let mut map_offsets = vec![0u32];
    let mut map_keys = Vec::new();
    let mut map_vals = Vec::new();
    for i in 0..n {
        map_keys.push("k");
        map_vals.push(if i % 2 == 0 { "a" } else { "b" });
        map_offsets.push((i + 1) as u32);
    }
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let inputs: Vec<String> = (0..n)
        .map(|i| {
            let mut s = format!("payload_{i}_");
            for _ in 0..700 {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                s.push((b'!' + ((rng >> 56) as u8 % 90)) as char);
            }
            s
        })
        .collect();
    let in_refs: Vec<&str> = inputs.iter().map(String::as_str).collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, tids.into_flattened()).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: ts,
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(status).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::MapUtf8(Box::new(
                        MapUtf8Buffer::try_new(
                            map_offsets,
                            RawUtf8Buffer::try_from_slices(map_keys).unwrap(),
                            RawUtf8Buffer::try_from_slices(map_vals).unwrap(),
                            None,
                        )
                        .unwrap(),
                    )),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(in_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();
    assert!(file_bytes.len() > 2 * 1024 * 1024);

    let s3 = Arc::new(SimulatedS3Reader::from_bytes(
        file_bytes,
        SimulatedS3Config::default(),
    ));
    let reader = CetraReader::open(s3.clone(), None).unwrap();
    let rg0 = &reader.meta().rg_dir[0];
    let core_end = rg0.core_offset + u64::from(rg0.core_len);
    assert!(core_end < 1024 * 1024);

    s3.reset_counters();
    // Phase 1 actually reads and evaluates `start_time == 1_000_000` (even row -> "OK") AND `status_code == "ERR"`,
    // so both mini-blocks pass zone maps on `start_time` (row 1_000_000 in mb0) / or `start_time == 1_000_000` passes mb0,
    // evaluates Phase 1 to 0 rows, and MUST NOT read WideRow `attributes` or ExternalPayload `input`!
    let res = reader
        .scan(&ScanRequest {
            projection: None,
            predicates: vec![
                Predicate::new(
                    "start_time",
                    ZonePred::Eq(ZoneValue::TimestampNs(1_000_000)),
                ),
                Predicate::new(
                    "status_code",
                    ZonePred::Eq(ZoneValue::Bytes(b"ERR".to_vec())),
                ),
            ],
            coalesce_mode: CoalesceMode::Scan,
            ..ScanRequest::default()
        })
        .unwrap();
    assert!(res.is_empty());
    assert!(
        s3.counters().bytes_requested <= u64::from(rg0.core_len) + 64,
        "late materialization must NOT fetch WideRow/L0Payload when Phase 1 yields 0 rows; requested {}",
        s3.counters().bytes_requested
    );

    // Verify `projection = Some(vec![])` emits exact active row count without reading WideRow/ExternalPayload!
    s3.reset_counters();
    let count_batches = reader
        .scan(&ScanRequest {
            projection: Some(vec![]),
            time_range: TimeRange::new("start_time", Some(1_000_010), Some(1_000_059)),
            coalesce_mode: CoalesceMode::Scan,
            ..ScanRequest::default()
        })
        .unwrap();
    let total_active: usize = count_batches.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(total_active, 50);
    assert!(
        s3.counters().bytes_requested <= u64::from(rg0.core_len) + 128,
        "projection=Some(vec![]) must only read Core filter blocks, requested {} bytes",
        s3.counters().bytes_requested
    );
}

#[test]
fn shredded_map_key_query_reads_only_subcolumn_and_skips_residual() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("attributes", PhysicalType::map_utf8(), true),
    ])
    .unwrap();

    let n = 128usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let mut map_offsets = vec![0u32];
    let mut map_keys = Vec::new();
    let mut map_vals = Vec::new();
    let big_rare = "R".repeat(4096);
    for i in 0..n {
        map_keys.push("customer_id".to_owned());
        map_vals.push(format!("cust_{}", i % 8));
        map_keys.push(format!("rare_key_{i}"));
        map_vals.push(big_rare.clone());
        map_offsets.push(map_keys.len() as u32);
    }
    let mk_refs: Vec<&str> = map_keys.iter().map(String::as_str).collect();
    let mv_refs: Vec<&str> = map_vals.iter().map(String::as_str).collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::MapUtf8(Box::new(
                        MapUtf8Buffer::try_new(
                            map_offsets,
                            RawUtf8Buffer::try_from_slices(mk_refs).unwrap(),
                            RawUtf8Buffer::try_from_slices(mv_refs).unwrap(),
                            None,
                        )
                        .unwrap(),
                    )),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let opts = test_spans_write_options(WriteProfile::L1Compact);
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let s3 = Arc::new(SimulatedS3Reader::from_bytes(
        file_bytes,
        SimulatedS3Config::default(),
    ));
    let reader = CetraReader::open(s3.clone(), None).unwrap();
    let sm = &reader.meta().schema_meta.shredded_maps[0];
    let cust_entry = sm.keys.iter().find(|k| k.key == "customer_id").unwrap();
    assert_eq!(cust_entry.residual_count, 0);

    let residual_blk = reader.meta().rg_blocks(1, 0)[0];
    let sub_blk = reader.meta().rg_blocks(cust_entry.sub_col_idx as usize, 0)[0];
    assert!(residual_blk.stored_len > 0);
    assert!(sub_blk.offset < reader.meta().rg_dir[0].wide_offset);

    s3.reset_counters();
    let res = reader
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            map_projections: HashMap::from([(
                "attributes".to_owned(),
                MapReadMode::Keys(vec!["customer_id".to_owned()]),
            )]),
            predicates: vec![Predicate::map_key(
                "attributes",
                "customer_id",
                ZonePred::Eq(ZoneValue::Bytes(b"cust_3".to_vec())),
            )],
            coalesce_mode: CoalesceMode::Scan,
            ..ScanRequest::default()
        })
        .unwrap();

    let expected_max_bytes = u64::from(reader.meta().rg_dir[0].core_len) + 64;
    assert!(
        s3.counters().bytes_requested <= expected_max_bytes,
        "expected <= {expected_max_bytes} requested (skipping residual {} B), got {}",
        residual_blk.stored_len,
        s3.counters().bytes_requested
    );

    let out = concat_scanned_batches(&schema, &res);
    assert_eq!(out.num_rows(), n / 8);
    let got_col = out.column(1).unwrap().materialize().unwrap();
    for r in 0..out.num_rows() {
        let ScalarValue::Map(m) = got_col.get_scalar(r).unwrap() else {
            panic!("expected Map");
        };
        assert_eq!(
            m.entries,
            vec![(
                ScalarValue::Utf8("customer_id".to_owned()),
                ScalarValue::Utf8("cust_3".to_owned()),
            )]
        );
    }
}

#[test]
fn substring_search_e2e_inline_pack_boundary_and_spans_name() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("name", PhysicalType::Utf8, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.narrow_trigram_cols = vec!["name".to_owned()];
    let pack_id = [0x33u8; 16];
    opts.pack_id = Some(pack_id);

    let n = 2048usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let mut names = Vec::with_capacity(n);
    let mut inputs = Vec::with_capacity(n);

    // Encode each row's unique token in a base-4 alphabet (`0..3`) so the
    // column stays high-NDV (`>50%` distinct, avoiding Dict) and exceeds the
    // 2560 B compressed size floor for NarrowTrigram, while keeping total
    // unique trigrams small enough that trigram bloom density stays <= 0.50.
    let base4 = |mut v: usize| -> String {
        let mut s = String::with_capacity(8);
        for _ in 0..8 {
            s.push((b'0' + (v & 3) as u8) as char);
            v >>= 2;
        }
        s
    };

    for i in 0..n {
        names.push(if i == 7 {
            format!("agent.SPECIAL_SPAN_TOKEN_{i}_padding_abcdef1234567890")
        } else {
            let a = base4(i.wrapping_mul(2654435761) >> 16);
            let b = base4(i.wrapping_mul(1597334677) >> 16);
            let c = base4(i);
            format!("worker.op_{c}_svc_{a}_reg_{b}_xyz")
        });

        if i == 2 {
            inputs.push("inline TINY_NEEDLE_MATCH ok".to_owned());
        } else if i == 11 {
            let left = format!("\"{}BOUNDARY_\"", "a".repeat(270));
            let right = format!("\"SPLIT_TOKEN{}\"", "b".repeat(270));
            inputs.push(format!("[{left},{right}]"));
        } else {
            inputs.push(format!("[{{\"m\":\"{}noise_{i}\"}}]", "n".repeat(300)));
        }
    }

    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let in_refs: Vec<&str> = inputs.iter().map(String::as_str).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(name_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(in_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut file_bytes = Vec::new();
    let mut writer = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        Some(&mut pb),
    )
    .unwrap();
    writer.write_batch(&batch).unwrap();
    writer.finish().unwrap();
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    let mut resolver = InMemoryPackResolver::new();
    resolver.insert_bytes(pack_id, pack_bytes).unwrap();
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes)),
        Some(Arc::new(resolver)),
    )
    .unwrap();
    assert!(
        (reader.meta().col_dir[1].col_flags & COL_FLAG_HAS_TRIGRAM_INDEX) != 0,
        "high-NDV spans.name must receive NarrowTrigram index"
    );

    // 1. Inline match
    let res_inline = reader
        .scan(&ScanRequest {
            substrings: vec![vec![SubstringQuery::like("input", "TINY_NEEDLE_MATCH")]],
            ..ScanRequest::default()
        })
        .unwrap();
    let out_inline = concat_scanned_batches(&schema, &res_inline);
    assert_eq!(out_inline.num_rows(), 1);
    assert_eq!(
        out_inline.column(0).unwrap().get_scalar(0).unwrap(),
        ScalarValue::Int64(2)
    );

    // 2. Cross-chunk boundary match straddling structural JSON comma boundary
    let res_boundary = reader
        .scan(&ScanRequest {
            substrings: vec![vec![SubstringQuery::ilike(
                "input",
                "boundary_\",\"split_token",
            )]],
            ..ScanRequest::default()
        })
        .unwrap();
    let out_boundary = concat_scanned_batches(&schema, &res_boundary);
    assert_eq!(out_boundary.num_rows(), 1);
    assert_eq!(
        out_boundary.column(0).unwrap().get_scalar(0).unwrap(),
        ScalarValue::Int64(11)
    );

    // 3. Narrow `spans.name` trigram-indexed substring search
    let res_name = reader
        .scan(&ScanRequest {
            substrings: vec![vec![SubstringQuery::ilike("name", "special_span_token_7")]],
            ..ScanRequest::default()
        })
        .unwrap();
    let out_name = concat_scanned_batches(&schema, &res_name);
    assert_eq!(out_name.num_rows(), 1);
    assert_eq!(
        out_name.column(0).unwrap().get_scalar(0).unwrap(),
        ScalarValue::Int64(7)
    );
}

#[test]
fn empty_file_desc_limit_and_column_encoding_passthrough() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("ts", PhysicalType::timestamp_utc(), false),
        FormatField::new("const_col", PhysicalType::Utf8, false),
        FormatField::new("rle_col", PhysicalType::Int64, false),
        FormatField::new("dict_col", PhysicalType::Utf8, false),
    ])
    .unwrap();

    // 1. Empty 0-row file roundtrip.
    let mut empty_bytes = Vec::new();
    let w_empty = CetraWriter::new(
        std::io::Cursor::new(&mut empty_bytes),
        Arc::clone(&schema),
        WriteOptions::default(),
        None,
    )
    .unwrap();
    let stats_empty = w_empty.finish().unwrap();
    assert_eq!(stats_empty.row_count, 0);
    let r_empty = CetraReader::open(Arc::new(SliceReader::new(empty_bytes)), None).unwrap();
    r_empty.verify_full().unwrap();
    assert!(r_empty.scan(&ScanRequest::default()).unwrap().is_empty());

    // 2. Multi-RG DESC + LIMIT + Const/Rle/Dict pass-through.
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.sort_cols = vec![0];
    opts.row_group_size = 32;
    opts.mini_block_size = 16;

    let n = 64usize;
    let ts: Vec<i64> = (0..n as i64).map(|i| 10_000 + i).collect();
    let rle = DecodedRleColumn::try_new(
        Arc::new(DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![100, 200]), None).unwrap()),
        vec![32, 64],
    )
    .unwrap();
    let dict_vals: Vec<&str> = (0..n)
        .map(|i| match i % 3 {
            0 => "alpha",
            1 => "beta",
            _ => "gamma",
        })
        .collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: ts,
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::try_new_const(ScalarValue::Utf8("constant_tag".to_owned()), n).unwrap(),
            DecodedColumn::Rle(rle),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(dict_vals).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();
    let batches = reader
        .scan(&ScanRequest {
            sort_desc_hint: true,
            limit: Some(5),
            ..ScanRequest::default()
        })
        .unwrap();
    let total: usize = batches.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(total, 5);
    assert!(matches!(
        batches[0].column(1).unwrap(),
        DecodedColumn::Const { .. }
    ));
    assert!(matches!(
        batches[0].column(2).unwrap(),
        DecodedColumn::Const { .. } | DecodedColumn::Rle(_)
    ));
    assert!(matches!(
        batches[0].column(3).unwrap(),
        DecodedColumn::Dict(_)
    ));
    let got_desc = concat_scanned_batches(&schema, &batches);
    let got_ts: Vec<i64> = (0..5)
        .map(
            |r| match got_desc.column(0).unwrap().get_scalar(r).unwrap() {
                ScalarValue::Timestamp { value, .. } => value,
                other => panic!("unexpected ts {other:?}"),
            },
        )
        .collect();
    assert_eq!(got_ts, vec![10_059, 10_060, 10_061, 10_062, 10_063]);
}

#[test]
fn desc_limit_returns_exact_newest_timestamps_on_20k_sorted_file() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("ts", PhysicalType::timestamp_utc(), false),
        FormatField::new("flag", PhysicalType::Int64, false),
    ])
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.sort_cols = vec![0];
    opts.row_group_size = 16_384;

    let n = 20_000usize;
    let ts: Vec<i64> = (0..n as i64).map(|i| 1_000_000 + i).collect();
    // Sparse flag = 1 at 19_999, 19_990, 16_383, 16_380, 15_000, 100 (spans multiple MBs & RGs)
    let flags: Vec<i64> = (0..n)
        .map(|i| {
            if matches!(i, 100 | 15_000 | 16_380 | 16_383 | 19_990 | 19_999) {
                1
            } else {
                0
            }
        })
        .collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: ts,
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(flags), None).unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let s3 = Arc::new(SimulatedS3Reader::from_bytes(
        file_bytes,
        SimulatedS3Config::default(),
    ));
    let reader = CetraReader::open(s3, None).unwrap();
    assert_eq!(reader.meta().num_row_groups(), 2);

    // 1. Unfiltered TOP 5 DESC
    let res = reader
        .scan(&ScanRequest {
            sort_desc_hint: true,
            limit: Some(5),
            ..ScanRequest::default()
        })
        .unwrap();
    let out = concat_scanned_batches(&schema, &res);
    assert_eq!(out.num_rows(), 5);
    let mut got_ts: Vec<i64> = (0..5)
        .map(|r| match out.column(0).unwrap().get_scalar(r).unwrap() {
            ScalarValue::Timestamp { value, .. } => value,
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    got_ts.sort_unstable();
    assert_eq!(
        got_ts,
        vec![1_019_995, 1_019_996, 1_019_997, 1_019_998, 1_019_999]
    );

    // 2. Filtered TOP 5 DESC spanning multiple mini-blocks & both RGs
    let res_filtered = reader
        .scan(&ScanRequest {
            predicates: vec![Predicate::new("flag", ZonePred::Eq(ZoneValue::I64(1)))],
            sort_desc_hint: true,
            limit: Some(5),
            ..ScanRequest::default()
        })
        .unwrap();
    let out_f = concat_scanned_batches(&schema, &res_filtered);
    assert_eq!(out_f.num_rows(), 5);
    let mut got_f: Vec<i64> = (0..5)
        .map(|r| match out_f.column(0).unwrap().get_scalar(r).unwrap() {
            ScalarValue::Timestamp { value, .. } => value,
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    got_f.sort_unstable();
    assert_eq!(
        got_f,
        vec![1_015_000, 1_016_380, 1_016_383, 1_019_990, 1_019_999]
    );
}

#[test]
fn shredded_map_filter_with_full_map_projection_preserves_rare_residual_keys() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("attributes", PhysicalType::map_utf8(), true),
    ])
    .unwrap();

    let n = 128usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let mut map_offsets = vec![0u32];
    let mut map_keys = Vec::new();
    let mut map_vals = Vec::new();
    for i in 0..n {
        map_keys.push("env");
        map_vals.push(if i % 2 == 0 { "prod" } else { "staging" });
        if i == 10 {
            // Rare residual key (< 5% presence -> stays in residual!).
            map_keys.push("rare_tag");
            map_vals.push("vip_payload");
        }
        map_offsets.push(map_keys.len() as u32);
    }

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::MapUtf8(Box::new(
                        MapUtf8Buffer::try_new(
                            map_offsets,
                            RawUtf8Buffer::try_from_slices(map_keys).unwrap(),
                            RawUtf8Buffer::try_from_slices(map_vals).unwrap(),
                            None,
                        )
                        .unwrap(),
                    )),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let opts = test_spans_write_options(WriteProfile::L1Compact);
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();
    let sm = &reader.meta().schema_meta.shredded_maps[0];
    let env_entry = sm.keys.iter().find(|k| k.key == "env").unwrap();
    assert_eq!(env_entry.residual_count, 0);

    // Filter on shredded key `"env" == "prod"` (residual_count == 0) WHILE projecting
    // the FULL `"attributes"` map (`map_keys: vec![]`) -> `"rare_tag"` MUST be preserved!
    let res = reader
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            map_projections: HashMap::new(),
            predicates: vec![Predicate::map_key(
                "attributes",
                "env",
                ZonePred::Eq(ZoneValue::Bytes(b"prod".to_vec())),
            )],
            coalesce_mode: CoalesceMode::Scan,
            ..ScanRequest::default()
        })
        .unwrap();
    let out = concat_scanned_batches(&schema, &res);
    assert_eq!(out.num_rows(), n / 2);

    let got_col = out.column(1).unwrap().materialize().unwrap();
    // Row with id=10 is at output row 5 (even rows 0, 2, 4, 6, 8, 10).
    let ScalarValue::Map(row10_map) = got_col.get_scalar(5).unwrap() else {
        panic!("expected Map");
    };
    let row10_entries = row10_map.entries;
    assert!(
        row10_entries.contains(&(
            ScalarValue::Utf8("env".to_owned()),
            ScalarValue::Utf8("prod".to_owned()),
        )),
        "missing shredded key env"
    );
    assert!(
        row10_entries.contains(&(
            ScalarValue::Utf8("rare_tag".to_owned()),
            ScalarValue::Utf8("vip_payload".to_owned()),
        )),
        "rare residual key rare_tag was dropped during full map projection!"
    );
}

#[test]
fn f64_total_order_nan_semantics_on_flat_and_const_columns() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("flat_f", PhysicalType::Float64, true),
        FormatField::new("const_nan", PhysicalType::Float64, false),
        FormatField::new("const_neg_zero", PhysicalType::Float64, false),
    ])
    .unwrap();

    // Row 0: -0.0, Row 1: 0.5, Row 2: 2.0, Row 3: NaN, Row 4: +inf, Row 5: NULL
    let n = 6usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let flat_vals = vec![-0.0, 0.5, 2.0, f64::NAN, f64::INFINITY, 0.0];
    let flat_nulls = Bitmap::from_bools(&[true, true, true, true, true, false]);
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Float64(flat_vals), Some(flat_nulls))
                    .unwrap(),
            ),
            DecodedColumn::try_new_const(ScalarValue::Float64(f64::NAN), n).unwrap(),
            DecodedColumn::try_new_const(ScalarValue::Float64(-0.0), n).unwrap(),
        ],
        n,
    )
    .unwrap();

    for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
        let opts = WriteOptions::new(profile);
        let mut file_bytes = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
        let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();

        let proj_schema = Arc::new(schema.project(&[0]).unwrap());
        let scan_ids = |preds: Vec<Predicate>| -> Vec<i64> {
            let res = reader
                .scan(&ScanRequest {
                    projection: Some(vec![0]),
                    predicates: preds,
                    ..ScanRequest::default()
                })
                .unwrap();
            let out = concat_scanned_batches(&proj_schema, &res);
            (0..out.num_rows())
                .map(|r| match out.column(0).unwrap().get_scalar(r).unwrap() {
                    ScalarValue::Int64(v) => v,
                    other => panic!("unexpected {other:?}"),
                })
                .collect()
        };

        // Flat F64 total-order checks (NULL row 5 never matches value predicates)
        assert_eq!(
            scan_ids(vec![Predicate::new(
                "flat_f",
                ZonePred::Eq(ZoneValue::F64(f64::NAN))
            )]),
            vec![3]
        );
        assert_eq!(
            scan_ids(vec![Predicate::new(
                "flat_f",
                ZonePred::Ne(ZoneValue::F64(f64::NAN))
            )]),
            vec![0, 1, 2, 4]
        );
        assert_eq!(
            scan_ids(vec![Predicate::new(
                "flat_f",
                ZonePred::Gt(ZoneValue::F64(1.0))
            )]),
            vec![2, 3, 4]
        );
        assert_eq!(
            scan_ids(vec![Predicate::new(
                "flat_f",
                ZonePred::Between(ZoneValue::F64(0.0), ZoneValue::F64(f64::NAN))
            )]),
            vec![0, 1, 2, 3, 4]
        );
        assert_eq!(
            scan_ids(vec![Predicate::new(
                "flat_f",
                ZonePred::In(vec![ZoneValue::F64(f64::NAN)])
            )]),
            vec![3]
        );
        assert_eq!(
            scan_ids(vec![Predicate::new(
                "flat_f",
                ZonePred::Eq(ZoneValue::F64(0.0))
            )]),
            vec![0]
        );

        // Const F64(NaN) total-order checks
        assert_eq!(
            scan_ids(vec![Predicate::new(
                "const_nan",
                ZonePred::Eq(ZoneValue::F64(f64::NAN))
            )]),
            vec![0, 1, 2, 3, 4, 5]
        );
        assert!(
            scan_ids(vec![Predicate::new(
                "const_nan",
                ZonePred::Ne(ZoneValue::F64(f64::NAN))
            )])
            .is_empty()
        );
        assert_eq!(
            scan_ids(vec![Predicate::new(
                "const_nan",
                ZonePred::Gt(ZoneValue::F64(1.0))
            )]),
            vec![0, 1, 2, 3, 4, 5]
        );
        assert_eq!(
            scan_ids(vec![Predicate::new(
                "const_nan",
                ZonePred::Between(ZoneValue::F64(0.0), ZoneValue::F64(f64::NAN))
            )]),
            vec![0, 1, 2, 3, 4, 5]
        );
        assert_eq!(
            scan_ids(vec![Predicate::new(
                "const_nan",
                ZonePred::In(vec![ZoneValue::F64(f64::NAN)])
            )]),
            vec![0, 1, 2, 3, 4, 5]
        );
        assert_eq!(
            scan_ids(vec![Predicate::new(
                "const_neg_zero",
                ZonePred::Eq(ZoneValue::F64(0.0))
            )]),
            vec![0, 1, 2, 3, 4, 5]
        );
    }
}

#[test]
fn read_from_rejects_structural_corruption_and_short_reads() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("a", PhysicalType::Int64, false),
        FormatField::new("b", PhysicalType::Int64, false),
    ])
    .unwrap();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![1, 2, 3, 4]), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![5, 6, 7, 8]), None).unwrap(),
            ),
        ],
        4,
    )
    .unwrap();
    let mut opts = WriteOptions::new(WriteProfile::L0Fast);
    opts.compress_hot_tail_lz4 = false;
    let mut valid_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut valid_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let rebuild_uncompressed_tail = |mut raw_tail: Vec<u8>, mut ps: Postscript| -> Vec<u8> {
        let mut out = valid_bytes[..valid_bytes.len() - ps.hot_tail_len as usize].to_vec();
        ps.flags &= !(FLAG_HOT_TAIL_LZ4 | FLAG_HOT_TAIL_ZSTD);
        ps.hot_tail_raw_len = raw_tail.len() as u32;
        ps.hot_tail_len = (raw_tail.len() + POSTSCRIPT_LEN) as u32;
        ps.hot_tail_crc32c = crc32c::crc32c(&raw_tail);
        out.append(&mut raw_tail);
        out.extend_from_slice(&ps.encode());
        out
    };

    let meta = CetraFileMeta::read_from(&SliceReader::new(valid_bytes.clone()), None).unwrap();
    let ps = meta.postscript;
    let raw_body_start = valid_bytes.len() - ps.hot_tail_len as usize;
    let raw_body = valid_bytes[raw_body_start..valid_bytes.len() - POSTSCRIPT_LEN].to_vec();

    // 1. Corrupt col_dir[0].logical_col_id != 0
    {
        let mut body = raw_body.clone();
        let off = ps.col_dir_off as usize;
        let mut cd = ColumnDirEntry::decode(&body[off..off + COLUMN_DIR_ENTRY_LEN]).unwrap();
        cd.logical_col_id = 1;
        body[off..off + COLUMN_DIR_ENTRY_LEN].copy_from_slice(&cd.encode());
        let mutated = rebuild_uncompressed_tail(body, ps);
        assert!(CetraFileMeta::read_from(&SliceReader::new(mutated), None).is_err());
    }

    // 2. Corrupt rg.wide_offset != rg.core_offset + rg.core_len
    {
        let mut rgs = decode_rg_dir_soa(
            &raw_body[ps.rg_dir_off as usize..],
            ps.num_row_groups as usize,
        )
        .unwrap();
        rgs[0].wide_offset += 1;
        rgs[0].wide_len = rgs[0].wide_len.saturating_sub(1);
        let new_rg_bytes = encode_rg_dir_soa(&rgs).unwrap();
        let old_rg_bytes_len = 4 + u32::from_le_bytes(
            raw_body[ps.rg_dir_off as usize..ps.rg_dir_off as usize + 4]
                .try_into()
                .unwrap(),
        ) as usize;
        let mut body = Vec::new();
        body.extend_from_slice(&raw_body[..ps.rg_dir_off as usize]);
        body.extend_from_slice(&new_rg_bytes);
        body.extend_from_slice(&raw_body[ps.rg_dir_off as usize + old_rg_bytes_len..]);
        let mut new_ps = ps;
        let delta = new_rg_bytes.len() as isize - old_rg_bytes_len as isize;
        new_ps.block_dir_off = (ps.block_dir_off as isize + delta) as u32;
        let mutated = rebuild_uncompressed_tail(body, new_ps);
        assert!(CetraFileMeta::read_from(&SliceReader::new(mutated), None).is_err());
    }

    // 3. Corrupt block layout mismatch across physical columns in RG 0
    {
        let mut blks = decode_block_dir_soa(
            &raw_body[ps.block_dir_off as usize..],
            ps.total_blocks as usize,
        )
        .unwrap();
        blks[1].row_count = 3;
        let new_blk_bytes = encode_block_dir_soa(&blks).unwrap();
        let old_blk_bytes_len = 4 + u32::from_le_bytes(
            raw_body[ps.block_dir_off as usize..ps.block_dir_off as usize + 4]
                .try_into()
                .unwrap(),
        ) as usize;
        let mut body = Vec::new();
        body.extend_from_slice(&raw_body[..ps.block_dir_off as usize]);
        body.extend_from_slice(&new_blk_bytes);
        body.extend_from_slice(&raw_body[ps.block_dir_off as usize + old_blk_bytes_len..]);
        let mutated = rebuild_uncompressed_tail(body, ps);
        assert!(CetraFileMeta::read_from(&SliceReader::new(mutated), None).is_err());
    }

    // 4. Short-reading RangeReader must fail cleanly
    struct ShortReader(Vec<u8>);
    impl RangeReader for ShortReader {
        fn file_len(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
            let s = range.start as usize;
            let e = (range.end as usize).saturating_sub(1).max(s);
            Ok(Bytes::copy_from_slice(&self.0[s..e]))
        }
    }
    assert!(CetraFileMeta::read_from(&ShortReader(valid_bytes), None).is_err());
}

#[test]
fn masked_payload_substring_and_coalesced_stpk_read_chunks() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("tag", PhysicalType::Utf8, false),
        FormatField::new("input", PhysicalType::Utf8, true),
        FormatField::new("output", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let pack_id = [0x77u8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.payload_cols = vec!["input".to_owned(), "output".to_owned()];
    opts.pack_id = Some(pack_id);
    opts.mini_block_size = 4;

    let n = 8usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let tags: Vec<&str> = (0..n)
        .map(|i| if i == 5 { "keep" } else { "skip" })
        .collect();
    let inputs: Vec<String> = (0..n)
        .map(|i| {
            format!(
                "[{{\"role\":\"user\",\"content\":\"IN_{i}_{}\"}}]",
                "x".repeat(320)
            )
        })
        .collect();
    let outputs: Vec<String> = (0..n)
        .map(|i| {
            format!(
                "[{{\"role\":\"assistant\",\"content\":\"OUT_{i}_{}\"}}]",
                "y".repeat(320)
            )
        })
        .collect();
    let in_refs: Vec<&str> = inputs.iter().map(String::as_str).collect();
    let out_refs: Vec<&str> = outputs.iter().map(String::as_str).collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(tags).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(in_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(out_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        Some(&mut pb),
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    let pack_s3 = Arc::new(SimulatedS3Reader::from_bytes(
        pack_bytes,
        SimulatedS3Config::default(),
    ));
    let pack_reader = Arc::new(ChunkPackReader::open(pack_s3.clone()).unwrap());
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, pack_reader);

    let reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes)),
        Some(Arc::new(resolver)),
    )
    .unwrap();

    // 1. When Phase 1 narrow predicate eliminates all rows (`tag == "missing"`),
    // payload substring search MUST NOT read the `.ctpk` pack!
    pack_s3.reset_counters();
    let empty = reader
        .scan(&ScanRequest {
            predicates: vec![Predicate::new(
                "tag",
                ZonePred::Eq(ZoneValue::Bytes(b"missing".to_vec())),
            )],
            substrings: vec![vec![SubstringQuery::like("input", "IN_5")]],
            ..ScanRequest::default()
        })
        .unwrap();
    assert!(empty.is_empty());
    assert_eq!(pack_s3.counters().gets, 0);

    // 2. Projecting BOTH `input` and `output` across both mini-blocks reads `.ctpk`
    // frames in a single coalesced wave (`gets == 1` when frames fit in 1 MiB).
    pack_s3.reset_counters();
    let res = reader
        .scan(&ScanRequest {
            projection: Some(vec![0, 2, 3]),
            ..ScanRequest::default()
        })
        .unwrap();
    let proj_schema = Arc::new(schema.project(&[0, 2, 3]).unwrap());
    let out = concat_scanned_batches(&proj_schema, &res);
    assert_eq!(out.num_rows(), n);
    assert!(pack_s3.counters().gets <= 1);
}

#[test]
fn corrupt_bf02_bloom_count_mismatch_returns_corrupt_error() {
    use crate::format::POSTSCRIPT_MAGIC;
    use crate::simd::bloom::Sbbf;

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("v", PhysicalType::Int64, false),
    ])
    .unwrap();

    let n = 8usize;
    let tids: Vec<[u8; 16]> = (0..n).map(|i| [(i + 1) as u8; 16]).collect();
    let vals: Vec<i64> = (0..n as i64).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, tids.into_flattened()).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vals), None).unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    // 1. Hot-tail BF02 with rgs.len() != num_row_groups rejected by hot_bloom & CetraReader::open.
    let mut hot_opts = test_spans_write_options(WriteProfile::L0Fast);
    hot_opts.row_group_size = 4;
    hot_opts.mini_block_size = 4;
    hot_opts.compress_hot_tail_lz4 = false;
    hot_opts.bloom_cols = vec!["trace_id".to_owned()];
    hot_opts.hot_bloom_col = Some("trace_id".to_owned());

    let mut hot_bytes = Vec::new();
    let mut wh = CetraWriter::new(
        std::io::Cursor::new(&mut hot_bytes),
        Arc::clone(&schema),
        hot_opts,
        None,
    )
    .unwrap();
    wh.write_batch(&batch).unwrap();
    wh.finish().unwrap();

    let hot_reader =
        CetraReader::open(Arc::new(SliceReader::new(hot_bytes.clone())), None).unwrap();
    assert_eq!(hot_reader.meta().num_row_groups(), 2);
    let mut bad_meta = hot_reader.meta().clone();
    let mut single_rg = Sbbf::new_for_ndv(4, 0.01);
    single_rg.insert_bytes(&[1u8; 16]);
    let bad_bf02 = BloomIndex::PerRowGroup(vec![single_rg]).to_bytes();
    bad_meta.hot_bloom_bytes = Bytes::from(bad_bf02.clone());
    bad_meta.col_dir[0].bloom_offset = 0;
    bad_meta.col_dir[0].bloom_len = bad_bf02.len() as u32;
    assert!(matches!(
        bad_meta.hot_bloom(0),
        Err(FormatError::Corrupt {
            reason: "per-RG bloom count does not match num_row_groups",
        })
    ));

    // 2. Lazy BF02 with rgs.len() != num_row_groups rejected by check_blooms on scan.
    let mut lazy_opts = test_spans_write_options(WriteProfile::L0Fast);
    lazy_opts.row_group_size = 4;
    lazy_opts.mini_block_size = 4;
    lazy_opts.compress_hot_tail_lz4 = false;
    lazy_opts.bloom_cols = vec!["trace_id".to_owned()];
    lazy_opts.hot_bloom_col = None;

    let mut lazy_bytes = Vec::new();
    let mut wl = CetraWriter::new(
        std::io::Cursor::new(&mut lazy_bytes),
        Arc::clone(&schema),
        lazy_opts,
        None,
    )
    .unwrap();
    wl.write_batch(&batch).unwrap();
    wl.finish().unwrap();

    let ps_off = lazy_bytes.len() - POSTSCRIPT_LEN;
    let mut ps = Postscript::decode(&lazy_bytes[ps_off..]).unwrap();
    assert_eq!(ps.flags & FLAG_HOT_TAIL_LZ4, 0);
    let orig_hot_body_start = lazy_bytes.len() - ps.hot_tail_len as usize;
    let orig_raw_body_len = ps.hot_tail_raw_len as usize;

    // Place the 1-RG BF02 right before the Hot Tail, clear hot_bloom flag on col 0,
    // and append a LazyIndexEntry pointing to the corrupt BF02.
    let mut raw_body = lazy_bytes[orig_hot_body_start..ps_off].to_vec();
    let col0_off = ps.col_dir_off as usize;
    let mut cd0 =
        ColumnDirEntry::decode(&raw_body[col0_off..col0_off + COLUMN_DIR_ENTRY_LEN]).unwrap();
    cd0.col_flags &= !COL_FLAG_BLOOM_IN_HOT_TAIL;
    cd0.bloom_offset = 0;
    cd0.bloom_len = bad_bf02.len() as u32;
    raw_body[col0_off..col0_off + COLUMN_DIR_ENTRY_LEN].copy_from_slice(&cd0.encode());

    let lazy_bloom_off = orig_hot_body_start as u64;
    let lazy_entry = LazyIndexEntry {
        phys_col_id: 0,
        kind: LazyIndexKind::Bloom,
        reserved: [0u8; 3],
        offset: lazy_bloom_off,
        len: bad_bf02.len() as u32,
        crc32c: crc32c::crc32c(&bad_bf02),
    };
    raw_body.extend_from_slice(&lazy_entry.encode());

    ps.lazy_dir_off = orig_raw_body_len as u32;
    ps.lazy_dir_len = LAZY_INDEX_ENTRY_LEN as u32;
    ps.hot_tail_raw_len = raw_body.len() as u32;
    ps.hot_tail_len = (raw_body.len() + POSTSCRIPT_LEN) as u32;
    ps.hot_tail_crc32c = crc32c::crc32c(&raw_body);
    let ps_encoded = ps.encode();
    assert_eq!(&ps_encoded[POSTSCRIPT_LEN - 4..], &POSTSCRIPT_MAGIC);

    let mut patched_lazy = Vec::new();
    patched_lazy.extend_from_slice(&lazy_bytes[..orig_hot_body_start]);
    patched_lazy.extend_from_slice(&bad_bf02);
    patched_lazy.extend_from_slice(&raw_body);
    patched_lazy.extend_from_slice(&ps_encoded);

    let lazy_reader = CetraReader::open(Arc::new(SliceReader::new(patched_lazy)), None).unwrap();
    let scan_res = lazy_reader.scan(&ScanRequest {
        id_lookups: vec![IdLookup {
            column: "trace_id".to_owned(),
            values: vec![vec![1u8; 16]],
        }],
        ..ScanRequest::default()
    });
    assert!(matches!(
        scan_res,
        Err(FormatError::Corrupt {
            reason: "per-RG bloom count does not match num_row_groups",
        })
    ));
}

#[test]
fn point_lookup_sparse_decode_parity_l0fast_and_l1compact() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
        FormatField::new("name", PhysicalType::Utf8, false),
        FormatField::new("attributes", PhysicalType::map_utf8(), false),
        FormatField::new(
            "tags",
            PhysicalType::List(Box::new(PhysicalType::Utf8)),
            false,
        ),
        FormatField::new(
            "events",
            PhysicalType::List(Box::new(PhysicalType::Struct(vec![
                FormatField::new("time", PhysicalType::timestamp_utc(), false),
                FormatField::new("name", PhysicalType::Utf8, false),
                FormatField::new("attributes", PhysicalType::Utf8, true),
            ]))),
            false,
        ),
        FormatField::new(
            "links",
            PhysicalType::List(Box::new(PhysicalType::Struct(vec![
                FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
                FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
                FormatField::new("attributes", PhysicalType::Utf8, true),
            ]))),
            false,
        ),
        FormatField::new("parent_span_id", PhysicalType::fixed_bytes8(), true),
    ])
    .unwrap();

    let n = 512usize;
    let mut tids = Vec::with_capacity(n);
    let mut sids = Vec::with_capacity(n);
    let mut names = Vec::with_capacity(n);
    let mut map_offs = Vec::with_capacity(n + 1);
    map_offs.push(0u32);
    let mut m_keys = Vec::new();
    let mut m_vals = Vec::new();
    let mut list_offs = Vec::with_capacity(n + 1);
    list_offs.push(0u32);
    let mut list_vals = Vec::new();
    let mut ev_offs = Vec::with_capacity(n + 1);
    ev_offs.push(0u32);
    let mut ev_times = Vec::new();
    let mut ev_names = Vec::new();
    let mut ev_attrs = Vec::new();
    let mut lk_offs = Vec::with_capacity(n + 1);
    lk_offs.push(0u32);
    let mut lk_tids = Vec::new();
    let mut lk_sids = Vec::new();
    let mut lk_attrs = Vec::new();

    let target_tid = {
        let mut b = [0u8; 16];
        b[0..8].copy_from_slice(&42u64.to_le_bytes());
        b
    };

    for i in 0..n {
        let mut tid = [0u8; 16];
        let trace_group = if i == 17 || i == 259 {
            42usize
        } else {
            i + 100
        };
        tid[0..8].copy_from_slice(&(trace_group as u64).to_le_bytes());
        tids.push(tid);
        sids.push((i as u64).to_be_bytes());
        names.push(format!("operation-{i:04}-completion"));

        m_keys.push("env".to_owned());
        m_vals.push(if i % 2 == 0 {
            "prod".to_owned()
        } else {
            "dev".to_owned()
        });
        m_keys.push("model".to_owned());
        m_vals.push(format!("claude-3-5-sonnet-{i:03}"));
        if i % 4 == 0 || i == 17 || i == 259 {
            m_keys.push(format!("z_rare_{i}"));
            m_vals.push(format!("rare_payload_{i:04}"));
        }
        map_offs.push(m_keys.len() as u32);

        if i != 17 {
            list_vals.push("tag_one".to_owned());
            list_vals.push(format!("tag_{i}"));
        }
        list_offs.push(list_vals.len() as u32);

        if i != 259 {
            ev_times.push(1_700_000_000_000 + i as i64);
            ev_names.push("gen_ai.content");
            ev_attrs.push(format!("{{\"step\":{i}}}"));
        }
        ev_offs.push(ev_times.len() as u32);

        if i == 17 || i % 5 == 0 {
            lk_tids.push([i as u8; 16]);
            lk_sids.push([i as u8; 8]);
            lk_attrs.push(format!("{{\"link\":{i}}}"));
        }
        lk_offs.push(lk_tids.len() as u32);
    }

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, tids.into_flattened()).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(8, sids.into_flattened()).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(names.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::MapUtf8(Box::new(
                        MapUtf8Buffer::try_new(
                            map_offs,
                            RawUtf8Buffer::try_from_slices(m_keys.iter().map(String::as_str))
                                .unwrap(),
                            RawUtf8Buffer::try_from_slices(m_vals.iter().map(String::as_str))
                                .unwrap(),
                            None,
                        )
                        .unwrap(),
                    )),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(DecodedList {
                        item_type: PhysicalType::Utf8,
                        offsets: list_offs,
                        values: Box::new(DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Utf8(
                                    Utf8Buffer::try_from_slices(
                                        list_vals.iter().map(String::as_str),
                                    )
                                    .unwrap(),
                                ),
                                None,
                            )
                            .unwrap(),
                        )),
                    })),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(DecodedList {
                        item_type: PhysicalType::Struct(vec![
                            FormatField::new("time", PhysicalType::timestamp_utc(), false),
                            FormatField::new("name", PhysicalType::Utf8, false),
                            FormatField::new("attributes", PhysicalType::Utf8, true),
                        ]),
                        offsets: ev_offs,
                        values: Box::new(DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Struct(Box::new(DecodedStruct {
                                    fields: vec![
                                        FormatField::new(
                                            "time",
                                            PhysicalType::timestamp_utc(),
                                            false,
                                        ),
                                        FormatField::new("name", PhysicalType::Utf8, false),
                                        FormatField::new("attributes", PhysicalType::Utf8, true),
                                    ],
                                    row_count: ev_times.len(),
                                    columns: vec![
                                        DecodedColumn::Flat(
                                            DecodedFlatColumn::try_new(
                                                DecodedFlat::Timestamp {
                                                    values: ev_times,
                                                    unit: crate::types::TimeUnit::Nanosecond,
                                                    tz: Some("UTC".to_owned()),
                                                },
                                                None,
                                            )
                                            .unwrap(),
                                        ),
                                        DecodedColumn::Flat(
                                            DecodedFlatColumn::try_new(
                                                DecodedFlat::Utf8Raw(
                                                    RawUtf8Buffer::try_from_slices(ev_names)
                                                        .unwrap(),
                                                ),
                                                None,
                                            )
                                            .unwrap(),
                                        ),
                                        DecodedColumn::Flat(
                                            DecodedFlatColumn::try_new(
                                                DecodedFlat::Utf8Raw(
                                                    RawUtf8Buffer::try_from_slices(
                                                        ev_attrs.iter().map(String::as_str),
                                                    )
                                                    .unwrap(),
                                                ),
                                                None,
                                            )
                                            .unwrap(),
                                        ),
                                    ],
                                })),
                                None,
                            )
                            .unwrap(),
                        )),
                    })),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(DecodedList {
                        item_type: PhysicalType::Struct(vec![
                            FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
                            FormatField::new("span_id", PhysicalType::fixed_bytes8(), false),
                            FormatField::new("attributes", PhysicalType::Utf8, true),
                        ]),
                        offsets: lk_offs,
                        values: Box::new(DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Struct(Box::new(DecodedStruct {
                                    fields: vec![
                                        FormatField::new(
                                            "trace_id",
                                            PhysicalType::fixed_bytes16(),
                                            false,
                                        ),
                                        FormatField::new(
                                            "span_id",
                                            PhysicalType::fixed_bytes8(),
                                            false,
                                        ),
                                        FormatField::new("attributes", PhysicalType::Utf8, true),
                                    ],
                                    row_count: lk_attrs.len(),
                                    columns: vec![
                                        DecodedColumn::Flat(
                                            DecodedFlatColumn::try_new(
                                                DecodedFlat::FixedSizeBinary(
                                                    FixedBinaryBuffer::try_new(
                                                        16,
                                                        lk_tids.into_flattened(),
                                                    )
                                                    .unwrap(),
                                                ),
                                                None,
                                            )
                                            .unwrap(),
                                        ),
                                        DecodedColumn::Flat(
                                            DecodedFlatColumn::try_new(
                                                DecodedFlat::FixedSizeBinary(
                                                    FixedBinaryBuffer::try_new(
                                                        8,
                                                        lk_sids.into_flattened(),
                                                    )
                                                    .unwrap(),
                                                ),
                                                None,
                                            )
                                            .unwrap(),
                                        ),
                                        DecodedColumn::Flat(
                                            DecodedFlatColumn::try_new(
                                                DecodedFlat::Utf8Raw(
                                                    RawUtf8Buffer::try_from_slices(
                                                        lk_attrs.iter().map(String::as_str),
                                                    )
                                                    .unwrap(),
                                                ),
                                                None,
                                            )
                                            .unwrap(),
                                        ),
                                    ],
                                })),
                                None,
                            )
                            .unwrap(),
                        )),
                    })),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Const {
                value: ScalarValue::Null(PhysicalType::fixed_bytes8()),
                len: n,
            },
        ],
        n,
    )
    .unwrap();

    for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
        let mut opts = test_spans_write_options(profile);
        opts.mini_block_size = 512;
        let mut bytes = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();

        let reader = CetraReader::open(Arc::new(SliceReader::new(bytes)), None).unwrap();
        for coalesce_mode in [CoalesceMode::Point, CoalesceMode::Scan] {
            let res = reader
                .scan(&ScanRequest {
                    id_lookups: vec![IdLookup {
                        column: "trace_id".to_owned(),
                        values: vec![target_tid.to_vec()],
                    }],
                    coalesce_mode,
                    ..ScanRequest::default()
                })
                .unwrap();

            assert_eq!(res.len(), 1);
            let out = &res[0];
            let active: Vec<usize> = match out.selection() {
                Selection::Mask(bm) => bm.iter_ones().collect(),
                _ => panic!("expected Selection::Mask"),
            };
            assert_eq!(active, vec![17, 259]);

            for (cidx, field) in schema.fields().iter().enumerate() {
                let expected_col = batch.columns()[cidx].materialize().unwrap();
                let got_col = out.columns()[cidx].materialize().unwrap();
                for &r in &active {
                    assert_eq!(
                        got_col.is_null(r),
                        expected_col.is_null(r),
                        "profile {profile:?} mode {coalesce_mode:?} col {} row {r}",
                        field.name
                    );
                    if !expected_col.is_null(r) {
                        assert_eq!(
                            got_col.get_scalar(r).unwrap(),
                            expected_col.get_scalar(r).unwrap(),
                            "profile {profile:?} mode {coalesce_mode:?} col {} row {r}",
                            field.name
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn inline_only_short_circuit_fast_path_matches_inline_and_validates_chunk_bounds() {
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap(),
    );
    let pack_id = [0x91u8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.payload_cols = vec!["input".to_owned()];
    opts.pack_id = Some(pack_id);
    opts.mini_block_size = 64;

    // Build rows with:
    // - row 0: Inline matching the rare needle
    // - row 1: Inline non-matching
    // - row 2: NULL
    // - rows 3..44: Chunked JSON arrays (emitting both TAG_KEYFRAME and TAG_DELTA)
    //   with enough unique bytes (>= 1024 B compressed) so TS03 + PB02 are emitted.
    let mut ids = Vec::new();
    let mut inputs: Vec<Option<String>> = Vec::new();
    ids.push(0i64);
    inputs.push(Some("hit inline_rare_needle_xyz987 here".to_owned()));
    ids.push(1i64);
    inputs.push(Some("other short inline payload".to_owned()));
    ids.push(2i64);
    inputs.push(None);

    let shared_msg = format!(
        "{{\"role\":\"system\",\"content\":\"{}\"}}",
        "shared_prefix_token_".repeat(20)
    );
    let mut msgs = vec![shared_msg];
    let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
    for i in 3..44usize {
        let mut body = String::with_capacity(320);
        for _ in 0..32 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            // Limited alphabet ('a'..'f', '0'..'3') keeps trigram bloom density < 72%
            // while making Zstd compressed stored_len >= 1024 B!
            let ch = match (rng >> 24) % 10 {
                0..=5 => (b'a' + ((rng >> 24) % 6) as u8) as char,
                v => (b'0' + (v - 6) as u8) as char,
            };
            body.push(ch);
            body.push_str("_tok_");
        }
        msgs.push(format!(
            "{{\"role\":\"user\",\"turn\":{i:03},\"body\":\"{body}\"}}",
        ));
        ids.push(i as i64);
        inputs.push(Some(format!("[{}]", msgs.join(","))));
    }

    let input_refs: Vec<Option<&str>> = inputs.iter().map(Option::as_deref).collect();
    let mut val_bm = Bitmap::new_ones(inputs.len());
    let _ = val_bm.set(2, false);
    let input_utf8 =
        Utf8Buffer::try_from_slices(input_refs.iter().map(|o| o.unwrap_or(""))).unwrap();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Utf8(input_utf8), Some(val_bm)).unwrap(),
            ),
        ],
        inputs.len(),
    )
    .unwrap();

    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        Some(&mut pb),
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    let pack_s3 = Arc::new(SimulatedS3Reader::from_bytes(
        pack_bytes,
        SimulatedS3Config::default(),
    ));
    let pack_reader = Arc::new(ChunkPackReader::open(pack_s3.clone()).unwrap());
    assert!(
        pack_reader.postscript().trigram_len > 0,
        "pack must emit TS03 trigram section for short-circuit test"
    );
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, Arc::clone(&pack_reader));
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes.clone())),
        Some(Arc::new(resolver)),
    )
    .unwrap();

    // Warm open is done; reset counters and verify ZERO .ctpk data frames are read!
    pack_s3.reset_counters();
    let batches = reader
        .scan(&ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![SubstringQuery {
                column: "input".to_owned(),
                needle: b"inline_rare_needle_xyz987".to_vec(),
                case_insensitive: false,
            }]],
            ..ScanRequest::default()
        })
        .unwrap();
    let mut matched_ids = Vec::new();
    for b in &batches {
        let id_col = b.columns()[0].materialize().unwrap();
        let DecodedFlat::Int64(vals) = id_col.data() else {
            unreachable!();
        };
        match b.selection() {
            Selection::All => matched_ids.extend_from_slice(vals),
            Selection::Mask(bm) => {
                for r in bm.iter_ones() {
                    matched_ids.push(vals[r]);
                }
            }
            Selection::Indices(idxs) => {
                for &r in idxs {
                    matched_ids.push(vals[r as usize]);
                }
            }
        }
    }
    assert_eq!(matched_ids, vec![0]);
    assert!(
        pack_s3.counters().bytes_requested <= pack_reader.postscript().trigram_len as u64,
        "short-circuit fast path must read only TS03 trigram section (got {} bytes > {})",
        pack_s3.counters().bytes_requested,
        pack_reader.postscript().trigram_len
    );

    // Verify a short-circuiting pack with fewer chunks still rejects out-of-bounds chunk_id!
    let mut small_pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut filler = Vec::with_capacity(4096);
    let mut st: u64 = 0x1122_3344_5566_7788;
    for _ in 0..4096 {
        st ^= st << 13;
        st ^= st >> 7;
        st ^= st << 17;
        filler.push(b'a' + ((st >> 24) as u8 % 4));
    }
    small_pb.intern_chunk(&filler).unwrap();
    let mut small_pack_bytes = Vec::new();
    small_pb.finish(&mut small_pack_bytes).unwrap();
    let small_pack =
        Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(small_pack_bytes))).unwrap());
    let mut small_resolver = InMemoryPackResolver::new();
    small_resolver.insert(pack_id, small_pack);
    let bad_reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes)),
        Some(Arc::new(small_resolver)),
    )
    .unwrap();
    let err = bad_reader
        .scan(&ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![SubstringQuery {
                column: "input".to_owned(),
                needle: b"inline_rare_needle_xyz987".to_vec(),
                case_insensitive: false,
            }]],
            ..ScanRequest::default()
        })
        .unwrap_err();
    assert!(matches!(err, FormatError::Corrupt { .. }));
}

#[test]
fn parallel_read_threads_matches_single_threaded_on_substring_and_wide_point_lookup() {
    let spans_schema = make_spans_schema();
    let b0 = make_spans_batch(&spans_schema, 0, 160);
    let b1 = make_spans_batch(&spans_schema, 160, 160);
    let full_batch = DecodedBatch::concat(Arc::clone(&spans_schema), &[&b0, &b1]).unwrap();

    // Pick a trace_id from the middle of the dataset for a wide point lookup.
    let target_tid = match full_batch.column(0).unwrap() {
        DecodedColumn::Flat(fc) => match fc.data() {
            DecodedFlat::FixedSizeBinary(v) => <[u8; 16]>::try_from(v.get(155).unwrap()).unwrap(),
            _ => panic!("expected FixedBytes16 trace_id"),
        },
        _ => panic!("expected flat trace_id"),
    };

    for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
        let mut opts = test_spans_write_options(profile);
        opts.sort_cols = vec![2, 0];
        opts.row_group_size = 160;
        opts.mini_block_size = 80;

        let mut resolver = InMemoryPackResolver::new();
        let mut file_bytes = Vec::new();
        if profile == WriteProfile::L1Compact {
            let pack_id = [0x44u8; 16];
            opts.pack_id = Some(pack_id);
            let mut pack_opts = test_pack_opts();
            pack_opts.target_frame_raw_bytes = 512;
            let mut pb = ChunkPackBuilder::new(pack_id, pack_opts);
            let mut writer = CetraWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&spans_schema),
                opts,
                Some(&mut pb),
            )
            .unwrap();
            writer.write_batch(&b0).unwrap();
            writer.write_batch(&b1).unwrap();
            writer.finish().unwrap();
            let mut pack_bytes = Vec::new();
            pb.finish(&mut pack_bytes).unwrap();
            resolver.insert_bytes(pack_id, pack_bytes).unwrap();
        } else {
            let mut writer = CetraWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&spans_schema),
                opts,
                None,
            )
            .unwrap();
            writer.write_batch(&b0).unwrap();
            writer.write_batch(&b1).unwrap();
            writer.finish().unwrap();
        }

        let reader = CetraReader::open(
            Arc::new(SliceReader::new(file_bytes)),
            Some(Arc::new(resolver)),
        )
        .unwrap();

        // 1. Wide point lookup (exercises sparse PayloadRefs + parallel Phase-2 column decode)
        let point_seq = reader
            .scan(&ScanRequest {
                projection: None,
                id_lookups: vec![IdLookup::eq("trace_id", target_tid)],
                coalesce_mode: CoalesceMode::Point,
                read_threads: 1,
                ..ScanRequest::default()
            })
            .unwrap();
        let point_par = reader
            .scan(&ScanRequest {
                projection: None,
                id_lookups: vec![IdLookup::eq("trace_id", target_tid)],
                coalesce_mode: CoalesceMode::Point,
                read_threads: 4,
                ..ScanRequest::default()
            })
            .unwrap();
        let cat_seq = concat_scanned_batches(&spans_schema, &point_seq);
        let cat_par = concat_scanned_batches(&spans_schema, &point_par);
        assert!(cat_seq.num_rows() >= 1);
        assert_eq!(cat_seq.num_rows(), cat_par.num_rows());
        for c in 0..spans_schema.len() {
            assert!(
                cat_seq
                    .column(c)
                    .unwrap()
                    .semantic_eq(cat_par.column(c).unwrap()),
                "point lookup mismatch at col {c} for {profile:?}"
            );
        }

        // 2. Substring scan across .ctpk / L0 payloads with read_threads=1 vs 4
        let sub_seq = reader
            .scan(&ScanRequest {
                projection: None,
                substrings: vec![vec![SubstringQuery::ilike("input", b"\"role\":\"USER\"")]],
                read_threads: 1,
                ..ScanRequest::default()
            })
            .unwrap();
        let sub_par = reader
            .scan(&ScanRequest {
                projection: None,
                substrings: vec![vec![SubstringQuery::ilike("input", b"\"role\":\"USER\"")]],
                read_threads: 4,
                ..ScanRequest::default()
            })
            .unwrap();
        let sub_cat_seq = concat_scanned_batches(&spans_schema, &sub_seq);
        let sub_cat_par = concat_scanned_batches(&spans_schema, &sub_par);
        assert_eq!(sub_cat_seq.num_rows(), 240);
        assert_eq!(sub_cat_seq.num_rows(), sub_cat_par.num_rows());
        for c in 0..spans_schema.len() {
            assert!(
                sub_cat_seq
                    .column(c)
                    .unwrap()
                    .semantic_eq(sub_cat_par.column(c).unwrap()),
                "substring mismatch at col {c} for {profile:?}"
            );
        }

        // 3. Duplicate projected Encoding::Dict column (also cached in Phase 1) with
        //    enough uncached columns to trigger parallel Phase-2 decode (`parallel_tasks >= 4`).
        let dup_proj = [4usize, 4, 0, 1, 2, 3, 5];
        let dup_schema = Arc::new(spans_schema.project(&dup_proj).unwrap());
        let dup_pred = Predicate::new(
            "status_code",
            ZonePred::Eq(ZoneValue::Bytes(b"OK".to_vec())),
        );
        let dup_seq = reader
            .scan(&ScanRequest {
                projection: Some(dup_proj.to_vec()),
                predicates: vec![dup_pred.clone()],
                read_threads: 1,
                ..ScanRequest::default()
            })
            .unwrap();
        let dup_par = reader
            .scan(&ScanRequest {
                projection: Some(dup_proj.to_vec()),
                predicates: vec![dup_pred],
                read_threads: 4,
                ..ScanRequest::default()
            })
            .unwrap();
        let dup_cat_seq = concat_scanned_batches(&dup_schema, &dup_seq);
        let dup_cat_par = concat_scanned_batches(&dup_schema, &dup_par);
        assert!(dup_cat_seq.num_rows() > 0);
        assert_eq!(dup_cat_seq.num_rows(), dup_cat_par.num_rows());
        for c in 0..dup_proj.len() {
            assert!(
                dup_cat_seq
                    .column(c)
                    .unwrap()
                    .semantic_eq(dup_cat_par.column(c).unwrap()),
                "duplicate dict col mismatch at pos {c} for {profile:?}"
            );
        }
    }
}

#[test]
fn take_rows_scattered_matches_full_scan() {
    let spans_schema = make_spans_schema();
    // 1,200 rows across 4 RGs and 8+ mini-blocks so 100 and 1,000 scattered indices
    // span every RG and mini-block boundary!
    let b0 = make_spans_batch(&spans_schema, 0, 600);
    let b1 = make_spans_batch(&spans_schema, 600, 600);

    for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
        let mut opts = test_spans_write_options(profile);
        opts.sort_cols = vec![2, 0];
        opts.row_group_size = 300;
        opts.mini_block_size = 100;

        let mut resolver = InMemoryPackResolver::new();
        let mut file_bytes = Vec::new();
        if profile == WriteProfile::L1Compact {
            let pack_id = [0x55u8; 16];
            opts.pack_id = Some(pack_id);
            let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
            let mut writer = CetraWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&spans_schema),
                opts,
                Some(&mut pb),
            )
            .unwrap();
            writer.write_batch(&b0).unwrap();
            writer.write_batch(&b1).unwrap();
            writer.finish().unwrap();
            let mut pack_bytes = Vec::new();
            pb.finish(&mut pack_bytes).unwrap();
            resolver.insert_bytes(pack_id, pack_bytes).unwrap();
        } else {
            let mut writer = CetraWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&spans_schema),
                opts,
                None,
            )
            .unwrap();
            writer.write_batch(&b0).unwrap();
            writer.write_batch(&b1).unwrap();
            writer.finish().unwrap();
        }

        let reader = CetraReader::open(
            Arc::new(SliceReader::new(file_bytes)),
            Some(Arc::new(resolver)),
        )
        .unwrap();

        let full = concat_scanned_batches(
            &spans_schema,
            &reader.scan(&ScanRequest::default()).unwrap(),
        );
        assert_eq!(full.num_rows(), 1200);

        // Empty & out-of-bounds only
        assert!(reader.take_rows(&[], None, 1).unwrap().is_empty());
        assert!(reader.take_rows(&[1200, 9999], None, 1).unwrap().is_empty());

        // 100 scattered (unsorted + duplicates + out-of-bounds) indices
        let mut indices_100: Vec<u64> = (0..100u64).map(|i| (i * 73) % 1200).collect();
        indices_100.push(1199);
        indices_100.push(73); // duplicate
        indices_100.push(5000); // out of bounds

        let mut expected_100 = indices_100
            .iter()
            .copied()
            .filter(|&r| r < 1200)
            .collect::<Vec<_>>();
        expected_100.sort_unstable();
        expected_100.dedup();
        let expected_mask_100 = {
            let mut bm = Bitmap::new_zeroed(1200);
            for &r in &expected_100 {
                let _ = bm.set(r as usize, true);
            }
            bm
        };
        let masked_100 = DecodedBatch::try_new_shared(
            Arc::clone(&spans_schema),
            full.columns().to_vec(),
            1200,
            Selection::Mask(expected_mask_100),
        )
        .unwrap();
        let expected_batch_100 =
            DecodedBatch::concat(Arc::clone(&spans_schema), &[&masked_100]).unwrap();

        for threads in [1usize, 4] {
            let taken = reader.take_rows(&indices_100, None, threads).unwrap();
            for b in &taken {
                assert!(matches!(b.selection(), Selection::All));
            }
            let got = concat_scanned_batches(&spans_schema, &taken);
            assert_eq!(got.num_rows(), expected_100.len());
            for c in 0..spans_schema.len() {
                assert!(
                    got.column(c)
                        .unwrap()
                        .semantic_eq(expected_batch_100.column(c).unwrap()),
                    "take_rows(100, threads={threads}) mismatch at col {c} for {profile:?}"
                );
            }
        }

        // 1,000 scattered indices + projected subset + 0-col projection
        let indices_1000: Vec<u64> = (0..1000u64).map(|i| (i * 197 + 11) % 1200).collect();
        let mut unique_1000 = indices_1000.clone();
        unique_1000.sort_unstable();
        unique_1000.dedup();
        let expected_mask_1000 = {
            let mut bm = Bitmap::new_zeroed(1200);
            for &r in &unique_1000 {
                let _ = bm.set(r as usize, true);
            }
            bm
        };
        let masked_1000 = DecodedBatch::try_new_shared(
            Arc::clone(&spans_schema),
            full.columns().to_vec(),
            1200,
            Selection::Mask(expected_mask_1000),
        )
        .unwrap();
        let expected_batch_1000 =
            DecodedBatch::concat(Arc::clone(&spans_schema), &[&masked_1000]).unwrap();

        let taken_1000 = reader.take_rows(&indices_1000, None, 4).unwrap();
        let got_1000 = concat_scanned_batches(&spans_schema, &taken_1000);
        assert_eq!(got_1000.num_rows(), unique_1000.len());
        for c in 0..spans_schema.len() {
            assert!(
                got_1000
                    .column(c)
                    .unwrap()
                    .semantic_eq(expected_batch_1000.column(c).unwrap()),
                "take_rows(1000, threads=4) mismatch at col {c} for {profile:?}"
            );
        }

        // Narrow projection + 0-col projection
        let narrow_proj = [1usize, 3, 10, 13];
        let narrow_schema = Arc::new(spans_schema.project(&narrow_proj).unwrap());
        let taken_narrow = reader
            .take_rows(&indices_100, Some(&narrow_proj), 4)
            .unwrap();
        let got_narrow = concat_scanned_batches(&narrow_schema, &taken_narrow);
        assert_eq!(got_narrow.num_rows(), expected_100.len());
        for (pos, &orig_c) in narrow_proj.iter().enumerate() {
            assert!(
                got_narrow
                    .column(pos)
                    .unwrap()
                    .semantic_eq(expected_batch_100.column(orig_c).unwrap()),
                "take_rows narrow mismatch at col {orig_c}"
            );
        }

        let taken_zero = reader.take_rows(&indices_100, Some(&[]), 1).unwrap();
        for b in &taken_zero {
            assert!(matches!(b.selection(), Selection::All));
        }
        let zero_rows: usize = taken_zero.iter().map(DecodedBatch::num_rows).sum();
        assert_eq!(zero_rows, expected_100.len());
    }
}

#[test]
fn parallel_miniblock_scan_matches_single_threaded_across_multiple_mbs() {
    // Multi-MB dataset (>= 4 mini-blocks inside one RG) with:
    // - `ts`: sorted TimestampNs
    // - `url`: FSST-compressible non-empty URL strings (tautological `url <> ''`)
    // - `title`: Utf8 column queried with `LIKE`
    // - `region_id`: I64 bucketed metric
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("ts", PhysicalType::timestamp_utc(), false),
            FormatField::new("url", PhysicalType::Utf8, false),
            FormatField::new("title", PhysicalType::Utf8, false),
            FormatField::new("region_id", PhysicalType::Int64, false),
        ])
        .unwrap(),
    );

    let total_rows = 12_500usize; // > 3 * 4096 -> 4 mini-blocks in 1 RG
    let mut ts_vals = Vec::with_capacity(total_rows);
    let mut urls = Vec::with_capacity(total_rows);
    let mut titles = Vec::with_capacity(total_rows);
    let mut regions = Vec::with_capacity(total_rows);

    for i in 0..total_rows {
        ts_vals.push(1_700_000_000_000_000_000i64 + (i as i64) * 1_000_000);
        urls.push(format!(
            "https://cdn.example.org/assets/v2/tenant_{:02}/item_{:05}/index.html?ref=home",
            i % 17,
            i
        ));
        if i % 9 == 0 {
            titles.push(format!("Breaking News Special Report #{i}"));
        } else {
            titles.push(format!("Daily Digest Summary Entry #{i}"));
        }
        regions.push((i % 7) as i64);
    }

    let batch = DecodedBatch::try_new(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: ts_vals,
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(urls.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(titles.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(regions), None).unwrap(),
            ),
        ],
        total_rows,
        Selection::All,
    )
    .unwrap();

    let opts = WriteOptions {
        sort_cols: vec![0],
        mini_block_size: 4096,
        row_group_size: 65_536,
        ..test_spans_write_options(WriteProfile::L1Compact)
    };
    let mut file_bytes = Vec::new();
    let mut writer = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    writer.write_batch(&batch).unwrap();
    writer.finish().unwrap();

    let s3 = Arc::new(SimulatedS3Reader::from_bytes(
        file_bytes,
        SimulatedS3Config::default(),
    ));
    let reader = CetraReader::open(Arc::clone(&s3) as Arc<dyn RangeReader>, None).unwrap();
    assert!(reader.meta().rg_blocks(0, 0).len() >= 4);
    // Confirm `url` uses FSST across mini-blocks so tautology + FSST decode both exercise.
    assert!(
        reader
            .meta()
            .rg_blocks(1, 0)
            .iter()
            .any(|b| b.encoding == Encoding::Fsst)
    );

    // 1. CB_Q24-style `url <> ''` unprojected (tautology skips reading `url` in Phase 1 & Phase 2).
    s3.reset_counters();
    let req_unproj = ScanRequest {
        projection: Some(vec![0]),
        predicates: vec![Predicate::new(
            "url",
            ZonePred::Ne(ZoneValue::Bytes(Vec::new())),
        )],
        coalesce_mode: CoalesceMode::Scan,
        read_threads: 1,
        ..ScanRequest::default()
    };
    let batches_unproj_1 = reader.scan(&req_unproj).unwrap();
    let unproj_bytes = s3.counters().bytes_requested;

    let req_unproj_4 = ScanRequest {
        read_threads: 4,
        ..req_unproj
    };
    let batches_unproj_4 = reader.scan(&req_unproj_4).unwrap();
    let proj_0_schema = Arc::new(schema.project(&[0]).unwrap());
    let cat_u1 = concat_scanned_batches(&proj_0_schema, &batches_unproj_1);
    let cat_u4 = concat_scanned_batches(&proj_0_schema, &batches_unproj_4);
    assert_eq!(cat_u1.num_rows(), total_rows);
    assert_eq!(cat_u4.num_rows(), total_rows);
    for c in 0..proj_0_schema.len() {
        assert!(
            cat_u1
                .column(c)
                .unwrap()
                .semantic_eq(cat_u4.column(c).unwrap())
        );
    }

    // Compare bytes requested when `url` IS projected (must be strictly larger than unprojected).
    s3.reset_counters();
    let req_proj_url = ScanRequest {
        projection: Some(vec![0, 1]),
        predicates: vec![Predicate::new(
            "url",
            ZonePred::Ne(ZoneValue::Bytes(Vec::new())),
        )],
        coalesce_mode: CoalesceMode::Scan,
        read_threads: 1,
        ..ScanRequest::default()
    };
    let _ = reader.scan(&req_proj_url).unwrap();
    let proj_bytes = s3.counters().bytes_requested;
    assert!(
        unproj_bytes < proj_bytes,
        "expected tautology url <> '' unprojected ({unproj_bytes}) < projected ({proj_bytes})"
    );

    // 2. Combined CB_Q24-style `url <> ''` + CB_Q23-style `LIKE` + TimeRange across Scan & Point modes.
    let tr = TimeRange::new(
        "ts",
        Some(1_700_000_000_000_000_000i64 + 1_000 * 1_000_000),
        Some(1_700_000_000_000_000_000i64 + 11_500 * 1_000_000),
    );
    for mode in [CoalesceMode::Scan, CoalesceMode::Point] {
        let req_1 = ScanRequest {
            projection: None,
            time_range: tr.clone(),
            predicates: vec![Predicate::new(
                "url",
                ZonePred::Ne(ZoneValue::Bytes(Vec::new())),
            )],
            substrings: vec![vec![SubstringQuery::like("title", b"Special Report")]],
            coalesce_mode: mode,
            read_threads: 1,
            ..ScanRequest::default()
        };
        let req_4 = ScanRequest {
            read_threads: 4,
            ..req_1.clone()
        };
        let b1 = reader.scan(&req_1).unwrap();
        let b4 = reader.scan(&req_4).unwrap();
        let c1 = concat_scanned_batches(&schema, &b1);
        let c4 = concat_scanned_batches(&schema, &b4);
        let expected_rows = (1000..=11_500).filter(|i| i % 9 == 0).count();
        assert_eq!(c1.num_rows(), expected_rows);
        assert_eq!(c4.num_rows(), expected_rows);
        for c in 0..schema.len() {
            assert!(
                c1.column(c).unwrap().semantic_eq(c4.column(c).unwrap()),
                "mode={mode:?} col={c} mismatch between read_threads=1 and 4"
            );
        }
    }
}

#[test]
fn raw_utf8_phase1_substring_parity_and_unicode_narrow_trigram_pruning() {
    use crate::codec::{WriteProfile, encode_mini_block};
    use crate::format::read_framed_block;

    let n = 128usize;
    let mut active = Bitmap::new_zeroed(n);
    for r in [0usize, 5, 17, 63, 64, 99, 127] {
        let _ = active.set(r, true);
    }

    // Helper to test parity between eval_utf8_block_substring_raw and full decode + eval_utf8_substring.
    let check_raw_parity = |col: &DecodedColumn, profile: WriteProfile, dict: Option<&FileDict>| {
        let enc = encode_mini_block(col, &PhysicalType::Utf8, profile, dict).unwrap();
        let mut framed = Vec::new();
        let entry = enc
            .write_framed_entry(0, n as u16, 0, 3, &mut framed)
            .unwrap();
        let raw = if entry.stored_len == 0 {
            Vec::new()
        } else {
            read_framed_block(&framed, MAX_BLOCK_RAW_BYTES).unwrap().2
        };
        let decoded = decode_mini_block(&raw, &entry, &PhysicalType::Utf8, dict).unwrap();

        for (needle, ci) in [
            ("Google".as_bytes(), false),
            ("google".as_bytes(), true),
            ("Alienación".as_bytes(), true),
            ("ALIENACIÓN".as_bytes(), true),
            ("".as_bytes(), false),
            ("absent_token_xyz".as_bytes(), true),
        ] {
            let dict_bm = dict.map(|d| {
                let mut matcher = NeedleMatcher::new(needle, ci);
                let mut bm = Bitmap::new_zeroed(d.len());
                if let Some((offs, bytes)) = d.values().data().as_utf8_raw_parts() {
                    for i in 0..d.len() {
                        if let Some(s) = crate::codec::utf8_bytes_at(offs, bytes, i)
                            && matcher.matches(s)
                        {
                            let _ = bm.set(i, true);
                        }
                    }
                }
                bm
            });
            let expected = eval_utf8_substring(&decoded, needle, ci, dict_bm.as_ref()).unwrap();
            let expected_masked = expected.and(&active).unwrap();
            let got_raw = eval_utf8_block_substring_raw(
                &raw,
                &entry,
                n,
                &active,
                needle,
                ci,
                dict_bm.as_ref(),
                dict,
            )
            .unwrap();
            let got_masked = got_raw.and(&active).unwrap();
            assert_eq!(
                got_masked, expected_masked,
                "encoding={:?} ci={ci} mismatch",
                entry.encoding
            );
        }
    };

    // ConstNull, Const, Plain, Fsst, Rle(Plain), Rle(Fsst), Dict
    check_raw_parity(
        &DecodedColumn::Const {
            value: ScalarValue::Null(PhysicalType::Utf8),
            len: n,
        },
        WriteProfile::L1Compact,
        None,
    );
    check_raw_parity(
        &DecodedColumn::Const {
            value: ScalarValue::Utf8("Google".to_owned()),
            len: n,
        },
        WriteProfile::L1Compact,
        None,
    );

    let mut strs = Vec::with_capacity(n);
    let mut valid = Vec::with_capacity(n);
    for i in 0..n {
        if i % 11 == 0 {
            strs.push(String::new());
            valid.push(false);
        } else if i % 5 == 0 {
            strs.push(format!(
                "{{\"title\":\"Google Search {i}\",\"tag\":\"Alienación\"}}"
            ));
            valid.push(true);
        } else {
            strs.push(format!(
                "{{\"title\":\"Other Entry {i}\",\"tag\":\"ALIENACIÓN {i}\"}}"
            ));
            valid.push(true);
        }
    }
    let flat_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(
                Utf8Buffer::try_from_slices(strs.iter().map(String::as_str)).unwrap(),
            ),
            Some(Bitmap::from_bools(&valid)),
        )
        .unwrap(),
    );
    check_raw_parity(&flat_col, WriteProfile::L0Fast, None);
    check_raw_parity(&flat_col, WriteProfile::L1Compact, None);

    // Rle(Plain) and Rle(Fsst)
    let mut rle_vals = Vec::new();
    let mut rle_valid = Vec::new();
    let mut rle_ends = Vec::new();
    for r in 0..16usize {
        rle_ends.push(((r + 1) * 8) as u32);
        if r == 3 {
            rle_vals.push(String::new());
            rle_valid.push(false);
        } else if r % 4 == 0 {
            rle_vals.push(format!(
                "Google News Run {r} Alienación long repeated payload {r}"
            ));
            rle_valid.push(true);
        } else {
            rle_vals.push(format!(
                "Plain Run {r} ALIENACIÓN long repeated payload {r}"
            ));
            rle_valid.push(true);
        }
    }
    let rle_col = DecodedColumn::Rle(
        DecodedRleColumn::try_new(
            Arc::new(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(rle_vals.iter().map(String::as_str)).unwrap(),
                    ),
                    Some(Bitmap::from_bools(&rle_valid)),
                )
                .unwrap(),
            ),
            rle_ends,
        )
        .unwrap(),
    );
    check_raw_parity(&rle_col, WriteProfile::L0Fast, None);
    check_raw_parity(&rle_col, WriteProfile::L1Compact, None);

    // Dict
    let dict = FileDict::from_flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(
                Utf8Buffer::try_from_slices(["ALIENACIÓN", "Alienación", "Google", "other"])
                    .unwrap(),
            ),
            None,
        )
        .unwrap(),
        true,
    )
    .unwrap();
    let mut d_strs = Vec::with_capacity(n);
    let mut d_valid = Vec::with_capacity(n);
    for i in 0..n {
        if i % 13 == 0 {
            d_strs.push(String::new());
            d_valid.push(false);
        } else {
            d_strs.push(["Google", "Alienación", "ALIENACIÓN", "other"][i % 4].to_owned());
            d_valid.push(true);
        }
    }
    let dict_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(
                Utf8Buffer::try_from_slices(d_strs.iter().map(String::as_str)).unwrap(),
            ),
            Some(Bitmap::from_bools(&d_valid)),
        )
        .unwrap(),
    );
    check_raw_parity(&dict_col, WriteProfile::L1Compact, Some(&dict));

    // End-to-end CetraReader query with narrow trigram index + Unicode ILIKE + projection.
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("ts", PhysicalType::timestamp_utc(), false),
            FormatField::new("title", PhysicalType::Utf8, false),
        ])
        .unwrap(),
    );
    let total = 2000usize;
    let mut ts_vals = Vec::with_capacity(total);
    let mut titles = Vec::with_capacity(total);
    let mut expected_rows = Vec::new();
    for i in 0..total {
        ts_vals.push(1_700_000_000_000_000_000i64 + i as i64 * 1_000_000);
        if i == 1500 {
            titles.push("Proyecto Alienación Especial - 1500".to_owned());
            expected_rows.push(i);
        } else if i == 1501 {
            titles.push("PROYECTO ALIENACIÓN TOTAL - 1501".to_owned());
            expected_rows.push(i);
        } else {
            titles.push(format!("qqq mmm qqq mmm title {i:04}"));
        }
    }
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: ts_vals,
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(titles.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        total,
    )
    .unwrap();

    let opts = WriteOptions {
        profile: WriteProfile::L1Compact,
        mini_block_size: 256,
        row_group_size: 2000,
        narrow_trigram_cols: vec!["title".to_owned()],
        ..WriteOptions::default()
    };
    let mut file_bytes = Vec::new();
    let mut writer = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    writer.write_batch(&batch).unwrap();
    writer.finish().unwrap();

    let s3 = Arc::new(SimulatedS3Reader::from_bytes(
        file_bytes,
        SimulatedS3Config::default(),
    ));
    let reader = CetraReader::open(s3 as Arc<dyn RangeReader>, None).unwrap();
    for needle in ["Alienación".as_bytes(), "ALIENACIÓN".as_bytes()] {
        let req = ScanRequest {
            projection: Some(vec![0, 1]),
            substrings: vec![vec![SubstringQuery::ilike("title", needle)]],
            ..ScanRequest::default()
        };
        let scanned = reader.scan(&req).unwrap();
        let combined = concat_scanned_batches(&schema, &scanned);
        assert_eq!(combined.num_rows(), expected_rows.len());
        let DecodedFlat::Timestamp { values, .. } = combined
            .column(0)
            .unwrap()
            .materialize()
            .unwrap()
            .data()
            .clone()
        else {
            panic!("expected TimestampNs");
        };
        let expected_ts: Vec<i64> = expected_rows
            .iter()
            .map(|&i| 1_700_000_000_000_000_000i64 + i as i64 * 1_000_000)
            .collect();
        assert_eq!(values, expected_ts);
    }
}

#[test]
fn raw_utf8_block_substring_rejects_corrupt_const_plain_fsst_and_dict() {
    use crate::codec::{WriteProfile, encode_mini_block};
    use crate::format::read_framed_block;

    let n = 16usize;
    let active = Bitmap::new_ones(n);

    // 1. Const: reject BLOCK_FLAG_CONST_EMPTY_COLLECTION and invalid UTF-8.
    let mut const_entry = BlockEntry {
        first_row: 0,
        row_count: n as u16,
        null_count: 0,
        offset: 0,
        stored_len: 0,
        raw_len: 0,
        encoding: Encoding::Const,
        codec: Codec::None,
        block_flags: BLOCK_FLAG_CONST_EMPTY_COLLECTION,
        min_inline_len: 0,
        max_inline_len: 0,
        ext_flags: 0,
        reserved: [0; 2],
        min_inline: [0; 16],
        max_inline: [0; 16],
    };
    assert!(matches!(
        eval_utf8_block_substring_raw(&[], &const_entry, n, &active, b"", false, None, None),
        Err(FormatError::Corrupt { .. })
    ));
    const_entry.block_flags = 0;
    const_entry.min_inline_len = 2;
    const_entry.min_inline[..2].copy_from_slice(&[0xFF, 0xFE]);
    assert!(matches!(
        eval_utf8_block_substring_raw(&[], &const_entry, n, &active, b"", false, None, None),
        Err(FormatError::Corrupt { .. })
    ));

    // 2. Plain & FSST: truncated body must be rejected even when needle is empty!
    let plain_vals: Vec<String> = (0..n).map(|i| format!("alpha_row_{i:02}")).collect();
    let plain_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(
                Utf8Buffer::try_from_slices(plain_vals.iter().map(String::as_str)).unwrap(),
            ),
            None,
        )
        .unwrap(),
    );
    let plain_enc =
        encode_mini_block(&plain_col, &PhysicalType::Utf8, WriteProfile::L0Fast, None).unwrap();
    let mut plain_framed = Vec::new();
    let plain_entry = plain_enc
        .write_framed_entry(0, n as u16, 0, 3, &mut plain_framed)
        .unwrap();
    assert_eq!(plain_entry.encoding, Encoding::Plain);
    let plain_raw = read_framed_block(&plain_framed, MAX_BLOCK_RAW_BYTES)
        .unwrap()
        .2;
    assert!(matches!(
        eval_utf8_block_substring_raw(
            &plain_raw[..4],
            &plain_entry,
            n,
            &active,
            b"",
            false,
            None,
            None
        ),
        Err(FormatError::Corrupt { .. })
    ));

    let fsst_vals: Vec<String> = (0..64)
        .map(|i| format!("{{\"role\":\"assistant\",\"message\":\"hello world {i:04}\"}}"))
        .collect();
    let fsst_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(
                Utf8Buffer::try_from_slices(fsst_vals.iter().map(String::as_str)).unwrap(),
            ),
            None,
        )
        .unwrap(),
    );
    let fsst_enc = encode_mini_block(
        &fsst_col,
        &PhysicalType::Utf8,
        WriteProfile::L1Compact,
        None,
    )
    .unwrap();
    let mut fsst_framed = Vec::new();
    let fsst_entry = fsst_enc
        .write_framed_entry(0, 64, 0, 3, &mut fsst_framed)
        .unwrap();
    assert_eq!(fsst_entry.encoding, Encoding::Fsst);
    let fsst_raw = read_framed_block(&fsst_framed, MAX_BLOCK_RAW_BYTES)
        .unwrap()
        .2;
    let active64 = Bitmap::new_ones(64);
    assert!(matches!(
        eval_utf8_block_substring_raw(
            &fsst_raw[..8],
            &fsst_entry,
            64,
            &active64,
            b"",
            false,
            None,
            None
        ),
        Err(FormatError::Corrupt { .. })
    ));

    // 3. Dict: missing FileDict rejected; out-of-bounds code rejected even for empty needle,
    // all_zeros code_bm, and all_ones code_bm.
    let dict = FileDict::from_flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["alpha", "beta"]).unwrap()),
            None,
        )
        .unwrap(),
        true,
    )
    .unwrap();
    let dict_vals: Vec<&str> = (0..n).map(|i| ["alpha", "beta"][i % 2]).collect();
    let dict_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(dict_vals).unwrap()),
            None,
        )
        .unwrap(),
    );
    let dict_enc = encode_mini_block(
        &dict_col,
        &PhysicalType::Utf8,
        WriteProfile::L1Compact,
        Some(&dict),
    )
    .unwrap();
    let mut dict_framed = Vec::new();
    let dict_entry = dict_enc
        .write_framed_entry(0, n as u16, 0, 3, &mut dict_framed)
        .unwrap();
    assert_eq!(dict_entry.encoding, Encoding::Dict);
    let dict_raw = read_framed_block(&dict_framed, MAX_BLOCK_RAW_BYTES)
        .unwrap()
        .2;

    // Missing FileDict rejected.
    assert!(matches!(
        eval_utf8_block_substring_raw(&dict_raw, &dict_entry, n, &active, b"", false, None, None),
        Err(FormatError::Corrupt {
            reason: "Dict mini-block requires FileDict",
        })
    ));

    // Craft a dict block body with out-of-bounds code 99 (>= dict.len() == 2).
    let mut bad_dict_raw = Vec::new();
    bad_dict_raw.push(0u8); // sub_enc = ForBitpack
    bad_dict_raw.extend_from_slice(&99u32.to_le_bytes()); // base = 99
    bad_dict_raw.push(0u8); // bw = 0
    let all_zeros_bm = Bitmap::new_zeroed(dict.len());
    let all_ones_bm = Bitmap::new_ones(dict.len());
    for (needle, bm) in [
        (b"".as_slice(), None),
        (b"zz".as_slice(), Some(&all_zeros_bm)),
        (b"a".as_slice(), Some(&all_ones_bm)),
    ] {
        assert!(matches!(
            eval_utf8_block_substring_raw(
                &bad_dict_raw,
                &dict_entry,
                n,
                &active,
                needle,
                false,
                bm,
                Some(&dict),
            ),
            Err(FormatError::Corrupt {
                reason: "dict code out of bounds",
            })
        ));
    }
}

#[test]
fn reader_rejects_multi_chunk_payload_referencing_pack_without_edge_table() {
    use crate::payload::pack::ChunkPackBuilder;
    use crate::payload::{PayloadRefRow, encode_payload_refs};

    let pack_id = [0xD4u8; 16];
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("ts", PhysicalType::timestamp_utc(), false),
            FormatField::new("body", PhysicalType::Utf8, true),
        ])
        .unwrap(),
    );
    // Build a pseudo-random > 16 KiB payload so CetraWriter splits it into >= 2 chunks in `.ctpk`.
    let mut state = 0x1357_2468_abcd_ef01_u64;
    let mut big = String::with_capacity(20 * 1024);
    for _ in 0..(20 * 1024) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        big.push((b'a' + ((state >> 24) as u8 % 4)) as char);
    }
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: vec![1_700_000_000_000_000_000, 1_700_000_000_001_000_000],
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(["short_ok", big.as_str()]).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        2,
    )
    .unwrap();

    let pack_opts = PackWriteOptions {
        target_frame_raw_bytes: 8 * 1024,
        codec: Codec::None,
        zstd_level: 1,
        enable_trigram_skip: true,
        compress_toc_lz4: false,
        write_threads: 1,
        ..PackWriteOptions::default()
    };
    let mut pb = ChunkPackBuilder::new(pack_id, pack_opts);
    let opts = WriteOptions {
        profile: WriteProfile::L1Compact,
        payload_cols: vec!["body".to_owned()],
        pack_id: Some(pack_id),
        ..WriteOptions::default()
    };
    let mut file_bytes = Vec::new();
    let mut writer = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        Some(&mut pb),
    )
    .unwrap();
    writer.write_batch(&batch).unwrap();
    writer.finish().unwrap();
    let mut valid_pack_bytes = Vec::new();
    pb.finish(&mut valid_pack_bytes).unwrap();
    let valid_pack = ChunkPackReader::open(Arc::new(SliceReader::new(valid_pack_bytes))).unwrap();
    let chunk_count = valid_pack.toc().chunks.len();
    assert!(chunk_count >= 2);

    // Build a paired `.ctpk` with the exact same `pack_id` and `chunk_count` but `edge_table_len == 0`.
    let mut no_edge_pb = ChunkPackBuilder::new(pack_id, pack_opts);
    no_edge_pb.enable_boundary_tracking();
    for cid in 0..chunk_count as u32 {
        let mut c = Vec::with_capacity(4096);
        c.extend_from_slice(&cid.to_le_bytes());
        for _ in 4..4096 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            c.push(b'a' + ((state >> 24) as u8 % 4));
        }
        no_edge_pb.intern_chunk(&c).unwrap();
    }
    let mut no_edge_bytes = Vec::new();
    no_edge_pb.finish(&mut no_edge_bytes).unwrap();
    let no_edge_pack =
        Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(no_edge_bytes))).unwrap());
    assert_eq!(no_edge_pack.postscript().edge_table_len, 0);

    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, Arc::clone(&no_edge_pack));
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes)),
        Some(Arc::new(resolver)),
    )
    .unwrap();

    // End-to-end CetraReader::scan takes the inline short-circuit path (`scan_payload_refs_inline_substring`)
    // and must reject the 2-chunk row referencing the edge-table-less pack.
    let err_scan = reader
        .scan(&ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![SubstringQuery::like("body", "XYZ_ABSENT_999")]],
            ..ScanRequest::default()
        })
        .unwrap_err();
    assert!(matches!(
        err_scan,
        FormatError::Corrupt {
            reason: "multi-chunk row references pack without edge table",
        }
    ));

    // Direct `eval_payload_refs_substring_batch` short-circuit loop also rejects the 2-chunk row.
    let mut ref_bytes = Vec::new();
    encode_payload_refs(
        &[
            PayloadRefRow::Inline(b"short_ok".to_vec()),
            PayloadRefRow::Chunks(vec![(0, 0), (0, 1)]),
        ],
        &mut ref_bytes,
    )
    .unwrap();
    let crafted_flat =
        Arc::new(decode_payload_refs_flat(&ref_bytes, 2, MAX_BATCH_DECODED_BYTES).unwrap());
    let mask = Bitmap::new_ones(2);
    let err_eval = reader
        .eval_payload_refs_substring_batch(
            &[(crafted_flat, &mask)],
            b"XYZ_ABSENT_999",
            false,
            None,
            1,
            None,
            None,
        )
        .unwrap_err();
    assert!(matches!(
        err_eval,
        FormatError::Corrupt {
            reason: "multi-chunk row references pack without edge table",
        }
    ));
}

#[test]
fn take_rows_random_access_schema_compact_selection_all_and_min_savings_parity() {
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("ts", PhysicalType::timestamp_utc(), false),
            FormatField::new("bucket", PhysicalType::Int64, true),
            FormatField::new("score", PhysicalType::Float64, false),
            FormatField::new("service", PhysicalType::Utf8, true),
            FormatField::new("msg", PhysicalType::Utf8, true),
            FormatField::new("ok", PhysicalType::Bool, true),
        ])
        .unwrap(),
    );

    let n = 4200usize; // > 2048 rows across multiple mini-blocks and 2 RGs
    let mut ts_vals = Vec::with_capacity(n);
    let mut bucket_vals = Vec::with_capacity(n);
    let mut bucket_valid = Vec::with_capacity(n);
    let mut score_vals = Vec::with_capacity(n);
    let mut service_strs = Vec::with_capacity(n);
    let mut service_valid = Vec::with_capacity(n);
    let mut msg_strs = Vec::with_capacity(n);
    let mut msg_valid = Vec::with_capacity(n);
    let mut ok_bools = Vec::with_capacity(n);
    let mut ok_valid = Vec::with_capacity(n);

    let services = [
        "api-gateway",
        "auth-svc",
        "billing-worker",
        "llm-router",
        "eval-runner",
    ];
    let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
    for i in 0..n {
        ts_vals.push(1_700_000_000_000_000 + (i as i64) * 1_000_000);
        bucket_vals.push(((i * 7919) % 5000) as i64);
        bucket_valid.push(i % 13 != 0);

        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        // High-entropy finite float (mantissa + bounded exponent).
        let bits = (0x3ff0_0000_0000_0000u64) | (rng & 0x000f_ffff_ffff_ffffu64);
        score_vals.push(f64::from_bits(bits));

        service_strs.push(services[i % services.len()]);
        service_valid.push(i % 17 != 0);

        msg_strs.push(format!(
            "{{\"service\":\"{}\",\"status\":\"ok\",\"req\":\"req-{:06x}\",\"i\":{i}}}",
            services[i % services.len()],
            (i * 2654435761) & 0xff_ffff
        ));
        msg_valid.push(i % 19 != 0);

        ok_bools.push(i % 3 != 0);
        ok_valid.push(i % 11 != 0);
    }

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: ts_vals,
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Int64(bucket_vals),
                    Some(Bitmap::from_bools(&bucket_valid)),
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Float64(score_vals), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(service_strs).unwrap()),
                    Some(Bitmap::from_bools(&service_valid)),
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(msg_strs.iter().map(String::as_str)).unwrap(),
                    ),
                    Some(Bitmap::from_bools(&msg_valid)),
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Bool(Bitmap::from_bools(&ok_bools)),
                    Some(Bitmap::from_bools(&ok_valid)),
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    for write_threads in [1usize, 4] {
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.sort_cols = vec![0];
        opts.row_group_size = 2100;
        opts.mini_block_size = 1050;
        opts.write_threads = write_threads;

        let mut file_bytes = Vec::new();
        let mut writer = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        writer.finish().unwrap();

        let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();

        // Verify encodings & min_savings_pct guard on high-entropy Plain F64 blocks.
        assert!(
            reader.meta.rg_blocks(0, 0)[0].encoding == Encoding::DeltaBitpack,
            "ts should be DeltaBitpack"
        );
        assert!(
            reader.meta.rg_blocks(1, 0)[0].encoding == Encoding::ForBitpack,
            "bucket should be ForBitpack"
        );
        let score_blk = &reader.meta.rg_blocks(2, 0)[0];
        assert_eq!(score_blk.encoding, Encoding::Plain);
        assert_eq!(
            score_blk.codec,
            Codec::None,
            "high-entropy F64 block should fall back to Codec::None via 12% savings guard"
        );
        assert_eq!(reader.meta.rg_blocks(3, 0)[0].encoding, Encoding::Dict);
        // Col 4 (`msg`, ~65 B mean <= 128 B with `auto_promote_wide_utf8`) stays Core and uses FSST.
        assert_eq!(reader.meta.col_dir[4].locality_group, LocalityGroup::Core);
        assert_eq!(reader.meta.rg_blocks(4, 0)[0].encoding, Encoding::Fsst);
        assert_eq!(
            reader.meta.rg_blocks(5, 0)[0].encoding,
            Encoding::BitpackBool
        );

        let full = concat_scanned_batches(&schema, &reader.scan(&ScanRequest::default()).unwrap());
        assert_eq!(full.num_rows(), n);

        let indices_100: Vec<u64> = (0..100u64).map(|i| (i * 41 + 7) % (n as u64)).collect();
        let mut sorted_unique = indices_100.clone();
        sorted_unique.sort_unstable();
        sorted_unique.dedup();
        let expected_mask = {
            let mut bm = Bitmap::new_zeroed(n);
            for &r in &sorted_unique {
                let _ = bm.set(r as usize, true);
            }
            bm
        };
        let masked = DecodedBatch::try_new_shared(
            Arc::clone(&schema),
            full.columns().to_vec(),
            n,
            Selection::Mask(expected_mask),
        )
        .unwrap();
        let expected = DecodedBatch::concat(Arc::clone(&schema), &[&masked]).unwrap();

        for read_threads in [1usize, 4] {
            let taken = reader.take_rows(&indices_100, None, read_threads).unwrap();
            for b in &taken {
                assert!(matches!(b.selection(), Selection::All));
            }
            let got = concat_scanned_batches(&schema, &taken);
            assert_eq!(got.num_rows(), sorted_unique.len());
            for c in 0..schema.len() {
                assert!(
                    got.column(c)
                        .unwrap()
                        .semantic_eq(expected.column(c).unwrap()),
                    "random_access take_rows mismatch col={c} wt={write_threads} rt={read_threads}"
                );
            }

            let taken_zero = reader
                .take_rows(&indices_100, Some(&[]), read_threads)
                .unwrap();
            for b in &taken_zero {
                assert!(matches!(b.selection(), Selection::All));
            }
            let zero_rows: usize = taken_zero.iter().map(DecodedBatch::num_rows).sum();
            assert_eq!(zero_rows, sorted_unique.len());
        }
    }
}

#[test]
fn b4_point_mode_mixed_shredded_and_residual_or_is_not_null_map_predicates() {
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("attributes", PhysicalType::map_utf8(), true),
        ])
        .unwrap(),
    );
    // 32 rows: "k1" is dense (promoted, res_count == 0); "k2" is rare (stays in residual); row 31 is NULL.
    let mut ids = Vec::with_capacity(32);
    let mut entries: Vec<Option<Vec<(String, String)>>> = Vec::with_capacity(32);
    for i in 0..32i64 {
        ids.push(i);
        if i == 31 {
            entries.push(None);
        } else if i == 5 {
            entries.push(Some(vec![
                ("k1".to_owned(), "v1".to_owned()),
                ("k2".to_owned(), "v2".to_owned()),
            ]));
        } else {
            entries.push(Some(vec![("k1".to_owned(), "v1".to_owned())]));
        }
    }
    let mut map_offsets = vec![0u32];
    let mut key_offsets = vec![0u32];
    let mut key_bytes = Vec::new();
    let mut val_offsets = vec![0u32];
    let mut val_bytes = Vec::new();
    let mut val_nulls = Bitmap::new_zeroed(32);
    let mut total_entries = 0u32;
    for (r, opt) in entries.iter().enumerate() {
        if let Some(kvs) = opt {
            let _ = val_nulls.set(r, true);
            for (k, v) in kvs {
                key_bytes.extend_from_slice(k.as_bytes());
                key_offsets.push(key_bytes.len() as u32);
                val_bytes.extend_from_slice(v.as_bytes());
                val_offsets.push(val_bytes.len() as u32);
                total_entries += 1;
            }
        }
        map_offsets.push(total_entries);
    }
    let keys_u = RawUtf8Buffer::try_new(key_offsets, key_bytes).unwrap();
    let vals_u = RawUtf8Buffer::try_new(val_offsets, val_bytes).unwrap();
    let map_data = MapUtf8Buffer::try_new(map_offsets, keys_u, vals_u, None).unwrap();
    let map_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(DecodedFlat::MapUtf8(Box::new(map_data)), Some(val_nulls))
            .unwrap(),
    );
    let id_col =
        DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap());
    let batch = DecodedBatch::try_new_all(Arc::clone(&schema), vec![id_col, map_col], 32).unwrap();

    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.mini_block_size = 16; // MB 0 has 0 nulls; MB 1 has 1 null (row 31).
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();
    let sm = reader
        .meta()
        .schema_meta
        .shredded_maps
        .iter()
        .find(|s| s.logical_col_idx == 1)
        .expect("attributes must be shredded");
    let k1 = sm.keys.iter().find(|k| k.key == "k1").expect("k1 promoted");
    assert_eq!(k1.residual_count, 0);
    assert!(sm.keys.iter().all(|k| k.key != "k2"));

    // (a) Point mode: k1 = 'v1' AND unshredded k2 = 'v2' with map_keys: [("attributes", "k1")].
    let out_a = reader
        .scan(&ScanRequest {
            coalesce_mode: CoalesceMode::Point,
            map_projections: HashMap::from([(
                "attributes".to_owned(),
                MapReadMode::Keys(vec!["k1".to_owned()]),
            )]),
            predicates: vec![
                Predicate {
                    column: "attributes".to_owned(),
                    map_key: Some("k1".to_owned()),
                    pred: ZonePred::Eq(ZoneValue::Bytes(b"v1".to_vec())),
                },
                Predicate {
                    column: "attributes".to_owned(),
                    map_key: Some("k2".to_owned()),
                    pred: ZonePred::Eq(ZoneValue::Bytes(b"v2".to_vec())),
                },
            ],
            ..ScanRequest::default()
        })
        .unwrap();
    let got_a = concat_scanned_batches(&schema, &out_a);
    assert_eq!(got_a.num_rows(), 1);
    assert_eq!(
        got_a.column(0).unwrap().get_scalar(0).unwrap(),
        ScalarValue::Int64(5)
    );

    // (b) Point mode: k1 = 'v1' AND attributes IS NOT NULL.
    let out_b = reader
        .scan(&ScanRequest {
            coalesce_mode: CoalesceMode::Point,
            map_projections: HashMap::from([(
                "attributes".to_owned(),
                MapReadMode::Keys(vec!["k1".to_owned()]),
            )]),
            predicates: vec![
                Predicate {
                    column: "attributes".to_owned(),
                    map_key: Some("k1".to_owned()),
                    pred: ZonePred::Eq(ZoneValue::Bytes(b"v1".to_vec())),
                },
                Predicate {
                    column: "attributes".to_owned(),
                    map_key: None,
                    pred: ZonePred::IsNotNull,
                },
            ],
            ..ScanRequest::default()
        })
        .unwrap();
    let got_b = concat_scanned_batches(&schema, &out_b);
    assert_eq!(got_b.num_rows(), 31);
}

#[test]
fn b7_l0_aliased_chunks_budget_and_streaming_l0_substring_scan() {
    // 1. Adversarial ParsedL0Payload with 1 4 MiB frame and 65 aliased ChunkLocs (260 MiB > 256 MiB).
    let raw_len = 4 * 1024 * 1024usize;
    let frame_raw = vec![b'B'; raw_len];
    let mut framed = Vec::new();
    let info =
        crate::format::write_framed_pack_frame(&frame_raw, Codec::Lz4, 0, 3, &mut framed).unwrap();
    let chunk_count = 65u32;
    let header_len = 16 + 16 + chunk_count as usize * 12;
    let mut l0_buf = Vec::with_capacity(header_len + framed.len());
    l0_buf.extend_from_slice(&L0_PAYLOAD_DIR_MAGIC);
    l0_buf.extend_from_slice(&1u32.to_le_bytes());
    l0_buf.extend_from_slice(&chunk_count.to_le_bytes());
    l0_buf.extend_from_slice(&0u32.to_le_bytes());
    l0_buf.extend_from_slice(&(header_len as u64).to_le_bytes());
    l0_buf.extend_from_slice(&info.stored_len.to_le_bytes());
    l0_buf.extend_from_slice(&info.raw_len.to_le_bytes());
    for _ in 0..chunk_count {
        l0_buf.extend_from_slice(
            &ChunkLoc {
                frame_id: 0,
                offset_in_frame: 0,
                raw_len: raw_len as u32,
            }
            .encode(),
        );
    }
    l0_buf.extend_from_slice(&framed);

    let parsed = ParsedL0Payload::parse(Bytes::from(l0_buf)).unwrap();
    let all_cids: Vec<u32> = (0..chunk_count).collect();
    assert!(matches!(
        parsed.read_chunks_vec(&all_cids),
        Err(FormatError::BoundsExceeded { .. })
    ));

    // 2. Multi-frame L0 file scanned via streaming frame-at-a-time substring search (including Greek Final Sigma).
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("body", PhysicalType::Utf8, true),
        ])
        .unwrap(),
    );
    let mut ids = Vec::new();
    let mut body_offs = vec![0u32];
    let mut body_bytes = Vec::new();
    for i in 0..10i64 {
        ids.push(i);
        let s = if i == 4 {
            format!(
                "{}ΟΔΥΣΣΕΥΣ_TARGET_{}",
                "a".repeat(20_000),
                "b".repeat(20_000)
            )
        } else {
            format!("row_{i:02}_filler_").repeat(2_000)
        };
        body_bytes.extend_from_slice(s.as_bytes());
        body_offs.push(body_bytes.len() as u32);
    }
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_new(body_offs, body_bytes).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        10,
    )
    .unwrap();
    let mut opts = test_spans_write_options(WriteProfile::L0Fast);
    opts.payload_cols = vec!["body".to_owned()];
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();
    let out = reader
        .scan(&ScanRequest {
            substrings: vec![vec![SubstringQuery {
                column: "body".to_owned(),
                needle: "οδυσσευς_target".as_bytes().to_vec(),
                case_insensitive: true,
            }]],
            ..ScanRequest::default()
        })
        .unwrap();
    let got = concat_scanned_batches(&schema, &out);
    assert_eq!(got.num_rows(), 1);
    assert_eq!(
        got.column(0).unwrap().get_scalar(0).unwrap(),
        ScalarValue::Int64(4)
    );
}

#[test]
fn m20_m22_empty_file_validation_id_lookup_date_decimal_and_dict_has_nan() {
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("d", PhysicalType::Date32, false),
            FormatField::new(
                "dec",
                PhysicalType::Decimal128 {
                    precision: 18,
                    scale: 4,
                },
                false,
            ),
            FormatField::new("score", PhysicalType::Float64, false),
        ])
        .unwrap(),
    );

    // 1. Empty file must still validate unknown filter/id_lookup/substring/map_keys columns.
    let mut empty_bytes = Vec::new();
    let w = CetraWriter::new(
        std::io::Cursor::new(&mut empty_bytes),
        Arc::clone(&schema),
        WriteOptions::new(WriteProfile::L0Fast),
        None,
    )
    .unwrap();
    w.finish().unwrap();
    let empty_reader = CetraReader::open(Arc::new(SliceReader::new(empty_bytes)), None).unwrap();
    assert!(matches!(
        empty_reader.scan(&ScanRequest {
            predicates: vec![Predicate {
                column: "does_not_exist".to_owned(),
                map_key: None,
                pred: ZonePred::IsNotNull,
            }],
            ..ScanRequest::default()
        }),
        Err(FormatError::SchemaMismatch { .. })
    ));
    assert!(matches!(
        empty_reader.scan(&ScanRequest {
            id_lookups: vec![IdLookup::eq("score", 1.0f64.to_le_bytes())],
            ..ScanRequest::default()
        }),
        Err(FormatError::SchemaMismatch { .. })
    ));

    // 2. Non-empty file: IdLookup succeeds on Date (4B LE) and Decimal128 (16B LE).
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Date32(vec![19_000, 19_001, 19_002]), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Decimal128 {
                        values: vec![100_000, 200_000, 300_000],
                        precision: 18,
                        scale: 4,
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Float64(vec![1.0, f64::NAN, 2.0]), None)
                    .unwrap(),
            ),
        ],
        3,
    )
    .unwrap();
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        WriteOptions::new(WriteProfile::L1Compact),
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();
    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();

    let date_hits = reader
        .scan(&ScanRequest {
            id_lookups: vec![IdLookup::eq("d", 19_001i32.to_le_bytes())],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(concat_scanned_batches(&schema, &date_hits).num_rows(), 1);

    let dec_hits = reader
        .scan(&ScanRequest {
            id_lookups: vec![IdLookup::eq("dec", 300_000i128.to_le_bytes())],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(concat_scanned_batches(&schema, &dec_hits).num_rows(), 1);

    // 3. m20: eval_dict_pred propagates has_nan so F64 DecodedDictColumn containing NaN evaluates accurately.
    let dict_vals = Arc::new(
        DecodedFlatColumn::try_new(DecodedFlat::Float64(vec![1.0, f64::NAN, 5.0]), None).unwrap(),
    );
    let dict_col = DecodedDictColumn::try_new(dict_vals, vec![0, 1, 2, 1], None).unwrap();
    let bm_eq_nan =
        eval_dict_pred(&dict_col, &ZonePred::Eq(ZoneValue::F64(f64::NAN)), true).unwrap();
    assert_eq!(bm_eq_nan.iter_ones().collect::<Vec<_>>(), vec![1, 3]);
    let bm_lt_2 = eval_dict_pred(&dict_col, &ZonePred::Lt(ZoneValue::F64(2.0)), true).unwrap();
    assert_eq!(bm_lt_2.iter_ones().collect::<Vec<_>>(), vec![0]);

    // 4. m20: FileDict PhysicalType mismatch is rejected on hot_dict / open.
    let str_schema = Arc::new(
        FormatSchema::try_new(vec![FormatField::new("model", PhysicalType::Utf8, false)]).unwrap(),
    );
    let mut offs = vec![0u32];
    let mut data = Vec::new();
    let models = ["gpt-4o", "claude-3", "gemini-2"];
    for i in 0..64usize {
        data.extend_from_slice(models[i % models.len()].as_bytes());
        offs.push(data.len() as u32);
    }
    let str_batch = DecodedBatch::try_new_all(
        Arc::clone(&str_schema),
        vec![DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_new(offs, data).unwrap()),
                None,
            )
            .unwrap(),
        )],
        64,
    )
    .unwrap();
    let mut dict_file = Vec::new();
    let mut w2 = CetraWriter::new(
        std::io::Cursor::new(&mut dict_file),
        Arc::clone(&str_schema),
        test_spans_write_options(WriteProfile::L1Compact),
        None,
    )
    .unwrap();
    w2.write_batch(&str_batch).unwrap();
    w2.finish().unwrap();

    let mut meta = CetraFileMeta::read_from(&SliceReader::new(dict_file), None).unwrap();
    assert!(meta.hot_dict(0).unwrap().is_some());
    // Replace the hot dict bytes with a validly encoded Binary FileDict for a Utf8 column.
    let bin_dict = FileDict::from_flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Binary(
                BinaryBuffer::try_from_slices([b"aaa".as_slice(), b"bbb"]).unwrap(),
            ),
            None,
        )
        .unwrap(),
        true,
    )
    .unwrap();
    let bin_dict_bytes = bin_dict.encode(Codec::None, 3).unwrap();
    meta.col_dir[0].dict_offset = 0;
    meta.col_dir[0].dict_len = bin_dict_bytes.len() as u32;
    meta.hot_dict_bytes = Bytes::from(bin_dict_bytes);
    assert!(matches!(
        meta.hot_dict(0),
        Err(FormatError::Corrupt {
            reason: "dictionary data type does not match column schema"
        })
    ));
}

#[test]
fn m2_runtime_scan_and_take_reject_block_entry_header_mismatch() {
    let schema =
        FormatSchema::try_new_arc(vec![FormatField::new("val", PhysicalType::Int64, false)])
            .unwrap();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::Int64((0..64i64).collect()), None).unwrap(),
        )],
        64,
    )
    .unwrap();
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        WriteOptions::new(WriteProfile::L0Fast),
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes.clone())), None).unwrap();
    let blk = reader.meta().block_dir[0];
    assert!(blk.stored_len > 0);
    let blk_start = blk.offset as usize;
    let blk_end = blk_start + BLOCK_FRAME_HEADER_LEN + blk.stored_len as usize;

    // 1. Flip SB header byte without updating CRC -> ChecksumMismatch during scan & take_rows.
    let mut bad_crc = file_bytes.clone();
    bad_crc[blk_start + 2] = if blk.encoding == Encoding::Plain {
        Encoding::Rle as u8
    } else {
        Encoding::Plain as u8
    };
    let r_crc = CetraReader::open(Arc::new(SliceReader::new(bad_crc)), None).unwrap();
    assert!(matches!(
        r_crc.scan(&ScanRequest::default()),
        Err(FormatError::ChecksumMismatch { .. })
    ));
    assert!(matches!(
        r_crc.take_rows(&[0], None, 1),
        Err(FormatError::ChecksumMismatch { .. })
    ));

    // 2. Recompute SB header-inclusive CRC with wrong encoding -> read_framed_block_checked_cow
    //    rejects mismatch against BlockEntry as Corrupt during scan & take_rows.
    let mut bad_enc = file_bytes;
    bad_enc[blk_start + 2] = if blk.encoding == Encoding::Plain {
        Encoding::Rle as u8
    } else {
        Encoding::Plain as u8
    };
    let recomputed = crate::format::block_frame_crc(
        &bad_enc[blk_start..blk_start + 12],
        &bad_enc[blk_start + BLOCK_FRAME_HEADER_LEN..blk_end],
    );
    bad_enc[blk_start + 12..blk_start + 16].copy_from_slice(&recomputed.to_le_bytes());
    let r_enc = CetraReader::open(Arc::new(SliceReader::new(bad_enc)), None).unwrap();
    assert!(matches!(
        r_enc.scan(&ScanRequest::default()),
        Err(FormatError::Corrupt { .. })
    ));
    assert!(matches!(
        r_enc.take_rows(&[0], None, 1),
        Err(FormatError::Corrupt { .. })
    ));
}

#[test]
fn m12_sort_desc_hint_unsorted_safety_point_head_and_scan_coalescing() {
    // 1. Unsorted file with sort_desc_hint + limit must NOT silently drop newest rows.
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("ts", PhysicalType::timestamp_utc(), false),
        FormatField::new("tag", PhysicalType::Int64, false),
        FormatField::new("body", PhysicalType::Utf8, false),
    ])
    .unwrap();

    let unsorted_ts = vec![100i64, 200, 300, 400, 50, 150, 999, 250];
    let unsorted_tags: Vec<i64> = (0..8).collect();
    let unsorted_bodies: Vec<String> = (0..8).map(|i| format!("row-{i}")).collect();
    let unsorted_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: unsorted_ts,
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(unsorted_tags), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(
                            unsorted_bodies
                                .iter()
                                .map(String::as_str)
                                .collect::<Vec<_>>(),
                        )
                        .unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        8,
    )
    .unwrap();

    let mut unsorted_opts = WriteOptions::new(WriteProfile::L0Fast);
    unsorted_opts.sort_cols = vec![0]; // Declared sorted, but actual MB zone maps are non-monotonic!
    unsorted_opts.mini_block_size = 4;
    unsorted_opts.row_group_size = 8;
    let mut unsorted_bytes = Vec::new();
    let mut wu = CetraWriter::new(
        std::io::Cursor::new(&mut unsorted_bytes),
        Arc::clone(&schema),
        unsorted_opts,
        None,
    )
    .unwrap();
    wu.write_batch(&unsorted_batch).unwrap();
    wu.finish().unwrap();

    let unsorted_reader =
        CetraReader::open(Arc::new(SliceReader::new(unsorted_bytes)), None).unwrap();
    assert!(!unsorted_reader.is_sort_col0_mb_monotonic());
    let out_unsorted = unsorted_reader
        .scan(&ScanRequest {
            sort_desc_hint: true,
            limit: Some(2),
            coalesce_mode: CoalesceMode::Scan,
            ..ScanRequest::default()
        })
        .unwrap();
    let merged_unsorted = concat_scanned_batches(&schema, &out_unsorted);
    assert_eq!(merged_unsorted.num_rows(), 8);
    let got_ts_col = merged_unsorted.column(0).unwrap().materialize().unwrap();
    let DecodedFlat::Timestamp { values: got_ts, .. } = got_ts_col.data() else {
        panic!("expected TimestampNs");
    };
    assert!(got_ts.contains(&999));

    // 2. Forward CoalesceMode::Point + limit returns exact head rows.
    let out_point_head = unsorted_reader
        .scan(&ScanRequest {
            sort_desc_hint: false,
            limit: Some(3),
            coalesce_mode: CoalesceMode::Point,
            ..ScanRequest::default()
        })
        .unwrap();
    let merged_head = concat_scanned_batches(&schema, &out_point_head);
    assert_eq!(merged_head.num_rows(), 3);
    let head_ts_col = merged_head.column(0).unwrap().materialize().unwrap();
    let DecodedFlat::Timestamp {
        values: head_ts, ..
    } = head_ts_col.data()
    else {
        panic!("expected TimestampNs");
    };
    assert_eq!(head_ts.as_slice(), &[100i64, 200, 300]);

    // 3. Sorted 2-RG multi-MB file with external .ctpk payload + CoalesceMode::Scan + desc_limit:
    //    - Uses 1 Phase-1 GET wave per RG (not serial per-MB waves).
    //    - Trims the final active MB mask to its tail BEFORE resolving .ctpk payload chunks.
    let n = 64usize; // 2 RGs * 32 rows = 4 MBs of 8 rows per RG.
    let sorted_ts: Vec<i64> = (0..n as i64).map(|i| 10_000 + i * 10).collect();
    let sorted_tags: Vec<i64> = (0..n as i64).map(|i| i % 2).collect(); // even rows match tag == 0
    let sorted_bodies: Vec<String> = (0..n)
        .map(|i| format!("payload-row-{i:03}-{}", "X".repeat(400)))
        .collect();
    let sorted_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: sorted_ts,
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(sorted_tags), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(
                            sorted_bodies.iter().map(String::as_str).collect::<Vec<_>>(),
                        )
                        .unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let pack_id = [0x99u8; 16];
    let mut pb = ChunkPackBuilder::new(
        pack_id,
        PackWriteOptions {
            target_frame_raw_bytes: 512, // Each chunk gets its own small frame so S3 pack bytes reflect exact chunks fetched!
            ..test_pack_opts()
        },
    );
    let mut sorted_opts = WriteOptions::new(WriteProfile::L1Compact);
    sorted_opts.sort_cols = vec![0];
    sorted_opts.payload_cols = vec!["body".to_owned()];
    sorted_opts.pack_id = Some(pack_id);
    sorted_opts.row_group_size = 32;
    sorted_opts.mini_block_size = 8;

    let mut sorted_bytes = Vec::new();
    {
        let mut ws = CetraWriter::new(
            std::io::Cursor::new(&mut sorted_bytes),
            Arc::clone(&schema),
            sorted_opts,
            Some(&mut pb),
        )
        .unwrap();
        ws.write_batch(&sorted_batch).unwrap();
        ws.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    struct CountingRangeReader {
        inner: SliceReader,
        waves: std::sync::atomic::AtomicUsize,
        ranges_fetched: std::sync::atomic::AtomicUsize,
    }
    impl CountingRangeReader {
        fn new(bytes: Vec<u8>) -> Self {
            Self {
                inner: SliceReader::new(bytes),
                waves: std::sync::atomic::AtomicUsize::new(0),
                ranges_fetched: std::sync::atomic::AtomicUsize::new(0),
            }
        }
        fn reset(&self) {
            self.waves.store(0, std::sync::atomic::Ordering::Relaxed);
            self.ranges_fetched
                .store(0, std::sync::atomic::Ordering::Relaxed);
        }
        fn waves(&self) -> usize {
            self.waves.load(std::sync::atomic::Ordering::Relaxed)
        }
        fn ranges_fetched(&self) -> usize {
            self.ranges_fetched
                .load(std::sync::atomic::Ordering::Relaxed)
        }
    }
    impl RangeReader for CountingRangeReader {
        fn file_len(&self) -> u64 {
            self.inner.file_len()
        }
        fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
            self.waves
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.ranges_fetched
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.inner.read_range(range)
        }
        fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
            if !ranges.is_empty() {
                self.waves
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.ranges_fetched
                    .fetch_add(ranges.len(), std::sync::atomic::Ordering::Relaxed);
            }
            self.inner.read_ranges(ranges)
        }
    }

    let s3_data = Arc::new(CountingRangeReader::new(sorted_bytes));
    let s3_pack = Arc::new(CountingRangeReader::new(pack_bytes));
    let pack_reader = Arc::new(ChunkPackReader::open(s3_pack.clone()).unwrap());
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, pack_reader);

    let sorted_reader = CetraReader::open(s3_data.clone(), Some(Arc::new(resolver))).unwrap();
    assert!(sorted_reader.is_sort_col0_mb_monotonic());
    assert_eq!(sorted_reader.meta().rg_dir.len(), 2);

    // Filtered Scan + desc_limit=3: matches even rows in RG 1 (rows 62, 60, 58) — all inside MB 3!
    // With 1 Phase-1 GET wave + 1 Phase-2 GET wave in RG 1 (2 waves total, NOT 4+ serial MB waves),
    // and pack reads ONLY 3 frames (not all 4 even rows in MB 3)!
    s3_data.reset();
    s3_pack.reset();
    let desc_filtered = sorted_reader
        .scan(&ScanRequest {
            predicates: vec![Predicate::new("tag", ZonePred::Eq(ZoneValue::I64(0)))],
            sort_desc_hint: true,
            limit: Some(3),
            coalesce_mode: CoalesceMode::Scan,
            ..ScanRequest::default()
        })
        .unwrap();
    let data_waves = s3_data.waves();
    let pack_ranges_filtered = s3_pack.ranges_fetched();
    assert!(
        data_waves <= 2,
        "expected <= 2 coalesced RG waves (Phase-1 + Phase-2), got {data_waves}"
    );
    // Each chunk is in its own 512B frame -> 3 trimmed tail rows fetch <= 3 ranges (far fewer than 32 chunks in RG 1).
    assert!(
        pack_ranges_filtered <= 3,
        "expected payload fetches only for the 3 trimmed tail rows, got {pack_ranges_filtered} ranges"
    );

    let merged_desc = concat_scanned_batches(&schema, &desc_filtered);
    assert_eq!(merged_desc.num_rows(), 3);
    let d_ts_col = merged_desc.column(0).unwrap().materialize().unwrap();
    let DecodedFlat::Timestamp { values: d_ts, .. } = d_ts_col.data() else {
        panic!("expected TimestampNs");
    };
    let mut d_ts_sorted = d_ts.clone();
    d_ts_sorted.sort_unstable();
    assert_eq!(d_ts_sorted, vec![10_000 + 580, 10_000 + 600, 10_000 + 620]);

    // Unfiltered Scan + desc_limit=10 spans MB 3 (8 rows) + tail 2 rows of MB 2 (rows 54, 55).
    let desc_unfiltered = sorted_reader
        .scan(&ScanRequest {
            sort_desc_hint: true,
            limit: Some(10),
            coalesce_mode: CoalesceMode::Scan,
            ..ScanRequest::default()
        })
        .unwrap();
    let merged_unfilt = concat_scanned_batches(&schema, &desc_unfiltered);
    assert_eq!(merged_unfilt.num_rows(), 10);
    let u_ts_col = merged_unfilt.column(0).unwrap().materialize().unwrap();
    let DecodedFlat::Timestamp { values: u_ts, .. } = u_ts_col.data() else {
        panic!("expected TimestampNs");
    };
    let mut u_ts_sorted = u_ts.clone();
    u_ts_sorted.sort_unstable();
    let expected_tail10: Vec<i64> = (54..64).map(|i| 10_000 + i * 10).collect();
    assert_eq!(u_ts_sorted, expected_tail10);
}

#[test]
fn binary_external_payload_end_to_end_l0_l1_stpk_predicates_and_gdpr() {
    use crate::format::{BLOB_MAX_CHUNK_BYTES, Codec};
    use crate::gdpr::{GdprFileInput, gdpr_rewrite_day};

    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("user_id", PhysicalType::Utf8, false),
            FormatField::new("blob", PhysicalType::Binary, true),
        ])
        .unwrap(),
    );

    // 1. Validate CetraWriter::new rejects payload_cols overlapping sort_cols / bloom_cols / hot_bloom_col.
    {
        let mut bad_sort = WriteOptions::new(WriteProfile::L1Compact);
        bad_sort.payload_cols = vec!["blob".to_owned()];
        bad_sort.sort_cols = vec![2];
        let mut buf = Vec::new();
        assert!(matches!(
            CetraWriter::new(
                std::io::Cursor::new(&mut buf),
                Arc::clone(&schema),
                bad_sort,
                None
            ),
            Err(FormatError::SchemaMismatch { .. })
        ));

        let mut bad_bloom = WriteOptions::new(WriteProfile::L1Compact);
        bad_bloom.payload_cols = vec!["blob".to_owned()];
        bad_bloom.bloom_cols = vec!["blob".to_owned()];
        assert!(matches!(
            CetraWriter::new(
                std::io::Cursor::new(&mut buf),
                Arc::clone(&schema),
                bad_bloom,
                None
            ),
            Err(FormatError::SchemaMismatch { .. })
        ));

        let mut bad_hot = WriteOptions::new(WriteProfile::L1Compact);
        bad_hot.payload_cols = vec!["blob".to_owned()];
        bad_hot.hot_bloom_col = Some("blob".to_owned());
        assert!(matches!(
            CetraWriter::new(
                std::io::Cursor::new(&mut buf),
                Arc::clone(&schema),
                bad_hot,
                None
            ),
            Err(FormatError::SchemaMismatch { .. })
        ));
    }

    // Build mixed Binary blobs:
    // row 0: NULL (u_keep)
    // row 1: 0 B inline (u_keep)
    // row 2: 16 B inline with invalid UTF-8 bytes (u_keep)
    // row 3: 12 KiB small blob (< 32 KiB, batched) (u_keep)
    // row 4: 64 KiB incompressible PNG-like blob (>= 32 KiB -> dedicated Codec::None frame) (u_keep)
    // row 5: 256 KiB compressible PDF-like blob (>= 32 KiB -> dedicated Zstd/Lz4 frame) (u_erase)
    // row 6: 5 MiB multi-chunk blob (> 4 MiB -> splits into 2 dedicated frames at BLOB_MAX_CHUNK_BYTES) (u_keep)
    let mut png_64k = vec![0u8; 64 * 1024];
    png_64k[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut state = 0x517c_c1b7_2722_0a95u64;
    for b in &mut png_64k[8..] {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *b = (state & 0xFF) as u8;
    }

    let mut pdf_256k = Vec::with_capacity(256 * 1024);
    let mut pdf_obj = 0u32;
    while pdf_256k.len() < 256 * 1024 {
        let entry = format!(
            "%PDF-1.7 obj={pdf_obj:05} page={} hash={:08x} << /Type /Catalog /Text (compressible_binary_pdf_payload) >>\n",
            pdf_obj % 64,
            pdf_obj.wrapping_mul(2_654_435_761)
        );
        let b = entry.as_bytes();
        let take = b.len().min(256 * 1024 - pdf_256k.len());
        pdf_256k.extend_from_slice(&b[..take]);
        pdf_obj += 1;
    }

    let mut big_5m = vec![0xA5u8; BLOB_MAX_CHUNK_BYTES + 1024 * 1024];
    for (i, chunk) in big_5m.chunks_mut(1024).enumerate() {
        let tag = (i as u32).to_le_bytes();
        chunk[..4].copy_from_slice(&tag);
        chunk[4] = 0xFF; // non-UTF-8 byte
    }

    let small_12k = vec![0xFEu8; 12 * 1024];
    let inline_16 = vec![
        0xFF, 0x00, 0xFE, 0x80, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
    ];
    let expected_blobs: Vec<Option<Vec<u8>>> = vec![
        None,
        Some(Vec::new()),
        Some(inline_16),
        Some(small_12k),
        Some(png_64k),
        Some(pdf_256k),
        Some(big_5m),
    ];
    let user_ids = [
        "u_keep", "u_keep", "u_keep", "u_keep", "u_keep", "u_erase", "u_keep",
    ];

    let mut ids = Vec::new();
    let mut uid_offs = vec![0u32];
    let mut uid_bytes = Vec::new();
    let mut blob_offs = vec![0u32];
    let mut blob_bytes = Vec::new();
    let mut blob_nulls = Bitmap::new_ones(expected_blobs.len());
    for (r, (uid, blob_opt)) in user_ids.iter().zip(expected_blobs.iter()).enumerate() {
        ids.push(r as i64);
        uid_bytes.extend_from_slice(uid.as_bytes());
        uid_offs.push(uid_bytes.len() as u32);
        match blob_opt {
            Some(b) => blob_bytes.extend_from_slice(b),
            None => {
                let _ = blob_nulls.set(r, false);
            }
        }
        blob_offs.push(blob_bytes.len() as u32);
    }

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_new(uid_offs, uid_bytes).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(BinaryBuffer::try_new(blob_offs, blob_bytes).unwrap()),
                    Some(blob_nulls),
                )
                .unwrap(),
            ),
        ],
        expected_blobs.len(),
    )
    .unwrap();

    // 2. L0Fast write & read parity (1T == 4T bit-exact).
    let write_l0 = |threads: usize| -> Vec<u8> {
        let mut opts = WriteOptions::new(WriteProfile::L0Fast);
        opts.payload_cols = vec!["blob".to_owned()];
        opts.write_threads = threads;
        let mut buf = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut buf),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
        buf
    };
    let l0_1t = write_l0(1);
    let l0_4t = write_l0(4);
    assert_eq!(l0_1t, l0_4t, "L0Fast Binary 1T == 4T must be bit-exact");
    let l0_reader = CetraReader::open(Arc::new(SliceReader::new(l0_1t)), None).unwrap();
    l0_reader.verify_full().unwrap();
    let l0_scanned =
        concat_scanned_batches(&schema, &l0_reader.scan(&ScanRequest::default()).unwrap());
    let l0_bin = l0_scanned.column(2).unwrap().materialize().unwrap();
    for (r, exp) in expected_blobs.iter().enumerate() {
        let actual = l0_bin.get_scalar(r).unwrap();
        match exp {
            None => assert_eq!(actual, ScalarValue::Null(PhysicalType::Binary)),
            Some(b) => assert_eq!(actual, ScalarValue::Binary(b.clone())),
        }
    }

    // 3. L1Compact + .ctpk write (1T == 4T bit-exact).
    let pack_id = [0xB1u8; 16];
    let write_l1 = |threads: usize| -> (Vec<u8>, Vec<u8>) {
        let pack_opts = PackWriteOptions {
            write_threads: threads,
            ..PackWriteOptions::default()
        };
        let mut pb = ChunkPackBuilder::new(pack_id, pack_opts);
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.payload_cols = vec!["blob".to_owned()];
        opts.pack_id = Some(pack_id);
        opts.write_threads = threads;
        let mut file_buf = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut file_buf),
                Arc::clone(&schema),
                opts,
                Some(&mut pb),
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
        }
        let mut pack_buf = Vec::new();
        pb.finish(&mut pack_buf).unwrap();
        (file_buf, pack_buf)
    };
    let (l1_1t, pack_1t) = write_l1(1);
    let (l1_4t, pack_4t) = write_l1(4);
    assert_eq!(l1_1t, l1_4t, "L1Compact Binary .cetra 1T == 4T bit-exact");
    assert_eq!(
        pack_1t, pack_4t,
        "L1Compact Binary .ctpk 1T == 4T bit-exact"
    );

    // Inspect pack frame layout:
    // frame 0: 12 KiB small blob (1 chunk)
    // frame 1: 64 KiB PNG blob (1 dedicated chunk, Codec::None)
    // frame 2: 256 KiB PDF blob (1 dedicated chunk, compressed)
    // frame 3: 4 MiB first slice of 5 MiB blob (1 dedicated chunk)
    // frame 4: 1 MiB second slice of 5 MiB blob (1 dedicated chunk)
    let pack_s3 = Arc::new(SimulatedS3Reader::from_bytes(
        pack_1t.clone(),
        SimulatedS3Config::default(),
    ));
    let pack_reader =
        Arc::new(ChunkPackReader::open(Arc::clone(&pack_s3) as Arc<dyn RangeReader>).unwrap());
    assert_eq!(pack_reader.postscript().edge_table_len, 0);
    assert_eq!(pack_reader.toc().frames.len(), 5);
    assert_eq!(pack_reader.toc().frames[1].chunk_count, 1);
    assert_eq!(pack_reader.toc().frames[1].codec, Codec::None);
    assert_eq!(pack_reader.toc().frames[2].chunk_count, 1);
    assert_ne!(pack_reader.toc().frames[2].codec, Codec::None);
    assert_eq!(pack_reader.toc().frames[3].chunk_count, 1);
    assert_eq!(
        pack_reader.toc().frames[3].raw_len as usize,
        BLOB_MAX_CHUNK_BYTES
    );
    assert_eq!(pack_reader.toc().frames[4].chunk_count, 1);
    assert_eq!(pack_reader.toc().frames[4].raw_len as usize, 1024 * 1024);

    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, Arc::clone(&pack_reader));
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(l1_1t.clone())),
        Some(Arc::new(resolver)),
    )
    .unwrap();
    reader.verify_full().unwrap();

    // 4. Metadata-only scan reads 0 bytes from `.ctpk`.
    pack_s3.reset_counters();
    let meta_only = reader
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        meta_only.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        7
    );
    assert_eq!(pack_s3.counters().gets, 0);

    // 5. Phase-1 IsNull / IsNotNull on ExternalPayload Binary reads 0 bytes from `.ctpk`.
    pack_s3.reset_counters();
    let null_rows = reader
        .scan(&ScanRequest {
            projection: Some(vec![0]),
            predicates: vec![Predicate::new("blob", ZonePred::IsNull)],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        null_rows.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        1
    );
    assert_eq!(pack_s3.counters().gets, 0);

    let non_null_rows = reader
        .scan(&ScanRequest {
            projection: Some(vec![0]),
            predicates: vec![Predicate::new("blob", ZonePred::IsNotNull)],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        non_null_rows
            .iter()
            .map(DecodedBatch::num_rows)
            .sum::<usize>(),
        6
    );
    assert_eq!(pack_s3.counters().gets, 0);

    // 6. Reject SubstringQuery / IdLookup / value Predicate on Binary ExternalPayload with SchemaMismatch.
    assert!(matches!(
        reader.scan(&ScanRequest {
            substrings: vec![vec![SubstringQuery::like("blob", b"PNG")]],
            ..ScanRequest::default()
        }),
        Err(FormatError::SchemaMismatch { .. })
    ));
    assert!(matches!(
        reader.scan(&ScanRequest {
            id_lookups: vec![IdLookup::eq("blob", b"abc")],
            ..ScanRequest::default()
        }),
        Err(FormatError::SchemaMismatch { .. })
    ));
    assert!(matches!(
        reader.scan(&ScanRequest {
            predicates: vec![Predicate::new(
                "blob",
                ZonePred::Eq(ZoneValue::Bytes(b"abc".to_vec())),
            )],
            ..ScanRequest::default()
        }),
        Err(FormatError::SchemaMismatch { .. })
    ));

    // 7. Full scan & take_rows parity.
    let full = concat_scanned_batches(&schema, &reader.scan(&ScanRequest::default()).unwrap());
    let full_bin = full.column(2).unwrap().materialize().unwrap();
    for (r, exp) in expected_blobs.iter().enumerate() {
        match exp {
            None => assert_eq!(
                full_bin.get_scalar(r).unwrap(),
                ScalarValue::Null(PhysicalType::Binary)
            ),
            Some(b) => assert_eq!(
                full_bin.get_scalar(r).unwrap(),
                ScalarValue::Binary(b.clone())
            ),
        }
    }
    let taken = reader.take_rows(&[0, 2, 4, 6], None, 2).unwrap();
    let taken_merged = concat_scanned_batches(&schema, &taken);
    assert_eq!(taken_merged.num_rows(), 4);
    let taken_bin = taken_merged.column(2).unwrap().materialize().unwrap();
    for (pos, &row_idx) in [0usize, 2, 4, 6].iter().enumerate() {
        match &expected_blobs[row_idx] {
            None => assert_eq!(
                taken_bin.get_scalar(pos).unwrap(),
                ScalarValue::Null(PhysicalType::Binary)
            ),
            Some(b) => assert_eq!(
                taken_bin.get_scalar(pos).unwrap(),
                ScalarValue::Binary(b.clone())
            ),
        }
    }

    // 8. GDPR rewrite: erases u_erase (row 5 = 256 KiB PDF frame), copies all 4 surviving frames verbatim!
    let inputs = vec![GdprFileInput {
        file_id: "blobs_file".to_owned(),
        reader: Arc::new(SliceReader::new(l1_1t)),
        write_options: None,
    }];
    let mut packs_map: HashMap<[u8; 16], Arc<dyn RangeReader>> = HashMap::new();
    packs_map.insert(pack_id, Arc::new(SliceReader::new(pack_1t)));
    let gdpr_res = gdpr_rewrite_day(&inputs, &packs_map, &|b, r| {
        matches!(
            b.column_by_name("user_id").unwrap().get_scalar(r).unwrap(),
            ScalarValue::Utf8(s) if s == "u_erase"
        )
    })
    .unwrap();
    assert_eq!(gdpr_res.stats.frames_dropped, 1);
    assert_eq!(gdpr_res.stats.frames_copied_verbatim, 4);
    assert_eq!(gdpr_res.stats.frames_rewritten, 0);
    assert_eq!(gdpr_res.new_packs.len(), 1);
    let new_pack = &gdpr_res.new_packs[0];
    let new_pack_r = Arc::new(
        ChunkPackReader::open(Arc::new(SliceReader::new(new_pack.bytes.clone()))).unwrap(),
    );
    // Surviving PNG frame (frame 1 in new pack) retains Codec::None and 1-blob-per-frame.
    assert_eq!(new_pack_r.toc().frames[1].codec, Codec::None);
    assert_eq!(new_pack_r.toc().frames[1].chunk_count, 1);
    assert_eq!(new_pack_r.postscript().edge_table_len, 0);

    let mut new_resolver = InMemoryPackResolver::new();
    new_resolver.insert(new_pack.new_pack_id, new_pack_r);
    let new_reader = CetraReader::open(
        Arc::new(SliceReader::new(gdpr_res.rewritten_files[0].bytes.clone())),
        Some(Arc::new(new_resolver)),
    )
    .unwrap();
    assert_eq!(
        new_reader.meta().col_dir[2].locality_group,
        LocalityGroup::ExternalPayload
    );
    let surviving_out =
        concat_scanned_batches(&schema, &new_reader.scan(&ScanRequest::default()).unwrap());
    assert_eq!(surviving_out.num_rows(), 6);
    let surv_bin = surviving_out.column(2).unwrap().materialize().unwrap();
    let expected_surviving: Vec<&Option<Vec<u8>>> = expected_blobs
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != 5)
        .map(|(_, b)| b)
        .collect();
    for (pos, exp) in expected_surviving.iter().enumerate() {
        match exp {
            None => assert_eq!(
                surv_bin.get_scalar(pos).unwrap(),
                ScalarValue::Null(PhysicalType::Binary)
            ),
            Some(b) => assert_eq!(
                surv_bin.get_scalar(pos).unwrap(),
                ScalarValue::Binary(b.clone())
            ),
        }
    }
}

#[test]
fn binary_external_payload_wave_bounded_full_scan_splits_1rg_above_256_mib() {
    // 1 RG, 1 MB with 540 rows x 512 KiB compressible binary blobs = 270 MiB (> 256 MiB MAX_BATCH_DECODED_BYTES).
    // Full scan must succeed via wave-bounded Phase-2 execution (<= 128 MiB per wave) without BoundsExceeded!
    const NUM_ROWS: usize = 540;
    const BLOB_LEN: usize = 512 * 1024;

    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("blob", PhysicalType::Binary, false),
        ])
        .unwrap(),
    );

    let ids: Vec<i64> = (0..NUM_ROWS as i64).collect();
    let mut offsets = Vec::with_capacity(NUM_ROWS + 1);
    offsets.push(0u32);
    let mut data = vec![0u8; NUM_ROWS * BLOB_LEN];
    for r in 0..NUM_ROWS {
        let base = r * BLOB_LEN;
        data[base..base + 4].copy_from_slice(&(r as u32).to_le_bytes());
        data[base + BLOB_LEN - 4..base + BLOB_LEN]
            .copy_from_slice(&((r as u32) ^ 0xA5A5_5A5A).to_le_bytes());
        offsets.push(((r + 1) * BLOB_LEN) as u32);
    }
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(BinaryBuffer::try_new(offsets, data).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        NUM_ROWS,
    )
    .unwrap();

    let pack_id = [0xB2u8; 16];
    let pack_opts = PackWriteOptions {
        zstd_level: 1,
        ..PackWriteOptions::default()
    };
    let mut pb = ChunkPackBuilder::new(pack_id, pack_opts);
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.payload_cols = vec!["blob".to_owned()];
    opts.pack_id = Some(pack_id);
    let mut file_buf = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_buf),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let mut pack_buf = Vec::new();
    pb.finish(&mut pack_buf).unwrap();

    let mut resolver = InMemoryPackResolver::new();
    resolver.insert_bytes(pack_id, pack_buf).unwrap();
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(file_buf)),
        Some(Arc::new(resolver)),
    )
    .unwrap();
    assert_eq!(reader.meta().rg_dir.len(), 1);

    let batches = reader.scan(&ScanRequest::default()).unwrap();
    assert!(
        batches.len() >= 3,
        "expected >= 3 waves of <= 128 MiB for 270 MiB 1-RG scan, got {}",
        batches.len()
    );
    let mut seen_rows = 0usize;
    let mut total_blob_bytes = 0usize;
    for b in &batches {
        let compact = b.compact().unwrap();
        let id_col = compact.column(0).unwrap().materialize().unwrap();
        let blob_col = compact.column(1).unwrap().materialize().unwrap();
        let DecodedFlat::Int64(id_vals) = id_col.data() else {
            panic!("expected I64");
        };
        let DecodedFlat::Binary(bin_vals) = blob_col.data() else {
            panic!("expected Binary");
        };
        for (i, &id_val) in id_vals.iter().enumerate().take(compact.num_rows()) {
            let expected_id = seen_rows as i64;
            assert_eq!(id_val, expected_id);
            let slice = bin_vals.get(i).unwrap();
            assert_eq!(slice.len(), BLOB_LEN);
            assert_eq!(&slice[..4], &(seen_rows as u32).to_le_bytes());
            assert_eq!(
                &slice[BLOB_LEN - 4..],
                &((seen_rows as u32) ^ 0xA5A5_5A5A).to_le_bytes()
            );
            total_blob_bytes += slice.len();
            seen_rows += 1;
        }
    }
    assert_eq!(seen_rows, NUM_ROWS);
    assert_eq!(total_blob_bytes, NUM_ROWS * BLOB_LEN);
}

#[test]
fn subchunked_fsst_e2e_scan_take_and_eval_utf8_substring_parity() {
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("url", PhysicalType::Utf8, true),
            FormatField::new(
                "tags",
                PhysicalType::List(Box::new(PhysicalType::Utf8)),
                true,
            ),
            FormatField::new("attrs", PhysicalType::map_utf8(), true),
        ])
        .unwrap(),
    );

    let n = 1_200usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let mut urls = Vec::with_capacity(n);
    let mut url_valid = Vec::with_capacity(n);
    let mut list_offsets = Vec::with_capacity(n + 1);
    list_offsets.push(0u32);
    let mut list_vals = Vec::with_capacity(n);
    let mut map_offsets = Vec::with_capacity(n + 1);
    map_offsets.push(0u32);
    let mut map_keys = Vec::with_capacity(n);
    let mut map_vals = Vec::with_capacity(n);

    for i in 0..n {
        let h1 = (i as u32).wrapping_mul(2654435761);
        let h2 = (i as u32).wrapping_mul(2246822519);
        if i % 31 == 0 {
            urls.push(String::new());
            url_valid.push(false);
        } else {
            urls.push(format!(
                "https://observability.cetra.sh/api/v1/traces/span_{i:06}/req_{h1:08x}/op_{}",
                if i % 43 == 0 {
                    "AlertSpike"
                } else {
                    "steady_flow"
                }
            ));
            url_valid.push(true);
        }
        list_vals.push(format!(
            "https://cdn.cetra.sh/workers/module_{i:06}/hash_{h1:08x}_{h2:08x}/bundle_{:02}.js",
            i % 29
        ));
        list_offsets.push(list_vals.len() as u32);
        map_keys.push("endpoint".to_owned());
        map_vals.push(format!(
            "https://gateway.cetra.sh/v2/projects/proj_{i:06}/tok_{h1:08x}_{h2:08x}/route_{:02}",
            i % 37
        ));
        map_offsets.push(map_keys.len() as u32);
    }

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(
                            urls.iter().map(String::as_str).collect::<Vec<_>>(),
                        )
                        .unwrap(),
                    ),
                    Some(Bitmap::from_bools(&url_valid)),
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(DecodedList {
                        item_type: PhysicalType::Utf8,
                        offsets: list_offsets,
                        values: Box::new(DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Utf8(
                                    Utf8Buffer::try_from_slices(
                                        list_vals.iter().map(String::as_str).collect::<Vec<_>>(),
                                    )
                                    .unwrap(),
                                ),
                                None,
                            )
                            .unwrap(),
                        )),
                    })),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::MapUtf8(Box::new(
                        MapUtf8Buffer::try_new(
                            map_offsets,
                            RawUtf8Buffer::try_from_slices(
                                map_keys.iter().map(String::as_str).collect::<Vec<_>>(),
                            )
                            .unwrap(),
                            RawUtf8Buffer::try_from_slices(
                                map_vals.iter().map(String::as_str).collect::<Vec<_>>(),
                            )
                            .unwrap(),
                            None,
                        )
                        .unwrap(),
                    )),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let write_with = |profile: WriteProfile| -> Vec<u8> {
        let mut opts = WriteOptions::new(profile);
        opts.sort_cols = vec![0];
        let mut buf = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut buf),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
        buf
    };

    let l0_bytes = write_with(WriteProfile::L0Fast);
    let l1_bytes = write_with(WriteProfile::L1Compact);

    let r_l0 = CetraReader::open(Arc::new(SliceReader::new(l0_bytes)), None).unwrap();
    let r_l1 = CetraReader::open(Arc::new(SliceReader::new(l1_bytes)), None).unwrap();
    r_l1.verify_full().unwrap();

    // Verify `url` uses BLOCK_FLAG_FSST_SUBCHUNKED with outer Codec::None, and `tags` & shredded subcol use Codec::None.
    let url_blk = &r_l1.meta().rg_blocks(1, 0)[0];
    assert_eq!(url_blk.encoding, Encoding::Fsst);
    assert_ne!(
        url_blk.block_flags & crate::format::BLOCK_FLAG_FSST_SUBCHUNKED,
        0
    );
    assert_eq!(url_blk.codec, Codec::None);
    assert_eq!(url_blk.raw_len, url_blk.stored_len);
    let list_blk = &r_l1.meta().rg_blocks(2, 0)[0];
    assert_eq!(list_blk.encoding, Encoding::ListEncoded);
    assert_eq!(list_blk.codec, Codec::None);
    let sub_pidx = r_l1.meta().schema_meta.shredded_maps[0].keys[0].sub_col_idx as usize;
    assert_eq!(r_l1.meta().rg_blocks(sub_pidx, 0)[0].codec, Codec::None);

    // Substring queries: LIKE, ILIKE, and empty needle parity between L0Fast and L1Compact.
    for req in [
        ScanRequest {
            substrings: vec![vec![SubstringQuery::like("url", b"AlertSpike")]],
            ..Default::default()
        },
        ScanRequest {
            substrings: vec![vec![SubstringQuery::ilike("url", b"alertspike")]],
            ..Default::default()
        },
        ScanRequest {
            substrings: vec![vec![SubstringQuery::like("url", b"")]],
            ..Default::default()
        },
    ] {
        let b0 = concat_scanned_batches(&schema, &r_l0.scan(&req).unwrap());
        let b1 = concat_scanned_batches(&schema, &r_l1.scan(&req).unwrap());
        assert_eq!(b0.num_rows(), b1.num_rows());
        for c in 0..schema.len() {
            assert!(b0.column(c).unwrap().semantic_eq(b1.column(c).unwrap()));
        }
    }

    // Verify eval_utf8_block_substring_raw short-circuits empty needle without decompressing sub-chunks.
    let mut raw_empty_test = vec![1u8, 1u8, b'a']; // FsstTable: 1 sym 'a'
    raw_empty_test.extend_from_slice(&2u16.to_le_bytes()); // subchunk_rows = 2
    raw_empty_test.extend_from_slice(&1u16.to_le_bytes()); // num_chunks = 1
    raw_empty_test.push(Codec::Lz4 as u8);
    raw_empty_test.extend_from_slice(&16u32.to_le_bytes()); // raw_len = 16
    raw_empty_test.extend_from_slice(&4u32.to_le_bytes()); // stored_end = 4
    raw_empty_test.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]); // intentionally corrupt LZ4 payload
    let fake_blk = BlockEntry {
        first_row: 0,
        row_count: 2,
        null_count: 0,
        offset: 0,
        stored_len: raw_empty_test.len() as u32,
        raw_len: raw_empty_test.len() as u32,
        encoding: Encoding::Fsst,
        codec: Codec::None,
        block_flags: crate::format::BLOCK_FLAG_FSST_SUBCHUNKED,
        min_inline_len: 0,
        max_inline_len: 0,
        ext_flags: 0,
        reserved: [0; 2],
        min_inline: [0; 16],
        max_inline: [0; 16],
    };
    let empty_hit = eval_utf8_block_substring_raw(
        &raw_empty_test,
        &fake_blk,
        2,
        &Bitmap::new_ones(2),
        b"",
        false,
        None,
        None,
    )
    .unwrap();
    assert!(empty_hit.all_ones());
    // Non-empty needle actually decompresses and fails on the corrupt LZ4 payload.
    assert!(
        eval_utf8_block_substring_raw(
            &raw_empty_test,
            &fake_blk,
            2,
            &Bitmap::new_ones(2),
            b"a",
            false,
            None,
            None,
        )
        .is_err()
    );

    // Scattered take parity across L0Fast and L1Compact (coalesced into 1 DecodedBatch).
    let indices = [0u64, 31, 255, 256, 511, 512, 767, 768, 1023, 1024, 1199];
    let t0 = r_l0.take_rows(&indices, None, 1).unwrap();
    let t1 = r_l1.take_rows(&indices, None, 2).unwrap();
    assert_eq!(t0.len(), 1);
    assert_eq!(t1.len(), 1);
    assert_eq!(t1[0].num_rows(), indices.len());
    for c in 0..schema.len() {
        assert!(
            t0[0]
                .column(c)
                .unwrap()
                .semantic_eq(t1[0].column(c).unwrap())
        );
    }
}

#[test]
fn take_rows_coalescing_single_batch_empty_proj_and_64mib_cap() {
    // 1. Multi-MB scattered take across Const, ConstNull, Flat, List<Utf8>, Binary -> 1 DecodedBatch.
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("const_tag", PhysicalType::Utf8, false),
            FormatField::new("all_null", PhysicalType::Int64, true),
            FormatField::new(
                "tags",
                PhysicalType::List(Box::new(PhysicalType::Utf8)),
                true,
            ),
            FormatField::new("bin", PhysicalType::Binary, true),
        ])
        .unwrap(),
    );
    let n = 600usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let const_col =
        DecodedColumn::try_new_const(ScalarValue::Utf8("steady".to_owned()), n).unwrap();
    let null_col = DecodedColumn::try_new_const(ScalarValue::Null(PhysicalType::Int64), n).unwrap();
    let list_offsets: Vec<u32> = (0..=n as u32).collect();
    let list_items: Vec<String> = (0..n).map(|i| format!("tag_{i}")).collect();
    let list_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::List(Box::new(DecodedList {
                item_type: PhysicalType::Utf8,
                offsets: list_offsets,
                values: Box::new(DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(
                                list_items.iter().map(String::as_str).collect::<Vec<_>>(),
                            )
                            .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                )),
            })),
            None,
        )
        .unwrap(),
    );
    let bins: Vec<Vec<u8>> = (0..n).map(|i| vec![(i & 0xFF) as u8; 32]).collect();
    let bin_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Binary(
                BinaryBuffer::try_from_slices(bins.iter().map(Vec::as_slice).collect::<Vec<_>>())
                    .unwrap(),
            ),
            None,
        )
        .unwrap(),
    );
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            const_col,
            null_col,
            list_col,
            bin_col,
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = 200;
    opts.mini_block_size = 64;
    let mut file_buf = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_buf),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let reader = CetraReader::open(Arc::new(SliceReader::new(file_buf)), None).unwrap();
    assert!(reader.meta().rg_dir.len() >= 3);

    let scattered = [5u64, 70, 140, 210, 350, 480, 599];
    let taken = reader.take_rows(&scattered, None, 2).unwrap();
    assert_eq!(
        taken.len(),
        1,
        "multi-RG/multi-MB small take must coalesce into 1 DecodedBatch"
    );
    assert_eq!(taken[0].num_rows(), scattered.len());
    assert!(matches!(taken[0].selection(), Selection::All));
    assert!(matches!(
        taken[0].column(1).unwrap(),
        DecodedColumn::Const { .. }
    ));
    assert!(matches!(
        taken[0].column(2).unwrap(),
        DecodedColumn::Const { .. }
    ));

    // Empty projection -> 1 empty-column DecodedBatch with exact row count.
    let taken_empty = reader.take_rows(&scattered, Some(&[]), 1).unwrap();
    assert_eq!(taken_empty.len(), 1);
    assert!(taken_empty[0].columns().is_empty());
    assert_eq!(taken_empty[0].num_rows(), scattered.len());
    assert!(matches!(taken_empty[0].selection(), Selection::All));

    // 2. Large-blob take respects the 64 MiB coalescing byte cap without overflow.
    #[cfg(not(miri))]
    {
        let blob_schema = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new("blob", PhysicalType::Binary, false),
            ])
            .unwrap(),
        );
        const BLOB_ROWS: usize = 5;
        const BLOB_SIZE: usize = 20 * 1024 * 1024; // 5 * 20 MiB = 100 MiB > 64 MiB cap
        let mut blob_bytes = Vec::with_capacity(BLOB_ROWS * BLOB_SIZE);
        let mut blob_offs = Vec::with_capacity(BLOB_ROWS + 1);
        blob_offs.push(0u32);
        for r in 0..BLOB_ROWS {
            let start = blob_bytes.len();
            blob_bytes.resize(
                start + BLOB_SIZE,
                (r as u8).wrapping_mul(17).wrapping_add(3),
            );
            blob_bytes[start..start + 4].copy_from_slice(&(r as u32).to_le_bytes());
            blob_offs.push(blob_bytes.len() as u32);
        }
        let blob_batch = DecodedBatch::try_new_all(
            Arc::clone(&blob_schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Int64((0..BLOB_ROWS as i64).collect()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Binary(BinaryBuffer::try_new(blob_offs, blob_bytes).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            BLOB_ROWS,
        )
        .unwrap();

        let pack_id = [0xC3u8; 16];
        let mut pb = ChunkPackBuilder::new(
            pack_id,
            PackWriteOptions {
                zstd_level: 1,
                ..PackWriteOptions::default()
            },
        );
        let mut b_opts = WriteOptions::new(WriteProfile::L1Compact);
        b_opts.payload_cols = vec!["blob".to_owned()];
        b_opts.pack_id = Some(pack_id);
        b_opts.mini_block_size = 1; // 5 separate MBs -> triggers coalescing across MBs
        let mut b_file = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut b_file),
                Arc::clone(&blob_schema),
                b_opts,
                Some(&mut pb),
            )
            .unwrap();
            w.write_batch(&blob_batch).unwrap();
            w.finish().unwrap();
        }
        let mut b_pack = Vec::new();
        pb.finish(&mut b_pack).unwrap();

        let mut resolver = InMemoryPackResolver::new();
        resolver.insert_bytes(pack_id, b_pack).unwrap();
        let b_reader =
            CetraReader::open(Arc::new(SliceReader::new(b_file)), Some(Arc::new(resolver)))
                .unwrap();
        let big_taken = b_reader.take_rows(&[0, 1, 2, 3, 4], None, 1).unwrap();
        // 3 * 20 MiB = 60 MiB <= 64 MiB (batch 0), 2 * 20 MiB = 40 MiB <= 64 MiB (batch 1) => 2 batches!
        assert_eq!(
            big_taken.len(),
            2,
            "100 MiB take across 5 x 20 MiB MBs must split at 64 MiB cap into 2 batches, got {}",
            big_taken.len()
        );
        assert_eq!(big_taken[0].num_rows(), 3);
        assert_eq!(big_taken[1].num_rows(), 2);
        let mut seen = 0u32;
        for b in &big_taken {
            let bin_col = b.column(1).unwrap().materialize().unwrap();
            let DecodedFlat::Binary(bd) = bin_col.data() else {
                panic!("expected Binary");
            };
            for i in 0..b.num_rows() {
                let s = bd.get(i).unwrap();
                assert_eq!(s.len(), BLOB_SIZE);
                assert_eq!(&s[..4], &seen.to_le_bytes());
                seen += 1;
            }
        }
        assert_eq!(seen, BLOB_ROWS as u32);
    }
}

#[test]
fn l0_external_payload_is_not_null_filter_and_project_fetches_l0_region() {
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("blob", PhysicalType::Binary, true),
            FormatField::new("body", PhysicalType::Utf8, true),
        ])
        .unwrap(),
    );
    let n = 32usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let mut blobs: Vec<Vec<u8>> = Vec::with_capacity(n);
    let mut blob_valid = Vec::with_capacity(n);
    let mut bodies: Vec<String> = Vec::with_capacity(n);
    let mut body_valid = Vec::with_capacity(n);
    for i in 0..n {
        if i % 3 == 0 {
            blobs.push(Vec::new());
            blob_valid.push(false);
        } else {
            // > inline threshold so chunks live in the Row Group's L0 payload region.
            let mut b = vec![(i as u8).wrapping_mul(13).wrapping_add(7); 2_048];
            b[0..4].copy_from_slice(&(i as u32).to_le_bytes());
            blobs.push(b);
            blob_valid.push(true);
        }
        if i % 4 == 0 {
            bodies.push(String::new());
            body_valid.push(false);
        } else {
            bodies.push(format!(
                "l0-external-payload-utf8-row-{i:04}-{}",
                "abcdefghij".repeat(200)
            ));
            body_valid.push(true);
        }
    }
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_from_slices(
                            blobs.iter().map(Vec::as_slice).collect::<Vec<_>>(),
                        )
                        .unwrap(),
                    ),
                    Some(Bitmap::from_bools(&blob_valid)),
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(
                            bodies.iter().map(String::as_str).collect::<Vec<_>>(),
                        )
                        .unwrap(),
                    ),
                    Some(Bitmap::from_bools(&body_valid)),
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L0Fast);
    opts.payload_cols = vec!["blob".to_owned(), "body".to_owned()];
    let mut file_buf = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_buf),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let reader = CetraReader::open(Arc::new(SliceReader::new(file_buf)), None).unwrap();
    assert!(
        reader.meta().rg_dir[0].l0_payload_len > 0,
        "L0Fast payload chunks must populate rg.l0_payload_len"
    );

    // Binary ExternalPayload filtered with IsNotNull in Phase 1 AND projected in Phase 2.
    let expected_blob_rows: Vec<usize> = (0..n).filter(|&i| blob_valid[i]).collect();
    for mode in [CoalesceMode::Scan, CoalesceMode::Auto] {
        let req = ScanRequest {
            projection: None,
            predicates: vec![Predicate::new("blob", ZonePred::IsNotNull)],
            coalesce_mode: mode,
            ..Default::default()
        };
        let batches = reader.scan(&req).unwrap();
        let merged = concat_scanned_batches(&schema, &batches);
        assert_eq!(merged.num_rows(), expected_blob_rows.len());
        let id_col = merged.column(0).unwrap().materialize().unwrap();
        let blob_col = merged.column(1).unwrap().materialize().unwrap();
        let body_col = merged.column(2).unwrap().materialize().unwrap();
        let DecodedFlat::Int64(got_ids) = id_col.data() else {
            panic!("expected I64");
        };
        let DecodedFlat::Binary(got_blobs) = blob_col.data() else {
            panic!("expected Binary");
        };
        let got_bodies = as_utf8_view(&body_col);
        for (pos, &orig_row) in expected_blob_rows.iter().enumerate() {
            assert_eq!(got_ids[pos], orig_row as i64);
            assert!(!blob_col.is_null(pos));
            assert_eq!(got_blobs.get(pos).unwrap(), blobs[orig_row].as_slice());
            assert_eq!(!body_col.is_null(pos), body_valid[orig_row]);
            if body_valid[orig_row] {
                assert_eq!(got_bodies.get(pos).unwrap(), bodies[orig_row].as_str());
            }
        }
    }

    // Utf8 ExternalPayload filtered with IsNotNull in Phase 1 AND projected in Phase 2.
    let expected_body_rows: Vec<usize> = (0..n).filter(|&i| body_valid[i]).collect();
    for mode in [CoalesceMode::Scan, CoalesceMode::Auto] {
        let req = ScanRequest {
            projection: None,
            predicates: vec![Predicate::new("body", ZonePred::IsNotNull)],
            coalesce_mode: mode,
            ..Default::default()
        };
        let batches = reader.scan(&req).unwrap();
        let merged = concat_scanned_batches(&schema, &batches);
        assert_eq!(merged.num_rows(), expected_body_rows.len());
        let id_col = merged.column(0).unwrap().materialize().unwrap();
        let body_col = merged.column(2).unwrap().materialize().unwrap();
        let DecodedFlat::Int64(got_ids) = id_col.data() else {
            panic!("expected I64");
        };
        let got_bodies = as_utf8_view(&body_col);
        for (pos, &orig_row) in expected_body_rows.iter().enumerate() {
            assert_eq!(got_ids[pos], orig_row as i64);
            assert!(!body_col.is_null(pos));
            assert_eq!(got_bodies.get(pos).unwrap(), bodies[orig_row].as_str());
        }
    }
}

#[test]
fn estimate_column_bytes_is_conservative_for_const_dict_and_rle() {
    let big = vec![0xABu8; 1024 * 1024]; // 1 MiB
    let const_col = DecodedColumn::try_new_const(ScalarValue::Binary(big.clone()), 100).unwrap();
    assert!(
        estimate_column_bytes(&const_col) >= 100 * 1024 * 1024,
        "Const binary estimate must scale with len * value size"
    );

    let dict_vals = Arc::new(
        DecodedFlatColumn::try_new(
            DecodedFlat::Binary(BinaryBuffer::try_from_slices(vec![big.as_slice()]).unwrap()),
            None,
        )
        .unwrap(),
    );
    let dict_col = DecodedColumn::Dict(
        DecodedDictColumn::try_new(Arc::clone(&dict_vals), vec![0u32; 100], None).unwrap(),
    );
    assert!(
        estimate_column_bytes(&dict_col) >= 100 * 1024 * 1024,
        "Dict binary estimate must account for materialized bytes"
    );

    let rle_col = DecodedColumn::Rle(DecodedRleColumn::try_new(dict_vals, vec![100u32]).unwrap());
    assert!(
        estimate_column_bytes(&rle_col) >= 100 * 1024 * 1024,
        "Rle binary estimate must account for materialized bytes"
    );
}

#[test]
fn pass13a_multi_rg_take_rows_and_scans_collapse_waves() {
    // 4-RG L1Compact file with dict columns + ExternalPayload `.ctpk` column.
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("status", PhysicalType::Utf8, false),
        FormatField::new("category", PhysicalType::Utf8, false),
        FormatField::new("note", PhysicalType::Utf8, false),
        FormatField::new("payload", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let n = 2048usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let statuses: Vec<&str> = (0..n)
        .map(|i| if i % 16 == 0 { "ERR" } else { "OK" })
        .collect();
    let categories: Vec<String> = (0..n).map(|i| format!("cat_{:03}", i % 24)).collect();
    let notes: Vec<String> = (0..n).map(|i| format!("note_row_{i:05}_value")).collect();
    let payloads: Vec<String> = (0..n)
        .map(|i| format!("payload_row_{i:05}_{}", "P".repeat(320)))
        .collect();
    let cat_refs: Vec<&str> = categories.iter().map(String::as_str).collect();
    let note_refs: Vec<&str> = notes.iter().map(String::as_str).collect();
    let payload_refs: Vec<&str> = payloads.iter().map(String::as_str).collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(statuses).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(cat_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(note_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(payload_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let pack_id = [0xD1u8; 16];
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = 512;
    opts.mini_block_size = 256;
    opts.payload_cols = vec!["payload".to_owned()];
    opts.pack_id = Some(pack_id);

    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut file_bytes = Vec::new();
    let mut writer = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        Some(&mut pb),
    )
    .unwrap();
    writer.write_batch(&batch).unwrap();
    let stats = writer.finish().unwrap();
    assert_eq!(stats.num_row_groups, 4);
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    let no_cache_cfg = SimulatedS3Config {
        cache_capacity_blocks: 0,
        ..SimulatedS3Config::default()
    };

    // 1. Multi-RG take_rows across all 4 RGs (dict + scalar columns): 1 wave after open (<= 2 total)!
    let s3_data = Arc::new(SimulatedS3Reader::from_bytes(
        file_bytes.clone(),
        no_cache_cfg,
    ));
    let s3_pack = Arc::new(SimulatedS3Reader::from_bytes(
        pack_bytes.clone(),
        no_cache_cfg,
    ));
    let pack_reader = Arc::new(ChunkPackReader::open(s3_pack.clone()).unwrap());
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, pack_reader);
    let reader = CetraReader::open(s3_data.clone(), Some(Arc::new(resolver))).unwrap();
    assert_eq!(s3_data.counters().waves, 1);

    let pick_rows = [5u64, 520, 1030, 1550, 2040];
    let taken_no_payload = reader
        .take_rows(&pick_rows, Some(&[0, 1, 2, 3]), 1)
        .unwrap();
    assert!(
        s3_data.counters().waves <= 2,
        "4-RG take_rows + open must take <= 2 waves, got {}",
        s3_data.counters().waves
    );
    let merged_take = concat_scanned_batches(
        &Arc::new(schema.project(&[0, 1, 2, 3]).unwrap()),
        &taken_no_payload,
    );
    assert_eq!(merged_take.num_rows(), pick_rows.len());

    // 2. Multi-RG take_rows WITH ExternalPayload across all 4 RGs: 1 data wave + 1 pack wave!
    s3_data.reset_counters();
    s3_pack.reset_counters();
    let taken_with_payload = reader.take_rows(&pick_rows, None, 1).unwrap();
    assert_eq!(
        s3_data.counters().waves,
        1,
        "4-RG take_rows with payload must take 1 data wave"
    );
    assert_eq!(
        s3_pack.counters().waves,
        1,
        "4-RG take_rows with payload must resolve all 4 RGs' .ctpk chunks in 1 pack wave"
    );
    let merged_full = concat_scanned_batches(&schema, &taken_with_payload);
    assert_eq!(merged_full.num_rows(), pick_rows.len());
    let got_payload = merged_full.column(4).unwrap().materialize().unwrap();
    let got_u = as_utf8_view(&got_payload);
    for (pos, &r) in pick_rows.iter().enumerate() {
        assert_eq!(got_u.get(pos).unwrap(), payloads[r as usize].as_str());
    }

    // 3. Multi-RG unfiltered scan across all 4 RGs (dict + scalar): <= 1 wave after open!
    s3_data.reset_counters();
    let unfiltered = reader
        .scan(&ScanRequest {
            projection: Some(vec![0, 1, 2, 3]),
            ..ScanRequest::default()
        })
        .unwrap();
    assert!(
        s3_data.counters().waves <= 1,
        "4-RG unfiltered scan must take <= 1 wave after open, got {}",
        s3_data.counters().waves
    );
    assert_eq!(
        unfiltered.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        n
    );

    // 4. Multi-RG filtered scan across all 4 RGs (filter on Phase-1 dict, project Phase-2 dict + wide):
    // <= 2 waves after open (1 Phase-1 wave + 1 Phase-2 wave)!
    s3_data.reset_counters();
    let filtered = reader
        .scan(&ScanRequest {
            projection: Some(vec![0, 2, 3]),
            predicates: vec![Predicate::new(
                "status",
                ZonePred::Eq(ZoneValue::Bytes(b"ERR".to_vec())),
            )],
            ..ScanRequest::default()
        })
        .unwrap();
    assert!(
        s3_data.counters().waves <= 2,
        "4-RG filtered scan must take <= 2 waves after open, got {}",
        s3_data.counters().waves
    );
    assert_eq!(
        filtered.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        n / 16
    );
}

#[test]
fn pass13a_inline_lazy_index_slicing_from_statam_tail() {
    // Construct a file with a dictionary large enough to spill out of `HOT_DICT_MAX_BYTES` (8 KiB)
    // into `lazy_dir`, yet small enough (< ~35 KiB) to be captured inside the 192 KiB
    // `DEFAULT_TAIL_HINT` prefetch!
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("big_dict", PhysicalType::Utf8, false),
    ])
    .unwrap();

    // ~600 distinct ~72-byte strings repeated 4x (~2,400 rows, ~25 KiB Zstd dict -> spills past
    // `HOT_DICT_MAX_BYTES = 8 KiB` into `lazy_dir`, sits right before `hot_tail_start` within
    // `DEFAULT_TAIL_HINT = 192 KiB`!).
    let distinct = 600usize;
    let n = distinct * 4;
    let mut rng = 0x1234_5678_9abc_def0u64;
    let mut vocab = Vec::with_capacity(distinct);
    for i in 0..distinct {
        let mut s = format!("d_{i:05}_");
        for _ in 0..64 {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            s.push((b'a' + ((rng >> 56) as u8 % 26)) as char);
        }
        vocab.push(s);
    }
    let ids: Vec<i64> = (0..n as i64).collect();
    let vals: Vec<&str> = (0..n).map(|i| vocab[i % distinct].as_str()).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(vals).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = 5_000;
    opts.mini_block_size = 2_500;
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let s3 = Arc::new(SimulatedS3Reader::from_bytes(
        file_bytes,
        SimulatedS3Config {
            cache_capacity_blocks: 0,
            ..SimulatedS3Config::default()
        },
    ));
    let reader = CetraReader::open(s3.clone(), None).unwrap();
    assert_eq!(s3.counters().waves, 1);
    assert_eq!(s3.counters().gets, 1);

    let lazy_dict_idx = reader
        .meta()
        .lazy_dir
        .iter()
        .enumerate()
        .find(|(_, e)| e.kind == LazyIndexKind::Dict && e.phys_col_id == 1)
        .map(|(idx, _)| idx);
    let lazy_dict_idx = lazy_dict_idx.expect("expected big_dict to spill into lazy_dir");
    assert!(
        reader.meta().inline_lazy.contains_key(&lazy_dict_idx),
        "expected lazy dict within 512 KiB tail to be sliced into inline_lazy"
    );

    // Loading the lazy dict must take 0 extra waves and 0 extra GETs!
    reader.ensure_dicts_loaded(&[1]).unwrap();
    assert_eq!(
        s3.counters().waves,
        1,
        "inline_lazy dict decode must issue 0 extra waves"
    );
    assert_eq!(
        s3.counters().gets,
        1,
        "inline_lazy dict decode must issue 0 extra GETs"
    );
    assert!(reader.get_cached_dict(1).is_some());
}

#[test]
fn pass13a_phase1_to_phase2_stpk_chunk_reuse_avoids_reread() {
    // Build an L1Compact file + `.ctpk` pack with both single-chunk and multi-chunk JSON-array
    // ExternalPayload rows, and verify searching + projecting the same `.ctpk` column reads the
    // `.ctpk` frames ONLY ONCE (in Phase 1), with 0 `.ctpk` re-reads in Phase 2!
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let n = 128usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let long_needle =
        "LONG_PHASE1_REUSE_NEEDLE_EXCEEDING_64_BYTES_ABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789";
    assert!(long_needle.len() > 64);

    let mut inputs = Vec::with_capacity(n);
    let words = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
        "juliet", "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo",
    ];
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut gen_text = |count: usize| -> String {
        let mut s = String::with_capacity(count * 7);
        for _ in 0..count {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            s.push_str(words[((rng >> 56) as usize) % words.len()]);
            s.push(' ');
        }
        s
    };
    for i in 0..n {
        if i == 17 {
            // Single-chunk hit for short needle.
            inputs.push(format!(
                "single_chunk_payload_{i}_UNIQUE_PHASE1_HIT_{}",
                gen_text(60)
            ));
        } else if i == 42 {
            // Multi-chunk JSON array where chunk 0 does NOT match and chunk 1 DOES match,
            // both residing in the same `.ctpk` frame -> both chunks must be retained!
            let m0 = format!("{{\"role\":\"system\",\"content\":\"{}\"}}", gen_text(50));
            let m1 = format!(
                "{{\"role\":\"user\",\"content\":\"UNIQUE_PHASE1_HIT_{}\"}}",
                gen_text(50)
            );
            inputs.push(format!("[{m0},{m1}]"));
        } else if i == 99 {
            // Long-needle (> 64 B) multi-chunk hit.
            let m0 = format!("{{\"role\":\"system\",\"content\":\"{}\"}}", gen_text(50));
            let m1 = format!(
                "{{\"role\":\"user\",\"content\":\"{long_needle}_{}\"}}",
                gen_text(50)
            );
            inputs.push(format!("[{m0},{m1}]"));
        } else {
            inputs.push(format!("non_matching_row_{i:04}_{}", gen_text(60)));
        }
    }
    let in_refs: Vec<&str> = inputs.iter().map(String::as_str).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(in_refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let pack_id = [0xD2u8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.row_group_size = 128;
    opts.mini_block_size = 128;
    opts.payload_cols = vec!["input".to_owned()];
    opts.pack_id = Some(pack_id);

    // Use 32 KiB frames so row 42's two chunks stay in one frame while non-matching frames are
    // pruned by the trigram bloom.
    let mut pack_opts = test_pack_opts();
    pack_opts.target_frame_raw_bytes = 32 * 1024;
    let mut pb = ChunkPackBuilder::new(pack_id, pack_opts);
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        Some(&mut pb),
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    let no_cache_cfg = SimulatedS3Config {
        cache_capacity_blocks: 0,
        ..SimulatedS3Config::default()
    };

    // Short needle (single-chunk + multi-chunk same-frame hits), tested at 1T and 4T:
    for threads in [1usize, 4] {
        // Baseline: search `input` WITHOUT projecting `input` (measures pure Phase-1 pack waves).
        let pack_s3_base = Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes.clone(),
            no_cache_cfg,
        ));
        let pack_reader_base = Arc::new(ChunkPackReader::open(pack_s3_base.clone()).unwrap());
        let mut resolver_base = InMemoryPackResolver::new();
        resolver_base.insert(pack_id, pack_reader_base);
        let reader_base = CetraReader::open(
            Arc::new(SliceReader::new(file_bytes.clone())),
            Some(Arc::new(resolver_base)),
        )
        .unwrap();
        pack_s3_base.reset_counters();
        let base_batches = reader_base
            .scan(&ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![SubstringQuery::like("input", "UNIQUE_PHASE1_HIT")]],
                read_threads: threads,
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(
            base_batches
                .iter()
                .map(DecodedBatch::num_rows)
                .sum::<usize>(),
            2
        );
        let phase1_only_waves = pack_s3_base.counters().waves;
        let phase1_only_gets = pack_s3_base.counters().gets;
        assert_eq!(phase1_only_waves, 1);

        // Now search AND project `input`: Phase 2 MUST add 0 extra pack waves and 0 extra GETs!
        let pack_s3 = Arc::new(SimulatedS3Reader::from_bytes(
            pack_bytes.clone(),
            no_cache_cfg,
        ));
        let pack_reader = Arc::new(ChunkPackReader::open(pack_s3.clone()).unwrap());
        let mut resolver = InMemoryPackResolver::new();
        resolver.insert(pack_id, pack_reader);
        let reader = CetraReader::open(
            Arc::new(SliceReader::new(file_bytes.clone())),
            Some(Arc::new(resolver)),
        )
        .unwrap();

        pack_s3.reset_counters();
        let batches = reader
            .scan(&ScanRequest {
                projection: Some(vec![0, 1]),
                substrings: vec![vec![SubstringQuery::like("input", "UNIQUE_PHASE1_HIT")]],
                read_threads: threads,
                ..ScanRequest::default()
            })
            .unwrap();
        let merged = concat_scanned_batches(&schema, &batches);
        assert_eq!(merged.num_rows(), 2);
        let id_col = merged.column(0).unwrap().materialize().unwrap();
        let in_col = merged.column(1).unwrap().materialize().unwrap();
        let DecodedFlat::Int64(got_ids) = id_col.data() else {
            panic!("expected I64");
        };
        let got_in = as_utf8_view(&in_col);
        assert_eq!(got_ids, &[17, 42]);
        assert_eq!(got_in.get(0).unwrap(), inputs[17].as_str());
        assert_eq!(got_in.get(1).unwrap(), inputs[42].as_str());

        assert_eq!(
            pack_s3.counters().waves,
            phase1_only_waves,
            "Phase 2 must reuse Phase-1 .ctpk chunks with 0 re-reads (threads={threads})"
        );
        assert_eq!(
            pack_s3.counters().gets,
            phase1_only_gets,
            "Phase 2 must incur 0 extra .ctpk GETs (threads={threads})"
        );
    }

    // Long needle (> 64 B): also reuses Phase-1 fetched chunks with 0 Phase-2 re-reads!
    let pack_s3_long = Arc::new(SimulatedS3Reader::from_bytes(pack_bytes, no_cache_cfg));
    let pack_reader_long = Arc::new(ChunkPackReader::open(pack_s3_long.clone()).unwrap());
    let mut resolver_long = InMemoryPackResolver::new();
    resolver_long.insert(pack_id, pack_reader_long);
    let reader_long = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes)),
        Some(Arc::new(resolver_long)),
    )
    .unwrap();

    pack_s3_long.reset_counters();
    let long_batches = reader_long
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            substrings: vec![vec![SubstringQuery::like("input", long_needle)]],
            ..ScanRequest::default()
        })
        .unwrap();
    let long_merged = concat_scanned_batches(&schema, &long_batches);
    assert_eq!(long_merged.num_rows(), 1);
    let long_in = long_merged.column(1).unwrap().materialize().unwrap();
    let got_long = as_utf8_view(&long_in);
    assert_eq!(got_long.get(0).unwrap(), inputs[99].as_str());
    // 1 MB -> 1 Phase-1 long-needle wave, 0 Phase-2 re-reads!
    assert_eq!(
        pack_s3_long.counters().waves,
        1,
        "long-needle Phase 2 must reuse Phase-1 chunks with 0 extra waves"
    );
}

#[test]
fn pass13_fix_b1_unicode_ilike_mid_codepoint_chunk_with_projection() {
    // B1 end-to-end regression: a multi-chunk UTF-8 ExternalPayload split mid-codepoint across
    // CDC chunks must match Unicode ILIKE identically whether the payload column is projected
    // (chunk-retaining Phase-1 search) or unprojected.
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    // Find a deterministic padding (0 or 1 ASCII byte) so FastCDC splits a 2-byte 'é' mid-codepoint
    // at chunk 0's end, making chunk 0 invalid standalone UTF-8 while holding "CAFÉ" in its interior.
    let base_body = "é".repeat(12_000);
    let mut target_payload = String::new();
    for pad in 0..8usize {
        let candidate = format!("{}CAFÉ {}", "x".repeat(128 + pad), base_body);
        let mut chunks = Vec::new();
        crate::chunk_payload(candidate.as_bytes(), &mut chunks);
        if chunks.len() >= 2 && std::str::from_utf8(chunks[0]).is_err() {
            target_payload = candidate;
            break;
        }
    }
    assert!(
        !target_payload.is_empty(),
        "expected FastCDC to split at least one padding variant mid-codepoint"
    );
    let other_payload = "z".repeat(20_000);

    let pack_id = [0xB1; 16];
    let mut pack_builder = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.row_group_size = 16;
    opts.mini_block_size = 16;
    opts.pack_id = Some(pack_id);
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        Some(&mut pack_builder),
    )
    .unwrap();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![0, 1]), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices([
                            target_payload.as_str(),
                            other_payload.as_str(),
                        ])
                        .unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        2,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let mut pack_bytes = Vec::new();
    pack_builder.finish(&mut pack_bytes).unwrap();
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert_bytes(pack_id, pack_bytes).unwrap();
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes)),
        Some(Arc::new(resolver)),
    )
    .unwrap();

    for threads in [1usize, 2] {
        // Unprojected (non-retaining path)
        let unproj = reader
            .scan(&ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![SubstringQuery::ilike("input", "café")]],
                read_threads: threads,
                ..ScanRequest::default()
            })
            .unwrap();
        let unproj_merged =
            concat_scanned_batches(&Arc::new(schema.project(&[0]).unwrap()), &unproj);
        assert_eq!(unproj_merged.num_rows(), 1);

        // Projected (retaining path) — previously dropped row 0 silently!
        let proj = reader
            .scan(&ScanRequest {
                projection: Some(vec![0, 1]),
                substrings: vec![vec![SubstringQuery::ilike("input", "café")]],
                read_threads: threads,
                ..ScanRequest::default()
            })
            .unwrap();
        let proj_merged = concat_scanned_batches(&schema, &proj);
        assert_eq!(
            proj_merged.num_rows(),
            1,
            "projected Unicode ILIKE on mid-codepoint split must not drop match (threads={threads})"
        );
        let in_col = proj_merged.column(1).unwrap().materialize().unwrap();
        let u = as_utf8_view(&in_col);
        assert_eq!(u.get(0).unwrap(), target_payload.as_str());
    }
}

#[test]
fn pass13_fix_b2_partial_cache_hit_and_multi_rg_shared_retention() {
    // Part A: Partial cache hit on a multi-chunk row spanning 2 frames in `.ctpk`:
    // frame 0 matches interior and is retained in Phase 1; frame 1 has no match and is
    // fetched in Phase 2 without re-reading frame 0!
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let mut row0_payload = format!("PARTIAL_CACHE_NEEDLE_{}", "a".repeat(20_000));
    row0_payload.push_str(&"b".repeat(20_000));
    let pack_id = [0xB2; 16];
    let mut pack_opts = test_pack_opts();
    pack_opts.target_frame_raw_bytes = 12 * 1024;
    let mut pack_builder = ChunkPackBuilder::new(pack_id, pack_opts);
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.row_group_size = 8;
    opts.mini_block_size = 8;
    opts.pack_id = Some(pack_id);
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        Some(&mut pack_builder),
    )
    .unwrap();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![0, 1]), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices([row0_payload.as_str(), &"c".repeat(4_000)])
                            .unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        2,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let mut pack_bytes = Vec::new();
    pack_builder.finish(&mut pack_bytes).unwrap();
    let no_cache_cfg = SimulatedS3Config {
        cache_capacity_blocks: 0,
        ..SimulatedS3Config::default()
    };
    let pack_s3 = Arc::new(SimulatedS3Reader::from_bytes(pack_bytes, no_cache_cfg));
    let pack_reader = Arc::new(ChunkPackReader::open(pack_s3.clone()).unwrap());
    let total_pack_frames = pack_reader.toc().frames.len();
    assert!(
        total_pack_frames >= 2,
        "expected row0 to span >= 2 frames in pack, got {total_pack_frames}"
    );
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, pack_reader);
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes)),
        Some(Arc::new(resolver)),
    )
    .unwrap();

    pack_s3.reset_counters();
    let batches = reader
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            substrings: vec![vec![SubstringQuery::like("input", "PARTIAL_CACHE_NEEDLE")]],
            ..ScanRequest::default()
        })
        .unwrap();
    let merged = concat_scanned_batches(&schema, &batches);
    assert_eq!(merged.num_rows(), 1);
    let in_col = merged.column(1).unwrap().materialize().unwrap();
    let u = as_utf8_view(&in_col);
    assert_eq!(u.get(0).unwrap(), row0_payload.as_str());
    // Trigram + EdgeTable are inlined in pack tail; Phase 1 reads ONLY frame 0 (retaining its
    // chunks), Phase 2 reads ONLY the remaining frames of row 0 — total GETs strictly <= frame count
    // (never re-reading frame 0!).
    assert!(
        pack_s3.counters().gets <= total_pack_frames as u64,
        "partial cache hit must never re-read retained frame 0 (gets={}, frames={})",
        pack_s3.counters().gets,
        total_pack_frames
    );

    // Part B: Multi-RG, multi-MB broad match > 64 MiB raw payload bytes (compressible so fast on
    // disk/RAM) verifies strict 64 MiB wave-wide cap and exact materialization with read_threads=4.
    let big_pack_id = [0xB3; 16];
    let mut big_pack_opts = test_pack_opts();
    big_pack_opts.target_frame_raw_bytes = 4 * 1024 * 1024;
    let mut big_pack_builder = ChunkPackBuilder::new(big_pack_id, big_pack_opts);
    let mut big_opts = test_spans_write_options(WriteProfile::L1Compact);
    big_opts.row_group_size = 18;
    big_opts.mini_block_size = 9;
    big_opts.pack_id = Some(big_pack_id);
    let mut big_file_bytes = Vec::new();
    let mut bw = CetraWriter::new(
        std::io::Cursor::new(&mut big_file_bytes),
        Arc::clone(&schema),
        big_opts,
        Some(&mut big_pack_builder),
    )
    .unwrap();

    // 72 rows across 4 RGs (8 MBs), each row ~1 MiB unique payload -> 72 MiB > 64 MiB cap!
    let n_rows = 72usize;
    let filler = "x".repeat(1024 * 1024 - 32);
    let payloads: Vec<String> = (0..n_rows)
        .map(|i| format!("CAP_TEST_HIT_{i:04}_{filler}"))
        .collect();
    let big_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n_rows as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(payloads.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n_rows,
    )
    .unwrap();
    bw.write_batch(&big_batch).unwrap();
    bw.finish().unwrap();

    let mut big_pack_bytes = Vec::new();
    big_pack_builder.finish(&mut big_pack_bytes).unwrap();
    let mut big_resolver = InMemoryPackResolver::new();
    big_resolver
        .insert_bytes(big_pack_id, big_pack_bytes)
        .unwrap();
    let big_reader = CetraReader::open(
        Arc::new(SliceReader::new(big_file_bytes)),
        Some(Arc::new(big_resolver)),
    )
    .unwrap();
    assert_eq!(big_reader.meta().rg_dir.len(), 4);

    // Direct check: sharing one `RetainedPackChunks::default()` across all 4 RGs / 8 MBs
    // strictly enforces `<= PHASE1_RETAINED_CHUNKS_MAX_BYTES` (64 MiB).
    let sub_q = SubstringQuery::like("input", "CAP_TEST_HIT_");
    let subs = vec![vec![ResolvedSubTarget {
        phys_col: 1usize,
        ancestor_headers: Vec::new(),
        is_varlen_child: false,
        query: sub_q,
    }]];
    let wave_retained = RetainedPackChunks::default();
    let mut total_hits = 0usize;
    for rg_idx in 0..big_reader.meta().rg_dir.len() {
        let mbs: Vec<usize> = (0..big_reader.meta().rg_blocks(0, rg_idx).len()).collect();
        let plan = Arc::new(big_reader.build_rg_io_plan(
            rg_idx,
            &mbs,
            &[0, 1],
            &HashMap::new(),
            &HashMap::new(),
            None,
            &TimeRange::unbounded(),
            &[],
            &[],
            &[],
            &subs,
        ));
        let read_blk = BlockCacheReader::Slice {
            base_offset: 0,
            bytes: big_reader
                .reader
                .read_range(0..big_reader.reader.file_len())
                .unwrap(),
        };
        let active = big_reader
            .eval_phase1_mbs(
                rg_idx,
                &mbs,
                &plan,
                &[0, 1],
                &[1],
                None,
                &TimeRange::unbounded(),
                &[],
                &[],
                &[],
                &subs,
                &[vec![None]],
                None,
                &read_blk,
                None,
                false,
                4,
                &wave_retained,
                None,
            )
            .unwrap();
        total_hits += active.iter().map(|(_, m, _)| m.count_ones()).sum::<usize>();
        assert!(
            wave_retained.used_bytes() <= crate::payload::search::PHASE1_RETAINED_CHUNKS_MAX_BYTES,
            "shared wave retention exceeded 64 MiB cap after RG {rg_idx}"
        );
    }
    assert_eq!(total_hits, n_rows);
    let retained_map = wave_retained.into_map();
    let total_retained_bytes: usize = retained_map.values().map(Bytes::len).sum();
    assert!(
        total_retained_bytes <= crate::payload::search::PHASE1_RETAINED_CHUNKS_MAX_BYTES,
        "retained bytes {total_retained_bytes} exceeded 64 MiB cap"
    );
    assert!(total_retained_bytes > 0);

    // End-to-end scan across all 4 RGs with `read_threads = 4` succeeds with all 72 rows intact.
    let scanned = big_reader
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            substrings: vec![vec![SubstringQuery::like("input", "CAP_TEST_HIT_")]],
            read_threads: 4,
            ..ScanRequest::default()
        })
        .unwrap();
    let got_rows: usize = scanned.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(got_rows, n_rows);
}

#[test]
fn pass13_fix_m1_duplicate_lazy_index_entry_uses_matching_inline_slice() {
    // M1 regression: if a crafted file has two `LazyIndexEntry` records for the same
    // `(kind, phys_col_id)` inside the prefetched tail, `inline_lazy` (keyed by `lazy_dir` index)
    // must bind strictly 1-to-1 to the entry selected by `lazy_dir.iter().enumerate().find(...)`.
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("big_dict", PhysicalType::Utf8, false),
    ])
    .unwrap();

    let distinct = 600usize;
    let n = distinct * 4;
    let mut rng = 0x55aa_1234_9abc_def0u64;
    let mut vocab = Vec::with_capacity(distinct);
    for i in 0..distinct {
        let mut s = format!("m1_{i:05}_");
        for _ in 0..64 {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            s.push((b'a' + ((rng >> 56) as u8 % 26)) as char);
        }
        vocab.push(s);
    }
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices((0..n).map(|i| vocab[i % distinct].as_str()))
                            .unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = 5_000;
    opts.mini_block_size = 2_500;
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    // Decode the hot tail, append a bogus duplicate LazyIndexEntry for `(Dict, 1)` pointing
    // inside the prefetched tail with a smaller `len` and bogus CRC, and rewrite the hot tail
    // (uncompressed) + postscript + file header flags.
    let ps_start = file_bytes.len() - POSTSCRIPT_LEN;
    let mut ps = Postscript::decode(&file_bytes[ps_start..]).unwrap();
    let hot_tail_start = file_bytes.len() - ps.hot_tail_len as usize;
    let stored_body = &file_bytes[hot_tail_start..ps_start];
    let hot_codec = if (ps.flags & FLAG_HOT_TAIL_ZSTD) != 0 {
        Codec::Zstd
    } else if (ps.flags & FLAG_HOT_TAIL_LZ4) != 0 {
        Codec::Lz4
    } else {
        Codec::None
    };
    let mut raw_body = crate::format::decompress_checked(
        stored_body,
        hot_codec,
        ps.hot_tail_raw_len as usize,
        crate::format::MAX_HOT_TAIL_BYTES,
    )
    .unwrap();

    let lazy_start = ps.lazy_dir_off as usize;
    let lazy_len = ps.lazy_dir_len as usize;
    assert!(lazy_len >= LAZY_INDEX_ENTRY_LEN);
    assert_eq!(lazy_start + lazy_len, raw_body.len());

    // Find the valid Dict lazy entry for col 1.
    let mut orig_entry = None;
    for chunk in raw_body[lazy_start..lazy_start + lazy_len]
        .as_chunks::<LAZY_INDEX_ENTRY_LEN>()
        .0
    {
        let e = LazyIndexEntry::decode(chunk).unwrap();
        if e.kind == LazyIndexKind::Dict && e.phys_col_id == 1 {
            orig_entry = Some(e);
            break;
        }
    }
    let orig = orig_entry.expect("expected lazy dict entry for col 1");
    let dup = LazyIndexEntry {
        kind: LazyIndexKind::Dict,
        phys_col_id: 1,
        offset: orig.offset,
        len: 16,
        crc32c: 0xDEAD_BEEF,
        reserved: [0; 3],
    };
    raw_body.extend_from_slice(&dup.encode());

    ps.flags &= !(FLAG_HOT_TAIL_LZ4 | FLAG_HOT_TAIL_ZSTD);
    ps.lazy_dir_len += LAZY_INDEX_ENTRY_LEN as u32;
    ps.hot_tail_raw_len = raw_body.len() as u32;
    ps.hot_tail_len = (raw_body.len() + POSTSCRIPT_LEN) as u32;
    ps.hot_tail_crc32c = crc32c::crc32c(&raw_body);

    // Keep header flags in sync with postscript flags.
    let mut crafted = file_bytes[..hot_tail_start].to_vec();
    let mut hdr = FileHeader::decode(&crafted[..FILE_HEADER_LEN]).unwrap();
    hdr.flags &= !(FLAG_HOT_TAIL_LZ4 | FLAG_HOT_TAIL_ZSTD);
    crafted[..FILE_HEADER_LEN].copy_from_slice(&hdr.encode());
    crafted.extend_from_slice(&raw_body);
    crafted.extend_from_slice(&ps.encode());

    let s3 = Arc::new(SimulatedS3Reader::from_bytes(
        crafted,
        SimulatedS3Config {
            cache_capacity_blocks: 0,
            ..SimulatedS3Config::default()
        },
    ));
    let reader = CetraReader::open(s3.clone(), None).unwrap();
    assert_eq!(
        reader
            .meta()
            .lazy_dir
            .iter()
            .filter(|e| e.kind == LazyIndexKind::Dict && e.phys_col_id == 1)
            .count(),
        2
    );

    // Loading the lazy dict must decode entry 0 cleanly with 0 extra GETs (no spurious CRC error!).
    reader.ensure_dicts_loaded(&[1]).unwrap();
    assert_eq!(s3.counters().gets, 1);
    assert!(reader.get_cached_dict(1).is_some());
}

#[test]
fn pass13_fix_m3_take_rows_large_l0_payload_splits_waves() {
    // M3 regression: `take_rows` on an L0-heavy RG exceeding `MAX_BATCH_DECODED_BYTES` (256 MiB)
    // must measure L0 local payload bytes and split cleanly via `split_payload_waves_multi` instead
    // of taking the external-only fast path and failing with `BoundsExceeded`.
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    // 180 rows × ~1.6 MiB moderately compressible L0 payloads (~288 MiB raw > 256 MiB
    // MAX_BATCH_DECODED_BYTES, ~50:1 Zstd ratio so well within MAX_DECOMPRESS_RATIO -> ~6 MiB
    // stored in a single Row Group!).
    let n_rows = 180usize;
    let mut rng = 0x1234_5678_9abc_def0u64;
    let mut seed_block = String::with_capacity(32 * 1024);
    for _ in 0..(32 * 1024) {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        seed_block.push((b'a' + ((rng >> 56) as u8 % 26)) as char);
    }
    let payload_body = seed_block.repeat(50);
    let payloads: Vec<String> = (0..n_rows)
        .map(|i| format!("L0_ROW_{i:04}_{payload_body}"))
        .collect();

    let mut opts = test_spans_write_options(WriteProfile::L0Fast);
    opts.row_group_size = 256;
    opts.mini_block_size = 256;
    opts.max_row_group_bytes = MAX_BATCH_DECODED_BYTES / 2;
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n_rows as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(payloads.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n_rows,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();
    assert_eq!(reader.meta().rg_dir.len(), 1);
    assert!(reader.meta().rg_dir[0].l0_payload_len > 0);

    let row_ids: Vec<u64> = (0..n_rows as u64).collect();
    let batches = reader.take_rows(&row_ids, Some(&[0, 1]), 1).unwrap();

    assert!(
        batches.len() >= 2,
        "expected > 256 MiB L0 RG to split into multiple batches, got {}",
        batches.len()
    );
    let mut seen = 0usize;
    for b in &batches {
        let id_col = b.column(0).unwrap().materialize().unwrap();
        let in_col = b.column(1).unwrap().materialize().unwrap();
        let DecodedFlat::Int64(ids) = id_col.data() else {
            panic!("expected I64");
        };
        let u = as_utf8_view(&in_col);
        for (local, &id) in ids.iter().enumerate().take(b.num_rows()) {
            assert_eq!(id, seen as i64);
            let got = u.get(local).unwrap();
            assert_eq!(got.len(), payloads[seen].len());
            assert!(got.starts_with(&format!("L0_ROW_{seen:04}_")));
            seen += 1;
        }
    }
    assert_eq!(seen, n_rows);

    // Multi-RG L0 fallback sub-wave flush: 2 RGs × 80 MiB L0 payloads = 160 MiB > 128 MiB
    // target -> exercises `flush_sub_rgs` sub-wave boundary split on L0 bytes.
    let n_multi = 100usize; // 2 RGs × 50 rows × 1.6 MiB = 80 MiB per RG -> 160 MiB total
    let mut multi_opts = test_spans_write_options(WriteProfile::L0Fast);
    multi_opts.row_group_size = 50;
    multi_opts.mini_block_size = 50;
    let mut multi_bytes = Vec::new();
    let mut mw = CetraWriter::new(
        std::io::Cursor::new(&mut multi_bytes),
        Arc::clone(&schema),
        multi_opts,
        None,
    )
    .unwrap();
    let multi_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n_multi as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(payloads[..n_multi].iter().map(String::as_str))
                            .unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n_multi,
    )
    .unwrap();
    mw.write_batch(&multi_batch).unwrap();
    mw.finish().unwrap();

    let multi_reader = CetraReader::open(Arc::new(SliceReader::new(multi_bytes)), None).unwrap();
    assert_eq!(multi_reader.meta().rg_dir.len(), 2);
    let multi_row_ids: Vec<u64> = (0..n_multi as u64).collect();
    let multi_out = multi_reader
        .take_rows(&multi_row_ids, Some(&[0, 1]), 1)
        .unwrap();
    let multi_total_rows: usize = multi_out.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(multi_total_rows, n_multi);
}

#[test]
fn pass13_fix_m3_filtered_p1_raw_bytes_and_unfiltered_multi_wave_splits() {
    // Part A (m3): `scan_rgs_filtered_batched` splits `p1_waves` when cumulative Phase-1
    // decoded `raw_len` exceeds `P1_WAVE_MAX_RAW_BYTES` (128 MiB), even when compressed
    // `stored_len` is tiny (<< 64 MiB).
    let schema_raw = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("blob", PhysicalType::Binary, false),
    ])
    .unwrap();

    // 6 RGs × 1,500 rows × 16 KiB repetitive Binary = ~144 MiB raw (> 128 MiB P1_WAVE_MAX_RAW_BYTES),
    // compressed with LZ4 to < 2 MiB stored (<< 64 MiB IO_WAVE_MAX_BYTES).
    let n_rgs = 6usize;
    let rows_per_rg = 1_500usize;
    let filler = vec![b'A'; 16 * 1024];
    let mut opts_raw = WriteOptions::new(WriteProfile::L0Fast);
    opts_raw.row_group_size = rows_per_rg;
    opts_raw.mini_block_size = rows_per_rg;
    let mut raw_file_bytes = Vec::new();
    let mut wr = CetraWriter::new(
        std::io::Cursor::new(&mut raw_file_bytes),
        Arc::clone(&schema_raw),
        opts_raw,
        None,
    )
    .unwrap();
    for rg in 0..n_rgs {
        let start = (rg * rows_per_rg) as i64;
        let ids: Vec<i64> = (start..start + rows_per_rg as i64).collect();
        let mut blobs: Vec<Vec<u8>> = Vec::with_capacity(rows_per_rg);
        for local in 0..rows_per_rg {
            let mut b = filler.clone();
            // Place the unique row tag after byte 16 so every RG's 16-byte zone-map prefix is
            // identical and all 6 RGs survive zone-map pruning into `scan_rgs_filtered_batched`.
            b[32..40].copy_from_slice(&(start + local as i64).to_le_bytes());
            blobs.push(b);
        }
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema_raw),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Binary(
                            BinaryBuffer::try_from_slices(blobs.iter().map(Vec::as_slice)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            rows_per_rg,
        )
        .unwrap();
        wr.write_batch(&batch).unwrap();
    }
    wr.finish().unwrap();

    let s3_raw = Arc::new(SimulatedS3Reader::from_bytes(
        raw_file_bytes,
        SimulatedS3Config {
            cache_capacity_blocks: 0,
            ..SimulatedS3Config::default()
        },
    ));
    let reader_raw = CetraReader::open(s3_raw.clone(), None).unwrap();
    assert_eq!(reader_raw.meta().rg_dir.len(), n_rgs);
    let mut total_p1_stored = 0u64;
    let mut total_p1_raw = 0u64;
    for rg in 0..n_rgs {
        for blk in reader_raw.meta().rg_blocks(1, rg) {
            total_p1_stored += u64::from(blk.stored_len);
            total_p1_raw += u64::from(blk.raw_len);
        }
    }
    assert!(
        total_p1_stored < IO_WAVE_MAX_BYTES,
        "expected stored bytes {total_p1_stored} < 64 MiB"
    );
    assert!(
        total_p1_raw > P1_WAVE_MAX_RAW_BYTES,
        "expected raw bytes {total_p1_raw} > 128 MiB"
    );

    // Filter on column 1 (`blob` is in Phase 1; `id` is projected in Phase 2).
    // Because `total_p1_raw > 128 MiB`, `scan_rgs_filtered_batched` must split into >= 2 `p1_waves`!
    s3_raw.reset_counters();
    let target_blob = {
        let mut b = filler;
        b[32..40].copy_from_slice(&42i64.to_le_bytes());
        b
    };
    let filtered = reader_raw
        .scan(&ScanRequest {
            projection: Some(vec![0]),
            predicates: vec![Predicate::new(
                "blob",
                ZonePred::Eq(ZoneValue::Bytes(target_blob)),
            )],
            ..ScanRequest::default()
        })
        .unwrap();
    let filtered_merged =
        concat_scanned_batches(&Arc::new(schema_raw.project(&[0]).unwrap()), &filtered);
    assert_eq!(filtered_merged.num_rows(), 1);
    let id_col = filtered_merged.column(0).unwrap().materialize().unwrap();
    let DecodedFlat::Int64(got_ids) = id_col.data() else {
        panic!("expected I64");
    };
    assert_eq!(got_ids, &[42]);
    // >= 2 Phase-1 waves (wave 0 + wave 1) plus 1 Phase-2 wave for RG 0 = >= 3 waves total!
    assert!(
        s3_raw.counters().waves >= 2,
        "expected >= 2 waves when Phase-1 decoded raw_len exceeds 128 MiB, got {}",
        s3_raw.counters().waves
    );

    // Part B (m4): `scan_rgs_unfiltered_batched` splits across `IO_WAVE_MAX_BYTES` (64 MiB)
    // when stored bytes exceed 64 MiB across multiple RGs.
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut rand_chunk = vec![0u8; 256 * 1024];
    for w in rand_chunk.as_chunks_mut::<8>().0 {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *w = rng.to_le_bytes();
    }

    let n_unfilt_rgs = 3usize;
    let rows_per_unfilt_rg = 96usize; // 96 × 256 KiB = 24 MiB/RG -> 72 MiB stored > 64 MiB!
    let mut opts_u = WriteOptions::new(WriteProfile::L0Fast);
    opts_u.row_group_size = rows_per_unfilt_rg;
    opts_u.mini_block_size = rows_per_unfilt_rg;
    let mut unfilt_file_bytes = Vec::new();
    let mut wu = CetraWriter::new(
        std::io::Cursor::new(&mut unfilt_file_bytes),
        Arc::clone(&schema_raw),
        opts_u,
        None,
    )
    .unwrap();
    for rg in 0..n_unfilt_rgs {
        let start = (rg * rows_per_unfilt_rg) as i64;
        let ids: Vec<i64> = (start..start + rows_per_unfilt_rg as i64).collect();
        let mut blobs = Vec::with_capacity(rows_per_unfilt_rg);
        for local in 0..rows_per_unfilt_rg {
            let mut b = rand_chunk.clone();
            // Perturb bytes per row so LZ4 cannot compress across rows.
            let salt = ((start + local as i64) as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
            for (k, chunk) in b.as_chunks_mut::<8>().0.iter_mut().enumerate() {
                let v = u64::from_le_bytes(*chunk) ^ salt.wrapping_add(k as u64);
                *chunk = v.to_le_bytes();
            }
            blobs.push(b);
        }
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema_raw),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Binary(
                            BinaryBuffer::try_from_slices(blobs.iter().map(Vec::as_slice)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            rows_per_unfilt_rg,
        )
        .unwrap();
        wu.write_batch(&batch).unwrap();
    }
    wu.finish().unwrap();

    let s3_u = Arc::new(SimulatedS3Reader::from_bytes(
        unfilt_file_bytes,
        SimulatedS3Config {
            cache_capacity_blocks: 0,
            ..SimulatedS3Config::default()
        },
    ));
    let reader_u = CetraReader::open(s3_u.clone(), None).unwrap();
    assert_eq!(reader_u.meta().rg_dir.len(), n_unfilt_rgs);
    let total_stored: u64 = (0..n_unfilt_rgs)
        .flat_map(|rg| reader_u.meta().rg_blocks(1, rg))
        .map(|b| u64::from(b.stored_len))
        .sum();
    assert!(
        total_stored > IO_WAVE_MAX_BYTES,
        "expected unfiltered stored bytes {total_stored} > 64 MiB"
    );

    s3_u.reset_counters();
    let unfilt_batches = reader_u
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            ..ScanRequest::default()
        })
        .unwrap();
    let total_rows: usize = unfilt_batches.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(total_rows, n_unfilt_rgs * rows_per_unfilt_rg);
    assert!(
        s3_u.counters().waves >= 2,
        "expected unfiltered scan > 64 MiB stored to split into >= 2 waves, got {}",
        s3_u.counters().waves
    );
}

#[test]
fn pass13_fix_n1_overlapping_lazy_index_entries_cap_inline_bytes() {
    // N1 regression: a crafted file with many overlapping / duplicate in-tail LazyIndexEntry
    // records must NEVER multiply allocations (`inline_lazy` total copied bytes <= tail.len()
    // and only the first entry per `(kind, phys_col_id)` is inlined).
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("s1", PhysicalType::Utf8, true),
        FormatField::new("s2", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let n = 4_000usize;
    let s1: Vec<String> = (0..n)
        .map(|i| format!("alpha_token_{i:05}_payload"))
        .collect();
    let s2: Vec<String> = (0..n)
        .map(|i| format!("beta_token_{i:05}_payload"))
        .collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(s1.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(s2.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = 4_000;
    opts.mini_block_size = 2_000;
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let ps_start = file_bytes.len() - POSTSCRIPT_LEN;
    let mut ps = Postscript::decode(&file_bytes[ps_start..]).unwrap();
    let hot_tail_start = file_bytes.len() - ps.hot_tail_len as usize;
    let hot_codec = if (ps.flags & FLAG_HOT_TAIL_ZSTD) != 0 {
        Codec::Zstd
    } else if (ps.flags & FLAG_HOT_TAIL_LZ4) != 0 {
        Codec::Lz4
    } else {
        Codec::None
    };
    let mut raw_body = crate::format::decompress_checked(
        &file_bytes[hot_tail_start..ps_start],
        hot_codec,
        ps.hot_tail_raw_len as usize,
        crate::format::MAX_HOT_TAIL_BYTES,
    )
    .unwrap();

    // Craft 2,000 overlapping LazyIndexEntry records pointing at the entire data region
    // `[FILE_HEADER_LEN .. hot_tail_start]` across distinct `(kind, phys_col_id)` pairs and
    // duplicate keys. Without the `<= tail.len()` cap, copying 2,000 copies would blow up RAM.
    let data_span_len = (hot_tail_start - FILE_HEADER_LEN) as u32;
    let lazy_len = ps.lazy_dir_len as usize;
    if lazy_len == 0 {
        ps.lazy_dir_off = raw_body.len() as u32;
    } else {
        assert_eq!(ps.lazy_dir_off as usize + lazy_len, raw_body.len());
    }

    let num_bomb_entries = 2_000usize;
    for i in 0..num_bomb_entries {
        let kind = match i % 3 {
            0 => LazyIndexKind::Dict,
            1 => LazyIndexKind::Bloom,
            _ => LazyIndexKind::NarrowTrigram,
        };
        let phys_col_id = (i % 3) as u32;
        let bomb = LazyIndexEntry {
            kind,
            phys_col_id,
            offset: FILE_HEADER_LEN as u64,
            len: data_span_len,
            crc32c: 0,
            reserved: [0; 3],
        };
        raw_body.extend_from_slice(&bomb.encode());
    }

    ps.flags &= !(FLAG_HOT_TAIL_LZ4 | FLAG_HOT_TAIL_ZSTD);
    ps.lazy_dir_len += (num_bomb_entries * LAZY_INDEX_ENTRY_LEN) as u32;
    ps.hot_tail_raw_len = raw_body.len() as u32;
    ps.hot_tail_len = (raw_body.len() + POSTSCRIPT_LEN) as u32;
    ps.hot_tail_crc32c = crc32c::crc32c(&raw_body);

    let mut crafted = file_bytes[..hot_tail_start].to_vec();
    let mut hdr = FileHeader::decode(&crafted[..FILE_HEADER_LEN]).unwrap();
    hdr.flags &= !(FLAG_HOT_TAIL_LZ4 | FLAG_HOT_TAIL_ZSTD);
    crafted[..FILE_HEADER_LEN].copy_from_slice(&hdr.encode());
    crafted.extend_from_slice(&raw_body);
    crafted.extend_from_slice(&ps.encode());

    let file_len = crafted.len();
    let reader = CetraReader::open(Arc::new(SliceReader::new(crafted)), None).unwrap();
    let tail_cap = file_len.min(crate::format::DEFAULT_TAIL_HINT as usize);
    let inline_bytes: usize = reader.meta().inline_lazy.values().map(Bytes::len).sum();
    assert!(
        inline_bytes <= tail_cap,
        "inline_lazy copied {inline_bytes} bytes, exceeding tail cap {tail_cap}"
    );
    assert!(
        reader.meta().inline_lazy.len() <= 9,
        "expected deduplicated inline_lazy entries, got {}",
        reader.meta().inline_lazy.len()
    );
}

#[test]
fn pass13_fix_n2_take_rows_cdc_dedup_over_128_mib_splits_waves() {
    // N2 regression: a CDC-deduplicated RG where 150 rows share the same 1 MiB chunk has
    // ~1 MiB unique physical bytes (<= 128 MiB) but 150 MiB logical column bytes (> 128 MiB).
    // `take_rows` must detect `max_mb_col_decoded_bytes > 128 MiB` and split cleanly via
    // `split_payload_waves_multi` instead of failing with `BoundsExceeded` on the fast path.
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    // 1 MiB compressible prose payload repeated across 160 rows -> goes through CDC + BLAKE3
    // dedup to a tiny physical `.ctpk` (< 4 MiB), while logical column size is 160 MiB (> 128 MiB).
    let base_sentence = "The quick brown fox jumps over the lazy dog in a structured observability span trace payload. ";
    let mut one_mb = String::with_capacity(1024 * 1024 + 128);
    let mut seq = 0u32;
    while one_mb.len() < 1024 * 1024 {
        one_mb.push_str(base_sentence);
        one_mb.push_str(&format!("seg_{seq:05} "));
        seq += 1;
    }
    one_mb.truncate(1024 * 1024);
    let n_rows = 160usize; // 160 MiB logical (> 128 MiB wave target), < 4 MiB physical
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.row_group_size = n_rows;
    opts.mini_block_size = n_rows;

    let pack_id = [0x92u8; 16];
    opts.pack_id = Some(pack_id);
    let mut pack_builder = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pack_builder),
        )
        .unwrap();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Int64((0..n_rows as i64).collect()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices((0..n_rows).map(|_| one_mb.as_str()))
                                .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n_rows,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pack_builder.finish(&mut pack_bytes).unwrap();
    assert!(
        pack_bytes.len() < 4 * 1024 * 1024,
        "expected CDC deduped pack < 4 MiB, got {}",
        pack_bytes.len()
    );

    let mut store = InMemoryPackResolver::new();
    store.insert_bytes(pack_id, pack_bytes).unwrap();
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes)),
        Some(Arc::new(store)),
    )
    .unwrap();
    let row_ids: Vec<u64> = (0..n_rows as u64).collect();
    let out = reader.take_rows(&row_ids, Some(&[0, 1]), 1).unwrap();
    assert!(
        out.len() >= 2,
        "expected 160 MiB CDC-deduped take_rows to split into >= 2 waves, got {}",
        out.len()
    );
    let total_rows: usize = out.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(total_rows, n_rows);
    for b in &out {
        let u_col = b.column(1).unwrap().materialize().unwrap();
        let u = as_utf8_view(&u_col);
        for i in 0..b.num_rows() {
            assert_eq!(u.get(i).unwrap().len(), one_mb.len());
        }
    }
}

#[test]
fn pass13_single_flight_pack_open_trigram_and_edge_table_under_parallel_scan() {
    // Regression: parallel mini-block substring evaluation (`read_threads = 8`) must open the
    // `.ctpk` pack, fetch its trigram section, and fetch its edge table at most ONCE across all
    // worker threads (single-flight), never triggering an N-thread thundering herd of duplicate GETs.
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingPackResolver {
        pack_id: [u8; 16],
        pack_s3: Arc<SimulatedS3Reader>,
        resolve_calls: AtomicUsize,
    }
    impl PackResolver for CountingPackResolver {
        fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
            assert_eq!(pack_id, self.pack_id);
            self.resolve_calls.fetch_add(1, Ordering::Relaxed);
            // Small artificial delay so concurrent threads race on `resolve_pack`.
            std::thread::sleep(std::time::Duration::from_millis(5));
            Ok(Arc::new(ChunkPackReader::open_with_tail_hint(
                self.pack_s3.clone(),
                Some(16 * 1024),
            )?))
        }
    }

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();
    // 8 mini-blocks × 64 rows = 512 rows, multi-chunk payloads so edge_table & trigrams exist
    // and lie outside the 16 KiB tail hint -> triggers network reads if not single-flighted.
    let n_rows = 512usize;
    let payloads: Vec<String> = (0..n_rows)
        .map(|i| {
            let mut s = format!("row_{i:04}_prefix_");
            for k in 0..300 {
                s.push_str(&format!("seg_{i}_{k}_abcdefghijklmnopqrstuvwxyz "));
            }
            if i == 250 {
                s.push_str("UNIQUE_SINGLE_FLIGHT_NEEDLE_XYZ");
            }
            s
        })
        .collect();

    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.row_group_size = n_rows;
    opts.mini_block_size = 64;
    let pack_id = [0x93u8; 16];
    opts.pack_id = Some(pack_id);
    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Int64((0..n_rows as i64).collect()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(payloads.iter().map(String::as_str))
                                .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n_rows,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    let pack_s3 = Arc::new(SimulatedS3Reader::from_bytes(
        pack_bytes,
        SimulatedS3Config {
            cache_capacity_blocks: 0,
            ..SimulatedS3Config::default()
        },
    ));
    let resolver = Arc::new(CountingPackResolver {
        pack_id,
        pack_s3,
        resolve_calls: AtomicUsize::new(0),
    });
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes)),
        Some(resolver.clone()),
    )
    .unwrap();

    let out = reader
        .scan(&ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![SubstringQuery::like(
                "input",
                "UNIQUE_SINGLE_FLIGHT_NEEDLE_XYZ",
            )]],
            read_threads: 8,
            ..ScanRequest::default()
        })
        .unwrap();
    let total_rows: usize = out.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(total_rows, 1);
    assert_eq!(
        resolver.resolve_calls.load(Ordering::Relaxed),
        1,
        "resolve_pack must open each pack exactly once across 8 parallel threads"
    );
}

#[test]
fn pass18_tail_cache_zero_post_open_gets_on_small_statam_and_stpk_and_followup_skips_wrap() {
    // 1. Small `.cetra` (< 192 KiB) and small `.ctpk` (< 256 KiB):
    //    `with_remote_hint(true)` retains the tail in `TailCachedReader` -> 0 post-open GETs!
    //    `with_remote_hint(false)` does NOT wrap -> post-open reads hit the inner reader as before.
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("tag", PhysicalType::Utf8, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let n = 64usize;
    let tags: Vec<String> = (0..n).map(|i| format!("tag_{}", i % 8)).collect();
    let inputs: Vec<String> = (0..n)
        .map(|i| format!("small_payload_{i:03}_{}", "x".repeat(400)))
        .collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(tags.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.row_group_size = n;
    opts.mini_block_size = 32;
    let pack_id = [0xA1u8; 16];
    opts.pack_id = Some(pack_id);
    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();
    assert!(
        file_bytes.len() < crate::format::DEFAULT_TAIL_HINT as usize,
        "expected small .cetra < 192 KiB, got {} B",
        file_bytes.len()
    );
    assert!(
        pack_bytes.len() < 256 * 1024,
        "expected small .ctpk < 256 KiB, got {} B",
        pack_bytes.len()
    );

    let no_cache_cfg = SimulatedS3Config {
        cache_capacity_blocks: 0,
        ..SimulatedS3Config::default()
    };

    // Remote `.cetra` -> 0 post-open GETs for scan + verify_full().
    let s3_remote = Arc::new(
        SimulatedS3Reader::from_bytes(file_bytes.clone(), no_cache_cfg).with_remote_hint(true),
    );
    let reader_remote = CetraReader::open(s3_remote.clone(), None).unwrap();
    assert_eq!(s3_remote.counters().gets, 1);
    s3_remote.reset_counters();
    let out_remote = reader_remote
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            predicates: vec![Predicate::new(
                "tag",
                ZonePred::Eq(ZoneValue::Bytes(b"tag_3".to_vec())),
            )],
            ..ScanRequest::default()
        })
        .unwrap();
    reader_remote.verify_full().unwrap();
    assert_eq!(
        out_remote.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        8
    );
    assert_eq!(
        s3_remote.counters().gets,
        0,
        "small remote .cetra must serve scan + verify_full with 0 post-open GETs"
    );
    assert_eq!(s3_remote.counters().waves, 0);

    // Non-remote `.cetra` -> unchanged behavior (> 0 post-open GETs with cache_capacity_blocks = 0).
    let s3_local = Arc::new(
        SimulatedS3Reader::from_bytes(file_bytes.clone(), no_cache_cfg).with_remote_hint(false),
    );
    let reader_local = CetraReader::open(s3_local.clone(), None).unwrap();
    assert_eq!(s3_local.counters().gets, 1);
    s3_local.reset_counters();
    let out_local = reader_local
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            predicates: vec![Predicate::new(
                "tag",
                ZonePred::Eq(ZoneValue::Bytes(b"tag_3".to_vec())),
            )],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        out_local.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        8
    );
    assert!(
        s3_local.counters().gets > 0,
        "non-remote .cetra must NOT wrap in TailCachedReader"
    );

    // Remote `.ctpk` -> 0 post-open GETs for read_chunks!
    let pack_s3_remote = Arc::new(
        SimulatedS3Reader::from_bytes(pack_bytes.clone(), no_cache_cfg).with_remote_hint(true),
    );
    let pack_remote = ChunkPackReader::open(pack_s3_remote.clone()).unwrap();
    assert_eq!(pack_s3_remote.counters().gets, 1);
    pack_s3_remote.reset_counters();
    let chunks_remote = pack_remote.read_chunks(&[0, 1]).unwrap();
    assert_eq!(chunks_remote.len(), 2);
    assert_eq!(
        pack_s3_remote.counters().gets,
        0,
        "small remote .ctpk must serve read_chunks with 0 post-open GETs"
    );

    // Non-remote `.ctpk` -> unchanged (> 0 post-open GETs).
    let pack_s3_local = Arc::new(
        SimulatedS3Reader::from_bytes(pack_bytes.clone(), no_cache_cfg).with_remote_hint(false),
    );
    let pack_local = ChunkPackReader::open(pack_s3_local.clone()).unwrap();
    pack_s3_local.reset_counters();
    let chunks_local = pack_local.read_chunks(&[0, 1]).unwrap();
    assert_eq!(chunks_local, chunks_remote);
    assert!(
        pack_s3_local.counters().gets > 0,
        "non-remote .ctpk must NOT wrap in TailCachedReader"
    );

    // Follow-up read skips wrapping: tiny tail_hint < hot_tail_len / toc_stored_len triggers a
    // follow-up read so `tail_start > hot_tail_start` / `data_end` -> skips TailCachedReader.
    let s3_tiny_statam =
        SimulatedS3Reader::from_bytes(file_bytes, no_cache_cfg).with_remote_hint(true);
    let (meta_tiny, tail_start_tiny, _) =
        CetraFileMeta::read_from_with_tail(&s3_tiny_statam, Some(112)).unwrap();
    assert!(
        tail_start_tiny >= meta_tiny.hot_tail_start,
        "follow-up read on .cetra must yield tail_start >= hot_tail_start so wrapping is skipped"
    );

    let pack_s3_tiny =
        Arc::new(SimulatedS3Reader::from_bytes(pack_bytes, no_cache_cfg).with_remote_hint(true));
    let pack_tiny = ChunkPackReader::open_with_tail_hint(pack_s3_tiny.clone(), Some(64)).unwrap();
    assert_eq!(
        pack_s3_tiny.counters().waves,
        2,
        "64 B tail hint must trigger 1 follow-up TOC read"
    );
    pack_s3_tiny.reset_counters();
    let chunks_tiny = pack_tiny.read_chunks(&[0, 1]).unwrap();
    assert_eq!(chunks_tiny, chunks_remote);
    assert!(
        pack_s3_tiny.counters().gets > 0,
        "follow-up read on .ctpk must skip TailCachedReader wrapping"
    );
}

#[test]
fn pass18_remote_single_wave_folding_normal_l0_and_shredded_map() {
    let no_cache_cfg = SimulatedS3Config {
        cache_capacity_blocks: 0,
        ..SimulatedS3Config::default()
    };

    // Helper: assert two Vec<DecodedBatch> results have identical schemas, row counts, and materialized data.
    let assert_batches_equal =
        |schema: &Arc<FormatSchema>, a: &[DecodedBatch], b: &[DecodedBatch]| {
            let ma = concat_scanned_batches(schema, a);
            let mb = concat_scanned_batches(schema, b);
            assert_eq!(ma.num_rows(), mb.num_rows());
            for c in 0..schema.len() {
                let ca = ma.column(c).unwrap().materialize().unwrap();
                let cb = mb.column(c).unwrap().materialize().unwrap();
                assert_eq!(ca, cb, "column {c} mismatch between remote and non-remote");
            }
        };

    // Part (a) + (b): Normal filtered scan + L0Payload projected column (matching & 0-match)
    // in BOTH `scan_rgs_filtered_batched` (unbounded) and `scan_rg_late_mat` (`limit: Some(...)`).
    // Ensure file > 192 KiB so data blocks lie before `tail_start` (outside TailCachedReader),
    // while candidate Phase-2 blocks + L0Payload <= 1.5 MiB so remote mode folds into 1 wave!
    let schema_l0 = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("score", PhysicalType::Int64, false),
        FormatField::new("padding", PhysicalType::Binary, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let n = 2_000usize;
    let mut rng = 0x1234_5678_9abc_def0u64;
    let mut pad_blobs = Vec::with_capacity(n);
    for i in 0..n {
        let mut b = vec![0u8; 160];
        for w in b.as_chunks_mut::<8>().0 {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407 ^ (i as u64));
            *w = rng.to_le_bytes();
        }
        pad_blobs.push(b);
    }
    let inputs: Vec<String> = (0..n)
        .map(|i| {
            format!(
                "l0_payload_row_{i:04}_hello_statam_world_{}",
                "payload_segment_0123456789_".repeat(12)
            )
        })
        .collect();
    let batch_l0 = DecodedBatch::try_new_all(
        Arc::clone(&schema_l0),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Int64((0..n as i64).map(|i| i * 7 + 3).collect()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_from_slices(pad_blobs.iter().map(Vec::as_slice)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut opts_l0 = test_spans_write_options(WriteProfile::L0Fast);
    opts_l0.row_group_size = n;
    opts_l0.mini_block_size = 500;
    let mut file_l0 = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_l0),
            Arc::clone(&schema_l0),
            opts_l0,
            None,
        )
        .unwrap();
        w.write_batch(&batch_l0).unwrap();
        w.finish().unwrap();
    }
    assert!(
        file_l0.len() > 260 * 1024,
        "expected file > 260 KiB so early columns sit before 192 KiB tail, got {}",
        file_l0.len()
    );

    let s3_loc = Arc::new(
        SimulatedS3Reader::from_bytes(file_l0.clone(), no_cache_cfg).with_remote_hint(false),
    );
    let s3_rem =
        Arc::new(SimulatedS3Reader::from_bytes(file_l0, no_cache_cfg).with_remote_hint(true));
    let r_loc = CetraReader::open(s3_loc.clone(), None).unwrap();
    let r_rem = CetraReader::open(s3_rem.clone(), None).unwrap();
    assert!(
        r_loc.meta().rg_dir[0].l0_payload_len > 0,
        "expected L0Payload region in L0Fast Spans file"
    );

    // (a) Normal filtered scan (filter on `id`, project `score`): batched & late-mat (`limit`).
    let proj_score = Arc::new(schema_l0.project(&[1]).unwrap());
    for limit in [None, Some(20)] {
        let req = ScanRequest {
            projection: Some(vec![1]),
            predicates: vec![Predicate::new(
                "id",
                ZonePred::Between(ZoneValue::I64(10), ZoneValue::I64(35)),
            )],
            limit,
            ..ScanRequest::default()
        };
        s3_loc.reset_counters();
        let out_loc = r_loc.scan(&req).unwrap();
        let loc_waves = s3_loc.counters().waves;

        s3_rem.reset_counters();
        let out_rem = r_rem.scan(&req).unwrap();
        let rem_waves = s3_rem.counters().waves;

        assert_batches_equal(&proj_score, &out_loc, &out_rem);
        assert_eq!(
            loc_waves, 2,
            "expected 2 waves non-remote (limit={limit:?})"
        );
        assert_eq!(
            rem_waves, 1,
            "expected remote single-wave fold to drop wave count to 1 (limit={limit:?})"
        );
    }

    // (b1) L0Payload projected column — matching rows (both batched and late-mat, covering B4).
    let proj_l0 = Arc::new(schema_l0.project(&[0, 3]).unwrap());
    for limit in [None, Some(15)] {
        let req = ScanRequest {
            projection: Some(vec![0, 3]),
            predicates: vec![Predicate::new(
                "id",
                ZonePred::Between(ZoneValue::I64(5), ZoneValue::I64(25)),
            )],
            limit,
            ..ScanRequest::default()
        };
        s3_loc.reset_counters();
        let out_loc = r_loc.scan(&req).unwrap();
        let loc_waves = s3_loc.counters().waves;

        s3_rem.reset_counters();
        let out_rem = r_rem.scan(&req).unwrap();
        let rem_waves = s3_rem.counters().waves;

        assert_batches_equal(&proj_l0, &out_loc, &out_rem);
        assert!(out_rem.iter().map(DecodedBatch::num_rows).sum::<usize>() > 0);
        assert_eq!(
            loc_waves, 2,
            "expected 2 waves non-remote for L0 proj (limit={limit:?})"
        );
        assert_eq!(
            rem_waves, 1,
            "expected remote single-wave fold for L0 proj (limit={limit:?})"
        );
    }

    // (b2) L0Payload projected column — 0-match inside surviving MB (id = 5000 pruned? Use non-monotonic filter `score = 4` which is never 7*i+3!).
    for limit in [None, Some(10)] {
        let req = ScanRequest {
            projection: Some(vec![0, 3]),
            predicates: vec![Predicate::new("score", ZonePred::Eq(ZoneValue::I64(4)))],
            limit,
            ..ScanRequest::default()
        };
        s3_loc.reset_counters();
        let out_loc = r_loc.scan(&req).unwrap();
        s3_rem.reset_counters();
        let out_rem = r_rem.scan(&req).unwrap();
        assert!(out_loc.is_empty());
        assert!(out_rem.is_empty());
        assert_eq!(s3_rem.counters().waves, 1);
    }

    // Part (c): `phase2_map_fast_path` shredded map projection!
    // Build a `MapUtf8` column with a shredded key `"env"` (zero residuals) PLUS heavy unshredded
    // residual keys (> 1.5 MiB stored) so if `phase2_map_fast_path` were NOT applied when measuring
    // Phase-2 candidate bytes, it would exceed 1.5 MiB and fail to fold into 1 wave!
    let schema_map = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("attrs", PhysicalType::map_utf8(), false),
    ])
    .unwrap();
    let n_map = 2_000usize;
    let mut keys_vec: Vec<String> = Vec::with_capacity(n_map * 2);
    let mut vals_vec: Vec<String> = Vec::with_capacity(n_map * 2);
    let mut offsets: Vec<u32> = Vec::with_capacity(n_map + 1);
    offsets.push(0);
    for i in 0..n_map {
        keys_vec.push("env".to_owned());
        vals_vec.push(if i % 2 == 0 {
            "prod".to_owned()
        } else {
            "staging".to_owned()
        });
        // Unique unshredded key with pseudo-random value so residual block is > 1.5 MiB stored even under Zstd.
        keys_vec.push(format!("rk_{i:05}"));
        let mut raw = [0u8; 1024];
        for b in &mut raw {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = 0x21 + ((rng >> 56) as u8 % 94);
        }
        vals_vec.push(String::from_utf8(raw.to_vec()).unwrap());
        offsets.push(keys_vec.len() as u32);
    }
    let map_col = DecodedFlatColumn::try_new(
        DecodedFlat::MapUtf8(Box::new(
            MapUtf8Buffer::try_new(
                offsets,
                RawUtf8Buffer::try_from_slices(keys_vec.iter().map(String::as_str)).unwrap(),
                RawUtf8Buffer::try_from_slices(vals_vec.iter().map(String::as_str)).unwrap(),
                None,
            )
            .unwrap(),
        )),
        None,
    )
    .unwrap();
    let batch_map = DecodedBatch::try_new_all(
        Arc::clone(&schema_map),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n_map as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(map_col),
        ],
        n_map,
    )
    .unwrap();
    let mut opts_map = test_spans_write_options(WriteProfile::L1Compact);
    opts_map.row_group_size = n_map;
    opts_map.mini_block_size = n_map;
    let mut file_map = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_map),
            Arc::clone(&schema_map),
            opts_map,
            None,
        )
        .unwrap();
        w.write_batch(&batch_map).unwrap();
        w.finish().unwrap();
    }

    let s3_map_loc = Arc::new(
        SimulatedS3Reader::from_bytes(file_map.clone(), no_cache_cfg).with_remote_hint(false),
    );
    let s3_map_rem =
        Arc::new(SimulatedS3Reader::from_bytes(file_map, no_cache_cfg).with_remote_hint(true));
    let r_map_loc = CetraReader::open(s3_map_loc.clone(), None).unwrap();
    let r_map_rem = CetraReader::open(s3_map_rem.clone(), None).unwrap();
    assert!(
        !r_map_loc.meta().schema_meta.shredded_maps.is_empty(),
        "expected L1Compact map shredding to promote `env` sub-column"
    );
    // Confirm the residual block of `attrs` (col 1) is > 1.5 MiB, proving fast-path skipping works!
    let residual_stored: u64 = r_map_loc
        .meta()
        .rg_blocks(1, 0)
        .iter()
        .map(|b| u64::from(b.stored_len))
        .sum();
    assert!(
        residual_stored > REMOTE_SINGLE_WAVE_P2_MAX_BYTES,
        "expected map residual stored_len ({residual_stored}) > 1.5 MiB"
    );

    let req_map = ScanRequest {
        projection: Some(vec![0, 1]),
        map_projections: HashMap::from([(
            "attrs".to_owned(),
            MapReadMode::Keys(vec!["env".to_owned()]),
        )]),
        predicates: vec![Predicate::new(
            "id",
            ZonePred::Between(ZoneValue::I64(10), ZoneValue::I64(50)),
        )],
        ..ScanRequest::default()
    };
    s3_map_loc.reset_counters();
    let out_map_loc = r_map_loc.scan(&req_map).unwrap();
    let map_loc_waves = s3_map_loc.counters().waves;

    s3_map_rem.reset_counters();
    let out_map_rem = r_map_rem.scan(&req_map).unwrap();
    let map_rem_waves = s3_map_rem.counters().waves;

    assert_batches_equal(&schema_map, &out_map_loc, &out_map_rem);
    assert_eq!(map_loc_waves, 2);
    assert_eq!(
        map_rem_waves, 1,
        "phase2_map_fast_path must skip > 1.5 MiB residual block and fold shredded subcol into 1 wave"
    );
}

#[test]
fn pass18_remote_single_wave_folding_budget_fallback_and_dict_dedup() {
    let no_cache_cfg = SimulatedS3Config {
        cache_capacity_blocks: 0,
        ..SimulatedS3Config::default()
    };

    // Part (d): Uncached non-inline lazy dictionaries!
    // Build a 2-RG file with:
    //  - `id`: I64 (Phase 1 filter column)
    //  - `med_dict`: Utf8 with ~1,900 distinct ~640 B incompressible-prefix strings -> lazy dict ~1.0 MiB
    //    (non-inline > 192 KiB tail, <= 1.5 MiB once deduped across 2 RGs, but > 1.5 MiB if double-counted!)
    //  - `big_dict`: Utf8 with ~3,500 distinct ~640 B strings -> lazy dict ~1.8 MiB (> 1.5 MiB budget -> must stay 2 waves!)
    //  - `big_blob`: Binary with > 1.8 MiB stored blocks (Part (e): > 1.5 MiB Phase-2 blocks -> must stay 2 waves!)
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("med_dict", PhysicalType::Utf8, false),
        FormatField::new("big_dict", PhysicalType::Utf8, false),
        FormatField::new("big_blob", PhysicalType::Binary, false),
    ])
    .unwrap();

    let mut rng = 0xfeed_face_cafe_babeu64;
    let mut make_rand_ascii = |len: usize| -> String {
        let mut s = Vec::with_capacity(len);
        for _ in 0..len {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            s.push(0x21 + ((rng >> 56) as u8 % 94));
        }
        String::from_utf8(s).unwrap()
    };

    // Dict cardinality stays well under the 10% distinct-ratio threshold across 40,000 rows
    // (1,900 / 40,000 = 4.75%, 3,500 / 40,000 = 8.75%) so the writer emits FileDict for both!
    let med_vocab: Vec<String> = (0..1_900)
        .map(|i| format!("med_{i:04}_{}", make_rand_ascii(640)))
        .collect();
    let big_vocab: Vec<String> = (0..3_500)
        .map(|i| format!("big_{i:04}_{}", make_rand_ascii(640)))
        .collect();

    let n_rgs = 2usize;
    let rows_per_rg = 20_000usize;
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = rows_per_rg;
    opts.mini_block_size = rows_per_rg;
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        for _rg in 0..n_rgs {
            let ids: Vec<i64> = (0..rows_per_rg as i64).map(|k| k % 100).collect();
            let med_vals: Vec<&str> = (0..rows_per_rg)
                .map(|k| med_vocab[k % med_vocab.len()].as_str())
                .collect();
            let big_vals: Vec<&str> = (0..rows_per_rg)
                .map(|k| big_vocab[k % big_vocab.len()].as_str())
                .collect();
            let mut blobs = Vec::with_capacity(rows_per_rg);
            for k in 0..rows_per_rg {
                // 48 bytes pseudo-random per row -> ~960 KiB per RG -> ~1.92 MiB across 2 RGs (> 1.5 MiB).
                let mut b = [0u8; 48];
                for w8 in b.as_chunks_mut::<8>().0 {
                    rng = rng
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407 ^ (k as u64));
                    *w8 = rng.to_le_bytes();
                }
                blobs.push(b);
            }
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(med_vals).unwrap()),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(big_vals).unwrap()),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Binary(
                                BinaryBuffer::try_from_slices(blobs.iter().map(|b| b.as_slice()))
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                rows_per_rg,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
        }
        w.finish().unwrap();
    }

    let probe = CetraReader::open(Arc::new(SliceReader::new(file_bytes.clone())), None).unwrap();
    assert_eq!(probe.meta().rg_dir.len(), 2);
    let med_dict_entry = probe
        .meta()
        .lazy_dir
        .iter()
        .enumerate()
        .find(|(_, e)| e.kind == LazyIndexKind::Dict && e.phys_col_id == 1)
        .expect("med_dict must have a lazy dictionary");
    let big_dict_entry = probe
        .meta()
        .lazy_dir
        .iter()
        .enumerate()
        .find(|(_, e)| e.kind == LazyIndexKind::Dict && e.phys_col_id == 2)
        .expect("big_dict must have a lazy dictionary");
    assert!(
        !probe.meta().inline_lazy.contains_key(&med_dict_entry.0),
        "med_dict lazy dictionary must be non-inline"
    );
    assert!(
        !probe.meta().inline_lazy.contains_key(&big_dict_entry.0),
        "big_dict lazy dictionary must be non-inline"
    );
    let med_dict_len = u64::from(med_dict_entry.1.len);
    let big_dict_len = u64::from(big_dict_entry.1.len);
    assert!(
        med_dict_len > REMOTE_SINGLE_WAVE_P2_MAX_BYTES / 2
            && med_dict_len < REMOTE_SINGLE_WAVE_P2_MAX_BYTES,
        "expected 768 KiB < med_dict_len ({med_dict_len}) < 1.5 MiB to test cross-RG dedup"
    );
    assert!(
        big_dict_len > REMOTE_SINGLE_WAVE_P2_MAX_BYTES,
        "expected big_dict_len ({big_dict_len}) > 1.5 MiB to test lazy-dict budget fallback"
    );

    // (d1) Shared `med_dict` across 2 RGs: deduped size <= 1.5 MiB (double-counted would be > 1.5 MiB!)
    //      -> MUST fold into 1 wave on remote!
    let s3_med_rem = Arc::new(
        SimulatedS3Reader::from_bytes(file_bytes.clone(), no_cache_cfg).with_remote_hint(true),
    );
    let r_med_rem = CetraReader::open(s3_med_rem.clone(), None).unwrap();
    s3_med_rem.reset_counters();
    let out_med = r_med_rem
        .scan(&ScanRequest {
            projection: Some(vec![1]),
            predicates: vec![Predicate::new("id", ZonePred::Eq(ZoneValue::I64(42)))],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        out_med.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        400
    );
    assert_eq!(
        s3_med_rem.counters().waves,
        1,
        "deduped shared ~1.0 MiB lazy dict across 2 RGs must fold into 1 wave"
    );

    // (d2) Uncached `big_dict` (> 1.5 MiB): MUST fall back to 2 waves on remote!
    let s3_big_dict_rem = Arc::new(
        SimulatedS3Reader::from_bytes(file_bytes.clone(), no_cache_cfg).with_remote_hint(true),
    );
    let r_big_dict_rem = CetraReader::open(s3_big_dict_rem.clone(), None).unwrap();
    s3_big_dict_rem.reset_counters();
    let out_big_dict = r_big_dict_rem
        .scan(&ScanRequest {
            projection: Some(vec![2]),
            predicates: vec![Predicate::new("id", ZonePred::Eq(ZoneValue::I64(42)))],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        out_big_dict
            .iter()
            .map(DecodedBatch::num_rows)
            .sum::<usize>(),
        400
    );
    assert_eq!(
        s3_big_dict_rem.counters().waves,
        2,
        "uncached > 1.5 MiB lazy dict must exceed budget and fall back to 2-phase"
    );

    // Once `big_dict` is cached in `r_big_dict_rem`, a follow-up scan only counts Phase-2 blocks
    // (<= 1.5 MiB) and folds into 1 wave!
    s3_big_dict_rem.reset_counters();
    let out_big_dict_warm = r_big_dict_rem
        .scan(&ScanRequest {
            projection: Some(vec![2]),
            predicates: vec![Predicate::new("id", ZonePred::Eq(ZoneValue::I64(42)))],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        out_big_dict_warm
            .iter()
            .map(DecodedBatch::num_rows)
            .sum::<usize>(),
        400
    );
    assert_eq!(
        s3_big_dict_rem.counters().waves,
        1,
        "cached lazy dict should contribute 0 uncached dict bytes and allow 1-wave folding"
    );

    // (e) Phase-2 blocks > 1.5 MiB (`big_blob`): MUST fall back to 2 waves on remote!
    let s3_blob_rem =
        Arc::new(SimulatedS3Reader::from_bytes(file_bytes, no_cache_cfg).with_remote_hint(true));
    let r_blob_rem = CetraReader::open(s3_blob_rem.clone(), None).unwrap();
    let blob_stored: u64 = (0..n_rgs)
        .flat_map(|rg| r_blob_rem.meta().rg_blocks(3, rg))
        .map(|b| u64::from(b.stored_len))
        .sum();
    assert!(
        blob_stored > REMOTE_SINGLE_WAVE_P2_MAX_BYTES,
        "expected big_blob stored ({blob_stored}) > 1.5 MiB"
    );
    s3_blob_rem.reset_counters();
    let out_blob = r_blob_rem
        .scan(&ScanRequest {
            projection: Some(vec![3]),
            predicates: vec![Predicate::new("id", ZonePred::Eq(ZoneValue::I64(42)))],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        out_blob.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        400
    );
    assert_eq!(
        s3_blob_rem.counters().waves,
        2,
        "> 1.5 MiB Phase-2 blocks must fall back to 2-phase on remote reader"
    );
}

#[test]
fn pass18_remote_stpk_open_only_prefetch_and_all_guards() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RemoteCountingPackResolver {
        pack_id: [u8; 16],
        pack_s3: Arc<SimulatedS3Reader>,
        tail_hint: Option<u32>,
        resolve_calls: AtomicUsize,
    }
    impl PackResolver for RemoteCountingPackResolver {
        fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
            assert_eq!(pack_id, self.pack_id);
            self.resolve_calls.fetch_add(1, Ordering::Relaxed);
            Ok(Arc::new(ChunkPackReader::open_with_tail_hint(
                self.pack_s3.clone(),
                self.tail_hint,
            )?))
        }
    }

    struct FailingCountingPackResolver {
        resolve_calls: AtomicUsize,
    }
    impl PackResolver for FailingCountingPackResolver {
        fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
            self.resolve_calls.fetch_add(1, Ordering::Relaxed);
            Err(FormatError::MissingPack { pack_id })
        }
    }

    // Build a 2-RG `.cetra` + Zstd-dict `.ctpk` with:
    //  - col 0: `id` (I64, non-null, even numbers 0, 2, 4, ... so odd IDs lie inside RG min/max
    //    zone map but match 0 rows — ideal for testing speculative missing-pack on 0-match Point!)
    //  - col 1: `input` (ExternalPayload, non-null, Zstd-dict-compressed `.ctpk` chunks)
    //  - col 2: `output` (ExternalPayload, ALL NULL -> `Encoding::ConstNull`!)
    //  - col 3: `pad` (Binary, > 200 KiB so `.cetra` > 192 KiB and data blocks are before tail!)
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
        FormatField::new("output", PhysicalType::Utf8, true),
        FormatField::new("pad", PhysicalType::Binary, false),
    ])
    .unwrap();

    let n_rgs = 2usize;
    let rows_per_rg = 700usize;
    let n_total = n_rgs * rows_per_rg;
    let mut rng = 0xabcd_ef01_2345_6789u64;

    let pack_id = [0xB8u8; 16];
    let mut pb = ChunkPackBuilder::new_with_dict(
        pack_id,
        PackWriteOptions {
            codec: Codec::Zstd,
            zstd_level: 1,
            target_frame_raw_bytes: 128 * 1024,
            enable_trigram_skip: true,
            posting_granularity: crate::payload::posting::PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            compress_toc_lz4: true,
            write_threads: 1,
            emit_hash_table: false,
        },
    );

    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.row_group_size = rows_per_rg;
    opts.mini_block_size = rows_per_rg;
    opts.pack_id = Some(pack_id);
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        for rg in 0..n_rgs {
            let base = rg * rows_per_rg;
            let ids: Vec<i64> = (0..rows_per_rg).map(|k| ((base + k) * 2) as i64).collect();
            let inputs: Vec<String> = (0..rows_per_rg)
                .map(|k| {
                    let row = base + k;
                    if k == rows_per_rg - 1 {
                        // One inline row (< 256 B) per RG keeps `BLOCK_FLAG_NO_INLINE_PAYLOADS`
                        // cleared so sub-test 1b exercises the Wave-1 speculative pack prefetch path.
                        return format!("inline_short_{row:04}");
                    }
                    // Vary chunk contents slightly across rows so frames benefit from Zstd dict
                    // (matching `pass14c_cold_zstd_dict_and_frames_coalesced_into_single_wave`).
                    let mut s = format!(
                        "{{\"role\":\"assistant\",\"model\":\"claude-3-7-sonnet\",\"span\":\"{row:06}\",\"payload\":\"alpha beta gamma delta epsilon {}\"}}",
                        "structured_observability_json_segment_".repeat(52)
                    );
                    if row == 10 {
                        s.push_str("PASS18_NEEDLE_RG0");
                    }
                    if row == rows_per_rg + 10 {
                        s.push_str("PASS18_NEEDLE_RG1");
                    }
                    s
                })
                .collect();
            let outputs_nulls = Bitmap::new_zeroed(rows_per_rg);
            let outputs_empty: Vec<&str> = vec![""; rows_per_rg];
            let mut pads = Vec::with_capacity(rows_per_rg);
            for k in 0..rows_per_rg {
                let mut b = [0u8; 256];
                for w8 in b.as_chunks_mut::<8>().0 {
                    rng = rng
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407 ^ (k as u64));
                    *w8 = rng.to_le_bytes();
                }
                pads.push(b);
            }
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str))
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(outputs_empty).unwrap()),
                            Some(outputs_nulls),
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Binary(
                                BinaryBuffer::try_from_slices(pads.iter().map(|b| b.as_slice()))
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                rows_per_rg,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
        }
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();
    assert_eq!(n_total, 1_400);

    // Sanity-check: pack has Zstd dict frames, and `output` (col 2) is Encoding::ConstNull.
    let probe_pack = ChunkPackReader::open_with_tail_hint(
        Arc::new(SliceReader::new(pack_bytes.clone())),
        Some(256),
    )
    .unwrap();
    assert_ne!(
        probe_pack.postscript().flags & crate::format::PACK_FLAG_HAS_DICT,
        0
    );
    assert!(
        probe_pack
            .toc()
            .frames
            .iter()
            .any(|f| (f.flags & crate::format::PACK_FRAME_FLAG_USES_DICT) != 0)
    );
    let probe_statam =
        CetraReader::open(Arc::new(SliceReader::new(file_bytes.clone())), None).unwrap();
    assert_eq!(probe_statam.meta().rg_dir.len(), 2);
    for rg in 0..n_rgs {
        assert!(
            probe_statam
                .meta()
                .rg_blocks(2, rg)
                .iter()
                .all(|b| b.encoding == Encoding::ConstNull),
            "col 2 (`output`) must be Encoding::ConstNull"
        );
    }

    let no_cache_cfg = SimulatedS3Config {
        cache_capacity_blocks: 0,
        ..SimulatedS3Config::default()
    };

    // 1. Open-only prefetch + Pass 14c single-wave dict+frames preservation (B3) + waves 1..N 0-thread!
    //    Use `tail_hint = Some(256)` on the pack so its Zstd dict sits OUTSIDE the tail (non-inline),
    //    and `take_rows` reads a dict-compressed chunk.
    {
        let pack_s3 = Arc::new(
            SimulatedS3Reader::from_bytes(pack_bytes.clone(), no_cache_cfg).with_remote_hint(true),
        );
        let resolver = Arc::new(RemoteCountingPackResolver {
            pack_id,
            pack_s3: pack_s3.clone(),
            tail_hint: Some(256),
            resolve_calls: AtomicUsize::new(0),
        });
        let statam_s3 = Arc::new(
            SimulatedS3Reader::from_bytes(file_bytes.clone(), no_cache_cfg).with_remote_hint(true),
        );
        let reader = CetraReader::open(statam_s3, Some(resolver.clone())).unwrap();
        let taken = reader.take_rows(&[10], Some(&[0, 1]), 1).unwrap();
        assert_eq!(taken.iter().map(DecodedBatch::num_rows).sum::<usize>(), 1);
        assert_eq!(reader.pack_prefetch_spawns(), 1);
        assert_eq!(resolver.resolve_calls.load(Ordering::Relaxed), 1);

        // Count waves on `pack_s3`:
        // - Open with 256 B hint takes 1 or 2 waves (if TOC > 256 B, 2 waves); measure baseline open waves first!
        let probe_open_s3 = Arc::new(
            SimulatedS3Reader::from_bytes(pack_bytes.clone(), no_cache_cfg).with_remote_hint(true),
        );
        let _ = ChunkPackReader::open_with_tail_hint(probe_open_s3.clone(), Some(256)).unwrap();
        let open_waves = probe_open_s3.counters().waves;
        assert_eq!(
            pack_s3.counters().waves,
            open_waves + 1,
            "open-only prefetch must NOT fetch Zstd dict separately: dict + frame must coalesce in 1 post-open wave!"
        );

        // Subsequent waves / RGs (e.g. a multi-RG `scan_rg_late_mat` with `limit`) spawn 0 threads
        // and 0 extra pack opens because `caches.packs` is already populated!
        let _ = reader
            .scan(&ScanRequest {
                projection: Some(vec![0, 1]),
                substrings: vec![vec![SubstringQuery::like("input", "PASS18_NEEDLE_RG1")]],
                limit: Some(5),
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(
            reader.pack_prefetch_spawns(),
            1,
            "waves 1..N must spawn 0 additional prefetch threads once pack is cached"
        );
        assert_eq!(resolver.resolve_calls.load(Ordering::Relaxed), 1);
    }

    // 1b. Verify multi-RG `scan_rg_late_mat` on a FRESH remote reader spawns prefetch ONLY on RG 0
    //     and spawns 0 threads on RG 1!
    {
        let pack_s3 = Arc::new(
            SimulatedS3Reader::from_bytes(pack_bytes.clone(), no_cache_cfg).with_remote_hint(true),
        );
        let resolver = Arc::new(RemoteCountingPackResolver {
            pack_id,
            pack_s3,
            tail_hint: None,
            resolve_calls: AtomicUsize::new(0),
        });
        let statam_s3 = Arc::new(
            SimulatedS3Reader::from_bytes(file_bytes.clone(), no_cache_cfg).with_remote_hint(true),
        );
        let reader = CetraReader::open(statam_s3, Some(resolver.clone())).unwrap();
        let out = reader
            .scan(&ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![SubstringQuery::like("input", "PASS18_NEEDLE_RG1")]],
                limit: Some(5),
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(out.iter().map(DecodedBatch::num_rows).sum::<usize>(), 1);
        assert_eq!(
            reader.pack_prefetch_spawns(),
            1,
            "multi-RG pure payload substring scan must spawn prefetch on wave/RG 0 ONLY"
        );
        assert_eq!(resolver.resolve_calls.load(Ordering::Relaxed), 1);
    }

    // 2. Narrow predicate + `has_payload_sub` guard: MUST NOT prefetch `.ctpk`!
    {
        let pack_s3 = Arc::new(
            SimulatedS3Reader::from_bytes(pack_bytes.clone(), no_cache_cfg).with_remote_hint(true),
        );
        let resolver = Arc::new(RemoteCountingPackResolver {
            pack_id,
            pack_s3,
            tail_hint: None,
            resolve_calls: AtomicUsize::new(0),
        });
        let statam_s3 = Arc::new(
            SimulatedS3Reader::from_bytes(file_bytes.clone(), no_cache_cfg).with_remote_hint(true),
        );
        let reader = CetraReader::open(statam_s3, Some(resolver.clone())).unwrap();
        // `id = 3` is odd (within RG 0 min/max zone map, survives pruning, matches 0 rows in Phase 1).
        let out = reader
            .scan(&ScanRequest {
                projection: Some(vec![0]),
                predicates: vec![Predicate::new("id", ZonePred::Eq(ZoneValue::I64(3)))],
                substrings: vec![vec![SubstringQuery::like("input", "PASS18_NEEDLE_RG0")]],
                ..ScanRequest::default()
            })
            .unwrap();
        assert!(out.is_empty());
        assert_eq!(
            reader.pack_prefetch_spawns(),
            0,
            "narrow predicate + has_payload_sub must NOT prefetch .ctpk"
        );
        assert_eq!(
            resolver.resolve_calls.load(Ordering::Relaxed),
            0,
            "narrow predicate filtering out all rows must incur 0 .ctpk opens"
        );
    }

    // 3. All-`ConstNull` `ExternalPayload` guard: projecting ONLY `output` (col 2, all-ConstNull)
    //    must NOT prefetch `.ctpk` in `take_rows`, unfiltered scan, OR `scan_rg_point`!
    {
        let pack_s3 = Arc::new(
            SimulatedS3Reader::from_bytes(pack_bytes.clone(), no_cache_cfg).with_remote_hint(true),
        );
        let resolver = Arc::new(RemoteCountingPackResolver {
            pack_id,
            pack_s3,
            tail_hint: None,
            resolve_calls: AtomicUsize::new(0),
        });
        let statam_s3 = Arc::new(
            SimulatedS3Reader::from_bytes(file_bytes.clone(), no_cache_cfg).with_remote_hint(true),
        );
        let reader = CetraReader::open(statam_s3, Some(resolver.clone())).unwrap();

        let t = reader.take_rows(&[0, 1], Some(&[0, 2]), 1).unwrap();
        assert_eq!(t.iter().map(DecodedBatch::num_rows).sum::<usize>(), 2);
        let u = reader
            .scan(&ScanRequest {
                projection: Some(vec![0, 2]),
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(u.iter().map(DecodedBatch::num_rows).sum::<usize>(), n_total);
        let p = reader
            .scan(&ScanRequest {
                projection: Some(vec![0, 2]),
                id_lookups: vec![IdLookup::eq("id", 0i64.to_le_bytes())],
                ..ScanRequest::default()
            })
            .unwrap();
        assert_eq!(p.iter().map(DecodedBatch::num_rows).sum::<usize>(), 1);
        assert_eq!(
            reader.pack_prefetch_spawns(),
            0,
            "all-ConstNull ExternalPayload projection must NOT prefetch .ctpk"
        );
        assert_eq!(resolver.resolve_calls.load(Ordering::Relaxed), 0);
    }

    // 4. Speculative missing-pack error does NOT break a 0-match query, while a matching query
    //    still surfaces the authoritative `FormatError::MissingPack`!
    {
        let failing_resolver = Arc::new(FailingCountingPackResolver {
            resolve_calls: AtomicUsize::new(0),
        });
        let statam_s3 = Arc::new(
            SimulatedS3Reader::from_bytes(file_bytes, no_cache_cfg).with_remote_hint(true),
        );
        let reader = CetraReader::open(statam_s3, Some(failing_resolver.clone())).unwrap();

        // Point lookup for `id = 3` (odd -> inside RG 0 zone map, no bloom on `id` -> enters
        // `scan_rg_point` Wave 1, triggers speculative prefetch of missing pack, then Phase 1 finds 0 rows).
        let zero_match = reader
            .scan(&ScanRequest {
                projection: Some(vec![0, 1]),
                id_lookups: vec![IdLookup::eq("id", 3i64.to_le_bytes())],
                ..ScanRequest::default()
            })
            .unwrap();
        assert!(zero_match.is_empty());
        assert_eq!(
            reader.pack_prefetch_spawns(),
            1,
            "expected speculative prefetch attempt during 0-match point lookup"
        );
        assert_eq!(failing_resolver.resolve_calls.load(Ordering::Relaxed), 1);

        // Now query an existing row (`id = 0`) that actually needs `.ctpk` -> MUST return MissingPack!
        let err = reader
            .scan(&ScanRequest {
                projection: Some(vec![0, 1]),
                id_lookups: vec![IdLookup::eq("id", 0i64.to_le_bytes())],
                ..ScanRequest::default()
            })
            .unwrap_err();
        assert!(matches!(err, FormatError::MissingPack { pack_id: pid } if pid == pack_id));
    }
}

#[test]
fn pass19_remote_payload_substring_absent_skips_phase2_folding() {
    use std::ops::Range;
    use std::sync::Mutex;

    struct RecordingRangeReader {
        data: Bytes,
        remote: bool,
        ranges_read: Mutex<Vec<Range<u64>>>,
    }
    impl RecordingRangeReader {
        fn new(data: Vec<u8>, remote: bool) -> Self {
            Self {
                data: Bytes::from(data),
                remote,
                ranges_read: Mutex::new(Vec::new()),
            }
        }
        fn take_ranges(&self) -> Vec<Range<u64>> {
            std::mem::take(&mut *self.ranges_read.lock().unwrap())
        }
    }
    impl RangeReader for RecordingRangeReader {
        fn file_len(&self) -> u64 {
            self.data.len() as u64
        }
        fn is_remote(&self) -> bool {
            self.remote
        }
        fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
            self.ranges_read.lock().unwrap().push(range.clone());
            Ok(self.data.slice(range.start as usize..range.end as usize))
        }
        fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
            let mut g = self.ranges_read.lock().unwrap();
            for r in ranges {
                g.push(r.clone());
            }
            drop(g);
            Ok(ranges
                .iter()
                .map(|r| self.data.slice(r.start as usize..r.end as usize))
                .collect())
        }
    }

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
        FormatField::new("note", PhysicalType::Utf8, false),
        FormatField::new("pad", PhysicalType::Binary, false),
    ])
    .unwrap();

    let n_rows = 800usize;
    let pack_id = [0x59u8; 16];
    let mut pb = ChunkPackBuilder::new(
        pack_id,
        PackWriteOptions {
            codec: Codec::Zstd,
            zstd_level: 1,
            target_frame_raw_bytes: 64 * 1024,
            enable_trigram_skip: true,
            posting_granularity: crate::payload::posting::PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            compress_toc_lz4: true,
            write_threads: 1,
            emit_hash_table: false,
        },
    );

    let mut rng = 0x1919_2026_cafe_beefu64;
    let mut next_ascii = |len: usize| -> String {
        let mut s = Vec::with_capacity(len);
        for _ in 0..len {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            s.push(b'a' + ((rng >> 56) as u8 % 26));
        }
        String::from_utf8(s).unwrap()
    };

    let ids: Vec<i64> = (0..n_rows as i64).map(|i| i * 2).collect();
    let inputs: Vec<String> = (0..n_rows)
        .map(|i| format!("payload_row_{i:04}_{}", "normal_text_segment_".repeat(30)))
        .collect();
    // Phase-2 projected `note` column: ~60 KiB stored (well under 1.5 MiB, sits before tail).
    let notes: Vec<String> = (0..n_rows)
        .map(|i| format!("note_{i:04}_{}", next_ascii(80)))
        .collect();
    // Trailing padding column > 220 KiB so `input` and `note` lie strictly before the 192 KiB tail!
    let pads: Vec<Vec<u8>> = (0..n_rows)
        .map(|_| {
            let mut b = vec![0u8; 300];
            for chunk in b.chunks_mut(8) {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let bytes = rng.to_le_bytes();
                chunk.copy_from_slice(&bytes[..chunk.len()]);
            }
            b
        })
        .collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(notes.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_from_slices(pads.iter().map(Vec::as_slice)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n_rows,
    )
    .unwrap();

    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.row_group_size = n_rows;
    opts.mini_block_size = n_rows;
    opts.pack_id = Some(pack_id);
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    let mut resolver = InMemoryPackResolver::new();
    resolver.insert_bytes(pack_id, pack_bytes).unwrap();
    let resolver = Arc::new(resolver);

    let rec = Arc::new(RecordingRangeReader::new(file_bytes, true));
    let reader = CetraReader::open(rec.clone(), Some(resolver)).unwrap();
    let note_blk = &reader.meta().rg_blocks(2, 0)[0];
    let note_start = note_blk.offset;
    let note_end = note_blk.offset + BLOCK_FRAME_HEADER_LEN as u64 + u64::from(note_blk.stored_len);
    rec.take_ranges();

    // 1. Substring-absent on ExternalPayload (`has_payload_sub == true`) MUST NOT fold `note`!
    let out_absent = reader
        .scan(&ScanRequest {
            projection: Some(vec![0, 2]),
            substrings: vec![vec![SubstringQuery::like(
                "input",
                "ABSENT_PASS19_NEEDLE_XYZ",
            )]],
            ..ScanRequest::default()
        })
        .unwrap();
    assert!(out_absent.is_empty());
    let read_on_absent = rec.take_ranges();
    assert!(
        !read_on_absent
            .iter()
            .any(|r| r.start < note_end && r.end > note_start),
        "has_payload_sub must skip Phase-2 folding so `note` [{note_start}..{note_end}) is NEVER fetched on 0-match substring_absent; got {read_on_absent:?}"
    );

    // 2. Non-payload 0-match filter (`id == 3`, inside min..max zone map) projecting `[0, 2]`
    //    DOES fold `note` into Wave 1 under `!has_payload_sub`.
    let out_pred = reader
        .scan(&ScanRequest {
            projection: Some(vec![0, 2]),
            predicates: vec![Predicate::new("id", ZonePred::Eq(ZoneValue::I64(3)))],
            ..ScanRequest::default()
        })
        .unwrap();
    assert!(out_pred.is_empty());
    let read_on_pred = rec.take_ranges();
    assert!(
        read_on_pred
            .iter()
            .any(|r| r.start < note_end && r.end > note_start),
        "non-payload filter with small Phase-2 (`note`) must still fold into Wave 1"
    );
}

#[test]
fn pass19_remote_cross_mb_batched_stpk_substring_dedup_seam_and_retention() {
    use std::ops::Range;
    use std::sync::Mutex;

    struct PackCallRecorder {
        data: Bytes,
        remote: bool,
        calls: Mutex<Vec<Vec<Range<u64>>>>,
    }
    impl PackCallRecorder {
        fn new(data: Vec<u8>, remote: bool) -> Self {
            Self {
                data: Bytes::from(data),
                remote,
                calls: Mutex::new(Vec::new()),
            }
        }
        fn take_calls(&self) -> Vec<Vec<Range<u64>>> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }
    impl RangeReader for PackCallRecorder {
        fn file_len(&self) -> u64 {
            self.data.len() as u64
        }
        fn is_remote(&self) -> bool {
            self.remote
        }
        fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
            self.calls.lock().unwrap().push(vec![range.clone()]);
            Ok(self.data.slice(range.start as usize..range.end as usize))
        }
        fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
            self.calls.lock().unwrap().push(ranges.to_vec());
            Ok(ranges
                .iter()
                .map(|r| self.data.slice(r.start as usize..r.end as usize))
                .collect())
        }
    }

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();

    // 1 RG with 3 mini-blocks of 64 rows each (192 rows total).
    let mb_size = 64usize;
    let n_rows = mb_size * 3;
    let pack_id = [0xC9u8; 16];
    let mut pb = ChunkPackBuilder::new(
        pack_id,
        PackWriteOptions {
            codec: Codec::Zstd,
            zstd_level: 1,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            posting_granularity: crate::payload::posting::PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            compress_toc_lz4: true,
            write_threads: 1,
            emit_hash_table: false,
        },
    );

    // Craft a real multi-chunk payload (> CDC_MIN) and find its exact FastCDC boundary needle.
    let mut rng = 0x55aa_1919_8765_4321u64;
    let mut seam_payload = String::with_capacity(24 * 1024);
    for k in 0..1_200 {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let tok = (rng >> 32) as u32;
        seam_payload.push_str(&format!("seg_{k:04}_{tok:08x}_"));
    }
    let mut seam_chunks = Vec::new();
    crate::chunk_payload(seam_payload.as_bytes(), &mut seam_chunks);
    assert!(
        seam_chunks.len() >= 2,
        "expected multi-chunk payload for seam test"
    );
    let left_tail = &seam_chunks[0][seam_chunks[0].len() - 8..];
    let right_head = &seam_chunks[1][..8];
    let mut seam_needle_bytes = Vec::with_capacity(16);
    seam_needle_bytes.extend_from_slice(left_tail);
    seam_needle_bytes.extend_from_slice(right_head);
    let seam_needle = String::from_utf8(seam_needle_bytes).unwrap();
    // Confirm the seam needle is NOT inside any individual chunk, ONLY across the chunk seam!
    assert!(
        seam_chunks
            .iter()
            .all(|c| memchr::memmem::find(c, seam_needle.as_bytes()).is_none()),
        "seam_needle must strictly cross the chunk boundary"
    );

    // Build shared chunk pool so MB 0, MB 1, and MB 2 reference overlapping `.ctpk` frames!
    let shared_hit_chunk = format!(
        "shared_external_payload_with_PASS19_RARE_TOKEN_{}",
        "repeatable_context_json_segment_".repeat(40)
    );
    let shared_miss_chunks: Vec<String> = (0..12)
        .map(|k| {
            format!(
                "shared_miss_payload_{k:02}_{}",
                "other_observability_json_segment_".repeat(40)
            )
        })
        .collect();

    let ids: Vec<i64> = (0..n_rows as i64).collect();
    let mut inputs: Vec<String> = Vec::with_capacity(n_rows);
    for r in 0..n_rows {
        if r == 5 {
            // Inline match in MB 0 (<= 256 B)
            inputs.push("inline_PASS19_RARE_TOKEN_mb0".to_owned());
        } else if r == 20 || r == mb_size + 20 || r == 2 * mb_size + 20 {
            // Same `.ctpk` chunk/frame referenced by MB 0, MB 1, and MB 2!
            inputs.push(shared_hit_chunk.clone());
        } else if r == mb_size + 10 {
            // Multi-chunk seam match in MB 1!
            inputs.push(seam_payload.clone());
        } else {
            // Shared miss chunks spread across all 3 MBs -> overlapping frames across MBs!
            inputs.push(shared_miss_chunks[r % shared_miss_chunks.len()].clone());
        }
    }

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n_rows,
    )
    .unwrap();

    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.row_group_size = n_rows;
    opts.mini_block_size = mb_size;
    opts.pack_id = Some(pack_id);
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    // Open local reference reader.
    let mut local_resolver = InMemoryPackResolver::new();
    local_resolver
        .insert_bytes(pack_id, pack_bytes.clone())
        .unwrap();
    let local_reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes.clone())),
        Some(Arc::new(local_resolver)),
    )
    .unwrap();
    assert_eq!(local_reader.meta().rg_blocks(0, 0).len(), 3);

    for &read_threads in &[1usize, 4usize] {
        // Build fresh remote reader + recording pack reader (small tail hint so data frames are
        // fetched through `read_ranges` and recorded).
        let pack_rec = Arc::new(PackCallRecorder::new(pack_bytes.clone(), true));
        let pack_reader =
            Arc::new(ChunkPackReader::open_with_tail_hint(pack_rec.clone(), Some(256)).unwrap());
        let mut remote_resolver = InMemoryPackResolver::new();
        remote_resolver.insert(pack_id, pack_reader);

        let statam_s3 = Arc::new(
            SimulatedS3Reader::from_bytes(file_bytes.clone(), SimulatedS3Config::default())
                .with_remote_hint(true),
        );
        let remote_reader = CetraReader::open(statam_s3, Some(Arc::new(remote_resolver))).unwrap();

        // A. Shared-frame rare token across all 3 MBs + projected `input` (exercises chunk retention!):
        let req_rare = ScanRequest {
            projection: Some(vec![0, 1]),
            substrings: vec![vec![SubstringQuery::like("input", "PASS19_RARE_TOKEN")]],
            read_threads,
            ..ScanRequest::default()
        };
        let expected_rare = local_reader.scan(&req_rare).unwrap();
        pack_rec.take_calls();
        let actual_rare = remote_reader.scan(&req_rare).unwrap();
        let assert_batches_eq = |a: &[DecodedBatch], b: &[DecodedBatch]| {
            let ma = concat_scanned_batches(&schema, a);
            let mb = concat_scanned_batches(&schema, b);
            assert_eq!(ma.num_rows(), mb.num_rows());
            for c in 0..schema.len() {
                let ca = ma.column(c).unwrap().materialize().unwrap();
                let cb = mb.column(c).unwrap().materialize().unwrap();
                assert_eq!(ca, cb, "column {c} mismatch between remote and local");
            }
        };
        assert_batches_eq(&expected_rare, &actual_rare);
        assert_eq!(
            actual_rare
                .iter()
                .map(DecodedBatch::num_rows)
                .sum::<usize>(),
            4,
            "expected 1 inline + 3 shared-chunk matches across 3 MBs"
        );

        let rare_calls = pack_rec.take_calls();
        // Exclude one-time trailer metadata reads (trigram section + edge table when not inline)
        // under the tiny 256 B test tail hint, leaving ONLY data-frame waves.
        let ps = *remote_reader.resolve_pack(pack_id).unwrap().postscript();
        let posting_off = ps.trigram_off - u64::from(ps.posting_len);
        let is_posting_wave = |ranges: &[Range<u64>]| {
            !ranges.is_empty()
                && ranges
                    .iter()
                    .all(|r| r.start >= posting_off && r.end <= ps.trigram_off)
        };
        let posting_waves = rare_calls
            .iter()
            .filter(|ranges| is_posting_wave(ranges))
            .count();
        assert!(
            posting_waves <= 1,
            "expected at most 1 PB02 posting bucket wave (threads={read_threads}); got {posting_waves}"
        );
        let frame_waves: Vec<&Vec<Range<u64>>> = rare_calls
            .iter()
            .filter(|ranges| {
                !is_posting_wave(ranges)
                    && !(ranges.len() == 1
                        && (ranges[0].start == ps.trigram_off
                            || (ps.edge_table_len > 0 && ranges[0].start == ps.edge_table_off)))
            })
            .collect();
        assert_eq!(
            frame_waves.len(),
            1,
            "3 surviving MBs + Phase-2 retained projection must issue exactly 1 `.ctpk` frame wave (threads={read_threads}); got {frame_waves:?}"
        );
        let mut seen_ranges = HashSet::new();
        for r in frame_waves[0] {
            assert!(
                seen_ranges.insert((r.start, r.end)),
                "duplicate frame range fetched across MBs: {r:?}"
            );
        }

        // B. Multi-chunk seam match parity across 3 MBs!
        let req_seam = ScanRequest {
            projection: Some(vec![0, 1]),
            substrings: vec![vec![SubstringQuery::like("input", seam_needle.as_str())]],
            read_threads,
            ..ScanRequest::default()
        };
        let expected_seam = local_reader.scan(&req_seam).unwrap();
        let actual_seam = remote_reader.scan(&req_seam).unwrap();
        assert_batches_eq(&expected_seam, &actual_seam);
        assert_eq!(
            actual_seam
                .iter()
                .map(DecodedBatch::num_rows)
                .sum::<usize>(),
            1,
            "expected exact 1 multi-chunk seam match in MB 1"
        );
    }
}

#[test]
fn pass20_remote_bounded_block_coalescing_and_single_wave_1536kib() {
    use std::ops::Range;
    use std::sync::Mutex;

    use super::plan::fetch_coalesced_blocks;

    struct RecordingRangeReader {
        data: Bytes,
        remote: bool,
        calls: Mutex<Vec<Vec<Range<u64>>>>,
    }
    impl RecordingRangeReader {
        fn new(len: usize, remote: bool) -> Self {
            let data: Vec<u8> = (0..len).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
            Self {
                data: Bytes::from(data),
                remote,
                calls: Mutex::new(Vec::new()),
            }
        }
        fn take_calls(&self) -> Vec<Vec<Range<u64>>> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }
    impl RangeReader for RecordingRangeReader {
        fn file_len(&self) -> u64 {
            self.data.len() as u64
        }
        fn is_remote(&self) -> bool {
            self.remote
        }
        fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
            self.calls.lock().unwrap().push(vec![range.clone()]);
            Ok(self.data.slice(range.start as usize..range.end as usize))
        }
        fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
            self.calls.lock().unwrap().push(ranges.to_vec());
            Ok(ranges
                .iter()
                .map(|r| self.data.slice(r.start as usize..r.end as usize))
                .collect())
        }
    }

    let k = 1024u64;
    let mib = 1024 * k;
    let rem = RecordingRangeReader::new((6 * mib) as usize, true);
    let loc = RecordingRangeReader::new((6 * mib) as usize, false);

    // 1. Remote bounded 192 KiB coalescing: 100 KiB gap with useful=110 KiB >= wasted=100 KiB merges!
    let r_a = (0, 60 * k);
    let r_b = (160 * k, 210 * k);
    let got_rem = fetch_coalesced_blocks(&rem, &[r_a, r_b], None).unwrap();
    assert_eq!(got_rem[&r_a].as_ref(), &rem.data[0..(60 * k) as usize]);
    assert_eq!(
        got_rem[&r_b].as_ref(),
        &rem.data[(160 * k) as usize..(210 * k) as usize]
    );
    assert_eq!(rem.take_calls(), vec![vec![0..(210 * k)]]);

    // 1b. W3_spans map_key_lookup shape (150 KiB gap) and exact 192 KiB gap merge on remote
    //     when new_wasted <= new_useful!
    let r_150a = (0, 100 * k);
    let r_150b = (250 * k, 310 * k); // gap = 150 KiB, useful = 160 KiB >= 150 KiB
    let got_150 = fetch_coalesced_blocks(&rem, &[r_150a, r_150b], None).unwrap();
    assert_eq!(got_150[&r_150a].as_ref(), &rem.data[0..(100 * k) as usize]);
    assert_eq!(
        got_150[&r_150b].as_ref(),
        &rem.data[(250 * k) as usize..(310 * k) as usize]
    );
    assert_eq!(rem.take_calls(), vec![vec![0..(310 * k)]]);

    let r_192a = (0, 100 * k);
    let r_192b = (292 * k, 384 * k); // gap = 192 KiB, useful = 192 KiB == wasted = 192 KiB
    let got_192 = fetch_coalesced_blocks(&rem, &[r_192a, r_192b], None).unwrap();
    assert_eq!(got_192[&r_192a].as_ref(), &rem.data[0..(100 * k) as usize]);
    assert_eq!(
        got_192[&r_192b].as_ref(),
        &rem.data[(292 * k) as usize..(384 * k) as usize]
    );
    assert_eq!(rem.take_calls(), vec![vec![0..(384 * k)]]);

    // 2. Same 100 KiB / 150 KiB gaps on non-remote (!is_remote()) stay split at 64 KiB cap!
    let got_loc = fetch_coalesced_blocks(&loc, &[r_a, r_b], None).unwrap();
    assert_eq!(got_loc[&r_a].as_ref(), &loc.data[0..(60 * k) as usize]);
    assert_eq!(
        got_loc[&r_b].as_ref(),
        &loc.data[(160 * k) as usize..(210 * k) as usize]
    );
    assert_eq!(
        loc.take_calls(),
        vec![vec![0..(60 * k), (160 * k)..(210 * k)]]
    );
    let _ = fetch_coalesced_blocks(&loc, &[r_150a, r_150b], None).unwrap();
    assert_eq!(
        loc.take_calls(),
        vec![vec![0..(100 * k), (250 * k)..(310 * k)]]
    );

    // Non-remote still coalesces exact 64 KiB gap.
    let _ = fetch_coalesced_blocks(&loc, &[(0, 60 * k), (124 * k, 184 * k)], None).unwrap();
    assert_eq!(loc.take_calls(), vec![vec![0..(184 * k)]]);

    // 3. Remote gap > 192 KiB (192 KiB + 1) never merges even with large useful bytes.
    let _ =
        fetch_coalesced_blocks(&rem, &[(0, 512 * k), (704 * k + 1, 1216 * k + 1)], None).unwrap();
    assert_eq!(
        rem.take_calls(),
        vec![vec![0..(512 * k), (704 * k + 1)..(1216 * k + 1)]]
    );

    // 3b. Remote 150 KiB gap with small useful bytes (new_wasted 150 KiB > new_useful 100 KiB) MUST NOT merge!
    let _ = fetch_coalesced_blocks(&rem, &[(0, 50 * k), (200 * k, 250 * k)], None).unwrap();
    assert_eq!(
        rem.take_calls(),
        vec![vec![0..(50 * k), (200 * k)..(250 * k)]]
    );

    // 4. WD_narrow_3col amplification guard: 10 KiB + 90 KiB gap + 10 KiB (wasted 90 > useful 20) MUST NOT merge!
    let _ = fetch_coalesced_blocks(&rem, &[(0, 10 * k), (100 * k, 110 * k)], None).unwrap();
    assert_eq!(
        rem.take_calls(),
        vec![vec![0..(10 * k), (100 * k)..(110 * k)]]
    );

    // Cumulative waste guard: 10 KiB + 60 KiB gap (<= 64 KiB, merges -> useful 20, wasted 60)
    // followed by 80 KiB gap + 80 KiB useful -> new_useful 100 < new_wasted 140 -> MUST NOT merge!
    let _ = fetch_coalesced_blocks(
        &rem,
        &[(0, 10 * k), (70 * k, 80 * k), (160 * k, 240 * k)],
        None,
    )
    .unwrap();
    assert_eq!(
        rem.take_calls(),
        vec![vec![0..(80 * k), (160 * k)..(240 * k)]]
    );

    // 5. Overlap-safe useful-bytes guard:
    //    [0..50 KiB) + [20..65 KiB) has true union useful = 65 KiB (naive sum = 95 KiB!).
    //    Followed by [160..180 KiB) (gap = 95 KiB, added = 20 KiB):
    //    true new_useful = 85 KiB < new_wasted = 95 KiB -> MUST NOT merge!
    let _ = fetch_coalesced_blocks(
        &rem,
        &[(0, 50 * k), (20 * k, 65 * k), (160 * k, 180 * k)],
        None,
    )
    .unwrap();
    assert_eq!(
        rem.take_calls(),
        vec![vec![0..(65 * k), (160 * k)..(180 * k)]]
    );

    //    With [20..70 KiB) instead (true union = 70 KiB), [160..180 KiB) has gap = 90 KiB,
    //    true new_useful = 90 KiB == new_wasted = 90 KiB -> exact boundary MERGES!
    let _ = fetch_coalesced_blocks(
        &rem,
        &[(0, 50 * k), (20 * k, 70 * k), (160 * k, 180 * k)],
        None,
    )
    .unwrap();
    assert_eq!(rem.take_calls(), vec![vec![0..(180 * k)]]);

    // 6. Unconditional tail-boundary guard: even a tiny 20 KiB gap MUST NOT merge across retained_tail_start!
    let ts = 500 * k;
    let _ = fetch_coalesced_blocks(
        &rem,
        &[(ts - 40 * k, ts - 10 * k), (ts + 10 * k, ts + 40 * k)],
        Some(ts),
    )
    .unwrap();
    assert_eq!(
        rem.take_calls(),
        vec![vec![
            (ts - 40 * k)..(ts - 10 * k),
            (ts + 10 * k)..(ts + 40 * k)
        ]]
    );

    // 7. Empty-range guard: empty range at 100 KiB gap has added_useful == 0 -> MUST NOT extend span!
    let got_empty =
        fetch_coalesced_blocks(&rem, &[(0, 200 * k), (300 * k, 300 * k)], None).unwrap();
    assert!(got_empty[&(300 * k, 300 * k)].is_empty());
    assert_eq!(
        rem.take_calls(),
        vec![vec![0..(200 * k), (300 * k)..(300 * k)]]
    );

    // 8. Span-cap & containment: > 4 MiB single block absorbs contained subrange without duplicating,
    //    but refuses to extend past 4 MiB for a trailing range.
    let got_big = fetch_coalesced_blocks(
        &rem,
        &[
            (0, 5 * mib),
            (mib, 2 * mib),
            (5 * mib + k, 5 * mib + 10 * k),
        ],
        None,
    )
    .unwrap();
    assert_eq!(got_big[&(mib, 2 * mib)].len(), mib as usize);
    assert_eq!(
        rem.take_calls(),
        vec![vec![0..(5 * mib), (5 * mib + k)..(5 * mib + 10 * k)]]
    );

    // 9. Item 2 + CetraReader::open retained_tail_start wiring:
    //    ~1.25 MiB Phase-2 binary column (between old 1 MiB and new 1.5 MiB cap) folds into 1 wave
    //    on remote reader and stays 2 waves on non-remote reader!
    assert_eq!(REMOTE_SINGLE_WAVE_P2_MAX_BYTES, 1536 * 1024);
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("payload_bin", PhysicalType::Binary, false),
    ])
    .unwrap();
    let n = 40_000usize;
    let mut rng = 0x2026_1127_cafe_f00du64;
    let mut blobs = Vec::with_capacity(n);
    for i in 0..n {
        let mut b = [0u8; 32];
        for w8 in b.as_chunks_mut::<8>().0 {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407 ^ (i as u64));
            *w8 = rng.to_le_bytes();
        }
        blobs.push(b);
    }
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Int64((0..n as i64).map(|x| x % 200).collect()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_from_slices(blobs.iter().map(|b| b.as_slice())).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = n;
    opts.mini_block_size = n;
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let no_cache_cfg = SimulatedS3Config {
        cache_capacity_blocks: 0,
        ..SimulatedS3Config::default()
    };
    let s3_loc = Arc::new(
        SimulatedS3Reader::from_bytes(file_bytes.clone(), no_cache_cfg).with_remote_hint(false),
    );
    let s3_rem =
        Arc::new(SimulatedS3Reader::from_bytes(file_bytes, no_cache_cfg).with_remote_hint(true));
    let r_loc = CetraReader::open(s3_loc.clone(), None).unwrap();
    let r_rem = CetraReader::open(s3_rem.clone(), None).unwrap();
    assert!(r_loc.retained_tail_start.is_none());
    assert!(r_rem.retained_tail_start.is_some());
    let r_meta_only =
        CetraReader::open_with_meta(s3_rem.clone(), r_rem.meta().clone(), None).unwrap();
    assert!(r_meta_only.retained_tail_start.is_none());

    let p2_stored: u64 = r_rem
        .meta()
        .rg_blocks(1, 0)
        .iter()
        .map(|b| u64::from(b.stored_len))
        .sum();
    assert!(
        p2_stored > 1024 * 1024 && p2_stored < REMOTE_SINGLE_WAVE_P2_MAX_BYTES,
        "expected 1 MiB < p2_stored ({p2_stored}) < 1.5 MiB"
    );

    let req = ScanRequest {
        projection: Some(vec![1]),
        predicates: vec![Predicate::new("id", ZonePred::Eq(ZoneValue::I64(7)))],
        ..ScanRequest::default()
    };
    s3_loc.reset_counters();
    let out_loc = r_loc.scan(&req).unwrap();
    s3_rem.reset_counters();
    let out_rem = r_rem.scan(&req).unwrap();
    assert_eq!(
        out_loc.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        200
    );
    assert_eq!(
        out_rem.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        200
    );
    assert_eq!(s3_loc.counters().waves, 2);
    assert_eq!(
        s3_rem.counters().waves,
        1,
        "1.25 MiB Phase-2 candidate must fold into 1 wave under 1.5 MiB remote budget"
    );
}

#[test]
fn pass22_resolved_chunks_dense_and_sparse_and_parallel_reconstruct() {
    use super::payload::{
        ResolvedChunks, reconstruct_payload_column_from_flat, reconstruct_payload_column_selected,
        reconstruct_payload_column_take_from_flat, reconstruct_payload_column_take_selected,
    };
    use crate::payload::{PayloadRefRow, encode_payload_refs};
    use crate::writer::L0_LOCAL_PACK_IDX;

    // 1. Empty ResolvedChunks.
    let empty = ResolvedChunks::empty();
    assert_eq!(empty.total_bytes(), 0);
    assert!(empty.get(0, 0).is_none());
    assert!(empty.get(L0_LOCAL_PACK_IDX, 0).is_none());

    // 2. Dense pack (min_cid = 10), underflow guard (cid < min_cid), merged duplicate pack_idx,
    //    and sparse pack with cid == u32::MAX (span overflow guard!).
    let mut rc = ResolvedChunks::from_pack_entries(vec![
        (
            0,
            vec![
                (10, Bytes::from_static(b"p0-c10")),
                (12, Bytes::from_static(b"p0-c12")),
            ],
        ),
        (
            0,
            vec![
                (11, Bytes::from_static(b"p0-c11")),
                (12, Bytes::from_static(b"p0-c12-dup")),
            ],
        ),
        (
            1,
            vec![
                (0, Bytes::from_static(b"p1-c0")),
                (u32::MAX, Bytes::from_static(b"p1-cmax")),
            ],
        ),
        (
            2,
            vec![
                (u32::MAX - 2, Bytes::from_static(b"p2-near-max")),
                (u32::MAX, Bytes::from_static(b"p2-max")),
            ],
        ),
        (3, vec![(5, Bytes::from_static(b"p3-c5"))]),
        (4, vec![(7, Bytes::from_static(b"p4-c7"))]),
        (5, vec![(9, Bytes::from_static(b"p5-c9"))]),
    ]);
    assert!(rc.get(0, 9).is_none()); // cid < min_cid underflow guard
    assert_eq!(rc.get(0, 10), Some(&Bytes::from_static(b"p0-c10")));
    assert_eq!(rc.get(0, 11), Some(&Bytes::from_static(b"p0-c11")));
    assert!(rc.get(0, 12).is_some());
    assert!(rc.get(0, 13).is_none());
    assert_eq!(rc.get(1, 0), Some(&Bytes::from_static(b"p1-c0")));
    assert_eq!(rc.get(1, u32::MAX), Some(&Bytes::from_static(b"p1-cmax")));
    assert!(rc.get(1, 1).is_none());
    assert_eq!(
        rc.get(2, u32::MAX - 2),
        Some(&Bytes::from_static(b"p2-near-max"))
    );
    assert_eq!(rc.get(2, u32::MAX), Some(&Bytes::from_static(b"p2-max")));
    assert!(rc.get(2, 0).is_none());
    assert_eq!(rc.get(5, 9), Some(&Bytes::from_static(b"p5-c9"))); // >4 packs binary-search path
    assert!(rc.get(6, 0).is_none());

    // 3. Dedicated set_l0 / clear_l0 isolation without mutating external packs.
    let ext_total = rc.total_bytes();
    assert!(rc.get(L0_LOCAL_PACK_IDX, 0).is_none());
    rc.set_l0(vec![(0, Bytes::from_static(b"rg0-l0-chunk"))]);
    assert_eq!(
        rc.get(L0_LOCAL_PACK_IDX, 0),
        Some(&Bytes::from_static(b"rg0-l0-chunk"))
    );
    assert_eq!(rc.total_bytes(), ext_total + b"rg0-l0-chunk".len());
    rc.set_l0(vec![(0, Bytes::from_static(b"rg1-l0"))]);
    assert_eq!(
        rc.get(L0_LOCAL_PACK_IDX, 0),
        Some(&Bytes::from_static(b"rg1-l0"))
    );
    assert_eq!(rc.total_bytes(), ext_total + b"rg1-l0".len());
    rc.clear_l0();
    assert!(rc.get(L0_LOCAL_PACK_IDX, 0).is_none());
    assert_eq!(rc.total_bytes(), ext_total);
    assert_eq!(rc.get(0, 10), Some(&Bytes::from_static(b"p0-c10")));

    // 4. Parallel split_at_mut reconstruction (>= 1 MiB, >= 4 active rows, mixed Null + Inline +
    //    multi-chunk Chunks) for Utf8 and Binary, Flat & Selected & direct Take (1T == 8T).
    let chunk_a = Bytes::from(vec![b'a'; 128 * 1024]);
    let chunk_b = Bytes::from(vec![b'b'; 128 * 1024]);
    let chunk_c = Bytes::from(vec![b'c'; 64 * 1024]);
    let recon_chunks = ResolvedChunks::from_pack_entries(vec![(
        0,
        vec![(0, chunk_a), (1, chunk_b), (2, chunk_c)],
    )]);

    let mut rows = Vec::new();
    for i in 0..16usize {
        match i % 4 {
            0 => rows.push(PayloadRefRow::Null),
            1 => rows.push(PayloadRefRow::Inline(
                format!("inline-row-{i}").into_bytes(),
            )),
            2 => rows.push(PayloadRefRow::Chunks(vec![(0, 0), (0, 2)])), // 192 KiB
            _ => rows.push(PayloadRefRow::Chunks(vec![(0, 1), (0, 0), (0, 2)])), // 320 KiB
        }
    }
    // Total active bytes across 16 rows: 4 * 192 KiB + 4 * 320 KiB + inline > 2 MiB!
    let mut encoded_refs = Vec::new();
    encode_payload_refs(&rows, &mut encoded_refs).unwrap();
    let flat_refs =
        decode_payload_refs_flat(&encoded_refs, rows.len(), MAX_BATCH_DECODED_BYTES).unwrap();
    let selected_refs: Vec<(usize, PayloadRefRow)> = rows.iter().cloned().enumerate().collect();
    let all_mask = Bitmap::new_ones(rows.len());
    let partial_mask = Bitmap::from_bools(
        &(0..rows.len())
            .map(|i| i != 1 && i != 2)
            .collect::<Vec<_>>(),
    );

    for dt in [PhysicalType::Utf8, PhysicalType::Binary] {
        for mask in [&all_mask, &partial_mask] {
            let f1 = reconstruct_payload_column_from_flat(&flat_refs, mask, &recon_chunks, &dt)
                .unwrap()
                .materialize()
                .unwrap();

            let s1 = reconstruct_payload_column_selected(
                rows.len(),
                &selected_refs,
                mask,
                &recon_chunks,
                &dt,
            )
            .unwrap()
            .materialize()
            .unwrap();
            assert_eq!(f1, s1);
        }

        // Direct compact take: empty, all-null, sorted, unsorted + duplicate indices (>= 1 MiB).
        assert_eq!(
            reconstruct_payload_column_take_from_flat(&flat_refs, &[], &recon_chunks, &dt)
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            reconstruct_payload_column_take_selected(
                rows.len(),
                &selected_refs,
                &[],
                &recon_chunks,
                &dt,
            )
            .unwrap()
            .len(),
            0
        );
        let null_only = reconstruct_payload_column_take_selected(
            rows.len(),
            &selected_refs,
            &[0, 4, 8, 12],
            &recon_chunks,
            &dt,
        )
        .unwrap();
        assert!(matches!(null_only, DecodedColumn::Const { len: 4, .. }));

        let take_idxs = vec![15, 3, 2, 3, 0, 7, 11, 14, 1, 15, 6, 10];
        let tf =
            reconstruct_payload_column_take_from_flat(&flat_refs, &take_idxs, &recon_chunks, &dt)
                .unwrap()
                .materialize()
                .unwrap();
        let ts = reconstruct_payload_column_take_selected(
            rows.len(),
            &selected_refs,
            &take_idxs,
            &recon_chunks,
            &dt,
        )
        .unwrap()
        .materialize()
        .unwrap();
        assert_eq!(tf, ts);
    }

    // 5. Enforce MAX_ROW_PAYLOAD_BYTES and MAX_BATCH_DECODED_BYTES in Pass 1.
    let big_chunk = Bytes::from(vec![b'x'; 4 * 1024 * 1024]); // 4 MiB
    let limit_chunks = ResolvedChunks::from_pack_entries(vec![(0, vec![(0, big_chunk)])]);
    // 17 * 4 MiB = 68 MiB > MAX_ROW_PAYLOAD_BYTES (64 MiB).
    let over_row_refs = vec![(0usize, PayloadRefRow::Chunks(vec![(0, 0); 17]))];
    assert!(matches!(
        reconstruct_payload_column_selected(
            1,
            &over_row_refs,
            &Bitmap::new_ones(1),
            &limit_chunks,
            &PhysicalType::Binary,
        ),
        Err(FormatError::BoundsExceeded { .. })
    ));
    // 5 rows * 60 MiB = 300 MiB > MAX_BATCH_DECODED_BYTES (256 MiB), each row <= 64 MiB.
    let over_batch_refs: Vec<(usize, PayloadRefRow)> = (0..5)
        .map(|r| (r, PayloadRefRow::Chunks(vec![(0, 0); 15])))
        .collect();
    assert!(matches!(
        reconstruct_payload_column_selected(
            5,
            &over_batch_refs,
            &Bitmap::new_ones(5),
            &limit_chunks,
            &PhysicalType::Binary,
        ),
        Err(FormatError::BoundsExceeded { .. })
    ));
}

#[test]
fn pass22_fused_phase2_and_direct_take_payload_parity() {
    // Schema with Core (id, trace_id, model), shredded MapUtf8 (attrs_shred),
    // unshredded MapUtf8 (attrs_unshred), WideRow (tags), and ExternalPayload (input, blob).
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("trace_id", PhysicalType::fixed_bytes16(), false),
        FormatField::new("model", PhysicalType::Utf8, true),
        FormatField::new("attrs_shred", PhysicalType::map_utf8(), true),
        FormatField::new("attrs_unshred", PhysicalType::map_utf8(), true),
        FormatField::new(
            "tags",
            PhysicalType::List(Box::new(PhysicalType::Utf8)),
            true,
        ),
        FormatField::new("input", PhysicalType::Utf8, true),
        FormatField::new("blob", PhysicalType::Binary, true),
    ])
    .unwrap();

    let n = 64usize;
    let mut ids = Vec::with_capacity(n);
    let mut tids = Vec::with_capacity(n);
    let mut models = Vec::with_capacity(n);
    let mut shred_offs = vec![0u32];
    let mut shred_keys = Vec::new();
    let mut shred_vals = Vec::new();
    let mut shred_valid = Vec::new();
    let mut shred_row_valid = Vec::with_capacity(n);

    let mut unshred_offs = vec![0u32];
    let mut unshred_keys = Vec::new();
    let mut unshred_vals = Vec::new();
    let mut unshred_valid = Vec::new();

    let mut tag_offs = vec![0u32];
    let mut tag_items = Vec::new();

    let mut inputs = Vec::with_capacity(n);
    let mut input_valid = Vec::with_capacity(n);
    let mut blobs = Vec::with_capacity(n);
    let mut blob_valid = Vec::with_capacity(n);

    for i in 0..n {
        ids.push(i as i64);
        let mut tid = [0u8; 16];
        // Group rows 0..32 under group 0 (large >= 1 MiB point lookup), 32..64 unique per row.
        let group = if i < 32 { 100u64 } else { 1000 + i as u64 };
        tid[0..8].copy_from_slice(&group.to_be_bytes());
        tids.push(tid);
        models.push(if i % 2 == 0 { "gpt-4o" } else { "claude-3" });

        // Shredded map: "env" appears on 90%+ rows (promoted), plus a rare residual key on row i%7==0,
        // plus one null map row at i == 63 so residual can be needed when filtering.
        if i == 63 {
            shred_row_valid.push(false);
            shred_offs.push(shred_keys.len() as u32);
        } else {
            shred_row_valid.push(true);
            shred_keys.push("env".to_owned());
            shred_vals.push(if i % 2 == 0 { "prod" } else { "staging" }.to_owned());
            shred_valid.push(true);
            if i % 7 == 0 {
                shred_keys.push(format!("rare_{i}"));
                shred_vals.push(format!("val_{i}"));
                shred_valid.push(true);
            }
            shred_offs.push(shred_keys.len() as u32);
        }

        // Unshredded map: unique key per row (never exceeds shredding frequency threshold).
        unshred_keys.push(format!("u_key_{i:03}"));
        unshred_vals.push(format!("u_val_{i:03}"));
        unshred_valid.push(true);
        unshred_offs.push(unshred_keys.len() as u32);

        tag_items.push(format!("t-{}", i % 5));
        tag_offs.push(tag_items.len() as u32);

        // Make rows 0..24 carry ~64 KiB each (~1.5 MiB total for group 100 -> triggers parallel
        // Stage-2 split_at_mut!), row 32 carry a unique needle, rows 60..64 be null payloads.
        if i >= 60 {
            inputs.push(String::new());
            input_valid.push(false);
            blobs.push(Vec::new());
            blob_valid.push(false);
        } else {
            let needle_tag = if i == 5 || i == 32 {
                "UNIQUE_PASS22_NEEDLE"
            } else {
                "regular_payload"
            };
            let body_len = if i < 24 { 64 * 1024 } else { 4096 };
            let mut s = format!("row={i:03}|{needle_tag}|");
            while s.len() < body_len {
                s.push_str("0123456789abcdef_");
            }
            s.truncate(body_len);
            inputs.push(s);
            input_valid.push(true);

            let mut b = vec![(i as u8).wrapping_mul(13); if i < 24 { 48 * 1024 } else { 2048 }];
            b[0..4].copy_from_slice(&(i as u32).to_le_bytes());
            blobs.push(b);
            blob_valid.push(true);
        }
    }

    let make_map = |offs: Vec<u32>,
                    keys: Vec<String>,
                    vals: Vec<String>,
                    v_valid: Vec<bool>,
                    row_nulls: Option<Bitmap>| {
        let map = MapUtf8Buffer::try_new(
            offs,
            RawUtf8Buffer::try_from_slices(keys.iter().map(String::as_str)).unwrap(),
            RawUtf8Buffer::try_from_slices(vals.iter().map(String::as_str)).unwrap(),
            Some(Bitmap::from_bools(&v_valid)),
        )
        .unwrap();
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::MapUtf8(Box::new(map)), row_nulls).unwrap(),
        )
    };

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, tids.clone().into_flattened()).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(models).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            make_map(
                shred_offs,
                shred_keys,
                shred_vals,
                shred_valid,
                Some(Bitmap::from_bools(&shred_row_valid)),
            ),
            make_map(
                unshred_offs,
                unshred_keys,
                unshred_vals,
                unshred_valid,
                None,
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(DecodedList {
                        item_type: PhysicalType::Utf8,
                        offsets: tag_offs,
                        values: Box::new(DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Utf8(
                                    Utf8Buffer::try_from_slices(
                                        tag_items.iter().map(String::as_str),
                                    )
                                    .unwrap(),
                                ),
                                None,
                            )
                            .unwrap(),
                        )),
                    })),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                    ),
                    Some(Bitmap::from_bools(&input_valid)),
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_from_slices(blobs.iter().map(Vec::as_slice)).unwrap(),
                    ),
                    Some(Bitmap::from_bools(&blob_valid)),
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    // A. L1Compact file with `.ctpk` pack (1 RG, 1 MB so fused single-MB Phase 2 runs!).
    let pack_id = [0xD2u8; 16];
    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut l1_opts = WriteOptions::new(WriteProfile::L1Compact);
    l1_opts.row_group_size = n;
    l1_opts.mini_block_size = n;
    l1_opts.payload_cols = vec!["input".to_owned(), "blob".to_owned()];
    l1_opts.bloom_cols = vec!["trace_id".to_owned()];
    l1_opts.pack_id = Some(pack_id);
    let mut l1_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut l1_bytes),
            Arc::clone(&schema),
            l1_opts,
            Some(&mut pb),
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert_bytes(pack_id, pack_bytes).unwrap();
    let r_l1 = CetraReader::open(
        Arc::new(SliceReader::new(l1_bytes)),
        Some(Arc::new(resolver)),
    )
    .unwrap();
    assert!(
        r_l1.meta()
            .schema_meta
            .shredded_maps
            .iter()
            .any(|s| s.logical_col_idx == 3),
        "attrs_shred must be shredded"
    );
    assert!(
        !r_l1
            .meta()
            .schema_meta
            .shredded_maps
            .iter()
            .any(|s| s.logical_col_idx == 4),
        "attrs_unshred must be unshredded"
    );

    let assert_scan_parity = |reader: &CetraReader, req: &ScanRequest, label: &str| {
        let mut r1 = req.clone();
        r1.read_threads = 1;
        let mut r8 = req.clone();
        r8.read_threads = 8;
        let b1 = reader.scan(&r1).unwrap();
        let b8 = reader.scan(&r8).unwrap();
        let proj_schema = match &req.projection {
            Some(p) => Arc::new(schema.project(p).unwrap()),
            None => Arc::clone(&schema),
        };
        let c1 = concat_scanned_batches(&proj_schema, &b1);
        let c8 = concat_scanned_batches(&proj_schema, &b8);
        assert_eq!(c1.num_rows(), c8.num_rows(), "{label}");
        for col_idx in 0..proj_schema.len() {
            assert_eq!(
                c1.column(col_idx).unwrap().materialize().unwrap(),
                c8.column(col_idx).unwrap().materialize().unwrap(),
                "{label} col {col_idx}"
            );
        }
        c1.num_rows()
    };

    // 1. >= 1 MiB multi-row Point lookup (Core + shredded + unshredded + WideRow + ExternalPayload).
    let rows_group = assert_scan_parity(
        &r_l1,
        &ScanRequest {
            id_lookups: vec![IdLookup::eq("trace_id", tids[0])],
            coalesce_mode: CoalesceMode::Point,
            ..ScanRequest::default()
        },
        "l1_point_1mib",
    );
    assert_eq!(rows_group, 32);

    // 2. Sparse 1-row Point lookup.
    let rows_one = assert_scan_parity(
        &r_l1,
        &ScanRequest {
            id_lookups: vec![IdLookup::eq("trace_id", tids[32])],
            coalesce_mode: CoalesceMode::Point,
            ..ScanRequest::default()
        },
        "l1_point_1row",
    );
    assert_eq!(rows_one, 1);

    // 3. 100%-hit pre_resolved (substring search on `input`, projecting only `input` + metadata).
    let rows_pre_full = assert_scan_parity(
        &r_l1,
        &ScanRequest {
            projection: Some(vec![0, 3, 4, 6]),
            substrings: vec![vec![SubstringQuery::like("input", "UNIQUE_PASS22_NEEDLE")]],
            ..ScanRequest::default()
        },
        "l1_preresolved_100pct",
    );
    assert_eq!(rows_pre_full, 2);

    // 4. Partial-hit pre_resolved (substring search retains `input` chunks, while `blob` still fetches).
    let rows_pre_partial = assert_scan_parity(
        &r_l1,
        &ScanRequest {
            projection: Some(vec![0, 3, 4, 6, 7]),
            substrings: vec![vec![SubstringQuery::like("input", "UNIQUE_PASS22_NEEDLE")]],
            ..ScanRequest::default()
        },
        "l1_preresolved_partial",
    );
    assert_eq!(rows_pre_partial, 2);

    // 5. Duplicate proj_indices + shredded MapUtf8 cached in decoded_p1 (via map_key predicate on
    //    nullable shredded map with residual).
    let rows_dup_p1 = assert_scan_parity(
        &r_l1,
        &ScanRequest {
            projection: Some(vec![0, 3, 6, 3, 6, 4, 4, 7]),
            predicates: vec![Predicate::map_key(
                "attrs_shred",
                "env",
                ZonePred::Eq(ZoneValue::Bytes(b"prod".to_vec())),
            )],
            ..ScanRequest::default()
        },
        "l1_dup_proj_and_p1_shredded_map",
    );
    assert_eq!(rows_dup_p1, 32);

    // 6. Direct take_rows parity on L1Compact: empty, all-null, sparse, multi-row (>= 1 MiB).
    for (label, idxs) in [
        ("empty", vec![]),
        ("oob_only", vec![999u64]),
        ("all_null", vec![60u64, 61, 62, 63]),
        ("sparse_1", vec![32u64]),
        ("large_1mib", (0u64..28).collect::<Vec<_>>()),
    ] {
        let t1 = r_l1.take_rows(&idxs, None, 1).unwrap();
        let t8 = r_l1.take_rows(&idxs, None, 8).unwrap();
        let c1 = concat_scanned_batches(&schema, &t1);
        let c8 = concat_scanned_batches(&schema, &t8);
        assert_eq!(c1.num_rows(), c8.num_rows(), "l1 take {label}");
        for col_idx in 0..schema.len() {
            assert_eq!(
                c1.column(col_idx).unwrap().materialize().unwrap(),
                c8.column(col_idx).unwrap().materialize().unwrap(),
                "l1 take {label} col {col_idx}"
            );
        }
    }

    // B. Multi-RG L0Fast file with distinct per-RG L0 local payloads (verifying set_l0/clear_l0
    //    isolation in take_rows and L0Chunks in fused Phase 2).
    let mut l0_opts = WriteOptions::new(WriteProfile::L0Fast);
    l0_opts.row_group_size = 16; // 4 RGs of 16 rows each, each with its own L0 payload region!
    l0_opts.mini_block_size = 16;
    l0_opts.payload_cols = vec!["input".to_owned(), "blob".to_owned()];
    let mut l0_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut l0_bytes),
            Arc::clone(&schema),
            l0_opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let r_l0 = CetraReader::open(Arc::new(SliceReader::new(l0_bytes)), None).unwrap();
    assert_eq!(r_l0.meta().rg_dir.len(), 4);

    // Cross-RG take_rows hitting all 4 RGs (each RG has chunk_id 0 with DIFFERENT bytes!).
    let cross_rg_idxs = vec![0u64, 5, 16, 20, 32, 40, 48, 60, 63];
    let l0_t1 = r_l0.take_rows(&cross_rg_idxs, None, 1).unwrap();
    let l0_t8 = r_l0.take_rows(&cross_rg_idxs, None, 8).unwrap();
    let l0_c1 = concat_scanned_batches(&schema, &l0_t1);
    let l0_c8 = concat_scanned_batches(&schema, &l0_t8);
    assert_eq!(l0_c1.num_rows(), cross_rg_idxs.len());
    for col_idx in 0..schema.len() {
        let m1 = l0_c1.column(col_idx).unwrap().materialize().unwrap();
        let m8 = l0_c8.column(col_idx).unwrap().materialize().unwrap();
        assert_eq!(m1, m8, "l0 cross-rg take col {col_idx}");
    }
    // Verify each taken row matches the original input string (no stale RG-0 L0 bleed!).
    let got_inputs = l0_c8.column(6).unwrap().materialize().unwrap();
    for (out_pos, &orig_row) in cross_rg_idxs.iter().enumerate() {
        let r = orig_row as usize;
        if r >= 60 {
            assert!(got_inputs.is_null(out_pos));
        } else {
            assert_eq!(
                got_inputs.get_scalar(out_pos).unwrap(),
                ScalarValue::Utf8(inputs[r].clone())
            );
        }
    }

    // Fused Phase 2 on L0 local payloads (1T == 8T).
    let l0_scan_rows = assert_scan_parity(
        &r_l0,
        &ScanRequest {
            predicates: vec![Predicate::new(
                "id",
                ZonePred::Between(ZoneValue::I64(0), ZoneValue::I64(15)),
            )],
            ..ScanRequest::default()
        },
        "l0_fused_phase2",
    );
    assert_eq!(l0_scan_rows, 16);
}

#[test]
fn pass23_hash_free_wave_plan_parity_and_multiwave_fallback() {
    // 1. Build an L1Compact file with:
    //    - `id` (I64), `tag` (Utf8), `attrs_shred` (shredded MapUtf8),
    //    - 4 ExternalPayload columns: `p_big` (>= 1 MiB across 32 rows), `p_small1`, `p_small2`, `p_inline_mix`
    //      (exercising SingleWave fast path, `col_decoded` inline+chunk tracking, LPT Stage 1,
    //       and smart parallel Stage B for both `< threads` large-col sharding and `>= 4` small Stage B).
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("tag", PhysicalType::Utf8, false),
        FormatField::new("attrs_shred", PhysicalType::map_utf8(), true),
        FormatField::new("p_big", PhysicalType::Utf8, true),
        FormatField::new("p_small1", PhysicalType::Utf8, true),
        FormatField::new("p_small2", PhysicalType::Binary, true),
        FormatField::new("p_inline_mix", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let n = 256usize;
    let non_null_rows = 240usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let tags: Vec<String> = (0..n).map(|i| format!("tag_{}", i % 4)).collect();

    let mut map_offs = vec![0u32];
    let mut map_keys = Vec::new();
    let mut map_vals = Vec::new();
    let mut attrs_nulls = Bitmap::new_ones(n);
    for i in 0..n {
        if i == non_null_rows - 1 {
            // Nullable shredded map row.
            let _ = attrs_nulls.set(i, false);
            map_offs.push(map_keys.len() as u32);
            continue;
        }
        map_keys.push("env".to_owned());
        map_vals.push(if i % 2 == 0 { "prod" } else { "dev" }.to_owned());
        if i == 0 {
            // Duplicate promoted key `"env"` forces `residual_count > 0`, ensuring Phase 1
            // decodes & caches `DecodedPhase1::Col` at `cidx = 2` so Stage B exercises
            // `decoded_p1.remove(&cidx)` -> `cached_p1: Some(_)` -> `materialize_cached_p1_col`.
            map_keys.push("env".to_owned());
            map_vals.push("prod".to_owned());
        }
        map_keys.push("svc".to_owned());
        map_vals.push(format!("svc_{}", i % 5));
        map_keys.push(format!("rare_{i}"));
        map_vals.push(format!("rval_{i}"));
        map_offs.push(map_keys.len() as u32);
    }
    let attrs_col = DecodedFlatColumn::try_new(
        DecodedFlat::MapUtf8(Box::new(
            MapUtf8Buffer::try_new(
                map_offs,
                RawUtf8Buffer::try_from_slices(map_keys.iter().map(String::as_str)).unwrap(),
                RawUtf8Buffer::try_from_slices(map_vals.iter().map(String::as_str)).unwrap(),
                None,
            )
            .unwrap(),
        )),
        Some(attrs_nulls),
    )
    .unwrap();

    let mut p_big_vals: Vec<String> = Vec::with_capacity(n);
    let mut p_small1_vals: Vec<String> = Vec::with_capacity(n);
    let mut p_small2_vals: Vec<Vec<u8>> = Vec::with_capacity(n);
    let mut p_mix_vals: Vec<String> = Vec::with_capacity(n);
    let mut p_nulls = Bitmap::new_ones(n);
    let mut seed: u64 = 0x517cc1b727220a95;
    fn next_u64(seed: &mut u64) -> u64 {
        *seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    let make_incompressible_utf8 = |prefix: String, target_len: usize, seed: &mut u64| -> String {
        const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut s = prefix;
        s.reserve(target_len.saturating_sub(s.len()));
        while s.len() < target_len {
            let mut x = next_u64(seed);
            for _ in 0..10 {
                if s.len() >= target_len {
                    break;
                }
                s.push(ALPHA[(x & 63) as usize] as char);
                x >>= 6;
            }
        }
        s
    };
    let make_incompressible_bytes = |len: usize, seed: &mut u64| -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            out.extend_from_slice(&next_u64(seed).to_le_bytes());
        }
        out.truncate(len);
        out
    };
    for i in 0..n {
        if i >= non_null_rows {
            let _ = p_nulls.set(i, false);
            p_big_vals.push(String::new());
            p_small1_vals.push(String::new());
            p_small2_vals.push(Vec::new());
            p_mix_vals.push(String::new());
        } else {
            // ~12 KiB per row -> 128 rows = ~1.5 MiB (single-copy Stage B reconstruction, well above the 64 KiB parallel threshold).
            p_big_vals.push(format!("BIG_{i:03}_") + &"B".repeat(12 * 1024));
            // Mix ~240 B incompressible inline payloads (<= INLINE_PAYLOAD_THRESHOLD = 256 B) +
            // ~2 KiB chunked payloads so `PayloadRefs` raw_len exceeds `MIN_PARALLEL_WORK_BYTES`
            // (48 KiB) under SplitInline LZ4 while Stage B small cols exceed `64 KiB`.
            if i % 3 == 0 {
                p_small1_vals.push(make_incompressible_utf8(
                    format!("INLINE_S1_{i:03}_"),
                    240,
                    &mut seed,
                ));
            } else {
                p_small1_vals.push(format!("SMALL1_{i:03}_") + &"S".repeat(2 * 1024));
            }
            if i % 3 == 1 {
                p_small2_vals.push(make_incompressible_bytes(240, &mut seed));
            } else {
                p_small2_vals.push(vec![(i as u8).wrapping_mul(13); 2 * 1024]);
            }
            if i % 2 == 0 {
                p_mix_vals.push(make_incompressible_utf8(
                    format!("inline_row_{i:03}_"),
                    240,
                    &mut seed,
                ));
            } else {
                p_mix_vals.push(format!("CHUNK_MIX_{i:03}_") + &"M".repeat(2 * 1024));
            }
        }
    }

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(tags.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(attrs_col),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(p_big_vals.iter().map(String::as_str)).unwrap(),
                    ),
                    Some(p_nulls.clone()),
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(p_small1_vals.iter().map(String::as_str))
                            .unwrap(),
                    ),
                    Some(p_nulls.clone()),
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_from_slices(p_small2_vals.iter().map(Vec::as_slice))
                            .unwrap(),
                    ),
                    Some(p_nulls.clone()),
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(p_mix_vals.iter().map(String::as_str)).unwrap(),
                    ),
                    Some(p_nulls),
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = n;
    opts.mini_block_size = n;
    opts.payload_cols = vec![
        "p_big".to_owned(),
        "p_small1".to_owned(),
        "p_small2".to_owned(),
        "p_inline_mix".to_owned(),
    ];
    let pack_id = [0x23u8; 16];
    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    opts.pack_id = Some(pack_id);
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert_bytes(pack_id, pack_bytes).unwrap();
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes)),
        Some(Arc::new(resolver)),
    )
    .unwrap();

    // Confirm total PayloadRefs raw_len across the 4 payload cols exceeds MIN_PARALLEL_WORK_BYTES
    // so `ensure_rg_payload_refs_decoded(..., 8)` genuinely enters `parallel_map_in_order`.
    let proj_pcols = [3usize, 4, 5, 6];
    let total_l1_refs_raw: usize = proj_pcols
        .iter()
        .map(|&cidx| reader.meta().rg_blocks(cidx, 0)[0].raw_len as usize)
        .sum();
    assert!(
        total_l1_refs_raw >= MIN_PARALLEL_WORK_BYTES,
        "expected PayloadRefs raw_len ({total_l1_refs_raw}) >= MIN_PARALLEL_WORK_BYTES ({MIN_PARALLEL_WORK_BYTES})"
    );
    // Confirm `attrs_shred` was shredded and `"env"` has `residual_count > 0`.
    let env_sub = reader.find_shredded_subcol(2, "env");
    assert!(
        matches!(env_sub, Some((_, rc)) if rc > 0),
        "expected shredded `env` key with residual_count > 0, got {env_sub:?}"
    );

    let read_blk = BlockCacheReader::Slice {
        base_offset: 0,
        bytes: reader
            .reader
            .read_range(0..reader.reader.file_len())
            .unwrap(),
    };
    for &sparse in &[false, true] {
        let mut mask = if sparse {
            let mut bm = Bitmap::new_zeroed(n);
            for r in [0usize, 1, 2, 3, non_null_rows] {
                let _ = bm.set(r, true);
            }
            bm
        } else {
            Bitmap::new_ones(n)
        };
        let mut active_mbs = vec![(0usize, mask.clone(), HashMap::new())];
        reader
            .ensure_rg_payload_refs_decoded(0, &mut active_mbs, &proj_pcols, &read_blk, 8)
            .unwrap();
        let (expected_ext, expected_l0) = reader
            .collect_chunk_refs_for_mbs(0, &active_mbs, &proj_pcols, &read_blk)
            .unwrap();
        assert!(expected_l0.is_empty());

        let plan = reader
            .plan_payload_waves(0, &active_mbs, &proj_pcols, None, &read_blk)
            .unwrap();
        let PayloadWavePlan::SingleWave {
            by_pack,
            col_decoded,
        } = plan
        else {
            panic!("expected SingleWave on < 128 MiB payload set (sparse={sparse})");
        };
        let expected_by_pack: Vec<(u16, Vec<u32>)> = expected_ext
            .into_iter()
            .map(|(p, s)| (p, s.into_iter().collect()))
            .collect();
        assert_eq!(
            by_pack, expected_by_pack,
            "by_pack mismatch (sparse={sparse})"
        );
        // Verify exact col_decoded for p_inline_mix (both inline and chunked rows included!).
        let expected_mix_bytes: usize = mask
            .iter_ones()
            .filter(|&r| r < non_null_rows)
            .map(|r| p_mix_vals[r].len())
            .sum();
        assert_eq!(col_decoded[3], expected_mix_bytes);

        // Verify fallback to MultiWave when `max_fast_path_packs`, `max_bitset_ids`, or
        // `max_total_bitset_bytes` cap is exceeded!
        for (max_packs, max_ids, max_bytes) in [(0, 1024, 1024), (1024, 0, 1024), (1024, 1024, 0)] {
            let capped = reader
                .plan_payload_waves_with_caps(
                    0,
                    &active_mbs,
                    &proj_pcols,
                    None,
                    &read_blk,
                    max_packs,
                    max_ids,
                    max_bytes,
                )
                .unwrap();
            assert!(
                matches!(capped, PayloadWavePlan::MultiWave(ref w) if w.len() == 1),
                "expected MultiWave fallback for caps ({max_packs}, {max_ids}, {max_bytes})"
            );
        }

        // Empty active mask -> MultiWave(empty).
        mask = Bitmap::new_zeroed(n);
        let empty_mbs = vec![(0usize, mask, HashMap::new())];
        assert!(matches!(
            reader
                .plan_payload_waves(0, &empty_mbs, &proj_pcols, None, &read_blk)
                .unwrap(),
            PayloadWavePlan::MultiWave(ref w) if w.is_empty()
        ));
    }

    // Synthetic inline > 128 MiB multi-wave fallback and > MAX_ROW_PAYLOAD_BYTES rejection.
    {
        let chunk_sz = 32 * 1024 * 1024usize; // 32 MiB inline per row (< MAX_ROW_PAYLOAD_BYTES = 64 MiB)
        let big_inline = vec![b'a'; chunk_sz];
        let mut p1 = HashMap::new();
        // 5 rows * 32 MiB = 160 MiB > 128 MiB -> must fall back to MultiWave (2 waves: 4 rows + 1 row).
        p1.insert(
            3usize,
            DecodedPhase1::SelectedPayloadRefs(
                (0..5)
                    .map(|r| (r, PayloadRefRow::Inline(big_inline.clone())))
                    .collect(),
            ),
        );
        let active_mbs = vec![(0usize, Bitmap::new_ones(5), p1)];
        let plan = reader
            .plan_payload_waves(0, &active_mbs, &[3], None, &read_blk)
            .unwrap();
        let PayloadWavePlan::MultiWave(waves) = plan else {
            panic!("expected MultiWave when cumulative inline bytes exceed 128 MiB");
        };
        assert_eq!(waves.len(), 2);

        // Single inline row > MAX_ROW_PAYLOAD_BYTES -> BoundsExceeded on BOTH fast path and multi-wave.
        let mut p1_over = HashMap::new();
        p1_over.insert(
            3usize,
            DecodedPhase1::SelectedPayloadRefs(vec![(
                0,
                PayloadRefRow::Inline(vec![b'z'; crate::format::MAX_ROW_PAYLOAD_BYTES + 1]),
            )]),
        );
        let over_mbs = vec![(0usize, Bitmap::new_ones(1), p1_over)];
        assert!(matches!(
            reader.plan_payload_waves(0, &over_mbs, &[3], None, &read_blk),
            Err(FormatError::BoundsExceeded { .. })
        ));
        assert!(matches!(
            reader.split_payload_waves_multi(0, &over_mbs, &[3], None, &read_blk,),
            Err(FormatError::BoundsExceeded { .. })
        ));
    }

    // 2. Verify 1T vs 8T parity across all Stage 1 / Stage B combinations:
    //    (a) 1 large >= 1 MiB payload col + 1 small payload col (< threads -> preserves sharding)
    //    (b) All 7 cols (4 payload cols + shredded map, small_stage_b_bytes >> 64 KiB -> parallel Stage B)
    //    (c) Duplicate proj_indices + P1-cached shredded map via `env` (res_count > 0) AND non-shredded `rare_0`
    let assert_scan_1t_vs_8t = |r: &CetraReader, req: &ScanRequest, label: &str| {
        let mut r1 = req.clone();
        r1.read_threads = 1;
        let mut r8 = req.clone();
        r8.read_threads = 8;
        let b1 = r.scan(&r1).unwrap();
        let b8 = r.scan(&r8).unwrap();
        let ps = match &req.projection {
            Some(idxs) => Arc::new(r.meta.schema().project(idxs).unwrap()),
            None => Arc::clone(r.meta.schema()),
        };
        let c1 = concat_scanned_batches(&ps, &b1);
        let c8 = concat_scanned_batches(&ps, &b8);
        assert_eq!(c1.num_rows(), c8.num_rows(), "{label}: row count mismatch");
        for ci in 0..ps.len() {
            assert_eq!(
                c1.column(ci).unwrap().materialize().unwrap(),
                c8.column(ci).unwrap().materialize().unwrap(),
                "{label}: col {ci} mismatch"
            );
        }
    };

    assert_scan_1t_vs_8t(
        &reader,
        &ScanRequest {
            projection: Some(vec![0, 3, 6]),
            predicates: vec![Predicate::new(
                "id",
                ZonePred::Between(ZoneValue::I64(0), ZoneValue::I64(127)),
            )],
            ..ScanRequest::default()
        },
        "stage_b_large_col_sharding",
    );
    assert_scan_1t_vs_8t(
        &reader,
        &ScanRequest {
            projection: None,
            predicates: vec![Predicate::new(
                "id",
                ZonePred::Between(ZoneValue::I64(0), ZoneValue::I64((n - 1) as i64)),
            )],
            ..ScanRequest::default()
        },
        "stage_b_all_cols_parallel",
    );
    assert_scan_1t_vs_8t(
        &reader,
        &ScanRequest {
            projection: Some(vec![0, 2, 3, 2, 3, 4, 6, 4]),
            predicates: vec![Predicate::map_key(
                "attrs_shred",
                "env",
                ZonePred::Eq(ZoneValue::Bytes(b"prod".to_vec())),
            )],
            ..ScanRequest::default()
        },
        "stage_b_dup_proj_and_cached_shredded_map",
    );
    assert_scan_1t_vs_8t(
        &reader,
        &ScanRequest {
            projection: Some(vec![0, 2, 3, 2, 4, 5, 6]),
            predicates: vec![Predicate::map_key(
                "attrs_shred",
                "rare_0",
                ZonePred::Eq(ZoneValue::Bytes(b"rval_0".to_vec())),
            )],
            ..ScanRequest::default()
        },
        "stage_b_cached_shredded_map_non_shredded_key",
    );

    // 3. Wave-wide parallel `PayloadRefs` decode in `take_rows`: multi-RG L0Fast + multi-MB + ConstNull MB!
    let mut l0_opts = WriteOptions::new(WriteProfile::L0Fast);
    l0_opts.row_group_size = 64; // 4 RGs * 4 MBs (16 rows/MB) = 16 MBs, last MB (240..256) all-null -> ConstNull!
    l0_opts.mini_block_size = 16;
    l0_opts.payload_cols = vec![
        "p_big".to_owned(),
        "p_small1".to_owned(),
        "p_small2".to_owned(),
        "p_inline_mix".to_owned(),
    ];
    let mut l0_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut l0_bytes),
            Arc::clone(&schema),
            l0_opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let l0_reader = CetraReader::open(Arc::new(SliceReader::new(l0_bytes)), None).unwrap();
    assert_eq!(l0_reader.meta().rg_dir.len(), 4);
    assert_eq!(
        l0_reader.meta().rg_blocks(3, 3)[3].encoding,
        Encoding::ConstNull,
        "expected last MB in RG 3 to be ConstNull"
    );

    // Pick 1+ row from every single MB across all 4 RGs (including the ConstNull last MB) so
    // wave-wide `ref_work_bytes >= MIN_PARALLEL_WORK_BYTES` genuinely enters `parallel_map_in_order`.
    let take_idxs: Vec<u64> = (0..16u64).map(|mb| mb * 16 + (mb % 3)).collect();
    let mut take_refs_raw = 0usize;
    for rg in 0..4usize {
        for mb in 0..4usize {
            for &cidx in &proj_pcols {
                let blk = &l0_reader.meta().rg_blocks(cidx, rg)[mb];
                if blk.encoding != Encoding::ConstNull {
                    take_refs_raw += blk.raw_len as usize;
                }
            }
        }
    }
    assert!(
        take_refs_raw >= MIN_PARALLEL_WORK_BYTES,
        "expected wave-wide take_rows PayloadRefs raw_len ({take_refs_raw}) >= MIN_PARALLEL_WORK_BYTES ({MIN_PARALLEL_WORK_BYTES})"
    );
    let t1 = l0_reader.take_rows(&take_idxs, None, 1).unwrap();
    let t8 = l0_reader.take_rows(&take_idxs, None, 8).unwrap();
    let tc1 = concat_scanned_batches(&schema, &t1);
    let tc8 = concat_scanned_batches(&schema, &t8);
    assert_eq!(tc1.num_rows(), take_idxs.len());
    assert_eq!(tc8.num_rows(), take_idxs.len());
    for ci in 0..schema.len() {
        assert_eq!(
            tc1.column(ci).unwrap().materialize().unwrap(),
            tc8.column(ci).unwrap().materialize().unwrap(),
            "wave-wide take_rows col {ci} mismatch"
        );
    }

    // Also verify L0 bitset cap fallback in `plan_payload_waves_with_caps`.
    let rg0 = &l0_reader.meta().rg_dir[0];
    let l0_buf = l0_reader
        .reader
        .read_range(rg0.l0_payload_offset..rg0.l0_payload_offset + u64::from(rg0.l0_payload_len))
        .unwrap();
    let l0_parsed = ParsedL0Payload::parse(l0_buf).unwrap();
    let l0_read_blk = BlockCacheReader::Slice {
        base_offset: 0,
        bytes: l0_reader
            .reader
            .read_range(0..l0_reader.reader.file_len())
            .unwrap(),
    };
    let mut l0_mbs = vec![(0usize, Bitmap::new_ones(16), HashMap::new())];
    l0_reader
        .ensure_rg_payload_refs_decoded(0, &mut l0_mbs, &proj_pcols, &l0_read_blk, 8)
        .unwrap();
    let l0_single = l0_reader
        .plan_payload_waves(0, &l0_mbs, &proj_pcols, Some(&l0_parsed), &l0_read_blk)
        .unwrap();
    assert!(matches!(
        l0_single,
        PayloadWavePlan::SingleWave { ref by_pack, .. }
            if by_pack.last().map(|(p, _)| *p) == Some(crate::writer::L0_LOCAL_PACK_IDX)
    ));
    let l0_capped = l0_reader
        .plan_payload_waves_with_caps(
            0,
            &l0_mbs,
            &proj_pcols,
            Some(&l0_parsed),
            &l0_read_blk,
            1024,
            1024,
            0,
        )
        .unwrap();
    assert!(matches!(l0_capped, PayloadWavePlan::MultiWave(ref w) if w.len() == 1));
}

#[test]
fn pass23_single_pred_projected_always_matches_parity() {
    // Build a CB_Q24-shaped 2-RG file:
    //  - RG 0: 8 mini-blocks (256 rows/MB = 2,048 rows), where even MBs have ALL non-empty URLs
    //    (`zone_map_always_matches(url != "") == true`) and odd MBs include some `""` rows
    //    (`zone_map_always_matches == false`), sized > 48 KiB raw so `mb_workers > 1` on 8T.
    //  - RG 1: 4 mini-blocks (256 rows/MB = 1,024 rows) where ALL MBs have non-empty URLs
    //    (all surviving MBs have `always_matches == true` -> `plan.phase1_phys_cols` empty -> no preload).
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("url", PhysicalType::Utf8, false),
    ])
    .unwrap();

    let mb_rows = 256usize;
    let rg0_mbs = 8usize;
    let rg1_mbs = 4usize;

    let make_rg_batch = |rg_idx: usize, num_mbs: usize, all_non_empty: bool| {
        let total = num_mbs * mb_rows;
        let mut ids = Vec::with_capacity(total);
        let mut urls = Vec::with_capacity(total);
        for m in 0..num_mbs {
            for r in 0..mb_rows {
                let gid = (rg_idx * 100_000 + m * mb_rows + r) as i64;
                ids.push(gid);
                if !all_non_empty && (m % 2 == 1) && (r % 16 == 0) {
                    urls.push(String::new());
                } else {
                    urls.push(format!(
                        "https://example-{rg_idx}-{m}.test/path/segment/{r:04}/query?alpha=beta&gamma=delta"
                    ));
                }
            }
        }
        DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(urls.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            total,
        )
        .unwrap()
    };

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = rg0_mbs * mb_rows;
    opts.mini_block_size = mb_rows;
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&make_rg_batch(0, rg0_mbs, false)).unwrap();
        w.write_batch(&make_rg_batch(1, rg1_mbs, true)).unwrap();
        w.finish().unwrap();
    }

    let local_reader =
        CetraReader::open(Arc::new(SliceReader::new(file_bytes.clone())), None).unwrap();
    assert_eq!(local_reader.meta().rg_dir.len(), 2);

    // Confirm RG 0 actually has mixed `zone_map_always_matches` MBs and RG 1 has all `true`.
    let ne_empty = ZonePred::Ne(ZoneValue::Bytes(Vec::new()));
    let rg0_always: Vec<bool> = local_reader
        .meta()
        .rg_blocks(1, 0)
        .iter()
        .map(|b| crate::codec::zone_map_always_matches(b, &PhysicalType::Utf8, &ne_empty))
        .collect();
    assert!(
        rg0_always.iter().any(|&v| v) && rg0_always.iter().any(|&v| !v),
        "expected mixed always_matches in RG 0, got {rg0_always:?}"
    );
    let rg1_always: Vec<bool> = local_reader
        .meta()
        .rg_blocks(1, 1)
        .iter()
        .map(|b| crate::codec::zone_map_always_matches(b, &PhysicalType::Utf8, &ne_empty))
        .collect();
    assert!(
        rg1_always.iter().all(|&v| v),
        "expected all always_matches in RG 1, got {rg1_always:?}"
    );

    let no_cache_cfg = SimulatedS3Config {
        cache_capacity_blocks: 0,
        ..SimulatedS3Config::default()
    };
    let s3_remote =
        Arc::new(SimulatedS3Reader::from_bytes(file_bytes, no_cache_cfg).with_remote_hint(true));
    let remote_reader = CetraReader::open(s3_remote.clone(), None).unwrap();

    // Expected matching rows: RG 0 has 4 even MBs (all 256) + 4 odd MBs (256 - 16 = 240 each) = 1984;
    // RG 1 has 4 MBs (all 256) = 1024; total = 3008.
    for (proj, limit, expected_rows) in [
        (vec![1usize], None, 3_008usize),
        (vec![0, 1], None, 3_008usize),
        (vec![1], Some(10), 10usize),
        (vec![1], Some(1_500), 1_500usize),
    ] {
        let proj_schema = Arc::new(schema.project(&proj).unwrap());
        let base_req = ScanRequest {
            projection: Some(proj.clone()),
            predicates: vec![Predicate::new("url", ne_empty.clone())],
            limit,
            ..ScanRequest::default()
        };

        let mut req1 = base_req.clone();
        req1.read_threads = 1;
        let mut req8 = base_req.clone();
        req8.read_threads = 8;

        let loc1 = concat_scanned_batches(&proj_schema, &local_reader.scan(&req1).unwrap());
        let loc8 = concat_scanned_batches(&proj_schema, &local_reader.scan(&req8).unwrap());

        s3_remote.reset_counters();
        let rem1 = concat_scanned_batches(&proj_schema, &remote_reader.scan(&req1).unwrap());
        let c1 = s3_remote.counters();

        s3_remote.reset_counters();
        let rem8 = concat_scanned_batches(&proj_schema, &remote_reader.scan(&req8).unwrap());
        let c8 = s3_remote.counters();

        assert_eq!(loc1.num_rows(), expected_rows);
        assert_eq!(loc8.num_rows(), expected_rows);
        assert_eq!(rem1.num_rows(), expected_rows);
        assert_eq!(rem8.num_rows(), expected_rows);
        assert_eq!(
            c1.gets, c8.gets,
            "remote S3 GET count must be invariant across 1T/8T (proj={proj:?}, limit={limit:?})"
        );
        assert_eq!(
            c1.bytes_from_s3, c8.bytes_from_s3,
            "remote S3 bytes_from_s3 must be invariant across 1T/8T (proj={proj:?}, limit={limit:?})"
        );
        assert_eq!(
            c1.bytes_requested, c8.bytes_requested,
            "remote S3 bytes_requested must be invariant across 1T/8T (proj={proj:?}, limit={limit:?})"
        );
        for ci in 0..proj_schema.len() {
            let expected_col = loc1.column(ci).unwrap().materialize().unwrap();
            assert_eq!(
                loc8.column(ci).unwrap().materialize().unwrap(),
                expected_col,
                "local 8T mismatch (proj={proj:?}, limit={limit:?}, col={ci})"
            );
            assert_eq!(
                rem1.column(ci).unwrap().materialize().unwrap(),
                expected_col,
                "remote 1T mismatch (proj={proj:?}, limit={limit:?}, col={ci})"
            );
            assert_eq!(
                rem8.column(ci).unwrap().materialize().unwrap(),
                expected_col,
                "remote 8T mismatch (proj={proj:?}, limit={limit:?}, col={ci})"
            );
        }
    }
}

#[test]
fn pass24_fused_take_rg_and_lpt_pack_frames_parity() {
    // Part 1: Multi-MB single-RG `take_rows` exercising `resolve_and_materialize_take_rg_fused`:
    //   - col 0: `id` (I64, non-payload)
    //   - col 1: `service` (Utf8, Dict-encoded non-payload)
    //   - col 2: `all_null` (Utf8, ConstNull)
    //   - col 3: `attrs_res` (shredded MapUtf8 with residual keys + nullable rows)
    //   - col 4: `attrs_fast` (shredded MapUtf8 with zero residual & non-null -> skip_residual)
    //   - col 5: `payload_text` (ExternalPayload Utf8 -> `.ctpk` frames + inline + null)
    //   - col 6: `payload_blob` (ExternalPayload Binary -> `.ctpk` frames)
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("service", PhysicalType::Utf8, false),
        FormatField::new("all_null", PhysicalType::Utf8, true),
        FormatField::new("attrs_res", PhysicalType::map_utf8(), true),
        FormatField::new("attrs_fast", PhysicalType::map_utf8(), false),
        FormatField::new("payload_text", PhysicalType::Utf8, true),
        FormatField::new("payload_blob", PhysicalType::Binary, true),
    ])
    .unwrap();

    let n = 512usize; // 1 RG * 8 MBs (64 rows/MB)
    let services = ["api", "auth", "billing", "worker"];
    type MapRow = Option<Vec<(String, Option<String>)>>;
    let mut ids = Vec::with_capacity(n);
    let mut svc_vals = Vec::with_capacity(n);
    let mut attrs_res_rows: Vec<MapRow> = Vec::with_capacity(n);
    let mut attrs_fast_rows: Vec<MapRow> = Vec::with_capacity(n);
    let mut p_text_vals = Vec::with_capacity(n);
    let mut p_text_nulls = Bitmap::new_zeroed(n);
    let mut p_blob_vals = Vec::with_capacity(n);
    let mut p_blob_nulls = Bitmap::new_zeroed(n);

    for i in 0..n {
        ids.push(i as i64);
        svc_vals.push(services[i % services.len()]);

        // `attrs_res`: shredded keys ("env", "region") + rare residual key every 3rd row + nulls.
        if i % 17 == 0 {
            attrs_res_rows.push(None);
        } else {
            let mut pairs = vec![
                (
                    "env".to_owned(),
                    Some(if i % 2 == 0 { "prod" } else { "staging" }.to_owned()),
                ),
                ("region".to_owned(), Some(format!("us-east-{}", i % 3))),
            ];
            if i % 3 == 0 {
                pairs.push((format!("extra_{}", i % 7), Some(format!("val_{i}"))));
            }
            attrs_res_rows.push(Some(pairs));
        }

        // `attrs_fast`: only 2 always-present shredded keys, zero residual, non-null.
        attrs_fast_rows.push(Some(vec![
            ("tier".to_owned(), Some(format!("t{}", i % 4))),
            ("zone".to_owned(), Some(format!("z{}", i % 2))),
        ]));

        // `payload_text`: mix of null, short inline, and multi-KB external `.ctpk` chunks.
        if i % 19 == 0 {
            p_text_vals.push(String::new());
        } else if i % 11 == 0 {
            let _ = p_text_nulls.set(i, true);
            p_text_vals.push(format!("inline_row_{i}"));
        } else {
            let _ = p_text_nulls.set(i, true);
            p_text_vals.push(format!(
                "row_{i:04}_payload_{}",
                "abcdefghij0123456789".repeat(120)
            ));
        }

        // `payload_blob`: large external binary payloads (> 64 KiB total across taken MBs so Step 4 parallelizes).
        if i % 23 == 0 {
            p_blob_vals.push(Vec::new());
        } else {
            let _ = p_blob_nulls.set(i, true);
            let mut b = Vec::with_capacity(1600);
            for k in 0..1600usize {
                b.push(((i.wrapping_mul(31) ^ k.wrapping_mul(17)) & 0xff) as u8);
            }
            p_blob_vals.push(b);
        }
    }

    let build_map_col = |rows: &[MapRow]| -> DecodedColumn {
        let mut offsets = Vec::with_capacity(rows.len() + 1);
        offsets.push(0u32);
        let mut keys = Vec::new();
        let mut vals = Vec::new();
        let mut val_valid = Vec::new();
        let mut row_nulls = Bitmap::new_zeroed(rows.len());
        let mut any_null = false;
        for (r, opt) in rows.iter().enumerate() {
            if let Some(pairs) = opt {
                let _ = row_nulls.set(r, true);
                for (k, v) in pairs {
                    keys.push(k.as_str());
                    match v {
                        Some(s) => {
                            vals.push(s.as_str());
                            val_valid.push(true);
                        }
                        None => {
                            vals.push("");
                            val_valid.push(false);
                        }
                    }
                }
            } else {
                any_null = true;
            }
            offsets.push(keys.len() as u32);
        }
        let val_nulls = if val_valid.iter().all(|&b| b) {
            None
        } else {
            Some(Bitmap::from_bools(&val_valid))
        };
        let md = MapUtf8Buffer::try_new(
            offsets,
            RawUtf8Buffer::try_from_slices(keys).unwrap(),
            RawUtf8Buffer::try_from_slices(vals).unwrap(),
            val_nulls,
        )
        .unwrap();
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::MapUtf8(Box::new(md)),
                if any_null { Some(row_nulls) } else { None },
            )
            .unwrap(),
        )
    };

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(svc_vals).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::try_new_const(ScalarValue::Null(PhysicalType::Utf8), n).unwrap(),
            build_map_col(&attrs_res_rows),
            build_map_col(&attrs_fast_rows),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(p_text_vals.iter().map(String::as_str))
                            .unwrap(),
                    ),
                    Some(p_text_nulls),
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_from_slices(p_blob_vals.iter().map(Vec::as_slice))
                            .unwrap(),
                    ),
                    Some(p_blob_nulls),
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = n; // single RG!
    opts.mini_block_size = 64; // 8 MBs!
    opts.payload_cols = vec!["payload_text".to_owned(), "payload_blob".to_owned()];
    let pack_id = [0x24u8; 16];
    let mut pack_opts = test_pack_opts();
    pack_opts.target_frame_raw_bytes = 64 * 1024; // multiple frames so LPT & parallel Stage 1 run
    let mut pb = ChunkPackBuilder::new(pack_id, pack_opts);
    opts.pack_id = Some(pack_id);
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    let mut local_resolver = InMemoryPackResolver::new();
    local_resolver
        .insert_bytes(pack_id, pack_bytes.clone())
        .unwrap();
    let local_reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes.clone())),
        Some(Arc::new(local_resolver)),
    )
    .unwrap();
    assert_eq!(local_reader.meta().rg_dir.len(), 1);
    assert_eq!(local_reader.meta().rg_blocks(0, 0).len(), 8);
    assert_eq!(
        local_reader.meta().rg_blocks(1, 0)[0].encoding,
        Encoding::Dict
    );
    assert_eq!(
        local_reader.meta().rg_blocks(2, 0)[0].encoding,
        Encoding::ConstNull
    );
    assert!(local_reader.find_shredded_subcol(3, "env").is_some());
    assert!(local_reader.find_shredded_subcol(4, "tier").is_some());

    // Build remote S3 readers (uncached) for BOTH `.cetra` and `.ctpk` to prove exact S3 GET/byte invariance.
    let no_cache_cfg = SimulatedS3Config {
        cache_capacity_blocks: 0,
        ..SimulatedS3Config::default()
    };
    let s3_file =
        Arc::new(SimulatedS3Reader::from_bytes(file_bytes, no_cache_cfg).with_remote_hint(true));
    let s3_pack =
        Arc::new(SimulatedS3Reader::from_bytes(pack_bytes, no_cache_cfg).with_remote_hint(true));
    let remote_pack = Arc::new(ChunkPackReader::open(s3_pack.clone()).unwrap());
    let mut remote_resolver = InMemoryPackResolver::new();
    remote_resolver.insert(pack_id, remote_pack);
    let remote_reader =
        CetraReader::open(s3_file.clone(), Some(Arc::new(remote_resolver))).unwrap();

    // Multi-MB take across all 8 MBs (6 rows/MB = 48 rows, > 150 KiB payloads -> parallel Step 4)
    // + single-MB take (`mb_jobs.len() == 1` -> sequential single-copy Step 4 `assemble_fused_take_mb`)
    // + duplicate `proj_indices`.
    let multi_mb_rows: Vec<u64> = (0..8u64)
        .flat_map(|mb| {
            [0, 3, 11, 17, 23, 45]
                .into_iter()
                .map(move |off| mb * 64 + off)
        })
        .collect();
    let single_mb_rows: Vec<u64> = (0..20u64).map(|r| 64 + r * 2).collect();
    let dup_proj = vec![0usize, 1, 1, 2, 3, 3, 4, 5, 5, 6];

    for (label, rows, proj_opt) in [
        ("multi_mb_all_cols", multi_mb_rows.as_slice(), None),
        (
            "multi_mb_dup_proj",
            multi_mb_rows.as_slice(),
            Some(dup_proj.as_slice()),
        ),
        ("single_mb_all_cols", single_mb_rows.as_slice(), None),
    ] {
        let proj_schema = match proj_opt {
            Some(p) => Arc::new(schema.project(p).unwrap()),
            None => Arc::clone(&schema),
        };
        let loc1 = concat_scanned_batches(
            &proj_schema,
            &local_reader.take_rows(rows, proj_opt, 1).unwrap(),
        );
        let loc8 = concat_scanned_batches(
            &proj_schema,
            &local_reader.take_rows(rows, proj_opt, 8).unwrap(),
        );

        s3_file.reset_counters();
        s3_pack.reset_counters();
        let rem1 = concat_scanned_batches(
            &proj_schema,
            &remote_reader.take_rows(rows, proj_opt, 1).unwrap(),
        );
        let f1 = s3_file.counters();
        let p1 = s3_pack.counters();

        s3_file.reset_counters();
        s3_pack.reset_counters();
        let rem8 = concat_scanned_batches(
            &proj_schema,
            &remote_reader.take_rows(rows, proj_opt, 8).unwrap(),
        );
        let f8 = s3_file.counters();
        let p8 = s3_pack.counters();

        assert_eq!(loc1.num_rows(), rows.len(), "{label} row count");
        assert_eq!(loc8.num_rows(), rows.len(), "{label} 8T row count");
        assert_eq!(f1.gets, f8.gets, "{label} statam S3 GET invariance");
        assert_eq!(
            f1.bytes_from_s3, f8.bytes_from_s3,
            "{label} statam S3 bytes_from_s3 invariance"
        );
        assert_eq!(
            f1.bytes_requested, f8.bytes_requested,
            "{label} statam S3 bytes_requested invariance"
        );
        assert_eq!(p1.gets, p8.gets, "{label} pack S3 GET invariance");
        assert_eq!(
            p1.bytes_from_s3, p8.bytes_from_s3,
            "{label} pack S3 bytes_from_s3 invariance"
        );
        assert_eq!(
            p1.bytes_requested, p8.bytes_requested,
            "{label} pack S3 bytes_requested invariance"
        );
        for ci in 0..proj_schema.len() {
            let exp = loc1.column(ci).unwrap().materialize().unwrap();
            assert_eq!(
                loc8.column(ci).unwrap().materialize().unwrap(),
                exp,
                "{label} local 8T mismatch col {ci}"
            );
            assert_eq!(
                rem1.column(ci).unwrap().materialize().unwrap(),
                exp,
                "{label} remote 1T mismatch col {ci}"
            );
            assert_eq!(
                rem8.column(ci).unwrap().materialize().unwrap(),
                exp,
                "{label} remote 8T mismatch col {ci}"
            );
        }
    }

    // Part 2: `scan_chunks_as_bytes_parallel` LPT frame sorting parity across skewed frame sizes
    // (tiny + large `Codec::None` + Zstd + dict-compressed frames).
    for use_dict in [false, true] {
        let pid = if use_dict { [0x25u8; 16] } else { [0x26u8; 16] };
        let popts = PackWriteOptions {
            codec: Codec::Zstd,
            zstd_level: 1,
            target_frame_raw_bytes: 64 * 1024,
            enable_trigram_skip: false,
            posting_granularity: crate::payload::posting::PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            compress_toc_lz4: false,
            write_threads: 1,
            emit_hash_table: false,
        };
        let mut builder = if use_dict {
            ChunkPackBuilder::new_with_dict(pid, popts)
        } else {
            ChunkPackBuilder::new(pid, popts)
        };
        let mut expected_chunks: HashMap<u32, Vec<u8>> = HashMap::new();

        // Feed many repeatable JSON chunks (> 2 MiB when `use_dict` so dict training triggers),
        // alternating tiny frames, large compressible Zstd frames, and incompressible `Codec::None` blobs.
        let rounds = if use_dict { 48usize } else { 12usize };
        for r in 0..rounds {
            // Compressible chunk (triggers Zstd / dict frame).
            let text = format!(
                "{{\"trace_id\":\"tr_{r:04}\",\"service\":\"checkout\",\"msg\":\"{}\"}}",
                "structured_log_payload_repeat_".repeat(120 + (r % 5) * 60)
            )
            .into_bytes();
            let cid = builder.intern_chunk(&text).unwrap();
            expected_chunks.insert(cid, text);

            if r % 4 == 0 {
                // Incompressible large blob (`>= 32 KiB`, dedicated 1-chunk `Codec::None` frame).
                let mut state = (r as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x55aa_55aa;
                let mut blob = vec![0u8; 96 * 1024 + (r % 3) * 32 * 1024];
                for byte in &mut blob {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    *byte = (state & 0xff) as u8;
                }
                let cids = builder.append_blob(&blob).unwrap();
                assert_eq!(cids.len(), 1);
                expected_chunks.insert(cids[0], blob);
            }
        }

        let mut pbytes = Vec::new();
        builder.finish(&mut pbytes).unwrap();
        let pack_reader = ChunkPackReader::open(Arc::new(SliceReader::new(pbytes))).unwrap();
        assert!(
            pack_reader.toc().frames.len() >= 6,
            "expected >= 6 frames for LPT skew test (use_dict={use_dict})"
        );
        // Verify genuinely skewed frame sizes exist.
        let min_f = pack_reader
            .toc()
            .frames
            .iter()
            .map(|f| f.raw_len)
            .min()
            .unwrap();
        let max_f = pack_reader
            .toc()
            .frames
            .iter()
            .map(|f| f.raw_len)
            .max()
            .unwrap();
        assert!(
            max_f > min_f,
            "expected skewed frame sizes (min={min_f}, max={max_f}, use_dict={use_dict})"
        );

        let all_cids: Vec<u32> = expected_chunks.keys().copied().collect();
        let ref_map = pack_reader.read_chunks(&all_cids).unwrap();
        for threads in [1usize, 4, 8] {
            let got: HashMap<u32, Bytes> = pack_reader
                .scan_chunks_as_bytes_parallel(&all_cids, threads, PackCoalesceMode::Scan)
                .unwrap()
                .into_iter()
                .collect();
            assert_eq!(got.len(), expected_chunks.len());
            for (&cid, exp) in &expected_chunks {
                assert_eq!(got[&cid].as_ref(), exp.as_slice());
                assert_eq!(got[&cid].as_ref(), ref_map[&cid].as_slice());
            }
        }
    }
}

#[test]
fn pass25_widerow_subchunked_fsst_and_stage1_shredded_residual_parity() {
    // ── Part A: WideRow `Utf8` (`input_preview`) >= 64 KiB & > 512 rows sets
    //    `BLOCK_FLAG_FSST_SUBCHUNKED` + `Codec::None`, and exercises parallel sub-chunked
    //    FSST decode in `materialize_phase2_mb_with_meta` (including duplicate `proj_indices`).
    {
        let n = 4_096usize; // 8 sub-chunks of 512 rows
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("input_preview", PhysicalType::Utf8, true),
            FormatField::new("small_preview", PhysicalType::Utf8, false),
        ])
        .unwrap();

        let words = [
            "assistant",
            "observability",
            "latency",
            "checkout",
            "compaction",
            "evaluator",
            "telemetry",
            "retrieval",
            "embedding",
            "scheduler",
            "streaming",
            "predicate",
            "partition",
            "histogram",
            "dashboard",
            "tokenizer",
        ];
        let mut rng_a = 0xfeed_face_cafe_0001u64;
        let ids: Vec<i64> = (0..n as i64).collect();
        let mut previews = Vec::with_capacity(n);
        let mut preview_valid = Vec::with_capacity(n);
        let mut smalls = Vec::with_capacity(n);
        for i in 0..n {
            if i % 23 == 0 {
                previews.push(String::new());
                preview_valid.push(false);
            } else {
                let mut body = String::with_capacity(280);
                for _ in 0..22 {
                    rng_a = rng_a
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let w = words[((rng_a >> 56) as usize) % words.len()];
                    body.push_str(w);
                    body.push('_');
                    body.push_str(&format!("{:02x} ", ((rng_a >> 48) & 0xFF) as u8));
                }
                previews.push(format!(
                    "{{\"role\":\"user\",\"turn\":{i},\"model\":\"claude-3-5-sonnet\",\"prompt\":\"{body}req_{i:06}\"}}"
                ));
                preview_valid.push(true);
            }
            smalls.push(format!("s{i}"));
        }
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(previews.iter().map(String::as_str))
                                .unwrap(),
                        ),
                        Some(Bitmap::from_bools(&preview_valid)),
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(smalls.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n,
        )
        .unwrap();

        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.row_group_size = n;
        opts.mini_block_size = n;
        let mut file_bytes = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&schema),
                opts,
                None,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
        }

        let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();
        assert_eq!(
            reader.meta().col_dir[1].locality_group,
            LocalityGroup::WideRow,
            "input_preview must be in WideRow locality group"
        );
        let blk = &reader.meta().rg_blocks(1, 0)[0];
        assert_eq!(blk.encoding, Encoding::Fsst);
        assert_ne!(
            blk.block_flags & crate::format::BLOCK_FLAG_FSST_SUBCHUNKED,
            0,
            "large WideRow Utf8 > 512 rows must set BLOCK_FLAG_FSST_SUBCHUNKED"
        );
        assert_eq!(blk.codec, Codec::None);
        assert!(
            blk.raw_len >= 128 * 1024,
            "expected raw_len >= 128 KiB to trigger parallel FSST path, got {}",
            blk.raw_len
        );

        // Unfiltered scan, filtered scan (> 1024 rows -> parallel selected FSST), point lookup,
        // duplicate projections, and take_rows parity across 1T and 8T.
        let dup_proj = vec![0usize, 1, 1, 2];
        let dup_schema = Arc::new(schema.project(&dup_proj).unwrap());
        for (label, req, out_schema) in [
            (
                "full_scan",
                ScanRequest {
                    read_threads: 1,
                    ..ScanRequest::default()
                },
                Arc::clone(&schema),
            ),
            (
                "filtered_dense_scan",
                ScanRequest {
                    predicates: vec![Predicate::new(
                        "id",
                        ZonePred::Between(ZoneValue::I64(100), ZoneValue::I64(2_200)),
                    )],
                    read_threads: 1,
                    ..ScanRequest::default()
                },
                Arc::clone(&schema),
            ),
            (
                "point_lookup_scan",
                ScanRequest {
                    predicates: vec![Predicate::new("id", ZonePred::Eq(ZoneValue::I64(1_337)))],
                    read_threads: 1,
                    ..ScanRequest::default()
                },
                Arc::clone(&schema),
            ),
            (
                "dup_proj_scan",
                ScanRequest {
                    projection: Some(dup_proj),
                    read_threads: 1,
                    ..ScanRequest::default()
                },
                Arc::clone(&dup_schema),
            ),
        ] {
            let mut req8 = req.clone();
            req8.read_threads = 8;
            let b1 = concat_scanned_batches(&out_schema, &reader.scan(&req).unwrap());
            let b8 = concat_scanned_batches(&out_schema, &reader.scan(&req8).unwrap());
            assert_eq!(b1.num_rows(), b8.num_rows(), "{label} num_rows");
            for ci in 0..out_schema.len() {
                assert_eq!(
                    b1.column(ci).unwrap().materialize().unwrap(),
                    b8.column(ci).unwrap().materialize().unwrap(),
                    "{label} col {ci} 1T vs 8T mismatch"
                );
            }
        }

        // Verify exact row values on full scan and take_rows.
        let full8 = concat_scanned_batches(
            &schema,
            &reader
                .scan(&ScanRequest {
                    read_threads: 8,
                    ..ScanRequest::default()
                })
                .unwrap(),
        );
        assert!(
            full8
                .column(1)
                .unwrap()
                .materialize()
                .unwrap()
                .semantic_eq(&batch.column(1).unwrap().materialize().unwrap())
        );

        let take_idxs = [0u64, 23, 511, 512, 1024, 1536, 2559];
        let t1 = concat_scanned_batches(&schema, &reader.take_rows(&take_idxs, None, 1).unwrap());
        let t8 = concat_scanned_batches(&schema, &reader.take_rows(&take_idxs, None, 8).unwrap());
        for ci in 0..schema.len() {
            assert_eq!(
                t1.column(ci).unwrap().materialize().unwrap(),
                t8.column(ci).unwrap().materialize().unwrap(),
                "take_rows col {ci} mismatch"
            );
        }
    }

    // ── Part B: Stage-1 `ShreddedResidual` in both `resolve_and_materialize_single_mb_fused`
    //    and `resolve_and_materialize_take_rg_fused`, covering `ConstNull`, `Const` with
    //    `residual_count > 0`, `skip_residual`, duplicate projections, and adaptive LZ4 on
    //    large high-entropy residuals (>= 128 KiB).
    let build_map_col = |rows: &[Option<Vec<(&str, &str)>>]| -> DecodedColumn {
        let mut offs = Vec::with_capacity(rows.len() + 1);
        offs.push(0u32);
        let mut keys: Vec<&str> = Vec::new();
        let mut vals: Vec<&str> = Vec::new();
        let mut valid_bits = Vec::with_capacity(rows.len());
        let mut any_null = false;
        for row in rows {
            match row {
                Some(entries) => {
                    valid_bits.push(true);
                    for &(k, v) in entries {
                        keys.push(k);
                        vals.push(v);
                    }
                }
                None => {
                    any_null = true;
                    valid_bits.push(false);
                }
            }
            offs.push(keys.len() as u32);
        }
        let map = MapUtf8Buffer::try_new(
            offs,
            RawUtf8Buffer::try_from_slices(keys).unwrap(),
            RawUtf8Buffer::try_from_slices(vals).unwrap(),
            None,
        )
        .unwrap();
        let nulls = any_null.then(|| Bitmap::from_bools(&valid_bits));
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(DecodedFlat::MapUtf8(Box::new(map)), nulls).unwrap(),
        )
    };

    let n = 128usize; // 2 mini-blocks of 64 rows in multi-MB mode; 1 mini-block of 128 in single-MB mode
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("attrs_large_res", PhysicalType::map_utf8(), true),
        FormatField::new("attrs_const_null", PhysicalType::map_utf8(), true),
        FormatField::new("attrs_const_with_res", PhysicalType::map_utf8(), true),
        FormatField::new("attrs_fast", PhysicalType::map_utf8(), false),
        FormatField::new("payload", PhysicalType::Utf8, true),
    ])
    .unwrap();

    // Deterministic high-entropy hex strings so large residual >= 128 KiB exercises the adaptive LZ4 probe.
    let mut rng = 0xdead_beef_cafe_babe_u64;
    let mut next_rand_str = |len: usize| -> String {
        let mut s = String::with_capacity(len);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for _ in 0..len {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            s.push(HEX[((rng >> 60) & 0xF) as usize] as char);
        }
        s
    };

    let mut owned_strings: Vec<String> = Vec::new();
    for i in 0..n {
        owned_strings.push(format!("rare_key_{i:04}"));
        // ~1.4 KiB semi-compressible value per row -> > 160 KiB residual block
        owned_strings.push(format!(
            "prefix_ctx_{:02}_{}_tail_marker_{i:04}",
            i % 4,
            next_rand_str(1_300)
        ));
    }

    let mut large_rows: Vec<Option<Vec<(&str, &str)>>> = Vec::with_capacity(n);
    let mut const_null_rows: Vec<Option<Vec<(&str, &str)>>> = Vec::with_capacity(n);
    let mut const_with_res_rows: Vec<Option<Vec<(&str, &str)>>> = Vec::with_capacity(n);
    let mut fast_rows: Vec<Option<Vec<(&str, &str)>>> = Vec::with_capacity(n);
    let mut payloads: Vec<String> = Vec::with_capacity(n);

    for i in 0..n {
        if i % 31 == 0 {
            large_rows.push(None);
        } else {
            let rk = owned_strings[i * 2].as_str();
            let rv = owned_strings[i * 2 + 1].as_str();
            large_rows.push(Some(vec![("env", "prod"), (rk, rv)]));
        }

        // MB 0 (0..64): all-null (`ConstNull`, `stored_len == 0`); MB 1 (64..128): promoted + residual.
        if i < 64 {
            const_null_rows.push(None);
        } else {
            const_null_rows.push(Some(vec![("k_hot", "v1"), ("k_rare", "r1")]));
        }

        // MB 0 (0..64): ONLY promoted key -> empty residual (`Encoding::Const`, `stored_len == 0`).
        // MB 1 (64..128): duplicate promoted key -> spills to residual so `residual_count > 0`!
        if i < 64 {
            const_with_res_rows.push(Some(vec![("dup_key", "single")]));
        } else if i == 64 {
            const_with_res_rows.push(Some(vec![("dup_key", "a"), ("dup_key", "b")]));
        } else {
            const_with_res_rows.push(Some(vec![("dup_key", "single")]));
        }

        // All non-null, only promoted keys, zero residual -> triggers `skip_residual` fast path!
        fast_rows.push(Some(vec![("svc", "billing"), ("tier", "gold")]));

        payloads.push(format!(
            "{{\"row\":{i},\"body\":\"{}\"}}",
            "external_payload_chunk_text_".repeat(80)
        ));
    }

    let ids: Vec<i64> = (0..n as i64).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            build_map_col(&large_rows),
            build_map_col(&const_null_rows),
            build_map_col(&const_with_res_rows),
            build_map_col(&fast_rows),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(payloads.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    for (mode, mb_size) in [("single_mb_fused", n), ("multi_mb_fused", 64usize)] {
        let pack_id = if mb_size == n {
            [0x25u8; 16]
        } else {
            [0x26u8; 16]
        };
        let mut opts = WriteOptions::new(WriteProfile::L1Compact);
        opts.row_group_size = n;
        opts.mini_block_size = mb_size;
        opts.payload_cols = vec!["payload".to_owned()];
        opts.pack_id = Some(pack_id);
        let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
        let mut file_bytes = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&schema),
                opts,
                Some(&mut pb),
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
        }
        let mut pack_bytes = Vec::new();
        pb.finish(&mut pack_bytes).unwrap();

        let mut resolver = InMemoryPackResolver::new();
        resolver.insert_bytes(pack_id, pack_bytes).unwrap();
        let reader = CetraReader::open(
            Arc::new(SliceReader::new(file_bytes)),
            Some(Arc::new(resolver)),
        )
        .unwrap();

        assert!(
            reader.find_shredded_subcol(1, "env").is_some(),
            "{mode}: attrs_large_res must be shredded"
        );
        assert!(
            reader.find_shredded_subcol(3, "dup_key").is_some(),
            "{mode}: attrs_const_with_res must be shredded"
        );
        assert!(
            reader.find_shredded_subcol(4, "svc").is_some(),
            "{mode}: attrs_fast must be shredded"
        );
        if mb_size == 64 {
            assert_eq!(
                reader.meta().rg_blocks(2, 0)[0].encoding,
                Encoding::ConstNull,
                "MB 0 of attrs_const_null must be ConstNull (stored_len == 0)"
            );
            assert_eq!(
                reader.meta().rg_blocks(3, 0)[0].encoding,
                Encoding::Const,
                "MB 0 of attrs_const_with_res must be Const (stored_len == 0) despite residual_count > 0"
            );
        }

        // 1. Full scan (exercises `resolve_and_materialize_single_mb_fused` when `mb_size == n`)
        //    + duplicate projections + `map_keys` (`skip_residual = true` on `attrs_fast`).
        let dup_proj = vec![0usize, 1, 1, 2, 3, 4, 4, 5, 5];
        let dup_schema = Arc::new(schema.project(&dup_proj).unwrap());
        let map_proj_fast = HashMap::from([(
            "attrs_fast".to_owned(),
            MapReadMode::Keys(vec!["svc".to_owned()]),
        )]);

        for (label, req, out_schema) in [
            (
                "full_scan",
                ScanRequest {
                    read_threads: 1,
                    ..ScanRequest::default()
                },
                Arc::clone(&schema),
            ),
            (
                "dup_proj_with_skip_residual",
                ScanRequest {
                    projection: Some(dup_proj.clone()),
                    map_projections: map_proj_fast.clone(),
                    read_threads: 1,
                    ..ScanRequest::default()
                },
                Arc::clone(&dup_schema),
            ),
            (
                "sparse_point_scan",
                ScanRequest {
                    predicates: vec![Predicate::new("id", ZonePred::Eq(ZoneValue::I64(64)))],
                    read_threads: 1,
                    ..ScanRequest::default()
                },
                Arc::clone(&schema),
            ),
        ] {
            let mut req8 = req.clone();
            req8.read_threads = 8;
            let b1 = concat_scanned_batches(&out_schema, &reader.scan(&req).unwrap());
            let b8 = concat_scanned_batches(&out_schema, &reader.scan(&req8).unwrap());
            assert_eq!(b1.num_rows(), b8.num_rows(), "{mode}/{label} rows");
            for ci in 0..out_schema.len() {
                let c1 = b1.column(ci).unwrap().materialize().unwrap();
                let c8 = b8.column(ci).unwrap().materialize().unwrap();
                assert_eq!(c1, c8, "{mode}/{label} col {ci} 1T vs 8T mismatch");
            }
        }

        // 2. Fused `take_rows` (both normal & duplicate `proj_indices`) across MB 0 and MB 1.
        let take_rows_list = [0u64, 1, 31, 63, 64, 65, 93, 127];
        for (label, proj_opt, out_schema) in [
            ("take_all", None, Arc::clone(&schema)),
            (
                "take_dup_proj",
                Some(dup_proj.as_slice()),
                Arc::clone(&dup_schema),
            ),
        ] {
            let t1 = concat_scanned_batches(
                &out_schema,
                &reader.take_rows(&take_rows_list, proj_opt, 1).unwrap(),
            );
            let t8 = concat_scanned_batches(
                &out_schema,
                &reader.take_rows(&take_rows_list, proj_opt, 8).unwrap(),
            );
            assert_eq!(t1.num_rows(), take_rows_list.len(), "{mode}/{label} rows");
            for ci in 0..out_schema.len() {
                assert_eq!(
                    t1.column(ci).unwrap().materialize().unwrap(),
                    t8.column(ci).unwrap().materialize().unwrap(),
                    "{mode}/{label} col {ci} 1T vs 8T mismatch"
                );
            }
        }
    }
}

#[test]
fn m35_1_cnf_or_substrings_and_unicode_ilike_ks_parity() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("name", PhysicalType::Utf8, true),
        FormatField::new("input", PhysicalType::Utf8, true),
        FormatField::new("output", PhysicalType::Utf8, true),
        FormatField::new("system_instructions", PhysicalType::Utf8, true),
    ])
    .unwrap();

    // Build 96 rows across 3 mini-blocks (MB 0: 0..32, MB 1: 32..64, MB 2: 64..96).
    // In MB 2, `input` is all-NULL (`ConstNull`) to prove `NULL OR true == true` even when
    // a disjunct's block is `ConstNull`!
    let n = 96usize;
    let mut ids = Vec::with_capacity(n);
    let mut names: Vec<Option<String>> = Vec::with_capacity(n);
    let mut inputs: Vec<Option<String>> = Vec::with_capacity(n);
    let mut outputs: Vec<Option<String>> = Vec::with_capacity(n);
    let mut sys_insts: Vec<Option<String>> = Vec::with_capacity(n);

    // Cross-chunk > 64 B needle spanning a CDC/JSON boundary.
    let cross_left = "CROSS_BOUNDARY_LEFT_SEGMENT_0123456789_ALPHA_";
    let cross_right = "_BETA_9876543210_CROSS_BOUNDARY_RIGHT_SEGMENT";
    let long_needle = format!("{cross_left}\"}},{{\"role\":\"assistant\",\"txt\":\"{cross_right}");
    assert!(long_needle.len() > 64);

    for r in 0..n {
        ids.push(r as i64);
        let name = match r {
            1 => Some("narrow_match_OMEGA_token".to_owned()),
            10 => Some("measure_300_\u{212A}elvin_temp".to_owned()), // U+212A Kelvin sign
            11 => Some("narrow_\u{017F}kip_token_here".to_owned()),  // U+017F Long s
            40 => Some("cnf_left_hit".to_owned()),
            _ => Some(format!("plain_span_{r}")),
        };
        let input = if r >= 64 {
            None // ConstNull mini-block!
        } else {
            match r {
                2 => Some("inline_input_OMEGA_hit".to_owned()), // inline (< 256 B)
                12 => Some(format!("payload_with_\u{212A}elvin_{}", "p".repeat(3_500))),
                41 => Some(format!("cnf_left_hit_payload_{}", "q".repeat(3_500))),
                _ => Some(format!("boring_input_{r}_{}", "a".repeat(3_000))),
            }
        };
        let output = match r {
            3 => Some(format!(
                "[{{\"role\":\"user\",\"txt\":\"{}_{cross_left}\"}},{{\"role\":\"assistant\",\"txt\":\"{cross_right}_{}\"}}]",
                "z".repeat(4_000),
                "w".repeat(4_000),
            )),
            4 => Some(format!("big_output_OMEGA_hit_{}", "m".repeat(3_500))),
            13 => Some(format!(
                "payload_with_\u{017F}kip_token_{}",
                "r".repeat(3_500)
            )),
            40 => Some(format!("cnf_right_hit_payload_{}", "t".repeat(3_500))),
            70 => None, // NULL alongside ConstNull input; matched via system_instructions
            _ => Some(format!("boring_output_{r}_{}", "b".repeat(3_000))),
        };
        let sys = match r {
            70 => Some(format!("sys_only_OMEGA_hit_{}", "s".repeat(3_500))),
            41 => Some("cnf_right_hit_inline".to_owned()),
            _ => None,
        };
        names.push(name);
        inputs.push(input);
        outputs.push(output);
        sys_insts.push(sys);
    }

    let make_opt_utf8 = |vals: &[Option<String>]| -> DecodedColumn {
        let mut bm = Bitmap::new_zeroed(vals.len());
        let slices: Vec<&str> = vals
            .iter()
            .enumerate()
            .map(|(i, v)| match v {
                Some(s) => {
                    let _ = bm.set(i, true);
                    s.as_str()
                }
                None => "",
            })
            .collect();
        let nulls = if bm.all_ones() { None } else { Some(bm) };
        DecodedColumn::Flat(
            DecodedFlatColumn::try_new(
                DecodedFlat::Utf8(Utf8Buffer::try_from_slices(slices).unwrap()),
                nulls,
            )
            .unwrap(),
        )
    };

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            make_opt_utf8(&names),
            make_opt_utf8(&inputs),
            make_opt_utf8(&outputs),
            make_opt_utf8(&sys_insts),
        ],
        n,
    )
    .unwrap();

    for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
        let mut opts = test_spans_write_options(profile);
        opts.sort_cols = vec![0];
        opts.row_group_size = n;
        opts.mini_block_size = 32;
        let (file_bytes, resolver_opt) = if profile == WriteProfile::L1Compact {
            let pack_id = [0xA1u8; 16];
            opts.pack_id = Some(pack_id);
            let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
            let mut fbytes = Vec::new();
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut fbytes),
                Arc::clone(&schema),
                opts,
                Some(&mut pb),
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
            let mut pbytes = Vec::new();
            pb.finish(&mut pbytes).unwrap();
            let mut resolver = InMemoryPackResolver::new();
            resolver.insert_bytes(pack_id, pbytes).unwrap();
            (fbytes, Some(Arc::new(resolver) as Arc<dyn PackResolver>))
        } else {
            let mut fbytes = Vec::new();
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut fbytes),
                Arc::clone(&schema),
                opts,
                None,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
            (fbytes, None)
        };

        let reader = Arc::new(
            CetraReader::open(Arc::new(SliceReader::new(file_bytes)), resolver_opt).unwrap(),
        );

        let collect_ids = |req: ScanRequest| -> Vec<i64> {
            let scan_batches = reader.scan(&req).unwrap();
            let mut iter = reader.scan_iter(req).unwrap();
            let mut iter_batches = Vec::new();
            while let Some(b) = iter.next_batch(None, None).unwrap() {
                iter_batches.push(b);
            }
            let extract = |batches: &[DecodedBatch]| -> Vec<i64> {
                let mut out = Vec::new();
                for b in batches {
                    let c = b.compact().unwrap();
                    let col = c.column(0).unwrap().materialize().unwrap();
                    let DecodedFlat::Int64(vs) = col.data() else {
                        unreachable!();
                    };
                    out.extend_from_slice(vs);
                }
                out
            };
            let s_ids = extract(&scan_batches);
            let i_ids = extract(&iter_batches);
            assert_eq!(s_ids, i_ids, "scan vs scan_iter mismatch for {profile:?}");
            s_ids
        };

        // 1. 4-way OR across narrow + inline + .ctpk + ConstNull MB (`NULL OR true == true`)!
        let req_4way = ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![
                SubstringQuery::ilike("name", "omega"),
                SubstringQuery::ilike("input", "omega"),
                SubstringQuery::ilike("output", "omega"),
                SubstringQuery::ilike("system_instructions", "omega"),
            ]],
            ..ScanRequest::default()
        };
        assert_eq!(collect_ids(req_4way), vec![1, 2, 4, 70]);

        // 2. > 64 B cross-chunk needle inside an OR clause!
        let req_long_or = ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![
                SubstringQuery::like("name", "NEVER_MATCHES_XYZ"),
                SubstringQuery::ilike("output", long_needle.to_lowercase()),
            ]],
            ..ScanRequest::default()
        };
        assert_eq!(collect_ids(req_long_or), vec![3]);

        // 3. Unicode ILIKE parity: ASCII "kelvin" matches U+212A "Kelvin" on BOTH narrow and .ctpk!
        let req_kelvin = ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![
                SubstringQuery::ilike("name", "kelvin"),
                SubstringQuery::ilike("input", "kelvin"),
            ]],
            ..ScanRequest::default()
        };
        assert_eq!(collect_ids(req_kelvin), vec![10, 12]);

        // 4. Unicode ILIKE parity: ASCII "skip_token" matches U+017F "ſkip_token" on BOTH narrow and .ctpk!
        let req_long_s = ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![
                SubstringQuery::ilike("name", "skip_token"),
                SubstringQuery::ilike("output", "skip_token"),
            ]],
            ..ScanRequest::default()
        };
        assert_eq!(collect_ids(req_long_s), vec![11, 13]);

        // 5. Multi-clause CNF: (name OR input) AND (output OR system_instructions)!
        let req_cnf = ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![
                vec![
                    SubstringQuery::like("name", "cnf_left_hit"),
                    SubstringQuery::like("input", "cnf_left_hit"),
                ],
                vec![
                    SubstringQuery::like("output", "cnf_right_hit"),
                    SubstringQuery::like("system_instructions", "cnf_right_hit"),
                ],
            ],
            ..ScanRequest::default()
        };
        assert_eq!(collect_ids(req_cnf), vec![40, 41]);

        // 6. Empty inner OR clause is FALSE (0 rows).
        let req_empty_clause = ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![]],
            ..ScanRequest::default()
        };
        assert!(collect_ids(req_empty_clause).is_empty());
    }
}

#[test]
fn m35_2_3vl_filter_expr_and_duplicate_map_key_first_match() {
    // Part A: Exact SQL 3-valued logic (`FilterExpr`) + zone-map pruning across multiple MBs.
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("a", PhysicalType::Int64, true),
        FormatField::new("b", PhysicalType::Int64, true),
    ])
    .unwrap();

    // 64 rows across 2 mini-blocks of 32:
    // MB 0 (rows 0..32): special 3VL truth-table rows at 0..6, rest are (1, 2)
    // MB 1 (rows 32..64): all non-null (100, 200) to exercise zone-map pruning on OR / NOT!
    let n = 64usize;
    let mut ids = Vec::with_capacity(n);
    let mut a_vals = Vec::with_capacity(n);
    let mut a_nulls = Bitmap::new_ones(n);
    let mut b_vals = Vec::with_capacity(n);
    let mut b_nulls = Bitmap::new_ones(n);

    let cases: [(Option<i64>, Option<i64>); 6] = [
        (None, Some(3)),    // row 0: (NULL, 3)
        (Some(1), Some(2)), // row 1: (1, 2)
        (Some(1), None),    // row 2: (1, NULL)
        (None, None),       // row 3: (NULL, NULL)
        (Some(5), Some(2)), // row 4: (5, 2)
        (Some(5), Some(3)), // row 5: (5, 3)
    ];
    for r in 0..n {
        ids.push(r as i64);
        let (av, bv) = if let Some(&pair) = cases.get(r) {
            pair
        } else if r < 32 {
            (Some(1), Some(2))
        } else {
            (Some(100), Some(200))
        };
        match av {
            Some(v) => a_vals.push(v),
            None => {
                a_vals.push(0);
                let _ = a_nulls.set(r, false);
            }
        }
        match bv {
            Some(v) => b_vals.push(v),
            None => {
                b_vals.push(0);
                let _ = b_nulls.set(r, false);
            }
        }
    }

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(a_vals), Some(a_nulls)).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(b_vals), Some(b_nulls)).unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.sort_cols = vec![0];
    opts.row_group_size = n;
    opts.mini_block_size = 32;
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let reader = Arc::new(CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap());

    let run_expr = |expr: FilterExpr| -> Vec<i64> {
        let req = ScanRequest {
            projection: Some(vec![0]),
            filter_exprs: vec![expr],
            ..ScanRequest::default()
        };
        let extract = |batches: &[DecodedBatch]| -> Vec<i64> {
            let mut out = Vec::new();
            for b in batches {
                let c = b.compact().unwrap();
                let col = c.column(0).unwrap().materialize().unwrap();
                let DecodedFlat::Int64(vs) = col.data() else {
                    unreachable!();
                };
                out.extend_from_slice(vs);
            }
            out
        };
        let s = extract(&reader.scan(&req).unwrap());
        let mut iter = reader.scan_iter(req).unwrap();
        let mut ib = Vec::new();
        while let Some(b) = iter.next_batch(None, None).unwrap() {
            ib.push(b);
        }
        let i = extract(&ib);
        assert_eq!(s, i);
        s
    };

    let a_eq_1 = FilterExpr::Pred(Predicate::new("a", ZonePred::Eq(ZoneValue::I64(1))));
    let b_eq_2 = FilterExpr::Pred(Predicate::new("b", ZonePred::Eq(ZoneValue::I64(2))));

    // NOT (a = 1 AND b = 2):
    // row 0 (NULL, 3): NULL AND FALSE = FALSE -> NOT FALSE = TRUE!
    // row 1 (1, 2): TRUE AND TRUE = TRUE -> FALSE
    // row 2 (1, NULL): TRUE AND NULL = NULL -> NULL (filtered!)
    // row 3 (NULL, NULL): NULL -> NULL (filtered!)
    // row 4 (5, 2): FALSE AND TRUE = FALSE -> TRUE
    // row 5 (5, 3): FALSE AND FALSE = FALSE -> TRUE
    // rows 6..32 (1, 2): FALSE
    // rows 32..64 (100, 200): TRUE
    let not_and = run_expr(FilterExpr::Not(Box::new(FilterExpr::And(vec![
        a_eq_1.clone(),
        b_eq_2.clone(),
    ]))));
    let mut expected_not_and = vec![0i64, 4, 5];
    expected_not_and.extend(32i64..64);
    assert_eq!(not_and, expected_not_and);

    // NOT (a = 1 OR b = 2):
    // row 0 (NULL, 3): NULL OR FALSE = NULL -> NOT NULL = NULL (filtered!)
    // row 5 (5, 3): FALSE OR FALSE = FALSE -> TRUE!
    // rows 32..64 (100, 200): TRUE!
    let not_or = run_expr(FilterExpr::Not(Box::new(FilterExpr::Or(vec![
        a_eq_1, b_eq_2,
    ]))));
    let mut expected_not_or = vec![5i64];
    expected_not_or.extend(32i64..64);
    assert_eq!(not_or, expected_not_or);

    // OR across zone-map ranges: (a = 5 OR b = 200) -> rows 4, 5, and 32..64
    let or_zm = run_expr(FilterExpr::Or(vec![
        FilterExpr::Pred(Predicate::new("a", ZonePred::Eq(ZoneValue::I64(5)))),
        FilterExpr::Pred(Predicate::new("b", ZonePred::Eq(ZoneValue::I64(200)))),
    ]));
    let mut expected_or_zm = vec![4i64, 5];
    expected_or_zm.extend(32i64..64);
    assert_eq!(or_zm, expected_or_zm);

    // Non-invertible leaf under NOT: NOT (a IN (1, 100)) -> must NOT wrongly prune MB 0 or MB 1,
    // matching rows 4 and 5 (and excluding NULL rows 0, 3 and 1/100 rows!).
    let not_in = run_expr(FilterExpr::Not(Box::new(FilterExpr::Pred(Predicate::new(
        "a",
        ZonePred::In(vec![ZoneValue::I64(1), ZoneValue::I64(100)]),
    )))));
    assert_eq!(not_in, vec![4, 5]);

    // NOT (a IS NULL) == a IS NOT NULL (all non-null `a` rows: 1, 2, 4..64).
    let not_is_null = run_expr(FilterExpr::Not(Box::new(FilterExpr::Pred(Predicate::new(
        "a",
        ZonePred::IsNull,
    )))));
    let mut expected_not_null = vec![1i64, 2];
    expected_not_null.extend(4i64..64);
    assert_eq!(not_is_null, expected_not_null);

    // Part B: Duplicate map key first-match parity (unshredded L0Fast AND shredded L1Compact).
    let map_schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("attributes", PhysicalType::map_utf8(), true),
    ])
    .unwrap();
    let m_n = 32usize;
    let m_ids: Vec<i64> = (0..m_n as i64).collect();
    let mut m_offs = vec![0u32];
    let mut m_keys = Vec::new();
    let mut m_vals = Vec::new();
    let mut m_val_valid = Vec::new();
    for r in 0..m_n {
        match r {
            0 => {
                // Duplicate key: first is "first", second is "second" -> MUST match "first"!
                m_keys.extend(["k", "k"]);
                m_vals.extend(["first", "second"]);
                m_val_valid.extend([true, true]);
            }
            1 => {
                // Duplicate key: first is "second", second is "first" -> MUST match "second", NOT "first"!
                m_keys.extend(["k", "k"]);
                m_vals.extend(["second", "first"]);
                m_val_valid.extend([true, true]);
            }
            2 => {
                // Duplicate key: first is SQL NULL, second is "first" -> MUST be NULL!
                m_keys.extend(["k", "k"]);
                m_vals.extend(["", "first"]);
                m_val_valid.extend([false, true]);
            }
            _ => {
                // Non-duplicate rows so "k" reaches high coverage and gets shredded in L1Compact!
                m_keys.push("k");
                m_vals.push("other");
                m_val_valid.push(true);
            }
        }
        m_offs.push(m_keys.len() as u32);
    }
    let map_data = MapUtf8Buffer::try_new(
        m_offs,
        RawUtf8Buffer::try_from_slices(m_keys).unwrap(),
        RawUtf8Buffer::try_from_slices(m_vals).unwrap(),
        Some(Bitmap::from_bools(&m_val_valid)),
    )
    .unwrap();
    let map_batch = DecodedBatch::try_new_all(
        Arc::clone(&map_schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(m_ids), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::MapUtf8(Box::new(map_data)), None).unwrap(),
            ),
        ],
        m_n,
    )
    .unwrap();

    for profile in [WriteProfile::L0Fast, WriteProfile::L1Compact] {
        let mut m_opts = test_spans_write_options(profile);
        m_opts.sort_cols = vec![0];
        let mut buf = Vec::new();
        let mut mw = CetraWriter::new(
            std::io::Cursor::new(&mut buf),
            Arc::clone(&map_schema),
            m_opts,
            None,
        )
        .unwrap();
        mw.write_batch(&map_batch).unwrap();
        mw.finish().unwrap();
        let mr = CetraReader::open(Arc::new(SliceReader::new(buf)), None).unwrap();
        if profile == WriteProfile::L1Compact {
            assert!(
                !mr.meta().schema_meta.shredded_maps.is_empty(),
                "expected attributes to be shredded in L1Compact"
            );
        }

        let extract_ids = |req: &ScanRequest| -> Vec<i64> {
            let mut out = Vec::new();
            for b in mr.scan(req).unwrap() {
                let c = b.compact().unwrap();
                let col = c.column(0).unwrap().materialize().unwrap();
                let DecodedFlat::Int64(vs) = col.data() else {
                    unreachable!();
                };
                out.extend_from_slice(vs);
            }
            out
        };

        // `attributes['k'] = 'first'` -> ONLY row 0!
        let eq_first = extract_ids(&ScanRequest {
            projection: Some(vec![0]),
            predicates: vec![Predicate::map_key(
                "attributes",
                "k",
                ZonePred::Eq(ZoneValue::Bytes(b"first".to_vec())),
            )],
            ..ScanRequest::default()
        });
        assert_eq!(eq_first, vec![0], "first-match failed for {profile:?}");

        // `attributes['k'] IS NULL` -> ONLY row 2!
        let is_null = extract_ids(&ScanRequest {
            projection: Some(vec![0]),
            predicates: vec![Predicate::map_key("attributes", "k", ZonePred::IsNull)],
            ..ScanRequest::default()
        });
        assert_eq!(is_null, vec![2], "null first-match failed for {profile:?}");

        // 3VL `NOT (attributes['k'] = 'first')` -> rows 1 and 3..32 (excludes row 0 TRUE and row 2 NULL)!
        let not_eq_first = extract_ids(&ScanRequest {
            projection: Some(vec![0]),
            filter_exprs: vec![FilterExpr::Not(Box::new(FilterExpr::Pred(
                Predicate::map_key(
                    "attributes",
                    "k",
                    ZonePred::Eq(ZoneValue::Bytes(b"first".to_vec())),
                ),
            )))],
            ..ScanRequest::default()
        });
        let mut expected_not = vec![1i64];
        expected_not.extend(3i64..m_n as i64);
        assert_eq!(
            not_eq_first, expected_not,
            "3VL map NOT failed for {profile:?}"
        );
    }
}

#[test]
fn m35_3_rg_indices_and_custom_task_executor_dispatch() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingExecutor {
        threads: usize,
        batch_calls: Arc<AtomicUsize>,
        task_count: Arc<AtomicUsize>,
    }

    impl TaskExecutor for CountingExecutor {
        fn max_threads(&self) -> usize {
            self.threads
        }

        fn run_batch(
            &self,
            tasks: Vec<Box<dyn FnOnce() + Send + 'static>>,
        ) -> Result<(), FormatError> {
            self.batch_calls.fetch_add(1, Ordering::SeqCst);
            self.task_count.fetch_add(tasks.len(), Ordering::SeqCst);
            std::thread::scope(|s| {
                let handles: Vec<_> = tasks.into_iter().map(|t| s.spawn(t)).collect();
                for h in handles {
                    h.join().map_err(|_| FormatError::Corrupt {
                        reason: "counting executor worker panicked",
                    })?;
                }
                Ok(())
            })
        }
    }

    let schema = make_spans_schema();
    // Use >= MIN_PARALLEL_RG_ROWS (1_024) per RG so the writer engages its parallel RG encode path.
    let rg_len = 1_024usize;
    let b0 = make_spans_batch(&schema, 0, rg_len);
    let b1 = make_spans_batch(&schema, rg_len, rg_len);
    let b2 = make_spans_batch(&schema, rg_len * 2, rg_len);

    let write_batches = Arc::new(AtomicUsize::new(0));
    let write_tasks = Arc::new(AtomicUsize::new(0));
    let write_exec: Arc<dyn TaskExecutor> = Arc::new(CountingExecutor {
        threads: 4,
        batch_calls: Arc::clone(&write_batches),
        task_count: Arc::clone(&write_tasks),
    });

    let pack_id = [0x33u8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.sort_cols = vec![2]; // start_time
    opts.row_group_size = rg_len;
    opts.mini_block_size = 256;
    opts.write_threads = 4;
    opts.pack_id = Some(pack_id);
    opts.executor = Some(write_exec);

    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut file_bytes = Vec::new();
    let mut writer = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        Some(&mut pb),
    )
    .unwrap();
    writer.write_batch(&b0).unwrap();
    writer.write_batch(&b1).unwrap();
    writer.write_batch(&b2).unwrap();
    writer.finish().unwrap();
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    assert!(
        write_batches.load(Ordering::SeqCst) > 0 && write_tasks.load(Ordering::SeqCst) > 0,
        "CetraWriter must dispatch parallel work onto the custom TaskExecutor"
    );

    let mut resolver = InMemoryPackResolver::new();
    resolver.insert_bytes(pack_id, pack_bytes).unwrap();
    let read_batches = Arc::new(AtomicUsize::new(0));
    let read_tasks = Arc::new(AtomicUsize::new(0));
    let read_exec: Arc<dyn TaskExecutor> = Arc::new(CountingExecutor {
        threads: 4,
        batch_calls: Arc::clone(&read_batches),
        task_count: Arc::clone(&read_tasks),
    });

    let reader = Arc::new(
        CetraReader::open(
            Arc::new(SliceReader::new(file_bytes)),
            Some(Arc::new(resolver)),
        )
        .unwrap()
        .with_executor(Arc::clone(&read_exec)),
    );
    assert_eq!(reader.meta().rg_dir.len(), 3);

    // 1. `rg_indices: Some(vec![1])` returns ONLY RG 1's rows and dispatches on `read_exec`.
    let rg1_req = ScanRequest {
        rg_indices: Some(vec![1]),
        read_threads: 4,
        ..ScanRequest::default()
    };
    let rg1_scan = reader.scan(&rg1_req).unwrap();
    let rg1_rows: usize = rg1_scan.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(rg1_rows, rg_len);
    assert!(
        read_batches.load(Ordering::SeqCst) > 0,
        "CetraReader::scan must dispatch parallel work onto the custom TaskExecutor"
    );

    // Parity with `scan_iter` and `rg_indices: Some(vec![])` empty subset.
    let mut iter = reader.scan_iter(rg1_req).unwrap();
    let mut iter_rows = 0usize;
    while let Some(b) = iter.next_batch(None, None).unwrap() {
        iter_rows += b.num_rows();
    }
    assert_eq!(iter_rows, rg_len);

    let empty_req = ScanRequest {
        rg_indices: Some(vec![]),
        ..ScanRequest::default()
    };
    assert!(reader.scan(&empty_req).unwrap().is_empty());
    let mut empty_iter = reader.scan_iter(empty_req).unwrap();
    assert!(empty_iter.next_batch(None, None).unwrap().is_none());

    // Per-request executor override takes precedence over reader's executor.
    let req_batches = Arc::new(AtomicUsize::new(0));
    let req_tasks = Arc::new(AtomicUsize::new(0));
    let req_exec: Arc<dyn TaskExecutor> = Arc::new(CountingExecutor {
        threads: 4,
        batch_calls: Arc::clone(&req_batches),
        task_count: Arc::clone(&req_tasks),
    });
    let override_req = ScanRequest {
        read_threads: 4,
        executor: Some(req_exec),
        ..ScanRequest::default()
    };
    let all = reader.scan(&override_req).unwrap();
    assert_eq!(
        all.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        rg_len * 3
    );
    assert!(
        req_batches.load(Ordering::SeqCst) > 0,
        "ScanRequest::executor override must receive parallel scan tasks"
    );
}

#[test]
fn m35_4_shredded_subcol_null_count_and_map_read_mode_keys_only() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("attributes", PhysicalType::map_utf8(), true),
    ])
    .unwrap();

    // 4 mini-blocks of 32 rows = 128 rows:
    // - MB 0 (0..32):
    //     * `always_present`: present on ALL 32 rows (even row 0 has SQL NULL value -> still in_map=1!)
    //     * `always_absent`: ABSENT on ALL 32 rows (present on MB 1..2 so it gets promoted!)
    //     * `mixed_key`: present on even rows only (16 of 32)
    //     * `rare_key`: present only on row 5 (stays in residual)
    // - MB 1 (32..64):
    //     * `always_present`, `always_absent`, `mixed_key` present on most rows;
    //     * row 32 is SQL NULL map; row 33 is empty `{}` map; row 34 has duplicate `always_present` (spills to residual!)
    // - MB 2 (64..96):
    //     * `always_present` and `always_absent` present on all rows (high overall coverage -> both promoted!)
    // - MB 3 (96..128):
    //     * ALL 32 rows are SQL NULL map (`ConstNull` residual block!)
    let n = 128usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let mut row_nulls = Bitmap::new_ones(n);
    let mut map_offs = vec![0u32];
    let mut map_keys: Vec<String> = Vec::new();
    let mut map_vals: Vec<String> = Vec::new();
    let mut val_valid: Vec<bool> = Vec::new();

    // Reference expected key sets per row (None = SQL NULL map, Some(sorted keys) = non-null map).
    let mut expected_keys: Vec<Option<Vec<String>>> = Vec::with_capacity(n);

    for r in 0..n {
        if r == 32 || r >= 96 {
            let _ = row_nulls.set(r, false);
            map_offs.push(map_keys.len() as u32);
            expected_keys.push(None);
            continue;
        }
        if r == 33 {
            // Non-NULL empty `{}` map.
            map_offs.push(map_keys.len() as u32);
            expected_keys.push(Some(Vec::new()));
            continue;
        }
        let mut row_ks: Vec<String> = Vec::new();
        if r < 32 {
            // MB 0
            map_keys.push("always_present".to_owned());
            if r == 0 {
                // Present key with SQL NULL value -> in_map=1!
                map_vals.push(String::new());
                val_valid.push(false);
            } else {
                map_vals.push(format!("huge_value_always_present_{r}_{}", "v".repeat(64)));
                val_valid.push(true);
            }
            row_ks.push("always_present".to_owned());
            if r % 2 == 0 {
                map_keys.push("mixed_key".to_owned());
                map_vals.push(format!("mixed_val_{r}_{}", "m".repeat(48)));
                val_valid.push(true);
                row_ks.push("mixed_key".to_owned());
            }
            if r == 5 {
                map_keys.push("rare_key".to_owned());
                map_vals.push("rare_secret_value".to_owned());
                val_valid.push(true);
                row_ks.push("rare_key".to_owned());
            }
        } else if r < 64 {
            // MB 1
            if r == 34 {
                // Duplicate promoted key spills to residual.
                map_keys.push("always_present".to_owned());
                map_vals.push("dup_1".to_owned());
                val_valid.push(true);
                map_keys.push("always_present".to_owned());
                map_vals.push("dup_2".to_owned());
                val_valid.push(true);
                row_ks.push("always_present".to_owned());
                row_ks.push("always_present".to_owned());
            } else {
                map_keys.push("always_present".to_owned());
                map_vals.push(format!("mb1_ap_{r}"));
                val_valid.push(true);
                row_ks.push("always_present".to_owned());
            }
            map_keys.push("always_absent".to_owned());
            map_vals.push(format!("mb1_aa_{r}_{}", "a".repeat(64)));
            val_valid.push(true);
            row_ks.push("always_absent".to_owned());
            map_keys.push("mixed_key".to_owned());
            map_vals.push(format!("mb1_mk_{r}"));
            val_valid.push(true);
            row_ks.push("mixed_key".to_owned());
        } else {
            // MB 2 (64..96)
            map_keys.push("always_present".to_owned());
            map_vals.push(format!("mb2_ap_{r}"));
            val_valid.push(true);
            row_ks.push("always_present".to_owned());
            map_keys.push("always_absent".to_owned());
            map_vals.push(format!("mb2_aa_{r}"));
            val_valid.push(true);
            row_ks.push("always_absent".to_owned());
            map_keys.push("mixed_key".to_owned());
            map_vals.push(format!("mb2_mk_{r}"));
            val_valid.push(true);
            row_ks.push("mixed_key".to_owned());
        }
        row_ks.sort();
        expected_keys.push(Some(row_ks));
        map_offs.push(map_keys.len() as u32);
    }

    let map_data = MapUtf8Buffer::try_new(
        map_offs,
        RawUtf8Buffer::try_from_slices(map_keys.iter().map(String::as_str)).unwrap(),
        RawUtf8Buffer::try_from_slices(map_vals.iter().map(String::as_str)).unwrap(),
        Some(Bitmap::from_bools(&val_valid)),
    )
    .unwrap();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::MapUtf8(Box::new(map_data)),
                    Some(row_nulls),
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let verify_keys_only_batches = |batches: &[DecodedBatch], row_offset: usize, count: usize| {
        let out = concat_scanned_batches(&schema, batches);
        assert_eq!(out.num_rows(), count);
        let col = out.column(1).unwrap().materialize().unwrap();
        let DecodedFlat::MapUtf8(m) = col.data() else {
            unreachable!();
        };
        let offsets = m.offsets();
        let keys = m.keys();
        let vals = m.values();
        let col_nulls = col.nulls();
        for local_r in 0..count {
            let global_r = row_offset + local_r;
            let is_null = col_nulls.is_some_and(|bm| !bm.get(local_r));
            match &expected_keys[global_r] {
                None => assert!(is_null, "row {global_r} must be SQL NULL map"),
                Some(exp_ks) => {
                    assert!(!is_null, "row {global_r} must be non-NULL map");
                    let s = offsets[local_r] as usize;
                    let e = offsets[local_r + 1] as usize;
                    let mut got_ks: Vec<String> = Vec::with_capacity(e - s);
                    for idx in s..e {
                        got_ks.push(
                            std::str::from_utf8(
                                crate::codec::utf8_bytes_at(keys.offsets(), keys.bytes(), idx)
                                    .unwrap(),
                            )
                            .unwrap()
                            .to_owned(),
                        );
                        // Every value in `MapReadMode::KeysOnly` is empty `""` placeholder.
                        assert_eq!(
                            crate::codec::utf8_bytes_at(vals.offsets(), vals.bytes(), idx).unwrap(),
                            b"",
                            "KeysOnly must emit empty string placeholder values"
                        );
                    }
                    got_ks.sort();
                    assert_eq!(
                        &got_ks, exp_ks,
                        "KeysOnly key set mismatch at row {global_r}"
                    );
                }
            }
        }
    };

    // Test L1Compact with BOTH 1T and parallel writes, AND L0Fast (unshredded Plain map).
    for (profile, write_threads) in [
        (WriteProfile::L1Compact, 1usize),
        (WriteProfile::L1Compact, 4usize),
        (WriteProfile::L0Fast, 1usize),
    ] {
        let mut opts = test_spans_write_options(profile);
        opts.sort_cols = vec![0];
        opts.row_group_size = n;
        opts.mini_block_size = 32;
        opts.write_threads = write_threads;
        let mut buf = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut buf),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();

        let s3 = Arc::new(SimulatedS3Reader::new(
            Arc::new(SliceReader::new(buf)),
            SimulatedS3Config::default(),
        ));
        let reader =
            Arc::new(CetraReader::open(Arc::clone(&s3) as Arc<dyn RangeReader>, None).unwrap());

        if profile == WriteProfile::L1Compact {
            let sm = &reader.meta().schema_meta.shredded_maps[0];
            let ap = sm.keys.iter().find(|k| k.key == "always_present").unwrap();
            let aa = sm.keys.iter().find(|k| k.key == "always_absent").unwrap();
            let mk = sm.keys.iter().find(|k| k.key == "mixed_key").unwrap();

            // Verify exact `BlockEntry.null_count` (absent-from-subcol count) on MB 0!
            let ap_blk0 = reader.meta().rg_blocks(ap.sub_col_idx as usize, 0)[0];
            let aa_blk0 = reader.meta().rg_blocks(aa.sub_col_idx as usize, 0)[0];
            let mk_blk0 = reader.meta().rg_blocks(mk.sub_col_idx as usize, 0)[0];
            assert_eq!(
                ap_blk0.null_count, 0,
                "always_present must have null_count=0 on MB 0 (wt={write_threads})"
            );
            assert_eq!(
                aa_blk0.null_count, 32,
                "always_absent must have null_count=32 on MB 0 (wt={write_threads})"
            );
            assert_eq!(
                mk_blk0.null_count, 16,
                "mixed_key must have null_count=16 on MB 0 (wt={write_threads})"
            );

            // Scan ONLY MB 0 (id BETWEEN 0 AND 31) in Full vs KeysOnly mode and prove 0-byte
            // skip of `always_present` (null_count==0) and `always_absent` (null_count==32)!
            let mb0_full_req = ScanRequest {
                projection: Some(vec![0, 1]),
                predicates: vec![Predicate::new(
                    "id",
                    ZonePred::Between(ZoneValue::I64(0), ZoneValue::I64(31)),
                )],
                ..ScanRequest::default()
            };
            s3.reset_counters();
            let _ = reader.scan(&mb0_full_req).unwrap();
            let full_bytes = s3.counters().bytes_requested;

            let mb0_keys_only_req = ScanRequest {
                projection: Some(vec![0, 1]),
                predicates: vec![Predicate::new(
                    "id",
                    ZonePred::Between(ZoneValue::I64(0), ZoneValue::I64(31)),
                )],
                ..ScanRequest::default()
            }
            .with_map_mode("attributes", MapReadMode::KeysOnly);
            s3.reset_counters();
            let ko_mb0 = reader.scan(&mb0_keys_only_req).unwrap();
            let ko_bytes = s3.counters().bytes_requested;

            let skipped_bytes = u64::from(ap_blk0.stored_len) + u64::from(aa_blk0.stored_len);
            assert!(skipped_bytes > 0);
            assert!(
                ko_bytes + skipped_bytes <= full_bytes + 64,
                "KeysOnly must skip reading always_present & always_absent subcols (ko={ko_bytes}, full={full_bytes}, skipped={skipped_bytes})"
            );
            verify_keys_only_batches(&ko_mb0, 0, 32);
        }

        // Full-file KeysOnly verification (all 4 MBs including ConstNull MB 3, NULL row, `{}` row,
        // duplicate key row, and rare residual key row) across scan, scan_iter, and 4T!
        for read_threads in [1usize, 4usize] {
            let req = ScanRequest {
                read_threads,
                ..ScanRequest::default()
            }
            .with_map_mode("attributes", MapReadMode::KeysOnly);
            let scanned = reader.scan(&req).unwrap();
            verify_keys_only_batches(&scanned, 0, n);

            let mut iter = reader.scan_iter(req).unwrap();
            let mut streamed = Vec::new();
            while let Some(b) = iter.next_batch(None, None).unwrap() {
                streamed.push(b);
            }
            verify_keys_only_batches(&streamed, 0, n);
        }
    }
}

#[test]
fn m35_5_take_rows_with_limits_cancel_and_reservation_oom_rollback() {
    use crate::hooks::{AtomicCancelFlag, CancelFlag, FixedMemoryBudget, MemoryBudget};

    let schema = make_spans_schema();
    let b0 = make_spans_batch(&schema, 0, 128);
    let b1 = make_spans_batch(&schema, 128, 128);

    let pack_id = [0x55u8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.sort_cols = vec![2];
    opts.row_group_size = 128;
    opts.mini_block_size = 32;
    opts.pack_id = Some(pack_id);
    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        Some(&mut pb),
    )
    .unwrap();
    w.write_batch(&b0).unwrap();
    w.write_batch(&b1).unwrap();
    w.finish().unwrap();
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    let s3 = Arc::new(SimulatedS3Reader::new(
        Arc::new(SliceReader::new(file_bytes)),
        SimulatedS3Config::default(),
    ));
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert_bytes(pack_id, pack_bytes).unwrap();
    let reader = CetraReader::open(
        Arc::clone(&s3) as Arc<dyn RangeReader>,
        Some(Arc::new(resolver)),
    )
    .unwrap();

    let indices = [0u64, 5, 33, 127, 128, 160, 255];

    // 1. Pre-cancelled CancelFlag returns Cancelled with 0 extra GETs and untouched MemoryBudget.
    let mut res = FixedMemoryBudget::new(64 * 1024 * 1024);
    res.try_grow(64).unwrap();
    let before = res.size();
    s3.reset_counters();
    let pre_cancel_flag = AtomicCancelFlag::new();
    pre_cancel_flag.cancel();
    let pre_cancel: Arc<dyn CancelFlag> = Arc::new(pre_cancel_flag);
    let err = reader
        .take_rows_with_limits(&indices, None, 1, Some(&pre_cancel), Some(&mut res))
        .unwrap_err();
    assert!(matches!(err, FormatError::Cancelled));
    assert_eq!(s3.counters().gets, 0);
    assert_eq!(res.size(), before);

    // 2. Normal execution reserves exact sum of batch.memory_bytes() and matches take_rows.
    let batches = reader
        .take_rows_with_limits(&indices, Some(&[2, 3, 15]), 2, None, Some(&mut res))
        .unwrap();
    let expected_mem: usize = batches.iter().map(DecodedBatch::memory_bytes).sum();
    assert!(expected_mem > 0);
    assert_eq!(res.size(), before + expected_mem);
    let plain = reader.take_rows(&indices, Some(&[2, 3, 15]), 1).unwrap();
    assert_eq!(
        batches.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        indices.len()
    );
    assert_eq!(
        batches.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        plain.iter().map(DecodedBatch::num_rows).sum::<usize>()
    );
    res.shrink(expected_mem);
    assert_eq!(res.size(), before);

    // 3. OOM rollback: tiny budget rejects try_grow -> FormatError::MemoryExceeded with full rollback!
    let mut tiny_res = FixedMemoryBudget::new(256);
    tiny_res.try_grow(32).unwrap();
    let tiny_before = tiny_res.size();
    let oom_err = reader
        .take_rows_with_limits(&indices, None, 1, None, Some(&mut tiny_res))
        .unwrap_err();
    assert!(matches!(oom_err, FormatError::MemoryExceeded));
    assert_eq!(tiny_res.size(), tiny_before);

    // 4. Empty & out-of-bounds indices leave MemoryBudget unchanged.
    let empty = reader
        .take_rows_with_limits(&[999_999], None, 1, None, Some(&mut tiny_res))
        .unwrap();
    assert!(empty.is_empty());
    assert_eq!(tiny_res.size(), tiny_before);
}

#[test]
fn m35_m1_multiframe_stpk_search_dispatches_on_task_executor() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingExecutor {
        threads: usize,
        batch_calls: Arc<AtomicUsize>,
    }

    impl TaskExecutor for CountingExecutor {
        fn max_threads(&self) -> usize {
            self.threads
        }

        fn run_batch(
            &self,
            tasks: Vec<Box<dyn FnOnce() + Send + 'static>>,
        ) -> Result<(), FormatError> {
            self.batch_calls.fetch_add(1, Ordering::SeqCst);
            std::thread::scope(|s| {
                let handles: Vec<_> = tasks.into_iter().map(|t| s.spawn(t)).collect();
                for h in handles {
                    h.join().map_err(|_| FormatError::Corrupt {
                        reason: "counting executor worker panicked",
                    })?;
                }
                Ok(())
            })
        }
    }

    // Build a single-MB file whose `.ctpk` pack has >= 6 compressed frames (all matching
    // trigram prefix `"COMMON_FRAME_TOK"` so every frame survives trigram pruning and triggers
    // parallel multi-frame `.ctpk` decompression with `read_threads = 4`).
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let n = 32usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let inputs: Vec<String> = (0..n)
        .map(|i| {
            // Distinct 8 KiB payloads so CDC produces >= 16 compressed frames at 16 KiB/frame.
            let mut body = format!("COMMON_FRAME_TOK_row_{i:03}_");
            if i % 8 == 0 {
                body.push_str("TARGET_MATCH_MARKER_");
            }
            let filler_ch = (b'a' + (i as u8 % 26)) as char;
            for j in 0..512 {
                body.push(filler_ch);
                body.push_str(&format!("{:02x}", (i * 31 + j * 17) & 0xff));
            }
            body
        })
        .collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let pack_id = [0xD1u8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.sort_cols = vec![0];
    opts.row_group_size = n;
    opts.mini_block_size = n; // 1 MB so Phase-1 MB loop stays sequential and ONLY .ctpk search fans out
    opts.pack_id = Some(pack_id);
    let mut pb = ChunkPackBuilder::new(
        pack_id,
        PackWriteOptions {
            codec: Codec::Lz4,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            ..PackWriteOptions::default()
        },
    );
    let mut file_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        Some(&mut pb),
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();
    let pack = Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(pack_bytes))).unwrap());
    assert!(
        pack.toc().frames.len() >= 4,
        "expected >= 4 compressed frames, got {}",
        pack.toc().frames.len()
    );

    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_id, pack);
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes)),
        Some(Arc::new(resolver)),
    )
    .unwrap();

    // Test BOTH non-retained path (projection = [0]) AND retained path (projection = [0, 1]),
    // both of which use `scan_frames_parallel_static_cancellable`.
    for (label, proj) in [("non_retained", vec![0]), ("retained", vec![0, 1])] {
        let calls = Arc::new(AtomicUsize::new(0));
        let exec: Arc<dyn TaskExecutor> = Arc::new(CountingExecutor {
            threads: 4,
            batch_calls: Arc::clone(&calls),
        });
        let req = ScanRequest {
            projection: Some(proj),
            substrings: vec![vec![SubstringQuery::like("input", "COMMON_FRAME_TOK_row_")]],
            read_threads: 4,
            executor: Some(exec),
            ..ScanRequest::default()
        };
        let batches = reader.scan(&req).unwrap();
        let rows: usize = batches.iter().map(DecodedBatch::num_rows).sum();
        assert_eq!(rows, n, "{label} row count mismatch");
        assert!(
            calls.load(Ordering::SeqCst) > 0,
            "M1 ({label}): multi-frame .ctpk parallel substring search must dispatch onto TaskExecutor"
        );
    }
}

#[test]
fn m35_m1_phase1_map_key_filter_with_phase2_keys_only_projection() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("attributes", PhysicalType::map_utf8(), true),
    ])
    .unwrap();

    let n = 64usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let mut row_nulls = Bitmap::new_ones(n);
    let mut map_offs = vec![0u32];
    let mut map_keys: Vec<String> = Vec::new();
    let mut map_vals: Vec<String> = Vec::new();
    for r in 0..n {
        if r == 62 {
            let _ = row_nulls.set(r, false);
            map_offs.push(map_keys.len() as u32);
            continue;
        }
        if r == 63 {
            // Empty `{}` map
            map_offs.push(map_keys.len() as u32);
            continue;
        }
        map_keys.push("env".to_owned());
        map_vals.push(if r % 4 == 0 { "prod" } else { "dev" }.to_owned());
        map_keys.push("svc".to_owned());
        map_vals.push(format!("svc-{}", r % 3));
        if r == 4 || r == 12 {
            map_keys.push("rare_flag".to_owned());
            map_vals.push("enabled".to_owned());
        }
        map_offs.push(map_keys.len() as u32);
    }
    let map_data = MapUtf8Buffer::try_new(
        map_offs,
        RawUtf8Buffer::try_from_slices(map_keys.iter().map(String::as_str)).unwrap(),
        RawUtf8Buffer::try_from_slices(map_vals.iter().map(String::as_str)).unwrap(),
        None,
    )
    .unwrap();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::MapUtf8(Box::new(map_data)),
                    Some(row_nulls),
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    for profile in [WriteProfile::L1Compact, WriteProfile::L0Fast] {
        let mut opts = test_spans_write_options(profile);
        opts.sort_cols = vec![0];
        opts.row_group_size = n;
        opts.mini_block_size = 32;
        let mut buf = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut buf),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();

        let reader = Arc::new(CetraReader::open(Arc::new(SliceReader::new(buf)), None).unwrap());
        if profile == WriteProfile::L1Compact {
            assert!(!reader.meta().schema_meta.shredded_maps.is_empty());
        }

        // Case 1: Phase-1 promoted key filter (`env = 'prod'`) + Phase-2 `KeysOnly` on same map col!
        let req_promoted = ScanRequest {
            projection: Some(vec![0, 1]),
            predicates: vec![Predicate::map_key(
                "attributes",
                "env",
                ZonePred::Eq(ZoneValue::Bytes(b"prod".to_vec())),
            )],
            ..ScanRequest::default()
        }
        .with_map_mode("attributes", MapReadMode::KeysOnly);

        // Case 2: Phase-1 residual key filter (`rare_flag = 'enabled'`) + Phase-2 `KeysOnly` on same map col!
        let req_residual = ScanRequest {
            projection: Some(vec![0, 1]),
            predicates: vec![Predicate::map_key(
                "attributes",
                "rare_flag",
                ZonePred::Eq(ZoneValue::Bytes(b"enabled".to_vec())),
            )],
            ..ScanRequest::default()
        }
        .with_map_mode("attributes", MapReadMode::KeysOnly);

        for (label, req, exp_ids) in [
            (
                "promoted_key_filter",
                req_promoted,
                (0..62i64).filter(|r| r % 4 == 0).collect::<Vec<_>>(),
            ),
            ("residual_key_filter", req_residual, vec![4i64, 12]),
        ] {
            let scanned = reader.scan(&req).unwrap();
            let mut iter = reader.scan_iter(req).unwrap();
            let mut streamed = Vec::new();
            while let Some(b) = iter.next_batch(None, None).unwrap() {
                streamed.push(b);
            }
            for (mode, batches) in [("scan", &scanned), ("scan_iter", &streamed)] {
                let out = concat_scanned_batches(&schema, batches);
                let id_col = out.column(0).unwrap().materialize().unwrap();
                let DecodedFlat::Int64(got_ids) = id_col.data() else {
                    unreachable!();
                };
                assert_eq!(
                    got_ids,
                    exp_ids.as_slice(),
                    "{profile:?}/{label}/{mode} ids"
                );

                let map_col = out.column(1).unwrap().materialize().unwrap();
                let DecodedFlat::MapUtf8(m) = map_col.data() else {
                    unreachable!();
                };
                for (row_pos, &row_id) in got_ids.iter().enumerate() {
                    assert!(map_col.nulls().is_none_or(|bm| bm.get(row_pos)));
                    let s = m.offsets()[row_pos] as usize;
                    let e = m.offsets()[row_pos + 1] as usize;
                    let mut ks = Vec::new();
                    for idx in s..e {
                        ks.push(
                            std::str::from_utf8(
                                crate::codec::utf8_bytes_at(
                                    m.keys().offsets(),
                                    m.keys().bytes(),
                                    idx,
                                )
                                .unwrap(),
                            )
                            .unwrap()
                            .to_owned(),
                        );
                        assert_eq!(
                            crate::codec::utf8_bytes_at(
                                m.values().offsets(),
                                m.values().bytes(),
                                idx
                            )
                            .unwrap(),
                            b"",
                            "{profile:?}/{label}/{mode} KeysOnly must emit empty values"
                        );
                    }
                    ks.sort();
                    let mut expected_ks = vec!["env".to_owned(), "svc".to_owned()];
                    if row_id == 4 || row_id == 12 {
                        expected_ks.push("rare_flag".to_owned());
                    }
                    expected_ks.sort();
                    assert_eq!(
                        ks, expected_ks,
                        "{profile:?}/{label}/{mode} keys at row {row_id}"
                    );
                }
            }
        }
    }
}

#[test]
fn pass26_plain_subchunked_end_to_end_scan_substring_nested_and_take() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("body", PhysicalType::Utf8, true),
        FormatField::new(
            "tags",
            PhysicalType::List(Box::new(PhysicalType::Utf8)),
            false,
        ),
        FormatField::new("attrs", PhysicalType::map_utf8(), false),
    ])
    .unwrap();

    let n = 1_024usize;
    let mut rng = 0x2626_5555_6666_7777u64;
    let mut next_ascii = |len: usize| -> String {
        let mut s = Vec::with_capacity(len);
        for _ in 0..len {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            s.push(0x21 + ((rng >> 56) as u8 % 94));
        }
        String::from_utf8(s).unwrap()
    };

    let ids: Vec<i64> = (0..n as i64).collect();
    let mut bodies = Vec::with_capacity(n);
    let mut body_valid = vec![true; n];
    for (i, valid) in body_valid.iter_mut().enumerate() {
        if i % 50 == 0 {
            *valid = false;
            bodies.push(String::new());
        } else if i == 601 {
            bodies.push(format!("PASS26_SUBCHUNK_NEEDLE_601_{}", next_ascii(180)));
        } else {
            bodies.push(format!("doc_{i:04}_{}", next_ascii(180)));
        }
    }
    let body_nulls = Bitmap::from_bools(&body_valid);

    let mut list_offs = Vec::with_capacity(n + 1);
    let mut list_vals = Vec::with_capacity(n);
    list_offs.push(0u32);
    for i in 0..n {
        list_vals.push(format!("tag_{i:04}_{}", next_ascii(160)));
        list_offs.push(list_vals.len() as u32);
    }
    let tags_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::List(Box::new(DecodedList {
                item_type: PhysicalType::Utf8,
                offsets: list_offs,
                values: Box::new(DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(list_vals.iter().map(String::as_str))
                                .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                )),
            })),
            None,
        )
        .unwrap(),
    );

    let mut map_offs = Vec::with_capacity(n + 1);
    let mut map_keys = Vec::with_capacity(n);
    let mut map_vals = Vec::with_capacity(n);
    map_offs.push(0u32);
    for i in 0..n {
        map_keys.push("detail".to_owned());
        map_vals.push(format!("det_{i:04}_{}", next_ascii(160)));
        map_offs.push(map_keys.len() as u32);
    }
    let attrs_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::MapUtf8(Box::new(
                MapUtf8Buffer::try_new(
                    map_offs,
                    RawUtf8Buffer::try_from_slices(map_keys.iter().map(String::as_str)).unwrap(),
                    RawUtf8Buffer::try_from_slices(map_vals.iter().map(String::as_str)).unwrap(),
                    None,
                )
                .unwrap(),
            )),
            None,
        )
        .unwrap(),
    );

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(bodies.iter().map(String::as_str)).unwrap(),
                    ),
                    Some(body_nulls),
                )
                .unwrap(),
            ),
            tags_col,
            attrs_col,
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = n;
    opts.mini_block_size = n;
    let mut buf = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut buf),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let reader = CetraReader::open(Arc::new(SliceReader::new(buf)), None).unwrap();
    reader.verify_full().unwrap();

    let body_blk = &reader.meta().rg_blocks(1, 0)[0];
    assert_eq!(body_blk.encoding, Encoding::Plain);
    assert_ne!(
        body_blk.block_flags & crate::format::BLOCK_FLAG_PLAIN_SUBCHUNKED,
        0
    );
    assert_eq!(body_blk.codec, Codec::None);

    let list_blk = &reader.meta().rg_blocks(2, 0)[0];
    assert_eq!(list_blk.encoding, Encoding::ListEncoded);
    assert_eq!(
        list_blk.codec,
        Codec::None,
        "ListEncoded with PlainSubchunked child must skip outer compression"
    );

    // 1. Phase-1 substring evaluation on PlainSubchunked column.
    let sub_out = reader
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            substrings: vec![vec![SubstringQuery::like(
                "body",
                "PASS26_SUBCHUNK_NEEDLE_601",
            )]],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(sub_out.iter().map(DecodedBatch::num_rows).sum::<usize>(), 1);
    let sub_cat = concat_scanned_batches(&Arc::new(schema.project(&[0, 1]).unwrap()), &sub_out);
    assert_eq!(
        sub_cat.column(0).unwrap().get_scalar(0).unwrap(),
        ScalarValue::Int64(601)
    );
    assert_eq!(
        sub_cat.column(1).unwrap().get_scalar(0).unwrap(),
        ScalarValue::Utf8(bodies[601].clone())
    );

    // 2. Selective Phase-2 materialization (both 1T and 4T) across Utf8 + List<Utf8> + ShreddedSubCol.
    for threads in [1usize, 4] {
        let sel_out = reader
            .scan(&ScanRequest {
                projection: Some(vec![0, 1, 2, 3]),
                predicates: vec![Predicate::new(
                    "id",
                    ZonePred::Between(ZoneValue::I64(250), ZoneValue::I64(270)),
                )],
                map_projections: HashMap::from([(
                    "attrs".to_owned(),
                    MapReadMode::Keys(vec!["detail".to_owned()]),
                )]),
                read_threads: threads,
                ..ScanRequest::default()
            })
            .unwrap();
        let cat = concat_scanned_batches(&schema, &sel_out);
        assert_eq!(cat.num_rows(), 21);
        for (pos, row) in (250..=270usize).enumerate() {
            assert_eq!(
                cat.column(0).unwrap().get_scalar(pos).unwrap(),
                ScalarValue::Int64(row as i64)
            );
            let exp_body = if row % 50 == 0 {
                ScalarValue::Null(PhysicalType::Utf8)
            } else {
                ScalarValue::Utf8(bodies[row].clone())
            };
            assert_eq!(cat.column(1).unwrap().get_scalar(pos).unwrap(), exp_body);
            assert_eq!(
                cat.column(2).unwrap().get_scalar(pos).unwrap(),
                batch.column(2).unwrap().get_scalar(row).unwrap()
            );
            assert_eq!(
                cat.column(3).unwrap().get_scalar(pos).unwrap(),
                batch.column(3).unwrap().get_scalar(row).unwrap()
            );
        }
    }

    // 3. take_rows parity across PlainSubchunked + nested columns.
    let taken = reader.take_rows(&[0, 50, 256, 600, 1023], None, 2).unwrap();
    let tcat = concat_scanned_batches(&schema, &taken);
    assert_eq!(tcat.num_rows(), 5);
    for (pos, &row) in [0usize, 50, 256, 600, 1023].iter().enumerate() {
        assert_eq!(
            tcat.column(0).unwrap().get_scalar(pos).unwrap(),
            ScalarValue::Int64(row as i64)
        );
        assert_eq!(
            tcat.column(1).unwrap().get_scalar(pos).unwrap(),
            batch.column(1).unwrap().get_scalar(row).unwrap()
        );
        assert_eq!(
            tcat.column(2).unwrap().get_scalar(pos).unwrap(),
            batch.column(2).unwrap().get_scalar(row).unwrap()
        );
    }
}

#[test]
fn pass26_no_inline_payloads_pre_wave1_zero_data_get_pruning_and_fallthroughs() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MissingResolver(AtomicUsize);
    impl PackResolver for MissingResolver {
        fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Err(FormatError::MissingPack { pack_id })
        }
    }

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
        FormatField::new("pad", PhysicalType::Binary, false),
    ])
    .unwrap();

    let n_rows = 400usize;
    let pack_id = [0x99u8; 16];
    let mut pb = ChunkPackBuilder::new(
        pack_id,
        PackWriteOptions {
            codec: Codec::Lz4,
            zstd_level: 1,
            target_frame_raw_bytes: 64 * 1024,
            enable_trigram_skip: true,
            posting_granularity: crate::payload::posting::PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            compress_toc_lz4: true,
            write_threads: 1,
            emit_hash_table: false,
        },
    );

    let mut rng = 0x9999_2026_1234_5678u64;
    let pads: Vec<Vec<u8>> = (0..n_rows)
        .map(|_| {
            let mut b = vec![0u8; 600];
            for chunk in b.chunks_mut(8) {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let bytes = rng.to_le_bytes();
                chunk.copy_from_slice(&bytes[..chunk.len()]);
            }
            b
        })
        .collect();

    let build_file = |profile: WriteProfile,
                      with_inline_row: bool,
                      pack_builder: Option<&mut ChunkPackBuilder>,
                      multi_batch: bool|
     -> Vec<u8> {
        let mut opts = test_spans_write_options(profile);
        opts.row_group_size = n_rows;
        opts.mini_block_size = 200;
        if pack_builder.is_some() {
            opts.pack_id = Some(pack_id);
        }
        let mut file_bytes = Vec::new();
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            pack_builder,
        )
        .unwrap();
        let chunks: Vec<Range<usize>> = if multi_batch {
            vec![0..150, 150..300, 300..n_rows]
        } else {
            std::iter::once(0..n_rows).collect()
        };
        for range in &chunks {
            let ids: Vec<i64> = range.clone().map(|i| (i * 2) as i64).collect();
            let mut inputs = Vec::with_capacity(range.len());
            let mut valid = vec![true; range.len()];
            for (pos, row) in range.clone().enumerate() {
                if row % 25 == 0 {
                    valid[pos] = false;
                    inputs.push(String::new());
                } else if with_inline_row && row == 5 {
                    inputs.push("INLINE_SECRET_NEEDLE".to_owned());
                } else {
                    // Varied lowercase words so LZ4 stored frame >= MIN_FRAME_FOR_TRIGRAM (4 KiB)
                    // while keeping trigram bloom density low enough to short-circuit absent needles.
                    let words = [
                        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
                        "india", "juliet", "kilo", "lima", "mike", "november", "oscar", "papa",
                    ];
                    let mut s = format!("external_payload_row_{row:04}_");
                    for j in 0..80usize {
                        s.push_str(words[(row * 7 + j * 3) % words.len()]);
                        s.push('_');
                        s.push_str(&format!("{:02x}_", (row.wrapping_mul(31) + j * 13) & 0xFF));
                    }
                    inputs.push(s);
                }
            }
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str))
                                    .unwrap(),
                            ),
                            Some(Bitmap::from_bools(&valid)),
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Binary(
                                BinaryBuffer::try_from_slices(
                                    pads[range.clone()].iter().map(Vec::as_slice),
                                )
                                .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                range.len(),
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
        }
        w.finish().unwrap();
        file_bytes
    };

    // 1. Multi-batch L1Compact with external pack (all non-null rows > 256 B) sets
    //    BLOCK_FLAG_NO_INLINE_PAYLOADS on every MB and prunes before Wave 1 with 0 .cetra data GETs!
    let l1_ext_bytes = build_file(WriteProfile::L1Compact, false, Some(&mut pb), true);
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    let mut resolver = InMemoryPackResolver::new();
    resolver.insert_bytes(pack_id, pack_bytes.clone()).unwrap();
    let resolver = Arc::new(resolver);

    let no_cache_cfg = SimulatedS3Config {
        cache_capacity_blocks: 0,
        ..SimulatedS3Config::default()
    };
    let s3_statam = Arc::new(
        SimulatedS3Reader::from_bytes(l1_ext_bytes.clone(), no_cache_cfg).with_remote_hint(true),
    );
    let reader = Arc::new(CetraReader::open(s3_statam.clone(), Some(resolver)).unwrap());
    for blk in reader.meta().rg_blocks(1, 0) {
        assert_eq!(blk.encoding, Encoding::PayloadRefs);
        assert_ne!(
            blk.block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS,
            0,
            "multi-batch L1Compact external-only PayloadRefs MB must set BLOCK_FLAG_NO_INLINE_PAYLOADS"
        );
    }

    s3_statam.reset_counters();
    let req_absent = ScanRequest {
        projection: Some(vec![0]),
        substrings: vec![vec![SubstringQuery::like(
            "input",
            "ABSENT_PASS26_ZERO_GET_NEEDLE",
        )]],
        ..ScanRequest::default()
    };
    let out_scan = reader.scan(&req_absent).unwrap();
    assert!(out_scan.is_empty());
    assert_eq!(
        s3_statam.counters().gets,
        0,
        "pre-Wave-1 pack pruning must issue ZERO .cetra data GETs on absent needle (scan)"
    );
    // Also verify streaming `scan_iter` gets 0 .cetra data GETs!
    let mut iter = reader.scan_iter(req_absent.clone()).unwrap();
    assert!(iter.next_batch(None, None).unwrap().is_none());
    assert_eq!(
        s3_statam.counters().gets,
        0,
        "pre-Wave-1 pack pruning must issue ZERO .cetra data GETs on absent needle (scan_iter)"
    );

    // 2. MissingPack fallthrough: if resolver returns MissingPack, narrow filter that eliminates
    //    all rows (id == 3, odd) still succeeds with empty result instead of failing early!
    let missing_res = Arc::new(MissingResolver(AtomicUsize::new(0)));
    let r_missing = CetraReader::open(
        Arc::new(SliceReader::new(l1_ext_bytes)),
        Some(missing_res.clone()),
    )
    .unwrap();
    let out_narrow = r_missing
        .scan(&ScanRequest {
            projection: Some(vec![0]),
            predicates: vec![Predicate::new("id", ZonePred::Eq(ZoneValue::I64(3)))],
            substrings: vec![vec![SubstringQuery::like("input", "ABSENT_NEEDLE_XYZ")]],
            ..ScanRequest::default()
        })
        .unwrap();
    assert!(out_narrow.is_empty());
    assert_eq!(
        missing_res.0.load(Ordering::Relaxed),
        0,
        "narrow filter must not eagerly open missing pack before Phase 1"
    );
    // And pure payload substring with missing pack falls through to Wave 1 and returns MissingPack!
    let err_missing = r_missing.scan(&req_absent).unwrap_err();
    assert!(matches!(err_missing, FormatError::MissingPack { pack_id: pid } if pid == pack_id));

    // 3. Mixed inline + external MB must NOT set BLOCK_FLAG_NO_INLINE_PAYLOADS and MUST still
    //    find the inline needle even when the external pack short-circuits it!
    let mut pb2 = ChunkPackBuilder::new(
        pack_id,
        PackWriteOptions {
            codec: Codec::Lz4,
            zstd_level: 1,
            target_frame_raw_bytes: 64 * 1024,
            enable_trigram_skip: true,
            posting_granularity: crate::payload::posting::PackPostingGranularity::Frame,
            max_frame_raw_bytes_cap: None,
            compress_toc_lz4: true,
            write_threads: 1,
            emit_hash_table: false,
        },
    );
    let mixed_bytes = build_file(WriteProfile::L1Compact, true, Some(&mut pb2), false);
    let mut pack2_bytes = Vec::new();
    pb2.finish(&mut pack2_bytes).unwrap();
    let mut resolver2 = InMemoryPackResolver::new();
    resolver2.insert_bytes(pack_id, pack2_bytes).unwrap();
    let r_mixed = CetraReader::open(
        Arc::new(SliceReader::new(mixed_bytes)),
        Some(Arc::new(resolver2)),
    )
    .unwrap();
    assert_eq!(
        r_mixed.meta().rg_blocks(1, 0)[0].block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS,
        0,
        "MB with an inline row must NOT set BLOCK_FLAG_NO_INLINE_PAYLOADS"
    );
    assert_ne!(
        r_mixed.meta().rg_blocks(1, 0)[1].block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS,
        0,
        "second MB without inline rows must set BLOCK_FLAG_NO_INLINE_PAYLOADS"
    );
    let out_inline = r_mixed
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            substrings: vec![vec![SubstringQuery::like("input", "INLINE_SECRET_NEEDLE")]],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        out_inline.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        1
    );

    // 4. L0Fast (local L0 payload) must NEVER set BLOCK_FLAG_NO_INLINE_PAYLOADS!
    let l0_bytes = build_file(WriteProfile::L0Fast, false, None, true);
    let r_l0 = CetraReader::open(Arc::new(SliceReader::new(l0_bytes)), None).unwrap();
    for blk in r_l0.meta().rg_blocks(1, 0) {
        assert_eq!(
            blk.block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS,
            0,
            "L0Fast PayloadRefs blocks must never set BLOCK_FLAG_NO_INLINE_PAYLOADS"
        );
    }
}

#[test]
fn l0_substring_batch_dedups_frames_and_matches_parallel_parity() {
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("input", PhysicalType::Utf8, true),
            FormatField::new("output", PhysicalType::Utf8, true),
        ])
        .unwrap(),
    );

    let num_rows = 512usize;
    let filler = "lorem_ipsum_dolor_sit_amet_".repeat(130); // ~3,510 bytes/row/col (~3.5 MiB total)
    let mut ids = Vec::with_capacity(num_rows);
    let mut in_offs = vec![0u32];
    let mut in_bytes = Vec::new();
    let mut out_offs = vec![0u32];
    let mut out_bytes = Vec::new();

    for i in 0..num_rows {
        ids.push(i as i64);
        let in_val = match i {
            7 | 200 | 450 => format!("row_{i:04}_AlphaHit_Exact_{filler}"),
            133 | 380 => format!("row_{i:04}_alphahit_exact_{filler}"),
            _ => format!("row_{i:04}_input_{filler}"),
        };
        let out_val = match i {
            42 | 310 => format!("row_{i:04}_AlphaHit_Exact_{filler}"),
            255 | 501 => format!("row_{i:04}_ALPHAHIT_EXACT_{filler}"),
            _ => format!("row_{i:04}_output_{filler}"),
        };
        in_bytes.extend_from_slice(in_val.as_bytes());
        in_offs.push(in_bytes.len() as u32);
        out_bytes.extend_from_slice(out_val.as_bytes());
        out_offs.push(out_bytes.len() as u32);
    }

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_new(in_offs, in_bytes).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_new(out_offs, out_bytes).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        num_rows,
    )
    .unwrap();

    let mut opts = test_spans_write_options(WriteProfile::L0Fast);
    opts.payload_cols = vec!["input".to_owned(), "output".to_owned()];
    opts.mini_block_size = 128;

    let mut file_bytes = Vec::new();
    let mut writer = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    writer.write_batch(&batch).unwrap();
    writer.finish().unwrap();

    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();
    let rg0 = &reader.meta().rg_dir[0];
    let mb_count = reader.meta().rg_blocks(1, 0).len();
    assert!(mb_count >= 4, "expected >= 4 mini-blocks, got {mb_count}");
    let l0_buf = reader
        .reader
        .read_range(rg0.l0_payload_offset..rg0.l0_payload_offset + u64::from(rg0.l0_payload_len))
        .unwrap();
    let l0_parsed = ParsedL0Payload::parse(l0_buf).unwrap();

    // Decode all PayloadRefs mini-blocks for `input` (col 1) and `output` (col 2) to verify
    // frame count / raw size and direct cross-MB/cross-column batch parity.
    let file_all = reader
        .reader
        .read_range(0..reader.reader.file_len())
        .unwrap();
    let read_blk = BlockCacheReader::Slice {
        base_offset: 0,
        bytes: file_all,
    };
    let mut flat_refs_storage = Vec::with_capacity(mb_count * 2);
    let mut active_masks = Vec::with_capacity(mb_count * 2);
    for cidx in [1usize, 2usize] {
        for mb_idx in 0..mb_count {
            let blk = &reader.meta().rg_blocks(cidx, 0)[mb_idx];
            let raw = read_blk.read_block(blk).unwrap();
            let refs =
                decode_payload_refs_flat(&raw, blk.row_count as usize, MAX_BATCH_DECODED_BYTES)
                    .unwrap();
            active_masks.push(Bitmap::new_ones(blk.row_count as usize));
            flat_refs_storage.push(Arc::new(refs));
        }
    }
    let all_cids: BTreeSet<u32> = flat_refs_storage
        .iter()
        .flat_map(|refs| {
            (0..refs.len()).flat_map(move |r| {
                let (_, cs) = refs.chunk_refs(r);
                cs.iter().copied()
            })
        })
        .collect();
    let (total_chunk_bytes, total_frame_bytes) = l0_parsed.measure_chunks_bytes(&all_cids).unwrap();
    assert!(
        total_chunk_bytes > 2 * 1024 * 1024 && total_frame_bytes >= 6 * 512 * 1024,
        "expected > 2 MiB raw L0 payload bytes and >= 6 frames, got chunk={total_chunk_bytes}, frame={total_frame_bytes}"
    );

    let mb_inputs: Vec<(Arc<FlatPayloadRefs>, &Bitmap)> = flat_refs_storage
        .iter()
        .zip(active_masks.iter())
        .map(|(refs, mask)| (Arc::clone(refs), mask))
        .collect();

    for (needle, case_insensitive, expected_scan_ids) in [
        (
            b"AlphaHit_Exact".as_slice(),
            false,
            vec![7i64, 42, 200, 310, 450],
        ),
        (
            b"alphahit_exact".as_slice(),
            true,
            vec![7i64, 42, 133, 200, 255, 310, 380, 450, 501],
        ),
        (b"CETRA_ABSENT_NEEDLE_9X7Z".as_slice(), false, Vec::new()),
        (b"cetra_absent_needle_9x7z".as_slice(), true, Vec::new()),
    ] {
        let bms_t1 = reader
            .eval_payload_refs_substring_batch(
                &mb_inputs,
                needle,
                case_insensitive,
                Some(&l0_parsed),
                1,
                None,
                None,
            )
            .unwrap();
        let bms_t4 = reader
            .eval_payload_refs_substring_batch(
                &mb_inputs,
                needle,
                case_insensitive,
                Some(&l0_parsed),
                4,
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            bms_t1,
            bms_t4,
            "direct batch parity mismatch for needle={:?} ci={case_insensitive}",
            String::from_utf8_lossy(needle)
        );

        let query = |read_threads: usize| ScanRequest {
            projection: Some(vec![0]),
            substrings: vec![vec![
                SubstringQuery {
                    column: "input".to_owned(),
                    needle: needle.to_vec(),
                    case_insensitive,
                },
                SubstringQuery {
                    column: "output".to_owned(),
                    needle: needle.to_vec(),
                    case_insensitive,
                },
            ]],
            read_threads,
            ..ScanRequest::default()
        };
        let out1 = reader.scan(&query(1)).unwrap();
        let out4 = reader.scan(&query(4)).unwrap();
        let collect_ids = |batches: &[DecodedBatch]| -> Vec<i64> {
            let mut got = Vec::new();
            for b in batches {
                let id_col = b.column(0).unwrap().materialize().unwrap();
                if let DecodedFlat::Int64(vals) = id_col.data() {
                    match b.selection() {
                        Selection::All => got.extend_from_slice(vals),
                        Selection::Mask(bm) => {
                            for r in bm.iter_ones() {
                                got.push(vals[r]);
                            }
                        }
                        Selection::Indices(idxs) => {
                            for &r in idxs {
                                got.push(vals[r as usize]);
                            }
                        }
                    }
                }
            }
            got
        };
        let ids1 = collect_ids(&out1);
        let ids4 = collect_ids(&out4);
        assert_eq!(ids1, expected_scan_ids);
        assert_eq!(ids4, expected_scan_ids);
    }
}

#[test]
fn l0_substring_batch_aliased_chunks_and_multi_chunk_rows() {
    use crate::format::{ChunkLoc, write_framed_pack_frame};
    use crate::payload::{PayloadRefRow, encode_payload_refs};
    use crate::writer::L0_LOCAL_PACK_IDX;

    // Build an L0 region with 5 frames so `read_threads = 4` takes the parallel frame path,
    // including aliased chunks inside frame 0 and multi-chunk rows spanning frames 1+2 and 3+4.
    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("body", PhysicalType::Utf8, true),
        ])
        .unwrap(),
    );
    let mut opts = test_spans_write_options(WriteProfile::L0Fast);
    opts.payload_cols = vec!["body".to_owned()];
    let seed_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![0]), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_new(vec![0, 4], b"seed".to_vec()).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        1,
    )
    .unwrap();
    let mut file_bytes = Vec::new();
    let mut writer = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    writer.write_batch(&seed_batch).unwrap();
    writer.finish().unwrap();
    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();

    // Frame 0: two chunks ("__ALIASED_HIT__" and "__MISS_CHUNK__")
    let f0_raw = b"__ALIASED_HIT____MISS_CHUNK__".to_vec();
    // Frame 1 & 2: cross-frame boundary hit ("BOUND" + "ARY_MATCH")
    let f1_raw = b"prefix_BOUND".to_vec();
    let f2_raw = b"ARY_MATCH_suffix".to_vec();
    // Frame 3 & 4: cross-frame boundary miss ("BOU" + "ND_MISS")
    let f3_raw = b"other_BOU".to_vec();
    let f4_raw = b"ND_MISS_end".to_vec();

    let frame_raws = [f0_raw, f1_raw, f2_raw, f3_raw, f4_raw];
    let mut framed_frames = Vec::with_capacity(frame_raws.len());
    let mut frame_infos = Vec::with_capacity(frame_raws.len());
    for raw in &frame_raws {
        let mut framed = Vec::new();
        let info = write_framed_pack_frame(raw, Codec::Lz4, 0, 1, &mut framed).unwrap();
        frame_infos.push(info);
        framed_frames.push(framed);
    }

    // Chunks:
    // cid 0, 1 -> aliased to frame 0 "__ALIASED_HIT__" (0..15)
    // cid 2    -> frame 0 "__MISS_CHUNK__" (15..29)
    // cid 3    -> frame 1 "prefix_BOUND" (0..12)
    // cid 4    -> frame 2 "ARY_MATCH_suffix" (0..16)
    // cid 5    -> frame 3 "other_BOU" (0..9)
    // cid 6    -> frame 4 "ND_MISS_end" (0..11)
    let chunk_locs = vec![
        ChunkLoc {
            frame_id: 0,
            offset_in_frame: 0,
            raw_len: 15,
        },
        ChunkLoc {
            frame_id: 0,
            offset_in_frame: 0,
            raw_len: 15,
        },
        ChunkLoc {
            frame_id: 0,
            offset_in_frame: 15,
            raw_len: 14,
        },
        ChunkLoc {
            frame_id: 1,
            offset_in_frame: 0,
            raw_len: 12,
        },
        ChunkLoc {
            frame_id: 2,
            offset_in_frame: 0,
            raw_len: 16,
        },
        ChunkLoc {
            frame_id: 3,
            offset_in_frame: 0,
            raw_len: 9,
        },
        ChunkLoc {
            frame_id: 4,
            offset_in_frame: 0,
            raw_len: 11,
        },
    ];

    let header_len = 16 + frame_infos.len() * 16 + chunk_locs.len() * 12;
    let mut l0_buf = Vec::new();
    l0_buf.extend_from_slice(&L0_PAYLOAD_DIR_MAGIC);
    l0_buf.extend_from_slice(&(frame_infos.len() as u32).to_le_bytes());
    l0_buf.extend_from_slice(&(chunk_locs.len() as u32).to_le_bytes());
    l0_buf.extend_from_slice(&0u32.to_le_bytes());
    let mut off = header_len as u64;
    for info in &frame_infos {
        l0_buf.extend_from_slice(&off.to_le_bytes());
        l0_buf.extend_from_slice(&info.stored_len.to_le_bytes());
        l0_buf.extend_from_slice(&info.raw_len.to_le_bytes());
        off += (crate::format::PACK_FRAME_HEADER_LEN as u64) + u64::from(info.stored_len);
    }
    for loc in &chunk_locs {
        l0_buf.extend_from_slice(&loc.encode());
    }
    for framed in &framed_frames {
        l0_buf.extend_from_slice(framed);
    }
    let l0 = ParsedL0Payload::parse(Bytes::from(l0_buf)).unwrap();

    // Two mini-blocks:
    // MB0: row 0 -> cid 0 (aliased hit, frame 0), row 1 -> cid 2 (miss, frame 0),
    //      row 2 -> multi-chunk [cid 3, cid 4] (boundary hit, frames 1+2),
    //      row 3 -> cid 3 (single-chunk, frame 1), row 4 -> cid 4 (single-chunk, frame 2)
    // MB1: row 0 -> cid 1 (aliased hit, frame 0), row 1 -> multi-chunk [cid 5, cid 6] (boundary miss, frames 3+4),
    //      row 2 -> multi-chunk [cid 3, cid 4] (boundary hit, frames 1+2),
    //      row 3 -> cid 5 (single-chunk, frame 3), row 4 -> cid 6 (single-chunk, frame 4)
    // Single-chunk rows cover frames 0..=4 (5 distinct frames >= L0_PARALLEL_MIN_FRAMES),
    // so `read_threads = 4` exercises the parallel L0 frame path.
    let mb0_rows = vec![
        PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, 0)]),
        PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, 2)]),
        PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, 3), (L0_LOCAL_PACK_IDX, 4)]),
        PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, 3)]),
        PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, 4)]),
    ];
    let mb1_rows = vec![
        PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, 1)]),
        PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, 5), (L0_LOCAL_PACK_IDX, 6)]),
        PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, 3), (L0_LOCAL_PACK_IDX, 4)]),
        PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, 5)]),
        PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, 6)]),
    ];
    let mut enc0 = Vec::new();
    encode_payload_refs(&mb0_rows, &mut enc0).unwrap();
    let flat0 =
        Arc::new(decode_payload_refs_flat(&enc0, mb0_rows.len(), MAX_BATCH_DECODED_BYTES).unwrap());
    let mut enc1 = Vec::new();
    encode_payload_refs(&mb1_rows, &mut enc1).unwrap();
    let flat1 =
        Arc::new(decode_payload_refs_flat(&enc1, mb1_rows.len(), MAX_BATCH_DECODED_BYTES).unwrap());
    let mask0 = Bitmap::new_ones(mb0_rows.len());
    let mask1 = Bitmap::new_ones(mb1_rows.len());
    let inputs = vec![(Arc::clone(&flat0), &mask0), (Arc::clone(&flat1), &mask1)];

    // Test aliased single-chunk hits across both MBs, parallel single-chunk frame hits, and cross-frame boundary hits.
    for (needle, ci, exp0, exp1) in [
        (
            b"ALIASED_HIT".as_slice(),
            false,
            vec![true, false, false, false, false],
            vec![true, false, false, false, false],
        ),
        (
            b"BOUNDARY_MATCH".as_slice(),
            false,
            vec![false, false, true, false, false],
            vec![false, false, true, false, false],
        ),
        (
            b"boundary_match".as_slice(),
            true,
            vec![false, false, true, false, false],
            vec![false, false, true, false, false],
        ),
        (
            b"BOUNDARY_MISS".as_slice(),
            false,
            vec![false, false, false, false, false],
            vec![false, false, false, false, false],
        ),
        (
            b"ARY_MATCH".as_slice(),
            false,
            vec![false, false, true, false, true],
            vec![false, false, true, false, false],
        ),
        (
            b"ND_MISS_end".as_slice(),
            false,
            vec![false, false, false, false, false],
            vec![false, true, false, false, true],
        ),
    ] {
        let out_t1 = reader
            .eval_payload_refs_substring_batch(&inputs, needle, ci, Some(&l0), 1, None, None)
            .unwrap();
        let out_t4 = reader
            .eval_payload_refs_substring_batch(&inputs, needle, ci, Some(&l0), 4, None, None)
            .unwrap();
        assert_eq!(out_t1, out_t4);
        let got0: Vec<bool> = (0..mb0_rows.len()).map(|i| out_t4[0].get(i)).collect();
        let got1: Vec<bool> = (0..mb1_rows.len()).map(|i| out_t4[1].get(i)).collect();
        assert_eq!(
            got0,
            exp0,
            "MB0 mismatch for needle {:?}",
            String::from_utf8_lossy(needle)
        );
        assert_eq!(
            got1,
            exp1,
            "MB1 mismatch for needle {:?}",
            String::from_utf8_lossy(needle)
        );
    }
}

#[test]
fn l0_substring_batch_rejects_corrupt_chunk_id() {
    use crate::format::{ChunkLoc, write_framed_pack_frame};
    use crate::payload::{PayloadRefRow, encode_payload_refs};
    use crate::writer::L0_LOCAL_PACK_IDX;

    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("body", PhysicalType::Utf8, true),
        ])
        .unwrap(),
    );
    let mut opts = test_spans_write_options(WriteProfile::L0Fast);
    opts.payload_cols = vec!["body".to_owned()];
    let seed_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![0]), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_new(vec![0, 4], b"seed".to_vec()).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        1,
    )
    .unwrap();
    let mut file_bytes = Vec::new();
    let mut writer = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    writer.write_batch(&seed_batch).unwrap();
    writer.finish().unwrap();
    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();

    let mut framed = Vec::new();
    let info = write_framed_pack_frame(b"hello_world", Codec::Lz4, 0, 1, &mut framed).unwrap();
    let header_len = 16 + 16 + 12;
    let mut l0_buf = Vec::new();
    l0_buf.extend_from_slice(&L0_PAYLOAD_DIR_MAGIC);
    l0_buf.extend_from_slice(&1u32.to_le_bytes());
    l0_buf.extend_from_slice(&1u32.to_le_bytes());
    l0_buf.extend_from_slice(&0u32.to_le_bytes());
    l0_buf.extend_from_slice(&(header_len as u64).to_le_bytes());
    l0_buf.extend_from_slice(&info.stored_len.to_le_bytes());
    l0_buf.extend_from_slice(&info.raw_len.to_le_bytes());
    l0_buf.extend_from_slice(
        &ChunkLoc {
            frame_id: 0,
            offset_in_frame: 0,
            raw_len: 11,
        }
        .encode(),
    );
    l0_buf.extend_from_slice(&framed);
    let l0 = ParsedL0Payload::parse(Bytes::from(l0_buf)).unwrap();

    let mut enc = Vec::new();
    encode_payload_refs(
        &[PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, 99)])],
        &mut enc,
    )
    .unwrap();
    let flat = Arc::new(decode_payload_refs_flat(&enc, 1, MAX_BATCH_DECODED_BYTES).unwrap());
    let mask = Bitmap::new_ones(1);
    let err = reader
        .eval_payload_refs_substring_batch(
            &[(flat, &mask)],
            b"hello",
            false,
            Some(&l0),
            1,
            None,
            None,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        FormatError::Corrupt {
            reason: "L0 chunk_id out of bounds",
        }
    ));
}

#[test]
fn eval_payload_refs_substring_batch_preserves_inline_hits_and_multi_pack_parity() {
    use crate::payload::pack::{ChunkPackBuilder, ChunkPackReader, PackWriteOptions};
    use crate::payload::{PayloadRefRow, encode_payload_refs};

    let pack_a_id = [0xA1u8; 16];
    let pack_b_id = [0xB2u8; 16];
    let pack_opts = PackWriteOptions {
        codec: Codec::Lz4,
        enable_trigram_skip: true,
        ..PackWriteOptions::default()
    };

    let mut pb_a = ChunkPackBuilder::new(pack_a_id, pack_opts);
    let pad = "x".repeat(300);
    let a_alpha = pb_a
        .intern_chunk(format!("{pad}p0_ALPHA_HIT{pad}").as_bytes())
        .unwrap();
    let a_shared = pb_a
        .intern_chunk(format!("{pad}p0_SHARED_HIT{pad}").as_bytes())
        .unwrap();
    let a_miss = pb_a
        .intern_chunk(format!("{pad}p0_MISS_ONLY{pad}").as_bytes())
        .unwrap();
    let mut pb_a_bytes = Vec::new();
    pb_a.finish(&mut pb_a_bytes).unwrap();
    let pack_a = Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(pb_a_bytes))).unwrap());

    let mut pb_b = ChunkPackBuilder::new(pack_b_id, pack_opts);
    let b_beta = pb_b
        .intern_chunk(format!("{pad}p1_BETA_HIT{pad}").as_bytes())
        .unwrap();
    let b_shared = pb_b
        .intern_chunk(format!("{pad}p1_SHARED_HIT{pad}").as_bytes())
        .unwrap();
    let b_miss = pb_b
        .intern_chunk(format!("{pad}p1_MISS_ONLY{pad}").as_bytes())
        .unwrap();
    let mut pb_b_bytes = Vec::new();
    pb_b.finish(&mut pb_b_bytes).unwrap();
    let pack_b = Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(pb_b_bytes))).unwrap());

    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("body", PhysicalType::Utf8, true),
        ])
        .unwrap(),
    );
    let mut dummy_pb = ChunkPackBuilder::new(pack_a_id, pack_opts);
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.payload_cols = vec!["body".to_owned()];
    opts.pack_id = Some(pack_a_id);
    let seed_body = vec![b's'; 300];
    let seed_batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![0]), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_new(vec![0, seed_body.len() as u32], seed_body).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        1,
    )
    .unwrap();
    let mut file_bytes = Vec::new();
    let mut writer = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        Some(&mut dummy_pb),
    )
    .unwrap();
    writer.write_batch(&seed_batch).unwrap();
    writer.set_pack_ids(vec![pack_a_id, pack_b_id]);
    writer.finish().unwrap();

    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(pack_a_id, pack_a);
    resolver.insert(pack_b_id, pack_b);
    let reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes)),
        Some(Arc::new(resolver)),
    )
    .unwrap();

    // 8 mini-blocks x 2,700 rows = 21,600 active rows (>= MULTI_MB_PARALLEL_MIN_ROWS),
    // mixing inline hits, pack-0 hits/misses, pack-1 hits/misses, and nulls.
    let num_mbs = 8usize;
    let rows_per_mb = 2_700usize;
    let mut flat_slices = Vec::with_capacity(num_mbs);
    let mut masks = Vec::with_capacity(num_mbs);
    for _ in 0..num_mbs {
        let mut rows = Vec::with_capacity(rows_per_mb);
        for r in 0..rows_per_mb {
            let row = match r % 9 {
                0 => PayloadRefRow::Inline(b"inline_SHARED_HIT".to_vec()),
                1 => PayloadRefRow::Inline(b"inline_ALPHA_HIT".to_vec()),
                2 => PayloadRefRow::Inline(b"inline_miss".to_vec()),
                3 => PayloadRefRow::Chunks(vec![(0, a_alpha)]),
                4 => PayloadRefRow::Chunks(vec![(1, b_beta)]),
                5 => PayloadRefRow::Chunks(vec![(0, a_shared), (0, a_miss)]),
                6 => PayloadRefRow::Chunks(vec![(1, b_shared), (1, b_miss)]),
                7 => PayloadRefRow::Chunks(vec![(0, a_miss)]),
                _ => PayloadRefRow::Null,
            };
            rows.push(row);
        }
        let mut enc = Vec::new();
        encode_payload_refs(&rows, &mut enc).unwrap();
        let flat = Arc::new(decode_payload_refs_flat(&enc, rows.len(), 4 * 1024 * 1024).unwrap());
        flat_slices.push(flat);
        masks.push(Bitmap::new_ones(rows_per_mb));
    }
    let mb_inputs: Vec<(Arc<FlatPayloadRefs>, &Bitmap)> = flat_slices
        .iter()
        .zip(masks.iter())
        .map(|(f, m)| (Arc::clone(f), m))
        .collect();

    for (needle, ci, expected_mod9) in [
        (b"SHARED_HIT".as_slice(), false, vec![0usize, 5, 6]),
        (b"shared_hit".as_slice(), true, vec![0usize, 5, 6]),
        (b"ALPHA_HIT".as_slice(), false, vec![1usize, 3]),
        (b"BETA_HIT".as_slice(), false, vec![4usize]),
        (b"ABSENT_MULTI_PACK_XYZ".as_slice(), false, Vec::new()),
    ] {
        let out_t1 = reader
            .eval_payload_refs_substring_batch(&mb_inputs, needle, ci, None, 1, None, None)
            .unwrap();
        let out_t4 = reader
            .eval_payload_refs_substring_batch(&mb_inputs, needle, ci, None, 4, None, None)
            .unwrap();
        assert_eq!(
            out_t1,
            out_t4,
            "t1 vs t4 mismatch for needle {:?}",
            String::from_utf8_lossy(needle)
        );
        for (m, bm) in out_t4.iter().enumerate() {
            for r in 0..rows_per_mb {
                let expected = expected_mod9.contains(&(r % 9));
                assert_eq!(
                    bm.get(r),
                    expected,
                    "mb={m} row={r} mismatch for needle {:?}",
                    String::from_utf8_lossy(needle)
                );
            }
        }
    }
}

#[test]
fn l0p2_per_frame_bloom_prunes_non_matching_frames_and_preserves_hits_and_tiny_flushes() {
    use crate::format::write_framed_pack_frame;
    use crate::payload::{PayloadRefRow, encode_payload_refs};
    use crate::simd::trigram::TrigramBloom;
    use crate::writer::L0_LOCAL_PACK_IDX;

    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("body", PhysicalType::Utf8, false),
        ])
        .unwrap(),
    );

    let write_l0 = |bodies: Vec<&str>| -> (Vec<u8>, ParsedL0Payload) {
        let ids: Vec<i64> = (0..bodies.len() as i64).collect();
        let mut offs = Vec::with_capacity(bodies.len() + 1);
        offs.push(0u32);
        let mut raw_utf8 = Vec::new();
        for b in &bodies {
            raw_utf8.extend_from_slice(b.as_bytes());
            offs.push(raw_utf8.len() as u32);
        }
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_new(offs, raw_utf8).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            bodies.len(),
        )
        .unwrap();
        let mut opts = WriteOptions::new(WriteProfile::L0Fast);
        opts.payload_cols = vec!["body".to_owned()];
        opts.hot_bloom_col = None;
        let mut buf = Vec::new();
        let mut writer = CetraWriter::new(
            std::io::Cursor::new(&mut buf),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        writer.write_batch(&batch).unwrap();
        writer.finish().unwrap();
        let reader = CetraReader::open(Arc::new(SliceReader::new(buf.clone())), None).unwrap();
        let rg0 = &reader.meta().rg_dir[0];
        let l0_buf = reader
            .reader
            .read_range(
                rg0.l0_payload_offset..rg0.l0_payload_offset + u64::from(rg0.l0_payload_len),
            )
            .unwrap();
        let l0 = ParsedL0Payload::parse(l0_buf).unwrap();
        (buf, l0)
    };

    // 1. Tiny flush (< 1024 B raw) -> `frame_bloom_bytes == 0`.
    let tiny_str = "t".repeat(320); // > 256 B inline threshold, < 1024 B total
    let (_, l0_tiny) = write_l0(vec![&tiny_str]);
    assert_eq!(l0_tiny.frame_bloom_bytes(), 0);

    // 2. Small frames (1024..=65536 B max frame raw) -> `frame_bloom_bytes == 2048`.
    let med_str = "m".repeat(2_048);
    let (_, l0_small) = write_l0(vec![&med_str]);
    assert_eq!(l0_small.frame_bloom_bytes(), 2048);

    // 3. Large frame (> 64 KiB max frame raw) -> `frame_bloom_bytes == 8192`.
    let big_str = "g".repeat(80 * 1024);
    let (_, l0_big) = write_l0(vec![&big_str]);
    assert_eq!(l0_big.frame_bloom_bytes(), 8192);

    // 4. Construct a multi-frame L0P2 region with 8 KiB blooms where frame 0 has corrupt PF bytes
    //    (proving `eval_l0_local_chunks_substring` skips decompressing frame 0 when its bloom
    //    rejects the needle!), frame 1 has CJK + Cyrillic + Kelvin/long-s + ASCII, and frames 2+3
    //    hold a 2-chunk boundary blob!
    let c0_bytes = format!("frame0_alpha_only_{}", "x".repeat(400));
    let c1_bytes = format!(
        "frame1_日本語テスト_Привет_ᲀ_мир_Kelvin_K_long_ſ_TARGET_ASCII_{}",
        "y".repeat(400)
    );
    let blob_part_a = format!("{}BOUNDARY_LEFT_", "z".repeat(400));
    let blob_part_b = format!("BOUNDARY_RIGHT_{}", "w".repeat(400));

    let chunks_raw: [&[u8]; 4] = [
        c0_bytes.as_bytes(),
        c1_bytes.as_bytes(),
        blob_part_a.as_bytes(),
        blob_part_b.as_bytes(),
    ];
    let mut framed_frames = Vec::with_capacity(4);
    let mut frame_infos = Vec::with_capacity(4);
    let mut blooms = Vec::with_capacity(4);
    for &raw in &chunks_raw {
        let mut framed = Vec::new();
        let info = write_framed_pack_frame(raw, Codec::Lz4, 0, 1, &mut framed).unwrap();
        let mut b = TrigramBloom::new(8192);
        b.insert_bytes_ilike_folded(raw);
        framed_frames.push(framed);
        frame_infos.push(info);
        blooms.push(b);
    }
    // Corrupt frame 0's payload bytes after building its bloom: any decompression attempt on frame 0
    // will fail with ChecksumMismatch/Corrupt!
    let f0_len = framed_frames[0].len();
    framed_frames[0][f0_len - 1] ^= 0xFF;

    let frame_bloom_bytes = 8192usize;
    let dir_len = 16 + 4 * 16 + 4 * 12 + 4 * frame_bloom_bytes;
    let mut l0_buf = Vec::new();
    l0_buf.extend_from_slice(&L0_PAYLOAD_DIR_MAGIC);
    l0_buf.extend_from_slice(&4u32.to_le_bytes());
    l0_buf.extend_from_slice(&4u32.to_le_bytes());
    l0_buf.extend_from_slice(&(frame_bloom_bytes as u32).to_le_bytes());
    let mut off = dir_len as u64;
    for info in &frame_infos {
        l0_buf.extend_from_slice(&off.to_le_bytes());
        l0_buf.extend_from_slice(&info.stored_len.to_le_bytes());
        l0_buf.extend_from_slice(&info.raw_len.to_le_bytes());
        off += (crate::format::PACK_FRAME_HEADER_LEN as u64) + u64::from(info.stored_len);
    }
    for (fid, &raw) in chunks_raw.iter().enumerate() {
        l0_buf.extend_from_slice(
            &ChunkLoc {
                frame_id: fid as u32,
                offset_in_frame: 0,
                raw_len: raw.len() as u32,
            }
            .encode(),
        );
    }
    for b in &blooms {
        l0_buf.extend_from_slice(b.as_bytes());
    }
    for framed in &framed_frames {
        l0_buf.extend_from_slice(framed);
    }
    let l0 = ParsedL0Payload::parse(Bytes::from(l0_buf)).unwrap();
    assert_eq!(l0.frame_bloom_bytes(), 8192);

    let ref_rows = vec![
        PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, 0)]), // row 0: corrupt frame 0
        PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, 1)]), // row 1: CJK/Cyrillic/K/s/ASCII
        PayloadRefRow::Chunks(vec![(L0_LOCAL_PACK_IDX, 2), (L0_LOCAL_PACK_IDX, 3)]), // row 2: multi-chunk
    ];
    let mut enc = Vec::new();
    encode_payload_refs(&ref_rows, &mut enc).unwrap();
    let flat_refs =
        Arc::new(decode_payload_refs_flat(&enc, ref_rows.len(), MAX_BATCH_DECODED_BYTES).unwrap());
    let active = vec![Arc::new(vec![0usize, 1, 2])];

    for (needle, ci, expected_rows) in [
        ("target_ascii".as_bytes(), true, vec![1usize]),
        ("日本語テスト".as_bytes(), false, vec![1usize]),
        ("日本語テスト".as_bytes(), true, vec![1usize]),
        ("привет".as_bytes(), true, vec![1usize]),
        ("в_мир".as_bytes(), true, vec![1usize]), // ᲀ -> в
        ("kelvin_k_long_s".as_bytes(), true, vec![1usize]), // K -> k, ſ -> s
        (
            "BOUNDARY_LEFT_BOUNDARY_RIGHT".as_bytes(),
            false,
            vec![2usize],
        ),
        (
            "boundary_left_boundary_right".as_bytes(),
            true,
            vec![2usize],
        ),
        ("completely_absent_needle_xyz".as_bytes(), true, vec![]),
    ] {
        let mut matcher = NeedleMatcher::new(needle, ci);
        let mut results = vec![Bitmap::new_zeroed(ref_rows.len())];
        payload::eval_l0_local_chunks_substring(
            &l0,
            &[Arc::clone(&flat_refs)],
            &active,
            needle,
            ci,
            &mut matcher,
            1,
            None,
            &mut results,
        )
        .unwrap();
        assert_eq!(
            results[0].iter_ones().collect::<Vec<_>>(),
            expected_rows,
            "mismatch for needle {:?} ci={ci}",
            String::from_utf8_lossy(needle)
        );
    }
}

struct CountingL0Reader {
    data: Bytes,
    ranges_read: Mutex<Vec<Range<u64>>>,
}

impl CountingL0Reader {
    fn new(data: Vec<u8>) -> Self {
        Self {
            data: Bytes::from(data),
            ranges_read: Mutex::new(Vec::new()),
        }
    }

    fn take_ranges(&self) -> Vec<Range<u64>> {
        std::mem::take(&mut *self.ranges_read.lock().unwrap())
    }
}

impl RangeReader for CountingL0Reader {
    fn file_len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
        self.ranges_read.lock().unwrap().push(range.clone());
        Ok(self.data.slice(range.start as usize..range.end as usize))
    }

    fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
        let mut g = self.ranges_read.lock().unwrap();
        for r in ranges {
            g.push(r.clone());
        }
        drop(g);
        Ok(ranges
            .iter()
            .map(|r| self.data.slice(r.start as usize..r.end as usize))
            .collect())
    }
}

fn l0_bytes_in_range(ranges: &[Range<u64>], l0_start: u64, l0_end: u64) -> u64 {
    ranges
        .iter()
        .map(|r| {
            let s = r.start.max(l0_start);
            let e = r.end.min(l0_end);
            e.saturating_sub(s)
        })
        .sum()
}

#[test]
fn take_rows_reads_only_referenced_l0_frames_and_caches_dir() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("payload", PhysicalType::Utf8, false),
    ])
    .unwrap();

    // 80 rows * ~64 KiB pseudo-random ASCII -> ~5 MiB incompressible L0 payloads across >= 8
    // distinct 512 KiB L0 `PF` frames in a single Row Group.
    let n_rows = 80usize;
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut payloads = Vec::with_capacity(n_rows);
    for i in 0..n_rows {
        let mut s = String::with_capacity(64 * 1024 + 32);
        s.push_str(&format!("ROW_{i:04}_"));
        for _ in 0..(64 * 1024) {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            s.push((b'A' + ((rng >> 58) as u8 % 26)) as char);
        }
        payloads.push(s);
    }

    let mut opts = test_spans_write_options(WriteProfile::L0Fast);
    opts.row_group_size = 256;
    opts.mini_block_size = 16;
    opts.payload_cols = vec!["payload".to_owned()];
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Int64((0..n_rows as i64).collect()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(payloads.iter().map(String::as_str))
                                .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n_rows,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let counting = Arc::new(CountingL0Reader::new(file_bytes.clone()));
    let reader = CetraReader::open(counting.clone(), None).unwrap();
    assert_eq!(reader.meta().rg_dir.len(), 1);
    let rg0 = &reader.meta().rg_dir[0];
    let l0_start = rg0.l0_payload_offset;
    let l0_len = u64::from(rg0.l0_payload_len);
    let l0_end = l0_start + l0_len;
    assert!(
        l0_len > 4 * 1024 * 1024,
        "expected > 4 MiB L0 payload region, got {l0_len}"
    );

    // Inspect the raw L0P2 directory out-of-band to verify >= 8 frames and locate a row in
    // frame 0 and a row in frame 7 without touching `reader`'s `L0PayloadDir` cache.
    let l0_slice = &file_bytes[l0_start as usize..l0_end as usize];
    let l0_info = L0PayloadDir::parse_header(l0_slice, l0_len).unwrap();
    let l0_dir = L0PayloadDir::parse_tables(l0_slice, &l0_info, l0_len).unwrap();
    assert!(
        l0_dir.frames().len() >= 8,
        "expected >= 8 L0 frames, got {}",
        l0_dir.frames().len()
    );
    let raw_blk = BlockCacheReader::Slice {
        base_offset: 0,
        bytes: Bytes::from(file_bytes),
    };
    let mut frame0_row = None;
    let mut frame7_row = None;
    for blk in reader.meta().rg_blocks(1, 0) {
        let raw = raw_blk.read_block(blk).unwrap();
        let refs = decode_payload_refs_flat(&raw, blk.row_count as usize, MAX_BATCH_DECODED_BYTES)
            .unwrap();
        for r in 0..refs.len() {
            if refs.row_kind(r) == crate::payload::FLAT_REF_CHUNKS {
                let (_, cids) = refs.chunk_refs(r);
                let fid = l0_dir.chunks()[cids[0] as usize].frame_id;
                let global_row = u64::from(blk.first_row) + r as u64;
                if fid == 0 && frame0_row.is_none() {
                    frame0_row = Some(global_row);
                } else if fid == 7 && frame7_row.is_none() {
                    frame7_row = Some(global_row);
                }
            }
        }
    }
    let row0 = frame0_row.expect("expected a row in L0 frame 0");
    let row7 = frame7_row.expect("expected a row in L0 frame 7");

    // First call: cold `L0PayloadDir` cache, reads dir init + frame 0 only (< l0_len / 2).
    counting.take_ranges();
    let b1 = reader
        .take_rows_with_limits(&[row0], Some(&[0, 1]), 1, None, None)
        .unwrap();
    let ranges1 = counting.take_ranges();
    let l0_read1 = l0_bytes_in_range(&ranges1, l0_start, l0_end);
    assert!(
        l0_read1 > 0 && l0_read1 < l0_len / 2,
        "expected first take_rows to read dir + 1 frame (< {}), got {l0_read1}",
        l0_len / 2
    );
    let c1 = concat_scanned_batches(reader.meta().schema(), &b1);
    assert_eq!(c1.num_rows(), 1);
    let pcol1 = c1.column(1).unwrap().materialize().unwrap();
    let u1 = as_utf8_view(&pcol1);
    assert_eq!(u1.get(0), Some(payloads[row0 as usize].as_str()));

    // Second call: `L0PayloadDir` cache hit — header/directory at `l0_start` is NOT re-read,
    // only frame 7 is fetched, and exact decoded payload matches.
    let b2 = reader
        .take_rows_with_limits(&[row7], Some(&[0, 1]), 1, None, None)
        .unwrap();
    let ranges2 = counting.take_ranges();
    let l0_read2 = l0_bytes_in_range(&ranges2, l0_start, l0_end);
    assert!(
        l0_read2 > 0 && l0_read2 < l0_len / 2,
        "expected cached take_rows to read only frame 7 (< {}), got {l0_read2}",
        l0_len / 2
    );
    assert!(
        !ranges2.iter().any(|r| r.start == l0_start),
        "expected L0PayloadDir cache hit (no re-read starting at l0_start={l0_start}), got ranges {ranges2:?}"
    );
    let c2 = concat_scanned_batches(reader.meta().schema(), &b2);
    assert_eq!(c2.num_rows(), 1);
    let pcol2 = c2.column(1).unwrap().materialize().unwrap();
    let u2 = as_utf8_view(&pcol2);
    assert_eq!(u2.get(0), Some(payloads[row7 as usize].as_str()));
}

#[test]
fn take_rows_skips_l0_reads_when_selected_rows_are_null_or_inline() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("payload", PhysicalType::Utf8, true),
    ])
    .unwrap();

    // MB 0 (rows 0..16): alternating null and short inline strings.
    // MB 1 (rows 16..32): large payloads forcing a populated L0 payload region.
    let mut vals: Vec<Option<String>> = Vec::with_capacity(32);
    for i in 0..16usize {
        if i % 2 == 0 {
            vals.push(None);
        } else {
            vals.push(Some(format!("inline_row_{i}")));
        }
    }
    let big = "X".repeat(64 * 1024);
    for i in 16..32usize {
        vals.push(Some(format!("big_l0_{i}_{big}")));
    }

    let mut opts = test_spans_write_options(WriteProfile::L0Fast);
    opts.row_group_size = 64;
    opts.mini_block_size = 16;
    opts.payload_cols = vec!["payload".to_owned()];
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        let validity: Vec<bool> = vals.iter().map(Option::is_some).collect();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64((0..32).collect()), None)
                        .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(
                                vals.iter().map(|v| v.as_deref().unwrap_or("")),
                            )
                            .unwrap(),
                        ),
                        Some(Bitmap::from_bools(&validity)),
                    )
                    .unwrap(),
                ),
            ],
            32,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let counting = Arc::new(CountingL0Reader::new(file_bytes));
    let reader = CetraReader::open(counting.clone(), None).unwrap();
    let rg0 = &reader.meta().rg_dir[0];
    let l0_start = rg0.l0_payload_offset;
    let l0_end = l0_start + u64::from(rg0.l0_payload_len);
    assert!(rg0.l0_payload_len > 0);

    counting.take_ranges();
    let batches = reader
        .take_rows_with_limits(&[0, 1, 2, 3], Some(&[0, 1]), 1, None, None)
        .unwrap();
    let ranges = counting.take_ranges();
    let l0_bytes_read = l0_bytes_in_range(&ranges, l0_start, l0_end);
    assert_eq!(
        l0_bytes_read, 0,
        "expected 0 bytes read from L0 region {l0_start}..{l0_end} for null/inline rows, got ranges {ranges:?}"
    );

    let out = concat_scanned_batches(reader.meta().schema(), &batches);
    assert_eq!(out.num_rows(), 4);
    let pcol = out.column(1).unwrap().materialize().unwrap();
    let u = as_utf8_view(&pcol);
    assert!(pcol.is_null(0));
    assert_eq!(u.get(1), Some("inline_row_1"));
    assert!(pcol.is_null(2));
    assert_eq!(u.get(3), Some("inline_row_3"));
}

#[test]
fn take_rows_caches_decompressed_l0_frames_across_consecutive_batches() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("payload_a", PhysicalType::Utf8, false),
        FormatField::new("payload_b", PhysicalType::Utf8, false),
    ])
    .unwrap();

    // 50 rows * 2 payload columns * 2 KiB (~200 KiB total < 512 KiB L0P2 frame target) so all
    // chunks across both payload columns pack into a single shared 512 KiB L0P2 frame.
    let n_rows = 50usize;
    let mut payloads_a = Vec::with_capacity(n_rows);
    let mut payloads_b = Vec::with_capacity(n_rows);
    for i in 0..n_rows {
        payloads_a.push(format!("PA_{i:04}_{}", "A".repeat(2048)));
        payloads_b.push(format!("PB_{i:04}_{}", "B".repeat(2048)));
    }

    let mut opts = test_spans_write_options(WriteProfile::L0Fast);
    opts.row_group_size = 128;
    opts.mini_block_size = 16;
    opts.payload_cols = vec!["payload_a".to_owned(), "payload_b".to_owned()];
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Int64((0..n_rows as i64).collect()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(payloads_a.iter().map(String::as_str))
                                .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(payloads_b.iter().map(String::as_str))
                                .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n_rows,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let counting = Arc::new(CountingL0Reader::new(file_bytes.clone()));
    let reader = CetraReader::open(counting.clone(), None).unwrap();
    assert_eq!(reader.meta().rg_dir.len(), 1);
    let rg0 = &reader.meta().rg_dir[0];
    let l0_start = rg0.l0_payload_offset;
    let l0_len = u64::from(rg0.l0_payload_len);
    let l0_end = l0_start + l0_len;
    assert!(l0_len > 0);

    let l0_slice = &file_bytes[l0_start as usize..l0_end as usize];
    let l0_info = L0PayloadDir::parse_header(l0_slice, l0_len).unwrap();
    let l0_dir = L0PayloadDir::parse_tables(l0_slice, &l0_info, l0_len).unwrap();
    assert_eq!(
        l0_dir.frames().len(),
        1,
        "expected all chunks across both payload columns to share 1 L0P2 frame"
    );

    // First batch: rows 0..20 (populates L0PayloadDir and L0FrameCache).
    counting.take_ranges();
    let rows1: Vec<u64> = (0..20).collect();
    let b1 = reader.take_rows(&rows1, Some(&[0, 1, 2]), 1).unwrap();
    let ranges1 = counting.take_ranges();
    let l0_read1 = l0_bytes_in_range(&ranges1, l0_start, l0_end);
    assert!(
        l0_read1 > 0,
        "expected cold take_rows to read L0 dir + frame"
    );
    let c1 = concat_scanned_batches(reader.meta().schema(), &b1);
    assert_eq!(c1.num_rows(), 20);
    let col1_a = c1.column(1).unwrap().materialize().unwrap();
    let col1_b = c1.column(2).unwrap().materialize().unwrap();
    let u1_a = as_utf8_view(&col1_a);
    let u1_b = as_utf8_view(&col1_b);
    for i in 0..20 {
        assert_eq!(u1_a.get(i), Some(payloads_a[i].as_str()));
        assert_eq!(u1_b.get(i), Some(payloads_b[i].as_str()));
    }

    // Second batch: rows 20..40 in the same shared L0P2 frame -> zero L0 payload reads!
    let rows2: Vec<u64> = (20..40).collect();
    let b2 = reader.take_rows(&rows2, Some(&[0, 1, 2]), 1).unwrap();
    let ranges2 = counting.take_ranges();
    let l0_read2 = l0_bytes_in_range(&ranges2, l0_start, l0_end);
    assert_eq!(
        l0_read2, 0,
        "expected cached L0P2 frame to issue 0 L0 range reads, got ranges {ranges2:?}"
    );
    let c2 = concat_scanned_batches(reader.meta().schema(), &b2);
    assert_eq!(c2.num_rows(), 20);
    let col2_a = c2.column(1).unwrap().materialize().unwrap();
    let col2_b = c2.column(2).unwrap().materialize().unwrap();
    let u2_a = as_utf8_view(&col2_a);
    let u2_b = as_utf8_view(&col2_b);
    for i in 0..20 {
        assert_eq!(u2_a.get(i), Some(payloads_a[20 + i].as_str()));
        assert_eq!(u2_b.get(i), Some(payloads_b[20 + i].as_str()));
    }
}

#[test]
fn l0_frame_cache_enforces_entry_and_byte_caps() {
    use super::payload::{L0FrameCache, MAX_CACHED_L0_FRAME_BYTES, MAX_CACHED_L0_FRAMES};

    // 1. Entry count cap + LRU ordering.
    let mut cache = L0FrameCache::default();
    for fid in 0..(MAX_CACHED_L0_FRAMES as u32) {
        cache.insert(0, fid, Bytes::from(vec![fid as u8; 1024]));
    }
    assert_eq!(cache.len(), MAX_CACHED_L0_FRAMES);
    assert_eq!(cache.total_bytes(), MAX_CACHED_L0_FRAMES * 1024);

    // Touch fid=0 so fid=1 becomes the LRU victim.
    assert_eq!(cache.get(0, 0).as_deref(), Some(&[0u8; 1024][..]));

    // Inserting one more frame evicts fid=1, preserving fid=0 and the new frame.
    let next_fid = MAX_CACHED_L0_FRAMES as u32;
    cache.insert(0, next_fid, Bytes::from(vec![0xFEu8; 1024]));
    assert_eq!(cache.len(), MAX_CACHED_L0_FRAMES);
    assert_eq!(cache.total_bytes(), MAX_CACHED_L0_FRAMES * 1024);
    assert!(
        cache.get(0, 1).is_none(),
        "expected LRU victim fid=1 to be evicted"
    );
    assert!(
        cache.get(0, 0).is_some(),
        "expected recently accessed fid=0 to stay cached"
    );
    assert!(cache.get(0, next_fid).is_some());

    // Replacing an existing entry updates total_bytes accurately without leaking or underflowing.
    cache.insert(0, next_fid, Bytes::from(vec![0xFDu8; 2048]));
    assert_eq!(cache.len(), MAX_CACHED_L0_FRAMES);
    assert_eq!(
        cache.total_bytes(),
        (MAX_CACHED_L0_FRAMES - 1) * 1024 + 2048
    );

    // 2. Byte cap + oversized frame rejection.
    let mut byte_cache = L0FrameCache::default();
    let one_mib = 1024 * 1024;
    let max_one_mib_frames = MAX_CACHED_L0_FRAME_BYTES / one_mib;
    for fid in 0..=(max_one_mib_frames as u32) {
        byte_cache.insert(1, fid, Bytes::from(vec![fid as u8; one_mib]));
    }
    assert_eq!(byte_cache.len(), max_one_mib_frames);
    assert_eq!(byte_cache.total_bytes(), max_one_mib_frames * one_mib);
    assert!(
        byte_cache.get(1, 0).is_none(),
        "expected oldest 1 MiB frame to be evicted by byte cap"
    );

    // Frame larger than MAX_CACHED_L0_FRAME_BYTES is skipped without corrupting total_bytes.
    byte_cache.insert(
        2,
        0,
        Bytes::from(vec![0xABu8; MAX_CACHED_L0_FRAME_BYTES + 1]),
    );
    assert!(byte_cache.get(2, 0).is_none());
    assert_eq!(byte_cache.len(), max_one_mib_frames);
    assert_eq!(byte_cache.total_bytes(), max_one_mib_frames * one_mib);
}

#[test]
fn load_l0_dir_handles_directory_larger_than_64kib_initial_read() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("payload", PhysicalType::Utf8, false),
    ])
    .unwrap();

    // > 5_600 non-inline chunks in one RG so `frame_blooms_off > 64 KiB`, triggering the
    // two-read tail fetch in `CetraReader::load_l0_dir`.
    let n_rows = 6_000usize;
    let mut payloads = Vec::with_capacity(n_rows);
    let pad = "Z".repeat(280);
    for i in 0..n_rows {
        payloads.push(format!("DIR64K_{i:05}_{pad}"));
    }

    let mut opts = test_spans_write_options(WriteProfile::L0Fast);
    opts.row_group_size = 8_192;
    opts.mini_block_size = 256;
    opts.payload_cols = vec!["payload".to_owned()];
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Int64((0..n_rows as i64).collect()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(payloads.iter().map(String::as_str))
                                .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n_rows,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let counting = Arc::new(CountingL0Reader::new(file_bytes.clone()));
    let reader = CetraReader::open(counting.clone(), None).unwrap();
    assert_eq!(reader.meta().rg_dir.len(), 1);
    let rg0 = &reader.meta().rg_dir[0];
    let l0_start = rg0.l0_payload_offset;
    let l0_len = u64::from(rg0.l0_payload_len);
    let l0_end = l0_start + l0_len;
    let l0_info =
        L0PayloadDir::parse_header(&file_bytes[l0_start as usize..l0_end as usize], l0_len)
            .unwrap();
    assert!(
        l0_info.frame_blooms_off > 64 * 1024,
        "expected frame_blooms_off > 64 KiB, got {}",
        l0_info.frame_blooms_off
    );
    assert!(l0_info.chunk_count >= n_rows);

    // First take_rows: rows near start -> triggers 1 exact read of l0_start..dir_end (`rg.l0_dir_len`).
    counting.take_ranges();
    let start_rows = [0u64, 1, 2];
    let b1 = reader.take_rows(&start_rows, Some(&[0, 1]), 1).unwrap();
    let ranges1 = counting.take_ranges();
    let dir_end = l0_start + u64::from(rg0.l0_dir_len);
    assert_eq!(dir_end, l0_start + l0_info.frame_blooms_off as u64);
    assert_eq!(
        ranges1.iter().filter(|r| r.start == l0_start).count(),
        1,
        "expected exactly 1 L0 dir read at {l0_start}, got {ranges1:?}"
    );
    assert!(
        ranges1
            .iter()
            .any(|r| r.start == l0_start && r.end == dir_end),
        "expected exact 1-GET L0 dir read {l0_start}..{dir_end}, got {ranges1:?}"
    );
    let c1 = concat_scanned_batches(reader.meta().schema(), &b1);
    let pcol1 = c1.column(1).unwrap().materialize().unwrap();
    let u1 = as_utf8_view(&pcol1);
    for (idx, &row) in start_rows.iter().enumerate() {
        assert_eq!(u1.get(idx), Some(payloads[row as usize].as_str()));
    }

    // Second take_rows: rows near end -> reuses cached L0PayloadDir (no dir reads at l0_start).
    let end_rows = [
        (n_rows - 3) as u64,
        (n_rows - 2) as u64,
        (n_rows - 1) as u64,
    ];
    let b2 = reader.take_rows(&end_rows, Some(&[0, 1]), 1).unwrap();
    let ranges2 = counting.take_ranges();
    assert!(
        !ranges2.iter().any(|r| r.start == l0_start),
        "expected cached L0PayloadDir reuse without dir reads, got {ranges2:?}"
    );
    let c2 = concat_scanned_batches(reader.meta().schema(), &b2);
    let pcol2 = c2.column(1).unwrap().materialize().unwrap();
    let u2 = as_utf8_view(&pcol2);
    for (idx, &row) in end_rows.iter().enumerate() {
        assert_eq!(u2.get(idx), Some(payloads[row as usize].as_str()));
    }
}

#[test]
fn cancel_flag_aborts_scan_and_pack_search() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::hooks::{AtomicCancelFlag, CancelFlag};

    struct CountdownCancelFlag {
        polls: AtomicUsize,
        trip_after: usize,
        tripped: AtomicBool,
    }

    impl CountdownCancelFlag {
        fn new(trip_after: usize) -> Self {
            Self {
                polls: AtomicUsize::new(0),
                trip_after,
                tripped: AtomicBool::new(false),
            }
        }
    }

    impl CancelFlag for CountdownCancelFlag {
        fn is_cancelled(&self) -> bool {
            let n = self.polls.fetch_add(1, Ordering::Relaxed) + 1;
            if n >= self.trip_after {
                self.tripped.store(true, Ordering::Release);
            }
            self.tripped.load(Ordering::Acquire)
        }
    }

    let schema = make_spans_schema();
    let b0 = make_spans_batch(&schema, 0, 128);
    let b1 = make_spans_batch(&schema, 128, 128);

    let pack_id = [0x7Au8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.sort_cols = vec![2];
    opts.row_group_size = 128;
    opts.mini_block_size = 32;
    opts.pack_id = Some(pack_id);
    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        w.write_batch(&b0).unwrap();
        w.write_batch(&b1).unwrap();
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    let s3 = Arc::new(SimulatedS3Reader::new(
        Arc::new(SliceReader::new(file_bytes)),
        SimulatedS3Config::default(),
    ));
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert_bytes(pack_id, pack_bytes).unwrap();
    let reader = Arc::new(
        CetraReader::open(
            Arc::clone(&s3) as Arc<dyn RangeReader>,
            Some(Arc::new(resolver)),
        )
        .unwrap(),
    );

    // 1. Pre-cancelled flag aborts plain scan before issuing any range GETs.
    let pre = Arc::new(AtomicCancelFlag::new());
    pre.cancel();
    let pre_dyn: Arc<dyn CancelFlag> = Arc::clone(&pre) as Arc<dyn CancelFlag>;
    s3.reset_counters();
    let mut scan_it = reader.scan_iter(ScanRequest::default()).unwrap();
    assert!(matches!(
        scan_it.next_batch(Some(&pre_dyn), None),
        Err(FormatError::Cancelled)
    ));
    assert_eq!(s3.counters().gets, 0);

    // 2. Pre-cancelled flag aborts pack substring search before issuing any GETs.
    let pack_req = ScanRequest {
        projection: Some(vec![0, 15]),
        substrings: vec![vec![SubstringQuery::like("input", "row 130")]],
        ..ScanRequest::default()
    };
    s3.reset_counters();
    let mut pack_it = reader.scan_iter(pack_req).unwrap();
    assert!(matches!(
        pack_it.next_batch(Some(&pre_dyn), None),
        Err(FormatError::Cancelled)
    ));
    assert_eq!(s3.counters().gets, 0);

    // 3. Mid-scan cancellation aborts pack substring search after yielding initial batches.
    let mid_flag = Arc::new(AtomicCancelFlag::new());
    let mid_dyn: Arc<dyn CancelFlag> = Arc::clone(&mid_flag) as Arc<dyn CancelFlag>;
    let multi_rg_pack_req = ScanRequest {
        projection: Some(vec![0, 16]),
        substrings: vec![vec![SubstringQuery::like("output", "response for row")]],
        ..ScanRequest::default()
    };
    let mut mid_it = reader.scan_iter(multi_rg_pack_req.clone()).unwrap();
    let first = mid_it.next_batch(Some(&mid_dyn), None).unwrap();
    assert!(first.is_some());
    mid_flag.cancel();
    assert!(matches!(
        mid_it.next_batch(Some(&mid_dyn), None),
        Err(FormatError::Cancelled)
    ));

    // 4. Custom CancelFlag tripping on first poll inside pack search returns Cancelled.
    let countdown: Arc<dyn CancelFlag> = Arc::new(CountdownCancelFlag::new(1));
    let mut cd_it = reader.scan_iter(multi_rg_pack_req).unwrap();
    assert!(matches!(
        cd_it.next_batch(Some(&countdown), None),
        Err(FormatError::Cancelled)
    ));

    // 5. Pre-cancelled flag aborts Top-K scan.
    let mut topk_it = reader
        .scan_iter(ScanRequest {
            top_k: Some(TopKSpec::desc(2, 8)),
            ..ScanRequest::default()
        })
        .unwrap();
    assert!(matches!(
        topk_it.next_batch(Some(&pre_dyn), None),
        Err(FormatError::Cancelled)
    ));
}

#[test]
fn memory_budget_exceeded_returns_memory_exceeded_error() {
    use crate::hooks::{FixedMemoryBudget, MemoryBudget};

    struct TrackingBudget {
        inner: FixedMemoryBudget,
        oom_rejections: usize,
    }

    impl MemoryBudget for TrackingBudget {
        fn try_grow(&mut self, delta: usize) -> Result<(), FormatError> {
            match self.inner.try_grow(delta) {
                Ok(()) => Ok(()),
                Err(FormatError::MemoryExceeded) => {
                    self.oom_rejections += 1;
                    Err(FormatError::MemoryExceeded)
                }
                Err(other) => Err(other),
            }
        }

        fn shrink(&mut self, delta: usize) {
            self.inner.shrink(delta);
        }

        fn size(&self) -> usize {
            self.inner.size()
        }
    }

    let schema = make_spans_schema();
    let b0 = make_spans_batch(&schema, 0, 128);
    let b1 = make_spans_batch(&schema, 128, 128);

    let pack_id = [0x7Bu8; 16];
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.sort_cols = vec![2];
    opts.row_group_size = 128;
    opts.mini_block_size = 32;
    opts.pack_id = Some(pack_id);
    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        w.write_batch(&b0).unwrap();
        w.write_batch(&b1).unwrap();
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    let mut resolver = InMemoryPackResolver::new();
    resolver.insert_bytes(pack_id, pack_bytes).unwrap();
    let reader = Arc::new(
        CetraReader::open(
            Arc::new(SliceReader::new(file_bytes)),
            Some(Arc::new(resolver)),
        )
        .unwrap(),
    );

    // 1. scan_iter returns MemoryExceeded with full rollback on tiny budget.
    let mut tiny = TrackingBudget {
        inner: FixedMemoryBudget::new(128),
        oom_rejections: 0,
    };
    tiny.try_grow(32).unwrap();
    let mut scan_it = reader.scan_iter(ScanRequest::default()).unwrap();
    let err = scan_it.next_batch(None, Some(&mut tiny)).unwrap_err();
    assert!(matches!(err, FormatError::MemoryExceeded));
    assert_eq!(tiny.size(), 32);
    assert!(tiny.oom_rejections >= 1);

    // 2. Second batch exceeds cumulative budget -> rolls back to first batch size.
    let mut probe_it = reader
        .scan_iter(ScanRequest {
            projection: Some(vec![0, 2, 3]),
            ..ScanRequest::default()
        })
        .unwrap();
    let first_batch = probe_it.next_batch(None, None).unwrap().unwrap();
    let first_mem = first_batch.memory_bytes();
    assert!(first_mem > 0);
    let mut tight = FixedMemoryBudget::new(first_mem + 16);
    let mut scan_it2 = reader
        .scan_iter(ScanRequest {
            projection: Some(vec![0, 2, 3]),
            ..ScanRequest::default()
        })
        .unwrap();
    let got_first = scan_it2
        .next_batch(None, Some(&mut tight))
        .unwrap()
        .unwrap();
    assert_eq!(tight.size(), got_first.memory_bytes());
    let second_err = scan_it2.next_batch(None, Some(&mut tight)).unwrap_err();
    assert!(matches!(second_err, FormatError::MemoryExceeded));
    assert_eq!(tight.size(), got_first.memory_bytes());

    // 3. take_rows_with_limits returns MemoryExceeded with full rollback.
    let err = reader
        .take_rows_with_limits(&[0, 32, 64, 128, 200], None, 1, None, Some(&mut tiny))
        .unwrap_err();
    assert!(matches!(err, FormatError::MemoryExceeded));
    assert_eq!(tiny.size(), 32);

    // 4. Top-K scan_iter returns MemoryExceeded with full rollback when budget is tiny.
    let mut topk_it = reader
        .scan_iter(ScanRequest {
            top_k: Some(TopKSpec::desc(2, 16)),
            ..ScanRequest::default()
        })
        .unwrap();
    let topk_err = topk_it.next_batch(None, Some(&mut tiny)).unwrap_err();
    assert!(matches!(topk_err, FormatError::MemoryExceeded));
    assert_eq!(tiny.size(), 32);
}

#[test]
fn header_rejects_dynamic_flag_bits_and_static_flag_mismatch() {
    use crate::format::{
        CHECKSUM_ALG_CRC32C, DYNAMIC_FILE_FLAGS, FILE_HEADER_LEN, FLAG_HAS_PACK_REFS,
        FLAG_HAS_SHREDDED_MAPS, FLAG_HAS_TRIGRAM_INDEX, FLAG_HOT_TAIL_LZ4, FLAG_HOT_TAIL_ZSTD,
        FLAG_L1_COMPACT, FORMAT_VERSION, FileHeader, POSTSCRIPT_LEN, Postscript,
    };

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("name", PhysicalType::Utf8, false),
    ])
    .unwrap();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![1, 2, 3, 4]), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["a", "b", "c", "d"]).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        4,
    )
    .unwrap();

    // Build an L0Fast file (static header flags == 0, postscript may have dynamic flags).
    let mut l0_opts = WriteOptions::new(WriteProfile::L0Fast);
    l0_opts.compress_hot_tail_lz4 = true;
    let mut l0_bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut l0_bytes),
        Arc::clone(&schema),
        l0_opts,
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    // 1. FileHeader::decode & CetraReader::open reject any dynamic flag bit in FileHeader.
    for bit in [
        FLAG_HAS_PACK_REFS,
        FLAG_HAS_SHREDDED_MAPS,
        FLAG_HAS_TRIGRAM_INDEX,
        FLAG_HOT_TAIL_LZ4,
        FLAG_HOT_TAIL_ZSTD,
        DYNAMIC_FILE_FLAGS,
    ] {
        let bad_hdr = FileHeader {
            format_version: FORMAT_VERSION,
            flags: bit,
            reserved_kind: 0,
            checksum_alg: CHECKSUM_ALG_CRC32C,
            reserved0: 0,
            required_features: 0,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
        }
        .encode();
        assert!(matches!(
            FileHeader::decode(&bad_hdr),
            Err(FormatError::Corrupt { .. })
        ));

        let mut mutated = l0_bytes.clone();
        mutated[..FILE_HEADER_LEN].copy_from_slice(&bad_hdr);
        assert!(matches!(
            CetraReader::open(Arc::new(SliceReader::new(mutated)), None),
            Err(FormatError::Corrupt { .. })
        ));
    }

    // 2. Static flag mismatch between FileHeader (FLAG_L1_COMPACT) and Postscript (0) is rejected
    // both on full-tail open and via verify_full when tail hint excludes offset 0.
    let mismatch_hdr = FileHeader {
        format_version: FORMAT_VERSION,
        flags: FLAG_L1_COMPACT,
        reserved_kind: 0,
        checksum_alg: CHECKSUM_ALG_CRC32C,
        reserved0: 0,
        required_features: 0,
        enc_envelope_offset: 0,
        enc_envelope_len: 0,
    }
    .encode();
    let mut mismatched = l0_bytes.clone();
    mismatched[..FILE_HEADER_LEN].copy_from_slice(&mismatch_hdr);
    assert!(matches!(
        CetraReader::open(Arc::new(SliceReader::new(mismatched.clone())), None),
        Err(FormatError::Corrupt { .. })
    ));

    let ps = Postscript::decode(&mismatched[mismatched.len() - POSTSCRIPT_LEN..]).unwrap();
    let meta =
        CetraFileMeta::read_from(&SliceReader::new(mismatched.clone()), Some(ps.hot_tail_len))
            .unwrap();
    let cetra_reader =
        CetraReader::open_with_meta(Arc::new(SliceReader::new(mismatched)), meta, None).unwrap();
    assert!(matches!(
        cetra_reader.verify_full(),
        Err(FormatError::Corrupt { .. })
    ));
}

#[test]
fn time_range_prunes_arbitrary_timestamp_column_name() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("event_at", PhysicalType::timestamp_utc(), false),
        FormatField::new("other_at", PhysicalType::timestamp_utc(), false),
        FormatField::new("seq", PhysicalType::Int64, false),
    ])
    .unwrap();

    let n = 64usize;
    let event_at: Vec<i64> = (0..n as i64).map(|i| 1_000 + i * 100).collect();
    let other_at: Vec<i64> = (0..n as i64).map(|i| 9_000_000 + i * 100).collect();
    let seq: Vec<i64> = (0..n as i64).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: event_at,
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: other_at,
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(seq), None).unwrap()),
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.sort_cols = vec![0];
    opts.row_group_size = 16;
    opts.mini_block_size = 8;

    let mut bytes = Vec::new();
    let mut w = CetraWriter::new(
        std::io::Cursor::new(&mut bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    w.finish().unwrap();

    let reader = Arc::new(CetraReader::open(Arc::new(SliceReader::new(bytes)), None).unwrap());

    // 1. Filters & prunes by arbitrary `event_at` column.
    let res = reader
        .scan(&ScanRequest {
            projection: Some(vec![2]),
            time_range: TimeRange::new("event_at", Some(1_800), Some(2_400)),
            ..ScanRequest::default()
        })
        .unwrap();
    let got: usize = res.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(got, 7); // rows 8..=14

    // 2. Also filters by a second arbitrary `other_at` column independently.
    let res_other = reader
        .scan(&ScanRequest {
            projection: Some(vec![2]),
            time_range: TimeRange::new("other_at", Some(9_001_000), Some(9_001_200)),
            ..ScanRequest::default()
        })
        .unwrap();
    let got_other: usize = res_other.iter().map(DecodedBatch::num_rows).sum();
    assert_eq!(got_other, 3); // rows 10..=12

    // 3. Schema evolution: absent time column returns Ok(None) (no pruning, returns all rows).
    let res_absent = reader
        .scan(&ScanRequest {
            projection: Some(vec![2]),
            time_range: TimeRange::new("missing_ts", Some(0), Some(10)),
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(
        res_absent.iter().map(DecodedBatch::num_rows).sum::<usize>(),
        n
    );

    // 4. Bounds without column name -> SchemaMismatch.
    let err_no_col = reader
        .scan(&ScanRequest {
            time_range: TimeRange {
                column: None,
                min_ns: Some(0),
                max_ns: Some(10_000),
            },
            ..ScanRequest::default()
        })
        .unwrap_err();
    assert!(matches!(err_no_col, FormatError::SchemaMismatch { .. }));

    // 5. Non-timestamp column -> SchemaMismatch across scan, scan_iter, and scan_top_k_files
    //    (even when time_range is empty!).
    let bad_tr = TimeRange::new("seq", Some(100), Some(50));
    let err_scan = reader
        .scan(&ScanRequest {
            time_range: bad_tr.clone(),
            ..ScanRequest::default()
        })
        .unwrap_err();
    assert!(matches!(err_scan, FormatError::SchemaMismatch { .. }));

    let err_iter = Arc::clone(&reader)
        .scan_iter(ScanRequest {
            time_range: bad_tr.clone(),
            ..ScanRequest::default()
        })
        .unwrap_err();
    assert!(matches!(err_iter, FormatError::SchemaMismatch { .. }));

    let err_topk = CetraReader::scan_top_k_files(
        &[reader.as_ref()],
        &ScanRequest {
            time_range: bad_tr,
            top_k: Some(TopKSpec::desc(2, 5)),
            ..ScanRequest::default()
        },
    )
    .unwrap_err();
    assert!(matches!(err_topk, FormatError::SchemaMismatch { .. }));
}

#[test]
fn embedded_pack_rejects_overlap_and_mutual_exclusion_with_pack_paths() {
    use crate::format::{
        CHECKSUM_ALG_CRC32C, FILE_HEADER_LEN, FLAG_HAS_PACK_PATHS, FLAG_HAS_PACK_REFS,
        FLAG_HOT_TAIL_LZ4, FLAG_L1_COMPACT, FORMAT_VERSION, FileHeader, FileSchemaMeta,
        PACK_HEADER_LEN, PACK_POSTSCRIPT_LEN, encode_schema,
    };
    use crate::writer::{EmbeddedPackOptions, PackMode};

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("body", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let payloads: Vec<String> = (0..4)
        .map(|i| format!("payload_{i}_{}", "x".repeat(400)))
        .collect();
    let refs: Vec<&str> = payloads.iter().map(String::as_str).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![0, 1, 2, 3]), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(Utf8Buffer::try_from_slices(refs).unwrap()),
                    None,
                )
                .unwrap(),
            ),
        ],
        4,
    )
    .unwrap();

    let fixed_pack_id = [0x44u8; 16];
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.payload_cols = vec!["body".to_owned()];
    opts.narrow_trigram_cols = vec!["body".to_owned()];
    opts.pack_id = Some(fixed_pack_id);
    opts.compress_hot_tail_lz4 = false;
    opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions {
        pack_options: test_pack_opts(),
        spill_threshold_bytes: 32 * 1024 * 1024,
    });

    let mut valid_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut valid_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let valid_meta =
        CetraFileMeta::read_from(&SliceReader::new(valid_bytes.clone()), None).unwrap();
    let (emb_off, emb_len) = valid_meta.embedded_pack().unwrap();

    // Helper to rebuild Hot Tail + Postscript with custom `flags` / `schema_meta`.
    let rewrite_tail = |base: &[u8], new_flags: u16, new_schema_meta: &FileSchemaMeta| -> Vec<u8> {
        let old_ps = Postscript::decode(&base[base.len() - POSTSCRIPT_LEN..]).unwrap();
        let old_tail_start = base.len() - old_ps.hot_tail_len as usize;
        let old_body = &base[old_tail_start..base.len() - POSTSCRIPT_LEN];
        let new_schema_bytes = encode_schema(new_schema_meta).unwrap();
        let old_schema_len = old_ps.schema_len as usize;
        let delta = new_schema_bytes.len() as isize - old_schema_len as isize;
        let shift = |off: u32| -> u32 { (off as isize + delta) as u32 };

        let mut new_body = Vec::new();
        new_body.extend_from_slice(&new_schema_bytes);
        new_body.extend_from_slice(&old_body[old_schema_len..]);

        let mut new_ps = old_ps;
        new_ps.flags = new_flags & !(FLAG_HOT_TAIL_LZ4 | FLAG_HOT_TAIL_ZSTD);
        new_ps.schema_len = new_schema_bytes.len() as u32;
        new_ps.col_dir_off = shift(old_ps.col_dir_off);
        new_ps.rg_dir_off = shift(old_ps.rg_dir_off);
        new_ps.block_dir_off = shift(old_ps.block_dir_off);
        new_ps.hot_bloom_off = shift(old_ps.hot_bloom_off);
        new_ps.hot_dict_off = shift(old_ps.hot_dict_off);
        new_ps.lazy_dir_off = shift(old_ps.lazy_dir_off);
        new_ps.hot_tail_raw_len = new_body.len() as u32;
        new_ps.hot_tail_len = (new_body.len() + POSTSCRIPT_LEN) as u32;
        new_ps.hot_tail_crc32c = crc32c::crc32c(&new_body);

        let mut out = base[..old_tail_start].to_vec();
        out.extend_from_slice(&new_body);
        out.extend_from_slice(&new_ps.encode());
        out
    };

    // 1. FLAG_EMBEDDED_PACK | FLAG_HAS_PACK_PATHS rejected.
    let mut bad_mutual = valid_bytes.clone();
    {
        let mut ps = Postscript::decode(&bad_mutual[bad_mutual.len() - POSTSCRIPT_LEN..]).unwrap();
        ps.flags |= FLAG_HAS_PACK_PATHS;
        let start = bad_mutual.len() - POSTSCRIPT_LEN;
        bad_mutual[start..].copy_from_slice(&ps.encode());
    }
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(bad_mutual), None),
        Err(FormatError::Corrupt { .. })
    ));

    // 2. FLAG_EMBEDDED_PACK without FLAG_HAS_PACK_REFS rejected.
    let mut no_refs = valid_bytes.clone();
    {
        let mut ps = Postscript::decode(&no_refs[no_refs.len() - POSTSCRIPT_LEN..]).unwrap();
        ps.flags &= !FLAG_HAS_PACK_REFS;
        let start = no_refs.len() - POSTSCRIPT_LEN;
        no_refs[start..].copy_from_slice(&ps.encode());
    }
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(no_refs), None),
        Err(FormatError::Corrupt { .. })
    ));

    // 3. FLAG_EMBEDDED_PACK without FLAG_L1_COMPACT rejected.
    let mut no_l1 = valid_bytes.clone();
    {
        let mut ps = Postscript::decode(&no_l1[no_l1.len() - POSTSCRIPT_LEN..]).unwrap();
        ps.flags &= !FLAG_L1_COMPACT;
        let hdr = FileHeader {
            format_version: FORMAT_VERSION,
            flags: 0,
            reserved_kind: 0,
            checksum_alg: CHECKSUM_ALG_CRC32C,
            reserved0: 0,
            required_features: 0,
            enc_envelope_offset: 0,
            enc_envelope_len: 0,
        };
        no_l1[..FILE_HEADER_LEN].copy_from_slice(&hdr.encode());
        let start = no_l1.len() - POSTSCRIPT_LEN;
        no_l1[start..].copy_from_slice(&ps.encode());
    }
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(no_l1), None),
        Err(FormatError::Corrupt { .. })
    ));

    // 4. Embedded pack smaller than PACK_HEADER_LEN + PACK_POSTSCRIPT_LEN rejected.
    let mut too_small_meta = valid_meta.schema_meta.clone();
    too_small_meta.embedded_pack =
        Some((emb_off, (PACK_HEADER_LEN + PACK_POSTSCRIPT_LEN - 1) as u64));
    let too_small = rewrite_tail(&valid_bytes, valid_meta.postscript.flags, &too_small_meta);
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(too_small), None),
        Err(FormatError::Corrupt { .. })
    ));

    // 5. Embedded pack overlapping preceding RG (offset < max_rg_end) rejected.
    let mut overlap_rg_meta = valid_meta.schema_meta.clone();
    overlap_rg_meta.embedded_pack = Some((emb_off - 1, emb_len));
    let overlap_rg = rewrite_tail(&valid_bytes, valid_meta.postscript.flags, &overlap_rg_meta);
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(overlap_rg), None),
        Err(FormatError::Corrupt { .. })
    ));

    // 6. Embedded pack overlapping lazy index / hot tail (offset + len > min_lazy_off) rejected.
    let mut overlap_lazy_meta = valid_meta.schema_meta.clone();
    overlap_lazy_meta.embedded_pack = Some((emb_off, emb_len + 1));
    let overlap_lazy = rewrite_tail(
        &valid_bytes,
        valid_meta.postscript.flags,
        &overlap_lazy_meta,
    );
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(overlap_lazy), None),
        Err(FormatError::Corrupt { .. })
    ));

    // 7. Embedded pack offset + len overflow rejected.
    let mut overflow_meta = valid_meta.schema_meta.clone();
    overflow_meta.embedded_pack = Some((
        u64::MAX - 10,
        (PACK_HEADER_LEN + PACK_POSTSCRIPT_LEN) as u64,
    ));
    let overflow_bytes = rewrite_tail(&valid_bytes, valid_meta.postscript.flags, &overflow_meta);
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(overflow_bytes), None),
        Err(FormatError::BoundsExceeded { .. })
    ));

    // 8. External PackResolver with colliding UUID cannot shadow embedded pack!
    let mut bogus_pb = ChunkPackBuilder::new(fixed_pack_id, test_pack_opts());
    bogus_pb.intern_chunk(&vec![b'Z'; 400]).unwrap();
    let mut bogus_pack_bytes = Vec::new();
    bogus_pb.finish(&mut bogus_pack_bytes).unwrap();
    let bogus_pr =
        Arc::new(ChunkPackReader::open(Arc::new(SliceReader::new(bogus_pack_bytes))).unwrap());
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert(fixed_pack_id, bogus_pr);

    let r = CetraReader::open(
        Arc::new(SliceReader::new(valid_bytes)),
        Some(Arc::new(resolver)),
    )
    .unwrap();
    let res = r
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            substrings: vec![vec![SubstringQuery {
                column: "body".to_owned(),
                needle: b"payload_2".to_vec(),
                case_insensitive: false,
            }]],
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(res.iter().map(DecodedBatch::num_rows).sum::<usize>(), 1);
    let hit_batch = res[0].compact().unwrap();
    assert_eq!(
        hit_batch.column(0).unwrap().get_scalar(0).unwrap(),
        ScalarValue::Int64(2)
    );
}

#[test]
fn map_utf8_shredded_fast_path_preserved_under_unified_map_type() {
    let attrs_dt = PhysicalType::map_utf8();
    assert!(attrs_dt.is_map_utf8());
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("attributes", attrs_dt, true),
    ])
    .unwrap();

    let n = 64usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let mut offsets = vec![0u32];
    let mut keys = Vec::new();
    let mut vals = Vec::new();
    let mut val_valid = Vec::new();
    let mut row_valid = Vec::with_capacity(n);

    for i in 0..n {
        if i == 17 {
            row_valid.push(false);
            offsets.push(keys.len() as u32);
            continue;
        }
        row_valid.push(true);
        // Hot keys promoted to shredded sub-columns: "service" and "env".
        keys.push("service".to_owned());
        vals.push(format!("svc_{}", i % 4));
        val_valid.push(true);
        if i % 10 != 0 {
            keys.push("env".to_owned());
            if i == 5 {
                vals.push(String::new());
                val_valid.push(false);
            } else {
                vals.push(if i % 2 == 0 { "prod" } else { "staging" }.to_owned());
                val_valid.push(true);
            }
        }
        // Rare residual key only on a few rows.
        if i % 8 == 0 {
            keys.push(format!("req_id_{i}"));
            vals.push(format!("r_{i}"));
            val_valid.push(true);
        }
        offsets.push(keys.len() as u32);
    }

    let mk_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let mv_refs: Vec<&str> = vals.iter().map(String::as_str).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::MapUtf8(Box::new(
                        MapUtf8Buffer::try_new(
                            offsets,
                            RawUtf8Buffer::try_from_slices(mk_refs).unwrap(),
                            RawUtf8Buffer::try_from_slices(mv_refs).unwrap(),
                            Some(Bitmap::from_bools(&val_valid)),
                        )
                        .unwrap(),
                    )),
                    Some(Bitmap::from_bools(&row_valid)),
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let opts = test_spans_write_options(WriteProfile::L1Compact);
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();
    assert!(
        !reader.meta().schema_meta.shredded_maps.is_empty(),
        "expected unified Map(Utf8, Utf8, true) to promote hot shredded sub-columns"
    );
    let sm = &reader.meta().schema_meta.shredded_maps[0];
    assert!(sm.keys.iter().any(|k| k.key == "service"));
    assert!(sm.keys.iter().any(|k| k.key == "env"));

    // 1. MapReadMode::Full
    let full_batches = reader
        .scan(&ScanRequest {
            map_projections: HashMap::from([("attributes".to_owned(), MapReadMode::Full)]),
            ..ScanRequest::default()
        })
        .unwrap();
    let full = concat_scanned_batches(&schema, &full_batches);
    assert_eq!(full.num_rows(), n);
    let full_attrs = full.column(1).unwrap().materialize().unwrap();
    let orig_attrs = batch.column(1).unwrap().materialize().unwrap();
    let sorted_map_pairs =
        |col: &DecodedFlatColumn, row: usize| -> Option<Vec<(String, Option<String>)>> {
            if col.is_null(row) {
                return None;
            }
            let ScalarValue::Map(m) = col.get_scalar(row).unwrap() else {
                panic!("expected Map scalar");
            };
            let mut pairs: Vec<(String, Option<String>)> = m
                .entries
                .into_iter()
                .map(|(k, v)| {
                    let ScalarValue::Utf8(ks) = k else {
                        panic!("expected Utf8 key");
                    };
                    let vs = match v {
                        ScalarValue::Null(_) => None,
                        ScalarValue::Utf8(s) => Some(s),
                        _ => panic!("expected Utf8/Null value"),
                    };
                    (ks, vs)
                })
                .collect();
            pairs.sort();
            Some(pairs)
        };
    for r in 0..n {
        assert_eq!(
            sorted_map_pairs(&full_attrs, r),
            sorted_map_pairs(&orig_attrs, r),
            "row {r} mismatch in MapReadMode::Full"
        );
    }

    // 2. MapReadMode::KeysOnly
    let ko_batches = reader
        .scan(&ScanRequest {
            map_projections: HashMap::from([("attributes".to_owned(), MapReadMode::KeysOnly)]),
            ..ScanRequest::default()
        })
        .unwrap();
    let ko = concat_scanned_batches(&schema, &ko_batches);
    let ko_attrs = ko.column(1).unwrap().materialize().unwrap();
    assert!(ko_attrs.is_null(17));
    let ScalarValue::Map(row8_ko_map) = ko_attrs.get_scalar(8).unwrap() else {
        panic!("expected Map scalar");
    };
    let mut row8_keys: Vec<String> = row8_ko_map
        .entries
        .into_iter()
        .map(|(k, v)| {
            assert_eq!(v, ScalarValue::Utf8(String::new()));
            let ScalarValue::Utf8(ks) = k else {
                panic!("expected Utf8 key");
            };
            ks
        })
        .collect();
    row8_keys.sort();
    assert_eq!(row8_keys, vec!["env", "req_id_8", "service"]);

    // 3. MapReadMode::Keys(["service", "req_id_8"]) (one promoted sub-column + one residual key)
    let proj_batches = reader
        .scan(&ScanRequest {
            map_projections: HashMap::from([(
                "attributes".to_owned(),
                MapReadMode::Keys(vec!["service".to_owned(), "req_id_8".to_owned()]),
            )]),
            ..ScanRequest::default()
        })
        .unwrap();
    let proj = concat_scanned_batches(&schema, &proj_batches);
    let proj_attrs = proj.column(1).unwrap().materialize().unwrap();
    assert!(proj_attrs.is_null(17));
    let ScalarValue::Map(row8_proj_map) = proj_attrs.get_scalar(8).unwrap() else {
        panic!("expected Map scalar");
    };
    let mut row8_proj = row8_proj_map.entries;
    row8_proj.sort_by(|a, b| match (&a.0, &b.0) {
        (ScalarValue::Utf8(ka), ScalarValue::Utf8(kb)) => ka.cmp(kb),
        _ => std::cmp::Ordering::Equal,
    });
    assert_eq!(
        row8_proj,
        vec![
            (
                ScalarValue::Utf8("req_id_8".to_owned()),
                ScalarValue::Utf8("r_8".to_owned()),
            ),
            (
                ScalarValue::Utf8("service".to_owned()),
                ScalarValue::Utf8("svc_0".to_owned()),
            ),
        ]
    );
    let ScalarValue::Map(row5_proj_map) = proj_attrs.get_scalar(5).unwrap() else {
        panic!("expected Map scalar");
    };
    let row5_proj = row5_proj_map.entries;
    assert_eq!(
        row5_proj,
        vec![(
            ScalarValue::Utf8("service".to_owned()),
            ScalarValue::Utf8("svc_1".to_owned()),
        )]
    );
}

#[test]
fn shredded_struct_corrupt_tree_orphan_pidx_and_varlen_mismatches_rejected() {
    use crate::codec::nested::decode_shredded_list_header;
    use crate::format::{
        BLOCK_FLAG_HAS_NULLS, COL_FLAG_IS_VARLEN_CHILD, FLAG_HAS_SHREDDED_STRUCTS, FileSchemaMeta,
        MAX_PHYSICAL_COLUMNS, decode_schema_with_flags, encode_schema,
    };

    // 1. Exponential nested-struct / node-budget DoS wire payload rejected without OOM.
    {
        let mut schema_wire = Vec::new();
        schema_wire.push(0u8); // sort_cols = 0
        schema_wire.extend_from_slice(&0u16.to_le_bytes()); // pack_ids = 0
        schema_wire.extend_from_slice(&1u16.to_le_bytes()); // 1 logical column
        schema_wire.extend_from_slice(&1u16.to_le_bytes()); // field name len
        schema_wire.push(b's');
        schema_wire.push(28u8); // PhysicalType::Struct tag
        let too_many = (MAX_PHYSICAL_COLUMNS + 1) as u16;
        schema_wire.extend_from_slice(&too_many.to_le_bytes());
        for _ in 0..too_many {
            schema_wire.extend_from_slice(&1u16.to_le_bytes());
            schema_wire.push(b'a');
            schema_wire.push(4u8); // Int64 tag
            schema_wire.push(1u8); // nullable
        }
        schema_wire.push(1u8); // nullable
        schema_wire.push(1u8); // LocalityGroup::WideRow
        schema_wire.extend_from_slice(&0u16.to_le_bytes()); // shredded_maps = 0
        assert!(matches!(
            decode_schema_with_flags(&schema_wire, 0),
            Err(FormatError::Corrupt { .. } | FormatError::BoundsExceeded { .. })
        ));
    }

    // 2. Non-zero counts_d[r] under a NULL list row in ShreddedListHeader rejected as Corrupt.
    {
        // outer_len = 2; row 0 is NULL (bit 0 = 0), row 1 is valid (bit 1 = 1).
        // counts_0 = [1, 1] violates canonical NULL-list compaction invariant!
        let raw = vec![
            0b0000_0010u8, // outer_nulls: row 0 null, row 1 valid
            1u8,           // len_bw = 1 bit per count
            0b0000_0011u8, // counts_0 = [1, 1]
            0u8,           // has_elem_nulls = 0
        ];
        let blk = BlockEntry {
            first_row: 0,
            row_count: 2,
            null_count: 1,
            offset: 64,
            stored_len: raw.len() as u32,
            raw_len: raw.len() as u32,
            encoding: Encoding::ShreddedListHeader,
            codec: Codec::None,
            block_flags: BLOCK_FLAG_HAS_NULLS,
            min_inline_len: 0,
            max_inline_len: 0,
            ext_flags: 0,
            reserved: [0; 2],
            min_inline: [0; 16],
            max_inline: [0; 16],
        };
        assert!(matches!(
            decode_shredded_list_header(&raw, &blk, 2, 1, false),
            Err(FormatError::Corrupt { .. })
        ));
    }

    // Build a minimal valid file containing both a top-level `Struct` and a `List<Struct>`.
    let direct_fields = vec![FormatField::new("k", PhysicalType::Int32, false)];
    let list_item_fields = vec![FormatField::new("v", PhysicalType::Utf8, true)];
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("s", PhysicalType::Struct(direct_fields.clone()), true),
        FormatField::new(
            "ls",
            PhysicalType::List(Box::new(PhysicalType::Struct(list_item_fields.clone()))),
            true,
        ),
    ])
    .unwrap();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![1, 2]), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Struct(Box::new(DecodedStruct {
                        fields: direct_fields,
                        columns: vec![DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(DecodedFlat::Int32(vec![10, 20]), None)
                                .unwrap(),
                        )],
                        row_count: 2,
                    })),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(DecodedList {
                        item_type: PhysicalType::Struct(list_item_fields.clone()),
                        offsets: vec![0, 1, 2],
                        values: Box::new(DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Struct(Box::new(DecodedStruct {
                                    fields: list_item_fields,
                                    columns: vec![DecodedColumn::Flat(
                                        DecodedFlatColumn::try_new(
                                            DecodedFlat::Utf8(
                                                Utf8Buffer::try_from_slices(["x", "y"]).unwrap(),
                                            ),
                                            None,
                                        )
                                        .unwrap(),
                                    )],
                                    row_count: 2,
                                })),
                                None,
                            )
                            .unwrap(),
                        )),
                    })),
                    None,
                )
                .unwrap(),
            ),
        ],
        2,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L0Fast);
    opts.compress_hot_tail_lz4 = false;
    let mut valid_bytes = Vec::new();
    {
        let mut w =
            CetraWriter::new(std::io::Cursor::new(&mut valid_bytes), schema, opts, None).unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let valid_meta =
        CetraFileMeta::read_from(&SliceReader::new(valid_bytes.clone()), None).unwrap();

    // Helper to rebuild the Hot Tail with mutated `flags`, `schema_meta`, `col_dir`, `block_dir`.
    let rewrite_tail_full = |base: &[u8],
                             new_flags: u16,
                             new_schema_meta: &FileSchemaMeta,
                             new_col_dir: &[ColumnDirEntry],
                             new_block_dir: &[BlockEntry]|
     -> Vec<u8> {
        let old_ps = Postscript::decode(&base[base.len() - POSTSCRIPT_LEN..]).unwrap();
        let old_tail_start = base.len() - old_ps.hot_tail_len as usize;
        let old_body = &base[old_tail_start..base.len() - POSTSCRIPT_LEN];
        let new_schema_bytes = encode_schema(new_schema_meta).unwrap();
        let rg_dir = decode_rg_dir_soa(
            &old_body[old_ps.rg_dir_off as usize..],
            old_ps.num_row_groups as usize,
        )
        .unwrap();
        let rg_dir_bytes = encode_rg_dir_soa(&rg_dir).unwrap();
        let blk_dir_bytes = encode_block_dir_soa(new_block_dir).unwrap();
        let old_blk_len = 4 + u32::from_le_bytes(
            old_body[old_ps.block_dir_off as usize..old_ps.block_dir_off as usize + 4]
                .try_into()
                .unwrap(),
        ) as usize;
        let old_tail_suffix_start = old_ps.block_dir_off as usize + old_blk_len;

        let mut new_body = Vec::new();
        new_body.extend_from_slice(&new_schema_bytes);
        let col_dir_off = new_body.len() as u32;
        for cd in new_col_dir {
            new_body.extend_from_slice(&cd.encode());
        }
        let rg_dir_off = new_body.len() as u32;
        new_body.extend_from_slice(&rg_dir_bytes);
        let block_dir_off = new_body.len() as u32;
        new_body.extend_from_slice(&blk_dir_bytes);
        let suffix_delta = new_body.len() as isize - old_tail_suffix_start as isize;
        let shift_opt = |off: u32, len: u32| -> u32 {
            if len == 0 {
                0
            } else {
                (off as isize + suffix_delta) as u32
            }
        };
        new_body.extend_from_slice(&old_body[old_tail_suffix_start..]);

        let mut new_ps = old_ps;
        new_ps.flags = new_flags & !(FLAG_HOT_TAIL_LZ4 | FLAG_HOT_TAIL_ZSTD);
        new_ps.schema_len = new_schema_bytes.len() as u32;
        new_ps.col_dir_off = col_dir_off;
        new_ps.rg_dir_off = rg_dir_off;
        new_ps.block_dir_off = block_dir_off;
        new_ps.hot_bloom_off = shift_opt(old_ps.hot_bloom_off, old_ps.hot_bloom_len);
        new_ps.hot_dict_off = shift_opt(old_ps.hot_dict_off, old_ps.hot_dict_len);
        new_ps.lazy_dir_off = shift_opt(old_ps.lazy_dir_off, old_ps.lazy_dir_len);
        new_ps.hot_tail_raw_len = new_body.len() as u32;
        new_ps.hot_tail_len = (new_body.len() + POSTSCRIPT_LEN) as u32;
        new_ps.hot_tail_crc32c = crc32c::crc32c(&new_body);

        let mut out = base[..old_tail_start].to_vec();
        out.extend_from_slice(&new_body);
        out.extend_from_slice(&new_ps.encode());
        out
    };

    // 3. Missing FLAG_HAS_SHREDDED_STRUCTS when schema has Struct columns rejected.
    let mut no_flag_meta = valid_meta.schema_meta.clone();
    no_flag_meta.shredded_structs.clear();
    let no_flag_bytes = rewrite_tail_full(
        &valid_bytes,
        valid_meta.postscript.flags & !FLAG_HAS_SHREDDED_STRUCTS,
        &no_flag_meta,
        &valid_meta.col_dir,
        &valid_meta.block_dir,
    );
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(no_flag_bytes), None),
        Err(FormatError::Corrupt { .. })
    ));

    // 4. Orphan pidx in num_logical..num_phys (duplicate phys_col_id leaving another pidx unowned) rejected.
    let mut dup_pidx_meta = valid_meta.schema_meta.clone();
    dup_pidx_meta.shredded_structs[1].children[0].phys_col_id =
        dup_pidx_meta.shredded_structs[0].children[0].phys_col_id;
    let dup_bytes = rewrite_tail_full(
        &valid_bytes,
        valid_meta.postscript.flags,
        &dup_pidx_meta,
        &valid_meta.col_dir,
        &valid_meta.block_dir,
    );
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(dup_bytes), None),
        Err(FormatError::Corrupt { .. })
    ));

    // 5. Wrong list_depth or wrong field_idx rejected.
    let mut bad_depth_meta = valid_meta.schema_meta.clone();
    bad_depth_meta.shredded_structs[0].list_depth = 1;
    let bad_depth_bytes = rewrite_tail_full(
        &valid_bytes,
        valid_meta.postscript.flags,
        &bad_depth_meta,
        &valid_meta.col_dir,
        &valid_meta.block_dir,
    );
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(bad_depth_bytes), None),
        Err(FormatError::Corrupt { .. })
    ));
    let mut bad_fidx_meta = valid_meta.schema_meta.clone();
    bad_fidx_meta.shredded_structs[0].children[0].field_idx = 1;
    let bad_fidx_bytes = rewrite_tail_full(
        &valid_bytes,
        valid_meta.postscript.flags,
        &bad_fidx_meta,
        &valid_meta.col_dir,
        &valid_meta.block_dir,
    );
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(bad_fidx_bytes), None),
        Err(FormatError::Corrupt { .. })
    ));

    // 6. Mismatched COL_FLAG_IS_VARLEN_CHILD flags rejected (cleared on varlen child, set on non-varlen, set on logical).
    let s_child_pidx = valid_meta.schema_meta.shredded_structs[0].children[0].phys_col_id as usize;
    let ls_child_pidx = valid_meta.schema_meta.shredded_structs[1].children[0].phys_col_id as usize;
    let mut cleared_varlen_cols = valid_meta.col_dir.clone();
    cleared_varlen_cols[ls_child_pidx].col_flags &= !COL_FLAG_IS_VARLEN_CHILD;
    let cleared_varlen_bytes = rewrite_tail_full(
        &valid_bytes,
        valid_meta.postscript.flags,
        &valid_meta.schema_meta,
        &cleared_varlen_cols,
        &valid_meta.block_dir,
    );
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(cleared_varlen_bytes), None),
        Err(FormatError::Corrupt { .. })
    ));

    let mut spurious_varlen_cols = valid_meta.col_dir.clone();
    spurious_varlen_cols[s_child_pidx].col_flags |= COL_FLAG_IS_VARLEN_CHILD;
    let spurious_varlen_bytes = rewrite_tail_full(
        &valid_bytes,
        valid_meta.postscript.flags,
        &valid_meta.schema_meta,
        &spurious_varlen_cols,
        &valid_meta.block_dir,
    );
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(spurious_varlen_bytes), None),
        Err(FormatError::Corrupt { .. })
    ));

    let mut logical_varlen_cols = valid_meta.col_dir.clone();
    logical_varlen_cols[1].col_flags |= COL_FLAG_IS_VARLEN_CHILD;
    let logical_varlen_bytes = rewrite_tail_full(
        &valid_bytes,
        valid_meta.postscript.flags,
        &valid_meta.schema_meta,
        &logical_varlen_cols,
        &valid_meta.block_dir,
    );
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(logical_varlen_bytes), None),
        Err(FormatError::Corrupt { .. })
    ));

    // 7. Non-zero BlockEntry::null_count on a COL_FLAG_IS_VARLEN_CHILD column rejected.
    let mut bad_varlen_blks = valid_meta.block_dir.clone();
    let ls_blk_idx = valid_meta.col_dir[ls_child_pidx].first_block_idx as usize;
    bad_varlen_blks[ls_blk_idx].null_count = 1;
    let bad_varlen_blk_bytes = rewrite_tail_full(
        &valid_bytes,
        valid_meta.postscript.flags,
        &valid_meta.schema_meta,
        &valid_meta.col_dir,
        &bad_varlen_blks,
    );
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(bad_varlen_blk_bytes), None),
        Err(FormatError::Corrupt { .. })
    ));

    // 8. Forged 0-byte inline StructEncoded with BLOCK_FLAG_HAS_NULLS set rejected.
    let mut forged_struct_blks = valid_meta.block_dir.clone();
    let s_blk_idx = valid_meta.col_dir[1].first_block_idx as usize;
    forged_struct_blks[s_blk_idx].block_flags |= BLOCK_FLAG_HAS_NULLS;
    let forged_struct_bytes = rewrite_tail_full(
        &valid_bytes,
        valid_meta.postscript.flags,
        &valid_meta.schema_meta,
        &valid_meta.col_dir,
        &forged_struct_blks,
    );
    assert!(matches!(
        CetraFileMeta::read_from(&SliceReader::new(forged_struct_bytes), None),
        Err(FormatError::Corrupt { .. })
    ));
}

#[test]
fn field_paths_prunes_unreferenced_struct_children_io() {
    use crate::types::FormatField;

    let msg_fields = vec![
        FormatField::new("role", PhysicalType::Utf8, false),
        FormatField::new("content", PhysicalType::Utf8, true),
    ];
    let msg_struct_dt = PhysicalType::Struct(msg_fields.clone());
    let msgs_list_dt = PhysicalType::List(Box::new(msg_struct_dt.clone()));
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("messages", msgs_list_dt, true),
    ])
    .unwrap();

    // 48 rows across 3 mini-blocks (mini_block_size = 16):
    // - MB 0 (rows 0..16): all NULL `messages` (`ConstNull`)
    // - MB 1 (rows 16..32): all empty `messages = []` (`BLOCK_FLAG_CONST_EMPTY_COLLECTION`)
    // - MB 2 (rows 32..48): populated with `role` and multi-KiB `content` stored in `.ctpk`.
    let n = 48usize;
    let ids: Vec<i64> = (0..n as i64).collect();
    let mut list_nulls = Bitmap::new_ones(n);
    for r in 0..16 {
        list_nulls.set(r, false).unwrap();
    }
    let mut offsets = Vec::with_capacity(n + 1);
    offsets.push(0u32);
    let mut roles = Vec::new();
    let mut contents: Vec<Option<String>> = Vec::new();
    for r in 0..n {
        if r >= 32 {
            roles.push(if r % 2 == 0 { "user" } else { "assistant" });
            contents.push(Some(format!("LARGE_PAYLOAD_BODY_{r}_{}", "X".repeat(2048))));
            offsets.push(roles.len() as u32);
        } else {
            offsets.push(roles.len() as u32);
        }
    }
    let mut content_nulls = Bitmap::new_ones(contents.len());
    for (i, c) in contents.iter().enumerate() {
        if c.is_none() {
            content_nulls.set(i, false).unwrap();
        }
    }
    let content_strs: Vec<&str> = contents
        .iter()
        .map(|o| o.as_deref().unwrap_or(""))
        .collect();

    let struct_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: msg_fields,
                columns: vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(roles).unwrap()),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(Utf8Buffer::try_from_slices(content_strs).unwrap()),
                            Some(content_nulls),
                        )
                        .unwrap(),
                    ),
                ],
                row_count: contents.len(),
            })),
            None,
        )
        .unwrap(),
    );

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(DecodedList {
                        item_type: msg_struct_dt,
                        offsets,
                        values: Box::new(struct_col),
                    })),
                    Some(list_nulls),
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let pack_id = [0x51u8; 16];
    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.pack_id = Some(pack_id);
    opts.mini_block_size = 16;
    opts.row_group_size = 48;
    opts.payload_cols = vec!["messages.content".to_owned()];

    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    struct LazyS3PackResolver {
        expected_id: [u8; 16],
        s3: Arc<SimulatedS3Reader>,
    }
    impl PackResolver for LazyS3PackResolver {
        fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
            if pack_id != self.expected_id {
                return Err(FormatError::MissingPack { pack_id });
            }
            Ok(Arc::new(ChunkPackReader::open(
                Arc::clone(&self.s3) as Arc<dyn RangeReader>
            )?))
        }
    }

    let pack_s3 = Arc::new(SimulatedS3Reader::from_bytes(
        pack_bytes,
        SimulatedS3Config::default(),
    ));
    let resolver = Arc::new(LazyS3PackResolver {
        expected_id: pack_id,
        s3: Arc::clone(&pack_s3),
    });

    let file_s3 = Arc::new(SimulatedS3Reader::from_bytes(
        file_bytes.clone(),
        SimulatedS3Config::default(),
    ));
    let reader = CetraReader::open(
        Arc::clone(&file_s3) as Arc<dyn RangeReader>,
        Some(Arc::clone(&resolver) as Arc<dyn PackResolver>),
    )
    .unwrap();

    // 1. Project ONLY `messages.role` via `field_paths`: skips `.ctpk`, skips `messages.content`,
    //    handles `ConstNull` (MB 0) and `BLOCK_FLAG_CONST_EMPTY_COLLECTION` (MB 1) cleanly!
    file_s3.reset_counters();
    pack_s3.reset_counters();
    let pruned_req = ScanRequest {
        projection: Some(vec![0, 1]),
        field_paths: HashMap::from([("messages".to_owned(), vec!["role".to_owned()])]),
        ..ScanRequest::default()
    };
    let pruned_batches = reader.scan(&pruned_req).unwrap();
    let pruned_file_bytes_read = file_s3.counters().bytes_requested;
    assert_eq!(
        pack_s3.counters().gets,
        0,
        "pruned `messages.role` projection must never read .ctpk"
    );

    let role_only_struct =
        PhysicalType::Struct(vec![FormatField::new("role", PhysicalType::Utf8, false)]);
    let pruned_schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new(
            "messages",
            PhysicalType::List(Box::new(role_only_struct)),
            true,
        ),
    ])
    .unwrap();
    let pruned_combined = concat_scanned_batches(&pruned_schema, &pruned_batches);
    assert_eq!(pruned_combined.num_rows(), n);
    let pruned_msgs = pruned_combined.column(1).unwrap().materialize().unwrap();
    for r in 0..16 {
        assert!(pruned_msgs.is_null(r), "MB0 row {r} should be NULL");
    }
    for r in 16..32 {
        assert_eq!(
            pruned_msgs.get_scalar(r).unwrap(),
            ScalarValue::List {
                item_type: PhysicalType::Struct(vec![FormatField::new(
                    "role",
                    PhysicalType::Utf8,
                    false
                )]),
                values: Vec::new(),
            },
            "MB1 row {r} should be empty list"
        );
    }
    for r in 32..48 {
        let exp_role = if r % 2 == 0 { "user" } else { "assistant" };
        let role_fields = vec![FormatField::new("role", PhysicalType::Utf8, false)];
        assert_eq!(
            pruned_msgs.get_scalar(r).unwrap(),
            ScalarValue::List {
                item_type: PhysicalType::Struct(role_fields.clone()),
                values: vec![ScalarValue::Struct {
                    fields: role_fields,
                    values: vec![ScalarValue::Utf8(exp_role.to_owned())],
                }],
            }
        );
    }

    // Also verify WITHOUT any PackResolver at all (proving .ctpk is never opened!).
    let no_pack_reader =
        CetraReader::open(Arc::new(SliceReader::new(file_bytes.clone())), None).unwrap();
    let no_pack_batches = no_pack_reader.scan(&pruned_req).unwrap();
    assert_eq!(
        no_pack_batches
            .iter()
            .map(DecodedBatch::num_rows)
            .sum::<usize>(),
        n
    );

    // Streaming iterator & `take_rows` with `field_paths` parity check:
    let mut iter = Arc::new(no_pack_reader)
        .scan_iter(pruned_req.clone())
        .unwrap();
    let mut iter_batches = Vec::new();
    while let Some(b) = iter.next_batch(None, None).unwrap() {
        iter_batches.push(b);
    }
    let iter_combined = concat_scanned_batches(&pruned_schema, &iter_batches);
    assert_eq!(iter_combined.num_rows(), n);
    let taken = reader
        .take_rows_with_limits_and_map_proj(
            &[0, 16, 33],
            Some(&[0, 1]),
            &Arc::new(HashMap::new()),
            &pruned_req.field_paths,
            1,
            None,
            None,
        )
        .unwrap();
    let taken_combined = concat_scanned_batches(&pruned_schema, &taken);
    let taken_msgs = taken_combined.column(1).unwrap().materialize().unwrap();
    assert!(taken_msgs.is_null(0));
    assert_eq!(
        taken_msgs.get_scalar(1).unwrap(),
        ScalarValue::List {
            item_type: PhysicalType::Struct(vec![FormatField::new(
                "role",
                PhysicalType::Utf8,
                false
            )]),
            values: Vec::new(),
        }
    );

    // 2. Compare against unpruned full `messages` scan (which DOES read `messages.content` + `.ctpk`).
    let file_s3_full = Arc::new(SimulatedS3Reader::from_bytes(
        file_bytes,
        SimulatedS3Config::default(),
    ));
    let reader_full = CetraReader::open(
        Arc::clone(&file_s3_full) as Arc<dyn RangeReader>,
        Some(resolver as Arc<dyn PackResolver>),
    )
    .unwrap();
    file_s3_full.reset_counters();
    pack_s3.reset_counters();
    let full_batches = reader_full
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            ..ScanRequest::default()
        })
        .unwrap();
    assert_eq!(concat_scanned_batches(&schema, &full_batches).num_rows(), n);
    let full_file_bytes_read = file_s3_full.counters().bytes_requested;
    assert!(
        pruned_file_bytes_read < full_file_bytes_read,
        "pruned bytes ({pruned_file_bytes_read}) must be strictly less than unpruned ({full_file_bytes_read})"
    );
    assert!(
        pack_s3.counters().gets > 0,
        "unpruned scan should read .ctpk pack"
    );

    // 3. Invalid `field_paths` fail eagerly with `SchemaMismatch`:
    for bad_fp in [
        HashMap::from([("missing_col".to_owned(), vec!["a".to_owned()])]),
        HashMap::from([("id".to_owned(), vec!["x".to_owned()])]),
        HashMap::from([("messages".to_owned(), Vec::new())]),
        HashMap::from([("messages".to_owned(), vec!["nonexistent".to_owned()])]),
        HashMap::from([("messages".to_owned(), vec!["".to_owned()])]),
    ] {
        let bad_req = ScanRequest {
            projection: Some(vec![0]),
            field_paths: bad_fp,
            ..ScanRequest::default()
        };
        assert!(matches!(
            reader.scan(&bad_req),
            Err(FormatError::SchemaMismatch { .. })
        ));
    }
}

#[test]
fn nested_external_payload_cr01_substring_search_and_embedded_pack() {
    use crate::types::FormatField;
    use crate::writer::{EmbeddedPackOptions, PackMode};

    let msg_fields = vec![
        FormatField::new("role", PhysicalType::Utf8, false),
        FormatField::new("content", PhysicalType::Utf8, true),
    ];
    let msg_struct_dt = PhysicalType::Struct(msg_fields.clone());
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("score", PhysicalType::Int64, false),
        FormatField::new(
            "messages",
            PhysicalType::List(Box::new(msg_struct_dt.clone())),
            true,
        ),
    ])
    .unwrap();

    // Build 64 top-level rows across 2 RGs (row_group_size = 32, mini_block_size = 16).
    // Place hits in specific rows across multiple items, inline + single-chunk + boundary chunk!
    let n = 64usize;
    let mut ids = Vec::with_capacity(n);
    let mut scores = Vec::with_capacity(n);
    let mut offsets = Vec::with_capacity(n + 1);
    offsets.push(0u32);
    let mut roles = Vec::new();
    let mut contents = Vec::new();

    for r in 0..n {
        ids.push(r as i64);
        scores.push((r as i64) * 10);
        // Each top-level row gets 2 items (except empty at r == 7).
        if r == 7 {
            offsets.push(roles.len() as u32);
            continue;
        }
        roles.push("user");
        let filler = " alpha_beta_gamma_padding ".repeat(350); // ~9 KiB > 8 KiB chunk size
        let first_msg = if r == 5 {
            format!("short inline hit RareInlineNeedle row_{r}")
        } else if r == 19 {
            format!("nested single chunk UniqueNestedToken_Alpha_{filler}")
        } else if r == 45 {
            // Put needle near chunk boundary (~8185 bytes in) so multi-chunk edge matching is hit.
            let mut s = "x".repeat(8185);
            s.push_str("BOUNDARY_SPLIT_TOKEN_45");
            s.push_str(&"y".repeat(4096));
            s
        } else {
            format!("ordinary background message row_{r}_a {}", "z".repeat(400))
        };
        contents.push(first_msg);

        roles.push("assistant");
        let second_msg = if r == 50 {
            format!("reply also has UniqueNestedToken_Alpha {}", "w".repeat(500))
        } else {
            format!("ordinary background reply row_{r}_b {}", "q".repeat(400))
        };
        contents.push(second_msg);
        offsets.push(roles.len() as u32);
    }

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(scores), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::List(Box::new(DecodedList {
                        item_type: msg_struct_dt,
                        offsets,
                        values: Box::new(DecodedColumn::Flat(
                            DecodedFlatColumn::try_new(
                                DecodedFlat::Struct(Box::new(DecodedStruct {
                                    fields: msg_fields,
                                    columns: vec![
                                        DecodedColumn::Flat(
                                            DecodedFlatColumn::try_new(
                                                DecodedFlat::Utf8(
                                                    Utf8Buffer::try_from_slices(roles).unwrap(),
                                                ),
                                                None,
                                            )
                                            .unwrap(),
                                        ),
                                        DecodedColumn::Flat(
                                            DecodedFlatColumn::try_new(
                                                DecodedFlat::Utf8(
                                                    Utf8Buffer::try_from_slices(
                                                        contents.iter().map(String::as_str),
                                                    )
                                                    .unwrap(),
                                                ),
                                                None,
                                            )
                                            .unwrap(),
                                        ),
                                    ],
                                    row_count: 126,
                                })),
                                None,
                            )
                            .unwrap(),
                        )),
                    })),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut pack_opts = test_pack_opts();
    pack_opts.target_frame_raw_bytes = 8 * 1024;
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.pack_id = Some([0x77u8; 16]);
    opts.mini_block_size = 16;
    opts.row_group_size = 32;
    opts.payload_cols = vec!["messages.content".to_owned()];
    opts.narrow_trigram_cols = vec!["messages.role".to_owned()];
    opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions {
        pack_options: pack_opts,
        spill_threshold_bytes: 16 * 1024 * 1024,
    });

    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let s3 = Arc::new(SimulatedS3Reader::from_bytes(
        file_bytes,
        SimulatedS3Config::default(),
    ));
    let reader = CetraReader::open(Arc::clone(&s3) as Arc<dyn RangeReader>, None).unwrap();
    reader.verify_full().unwrap();

    let rfp = reader
        .meta()
        .resolve_field_path("messages.content")
        .unwrap()
        .expect("messages.content must resolve");
    assert!(
        reader.meta().has_chunk_row_index(rfp.phys_col_id),
        "messages.content must have CR01 lazy index"
    );

    // 1. Short case-insensitive needle ("ne") -> finds inline row 5 (and nothing bogus).
    let collect_ids = |batches: &[DecodedBatch]| -> Vec<i64> {
        let mut out = Vec::new();
        for b in batches {
            let c = b.compact().unwrap();
            let col = c.column(0).unwrap();
            for r in 0..c.num_rows() {
                if let ScalarValue::Int64(v) = col.get_scalar(r).unwrap() {
                    out.push(v);
                }
            }
        }
        out
    };

    let inline_req = ScanRequest {
        projection: Some(vec![0]),
        substrings: vec![vec![SubstringQuery::ilike(
            "messages.content",
            "rareinlineneedle",
        )]],
        ..ScanRequest::default()
    };
    assert_eq!(collect_ids(&reader.scan(&inline_req).unwrap()), vec![5]);

    // Verify short (< 3 byte) ILIKE hits CR01/short path accurately on chunked tokens:
    let short_req = ScanRequest {
        projection: Some(vec![0]),
        substrings: vec![vec![SubstringQuery::ilike("messages.content", "qx")]],
        ..ScanRequest::default()
    };
    // Every normal assistant msg ends with 'q's; none contains "qx".
    assert!(collect_ids(&reader.scan(&short_req).unwrap()).is_empty());

    // 2. Long CR01 case-insensitive search (rows 19 and 50).
    let long_req = ScanRequest {
        projection: Some(vec![0]),
        substrings: vec![vec![SubstringQuery::ilike(
            "messages.content",
            "uniquenestedtoken_alpha",
        )]],
        ..ScanRequest::default()
    };
    s3.reset_counters();
    let long_hits = reader.scan(&long_req).unwrap();
    assert_eq!(collect_ids(&long_hits), vec![19, 50]);

    // Streaming iterator parity:
    let mut iter = Arc::clone(&Arc::new(
        CetraReader::open(Arc::clone(&s3) as Arc<dyn RangeReader>, None).unwrap(),
    ))
    .scan_iter(long_req)
    .unwrap();
    let mut iter_batches = Vec::new();
    while let Some(b) = iter.next_batch(None, None).unwrap() {
        iter_batches.push(b);
    }
    assert_eq!(collect_ids(&iter_batches), vec![19, 50]);

    // 3. Multi-chunk boundary CR01 search (row 45).
    let boundary_req = ScanRequest {
        projection: Some(vec![0]),
        substrings: vec![vec![SubstringQuery::ilike(
            "messages.content",
            "boundary_split_token_45",
        )]],
        ..ScanRequest::default()
    };
    assert_eq!(collect_ids(&reader.scan(&boundary_req).unwrap()), vec![45]);

    // 4. Wave-1 CR01 deferral + Phase-2 `field_paths` projection (`SELECT id, messages.role WHERE messages.content ILIKE ...`)
    //    AND `top_k` with `field_paths`:
    let deferred_p2_req = ScanRequest {
        projection: Some(vec![0, 2]),
        field_paths: HashMap::from([("messages".to_owned(), vec!["role".to_owned()])]),
        substrings: vec![vec![SubstringQuery::ilike(
            "messages.content",
            "uniquenestedtoken_alpha",
        )]],
        top_k: Some(TopKSpec::desc(1, 1)),
        ..ScanRequest::default()
    };
    let topk_hits = reader.scan(&deferred_p2_req).unwrap();
    assert_eq!(collect_ids(&topk_hits), vec![50]);
    let role_only_struct =
        PhysicalType::Struct(vec![FormatField::new("role", PhysicalType::Utf8, false)]);
    let topk_proj_schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new(
            "messages",
            PhysicalType::List(Box::new(role_only_struct)),
            true,
        ),
    ])
    .unwrap();
    assert_eq!(topk_hits[0].schema().as_ref(), topk_proj_schema.as_ref());
    assert_eq!(topk_hits[0].num_rows(), 1);
}

#[test]
fn nullable_struct_and_list_placeholder_bytes_excluded_from_cr01_and_substring() {
    use crate::types::FormatField;
    use crate::writer::{EmbeddedPackOptions, PackMode};

    let s_fields = vec![
        FormatField::new("role", PhysicalType::Utf8, true),
        FormatField::new("secret", PhysicalType::Utf8, false),
    ];
    let list_item_fields = vec![
        FormatField::new("kind", PhysicalType::Utf8, true),
        FormatField::new("body", PhysicalType::Utf8, false),
    ];
    let list_item_dt = PhysicalType::Struct(list_item_fields.clone());
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new(
            "nullable_struct",
            PhysicalType::Struct(s_fields.clone()),
            true,
        ),
        FormatField::new(
            "messages",
            PhysicalType::List(Box::new(list_item_dt.clone())),
            true,
        ),
    ])
    .unwrap();

    // 4 top-level rows with PLACEHOLDER_DO_NOT_MATCH planted strictly under NULL ancestors:
    // - Row 0: `nullable_struct` = NULL (underlying role/secret hold huge PLACEHOLDER_DO_NOT_MATCH!)
    // - Row 1: `messages` outer list = NULL (underlying slice has item with PLACEHOLDER_DO_NOT_MATCH!)
    // - Row 2: `messages` list has 2 items: elem 0 is NULL inner struct (`elem_nulls = false`, dummy
    //          PLACEHOLDER_DO_NOT_MATCH), elem 1 is valid ("legit_payload").
    // - Row 3: completely normal valid row ("normal_role", "normal_body").
    let sentinel = format!("PLACEHOLDER_DO_NOT_MATCH_{}", "P".repeat(1200));
    let plain_sentinel = format!("PLAIN_PLACEHOLDER_MASKED_OUT_{}", "M".repeat(600));

    let mut s_nulls = Bitmap::new_ones(4);
    s_nulls.set(0, false).unwrap();
    let s_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: s_fields,
                columns: vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices([
                                    plain_sentinel.as_str(),
                                    "ok_r1",
                                    "ok_r2",
                                    "ok_r3",
                                ])
                                .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices([
                                    sentinel.as_str(),
                                    "safe_secret_1",
                                    "safe_secret_2",
                                    "safe_secret_3",
                                ])
                                .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                row_count: 4,
            })),
            Some(s_nulls),
        )
        .unwrap(),
    );

    // 4 list items total:
    // - row 0 -> 0..0 (empty)
    // - row 1 (NULL list!) -> 0..1 (points at sentinel dummy item!)
    // - row 2 -> 1..3 (item 1 has elem_nulls=false & sentinel; item 2 is legit)
    // - row 3 -> 3..4 (legit)
    let mut list_nulls = Bitmap::new_ones(4);
    list_nulls.set(1, false).unwrap();
    let mut elem_nulls = Bitmap::new_ones(4);
    elem_nulls.set(1, false).unwrap();
    let list_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::List(Box::new(DecodedList {
                item_type: list_item_dt.clone(),
                offsets: vec![0, 0, 1, 3, 4],
                values: Box::new(DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Struct(Box::new(DecodedStruct {
                            fields: list_item_fields.clone(),
                            columns: vec![
                                DecodedColumn::Flat(
                                    DecodedFlatColumn::try_new(
                                        DecodedFlat::Utf8(
                                            Utf8Buffer::try_from_slices([
                                                plain_sentinel.as_str(),
                                                plain_sentinel.as_str(),
                                                "valid_kind",
                                                "normal_kind",
                                            ])
                                            .unwrap(),
                                        ),
                                        None,
                                    )
                                    .unwrap(),
                                ),
                                DecodedColumn::Flat(
                                    DecodedFlatColumn::try_new(
                                        DecodedFlat::Utf8(
                                            Utf8Buffer::try_from_slices([
                                                sentinel.as_str(),
                                                sentinel.as_str(),
                                                "legit_payload",
                                                "normal_body",
                                            ])
                                            .unwrap(),
                                        ),
                                        None,
                                    )
                                    .unwrap(),
                                ),
                            ],
                            row_count: 4,
                        })),
                        Some(elem_nulls),
                    )
                    .unwrap(),
                )),
            })),
            Some(list_nulls),
        )
        .unwrap(),
    );

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![0, 1, 2, 3]), None).unwrap(),
            ),
            s_col,
            list_col,
        ],
        4,
    )
    .unwrap();

    for profile in [WriteProfile::L1Compact, WriteProfile::L0Fast] {
        let mut opts = WriteOptions::new(profile);
        opts.payload_cols = vec![
            "nullable_struct.secret".to_owned(),
            "messages.body".to_owned(),
        ];
        opts.narrow_trigram_cols = vec![
            "nullable_struct.role".to_owned(),
            "messages.kind".to_owned(),
        ];
        if profile == WriteProfile::L1Compact {
            opts.pack_id = Some([0x99u8; 16]);
            opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions {
                pack_options: test_pack_opts(),
                spill_threshold_bytes: 8 * 1024 * 1024,
            });
        }

        let mut file_bytes = Vec::new();
        {
            let mut w = CetraWriter::new(
                std::io::Cursor::new(&mut file_bytes),
                Arc::clone(&schema),
                opts,
                None,
            )
            .unwrap();
            w.write_batch(&batch).unwrap();
            w.finish().unwrap();
        }

        // Neither `.cetra` nor embedded `.ctpk` may retain placeholder sentinel bytes!
        assert!(
            memchr::memmem::find(&file_bytes, b"PLACEHOLDER_DO_NOT_MATCH").is_none(),
            "placeholder bytes leaked into {profile:?} output file"
        );

        let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();
        reader.verify_full().unwrap();

        for (path, needle) in [
            ("nullable_struct.role", "PLAIN_PLACEHOLDER_MASKED_OUT"),
            ("nullable_struct.secret", "PLACEHOLDER_DO_NOT_MATCH"),
            ("messages.kind", "PLAIN_PLACEHOLDER_MASKED_OUT"),
            ("messages.body", "PLACEHOLDER_DO_NOT_MATCH"),
        ] {
            let hits = reader
                .scan(&ScanRequest {
                    projection: Some(vec![0]),
                    substrings: vec![vec![SubstringQuery::like(path, needle)]],
                    ..ScanRequest::default()
                })
                .unwrap();
            assert_eq!(
                hits.iter().map(DecodedBatch::num_rows).sum::<usize>(),
                0,
                "false positive SubstringQuery hit on {path} ({profile:?})"
            );
        }

        // Full scan returns NULL on masked structs/lists and exact surviving valid items.
        let all = reader.scan(&ScanRequest::default()).unwrap();
        let combined = concat_scanned_batches(&schema, &all);
        assert_eq!(combined.num_rows(), 4);
        assert!(
            combined
                .column(1)
                .unwrap()
                .materialize()
                .unwrap()
                .is_null(0)
        );
        assert!(
            combined
                .column(2)
                .unwrap()
                .materialize()
                .unwrap()
                .is_null(1)
        );
        assert_eq!(
            combined
                .column(2)
                .unwrap()
                .materialize()
                .unwrap()
                .get_scalar(2)
                .unwrap(),
            ScalarValue::List {
                item_type: list_item_dt.clone(),
                values: vec![
                    ScalarValue::Null(list_item_dt.clone()),
                    ScalarValue::Struct {
                        fields: list_item_fields.clone(),
                        values: vec![
                            ScalarValue::Utf8("valid_kind".to_owned()),
                            ScalarValue::Utf8("legit_payload".to_owned()),
                        ],
                    },
                ],
            }
        );
    }
}

#[test]
fn nullable_outer_struct_wrapping_non_null_inner_struct_external_payload_roundtrip() {
    use crate::types::FormatField;
    use crate::{EmbeddedPackOptions, PackMode};

    let inner_fields = vec![FormatField::new("content", PhysicalType::Utf8, false)];
    let inner_struct_dt = PhysicalType::Struct(inner_fields.clone());
    let outer_fields = vec![FormatField::new("inner", inner_struct_dt, false)];
    let outer_struct_dt = PhysicalType::Struct(outer_fields.clone());
    let list_item_fields = vec![FormatField::new("content", PhysicalType::Utf8, false)];
    let list_item_dt = PhysicalType::Struct(list_item_fields.clone());
    let list_dt = PhysicalType::List(Box::new(list_item_dt.clone()));
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("outer", outer_struct_dt.clone(), true),
        FormatField::new("items", list_dt, false),
    ])
    .unwrap();

    // 8 rows across 2 mini-blocks (mini_block_size = 4, row_group_size = 8):
    // - MB 0 (rows 0..4): mixed NULL / non-null `outer`; `items` has non-null + NULL struct item
    // - MB 1 (rows 4..8): all-NULL `outer`; `items` row 4 has 2 all-NULL struct items so
    //   `items.content` encodes as `Encoding::ConstNull` with `!nullable` and all-zero `payload_mask`.
    let n = 8usize;
    let p0 = format!("OUTER_PAYLOAD_ROW0_{}", "a".repeat(600));
    let p2 = format!("OUTER_PAYLOAD_ROW2_{}", "b".repeat(600));
    let item_p0 = format!("LIST_ITEM_PAYLOAD_0_{}", "c".repeat(600));

    let mut outer_nulls = Bitmap::new_ones(n);
    for r in [1usize, 3, 4, 5, 6, 7] {
        outer_nulls.set(r, false).unwrap();
    }
    let outer_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: outer_fields.clone(),
                columns: vec![DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Struct(Box::new(DecodedStruct {
                            fields: inner_fields.clone(),
                            columns: vec![DecodedColumn::Flat(
                                DecodedFlatColumn::try_new(
                                    DecodedFlat::Utf8(
                                        Utf8Buffer::try_from_slices([
                                            p0.as_str(),
                                            "PLACEHOLDER_1",
                                            p2.as_str(),
                                            "PLACEHOLDER_3",
                                            "PLACEHOLDER_4",
                                            "PLACEHOLDER_5",
                                            "PLACEHOLDER_6",
                                            "PLACEHOLDER_7",
                                        ])
                                        .unwrap(),
                                    ),
                                    None,
                                )
                                .unwrap(),
                            )],
                            row_count: n,
                        })),
                        None,
                    )
                    .unwrap(),
                )],
                row_count: n,
            })),
            Some(outer_nulls),
        )
        .unwrap(),
    );

    let mut elem_nulls = Bitmap::new_ones(4);
    elem_nulls.set(1, false).unwrap();
    elem_nulls.set(2, false).unwrap();
    elem_nulls.set(3, false).unwrap();
    let items_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::List(Box::new(DecodedList {
                item_type: list_item_dt.clone(),
                offsets: vec![0, 1, 2, 2, 2, 4, 4, 4, 4],
                values: Box::new(DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Struct(Box::new(DecodedStruct {
                            fields: list_item_fields.clone(),
                            columns: vec![DecodedColumn::Flat(
                                DecodedFlatColumn::try_new(
                                    DecodedFlat::Utf8(
                                        Utf8Buffer::try_from_slices([
                                            item_p0.as_str(),
                                            "PLACEHOLDER_ITEM_1",
                                            "PLACEHOLDER_ITEM_2",
                                            "PLACEHOLDER_ITEM_3",
                                        ])
                                        .unwrap(),
                                    ),
                                    None,
                                )
                                .unwrap(),
                            )],
                            row_count: 4,
                        })),
                        Some(elem_nulls),
                    )
                    .unwrap(),
                )),
            })),
            None,
        )
        .unwrap(),
    );

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                    .unwrap(),
            ),
            outer_col,
            items_col,
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.mini_block_size = 4;
    opts.row_group_size = 8;
    opts.payload_cols = vec!["outer.inner.content".to_owned(), "items.content".to_owned()];
    opts.pack_id = Some([0x7A; 16]);
    opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions {
        pack_options: test_pack_opts(),
        spill_threshold_bytes: 8 * 1024 * 1024,
    });

    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();
    reader.verify_full().unwrap();

    let make_outer = |s: &str| ScalarValue::Struct {
        fields: outer_fields.clone(),
        values: vec![ScalarValue::Struct {
            fields: inner_fields.clone(),
            values: vec![ScalarValue::Utf8(s.to_owned())],
        }],
    };
    let expected_outer = |r: usize| match r {
        0 => make_outer(&p0),
        2 => make_outer(&p2),
        _ => ScalarValue::Null(outer_struct_dt.clone()),
    };
    let expected_items = |r: usize| match r {
        0 => ScalarValue::List {
            item_type: list_item_dt.clone(),
            values: vec![ScalarValue::Struct {
                fields: list_item_fields.clone(),
                values: vec![ScalarValue::Utf8(item_p0.clone())],
            }],
        },
        1 => ScalarValue::List {
            item_type: list_item_dt.clone(),
            values: vec![ScalarValue::Null(list_item_dt.clone())],
        },
        4 => ScalarValue::List {
            item_type: list_item_dt.clone(),
            values: vec![
                ScalarValue::Null(list_item_dt.clone()),
                ScalarValue::Null(list_item_dt.clone()),
            ],
        },
        _ => ScalarValue::List {
            item_type: list_item_dt.clone(),
            values: Vec::new(),
        },
    };

    // 1. Full scan.
    let all = concat_scanned_batches(&schema, &reader.scan(&ScanRequest::default()).unwrap());
    assert_eq!(all.num_rows(), n);
    let out_col = all.column(1).unwrap().materialize().unwrap();
    let it_col = all.column(2).unwrap().materialize().unwrap();
    for r in 0..n {
        assert_eq!(out_col.get_scalar(r).unwrap(), expected_outer(r));
        assert_eq!(it_col.get_scalar(r).unwrap(), expected_items(r));
    }

    // 2. Filtered scan hitting mixed NULL/non-null rows across both mini-blocks (`id >= 1`).
    let filt = concat_scanned_batches(
        &schema,
        &reader
            .scan(&ScanRequest {
                predicates: vec![Predicate::new("id", ZonePred::Ge(ZoneValue::I64(1)))],
                ..ScanRequest::default()
            })
            .unwrap(),
    );
    assert_eq!(filt.num_rows(), 7);
    let filt_out = filt.column(1).unwrap().materialize().unwrap();
    let filt_it = filt.column(2).unwrap().materialize().unwrap();
    for (idx, r) in (1..n).enumerate() {
        assert_eq!(filt_out.get_scalar(idx).unwrap(), expected_outer(r));
        assert_eq!(filt_it.get_scalar(idx).unwrap(), expected_items(r));
    }

    // 3. `take_rows` selecting a mix of NULL and non-null rows across MB 0 and MB 1.
    let take_ids = [0usize, 1, 2, 4, 7];
    let taken = concat_scanned_batches(
        &schema,
        &reader
            .take_rows(
                &take_ids.iter().map(|&r| r as u64).collect::<Vec<_>>(),
                None,
                1,
            )
            .unwrap(),
    );
    assert_eq!(taken.num_rows(), take_ids.len());
    let tk_out = taken.column(1).unwrap().materialize().unwrap();
    let tk_it = taken.column(2).unwrap().materialize().unwrap();
    for (pos, &r) in take_ids.iter().enumerate() {
        assert_eq!(tk_out.get_scalar(pos).unwrap(), expected_outer(r));
        assert_eq!(tk_it.get_scalar(pos).unwrap(), expected_items(r));
    }
}

#[test]
fn field_paths_backtracks_across_dotted_field_names() {
    use crate::types::FormatField;

    let a_fields = vec![FormatField::new("x", PhysicalType::Int64, false)];
    let ab_fields = vec![FormatField::new("y", PhysicalType::Int64, false)];
    let top_fields = vec![
        FormatField::new("a", PhysicalType::Struct(a_fields.clone()), false),
        FormatField::new("a.b", PhysicalType::Struct(ab_fields.clone()), false),
    ];
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("top", PhysicalType::Struct(top_fields), false),
    ])
    .unwrap();

    let n = 3usize;
    let a_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: a_fields,
                columns: vec![DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![10, 20, 30]), None).unwrap(),
                )],
                row_count: n,
            })),
            None,
        )
        .unwrap(),
    );
    let ab_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: ab_fields.clone(),
                columns: vec![DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![100, 200, 300]), None)
                        .unwrap(),
                )],
                row_count: n,
            })),
            None,
        )
        .unwrap(),
    );
    let top_col = DecodedColumn::Flat(
        DecodedFlatColumn::try_new(
            DecodedFlat::Struct(Box::new(DecodedStruct {
                fields: vec![
                    FormatField::new(
                        "a",
                        PhysicalType::Struct(vec![FormatField::new(
                            "x",
                            PhysicalType::Int64,
                            false,
                        )]),
                        false,
                    ),
                    FormatField::new("a.b", PhysicalType::Struct(ab_fields.clone()), false),
                ],
                columns: vec![a_col, ab_col],
                row_count: n,
            })),
            None,
        )
        .unwrap(),
    );
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![1, 2, 3]), None).unwrap(),
            ),
            top_col,
        ],
        n,
    )
    .unwrap();

    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            WriteOptions::new(WriteProfile::L1Compact),
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let reader = CetraReader::open(Arc::new(SliceReader::new(file_bytes)), None).unwrap();
    let pruned_schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new(
            "top",
            PhysicalType::Struct(vec![FormatField::new(
                "a.b",
                PhysicalType::Struct(ab_fields.clone()),
                false,
            )]),
            false,
        ),
    ])
    .unwrap();

    let res = reader
        .scan(&ScanRequest {
            projection: Some(vec![0, 1]),
            field_paths: HashMap::from([("top".to_owned(), vec!["a.b.y".to_owned()])]),
            ..ScanRequest::default()
        })
        .unwrap();
    let combined = concat_scanned_batches(&pruned_schema, &res);
    assert_eq!(combined.num_rows(), n);
    let top_out = combined.column(1).unwrap().materialize().unwrap();
    for (r, expected_y) in [100i64, 200, 300].into_iter().enumerate() {
        assert_eq!(
            top_out.get_scalar(r).unwrap(),
            ScalarValue::Struct {
                fields: vec![FormatField::new(
                    "a.b",
                    PhysicalType::Struct(ab_fields.clone()),
                    false,
                )],
                values: vec![ScalarValue::Struct {
                    fields: ab_fields.clone(),
                    values: vec![ScalarValue::Int64(expected_y)],
                }],
            }
        );
    }

    let err = reader.scan(&ScanRequest {
        projection: Some(vec![0, 1]),
        field_paths: HashMap::from([("top".to_owned(), vec!["a.b.missing".to_owned()])]),
        ..ScanRequest::default()
    });
    assert!(matches!(err, Err(FormatError::SchemaMismatch { .. })));
}

#[test]
fn plan_and_unpack_coalesced_blocks_match_fetch_coalesced_blocks() {
    use super::plan::{fetch_coalesced_blocks, plan_coalesced_blocks, unpack_coalesced_blocks};

    let k = 1024u64;
    let data: Bytes = Bytes::from(
        (0..(6 * 1024 * k) as usize)
            .map(|i| ((i * 31 + 7) & 0xFF) as u8)
            .collect::<Vec<u8>>(),
    );

    // The ranges of `pass20_remote_bounded_block_coalescing_and_single_wave_1536kib` cases 1-4.
    let cases: Vec<Vec<(u64, u64)>> = vec![
        vec![(0, 60 * k), (160 * k, 210 * k)],
        vec![(0, 100 * k), (250 * k, 310 * k)],
        vec![(0, 512 * k), (704 * k + 1, 1216 * k + 1)],
        vec![(0, 10 * k), (100 * k, 110 * k)],
    ];
    for raw in &cases {
        for remote in [false, true] {
            let reader = SimulatedS3Reader::from_bytes(data.clone(), SimulatedS3Config::default())
                .with_remote_hint(remote);
            let (spans, groups) = plan_coalesced_blocks(raw, remote, None).unwrap();
            let fetched: Vec<Bytes> = spans
                .iter()
                .map(|r| data.slice(r.start as usize..r.end as usize))
                .collect();
            let unpacked = unpack_coalesced_blocks(&spans, &groups, fetched).unwrap();
            let expected = fetch_coalesced_blocks(&reader, raw, None).unwrap();
            assert_eq!(unpacked, expected, "raw={raw:?} remote={remote}");
        }
    }

    let (spans, groups) = plan_coalesced_blocks(&[], true, None).unwrap();
    assert!(spans.is_empty() && groups.is_empty());

    let err = plan_coalesced_blocks(&[(5, 4)], false, None).unwrap_err();
    assert!(matches!(
        err,
        FormatError::Corrupt {
            reason: "invalid block range with start > end"
        }
    ));

    // Two spans for case 1 (local, 64 KiB cap): one buffer fewer, then one byte short.
    let raw = &cases[0];
    let (spans, groups) = plan_coalesced_blocks(raw, false, None).unwrap();
    assert_eq!(spans.len(), 2);
    let mut fetched: Vec<Bytes> = spans
        .iter()
        .map(|r| data.slice(r.start as usize..r.end as usize))
        .collect();
    fetched.pop();
    let err = unpack_coalesced_blocks(&spans, &groups, fetched).unwrap_err();
    assert!(matches!(
        err,
        FormatError::Corrupt {
            reason: "read_ranges returned unexpected span count"
        }
    ));
    let mut fetched: Vec<Bytes> = spans
        .iter()
        .map(|r| data.slice(r.start as usize..r.end as usize))
        .collect();
    fetched[0] = fetched[0].slice(..fetched[0].len() - 1);
    let err = unpack_coalesced_blocks(&spans, &groups, fetched).unwrap_err();
    assert!(matches!(
        err,
        FormatError::Corrupt {
            reason: "short read on coalesced block range"
        }
    ));
}

#[test]
fn fetch_exact_blocks_reads_exact_sorted_deduped_ranges() {
    use super::plan::fetch_exact_blocks;
    use std::sync::Mutex;

    struct ExactRecorder {
        data: Bytes,
        short: bool,
        calls: Mutex<Vec<Vec<Range<u64>>>>,
    }
    impl ExactRecorder {
        fn take_calls(&self) -> Vec<Vec<Range<u64>>> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }
    impl RangeReader for ExactRecorder {
        fn file_len(&self) -> u64 {
            self.data.len() as u64
        }
        fn is_remote(&self) -> bool {
            true
        }
        fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
            Ok(self.data.slice(range.start as usize..range.end as usize))
        }
        fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
            self.calls.lock().unwrap().push(ranges.to_vec());
            Ok(ranges
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    let end = if self.short && i == 0 {
                        r.end - 1
                    } else {
                        r.end
                    };
                    self.data.slice(r.start as usize..end as usize)
                })
                .collect())
        }
    }

    let data = Bytes::from((0..1024usize).map(|i| (i % 251) as u8).collect::<Vec<u8>>());
    let rec = ExactRecorder {
        data: data.clone(),
        short: false,
        calls: Mutex::new(Vec::new()),
    };

    // (200, 201) gap of 1 byte: `fetch_coalesced_blocks` would merge 100..200 with 201..300.
    let raw = [(100, 200), (5, 10), (201, 300), (100, 200)];
    rec.take_calls();
    let got = fetch_exact_blocks(&rec, &raw).unwrap();
    assert_eq!(
        rec.take_calls(),
        vec![vec![5..10, 100..200, 201..300]],
        "one read_ranges call over the sorted, deduped ranges"
    );
    assert_eq!(got.len(), 3);
    assert_eq!(got[&(100, 200)].as_ref(), &data[100..200]);
    assert_eq!(got[&(201, 300)].as_ref(), &data[201..300]);

    rec.take_calls();
    assert!(fetch_exact_blocks(&rec, &[]).unwrap().is_empty());
    assert!(rec.take_calls().is_empty(), "empty input performs no read");

    let err = fetch_exact_blocks(&rec, &[(5, 4)]).unwrap_err();
    assert!(matches!(
        err,
        FormatError::Corrupt {
            reason: "invalid block range with start > end"
        }
    ));

    let short = ExactRecorder {
        data,
        short: true,
        calls: Mutex::new(Vec::new()),
    };
    let err = fetch_exact_blocks(&short, &[(0, 10)]).unwrap_err();
    assert!(matches!(
        err,
        FormatError::Corrupt {
            reason: "short read on exact block range"
        }
    ));
}

#[test]
fn staged_exact_reads_never_reads_across_block_boundaries() {
    use std::sync::Arc;

    struct GapCheckingRangeReader {
        data: Bytes,
        allowed: Vec<Range<u64>>,
        remote: bool,
    }
    impl GapCheckingRangeReader {
        fn check(&self, range: &Range<u64>) -> Result<(), FormatError> {
            if self
                .allowed
                .iter()
                .any(|a| a.start <= range.start && range.end <= a.end)
            {
                Ok(())
            } else {
                Err(FormatError::Corrupt {
                    reason: "read outside staged ranges",
                })
            }
        }
    }
    impl RangeReader for GapCheckingRangeReader {
        fn file_len(&self) -> u64 {
            self.data.len() as u64
        }
        fn is_remote(&self) -> bool {
            self.remote
        }
        fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
            self.check(&range)?;
            Ok(self.data.slice(range.start as usize..range.end as usize))
        }
        fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
            ranges.iter().map(|r| self.read_range(r.clone())).collect()
        }
    }

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("payload_bin", PhysicalType::Binary, false),
    ])
    .unwrap();
    let n = 12_000usize;
    let blobs: Vec<[u8; 32]> = (0..n)
        .map(|i| {
            let mut b = [0u8; 32];
            for (j, byte) in b.iter_mut().enumerate() {
                *byte = ((i * 7 + j * 13) % 256) as u8;
            }
            b
        })
        .collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                    .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_from_slices(blobs.iter().map(|b| b.as_slice())).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();
    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = 4_000;
    opts.mini_block_size = 1_000;
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let meta = CetraFileMeta::read_from(&SliceReader::new(file_bytes.clone()), None).unwrap();
    let mut allowed: Vec<Range<u64>> = Vec::new();
    for blk in &meta.block_dir {
        allowed.push(
            blk.offset..blk.offset + BLOCK_FRAME_HEADER_LEN as u64 + u64::from(blk.stored_len),
        );
    }
    for entry in &meta.lazy_dir {
        if entry.kind != LazyIndexKind::ChunkRowHeader {
            allowed.push(entry.offset..entry.offset + u64::from(entry.len));
        }
    }
    let data = Bytes::from(file_bytes.clone());
    let take = [0u64, 4_500, 11_999];

    let reference = CetraReader::open_with_shared_meta(
        Arc::new(SliceReader::new(file_bytes.clone())),
        Arc::new(CetraFileMeta::read_from(&SliceReader::new(file_bytes.clone()), None).unwrap()),
        None,
    )
    .unwrap();
    let expected_scan = reference.scan(&ScanRequest::default()).unwrap();
    let expected_take = reference.take_rows(&take, None, 1).unwrap();

    let gap_reader = |remote: bool| {
        Arc::new(GapCheckingRangeReader {
            data: data.clone(),
            allowed: allowed.clone(),
            remote,
        })
    };

    let staged = CetraReader::open_with_shared_meta_staged(
        gap_reader(true),
        Arc::new(CetraFileMeta::read_from(&SliceReader::new(file_bytes.clone()), None).unwrap()),
        None,
        None,
        true,
    )
    .unwrap();
    assert_eq!(staged.scan(&ScanRequest::default()).unwrap(), expected_scan);
    assert_eq!(staged.take_rows(&take, None, 1).unwrap(), expected_take);

    let coalesced = CetraReader::open_with_shared_meta_staged(
        gap_reader(true),
        Arc::new(CetraFileMeta::read_from(&SliceReader::new(file_bytes.clone()), None).unwrap()),
        None,
        None,
        false,
    )
    .unwrap();
    let err = coalesced
        .scan(&ScanRequest::default())
        .map(|_| ())
        .and_then(|()| coalesced.take_rows(&take, None, 1).map(|_| ()))
        .unwrap_err();
    assert!(matches!(
        err,
        FormatError::Corrupt {
            reason: "read outside staged ranges"
        }
    ));
}

#[test]
fn staged_exact_reads_lookup_rows_in_rg_is_exact() {
    use crate::column::{DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer};
    use crate::types::{FormatField, FormatSchema, PhysicalType};
    use std::collections::BTreeMap;
    use std::ops::Range;
    use std::sync::{Arc, Mutex};

    use super::plan::{fetch_coalesced_blocks, plan_coalesced_blocks};
    use crate::payload::chunk_row_index::{ChunkRowIndexHeader, cr01_bucket_for_chunk};

    struct RecordingCr01Reader {
        data: Bytes,
        calls: Mutex<Vec<Vec<Range<u64>>>>,
    }
    impl RecordingCr01Reader {
        fn take_calls(&self) -> Vec<Vec<Range<u64>>> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }
    impl RangeReader for RecordingCr01Reader {
        fn file_len(&self) -> u64 {
            self.data.len() as u64
        }
        fn is_remote(&self) -> bool {
            true
        }
        fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
            self.calls.lock().unwrap().push(vec![range.clone()]);
            Ok(self.data.slice(range.start as usize..range.end as usize))
        }
        fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
            self.calls.lock().unwrap().push(ranges.to_vec());
            Ok(ranges
                .iter()
                .map(|r| self.data.slice(r.start as usize..r.end as usize))
                .collect())
        }
    }

    // Same 65,536-row fixture as `cr01_inline_header_and_split_inline_s3_1_rtt_and_partial_read` (eval.rs).
    fn make_opt_test_pack_opts() -> PackWriteOptions {
        PackWriteOptions {
            #[cfg(miri)]
            codec: Codec::Lz4,
            #[cfg(not(miri))]
            codec: Codec::Zstd,
            zstd_level: 1,
            target_frame_raw_bytes: 16 * 1024,
            enable_trigram_skip: true,
            compress_toc_lz4: true,
            write_threads: 1,
            ..PackWriteOptions::default()
        }
    }

    let schema = Arc::new(
        FormatSchema::try_new(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("trace_tag", PhysicalType::Utf8, false),
            FormatField::new("day", PhysicalType::Date32, false),
            FormatField::new("input", PhysicalType::Utf8, true),
        ])
        .unwrap(),
    );
    let n = 65_536usize;
    let mut ids = Vec::with_capacity(n);
    let mut tags = Vec::with_capacity(n);
    let mut days = Vec::with_capacity(n);
    let mut inputs = Vec::with_capacity(n);
    let pad_300 = "payload_pad_".repeat(24);
    let pad_10k = "payload_pad_".repeat(832);

    for i in 0..n {
        ids.push(i as i64);
        tags.push(format!("trace_{:04}", i % 64));
        days.push((i % 30) as i32);
        if i % 16 == 0 {
            // Inline row (<= 256 B) with hits in MB 0 and MB 4 so `surviving_mbs.len() >= 2`
            // and Wave 1 defers PayloadRefs blocks to `eval_inline_fast_path_blocks`.
            if i == 2_048 || i == 32_768 {
                inputs.push("$inline~prefix@hit#marker!".to_owned());
            } else {
                inputs.push(format!("in_{i:05}"));
            }
        } else if i == 1 {
            // Multi-chunk compressible payload so `edge_table_len > 0` and W4 bypass stays off.
            inputs.push(format!("EXT_CR01_HIT_MARKER_{pad_10k}"));
        } else {
            // Unique compressible >256 B payload -> distinct chunk -> >100 KiB CR01.
            inputs.push(format!("row_{i:06}_{pad_300}"));
        }
    }

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(tags.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Date32(days), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let pack_id = [0x91u8; 16];
    let mut pb = ChunkPackBuilder::new(pack_id, make_opt_test_pack_opts());
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.pack_id = Some(pack_id);
    opts.mini_block_size = 8_192;
    opts.row_group_size = 65_536;
    let mut statam_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut statam_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();
    let statam = Bytes::from(statam_bytes);
    let rr = RecordingCr01Reader {
        data: statam.clone(),
        calls: Mutex::new(Vec::new()),
    };

    let meta0 = CetraFileMeta::read_from(&SliceReader::new(statam.clone()), None).unwrap();
    let cr01_idx = meta0
        .lazy_dir
        .iter()
        .position(|e| e.kind == LazyIndexKind::ChunkRowIndex && e.phys_col_id == 3)
        .unwrap();
    let cr01_len = meta0.lazy_dir[cr01_idx].len as usize;
    let hdr_idx = meta0
        .lazy_dir
        .iter()
        .position(|e| e.kind == LazyIndexKind::ChunkRowHeader && e.phys_col_id == 3)
        .unwrap();
    assert!(
        !meta0.inline_lazy.contains_key(&cr01_idx),
        "CR01 must spill outside the inline tail (branch B)"
    );
    let parsed_hdr =
        ChunkRowIndexHeader::parse(meta0.inline_lazy.get(&hdr_idx).unwrap(), cr01_len).unwrap();
    let nb = usize::from(parsed_hdr.num_buckets);

    // One cid per non-empty bucket of pack 0, then two buckets less than 64 KiB apart.
    let mut bucket_cid: BTreeMap<usize, u32> = BTreeMap::new();
    for cid in 0..8_192u32 {
        let bid = cr01_bucket_for_chunk(0, cid, nb);
        let (s, e) = parsed_hdr.bucket_payload_range(bid);
        if s < e {
            bucket_cid.entry(bid).or_insert(cid);
        }
    }
    let bids: Vec<usize> = bucket_cid.keys().copied().collect();
    let (b1, b2) = bids
        .windows(2)
        .map(|w| (w[0], w[1]))
        .find(|&(a, b)| {
            let (_, e1) = parsed_hdr.bucket_payload_range(a);
            let (s2, _) = parsed_hdr.bucket_payload_range(b);
            s2.saturating_sub(e1) < 64 * 1024
        })
        .expect("two non-empty CR01 buckets less than 64 KiB apart");
    let cids = vec![bucket_cid[&b1], bucket_cid[&b2]];

    type Run = (Vec<u32>, Vec<Range<u64>>, Vec<Vec<Range<u64>>>);
    let run = |coalesce: bool| -> Run {
        // Fresh meta per call: the CR01 caches are first-insert-wins.
        let meta = CetraFileMeta::read_from(&SliceReader::new(statam.clone()), None).unwrap();
        let cr01 = meta.chunk_row_index(3, &rr).unwrap().unwrap();
        let missing = cr01.plan_missing_bucket_ranges(0, &cids).unwrap();
        assert_eq!(missing.len(), 2);
        let raw: Vec<(u64, u64)> = missing.iter().map(|&(_, r)| r).collect();
        rr.take_calls();
        let rows = cr01
            .lookup_rows_in_rg(&rr, 0, &cids, 0, 65_536, coalesce)
            .unwrap();
        (
            rows,
            raw.iter().map(|&(s, e)| s..e).collect(),
            rr.take_calls(),
        )
    };

    let (rows_exact, raw_ranges, calls_exact) = run(false);
    assert_eq!(calls_exact.len(), 1, "one read_ranges call");
    let mut sorted_raw = raw_ranges.clone();
    sorted_raw.sort_unstable_by_key(|r| (r.start, r.end));
    assert_eq!(calls_exact, vec![sorted_raw]);

    let (rows_coalesced, _, calls_coalesced) = run(true);
    let raw_pairs: Vec<(u64, u64)> = raw_ranges.iter().map(|r| (r.start, r.end)).collect();
    let (planned, _) = plan_coalesced_blocks(&raw_pairs, true, None).unwrap();
    assert_eq!(calls_coalesced, vec![planned.clone()]);
    assert_eq!(planned.len(), 1, "the two buckets merge into one span");
    assert_eq!(rows_exact, rows_coalesced);

    // The coalesced helper reads the same bytes as the planner expects.
    let via_helper = fetch_coalesced_blocks(&rr, &raw_pairs, None).unwrap();
    assert_eq!(via_helper.len(), 2);
}

#[test]
fn staged_exact_reads_l0_reads_are_exact() {
    use super::plan::plan_coalesced_blocks;

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("payload", PhysicalType::Utf8, false),
    ])
    .unwrap();

    // 80 rows * ~64 KiB pseudo-random ASCII -> ~5 MiB incompressible L0 payloads across >= 8
    // distinct 512 KiB L0 `PF` frames in a single Row Group.
    let n_rows = 80usize;
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut payloads = Vec::with_capacity(n_rows);
    for i in 0..n_rows {
        let mut s = String::with_capacity(64 * 1024 + 32);
        s.push_str(&format!("ROW_{i:04}_"));
        for _ in 0..(64 * 1024) {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            s.push((b'A' + ((rng >> 58) as u8 % 26)) as char);
        }
        payloads.push(s);
    }

    let mut opts = test_spans_write_options(WriteProfile::L0Fast);
    opts.row_group_size = 256;
    opts.mini_block_size = 16;
    opts.payload_cols = vec!["payload".to_owned()];
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Int64((0..n_rows as i64).collect()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(payloads.iter().map(String::as_str))
                                .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n_rows,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let counting = Arc::new(CountingL0Reader::new(file_bytes.clone()));
    let reader = CetraReader::open(counting.clone(), None).unwrap();
    let rg = 0usize;
    let rg0 = &reader.meta().rg_dir[rg];
    let l0_offset = rg0.l0_payload_offset;
    let dir = reader.load_l0_dir(rg).unwrap();
    assert!(dir.frames().len() >= 8);

    // One chunk from each of two adjacent L0 frames.
    let first_chunk_of = |fid: u32| -> u32 {
        dir.chunks()
            .iter()
            .position(|c| c.frame_id == fid)
            .expect("frame has a chunk") as u32
    };
    let cids = vec![first_chunk_of(2), first_chunk_of(3)];
    let raw: Vec<(u64, u64)> = [2usize, 3]
        .iter()
        .map(|&fid| {
            let (rel_off, stored_len, _) = dir.frames()[fid];
            let start = l0_offset + rel_off;
            (
                start,
                start + crate::format::PACK_FRAME_HEADER_LEN as u64 + u64::from(stored_len),
            )
        })
        .collect();
    let raw_ranges: Vec<Range<u64>> = raw.iter().map(|&(s, e)| s..e).collect();

    let run = |coalesce: bool| {
        counting.take_ranges();
        let caches = Mutex::new(ReaderCaches::default());
        let chunks = dir
            .read_chunks_from_reader(
                counting.as_ref(),
                &caches,
                rg,
                l0_offset,
                None,
                &cids,
                coalesce,
            )
            .unwrap();
        (chunks, counting.take_ranges())
    };

    let (chunks_exact, ranges_exact) = run(false);
    assert_eq!(
        ranges_exact, raw_ranges,
        "exactly the two planned frame ranges"
    );
    assert_eq!(chunks_exact.len(), cids.len());

    let (chunks_coalesced, ranges_coalesced) = run(true);
    let (spans, _) = plan_coalesced_blocks(&raw, false, None).unwrap();
    assert_eq!(ranges_coalesced, spans, "exactly the coalesced plan");
    assert_eq!(
        spans.len(),
        1,
        "the two adjacent frames merge into one span"
    );
    assert_eq!(chunks_exact, chunks_coalesced);
}

#[test]
fn staged_exact_reads_suppresses_pre_wave1_pack_opens() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::plan::ResolvedSubTarget;

    struct CountingPackResolver {
        pack_id: [u8; 16],
        pack_s3: Arc<SimulatedS3Reader>,
        resolve_calls: AtomicUsize,
    }
    impl PackResolver for CountingPackResolver {
        fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
            assert_eq!(pack_id, self.pack_id);
            self.resolve_calls.fetch_add(1, Ordering::Relaxed);
            Ok(Arc::new(ChunkPackReader::open_with_tail_hint(
                self.pack_s3.clone(),
                Some(16 * 1024),
            )?))
        }
    }

    // Same file and `.ctpk` as `pass13_single_flight_pack_open_trigram_and_edge_table_under_parallel_scan`.
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();
    // 8 mini-blocks × 64 rows = 512 rows, multi-chunk payloads so edge_table & trigrams exist
    // and lie outside the 16 KiB tail hint -> triggers network reads if not single-flighted.
    let n_rows = 512usize;
    let payloads: Vec<String> = (0..n_rows)
        .map(|i| {
            let mut s = format!("row_{i:04}_prefix_");
            for k in 0..300 {
                s.push_str(&format!("seg_{i}_{k}_abcdefghijklmnopqrstuvwxyz "));
            }
            if i == 250 {
                s.push_str("UNIQUE_SINGLE_FLIGHT_NEEDLE_XYZ");
            }
            s
        })
        .collect();

    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.row_group_size = n_rows;
    opts.mini_block_size = 64;
    let pack_id = [0x93u8; 16];
    opts.pack_id = Some(pack_id);
    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Int64((0..n_rows as i64).collect()),
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(payloads.iter().map(String::as_str))
                                .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n_rows,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();

    let pack_s3 = Arc::new(SimulatedS3Reader::from_bytes(
        pack_bytes,
        SimulatedS3Config {
            cache_capacity_blocks: 0,
            ..SimulatedS3Config::default()
        },
    ));
    let new_resolver = || {
        Arc::new(CountingPackResolver {
            pack_id,
            pack_s3: pack_s3.clone(),
            resolve_calls: AtomicUsize::new(0),
        })
    };
    // Local reader (`is_remote() == false`): the case that would open packs before Wave 1 without staging.
    let open = |resolver: &Arc<CountingPackResolver>, staged: bool| {
        let bytes = Bytes::from(file_bytes.clone());
        CetraReader::open_with_shared_meta_staged(
            Arc::new(SliceReader::new(bytes.clone())),
            Arc::new(CetraFileMeta::read_from(&SliceReader::new(bytes), None).unwrap()),
            Some(resolver.clone() as Arc<dyn PackResolver>),
            None,
            staged,
        )
        .unwrap()
    };

    let mb_count = {
        let probe = open(&new_resolver(), false);
        let blocks = probe.meta().rg_blocks(1, 0);
        assert!(!blocks.is_empty());
        for blk in blocks {
            assert!(
                matches!(blk.encoding, Encoding::PayloadRefs)
                    && blk.block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS != 0,
                "expected PayloadRefs blocks with BLOCK_FLAG_NO_INLINE_PAYLOADS"
            );
        }
        blocks.len()
    };

    let subs = vec![vec![ResolvedSubTarget {
        phys_col: 1,
        ancestor_headers: vec![],
        is_varlen_child: false,
        query: SubstringQuery::like("input", "ABSENT_NEEDLE_PRUNE"),
    }]];
    let dict_sub_bitmaps = [vec![None]];
    let all_mbs: Vec<usize> = (0..mb_count).collect();

    for staged in [true, false] {
        // (a) mini-block pruning opens packs only when not staged.
        let resolver = new_resolver();
        let reader = open(&resolver, staged);
        reader
            .prune_rg_mini_blocks(
                0,
                mb_count,
                None,
                &TimeRange::unbounded(),
                &[],
                &[],
                &[],
                &subs,
                &dict_sub_bitmaps,
            )
            .unwrap();
        let calls_a = resolver.resolve_calls.load(Ordering::Relaxed);

        // (b) external-pack pruning of the RG, on a fresh reader and resolver.
        let resolver = new_resolver();
        let reader = open(&resolver, staged);
        reader
            .rg_pruned_by_external_packs(0, &all_mbs, &subs, true)
            .unwrap();
        let calls_b = resolver.resolve_calls.load(Ordering::Relaxed);

        if staged {
            assert_eq!(calls_a, 0, "(a) staged: no pack open before Wave 1");
            assert_eq!(calls_b, 0, "(b) staged: no pack open before Wave 1");
        } else {
            assert!(calls_a >= 1, "(a) unstaged: pack opened before Wave 1");
            assert!(calls_b >= 1, "(b) unstaged: pack opened before Wave 1");
        }
    }

    // (c) < 3-byte needle short-circuits pre-probe without opening any external pack.
    let short_subs = vec![vec![ResolvedSubTarget {
        phys_col: 1,
        ancestor_headers: vec![],
        is_varlen_child: false,
        query: SubstringQuery::like("input", "ab"),
    }]];
    let short_resolver = new_resolver();
    let short_reader = open(&short_resolver, false);
    let short_pruned = short_reader
        .rg_pruned_by_external_packs(0, &all_mbs, &short_subs, true)
        .unwrap();
    assert!(!short_pruned);
    assert_eq!(
        short_resolver.resolve_calls.load(Ordering::Relaxed),
        0,
        "needle < 3B must skip external pack opens in rg_pruned_by_external_packs"
    );
}

#[test]
fn local_auto_id_lookup_uses_late_mat_and_skips_payload_on_miss_and_non_matching_mbs() {
    use std::sync::atomic::{AtomicU64, Ordering};

    struct CountingLocalReader {
        inner: SliceReader,
        bytes_read: AtomicU64,
    }

    impl CountingLocalReader {
        fn new(data: Vec<u8>) -> Self {
            Self {
                inner: SliceReader::new(data),
                bytes_read: AtomicU64::new(0),
            }
        }

        fn reset_bytes(&self) {
            self.bytes_read.store(0, Ordering::Relaxed);
        }

        fn bytes_read(&self) -> u64 {
            self.bytes_read.load(Ordering::Relaxed)
        }
    }

    impl RangeReader for CountingLocalReader {
        fn file_len(&self) -> u64 {
            self.inner.file_len()
        }

        fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
            self.bytes_read
                .fetch_add(range.end - range.start, Ordering::Relaxed);
            self.inner.read_range(range)
        }

        fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
            let total: u64 = ranges.iter().map(|r| r.end - r.start).sum();
            self.bytes_read.fetch_add(total, Ordering::Relaxed);
            self.inner.read_ranges(ranges)
        }
    }

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::FixedSizeBinary(16), false),
        FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
        FormatField::new("input_preview", PhysicalType::Utf8, true),
    ])
    .unwrap();

    let n = 1_536usize;
    let mut trace_ids = Vec::with_capacity(n);
    let mut start_times = Vec::with_capacity(n);
    let mut previews = Vec::with_capacity(n);
    let mut rng = 0x9e37_79b9_7f4a_7c15_u64;
    for i in 0..n {
        let mut tid = [0u8; 16];
        tid[0..8].copy_from_slice(&(i as u64).to_be_bytes());
        tid[15] = 0x5A;
        trace_ids.push(tid);
        start_times.push(1_700_000_000_000_000_000i64 + (i as i64) * 1_000_000);

        let mut s = String::with_capacity(1_600);
        for _ in 0..1_600 {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            s.push((b'!' + ((rng >> 56) as u8 % 90)) as char);
        }
        previews.push(s);
    }

    let flat_tids: Vec<u8> = trace_ids.iter().flat_map(|t| t.iter().copied()).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(
                        FixedBinaryBuffer::try_new(16, flat_tids).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Timestamp {
                        values: start_times.clone(),
                        unit: crate::types::TimeUnit::Nanosecond,
                        tz: Some("UTC".to_owned()),
                    },
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(previews.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L0Fast);
    opts.mini_block_size = 256;
    opts.bloom_cols.clear();
    opts.hot_bloom_col = None;

    let mut file_bytes = Vec::new();
    let mut writer = CetraWriter::new(
        std::io::Cursor::new(&mut file_bytes),
        Arc::clone(&schema),
        opts,
        None,
    )
    .unwrap();
    writer.write_batch(&batch).unwrap();
    writer.finish().unwrap();

    let file_len = file_bytes.len() as u64;
    assert!(
        file_len > 2 * 1024 * 1024,
        "expected > 2 MiB file with incompressible input_preview, got {file_len}"
    );

    let local_reader = Arc::new(CountingLocalReader::new(file_bytes));
    assert!(!local_reader.is_remote());
    let reader = Arc::new(CetraReader::open(local_reader.clone(), None).unwrap());
    assert!(
        reader.meta().rg_blocks(0, 0).len() >= 4,
        "expected >= 4 mini-blocks, got {}",
        reader.meta().rg_blocks(0, 0).len()
    );

    let absent_id = [0xEEu8; 16];
    let target_row = 600usize; // inside mini-block 2 of 6
    let present_id = trace_ids[target_row];

    // 1. Absent trace_id via scan and scan_iter with CoalesceMode::Auto:
    //    must return 0 rows and read < 20% of file size (skipping input_preview).
    for use_iter in [false, true] {
        local_reader.reset_bytes();
        let req = ScanRequest {
            id_lookups: vec![IdLookup::eq("trace_id", absent_id)],
            coalesce_mode: CoalesceMode::Auto,
            ..ScanRequest::default()
        };
        let batches = if use_iter {
            let mut iter = Arc::clone(&reader).scan_iter(req).unwrap();
            let mut out = Vec::new();
            while let Some(b) = iter.next_batch(None, None).unwrap() {
                out.push(b);
            }
            out
        } else {
            reader.scan(&req).unwrap()
        };
        let merged = concat_scanned_batches(&schema, &batches);
        assert_eq!(merged.num_rows(), 0);
        let read_bytes = local_reader.bytes_read();
        assert!(
            read_bytes * 5 < file_len,
            "miss (use_iter={use_iter}) read {read_bytes} / {file_len} bytes (>= 20%)"
        );
    }

    // 2. Present trace_id matching 1 row in 1 mini-block via scan and scan_iter with CoalesceMode::Auto:
    //    must return the exact row and read < 50% of file size (skipping non-matching mini-blocks).
    for use_iter in [false, true] {
        local_reader.reset_bytes();
        let req = ScanRequest {
            id_lookups: vec![IdLookup::eq("trace_id", present_id)],
            coalesce_mode: CoalesceMode::Auto,
            ..ScanRequest::default()
        };
        let batches = if use_iter {
            let mut iter = Arc::clone(&reader).scan_iter(req).unwrap();
            let mut out = Vec::new();
            while let Some(b) = iter.next_batch(None, None).unwrap() {
                out.push(b);
            }
            out
        } else {
            reader.scan(&req).unwrap()
        };
        let merged = concat_scanned_batches(&schema, &batches);
        assert_eq!(merged.num_rows(), 1);
        let got_tid = merged.column(0).unwrap().materialize().unwrap();
        let DecodedFlat::FixedSizeBinary(tids) = got_tid.data() else {
            panic!("expected FixedBinary");
        };
        assert_eq!(tids.get(0), Some(present_id.as_slice()));
        let got_ts = merged.column(1).unwrap().materialize().unwrap();
        let DecodedFlat::Timestamp { values: ts, .. } = got_ts.data() else {
            panic!("expected Timestamp");
        };
        assert_eq!(ts[0], start_times[target_row]);
        let got_preview = merged.column(2).unwrap().materialize().unwrap();
        let DecodedFlat::Utf8(u) = got_preview.data() else {
            panic!("expected Utf8");
        };
        assert_eq!(u.get(0), Some(previews[target_row].as_str()));

        let read_bytes = local_reader.bytes_read();
        assert!(
            read_bytes * 2 < file_len,
            "single-row hit (use_iter={use_iter}) read {read_bytes} / {file_len} bytes (>= 50%)"
        );
    }
}

#[test]
fn point_coalesce_skips_large_unprojected_wide_gap_in_sync_stream_and_sans_io() {
    use std::sync::Mutex;

    struct CallRecordingReader {
        data: Bytes,
        remote: bool,
        calls: Mutex<Vec<Vec<Range<u64>>>>,
    }
    impl CallRecordingReader {
        fn new(data: Vec<u8>, remote: bool) -> Self {
            Self {
                data: Bytes::from(data),
                remote,
                calls: Mutex::new(Vec::new()),
            }
        }
        fn take_calls(&self) -> Vec<Vec<Range<u64>>> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }
    impl RangeReader for CallRecordingReader {
        fn file_len(&self) -> u64 {
            self.data.len() as u64
        }
        fn is_remote(&self) -> bool {
            self.remote
        }
        fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
            self.calls.lock().unwrap().push(vec![range.clone()]);
            Ok(self.data.slice(range.start as usize..range.end as usize))
        }
        fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
            self.calls.lock().unwrap().push(ranges.to_vec());
            Ok(ranges
                .iter()
                .map(|r| self.data.slice(r.start as usize..r.end as usize))
                .collect())
        }
    }

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::FixedSizeBinary(16), false),
        FormatField::new("wide_pad_1", PhysicalType::Binary, false),
        FormatField::new("mid_col", PhysicalType::Int64, false),
        FormatField::new("wide_pad_2", PhysicalType::Binary, false),
        FormatField::new("wide_pad_3", PhysicalType::Binary, false),
        FormatField::new("tail_col", PhysicalType::Utf8, false),
        FormatField::new("tail_pad", PhysicalType::Binary, false),
    ])
    .unwrap();

    let n_rows = 1000usize;
    let mut rng = 0x706f_696e_745f_3132u64;
    let mut next_bytes = |len: usize| -> Vec<u8> {
        let mut b = vec![0u8; len];
        for chunk in b.chunks_mut(8) {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let bytes = rng.to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
        b
    };

    let mut tids_raw = Vec::with_capacity(n_rows * 16);
    for i in 0..n_rows {
        let mut id = [0u8; 16];
        id[..8].copy_from_slice(&(i as u64).to_be_bytes());
        id[8..].copy_from_slice(&0xDEAD_BEEF_CAFE_0000u64.to_le_bytes());
        tids_raw.extend_from_slice(&id);
    }
    let target_row = 423usize;
    let target_id = tids_raw[target_row * 16..(target_row + 1) * 16].to_vec();

    // `wide_pad_1` = ~120 KiB (< 200 KiB gap between `trace_id` and `mid_col` for remote coalesce test).
    // `wide_pad_2` + `wide_pad_3` = ~600 KiB (total > 720 KiB gap between `trace_id` and `tail_col`).
    // `tail_pad` = ~250 KiB so `tail_col` sits strictly before the 192 KiB retained tail.
    let pad1: Vec<Vec<u8>> = (0..n_rows).map(|_| next_bytes(120)).collect();
    let mid_vals: Vec<i64> = (0..n_rows as i64).map(|i| i * 17 + 5).collect();
    let pad2: Vec<Vec<u8>> = (0..n_rows).map(|_| next_bytes(300)).collect();
    let pad3: Vec<Vec<u8>> = (0..n_rows).map(|_| next_bytes(300)).collect();
    let tail_vals: Vec<String> = (0..n_rows).map(|i| format!("tail_value_{i:04}")).collect();
    let tail_pad: Vec<Vec<u8>> = (0..n_rows).map(|_| next_bytes(250)).collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(16, tids_raw).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_from_slices(pad1.iter().map(Vec::as_slice)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(DecodedFlat::Int64(mid_vals.clone()), None).unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_from_slices(pad2.iter().map(Vec::as_slice)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_from_slices(pad3.iter().map(Vec::as_slice)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(tail_vals.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_from_slices(tail_pad.iter().map(Vec::as_slice)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n_rows,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = n_rows;
    opts.mini_block_size = n_rows;
    opts.bloom_cols = vec!["trace_id".to_owned()];
    opts.hot_bloom_col = Some("trace_id".to_owned());
    opts.layout.wide_cols = vec![
        "wide_pad_1".to_owned(),
        "mid_col".to_owned(),
        "wide_pad_2".to_owned(),
        "wide_pad_3".to_owned(),
        "tail_col".to_owned(),
        "tail_pad".to_owned(),
    ];

    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let proj_schema =
        FormatSchema::try_new_arc(vec![schema.fields()[0].clone(), schema.fields()[5].clone()])
            .unwrap();

    for is_remote in [false, true] {
        let rec = Arc::new(CallRecordingReader::new(file_bytes.clone(), is_remote));
        let reader = Arc::new(CetraReader::open(rec.clone(), None).unwrap());

        let blk_tid = &reader.meta().rg_blocks(0, 0)[0];
        let blk_tail = &reader.meta().rg_blocks(5, 0)[0];
        let full_bbox_bytes =
            (blk_tail.offset + BLOCK_FRAME_HEADER_LEN as u64 + u64::from(blk_tail.stored_len))
                - blk_tid.offset;
        assert!(
            full_bbox_bytes > 600 * 1024,
            "expected full bounding box > 600 KiB, got {full_bbox_bytes}"
        );

        let req = ScanRequest {
            projection: Some(vec![0, 5]),
            id_lookups: vec![IdLookup::eq("trace_id", target_id.clone())],
            coalesce_mode: CoalesceMode::Point,
            ..ScanRequest::default()
        };

        // 1. CetraReader::scan
        rec.take_calls();
        let sync_batches = reader.scan(&req).unwrap();
        let sync_calls = rec.take_calls();
        assert_eq!(
            sync_calls.len(),
            1,
            "sync Point lookup must issue 1 wave (is_remote={is_remote})"
        );
        assert_eq!(
            sync_calls[0].len(),
            2,
            "sync Point wave must split around >600 KiB gap (is_remote={is_remote}): {sync_calls:?}"
        );
        let sync_bytes: u64 = sync_calls[0].iter().map(|r| r.end - r.start).sum();
        assert!(
            sync_bytes * 2 < full_bbox_bytes,
            "sync Point read {sync_bytes} >= 50% of bbox {full_bbox_bytes}"
        );

        // 2. CetraReader::scan_iter (streaming)
        rec.take_calls();
        let mut iter = Arc::clone(&reader).scan_iter(req.clone()).unwrap();
        let mut stream_batches = Vec::new();
        while let Some(b) = iter.next_batch(None, None).unwrap() {
            stream_batches.push(b);
        }
        let stream_calls = rec.take_calls();
        assert_eq!(stream_calls, sync_calls, "scan_iter calls must match scan");

        // 3. ScanMachine (Sans-I/O)
        let (meta, tail_start, tail) =
            CetraFileMeta::read_from_with_tail(rec.as_ref(), None).unwrap();
        let retained_tail =
            (is_remote && tail_start < meta.hot_tail_start).then_some((tail_start, tail));
        rec.take_calls();
        let mut machine =
            crate::sans_io::ScanMachine::new(Arc::new(meta), is_remote, retained_tail, req, false)
                .unwrap();
        let sans_batches =
            crate::sans_io::drive_scan_sync(&mut machine, rec.as_ref(), None, None, None).unwrap();
        let sans_calls = rec.take_calls();
        assert_eq!(sans_calls, sync_calls, "ScanMachine calls must match scan");

        // Identical rows across all three readers
        for batches in [&sync_batches, &stream_batches, &sans_batches] {
            let merged = concat_scanned_batches(&proj_schema, batches);
            assert_eq!(merged.num_rows(), 1);
            let got_tail = merged.column(1).unwrap().materialize().unwrap();
            let DecodedFlat::Utf8(u) = got_tail.data() else {
                panic!("expected Utf8");
            };
            assert_eq!(u.get(0), Some(tail_vals[target_row].as_str()));
        }

        // Nearby columns (< 200 KiB gap across wide_pad_1) still coalesce into 1 range on remote!
        if is_remote {
            let near_req = ScanRequest {
                projection: Some(vec![0, 2]),
                id_lookups: vec![IdLookup::eq("trace_id", target_id.clone())],
                coalesce_mode: CoalesceMode::Point,
                ..ScanRequest::default()
            };
            rec.take_calls();
            let near_batches = reader.scan(&near_req).unwrap();
            let near_calls = rec.take_calls();
            assert_eq!(near_calls.len(), 1);
            assert_eq!(
                near_calls[0].len(),
                1,
                "remote Point lookup with < 200 KiB gap must coalesce into 1 range: {near_calls:?}"
            );
            let near_schema = FormatSchema::try_new_arc(vec![
                schema.fields()[0].clone(),
                schema.fields()[2].clone(),
            ])
            .unwrap();
            let merged = concat_scanned_batches(&near_schema, &near_batches);
            assert_eq!(merged.num_rows(), 1);
            let got_mid = merged.column(1).unwrap().materialize().unwrap();
            let DecodedFlat::Int64(vals) = got_mid.data() else {
                panic!("expected Int64");
            };
            assert_eq!(vals[0], mid_vals[target_row]);
        }
    }
}

#[test]
fn point_coalesce_l0_payload_multi_span() {
    struct TestRemoteReader {
        data: Bytes,
        remote: bool,
    }
    impl RangeReader for TestRemoteReader {
        fn file_len(&self) -> u64 {
            self.data.len() as u64
        }
        fn is_remote(&self) -> bool {
            self.remote
        }
        fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
            Ok(self.data.slice(range.start as usize..range.end as usize))
        }
        fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
            Ok(ranges
                .iter()
                .map(|r| self.data.slice(r.start as usize..r.end as usize))
                .collect())
        }
    }

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("trace_id", PhysicalType::FixedSizeBinary(16), false),
        FormatField::new("wide_pad_1", PhysicalType::Binary, false),
        FormatField::new("wide_pad_2", PhysicalType::Binary, false),
        FormatField::new("payload", PhysicalType::Utf8, false),
    ])
    .unwrap();

    let n_rows = 400usize;
    let mut rng = 0x4c30_5061_796c_6f61u64;
    let mut next_bytes = |len: usize| -> Vec<u8> {
        let mut b = vec![0u8; len];
        for chunk in b.chunks_mut(8) {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let bytes = rng.to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
        b
    };

    let mut tids_raw = Vec::with_capacity(n_rows * 16);
    for i in 0..n_rows {
        let mut id = [0u8; 16];
        id[..8].copy_from_slice(&(i as u64).to_be_bytes());
        id[8..].copy_from_slice(&0xCAFE_BABE_1234_5678u64.to_le_bytes());
        tids_raw.extend_from_slice(&id);
    }
    let target_row = 177usize;
    let target_id = tids_raw[target_row * 16..(target_row + 1) * 16].to_vec();

    // > 320 KiB gap between `trace_id` and `payload`/`l0_payload`.
    let pad1: Vec<Vec<u8>> = (0..n_rows).map(|_| next_bytes(450)).collect();
    let pad2: Vec<Vec<u8>> = (0..n_rows).map(|_| next_bytes(450)).collect();
    // Large strings (> 8 KiB each so L0Fast stores them in l0_payload and exceeds 192 KiB tail).
    let payloads: Vec<String> = (0..n_rows)
        .map(|i| format!("l0_row_{i:04}_{}", "payload_segment_".repeat(600)))
        .collect();

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::FixedSizeBinary(FixedBinaryBuffer::try_new(16, tids_raw).unwrap()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_from_slices(pad1.iter().map(Vec::as_slice)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Binary(
                        BinaryBuffer::try_from_slices(pad2.iter().map(Vec::as_slice)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(payloads.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n_rows,
    )
    .unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L0Fast);
    opts.row_group_size = n_rows;
    opts.mini_block_size = n_rows;
    opts.bloom_cols = vec!["trace_id".to_owned()];
    opts.hot_bloom_col = Some("trace_id".to_owned());
    opts.layout.wide_cols = vec!["wide_pad_1".to_owned(), "wide_pad_2".to_owned()];
    opts.payload_cols = vec!["payload".to_owned()];

    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }

    let proj_schema =
        FormatSchema::try_new_arc(vec![schema.fields()[0].clone(), schema.fields()[3].clone()])
            .unwrap();

    for is_remote in [false, true] {
        let sr = Arc::new(TestRemoteReader {
            data: Bytes::from(file_bytes.clone()),
            remote: is_remote,
        });
        let reader = Arc::new(CetraReader::open(sr.clone(), None).unwrap());
        assert!(
            reader.meta().rg_dir[0].l0_payload_len > 0,
            "L0Fast payload must populate rg.l0_payload_len"
        );

        let req = ScanRequest {
            projection: Some(vec![0, 3]),
            id_lookups: vec![IdLookup::eq("trace_id", target_id.clone())],
            coalesce_mode: CoalesceMode::Point,
            ..ScanRequest::default()
        };

        let resolved_lookups = [(0usize, &req.id_lookups[0])];
        let rg_plan = reader.build_rg_io_plan(
            0,
            &[0],
            &[0, 3],
            &HashMap::new(),
            &HashMap::new(),
            None,
            &TimeRange::default(),
            &resolved_lookups,
            &[],
            &[],
            &[],
        );
        let point_plan = plan_point_rg(
            reader.meta(),
            0,
            &[0],
            &rg_plan,
            is_remote,
            reader.retained_tail_start,
        )
        .unwrap();
        assert!(
            point_plan.spans.len() > 1,
            "expected multi-span Point plan across >300 KiB gap, got {:?}",
            point_plan.spans
        );
        assert!(point_plan.l0_span.is_some());

        // 1. CetraReader::scan
        let sync_batches = reader.scan(&req).unwrap();

        // 2. CetraReader::scan_iter
        let mut iter = Arc::clone(&reader).scan_iter(req.clone()).unwrap();
        let mut stream_batches = Vec::new();
        while let Some(b) = iter.next_batch(None, None).unwrap() {
            stream_batches.push(b);
        }

        // 3. ScanMachine
        let (meta, tail_start, tail) =
            CetraFileMeta::read_from_with_tail(sr.as_ref(), None).unwrap();
        let retained_tail =
            (is_remote && tail_start < meta.hot_tail_start).then_some((tail_start, tail));
        let mut machine =
            crate::sans_io::ScanMachine::new(Arc::new(meta), is_remote, retained_tail, req, false)
                .unwrap();
        let sans_batches =
            crate::sans_io::drive_scan_sync(&mut machine, sr.as_ref(), None, None, None).unwrap();

        for batches in [&sync_batches, &stream_batches, &sans_batches] {
            let merged = concat_scanned_batches(&proj_schema, batches);
            assert_eq!(merged.num_rows(), 1);
            let got_payload = merged.column(1).unwrap().materialize().unwrap();
            assert_eq!(
                as_utf8_view(&got_payload).get(0),
                Some(payloads[target_row].as_str())
            );
        }
    }
}

#[test]
fn cr01_header_is_inline_in_hot_tail_even_with_small_tail_hint() {
    use crate::format::{FILE_HEADER_LEN, FileHeader};
    use crate::reader::meta::Cr01HeaderPlan;

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("input", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let n = 65_536usize;
    let pad_300 = "payload_pad_".repeat(24);
    let ids: Vec<i64> = (0..n as i64).collect();
    let inputs: Vec<String> = (0..n).map(|i| format!("row_{i:06}_{pad_300}")).collect();
    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap()),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        n,
    )
    .unwrap();

    let pack_id = [0x92u8; 16];
    let mut pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.pack_id = Some(pack_id);
    opts.mini_block_size = 8_192;
    opts.row_group_size = 65_536;
    let mut statam_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut statam_bytes),
            Arc::clone(&schema),
            opts,
            Some(&mut pb),
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
    }
    let mut pack_bytes = Vec::new();
    pb.finish(&mut pack_bytes).unwrap();
    let mut resolver = InMemoryPackResolver::new();
    resolver.insert_bytes(pack_id, pack_bytes).unwrap();

    let s3 = Arc::new(
        SimulatedS3Reader::from_bytes(
            statam_bytes.clone(),
            SimulatedS3Config {
                cache_capacity_blocks: 0,
                ..SimulatedS3Config::default()
            },
        )
        .with_remote_hint(true),
    );
    let small_tail_hint = 64 * 1024u32;
    let (meta, _, _) =
        CetraFileMeta::read_from_with_tail(s3.as_ref(), Some(small_tail_hint)).unwrap();
    let reader = CetraReader::open_with_meta(s3.clone(), meta, Some(Arc::new(resolver))).unwrap();
    assert_eq!(s3.counters().gets, 1, "open must complete in 1 GET");

    let cr01_idx = reader
        .meta()
        .lazy_dir
        .iter()
        .position(|e| e.kind == LazyIndexKind::ChunkRowIndex && e.phys_col_id == 1)
        .expect("expected ChunkRowIndex entry");
    assert!(
        reader.meta().lazy_dir[cr01_idx].len > 100 * 1024,
        "expected CR01 > 100 KiB, got {} B",
        reader.meta().lazy_dir[cr01_idx].len
    );
    assert!(
        !reader.meta().inline_lazy.contains_key(&cr01_idx),
        "expected full CR01 to spill outside {small_tail_hint} B tail hint"
    );

    let gets_before = s3.counters().gets;
    let plan = reader
        .meta()
        .plan_chunk_row_index_header(1)
        .expect("plan_chunk_row_index_header should succeed");
    assert!(
        matches!(plan, Cr01HeaderPlan::Ready(_)),
        "expected inline ChunkRowHeader to yield Cr01HeaderPlan::Ready with 0 GETs"
    );
    assert_eq!(
        s3.counters().gets,
        gets_before,
        "plan_chunk_row_index_header must issue 0 GETs"
    );
    reader.verify_full().unwrap();

    // Corruption test 1: flip a byte inside `hot_cr01_buf` with recomputed Hot Tail CRC.
    let ps_start = statam_bytes.len() - POSTSCRIPT_LEN;
    let orig_ps = Postscript::decode(&statam_bytes[ps_start..]).unwrap();
    let hot_tail_start = statam_bytes.len() - orig_ps.hot_tail_len as usize;
    let hot_codec = if (orig_ps.flags & FLAG_HOT_TAIL_ZSTD) != 0 {
        Codec::Zstd
    } else if (orig_ps.flags & FLAG_HOT_TAIL_LZ4) != 0 {
        Codec::Lz4
    } else {
        Codec::None
    };
    let orig_raw = crate::format::decompress_checked(
        &statam_bytes[hot_tail_start..ps_start],
        hot_codec,
        orig_ps.hot_tail_raw_len as usize,
        crate::format::MAX_HOT_TAIL_BYTES,
    )
    .unwrap();
    let hdr_dir_off = (orig_ps.lazy_dir_off as usize) + (orig_ps.lazy_dir_len as usize);
    assert!(
        hdr_dir_off < orig_raw.len(),
        "expected non-empty hot_cr01_buf"
    );

    let build_crafted = |raw_body: Vec<u8>, ps_in: Postscript| -> Vec<u8> {
        let mut ps = ps_in;
        ps.flags &= !(FLAG_HOT_TAIL_LZ4 | FLAG_HOT_TAIL_ZSTD);
        ps.hot_tail_raw_len = raw_body.len() as u32;
        ps.hot_tail_len = (raw_body.len() + POSTSCRIPT_LEN) as u32;
        ps.hot_tail_crc32c = crc32c::crc32c(&raw_body);
        let mut out = statam_bytes[..hot_tail_start].to_vec();
        let mut fhdr = FileHeader::decode(&out[..FILE_HEADER_LEN]).unwrap();
        fhdr.flags &= !(FLAG_HOT_TAIL_LZ4 | FLAG_HOT_TAIL_ZSTD);
        out[..FILE_HEADER_LEN].copy_from_slice(&fhdr.encode());
        out.extend_from_slice(&raw_body);
        out.extend_from_slice(&ps.encode());
        out
    };

    {
        let mut bad_raw = orig_raw.clone();
        bad_raw[hdr_dir_off] ^= 0xFF;
        let crafted = build_crafted(bad_raw, orig_ps);
        let err = CetraFileMeta::read_from(&SliceReader::new(crafted), None).unwrap_err();
        assert!(
            matches!(
                err,
                FormatError::ChecksumMismatch {
                    context: "inline cr01 header"
                }
            ),
            "expected inline cr01 header checksum mismatch, got {err:?}"
        );
    }

    // Corruption test 2: out-of-bounds `ChunkRowHeader.offset` inside `lazy_dir`.
    {
        let mut bad_raw = orig_raw;
        let hdr_idx = reader
            .meta()
            .lazy_dir
            .iter()
            .position(|e| e.kind == LazyIndexKind::ChunkRowHeader && e.phys_col_id == 1)
            .unwrap();
        let entry_off = orig_ps.lazy_dir_off as usize + hdr_idx * LAZY_INDEX_ENTRY_LEN;
        let mut bad_entry =
            LazyIndexEntry::decode(&bad_raw[entry_off..entry_off + LAZY_INDEX_ENTRY_LEN]).unwrap();
        bad_entry.offset = (bad_raw.len() - hdr_dir_off + 1) as u64;
        bad_raw[entry_off..entry_off + LAZY_INDEX_ENTRY_LEN].copy_from_slice(&bad_entry.encode());
        let crafted = build_crafted(bad_raw, orig_ps);
        let err = CetraFileMeta::read_from(&SliceReader::new(crafted), None).unwrap_err();
        assert!(
            matches!(
                err,
                FormatError::Corrupt {
                    reason: "inline cr01 header lies outside hot tail"
                }
            ),
            "expected inline cr01 header out-of-bounds error, got {err:?}"
        );
    }
}

#[test]
fn hot_tail_fits_within_192kib_default_tail_hint_for_wide_and_spans() {
    use crate::format::DEFAULT_TAIL_HINT;

    let num_cols = 250usize;
    let fields: Vec<FormatField> = (0..num_cols)
        .map(|c| FormatField::new(format!("c_{c:03}"), PhysicalType::Int64, false))
        .collect();
    let schema = FormatSchema::try_new_arc(fields).unwrap();

    let n = 8_192usize;
    let cols: Vec<DecodedColumn> = (0..num_cols)
        .map(|c| {
            let vals: Vec<i64> = (0..n).map(|r| (r * 13 + c) as i64).collect();
            DecodedColumn::Flat(DecodedFlatColumn::try_new(DecodedFlat::Int64(vals), None).unwrap())
        })
        .collect();
    let batch = DecodedBatch::try_new_all(Arc::clone(&schema), cols, n).unwrap();

    let mut opts = WriteOptions::new(WriteProfile::L1Compact);
    opts.row_group_size = 4_096;
    opts.mini_block_size = 2_048;
    let mut file_bytes = Vec::new();
    let stats = {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap()
    };
    assert_eq!(stats.num_row_groups, 2);
    assert_eq!(DEFAULT_TAIL_HINT, 192 * 1024);
    assert!(
        stats.hot_tail_bytes <= 64 * 1024,
        "250-col multi-RG Hot Tail ({} B) exceeded 64 KiB",
        stats.hot_tail_bytes
    );
    assert!(
        stats.hot_tail_bytes <= DEFAULT_TAIL_HINT,
        "250-col multi-RG Hot Tail ({} B) exceeded DEFAULT_TAIL_HINT ({DEFAULT_TAIL_HINT} B)",
        stats.hot_tail_bytes
    );

    let s3 = Arc::new(
        SimulatedS3Reader::from_bytes(
            file_bytes,
            SimulatedS3Config {
                cache_capacity_blocks: 0,
                ..SimulatedS3Config::default()
            },
        )
        .with_remote_hint(true),
    );
    let reader = CetraReader::open(s3.clone(), None).unwrap();
    assert_eq!(
        s3.counters().gets,
        1,
        "250-col multi-RG open must complete in 1 GET"
    );
    assert!(
        s3.counters().bytes_requested <= u64::from(DEFAULT_TAIL_HINT),
        "250-col open requested {} B > DEFAULT_TAIL_HINT ({DEFAULT_TAIL_HINT} B)",
        s3.counters().bytes_requested
    );
    reader.verify_full().unwrap();
}

#[test]
fn l0_dir_len_reads_exact_directory_in_one_get_even_above_64kib() {
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("payload", PhysicalType::Utf8, false),
    ])
    .unwrap();

    // RG 0: 6_000 non-inline chunks -> L0P2 directory > 64 KiB.
    // RG 1: 55 non-inline incompressible ~4.5 KiB chunks (~247 KiB) -> tiny L0P2 directory
    // (< 4 KiB) located well before the 192 KiB retained tail.
    let rg0_rows = 6_000usize;
    let rg1_rows = 55usize;
    let total_rows = rg0_rows + rg1_rows;
    let pad = "Z".repeat(280);
    let payloads: Vec<String> = (0..total_rows)
        .map(|i| {
            if i < rg0_rows {
                format!("L0EX_{i:05}_{pad}")
            } else {
                let mut s = format!("L0RG1_{i:05}_");
                let mut state = (i as u64).wrapping_mul(6364136223846793005).wrapping_add(1);
                for _ in 0..4_500 {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let ch = b'A' + ((state >> 58) as u8 % 26);
                    s.push(ch as char);
                }
                s
            }
        })
        .collect();

    let mut opts = test_spans_write_options(WriteProfile::L0Fast);
    opts.row_group_size = rg0_rows;
    opts.mini_block_size = 256;
    opts.payload_cols = vec!["payload".to_owned()];

    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        let make_batch = |start: usize, count: usize| {
            DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Int64((start..start + count).map(|r| r as i64).collect()),
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices(
                                    payloads[start..start + count].iter().map(String::as_str),
                                )
                                .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                count,
            )
            .unwrap()
        };
        w.write_batch(&make_batch(0, rg0_rows)).unwrap();
        w.write_batch(&make_batch(rg0_rows, rg1_rows)).unwrap();
        w.finish().unwrap();
    }

    let counting = Arc::new(CountingL0Reader::new(file_bytes.clone()));
    let reader = CetraReader::open(counting.clone(), None).unwrap();
    assert_eq!(reader.meta().rg_dir.len(), 2);
    let rg0 = reader.meta().rg_dir[0];
    let rg1 = reader.meta().rg_dir[1];
    assert!(
        rg0.l0_dir_len > 64 * 1024,
        "expected RG 0 l0_dir_len > 64 KiB, got {}",
        rg0.l0_dir_len
    );
    assert!(
        rg1.l0_dir_len < 4 * 1024 && rg1.l0_dir_len < rg1.l0_payload_len,
        "expected RG 1 tiny l0_dir_len < 4 KiB and < l0_payload_len, got {} vs {}",
        rg1.l0_dir_len,
        rg1.l0_payload_len
    );

    let rg0_dir_range = rg0.l0_payload_offset..(rg0.l0_payload_offset + u64::from(rg0.l0_dir_len));
    let rg1_dir_range = rg1.l0_payload_offset..(rg1.l0_payload_offset + u64::from(rg1.l0_dir_len));

    // Sync CetraReader::take_rows across both RGs.
    let target_rows = [0u64, 5999, 6000, 6054];
    counting.take_ranges();
    let sync_batches = reader.take_rows(&target_rows, Some(&[0, 1]), 1).unwrap();
    let sync_ranges = counting.take_ranges();
    assert_eq!(
        sync_ranges
            .iter()
            .filter(|r| r.start == rg0_dir_range.start)
            .count(),
        1,
        "sync: expected 1 exact L0 dir GET for RG 0 (>64 KiB), got {sync_ranges:?}"
    );
    assert!(
        sync_ranges.contains(&rg0_dir_range),
        "sync: expected exact RG 0 L0 dir range {rg0_dir_range:?}, got {sync_ranges:?}"
    );
    assert_eq!(
        sync_ranges
            .iter()
            .filter(|r| r.start == rg1_dir_range.start)
            .count(),
        1,
        "sync: expected 1 exact L0 dir GET for RG 1 (<4 KiB), got {sync_ranges:?}"
    );
    assert!(
        sync_ranges.contains(&rg1_dir_range),
        "sync: expected exact RG 1 L0 dir range {rg1_dir_range:?}, got {sync_ranges:?}"
    );

    // Sans-I/O TakeRowsMachine across both RGs (fresh reader so l0_dirs cache is empty).
    let counting_sans = Arc::new(CountingL0Reader::new(file_bytes));
    let (meta_sans, tail_start, tail_bytes) =
        CetraFileMeta::read_from_with_tail(counting_sans.as_ref(), None).unwrap();
    let retained_tail = (tail_start < meta_sans.hot_tail_start).then_some((tail_start, tail_bytes));
    counting_sans.take_ranges();
    let mut machine = crate::sans_io::TakeRowsMachine::new(
        Arc::new(meta_sans),
        false,
        retained_tail,
        &target_rows,
        ScanRequest {
            projection: Some(vec![0, 1]),
            ..ScanRequest::default()
        },
    )
    .unwrap();
    let sans_batches =
        crate::sans_io::drive_take_sync(&mut machine, counting_sans.as_ref(), None, None, None)
            .unwrap();
    let sans_ranges = counting_sans.take_ranges();
    assert_eq!(
        sans_ranges
            .iter()
            .filter(|r| r.start == rg0_dir_range.start)
            .count(),
        1,
        "sans-io: expected 1 exact L0 dir GET for RG 0 (>64 KiB), got {sans_ranges:?}"
    );
    assert!(
        sans_ranges.contains(&rg0_dir_range),
        "sans-io: expected exact RG 0 L0 dir range {rg0_dir_range:?}, got {sans_ranges:?}"
    );
    assert_eq!(
        sans_ranges
            .iter()
            .filter(|r| r.start == rg1_dir_range.start)
            .count(),
        1,
        "sans-io: expected 1 exact L0 dir GET for RG 1 (<4 KiB), got {sans_ranges:?}"
    );
    assert!(
        sans_ranges.contains(&rg1_dir_range),
        "sans-io: expected exact RG 1 L0 dir range {rg1_dir_range:?}, got {sans_ranges:?}"
    );

    let sync_cat = concat_scanned_batches(reader.meta().schema(), &sync_batches);
    let sans_cat = concat_scanned_batches(reader.meta().schema(), &sans_batches);
    assert_eq!(sync_cat.num_rows(), target_rows.len());
    assert_eq!(sans_cat.num_rows(), target_rows.len());
    let sync_col = sync_cat.column(1).unwrap().materialize().unwrap();
    let sans_col = sans_cat.column(1).unwrap().materialize().unwrap();
    let sync_p = as_utf8_view(&sync_col);
    let sans_p = as_utf8_view(&sans_col);
    for (idx, &row) in target_rows.iter().enumerate() {
        let want = payloads[row as usize].as_str();
        assert_eq!(sync_p.get(idx), Some(want));
        assert_eq!(sans_p.get(idx), Some(want));
    }
}

#[test]
fn pack_mask_skips_untouched_packs_in_multi_pack_file_sync_and_sans_io() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct InstrumentedMultiPackResolver {
        packs: HashMap<[u8; 16], Bytes>,
        opens_p0: AtomicUsize,
        opens_p1: AtomicUsize,
        pack0_id: [u8; 16],
        pack1_id: [u8; 16],
    }

    impl InstrumentedMultiPackResolver {
        fn new(pack0_id: [u8; 16], pack0: Vec<u8>, pack1_id: [u8; 16], pack1: Vec<u8>) -> Self {
            let mut packs = HashMap::new();
            packs.insert(pack0_id, Bytes::from(pack0));
            packs.insert(pack1_id, Bytes::from(pack1));
            Self {
                packs,
                opens_p0: AtomicUsize::new(0),
                opens_p1: AtomicUsize::new(0),
                pack0_id,
                pack1_id,
            }
        }

        fn reset_counts(&self) {
            self.opens_p0.store(0, Ordering::Relaxed);
            self.opens_p1.store(0, Ordering::Relaxed);
        }

        fn counts(&self) -> (usize, usize) {
            (
                self.opens_p0.load(Ordering::Relaxed),
                self.opens_p1.load(Ordering::Relaxed),
            )
        }
    }

    impl PackResolver for InstrumentedMultiPackResolver {
        fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
            if pack_id == self.pack0_id {
                self.opens_p0.fetch_add(1, Ordering::Relaxed);
            } else if pack_id == self.pack1_id {
                self.opens_p1.fetch_add(1, Ordering::Relaxed);
            }
            let bytes = self
                .packs
                .get(&pack_id)
                .ok_or(FormatError::MissingPack { pack_id })?;
            Ok(Arc::new(ChunkPackReader::open(Arc::new(
                SliceReader::new(bytes.clone()),
            ))?))
        }
    }

    let pack0_id = [0xA1u8; 16];
    let pack1_id = [0xB2u8; 16];
    let mut pb0 = ChunkPackBuilder::new(pack0_id, test_pack_opts());
    let mut pb1 = ChunkPackBuilder::new(pack1_id, test_pack_opts());

    let pad = "x".repeat(400);
    let p0_hit = format!("PACK0_NEEDLE_ALPHA_{pad}");
    let p0_miss = format!("PACK0_BORING_VALUE_{pad}");
    let p1_hit = format!("PACK1_NEEDLE_BETA_{pad}");
    let p1_miss = format!("PACK1_BORING_VALUE_{pad}");

    let c0_hit = pb0.intern_chunk(p0_hit.as_bytes()).unwrap();
    let c0_miss = pb0.intern_chunk(p0_miss.as_bytes()).unwrap();
    let c1_hit = pb1.intern_chunk(p1_hit.as_bytes()).unwrap();
    let c1_miss = pb1.intern_chunk(p1_miss.as_bytes()).unwrap();

    let mut pack0_bytes = Vec::new();
    pb0.finish(&mut pack0_bytes).unwrap();
    let mut pack1_bytes = Vec::new();
    pb1.finish(&mut pack1_bytes).unwrap();

    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("body", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let rg_size = 16usize;
    let total_rows = 32usize;

    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.row_group_size = rg_size;
    opts.mini_block_size = 8;
    opts.payload_cols = vec!["body".to_owned()];

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Int64((0..total_rows as i64).collect()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices((0..total_rows).map(|_| "")).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        total_rows,
    )
    .unwrap();

    // RG 0 (rows 0..16): references ONLY pack_0 (external chunks: hit on rows 2, 11).
    // RG 1 (rows 16..32): references ONLY pack_1 (mix of inline hits on rows 18, 26 and pack_1 chunks).
    let mut body_refs = Vec::with_capacity(total_rows);
    for r in 0..total_rows {
        if r < rg_size {
            if r == 2 || r == 11 {
                body_refs.push(PayloadRefRow::Chunks(vec![(0, c0_hit)]));
            } else {
                body_refs.push(PayloadRefRow::Chunks(vec![(0, c0_miss)]));
            }
        } else if r == 18 || r == 26 {
            body_refs.push(PayloadRefRow::Inline(b"INLINE_RG1_ONLY_HIT".to_vec()));
        } else if r == 20 {
            body_refs.push(PayloadRefRow::Chunks(vec![(1, c1_hit)]));
        } else {
            body_refs.push(PayloadRefRow::Chunks(vec![(1, c1_miss)]));
        }
    }
    let mut prechunked = HashMap::new();
    prechunked.insert(1usize, body_refs);

    let mut file_bytes = Vec::new();
    {
        let mut w = CetraWriter::new_with_owned_pack(
            std::io::Cursor::new(&mut file_bytes),
            Arc::clone(&schema),
            opts,
            None::<ChunkPackBuilder>,
        )
        .unwrap();
        w.set_pack_ids(vec![pack0_id, pack1_id]);
        w.write_batch_with_prechunked_refs(&batch, &prechunked, None)
            .unwrap();
        w.finish().unwrap();
    }

    let resolver = Arc::new(InstrumentedMultiPackResolver::new(
        pack0_id,
        pack0_bytes,
        pack1_id,
        pack1_bytes,
    ));

    // Verify pack_mask is set per RG as expected.
    let probe = CetraReader::open(Arc::new(SliceReader::new(file_bytes.clone())), None).unwrap();
    assert_eq!(probe.meta().rg_dir.len(), 2);
    assert!(probe.meta().rg_dir[0].may_ref_pack(0));
    assert!(!probe.meta().rg_dir[0].may_ref_pack(1));
    assert!(!probe.meta().rg_dir[1].may_ref_pack(0));
    assert!(probe.meta().rg_dir[1].may_ref_pack(1));

    // Helper to run scan, scan_iter, and ScanMachine on a fresh reader/resolver.
    let run_all_readers = |req: &ScanRequest| -> (Vec<i64>, (usize, usize)) {
        // 1. CetraReader::scan
        resolver.reset_counts();
        let r1 = CetraReader::open(
            Arc::new(SliceReader::new(file_bytes.clone())),
            Some(resolver.clone() as Arc<dyn PackResolver>),
        )
        .unwrap();
        let sync_batches = r1.scan(req).unwrap();
        let sync_counts = resolver.counts();

        // 2. CetraReader::scan_iter
        resolver.reset_counts();
        let r2 = Arc::new(
            CetraReader::open(
                Arc::new(SliceReader::new(file_bytes.clone())),
                Some(resolver.clone() as Arc<dyn PackResolver>),
            )
            .unwrap(),
        );
        let mut iter = r2.scan_iter(req.clone()).unwrap();
        let mut iter_batches = Vec::new();
        while let Some(b) = iter.next_batch(None, None).unwrap() {
            iter_batches.push(b);
        }
        let iter_counts = resolver.counts();
        assert_eq!(
            iter_counts, sync_counts,
            "scan_iter pack opens must match scan"
        );

        // 3. ScanMachine (Sans-I/O)
        resolver.reset_counts();
        let slice = SliceReader::new(file_bytes.clone());
        let (meta, tail_start, tail) = CetraFileMeta::read_from_with_tail(&slice, None).unwrap();
        let retained_tail = (tail_start < meta.hot_tail_start).then_some((tail_start, tail));
        let mut machine = crate::sans_io::ScanMachine::new(
            Arc::new(meta),
            false,
            retained_tail,
            req.clone(),
            false,
        )
        .unwrap();
        let sans_batches = crate::sans_io::drive_scan_sync(
            &mut machine,
            &slice,
            Some(resolver.as_ref()),
            None,
            None,
        )
        .unwrap();
        let sans_counts = resolver.counts();
        assert_eq!(
            sans_counts.0 == 0,
            sync_counts.0 == 0,
            "ScanMachine pack_0 open parity mismatch: sans={sans_counts:?} sync={sync_counts:?}"
        );
        assert_eq!(
            sans_counts.1 == 0,
            sync_counts.1 == 0,
            "ScanMachine pack_1 open parity mismatch: sans={sans_counts:?} sync={sync_counts:?}"
        );

        let extract_ids = |batches: &[DecodedBatch]| -> Vec<i64> {
            let Some(first) = batches.first() else {
                return Vec::new();
            };
            let cat = concat_scanned_batches(first.schema(), batches);
            let col = cat.column(0).unwrap().materialize().unwrap();
            let DecodedFlat::Int64(vals) = col.data() else {
                panic!("expected Int64");
            };
            vals.to_vec()
        };
        let sync_ids = extract_ids(&sync_batches);
        assert_eq!(extract_ids(&iter_batches), sync_ids);
        assert_eq!(extract_ids(&sans_batches), sync_ids);
        (sync_ids, sync_counts)
    };

    // Case 1: Predicate prunes RG 1 (id < 16) + substring scan for PACK0_NEEDLE_ALPHA.
    // Pack 1 must NEVER be opened (0 opens); pack 0 returns exact matching rows [2, 11].
    let req_rg0 = ScanRequest {
        projection: Some(vec![0, 1]),
        predicates: vec![Predicate::new(
            "id",
            ZonePred::Lt(ZoneValue::I64(rg_size as i64)),
        )],
        substrings: vec![vec![SubstringQuery::like("body", "PACK0_NEEDLE_ALPHA")]],
        ..ScanRequest::default()
    };
    let (ids_rg0, counts_rg0) = run_all_readers(&req_rg0);
    assert_eq!(ids_rg0, vec![2, 11]);
    assert!(counts_rg0.0 >= 1, "expected pack_0 to be opened");
    assert_eq!(counts_rg0.1, 0, "pack_1 must NEVER be opened for RG 0");

    // Case 2: Payload-only substring scan (no narrow predicate, so pre-probe / allow_open_packs
    // runs!) with limit 1 matching row 2 in RG 0 -> pack_1 must NEVER be opened.
    let req_rg0_unfiltered = ScanRequest {
        projection: Some(vec![0]),
        substrings: vec![vec![SubstringQuery::like("body", "PACK0_NEEDLE_ALPHA")]],
        limit: Some(1),
        ..ScanRequest::default()
    };
    let (ids_unfilt, counts_unfilt) = run_all_readers(&req_rg0_unfiltered);
    assert_eq!(ids_unfilt, vec![2]);
    assert!(counts_unfilt.0 >= 1, "expected pack_0 to be opened");
    assert_eq!(
        counts_unfilt.1, 0,
        "pack_1 must NEVER be opened when limit stops in RG 0"
    );

    // Case 3: RG 1 only (id >= 16) + inline-only needle `INLINE_RG1_ONLY_HIT` (absent from pack_1,
    // pack_0 unmasked!): exercises `compute_inline_fast_path_meta` with pack_0 unmasked so
    // `pack_chunk_counts[1]` remains aligned while `pack_0` has 0 opens!
    let req_rg1_inline = ScanRequest {
        projection: Some(vec![0]),
        predicates: vec![Predicate::new(
            "id",
            ZonePred::Ge(ZoneValue::I64(rg_size as i64)),
        )],
        substrings: vec![vec![SubstringQuery::like("body", "INLINE_RG1_ONLY_HIT")]],
        ..ScanRequest::default()
    };
    let (ids_rg1, counts_rg1) = run_all_readers(&req_rg1_inline);
    assert_eq!(ids_rg1, vec![18, 26]);
    assert_eq!(counts_rg1.0, 0, "pack_0 must NEVER be opened for RG 1");
    assert!(counts_rg1.1 >= 1, "expected pack_1 to be opened for RG 1");

    // Verify `compute_inline_fast_path_meta` directly on RG 1 with pack_0 unmasked:
    // `pack_chunk_counts[0] == 0` and `pack_chunk_counts[1] == 2` (c1_hit + c1_miss).
    resolver.reset_counts();
    let direct_reader = CetraReader::open(
        Arc::new(SliceReader::new(file_bytes)),
        Some(resolver.clone() as Arc<dyn PackResolver>),
    )
    .unwrap();
    let subs = vec![vec![super::plan::ResolvedSubTarget {
        phys_col: 1,
        ancestor_headers: Vec::new(),
        is_varlen_child: false,
        query: SubstringQuery::like("body", "INLINE_RG1_ONLY_HIT"),
    }]];
    let group = eval::PayloadOrGroup {
        needle: b"INLINE_RG1_ONLY_HIT",
        case_insensitive: false,
        targets: vec![&subs[0][0]],
    };
    let fast_meta = direct_reader
        .compute_inline_fast_path_meta(&subs, 0, &group, None, 1)
        .unwrap();
    assert_eq!(fast_meta.pack_chunk_counts, vec![0, 2]);
    assert_eq!(fast_meta.col_inline_ok.get(&1), Some(&true));
    assert_eq!(resolver.counts().0, 0, "pack_0 must have 0 opens");
}

#[tokio::test]
async fn pack_hint_compact_trigram_prunes_absent_needle_in_zero_pack_opens_sync_sans_io_and_async()
{
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::async_io::{
        AsyncCetraReader, AsyncPackResolver, AsyncRangeReader, AsyncSliceReader, BoxFuture,
    };
    use crate::format::{ExternalPackHint, FLAG_HAS_PACK_HINTS};
    use crate::payload::pack::ChunkPackReader;
    use crate::sans_io::{ScanMachine, drive_scan_sync};

    struct CountingSyncPacks {
        pack_id: [u8; 16],
        pack_bytes: Bytes,
        remote: bool,
        opens: AtomicUsize,
    }

    impl PackResolver for CountingSyncPacks {
        fn resolve(&self, pack_id: [u8; 16]) -> Result<Arc<ChunkPackReader>, FormatError> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            if pack_id == self.pack_id {
                let reader: Arc<dyn RangeReader> = if self.remote {
                    Arc::new(SimulatedS3Reader::from_bytes(
                        self.pack_bytes.to_vec(),
                        SimulatedS3Config::default(),
                    ))
                } else {
                    Arc::new(SliceReader::new(self.pack_bytes.clone()))
                };
                Ok(Arc::new(ChunkPackReader::open(reader)?))
            } else {
                Err(FormatError::MissingPack { pack_id })
            }
        }
    }

    struct CountingAsyncPacks {
        pack_id: [u8; 16],
        pack_bytes: Bytes,
        opens: AtomicUsize,
    }

    impl AsyncPackResolver for CountingAsyncPacks {
        fn open_pack<'a>(
            &'a self,
            pack_id: [u8; 16],
            _relative_path: &'a str,
        ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
            Box::pin(async move {
                self.opens.fetch_add(1, Ordering::SeqCst);
                if pack_id == self.pack_id {
                    Ok(Arc::new(
                        AsyncSliceReader::new(self.pack_bytes.clone()).with_remote_hint(true),
                    ) as Arc<dyn AsyncRangeReader>)
                } else {
                    Err(FormatError::MissingPack { pack_id })
                }
            })
        }
    }

    let extract_ids = |batches: &[DecodedBatch]| -> Vec<i64> {
        let Some(first) = batches.first() else {
            return Vec::new();
        };
        let cat = concat_scanned_batches(first.schema(), batches);
        let col = cat.column(0).unwrap().materialize().unwrap();
        let DecodedFlat::Int64(vals) = col.data() else {
            panic!("expected Int64");
        };
        vals.to_vec()
    };

    let make_sync_reader = |bytes: &Bytes, remote: bool| -> Arc<dyn RangeReader> {
        if remote {
            Arc::new(SimulatedS3Reader::from_bytes(
                bytes.to_vec(),
                SimulatedS3Config::default(),
            ))
        } else {
            Arc::new(SliceReader::new(bytes.clone()))
        }
    };

    let run_all_engines = |cetra_bytes: &[u8],
                           pack_id: [u8; 16],
                           pack_bytes: &[u8],
                           req: &ScanRequest,
                           test_without_packs: bool|
     -> Vec<i64> {
        let cetra = Bytes::from(cetra_bytes.to_vec());
        let pack = Bytes::from(pack_bytes.to_vec());
        let mut modes = vec![(false, true), (true, true)];
        if test_without_packs {
            modes.push((true, false));
        }

        // 1. Sync CetraReader::scan (local + remote [+ packs: None])
        let mut expected: Option<Vec<i64>> = None;
        for &(remote, with_packs) in &modes {
            let resolver = Arc::new(CountingSyncPacks {
                pack_id,
                pack_bytes: pack.clone(),
                remote,
                opens: AtomicUsize::new(0),
            });
            let reader = CetraReader::open(
                make_sync_reader(&cetra, remote),
                with_packs.then(|| resolver.clone() as Arc<dyn PackResolver>),
            )
            .unwrap();
            let got = extract_ids(&reader.scan(req).unwrap());
            if let Some(ref exp) = expected {
                assert_eq!(&got, exp);
            } else {
                expected = Some(got);
            }
        }

        // 2. Sync CetraReader::scan_iter
        for &(remote, with_packs) in &modes {
            let resolver = Arc::new(CountingSyncPacks {
                pack_id,
                pack_bytes: pack.clone(),
                remote,
                opens: AtomicUsize::new(0),
            });
            let reader = Arc::new(
                CetraReader::open(
                    make_sync_reader(&cetra, remote),
                    with_packs.then(|| resolver.clone() as Arc<dyn PackResolver>),
                )
                .unwrap(),
            );
            let mut iter = reader.scan_iter(req.clone()).unwrap();
            let mut batches = Vec::new();
            while let Some(b) = iter.next_batch(None, None).unwrap() {
                batches.push(b);
            }
            assert_eq!(&extract_ids(&batches), expected.as_ref().unwrap());
        }

        // 3. Sans-I/O ScanMachine
        for &(remote, with_packs) in &modes {
            let resolver = CountingSyncPacks {
                pack_id,
                pack_bytes: pack.clone(),
                remote,
                opens: AtomicUsize::new(0),
            };
            let slice = make_sync_reader(&cetra, remote);
            let (meta, tail_start, tail) =
                CetraFileMeta::read_from_with_tail(slice.as_ref(), None).unwrap();
            let retained_tail = (tail_start < meta.hot_tail_start).then_some((tail_start, tail));
            let mut machine =
                ScanMachine::new(Arc::new(meta), remote, retained_tail, req.clone(), false)
                    .unwrap();
            let batches = drive_scan_sync(
                &mut machine,
                slice.as_ref(),
                with_packs.then_some(&resolver as &dyn PackResolver),
                None,
                None,
            )
            .unwrap();
            assert_eq!(&extract_ids(&batches), expected.as_ref().unwrap());
        }

        expected.unwrap()
    };

    let assert_zero_pack_opens =
        |cetra_bytes: &[u8], pack_id: [u8; 16], pack_bytes: &[u8], req: &ScanRequest| {
            let cetra = Bytes::from(cetra_bytes.to_vec());
            let pack = Bytes::from(pack_bytes.to_vec());

            for (remote, with_packs) in [(false, true), (true, true), (true, false)] {
                let resolver = Arc::new(CountingSyncPacks {
                    pack_id,
                    pack_bytes: pack.clone(),
                    remote,
                    opens: AtomicUsize::new(0),
                });
                let reader = Arc::new(
                    CetraReader::open(
                        make_sync_reader(&cetra, remote),
                        with_packs.then(|| resolver.clone() as Arc<dyn PackResolver>),
                    )
                    .unwrap(),
                );
                assert!(reader.scan(req).unwrap().is_empty());
                assert_eq!(resolver.opens.load(Ordering::SeqCst), 0);

                let mut iter = reader.scan_iter(req.clone()).unwrap();
                assert!(iter.next_batch(None, None).unwrap().is_none());
                assert_eq!(resolver.opens.load(Ordering::SeqCst), 0);

                let slice = make_sync_reader(&cetra, remote);
                let (meta, tail_start, tail) =
                    CetraFileMeta::read_from_with_tail(slice.as_ref(), None).unwrap();
                let retained_tail =
                    (tail_start < meta.hot_tail_start).then_some((tail_start, tail));
                let mut machine =
                    ScanMachine::new(Arc::new(meta), remote, retained_tail, req.clone(), false)
                        .unwrap();
                let sans_batches = drive_scan_sync(
                    &mut machine,
                    slice.as_ref(),
                    with_packs.then_some(resolver.as_ref() as &dyn PackResolver),
                    None,
                    None,
                )
                .unwrap();
                assert!(sans_batches.is_empty());
                assert_eq!(resolver.opens.load(Ordering::SeqCst), 0);
            }
        };

    // Build 1:1 owned-pack `.cetra` + `.ctpk` with:
    //  - MB 0 (rows 0..16): pure external (`BLOCK_FLAG_NO_INLINE_PAYLOADS != 0`), row 0 is > 16 KiB
    //    with unique boundary markers so CDC splits it into >= 2 chunks (`has_edges == true`).
    //  - MB 1 (rows 16..32): mixed inline+external, row 20 is inline with `INLINE_MATCH_A PRESENT_SHARED_MARKER`.
    let schema = FormatSchema::try_new_arc(vec![
        FormatField::new("id", PhysicalType::Int64, false),
        FormatField::new("body", PhysicalType::Utf8, true),
    ])
    .unwrap();
    let total_rows = 32usize;
    let pack_id = [0xD3; 16];

    let mut bodies = Vec::with_capacity(total_rows);
    let mut big_row = String::with_capacity(24 * 1024);
    for idx in 0..800usize {
        big_row.push_str(&format!("EDGE_SEGMENT_{idx:04}_ABCDEFGH_"));
    }
    for r in 0..total_rows {
        if r == 0 {
            bodies.push(big_row.clone());
        } else if r == 5 {
            bodies.push(format!("PRESENT_SHARED_MARKER {}", "x".repeat(320)));
        } else if r == 6 {
            bodies.push(format!("PRESENT_EXT_ONLY {}", "y".repeat(320)));
        } else if r < 16 {
            bodies.push(format!("EXT_ROW_{r:02}_{}", "z".repeat(320)));
        } else if r == 20 {
            bodies.push("INLINE_MATCH_A PRESENT_SHARED_MARKER".to_owned());
        } else if r % 2 == 0 {
            bodies.push(format!("inline_row_{r:02}"));
        } else {
            bodies.push(format!("MIXED_EXT_ROW_{r:02}_{}", "w".repeat(320)));
        }
    }

    let batch = DecodedBatch::try_new_all(
        Arc::clone(&schema),
        vec![
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Int64((0..total_rows as i64).collect()),
                    None,
                )
                .unwrap(),
            ),
            DecodedColumn::Flat(
                DecodedFlatColumn::try_new(
                    DecodedFlat::Utf8(
                        Utf8Buffer::try_from_slices(bodies.iter().map(String::as_str)).unwrap(),
                    ),
                    None,
                )
                .unwrap(),
            ),
        ],
        total_rows,
    )
    .unwrap();

    let mut opts = test_spans_write_options(WriteProfile::L1Compact);
    opts.row_group_size = total_rows;
    opts.mini_block_size = 16;
    opts.payload_cols = vec!["body".to_owned()];
    opts.pack_id = Some(pack_id);
    let pb = ChunkPackBuilder::new(pack_id, test_pack_opts());
    let mut w = CetraWriter::new_with_owned_pack(
        std::io::Cursor::new(Vec::new()),
        Arc::clone(&schema),
        opts,
        Some(pb),
    )
    .unwrap();
    w.write_batch(&batch).unwrap();
    let (cetra_cur, _stats, owned_pack) = w.finish_into_inner().unwrap();
    let (pack_cur, _pstats) = owned_pack.unwrap();
    let cetra_bytes = cetra_cur.into_inner();
    let pack_bytes = pack_cur.into_inner();

    let meta = CetraFileMeta::read_from(&SliceReader::new(Bytes::from(cetra_bytes.clone())), None)
        .unwrap();
    assert_ne!(meta.postscript.flags & FLAG_HAS_PACK_HINTS, 0);
    let hint = meta.pack_hint(pack_id).expect("expected 1:1 pack hint");
    assert!(hint.has_edges, "expected multi-chunk row to emit EdgeTable");
    assert!(hint.compact_trigram_bloom.is_some());
    assert_ne!(
        meta.rg_blocks(1, 0)[0].block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS,
        0
    );
    assert_eq!(
        meta.rg_blocks(1, 0)[1].block_flags & BLOCK_FLAG_NO_INLINE_PAYLOADS,
        0
    );

    // 1. Absent needle (len >= 6) across pure-external AND mixed inline+external MBs: 0 pack opens!
    let absent_req = ScanRequest {
        projection: Some(vec![0, 1]),
        substrings: vec![vec![SubstringQuery::like(
            "body",
            "ZZZ_ABSENT_PACK_HINT_999",
        )]],
        ..ScanRequest::default()
    };
    assert_zero_pack_opens(&cetra_bytes, pack_id, &pack_bytes, &absent_req);
    // Also async scan_stream (with resolver AND with packs: None).
    for with_packs in [true, false] {
        let async_resolver = Arc::new(CountingAsyncPacks {
            pack_id,
            pack_bytes: Bytes::from(pack_bytes.clone()),
            opens: AtomicUsize::new(0),
        });
        let reader = AsyncCetraReader::open(
            Arc::new(
                AsyncSliceReader::new(Bytes::from(cetra_bytes.clone())).with_remote_hint(true),
            ),
            with_packs.then(|| async_resolver.clone() as Arc<dyn AsyncPackResolver>),
        )
        .await
        .unwrap();
        let mut stream = reader.scan_stream(absent_req.clone()).unwrap();
        assert!(stream.next_batch(None, None).await.unwrap().is_none());
        assert_eq!(async_resolver.opens.load(Ordering::SeqCst), 0);
    }

    // 1b. Absent needle of len == 5 on a 1:1 file with has_edges == false: 0 pack opens!
    {
        let single_bodies: Vec<String> = (0..16)
            .map(|r| format!("SINGLE_CHUNK_ONLY_{r:02}_{}", "a".repeat(300)))
            .collect();
        let single_batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64((0..16).collect()), None)
                        .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(single_bodies.iter().map(String::as_str))
                                .unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            16,
        )
        .unwrap();
        let single_pack_id = [0xD4; 16];
        let mut sopts = test_spans_write_options(WriteProfile::L1Compact);
        sopts.row_group_size = 16;
        sopts.mini_block_size = 16;
        sopts.payload_cols = vec!["body".to_owned()];
        sopts.pack_id = Some(single_pack_id);
        let spb = ChunkPackBuilder::new(single_pack_id, test_pack_opts());
        let mut sw = CetraWriter::new_with_owned_pack(
            std::io::Cursor::new(Vec::new()),
            Arc::clone(&schema),
            sopts,
            Some(spb),
        )
        .unwrap();
        sw.write_batch(&single_batch).unwrap();
        let (sc_cur, _, s_owned) = sw.finish_into_inner().unwrap();
        let (sp_cur, _) = s_owned.unwrap();
        let sc_bytes = sc_cur.into_inner();
        let sp_bytes = sp_cur.into_inner();
        let smeta =
            CetraFileMeta::read_from(&SliceReader::new(Bytes::from(sc_bytes.clone())), None)
                .unwrap();
        assert!(!smeta.pack_hint(single_pack_id).unwrap().has_edges);

        let req_len5 = ScanRequest {
            projection: Some(vec![0, 1]),
            substrings: vec![vec![SubstringQuery::like("body", "QZXWV")]],
            ..ScanRequest::default()
        };
        assert_zero_pack_opens(&sc_bytes, single_pack_id, &sp_bytes, &req_len5);
        let async_resolver = Arc::new(CountingAsyncPacks {
            pack_id: single_pack_id,
            pack_bytes: Bytes::from(sp_bytes),
            opens: AtomicUsize::new(0),
        });
        let reader = AsyncCetraReader::open(
            Arc::new(AsyncSliceReader::new(Bytes::from(sc_bytes)).with_remote_hint(true)),
            Some(async_resolver.clone() as Arc<dyn AsyncPackResolver>),
        )
        .await
        .unwrap();
        let mut stream = reader.scan_stream(req_len5).unwrap();
        assert!(stream.next_batch(None, None).await.unwrap().is_none());
        assert_eq!(async_resolver.opens.load(Ordering::SeqCst), 0);
    }

    // 2. Multi-clause soundness: Clause A absent from pack (matches inline row 20) AND Clause B
    //    present in pack & row 20 -> returns [20]; Disjunctive (A OR PRESENT_EXT_ONLY) -> [6, 20].
    let and_req = ScanRequest {
        projection: Some(vec![0]),
        substrings: vec![
            vec![SubstringQuery::like("body", "INLINE_MATCH_A")],
            vec![SubstringQuery::like("body", "PRESENT_SHARED_MARKER")],
        ],
        ..ScanRequest::default()
    };
    assert_eq!(
        run_all_engines(&cetra_bytes, pack_id, &pack_bytes, &and_req, true),
        vec![20]
    );
    let async_resolver = Arc::new(CountingAsyncPacks {
        pack_id,
        pack_bytes: Bytes::from(pack_bytes.clone()),
        opens: AtomicUsize::new(0),
    });
    let areader = AsyncCetraReader::open(
        Arc::new(AsyncSliceReader::new(Bytes::from(cetra_bytes.clone())).with_remote_hint(true)),
        Some(async_resolver as Arc<dyn AsyncPackResolver>),
    )
    .await
    .unwrap();
    let mut astream = areader.scan_stream(and_req).unwrap();
    let mut abatches = Vec::new();
    while let Some(b) = astream.next_batch(None, None).await.unwrap() {
        abatches.push(b);
    }
    assert_eq!(extract_ids(&abatches), vec![20]);

    let or_req = ScanRequest {
        projection: Some(vec![0]),
        substrings: vec![vec![
            SubstringQuery::like("body", "INLINE_MATCH_A"),
            SubstringQuery::like("body", "PRESENT_EXT_ONLY"),
        ]],
        ..ScanRequest::default()
    };
    assert_eq!(
        run_all_engines(&cetra_bytes, pack_id, &pack_bytes, &or_req, false),
        vec![6, 20]
    );

    // 3. Present boundary-spanning needle (has_edges == true, len == 5, 6, 10, like & ilike): 0 false negatives!
    let pack_reader =
        ChunkPackReader::open(Arc::new(SliceReader::new(Bytes::from(pack_bytes.clone())))).unwrap();
    let cetra_slice = SliceReader::new(Bytes::from(cetra_bytes.clone()));
    let blk0 = &meta.rg_blocks(1, 0)[0];
    let row0_raw = cetra_slice
        .read_range(
            blk0.offset..(blk0.offset + BLOCK_FRAME_HEADER_LEN as u64 + u64::from(blk0.stored_len)),
        )
        .unwrap();
    let row0_decompressed =
        read_framed_block_checked_cow(&row0_raw, blk0, MAX_BATCH_DECODED_BYTES).unwrap();
    let refs0 = decode_payload_refs_flat(&row0_decompressed, 16, MAX_BATCH_DECODED_BYTES).unwrap();
    let (_, row0_cids) = refs0.chunk_refs(0);
    assert!(row0_cids.len() >= 2, "row 0 must span >= 2 chunks");
    let chunk_pairs = pack_reader
        .read_chunks_as_bytes(&[row0_cids[0], row0_cids[1]])
        .unwrap();
    let c0_bytes = &chunk_pairs
        .iter()
        .find(|(cid, _)| **cid == row0_cids[0])
        .unwrap()
        .1;
    let c1_bytes = &chunk_pairs
        .iter()
        .find(|(cid, _)| **cid == row0_cids[1])
        .unwrap()
        .1;
    let b5 = [&c0_bytes[c0_bytes.len() - 2..], &c1_bytes[..3]].concat();
    let b6 = [&c0_bytes[c0_bytes.len() - 3..], &c1_bytes[..3]].concat();
    let b10 = [&c0_bytes[c0_bytes.len() - 5..], &c1_bytes[..5]].concat();
    for boundary in [&b5, &b6, &b10] {
        let needle_str = std::str::from_utf8(boundary).unwrap().to_owned();
        for ci in [false, true] {
            let q = if ci {
                SubstringQuery::ilike("body", needle_str.to_ascii_lowercase())
            } else {
                SubstringQuery::like("body", needle_str.clone())
            };
            let req = ScanRequest {
                projection: Some(vec![0]),
                substrings: vec![vec![q]],
                ..ScanRequest::default()
            };
            let ids = run_all_engines(&cetra_bytes, pack_id, &pack_bytes, &req, false);
            assert!(
                ids.contains(&0),
                "boundary needle {needle_str:?} (ci={ci}) missed row 0: got {ids:?}"
            );
            let async_resolver = Arc::new(CountingAsyncPacks {
                pack_id,
                pack_bytes: Bytes::from(pack_bytes.clone()),
                opens: AtomicUsize::new(0),
            });
            let reader = AsyncCetraReader::open(
                Arc::new(
                    AsyncSliceReader::new(Bytes::from(cetra_bytes.clone())).with_remote_hint(true),
                ),
                Some(async_resolver as Arc<dyn AsyncPackResolver>),
            )
            .await
            .unwrap();
            let mut stream = reader.scan_stream(req).unwrap();
            let mut batches = Vec::new();
            while let Some(b) = stream.next_batch(None, None).await.unwrap() {
                batches.push(b);
            }
            assert!(extract_ids(&batches).contains(&0));
        }
    }

    // 4. Corruption check: chunk_id >= hint.chunk_count on absent-needle query fails without opening pack.
    {
        let bad_cid = hint.chunk_count;
        let corrupt_refs = vec![
            PayloadRefRow::Inline(b"inline_seed".to_vec()),
            PayloadRefRow::Chunks(vec![(0, bad_cid)]),
            PayloadRefRow::Inline(b"inline_tail_1".to_vec()),
            PayloadRefRow::Inline(b"inline_tail_2".to_vec()),
        ];
        let mut prechunked = HashMap::new();
        prechunked.insert(1usize, corrupt_refs);
        let corrupt_batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(vec![0, 1, 2, 3]), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(["", "", "", ""]).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            4,
        )
        .unwrap();
        let mut copts = test_spans_write_options(WriteProfile::L1Compact);
        copts.row_group_size = 4;
        copts.mini_block_size = 4;
        copts.payload_cols = vec!["body".to_owned()];
        let mut cbuf = Vec::new();
        {
            let mut cw = CetraWriter::new_with_owned_pack(
                std::io::Cursor::new(&mut cbuf),
                Arc::clone(&schema),
                copts,
                None::<ChunkPackBuilder>,
            )
            .unwrap();
            cw.set_pack_ids(vec![pack_id]);
            cw.set_pack_hints(vec![ExternalPackHint {
                compact_trigram_bloom: hint.compact_trigram_bloom.clone(),
                ..hint.clone()
            }]);
            cw.write_batch_with_prechunked_refs(&corrupt_batch, &prechunked, None)
                .unwrap();
            cw.finish().unwrap();
        }
        for proj in [vec![0, 1], vec![0]] {
            let creq = ScanRequest {
                projection: Some(proj),
                substrings: vec![vec![SubstringQuery::like(
                    "body",
                    "ZZZ_ABSENT_PACK_HINT_999",
                )]],
                ..ScanRequest::default()
            };
            let resolver = Arc::new(CountingSyncPacks {
                pack_id,
                pack_bytes: Bytes::from(pack_bytes.clone()),
                remote: false,
                opens: AtomicUsize::new(0),
            });
            let reader = CetraReader::open(
                Arc::new(SliceReader::new(Bytes::from(cbuf.clone()))),
                Some(resolver.clone() as Arc<dyn PackResolver>),
            )
            .unwrap();
            let err = reader.scan(&creq).unwrap_err();
            assert!(
                matches!(
                    err,
                    FormatError::Corrupt {
                        reason: "payload ref chunk_id out of pack bounds"
                    }
                ),
                "unexpected error: {err:?}"
            );
            assert_eq!(resolver.opens.load(Ordering::SeqCst), 0);

            let async_resolver = Arc::new(CountingAsyncPacks {
                pack_id,
                pack_bytes: Bytes::from(pack_bytes.clone()),
                opens: AtomicUsize::new(0),
            });
            let areader = AsyncCetraReader::open(
                Arc::new(AsyncSliceReader::new(Bytes::from(cbuf.clone())).with_remote_hint(true)),
                Some(async_resolver.clone() as Arc<dyn AsyncPackResolver>),
            )
            .await
            .unwrap();
            let mut astream = areader.scan_stream(creq).unwrap();
            let aerr = astream.next_batch(None, None).await.unwrap_err();
            assert!(matches!(
                aerr,
                FormatError::Corrupt {
                    reason: "payload ref chunk_id out of pack bounds"
                }
            ));
            assert_eq!(async_resolver.opens.load(Ordering::SeqCst), 0);
        }
    }
}
